//! Optional FFmpeg transcoding pipeline.
//!
//! FFmpeg output is streamed directly from its stdout pipe to the HTTP client
//! (fragmented MP4, chunked transfer). Nothing is buffered to disk or memory.
//! The child process has `kill_on_drop(true)`, so a client disconnect or server
//! shutdown terminates FFmpeg immediately.

use std::path::Path;
use std::process::Stdio;

use tokio::process::{Child, ChildStdout, Command};

use crate::core::config::StreamingConfig;
use crate::utils::validation::command_exists;

/// Whether transcoding is configured and the FFmpeg binary can be found.
pub fn ffmpeg_available(config: &StreamingConfig) -> bool {
    !config.ffmpeg_path.trim().is_empty() && command_exists(&config.ffmpeg_path)
}

/// Build the FFmpeg argument list for streaming a file as fragmented MP4.
pub fn build_ffmpeg_args(path: &Path, start_seconds: Option<f64>, config: &StreamingConfig) -> Vec<String> {
    let mut args: Vec<String> = vec!["-hide_banner".into(), "-loglevel".into(), "error".into(), "-nostdin".into()];
    if let Some(start) = start_seconds {
        if start.is_finite() && start > 0.0 {
            args.push("-ss".into());
            args.push(format!("{start:.3}"));
        }
    }
    args.push("-i".into());
    args.push(path.to_string_lossy().to_string());

    let video_kbps = config.transcode_video_bitrate_kbps.clamp(200, 50_000);
    let audio_kbps = config.transcode_audio_bitrate_kbps.clamp(32, 512);

    args.extend([
        "-map".into(),
        "0:v:0?".into(),
        "-map".into(),
        "0:a:0?".into(),
        "-c:v".into(),
        "libx264".into(),
        "-preset".into(),
        "veryfast".into(),
        "-profile:v".into(),
        "main".into(),
        "-pix_fmt".into(),
        "yuv420p".into(),
        "-b:v".into(),
        format!("{video_kbps}k"),
        "-maxrate".into(),
        format!("{video_kbps}k"),
        "-bufsize".into(),
        format!("{}k", video_kbps.saturating_mul(2)),
        "-c:a".into(),
        "aac".into(),
        "-b:a".into(),
        format!("{audio_kbps}k"),
        "-ac".into(),
        "2".into(),
        // Fragmented MP4 lets players start before transcoding finishes.
        "-movflags".into(),
        "frag_keyframe+empty_moov+default_base_moof".into(),
        "-f".into(),
        "mp4".into(),
        "pipe:1".into(),
    ]);
    args
}

/// A running FFmpeg process whose stdout is the transcoded MP4 stream.
pub struct TranscodeProcess {
    pub child: Child,
    pub stdout: ChildStdout,
}

impl TranscodeProcess {
    /// Spawn FFmpeg for `path`. Fails fast when the binary is missing.
    pub fn spawn(
        path: &Path,
        start_seconds: Option<f64>,
        config: &StreamingConfig,
    ) -> Result<Self, String> {
        if !ffmpeg_available(config) {
            return Err(format!(
                "FFmpeg was not found at '{}'",
                config.ffmpeg_path
            ));
        }
        let args = build_ffmpeg_args(path, start_seconds, config);
        let mut cmd = Command::new(&config.ffmpeg_path);
        cmd.args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(windows)]
        {
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("could not start FFmpeg: {e}"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "FFmpeg stdout pipe unavailable".to_string())?;
        if let Some(stderr) = child.stderr.take() {
            // Drain stderr so FFmpeg never blocks on a full pipe; keep only a
            // bounded tail for error reporting.
            tokio::spawn(async move {
                use tokio::io::AsyncReadExt;
                let mut stderr = stderr;
                let mut buf = Vec::new();
                let mut chunk = [0u8; 1024];
                loop {
                    match stderr.read(&mut chunk).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            buf.extend_from_slice(&chunk[..n]);
                            if buf.len() > 8192 {
                                let drop_len = buf.len() - 4096;
                                buf.drain(..drop_len);
                            }
                        }
                    }
                }
                if !buf.is_empty() {
                    let text = String::from_utf8_lossy(&buf);
                    let tail = text.trim();
                    if !tail.is_empty() {
                        tracing::debug!(target: "dlna_luna::transcode", "FFmpeg: {}", tail);
                    }
                }
            });
        }
        Ok(Self { child, stdout })
    }
}

/// Parse the start offset in seconds from a `TimeSeekRange.dlna.org` header
/// such as `npt=12.5-` or `npt=00:01:30.000-`.
pub fn parse_time_seek_start(header: &str) -> Option<f64> {
    let value = header.trim();
    let npt = value.strip_prefix("npt=").or_else(|| value.strip_prefix("NPT="))?;
    let start = npt.split('-').next()?.trim();
    if start.is_empty() {
        return None;
    }
    let seconds = if start.contains(':') {
        let parts: Vec<&str> = start.split(':').collect();
        if parts.len() != 3 {
            return None;
        }
        let h: f64 = parts[0].parse().ok()?;
        let m: f64 = parts[1].parse().ok()?;
        let s: f64 = parts[2].parse().ok()?;
        if h < 0.0 || m < 0.0 || s < 0.0 || m >= 60.0 || s >= 60.0 {
            return None;
        }
        h * 3600.0 + m * 60.0 + s
    } else {
        start.parse::<f64>().ok()?
    };
    if seconds.is_finite() && seconds >= 0.0 {
        Some(seconds)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ffmpeg_args_include_mp4_streaming_flags() {
        let cfg = StreamingConfig::default();
        let args = build_ffmpeg_args(Path::new("/media/movie.mkv"), Some(12.5), &cfg);
        let joined = args.join(" ");
        assert!(joined.contains("-ss 12.500"));
        assert!(joined.contains("-i /media/movie.mkv"));
        assert!(joined.contains("-c:v libx264"));
        assert!(joined.contains("-c:a aac"));
        assert!(joined.contains("frag_keyframe+empty_moov+default_base_moof"));
        assert!(joined.ends_with("pipe:1"));
    }

    #[test]
    fn time_seek_header_parsing() {
        assert_eq!(parse_time_seek_start("npt=12.5-"), Some(12.5));
        assert_eq!(parse_time_seek_start("npt=00:01:30.000-"), Some(90.0));
        assert_eq!(parse_time_seek_start("npt=0-30"), Some(0.0));
        assert_eq!(parse_time_seek_start("garbage"), None);
        assert_eq!(parse_time_seek_start("npt=abc-"), None);
    }
}
