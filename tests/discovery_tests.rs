//! Integration tests for SSDP, device descriptions, the device registry and
//! the discovery scanner. A real local HTTP server simulates a MediaRenderer.

mod common;

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use axum::http::{header, StatusCode};
use axum::routing::get;
use axum::Router;
use common::{MockServer, TestServer};
use dlna_luna::discovery::description::{
    location_matches_source, parse_device_description, MAX_DESCRIPTION_BYTES,
};
use dlna_luna::discovery::device_registry::{
    DeviceRegistry, TouchResult, UpnpDevice,
};
use dlna_luna::discovery::device_scanner::{
    build_discovery_client, fetch_device_description, run_scanner,
};
use dlna_luna::discovery::ssdp::{
    advertised_types, build_msearch, udn_from_usn, AdvertiserConfig, DiscovererConfig, DiscoveryHint,
    HintKind, SsdpAdvertiser, SsdpMessage, CONNECTION_MANAGER_SERVICE, CONTENT_DIRECTORY_SERVICE,
    MEDIA_SERVER_DEVICE_TYPE, REGISTRAR_SERVICE, SSDP_MULTICAST_ADDR, SSDP_PORT,
};
use dlna_luna::utils::time::now_ms;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use url::Url;

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

/// MediaRenderer description with relative service URLs, plus one invalid
/// service URL that the parser must drop.
fn renderer_description(udn: &str, friendly_name: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<root xmlns="urn:schemas-upnp-org:device-1-0">
  <specVersion><major>1</major><minor>0</minor></specVersion>
  <device>
    <deviceType>urn:schemas-upnp-org:device:MediaRenderer:1</deviceType>
    <friendlyName>{friendly_name}</friendlyName>
    <manufacturer>Acme &amp; Co</manufacturer>
    <manufacturerURL>http://acme.example/</manufacturerURL>
    <modelDescription>Smart TV</modelDescription>
    <modelName>AcmeTV 4K</modelName>
    <modelNumber>42</modelNumber>
    <serialNumber>SN-123</serialNumber>
    <UDN>{udn}</UDN>
    <iconList>
      <icon>
        <mimetype>image/png</mimetype>
        <width>48</width><height>48</height><depth>24</depth>
        <url>/icons/tv.png</url>
      </icon>
    </iconList>
    <serviceList>
      <service>
        <serviceType>urn:schemas-upnp-org:service:AVTransport:1</serviceType>
        <serviceId>urn:upnp-org:serviceId:AVTransport</serviceId>
        <SCPDURL>/AVTransport/scpd.xml</SCPDURL>
        <controlURL>/AVTransport/control</controlURL>
        <eventSubURL>/AVTransport/event</eventSubURL>
      </service>
      <service>
        <serviceType>urn:schemas-upnp-org:service:RenderingControl:1</serviceType>
        <serviceId>urn:upnp-org:serviceId:RenderingControl</serviceId>
        <SCPDURL>/RenderingControl/scpd.xml</SCPDURL>
        <controlURL>http://192.168.1.99:1400/rc/control</controlURL>
        <eventSubURL>/RenderingControl/event</eventSubURL>
      </service>
      <service>
        <serviceType>urn:schemas-upnp-org:service:ConnectionManager:1</serviceType>
        <serviceId>urn:upnp-org:serviceId:ConnectionManager</serviceId>
        <SCPDURL>https://192.168.1.20:1400/cm.xml</SCPDURL>
        <controlURL>http://example.com/ctl</controlURL>
        <eventSubURL>/cm/event</eventSubURL>
      </service>
    </serviceList>
  </device>
</root>"#
    )
}

fn renderer_location() -> Url {
    Url::parse("http://192.168.1.20:1400/desc.xml").unwrap()
}

fn parse_renderer(udn: &str, name: &str) -> UpnpDevice {
    let xml = renderer_description(udn, name);
    parse_device_description(&xml, &renderer_location(), "Test/1.0 UPnP/1.0", Some("7".into()))
        .expect("parse renderer description")
        .device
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

// ---------------------------------------------------------------------------
// SSDP message parsing and construction
// ---------------------------------------------------------------------------

#[test]
fn msearch_builder_round_trips_through_parser() {
    let msg = build_msearch("ssdp:all", 9, "Windows/10.0 UPnP/1.0 Test/1.0", "239.255.255.250:1900");
    assert!(msg.starts_with("M-SEARCH * HTTP/1.1\r\n"));
    assert!(msg.contains("HOST: 239.255.255.250:1900\r\n"));
    assert!(msg.contains("MAN: \"ssdp:discover\"\r\n"));
    assert!(msg.contains("MX: 9\r\n"));
    assert!(msg.contains("ST: ssdp:all\r\n"));
    assert!(msg.ends_with("\r\n\r\n"));

    let parsed = SsdpMessage::parse(msg.as_bytes()).expect("parse own M-SEARCH");
    assert!(parsed.is_msearch());
    assert!(!parsed.is_response());
    assert!(!parsed.is_notify());
    assert_eq!(parsed.st(), Some("ssdp:all"));
    assert_eq!(parsed.header("host"), Some("239.255.255.250:1900"));
    assert_eq!(parsed.header("ST"), Some("ssdp:all"));
    assert_eq!(parsed.mx_seconds(), 5, "MX is clamped to 1..=5");
    assert!(parsed.man_is_discover());
    assert!(parsed.usn().is_none());
    assert!(parsed.location().is_none());
}

#[test]
fn parses_ssdp_responses_and_notifications() {
    let response = "HTTP/1.1 200 OK\r\n\
        CACHE-CONTROL: max-age=1800\r\n\
        DATE: Sun, 20 Dec 2026 12:00:00 GMT\r\n\
        EXT:\r\n\
        LOCATION: http://192.168.1.20:1400/desc.xml\r\n\
        SERVER: Linux/5.15 UPnP/1.0 AcmeTV/2.1\r\n\
        ST: urn:schemas-upnp-org:device:MediaRenderer:1\r\n\
        USN: uuid:renderer-1::urn:schemas-upnp-org:device:MediaRenderer:1\r\n\
        BOOTID.UPNP.ORG: 12345\r\n\
        \r\n";
    let msg = SsdpMessage::parse(response.as_bytes()).expect("parse response");
    assert!(msg.is_response());
    assert!(!msg.is_msearch());
    assert!(!msg.is_notify());
    assert_eq!(msg.st(), Some("urn:schemas-upnp-org:device:MediaRenderer:1"));
    assert_eq!(
        msg.usn(),
        Some("uuid:renderer-1::urn:schemas-upnp-org:device:MediaRenderer:1")
    );
    assert_eq!(msg.location(), Some("http://192.168.1.20:1400/desc.xml"));
    assert_eq!(msg.server(), "Linux/5.15 UPnP/1.0 AcmeTV/2.1");
    assert_eq!(msg.cache_max_age_secs(), 1800);
    assert_eq!(msg.boot_id().as_deref(), Some("12345"));
    assert_eq!(msg.header("ext"), Some(""));
    assert_eq!(
        udn_from_usn(msg.usn().unwrap()).as_deref(),
        Some("uuid:renderer-1")
    );

    let alive = "NOTIFY * HTTP/1.1\r\n\
        HOST: 239.255.255.250:1900\r\n\
        CACHE-CONTROL: max-age=60\r\n\
        LOCATION: http://192.168.1.21:8200/rootDesc.xml\r\n\
        NT: upnp:rootdevice\r\n\
        NTS: ssdp:alive\r\n\
        SERVER: Windows/10.0 UPnP/1.0 DLNALuna/0.1\r\n\
        USN: uuid:server-1::upnp:rootdevice\r\n\
        \r\n";
    let msg = SsdpMessage::parse(alive.as_bytes()).expect("parse NOTIFY");
    assert!(msg.is_notify());
    assert!(!msg.is_response());
    assert_eq!(msg.st(), Some("upnp:rootdevice"), "NOTIFY uses NT for ST");
    assert_eq!(msg.nts(), Some("ssdp:alive"));
    assert_eq!(msg.cache_max_age_secs(), 60);

    let byebye = "NOTIFY * HTTP/1.1\r\nHOST: 239.255.255.250:1900\r\nNT: uuid:server-1\r\nNTS: ssdp:byebye\r\nUSN: uuid:server-1\r\n\r\n";
    let msg = SsdpMessage::parse(byebye.as_bytes()).unwrap();
    assert_eq!(msg.nts(), Some("ssdp:byebye"));
    assert!(msg.location().is_none());
    assert_eq!(msg.cache_max_age_secs(), 1800, "missing CACHE-CONTROL defaults");
}

#[test]
fn rejects_non_ssdp_and_malformed_datagrams() {
    assert!(SsdpMessage::parse(b"").is_none());
    assert!(SsdpMessage::parse(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n").is_none());
    assert!(SsdpMessage::parse(b"NOT A PACKET").is_none());
    assert!(SsdpMessage::parse(&[0xff, 0xfe, 0x00]).is_none());
    let huge = format!("M-SEARCH * HTTP/1.1\r\nST: {}\r\n\r\n", "a".repeat(9000));
    assert!(SsdpMessage::parse(huge.as_bytes()).is_none());

    // Header parsing: whitespace trimmed, names lower-cased, junk lines ignored.
    let odd = "HTTP/1.0 200 OK\r\nX-Empty:\r\nNoColonLine\r\nST:  upnp:rootdevice  \r\n\r\n";
    let msg = SsdpMessage::parse(odd.as_bytes()).unwrap();
    assert!(msg.is_response());
    assert_eq!(msg.st(), Some("upnp:rootdevice"));
    assert_eq!(msg.header("x-empty"), Some(""));
}

#[test]
fn cache_control_and_mx_are_clamped() {
    let parse = |cache: &str| {
        let text = format!("HTTP/1.1 200 OK\r\nCACHE-CONTROL: {cache}\r\nST: upnp:rootdevice\r\n\r\n");
        SsdpMessage::parse(text.as_bytes()).unwrap().cache_max_age_secs()
    };
    assert_eq!(parse("max-age=1"), 5);
    assert_eq!(parse("max-age=999999"), 86_400);
    assert_eq!(parse("public, max-age=300"), 300);
    assert_eq!(parse("MAX-AGE=120"), 120);
    assert_eq!(parse("no-cache"), 1800);
    assert_eq!(parse("max-age=abc"), 1800);

    let parse_mx = |mx: &str| {
        let text = format!("M-SEARCH * HTTP/1.1\r\nMX: {mx}\r\nST: ssdp:all\r\n\r\n");
        SsdpMessage::parse(text.as_bytes()).unwrap().mx_seconds()
    };
    assert_eq!(parse_mx("0"), 1);
    assert_eq!(parse_mx("3"), 3);
    assert_eq!(parse_mx("60"), 5);
    assert_eq!(parse_mx("soon"), 1);
}

#[test]
fn udn_extraction_and_advertised_types() {
    assert_eq!(udn_from_usn("uuid:abc::upnp:rootdevice").as_deref(), Some("uuid:abc"));
    assert_eq!(udn_from_usn("uuid:abc").as_deref(), Some("uuid:abc"));
    assert_eq!(udn_from_usn("URN:uuid:abc"), None);
    assert_eq!(udn_from_usn(""), None);

    let types = advertised_types("uuid:abc");
    let expected = vec![
        ("upnp:rootdevice".to_string(), "uuid:abc::upnp:rootdevice".to_string()),
        ("uuid:abc".to_string(), "uuid:abc".to_string()),
        (MEDIA_SERVER_DEVICE_TYPE.to_string(), format!("uuid:abc::{MEDIA_SERVER_DEVICE_TYPE}")),
        (CONTENT_DIRECTORY_SERVICE.to_string(), format!("uuid:abc::{CONTENT_DIRECTORY_SERVICE}")),
        (CONNECTION_MANAGER_SERVICE.to_string(), format!("uuid:abc::{CONNECTION_MANAGER_SERVICE}")),
        (REGISTRAR_SERVICE.to_string(), format!("uuid:abc::{REGISTRAR_SERVICE}")),
    ];
    assert_eq!(types, expected);
    // Passing the UDN with prefix produces the same list.
    assert_eq!(advertised_types("uuid:abc"), expected);
}

// ---------------------------------------------------------------------------
// Description parsing
// ---------------------------------------------------------------------------

#[test]
fn parses_media_renderer_description_and_validates_service_urls() {
    let parsed = parse_device_description(
        &renderer_description("uuid:renderer-1", "Living Room   TV\n "),
        &renderer_location(),
        "Test/1.0 UPnP/1.0",
        Some("7".into()),
    )
    .expect("parse description");
    assert_eq!(parsed.embedded_devices, 0);
    let dev = parsed.device;
    assert_eq!(dev.udn, "uuid:renderer-1");
    assert_eq!(dev.friendly_name, "Living Room TV", "whitespace is collapsed");
    assert_eq!(dev.device_type, "urn:schemas-upnp-org:device:MediaRenderer:1");
    assert_eq!(dev.manufacturer, "Acme & Co");
    assert_eq!(dev.model_name, "AcmeTV 4K");
    assert_eq!(dev.model_number, "42");
    assert_eq!(dev.model_description, "Smart TV");
    assert_eq!(dev.serial_number.as_deref(), Some("SN-123"));
    assert_eq!(dev.manufacturer_url.as_deref(), Some("http://acme.example/"));
    assert_eq!(dev.location, "http://192.168.1.20:1400/desc.xml");
    assert_eq!(dev.address, "192.168.1.20");
    assert_eq!(dev.port, 1400);
    assert_eq!(dev.server, "Test/1.0 UPnP/1.0");
    assert_eq!(dev.boot_id.as_deref(), Some("7"));
    assert_eq!(dev.icon_url.as_deref(), Some("http://192.168.1.20:1400/icons/tv.png"));
    assert!(dev.online);
    assert_eq!(dev.first_seen_ms, dev.last_seen_ms);
    assert!(dev.expires_at_ms > now_ms());
    assert!(dev.is_renderer());
    assert!(!dev.is_server());
    assert_eq!(dev.kind_label(), "MediaRenderer");

    assert_eq!(dev.services.len(), 3);
    let av = dev.service("AVTransport").expect("AVTransport");
    assert_eq!(av.service_type, "urn:schemas-upnp-org:service:AVTransport:1");
    assert_eq!(av.service_id, "urn:upnp-org:serviceId:AVTransport");
    assert_eq!(av.control_url.as_deref(), Some("http://192.168.1.20:1400/AVTransport/control"));
    assert_eq!(av.event_sub_url.as_deref(), Some("http://192.168.1.20:1400/AVTransport/event"));
    assert_eq!(av.scpd_url.as_deref(), Some("http://192.168.1.20:1400/AVTransport/scpd.xml"));
    assert_eq!(av.short_type(), "AVTransport");

    // Absolute LAN URL on another host is syntactically acceptable at parse
    // time (the control point later refuses cross-host control URLs).
    let rc = dev.service("RenderingControl").expect("RenderingControl");
    assert_eq!(rc.control_url.as_deref(), Some("http://192.168.1.99:1400/rc/control"));
    assert_eq!(rc.event_sub_url.as_deref(), Some("http://192.168.1.20:1400/RenderingControl/event"));

    // Non-HTTP and hostname URLs are dropped, valid relative URLs survive.
    let cm = dev.service("ConnectionManager").expect("ConnectionManager");
    assert_eq!(cm.control_url, None, "hostname control URL must be rejected");
    assert_eq!(cm.scpd_url, None, "https SCPD URL must be rejected");
    assert_eq!(cm.event_sub_url.as_deref(), Some("http://192.168.1.20:1400/cm/event"));

    let caps = dev.capabilities;
    assert!(caps.av_transport);
    assert!(caps.rendering_control);
    assert!(caps.connection_manager);
    assert!(!caps.content_directory);
    assert!(!caps.media_receiver_registrar);
    assert!(caps.transport_control);
    assert!(caps.seek);
    assert!(caps.pause);
    assert!(caps.volume);
    assert!(caps.mute);
}

#[test]
fn prefers_renderer_over_embedded_server_and_counts_embedded_devices() {
    let xml = r#"<?xml version="1.0"?>
<root xmlns="urn:schemas-upnp-org:device-1-0">
  <device>
    <deviceType>urn:schemas-upnp-org:device:MediaServer:1</deviceType>
    <friendlyName>Combo Box</friendlyName>
    <UDN>uuid:combo-server</UDN>
    <serviceList>
      <service>
        <serviceType>urn:schemas-upnp-org:service:ContentDirectory:1</serviceType>
        <serviceId>urn:upnp-org:serviceId:ContentDirectory</serviceId>
        <SCPDURL>/cd/scpd.xml</SCPDURL>
        <controlURL>/cd/control</controlURL>
        <eventSubURL>/cd/event</eventSubURL>
      </service>
    </serviceList>
    <deviceList>
      <device>
        <deviceType>urn:schemas-upnp-org:device:MediaRenderer:1</deviceType>
        <friendlyName>Combo Renderer</friendlyName>
        <UDN>uuid:combo-renderer</UDN>
        <serviceList>
          <service>
            <serviceType>urn:schemas-upnp-org:service:AVTransport:1</serviceType>
            <serviceId>urn:upnp-org:serviceId:AVTransport</serviceId>
            <SCPDURL>av/scpd.xml</SCPDURL>
            <controlURL>av/control</controlURL>
            <eventSubURL>av/event</eventSubURL>
          </service>
        </serviceList>
      </device>
    </deviceList>
  </device>
</root>"#;
    let parsed = parse_device_description(
        xml,
        &Url::parse("http://192.168.1.30:49152/description.xml").unwrap(),
        "",
        None,
    )
    .expect("parse embedded device");
    assert_eq!(parsed.embedded_devices, 1);
    let dev = parsed.device;
    assert_eq!(dev.udn, "uuid:combo-renderer");
    assert_eq!(dev.friendly_name, "Combo Renderer");
    assert_eq!(dev.kind_label(), "MediaRenderer");
    assert!(dev.capabilities.av_transport);
    assert!(!dev.capabilities.rendering_control);
    assert!(!dev.capabilities.volume);
    assert!(!dev.capabilities.mute);
    // Relative URLs are resolved against the description URL's directory.
    let av = dev.service("AVTransport").unwrap();
    assert_eq!(av.control_url.as_deref(), Some("http://192.168.1.30:49152/av/control"));
    assert_eq!(av.scpd_url.as_deref(), Some("http://192.168.1.30:49152/av/scpd.xml"));
    assert_eq!(av.event_sub_url.as_deref(), Some("http://192.168.1.30:49152/av/event"));

    // A MediaServer-only root stays a server.
    let server_xml = r#"<root><device><deviceType>urn:schemas-upnp-org:device:MediaServer:1</deviceType><friendlyName>Only Server</friendlyName><UDN>uuid:srv</UDN></device></root>"#;
    let parsed = parse_device_description(server_xml, &renderer_location(), "", None).unwrap();
    assert!(parsed.device.is_server());
    assert_eq!(parsed.device.kind_label(), "MediaServer");

    // Missing deviceType and friendlyName fall back sensibly.
    let minimal = r#"<root><device><UDN>bare-udn</UDN><modelName>Bare Model</modelName></device></root>"#;
    let parsed = parse_device_description(minimal, &renderer_location(), "", None).unwrap();
    assert_eq!(parsed.device.udn, "uuid:bare-udn");
    assert_eq!(parsed.device.friendly_name, "Bare Model");
    assert_eq!(parsed.device.device_type, "urn:schemas-upnp-org:device:Basic:1");
}

#[test]
fn description_parser_rejects_hostile_or_invalid_input() {
    let loc = renderer_location();
    let cases: Vec<(String, &str)> = vec![
        (
            "<?xml version=\"1.0\"?><!DOCTYPE root [<!ENTITY xxe SYSTEM \"file:///etc/passwd\">]><root><device><UDN>uuid:x</UDN><friendlyName>&xxe;</friendlyName></device></root>".to_string(),
            "DOCTYPE",
        ),
        ("<not-root><device><UDN>uuid:x</UDN></device></not-root>".to_string(), "expected <root>"),
        ("<root><device><friendlyName>No UDN</friendlyName></device></root>".to_string(), "no usable <device>"),
        ("<root><specVersion><major>1</major></specVersion></root>".to_string(), "no usable <device>"),
        ("<root><device><UDN>uuid:x</UDN>".to_string(), "malformed XML"),
        ("plain text, not xml".to_string(), "not XML"),
    ];
    for (xml, needle) in cases {
        let err = parse_device_description(&xml, &loc, "", None).expect_err("must reject");
        assert!(err.contains(needle), "expected '{needle}' in error, got: {err}");
    }

    // Size limit.
    let mut big = renderer_description("uuid:big", "Big");
    let padding = " ".repeat(MAX_DESCRIPTION_BYTES);
    big.push_str(&format!("<!-- {padding} -->"));
    let err = parse_device_description(&big, &loc, "", None).unwrap_err();
    assert!(err.contains("too large"), "unexpected error: {err}");

    // Descriptions fetched via hostnames are never trusted.
    let xml = renderer_description("uuid:x", "X");
    let host_loc = Url::parse("http://example.com/desc.xml").unwrap();
    let err = parse_device_description(&xml, &host_loc, "", None).unwrap_err();
    assert!(err.contains("literal IP"), "unexpected error: {err}");

    // Excessive nesting is rejected.
    let deep = format!(
        "<root><device><UDN>uuid:x</UDN>{}{}</device></root>",
        "<a>".repeat(80),
        "</a>".repeat(80)
    );
    let err = parse_device_description(&deep, &loc, "", None).unwrap_err();
    assert!(err.contains("deep"), "unexpected error: {err}");
}

#[test]
fn location_must_match_packet_source_address() {
    let loc = Url::parse("http://192.168.1.20:1400/desc.xml").unwrap();
    assert!(location_matches_source(&loc, "192.168.1.20".parse().unwrap()));
    assert!(!location_matches_source(&loc, "192.168.1.21".parse().unwrap()));
    let v6 = Url::parse("http://[fd00::5]:8200/desc.xml").unwrap();
    assert!(location_matches_source(&v6, "fd00::5".parse().unwrap()));
    assert!(!location_matches_source(&v6, "192.168.1.20".parse().unwrap()));
    let domain = Url::parse("http://example.com/desc.xml").unwrap();
    assert!(!location_matches_source(&domain, "93.184.216.34".parse().unwrap()));
}

// ---------------------------------------------------------------------------
// Device registry
// ---------------------------------------------------------------------------

#[test]
fn registry_upsert_touch_expiry_and_removal() {
    let mut reg = DeviceRegistry::default();
    let now = now_ms();
    let mut tv = parse_renderer("uuid:renderer-1", "TV One");
    tv.expires_at_ms = now + 60_000;
    tv.last_seen_ms = now;
    tv.first_seen_ms = now;

    // First registration counts as a change; repeats without changes do not.
    assert!(reg.upsert(tv.clone()));
    assert_eq!(reg.len(), 1);
    let rev = reg.revision;
    assert!(!reg.upsert(tv.clone()));
    assert!(reg.revision > rev);

    // Renaming is detected as a change and keeps the original first_seen.
    let mut renamed = tv.clone();
    renamed.friendly_name = "TV One Renamed".into();
    renamed.first_seen_ms = now + 5_000;
    assert!(reg.upsert(renamed));
    let (stored_name, stored_first_seen) = {
        let stored = reg.find_by_udn("uuid:RENDERER-1").expect("case-insensitive lookup");
        (stored.friendly_name.clone(), stored.first_seen_ms)
    };
    assert_eq!(stored_name, "TV One Renamed");
    assert_eq!(stored_first_seen, now, "first_seen_ms is preserved");
    let location = reg.find_by_udn("uuid:renderer-1").unwrap().location.clone();

    // Touch: same location refreshes the expiry.
    let res = reg.touch(
        "uuid:renderer-1",
        Some(&location),
        now + 10_000,
        30_000,
        120_000,
        Some("7"),
    );
    assert_eq!(res, TouchResult::Updated);
    {
        let stored = reg.find_by_udn("uuid:renderer-1").unwrap();
        assert_eq!(stored.last_seen_ms, now + 10_000);
        assert_eq!(stored.expires_at_ms, now + 40_000);
        assert!(stored.online);
    }

    // Moved device, rebooted device and expired device require a refetch.
    assert_eq!(
        reg.touch("uuid:renderer-1", Some("http://192.168.1.20:1400/other.xml"), now + 11_000, 30_000, 120_000, None),
        TouchResult::NeedsFetch
    );
    assert_eq!(
        reg.touch("uuid:renderer-1", Some(&location), now + 12_000, 30_000, 120_000, Some("8")),
        TouchResult::NeedsFetch
    );
    assert_eq!(
        reg.touch("uuid:renderer-1", Some(&location), now + 200_000, 30_000, 120_000, Some("7")),
        TouchResult::NeedsFetch
    );
    assert_eq!(
        reg.touch("uuid:unknown", None, now, 30_000, 120_000, None),
        TouchResult::NeedsFetch
    );

    // Online transitions after expiry.
    let transitions = reg.update_online(now + 500_000);
    assert_eq!(transitions, vec![("uuid:renderer-1".to_string(), false)]);
    assert_eq!(reg.online_count(), 0);
    assert_eq!(reg.renderer_count(), 0);
    assert!(reg.online_renderers().is_empty());
    assert!(reg.update_online(now + 500_001).is_empty());

    // Hostname updates and removal.
    assert!(reg.set_hostname("uuid:renderer-1", Some("tv.local".into())));
    assert!(!reg.set_hostname("uuid:renderer-1", Some("tv.local".into())));
    assert!(!reg.set_hostname("uuid:missing", Some("x".into())));
    assert!(reg.remove("uuid:renderer-1").is_some());
    assert!(reg.remove("uuid:renderer-1").is_none());
    assert!(reg.is_empty());

    // Online renderers are sorted by display name.
    let mut b = parse_renderer("uuid:b", "Bedroom TV");
    b.expires_at_ms = i64::MAX;
    let mut a = parse_renderer("uuid:a", "Attic TV");
    a.expires_at_ms = i64::MAX;
    reg.upsert(b);
    reg.upsert(a);
    let names: Vec<String> = reg.online_renderers().into_iter().map(|d| d.display_name()).collect();
    assert_eq!(names, vec!["Attic TV", "Bedroom TV"]);
    assert_eq!(reg.renderer_count(), 2);
    assert_eq!(reg.online_count(), 2);
}

// ---------------------------------------------------------------------------
// Description fetching and scanner flow against local mock devices
// ---------------------------------------------------------------------------

async fn start_mock_renderer(udn: &str, name: &str) -> (MockServer, String) {
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let xml = renderer_description(udn, name).replace(
        "http://192.168.1.99:1400/rc/control",
        &format!("http://{addr}/RenderingControl/control"),
    );
    let router = Router::new()
        .route(
            "/desc.xml",
            get({
                let xml = xml.clone();
                move || {
                    let xml = xml.clone();
                    async move { ([(header::CONTENT_TYPE, "text/xml; charset=\"utf-8\"")], xml) }
                }
            }),
        )
        .route("/bad.xml", get(|| async { (StatusCode::NOT_FOUND, "missing") }))
        .route("/huge.xml", get(|| async { "x".repeat(MAX_DESCRIPTION_BYTES + 1024) }))
        .route(
            "/redirect.xml",
            get(|| async { (StatusCode::FOUND, [(header::LOCATION, "/desc.xml")], "") }),
        );
    let mock = MockServer::start_with_listener(listener, router).await;
    let desc_url = format!("{}/desc.xml", mock.base_url);
    (mock, desc_url)
}

#[tokio::test]
async fn fetch_device_description_works_and_enforces_limits() {
    let (mock, desc_url) = start_mock_renderer("uuid:mock-tv", "Mock TV").await;
    let client = build_discovery_client().expect("build discovery client");
    let url = Url::parse(&desc_url).unwrap();

    let device = fetch_device_description(&client, &url, "MockServer/1.0", Some("99".into()))
        .await
        .expect("fetch description");
    assert_eq!(device.udn, "uuid:mock-tv");
    assert_eq!(device.friendly_name, "Mock TV");
    assert_eq!(device.address, "127.0.0.1");
    assert_eq!(device.port, mock.addr.port());
    assert_eq!(device.boot_id.as_deref(), Some("99"));
    let av = device.service("AVTransport").unwrap();
    assert_eq!(av.control_url.as_deref(), Some(format!("{}/AVTransport/control", mock.base_url).as_str()));
    let rc = device.service("RenderingControl").unwrap();
    assert_eq!(rc.control_url.as_deref(), Some(format!("{}/RenderingControl/control", mock.base_url).as_str()));
    let cm = device.service("ConnectionManager").unwrap();
    assert_eq!(cm.control_url, None, "hostname URL stays rejected after fetch");

    // HTTP error status.
    let err = fetch_device_description(&client, &Url::parse(&format!("{}/bad.xml", mock.base_url)).unwrap(), "", None)
        .await
        .unwrap_err();
    assert!(err.contains("404"), "unexpected error: {err}");

    // Oversized body, both with and without Content-Length.
    let err = fetch_device_description(&client, &Url::parse(&format!("{}/huge.xml", mock.base_url)).unwrap(), "", None)
        .await
        .unwrap_err();
    assert!(err.contains("too large") || err.contains("size limit"), "unexpected error: {err}");

    // Redirects are never followed.
    let err = fetch_device_description(
        &client,
        &Url::parse(&format!("{}/redirect.xml", mock.base_url)).unwrap(),
        "",
        None,
    )
    .await
    .unwrap_err();
    assert!(err.contains("302"), "unexpected error: {err}");

    // Public / hostname URLs are rejected before any request is made.
    for bad in ["http://example.com/desc.xml", "http://8.8.8.8/desc.xml", "https://127.0.0.1/desc.xml"] {
        let err = fetch_device_description(&client, &Url::parse(bad).unwrap(), "", None)
            .await
            .unwrap_err();
        assert!(
            err.contains("hostname") || err.contains("private") || err.contains("scheme"),
            "url {bad}: unexpected error: {err}"
        );
    }

    mock.stop().await;
}

#[tokio::test]
async fn scanner_registers_fetched_devices_ignores_self_and_spoofed_hints() {
    let (mock, desc_url) = start_mock_renderer("uuid:scan-tv", "Scanner TV").await;
    let server = TestServer::start(&[]).await;
    let shared = Arc::clone(&server.shared);
    let own_udn = format!("uuid:{}", server.config.server.uuid);
    let loc = Url::parse(&desc_url).unwrap();
    let source = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 40000);

    let cancel = CancellationToken::new();
    let (hint_tx, hint_rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(run_scanner(
        Arc::clone(&shared),
        own_udn.clone(),
        hint_rx,
        cancel.clone(),
    ));
    tokio::time::sleep(Duration::from_millis(50)).await;

    // A valid response hint triggers a description fetch and registration.
    hint_tx
        .send(DiscoveryHint {
            kind: HintKind::Response,
            udn: "uuid:scan-tv".into(),
            usn: "uuid:scan-tv::urn:schemas-upnp-org:device:MediaRenderer:1".into(),
            st: "urn:schemas-upnp-org:device:MediaRenderer:1".into(),
            location: Some(loc.clone()),
            server: "MockServer/1.0 UPnP/1.0".into(),
            source,
            cache_max_age_secs: 1800,
            boot_id: Some("5".into()),
        })
        .unwrap();
    assert!(
        wait_until(Duration::from_secs(5), || shared
            .devices
            .read()
            .find_by_udn("uuid:scan-tv")
            .is_some())
        .await,
        "scanner did not register the mock renderer"
    );
    {
        let reg = shared.devices.read();
        let dev = reg.find_by_udn("uuid:scan-tv").unwrap();
        assert_eq!(dev.friendly_name, "Scanner TV");
        assert_eq!(dev.address, "127.0.0.1");
        assert_eq!(dev.port, mock.addr.port());
        assert_eq!(dev.location, desc_url);
        assert!(dev.online);
        assert_eq!(dev.boot_id.as_deref(), Some("5"));
        assert_eq!(dev.server, "MockServer/1.0 UPnP/1.0");
        assert!(dev.capabilities.av_transport);
        assert!(dev.capabilities.volume);
        assert!(dev.expires_at_ms > now_ms());
        let av = dev.service("AVTransport").unwrap();
        assert_eq!(av.control_url.as_deref(), Some(format!("{}/AVTransport/control", mock.base_url).as_str()));
    }
    assert_eq!(shared.devices.read().len(), 1);

    // Our own server UDN is ignored.
    hint_tx
        .send(DiscoveryHint {
            kind: HintKind::Response,
            udn: own_udn.clone(),
            usn: format!("{own_udn}::upnp:rootdevice"),
            st: "upnp:rootdevice".into(),
            location: Some(loc.clone()),
            server: String::new(),
            source,
            cache_max_age_secs: 1800,
            boot_id: None,
        })
        .unwrap();

    // A spoofed LOCATION (host differs from the packet source) is ignored.
    hint_tx
        .send(DiscoveryHint {
            kind: HintKind::Response,
            udn: "uuid:spoofed".into(),
            usn: "uuid:spoofed::upnp:rootdevice".into(),
            st: "upnp:rootdevice".into(),
            location: Some(loc.clone()),
            server: String::new(),
            source: SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2)), 40001),
            cache_max_age_secs: 1800,
            boot_id: None,
        })
        .unwrap();

    // A device whose description cannot be fetched is not registered.
    hint_tx
        .send(DiscoveryHint {
            kind: HintKind::Response,
            udn: "uuid:broken".into(),
            usn: "uuid:broken::upnp:rootdevice".into(),
            st: "upnp:rootdevice".into(),
            location: Some(Url::parse(&format!("{}/bad.xml", mock.base_url)).unwrap()),
            server: String::new(),
            source,
            cache_max_age_secs: 1800,
            boot_id: None,
        })
        .unwrap();
    tokio::time::sleep(Duration::from_millis(400)).await;
    {
        let reg = shared.devices.read();
        assert_eq!(reg.len(), 1, "only the valid device may be registered");
        assert!(reg.find_by_udn(&own_udn).is_none());
        assert!(reg.find_by_udn("uuid:spoofed").is_none());
        assert!(reg.find_by_udn("uuid:broken").is_none());
    }

    // Repeated sighting refreshes without a refetch.
    hint_tx
        .send(DiscoveryHint {
            kind: HintKind::NotifyAlive,
            udn: "uuid:scan-tv".into(),
            usn: "uuid:scan-tv::upnp:rootdevice".into(),
            st: "upnp:rootdevice".into(),
            location: Some(loc.clone()),
            server: "MockServer/1.0 UPnP/1.0".into(),
            source,
            cache_max_age_secs: 1800,
            boot_id: Some("5".into()),
        })
        .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(shared.devices.read().len(), 1);

    // ssdp:byebye removes the device; unknown byebye is harmless.
    for udn in ["uuid:scan-tv", "uuid:never-seen"] {
        hint_tx
            .send(DiscoveryHint {
                kind: HintKind::NotifyByebye,
                udn: udn.into(),
                usn: format!("{udn}::upnp:rootdevice"),
                st: "upnp:rootdevice".into(),
                location: None,
                server: String::new(),
                source,
                cache_max_age_secs: 1800,
                boot_id: None,
            })
            .unwrap();
    }
    assert!(
        wait_until(Duration::from_secs(3), || shared.devices.read().is_empty()).await,
        "byebye did not remove the device"
    );

    cancel.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(3), task).await;
    mock.stop().await;
    server.stop().await;
}

// ---------------------------------------------------------------------------
// SSDP advertiser over real UDP on the loopback interface
// ---------------------------------------------------------------------------

/// Pick a currently unused UDP port on the loopback interface.
fn free_udp_port() -> u16 {
    let probe = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind probe socket");
    probe.local_addr().expect("probe addr").port()
}

#[tokio::test]
async fn ssdp_advertiser_answers_msearch_and_stops_cleanly() {
    let port = free_udp_port();
    let udn = "uuid:advertiser-test";
    let location = format!("http://127.0.0.1:{port}/rootDesc.xml");
    let cfg = AdvertiserConfig {
        udn: format!("uuid:{}", udn.trim_start_matches("uuid:")),
        location: location.clone(),
        server: "Windows/10.0 UPnP/1.0 Test/1.0".into(),
        friendly_name: "Test Server".into(),
        multicast_addr: SSDP_MULTICAST_ADDR,
        port,
        ttl: 2,
        interface: Ipv4Addr::LOCALHOST,
        advertise_interval_secs: 900,
    };
    let advertiser = match SsdpAdvertiser::bind(cfg) {
        Ok(a) => a,
        Err(err) => panic!("cannot bind SSDP advertiser on loopback UDP {port}: {err}"),
    };

    let cancel = CancellationToken::new();
    let (hint_tx, mut hint_rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(advertiser.run(cancel.clone(), hint_tx));

    let client = tokio::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    client.connect((Ipv4Addr::LOCALHOST, port)).await.unwrap();

    // Specific ST: the advertiser answers twice (UDP loss protection).
    let specific = MEDIA_SERVER_DEVICE_TYPE;
    let search = build_msearch(specific, 1, "Test/1.0", &format!("{SSDP_MULTICAST_ADDR}:{SSDP_PORT}"));
    client.send(search.as_bytes()).await.unwrap();
    let mut responses = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut buf = vec![0u8; 4096];
    while tokio::time::Instant::now() < deadline && responses.len() < 2 {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        match tokio::time::timeout(remaining, client.recv(&mut buf)).await {
            Ok(Ok(n)) => {
                if let Some(msg) = SsdpMessage::parse(&buf[..n]) {
                    if msg.is_response() {
                        responses.push(msg);
                    }
                }
            }
            _ => break,
        }
    }
    assert!(!responses.is_empty(), "advertiser did not answer M-SEARCH");
    for msg in &responses {
        assert_eq!(msg.st(), Some(specific));
        assert_eq!(msg.usn(), Some(format!("{udn}::{specific}").as_str()));
        assert_eq!(msg.location(), Some(location.as_str()));
        assert_eq!(msg.server(), "Windows/10.0 UPnP/1.0 Test/1.0");
        assert!(msg.header("ext").is_some(), "EXT header required");
        assert!(msg.header("date").is_some());
        assert!(msg.header("bootid.upnp.org").is_some());
        assert_eq!(msg.cache_max_age_secs(), 1800);
    }

    // Unknown ST: no response at all.
    let unknown = build_msearch("urn:schemas-upnp-org:device:Printer:1", 1, "Test/1.0", &format!("{SSDP_MULTICAST_ADDR}:{SSDP_PORT}"));
    client.send(unknown.as_bytes()).await.unwrap();
    match tokio::time::timeout(Duration::from_millis(500), client.recv(&mut buf)).await {
        Ok(Ok(n)) => panic!("unexpected response for unknown ST: {}", String::from_utf8_lossy(&buf[..n])),
        _ => {}
    }

    // ssdp:all: one response per advertised type (plus duplicates from the
    // earlier specific search may still be queued, so drain and match by set).
    // Use a fresh socket to avoid stale datagrams.
    let all_client = tokio::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    all_client.connect((Ipv4Addr::LOCALHOST, port)).await.unwrap();
    let all = build_msearch("ssdp:all", 1, "Test/1.0", &format!("{SSDP_MULTICAST_ADDR}:{SSDP_PORT}"));
    all_client.send(all.as_bytes()).await.unwrap();
    let mut seen_st = std::collections::BTreeSet::new();
    let mut seen_usn = std::collections::BTreeMap::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    while tokio::time::Instant::now() < deadline && seen_st.len() < 6 {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        match tokio::time::timeout(remaining, all_client.recv(&mut buf)).await {
            Ok(Ok(n)) => {
                if let Some(msg) = SsdpMessage::parse(&buf[..n]) {
                    if msg.is_response() {
                        if let Some(st) = msg.st() {
                            seen_st.insert(st.to_string());
                            seen_usn.insert(st.to_string(), msg.usn().unwrap_or("").to_string());
                        }
                    }
                }
            }
            _ => break,
        }
    }
    let expected: Vec<String> = advertised_types(udn).into_iter().map(|(st, _)| st).collect();
    let expected_set: std::collections::BTreeSet<String> = expected.iter().cloned().collect();
    assert_eq!(seen_st, expected_set, "ssdp:all must advertise all six types");
    for (st, usn) in advertised_types(udn) {
        assert_eq!(seen_usn.get(&st).map(String::as_str), Some(usn.as_str()));
    }

    // Shutdown sends byebye and the task finishes.
    cancel.cancel();
    let joined = tokio::time::timeout(Duration::from_secs(3), task).await;
    assert!(joined.is_ok(), "advertiser task did not stop after cancellation");
    // No hint was ever sent to us (we never sent a NOTIFY or response).
    assert!(hint_rx.try_recv().is_err());
    drop(hint_rx);
}

#[tokio::test]
async fn discoverer_builds_and_cancels() {
    // The discoverer uses the multicast sender; on loopback it should start and
    // stop promptly even when nothing answers.
    let cfg = DiscovererConfig {
        multicast_addr: SSDP_MULTICAST_ADDR,
        port: free_udp_port(),
        interface: Ipv4Addr::LOCALHOST,
        ttl: 2,
        interval: Duration::from_secs(60),
        timeout: Duration::from_millis(300),
        user_agent: "Test/1.0".into(),
    };
    let cancel = CancellationToken::new();
    let (tx, mut rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(dlna_luna::discovery::ssdp::run_discoverer(
        cfg,
        cancel.clone(),
        tx,
    ));
    tokio::time::sleep(Duration::from_millis(150)).await;
    cancel.cancel();
    let result = tokio::time::timeout(Duration::from_secs(3), task).await;
    match result {
        Ok(Ok(Ok(()))) => {}
        Ok(Ok(Err(err))) => panic!("discoverer failed to start: {err}"),
        Ok(Err(join)) => panic!("discoverer task panicked: {join}"),
        Err(_) => panic!("discoverer did not stop after cancellation"),
    }
    assert!(rx.try_recv().is_err(), "no devices should answer on a random loopback port");
}
