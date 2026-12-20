//! Automatic provisioning of FFmpeg and FFprobe.
//!
//! When the tools cannot be found (neither at the configured path nor on
//! `PATH`) the official static builds are downloaded from a fixed HTTPS
//! location and unpacked into `<data_dir>/bin`. That directory is prepended to
//! `PATH` early during startup, so the default command names (`ffmpeg`,
//! `ffprobe`) resolve as soon as the files exist.
//!
//! Security notes:
//! - only HTTPS downloads (plain HTTP is accepted solely for loopback hosts,
//!   which the tests use) and redirects are never followed;
//! - archive members are matched by their base name and written to fixed
//!   destination names, so archive paths cannot escape the tool directory;
//! - downloads are capped in size, streamed to disk (never fully buffered in
//!   memory), hashed with SHA-256 for the log and removed afterwards;
//! - nothing from the archive is executed during installation.

use std::io::Read;
#[cfg(unix)]
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use reqwest::Client;
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use url::{Host, Url};

use crate::core::config::StreamingConfig;
use crate::utils::validation::command_exists;

/// Maximum accepted archive size (compressed). Official builds are far below
/// this; the cap protects against a hostile or misconfigured server.
const MAX_ARCHIVE_BYTES: u64 = 1_500 * 1024 * 1024;
/// Maximum size of a single extracted executable.
const MAX_TOOL_BYTES: u64 = 512 * 1024 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
const USER_AGENT: &str = concat!("DLNALuna/", env!("CARGO_PKG_VERSION"));
const DOWNLOAD_PART_NAME: &str = ".ffmpeg-download.part";

/// Tools extracted from the archive, in report order.
const TOOL_NAMES: [&str; 2] = ["ffmpeg", "ffprobe"];

/// Where the FFmpeg archive comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolSource {
    pub url: String,
}

/// Result of [`ensure_ffmpeg_tools`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallOutcome {
    /// The tools were already usable (tool directory or configured path).
    AlreadyAvailable,
    /// The archive was unpacked into the tool directory.
    Installed { ffmpeg: PathBuf, ffprobe: PathBuf },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tool {
    Ffmpeg,
    Ffprobe,
}

impl Tool {
    fn index(self) -> usize {
        match self {
            Tool::Ffmpeg => 0,
            Tool::Ffprobe => 1,
        }
    }
}

fn tool_file_name(tool: Tool) -> &'static str {
    match (tool, cfg!(windows)) {
        (Tool::Ffmpeg, true) => "ffmpeg.exe",
        (Tool::Ffmpeg, false) => "ffmpeg",
        (Tool::Ffprobe, true) => "ffprobe.exe",
        (Tool::Ffprobe, false) => "ffprobe",
    }
}

/// Final path of an installed tool inside the tool directory.
pub fn tool_path(bin_dir: &Path, tool: &str) -> PathBuf {
    let base = tool.trim().trim_end_matches(".exe");
    bin_dir.join(if cfg!(windows) {
        format!("{base}.exe")
    } else {
        base.to_string()
    })
}

/// Prepend the tool directory to `PATH` so bare command names resolve.
///
/// Called once during startup, before worker threads and the GUI exist.
pub fn register_tool_dir(bin_dir: &Path) {
    let current = std::env::var_os("PATH").unwrap_or_default();
    if std::env::split_paths(&current).any(|entry| paths_equal(&entry, bin_dir)) {
        return;
    }
    let entries = std::iter::once(bin_dir.to_path_buf()).chain(std::env::split_paths(&current));
    if let Ok(joined) = std::env::join_paths(entries) {
        // SAFETY: this runs on the main thread before any worker thread is
        // spawned, so no concurrent environment access can race with it.
        std::env::set_var("PATH", joined);
    }
}

fn paths_equal(a: &Path, b: &Path) -> bool {
    #[cfg(windows)]
    {
        a.to_string_lossy().eq_ignore_ascii_case(&b.to_string_lossy())
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

/// Official static build for this platform.
pub fn platform_source() -> Result<ToolSource, String> {
    if cfg!(windows) {
        Ok(ToolSource {
            url: "https://www.gyan.dev/ffmpeg/builds/ffmpeg-release-essentials.zip".to_string(),
        })
    } else if cfg!(target_os = "linux") {
        let arch = if cfg!(target_arch = "x86_64") {
            "amd64"
        } else if cfg!(target_arch = "aarch64") {
            "arm64"
        } else if cfg!(target_arch = "arm") {
            "armhf"
        } else {
            return Err(format!(
                "Automatic FFmpeg download is not supported on {}; install FFmpeg manually.",
                std::env::consts::ARCH
            ));
        };
        Ok(ToolSource {
            url: format!(
                "https://johnvansickle.com/ffmpeg/releases/ffmpeg-release-{arch}-static.tar.xz"
            ),
        })
    } else {
        Err("Automatic FFmpeg download is not supported on this platform; install FFmpeg manually."
            .to_string())
    }
}

/// Make sure FFmpeg and FFprobe are available, downloading them into
/// `bin_dir` when necessary.
pub async fn ensure_ffmpeg_tools(
    config: &StreamingConfig,
    bin_dir: &Path,
) -> Result<InstallOutcome, String> {
    ensure_with_source(config, bin_dir, platform_source).await
}

async fn ensure_with_source(
    config: &StreamingConfig,
    bin_dir: &Path,
    source: impl FnOnce() -> Result<ToolSource, String>,
) -> Result<InstallOutcome, String> {
    if tool_path(bin_dir, "ffmpeg").is_file() && tool_path(bin_dir, "ffprobe").is_file() {
        tracing::debug!(
            target: "dlna_luna::streaming",
            "FFmpeg/FFprobe already present in {}",
            bin_dir.display()
        );
        return Ok(InstallOutcome::AlreadyAvailable);
    }
    if command_exists(&config.ffmpeg_path) && command_exists(&config.ffprobe_path) {
        return Ok(InstallOutcome::AlreadyAvailable);
    }
    if !config.auto_download_ffmpeg {
        return Err(
            "FFmpeg/FFprobe were not found and automatic download is disabled in the settings"
                .to_string(),
        );
    }
    let source = source()?;
    tracing::info!(
        target: "dlna_luna::streaming",
        "FFmpeg/FFprobe not found; downloading from {}",
        source.url
    );
    install_tools(&source, bin_dir).await
}

/// Download and unpack one archive into `bin_dir`.
pub async fn install_tools(
    source: &ToolSource,
    bin_dir: &Path,
) -> Result<InstallOutcome, String> {
    tokio::fs::create_dir_all(bin_dir)
        .await
        .map_err(|e| format!("Cannot create tools directory '{}': {e}", bin_dir.display()))?;
    let archive = bin_dir.join(DOWNLOAD_PART_NAME);
    let _ = tokio::fs::remove_file(&archive).await;

    let result = async {
        let checksum = download_archive(&archive, &source.url, MAX_ARCHIVE_BYTES).await?;
        tracing::info!(
            target: "dlna_luna::streaming",
            "FFmpeg archive downloaded (SHA-256 {checksum}); unpacking into {}",
            bin_dir.display()
        );
        extract_tools(&archive, bin_dir).await
    }
    .await;

    let _ = tokio::fs::remove_file(&archive).await;
    let (ffmpeg, ffprobe) = result?;
    Ok(InstallOutcome::Installed { ffmpeg, ffprobe })
}

fn download_client() -> Result<Client, String> {
    Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            // Follow a few redirects, but only within the original host and
            // only to URLs that pass the same policy as the initial URL. The
            // initial URL is fixed by the application, never by a device.
            let same_host = attempt
                .previous()
                .first()
                .and_then(|origin| origin.host_str())
                == attempt.url().host_str();
            if attempt.previous().len() <= 5 && same_host && allowed_download_url(attempt.url()) {
                attempt.follow()
            } else {
                attempt.stop()
            }
        }))
        .user_agent(USER_AGENT)
        .build()
        .map_err(|e| format!("Cannot create HTTP client: {e}"))
}

/// Whether a download URL is acceptable: HTTPS anywhere, plain HTTP only to a
/// loopback address (used by the tests).
fn allowed_download_url(url: &Url) -> bool {
    match url.scheme() {
        "https" => url.host().is_some(),
        "http" => match url.host() {
            Some(Host::Ipv4(ip)) => ip.is_loopback(),
            Some(Host::Ipv6(ip)) => ip.is_loopback(),
            _ => false,
        },
        _ => false,
    }
}

/// Only HTTPS, or plain HTTP to a loopback address (used by tests).
fn validate_download_url(url: &Url) -> Result<(), String> {
    match url.scheme() {
        "https" => {}
        "http" => {
            if !allowed_download_url(url) {
                return Err(
                    "Refusing to download over plain HTTP from a non-loopback host".to_string()
                );
            }
        }
        other => return Err(format!("Unsupported download scheme '{other}'")),
    }
    if url.host().is_none() {
        return Err("Download URL has no host".to_string());
    }
    Ok(())
}

/// Stream `url` into `dest`, returning the SHA-256 hex digest.
async fn download_archive(dest: &Path, url: &str, max_bytes: u64) -> Result<String, String> {
    let url = Url::parse(url).map_err(|e| format!("Invalid download URL: {e}"))?;
    validate_download_url(&url)?;
    let client = download_client()?;
    let mut response = client
        .get(url)
        .send()
        .await
        .map_err(|e| format!("Download request failed: {e}"))?;
    if !response.status().is_success() {
        return Err(format!("Download failed with HTTP {}", response.status()));
    }
    if let Some(len) = response.content_length() {
        if len > max_bytes {
            return Err(format!(
                "FFmpeg archive is too large ({len} bytes, limit {max_bytes})"
            ));
        }
    }

    let mut file = tokio::fs::File::create(dest)
        .await
        .map_err(|e| format!("Cannot create '{}': {e}", dest.display()))?;
    let mut hasher = Sha256::new();
    let mut total: u64 = 0;
    let mut next_progress = 32 * 1024 * 1024;
    let mut failure: Option<String> = None;
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                total = total.saturating_add(chunk.len() as u64);
                if total > max_bytes {
                    failure = Some(format!(
                        "FFmpeg archive exceeded the size limit ({max_bytes} bytes)"
                    ));
                    break;
                }
                if total >= next_progress {
                    tracing::info!(
                        target: "dlna_luna::streaming",
                        "Downloading FFmpeg: {} MiB received",
                        total / (1024 * 1024)
                    );
                    next_progress += 32 * 1024 * 1024;
                }
                hasher.update(&chunk);
                if let Err(e) = file.write_all(&chunk).await {
                    failure = Some(format!("Cannot write '{}': {e}", dest.display()));
                    break;
                }
            }
            Ok(None) => break,
            Err(e) => {
                failure = Some(format!("Download interrupted: {e}"));
                break;
            }
        }
    }
    drop(file);

    if let Some(err) = failure {
        let _ = tokio::fs::remove_file(dest).await;
        return Err(err);
    }
    if total == 0 {
        let _ = tokio::fs::remove_file(dest).await;
        return Err("Downloaded FFmpeg archive is empty".to_string());
    }
    Ok(format!("{:x}", hasher.finalize()))
}

async fn extract_tools(archive: &Path, bin_dir: &Path) -> Result<(PathBuf, PathBuf), String> {
    let archive = archive.to_path_buf();
    let bin_dir = bin_dir.to_path_buf();
    let extracted = tokio::task::spawn_blocking(move || extract_archive(&archive, &bin_dir))
        .await
        .map_err(|e| format!("Archive extraction task failed: {e}"))??;
    Ok((
        extracted[0].clone().expect("ffmpeg extracted"),
        extracted[1].clone().expect("ffprobe extracted"),
    ))
}

#[cfg(windows)]
fn extract_archive(archive: &Path, dest: &Path) -> Result<[Option<PathBuf>; 2], String> {
    extract_zip(archive, dest)
}

#[cfg(unix)]
fn extract_archive(archive: &Path, dest: &Path) -> Result<[Option<PathBuf>; 2], String> {
    extract_tar_xz(archive, dest)
}

fn tool_from_member_name(name: &str) -> Option<Tool> {
    let base = name
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(name)
        .to_ascii_lowercase();
    match base.as_str() {
        "ffmpeg" | "ffmpeg.exe" => Some(Tool::Ffmpeg),
        "ffprobe" | "ffprobe.exe" => Some(Tool::Ffprobe),
        _ => None,
    }
}

fn missing_tools(found: &[Option<PathBuf>; 2]) -> Result<(), String> {
    let missing: Vec<&str> = TOOL_NAMES
        .iter()
        .zip(found.iter())
        .filter(|(_, path)| path.is_none())
        .map(|(name, _)| *name)
        .collect();
    if missing.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "Downloaded FFmpeg archive does not contain {}",
            missing.join(" / ")
        ))
    }
}

/// Copy one archive member to its final name atomically.
fn write_member<R: Read>(reader: &mut R, target: &Path) -> Result<(), String> {
    let part = target.with_extension(format!("{}.part", std::process::id()));
    let result = (|| {
        let mut out = std::fs::File::create(&part)
            .map_err(|e| format!("Cannot create '{}': {e}", part.display()))?;
        let copied = std::io::copy(&mut reader.take(MAX_TOOL_BYTES + 1), &mut out)
            .map_err(|e| format!("Cannot write '{}': {e}", part.display()))?;
        if copied > MAX_TOOL_BYTES {
            return Err(format!(
                "Archive member for '{}' exceeds the size limit",
                target.display()
            ));
        }
        out.sync_all()
            .map_err(|e| format!("Cannot flush '{}': {e}", part.display()))?;
        drop(out);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&part, std::fs::Permissions::from_mode(0o755))
                .map_err(|e| format!("Cannot set permissions on '{}': {e}", part.display()))?;
        }
        std::fs::rename(&part, target)
            .map_err(|e| format!("Cannot move '{}' into place: {e}", target.display()))?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    result
}

#[cfg(windows)]
fn extract_zip(archive: &Path, dest: &Path) -> Result<[Option<PathBuf>; 2], String> {
    let file = std::fs::File::open(archive)
        .map_err(|e| format!("Cannot open downloaded archive: {e}"))?;
    let mut zip = zip::ZipArchive::new(std::io::BufReader::new(file))
        .map_err(|e| format!("Downloaded archive is not a valid ZIP file: {e}"))?;
    let mut found: [Option<PathBuf>; 2] = [None, None];
    for index in 0..zip.len() {
        let mut entry = zip
            .by_index(index)
            .map_err(|e| format!("Cannot read ZIP entry: {e}"))?;
        if !entry.is_file() {
            continue;
        }
        let Some(tool) = tool_from_member_name(entry.name()) else {
            continue;
        };
        let target = dest.join(tool_file_name(tool));
        write_member(&mut entry, &target)?;
        found[tool.index()] = Some(target);
    }
    missing_tools(&found)?;
    Ok(found)
}

#[cfg(unix)]
fn extract_tar_xz(archive: &Path, dest: &Path) -> Result<[Option<PathBuf>; 2], String> {
    // The tar crate reads uncompressed streams only, so the XZ payload is
    // decoded into a sibling temporary tar file that is always removed.
    let tar_path = archive.with_extension("tar");
    let result = (|| {
        let mut input = std::io::BufReader::new(
            std::fs::File::open(archive)
                .map_err(|e| format!("Cannot open downloaded archive: {e}"))?,
        );
        let mut output = std::io::BufWriter::new(
            std::fs::File::create(&tar_path)
                .map_err(|e| format!("Cannot create temporary tar file: {e}"))?,
        );
        lzma_rs::xz_decompress(&mut input, &mut output)
            .map_err(|e| format!("Cannot decompress the XZ archive: {e}"))?;
        output
            .flush()
            .map_err(|e| format!("Cannot write temporary tar file: {e}"))?;
        drop(output);
        extract_tar_file(&tar_path, dest)
    })();
    let _ = std::fs::remove_file(&tar_path);
    result
}

#[cfg(unix)]
fn extract_tar_file(tar_path: &Path, dest: &Path) -> Result<[Option<PathBuf>; 2], String> {
    let file = std::fs::File::open(tar_path)
        .map_err(|e| format!("Cannot open temporary tar file: {e}"))?;
    let mut archive = tar::Archive::new(file);
    let entries = archive
        .entries()
        .map_err(|e| format!("Cannot read tar archive: {e}"))?;
    let mut found: [Option<PathBuf>; 2] = [None, None];
    for entry in entries {
        let mut entry = entry.map_err(|e| format!("Cannot read tar entry: {e}"))?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let path = entry
            .path()
            .map_err(|e| format!("Cannot read tar entry path: {e}"))?;
        let Some(tool) = tool_from_member_name(&path.to_string_lossy()) else {
            continue;
        };
        let target = dest.join(tool_file_name(tool));
        write_member(&mut entry, &target)?;
        found[tool.index()] = Some(target);
    }
    missing_tools(&found)?;
    Ok(found)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(windows)]
    use std::io::Write;
    use std::net::Ipv4Addr;

    use axum::routing::get;
    use axum::Router;

    fn sha256(data: &[u8]) -> String {
        let mut hasher = Sha256::new();
        hasher.update(data);
        format!("{:x}", hasher.finalize())
    }

    async fn serve_file(body: Vec<u8>, status: axum::http::StatusCode) -> (String, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let router = Router::new()
            .route(
                "/file",
                get(move || {
                    let body = body.clone();
                    async move { (status, body) }
                }),
            )
            .route(
                "/redirect",
                get(|| async { (axum::http::StatusCode::FOUND, [("location", "/file")]) }),
            )
            .route(
                "/redirect-away",
                get(|| async {
                    (
                        axum::http::StatusCode::FOUND,
                        [("location", "http://192.168.1.10/file")],
                    )
                }),
            )
            .route(
                "/redirect-loop",
                get(|| async { (axum::http::StatusCode::FOUND, [("location", "/redirect-loop")]) }),
            );
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        (format!("http://{addr}/file"), handle)
    }

    #[test]
    fn member_names_map_to_tools() {
        for name in [
            "ffmpeg",
            "ffmpeg.exe",
            "bin/ffmpeg",
            "ffmpeg-7.1-essentials_build/bin/ffmpeg.exe",
            r"ffmpeg-7.1-essentials_build\bin\ffmpeg.exe",
            "FFMPEG.EXE",
        ] {
            assert_eq!(tool_from_member_name(name), Some(Tool::Ffmpeg), "{name}");
        }
        for name in ["ffprobe", "ffprobe.exe", "x/y/ffprobe.exe"] {
            assert_eq!(tool_from_member_name(name), Some(Tool::Ffprobe), "{name}");
        }
        for name in ["", "readme.txt", "ffmpeg.pdb", "ffplay.exe", "myffmpeg"] {
            assert_eq!(tool_from_member_name(name), None, "{name}");
        }
    }

    #[test]
    fn tool_paths_use_the_platform_suffix() {
        let dir = Path::new("/tools");
        let expected = if cfg!(windows) {
            PathBuf::from("/tools/ffmpeg.exe")
        } else {
            PathBuf::from("/tools/ffmpeg")
        };
        assert_eq!(tool_path(dir, "ffmpeg"), expected);
        assert_eq!(tool_path(dir, "ffmpeg.exe"), expected);
        assert_eq!(tool_path(dir, " ffmpeg "), expected);
    }

    #[test]
    fn download_urls_must_be_https_or_loopback_http() {
        for ok in [
            "https://www.gyan.dev/ffmpeg/builds/ffmpeg-release-essentials.zip",
            "https://johnvansickle.com/ffmpeg/releases/ffmpeg-release-amd64-static.tar.xz",
            "http://127.0.0.1:8080/file",
            "http://[::1]:8080/file",
        ] {
            assert!(
                validate_download_url(&Url::parse(ok).unwrap()).is_ok(),
                "should accept {ok}"
            );
        }
        for (bad, needle) in [
            ("http://example.com/file.zip", "non-loopback"),
            ("http://192.168.1.10/file.zip", "non-loopback"),
            ("ftp://127.0.0.1/file.zip", "scheme"),
            ("file:///etc/passwd", "scheme"),
        ] {
            let err = validate_download_url(&Url::parse(bad).unwrap()).unwrap_err();
            assert!(err.contains(needle), "{bad}: {err}");
        }
    }

    #[tokio::test]
    async fn download_streams_to_disk_and_enforces_the_size_limit() {
        let data: Vec<u8> = (0..4096u32).map(|i| (i % 251) as u8).collect();
        let (url, server) = serve_file(data.clone(), axum::http::StatusCode::OK).await;
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("archive.part");

        let hash = download_archive(&dest, &url, 8192).await.unwrap();
        assert_eq!(hash, sha256(&data));
        assert_eq!(std::fs::read(&dest).unwrap(), data);

        // Content-Length above the limit is rejected before writing.
        let limited = dir.path().join("limited.part");
        let err = download_archive(&limited, &url, 1024).await.unwrap_err();
        assert!(err.contains("too large"), "{err}");
        assert!(!limited.exists(), "partial file must be removed on failure");

        // HTTP errors are surfaced with the status code.
        std::fs::remove_file(&dest).unwrap();
        let (bad_url, bad_server) = serve_file(Vec::new(), axum::http::StatusCode::NOT_FOUND).await;
        let err = download_archive(&dest, &bad_url, 8192).await.unwrap_err();
        assert!(err.contains("404"), "{err}");
        assert!(!dest.exists());
        bad_server.abort();

        // Redirects are followed only within the same host; the limit is
        // enforced by the redirect policy.
        let dest2 = dir.path().join("redirected.part");
        let base = url.rsplit_once('/').unwrap().0;
        let hash = download_archive(&dest2, &format!("{base}/redirect"), 8192)
            .await
            .unwrap();
        assert_eq!(hash, sha256(&data));
        assert_eq!(std::fs::read(&dest2).unwrap(), data);

        // A cross-host redirect is not followed.
        let err = download_archive(&dest2, &format!("{base}/redirect-away"), 8192)
            .await
            .unwrap_err();
        assert!(err.contains("302"), "{err}");

        // Infinite redirect chains are capped.
        let err = download_archive(&dest2, &format!("{base}/redirect-loop"), 8192)
            .await
            .unwrap_err();
        assert!(err.contains("302"), "{err}");

        server.abort();
    }

    #[cfg(windows)]
    fn write_test_zip(path: &Path, members: &[(&str, &[u8])]) {
        let file = std::fs::File::create(path).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        for (name, data) in members {
            zip.start_file(*name, options).unwrap();
            zip.write_all(data).unwrap();
        }
        zip.finish().unwrap();
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn install_extracts_only_the_tools_from_a_zip() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("ffmpeg.zip");
        write_test_zip(
            &archive,
            &[
                ("ffmpeg-7.1-essentials_build/bin/ffmpeg.exe", b"fake-ffmpeg"),
                ("ffmpeg-7.1-essentials_build/bin/ffprobe.exe", b"fake-ffprobe"),
                ("ffmpeg-7.1-essentials_build/bin/ffplay.exe", b"fake-ffplay"),
                ("ffmpeg-7.1-essentials_build/README.txt", b"readme"),
            ],
        );
        let archive_bytes = std::fs::read(&archive).unwrap();
        let (url, server) = serve_file(archive_bytes, axum::http::StatusCode::OK).await;
        let bin = dir.path().join("bin");

        let outcome = install_tools(&ToolSource { url }, &bin).await.unwrap();
        assert_eq!(
            outcome,
            InstallOutcome::Installed {
                ffmpeg: bin.join("ffmpeg.exe"),
                ffprobe: bin.join("ffprobe.exe"),
            }
        );
        assert_eq!(std::fs::read(bin.join("ffmpeg.exe")).unwrap(), b"fake-ffmpeg");
        assert_eq!(std::fs::read(bin.join("ffprobe.exe")).unwrap(), b"fake-ffprobe");
        assert!(!bin.join("ffplay.exe").exists());
        assert!(!bin.join(DOWNLOAD_PART_NAME).exists(), "archive must be deleted");
        let leftovers: Vec<_> = std::fs::read_dir(&bin)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.contains(".part"))
            .collect();
        assert!(leftovers.is_empty(), "leftover files: {leftovers:?}");
        server.abort();

        // An archive without ffprobe is rejected, and nothing is reported.
        let incomplete = dir.path().join("incomplete.zip");
        write_test_zip(
            &incomplete,
            &[("ffmpeg-7.1-essentials_build/bin/ffmpeg.exe", b"only-ffmpeg")],
        );
        let (url, server) = serve_file(std::fs::read(&incomplete).unwrap(), axum::http::StatusCode::OK).await;
        let bin2 = dir.path().join("bin2");
        let err = install_tools(&ToolSource { url }, &bin2).await.unwrap_err();
        assert!(err.contains("does not contain ffprobe"), "{err}");
        server.abort();
    }

    #[cfg(unix)]
    fn write_test_tar(path: &Path, members: &[(&str, &[u8])]) {
        let file = std::fs::File::create(path).unwrap();
        let mut builder = tar::Builder::new(file);
        for (name, data) in members {
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder.append_data(&mut header, name, *data).unwrap();
        }
        builder.finish().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn tar_extraction_selects_tools_and_sets_executable_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let tar_path = dir.path().join("archive.tar");
        write_test_tar(
            &tar_path,
            &[
                ("ffmpeg-7.1-static/ffmpeg", b"unix-ffmpeg"),
                ("ffmpeg-7.1-static/ffprobe", b"unix-ffprobe"),
                ("ffmpeg-7.1-static/README.txt", b"readme"),
            ],
        );
        let found = extract_tar_file(&tar_path, dir.path()).unwrap();
        let ffmpeg = found[0].clone().unwrap();
        assert_eq!(ffmpeg, dir.path().join("ffmpeg"));
        assert_eq!(std::fs::read(&ffmpeg).unwrap(), b"unix-ffmpeg");
        assert_eq!(
            std::fs::metadata(&ffmpeg).unwrap().permissions().mode() & 0o777,
            0o755
        );
        assert!(!dir.path().join("README.txt").exists());
    }

    #[tokio::test]
    async fn ensure_skips_available_tools_and_respects_the_switch() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();

        // Tools already in the tool directory.
        std::fs::write(tool_path(&bin, "ffmpeg"), b"x").unwrap();
        std::fs::write(tool_path(&bin, "ffprobe"), b"x").unwrap();
        let cfg = StreamingConfig::default();
        assert_eq!(
            ensure_ffmpeg_tools(&cfg, &bin).await.unwrap(),
            InstallOutcome::AlreadyAvailable
        );

        // Tools available at the configured paths.
        let empty_bin = dir.path().join("empty-bin");
        let ffmpeg = dir.path().join("custom-ffmpeg");
        let ffprobe = dir.path().join("custom-ffprobe");
        std::fs::write(&ffmpeg, b"x").unwrap();
        std::fs::write(&ffprobe, b"x").unwrap();
        let mut cfg = StreamingConfig::default();
        cfg.ffmpeg_path = ffmpeg.to_string_lossy().to_string();
        cfg.ffprobe_path = ffprobe.to_string_lossy().to_string();
        assert_eq!(
            ensure_ffmpeg_tools(&cfg, &empty_bin).await.unwrap(),
            InstallOutcome::AlreadyAvailable
        );
        assert!(!empty_bin.exists() || std::fs::read_dir(&empty_bin).unwrap().next().is_none());

        // Missing tools with the automatic download disabled.
        let mut cfg = StreamingConfig::default();
        cfg.auto_download_ffmpeg = false;
        cfg.ffmpeg_path = dir.path().join("missing-ffmpeg").to_string_lossy().to_string();
        cfg.ffprobe_path = dir.path().join("missing-ffprobe").to_string_lossy().to_string();
        let err = ensure_ffmpeg_tools(&cfg, &empty_bin).await.unwrap_err();
        assert!(err.contains("disabled"), "{err}");
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn ensure_downloads_when_allowed() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("ffmpeg.zip");
        write_test_zip(
            &archive,
            &[
                ("pkg/bin/ffmpeg.exe", b"dl-ffmpeg"),
                ("pkg/bin/ffprobe.exe", b"dl-ffprobe"),
            ],
        );
        let (url, server) = serve_file(std::fs::read(&archive).unwrap(), axum::http::StatusCode::OK).await;
        let bin = dir.path().join("bin");
        let mut cfg = StreamingConfig::default();
        cfg.ffmpeg_path = dir.path().join("missing-ffmpeg").to_string_lossy().to_string();
        cfg.ffprobe_path = dir.path().join("missing-ffprobe").to_string_lossy().to_string();
        assert!(cfg.auto_download_ffmpeg);

        let outcome = ensure_with_source(&cfg, &bin, || Ok(ToolSource { url }))
            .await
            .unwrap();
        assert!(matches!(outcome, InstallOutcome::Installed { .. }));
        assert_eq!(std::fs::read(bin.join("ffmpeg.exe")).unwrap(), b"dl-ffmpeg");
        assert_eq!(std::fs::read(bin.join("ffprobe.exe")).unwrap(), b"dl-ffprobe");
        server.abort();

        // A second call sees the installed tools and performs no request
        // (the source closure is not even consulted).
        let outcome = ensure_with_source(&cfg, &bin, || {
            panic!("source must not be requested when tools exist")
        })
        .await
        .unwrap();
        assert_eq!(outcome, InstallOutcome::AlreadyAvailable);
    }
}
