//! SSDP (Simple Service Discovery Protocol) over UDP multicast.
//!
//! Implements both sides:
//! - [`SsdpAdvertiser`] answers M-SEARCH requests for our MediaServer and
//!   periodically multicasts `ssdp:alive` / `ssdp:byebye` notifications.
//! - [`run_discoverer`] sends periodic M-SEARCH bursts and turns unicast
//!   responses into [`DiscoveryHint`]s for the device scanner.

use std::collections::HashSet;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::net::UdpSocket;
use tokio::sync::mpsc::UnboundedSender;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::discovery::device_registry::DeviceCapabilities;
use crate::network::connectivity::validate_device_url;
use crate::network::multicast::{make_multicast_listener, make_multicast_sender};

pub const SSDP_MULTICAST_ADDR: Ipv4Addr = Ipv4Addr::new(239, 255, 255, 250);
pub const SSDP_PORT: u16 = 1900;
pub const SSDP_MAX_AGE_SECS: u64 = 1800;
pub const SSDP_MAN_DISCOVER: &str = "\"ssdp:discover\"";

/// UPnP device types and services advertised by the MediaServer.
pub const MEDIA_SERVER_DEVICE_TYPE: &str = "urn:schemas-upnp-org:device:MediaServer:1";
pub const CONTENT_DIRECTORY_SERVICE: &str = "urn:schemas-upnp-org:service:ContentDirectory:1";
pub const CONNECTION_MANAGER_SERVICE: &str = "urn:schemas-upnp-org:service:ConnectionManager:1";
pub const REGISTRAR_SERVICE: &str = "urn:microsoft.com:service:X_MS_MediaReceiverRegistrar:1";

/// Kind of SSDP sighting forwarded to the scanner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HintKind {
    Response,
    NotifyAlive,
    NotifyByebye,
}

/// A validated sighting of a remote device.
#[derive(Debug, Clone)]
pub struct DiscoveryHint {
    pub kind: HintKind,
    pub udn: String,
    pub usn: String,
    pub st: String,
    pub location: Option<Url>,
    pub server: String,
    pub source: SocketAddr,
    pub cache_max_age_secs: u64,
    pub boot_id: Option<String>,
}

/// A parsed SSDP request, response or notification.
#[derive(Debug, Clone)]
pub struct SsdpMessage {
    pub first_line: String,
    pub headers: Vec<(String, String)>,
}

impl SsdpMessage {
    /// Parse a datagram. Returns `None` for non-SSDP or malformed input.
    pub fn parse(data: &[u8]) -> Option<Self> {
        if data.is_empty() || data.len() > 8192 {
            return None;
        }
        let text = std::str::from_utf8(data).ok()?;
        let mut lines = text.split(['\r', '\n']).filter(|l| !l.is_empty());
        let first_line = lines.next()?.trim().to_string();
        let upper = first_line.to_ascii_uppercase();
        if !(upper.starts_with("HTTP/1.1 200")
            || upper.starts_with("HTTP/1.0 200")
            || upper.starts_with("M-SEARCH ")
            || upper.starts_with("NOTIFY "))
        {
            return None;
        }
        let mut headers = Vec::new();
        for line in lines.take(64) {
            if let Some((name, value)) = line.split_once(':') {
                let name = name.trim().to_ascii_lowercase();
                if !name.is_empty() && name.len() <= 64 {
                    headers.push((name, value.trim().to_string()));
                }
            }
        }
        Some(Self {
            first_line,
            headers,
        })
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        let lower = name.to_ascii_lowercase();
        self.headers
            .iter()
            .find(|(k, _)| k == &lower)
            .map(|(_, v)| v.as_str())
    }

    pub fn is_response(&self) -> bool {
        let upper = self.first_line.to_ascii_uppercase();
        upper.starts_with("HTTP/1.1 200") || upper.starts_with("HTTP/1.0 200")
    }

    pub fn is_msearch(&self) -> bool {
        self.first_line.to_ascii_uppercase().starts_with("M-SEARCH ")
    }

    pub fn is_notify(&self) -> bool {
        self.first_line.to_ascii_uppercase().starts_with("NOTIFY ")
    }

    pub fn st(&self) -> Option<&str> {
        self.header("st").or_else(|| self.header("nt"))
    }

    pub fn usn(&self) -> Option<&str> {
        self.header("usn")
    }

    pub fn location(&self) -> Option<&str> {
        self.header("location")
    }

    pub fn nts(&self) -> Option<&str> {
        self.header("nts")
    }

    pub fn server(&self) -> &str {
        self.header("server").unwrap_or("")
    }

    pub fn boot_id(&self) -> Option<String> {
        self.header("bootid.upnp.org")
            .map(|s| s.trim().chars().take(32).collect())
    }

    /// Parse CACHE-CONTROL max-age, clamped to a sane range.
    pub fn cache_max_age_secs(&self) -> u64 {
        let Some(value) = self.header("cache-control") else {
            return SSDP_MAX_AGE_SECS;
        };
        for part in value.split(',') {
            let part = part.trim();
            let lower = part.to_ascii_lowercase();
            if let Some(rest) = lower.strip_prefix("max-age") {
                if let Some(num) = rest.trim_start().strip_prefix('=') {
                    if let Ok(secs) = num.trim().parse::<u64>() {
                        return secs.clamp(5, 86_400);
                    }
                }
            }
        }
        SSDP_MAX_AGE_SECS
    }

    pub fn mx_seconds(&self) -> u32 {
        self.header("mx")
            .and_then(|v| v.trim().parse::<u32>().ok())
            .unwrap_or(1)
            .clamp(1, 5)
    }

    pub fn man_is_discover(&self) -> bool {
        match self.header("man") {
            Some(v) => v.to_ascii_lowercase().contains("ssdp:discover"),
            // Be lenient with clients that omit MAN.
            None => true,
        }
    }
}

/// Extract the device UDN (`uuid:...`) from an SSDP USN.
pub fn udn_from_usn(usn: &str) -> Option<String> {
    let first = usn.split("::").next()?.trim();
    if first.len() > 5 && first[..5].eq_ignore_ascii_case("uuid:") {
        Some(first.to_string())
    } else {
        None
    }
}

/// Build an M-SEARCH request.
pub fn build_msearch(st: &str, mx: u32, user_agent: &str, host: &str) -> String {
    format!(
        "M-SEARCH * HTTP/1.1\r\nHOST: {host}\r\nMAN: {SSDP_MAN_DISCOVER}\r\nMX: {mx}\r\nST: {st}\r\nUSER-AGENT: {user_agent}\r\n\r\n"
    )
}

/// All (ST, USN) pairs advertised by the MediaServer.
pub fn advertised_types(udn: &str) -> Vec<(String, String)> {
    let udn = if udn.to_ascii_lowercase().starts_with("uuid:") {
        udn.to_string()
    } else {
        format!("uuid:{udn}")
    };
    let types = [
        "upnp:rootdevice".to_string(),
        udn.clone(),
        MEDIA_SERVER_DEVICE_TYPE.to_string(),
        CONTENT_DIRECTORY_SERVICE.to_string(),
        CONNECTION_MANAGER_SERVICE.to_string(),
        REGISTRAR_SERVICE.to_string(),
    ];
    types
        .into_iter()
        .map(|st| {
            // Per UPnP Device Architecture: the UUID advertisement uses the
            // bare UDN as USN; all other advertisements append "::<type>".
            let usn = if st == udn {
                udn.clone()
            } else {
                format!("{udn}::{st}")
            };
            (st, usn)
        })
        .collect()
}

/// Configuration for the SSDP advertiser.
#[derive(Debug, Clone)]
pub struct AdvertiserConfig {
    /// Full UDN including `uuid:` prefix.
    pub udn: String,
    pub location: String,
    pub server: String,
    pub friendly_name: String,
    pub multicast_addr: Ipv4Addr,
    pub port: u16,
    pub ttl: u32,
    pub interface: Ipv4Addr,
    pub advertise_interval_secs: u64,
}

/// SSDP server-side socket and state.
pub struct SsdpAdvertiser {
    cfg: Arc<AdvertiserConfig>,
    socket: Arc<UdpSocket>,
    boot_id: u32,
}

impl SsdpAdvertiser {
    /// Bind the multicast listener on the configured SSDP port.
    pub fn bind(cfg: AdvertiserConfig) -> Result<Self, String> {
        let std_socket = make_multicast_listener(cfg.port, cfg.multicast_addr, cfg.interface, cfg.ttl)
            .map_err(|e| {
                format!(
                    "cannot bind UDP {} and join {} on {}: {e}",
                    cfg.port, cfg.multicast_addr, cfg.interface
                )
            })?;
        let socket = UdpSocket::from_std(std_socket).map_err(|e| format!("socket setup: {e}"))?;
        let boot_id = (SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(1)
            & 0x7fff_ffff) as u32;
        Ok(Self {
            cfg: Arc::new(cfg),
            socket: Arc::new(socket),
            boot_id: boot_id.max(1),
        })
    }

    /// Run until cancelled. Sends `ssdp:byebye` on shutdown.
    pub async fn run(self, cancel: CancellationToken, hints: UnboundedSender<DiscoveryHint>) {
        let this = Arc::new(self);
        let cfg = Arc::clone(&this.cfg);
        let socket = Arc::clone(&this.socket);
        let boot_id = this.boot_id;

        tracing::info!(
            target: "dlna_luna::ssdp",
            "SSDP advertiser listening on UDP {} ({}) for {}",
            cfg.port,
            cfg.multicast_addr,
            cfg.udn
        );

        // Initial alive burst.
        for _ in 0..2 {
            this.send_notify_all(true).await;
            tokio::time::sleep(Duration::from_millis(120)).await;
        }

        let period = Duration::from_secs(cfg.advertise_interval_secs.clamp(60, 86_400));
        let mut ticker = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut buf = vec![0u8; 4096];

        loop {
            tokio::select! {
                _ = cancel.cancelled() => {
                    this.send_notify_all(false).await;
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    this.send_notify_all(false).await;
                    tracing::info!(target: "dlna_luna::ssdp", "SSDP advertiser stopped (byebye sent)");
                    break;
                }
                _ = ticker.tick() => {
                    this.send_notify_all(true).await;
                }
                result = socket.recv_from(&mut buf) => {
                    match result {
                        Ok((n, source)) => {
                            let Some(msg) = SsdpMessage::parse(&buf[..n]) else { continue };
                            if msg.is_msearch() {
                                this.handle_msearch(&msg, source, boot_id);
                            } else if msg.is_notify() {
                                if let Some(hint) = hint_from_notify(&msg, source, &cfg.udn) {
                                    let _ = hints.send(hint);
                                }
                            }
                        }
                        Err(err) => {
                            tracing::debug!(target: "dlna_luna::ssdp", "SSDP receive error: {}", err);
                            tokio::time::sleep(Duration::from_millis(50)).await;
                        }
                    }
                }
            }
        }
    }

    fn handle_msearch(self: &Arc<Self>, msg: &SsdpMessage, source: SocketAddr, boot_id: u32) {
        if !source.ip().is_ipv4() || !msg.man_is_discover() {
            return;
        }
        let Some(st) = msg.st() else { return };
        let all = advertised_types(&self.cfg.udn);
        let responses: Vec<(String, String)> = if st.eq_ignore_ascii_case("ssdp:all") {
            all
        } else {
            all.into_iter()
                .filter(|(t, _)| t.eq_ignore_ascii_case(st))
                .collect()
        };
        if responses.is_empty() {
            return;
        }

        let mx_ms = msg.mx_seconds() * 1000;
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0);
        let jitter = (nanos ^ (source.port() as u32).wrapping_mul(2_654_435_761)) % mx_ms.max(1);
        let delay = Duration::from_millis((jitter as u64).min(2000));

        let st_label = msg.st().unwrap_or("").to_string();
        let this = Arc::clone(self);
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            let specific = responses.len() == 1;
            for (st, usn) in responses {
                let response = this.build_msearch_response(&st, &usn, boot_id);
                let _ = this.socket.send_to(response.as_bytes(), source).await;
                if specific {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    let _ = this.socket.send_to(response.as_bytes(), source).await;
                }
            }
            tracing::debug!(
                target: "dlna_luna::ssdp",
                "Answered M-SEARCH from {} (ST {})",
                source,
                st_label
            );
        });
    }

    fn build_msearch_response(&self, st: &str, usn: &str, boot_id: u32) -> String {
        format!(
            "HTTP/1.1 200 OK\r\n\
             CACHE-CONTROL: max-age={SSDP_MAX_AGE_SECS}\r\n\
             DATE: {}\r\n\
             EXT:\r\n\
             LOCATION: {}\r\n\
             SERVER: {}\r\n\
             ST: {st}\r\n\
             USN: {usn}\r\n\
             BOOTID.UPNP.ORG: {boot_id}\r\n\
             CONFIGID.UPNP.ORG: 1\r\n\
             \r\n",
            httpdate::fmt_http_date(SystemTime::now()),
            self.cfg.location,
            self.cfg.server
        )
    }

    async fn send_notify_all(&self, alive: bool) {
        let target = SocketAddr::from((self.cfg.multicast_addr, self.cfg.port));
        for (st, usn) in advertised_types(&self.cfg.udn) {
            let msg = if alive {
                format!(
                    "NOTIFY * HTTP/1.1\r\n\
                     HOST: {}:{}\r\n\
                     CACHE-CONTROL: max-age={SSDP_MAX_AGE_SECS}\r\n\
                     LOCATION: {}\r\n\
                     NT: {st}\r\n\
                     NTS: ssdp:alive\r\n\
                     SERVER: {}\r\n\
                     USN: {usn}\r\n\
                     BOOTID.UPNP.ORG: {}\r\n\
                     CONFIGID.UPNP.ORG: 1\r\n\
                     \r\n",
                    self.cfg.multicast_addr,
                    self.cfg.port,
                    self.cfg.location,
                    self.cfg.server,
                    self.boot_id
                )
            } else {
                format!(
                    "NOTIFY * HTTP/1.1\r\n\
                     HOST: {}:{}\r\n\
                     NT: {st}\r\n\
                     NTS: ssdp:byebye\r\n\
                     USN: {usn}\r\n\
                     BOOTID.UPNP.ORG: {}\r\n\
                     \r\n",
                    self.cfg.multicast_addr, self.cfg.port, self.boot_id
                )
            };
            if let Err(err) = self.socket.send_to(msg.as_bytes(), target).await {
                tracing::debug!(target: "dlna_luna::ssdp", "SSDP NOTIFY send failed: {}", err);
                break;
            }
            tokio::time::sleep(Duration::from_millis(8)).await;
        }
    }
}

fn hint_from_notify(msg: &SsdpMessage, source: SocketAddr, own_udn: &str) -> Option<DiscoveryHint> {
    let usn = msg.usn()?.to_string();
    let udn = udn_from_usn(&usn)?;
    if udn.eq_ignore_ascii_case(own_udn) {
        return None;
    }
    let nts = msg.nts()?.trim();
    let byebye = nts.eq_ignore_ascii_case("ssdp:byebye");
    if !byebye && !nts.eq_ignore_ascii_case("ssdp:alive") && !nts.eq_ignore_ascii_case("ssdp:update") {
        return None;
    }
    let location = match msg.location() {
        Some(loc) => match Url::parse(loc) {
            Ok(url) if validate_device_url(&url).is_ok() => Some(url),
            _ => {
                if byebye {
                    None
                } else {
                    return None;
                }
            }
        },
        None if byebye => None,
        None => return None,
    };
    Some(DiscoveryHint {
        kind: if byebye {
            HintKind::NotifyByebye
        } else {
            HintKind::NotifyAlive
        },
        udn,
        usn,
        st: msg.st().unwrap_or("").to_string(),
        location,
        server: msg.server().to_string(),
        source,
        cache_max_age_secs: msg.cache_max_age_secs(),
        boot_id: msg.boot_id(),
    })
}

/// Configuration for the periodic M-SEARCH discoverer.
#[derive(Debug, Clone)]
pub struct DiscovererConfig {
    pub multicast_addr: Ipv4Addr,
    pub port: u16,
    pub interface: Ipv4Addr,
    pub ttl: u32,
    pub interval: Duration,
    pub timeout: Duration,
    pub user_agent: String,
}

/// Targets searched each burst. `ssdp:all` catches generic devices; the
/// specific searches improve response rates on TVs that only answer exact STs.
const SEARCH_TARGETS: &[&str] = &[
    "ssdp:all",
    "urn:schemas-upnp-org:device:MediaRenderer:1",
    "urn:schemas-upnp-org:device:MediaServer:1",
    "urn:schemas-upnp-org:service:AVTransport:1",
    "urn:schemas-upnp-org:service:ContentDirectory:1",
];

/// Run periodic M-SEARCH discovery until cancelled.
pub async fn run_discoverer(
    cfg: DiscovererConfig,
    cancel: CancellationToken,
    hints: UnboundedSender<DiscoveryHint>,
) -> Result<(), String> {
    let std_socket =
        make_multicast_sender(cfg.interface, cfg.ttl).map_err(|e| format!("socket: {e}"))?;
    let socket = UdpSocket::from_std(std_socket).map_err(|e| format!("socket: {e}"))?;
    let target = SocketAddr::from((cfg.multicast_addr, cfg.port));
    let host = format!("{}:{}", cfg.multicast_addr, cfg.port);
    tracing::info!(
        target: "dlna_luna::ssdp",
        "SSDP discovery started via {} every {}s (timeout {}s)",
        cfg.interface,
        cfg.interval.as_secs(),
        cfg.timeout.as_secs()
    );

    let mut buf = vec![0u8; 4096];
    loop {
        if cancel.is_cancelled() {
            break;
        }
        let burst_start = tokio::time::Instant::now();
        let mut sent_ok = false;
        for st in SEARCH_TARGETS {
            let msg = build_msearch(st, 2, &cfg.user_agent, &host);
            match socket.send_to(msg.as_bytes(), target).await {
                Ok(_) => sent_ok = true,
                Err(err) => {
                    tracing::debug!(target: "dlna_luna::ssdp", "M-SEARCH send failed: {}", err);
                }
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        if !sent_ok {
            tracing::warn!(target: "dlna_luna::ssdp", "No M-SEARCH could be sent via {}", cfg.interface);
        }

        let deadline = burst_start + cfg.timeout;
        let mut seen: HashSet<(String, String)> = HashSet::new();
        let mut responses = 0usize;
        loop {
            let now = tokio::time::Instant::now();
            if now >= deadline {
                break;
            }
            tokio::select! {
                _ = cancel.cancelled() => return Ok(()),
                result = tokio::time::timeout(deadline - now, socket.recv_from(&mut buf)) => {
                    match result {
                        Ok(Ok((n, source))) => {
                            let Some(msg) = SsdpMessage::parse(&buf[..n]) else { continue };
                            if !msg.is_response() {
                                continue;
                            }
                            let Some(usn) = msg.usn() else { continue };
                            let Some(udn) = udn_from_usn(usn) else { continue };
                            let Some(st) = msg.st() else { continue };
                            let location = match msg.location().and_then(|l| Url::parse(l).ok()) {
                                Some(url) if validate_device_url(&url).is_ok() => url,
                                _ => {
                                    tracing::debug!(target: "dlna_luna::ssdp", "Ignoring SSDP response from {} with invalid LOCATION", source);
                                    continue;
                                }
                            };
                            if !seen.insert((udn.to_ascii_lowercase(), location.to_string())) {
                                continue;
                            }
                            responses += 1;
                            let hint = DiscoveryHint {
                                kind: HintKind::Response,
                                udn,
                                usn: usn.to_string(),
                                st: st.to_string(),
                                location: Some(location),
                                server: msg.server().to_string(),
                                source,
                                cache_max_age_secs: msg.cache_max_age_secs(),
                                boot_id: msg.boot_id(),
                            };
                            let _ = hints.send(hint);
                        }
                        Ok(Err(err)) => {
                            tracing::debug!(target: "dlna_luna::ssdp", "Discovery receive error: {}", err);
                            tokio::time::sleep(Duration::from_millis(50)).await;
                        }
                        Err(_) => break,
                    }
                }
            }
        }

        tracing::debug!(
            target: "dlna_luna::ssdp",
            "Discovery burst complete: {} response(s) in {:.1}s",
            responses,
            burst_start.elapsed().as_secs_f32()
        );

        let elapsed = burst_start.elapsed();
        let sleep_for = cfg
            .interval
            .saturating_sub(elapsed)
            .max(Duration::from_millis(500));
        tokio::select! {
            _ = cancel.cancelled() => break,
            _ = tokio::time::sleep(sleep_for) => {}
        }
    }
    Ok(())
}

/// Build a minimal device description capability record for tests.
pub fn capabilities_from_types(types: &[&str]) -> DeviceCapabilities {
    let has = |needle: &str| types.iter().any(|t| t.to_ascii_lowercase().contains(needle));
    let av = has(":service:avtransport:");
    let rc = has(":service:renderingcontrol:");
    DeviceCapabilities {
        av_transport: av,
        rendering_control: rc,
        connection_manager: has(":service:connectionmanager:"),
        content_directory: has(":service:contentdirectory:"),
        media_receiver_registrar: has("x_ms_mediareceiverregistrar"),
        transport_control: av,
        seek: av,
        pause: av,
        volume: rc,
        mute: rc,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_msearch_and_responses() {
        let msg = b"M-SEARCH * HTTP/1.1\r\nHOST: 239.255.255.250:1900\r\nMAN: \"ssdp:discover\"\r\nMX: 3\r\nST: urn:schemas-upnp-org:device:MediaRenderer:1\r\n\r\n";
        let parsed = SsdpMessage::parse(msg).unwrap();
        assert!(parsed.is_msearch());
        assert!(parsed.man_is_discover());
        assert_eq!(parsed.mx_seconds(), 3);
        assert_eq!(
            parsed.st(),
            Some("urn:schemas-upnp-org:device:MediaRenderer:1")
        );

        let resp = b"HTTP/1.1 200 OK\r\nCACHE-CONTROL: max-age=1800\r\nEXT:\r\nLOCATION: http://192.168.1.5:1400/desc.xml\r\nST: upnp:rootdevice\r\nUSN: uuid:abc::upnp:rootdevice\r\n\r\n";
        let parsed = SsdpMessage::parse(resp).unwrap();
        assert!(parsed.is_response());
        assert_eq!(parsed.cache_max_age_secs(), 1800);
        assert_eq!(udn_from_usn(parsed.usn().unwrap()).as_deref(), Some("uuid:abc"));
    }

    #[test]
    fn rejects_garbage() {
        assert!(SsdpMessage::parse(b"").is_none());
        assert!(SsdpMessage::parse(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n").is_none());
        assert!(SsdpMessage::parse(&[0xff, 0xfe, 0x00]).is_none());
    }

    #[test]
    fn advertised_usn_format() {
        let types = advertised_types("uuid:abc");
        assert_eq!(types.len(), 6);
        assert!(types.iter().any(|(st, usn)| st == "upnp:rootdevice" && usn == "uuid:abc::upnp:rootdevice"));
        assert!(types.iter().any(|(st, usn)| st == MEDIA_SERVER_DEVICE_TYPE && usn.ends_with(MEDIA_SERVER_DEVICE_TYPE)));
    }

    #[test]
    fn msearch_format() {
        let req = build_msearch("ssdp:all", 2, "Test/1.0", "239.255.255.250:1900");
        assert!(req.contains("MAN: \"ssdp:discover\""));
        assert!(req.contains("ST: ssdp:all"));
        assert!(req.ends_with("\r\n\r\n"));
    }
}
