//! SSDP discovery, device description parsing, registry and availability monitoring.

pub mod description;
pub mod device_monitor;
pub mod device_registry;
pub mod device_scanner;
pub mod ssdp;

pub use device_registry::{DeviceCapabilities, DeviceRegistry, DeviceService, UpnpDevice};
pub use ssdp::{DiscoveryHint, HintKind, SsdpAdvertiser};
