//! High-level network manager helpers: binding validation and port checks.

use std::net::{IpAddr, Ipv4Addr};

use crate::core::config::AppConfig;
use crate::network::interfaces::{bind_address_is_local, resolve_bind_ip, NetworkSnapshot};
use crate::utils::validation::tcp_port_available;

/// Result of a pre-flight port check shown in the Network settings screen.
#[derive(Debug, Clone)]
pub struct PortCheck {
    pub http_ok: bool,
    pub http_detail: String,
    pub ssdp_ok: bool,
    pub ssdp_detail: String,
}

/// Check whether the configured HTTP port can be bound right now.
pub fn check_http_port(config: &AppConfig, snapshot: &NetworkSnapshot) -> Result<(), String> {
    let bind = resolve_bind_ip(&config.network, snapshot);
    if !bind_address_is_local(bind, snapshot) && !bind.is_unspecified() {
        return Err(format!(
            "Bind address {bind} does not belong to any local interface."
        ));
    }
    if !tcp_port_available(bind, config.server.http_port) {
        return Err(format!(
            "TCP port {} is already in use on {bind}.",
            config.server.http_port
        ));
    }
    Ok(())
}

/// Check the SSDP port using an address-reuse UDP bind, matching how the SSDP
/// listener actually binds.
pub fn check_ssdp_port(config: &AppConfig) -> Result<(), String> {
    let addr = std::net::SocketAddr::from((Ipv4Addr::UNSPECIFIED, config.network.ssdp_port));
    match crate::network::multicast::bind_udp_reuse(addr) {
        Ok(_) => Ok(()),
        Err(err) => Err(format!(
            "UDP port {} cannot be bound with address reuse: {err}",
            config.network.ssdp_port
        )),
    }
}

/// Run all pre-flight checks.
pub fn preflight_check(config: &AppConfig, snapshot: &NetworkSnapshot) -> PortCheck {
    let (http_ok, http_detail) = match check_http_port(config, snapshot) {
        Ok(()) => (true, format!("TCP {} is available.", config.server.http_port)),
        Err(e) => (false, e),
    };
    let (ssdp_ok, ssdp_detail) = if !config.network.ssdp_enabled {
        (true, "SSDP disabled.".into())
    } else {
        match check_ssdp_port(config) {
            Ok(()) => (
                true,
                format!("UDP {} is bindable.", config.network.ssdp_port),
            ),
            Err(e) => (false, e),
        }
    };
    PortCheck {
        http_ok,
        http_detail,
        ssdp_ok,
        ssdp_detail,
    }
}

/// Binding configuration issues that should be surfaced to the user.
pub fn binding_warnings(config: &AppConfig, snapshot: &NetworkSnapshot) -> Vec<String> {
    let mut warnings = Vec::new();
    if let Ok(bind) = config.network.bind_address.parse::<IpAddr>() {
        if !bind_address_is_local(bind, snapshot) && !bind.is_unspecified() {
            warnings.push(format!(
                "Bind address {bind} is not assigned to a local interface."
            ));
        }
        if bind.is_unspecified() && !snapshot.interfaces.is_empty() {
            warnings.push(
                "0.0.0.0 exposes the HTTP server on every interface; set a specific bind address to restrict access."
                    .into(),
            );
        }
    }
    if !config.network.auto_interface
        && snapshot.interface_by_name(&config.network.interface_name).is_none()
        && !config.network.interface_name.is_empty()
    {
        warnings.push(format!(
            "Configured interface '{}' was not found; automatic selection will be used.",
            config.network.interface_name
        ));
    }
    warnings
}

/// The IPv4 address used in SSDP LOCATION and media URLs.
pub fn advertise_ip(snapshot: &NetworkSnapshot) -> Option<IpAddr> {
    snapshot.advertise_ip()
}

pub use crate::network::interfaces::NetworkManager as NetworkStateTracker;
