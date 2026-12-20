//! Network interface enumeration and selection.
//!
//! Uses the OS address table (`if-addrs`) for IPv4/IPv6 addresses and a small
//! platform-specific default-route probe for the gateway. No OS network
//! settings are ever modified.

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::core::config::NetworkConfig;
use crate::utils::time::now_ms;

/// One IPv4 address assigned to an interface.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Ipv4Info {
    pub address: Ipv4Addr,
    pub netmask: Ipv4Addr,
    pub prefix_len: u8,
    pub broadcast: Option<Ipv4Addr>,
}

/// One IPv6 address assigned to an interface.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Ipv6Info {
    pub address: Ipv6Addr,
    pub prefix_len: u8,
    pub scope_id: Option<u32>,
}

/// A network adapter and its addresses.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct InterfaceInfo {
    pub name: String,
    pub friendly_name: String,
    pub index: Option<u32>,
    pub mac: Option<String>,
    pub ipv4: Vec<Ipv4Info>,
    pub ipv6: Vec<Ipv6Info>,
    pub is_loopback: bool,
    pub is_up: bool,
}

impl InterfaceInfo {
    pub fn primary_ipv4(&self) -> Option<Ipv4Addr> {
        self.ipv4
            .iter()
            .find(|a| !a.address.is_link_local())
            .or_else(|| self.ipv4.first())
            .map(|a| a.address)
    }

    pub fn primary_ipv6(&self) -> Option<Ipv6Addr> {
        self.ipv6
            .iter()
            .find(|a| !a.address.is_unicast_link_local())
            .or_else(|| self.ipv6.first())
            .map(|a| a.address)
    }

    pub fn display_name(&self) -> String {
        if self.friendly_name.is_empty() || self.friendly_name == self.name {
            self.name.clone()
        } else {
            format!("{} ({})", self.friendly_name, self.name)
        }
    }

    pub fn has_private_ipv4(&self) -> bool {
        self.ipv4
            .iter()
            .any(|a| a.address.is_private() && !a.address.is_link_local())
    }
}

/// A point-in-time view of the host network configuration.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct NetworkSnapshot {
    pub interfaces: Vec<InterfaceInfo>,
    pub selected_name: Option<String>,
    pub selected_ipv4: Option<Ipv4Addr>,
    pub selected_ipv6: Option<Ipv6Addr>,
    pub default_gateway: Option<Ipv4Addr>,
    pub gateway_interface: Option<String>,
    pub hostname: String,
    pub refreshed_ms: i64,
    pub fingerprint: String,
    pub error: Option<String>,
}

impl Default for NetworkSnapshot {
    fn default() -> Self {
        Self {
            interfaces: Vec::new(),
            selected_name: None,
            selected_ipv4: None,
            selected_ipv6: None,
            default_gateway: None,
            gateway_interface: None,
            hostname: hostname::get()
                .map(|h| h.to_string_lossy().to_string())
                .unwrap_or_default(),
            refreshed_ms: 0,
            fingerprint: String::new(),
            error: None,
        }
    }
}

impl NetworkSnapshot {
    pub fn selected_interface(&self) -> Option<&InterfaceInfo> {
        let name = self.selected_name.as_ref()?;
        self.interfaces.iter().find(|i| &i.name == name)
    }

    pub fn interface_by_name(&self, name: &str) -> Option<&InterfaceInfo> {
        self.interfaces
            .iter()
            .find(|i| i.name.eq_ignore_ascii_case(name))
    }

    pub fn advertise_ip(&self) -> Option<IpAddr> {
        if let Some(ip) = self.selected_ipv4 {
            return Some(IpAddr::V4(ip));
        }
        self.selected_ipv6.map(IpAddr::V6)
    }

    pub fn is_empty(&self) -> bool {
        self.interfaces.is_empty()
    }
}

/// Enumerate adapters and addresses.
pub fn enumerate_interfaces() -> Result<Vec<InterfaceInfo>, String> {
    let addrs = if_addrs::get_if_addrs().map_err(|e| format!("Interface enumeration failed: {e}"))?;
    let mut map: BTreeMap<String, InterfaceInfo> = BTreeMap::new();

    for iface in addrs {
        let name = if iface.name.trim().is_empty() {
            "unknown".to_string()
        } else {
            iface.name.clone()
        };
        let lower = name.to_ascii_lowercase();
        let is_loopback_name = lower.contains("loopback") || lower == "lo" || lower.starts_with("lo0");
        let entry = map.entry(name.clone()).or_insert_with(|| InterfaceInfo {
            name: name.clone(),
            friendly_name: name.clone(),
            index: None,
            mac: None,
            ipv4: Vec::new(),
            ipv6: Vec::new(),
            is_loopback: is_loopback_name,
            is_up: true,
        });

        match iface.addr {
            if_addrs::IfAddr::V4(v4) => {
                if v4.ip.is_loopback() {
                    entry.is_loopback = true;
                }
                let info = Ipv4Info {
                    address: v4.ip,
                    netmask: v4.netmask,
                    prefix_len: u32::from(v4.netmask).count_ones() as u8,
                    broadcast: v4.broadcast,
                };
                if !entry.ipv4.iter().any(|a| a.address == info.address) {
                    entry.ipv4.push(info);
                }
            }
            if_addrs::IfAddr::V6(v6) => {
                if v6.ip.is_loopback() {
                    entry.is_loopback = true;
                }
                let info = Ipv6Info {
                    address: v6.ip,
                    prefix_len: v6.prefixlen,
                    scope_id: None,
                };
                if !entry.ipv6.iter().any(|a| a.address == info.address) {
                    entry.ipv6.push(info);
                }
            }
        }
    }

    let mut interfaces: Vec<InterfaceInfo> = map.into_values().collect();
    interfaces.sort_by_key(|i| {
        (
            i.is_loopback,
            !i.has_private_ipv4(),
            i.name.to_ascii_lowercase(),
        )
    });
    Ok(interfaces)
}

/// Choose the interface to advertise. Explicit selection wins; otherwise the
/// interface carrying the default route, then the first private IPv4 adapter.
pub fn select_interface<'a>(
    interfaces: &'a [InterfaceInfo],
    config: &NetworkConfig,
    gateway_interface: Option<&str>,
) -> Option<&'a InterfaceInfo> {
    if !config.auto_interface {
        if let Some(found) = interfaces
            .iter()
            .find(|i| i.name.eq_ignore_ascii_case(&config.interface_name))
        {
            return Some(found);
        }
    }

    if let Some(name) = gateway_interface {
        if let Some(found) = interfaces
            .iter()
            .find(|i| i.name.eq_ignore_ascii_case(name) && !i.is_loopback)
        {
            return Some(found);
        }
    }

    interfaces
        .iter()
        .find(|i| !i.is_loopback && i.has_private_ipv4())
        .or_else(|| {
            interfaces
                .iter()
                .find(|i| !i.is_loopback && i.primary_ipv4().is_some())
        })
        .or_else(|| interfaces.iter().find(|i| !i.is_loopback))
        .or_else(|| interfaces.first())
}

/// Build a fresh snapshot.
pub fn build_snapshot(config: &NetworkConfig) -> NetworkSnapshot {
    let hostname = hostname::get()
        .map(|h| h.to_string_lossy().to_string())
        .unwrap_or_default();

    let interfaces = match enumerate_interfaces() {
        Ok(v) => v,
        Err(err) => {
            return NetworkSnapshot {
                hostname,
                refreshed_ms: now_ms(),
                error: Some(err),
                ..NetworkSnapshot::default()
            }
        }
    };

    let (default_gateway, gateway_hint) = default_gateway();
    let mut gateway_interface = None;
    match gateway_hint.as_deref() {
        // Windows reports the local interface address for the default route.
        Some(hint) if hint.parse::<Ipv4Addr>().is_ok() => {
            let local_ip: Ipv4Addr = hint.parse().unwrap_or(Ipv4Addr::UNSPECIFIED);
            if let Some(iface) = interfaces
                .iter()
                .find(|i| i.ipv4.iter().any(|a| a.address == local_ip))
            {
                gateway_interface = Some(iface.name.clone());
            }
        }
        // Unix platforms report the interface name directly.
        Some(name) => {
            gateway_interface = Some(name.to_string());
        }
        None => {}
    }
    let _ = default_gateway;

    let selected = select_interface(&interfaces, config, gateway_interface.as_deref()).cloned();
    let selected_name = selected.as_ref().map(|i| i.name.clone());
    let selected_ipv4 = selected.as_ref().and_then(|i| i.primary_ipv4());
    let selected_ipv6 = selected.as_ref().and_then(|i| i.primary_ipv6());

    let mut snapshot = NetworkSnapshot {
        interfaces,
        selected_name,
        selected_ipv4,
        selected_ipv6,
        default_gateway,
        gateway_interface,
        hostname,
        refreshed_ms: now_ms(),
        fingerprint: String::new(),
        error: None,
    };
    snapshot.fingerprint = fingerprint(&snapshot);
    snapshot
}

fn fingerprint(snapshot: &NetworkSnapshot) -> String {
    let mut hasher = Sha256::new();
    hasher.update(snapshot.selected_name.as_deref().unwrap_or(""));
    hasher.update(snapshot.selected_ipv4.map(|i| i.octets()).unwrap_or([0; 4]));
    hasher.update(snapshot.selected_ipv6.map(|i| i.octets()).unwrap_or([0; 16]));
    hasher.update(
        snapshot
            .default_gateway
            .map(|i| i.octets())
            .unwrap_or([0; 4]),
    );
    for iface in &snapshot.interfaces {
        hasher.update(iface.name.as_bytes());
        for a in &iface.ipv4 {
            hasher.update(a.address.octets());
            hasher.update([a.prefix_len]);
        }
        for a in &iface.ipv6 {
            hasher.update(a.address.octets());
            hasher.update([a.prefix_len]);
        }
    }
    format!("{:x}", hasher.finalize())
}

/// Detect the default IPv4 gateway. Returns the gateway address and an
/// interface hint (name on Unix, local address on Windows).
fn default_gateway() -> (Option<Ipv4Addr>, Option<String>) {
    #[cfg(windows)]
    {
        windows_gateway()
    }
    #[cfg(target_os = "linux")]
    {
        linux_gateway()
    }
    #[cfg(target_os = "macos")]
    {
        macos_gateway()
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        (None, None)
    }
}

#[cfg(windows)]
fn windows_gateway() -> (Option<Ipv4Addr>, Option<String>) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let output = std::process::Command::new("route")
        .args(["print", "-4"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok();
    let Some(output) = output else {
        return (None, None);
    };
    let text = String::from_utf8_lossy(&output.stdout);
    let mut best: Option<(u32, Ipv4Addr, Ipv4Addr)> = None;
    for line in text.lines() {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 5 || cols[0] != "0.0.0.0" || cols[1] != "0.0.0.0" {
            continue;
        }
        let Ok(gateway) = cols[2].parse::<Ipv4Addr>() else {
            continue;
        };
        let Ok(interface) = cols[3].parse::<Ipv4Addr>() else {
            continue;
        };
        let metric = cols[4].parse::<u32>().unwrap_or(u32::MAX);
        if gateway.is_unspecified() {
            continue;
        }
        if best.as_ref().map(|(m, _, _)| metric < *m).unwrap_or(true) {
            best = Some((metric, gateway, interface));
        }
    }
    best.map(|(_, gw, iface)| (Some(gw), Some(iface.to_string())))
        .unwrap_or((None, None))
}

#[cfg(target_os = "linux")]
fn linux_gateway() -> (Option<Ipv4Addr>, Option<String>) {
    let Ok(text) = std::fs::read_to_string("/proc/net/route") else {
        return (None, None);
    };
    let mut best: Option<(u32, Ipv4Addr, String)> = None;
    for line in text.lines().skip(1) {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 8 {
            continue;
        }
        if cols[1] != "00000000" || cols[7] != "00000000" {
            continue;
        }
        let Ok(gateway_hex) = u32::from_str_radix(cols[2], 16) else {
            continue;
        };
        if gateway_hex == 0 {
            continue;
        }
        let gateway = Ipv4Addr::from(gateway_hex.to_le_bytes());
        let metric = cols[6].parse::<u32>().unwrap_or(u32::MAX);
        if best.as_ref().map(|(m, _, _)| metric < *m).unwrap_or(true) {
            best = Some((metric, gateway, cols[0].to_string()));
        }
    }
    best.map(|(_, gw, iface)| (Some(gw), Some(iface)))
        .unwrap_or((None, None))
}

#[cfg(target_os = "macos")]
fn macos_gateway() -> (Option<Ipv4Addr>, Option<String>) {
    let output = std::process::Command::new("route").args(["-n", "get", "default"]).output().ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    let mut gateway = None;
    let mut iface = None;
    for line in text.lines() {
        if let Some(rest) = line.trim().strip_prefix("gateway:") {
            gateway = rest.trim().parse::<Ipv4Addr>().ok();
        }
        if let Some(rest) = line.trim().strip_prefix("interface:") {
            iface = Some(rest.trim().to_string());
        }
    }
    (gateway, iface)
}

/// Tracks interface changes between refreshes.
#[derive(Debug, Default)]
pub struct NetworkManager {
    last_fingerprint: Option<String>,
}

impl NetworkManager {
    /// Refresh the snapshot and report whether the fingerprint changed.
    pub fn refresh(&mut self, config: &NetworkConfig) -> (NetworkSnapshot, bool) {
        let snapshot = build_snapshot(config);
        let changed = self
            .last_fingerprint
            .as_ref()
            .map(|old| old != &snapshot.fingerprint)
            .unwrap_or(true);
        self.last_fingerprint = Some(snapshot.fingerprint.clone());
        (snapshot, changed)
    }

    pub fn last_fingerprint(&self) -> Option<&str> {
        self.last_fingerprint.as_deref()
    }
}

/// Resolve the address the HTTP listener should bind to.
///
/// A configured bind address is used verbatim (including the wildcard
/// `0.0.0.0` / `::`, so the server remains reachable after DHCP changes). An
/// unparsable value falls back to the IPv4 wildcard.
pub fn resolve_bind_ip(config: &NetworkConfig, _snapshot: &NetworkSnapshot) -> IpAddr {
    config
        .bind_address
        .parse::<IpAddr>()
        .unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED))
}

/// Validate that an explicit bind address belongs to this host.
pub fn bind_address_is_local(bind: IpAddr, snapshot: &NetworkSnapshot) -> bool {
    if bind.is_unspecified() {
        return true;
    }
    snapshot.interfaces.iter().any(|i| {
        i.ipv4.iter().any(|a| IpAddr::V4(a.address) == bind)
            || i.ipv6.iter().any(|a| IpAddr::V6(a.address) == bind)
    })
}

/// Human-readable prefix length for an IPv4 netmask.
pub fn prefix_to_netmask(prefix: u8) -> Ipv4Addr {
    let prefix = prefix.min(32);
    let mask = if prefix == 0 {
        0
    } else {
        u32::MAX << (32 - prefix)
    };
    Ipv4Addr::from(mask)
}

pub fn netmask_to_prefix(mask: Ipv4Addr) -> u8 {
    u32::from(mask).count_ones() as u8
}

/// Check whether an IPv4 address is inside a subnet.
pub fn subnet_contains(network: Ipv4Addr, prefix: u8, ip: Ipv4Addr) -> bool {
    let mask = u32::from(prefix_to_netmask(prefix));
    (u32::from(network) & mask) == (u32::from(ip) & mask)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefix_math() {
        assert_eq!(prefix_to_netmask(24), Ipv4Addr::new(255, 255, 255, 0));
        assert_eq!(netmask_to_prefix(Ipv4Addr::new(255, 255, 255, 0)), 24);
        assert!(subnet_contains(
            Ipv4Addr::new(192, 168, 1, 0),
            24,
            Ipv4Addr::new(192, 168, 1, 55)
        ));
        assert!(!subnet_contains(
            Ipv4Addr::new(192, 168, 1, 0),
            24,
            Ipv4Addr::new(192, 168, 2, 55)
        ));
    }

    #[test]
    fn enumeration_does_not_panic() {
        let list = enumerate_interfaces();
        assert!(list.is_ok());
    }
}
