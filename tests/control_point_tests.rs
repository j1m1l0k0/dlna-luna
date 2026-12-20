//! Integration tests for the DLNA control point against a simulated UPnP
//! MediaRenderer implemented with Axum.
//!
//! The simulator speaks real SOAP over HTTP: it parses incoming SOAP action
//! envelopes, validates the `SOAPAction` header, keeps transport/volume/mute
//! state and returns genuine SOAP responses or UPnP faults.

mod common;

use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;

use axum::extract::State;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use common::{xml_attrs, xml_text, MockServer, TestServer};
use parking_lot::Mutex;
use quick_xml::events::Event;
use quick_xml::Reader;
use dlna_luna::core::events::TransportAction;
use dlna_luna::discovery::device_registry::{
    DeviceCapabilities, DeviceService, UpnpDevice,
};
use dlna_luna::discovery::device_scanner::{
    build_discovery_client, fetch_device_description,
};
use dlna_luna::streaming::controller::{
    current_endpoints, parse_soap_response, play_media, refresh_renderer, resolve_endpoints, seek,
    select_renderer, send_transport, set_mute, set_volume, ControlPointClient,
};
use dlna_luna::utils::time::{format_upnp_duration, parse_upnp_duration};
use url::Url;

const AV_SERVICE: &str = "urn:schemas-upnp-org:service:AVTransport:1";
const RC_SERVICE: &str = "urn:schemas-upnp-org:service:RenderingControl:1";
const DEVICE_UDN: &str = "uuid:sim-tv-1";

// ---------------------------------------------------------------------------
// Simulated MediaRenderer
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct Call {
    service: String,
    action: String,
    args: Vec<(String, String)>,
}

#[derive(Debug)]
struct RendererState {
    transport: String,
    transport_status: String,
    position_ms: u64,
    duration_ms: u64,
    volume: u8,
    mute: bool,
    current_uri: String,
    current_metadata: String,
    calls: Vec<Call>,
    /// When set, calls to this action fail with the given UPnP fault.
    fault_action: Option<(String, u16, String)>,
    /// Like `fault_action`, but the fault is consumed by the first matching call.
    fail_next: Option<(String, u16, String)>,
    /// Reject `Play` requests that include the optional `Speed` argument.
    reject_speed: bool,
    /// Fault every `Pause` with 701 (like devices without Pause support).
    pause_unsupported: bool,
}

impl Default for RendererState {
    fn default() -> Self {
        Self {
            transport: "NO_MEDIA_PRESENT".into(),
            transport_status: "OK".into(),
            position_ms: 0,
            duration_ms: 0,
            volume: 40,
            mute: false,
            current_uri: String::new(),
            current_metadata: String::new(),
            calls: Vec::new(),
            fault_action: None,
            fail_next: None,
            reject_speed: false,
            pause_unsupported: false,
        }
    }
}

struct SimRenderer {
    mock: MockServer,
    state: Arc<Mutex<RendererState>>,
    desc_url: String,
}

fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn action_response(service: &str, action: &str, fields: &[(&str, String)]) -> Response {
    let inner: String = fields
        .iter()
        .map(|(k, v)| format!("<{k}>{}</{k}>", xml_escape(v)))
        .collect();
    let body = format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
         <s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\">\
         <s:Body><u:{action}Response xmlns:u=\"{service}\">{inner}</u:{action}Response></s:Body></s:Envelope>"
    );
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/xml; charset=\"utf-8\"")],
        body,
    )
        .into_response()
}

fn fault_response(code: u16, description: &str) -> Response {
    let body = format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
         <s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\">\
         <s:Body><s:Fault><faultcode>s:Client</faultcode><faultstring>UPnPError</faultstring>\
         <detail><UPnPError xmlns=\"urn:schemas-upnp-org:control-1-0\">\
         <errorCode>{code}</errorCode><errorDescription>{}</errorDescription>\
         </UPnPError></detail></s:Fault></s:Body></s:Envelope>",
        xml_escape(description)
    );
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        [(header::CONTENT_TYPE, "text/xml; charset=\"utf-8\"")],
        body,
    )
        .into_response()
}

/// Parse a SOAP request body into `(action, service_type, arguments)`.
fn parse_soap_call(body: &str) -> Result<(String, String, Vec<(String, String)>), String> {
    let mut reader = Reader::from_str(body);
    reader.config_mut().trim_text(false);
    reader.config_mut().expand_empty_elements = true;
    let mut depth = 0usize;
    let mut action: Option<String> = None;
    let mut service: Option<String> = None;
    let mut args: Vec<(String, String)> = Vec::new();
    let mut current_arg: Option<(String, String)> = None;
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                depth += 1;
                let raw = String::from_utf8_lossy(e.name().as_ref()).to_string();
                let local = raw.rsplit(':').next().unwrap_or(&raw).to_string();
                if depth == 3 {
                    action = Some(local);
                    for attr in e.attributes().with_checks(false).flatten() {
                        if attr.key.as_ref() == b"xmlns:u" {
                            service = Some(String::from_utf8_lossy(attr.value.as_ref()).to_string());
                        }
                    }
                } else if depth == 4 {
                    current_arg = Some((local, String::new()));
                }
            }
            Ok(Event::Text(e)) => {
                if let Some((_, text)) = current_arg.as_mut() {
                    if let Ok(value) = e.unescape() {
                        text.push_str(value.as_ref());
                    }
                }
            }
            Ok(Event::CData(e)) => {
                if let Some((_, text)) = current_arg.as_mut() {
                    text.push_str(&String::from_utf8_lossy(e.as_ref()));
                }
            }
            Ok(Event::End(_)) => {
                if depth == 4 {
                    if let Some(arg) = current_arg.take() {
                        args.push(arg);
                    }
                }
                depth = depth.saturating_sub(1);
            }
            Ok(Event::Eof) => break,
            Err(err) => return Err(format!("malformed SOAP request: {err}")),
            _ => {}
        }
    }
    let action = action.ok_or_else(|| "missing SOAP action".to_string())?;
    let service = service.ok_or_else(|| "missing action namespace".to_string())?;
    Ok((action, service, args))
}

fn arg<'a>(args: &'a [(String, String)], name: &str) -> Option<&'a str> {
    args.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
}

fn handle_soap(
    state: &Arc<Mutex<RendererState>>,
    headers: &HeaderMap,
    body: &str,
    expected_service: &str,
) -> Response {
    let (action, service, args) = match parse_soap_call(body) {
        Ok(v) => v,
        Err(err) => return fault_response(401, &err),
    };
    if service != expected_service {
        return fault_response(401, "Invalid Action");
    }
    if let Some(header_value) = headers.get("soapaction").and_then(|v| v.to_str().ok()) {
        let expected = format!("\"{service}#{action}\"");
        if header_value.trim() != expected {
            return fault_response(401, "Invalid Action");
        }
    }

    let mut st = state.lock();
    st.calls.push(Call {
        service: service.clone(),
        action: action.clone(),
        args: args.clone(),
    });
    if let Some((fault_action, code, description)) = &st.fault_action {
        if fault_action == &action {
            return fault_response(*code, description);
        }
    }
    if let Some((fault_action, code, description)) = st.fail_next.clone() {
        if fault_action == action {
            st.fail_next = None;
            return fault_response(code, &description);
        }
    }

    if expected_service == AV_SERVICE {
        match action.as_str() {
            "GetTransportInfo" => action_response(
                AV_SERVICE,
                &action,
                &[
                    ("CurrentTransportState", st.transport.clone()),
                    ("CurrentTransportStatus", st.transport_status.clone()),
                    ("CurrentSpeed", "1".into()),
                ],
            ),
            "GetPositionInfo" => action_response(
                AV_SERVICE,
                &action,
                &[
                    ("Track", if st.current_uri.is_empty() { "0".into() } else { "1".into() }),
                    ("TrackDuration", format_upnp_duration(st.duration_ms)),
                    ("TrackMetaData", st.current_metadata.clone()),
                    ("TrackURI", st.current_uri.clone()),
                    ("RelTime", format_upnp_duration(st.position_ms)),
                    ("AbsTime", format_upnp_duration(st.position_ms)),
                    ("RelCount", "0".into()),
                    ("AbsCount", "2147483647".into()),
                ],
            ),
            "GetMediaInfo" => action_response(
                AV_SERVICE,
                &action,
                &[
                    ("NrTracks", if st.current_uri.is_empty() { "0".into() } else { "1".into() }),
                    ("MediaDuration", format_upnp_duration(st.duration_ms)),
                    ("CurrentURI", st.current_uri.clone()),
                    ("CurrentURIMetaData", st.current_metadata.clone()),
                    ("NextURI", String::new()),
                    ("NextURIMetaData", String::new()),
                    ("PlayMedium", "NETWORK".into()),
                    ("RecordMedium", "NOT_IMPLEMENTED".into()),
                    ("WriteStatus", "NOT_IMPLEMENTED".into()),
                ],
            ),
            "SetAVTransportURI" => {
                let Some(uri) = arg(&args, "CurrentURI") else {
                    return fault_response(402, "Invalid Args");
                };
                st.current_uri = uri.to_string();
                st.current_metadata = arg(&args, "CurrentURIMetaData").unwrap_or("").to_string();
                st.position_ms = 0;
                if st.current_uri.is_empty() {
                    st.transport = "NO_MEDIA_PRESENT".into();
                    st.duration_ms = 0;
                } else {
                    st.transport = "STOPPED".into();
                    st.duration_ms = 120_000;
                }
                action_response(AV_SERVICE, &action, &[])
            }
            "Play" => {
                if st.reject_speed && arg(&args, "Speed").is_some() {
                    return fault_response(402, "Invalid Args");
                }
                if st.current_uri.is_empty() {
                    return fault_response(701, "Transition not available");
                }
                st.transport = "PLAYING".into();
                action_response(AV_SERVICE, &action, &[])
            }
            "Pause" => {
                if st.pause_unsupported {
                    return fault_response(701, "Transition not available");
                }
                if st.transport != "PLAYING" && st.transport != "TRANSITIONING" {
                    return fault_response(701, "Transition not available");
                }
                st.transport = "PAUSED_PLAYBACK".into();
                action_response(AV_SERVICE, &action, &[])
            }
            "GetCurrentTransportActions" => {
                let actions = match st.transport.as_str() {
                    "PLAYING" => "Play,Pause,Stop,Seek",
                    "PAUSED_PLAYBACK" => "Play,Stop,Seek",
                    "STOPPED" => "Play,Stop,Seek",
                    "TRANSITIONING" => "Stop",
                    _ => "",
                };
                action_response(AV_SERVICE, &action, &[("Actions", actions.into())])
            }
            "Stop" => {
                if st.current_uri.is_empty() {
                    return fault_response(701, "Transition not available");
                }
                st.transport = "STOPPED".into();
                st.position_ms = 0;
                action_response(AV_SERVICE, &action, &[])
            }
            "Seek" => {
                if arg(&args, "Unit") != Some("REL_TIME") {
                    return fault_response(710, "Seek mode not supported");
                }
                let Some(target) = arg(&args, "Target").and_then(parse_upnp_duration) else {
                    return fault_response(711, "Illegal seek target");
                };
                if target > st.duration_ms {
                    return fault_response(711, "Illegal seek target");
                }
                st.position_ms = target;
                action_response(AV_SERVICE, &action, &[])
            }
            _ => fault_response(401, "Invalid Action"),
        }
    } else {
        match action.as_str() {
            "GetVolume" => action_response(
                RC_SERVICE,
                &action,
                &[("CurrentVolume", st.volume.to_string())],
            ),
            "SetVolume" => {
                let Some(volume) = arg(&args, "DesiredVolume").and_then(|v| v.parse::<u8>().ok()) else {
                    return fault_response(402, "Invalid Args");
                };
                if volume > 100 {
                    return fault_response(402, "Invalid Args");
                }
                st.volume = volume;
                action_response(RC_SERVICE, &action, &[])
            }
            "GetMute" => action_response(
                RC_SERVICE,
                &action,
                &[("CurrentMute", if st.mute { "1".into() } else { "0".into() })],
            ),
            "SetMute" => {
                let mute = match arg(&args, "DesiredMute") {
                    Some("1") | Some("true") => true,
                    Some("0") | Some("false") => false,
                    _ => return fault_response(402, "Invalid Args"),
                };
                st.mute = mute;
                action_response(RC_SERVICE, &action, &[])
            }
            _ => fault_response(401, "Invalid Action"),
        }
    }
}

async fn av_handler(
    State(state): State<Arc<Mutex<RendererState>>>,
    headers: HeaderMap,
    body: String,
) -> Response {
    handle_soap(&state, &headers, &body, AV_SERVICE)
}

async fn rc_handler(
    State(state): State<Arc<Mutex<RendererState>>>,
    headers: HeaderMap,
    body: String,
) -> Response {
    handle_soap(&state, &headers, &body, RC_SERVICE)
}

fn description_xml(udn: &str, name: &str, with_rc: bool, rc_control: &str) -> String {
    let rc_service = if with_rc {
        format!(
            "<service><serviceType>{RC_SERVICE}</serviceType>\
             <serviceId>urn:upnp-org:serviceId:RenderingControl</serviceId>\
             <SCPDURL>/rc/scpd.xml</SCPDURL><controlURL>{rc_control}</controlURL>\
             <eventSubURL>/rc/event</eventSubURL></service>"
        )
    } else {
        String::new()
    };
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
         <root xmlns=\"urn:schemas-upnp-org:device-1-0\">\
         <specVersion><major>1</major><minor>0</minor></specVersion>\
         <device>\
           <deviceType>urn:schemas-upnp-org:device:MediaRenderer:1</deviceType>\
           <friendlyName>{name}</friendlyName>\
           <manufacturer>Simulated Devices Inc.</manufacturer>\
           <modelName>SimRenderer</modelName>\
           <UDN>{udn}</UDN>\
           <serviceList>\
             <service><serviceType>{AV_SERVICE}</serviceType>\
               <serviceId>urn:upnp-org:serviceId:AVTransport</serviceId>\
               <SCPDURL>/av/scpd.xml</SCPDURL><controlURL>/AVTransport/control</controlURL>\
               <eventSubURL>/av/event</eventSubURL></service>\
             {rc_service}\
           </serviceList>\
         </device></root>"
    )
}

async fn start_sim_renderer(
    udn: &str,
    name: &str,
    with_rc: bool,
    rc_control_override: Option<&str>,
) -> SimRenderer {
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind simulated renderer");
    let addr = listener.local_addr().unwrap();
    let rc_control = rc_control_override.unwrap_or("/RenderingControl/control");
    let xml = description_xml(udn, name, with_rc, rc_control);
    let state = Arc::new(Mutex::new(RendererState::default()));

    let router = Router::new()
        .route(
            "/desc.xml",
            get({
                let xml = xml.clone();
                move || {
                    let xml = xml.clone();
                    async move {
                        (
                            [(header::CONTENT_TYPE, "text/xml; charset=\"utf-8\"")],
                            xml,
                        )
                    }
                }
            }),
        )
        .route("/AVTransport/control", post(av_handler))
        .route("/RenderingControl/control", post(rc_handler))
        .route(
            "/redirect",
            post(|| async {
                (
                    StatusCode::FOUND,
                    [(header::LOCATION, "/AVTransport/control")],
                    String::new(),
                )
            }),
        )
        .route("/huge", post(|| async { "x".repeat(300 * 1024) }))
        .with_state(Arc::clone(&state));

    let mock = MockServer::start_with_listener(listener, router).await;
    SimRenderer {
        desc_url: format!("http://{addr}/desc.xml"),
        mock,
        state,
    }
}

/// Fetch the description from the simulated renderer and register it as if the
/// SSDP scanner had discovered it.
async fn fetch_and_register(server: &TestServer, desc_url: &str) -> UpnpDevice {
    let client = build_discovery_client().expect("discovery client");
    let url = Url::parse(desc_url).expect("description URL");
    let device = fetch_device_description(&client, &url, "SimRenderer/1.0 UPnP/1.0", Some("1".into()))
        .await
        .expect("fetch simulated renderer description");
    server.shared.devices.write().upsert(device.clone());
    device
}

/// Pretend the HTTP server is running on the test listener so `play_media` can
/// build reachable media URLs.
fn expose_server(server: &TestServer) {
    let mut status = server.shared.server.write();
    status.running = true;
    status.http_port = server.addr.port();
    status.advertise_ip = Some(IpAddr::V4(Ipv4Addr::LOCALHOST));
    status.bind_address = "127.0.0.1".into();
    status.friendly_name = server.config.server.friendly_name.clone();
}

// ---------------------------------------------------------------------------
// SOAP response parsing (pure)
// ---------------------------------------------------------------------------

#[test]
fn parse_soap_response_handles_arguments_entities_and_faults() {
    // Normal response with entities, CDATA and empty elements.
    let xml = r#"<?xml version="1.0"?>
<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/">
  <s:Body>
    <u:BrowseResponse xmlns:u="urn:schemas-upnp-org:service:ContentDirectory:1">
      <Result>&lt;DIDL-Lite&gt;&lt;item&gt;&lt;dc:title&gt;A &amp;amp; B&lt;/dc:title&gt;&lt;/item&gt;&lt;/DIDL-Lite&gt;</Result>
      <NumberReturned>1</NumberReturned>
      <TotalMatches> 3 </TotalMatches>
      <UpdateID><![CDATA[42]]></UpdateID>
      <Empty></Empty>
    </u:BrowseResponse>
  </s:Body>
</s:Envelope>"#;
    let fields = parse_soap_response(xml).expect("parse response");
    let get = |name: &str| fields.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str());
    assert_eq!(get("Result"), Some("<DIDL-Lite><item><dc:title>A &amp; B</dc:title></item></DIDL-Lite>"));
    assert_eq!(get("NumberReturned"), Some("1"));
    assert_eq!(get("TotalMatches"), Some("3"));
    assert_eq!(get("UpdateID"), Some("42"));
    assert_eq!(get("Empty"), Some(""));
    assert!(get("BrowseResponse").is_none(), "non-leaf elements are not arguments");

    // Fault with nested UPnPError detail.
    let fault = r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><s:Fault><faultcode>s:Client</faultcode><faultstring>UPnPError</faultstring><detail><UPnPError xmlns="urn:schemas-upnp-org:control-1-0"><errorCode>714</errorCode><errorDescription>Illegal MIME-type</errorDescription></UPnPError></detail></s:Fault></s:Body></s:Envelope>"#;
    let err = parse_soap_response(fault).unwrap_err();
    assert_eq!(err, "UPnP error 714: Illegal MIME-type");

    // Fault without errorDescription falls back to faultstring.
    let fault2 = r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><s:Fault><faultcode>s:Server</faultcode><faultstring>Something broke</faultstring><detail><UPnPError><errorCode>501</errorCode></UPnPError></detail></s:Fault></s:Body></s:Envelope>"#;
    let err = parse_soap_response(fault2).unwrap_err();
    assert_eq!(err, "UPnP error 501: Something broke");

    // Fault without any UPnPError detail.
    let fault3 = r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><s:Fault><faultcode>s:Client</faultcode><faultstring>Version mismatch</faultstring></s:Fault></s:Body></s:Envelope>"#;
    assert_eq!(parse_soap_response(fault3).unwrap_err(), "SOAP fault: Version mismatch");

    // Malformed and hostile responses.
    assert!(parse_soap_response("not xml").unwrap_err().contains("malformed"));
    assert!(parse_soap_response("").unwrap_err().contains("malformed"));
    assert!(parse_soap_response("<a><b></a>").unwrap_err().contains("malformed"));
    assert!(parse_soap_response("<s:Envelope><s:Body>").unwrap_err().contains("malformed"));
    // A well-formed SOAP response without output arguments yields an empty list.
    assert!(parse_soap_response("<s:Envelope><s:Body/></s:Envelope>")
        .unwrap()
        .is_empty());
    // Non-SOAP XML is rejected.
    assert!(parse_soap_response("<a><b/></a>")
        .unwrap_err()
        .contains("Envelope"));
    let doctype = r#"<!DOCTYPE x [<!ENTITY e SYSTEM "file:///etc/passwd">]><s:Envelope><s:Body><x>&e;</x></s:Body></s:Envelope>"#;
    assert!(parse_soap_response(doctype).unwrap_err().contains("DOCTYPE"));
    let huge = format!("<s:Envelope><s:Body><x>{}</x></s:Body></s:Envelope>", "a".repeat(256 * 1024 + 10));
    assert!(parse_soap_response(&huge).unwrap_err().contains("too large"));
    let deep = format!(
        "<s:Envelope><s:Body>{}x{}</s:Body></s:Envelope>",
        "<a>".repeat(40),
        "</a>".repeat(40)
    );
    assert!(parse_soap_response(&deep).unwrap_err().contains("deep"));
}

// ---------------------------------------------------------------------------
// End-to-end control flow
// ---------------------------------------------------------------------------

#[tokio::test]
async fn full_control_flow_against_simulated_renderer() {
    let video = vec![0x11u8; 4096];
    let server = TestServer::start(&[("Movies/My Movie.mp4", video.as_slice())]).await;
    let sim = start_sim_renderer(DEVICE_UDN, "Simulated TV", true, None).await;
    let device = fetch_and_register(&server, &sim.desc_url).await;
    assert!(device.capabilities.av_transport);
    assert!(device.capabilities.rendering_control);
    assert!(device.capabilities.volume);
    assert!(device.capabilities.mute);

    let client = ControlPointClient::new().expect("control point client");
    let shared = Arc::clone(&server.shared);

    // Selection resolves and validates the endpoints and records capabilities.
    select_renderer(&shared, Some(DEVICE_UDN.into())).expect("select renderer");
    {
        let p = shared.playback.read().clone();
        assert_eq!(p.renderer_udn.as_deref(), Some(DEVICE_UDN));
        assert_eq!(p.renderer_name, "Simulated TV");
        assert!(p.has_renderer());
        assert!(p.connected);
        assert_eq!(p.transport_state, "NO_MEDIA_PRESENT");
        assert!(p.capabilities.av_transport);
        assert!(p.capabilities.rendering_control);
        assert!(p.capabilities.transport_control);
        assert!(p.capabilities.seek);
        assert!(p.capabilities.pause);
        assert!(p.capabilities.volume);
        assert!(p.capabilities.mute);
    }
    let (dev, endpoints) = current_endpoints(&shared).expect("endpoints");
    assert_eq!(dev.udn, DEVICE_UDN);
    assert_eq!(endpoints.name, "Simulated TV");
    assert_eq!(endpoints.av_service_type, AV_SERVICE);
    assert_eq!(
        endpoints.av_control_url.as_str(),
        format!("{}/AVTransport/control", sim.mock.base_url)
    );
    assert_eq!(endpoints.rc_service_type.as_deref(), Some(RC_SERVICE));
    assert_eq!(
        endpoints.rc_control_url.as_ref().unwrap().as_str(),
        format!("{}/RenderingControl/control", sim.mock.base_url)
    );

    // Initial poll reads transport state, volume and mute.
    refresh_renderer(&client, &shared).await;
    {
        let p = shared.playback.read().clone();
        assert_eq!(p.transport_state, "NO_MEDIA_PRESENT");
        assert_eq!(p.transport_status, "OK");
        assert_eq!(p.volume, Some(40));
        assert_eq!(p.mute, Some(false));
        assert_eq!(p.position_ms, 0);
        assert_eq!(p.duration_ms, 0);
        assert!(p.last_error.is_none(), "last_error: {:?}", p.last_error);
        assert!(p.connected);
    }
    {
        // Capability gating: only the calls the renderer supports were made.
        let st = sim.state.lock();
        let actions: Vec<&str> = st.calls.iter().map(|c| c.action.as_str()).collect();
        assert_eq!(
            actions,
            vec![
                "GetTransportInfo",
                "GetCurrentTransportActions",
                "GetPositionInfo",
                "GetVolume",
                "GetMute"
            ]
        );
        let get_pos = st.calls.iter().find(|c| c.action == "GetPositionInfo").unwrap();
        assert_eq!(arg(&get_pos.args, "InstanceID"), Some("0"));
        let get_vol = st.calls.iter().find(|c| c.action == "GetVolume").unwrap();
        assert_eq!(arg(&get_vol.args, "InstanceID"), Some("0"));
        assert_eq!(arg(&get_vol.args, "Channel"), Some("Master"));
        let get_mute = st.calls.iter().find(|c| c.action == "GetMute").unwrap();
        assert_eq!(arg(&get_mute.args, "Channel"), Some("Master"));
    }

    // Pushing media requires a running server and an indexed item.
    let item = shared.media_snapshot().items[0].clone();
    let err = play_media(&client, &shared, DEVICE_UDN, item.id).await.unwrap_err();
    assert!(err.contains("Start the media server"), "{err}");
    expose_server(&server);
    let err = play_media(&client, &shared, DEVICE_UDN, 9999).await.unwrap_err();
    assert!(err.contains("no longer in the library"), "{err}");
    let err = play_media(&client, &shared, "uuid:not-registered", item.id).await.unwrap_err();
    assert!(err.contains("not in the discovered device list"), "{err}");

    // Push the item: SetAVTransportURI + Play, then refresh state.
    sim.state.lock().calls.clear();
    play_media(&client, &shared, DEVICE_UDN, item.id)
        .await
        .expect("play media");
    let expected_url = format!(
        "http://127.0.0.1:{}/media/{}/My%20Movie.mp4",
        server.addr.port(),
        item.id
    );
    let stored_metadata = {
        let st = sim.state.lock();
        assert_eq!(st.current_uri, expected_url);
        assert_eq!(st.transport, "PLAYING");
        assert!(st.current_metadata.starts_with("<DIDL-Lite"), "metadata: {}", st.current_metadata);
        assert!(
            st.current_metadata.contains("<dc:title>My Movie</dc:title>"),
            "metadata: {}",
            st.current_metadata
        );
        assert!(
            st.current_metadata.contains(&format!(">{expected_url}</res>")),
            "metadata: {}",
            st.current_metadata
        );
        let actions: Vec<&str> = st.calls.iter().map(|c| c.action.as_str()).collect();
        assert_eq!(&actions[..2], ["SetAVTransportURI", "Play"]);
        for expected in ["GetTransportInfo", "GetPositionInfo", "GetVolume", "GetMute"] {
            assert!(actions.contains(&expected), "missing refresh call {expected}: {actions:?}");
        }
        let set_uri = &st.calls[0];
        assert_eq!(set_uri.service, AV_SERVICE);
        assert_eq!(arg(&set_uri.args, "InstanceID"), Some("0"));
        assert_eq!(arg(&set_uri.args, "CurrentURI"), Some(expected_url.as_str()));
        assert_eq!(
            arg(&set_uri.args, "CurrentURIMetaData"),
            Some(st.current_metadata.as_str())
        );
        let play = &st.calls[1];
        assert_eq!(arg(&play.args, "InstanceID"), Some("0"));
        assert_eq!(arg(&play.args, "Speed"), Some("1"));
        st.current_metadata.clone()
    };
    {
        let p = shared.playback.read().clone();
        assert!(p.is_playing());
        assert_eq!(p.transport_state, "PLAYING");
        assert_eq!(p.media_id, Some(item.id));
        assert_eq!(p.media_title, "My Movie");
        assert_eq!(p.media_url, expected_url);
        assert_eq!(p.position_ms, 0);
        assert_eq!(p.duration_ms, 120_000);
        assert_eq!(p.volume, Some(40));
        assert_eq!(p.mute, Some(false));
        assert!(p.last_error.is_none(), "last_error: {:?}", p.last_error);
    }

    // GetPositionInfo returns the metadata with correct SOAP escaping.
    let av_url = Url::parse(&format!("{}/AVTransport/control", sim.mock.base_url)).unwrap();
    let fields = client
        .call(&av_url, AV_SERVICE, "GetPositionInfo", &[("InstanceID", "0")])
        .await
        .expect("GetPositionInfo");
    let get = |name: &str| fields.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str());
    assert_eq!(get("TrackMetaData"), Some(stored_metadata.as_str()));
    assert_eq!(get("TrackURI"), Some(expected_url.as_str()));
    assert_eq!(get("TrackDuration"), Some("0:02:00.000"));
    assert_eq!(get("RelTime"), Some("0:00:00.000"));
    let media_info = client
        .call(&av_url, AV_SERVICE, "GetMediaInfo", &[("InstanceID", "0")])
        .await
        .expect("GetMediaInfo");
    let get = |name: &str| media_info.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str());
    assert_eq!(get("NrTracks"), Some("1"));
    assert_eq!(get("MediaDuration"), Some("0:02:00.000"));
    assert_eq!(get("CurrentURI"), Some(expected_url.as_str()));
    assert_eq!(get("CurrentURIMetaData"), Some(stored_metadata.as_str()));
    assert_eq!(get("PlayMedium"), Some("NETWORK"));

    // Pause -> PAUSED_PLAYBACK.
    send_transport(&client, &shared, TransportAction::Pause)
        .await
        .expect("pause");
    assert!(shared.playback.read().is_paused());
    assert_eq!(shared.playback.read().transport_state, "PAUSED_PLAYBACK");
    assert_eq!(sim.state.lock().transport, "PAUSED_PLAYBACK");

    // Seek uses H:MM:SS with rounding to whole seconds.
    seek(&client, &shared, 75.5).await.expect("seek");
    assert_eq!(sim.state.lock().position_ms, 76_000);
    assert_eq!(shared.playback.read().position_ms, 76_000);
    {
        let st = sim.state.lock();
        let seek_call = st.calls.iter().rev().find(|c| c.action == "Seek").expect("Seek call");
        assert_eq!(arg(&seek_call.args, "InstanceID"), Some("0"));
        assert_eq!(arg(&seek_call.args, "Unit"), Some("REL_TIME"));
        assert_eq!(arg(&seek_call.args, "Target"), Some("00:01:16"));
    }
    // Invalid seek values are rejected locally without contacting the renderer.
    let calls_before = sim.state.lock().calls.len();
    for bad in [-1.0, f64::NAN, f64::INFINITY] {
        let err = seek(&client, &shared, bad).await.unwrap_err();
        assert!(err.contains("non-negative"), "seek({bad}): {err}");
    }
    assert_eq!(sim.state.lock().calls.len(), calls_before);

    // Resume.
    send_transport(&client, &shared, TransportAction::Play)
        .await
        .expect("resume");
    assert!(shared.playback.read().is_playing());
    assert_eq!(shared.playback.read().transport_state, "PLAYING");

    // Volume (clamped to 0..=100) and mute.
    set_volume(&client, &shared, 65).await.expect("set volume");
    assert_eq!(sim.state.lock().volume, 65);
    assert_eq!(shared.playback.read().volume, Some(65));
    set_volume(&client, &shared, 150).await.expect("clamped volume");
    assert_eq!(sim.state.lock().volume, 100);
    assert_eq!(shared.playback.read().volume, Some(100));
    set_mute(&client, &shared, true).await.expect("mute");
    assert!(sim.state.lock().mute);
    assert_eq!(shared.playback.read().mute, Some(true));
    set_mute(&client, &shared, false).await.expect("unmute");
    assert!(!sim.state.lock().mute);
    assert_eq!(shared.playback.read().mute, Some(false));
    {
        let st = sim.state.lock();
        let vol_call = st.calls.iter().rev().find(|c| c.action == "SetVolume").unwrap();
        assert_eq!(vol_call.service, RC_SERVICE);
        assert_eq!(arg(&vol_call.args, "InstanceID"), Some("0"));
        assert_eq!(arg(&vol_call.args, "Channel"), Some("Master"));
        assert_eq!(arg(&vol_call.args, "DesiredVolume"), Some("100"));
        let mute_call = st.calls.iter().rev().find(|c| c.action == "SetMute").unwrap();
        assert_eq!(mute_call.service, RC_SERVICE);
        assert_eq!(arg(&mute_call.args, "Channel"), Some("Master"));
        assert_eq!(arg(&mute_call.args, "DesiredMute"), Some("0"));
        assert!(st.calls.iter().any(|c| c.action == "SetMute" && arg(&c.args, "DesiredMute") == Some("1")));
    }

    // Stop.
    send_transport(&client, &shared, TransportAction::Stop)
        .await
        .expect("stop");
    assert!(shared.playback.read().is_stopped());
    assert_eq!(shared.playback.read().transport_state, "STOPPED");
    assert_eq!(sim.state.lock().transport, "STOPPED");
    assert_eq!(shared.playback.read().position_ms, 0);

    // UPnP faults from the renderer are surfaced with code and description.
    sim.state.lock().fault_action = Some(("Play".into(), 701, "Transition not available".into()));
    let err = send_transport(&client, &shared, TransportAction::Play)
        .await
        .unwrap_err();
    assert!(err.contains("Play failed"), "{err}");
    assert!(err.contains("UPnP error 701"), "{err}");
    assert!(err.contains("Transition not available"), "{err}");
    // SetAVTransportURI succeeds, then Play fails with the injected fault.
    let err = play_media(&client, &shared, DEVICE_UDN, item.id).await.unwrap_err();
    assert!(err.contains("Play failed"), "second call must surface the fault: {err}");
    assert!(err.contains("UPnP error 701"), "{err}");

    // A failing poll marks the renderer disconnected and records the fault.
    sim.state.lock().fault_action =
        Some(("GetTransportInfo".into(), 501, "Action Failed".into()));
    refresh_renderer(&client, &shared).await;
    {
        let p = shared.playback.read().clone();
        assert!(!p.connected);
        let last_error = p.last_error.clone().unwrap_or_default();
        assert!(last_error.contains("GetTransportInfo"), "{last_error}");
        assert!(last_error.contains("UPnP error 501"), "{last_error}");
        assert!(last_error.contains("Action Failed"), "{last_error}");
    }
    // Clearing the fault and polling again reconnects.
    sim.state.lock().fault_action = None;
    refresh_renderer(&client, &shared).await;
    assert!(shared.playback.read().connected);
    assert!(shared.playback.read().last_error.is_none());

    // Once the renderer stops responding the refresh marks it disconnected.
    let state = Arc::clone(&sim.state);
    sim.mock.stop().await;
    refresh_renderer(&client, &shared).await;
    {
        let p = shared.playback.read().clone();
        assert!(!p.connected);
        let last_error = p.last_error.clone().unwrap_or_default();
        assert!(last_error.contains("GetTransportInfo"), "{last_error}");
    }
    // Transport commands fail cleanly while the renderer is unreachable.
    let err = send_transport(&client, &shared, TransportAction::Stop)
        .await
        .unwrap_err();
    assert!(err.contains("Stop failed"), "{err}");
    assert_eq!(state.lock().transport, "STOPPED", "state is unchanged after a failed call");

    server.stop().await;
}

// ---------------------------------------------------------------------------
// Renderer quirks
// ---------------------------------------------------------------------------

#[tokio::test]
async fn transport_commands_tolerate_renderer_quirks() {
    let server = TestServer::start(&[("clip.mp4", &[0u8; 256])]).await;
    let sim = start_sim_renderer("uuid:sim-tv-quirks", "Quirky TV", true, None).await;
    fetch_and_register(&server, &sim.desc_url).await;
    expose_server(&server);
    let shared = Arc::clone(&server.shared);
    let client = ControlPointClient::new().unwrap();
    select_renderer(&shared, Some("uuid:sim-tv-quirks".into())).expect("select");

    let item = shared.media_snapshot().items[0].clone();
    play_media(&client, &shared, "uuid:sim-tv-quirks", item.id)
        .await
        .expect("play media");
    assert_eq!(sim.state.lock().transport, "PLAYING");
    // The simulator reports its transport actions, which the controller stores.
    assert!(shared.playback.read().transport_actions.is_some());

    // A transient 701 on Play is retried and eventually succeeds.
    sim.state.lock().fail_next = Some(("Play".into(), 701, "Transition not available".into()));
    send_transport(&client, &shared, TransportAction::Play)
        .await
        .expect("transient Play fault is retried");
    assert_eq!(sim.state.lock().transport, "PLAYING");

    // Strict renderers reject the optional Speed argument with 402.
    sim.state.lock().reject_speed = true;
    send_transport(&client, &shared, TransportAction::Play)
        .await
        .expect("Play without Speed fallback");
    {
        let st = sim.state.lock();
        let plays: Vec<&Call> = st.calls.iter().filter(|c| c.action == "Play").collect();
        assert!(
            plays.iter().any(|c| arg(&c.args, "Speed").is_none()),
            "the retry must omit Speed"
        );
    }

    // Renderers without Pause: fall back to Stop and remember the position.
    seek(&client, &shared, 10.0).await.expect("seek");
    sim.state.lock().pause_unsupported = true;
    send_transport(&client, &shared, TransportAction::Pause)
        .await
        .expect("Pause falls back to Stop");
    assert_eq!(sim.state.lock().transport, "STOPPED");
    assert_eq!(shared.playback.read().resume_position_ms, Some(10_000));

    // The next Play seeks back to the remembered position.
    sim.state.lock().pause_unsupported = false;
    send_transport(&client, &shared, TransportAction::Play)
        .await
        .expect("resume");
    assert_eq!(sim.state.lock().position_ms, 10_000);
    assert!(shared.playback.read().resume_position_ms.is_none());

    // Stop on an already stopped renderer may fault: that is tolerated, but a
    // real failure (e.g. network error) is still reported.
    send_transport(&client, &shared, TransportAction::Stop)
        .await
        .expect("stop");
    sim.state.lock().fail_next = Some(("Stop".into(), 501, "Action Failed".into()));
    send_transport(&client, &shared, TransportAction::Stop)
        .await
        .expect("fault while already stopped is tolerated");
    send_transport(&client, &shared, TransportAction::Play)
        .await
        .expect("play");
    sim.state.lock().fail_next = Some(("Stop".into(), 501, "Action Failed".into()));
    let err = send_transport(&client, &shared, TransportAction::Stop)
        .await
        .unwrap_err();
    assert!(err.contains("Stop failed"), "{err}");

    sim.mock.stop().await;
    server.stop().await;
}

// ---------------------------------------------------------------------------
// Capability gating
// ---------------------------------------------------------------------------

#[tokio::test]
async fn renderer_without_rendering_control_hides_volume_and_mute() {
    let server = TestServer::start(&[("clip.mp4", &[0u8; 256])]).await;
    let sim = start_sim_renderer("uuid:sim-tv-av-only", "AV Only TV", false, None).await;
    let device = fetch_and_register(&server, &sim.desc_url).await;
    assert!(!device.capabilities.rendering_control);

    let shared = Arc::clone(&server.shared);
    let client = ControlPointClient::new().unwrap();
    select_renderer(&shared, Some("uuid:sim-tv-av-only".into())).expect("select AV-only renderer");
    let (_dev, endpoints) = current_endpoints(&shared).unwrap();
    assert!(endpoints.rc_control_url.is_none());
    assert!(endpoints.rc_service_type.is_none());
    assert!(endpoints.capabilities.av_transport);
    assert!(endpoints.capabilities.transport_control);
    assert!(endpoints.capabilities.seek);
    assert!(endpoints.capabilities.pause);
    assert!(!endpoints.capabilities.rendering_control);
    assert!(!endpoints.capabilities.volume);
    assert!(!endpoints.capabilities.mute);
    {
        let p = shared.playback.read().clone();
        assert!(!p.capabilities.volume);
        assert!(!p.capabilities.mute);
    }

    // Polling only touches AVTransport.
    refresh_renderer(&client, &shared).await;
    {
        let p = shared.playback.read().clone();
        assert!(p.connected);
        assert_eq!(p.transport_state, "NO_MEDIA_PRESENT");
        assert_eq!(p.volume, None);
        assert_eq!(p.mute, None);
        assert!(p.last_error.is_none(), "{:?}", p.last_error);
    }
    {
        let st = sim.state.lock();
        let actions: Vec<&str> = st.calls.iter().map(|c| c.action.as_str()).collect();
        assert_eq!(
            actions,
            vec!["GetTransportInfo", "GetCurrentTransportActions", "GetPositionInfo"]
        );
    }

    // Volume/mute commands are refused locally.
    let err = set_volume(&client, &shared, 50).await.unwrap_err();
    assert!(err.contains("does not support volume control"), "{err}");
    let err = set_mute(&client, &shared, true).await.unwrap_err();
    assert!(err.contains("does not support mute control"), "{err}");

    // Transport control still works.
    expose_server(&server);
    play_media(&client, &shared, "uuid:sim-tv-av-only", 1)
        .await
        .expect("play on AV-only renderer");
    {
        let p = shared.playback.read().clone();
        assert!(p.is_playing());
        assert_eq!(p.volume, None);
        assert_eq!(p.mute, None);
        assert_eq!(p.duration_ms, 120_000);
    }
    send_transport(&client, &shared, TransportAction::Pause).await.unwrap();
    assert!(shared.playback.read().is_paused());
    seek(&client, &shared, 10.0).await.unwrap();
    assert_eq!(shared.playback.read().position_ms, 10_000);
    {
        let st = sim.state.lock();
        assert!(
            !st.calls.iter().any(|c| c.service == RC_SERVICE),
            "no RenderingControl call may be made: {:?}",
            st.calls.iter().map(|c| &c.action).collect::<Vec<_>>()
        );
    }

    sim.mock.stop().await;
    server.stop().await;
}

#[tokio::test]
async fn cross_host_and_invalid_rendering_control_urls_disable_those_controls() {
    // RenderingControl points at a different LAN host: the description parser
    // keeps it (it is a syntactically valid LAN URL) but the control point
    // refuses to use it.
    let server = TestServer::start(&[]).await;
    let sim = start_sim_renderer(
        "uuid:sim-tv-cross-rc",
        "Cross Host RC TV",
        true,
        Some("http://192.168.1.99:1400/RenderingControl/control"),
    )
    .await;
    let device = fetch_and_register(&server, &sim.desc_url).await;
    let rc = device.service("RenderingControl").unwrap();
    assert_eq!(
        rc.control_url.as_deref(),
        Some("http://192.168.1.99:1400/RenderingControl/control")
    );
    let shared = Arc::clone(&server.shared);
    select_renderer(&shared, Some("uuid:sim-tv-cross-rc".into())).expect("select");
    let (_dev, endpoints) = current_endpoints(&shared).unwrap();
    assert!(endpoints.rc_control_url.is_none());
    assert!(!endpoints.capabilities.rendering_control);
    assert!(!endpoints.capabilities.volume);
    assert!(!endpoints.capabilities.mute);
    assert!(shared.playback.read().capabilities.transport_control);

    // RenderingControl with a hostname URL is dropped at parse time.
    let sim2 = start_sim_renderer(
        "uuid:sim-tv-hostname-rc",
        "Hostname RC TV",
        true,
        Some("http://evil.example/RenderingControl/control"),
    )
    .await;
    let device = fetch_and_register(&server, &sim2.desc_url).await;
    let rc = device.service("RenderingControl").unwrap();
    assert_eq!(rc.control_url, None);
    select_renderer(&shared, Some("uuid:sim-tv-hostname-rc".into())).expect("select second");
    let (_dev, endpoints) = current_endpoints(&shared).unwrap();
    assert!(endpoints.rc_control_url.is_none());
    assert!(!endpoints.capabilities.volume);
    assert!(!endpoints.capabilities.mute);

    // The client itself never contacts the cross-host control URL.
    let client = ControlPointClient::new().unwrap();
    let err = set_volume(&client, &shared, 10).await.unwrap_err();
    assert!(err.contains("does not support volume control"), "{err}");

    sim.mock.stop().await;
    sim2.mock.stop().await;
    server.stop().await;
}

// ---------------------------------------------------------------------------
// Endpoint validation and outbound request safety
// ---------------------------------------------------------------------------

fn service(kind: &str, control_url: Option<&str>) -> DeviceService {
    DeviceService {
        service_type: format!("urn:schemas-upnp-org:service:{kind}:1"),
        service_id: format!("urn:upnp-org:serviceId:{kind}"),
        control_url: control_url.map(str::to_string),
        event_sub_url: None,
        scpd_url: None,
    }
}

fn untrusted_device(location: &str, services: Vec<DeviceService>) -> UpnpDevice {
    UpnpDevice {
        udn: "uuid:untrusted".into(),
        device_type: "urn:schemas-upnp-org:device:MediaRenderer:1".into(),
        friendly_name: "Untrusted".into(),
        manufacturer: "Test".into(),
        manufacturer_url: None,
        model_name: "Model".into(),
        model_number: "1".into(),
        model_description: String::new(),
        serial_number: None,
        location: location.into(),
        address: "127.0.0.1".into(),
        port: 1400,
        hostname: None,
        server: String::new(),
        services,
        capabilities: DeviceCapabilities {
            av_transport: true,
            rendering_control: true,
            transport_control: true,
            seek: true,
            pause: true,
            volume: true,
            mute: true,
            ..Default::default()
        },
        last_seen_ms: 0,
        first_seen_ms: 0,
        expires_at_ms: i64::MAX,
        online: true,
        boot_id: None,
        icon_url: None,
    }
}

#[test]
fn resolve_endpoints_enforces_lan_http_and_same_host() {
    let loc = "http://127.0.0.1:1400/desc.xml";
    let av = || service("AVTransport", Some("http://127.0.0.1:1400/AVTransport/control"));

    // Valid: relative and absolute same-host control URLs.
    let dev = untrusted_device(loc, vec![av(), service("RenderingControl", Some("/rc/control"))]);
    let ep = resolve_endpoints(&dev).expect("valid endpoints");
    assert_eq!(ep.av_control_url.as_str(), "http://127.0.0.1:1400/AVTransport/control");
    assert_eq!(ep.rc_control_url.as_ref().unwrap().as_str(), "http://127.0.0.1:1400/rc/control");
    assert!(ep.capabilities.volume && ep.capabilities.mute && ep.capabilities.rendering_control);
    assert_eq!(ep.udn, "uuid:untrusted");
    assert_eq!(ep.name, "Untrusted");

    // AVTransport on another host is fatal.
    let dev = untrusted_device(loc, vec![service("AVTransport", Some("http://192.168.1.99:1400/av"))]);
    let err = resolve_endpoints(&dev).unwrap_err();
    assert!(err.contains("does not point at the discovered device host"), "{err}");

    // Hostname, https and public-IP control URLs are fatal for AVTransport.
    for (url, needle) in [
        ("http://evil.example/av", "hostname"),
        ("https://127.0.0.1:1400/av", "scheme"),
        ("http://8.8.8.8/av", "private"),
        ("http://127.0.0.1:0/av", "port 0"),
    ] {
        let dev = untrusted_device(loc, vec![service("AVTransport", Some(url))]);
        let err = resolve_endpoints(&dev).unwrap_err();
        assert!(err.contains(needle), "url {url}: {err}");
    }

    // Cross-host RenderingControl is dropped while AVTransport keeps working.
    let dev = untrusted_device(
        loc,
        vec![av(), service("RenderingControl", Some("http://192.168.1.99:1400/rc"))],
    );
    let ep = resolve_endpoints(&dev).expect("AVTransport still valid");
    assert!(ep.rc_control_url.is_none());
    assert!(ep.rc_service_type.is_none());
    assert!(ep.capabilities.av_transport);
    assert!(!ep.capabilities.rendering_control);
    assert!(!ep.capabilities.volume);
    assert!(!ep.capabilities.mute);

    // Untrusted device locations are rejected outright.
    for (location, needle) in [
        ("http://8.8.8.8:1400/desc.xml", "private"),
        ("http://example.com/desc.xml", "hostname"),
        ("https://127.0.0.1:1400/desc.xml", "scheme"),
        ("not a url", "invalid device location"),
    ] {
        let dev = untrusted_device(location, vec![av()]);
        let err = resolve_endpoints(&dev).unwrap_err();
        assert!(err.contains(needle), "location {location}: {err}");
    }

    // Missing AVTransport / missing control URL.
    let dev = untrusted_device(loc, vec![service("RenderingControl", Some("/rc"))]);
    assert!(resolve_endpoints(&dev).unwrap_err().contains("does not advertise AVTransport"));
    let dev = untrusted_device(loc, vec![service("AVTransport", None)]);
    assert!(resolve_endpoints(&dev).unwrap_err().contains("no usable control URL"));
    let dev = untrusted_device(loc, vec![]);
    assert!(resolve_endpoints(&dev).is_err());
}

#[tokio::test]
async fn control_point_client_refuses_unsafe_destinations_and_redirects() {
    let client = ControlPointClient::new().expect("client");
    for (raw, needle) in [
        ("http://example.com/ctl", "hostname"),
        ("http://localhost:1400/ctl", "hostname"),
        ("https://127.0.0.1:1400/ctl", "scheme"),
        ("http://8.8.8.8/ctl", "private"),
        ("http://239.255.255.250:1900/ctl", "unicast"),
        ("http://127.0.0.1:0/ctl", "port 0"),
    ] {
        let url = Url::parse(raw).unwrap();
        let err = client
            .call(&url, AV_SERVICE, "GetTransportInfo", &[("InstanceID", "0")])
            .await
            .unwrap_err();
        assert!(
            err.to_ascii_lowercase().contains(needle),
            "url {raw}: expected '{needle}', got '{err}'"
        );
    }

    // Against a live simulator: redirects are not followed and oversized
    // responses are rejected.
    let sim = start_sim_renderer("uuid:sim-tv-redirect", "Redirect TV", true, None).await;
    let redirect_url = Url::parse(&format!("{}/redirect", sim.mock.base_url)).unwrap();
    let err = client
        .call(&redirect_url, AV_SERVICE, "GetTransportInfo", &[("InstanceID", "0")])
        .await
        .unwrap_err();
    assert!(err.contains("302"), "unexpected error: {err}");
    assert!(
        sim.state.lock().calls.is_empty(),
        "the redirect target must not be contacted: {:?}",
        sim.state.lock().calls
    );

    let huge_url = Url::parse(&format!("{}/huge", sim.mock.base_url)).unwrap();
    let err = client
        .call(&huge_url, AV_SERVICE, "GetTransportInfo", &[("InstanceID", "0")])
        .await
        .unwrap_err();
    assert!(err.contains("too large") || err.contains("size limit"), "unexpected error: {err}");

    // A well-formed call still succeeds afterwards.
    let av_url = Url::parse(&format!("{}/AVTransport/control", sim.mock.base_url)).unwrap();
    let fields = client
        .call(&av_url, AV_SERVICE, "GetTransportInfo", &[("InstanceID", "0")])
        .await
        .expect("GetTransportInfo");
    assert_eq!(
        fields.iter().find(|(k, _)| k == "CurrentTransportState").map(|(_, v)| v.as_str()),
        Some("NO_MEDIA_PRESENT")
    );

    // Unknown action on a simulated device comes back as a parsed UPnP fault.
    let err = client
        .call(&av_url, AV_SERVICE, "DestroyObject", &[])
        .await
        .unwrap_err();
    assert_eq!(err, "UPnP error 401: Invalid Action");

    sim.mock.stop().await;
}

// ---------------------------------------------------------------------------
// Selection lifecycle and special characters
// ---------------------------------------------------------------------------

#[tokio::test]
async fn renderer_selection_lifecycle() {
    let server = TestServer::start(&[]).await;
    let shared = Arc::clone(&server.shared);
    let client = ControlPointClient::new().unwrap();

    // Unknown renderer.
    let err = select_renderer(&shared, Some("uuid:ghost".into())).unwrap_err();
    assert!(err.contains("not in the discovered device list"), "{err}");
    assert!(!shared.playback.read().has_renderer());

    let sim = start_sim_renderer("uuid:sim-tv-life", "Lifecycle TV", true, None).await;
    fetch_and_register(&server, &sim.desc_url).await;
    select_renderer(&shared, Some("uuid:sim-tv-life".into())).expect("select");
    assert!(shared.playback.read().connected);

    // Removing the device from the registry makes polling report it gone.
    let removed = shared.devices.write().remove("uuid:sim-tv-life");
    assert!(removed.is_some());
    let err = current_endpoints(&shared).unwrap_err();
    assert!(err.contains("no longer in the device list"), "{err}");
    refresh_renderer(&client, &shared).await;
    {
        let p = shared.playback.read().clone();
        assert!(!p.connected);
        assert!(p
            .last_error
            .as_deref()
            .unwrap_or("")
            .contains("no longer available"));
    }
    let err = send_transport(&client, &shared, TransportAction::Play).await.unwrap_err();
    assert!(err.contains("no longer in the device list"), "{err}");

    // Clearing the selection resets playback state.
    select_renderer(&shared, None).expect("clear selection");
    {
        let p = shared.playback.read().clone();
        assert!(!p.has_renderer());
        assert!(!p.connected);
        assert!(p.media_id.is_none());
        assert!(p.last_error.is_none());
    }

    // A device without AVTransport cannot be selected as a renderer.
    let mut server_only = fetch_and_register(&server, &sim.desc_url).await;
    server_only.udn = "uuid:server-only".into();
    server_only.services.retain(|s| !s.is_type("AVTransport") && !s.is_type("RenderingControl"));
    server_only.capabilities.av_transport = false;
    shared.devices.write().upsert(server_only);
    let err = select_renderer(&shared, Some("uuid:server-only".into())).unwrap_err();
    assert!(err.contains("does not advertise AVTransport"), "{err}");
    assert!(!shared.playback.read().has_renderer());

    sim.mock.stop().await;
    server.stop().await;
}

#[tokio::test]
async fn play_media_percent_encodes_urls_and_escapes_metadata() {
    let data = vec![0x22u8; 1024];
    // Note: double quotes are not legal in Windows filenames; the SOAP
    // escaping of quotes is covered by the simulated renderer response test.
    let file_name = "Rock & Roll's Best (Live) #1.mp4";
    let title = "Rock & Roll's Best (Live) #1";
    let server = TestServer::start(&[(file_name, data.as_slice())]).await;
    let sim = start_sim_renderer("uuid:sim-tv-special", "Special Chars TV", true, None).await;
    fetch_and_register(&server, &sim.desc_url).await;
    expose_server(&server);

    let shared = Arc::clone(&server.shared);
    let item = shared.media_snapshot().items[0].clone();
    assert_eq!(item.title, title);

    let client = ControlPointClient::new().unwrap();
    play_media(&client, &shared, "uuid:sim-tv-special", item.id)
        .await
        .expect("play media with special characters");

    let expected_url = format!(
        "http://127.0.0.1:{}/media/{}/Rock%20%26%20Roll%27s%20Best%20%28Live%29%20%231.mp4",
        server.addr.port(),
        item.id
    );
    {
        let st = sim.state.lock();
        assert_eq!(st.current_uri, expected_url);
        assert!(
            st.current_metadata.contains(&format!("<dc:title>{}</dc:title>", title.replace('&', "&amp;"))),
            "metadata: {}",
            st.current_metadata
        );
        assert!(st.current_metadata.contains(&format!(">{expected_url}</res>")), "metadata: {}", st.current_metadata);
        // The DIDL-Lite embedded in the SOAP request must be well-formed XML.
        assert_eq!(xml_text(&st.current_metadata, "title").as_deref(), Some(title));
        let res = xml_attrs(&st.current_metadata, "res");
        assert_eq!(res.len(), 1);
        assert_eq!(xml_text(&st.current_metadata, "res").as_deref(), Some(expected_url.as_str()));
    }
    {
        let p = shared.playback.read().clone();
        assert_eq!(p.media_title, title);
        assert_eq!(p.media_url, expected_url);
        assert!(p.is_playing());
    }

    // The percent-encoded URL is actually served by our HTTP server.
    let resp = server.client.get(&expected_url).send().await.unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.bytes().await.unwrap().as_ref(), data.as_slice());

    sim.mock.stop().await;
    server.stop().await;
}

/// Duration formatting used by the simulator and controller must round-trip.
#[test]
fn upnp_duration_helpers_match_simulator_expectations() {
    assert_eq!(format_upnp_duration(0), "0:00:00.000");
    assert_eq!(format_upnp_duration(76_000), "0:01:16.000");
    assert_eq!(format_upnp_duration(3_723_500), "1:02:03.500");
    assert_eq!(parse_upnp_duration("0:01:16.000"), Some(76_000));
    assert_eq!(parse_upnp_duration("1:02:03"), Some(3_723_000));
    assert_eq!(parse_upnp_duration("NOT_IMPLEMENTED"), None);
    assert_eq!(parse_upnp_duration("garbage"), None);
}
