//! Non-media HTTP routes: presentation page, device/service descriptions,
//! SOAP control endpoints, icon and health check.

use std::sync::OnceLock;

use axum::body::Body;
use axum::extract::State;
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::Response;
use bytes::Bytes;

use crate::core::errors::{UpnpErrorCode, UpnpFault};
use crate::dlna::device_description::{
    connection_manager_scpd, content_directory_scpd, device_description_xml, registrar_scpd,
    DeviceInfo,
};
use crate::dlna::soap::{self, DispatchContext};
use crate::dlna::xml::escape_text;
use crate::server::http_server::HttpState;
use crate::utils::icon;
use crate::{PRODUCT_NAME, VERSION};

fn xml_response(status: StatusCode, body: String) -> Response {
    let mut response = Response::new(Body::from(body));
    *response.status_mut() = status;
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/xml; charset=\"utf-8\""),
    );
    headers.insert("EXT", HeaderValue::from_static(""));
    response
}

fn fault_response(fault: &UpnpFault) -> Response {
    xml_response(StatusCode::INTERNAL_SERVER_ERROR, soap::fault_envelope(fault))
}

/// `GET /` — small presentation page for browsers.
pub async fn root_page(State(state): State<HttpState>) -> Response {
    let config = state.shared.config_snapshot();
    let media = state.shared.media_snapshot();
    let name = escape_text(&config.server.friendly_name);
    let html = format!(
        "<!DOCTYPE html><html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
         <title>{name}</title><style>body{{font-family:system-ui,Segoe UI,sans-serif;background:#101827;color:#e5e7eb;margin:0;padding:2rem;line-height:1.5}}\
         main{{max-width:44rem;margin:0 auto}}h1{{margin:0 0 .25rem}}a{{color:#7dd3fc}}.card{{background:#1b2436;border:1px solid #2c3850;border-radius:.75rem;padding:1rem 1.25rem;margin:1rem 0}}\
         code{{background:#0b1220;padding:.1rem .35rem;border-radius:.3rem}}</style></head><body><main>\
         <h1>{name}</h1><p>{product} {version} — UPnP/DLNA MediaServer</p>\
         <div class=\"card\"><p><strong>{items}</strong> media item(s) indexed in <strong>{folders}</strong> folder(s).</p>\
         <p>This is a DLNA media server. Open it from a DLNA client on your local network, or inspect the \
         <a href=\"/rootDesc.xml\">device description</a>.</p>\
         <p>Service descriptions: <a href=\"/scpd/ContentDirectory.xml\">ContentDirectory</a> · \
         <a href=\"/scpd/ConnectionManager.xml\">ConnectionManager</a></p></div>\
         <p>Endpoints: <code>/rootDesc.xml</code> · <code>/ctl/ContentDirectory</code> · <code>/ctl/ConnectionManager</code> · <code>/media/{{id}}</code> · <code>/health</code></p>\
         </main></body></html>",
        product = PRODUCT_NAME,
        version = VERSION,
        items = media.items.len(),
        folders = media.folders.len(),
    );
    let mut response = Response::new(Body::from(html));
    *response.status_mut() = StatusCode::OK;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    response
}

/// `GET /rootDesc.xml` — UPnP device description.
pub async fn root_description(State(state): State<HttpState>) -> Response {
    let config = state.shared.config_snapshot();
    let info = DeviceInfo::from_config(&config, &state.base_url);
    xml_response(StatusCode::OK, device_description_xml(&info))
}

/// `GET /scpd/ContentDirectory.xml`.
pub async fn scpd_content_directory() -> Response {
    xml_response(StatusCode::OK, content_directory_scpd().to_string())
}

/// `GET /scpd/ConnectionManager.xml`.
pub async fn scpd_connection_manager() -> Response {
    xml_response(StatusCode::OK, connection_manager_scpd().to_string())
}

/// `GET /scpd/X_MS_MediaReceiverRegistrar.xml`.
pub async fn scpd_registrar() -> Response {
    xml_response(StatusCode::OK, registrar_scpd().to_string())
}

async fn handle_control(
    state: HttpState,
    headers: &HeaderMap,
    body: &Bytes,
    expected_service: &str,
) -> Response {
    let header_value = headers
        .get("soapaction")
        .and_then(|v| v.to_str().ok());

    let (header_service, header_action) = match header_value {
        Some(value) => match soap::parse_soap_action_header(value) {
            Some((service, action)) => (Some(service), Some(action)),
            None => {
                return fault_response(&UpnpFault::with_description(
                    UpnpErrorCode::InvalidAction,
                    "Malformed SOAPAction header",
                ))
            }
        },
        None => (None, None),
    };

    let Ok(body_str) = std::str::from_utf8(body) else {
        return fault_response(&UpnpFault::with_description(
            UpnpErrorCode::InvalidArgs,
            "SOAP body is not valid UTF-8",
        ));
    };

    let request = match soap::parse_soap_request(header_service.as_deref(), body_str) {
        Ok(req) => req,
        Err(fault) => {
            tracing::debug!(
                target: "dlna_luna::soap",
                "Rejected malformed SOAP request: {} ({})",
                fault.code as u16,
                fault.description
            );
            return fault_response(&fault);
        }
    };

    if let Some(action) = header_action.as_deref() {
        if action != request.action {
            return fault_response(&UpnpFault::with_description(
                UpnpErrorCode::InvalidAction,
                "SOAPAction header does not match the action in the body",
            ));
        }
    }

    let canonical = soap::canonical_service_type(&request.service_type);
    if !canonical
        .to_ascii_lowercase()
        .contains(expected_service)
    {
        return fault_response(&UpnpFault::with_description(
            UpnpErrorCode::InvalidAction,
            "Action does not belong to this control endpoint",
        ));
    }

    let ctx = DispatchContext {
        shared: &state.shared,
        base_url: &state.base_url,
    };
    match soap::dispatch(&ctx, &request) {
        Ok(args) => {
            tracing::debug!(
                target: "dlna_luna::soap",
                "Handled {}#{}",
                canonical,
                request.action
            );
            xml_response(
                StatusCode::OK,
                soap::success_envelope(canonical, &request.action, &args),
            )
        }
        Err(fault) => {
            tracing::debug!(
                target: "dlna_luna::soap",
                "{}#{} failed: {} ({})",
                canonical,
                request.action,
                fault.code as u16,
                fault.description
            );
            fault_response(&fault)
        }
    }
}

/// `POST /ctl/ContentDirectory`.
pub async fn ctl_content_directory(
    State(state): State<HttpState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    handle_control(state, &headers, &body, ":service:contentdirectory:").await
}

/// `POST /ctl/ConnectionManager`.
pub async fn ctl_connection_manager(
    State(state): State<HttpState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    handle_control(state, &headers, &body, ":service:connectionmanager:").await
}

/// `POST /ctl/X_MS_MediaReceiverRegistrar`.
pub async fn ctl_registrar(
    State(state): State<HttpState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    handle_control(state, &headers, &body, "x_ms_mediareceiverregistrar").await
}

/// `GET /icon.png`.
pub async fn icon_png() -> Response {
    static ICON: OnceLock<Bytes> = OnceLock::new();
    let bytes = ICON
        .get_or_init(|| Bytes::from(icon::png_bytes(64).unwrap_or_default()))
        .clone();
    let mut response = Response::new(Body::from(bytes));
    *response.status_mut() = StatusCode::OK;
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("image/png"));
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=86400"),
    );
    response
}

/// `GET /health` — lightweight JSON status.
pub async fn health(State(state): State<HttpState>) -> Response {
    let server = state.shared.server_snapshot();
    let body = serde_json::json!({
        "status": "ok",
        "product": PRODUCT_NAME,
        "version": VERSION,
        "server_running": server.running,
        "media_items": state.shared.media.read().items.len(),
        "active_sessions": state.shared.active_session_count(),
        "uptime_seconds": state.shared.uptime_seconds(),
    })
    .to_string();
    let mut response = Response::new(Body::from(body));
    *response.status_mut() = StatusCode::OK;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    response
}
