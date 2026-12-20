//! Commands sent from the GUI to the background service runtime.

use std::path::PathBuf;

use crate::core::config::AppConfig;

/// Remote transport operations supported by the control point.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportAction {
    Play,
    Pause,
    Stop,
}

/// All mutating operations initiated by the user interface.
#[derive(Debug, Clone)]
pub enum Command {
    /// Replace the live configuration after validation and persist it.
    ApplyConfig(Box<AppConfig>),
    /// Start or stop the HTTP/SSDP server without restarting the app.
    SetServerEnabled(bool),
    /// Trigger an SSDP discovery burst immediately.
    RefreshDiscovery,
    /// Re-enumerate interfaces and refresh diagnostics.
    RefreshNetwork,
    /// Choose the renderer used for remote playback (`None` clears it).
    SelectRenderer(Option<String>),
    /// Send a media item to the selected renderer.
    PlayMedia { renderer_udn: String, media_id: i64 },
    /// Remote play/pause/stop.
    Transport(TransportAction),
    /// Seek the active renderer to a position in seconds.
    Seek(f64),
    /// Set renderer volume (0-100).
    SetVolume(u8),
    /// Set renderer mute.
    SetMute(bool),
    /// Add a directory to the library configuration and index it.
    AddDirectory { path: PathBuf, recursive: bool },
    /// Remove a configured directory and its indexed entries.
    RemoveDirectory(String),
    /// Enable/disable monitoring or recursion for one directory.
    UpdateDirectory {
        path: String,
        enabled: bool,
        recursive: bool,
    },
    /// Reindex one directory, or the entire library when `None`.
    Reindex { directory: Option<String> },
    /// Run active network/multicast/HTTP diagnostics.
    RunDiagnostics,
    /// Export logs and diagnostics to a text file.
    ExportDiagnostics { path: PathBuf },
    /// Change log verbosity at runtime.
    SetLogLevel(String),
    /// Stop background work and exit.
    Shutdown,
}
