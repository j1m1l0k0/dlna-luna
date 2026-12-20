//! Hardened UPnP device description parser.
//!
//! Device descriptions are untrusted XML fetched from the LAN. The parser:
//! - caps document size, element depth, event count and collection sizes
//! - rejects DOCTYPE declarations
//! - resolves every service/icon URL against the description URL and validates
//!   it as a LAN-only HTTP URL
//! - never resolves external entities (quick-xml does not do so)

use std::net::IpAddr;
use std::time::Duration;

use quick_xml::events::Event;
use quick_xml::Reader;
use url::{Host, Url};

use crate::discovery::device_registry::{
    DeviceCapabilities, DeviceService, UpnpDevice,
};
use crate::network::connectivity::resolve_device_url;
use crate::utils::time::now_ms;

pub const MAX_DESCRIPTION_BYTES: usize = 512 * 1024;
const MAX_EVENTS: usize = 200_000;
const MAX_DEPTH: usize = 64;
const MAX_DEVICES: usize = 32;
const MAX_SERVICES_PER_DEVICE: usize = 64;
const MAX_ICONS_PER_DEVICE: usize = 16;

#[derive(Debug, Default, Clone)]
struct RawIcon {
    mimetype: String,
    url: String,
}

#[derive(Debug, Default, Clone)]
struct RawService {
    service_type: String,
    service_id: String,
    scpd_url: String,
    control_url: String,
    event_sub_url: String,
}

#[derive(Debug, Default, Clone)]
struct RawDevice {
    device_type: String,
    friendly_name: String,
    manufacturer: String,
    manufacturer_url: String,
    model_name: String,
    model_number: String,
    model_description: String,
    serial_number: String,
    udn: String,
    services: Vec<RawService>,
    icons: Vec<RawIcon>,
}

/// Result of parsing a description.
#[derive(Debug, Clone)]
pub struct ParsedDescription {
    pub device: UpnpDevice,
    pub embedded_devices: usize,
}

fn clean_text(value: &str) -> String {
    let collapsed = value.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() > 512 {
        collapsed.chars().take(512).collect()
    } else {
        collapsed
    }
}

fn local_name(name: &[u8]) -> String {
    let name = String::from_utf8_lossy(name);
    name.rsplit(':').next().unwrap_or(&name).to_string()
}

/// Parse a UPnP device description. `location` is the validated URL the
/// document was fetched from; relative service URLs are resolved against it.
pub fn parse_device_description(
    xml: &str,
    location: &Url,
    server_header: &str,
    boot_id: Option<String>,
) -> Result<ParsedDescription, String> {
    if xml.len() > MAX_DESCRIPTION_BYTES {
        return Err(format!(
            "description too large ({} bytes, limit {})",
            xml.len(),
            MAX_DESCRIPTION_BYTES
        ));
    }
    if !xml.trim_start().starts_with("<?xml") && !xml.trim_start().starts_with('<') {
        return Err("description is not XML".into());
    }

    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    reader.config_mut().expand_empty_elements = true;
    reader.config_mut().check_end_names = true;

    let mut path: Vec<String> = Vec::new();
    let mut devices: Vec<RawDevice> = Vec::new();
    let mut device_stack: Vec<RawDevice> = Vec::new();
    let mut service_stack: Vec<RawService> = Vec::new();
    let mut icon_stack: Vec<RawIcon> = Vec::new();
    let mut text_target: Option<String> = None;
    let mut text = String::new();
    let mut events = 0usize;
    let mut saw_root = false;

    loop {
        events += 1;
        if events > MAX_EVENTS {
            return Err("description has too many XML events".into());
        }
        let event = reader
            .read_event()
            .map_err(|e| format!("malformed XML at byte {}: {e}", reader.buffer_position()))?;
        match event {
            Event::Start(e) => {
                let name = local_name(e.local_name().as_ref());
                if path.len() >= MAX_DEPTH {
                    return Err("description nesting is too deep".into());
                }
                if path.is_empty() {
                    if name != "root" {
                        return Err(format!("expected <root>, found <{name}>"));
                    }
                    saw_root = true;
                }
                path.push(name.clone());
                text.clear();
                text_target = None;

                match name.as_str() {
                    "device" => {
                        if device_stack.len() >= MAX_DEVICES {
                            return Err("too many embedded devices".into());
                        }
                        device_stack.push(RawDevice::default());
                    }
                    "service" if path.len() >= 2 && path[path.len() - 2] == "serviceList" => {
                        if let Some(dev) = device_stack.last() {
                            if dev.services.len() + service_stack.len() < MAX_SERVICES_PER_DEVICE {
                                service_stack.push(RawService::default());
                            }
                        }
                    }
                    "icon" if path.len() >= 2 && path[path.len() - 2] == "iconList" => {
                        if let Some(dev) = device_stack.last() {
                            if dev.icons.len() + icon_stack.len() < MAX_ICONS_PER_DEVICE {
                                icon_stack.push(RawIcon::default());
                            }
                        }
                    }
                    _ => {}
                }

                // Determine whether this element is a text field we care about.
                if let Some(dev) = device_stack.last() {
                    let parent = path
                        .len()
                        .checked_sub(2)
                        .and_then(|i| path.get(i))
                        .map(String::as_str);
                    if !service_stack.is_empty() {
                        if parent == Some("service")
                            && matches!(
                                name.as_str(),
                                "serviceType" | "serviceId" | "SCPDURL" | "controlURL" | "eventSubURL"
                            )
                        {
                            text_target = Some(format!("service:{name}"));
                        }
                    } else if !icon_stack.is_empty() {
                        if parent == Some("icon") && matches!(name.as_str(), "mimetype" | "url") {
                            text_target = Some(format!("icon:{name}"));
                        }
                    } else if parent == Some("device")
                        && matches!(
                            name.as_str(),
                            "deviceType"
                                | "friendlyName"
                                | "manufacturer"
                                | "manufacturerURL"
                                | "modelDescription"
                                | "modelName"
                                | "modelNumber"
                                | "serialNumber"
                                | "UDN"
                        )
                    {
                        text_target = Some(name.clone());
                    }
                    let _ = dev;
                }
            }
            Event::End(_) => {
                // Apply accumulated text before popping the element path.
                let closing = path.last().cloned().unwrap_or_default();
                if let Some(target) = text_target.as_deref() {
                    let expected = target.rsplit(':').next().unwrap_or(target);
                    if expected == closing {
                        apply_text(
                            target,
                            &text,
                            &mut device_stack,
                            &mut service_stack,
                            &mut icon_stack,
                        );
                    }
                }
                text_target = None;
                text.clear();

                let name = path.pop().unwrap_or_default();
                match name.as_str() {
                    "service" => {
                        if let Some(service) = service_stack.pop() {
                            if let Some(dev) = device_stack.last_mut() {
                                if !service.service_type.is_empty() {
                                    dev.services.push(service);
                                }
                            }
                        }
                    }
                    "icon" => {
                        if let Some(icon) = icon_stack.pop() {
                            if let Some(dev) = device_stack.last_mut() {
                                if !icon.url.is_empty() {
                                    dev.icons.push(icon);
                                }
                            }
                        }
                    }
                    "device" => {
                        if let Some(dev) = device_stack.pop() {
                            if !dev.udn.is_empty() || !dev.device_type.is_empty() {
                                devices.push(dev);
                            }
                        }
                    }
                    _ => {}
                }
            }
            Event::Text(e) => {
                if text_target.is_some() {
                    if let Ok(value) = e.unescape() {
                        text.push_str(value.as_ref());
                    }
                }
            }
            Event::CData(e) => {
                if text_target.is_some() {
                    text.push_str(&String::from_utf8_lossy(e.as_ref()));
                }
            }
            Event::DocType(_) => {
                return Err("DOCTYPE declarations are not allowed in device descriptions".into());
            }
            Event::Eof => {
                if !path.is_empty() {
                    return Err(format!(
                        "malformed XML: unexpected end of document inside <{}>",
                        path.last().map(String::as_str).unwrap_or("?")
                    ));
                }
                break;
            }
            Event::Empty(_) => {
                // expand_empty_elements should prevent this, but tolerate it.
            }
            _ => {}
        }
    }

    if !saw_root {
        return Err("description has no <root> element".into());
    }
    if devices.is_empty() {
        return Err("description contains no usable <device> element".into());
    }
    let device_count = devices.len();

    // Prefer a MediaRenderer, then a MediaServer, then the device with the most
    // services. This handles routers/consoles that embed a renderer.
    devices.sort_by_key(|d| {
        let has_av = d.services.iter().any(|s| s.service_type.contains("AVTransport"));
        let has_cd = d
            .services
            .iter()
            .any(|s| s.service_type.contains("ContentDirectory"));
        let is_renderer = d.device_type.to_ascii_lowercase().contains("mediarenderer");
        let is_server = d.device_type.to_ascii_lowercase().contains("mediaserver");
        (
            !(has_av || is_renderer),
            !(has_cd || is_server),
            std::cmp::Reverse(d.services.len()),
        )
    });
    let chosen = devices
        .into_iter()
        .next()
        .ok_or_else(|| "no device found".to_string())?;

    let device = build_device(chosen, location, server_header, boot_id)?;
    Ok(ParsedDescription {
        device,
        embedded_devices: device_count.saturating_sub(1),
    })
}

fn apply_text(
    target: &str,
    text: &str,
    device_stack: &mut [RawDevice],
    service_stack: &mut [RawService],
    icon_stack: &mut [RawIcon],
) {
    let value = clean_text(text);
    if let Some(field) = target.strip_prefix("service:") {
        if let Some(service) = service_stack.last_mut() {
            match field {
                "serviceType" => service.service_type = value,
                "serviceId" => service.service_id = value,
                "SCPDURL" => service.scpd_url = value,
                "controlURL" => service.control_url = value,
                "eventSubURL" => service.event_sub_url = value,
                _ => {}
            }
        }
        return;
    }
    if let Some(field) = target.strip_prefix("icon:") {
        if let Some(icon) = icon_stack.last_mut() {
            match field {
                "mimetype" => icon.mimetype = value,
                "url" => icon.url = value,
                _ => {}
            }
        }
        return;
    }
    let Some(device) = device_stack.last_mut() else {
        return;
    };
    match target {
        "deviceType" => device.device_type = value,
        "friendlyName" => device.friendly_name = value,
        "manufacturer" => device.manufacturer = value,
        "manufacturerURL" => device.manufacturer_url = value,
        "modelDescription" => device.model_description = value,
        "modelName" => device.model_name = value,
        "modelNumber" => device.model_number = value,
        "serialNumber" => device.serial_number = value,
        "UDN" => device.udn = value,
        _ => {}
    }
}

fn build_device(
    raw: RawDevice,
    location: &Url,
    server_header: &str,
    boot_id: Option<String>,
) -> Result<UpnpDevice, String> {
    let mut udn = raw.udn.trim().to_string();
    if udn.is_empty() {
        return Err("device description has no UDN".into());
    }
    if !udn.to_ascii_lowercase().starts_with("uuid:") {
        udn = format!("uuid:{udn}");
    }

    let host = location
        .host()
        .ok_or_else(|| "description URL has no host".to_string())?;
    let address = match host {
        Host::Ipv4(v4) => IpAddr::V4(v4),
        Host::Ipv6(v6) => IpAddr::V6(v6),
        Host::Domain(_) => return Err("description URL must use a literal IP address".into()),
    };
    let port = location.port_or_known_default().unwrap_or(80);

    let mut services = Vec::new();
    for raw_service in raw.services {
        if raw_service.service_type.trim().is_empty() {
            continue;
        }
        let resolve = |value: &str| -> Option<String> {
            if value.trim().is_empty() {
                return None;
            }
            match resolve_device_url(location, value) {
                Ok(url) => Some(url.to_string()),
                Err(err) => {
                    tracing::warn!(target: "dlna_luna::discovery", "Ignoring service URL '{}': {}", value, err);
                    None
                }
            }
        };
        services.push(DeviceService {
            service_type: clean_text(&raw_service.service_type),
            service_id: clean_text(&raw_service.service_id),
            control_url: resolve(&raw_service.control_url),
            event_sub_url: resolve(&raw_service.event_sub_url),
            scpd_url: resolve(&raw_service.scpd_url),
        });
    }

    let has = |needle: &str| {
        services
            .iter()
            .any(|s| s.service_type.to_ascii_lowercase().contains(needle))
    };
    let av_transport = has(":service:avtransport:");
    let rendering_control = has(":service:renderingcontrol:");
    let connection_manager = has(":service:connectionmanager:");
    let content_directory = has(":service:contentdirectory:");
    let media_receiver_registrar = has("x_ms_mediareceiverregistrar");
    let capabilities = DeviceCapabilities {
        av_transport,
        rendering_control,
        connection_manager,
        content_directory,
        media_receiver_registrar,
        transport_control: av_transport,
        seek: av_transport,
        pause: av_transport,
        volume: rendering_control,
        mute: rendering_control,
    };

    let mut device_type = clean_text(&raw.device_type);
    if device_type.is_empty() {
        device_type = if av_transport {
            "urn:schemas-upnp-org:device:MediaRenderer:1".into()
        } else if content_directory {
            "urn:schemas-upnp-org:device:MediaServer:1".into()
        } else {
            "urn:schemas-upnp-org:device:Basic:1".into()
        };
    }

    let icon_url = raw
        .icons
        .iter()
        .filter(|i| {
            i.mimetype.is_empty()
                || i.mimetype.eq_ignore_ascii_case("image/png")
                || i.mimetype.eq_ignore_ascii_case("image/jpeg")
        })
        .find_map(|icon| resolve_device_url(location, &icon.url).ok())
        .map(|u| u.to_string());

    let now = now_ms();
    let device = UpnpDevice {
        udn,
        device_type,
        friendly_name: if raw.friendly_name.trim().is_empty() {
            clean_text(&raw.model_name)
        } else {
            clean_text(&raw.friendly_name)
        },
        manufacturer: clean_text(&raw.manufacturer),
        manufacturer_url: if raw.manufacturer_url.trim().is_empty() {
            None
        } else {
            Some(clean_text(&raw.manufacturer_url))
        },
        model_name: clean_text(&raw.model_name),
        model_number: clean_text(&raw.model_number),
        model_description: clean_text(&raw.model_description),
        serial_number: if raw.serial_number.trim().is_empty() {
            None
        } else {
            Some(clean_text(&raw.serial_number))
        },
        location: location.to_string(),
        address: address.to_string(),
        port,
        hostname: None,
        server: server_header.chars().take(256).collect(),
        services,
        capabilities,
        last_seen_ms: now,
        first_seen_ms: now,
        expires_at_ms: now + 30 * 60 * 1000,
        online: true,
        boot_id,
        icon_url,
    };
    Ok(device)
}

/// Validate that an SSDP LOCATION host matches the response source IP. This
/// prevents a spoofed SSDP packet from pointing the fetcher at another host.
pub fn location_matches_source(location: &Url, source_ip: IpAddr) -> bool {
    match (location.host(), source_ip) {
        (Some(Host::Ipv4(v4)), IpAddr::V4(src)) => v4 == src,
        (Some(Host::Ipv6(v6)), IpAddr::V6(src)) => v6 == src,
        _ => false,
    }
}

/// Best-effort reverse DNS with a short timeout, executed by the scanner.
pub async fn reverse_lookup(ip: IpAddr) -> Option<String> {
    let lookup = tokio::task::spawn_blocking(move || dns_lookup::lookup_addr(&ip).ok());
    match tokio::time::timeout(Duration::from_millis(800), lookup).await {
        Ok(Ok(Some(name))) if !name.is_empty() && name != ip.to_string() => Some(name),
        _ => None,
    }
}

/// Build a placeholder device for tests.
#[cfg(test)]
pub fn test_device(udn: &str, address: std::net::Ipv4Addr) -> UpnpDevice {
    UpnpDevice {
        udn: udn.into(),
        device_type: "urn:schemas-upnp-org:device:MediaRenderer:1".into(),
        friendly_name: "Test Renderer".into(),
        manufacturer: "Test".into(),
        manufacturer_url: None,
        model_name: "Mock".into(),
        model_number: "1".into(),
        model_description: String::new(),
        serial_number: None,
        location: format!("http://{address}:9999/desc.xml"),
        address: address.to_string(),
        port: 9999,
        hostname: None,
        server: "Test".into(),
        services: vec![],
        capabilities: DeviceCapabilities::default(),
        last_seen_ms: now_ms(),
        first_seen_ms: now_ms(),
        expires_at_ms: now_ms() + 60_000,
        online: true,
        boot_id: None,
        icon_url: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"<?xml version="1.0"?>
<root xmlns="urn:schemas-upnp-org:device-1-0">
  <specVersion><major>1</major><minor>0</minor></specVersion>
  <device>
    <deviceType>urn:schemas-upnp-org:device:MediaRenderer:1</deviceType>
    <friendlyName>Living Room TV &amp; Sound</friendlyName>
    <manufacturer>Acme</manufacturer>
    <modelName>SuperTV</modelName>
    <UDN>uuid:12345678-1234-1234-1234-123456789abc</UDN>
    <serviceList>
      <service>
        <serviceType>urn:schemas-upnp-org:service:AVTransport:1</serviceType>
        <serviceId>urn:upnp-org:serviceId:AVTransport</serviceId>
        <controlURL>/AVTransport/control</controlURL>
        <eventSubURL>/AVTransport/event</eventSubURL>
        <SCPDURL>/AVTransport/scpd.xml</SCPDURL>
      </service>
      <service>
        <serviceType>urn:schemas-upnp-org:service:RenderingControl:1</serviceType>
        <serviceId>urn:upnp-org:serviceId:RenderingControl</serviceId>
        <controlURL>/RenderingControl/control</controlURL>
        <eventSubURL>/RenderingControl/event</eventSubURL>
        <SCPDURL>/RenderingControl/scpd.xml</SCPDURL>
      </service>
    </serviceList>
  </device>
</root>"#;

    #[test]
    fn parses_renderer_description() {
        let url = Url::parse("http://192.168.1.50:1400/description.xml").unwrap();
        let parsed = parse_device_description(SAMPLE, &url, "Linux UPnP/1.0", None).unwrap();
        let dev = parsed.device;
        assert_eq!(dev.friendly_name, "Living Room TV & Sound");
        assert_eq!(dev.address, "192.168.1.50");
        assert!(dev.capabilities.av_transport);
        assert!(dev.capabilities.rendering_control);
        assert!(dev.capabilities.seek);
        assert_eq!(dev.services.len(), 2);
        assert_eq!(
            dev.service("AVTransport").unwrap().control_url.as_deref(),
            Some("http://192.168.1.50:1400/AVTransport/control")
        );
    }

    #[test]
    fn rejects_doctype_and_bad_xml() {
        let url = Url::parse("http://192.168.1.50:1400/description.xml").unwrap();
        let bad = r#"<?xml version="1.0"?><!DOCTYPE foo [ <!ENTITY xxe SYSTEM "file:///etc/passwd"> ]><root><device><UDN>uuid:x</UDN><friendlyName>&xxe;</friendlyName></device></root>"#;
        assert!(parse_device_description(bad, &url, "", None).is_err());
        assert!(parse_device_description("<root><device>", &url, "", None).is_err());
    }

    #[test]
    fn rejects_public_service_urls() {
        let xml = SAMPLE.replace(
            "<controlURL>/AVTransport/control</controlURL>",
            "<controlURL>http://8.8.8.8/control</controlURL>",
        );
        let url = Url::parse("http://192.168.1.50:1400/description.xml").unwrap();
        let parsed = parse_device_description(&xml, &url, "", None).unwrap();
        assert!(parsed.device.service("AVTransport").unwrap().control_url.is_none());
    }

    #[test]
    fn location_must_match_source() {
        let url = Url::parse("http://192.168.1.50:1400/description.xml").unwrap();
        assert!(location_matches_source(&url, "192.168.1.50".parse().unwrap()));
        assert!(!location_matches_source(&url, "192.168.1.51".parse().unwrap()));
    }
}
