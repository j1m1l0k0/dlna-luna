//! DLNA control point: remote control of discovered MediaRenderers.
//!
//! All outbound control requests are validated before they are sent: the
//! control URL must be a literal LAN IP `http` URL on the same host as the
//! device description. Redirects are disabled and response sizes are capped.

use std::sync::Arc;
use std::time::Duration;

use quick_xml::events::Event;
use quick_xml::Reader;
use reqwest::redirect::Policy;
use reqwest::Client;
use url::Url;

use crate::core::events::TransportAction;
use crate::core::state::SharedState;
use crate::discovery::device_registry::{DeviceCapabilities, UpnpDevice};
use crate::dlna::content_directory::{
    direct_media_url, item_metadata_xml, ContentDirectoryContext,
};
use crate::dlna::xml::{escape_attr, escape_text, unescape};
use crate::network::connectivity::{resolve_device_url, same_host, validate_device_url};
use crate::utils::time::{format_seek_time, now_ms, parse_upnp_duration};

const AV_TRANSPORT_SERVICE: &str = "urn:schemas-upnp-org:service:AVTransport:1";
const RENDERING_CONTROL_SERVICE: &str = "urn:schemas-upnp-org:service:RenderingControl:1";
const MAX_RESPONSE_BYTES: usize = 256 * 1024;

/// Last known state of the selected renderer, displayed in the Streaming screen.
#[derive(Debug, Clone)]
pub struct PlaybackState {
    pub renderer_udn: Option<String>,
    pub renderer_name: String,
    pub capabilities: DeviceCapabilities,
    pub media_id: Option<i64>,
    pub media_title: String,
    pub media_url: String,
    pub transport_state: String,
    pub transport_status: String,
    /// Actions the renderer reports as valid right now
    /// (`GetCurrentTransportActions`). `None` when the device does not answer,
    /// in which case the static capabilities are used.
    pub transport_actions: Option<Vec<String>>,
    /// Position remembered when Pause had to be emulated with Stop.
    pub resume_position_ms: Option<u64>,
    pub position_ms: u64,
    pub duration_ms: u64,
    pub volume: Option<u8>,
    pub mute: Option<bool>,
    pub last_error: Option<String>,
    pub last_updated_ms: i64,
    pub connected: bool,
}

impl Default for PlaybackState {
    fn default() -> Self {
        Self {
            renderer_udn: None,
            renderer_name: String::new(),
            capabilities: DeviceCapabilities::default(),
            media_id: None,
            media_title: String::new(),
            media_url: String::new(),
            transport_state: "NO_MEDIA_PRESENT".into(),
            transport_status: String::new(),
            transport_actions: None,
            resume_position_ms: None,
            position_ms: 0,
            duration_ms: 0,
            volume: None,
            mute: None,
            last_error: None,
            last_updated_ms: 0,
            connected: false,
        }
    }
}

impl PlaybackState {
    pub fn has_renderer(&self) -> bool {
        self.renderer_udn.is_some()
    }

    pub fn is_playing(&self) -> bool {
        matches!(self.transport_state.as_str(), "PLAYING" | "TRANSITIONING")
    }

    pub fn is_paused(&self) -> bool {
        self.transport_state == "PAUSED_PLAYBACK"
    }

    pub fn is_stopped(&self) -> bool {
        matches!(self.transport_state.as_str(), "STOPPED" | "NO_MEDIA_PRESENT")
    }

    /// Whether the renderer accepts `action` right now. Without a reported
    /// action list every action advertised at discovery time is assumed.
    pub fn supports_action(&self, action: &str) -> bool {
        match &self.transport_actions {
            Some(actions) => actions.iter().any(|a| a.eq_ignore_ascii_case(action)),
            None => true,
        }
    }

    pub fn state_label(&self) -> &str {
        match self.transport_state.as_str() {
            "PLAYING" => "Playing",
            "PAUSED_PLAYBACK" => "Paused",
            "STOPPED" => "Stopped",
            "TRANSITIONING" => "Transitioning",
            "NO_MEDIA_PRESENT" => "No media",
            "" => "Unknown",
            other => other,
        }
    }
}

/// Normalize the transport state names renderers actually send. Several
/// devices use `PLAY`, `PAUSE` or `PAUSED` instead of the UPnP spellings.
pub fn normalize_transport_state(raw: &str) -> String {
    let upper = raw.trim().to_ascii_uppercase().replace('-', "_");
    match upper.as_str() {
        "PLAY" | "PLAYING" => "PLAYING".into(),
        "PAUSE" | "PAUSED" | "PAUSED_PLAYBACK" => "PAUSED_PLAYBACK".into(),
        "STOP" | "STOPPED" => "STOPPED".into(),
        "TRANSITIONING" => "TRANSITIONING".into(),
        "" | "NO_MEDIA" | "NO_MEDIA_PRESENT" => "NO_MEDIA_PRESENT".into(),
        other => other.to_string(),
    }
}

/// Split the `Actions` output of `GetCurrentTransportActions`
/// (e.g. `"Play,Stop,Pause"`) into normalized action names.
pub fn parse_transport_actions(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_ascii_uppercase())
        .collect()
}

/// Numeric UPnP error code embedded in a control error message.
fn upnp_error_code(err: &str) -> Option<u16> {
    let rest = err.split("UPnP error ").nth(1)?;
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().ok()
}

/// 701 Transition not available, 705 Transport is locked: worth a retry.
fn is_transient_transport_error(err: &str) -> bool {
    matches!(upnp_error_code(err), Some(701) | Some(705))
}

/// Faults that usually mean "this renderer cannot do that right now".
fn is_unsupported_transport_error(err: &str) -> bool {
    matches!(
        upnp_error_code(err),
        Some(401) | Some(501) | Some(602) | Some(701)
    )
}

/// Validated control endpoints of one renderer.
#[derive(Debug, Clone)]
pub struct RendererEndpoints {
    pub udn: String,
    pub name: String,
    pub av_service_type: String,
    pub av_control_url: Url,
    pub rc_service_type: Option<String>,
    pub rc_control_url: Option<Url>,
    pub capabilities: DeviceCapabilities,
}

fn validated_control_url(location: &Url, raw: &str) -> Result<Url, String> {
    let url = resolve_device_url(location, raw)?;
    validate_device_url(&url)?;
    if !same_host(location, &url) {
        return Err(format!(
            "Control URL {url} does not point at the discovered device host"
        ));
    }
    Ok(url)
}

/// Resolve and validate the AVTransport / RenderingControl endpoints of a device.
pub fn resolve_endpoints(device: &UpnpDevice) -> Result<RendererEndpoints, String> {
    let location = Url::parse(&device.location)
        .map_err(|e| format!("invalid device location URL: {e}"))?;
    validate_device_url(&location)?;

    let av = device
        .service("AVTransport")
        .ok_or_else(|| "This device does not advertise AVTransport".to_string())?;
    let av_control = av
        .control_url
        .as_deref()
        .ok_or_else(|| "AVTransport has no usable control URL".to_string())?;
    let av_control_url = validated_control_url(&location, av_control)?;
    let av_service_type = if av.service_type.trim().is_empty() {
        AV_TRANSPORT_SERVICE.to_string()
    } else {
        av.service_type.clone()
    };

    let mut rc_service_type = None;
    let mut rc_control_url = None;
    if let Some(rc) = device.service("RenderingControl") {
        if let Some(control) = rc.control_url.as_deref() {
            if let Ok(url) = validated_control_url(&location, control) {
                rc_service_type = Some(if rc.service_type.trim().is_empty() {
                    RENDERING_CONTROL_SERVICE.to_string()
                } else {
                    rc.service_type.clone()
                });
                rc_control_url = Some(url);
            }
        }
    }

    let has_rc = rc_control_url.is_some();
    let capabilities = DeviceCapabilities {
        av_transport: true,
        rendering_control: has_rc,
        connection_manager: device.capabilities.connection_manager,
        content_directory: device.capabilities.content_directory,
        media_receiver_registrar: device.capabilities.media_receiver_registrar,
        transport_control: true,
        seek: true,
        pause: true,
        volume: has_rc && device.capabilities.volume,
        mute: has_rc && device.capabilities.mute,
    };

    Ok(RendererEndpoints {
        udn: device.udn.clone(),
        name: device.display_name(),
        av_service_type,
        av_control_url,
        rc_service_type,
        rc_control_url,
        capabilities,
    })
}

/// HTTP client for SOAP control requests.
pub struct ControlPointClient {
    client: Client,
}

impl ControlPointClient {
    pub fn new() -> Result<Self, String> {
        let client = Client::builder()
            .timeout(Duration::from_secs(8))
            .connect_timeout(Duration::from_secs(3))
            .redirect(Policy::none())
            .pool_max_idle_per_host(2)
            .user_agent(format!(
                "Windows/10.0 UPnP/1.0 {}/{}",
                crate::PRODUCT_NAME,
                crate::VERSION
            ))
            .build()
            .map_err(|e| format!("HTTP client: {e}"))?;
        Ok(Self { client })
    }

    /// Send one SOAP action and return the output arguments.
    pub async fn call(
        &self,
        url: &Url,
        service_type: &str,
        action: &str,
        args: &[(&str, &str)],
    ) -> Result<Vec<(String, String)>, String> {
        validate_device_url(url)?;
        let mut fields = String::new();
        for (name, value) in args {
            fields.push_str(&format!(
                "<{name}>{}</{name}>",
                escape_text(value)
            ));
        }
        let body = format!(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?>\r\n\
             <s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\">\
             <s:Body><u:{action} xmlns:u=\"{service}\">{fields}</u:{action}></s:Body></s:Envelope>",
            service = escape_attr(service_type),
        );
        let soap_action = format!("\"{service_type}#{action}\"");
        let response = self
            .client
            .post(url.clone())
            .header("Content-Type", "text/xml; charset=\"utf-8\"")
            .header("SOAPACTION", soap_action)
            .body(body)
            .send()
            .await
            .map_err(|e| format!("request failed: {e}"))?;
        let status = response.status();
        if let Some(len) = response.content_length() {
            if len as usize > MAX_RESPONSE_BYTES {
                return Err(format!("response too large ({len} bytes)"));
            }
        }
        let bytes = response
            .bytes()
            .await
            .map_err(|e| format!("reading response failed: {e}"))?;
        if bytes.len() > MAX_RESPONSE_BYTES {
            return Err("response exceeds size limit".into());
        }
        let text = String::from_utf8_lossy(&bytes);
        let parsed = parse_soap_response(&text);
        match parsed {
            Ok(args) if status.is_success() => Ok(args),
            Ok(_) => Err(format!("device returned HTTP {status}")),
            // A UPnP fault is meaningful regardless of the HTTP status (faults
            // normally arrive with HTTP 500).
            Err(err) if err.starts_with("UPnP error") || err.starts_with("SOAP fault") => Err(err),
            // Anything else on a non-success status (redirects, error pages)
            // is reported with the HTTP status first.
            Err(err) if !status.is_success() => {
                Err(format!("device returned HTTP {status}: {err}"))
            }
            Err(err) => Err(err),
        }
    }
}

fn local_name(raw: &[u8]) -> String {
    let text = String::from_utf8_lossy(raw);
    text.rsplit(':').next().unwrap_or(&text).to_string()
}

/// Parse a SOAP response, extracting output arguments or the UPnP fault.
pub fn parse_soap_response(xml: &str) -> Result<Vec<(String, String)>, String> {
    if xml.len() > MAX_RESPONSE_BYTES {
        return Err("SOAP response too large".into());
    }
    if !xml.trim_start().starts_with('<') {
        return Err("malformed SOAP response: not XML".into());
    }
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(false);
    reader.config_mut().expand_empty_elements = true;
    reader.config_mut().check_end_names = true;

    let mut depth = 0usize;
    let mut in_fault = false;
    let mut saw_envelope = false;
    let mut saw_body = false;
    // Stack of currently open elements. Only leaf elements (no child elements)
    // inside the SOAP body (depth >= 4) are recorded as fields, so nested
    // `<detail><UPnPError><errorCode>…` payloads are captured alongside flat
    // output arguments while structural elements (`Envelope`, `Body`, the
    // action response wrapper) never leak into the argument list.
    let mut stack: Vec<(String, String, bool)> = Vec::new();
    let mut fields: Vec<(String, String)> = Vec::new();
    let mut events = 0usize;
    loop {
        events += 1;
        if events > 50_000 {
            return Err("SOAP response has too many XML events".into());
        }
        let event = reader
            .read_event()
            .map_err(|e| format!("malformed SOAP response: {e}"))?;
        match event {
            Event::Start(e) => {
                depth += 1;
                if depth > 32 {
                    return Err("SOAP response nesting is too deep".into());
                }
                let name = local_name(e.name().as_ref());
                if depth == 1 && name == "Envelope" {
                    saw_envelope = true;
                }
                if depth == 2 && name == "Body" {
                    saw_body = true;
                }
                if depth == 3 {
                    in_fault = name == "Fault";
                }
                if let Some(parent) = stack.last_mut() {
                    parent.2 = true;
                }
                stack.push((name, String::new(), false));
            }
            Event::Text(e) => {
                if let Some((_, text, _)) = stack.last_mut() {
                    if text.len() < 64 * 1024 {
                        let raw = String::from_utf8_lossy(e.as_ref());
                        text.push_str(&unescape(&raw));
                    }
                }
            }
            Event::CData(e) => {
                if let Some((_, text, _)) = stack.last_mut() {
                    if text.len() < 64 * 1024 {
                        text.push_str(&String::from_utf8_lossy(e.as_ref()));
                    }
                }
            }
            Event::End(_) => {
                if let Some((name, text, has_child)) = stack.pop() {
                    if !has_child && depth >= 4 {
                        fields.push((name, text.trim().to_string()));
                    }
                }
                depth = depth.saturating_sub(1);
            }
            Event::DocType(_) => return Err("DOCTYPE not allowed in SOAP response".into()),
            Event::Eof => {
                if depth != 0 {
                    return Err("malformed SOAP response: unexpected end of document".into());
                }
                break;
            }
            _ => {}
        }
    }

    if !saw_envelope || !saw_body {
        return Err("malformed SOAP response: missing Envelope or Body".into());
    }
    if in_fault {
        let code = fields
            .iter()
            .find(|(k, _)| k == "errorCode")
            .map(|(_, v)| v.clone());
        let description = fields
            .iter()
            .find(|(k, _)| k == "errorDescription")
            .map(|(_, v)| v.clone())
            .or_else(|| {
                fields
                    .iter()
                    .find(|(k, _)| k == "faultstring")
                    .map(|(_, v)| v.clone())
            });
        return Err(match (code, description) {
            (Some(code), Some(desc)) => format!("UPnP error {code}: {desc}"),
            (Some(code), None) => format!("UPnP error {code}"),
            (None, Some(desc)) => format!("SOAP fault: {desc}"),
            (None, None) => "SOAP fault".to_string(),
        });
    }
    // An action without output arguments yields an empty list; that is valid.
    Ok(fields)
}

fn field<'a>(fields: &'a [(String, String)], name: &str) -> Option<&'a str> {
    fields
        .iter()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.as_str())
}

/// Look up the currently selected renderer and its validated endpoints.
pub fn current_endpoints(shared: &Arc<SharedState>) -> Result<(UpnpDevice, RendererEndpoints), String> {
    let udn = shared
        .playback
        .read()
        .renderer_udn
        .clone()
        .ok_or_else(|| "No renderer selected".to_string())?;
    let device = shared
        .devices
        .read()
        .find_by_udn(&udn)
        .cloned()
        .ok_or_else(|| "The selected renderer is no longer in the device list".to_string())?;
    let endpoints = resolve_endpoints(&device)?;
    Ok((device, endpoints))
}

/// Store an error for display in the Streaming screen.
pub fn report_error(shared: &Arc<SharedState>, message: impl Into<String>) {
    let message = message.into();
    let mut playback = shared.playback.write();
    playback.last_error = Some(message);
    playback.last_updated_ms = now_ms();
    drop(playback);
    shared.bump_ui();
}

/// Select a renderer (or clear the selection with `None`).
pub fn select_renderer(shared: &Arc<SharedState>, udn: Option<String>) -> Result<(), String> {
    match udn {
        None => {
            *shared.playback.write() = PlaybackState::default();
            shared.bump_ui();
            Ok(())
        }
        Some(udn) => {
            let device = shared
                .devices
                .read()
                .find_by_udn(&udn)
                .cloned()
                .ok_or_else(|| "Renderer is not in the discovered device list".to_string())?;
            let endpoints = resolve_endpoints(&device)?;
            let mut playback = shared.playback.write();
            *playback = PlaybackState {
                renderer_udn: Some(device.udn.clone()),
                renderer_name: device.display_name(),
                capabilities: endpoints.capabilities,
                transport_state: "NO_MEDIA_PRESENT".into(),
                connected: true,
                last_updated_ms: now_ms(),
                ..PlaybackState::default()
            };
            drop(playback);
            shared.bump_ui();
            Ok(())
        }
    }
}

/// Refresh transport/position/volume state from the selected renderer.
pub async fn refresh_renderer(client: &ControlPointClient, shared: &Arc<SharedState>) {
    let Ok((_device, endpoints)) = current_endpoints(shared) else {
        let mut playback = shared.playback.write();
        if playback.renderer_udn.is_some() {
            playback.connected = false;
            playback.last_error = Some("Selected renderer is no longer available".into());
            shared.bump_ui();
        }
        return;
    };

    let mut errors: Vec<String> = Vec::new();
    let mut transport_state: Option<String> = None;
    let mut transport_status: Option<String> = None;
    let mut transport_actions: Option<Vec<String>> = None;
    let mut position_ms: Option<u64> = None;
    let mut duration_ms: Option<u64> = None;
    let mut volume: Option<u8> = None;
    let mut mute: Option<bool> = None;

    match client
        .call(
            &endpoints.av_control_url,
            &endpoints.av_service_type,
            "GetTransportInfo",
            &[("InstanceID", "0")],
        )
        .await
    {
        Ok(fields) => {
            transport_state = field(&fields, "CurrentTransportState").map(str::to_string);
            transport_status = field(&fields, "CurrentTransportStatus").map(str::to_string);
        }
        Err(err) => errors.push(format!("GetTransportInfo: {err}")),
    }

    if transport_state.is_some() {
        // Optional action: report which transport commands the renderer
        // accepts in its current state. Faults are ignored on purpose.
        if let Ok(fields) = client
            .call(
                &endpoints.av_control_url,
                &endpoints.av_service_type,
                "GetCurrentTransportActions",
                &[("InstanceID", "0")],
            )
            .await
        {
            let actions = field(&fields, "Actions")
                .map(parse_transport_actions)
                .unwrap_or_default();
            if !actions.is_empty() {
                transport_actions = Some(actions);
            }
        }
        match client
            .call(
                &endpoints.av_control_url,
                &endpoints.av_service_type,
                "GetPositionInfo",
                &[("InstanceID", "0")],
            )
            .await
        {
            Ok(fields) => {
                position_ms = field(&fields, "RelTime")
                    .and_then(parse_upnp_duration)
                    .or_else(|| field(&fields, "AbsTime").and_then(parse_upnp_duration));
                duration_ms = field(&fields, "TrackDuration").and_then(parse_upnp_duration);
            }
            Err(err) => errors.push(format!("GetPositionInfo: {err}")),
        }
    }

    if let Some(rc_url) = endpoints.rc_control_url.as_ref() {
        let rc_type = endpoints
            .rc_service_type
            .as_deref()
            .unwrap_or(RENDERING_CONTROL_SERVICE);
        if endpoints.capabilities.volume {
            match client
                .call(
                    rc_url,
                    rc_type,
                    "GetVolume",
                    &[("InstanceID", "0"), ("Channel", "Master")],
                )
                .await
            {
                Ok(fields) => {
                    volume = field(&fields, "CurrentVolume").and_then(|v| v.trim().parse::<u8>().ok());
                }
                Err(err) => errors.push(format!("GetVolume: {err}")),
            }
        }
        if endpoints.capabilities.mute {
            match client
                .call(
                    rc_url,
                    rc_type,
                    "GetMute",
                    &[("InstanceID", "0"), ("Channel", "Master")],
                )
                .await
            {
                Ok(fields) => {
                    mute = field(&fields, "CurrentMute").map(|v| v.trim() == "1" || v.eq_ignore_ascii_case("true"));
                }
                Err(err) => errors.push(format!("GetMute: {err}")),
            }
        }
    }

    let mut playback = shared.playback.write();
    if playback.renderer_udn.as_deref() != Some(endpoints.udn.as_str()) {
        return;
    }
    if let Some(state) = transport_state {
        playback.transport_state = normalize_transport_state(&state);
        playback.connected = true;
    } else {
        playback.connected = false;
    }
    playback.transport_actions = transport_actions;
    if let Some(status) = transport_status {
        playback.transport_status = status;
    }
    if let Some(pos) = position_ms {
        playback.position_ms = pos;
    }
    if let Some(dur) = duration_ms {
        if dur > 0 {
            playback.duration_ms = dur;
        }
    }
    if let Some(v) = volume {
        playback.volume = Some(v.min(100));
    }
    if let Some(m) = mute {
        playback.mute = Some(m);
    }
    playback.last_error = if errors.is_empty() {
        None
    } else {
        Some(errors.join("; "))
    };
    playback.last_updated_ms = now_ms();
    drop(playback);
    shared.bump_ui();
}

/// Push a library item to a renderer: SetAVTransportURI followed by Play.
pub async fn play_media(
    client: &ControlPointClient,
    shared: &Arc<SharedState>,
    renderer_udn: &str,
    media_id: i64,
) -> Result<(), String> {
    let device = shared
        .devices
        .read()
        .find_by_udn(renderer_udn)
        .cloned()
        .ok_or_else(|| "Renderer is not in the discovered device list".to_string())?;
    let endpoints = resolve_endpoints(&device)?;

    let snapshot = shared.media_snapshot();
    let item = snapshot
        .item_by_id(media_id)
        .cloned()
        .ok_or_else(|| "Media item is no longer in the library".to_string())?;

    let server = shared.server_snapshot();
    if !server.running {
        return Err("Start the media server before sending media to a renderer".into());
    }
    let base_url = server
        .endpoint()
        .ok_or_else(|| "No LAN address is available for media URLs".to_string())?;
    let config = shared.config_snapshot();
    let ctx = ContentDirectoryContext::new(
        &snapshot,
        &base_url,
        &config.server.friendly_name,
        config.streaming.transcoding_enabled,
    );
    let media_url = direct_media_url(&base_url, &item);
    let metadata = item_metadata_xml(&ctx, &item);

    // Strict renderers refuse a new URI while something is playing, so stop
    // first when the last known state says playback is active. Faults are
    // ignored: many devices return 701 when there is nothing to stop.
    let transport_active = !shared.playback.read().is_stopped();
    if transport_active {
        let _ = call_transport(client, &endpoints, "Stop", &[("InstanceID", "0")], 2).await;
    }

    client
        .call(
            &endpoints.av_control_url,
            &endpoints.av_service_type,
            "SetAVTransportURI",
            &[
                ("InstanceID", "0"),
                ("CurrentURI", media_url.as_str()),
                ("CurrentURIMetaData", metadata.as_str()),
            ],
        )
        .await
        .map_err(|e| format!("SetAVTransportURI failed: {e}"))?;
    play_transport(client, &endpoints)
        .await
        .map_err(|e| format!("Play failed: {e}"))?;

    {
        let mut playback = shared.playback.write();
        playback.renderer_udn = Some(device.udn.clone());
        playback.renderer_name = device.display_name();
        playback.capabilities = endpoints.capabilities;
        playback.media_id = Some(item.id);
        playback.media_title = item.title.clone();
        playback.media_url = media_url;
        playback.transport_state = "PLAYING".into();
        playback.resume_position_ms = None;
        playback.position_ms = 0;
        playback.duration_ms = item.duration_ms.unwrap_or(0);
        playback.last_error = None;
        playback.connected = true;
        playback.last_updated_ms = now_ms();
    }
    shared.bump_ui();

    tracing::info!(
        target: "dlna_luna::control",
        "Sent '{}' to {}",
        item.title,
        endpoints.name
    );
    refresh_renderer(client, shared).await;
    Ok(())
}

/// SOAP call to AVTransport, retrying transient "transition" faults.
async fn call_transport(
    client: &ControlPointClient,
    endpoints: &RendererEndpoints,
    action: &str,
    args: &[(&str, &str)],
    attempts: u32,
) -> Result<Vec<(String, String)>, String> {
    let attempts = attempts.max(1);
    let mut last = String::new();
    for attempt in 0..attempts {
        match client
            .call(
                &endpoints.av_control_url,
                &endpoints.av_service_type,
                action,
                args,
            )
            .await
        {
            Ok(fields) => return Ok(fields),
            Err(err) => {
                if attempt + 1 == attempts || !is_transient_transport_error(&err) {
                    return Err(err);
                }
                last = err;
                // Renderers often need a moment to leave TRANSITIONING.
                tokio::time::sleep(Duration::from_millis(400 * u64::from(attempt + 1))).await;
            }
        }
    }
    Err(last)
}

/// `Play` with the optional `Speed` argument. Strict devices that reject it
/// with 402 Invalid Args are retried without it.
async fn play_transport(
    client: &ControlPointClient,
    endpoints: &RendererEndpoints,
) -> Result<(), String> {
    match call_transport(
        client,
        endpoints,
        "Play",
        &[("InstanceID", "0"), ("Speed", "1")],
        3,
    )
    .await
    {
        Ok(_) => Ok(()),
        Err(err) if upnp_error_code(&err) == Some(402) => {
            call_transport(client, endpoints, "Play", &[("InstanceID", "0")], 3)
                .await
                .map(|_| ())
        }
        Err(err) => Err(err),
    }
}

/// Send Play, Pause or Stop to the selected renderer.
///
/// Renderer models differ widely: some need retries while transitioning, some
/// do not implement Pause at all and some return faults for commands that are
/// already in effect. This function hides those differences:
/// - transient 701/705 faults are retried;
/// - Play retries without the optional `Speed` argument on 402;
/// - faults for commands already in effect are treated as success;
/// - an unsupported Pause falls back to Stop, remembering the position so the
///   next Play seeks back to it.
pub async fn send_transport(
    client: &ControlPointClient,
    shared: &Arc<SharedState>,
    action: TransportAction,
) -> Result<(), String> {
    let (_device, endpoints) = current_endpoints(shared)?;
    let before = shared.playback.read().clone();
    match action {
        TransportAction::Play => {
            if let Err(err) = play_transport(client, &endpoints).await {
                if !before.is_playing() || upnp_error_code(&err).is_none() {
                    return Err(format!("Play failed: {err}"));
                }
                tracing::debug!(
                    target: "dlna_luna::control",
                    "Play fault tolerated, renderer is already playing: {}",
                    err
                );
            }
            // Restore the position remembered by an emulated pause.
            if let Some(resume) = before.resume_position_ms {
                if endpoints.capabilities.seek {
                    let target = format_seek_time(resume as f64 / 1000.0);
                    if let Err(err) = client
                        .call(
                            &endpoints.av_control_url,
                            &endpoints.av_service_type,
                            "Seek",
                            &[
                                ("InstanceID", "0"),
                                ("Unit", "REL_TIME"),
                                ("Target", target.as_str()),
                            ],
                        )
                        .await
                    {
                        tracing::warn!(
                            target: "dlna_luna::control",
                            "Playback resumed but the paused position could not be restored: {}",
                            err
                        );
                    }
                }
                shared.playback.write().resume_position_ms = None;
            }
        }
        TransportAction::Pause => {
            match call_transport(client, &endpoints, "Pause", &[("InstanceID", "0")], 2).await {
                Ok(_) => {}
                Err(err) if before.is_paused() => {
                    tracing::debug!(
                        target: "dlna_luna::control",
                        "Pause fault tolerated, renderer is already paused: {}",
                        err
                    );
                }
                Err(err) if is_unsupported_transport_error(&err) => {
                    // Emulate pause: remember the position and stop instead.
                    let position = before.position_ms;
                    call_transport(client, &endpoints, "Stop", &[("InstanceID", "0")], 2)
                        .await
                        .map_err(|stop_err| {
                            format!("Pause failed ({err}) and Stop failed: {stop_err}")
                        })?;
                    shared.playback.write().resume_position_ms = Some(position);
                    tracing::info!(
                        target: "dlna_luna::control",
                        "{} does not support Pause; stopped at {} ms instead",
                        endpoints.name,
                        position
                    );
                }
                Err(err) => return Err(format!("Pause failed: {err}")),
            }
        }
        TransportAction::Stop => {
            if let Err(err) =
                call_transport(client, &endpoints, "Stop", &[("InstanceID", "0")], 2).await
            {
                if !before.is_stopped() || upnp_error_code(&err).is_none() {
                    return Err(format!("Stop failed: {err}"));
                }
                tracing::debug!(
                    target: "dlna_luna::control",
                    "Stop fault tolerated, renderer is already stopped: {}",
                    err
                );
            }
            shared.playback.write().resume_position_ms = None;
        }
    }
    refresh_renderer(client, shared).await;
    Ok(())
}

/// Seek the selected renderer to an absolute position in seconds.
pub async fn seek(
    client: &ControlPointClient,
    shared: &Arc<SharedState>,
    seconds: f64,
) -> Result<(), String> {
    if !seconds.is_finite() || seconds < 0.0 {
        return Err("Seek position must be a non-negative number of seconds".into());
    }
    let (_device, endpoints) = current_endpoints(shared)?;
    let target = format_seek_time(seconds);
    client
        .call(
            &endpoints.av_control_url,
            &endpoints.av_service_type,
            "Seek",
            &[
                ("InstanceID", "0"),
                ("Unit", "REL_TIME"),
                ("Target", target.as_str()),
            ],
        )
        .await
        .map_err(|e| format!("Seek failed: {e}"))?;
    refresh_renderer(client, shared).await;
    Ok(())
}

/// Set the selected renderer's master volume (0-100).
pub async fn set_volume(
    client: &ControlPointClient,
    shared: &Arc<SharedState>,
    volume: u8,
) -> Result<(), String> {
    let (_device, endpoints) = current_endpoints(shared)?;
    let rc_url = endpoints
        .rc_control_url
        .as_ref()
        .ok_or_else(|| "This renderer does not support volume control".to_string())?;
    let rc_type = endpoints
        .rc_service_type
        .as_deref()
        .unwrap_or(RENDERING_CONTROL_SERVICE);
    let volume = volume.min(100);
    let value = volume.to_string();
    client
        .call(
            rc_url,
            rc_type,
            "SetVolume",
            &[
                ("InstanceID", "0"),
                ("Channel", "Master"),
                ("DesiredVolume", value.as_str()),
            ],
        )
        .await
        .map_err(|e| format!("SetVolume failed: {e}"))?;
    let mut playback = shared.playback.write();
    playback.volume = Some(volume);
    playback.last_error = None;
    drop(playback);
    shared.bump_ui();
    Ok(())
}

/// Mute or unmute the selected renderer.
pub async fn set_mute(
    client: &ControlPointClient,
    shared: &Arc<SharedState>,
    mute: bool,
) -> Result<(), String> {
    let (_device, endpoints) = current_endpoints(shared)?;
    let rc_url = endpoints
        .rc_control_url
        .as_ref()
        .ok_or_else(|| "This renderer does not support mute control".to_string())?;
    let rc_type = endpoints
        .rc_service_type
        .as_deref()
        .unwrap_or(RENDERING_CONTROL_SERVICE);
    client
        .call(
            rc_url,
            rc_type,
            "SetMute",
            &[
                ("InstanceID", "0"),
                ("Channel", "Master"),
                ("DesiredMute", if mute { "1" } else { "0" }),
            ],
        )
        .await
        .map_err(|e| format!("SetMute failed: {e}"))?;
    let mut playback = shared.playback.write();
    playback.mute = Some(mute);
    playback.last_error = None;
    drop(playback);
    shared.bump_ui();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_soap_action_response() {
        let xml = r#"<?xml version="1.0"?><s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><u:GetTransportInfoResponse xmlns:u="urn:schemas-upnp-org:service:AVTransport:1"><CurrentTransportState>PLAYING</CurrentTransportState><CurrentTransportStatus>OK</CurrentTransportStatus><CurrentSpeed>1</CurrentSpeed></u:GetTransportInfoResponse></s:Body></s:Envelope>"#;
        let fields = parse_soap_response(xml).unwrap();
        assert_eq!(field(&fields, "CurrentTransportState"), Some("PLAYING"));
        assert_eq!(field(&fields, "CurrentSpeed"), Some("1"));
    }

    #[test]
    fn parses_upnp_fault() {
        let xml = r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><s:Fault><faultcode>s:Client</faultcode><faultstring>UPnPError</faultstring><detail><UPnPError xmlns="urn:schemas-upnp-org:control-1-0"><errorCode>701</errorCode><errorDescription>Transition not available</errorDescription></UPnPError></detail></s:Fault></s:Body></s:Envelope>"#;
        let err = parse_soap_response(xml).unwrap_err();
        assert!(err.contains("701"));
        assert!(err.contains("Transition not available"));
    }

    #[test]
    fn playback_state_labels() {
        let mut state = PlaybackState::default();
        assert!(state.is_stopped());
        assert!(!state.has_renderer());
        state.transport_state = "PLAYING".into();
        assert!(state.is_playing());
        assert_eq!(state.state_label(), "Playing");
        state.transport_state = "PAUSED_PLAYBACK".into();
        assert!(state.is_paused());
    }

    #[test]
    fn transport_state_names_are_normalized() {
        for (raw, expected) in [
            ("PLAYING", "PLAYING"),
            (" play ", "PLAYING"),
            ("PAUSE", "PAUSED_PLAYBACK"),
            ("Paused", "PAUSED_PLAYBACK"),
            ("PAUSED_PLAYBACK", "PAUSED_PLAYBACK"),
            ("STOP", "STOPPED"),
            ("stopped", "STOPPED"),
            ("TRANSITIONING", "TRANSITIONING"),
            ("NO_MEDIA", "NO_MEDIA_PRESENT"),
            ("", "NO_MEDIA_PRESENT"),
            ("PAUSED-RECORDING", "PAUSED_RECORDING"),
            ("CUSTOM", "CUSTOM"),
        ] {
            assert_eq!(normalize_transport_state(raw), expected, "{raw}");
        }
    }

    #[test]
    fn transport_actions_are_parsed_and_gate_controls() {
        assert_eq!(
            parse_transport_actions("Play, Stop ,Pause,Seek,,"),
            vec!["PLAY", "STOP", "PAUSE", "SEEK"]
        );
        assert!(parse_transport_actions("  ").is_empty());

        let mut state = PlaybackState::default();
        assert!(state.supports_action("Play"), "unknown list allows everything");
        state.transport_actions = Some(vec!["PLAY".into(), "STOP".into()]);
        assert!(state.supports_action("play"));
        assert!(state.supports_action("Stop"));
        assert!(!state.supports_action("Pause"));
    }

    #[test]
    fn upnp_error_codes_classify_transport_faults() {
        assert_eq!(upnp_error_code("UPnP error 701: Transition not available"), Some(701));
        assert_eq!(upnp_error_code("UPnP error 402: Invalid Args"), Some(402));
        assert_eq!(upnp_error_code("request failed: timeout"), None);
        assert!(is_transient_transport_error("UPnP error 701: Transition not available"));
        assert!(is_transient_transport_error("UPnP error 705: Transport is locked"));
        assert!(!is_transient_transport_error("UPnP error 402: Invalid Args"));
        assert!(is_unsupported_transport_error("UPnP error 602: Optional Action Not Implemented"));
        assert!(is_unsupported_transport_error("UPnP error 401: Invalid Action"));
        assert!(!is_unsupported_transport_error("UPnP error 714: Illegal MIME-type"));
    }

    #[test]
    fn endpoint_resolution_requires_valid_lan_control_url() {
        let mut device = UpnpDevice {
            udn: "uuid:test".into(),
            device_type: "urn:schemas-upnp-org:device:MediaRenderer:1".into(),
            friendly_name: "Test".into(),
            manufacturer: "T".into(),
            manufacturer_url: None,
            model_name: "M".into(),
            model_number: "1".into(),
            model_description: String::new(),
            serial_number: None,
            location: "http://192.168.1.20:1400/desc.xml".into(),
            address: "192.168.1.20".into(),
            port: 1400,
            hostname: None,
            server: String::new(),
            services: vec![crate::discovery::device_registry::DeviceService {
                service_type: "urn:schemas-upnp-org:service:AVTransport:1".into(),
                service_id: "urn:upnp-org:serviceId:AVTransport".into(),
                control_url: Some("http://192.168.1.20:1400/AVTransport/control".into()),
                event_sub_url: None,
                scpd_url: None,
            }],
            capabilities: DeviceCapabilities::default(),
            last_seen_ms: 0,
            first_seen_ms: 0,
            expires_at_ms: i64::MAX,
            online: true,
            boot_id: None,
            icon_url: None,
        };
        let endpoints = resolve_endpoints(&device).unwrap();
        assert_eq!(endpoints.av_control_url.as_str(), "http://192.168.1.20:1400/AVTransport/control");
        assert!(endpoints.capabilities.transport_control);
        assert!(!endpoints.capabilities.volume);

        device.services[0].control_url = Some("http://192.168.1.99:1400/ctl".into());
        assert!(resolve_endpoints(&device).is_err());
        device.services[0].control_url = Some("http://example.com/ctl".into());
        assert!(resolve_endpoints(&device).is_err());
        device.services.clear();
        assert!(resolve_endpoints(&device).is_err());
    }
}
