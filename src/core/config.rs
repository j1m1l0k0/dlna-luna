//! Persistent application configuration (TOML).
//!
//! The configuration file is external and human-editable. Every section is
//! `#[serde(default)]` so older configuration files remain loadable when new
//! options are introduced.

use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};

use anyhow::Context;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::core::errors::{AppError, AppResult};

pub const DEFAULT_HTTP_PORT: u16 = 8200;
pub const DEFAULT_SSDP_PORT: u16 = 1900;
pub const DEFAULT_MULTICAST_ADDRESS: &str = "239.255.255.250";

/// Application configuration root.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct AppConfig {
    pub server: ServerConfig,
    pub network: NetworkConfig,
    pub discovery: DiscoveryConfig,
    pub library: LibraryConfig,
    pub streaming: StreamingConfig,
    pub logging: LoggingConfig,
    pub ui: UiConfig,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            server: ServerConfig::default(),
            network: NetworkConfig::default(),
            discovery: DiscoveryConfig::default(),
            library: LibraryConfig::default(),
            streaming: StreamingConfig::default(),
            logging: LoggingConfig::default(),
            ui: UiConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ServerConfig {
    /// Start the HTTP/SSDP services automatically when the application starts.
    pub enabled: bool,
    /// Friendly name advertised through SSDP and the UPnP description.
    pub friendly_name: String,
    pub http_port: u16,
    pub max_connections: usize,
    /// Stable UPnP UDN. Generated once and persisted.
    pub uuid: String,
    pub model_name: String,
    pub manufacturer: String,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            friendly_name: "DLNA-Luna Media Server".to_string(),
            http_port: DEFAULT_HTTP_PORT,
            max_connections: 20,
            uuid: String::new(),
            model_name: "DLNA-Luna".to_string(),
            manufacturer: "DLNA-Luna".to_string(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct NetworkConfig {
    pub auto_interface: bool,
    /// Interface name as reported by the OS. Used when `auto_interface` is false.
    pub interface_name: String,
    /// `0.0.0.0` binds all IPv4 addresses; a concrete address restricts the server.
    pub bind_address: String,
    pub ipv6_enabled: bool,
    pub ssdp_enabled: bool,
    pub ssdp_port: u16,
    pub multicast_address: String,
    pub multicast_ttl: u32,
    /// SSDP alive announcement period.
    pub advertise_interval_seconds: u64,
}

impl Default for NetworkConfig {
    fn default() -> Self {
        Self {
            auto_interface: true,
            interface_name: String::new(),
            bind_address: "0.0.0.0".to_string(),
            ipv6_enabled: true,
            ssdp_enabled: true,
            ssdp_port: DEFAULT_SSDP_PORT,
            multicast_address: DEFAULT_MULTICAST_ADDRESS.to_string(),
            multicast_ttl: 2,
            advertise_interval_seconds: 900,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct DiscoveryConfig {
    pub enabled: bool,
    /// Time between M-SEARCH bursts.
    pub interval_seconds: u64,
    /// Time spent collecting responses after a burst.
    pub timeout_seconds: u64,
    /// A device is shown offline after this long without an SSDP sighting.
    pub offline_after_seconds: u64,
    /// Maximum number of devices kept in the registry.
    pub max_devices: usize,
}

impl Default for DiscoveryConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            interval_seconds: 30,
            timeout_seconds: 5,
            offline_after_seconds: 120,
            max_devices: 256,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct LibraryConfig {
    pub auto_scan: bool,
    /// Default recursive setting for newly added directories.
    pub recursive: bool,
    pub directories: Vec<MediaDirectoryConfig>,
    /// Wait until a file's size/mtime has been stable for this long.
    pub stability_delay_ms: u64,
    /// Skip files larger than this (0 = unlimited).
    pub max_file_size_mb: u64,
}

impl Default for LibraryConfig {
    fn default() -> Self {
        Self {
            auto_scan: true,
            recursive: true,
            directories: Vec::new(),
            stability_delay_ms: 1500,
            max_file_size_mb: 0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct MediaDirectoryConfig {
    pub path: String,
    pub enabled: bool,
    pub recursive: bool,
}

impl Default for MediaDirectoryConfig {
    fn default() -> Self {
        Self {
            path: String::new(),
            enabled: true,
            recursive: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct StreamingConfig {
    pub buffer_size_kb: usize,
    pub range_requests: bool,
    pub transcoding_enabled: bool,
    pub ffmpeg_path: String,
    pub ffprobe_path: String,
    /// Download FFmpeg/FFprobe into `<data_dir>/bin` when they are missing.
    pub auto_download_ffmpeg: bool,
    pub probe_timeout_seconds: u64,
    pub max_sessions: usize,
    pub transcode_video_bitrate_kbps: u32,
    pub transcode_audio_bitrate_kbps: u32,
}

impl Default for StreamingConfig {
    fn default() -> Self {
        Self {
            buffer_size_kb: 1024,
            range_requests: true,
            transcoding_enabled: false,
            ffmpeg_path: "ffmpeg".to_string(),
            ffprobe_path: "ffprobe".to_string(),
            auto_download_ffmpeg: true,
            probe_timeout_seconds: 12,
            max_sessions: 20,
            transcode_video_bitrate_kbps: 4000,
            transcode_audio_bitrate_kbps: 192,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct LoggingConfig {
    pub level: String,
    pub file_enabled: bool,
    /// Number of log lines retained for the GUI.
    pub ui_lines: usize,
}

impl Default for LoggingConfig {
    fn default() -> Self {
        Self {
            level: "info".to_string(),
            file_enabled: true,
            ui_lines: 2000,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct UiConfig {
    pub dark_mode: bool,
    pub start_page: String,
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            dark_mode: true,
            start_page: "Dashboard".to_string(),
        }
    }
}

impl AppConfig {
    /// Fill generated/required values and normalize whitespace.
    pub fn normalize(&mut self) {
        self.server.friendly_name = self.server.friendly_name.trim().to_string();
        if self.server.friendly_name.is_empty() {
            self.server.friendly_name = "DLNA-Luna Media Server".to_string();
        }
        self.server.model_name = self.server.model_name.trim().to_string();
        if self.server.model_name.is_empty() {
            self.server.model_name = "DLNA-Luna".to_string();
        }
        if Uuid::parse_str(&self.server.uuid).is_err() {
            self.server.uuid = Uuid::new_v4().to_string();
        }
        self.network.interface_name = self.network.interface_name.trim().to_string();
        self.network.bind_address = self.network.bind_address.trim().to_string();
        if self.network.bind_address.is_empty() {
            self.network.bind_address = "0.0.0.0".to_string();
        }
        self.network.multicast_address = self.network.multicast_address.trim().to_string();
        if self.network.multicast_address.is_empty() {
            self.network.multicast_address = DEFAULT_MULTICAST_ADDRESS.to_string();
        }
        self.logging.level = self.logging.level.to_ascii_lowercase();
        self.library.directories.retain(|d| !d.path.trim().is_empty());
        for dir in &mut self.library.directories {
            dir.path = dir.path.trim().to_string();
        }
    }

    /// Hard validation used before applying configuration to live services.
    pub fn validate(&self) -> Result<(), Vec<String>> {
        let mut errors = Vec::new();

        if self.server.friendly_name.trim().is_empty() {
            errors.push("Server friendly name must not be empty.".into());
        } else if self.server.friendly_name.chars().count() > 128 {
            errors.push("Server friendly name must be at most 128 characters.".into());
        }
        if self.server.http_port == 0 {
            errors.push("HTTP port must be between 1 and 65535.".into());
        }
        if self.server.http_port == self.network.ssdp_port {
            errors.push("HTTP port and SSDP port must be different.".into());
        }
        if !(1..=200).contains(&self.server.max_connections) {
            errors.push("Max connections must be between 1 and 200.".into());
        }
        if Uuid::parse_str(&self.server.uuid).is_err() {
            errors.push("Server UUID is invalid.".into());
        }

        if !self.network.auto_interface && self.network.interface_name.trim().is_empty() {
            errors.push("Select a network interface or enable automatic selection.".into());
        }
        match self.network.bind_address.parse::<IpAddr>() {
            Ok(_) => {}
            Err(_) => errors.push(format!(
                "Bind address '{}' is not a valid IP address.",
                self.network.bind_address
            )),
        }
        if self.network.ssdp_port == 0 {
            errors.push("SSDP port must be between 1 and 65535.".into());
        }
        match self.network.multicast_address.parse::<Ipv4Addr>() {
            Ok(ip) if ip.is_multicast() => {}
            _ => errors.push(
                "Multicast address must be a valid IPv4 multicast address (e.g. 239.255.255.250)."
                    .into(),
            ),
        }
        if !(1..=255).contains(&self.network.multicast_ttl) {
            errors.push("Multicast TTL must be between 1 and 255.".into());
        }
        if !(60..=86400).contains(&self.network.advertise_interval_seconds) {
            errors.push("Advertisement interval must be between 60 and 86400 seconds.".into());
        }

        if !(5..=3600).contains(&self.discovery.interval_seconds) {
            errors.push("Discovery interval must be between 5 and 3600 seconds.".into());
        }
        if !(1..=30).contains(&self.discovery.timeout_seconds) {
            errors.push("Discovery timeout must be between 1 and 30 seconds.".into());
        }
        if self.discovery.timeout_seconds >= self.discovery.interval_seconds {
            errors.push("Discovery timeout must be shorter than the discovery interval.".into());
        }
        if !(10..=3600).contains(&self.discovery.offline_after_seconds) {
            errors.push("Device offline timeout must be between 10 and 3600 seconds.".into());
        }
        if !(1..=4096).contains(&self.discovery.max_devices) {
            errors.push("Maximum discovered devices must be between 1 and 4096.".into());
        }

        if !(16..=16384).contains(&self.streaming.buffer_size_kb) {
            errors.push("Streaming buffer must be between 16 and 16384 KB.".into());
        }
        if !(1..=256).contains(&self.streaming.max_sessions) {
            errors.push("Maximum streaming sessions must be between 1 and 256.".into());
        }
        if !(1..=120).contains(&self.streaming.probe_timeout_seconds) {
            errors.push("FFprobe timeout must be between 1 and 120 seconds.".into());
        }
        if self.streaming.transcoding_enabled && self.streaming.ffmpeg_path.trim().is_empty() {
            errors.push("FFmpeg path is required when transcoding is enabled.".into());
        }

        if !matches!(
            self.logging.level.as_str(),
            "trace" | "debug" | "info" | "warn" | "error"
        ) {
            errors.push("Log level must be trace, debug, info, warn or error.".into());
        }
        if !(100..=20000).contains(&self.logging.ui_lines) {
            errors.push("UI log buffer must be between 100 and 20000 lines.".into());
        }

        let mut seen = std::collections::HashSet::new();
        for dir in self.library.directories.iter().filter(|d| d.enabled) {
            let path = Path::new(&dir.path);
            if !path.exists() {
                errors.push(format!("Media directory does not exist: {}", dir.path));
                continue;
            }
            if !path.is_dir() {
                errors.push(format!("Media path is not a directory: {}", dir.path));
                continue;
            }
            let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
            if !seen.insert(canonical.clone()) {
                errors.push(format!("Duplicate media directory: {}", canonical.display()));
            }
        }

        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }

    /// Non-fatal warnings shown in the GUI.
    pub fn warnings(&self) -> Vec<String> {
        let mut warnings = Vec::new();
        if self.library.directories.is_empty() {
            warnings.push("No media directories configured. Add one in Folders.".into());
        }
        for dir in &self.library.directories {
            if !Path::new(&dir.path).exists() {
                warnings.push(format!("Media directory is unavailable: {}", dir.path));
            }
        }
        if self.streaming.transcoding_enabled && !crate::utils::validation::command_exists(
            &self.streaming.ffmpeg_path,
        ) {
            warnings.push(format!(
                "Transcoding is enabled but FFmpeg was not found at '{}'.",
                self.streaming.ffmpeg_path
            ));
        }
        warnings
    }

    pub fn http_port(&self) -> u16 {
        self.server.http_port
    }
}

/// Filesystem locations used by the application.
#[derive(Debug, Clone)]
pub struct AppPaths {
    pub config_path: PathBuf,
    pub data_dir: PathBuf,
    pub log_dir: PathBuf,
    pub database_path: PathBuf,
    /// Downloaded helper binaries (FFmpeg/FFprobe) live here.
    pub bin_dir: PathBuf,
}

impl AppPaths {
    /// Resolve configuration and data paths.
    ///
    /// Order of preference:
    /// 1. explicit `--config` path (or `RDLNA_CONFIG` environment variable)
    /// 2. a portable `config.toml` next to the executable, if it already exists
    /// 3. the per-user application data directory
    pub fn resolve(explicit: Option<PathBuf>) -> AppResult<Self> {
        let explicit = explicit.or_else(|| {
            std::env::var_os("RDLNA_CONFIG")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        });

        let config_path = if let Some(path) = explicit {
            if path.is_dir() {
                path.join("config.toml")
            } else {
                path
            }
        } else {
            let exe_dir = std::env::current_exe()
                .ok()
                .and_then(|p| p.parent().map(Path::to_path_buf));
            let portable = exe_dir.as_ref().map(|d| d.join("config.toml"));
            if let Some(path) = portable.filter(|p| p.exists()) {
                path
            } else {
                let base = dirs::data_dir()
                    .or_else(dirs::config_dir)
                    .or(exe_dir)
                    .unwrap_or_else(|| PathBuf::from("."));
                base.join("DLNA-Luna").join("config.toml")
            }
        };

        let data_dir = config_path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        let log_dir = data_dir.join("logs");
        let database_path = data_dir.join("library.sqlite3");
        let bin_dir = data_dir.join("bin");

        Ok(Self {
            config_path,
            data_dir,
            log_dir,
            database_path,
            bin_dir,
        })
    }

    pub fn ensure_directories(&self) -> AppResult<()> {
        for dir in [
            self.data_dir.as_path(),
            self.log_dir.as_path(),
            self.bin_dir.as_path(),
        ] {
            std::fs::create_dir_all(dir).map_err(|e| AppError::io(dir, e))?;
        }
        Ok(())
    }
}

/// Load configuration, creating a default file if needed.
///
/// A malformed file is preserved with an `.invalid-<timestamp>` suffix and a
/// default configuration is written instead, so the GUI can always start.
pub fn load_or_create(path: &Path) -> AppResult<(AppConfig, Vec<String>)> {
    let mut warnings = Vec::new();

    let mut config = if path.exists() {
        match std::fs::read_to_string(path) {
            Ok(text) => match toml::from_str::<AppConfig>(&text) {
                Ok(cfg) => cfg,
                Err(err) => {
                    let backup = path.with_extension(format!(
                        "invalid-{}.toml",
                        chrono::Local::now().format("%Y%m%d-%H%M%S")
                    ));
                    if let Err(copy_err) = std::fs::copy(path, &backup) {
                        warnings.push(format!(
                            "Configuration is invalid and could not be backed up: {copy_err}"
                        ));
                    }
                    warnings.push(format!(
                        "Configuration parse error: {err}. A default configuration was created{}.",
                        backup
                            .exists()
                            .then(|| format!("; original saved to {}", backup.display()))
                            .unwrap_or_default()
                    ));
                    AppConfig::default()
                }
            },
            Err(err) => {
                warnings.push(format!("Could not read configuration: {err}. Using defaults."));
                AppConfig::default()
            }
        }
    } else {
        AppConfig::default()
    };

    let had_uuid = Uuid::parse_str(&config.server.uuid).is_ok();
    config.normalize();

    if path.exists() {
        if let Err(errors) = config.validate() {
            for e in errors {
                warnings.push(format!("Configuration: {e}"));
            }
        }
    }

    // Persist on first run or when a missing UUID was generated.
    if !path.exists() || !had_uuid {
        save(path, &config)?;
    }

    Ok((config, warnings))
}

/// Atomically persist configuration to TOML.
pub fn save(path: &Path, config: &AppConfig) -> AppResult<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| AppError::io(parent, e))?;
    }
    let text = toml::to_string_pretty(config)
        .map_err(|e| AppError::Config(format!("could not serialize configuration: {e}")))?;
    let tmp = path.with_extension("toml.tmp");
    std::fs::write(&tmp, text.as_bytes()).map_err(|e| AppError::io(&tmp, e))?;
    std::fs::rename(&tmp, path).map_err(|e| AppError::io(path, e))?;
    Ok(())
}

/// Render the default configuration template (used by docs and first-run).
pub fn default_toml() -> String {
    let mut config = AppConfig::default();
    config.normalize();
    toml::to_string_pretty(&config).unwrap_or_default()
}

/// Add a media directory, rejecting duplicates and non-directories.
pub fn add_media_directory(
    config: &mut AppConfig,
    path: &Path,
    recursive: bool,
) -> Result<(), String> {
    if !path.is_dir() {
        return Err(format!("Not a directory: {}", path.display()));
    }
    let canonical = path
        .canonicalize()
        .map_err(|e| format!("Cannot access {}: {e}", path.display()))?;
    if config.library.directories.iter().any(|d| {
        Path::new(&d.path)
            .canonicalize()
            .map(|p| p == canonical)
            .unwrap_or(false)
    }) {
        return Err(format!("Directory already configured: {}", canonical.display()));
    }
    config.library.directories.push(MediaDirectoryConfig {
        path: canonical.to_string_lossy().to_string(),
        enabled: true,
        recursive,
    });
    Ok(())
}

/// Read the existing config path into a string for diagnostics.
pub fn read_raw(path: &Path) -> Option<String> {
    std::fs::read_to_string(path)
        .with_context(|| format!("reading {}", path.display()))
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_is_valid_and_round_trips() {
        let mut config = AppConfig::default();
        config.normalize();
        assert!(config.validate().is_ok());
        let text = toml::to_string_pretty(&config).unwrap();
        let parsed: AppConfig = toml::from_str(&text).unwrap();
        assert_eq!(parsed.server.http_port, DEFAULT_HTTP_PORT);
        assert_eq!(parsed.network.ssdp_port, DEFAULT_SSDP_PORT);
        assert!(Uuid::parse_str(&parsed.server.uuid).is_ok());
    }

    #[test]
    fn rejects_bad_ports() {
        let mut config = AppConfig::default();
        config.normalize();
        config.server.http_port = 0;
        assert!(config.validate().is_err());
    }

    #[test]
    fn config_persists_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut config = AppConfig::default();
        config.normalize();
        config.server.friendly_name = "Test Server".into();
        save(&path, &config).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("Test Server"));
        let parsed: AppConfig = toml::from_str(&text).unwrap();
        assert_eq!(parsed.server.friendly_name, "Test Server");
    }
}
