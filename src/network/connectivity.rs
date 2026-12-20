//! Network diagnostics and URL safety validation.
//!
//! Every URL received through SSDP or a UPnP description is treated as
//! untrusted. Only `http` URLs that target a literal LAN IP address are
//! accepted, which prevents the discovery engine from being used as an SSRF
//! primitive against public or arbitrary endpoints.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use url::{Host, Url};

use crate::core::state::SharedState;
use crate::network::interfaces::NetworkSnapshot;
use crate::network::multicast::make_multicast_sender;
use crate::utils::time::now_ms;
use crate::utils::validation::{is_lan_ip, tcp_port_available, udp_port_available};

/// Severity of a diagnostic check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DiagnosticStatus {
    Info,
    Ok,
    Warn,
    Error,
}

impl DiagnosticStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Info => "INFO",
            Self::Ok => "OK",
            Self::Warn => "WARN",
            Self::Error => "ERROR",
        }
    }
}

/// One diagnostic check result.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiagnosticEntry {
    pub name: String,
    pub status: DiagnosticStatus,
    pub detail: String,
}

/// Latest diagnostics report, shown in the GUI and exported to file.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DiagnosticsReport {
    pub last_run_ms: Option<i64>,
    pub entries: Vec<DiagnosticEntry>,
}

impl DiagnosticsReport {
    pub fn push(&mut self, name: impl Into<String>, status: DiagnosticStatus, detail: impl Into<String>) {
        self.entries.push(DiagnosticEntry {
            name: name.into(),
            status,
            detail: detail.into(),
        });
    }
}

/// Validate that a URL is a plain HTTP URL pointing at a LAN IP literal.
///
/// Rejects public addresses, unspecified/multicast/broadcast targets and
/// hostnames (which could be re-bound via DNS after validation).
pub fn validate_device_url(url: &Url) -> Result<(), String> {
    if url.scheme() != "http" {
        return Err(format!("unsupported URL scheme '{}'", url.scheme()));
    }
    if url.port() == Some(0) {
        return Err("URL uses port 0".into());
    }
    let ip = match url.host() {
        Some(Host::Ipv4(v4)) => IpAddr::V4(v4),
        Some(Host::Ipv6(v6)) => IpAddr::V6(v6),
        Some(Host::Domain(domain)) => {
            return Err(format!(
                "URL host '{domain}' is a hostname; only literal LAN IP addresses are allowed"
            ))
        }
        None => return Err("URL has no host".into()),
    };
    validate_device_ip(ip)
}

/// Validate a device IP address (literal, LAN, not multicast/broadcast).
pub fn validate_device_ip(ip: IpAddr) -> Result<(), String> {
    match ip {
        IpAddr::V4(v4) => {
            if v4.is_unspecified() || v4.is_broadcast() || v4.is_multicast() {
                return Err(format!("IP address {v4} is not a unicast host address"));
            }
        }
        IpAddr::V6(v6) => {
            if v6.is_unspecified() || v6.is_multicast() {
                return Err(format!("IP address {v6} is not a unicast host address"));
            }
        }
    }
    if !is_lan_ip(ip) {
        return Err(format!(
            "IP address {ip} is not a private, link-local or loopback address"
        ));
    }
    Ok(())
}

/// Resolve a (possibly relative) URL from a device description and validate it.
pub fn resolve_device_url(base: &Url, reference: &str) -> Result<Url, String> {
    let reference = reference.trim();
    if reference.is_empty() {
        return Err("empty URL".into());
    }
    if reference.len() > 2048 {
        return Err("URL is too long".into());
    }
    let url = base
        .join(reference)
        .map_err(|e| format!("invalid URL '{reference}': {e}"))?;
    validate_device_url(&url)?;
    Ok(url)
}

/// Whether two URLs target the same host (used to keep control URLs on the
/// discovered device).
pub fn same_host(a: &Url, b: &Url) -> bool {
    match (a.host(), b.host()) {
        (Some(Host::Ipv4(x)), Some(Host::Ipv4(y))) => x == y,
        (Some(Host::Ipv6(x)), Some(Host::Ipv6(y))) => x == y,
        _ => false,
    }
}

/// Run active diagnostics: interface/route checks, port checks and an SSDP
/// multicast probe. Results are stored in shared state and logged.
pub async fn run_diagnostics(shared: &Arc<SharedState>) -> DiagnosticsReport {
    let config = shared.config_snapshot();
    let snapshot = shared.network.read().clone();
    let server = shared.server_snapshot();
    let mut report = DiagnosticsReport::default();

    // Interfaces
    if let Some(err) = &snapshot.error {
        report.push("Interfaces", DiagnosticStatus::Error, err.clone());
    } else if snapshot.interfaces.is_empty() {
        report.push("Interfaces", DiagnosticStatus::Error, "No network interfaces found.");
    } else {
        report.push(
            "Interfaces",
            DiagnosticStatus::Ok,
            format!(
                "{} adapter(s): {}",
                snapshot.interfaces.len(),
                snapshot
                    .interfaces
                    .iter()
                    .map(|i| i.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        );
    }

    // Selected interface
    if let Some(iface) = snapshot.selected_interface() {
        report.push(
            "Selected interface",
            DiagnosticStatus::Ok,
            format!(
                "{} — IPv4 {:?}, IPv6 {:?}",
                iface.name,
                iface.primary_ipv4().map(|i| i.to_string()),
                iface.primary_ipv6().map(|i| i.to_string())
            ),
        );
    } else {
        report.push(
            "Selected interface",
            DiagnosticStatus::Error,
            "No interface selected. Choose one in Network settings.",
        );
    }

    // Gateway
    match snapshot.default_gateway {
        Some(gw) => report.push("Default gateway", DiagnosticStatus::Ok, gw.to_string()),
        None => report.push(
            "Default gateway",
            DiagnosticStatus::Warn,
            "No IPv4 default gateway detected (normal for isolated LANs).",
        ),
    }

    // HTTP port
    let http_bind: IpAddr = config
        .network
        .bind_address
        .parse()
        .unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
    if server.running {
        report.push(
            "HTTP server",
            DiagnosticStatus::Ok,
            format!(
                "Listening on port {} ({})",
                server.http_port,
                server.endpoint().unwrap_or_else(|| "no endpoint".into())
            ),
        );
    } else if tcp_port_available(http_bind, config.server.http_port) {
        report.push(
            "HTTP port",
            DiagnosticStatus::Ok,
            format!("TCP {} is available.", config.server.http_port),
        );
    } else {
        report.push(
            "HTTP port",
            DiagnosticStatus::Error,
            format!(
                "TCP {} on {} is already in use or blocked.",
                config.server.http_port, http_bind
            ),
        );
    }

    // SSDP port
    if server.running && server.ssdp_running {
        report.push(
            "SSDP listener",
            DiagnosticStatus::Ok,
            format!("Listening on UDP {} (multicast {}).", config.network.ssdp_port, config.network.multicast_address),
        );
    } else if !config.network.ssdp_enabled {
        report.push("SSDP listener", DiagnosticStatus::Info, "SSDP is disabled in settings.");
    } else if let Some(err) = &server.ssdp_error {
        report.push("SSDP listener", DiagnosticStatus::Error, err.clone());
    } else if udp_port_available(http_bind, config.network.ssdp_port) {
        report.push(
            "SSDP port",
            DiagnosticStatus::Ok,
            format!("UDP {} is available.", config.network.ssdp_port),
        );
    } else {
        report.push(
            "SSDP port",
            DiagnosticStatus::Warn,
            format!(
                "UDP {} is in use by another process (possibly the OS SSDP service). Discovery may still work via unicast; server advertisements may be limited.",
                config.network.ssdp_port
            ),
        );
    }

    // Multicast probe
    if let Some(ip) = snapshot.selected_ipv4 {
        if let Ok(group) = config.network.multicast_address.parse::<Ipv4Addr>() {
            let responses = multicast_probe(ip, group, config.network.ssdp_port, 2).await;
            match responses {
                Ok(count) if count > 0 => report.push(
                    "SSDP multicast probe",
                    DiagnosticStatus::Ok,
                    format!("M-SEARCH sent via {ip}; {count} SSDP response(s) received."),
                ),
                Ok(_) => report.push(
                    "SSDP multicast probe",
                    DiagnosticStatus::Warn,
                    format!(
                        "M-SEARCH sent via {ip} but no devices responded within 2s. Normal on quiet networks; if devices exist, allow UDP {} and multicast {} through the firewall.",
                        config.network.ssdp_port, group
                    ),
                ),
                Err(err) => report.push("SSDP multicast probe", DiagnosticStatus::Error, err),
            }
        }
    } else {
        report.push(
            "SSDP multicast probe",
            DiagnosticStatus::Warn,
            "Skipped: no IPv4 address selected.",
        );
    }

    report.push(
        "Firewall",
        DiagnosticStatus::Info,
        format!(
            "Allow inbound TCP {} and UDP {} (multicast {}) in the OS firewall for other devices to reach this server. The application never changes firewall or network settings automatically.",
            config.server.http_port, config.network.ssdp_port, config.network.multicast_address
        ),
    );
    report.push(
        "Hostname",
        DiagnosticStatus::Info,
        if snapshot.hostname.is_empty() {
            "Unknown".to_string()
        } else {
            snapshot.hostname.clone()
        },
    );

    report.last_run_ms = Some(now_ms());
    *shared.diagnostics.write() = report.clone();
    for entry in &report.entries {
        match entry.status {
            DiagnosticStatus::Error => tracing::error!(target: "dlna_luna::diagnostics", "{}: {}", entry.name, entry.detail),
            DiagnosticStatus::Warn => tracing::warn!(target: "dlna_luna::diagnostics", "{}: {}", entry.name, entry.detail),
            _ => tracing::info!(target: "dlna_luna::diagnostics", "{}: {}", entry.name, entry.detail),
        }
    }
    shared.bump_ui();
    report
}

/// Send one M-SEARCH over multicast and count SSDP responses.
async fn multicast_probe(
    interface: Ipv4Addr,
    group: Ipv4Addr,
    port: u16,
    timeout_secs: u64,
) -> Result<usize, String> {
    let std_socket = make_multicast_sender(interface, 2).map_err(|e| format!("socket: {e}"))?;
    let socket = tokio::net::UdpSocket::from_std(std_socket).map_err(|e| format!("socket: {e}"))?;
    let request = format!(
        "M-SEARCH * HTTP/1.1\r\nHOST: {group}:{port}\r\nMAN: \"ssdp:discover\"\r\nMX: 1\r\nST: ssdp:all\r\nUSER-AGENT: {}/{}\r\n\r\n",
        "Windows/10.0 UPnP/1.0",
        crate::PRODUCT_NAME
    );
    socket
        .send_to(request.as_bytes(), SocketAddr::from((group, port)))
        .await
        .map_err(|e| format!("multicast send failed: {e}"))?;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout_secs);
    let mut buf = [0u8; 2048];
    let mut count = 0usize;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        match tokio::time::timeout(remaining, socket.recv_from(&mut buf)).await {
            Ok(Ok((n, _from))) => {
                if buf[..n].starts_with(b"HTTP/1.1 200") || buf[..n].starts_with(b"HTTP/1.0 200") {
                    count += 1;
                }
            }
            Ok(Err(_)) => break,
            Err(_) => break,
        }
    }
    Ok(count)
}

/// Lookup the selected interface's subnet for diagnostics display.
pub fn subnet_label(snapshot: &NetworkSnapshot) -> Option<String> {
    let iface = snapshot.selected_interface()?;
    let addr = iface.ipv4.first()?;
    Some(format!("{}/{}", addr.address, addr.prefix_len))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_public_and_hostname_urls() {
        assert!(validate_device_url(&Url::parse("http://192.168.1.5:1400/desc.xml").unwrap()).is_ok());
        assert!(validate_device_url(&Url::parse("http://8.8.8.8/desc.xml").unwrap()).is_err());
        assert!(validate_device_url(&Url::parse("http://example.com/desc.xml").unwrap()).is_err());
        assert!(validate_device_url(&Url::parse("file:///etc/passwd").unwrap()).is_err());
        assert!(validate_device_url(&Url::parse("http://0.0.0.0:80/").unwrap()).is_err());
        assert!(validate_device_url(&Url::parse("http://239.255.255.250/").unwrap()).is_err());
    }

    #[test]
    fn resolves_relative_urls() {
        let base = Url::parse("http://192.168.1.5:1400/xml/device.xml").unwrap();
        let resolved = resolve_device_url(&base, "../AVTransport/scpd.xml").unwrap();
        assert_eq!(resolved.as_str(), "http://192.168.1.5:1400/AVTransport/scpd.xml");
        assert!(resolve_device_url(&base, "http://10.0.0.2:80/ctl").is_ok());
        assert!(resolve_device_url(&base, "http://evil.example/ctl").is_err());
    }
}
