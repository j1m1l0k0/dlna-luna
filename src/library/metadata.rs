//! Media metadata extraction.
//!
//! Priority:
//! 1. `ffprobe` (if installed/configured) — full container/stream metadata
//! 2. built-in ISO-BMFF (MP4/M4V/MOV) box parser — duration, resolution,
//!    video/audio codecs without external tools
//! 3. extension-based container label
//!
//! Probing never loads media payloads; the native parser seeks directly to the
//! `moov` box and caps its size.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::core::config::StreamingConfig;
use crate::utils::validation::{command_exists, extension_lower};

/// Metadata extracted from one file.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ProbeResult {
    pub duration_ms: Option<u64>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub video_codec: Option<String>,
    pub audio_codec: Option<String>,
    pub container: Option<String>,
    pub bitrate: Option<u64>,
    pub frame_rate: Option<f64>,
    /// `ffprobe`, `mp4-native` or `extension`.
    pub source: String,
}

/// Container label derived from a file extension.
pub fn container_from_extension(ext: &str) -> Option<&'static str> {
    match ext {
        "mp4" | "m4v" => Some("MP4"),
        "mkv" => Some("Matroska"),
        "avi" => Some("AVI"),
        "mov" => Some("QuickTime"),
        "mpeg" | "mpg" | "mpe" | "m2v" | "vob" => Some("MPEG-PS"),
        "ts" | "m2ts" | "mts" => Some("MPEG-TS"),
        "webm" => Some("WebM"),
        "wmv" => Some("ASF/WMV"),
        "flv" => Some("FLV"),
        "3gp" => Some("3GPP"),
        "ogv" | "ogg" | "oga" => Some("Ogg"),
        "mp3" => Some("MP3"),
        "flac" => Some("FLAC"),
        "m4a" => Some("MP4"),
        "aac" => Some("AAC"),
        "wav" => Some("WAV"),
        "opus" => Some("Ogg/Opus"),
        "wma" => Some("ASF/WMA"),
        "aiff" | "aif" => Some("AIFF"),
        "ape" => Some("Monkey's Audio"),
        "jpg" | "jpeg" => Some("JPEG"),
        "png" => Some("PNG"),
        "gif" => Some("GIF"),
        "webp" => Some("WebP"),
        "bmp" => Some("BMP"),
        "tif" | "tiff" => Some("TIFF"),
        _ => None,
    }
}

/// Convert a codec identifier (FFprobe or MP4 fourcc) into a display name.
pub fn friendly_codec(raw: &str) -> String {
    let lower = raw.trim().to_ascii_lowercase();
    match lower.as_str() {
        "h264" | "avc1" | "avc3" | "x264" => "H.264".into(),
        "hevc" | "h265" | "hvc1" | "hev1" | "x265" => "H.265/HEVC".into(),
        "av1" | "av01" => "AV1".into(),
        "vp9" | "vp09" => "VP9".into(),
        "vp8" => "VP8".into(),
        "mpeg4" | "mp4v" => "MPEG-4".into(),
        "mpeg2video" | "mpeg1video" => "MPEG-2".into(),
        "aac" | "mp4a" => "AAC".into(),
        "ac3" | "ac-3" => "AC-3".into(),
        "eac3" | "ec-3" => "E-AC-3".into(),
        "mp3" | "mp3float" | ".mp3" | "mp3 " => "MP3".into(),
        "opus" => "Opus".into(),
        "vorbis" => "Vorbis".into(),
        "flac" | "fla" => "FLAC".into(),
        "dts" => "DTS".into(),
        "wmapro" | "wmav2" | "wma" => "WMA".into(),
        "alac" => "ALAC".into(),
        "pcm_s16le" | "pcm_s24le" | "pcm_s32le" | "pcm_f32le" | "pcm_u8" | "lpcm" => "PCM".into(),
        "amr_nb" | "samr" => "AMR-NB".into(),
        "mjpeg" => "MJPEG".into(),
        "" => String::new(),
        _ => raw.trim().to_string(),
    }
}

/// Probe a file. Blocking: call from `spawn_blocking` or a worker thread.
pub fn probe_file(path: &Path, config: &StreamingConfig) -> ProbeResult {
    let ext = extension_lower(path);
    let mut result = ProbeResult {
        container: container_from_extension(&ext).map(str::to_string),
        source: "extension".into(),
        ..ProbeResult::default()
    };

    if !config.ffprobe_path.trim().is_empty() && command_exists(&config.ffprobe_path) {
        let timeout = Duration::from_secs(config.probe_timeout_seconds.clamp(1, 120));
        match run_ffprobe(&config.ffprobe_path, path, timeout) {
            Ok(json) => match parse_ffprobe_json(&json, &ext) {
                Some(probed) => {
                    result = probed;
                    result.source = "ffprobe".into();
                    return result;
                }
                None => {
                    tracing::debug!(target: "dlna_luna::library", "ffprobe returned no usable metadata for {}", path.display());
                }
            },
            Err(err) => {
                tracing::debug!(target: "dlna_luna::library", "ffprobe failed for {}: {}", path.display(), err);
            }
        }
    }

    // Native ISO-BMFF fallback for MP4 family containers.
    if matches!(ext.as_str(), "mp4" | "m4v" | "mov" | "m4a" | "3gp") {
        if let Ok(native) = probe_mp4(path, &ext) {
            let mut native = native;
            native.source = "mp4-native".into();
            return native;
        }
    }

    result
}

fn run_ffprobe(program: &str, path: &Path, timeout: Duration) -> Result<String, String> {
    let mut cmd = Command::new(program);
    cmd.args([
        "-v",
        "error",
        "-hide_banner",
        "-print_format",
        "json",
        "-show_format",
        "-show_streams",
    ])
    .arg(path)
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = cmd.spawn().map_err(|e| format!("spawn: {e}"))?;
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let output = child
                    .wait_with_output()
                    .map_err(|e| format!("collect output: {e}"))?;
                if !status.success() {
                    return Err(format!("ffprobe exited with {status}"));
                }
                if output.stdout.len() > 4 * 1024 * 1024 {
                    return Err("ffprobe output too large".into());
                }
                return Ok(String::from_utf8_lossy(&output.stdout).to_string());
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("ffprobe timed out".into());
                }
                std::thread::sleep(Duration::from_millis(15));
            }
            Err(e) => return Err(format!("wait: {e}")),
        }
    }
}

fn parse_f64(value: Option<&Value>) -> Option<f64> {
    match value? {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    }
}

fn parse_u64(value: Option<&Value>) -> Option<u64> {
    match value? {
        Value::Number(n) => n.as_u64().or_else(|| n.as_f64().map(|f| f.max(0.0) as u64)),
        Value::String(s) => s.trim().parse::<u64>().ok().or_else(|| {
            s.trim()
                .parse::<f64>()
                .ok()
                .filter(|f| f.is_finite() && *f >= 0.0)
                .map(|f| f as u64)
        }),
        _ => None,
    }
}

fn parse_fraction(value: &str) -> Option<f64> {
    let value = value.trim();
    if let Some((num, den)) = value.split_once('/') {
        let n: f64 = num.trim().parse().ok()?;
        let d: f64 = den.trim().parse().ok()?;
        if d == 0.0 || n <= 0.0 {
            None
        } else {
            let fps = n / d;
            (fps.is_finite() && fps > 0.0 && fps < 1000.0).then_some(fps)
        }
    } else {
        let fps: f64 = value.parse().ok()?;
        (fps.is_finite() && fps > 0.0 && fps < 1000.0).then_some(fps)
    }
}

fn container_from_ffprobe(format_name: &str, ext: &str) -> Option<String> {
    if let Some(known) = container_from_extension(ext) {
        // Prefer ffprobe for formats whose family is unambiguous; keep the
        // extension label for MP4-family files so MP4/MOV/M4A stay distinct.
        if !matches!(ext, "mp4" | "m4v" | "mov" | "m4a" | "3gp") {
            return Some(known.to_string());
        }
    }
    let lower = format_name.to_ascii_lowercase();
    if lower.contains("matroska") || lower.contains("webm") {
        Some(if ext == "webm" { "WebM" } else { "Matroska" }.into())
    } else if lower.contains("mp4") || lower.contains("mov") {
        Some(container_from_extension(ext).unwrap_or("MP4").to_string())
    } else if lower.contains("mpegts") {
        Some("MPEG-TS".into())
    } else if lower.contains("mpeg") {
        Some("MPEG-PS".into())
    } else if lower.contains("avi") {
        Some("AVI".into())
    } else if lower.contains("asf") {
        Some("ASF/WMV".into())
    } else if lower.contains("flv") {
        Some("FLV".into())
    } else if !format_name.is_empty() {
        Some(format_name.split(',').next().unwrap_or(format_name).to_string())
    } else {
        container_from_extension(ext).map(str::to_string)
    }
}

/// Parse `ffprobe -print_format json -show_format -show_streams` output.
pub fn parse_ffprobe_json(json: &str, ext: &str) -> Option<ProbeResult> {
    let value: Value = serde_json::from_str(json).ok()?;
    let streams = value.get("streams").and_then(Value::as_array);
    let format = value.get("format");

    let mut video: Option<&Value> = None;
    let mut audio: Option<&Value> = None;
    if let Some(streams) = streams {
        for stream in streams {
            match stream.get("codec_type").and_then(Value::as_str) {
                Some("video") if video.is_none() => {
                    // Ignore attached cover art (mjpeg/png with disposition attached_pic).
                    let attached = stream
                        .pointer("/disposition/attached_pic")
                        .and_then(Value::as_i64)
                        .unwrap_or(0)
                        == 1;
                    if !attached {
                        video = Some(stream);
                    }
                }
                Some("audio") if audio.is_none() => audio = Some(stream),
                _ => {}
            }
        }
    }

    let mut result = ProbeResult {
        container: format
            .and_then(|f| f.get("format_name"))
            .and_then(Value::as_str)
            .and_then(|name| container_from_ffprobe(name, ext)),
        ..ProbeResult::default()
    };
    if result.container.is_none() {
        result.container = container_from_extension(ext).map(str::to_string);
    }

    if let Some(v) = video {
        result.video_codec = v
            .get("codec_name")
            .and_then(Value::as_str)
            .map(friendly_codec)
            .filter(|s| !s.is_empty());
        result.width = parse_u64(v.get("width")).map(|n| n as u32);
        result.height = parse_u64(v.get("height")).map(|n| n as u32);
        result.frame_rate = v
            .get("avg_frame_rate")
            .and_then(Value::as_str)
            .and_then(parse_fraction)
            .or_else(|| {
                v.get("r_frame_rate")
                    .and_then(Value::as_str)
                    .and_then(parse_fraction)
            });
    }
    if let Some(a) = audio {
        result.audio_codec = a
            .get("codec_name")
            .and_then(Value::as_str)
            .map(friendly_codec)
            .filter(|s| !s.is_empty());
    }

    let duration_secs = format
        .and_then(|f| parse_f64(f.get("duration")))
        .or_else(|| video.and_then(|v| parse_f64(v.get("duration"))))
        .or_else(|| audio.and_then(|a| parse_f64(a.get("duration"))));
    if let Some(secs) = duration_secs {
        if secs.is_finite() && secs > 0.0 {
            result.duration_ms = Some((secs * 1000.0).round() as u64);
        }
    }

    let bitrate = format
        .and_then(|f| parse_u64(f.get("bit_rate")))
        .or_else(|| video.and_then(|v| parse_u64(v.get("bit_rate"))));
    result.bitrate = bitrate.filter(|b| *b > 0);

    Some(result)
}

// ---------------------------------------------------------------------------
// Native MP4 / ISO-BMFF parser
// ---------------------------------------------------------------------------

const MAX_MOOV_BYTES: u64 = 32 * 1024 * 1024;

fn probe_mp4(path: &Path, ext: &str) -> Result<ProbeResult, String> {
    let mut file = File::open(path).map_err(|e| format!("open: {e}"))?;
    let file_len = file.metadata().map_err(|e| format!("stat: {e}"))?.len();
    let mut offset: u64 = 0;
    let mut moov: Option<Vec<u8>> = None;

    for _ in 0..4096 {
        if offset + 8 > file_len {
            break;
        }
        file.seek(SeekFrom::Start(offset)).map_err(|e| e.to_string())?;
        let mut header = [0u8; 16];
        file.read_exact(&mut header[..8]).map_err(|e| e.to_string())?;
        let size32 = u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as u64;
        let kind = [header[4], header[5], header[6], header[7]];
        let (size, header_len) = if size32 == 1 {
            file.read_exact(&mut header[8..16]).map_err(|e| e.to_string())?;
            (u64::from_be_bytes(header[8..16].try_into().unwrap()), 16u64)
        } else if size32 == 0 {
            (file_len.saturating_sub(offset), 8u64)
        } else {
            (size32, 8u64)
        };
        if size < header_len || offset.saturating_add(size) > file_len {
            break;
        }
        if &kind == b"moov" {
            let payload_len = size - header_len;
            if payload_len > MAX_MOOV_BYTES {
                return Err("moov box is too large for native probing".into());
            }
            let mut data = vec![0u8; payload_len as usize];
            file.read_exact(&mut data).map_err(|e| e.to_string())?;
            moov = Some(data);
            break;
        }
        offset = offset.saturating_add(size);
    }

    let moov = moov.ok_or_else(|| "no moov box found".to_string())?;
    let mut result = parse_moov(&moov)?;
    result.container = container_from_extension(ext).map(str::to_string);
    Ok(result)
}

fn be_u32(data: &[u8], offset: usize) -> Option<u32> {
    data.get(offset..offset + 4)
        .map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
}

fn be_u64(data: &[u8], offset: usize) -> Option<u64> {
    data.get(offset..offset + 8).map(|b| {
        u64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]])
    })
}

/// Iterate the boxes in an in-memory buffer, returning `(type, payload)`.
fn child_boxes(data: &[u8]) -> Vec<([u8; 4], &[u8])> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos + 8 <= data.len() {
        let size32 = u32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]) as usize;
        let kind = [data[pos + 4], data[pos + 5], data[pos + 6], data[pos + 7]];
        let (size, header_len) = if size32 == 1 {
            if pos + 16 > data.len() {
                break;
            }
            let Some(size64) = be_u64(data, pos + 8) else { break };
            let Ok(size) = usize::try_from(size64) else { break };
            (size, 16usize)
        } else if size32 == 0 {
            (data.len() - pos, 8usize)
        } else {
            (size32, 8usize)
        };
        if size < header_len || pos.saturating_add(size) > data.len() {
            break;
        }
        out.push((kind, &data[pos + header_len..pos + size]));
        pos += size;
        if out.len() > 100_000 {
            break;
        }
    }
    out
}

/// Parse the payload of a `moov` box.
pub fn parse_moov(moov: &[u8]) -> Result<ProbeResult, String> {
    let mut result = ProbeResult::default();
    let mut found_any = false;

    for (kind, payload) in child_boxes(moov) {
        match &kind {
            b"mvhd" => {
                let Some(version) = payload.first().copied() else { continue };
                let (timescale, duration) = if version == 1 {
                    (be_u32(payload, 20), be_u64(payload, 24))
                } else {
                    (be_u32(payload, 12), be_u32(payload, 16).map(u64::from))
                };
                if let (Some(ts), Some(dur)) = (timescale, duration) {
                    let unknown = (version == 0 && dur == u32::MAX as u64)
                        || (version == 1 && dur == u64::MAX);
                    if ts > 0 && !unknown && dur > 0 {
                        result.duration_ms = Some(((dur as u128 * 1000) / ts as u128) as u64);
                        found_any = true;
                    }
                }
            }
            b"trak" => {
                if parse_trak(payload, &mut result) {
                    found_any = true;
                }
            }
            _ => {}
        }
    }

    if found_any {
        Ok(result)
    } else {
        Err("moov contains no usable track metadata".into())
    }
}

fn parse_trak(trak: &[u8], result: &mut ProbeResult) -> bool {
    let mut found = false;
    let mut handler: Option<[u8; 4]> = None;
    let mut sample_format: Option<[u8; 4]> = None;
    let mut width: Option<u32> = None;
    let mut height: Option<u32> = None;

    for (kind, payload) in child_boxes(trak) {
        match &kind {
            b"tkhd" => {
                let version = payload.first().copied().unwrap_or(0);
                let offset = if version == 1 { 88 } else { 76 };
                if let (Some(w), Some(h)) = (be_u32(payload, offset), be_u32(payload, offset + 4)) {
                    let w = w >> 16;
                    let h = h >> 16;
                    if w > 0 && h > 0 && w < 100_000 && h < 100_000 {
                        width = Some(w);
                        height = Some(h);
                    }
                }
            }
            b"mdia" => {
                for (k2, p2) in child_boxes(payload) {
                    match &k2 {
                        b"hdlr" => {
                            if p2.len() >= 12 {
                                handler = Some([p2[8], p2[9], p2[10], p2[11]]);
                            }
                        }
                        b"minf" => {
                            for (k3, p3) in child_boxes(p2) {
                                if &k3 != b"stbl" {
                                    continue;
                                }
                                for (k4, p4) in child_boxes(p3) {
                                    if &k4 == b"stsd" && p4.len() >= 16 {
                                        sample_format = Some([p4[12], p4[13], p4[14], p4[15]]);
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    match handler.as_ref() {
        Some(b"vide") => {
            if let (Some(w), Some(h)) = (width, height) {
                result.width = Some(w);
                result.height = Some(h);
                found = true;
            }
            if let Some(fcc) = sample_format {
                let name = friendly_codec(&String::from_utf8_lossy(&fcc));
                if !name.is_empty() {
                    result.video_codec = Some(name);
                    found = true;
                }
            }
        }
        Some(b"soun") => {
            if let Some(fcc) = sample_format {
                let name = friendly_codec(&String::from_utf8_lossy(&fcc));
                if !name.is_empty() {
                    result.audio_codec = Some(name);
                    found = true;
                }
            }
        }
        _ => {}
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mp4_box(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(payload.len() + 8);
        out.extend_from_slice(&((payload.len() + 8) as u32).to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(payload);
        out
    }

    fn build_moov() -> Vec<u8> {
        let mut mvhd = vec![0u8; 100];
        mvhd[0] = 0; // version 0
        mvhd[12..16].copy_from_slice(&1000u32.to_be_bytes()); // timescale
        mvhd[16..20].copy_from_slice(&5000u32.to_be_bytes()); // duration

        let mut tkhd_video = vec![0u8; 84];
        tkhd_video[0] = 0;
        tkhd_video[76..80].copy_from_slice(&(1920u32 << 16).to_be_bytes());
        tkhd_video[80..84].copy_from_slice(&(1080u32 << 16).to_be_bytes());

        let mut hdlr_video = vec![0u8; 24];
        hdlr_video[8..12].copy_from_slice(b"vide");

        let mut stsd_video = vec![0u8; 24];
        stsd_video[4..8].copy_from_slice(&1u32.to_be_bytes());
        stsd_video[12..16].copy_from_slice(b"avc1");

        let stbl = mp4_box(b"stbl", &mp4_box(b"stsd", &stsd_video));
        let minf = mp4_box(b"minf", &stbl);
        let mut mdia_payload = mp4_box(b"hdlr", &hdlr_video);
        mdia_payload.extend_from_slice(&minf);
        let mdia = mp4_box(b"mdia", &mdia_payload);
        let mut trak_video_payload = mp4_box(b"tkhd", &tkhd_video);
        trak_video_payload.extend_from_slice(&mdia);
        let trak_video = mp4_box(b"trak", &trak_video_payload);

        let mut hdlr_audio = vec![0u8; 24];
        hdlr_audio[8..12].copy_from_slice(b"soun");
        let mut stsd_audio = vec![0u8; 24];
        stsd_audio[4..8].copy_from_slice(&1u32.to_be_bytes());
        stsd_audio[12..16].copy_from_slice(b"mp4a");
        let stbl_a = mp4_box(b"stbl", &mp4_box(b"stsd", &stsd_audio));
        let minf_a = mp4_box(b"minf", &stbl_a);
        let mut mdia_a_payload = mp4_box(b"hdlr", &hdlr_audio);
        mdia_a_payload.extend_from_slice(&minf_a);
        let mut trak_audio_payload = mp4_box(b"mdia", &mdia_a_payload);
        trak_audio_payload.extend_from_slice(&mp4_box(b"tkhd", &vec![0u8; 84]));
        let trak_audio = mp4_box(b"trak", &trak_audio_payload);

        let mut moov_payload = mp4_box(b"mvhd", &mvhd);
        moov_payload.extend_from_slice(&trak_video);
        moov_payload.extend_from_slice(&trak_audio);
        mp4_box(b"moov", &moov_payload)
    }

    #[test]
    fn native_mp4_parser_extracts_metadata() {
        let moov = build_moov();
        let moov_payload = &moov[8..];
        let result = parse_moov(moov_payload).unwrap();
        assert_eq!(result.duration_ms, Some(5000));
        assert_eq!(result.width, Some(1920));
        assert_eq!(result.height, Some(1080));
        assert_eq!(result.video_codec.as_deref(), Some("H.264"));
        assert_eq!(result.audio_codec.as_deref(), Some("AAC"));
    }

    #[test]
    fn probe_file_uses_native_parser_when_ffprobe_missing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sample.mp4");
        let mut data = mp4_box(b"ftyp", b"isom\0\0\0\0isommp42");
        data.extend_from_slice(&build_moov());
        std::fs::write(&path, &data).unwrap();
        let cfg = StreamingConfig {
            ffprobe_path: "definitely-not-installed-ffprobe-xyz".into(),
            ..StreamingConfig::default()
        };
        let result = probe_file(&path, &cfg);
        assert_eq!(result.source, "mp4-native");
        assert_eq!(result.duration_ms, Some(5000));
        assert_eq!(result.width, Some(1920));
        assert_eq!(result.container.as_deref(), Some("MP4"));
    }

    #[test]
    fn ffprobe_json_parsing() {
        let json = r#"{
          "streams": [
            {"codec_type":"video","codec_name":"hevc","width":3840,"height":2160,"avg_frame_rate":"24000/1001","duration":"120.5"},
            {"codec_type":"audio","codec_name":"eac3","bit_rate":"384000"}
          ],
          "format": {"format_name":"matroska,webm","duration":"120.500000","bit_rate":"15000000"}
        }"#;
        let parsed = parse_ffprobe_json(json, "mkv").unwrap();
        assert_eq!(parsed.video_codec.as_deref(), Some("H.265/HEVC"));
        assert_eq!(parsed.audio_codec.as_deref(), Some("E-AC-3"));
        assert_eq!(parsed.width, Some(3840));
        assert_eq!(parsed.height, Some(2160));
        assert_eq!(parsed.duration_ms, Some(120_500));
        assert_eq!(parsed.bitrate, Some(15_000_000));
        assert_eq!(parsed.container.as_deref(), Some("Matroska"));
        assert!((parsed.frame_rate.unwrap() - 23.976).abs() < 0.01);
    }

    #[test]
    fn codec_names() {
        assert_eq!(friendly_codec("h264"), "H.264");
        assert_eq!(friendly_codec("hevc"), "H.265/HEVC");
        assert_eq!(friendly_codec("ac3"), "AC-3");
    }
}
