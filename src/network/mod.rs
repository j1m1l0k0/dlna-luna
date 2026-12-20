//! Network interface management, multicast helpers and diagnostics.

pub mod connectivity;
pub mod interfaces;
pub mod multicast;
pub mod network_manager;

pub use connectivity::{run_diagnostics, validate_device_url, DiagnosticsReport};
pub use interfaces::{InterfaceInfo, Ipv4Info, Ipv6Info, NetworkManager, NetworkSnapshot};
pub use network_manager::{preflight_check, PortCheck};
