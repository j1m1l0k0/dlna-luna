//! Shared application state.
//!
//! The GUI thread and the Tokio service runtime share this structure. Large
//! immutable collections (the media snapshot) are published behind an `Arc` so
//! the GUI can render without holding a write lock. Mutable operational data
//! uses short-lived `parking_lot` locks.

use std::collections::VecDeque;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use chrono::{DateTime, Local};
use parking_lot::RwLock;

use crate::core::config::{AppConfig, AppPaths};
use crate::discovery::device_registry::DeviceRegistry;
use crate::library::media_index::LibrarySnapshot;
use crate::library::scanner::ScanProgress;
use crate::library::watcher::WatcherStatus;
use crate::network::connectivity::DiagnosticsReport;
use crate::network::interfaces::NetworkSnapshot;
use crate::streaming::controller::PlaybackState;
use crate::streaming::session::SessionRegistry;
use crate::utils::logging::LogLevel;
use crate::utils::time::{format_local, now_ms};

/// Current state of the HTTP/SSDP services.
#[derive(Debug, Clone)]
pub struct ServerStatus {
    pub running: bool,
    pub http_port: u16,
    pub bind_address: String,
    pub advertise_ip: Option<IpAddr>,
    pub ssdp_running: bool,
    pub ssdp_port: u16,
    pub ssdp_error: Option<String>,
    pub error: Option<String>,
    pub started_at_ms: Option<i64>,
    pub friendly_name: String,
    pub device_uuid: String,
}

impl Default for ServerStatus {
    fn default() -> Self {
        Self {
            running: false,
            http_port: 8200,
            bind_address: "0.0.0.0".into(),
            advertise_ip: None,
            ssdp_running: false,
            ssdp_port: 1900,
            ssdp_error: None,
            error: None,
            started_at_ms: None,
            friendly_name: "DLNA-Luna Media Server".into(),
            device_uuid: String::new(),
        }
    }
}

impl ServerStatus {
    pub fn endpoint(&self) -> Option<String> {
        self.advertise_ip
            .map(|ip| format!("{}/", format_base_url(ip, self.http_port)))
    }
}

/// Format the HTTP base URL (without trailing slash) for an IPv4 or IPv6 host.
pub fn format_base_url(ip: IpAddr, port: u16) -> String {
    match ip {
        IpAddr::V4(v4) => format!("http://{v4}:{port}"),
        IpAddr::V6(v6) => format!("http://[{v6}]:{port}"),
    }
}

/// Runtime counters for HTTP activity.
#[derive(Debug, Default)]
pub struct HttpCounters {
    pub requests: AtomicU64,
    pub inflight: AtomicU64,
    pub bytes_out: AtomicU64,
}

/// A single in-memory log line shown in the GUI.
#[derive(Debug, Clone)]
pub struct UiLogLine {
    pub timestamp_ms: i64,
    pub level: LogLevel,
    pub target: String,
    pub message: String,
}

impl UiLogLine {
    pub fn formatted_time(&self) -> String {
        format_local(self.timestamp_ms)
    }
}

/// The application-wide shared state.
pub struct SharedState {
    pub config: RwLock<AppConfig>,
    pub paths: AppPaths,
    pub media: RwLock<Arc<LibrarySnapshot>>,
    pub devices: RwLock<DeviceRegistry>,
    pub sessions: Arc<RwLock<SessionRegistry>>,
    pub server: RwLock<ServerStatus>,
    pub scan: RwLock<ScanProgress>,
    pub playback: RwLock<PlaybackState>,
    pub logs: RwLock<VecDeque<UiLogLine>>,
    pub diagnostics: RwLock<DiagnosticsReport>,
    pub watcher: RwLock<WatcherStatus>,
    pub network: RwLock<NetworkSnapshot>,
    pub http: HttpCounters,
    pub ui_revision: AtomicU64,
    pub shutting_down: AtomicBool,
    pub started_at: DateTime<Local>,
    pub started_at_ms: i64,
}

impl SharedState {
    pub fn new(config: AppConfig, paths: AppPaths, media: LibrarySnapshot) -> Arc<Self> {
        let logs_capacity = config.logging.ui_lines;
        let server = ServerStatus {
            http_port: config.server.http_port,
            bind_address: config.network.bind_address.clone(),
            ssdp_port: config.network.ssdp_port,
            friendly_name: config.server.friendly_name.clone(),
            device_uuid: config.server.uuid.clone(),
            ..ServerStatus::default()
        };
        let now = now_ms();
        Arc::new(Self {
            config: RwLock::new(config),
            paths,
            media: RwLock::new(Arc::new(media)),
            devices: RwLock::new(DeviceRegistry::default()),
            sessions: Arc::new(RwLock::new(SessionRegistry::default())),
            server: RwLock::new(server),
            scan: RwLock::new(ScanProgress::default()),
            playback: RwLock::new(PlaybackState::default()),
            logs: RwLock::new(VecDeque::with_capacity(logs_capacity.min(4096))),
            diagnostics: RwLock::new(DiagnosticsReport::default()),
            watcher: RwLock::new(WatcherStatus::default()),
            network: RwLock::new(NetworkSnapshot::default()),
            http: HttpCounters::default(),
            ui_revision: AtomicU64::new(1),
            shutting_down: AtomicBool::new(false),
            started_at: Local::now(),
            started_at_ms: now,
        })
    }

    pub fn bump_ui(&self) {
        self.ui_revision.fetch_add(1, Ordering::Relaxed);
    }

    /// Append a log line, trimming to the configured UI buffer.
    pub fn push_log(&self, line: UiLogLine) {
        let cap = self
            .config
            .try_read()
            .map(|c| c.logging.ui_lines)
            .unwrap_or(2000)
            .clamp(100, 20_000);
        let mut logs = self.logs.write();
        logs.push_back(line);
        let overflow = logs.len().saturating_sub(cap);
        for _ in 0..overflow {
            logs.pop_front();
        }
        drop(logs);
        self.bump_ui();
    }

    pub fn clear_logs(&self) {
        self.logs.write().clear();
        self.bump_ui();
    }

    pub fn config_snapshot(&self) -> AppConfig {
        self.config.read().clone()
    }

    pub fn media_snapshot(&self) -> Arc<LibrarySnapshot> {
        Arc::clone(&self.media.read())
    }

    pub fn server_snapshot(&self) -> ServerStatus {
        self.server.read().clone()
    }

    pub fn active_session_count(&self) -> usize {
        self.sessions.read().active.len()
    }

    pub fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::Relaxed)
    }

    pub fn request_shutdown(&self) {
        self.shutting_down.store(true, Ordering::Relaxed);
        self.bump_ui();
    }

    pub fn data_dir(&self) -> &PathBuf {
        &self.paths.data_dir
    }

    pub fn uptime_seconds(&self) -> u64 {
        (now_ms() - self.started_at_ms).max(0) as u64 / 1000
    }
}

/// Snapshot used by diagnostics export.
pub struct DiagnosticsBundle {
    pub generated_at: DateTime<Local>,
    pub config: AppConfig,
    pub server: ServerStatus,
    pub network: NetworkSnapshot,
    pub devices: DeviceRegistry,
    pub diagnostics: DiagnosticsReport,
    pub logs: Vec<UiLogLine>,
    pub media_count: usize,
}
