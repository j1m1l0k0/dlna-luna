//! Integration tests for HTTP media streaming: GET/HEAD, Range requests,
//! connection and session limits, path containment and the transcode endpoint.

mod common;

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use common::{read_http_headers, TestServer};
use dlna_luna::library::media_index::LibrarySnapshot;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;

/// Deterministic byte pattern so partial reads can be verified exactly.
fn pattern(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| ((i.wrapping_mul(31) + seed as usize) % 251) as u8)
        .collect()
}

async fn wait_until<F: FnMut() -> bool>(timeout: Duration, mut check: F) -> bool {
    let start = tokio::time::Instant::now();
    loop {
        if check() {
            return true;
        }
        if start.elapsed() >= timeout {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

#[tokio::test]
async fn get_full_mp4_streams_exact_bytes_with_dlna_headers() {
    let data = pattern(300 * 1024, 7);
    let server = TestServer::start(&[("Movies/My Movie.mp4", &data)]).await;
    let item = server.shared.media_snapshot().items[0].clone();
    assert_eq!(item.id, 1);
    assert_eq!(item.title, "My Movie");

    let url = format!("{}/media/{}/My%20Movie.mp4", server.base_url, item.id);
    let response = server.client.get(&url).send().await.expect("GET media");
    assert_eq!(response.status(), 200);

    let headers = response.headers().clone();
    assert_eq!(headers.get("content-type").unwrap(), "video/mp4");
    assert_eq!(
        headers.get("content-length").unwrap().to_str().unwrap(),
        data.len().to_string()
    );
    assert_eq!(headers.get("accept-ranges").unwrap(), "bytes");
    assert_eq!(headers.get("transfermode.dlna.org").unwrap(), "Streaming");
    assert_eq!(headers.get("x-content-type-options").unwrap(), "nosniff");
    assert!(headers
        .get("server")
        .unwrap()
        .to_str()
        .unwrap()
        .starts_with("Windows/10.0 UPnP/1.0"));
    let features = headers
        .get("contentfeatures.dlna.org")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(features.contains("DLNA.ORG_OP=01"), "features: {features}");
    assert!(features.contains("DLNA.ORG_CI=0"), "features: {features}");
    assert!(
        features.contains("DLNA.ORG_FLAGS=01700000000000000000000000000000"),
        "features: {features}"
    );
    // No codec metadata was indexed, so the server must not claim a DLNA profile.
    assert!(!features.contains("DLNA.ORG_PN="), "features: {features}");
    assert!(headers
        .get("content-disposition")
        .unwrap()
        .to_str()
        .unwrap()
        .contains("inline"));
    assert!(headers.get("last-modified").is_some());

    let body = response.bytes().await.expect("read body");
    assert_eq!(body.len(), data.len());
    assert_eq!(body.as_ref(), data.as_slice());

    // Byte accounting and session cleanup.
    assert_eq!(
        server.shared.http.bytes_out.load(Ordering::Relaxed),
        data.len() as u64
    );
    assert!(server.shared.http.requests.load(Ordering::Relaxed) >= 1);
    assert!(wait_until(Duration::from_secs(2), || {
        server.shared.active_session_count() == 0
    })
    .await);

    // The bare `/media/{id}` route works too.
    let bare = server
        .client
        .get(format!("{}/media/{}", server.base_url, item.id))
        .send()
        .await
        .unwrap();
    assert_eq!(bare.status(), 200);
    assert_eq!(bare.bytes().await.unwrap().len(), data.len());

    server.stop().await;
}

#[tokio::test]
async fn head_returns_headers_without_body_or_session() {
    let data = pattern(64 * 1024, 3);
    let server = TestServer::start(&[("clip.mp4", &data)]).await;
    let url = format!("{}/media/1/clip.mp4", server.base_url);

    let response = server.client.head(&url).send().await.expect("HEAD media");
    assert_eq!(response.status(), 200);
    let headers = response.headers().clone();
    assert_eq!(headers.get("content-type").unwrap(), "video/mp4");
    assert_eq!(
        headers.get("content-length").unwrap().to_str().unwrap(),
        data.len().to_string()
    );
    assert_eq!(headers.get("accept-ranges").unwrap(), "bytes");
    assert!(headers.get("contentfeatures.dlna.org").is_some());
    let body = response.bytes().await.unwrap();
    assert!(body.is_empty(), "HEAD must not return a body");
    assert_eq!(server.shared.http.bytes_out.load(Ordering::Relaxed), 0);
    assert_eq!(server.shared.active_session_count(), 0);

    // HEAD with a Range header reports 206 and the partial length, still no body.
    let partial = server
        .client
        .head(&url)
        .header("Range", "bytes=0-9")
        .send()
        .await
        .unwrap();
    assert_eq!(partial.status(), 206);
    assert_eq!(partial.headers().get("content-length").unwrap(), "10");
    assert_eq!(
        partial.headers().get("content-range").unwrap(),
        &format!("bytes 0-9/{}", data.len())
    );
    assert!(partial.bytes().await.unwrap().is_empty());

    server.stop().await;
}

#[tokio::test]
async fn range_requests_return_partial_content() {
    let data = pattern(10_000, 11);
    let len = data.len();
    let server = TestServer::start(&[("song.mp3", &data)]).await;
    let url = format!("{}/media/1/song.mp3", server.base_url);
    let get_range = |range: &'static str| {
        let client = server.client.clone();
        let url = url.clone();
        async move {
            client
                .get(&url)
                .header("Range", range)
                .send()
                .await
                .expect("range request")
        }
    };

    // Explicit start and end.
    let resp = get_range("bytes=0-99").await;
    assert_eq!(resp.status(), 206);
    assert_eq!(resp.headers().get("content-type").unwrap(), "audio/mpeg");
    assert_eq!(resp.headers().get("content-length").unwrap(), "100");
    assert_eq!(
        resp.headers().get("content-range").unwrap().to_str().unwrap(),
        format!("bytes 0-99/{len}")
    );
    assert_eq!(resp.headers().get("accept-ranges").unwrap(), "bytes");
    assert_eq!(resp.bytes().await.unwrap().as_ref(), &data[0..100]);

    // Open-ended range.
    let resp = get_range("bytes=2500-").await;
    assert_eq!(resp.status(), 206);
    assert_eq!(
        resp.headers().get("content-range").unwrap().to_str().unwrap(),
        format!("bytes 2500-{}/{len}", len - 1)
    );
    assert_eq!(resp.bytes().await.unwrap().as_ref(), &data[2500..]);

    // Suffix range (last 50 bytes).
    let resp = get_range("bytes=-50").await;
    assert_eq!(resp.status(), 206);
    assert_eq!(
        resp.headers().get("content-range").unwrap().to_str().unwrap(),
        format!("bytes {}-{}/{len}", len - 50, len - 1)
    );
    assert_eq!(resp.bytes().await.unwrap().as_ref(), &data[len - 50..]);

    // End beyond EOF is clamped to the last byte.
    let resp = get_range("bytes=9000-999999999").await;
    assert_eq!(resp.status(), 206);
    assert_eq!(
        resp.headers().get("content-range").unwrap().to_str().unwrap(),
        format!("bytes 9000-{}/{len}", len - 1)
    );
    assert_eq!(resp.bytes().await.unwrap().as_ref(), &data[9000..]);

    // A single-byte range.
    let resp = get_range("bytes=123-123").await;
    assert_eq!(resp.status(), 206);
    assert_eq!(resp.headers().get("content-length").unwrap(), "1");
    assert_eq!(resp.bytes().await.unwrap().as_ref(), &data[123..124]);

    // Multi-range requests are not supported: the header is ignored and the
    // full representation is served with 200.
    let resp = get_range("bytes=0-10,20-30").await;
    assert_eq!(resp.status(), 200);
    assert!(resp.headers().get("content-range").is_none());
    assert_eq!(resp.bytes().await.unwrap().len(), len);

    // Garbage ranges are ignored as well.
    let resp = get_range("items=0-5").await;
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.bytes().await.unwrap().len(), len);

    // Every partial response accounted for its bytes.
    assert_eq!(
        server.shared.http.bytes_out.load(Ordering::Relaxed),
        (100 + (len - 2500) + 50 + (len - 9000) + 1 + len + len) as u64
    );

    server.stop().await;
}

#[tokio::test]
async fn unsatisfiable_range_returns_416_with_content_range() {
    let data = pattern(1000, 5);
    let server = TestServer::start(&[("clip.mp4", &data)]).await;
    let url = format!("{}/media/1/clip.mp4", server.base_url);

    for range in ["bytes=1000-", "bytes=5000-6000", "bytes=-0"] {
        let resp = server
            .client
            .get(&url)
            .header("Range", range)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 416, "range {range}");
        assert_eq!(
            resp.headers().get("content-range").unwrap().to_str().unwrap(),
            "bytes */1000",
            "range {range}"
        );
        assert_eq!(resp.headers().get("accept-ranges").unwrap(), "bytes");
        let _ = resp.bytes().await.unwrap();
    }
    assert_eq!(server.shared.http.bytes_out.load(Ordering::Relaxed), 0);
    server.stop().await;
}

#[tokio::test]
async fn range_disabled_ignores_range_header() {
    let data = pattern(5000, 9);
    let server = TestServer::start_with(
        |cfg| {
            cfg.streaming.range_requests = false;
        },
        &[("clip.mp4", &data)],
    )
    .await;
    let url = format!("{}/media/1/clip.mp4", server.base_url);

    let resp = server
        .client
        .get(&url)
        .header("Range", "bytes=0-99")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert!(resp.headers().get("content-range").is_none());
    assert_eq!(resp.headers().get("accept-ranges").unwrap(), "none");
    let features = resp
        .headers()
        .get("contentfeatures.dlna.org")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(features.contains("DLNA.ORG_OP=00"), "features: {features}");
    assert_eq!(resp.bytes().await.unwrap().len(), data.len());

    // Even a would-be-unsatisfiable range is served in full.
    let resp = server
        .client
        .get(&url)
        .header("Range", "bytes=999999-")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.bytes().await.unwrap().len(), data.len());

    server.stop().await;
}

#[tokio::test]
async fn missing_invalid_and_deleted_media_return_404() {
    let data = pattern(2048, 1);
    let server = TestServer::start(&[("gone.mp4", &data)]).await;
    let base = &server.base_url;

    for path in [
        "/media/999",
        "/media/0",
        "/media/-1",
        "/media/abc",
        "/media/1e3",
        "/media/999/missing.mp4", // unknown id with a name suffix
    ] {
        let resp = server.client.get(format!("{base}{path}")).send().await.unwrap();
        assert_eq!(resp.status(), 404, "path {path}");
    }

    // Unsupported methods on a media route.
    let resp = server
        .client
        .post(format!("{base}/media/1"))
        .body("x")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 405);

    // A file that disappeared after indexing is reported as gone, not served.
    let item = server.shared.media_snapshot().items[0].clone();
    std::fs::remove_file(&item.path).unwrap();
    let resp = server
        .client
        .get(format!("{base}/media/{}", item.id))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 404);

    server.stop().await;
}

#[tokio::test]
async fn media_outside_its_indexed_root_is_forbidden() {
    let data = pattern(4096, 2);
    let server = TestServer::start(&[("movie.mp4", &data)]).await;
    let item = server.shared.media_snapshot().items[0].clone();

    // Publish a snapshot where the item's recorded root no longer contains its
    // path (simulates a tampered or stale index entry).
    let mut crafted = LibrarySnapshot::default();
    let mut escaped = item.clone();
    escaped.root = server.dir.path().join("different-root");
    crafted.items.push(escaped);
    crafted.revision = 2;
    *server.shared.media.write() = Arc::new(crafted);

    let resp = server
        .client
        .get(format!("{}/media/{}", server.base_url, item.id))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 403);
    assert_eq!(server.shared.http.bytes_out.load(Ordering::Relaxed), 0);

    server.stop().await;
}

#[tokio::test]
async fn concurrent_requests_respect_connection_limit() {
    // Large enough that the server cannot buffer the whole response in the
    // loopback socket buffers while the client refuses to read the body.
    let big = vec![0x5Au8; 4 * 1024 * 1024];
    let server = TestServer::start_with(
        |cfg| {
            cfg.server.max_connections = 1;
        },
        &[("big.mp4", big.as_slice())],
    )
    .await;
    let url = format!("{}/media/1/big.mp4", server.base_url);

    let mut raw = TcpStream::connect(server.addr).await.expect("connect raw");
    raw.write_all(
        format!("GET /media/1/big.mp4 HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
            .as_bytes(),
    )
    .await
    .unwrap();
    let head = read_http_headers(&mut raw).await;
    assert!(head.starts_with("HTTP/1.1 200"), "unexpected head: {head}");
    assert_eq!(server.shared.http.inflight.load(Ordering::Relaxed), 1);

    // The only in-flight slot is held by the unfinished body stream.
    let second = server.client.get(&url).send().await.unwrap();
    assert_eq!(second.status(), 503);
    assert_eq!(second.headers().get("retry-after").unwrap(), "1");
    let _ = second.bytes().await.unwrap();

    // Dropping the raw connection releases the slot.
    drop(raw);
    let mut released = false;
    for _ in 0..100 {
        let resp = server
            .client
            .get(format!("{}/health", server.base_url))
            .send()
            .await
            .unwrap();
        if resp.status() == 200 {
            released = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert!(released, "connection slot was not released after disconnect");
    assert_eq!(server.shared.http.inflight.load(Ordering::Relaxed), 0);

    // A full read now succeeds.
    let ok = server.client.get(&url).send().await.unwrap();
    assert_eq!(ok.status(), 200);
    assert_eq!(ok.bytes().await.unwrap().len(), big.len());

    server.stop().await;
}

#[tokio::test]
async fn concurrent_stream_limit_returns_503_with_retry_after() {
    let big = vec![0x3Cu8; 4 * 1024 * 1024];
    let small = pattern(4096, 4);
    let server = TestServer::start_with(
        |cfg| {
            cfg.streaming.max_sessions = 1;
        },
        &[("big.mp4", big.as_slice()), ("small.mp4", &small)],
    )
    .await;
    let snapshot = server.shared.media_snapshot();
    let big_id = snapshot.items.iter().find(|i| i.title == "big").unwrap().id;
    let small_id = snapshot.items.iter().find(|i| i.title == "small").unwrap().id;
    drop(snapshot);
    let small_url = format!("{}/media/{small_id}/small.mp4", server.base_url);

    let mut raw = TcpStream::connect(server.addr).await.expect("connect raw");
    raw.write_all(
        format!("GET /media/{big_id} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
            .as_bytes(),
    )
    .await
    .unwrap();
    let head = read_http_headers(&mut raw).await;
    assert!(head.starts_with("HTTP/1.1 200"), "unexpected head: {head}");

    // The first stream is still active and occupies the only session slot.
    assert!(wait_until(Duration::from_secs(2), || {
        server.shared.active_session_count() == 1
    })
    .await);
    let sessions = server.shared.sessions.read();
    let active = sessions.active.values().next().cloned().expect("active session");
    assert_eq!(active.media_id, big_id);
    assert_eq!(active.total_bytes, big.len() as u64);
    drop(sessions);

    let blocked = server.client.get(&small_url).send().await.unwrap();
    assert_eq!(blocked.status(), 503);
    assert_eq!(blocked.headers().get("retry-after").unwrap(), "2");
    let _ = blocked.bytes().await.unwrap();

    // Disconnecting ends the session and frees the slot.
    drop(raw);
    assert!(wait_until(Duration::from_secs(3), || {
        server.shared.active_session_count() == 0
    })
    .await);

    let ok = server.client.get(&small_url).send().await.unwrap();
    assert_eq!(ok.status(), 200);
    assert_eq!(ok.bytes().await.unwrap().as_ref(), small.as_slice());
    assert!(wait_until(Duration::from_secs(2), || {
        server.shared.active_session_count() == 0
    })
    .await);

    server.stop().await;
}

#[tokio::test]
async fn transcode_endpoint_degrades_gracefully_without_ffmpeg() {
    let video = pattern(8192, 6);
    let audio = pattern(4096, 8);
    // Default configuration: transcoding disabled.
    let server = TestServer::start(&[("movie.mkv", &video), ("song.mp3", &audio)]).await;
    let snapshot = server.shared.media_snapshot();
    let video_id = snapshot.items.iter().find(|i| i.title == "movie").unwrap().id;
    let audio_id = snapshot.items.iter().find(|i| i.title == "song").unwrap().id;
    drop(snapshot);

    let disabled = server
        .client
        .get(format!("{}/transcode/{video_id}/movie.mp4", server.base_url))
        .send()
        .await
        .unwrap();
    assert_eq!(disabled.status(), 404);
    assert!(disabled.text().await.unwrap().contains("disabled"));

    // Enable transcoding with an FFmpeg binary that does not exist.
    {
        let mut cfg = server.shared.config.write();
        cfg.streaming.transcoding_enabled = true;
        cfg.streaming.ffmpeg_path = "definitely-not-a-real-ffmpeg-binary-xyz".into();
    }

    // Video item: FFmpeg is unavailable -> 503 with a clear message.
    let missing = server
        .client
        .get(format!("{}/transcode/{video_id}/movie.mp4", server.base_url))
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), 503);
    assert!(missing.text().await.unwrap().contains("FFmpeg"));

    // Non-video items are rejected before FFmpeg is consulted.
    let not_video = server
        .client
        .get(format!("{}/transcode/{audio_id}/song.mp4", server.base_url))
        .send()
        .await
        .unwrap();
    assert_eq!(not_video.status(), 400);

    // HEAD is validated the same way.
    let head = server
        .client
        .head(format!("{}/transcode/{video_id}/movie.mp4", server.base_url))
        .send()
        .await
        .unwrap();
    assert_eq!(head.status(), 503);

    // Unknown IDs are always 404.
    let unknown = server
        .client
        .get(format!("{}/transcode/9999/none.mp4", server.base_url))
        .send()
        .await
        .unwrap();
    assert_eq!(unknown.status(), 404);

    assert_eq!(server.shared.http.bytes_out.load(Ordering::Relaxed), 0);
    server.stop().await;
}
