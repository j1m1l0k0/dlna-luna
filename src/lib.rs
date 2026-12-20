//! DLNA-Luna.
//!
//! A UPnP/DLNA media server, SSDP discovery engine, control point and desktop
//! application. The crate is deliberately split into a library so protocol
//! code can be integration-tested without starting the GUI.
//!
//! Module map:
//! - [`core`] configuration, errors, shared state and events
//! - [`network`] interface enumeration, binding and diagnostics
//! - [`discovery`] SSDP, device descriptions and the device registry
//! - [`dlna`] UPnP device/service descriptions, SOAP and ContentDirectory
//! - [`server`] Axum HTTP server and the ranged streaming engine
//! - [`library`] scanning, SQLite persistence, metadata and file watching
//! - [`streaming`] sessions, renderer control and optional transcoding
//! - [`gui`] egui desktop application
//! - [`utils`] logging, validation and small helpers

pub mod app;
pub mod core;
pub mod discovery;
pub mod dlna;
pub mod gui;
pub mod library;
pub mod network;
pub mod server;
pub mod streaming;
pub mod utils;

/// Product version reported in UPnP descriptions and diagnostics.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Product name used in SSDP `SERVER` headers and the UI.
pub const PRODUCT_NAME: &str = "DLNA-Luna";

/// UPnP server header token. Kept conservative for maximum client support.
pub const UPNP_SERVER: &str = concat!("Windows/10.0 UPnP/1.0 DLNALuna/", env!("CARGO_PKG_VERSION"));
