//! Validation and formatting helpers shared by the GUI, library and server.

use std::net::IpAddr;
use std::path::{Path, PathBuf};

/// Extensions advertised by the media library. The list is intentionally
/// conservative: every format here can be served with a correct MIME type.
pub const MEDIA_EXTENSIONS: &[&str] = &[
    // Video
    "mp4", "m4v", "mkv", "avi", "mov", "mpeg", "mpg", "mpe", "m2v", "ts", "m2ts", "mts",
    "webm", "wmv", "flv", "3gp", "ogv", "vob", "divx", // Audio
    "mp3", "flac", "m4a", "aac", "wav", "ogg", "oga", "opus", "wma", "aiff", "aif", "ape",
    // Images
    "jpg", "jpeg", "png", "gif", "webp", "bmp", "tif", "tiff",
];

pub fn extension_lower(path: &Path) -> String {
    path.extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
}

pub fn is_media_file(path: &Path) -> bool {
    let ext = extension_lower(path);
    MEDIA_EXTENSIONS.contains(&ext.as_str())
}

pub fn is_video_extension(ext: &str) -> bool {
    matches!(
        ext,
        "mp4"
            | "m4v"
            | "mkv"
            | "avi"
            | "mov"
            | "mpeg"
            | "mpg"
            | "mpe"
            | "m2v"
            | "ts"
            | "m2ts"
            | "mts"
            | "webm"
            | "wmv"
            | "flv"
            | "3gp"
            | "ogv"
            | "vob"
            | "divx"
    )
}

pub fn is_audio_extension(ext: &str) -> bool {
    matches!(
        ext,
        "mp3" | "flac" | "m4a" | "aac" | "wav" | "ogg" | "oga" | "opus" | "wma" | "aiff" | "aif"
            | "ape"
    )
}

pub fn is_image_extension(ext: &str) -> bool {
    matches!(
        ext,
        "jpg" | "jpeg" | "png" | "gif" | "webp" | "bmp" | "tif" | "tiff"
    )
}

/// Files that are temporary, partially downloaded, hidden, or known to be
/// actively written by download managers. They are never indexed.
pub fn is_temporary_or_hidden(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return true;
    };
    if name.starts_with('.') || name.starts_with("~$") || name.starts_with("._") {
        return true;
    }
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".tmp")
        || lower.ends_with(".part")
        || lower.ends_with(".partial")
        || lower.ends_with(".crdownload")
        || lower.ends_with(".download")
        || lower.ends_with(".!ut")
        || lower.ends_with(".aria2")
    {
        return true;
    }
    let ext = extension_lower(path);
    matches!(
        ext.as_str(),
        "tmp" | "part" | "partial" | "crdownload" | "download" | "swp"
    )
}

/// MIME type for an indexed media path. Uses the extension table first so the
/// result is deterministic across platforms, then falls back to mime_guess.
pub fn media_mime(path: &Path) -> &'static str {
    match extension_lower(path).as_str() {
        "mp4" | "m4v" => "video/mp4",
        "mkv" => "video/x-matroska",
        "avi" => "video/x-msvideo",
        "mov" => "video/quicktime",
        "mpeg" | "mpg" | "mpe" | "m2v" => "video/mpeg",
        "ts" | "m2ts" | "mts" => "video/mp2t",
        "webm" => "video/webm",
        "wmv" => "video/x-ms-wmv",
        "flv" => "video/x-flv",
        "3gp" => "video/3gpp",
        "ogv" => "video/ogg",
        "vob" => "video/mpeg",
        "divx" => "video/divx",
        "mp3" => "audio/mpeg",
        "flac" => "audio/flac",
        "m4a" => "audio/mp4",
        "aac" => "audio/aac",
        "wav" => "audio/wav",
        "ogg" | "oga" => "audio/ogg",
        "opus" => "audio/opus",
        "wma" => "audio/x-ms-wma",
        "aiff" | "aif" => "audio/aiff",
        "ape" => "audio/x-ape",
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "tif" | "tiff" => "image/tiff",
        _ => "application/octet-stream",
    }
}

/// Whether a path is a real file and can be indexed.
pub fn is_indexable_file(path: &Path) -> bool {
    is_media_file(path) && !is_temporary_or_hidden(path)
}

/// Check whether a command exists on PATH (or is an existing path).
pub fn command_exists(program: &str) -> bool {
    if program.trim().is_empty() {
        return false;
    }
    let p = Path::new(program);
    if p.components().count() > 1 || p.is_absolute() {
        return p.is_file();
    }
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    let exts: Vec<String> = if cfg!(windows) {
        std::env::var("PATHEXT")
            .unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into())
            .split(';')
            .filter(|s| !s.is_empty())
            .map(|s| s.to_ascii_lowercase())
            .collect()
    } else {
        vec![String::new()]
    };
    for dir in std::env::split_paths(&path_var) {
        let direct = dir.join(program);
        if direct.is_file() {
            return true;
        }
        if cfg!(windows) && !program.contains('.') {
            for ext in &exts {
                if dir.join(format!("{program}{ext}")).is_file() {
                    return true;
                }
            }
        }
    }
    false
}

/// Check if a TCP port can be bound on the given IP.
pub fn tcp_port_available(bind: IpAddr, port: u16) -> bool {
    std::net::TcpListener::bind((bind, port)).is_ok()
}

/// Check if a UDP port can be bound. SSDP intentionally uses address reuse, so
/// this is a best-effort check for diagnostics only.
pub fn udp_port_available(bind: IpAddr, port: u16) -> bool {
    std::net::UdpSocket::bind((bind, port)).is_ok()
}

/// RFC1918 / link-local / loopback / CGNAT addresses. Discovery and the
/// control point must never be tricked into contacting public hosts.
pub fn is_lan_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || (v4.octets()[0] == 100 && (64..=127).contains(&v4.octets()[1]))
                || v4.is_unspecified()
        }
        IpAddr::V6(v6) => {
            v6.is_loopback()
                || v6.is_unspecified()
                || (v6.segments()[0] & 0xfe00) == 0xfc00 // unique local
                || (v6.segments()[0] & 0xffc0) == 0xfe80 // link local
        }
    }
}

/// Human-readable size (binary units).
pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64;
    let mut unit = 0usize;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

/// Human-readable duration from milliseconds.
pub fn format_duration_ms(ms: u64) -> String {
    let total_seconds = ms / 1000;
    let h = total_seconds / 3600;
    let m = (total_seconds % 3600) / 60;
    let s = total_seconds % 60;
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

/// Human-readable bitrate.
pub fn format_bitrate(bps: u64) -> String {
    if bps == 0 {
        "—".to_string()
    } else if bps >= 1_000_000 {
        format!("{:.1} Mbps", bps as f64 / 1_000_000.0)
    } else {
        format!("{} kbps", bps / 1000)
    }
}

/// A stable, opaque object id derived from a path.
pub fn path_object_id(prefix: &str, path: &Path) -> String {
    use sha2::{Digest, Sha256};
    let normalized = path.to_string_lossy().replace('\\', "/");
    let digest = Sha256::digest(normalized.as_bytes());
    let mut hex = String::with_capacity(32);
    for byte in digest.iter().take(16) {
        use std::fmt::Write;
        let _ = write!(hex, "{byte:02x}");
    }
    format!("{prefix}:{hex}")
}

/// Resolve a path without requiring it to exist (lexical absolute path).
pub fn absolute_path(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    }
}

/// Canonicalize a path and strip Windows verbatim prefixes (`\\?\`) so paths
/// remain readable and comparable with paths produced by `read_dir`.
pub fn normalize_canonical(path: &Path) -> PathBuf {
    let canonical = path.canonicalize().unwrap_or_else(|_| absolute_path(path));
    strip_verbatim_prefix(canonical)
}

/// Remove the `\\?\` / `\\?\UNC\` prefixes produced by `canonicalize` on Windows.
pub fn strip_verbatim_prefix(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(text) = path.to_str() {
            if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
                return PathBuf::from(format!(r"\\{rest}"));
            }
            if let Some(rest) = text.strip_prefix(r"\\?\") {
                return PathBuf::from(rest);
            }
        }
    }
    path
}

/// Validate a filename component for Content-Disposition usage.
pub fn ascii_filename(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ' ') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.trim().is_empty() {
        "media".into()
    } else {
        cleaned
    }
}

/// Percent-encode a path segment for URLs (unreserved characters preserved).
pub fn encode_url_segment(segment: &str) -> String {
    use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
    // Keep common filename characters readable.
    const SET: &percent_encoding::AsciiSet = &NON_ALPHANUMERIC
        .remove(b'.')
        .remove(b'-')
        .remove(b'_')
        .remove(b'~');
    utf8_percent_encode(segment, SET).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn media_types_are_recognized() {
        assert!(is_media_file(Path::new("movie.MP4")));
        assert!(is_media_file(Path::new("song.flac")));
        assert!(!is_media_file(Path::new("notes.txt")));
        assert_eq!(media_mime(Path::new("a.mkv")), "video/x-matroska");
    }

    #[test]
    fn temporary_files_are_rejected() {
        assert!(is_temporary_or_hidden(Path::new("movie.mp4.part")));
        assert!(is_temporary_or_hidden(Path::new(".hidden.mp4")));
        assert!(is_temporary_or_hidden(Path::new("movie.tmp")));
        assert!(!is_temporary_or_hidden(Path::new("movie.mp4")));
    }

    #[test]
    fn lan_ranges() {
        assert!(is_lan_ip("192.168.1.10".parse().unwrap()));
        assert!(is_lan_ip("10.0.0.1".parse().unwrap()));
        assert!(is_lan_ip("172.16.4.4".parse().unwrap()));
        assert!(is_lan_ip("127.0.0.1".parse().unwrap()));
        assert!(!is_lan_ip("8.8.8.8".parse().unwrap()));
        assert!(!is_lan_ip("203.0.113.4".parse().unwrap()));
    }

    #[test]
    fn formatting() {
        assert_eq!(format_bytes(1536), "1.5 KiB");
        assert_eq!(format_duration_ms(65_000), "1:05");
        assert_eq!(format_duration_ms(3_665_000), "1:01:05");
    }
}
