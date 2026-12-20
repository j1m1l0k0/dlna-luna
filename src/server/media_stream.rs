//! Ranged media streaming and optional transcoding handlers.
//!
//! Media is addressed exclusively by database id. Before any bytes are read
//! the file path is re-canonicalized and verified to match the indexed path
//! and to live under its configured root, which defeats symlink swaps and
//! path traversal attempts. Files are streamed in bounded chunks with a fixed
//! memory footprint regardless of file size.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use axum::body::Body;
use axum::extract::{ConnectInfo, Path, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::Response;
use bytes::Bytes;
use futures_util::StreamExt;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_util::io::ReaderStream;

use crate::library::media_index::{MediaItem, MediaKind};
use crate::server::http_server::HttpState;
use crate::server::range_requests::{
    content_range, parse_range_header, unsatisfiable_content_range, RangeDecision,
};
use crate::streaming::session::{SessionGuard, SessionRequest};
use crate::streaming::transcoder::{self, TranscodeProcess};
use crate::utils::validation::{ascii_filename, normalize_canonical};

const DLNA_FLAGS: &str = "DLNA.ORG_FLAGS=01700000000000000000000000000000";
const TRANSFER_MODE_HEADER: &str = "transfermode.dlna.org";
const CONTENT_FEATURES_HEADER: &str = "contentfeatures.dlna.org";
const TIME_SEEK_HEADER: &str = "timeseekrange.dlna.org";

fn text_response(status: StatusCode, message: &str) -> Response {
    let mut response = Response::new(Body::from(message.to_string()));
    *response.status_mut() = status;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    response
}

fn content_features(item: &MediaItem, range_enabled: bool, transcoded: bool) -> String {
    let mut parts: Vec<String> = Vec::new();
    if !transcoded {
        if let Some(profile) = item.dlna_profile() {
            parts.push(format!("DLNA.ORG_PN={profile}"));
        }
    }
    parts.push(format!(
        "DLNA.ORG_OP={}",
        if range_enabled && !transcoded { "01" } else { "00" }
    ));
    parts.push(format!("DLNA.ORG_CI={}", if transcoded { "1" } else { "0" }));
    parts.push(DLNA_FLAGS.to_string());
    parts.join(";")
}

fn http_date_from_ms(ms: i64) -> String {
    let millis = ms.max(0) as u64;
    httpdate::fmt_http_date(UNIX_EPOCH + Duration::from_millis(millis))
}

fn parse_media_id(params: &HashMap<String, String>) -> Option<i64> {
    let raw = params.get("id")?;
    // Only plain decimal digits; rejects "+1", " 1", "1e3" and negatives.
    if raw.is_empty() || raw.len() > 18 || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let id = raw.parse::<i64>().ok()?;
    (id > 0).then_some(id)
}

struct VerifiedFile {
    item: MediaItem,
    canonical: std::path::PathBuf,
    file_len: u64,
}

/// Look up an item by id and verify its on-disk path is still safe.
async fn verify_item(state: &HttpState, id: i64) -> Result<VerifiedFile, Response> {
    let snapshot = state.shared.media_snapshot();
    let Some(item) = snapshot.item_by_id(id).cloned() else {
        return Err(text_response(StatusCode::NOT_FOUND, "Media item not found"));
    };
    drop(snapshot);

    let canonical = match tokio::fs::canonicalize(&item.path).await {
        Ok(path) => crate::utils::validation::strip_verbatim_prefix(path),
        Err(_) => return Err(text_response(StatusCode::NOT_FOUND, "Media file is no longer available")),
    };
    let expected = normalize_canonical(&item.path);
    let root = normalize_canonical(&item.root);
    if canonical != expected || !canonical.starts_with(&root) {
        tracing::warn!(
            target: "dlna_luna::http",
            "Refusing to serve '{}': resolved path escapes the indexed location",
            item.path.display()
        );
        return Err(text_response(StatusCode::FORBIDDEN, "Access denied"));
    }
    let meta = match tokio::fs::metadata(&canonical).await {
        Ok(m) if m.is_file() => m,
        _ => return Err(text_response(StatusCode::NOT_FOUND, "Media file is no longer available")),
    };
    Ok(VerifiedFile {
        item,
        canonical,
        file_len: meta.len(),
    })
}

/// `GET`/`HEAD /media/{id}` and `/media/{id}/{name}`.
pub async fn media_handler(
    State(state): State<HttpState>,
    ConnectInfo(remote): ConnectInfo<SocketAddr>,
    method: Method,
    headers: HeaderMap,
    Path(params): Path<HashMap<String, String>>,
) -> Response {
    let Some(id) = parse_media_id(&params) else {
        return text_response(StatusCode::NOT_FOUND, "Media item not found");
    };
    let is_head = method == Method::HEAD;
    if method != Method::GET && !is_head {
        return text_response(StatusCode::METHOD_NOT_ALLOWED, "Method not allowed");
    }

    let verified = match verify_item(&state, id).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let VerifiedFile {
        item,
        canonical,
        file_len,
    } = verified;

    let config = state.shared.config_snapshot();
    let range_enabled = config.streaming.range_requests;
    let range_header = headers
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok());
    let decision = if range_enabled {
        parse_range_header(range_header, file_len)
    } else {
        RangeDecision::Full
    };

    let (status, start, length, content_range_value) = match decision {
        RangeDecision::Unsatisfiable => {
            let mut response = text_response(
                StatusCode::RANGE_NOT_SATISFIABLE,
                "Requested range not satisfiable",
            );
            let h = response.headers_mut();
            if let Ok(v) = HeaderValue::from_str(&unsatisfiable_content_range(file_len)) {
                h.insert(header::CONTENT_RANGE, v);
            }
            h.insert(
                header::ACCEPT_RANGES,
                HeaderValue::from_static(if range_enabled { "bytes" } else { "none" }),
            );
            return response;
        }
        RangeDecision::Partial { start, end } => (
            StatusCode::PARTIAL_CONTENT,
            start,
            end - start + 1,
            Some(content_range(start, end, file_len)),
        ),
        RangeDecision::Full => (StatusCode::OK, 0, file_len, None),
    };

    let mut response_headers = HeaderMap::new();
    if let Ok(v) = HeaderValue::from_str(&item.mime) {
        response_headers.insert(header::CONTENT_TYPE, v);
    } else {
        response_headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/octet-stream"),
        );
    }
    response_headers.insert(header::CONTENT_LENGTH, HeaderValue::from(length));
    response_headers.insert(
        header::ACCEPT_RANGES,
        HeaderValue::from_static(if range_enabled { "bytes" } else { "none" }),
    );
    response_headers.insert(header::LAST_MODIFIED, HeaderValue::from_str(&http_date_from_ms(item.modified_ms)).unwrap_or(HeaderValue::from_static("Thu, 01 Jan 1970 00:00:00 GMT")));
    let disposition = format!("inline; filename=\"{}\"", ascii_filename(&item.name));
    if let Ok(v) = HeaderValue::from_str(&disposition) {
        response_headers.insert(header::CONTENT_DISPOSITION, v);
    }
    if let Some(cr) = content_range_value {
        if let Ok(v) = HeaderValue::from_str(&cr) {
            response_headers.insert(header::CONTENT_RANGE, v);
        }
    }
    response_headers.insert(TRANSFER_MODE_HEADER, HeaderValue::from_static("Streaming"));
    if let Ok(v) = HeaderValue::from_str(&content_features(&item, range_enabled, false)) {
        response_headers.insert(CONTENT_FEATURES_HEADER, v);
    }

    if is_head || length == 0 {
        let mut response = Response::new(Body::empty());
        *response.status_mut() = status;
        *response.headers_mut() = response_headers;
        return response;
    }

    let mut file = match tokio::fs::File::open(&canonical).await {
        Ok(f) => f,
        Err(_) => return text_response(StatusCode::NOT_FOUND, "Media file is no longer available"),
    };
    if start > 0 {
        if let Err(err) = file.seek(std::io::SeekFrom::Start(start)).await {
            tracing::warn!(target: "dlna_luna::http", "Seek failed for {}: {}", item.path.display(), err);
            return text_response(StatusCode::INTERNAL_SERVER_ERROR, "Could not read media file");
        }
    }

    let user_agent = headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .chars()
        .take(200)
        .collect::<String>();
    let Some(guard) = SessionGuard::start(
        &state.shared.sessions,
        config.streaming.max_sessions,
        SessionRequest {
            media_id: item.id,
            title: item.title.clone(),
            remote_addr: remote.to_string(),
            user_agent,
            total_bytes: length,
            transcoded: false,
            range_start: start,
            range_end: start + length - 1,
        },
    ) else {
        let mut response = text_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "Maximum number of concurrent streams reached",
        );
        response
            .headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from_static("2"));
        return response;
    };

    tracing::debug!(
        target: "dlna_luna::http",
        "Streaming '{}' to {} ({} bytes, range start {}, {})",
        item.title,
        remote,
        length,
        start,
        if range_enabled { "range enabled" } else { "range disabled" }
    );

    let chunk_size = (config.streaming.buffer_size_kb * 1024).clamp(16 * 1024, 256 * 1024);
    let counter = guard.bytes_sent_counter();
    let shared = Arc::clone(&state.shared);
    let reader = file.take(length);
    let stream = async_stream::stream! {
        let guard = guard;
        let mut reader = ReaderStream::with_capacity(reader, chunk_size);
        let mut sent: u64 = 0;
        let mut reported: u64 = 0;
        while let Some(chunk) = reader.next().await {
            match chunk {
                Ok(bytes) => {
                    let n = bytes.len() as u64;
                    sent += n;
                    counter.store(sent, Ordering::Relaxed);
                    shared.http.bytes_out.fetch_add(n, Ordering::Relaxed);
                    if sent.saturating_sub(reported) >= 512 * 1024 {
                        guard.report_progress(sent);
                        reported = sent;
                    }
                    yield Ok::<Bytes, std::io::Error>(bytes);
                }
                Err(err) => {
                    tracing::debug!(target: "dlna_luna::http", "Stream read error: {}", err);
                    yield Err(err);
                    break;
                }
            }
        }
        guard.report_progress(sent);
    };

    let mut response = Response::new(Body::from_stream(stream));
    *response.status_mut() = status;
    *response.headers_mut() = response_headers;
    response
}

/// `GET /transcode/{id}` and `/transcode/{id}/{name}`.
pub async fn transcode_handler(
    State(state): State<HttpState>,
    ConnectInfo(remote): ConnectInfo<SocketAddr>,
    method: Method,
    headers: HeaderMap,
    Path(params): Path<HashMap<String, String>>,
) -> Response {
    let Some(id) = parse_media_id(&params) else {
        return text_response(StatusCode::NOT_FOUND, "Media item not found");
    };
    let is_head = method == Method::HEAD;
    if method != Method::GET && !is_head {
        return text_response(StatusCode::METHOD_NOT_ALLOWED, "Method not allowed");
    }
    let config = state.shared.config_snapshot();
    if !config.streaming.transcoding_enabled {
        return text_response(StatusCode::NOT_FOUND, "Transcoding is disabled");
    }
    let verified = match verify_item(&state, id).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let VerifiedFile {
        item, canonical, ..
    } = verified;
    if item.kind != MediaKind::Video {
        return text_response(StatusCode::BAD_REQUEST, "Only video items can be transcoded");
    }
    if !transcoder::ffmpeg_available(&config.streaming) {
        return text_response(StatusCode::SERVICE_UNAVAILABLE, "FFmpeg is not available");
    }

    let start_seconds = headers
        .get(TIME_SEEK_HEADER)
        .and_then(|v| v.to_str().ok())
        .and_then(transcoder::parse_time_seek_start);

    let mut response_headers = HeaderMap::new();
    response_headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("video/mp4"));
    response_headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("none"));
    response_headers.insert(TRANSFER_MODE_HEADER, HeaderValue::from_static("Streaming"));
    if let Ok(v) = HeaderValue::from_str(&content_features(&item, false, true)) {
        response_headers.insert(CONTENT_FEATURES_HEADER, v);
    }
    if let Ok(v) = HeaderValue::from_str(&http_date_from_ms(item.modified_ms)) {
        response_headers.insert(header::LAST_MODIFIED, v);
    }
    let disposition = format!("inline; filename=\"{}.mp4\"", ascii_filename(&item.title));
    if let Ok(v) = HeaderValue::from_str(&disposition) {
        response_headers.insert(header::CONTENT_DISPOSITION, v);
    }

    if is_head {
        let mut response = Response::new(Body::empty());
        *response.status_mut() = StatusCode::OK;
        *response.headers_mut() = response_headers;
        return response;
    }

    let process = match TranscodeProcess::spawn(&canonical, start_seconds, &config.streaming) {
        Ok(p) => p,
        Err(err) => {
            tracing::warn!(target: "dlna_luna::transcode", "Cannot start FFmpeg: {}", err);
            return text_response(StatusCode::SERVICE_UNAVAILABLE, "FFmpeg could not be started");
        }
    };

    let user_agent = headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .chars()
        .take(200)
        .collect::<String>();
    let Some(guard) = SessionGuard::start(
        &state.shared.sessions,
        config.streaming.max_sessions,
        SessionRequest {
            media_id: item.id,
            title: format!("{} (transcoded)", item.title),
            remote_addr: remote.to_string(),
            user_agent,
            total_bytes: 0,
            transcoded: true,
            range_start: 0,
            range_end: 0,
        },
    ) else {
        let mut response = text_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "Maximum number of concurrent streams reached",
        );
        response
            .headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from_static("2"));
        return response;
    };

    tracing::info!(
        target: "dlna_luna::transcode",
        "Transcoding '{}' for {} (start {})",
        item.title,
        remote,
        start_seconds.map(|s| format!("{s:.1}s")).unwrap_or_else(|| "0s".into())
    );

    let TranscodeProcess { child, stdout } = process;
    let counter = guard.bytes_sent_counter();
    let shared = Arc::clone(&state.shared);
    let chunk_size = (config.streaming.buffer_size_kb * 1024).clamp(16 * 1024, 128 * 1024);
    let stream = async_stream::stream! {
        let guard = guard;
        // Keeping the child handle alive keeps FFmpeg running; dropping it
        // (client disconnect) kills the process because `kill_on_drop` is set.
        let child = child;
        let mut reader = ReaderStream::with_capacity(stdout, chunk_size);
        let mut sent: u64 = 0;
        let mut reported: u64 = 0;
        while let Some(chunk) = reader.next().await {
            match chunk {
                Ok(bytes) => {
                    let n = bytes.len() as u64;
                    sent += n;
                    counter.store(sent, Ordering::Relaxed);
                    shared.http.bytes_out.fetch_add(n, Ordering::Relaxed);
                    if sent.saturating_sub(reported) >= 512 * 1024 {
                        guard.report_progress(sent);
                        reported = sent;
                    }
                    yield Ok::<Bytes, std::io::Error>(bytes);
                }
                Err(err) => {
                    tracing::debug!(target: "dlna_luna::transcode", "FFmpeg stream ended with error: {}", err);
                    break;
                }
            }
        }
        guard.report_progress(sent);
        drop(child);
    };

    let mut response = Response::new(Body::from_stream(stream));
    *response.status_mut() = StatusCode::OK;
    *response.headers_mut() = response_headers;
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item() -> MediaItem {
        MediaItem {
            id: 1,
            object_id: "file:1".into(),
            parent_id: "0".into(),
            path: std::path::PathBuf::from("/media/movie.mp4"),
            root: std::path::PathBuf::from("/media"),
            name: "movie.mp4".into(),
            title: "Movie".into(),
            size: 1000,
            modified_ms: 0,
            mime: "video/mp4".into(),
            kind: MediaKind::Video,
            duration_ms: Some(1000),
            width: Some(1280),
            height: Some(720),
            video_codec: Some("H.264".into()),
            audio_codec: Some("AAC".into()),
            container: Some("MP4".into()),
            bitrate: None,
            frame_rate: None,
        }
    }

    #[test]
    fn parses_ids_strictly() {
        let mut params = HashMap::new();
        params.insert("id".to_string(), "42".to_string());
        assert_eq!(parse_media_id(&params), Some(42));
        for bad in ["0", "-1", "+1", " 1", "1e2", "abc", "", "999999999999999999999"] {
            params.insert("id".to_string(), bad.to_string());
            assert_eq!(parse_media_id(&params), None, "should reject {bad:?}");
        }
        params.remove("id");
        assert_eq!(parse_media_id(&params), None);
    }

    #[test]
    fn content_features_reflect_range_and_transcode() {
        let it = item();
        let direct = content_features(&it, true, false);
        assert!(direct.contains("DLNA.ORG_PN=AVC_MP4_MP_HD_720p_AAC"));
        assert!(direct.contains("DLNA.ORG_OP=01"));
        assert!(direct.contains("DLNA.ORG_CI=0"));
        let no_range = content_features(&it, false, false);
        assert!(no_range.contains("DLNA.ORG_OP=00"));
        let transcode = content_features(&it, true, true);
        assert!(transcode.contains("DLNA.ORG_OP=00"));
        assert!(transcode.contains("DLNA.ORG_CI=1"));
        assert!(!transcode.contains("DLNA.ORG_PN"));
    }
}
