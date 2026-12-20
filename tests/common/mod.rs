//! Shared helpers for the integration tests.
//!
//! The helpers start a real Axum HTTP server on an ephemeral loopback port
//! backed by a temporary SQLite database and media directory, so tests
//! exercise the same code paths as the desktop application.
#![allow(dead_code)]

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use quick_xml::events::Event;
use quick_xml::Reader;
use dlna_luna::core::config::{AppConfig, AppPaths, MediaDirectoryConfig};
use dlna_luna::core::state::SharedState;
use dlna_luna::library::database::LibraryDatabase;
use dlna_luna::library::media_index::{
    file_object_id, LibrarySnapshot, MediaItem, MediaKind,
};
use dlna_luna::server::http_server::{bind_http, run_http_server, HttpState};
use dlna_luna::utils::validation::{media_mime, normalize_canonical};
use tempfile::TempDir;
use tokio::io::AsyncReadExt;
use tokio::net::TcpStream;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

pub const CD_SERVICE: &str = "urn:schemas-upnp-org:service:ContentDirectory:1";
pub const CM_SERVICE: &str = "urn:schemas-upnp-org:service:ConnectionManager:1";
pub const REGISTRAR_SERVICE: &str = "urn:microsoft.com:service:X_MS_MediaReceiverRegistrar:1";

pub const CD_CONTROL: &str = "/ctl/ContentDirectory";
pub const CM_CONTROL: &str = "/ctl/ConnectionManager";
pub const REGISTRAR_CONTROL: &str = "/ctl/X_MS_MediaReceiverRegistrar";

/// A reqwest client configured like a DLNA client: no redirects, finite timeout.
pub fn local_client() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(15))
        .build()
        .expect("build reqwest client")
}

/// Build a `MediaItem` for tests. Parent/root/object id are filled by
/// [`LibrarySnapshot::build`].
pub fn media_item(
    id: i64,
    root: &Path,
    path: &Path,
    title: &str,
    mime: &str,
    size: u64,
    modified_ms: i64,
) -> MediaItem {
    MediaItem {
        id,
        object_id: file_object_id(id),
        parent_id: String::new(),
        path: path.to_path_buf(),
        root: root.to_path_buf(),
        name: path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default(),
        title: title.to_string(),
        size,
        modified_ms,
        mime: mime.to_string(),
        kind: MediaKind::from_mime(mime),
        duration_ms: None,
        width: None,
        height: None,
        video_codec: None,
        audio_codec: None,
        container: None,
        bitrate: None,
        frame_rate: None,
    }
}

/// A running HTTP server with a temporary library.
pub struct TestServer {
    pub dir: TempDir,
    /// Normalized canonical path of the configured media root.
    pub root: PathBuf,
    pub config: AppConfig,
    pub shared: Arc<SharedState>,
    pub base_url: String,
    pub addr: SocketAddr,
    pub cancel: CancellationToken,
    handle: Option<JoinHandle<Result<(), String>>>,
    pub client: reqwest::Client,
}

impl TestServer {
    /// Start a server whose media root contains `items` (`(relative_path, bytes)`).
    pub async fn start(items: &[(&str, &[u8])]) -> Self {
        Self::start_with(|_| {}, items).await
    }

    /// Like [`TestServer::start`] but lets the caller adjust the configuration
    /// (connection limits, session limits, range support, ...) before start.
    pub async fn start_with(tweak: impl FnOnce(&mut AppConfig), items: &[(&str, &[u8])]) -> Self {
        let dir = tempfile::tempdir().expect("create tempdir");
        let root_raw = dir.path().join("media");
        std::fs::create_dir_all(&root_raw).expect("create media root");
        let root = normalize_canonical(&root_raw);

        let mut config = AppConfig::default();
        config.normalize();
        config.server.friendly_name = "Integration Test Server".to_string();
        config.library.directories = vec![MediaDirectoryConfig {
            path: root.to_string_lossy().to_string(),
            enabled: true,
            recursive: true,
        }];
        config.library.stability_delay_ms = 0;
        config.logging.file_enabled = false;
        tweak(&mut config);
        config.normalize();

        let paths = AppPaths {
            config_path: dir.path().join("config.toml"),
            data_dir: dir.path().to_path_buf(),
            log_dir: dir.path().join("logs"),
            database_path: dir.path().join("library.sqlite3"),
            bin_dir: dir.path().join("bin"),
        };
        let db = LibraryDatabase::open(&paths.database_path).expect("open database");
        for (rel, content) in items {
            let file_path = root_raw.join(rel);
            if let Some(parent) = file_path.parent() {
                std::fs::create_dir_all(parent).expect("create parent directory");
            }
            std::fs::write(&file_path, content).expect("write media file");
            let canonical = normalize_canonical(&file_path);
            let title = canonical
                .file_stem()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| "Untitled".to_string());
            let item = media_item(
                0,
                &root,
                &canonical,
                &title,
                media_mime(&canonical),
                content.len() as u64,
                1_700_000_000_000,
            );
            let id = db.upsert(&item).expect("insert media row");
            assert!(id > 0);
        }
        let rows = db.load_all().expect("load media rows");
        drop(db);
        let snapshot = LibrarySnapshot::build(rows, std::slice::from_ref(&root), 1);
        let shared = SharedState::new(config.clone(), paths, snapshot);

        let listener = bind_http(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)
            .await
            .expect("bind HTTP listener");
        let addr = listener.local_addr().expect("listener address");
        let base_url = format!("http://{addr}");
        let cancel = CancellationToken::new();
        let state = HttpState {
            shared: Arc::clone(&shared),
            base_url: base_url.clone(),
        };
        let handle = tokio::spawn(run_http_server(listener, state, cancel.clone()));
        tokio::task::yield_now().await;

        Self {
            dir,
            root,
            config,
            shared,
            base_url,
            addr,
            cancel,
            handle: Some(handle),
            client: local_client(),
        }
    }

    /// Gracefully stop the server.
    pub async fn stop(mut self) {
        self.cancel.cancel();
        if let Some(handle) = self.handle.take() {
            let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;
        }
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.cancel.cancel();
        if let Some(handle) = self.handle.take() {
            handle.abort();
        }
    }
}

/// Escape text for XML element bodies.
pub fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// POST a SOAP action with a matching `SOAPAction` header.
pub async fn soap_post(
    client: &reqwest::Client,
    base_url: &str,
    path: &str,
    service: &str,
    action: &str,
    args: &[(&str, &str)],
) -> reqwest::Response {
    let mut fields = String::new();
    for (name, value) in args {
        fields.push_str(&format!("<{name}>{}</{name}>", xml_escape(value)));
    }
    let body = format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
         <s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\">\
         <s:Body><u:{action} xmlns:u=\"{service}\">{fields}</u:{action}></s:Body></s:Envelope>"
    );
    let soap_action = format!("\"{service}#{action}\"");
    raw_soap_post(client, &format!("{base_url}{path}"), Some(&soap_action), &body).await
}

/// POST an arbitrary SOAP body with an optional `SOAPAction` header.
pub async fn raw_soap_post(
    client: &reqwest::Client,
    url: &str,
    soap_action: Option<&str>,
    body: &str,
) -> reqwest::Response {
    let mut request = client
        .post(url)
        .header("Content-Type", "text/xml; charset=\"utf-8\"")
        .body(body.to_string());
    if let Some(value) = soap_action {
        request = request.header("SOAPACTION", value);
    }
    request.send().await.expect("send SOAP request")
}

fn local_name(raw: &[u8]) -> String {
    let text = String::from_utf8_lossy(raw);
    text.rsplit(':').next().unwrap_or(&text).to_string()
}

/// Collect the text of every element whose local name equals `wanted`, in
/// document order. Entities are unescaped.
pub fn xml_texts(xml: &str, wanted: &str) -> Vec<String> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(false);
    reader.config_mut().expand_empty_elements = true;
    let mut stack: Vec<(String, String)> = Vec::new();
    let mut out = Vec::new();
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let name = local_name(e.name().as_ref());
                stack.push((name, String::new()));
            }
            Ok(Event::Text(e)) => {
                if let Some((_, text)) = stack.last_mut() {
                    if let Ok(value) = e.unescape() {
                        text.push_str(value.as_ref());
                    }
                }
            }
            Ok(Event::CData(e)) => {
                if let Some((_, text)) = stack.last_mut() {
                    text.push_str(&String::from_utf8_lossy(e.as_ref()));
                }
            }
            Ok(Event::End(_)) => {
                if let Some((name, text)) = stack.pop() {
                    if name == wanted {
                        out.push(text.trim().to_string());
                    }
                }
            }
            Ok(Event::Eof) => break,
            Err(err) => panic!("invalid XML in test helper: {err}\n{xml}"),
            _ => {}
        }
    }
    out
}

/// First text value for an element local name.
pub fn xml_text(xml: &str, wanted: &str) -> Option<String> {
    xml_texts(xml, wanted).into_iter().next()
}

/// Find a start tag (by local name) and return its attributes.
pub fn xml_attrs(xml: &str, wanted: &str) -> Vec<HashMap<String, String>> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    let mut out = Vec::new();
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => {
                if local_name(e.name().as_ref()) == wanted {
                    let mut map = HashMap::new();
                    for attr in e.attributes().with_checks(false).flatten() {
                        let key = String::from_utf8_lossy(attr.key.as_ref()).to_string();
                        let value = attr
                            .unescape_value()
                            .map(|v| v.to_string())
                            .unwrap_or_default();
                        map.insert(key, value);
                    }
                    out.push(map);
                }
            }
            Ok(Event::Eof) => break,
            Err(err) => panic!("invalid XML in test helper: {err}\n{xml}"),
            _ => {}
        }
    }
    out
}

/// Look up a SOAP output argument by name.
pub fn field<'a>(fields: &'a [(String, String)], name: &str) -> Option<&'a str> {
    fields
        .iter()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.as_str())
}

/// Read an HTTP response head (up to and including the blank line) from a
/// raw TCP stream without consuming the body.
pub async fn read_http_headers(stream: &mut TcpStream) -> String {
    let mut buf = Vec::with_capacity(512);
    let mut byte = [0u8; 1];
    loop {
        let n = stream.read(&mut byte).await.expect("read header byte");
        if n == 0 {
            break;
        }
        buf.push(byte[0]);
        if buf.ends_with(b"\r\n\r\n") {
            break;
        }
    }
    String::from_utf8_lossy(&buf).to_string()
}

/// A minimal HTTP server used to simulate UPnP devices (renderers, servers).
pub struct MockServer {
    pub addr: SocketAddr,
    pub base_url: String,
    cancel: CancellationToken,
    handle: Option<JoinHandle<()>>,
}

impl MockServer {
    /// Serve `router` on an already-bound listener (so the caller can embed the
    /// port in dynamically generated device descriptions).
    pub async fn start_with_listener(listener: tokio::net::TcpListener, router: Router) -> Self {
        let addr = listener.local_addr().expect("listener address");
        let cancel = CancellationToken::new();
        let token = cancel.clone();
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, router)
                .with_graceful_shutdown(async move {
                    token.cancelled().await;
                })
                .await;
        });
        Self {
            addr,
            base_url: format!("http://{addr}"),
            cancel,
            handle: Some(handle),
        }
    }

    pub async fn stop(mut self) {
        self.cancel.cancel();
        if let Some(handle) = self.handle.take() {
            let _ = tokio::time::timeout(Duration::from_secs(3), handle).await;
        }
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.cancel.cancel();
        if let Some(handle) = self.handle.take() {
            handle.abort();
        }
    }
}
