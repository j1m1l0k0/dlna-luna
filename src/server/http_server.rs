//! Axum HTTP server setup, routing and middleware.

use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::Ordering;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use futures_util::StreamExt;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

use crate::core::state::SharedState;
use crate::dlna::soap::MAX_SOAP_BODY_BYTES;
use crate::server::{media_stream, routes};
use crate::UPNP_SERVER;

/// Shared state handed to every HTTP handler.
#[derive(Clone)]
pub struct HttpState {
    pub shared: Arc<SharedState>,
    /// Base URL advertised to clients, e.g. `http://192.168.1.10:8200`.
    pub base_url: String,
}

/// Limit concurrent in-flight requests according to `server.max_connections`.
async fn connection_guard(
    State(state): State<HttpState>,
    request: Request,
    next: Next,
) -> Response {
    let max = state
        .shared
        .config
        .read()
        .server
        .max_connections
        .clamp(1, 200) as u64;
    let counter = &state.shared.http.inflight;
    let mut current = counter.load(Ordering::Relaxed);
    loop {
        if current >= max {
            let mut response = (
                StatusCode::SERVICE_UNAVAILABLE,
                "Server is at its connection limit",
            )
                .into_response();
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
            return response;
        }
        match counter.compare_exchange_weak(
            current,
            current + 1,
            Ordering::AcqRel,
            Ordering::Relaxed,
        ) {
            Ok(_) => break,
            Err(actual) => current = actual,
        }
    }

    struct InflightGuard(Arc<SharedState>);
    impl Drop for InflightGuard {
        fn drop(&mut self) {
            self.0.http.inflight.fetch_sub(1, Ordering::AcqRel);
        }
    }
    let guard = InflightGuard(Arc::clone(&state.shared));
    state.shared.http.requests.fetch_add(1, Ordering::Relaxed);

    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    headers.insert(header::SERVER, HeaderValue::from_static(UPNP_SERVER));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );

    // Keep the in-flight slot for as long as the response body is being
    // streamed, so `server.max_connections` bounds concurrent transfers and
    // not just header generation. The guard is released when the body
    // finishes or the client disconnects (dropping the stream).
    let (parts, body) = response.into_parts();
    let stream = async_stream::stream! {
        let _guard = guard;
        let mut data = body.into_data_stream();
        while let Some(chunk) = data.next().await {
            yield chunk;
        }
    };
    Response::from_parts(parts, Body::from_stream(stream))
}

/// Build the complete application router.
pub fn build_router(state: HttpState) -> Router {
    Router::new()
        .route("/", get(routes::root_page))
        .route("/rootDesc.xml", get(routes::root_description))
        .route("/scpd/ContentDirectory.xml", get(routes::scpd_content_directory))
        .route("/scpd/ConnectionManager.xml", get(routes::scpd_connection_manager))
        .route(
            "/scpd/X_MS_MediaReceiverRegistrar.xml",
            get(routes::scpd_registrar),
        )
        .route("/ctl/ContentDirectory", post(routes::ctl_content_directory))
        .route("/ctl/ConnectionManager", post(routes::ctl_connection_manager))
        .route(
            "/ctl/X_MS_MediaReceiverRegistrar",
            post(routes::ctl_registrar),
        )
        .route("/media/{id}", get(media_stream::media_handler))
        .route("/media/{id}/{name}", get(media_stream::media_handler))
        .route("/transcode/{id}", get(media_stream::transcode_handler))
        .route(
            "/transcode/{id}/{name}",
            get(media_stream::transcode_handler),
        )
        .route("/icon.png", get(routes::icon_png))
        .route("/health", get(routes::health))
        .layer(DefaultBodyLimit::max(MAX_SOAP_BODY_BYTES))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            connection_guard,
        ))
        .with_state(state)
}

/// Bind the TCP listener for the HTTP server.
pub async fn bind_http(bind: IpAddr, port: u16) -> Result<TcpListener, String> {
    let addr = SocketAddr::new(bind, port);
    TcpListener::bind(addr)
        .await
        .map_err(|e| format!("Cannot bind HTTP server to {addr}: {e}"))
}

/// Serve HTTP requests until `cancel` is triggered, then shut down gracefully.
pub async fn run_http_server(
    listener: TcpListener,
    state: HttpState,
    cancel: CancellationToken,
) -> Result<(), String> {
    let local = listener
        .local_addr()
        .map(|a| a.to_string())
        .unwrap_or_else(|_| "unknown".into());
    tracing::info!(target: "dlna_luna::http", "HTTP server listening on http://{}", local);
    let router = build_router(state);
    let service = router.into_make_service_with_connect_info::<SocketAddr>();
    axum::serve(listener, service)
        .with_graceful_shutdown(async move {
            cancel.cancelled().await;
        })
        .await
        .map_err(|e| format!("HTTP server error: {e}"))?;
    tracing::info!(target: "dlna_luna::http", "HTTP server stopped");
    Ok(())
}
