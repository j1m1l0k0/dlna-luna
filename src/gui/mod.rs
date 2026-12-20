//! egui desktop application.
//!
//! The GUI never performs blocking I/O or protocol work on the UI thread. It
//! reads consistent snapshots from [`SharedState`] and sends [`Command`]s to
//! the background runtime. Configuration edits are collected in a draft that
//! is validated, applied and persisted only when the user confirms.

pub mod dashboard;
pub mod devices;
pub mod folder_picker;
pub mod folders;
pub mod library;
pub mod logs;
pub mod network;
pub mod settings;
pub mod streaming;
pub mod theme;
#[cfg(windows)]
pub mod tray;
pub mod widgets;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use eframe::egui::{self, RichText};
use tokio::sync::mpsc::UnboundedSender;

use crate::core::config::{AppConfig, MediaDirectoryConfig};
use crate::core::events::Command;
use crate::core::state::SharedState;
use crate::gui::folder_picker::FolderPicker;
use crate::gui::library::LibraryPageState;
use crate::gui::logs::{LogFilterCache, LogsTab};
use crate::gui::widgets::{StatusKind, Toast};
use crate::network::network_manager::binding_warnings;
use crate::utils::logging::LogLevel;
use crate::utils::validation::{format_bytes, normalize_canonical};
use crate::{PRODUCT_NAME, VERSION};

/// Navigation pages shown in the sidebar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Page {
    Dashboard,
    Network,
    Devices,
    Library,
    Folders,
    Streaming,
    Logs,
    Settings,
}

impl Page {
    pub const ALL: [Page; 8] = [
        Page::Dashboard,
        Page::Network,
        Page::Devices,
        Page::Library,
        Page::Folders,
        Page::Streaming,
        Page::Logs,
        Page::Settings,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Page::Dashboard => "Dashboard",
            Page::Network => "Network",
            Page::Devices => "Devices",
            Page::Library => "Media Library",
            Page::Folders => "Folders",
            Page::Streaming => "Streaming",
            Page::Logs => "Logs & Diagnostics",
            Page::Settings => "Settings",
        }
    }

    pub fn icon(self) -> &'static str {
        match self {
            Page::Dashboard => "🏠",
            Page::Network => "🌐",
            Page::Devices => "📺",
            Page::Library => "🎬",
            Page::Folders => "📁",
            Page::Streaming => "📡",
            Page::Logs => "📜",
            Page::Settings => "⚙",
        }
    }

    /// Match the `ui.start_page` configuration value (case-insensitive,
    /// accepting the page label or a few common aliases).
    pub fn from_config_name(name: &str) -> Self {
        let key = name.trim().to_ascii_lowercase();
        match key.as_str() {
            "network" | "network configuration" => Page::Network,
            "devices" | "discovered devices" => Page::Devices,
            "library" | "media library" => Page::Library,
            "folders" | "directories" | "directory management" | "media folders" => Page::Folders,
            "streaming" | "streaming management" | "remote control" => Page::Streaming,
            "logs" | "logging" | "diagnostics" | "logs & diagnostics" => Page::Logs,
            "settings" => Page::Settings,
            _ => Page::Dashboard,
        }
    }
}

/// The desktop application state owned by the egui main thread.
pub struct DesktopApp {
    pub shared: Arc<SharedState>,
    pub cmd_tx: UnboundedSender<Command>,

    /// Editable configuration draft.
    pub draft: AppConfig,
    /// Last configuration observed in `SharedState` (the applied settings).
    pub last_live: AppConfig,
    pub page: Page,
    pub toast: Option<Toast>,

    pub folder_picker: FolderPicker,
    pub selected_device: Option<String>,

    pub library: LibraryPageState,
    pub add_recursive: bool,
    pub new_folder_path: String,

    pub seek_seconds: f64,
    pub seek_dirty: bool,
    pub seek_synced_pos_ms: u64,
    pub volume_value: u8,
    pub volume_dirty: bool,
    pub volume_synced: Option<u8>,

    pub logs_tab: LogsTab,
    pub log_target: Option<String>,
    pub log_cache: LogFilterCache,
    pub log_level_filter: Option<LogLevel>,
    pub log_query: String,
    pub log_auto_scroll: bool,
    pub export_path: String,

    pub validation_errors: Vec<String>,
    pub show_validation: bool,
    applied_theme_dark: Option<bool>,

    /// Windows system tray icon and menu.
    #[cfg(windows)]
    tray: Option<tray::Tray>,
    #[cfg(windows)]
    window_visible: bool,
    #[cfg(windows)]
    quitting: bool,
}

impl DesktopApp {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        shared: Arc<SharedState>,
        cmd_tx: UnboundedSender<Command>,
    ) -> Self {
        let live = shared.config_snapshot();
        let dark = live.ui.dark_mode;
        theme::apply(&cc.egui_ctx, dark);
        let page = Page::from_config_name(&live.ui.start_page);
        let export_path = shared
            .paths
            .data_dir
            .join(format!(
                "diagnostics-{}.txt",
                chrono::Local::now().format("%Y%m%d-%H%M%S")
            ))
            .display()
            .to_string();
        #[cfg(windows)]
        let tray = match tray::Tray::new(&cc.egui_ctx) {
            Ok(tray) => Some(tray),
            Err(err) => {
                tracing::warn!(target: "dlna_luna::gui", "System tray unavailable: {}", err);
                None
            }
        };
        Self {
            shared,
            cmd_tx,
            draft: live.clone(),
            last_live: live,
            page,
            toast: None,
            folder_picker: FolderPicker::default(),
            selected_device: None,
            library: LibraryPageState::default(),
            add_recursive: true,
            new_folder_path: String::new(),
            seek_seconds: 0.0,
            seek_dirty: false,
            seek_synced_pos_ms: 0,
            volume_value: 0,
            volume_dirty: false,
            volume_synced: None,
            logs_tab: LogsTab::Logs,
            log_target: None,
            log_cache: LogFilterCache::default(),
            log_level_filter: None,
            log_query: String::new(),
            log_auto_scroll: true,
            export_path,
            validation_errors: Vec::new(),
            show_validation: false,
            applied_theme_dark: Some(dark),
            #[cfg(windows)]
            tray,
            #[cfg(windows)]
            window_visible: true,
            #[cfg(windows)]
            quitting: false,
        }
    }

    // -- draft management --------------------------------------------------

    /// Validate the draft configuration, recording errors for the UI.
    fn validate_draft(&mut self) -> bool {
        let mut cfg = self.draft.clone();
        cfg.normalize();
        match cfg.validate() {
            Ok(()) => {
                self.validation_errors.clear();
                true
            }
            Err(errors) => {
                self.validation_errors = errors;
                false
            }
        }
    }

    /// Validate the draft and show the result panel in the top bar.
    pub fn toggle_validate(&mut self) {
        let ok = self.validate_draft();
        self.show_validation = true;
        if ok {
            self.toast = Some(Toast::ok("Validation passed — no errors found"));
        } else {
            self.toast = Some(Toast::error(
                "Validation failed — review the errors shown below the top bar",
            ));
        }
    }

    /// Validate and send the draft configuration to the runtime.
    pub fn apply_draft(&mut self) {
        let mut cfg = self.draft.clone();
        cfg.normalize();
        match cfg.validate() {
            Ok(()) => {
                self.validation_errors.clear();
                self.show_validation = false;
                self.draft = cfg.clone();
                let _ = self.cmd_tx.send(Command::ApplyConfig(Box::new(cfg)));
                self.toast = Some(Toast::ok(
                    "Configuration validated, saved and applied",
                ));
            }
            Err(errors) => {
                self.validation_errors = errors;
                self.show_validation = true;
                self.toast = Some(Toast::error(
                    "Configuration has validation errors — fix them before applying",
                ));
            }
        }
    }

    /// Discard every unapplied edit.
    pub fn revert_draft(&mut self) {
        self.draft = self.last_live.clone();
        self.validation_errors.clear();
        self.show_validation = false;
        self.toast = Some(Toast::ok("Reverted to the applied configuration"));
    }

    /// Start or stop the server without touching other draft edits.
    pub fn set_server_enabled(&mut self, enabled: bool) {
        self.draft.server.enabled = enabled;
        self.last_live.server.enabled = enabled;
        let _ = self.cmd_tx.send(Command::SetServerEnabled(enabled));
        self.toast = Some(Toast::ok(if enabled {
            "Starting the media server…"
        } else {
            "Stopping the media server…"
        }));
    }

    /// Add the folder typed or picked in the Folders page to the draft.
    pub fn add_folder_from_input(&mut self) {
        let raw = self.new_folder_path.trim().to_string();
        if raw.is_empty() {
            self.toast = Some(Toast::error("Enter a folder path or use Browse…"));
            return;
        }
        let path = PathBuf::from(&raw);
        if !path.exists() {
            self.toast = Some(Toast::error(format!("Folder does not exist: {raw}")));
            return;
        }
        if !path.is_dir() {
            self.toast = Some(Toast::error(format!("Not a folder: {raw}")));
            return;
        }
        let canonical = path.canonicalize().unwrap_or(path);
        let normalized = normalize_canonical(&canonical);
        let duplicate = self
            .draft
            .library
            .directories
            .iter()
            .any(|d| normalize_canonical(Path::new(&d.path)) == normalized);
        if duplicate {
            self.toast = Some(Toast::error(format!(
                "Folder is already in the list: {}",
                canonical.display()
            )));
            return;
        }
        self.draft.library.directories.push(MediaDirectoryConfig {
            path: canonical.to_string_lossy().to_string(),
            enabled: true,
            recursive: self.add_recursive,
        });
        self.new_folder_path.clear();
        self.toast = Some(Toast::ok(format!(
            "Added {} — click Apply to save and index it",
            canonical.display()
        )));
    }

    fn collect_warnings(&self) -> Vec<String> {
        let mut warnings = self.draft.warnings();
        let snapshot = self.shared.network.read().clone();
        for warning in binding_warnings(&self.draft, &snapshot) {
            if !warnings.contains(&warning) {
                warnings.push(warning);
            }
        }
        warnings
    }

    /// Follow external configuration changes (quick server toggle, runtime
    /// normalization) and apply theme changes.
    fn sync_live(&mut self, ctx: &egui::Context) {
        let live = self.shared.config_snapshot();
        if live != self.last_live {
            let draft_was_clean = self.draft == self.last_live;
            if draft_was_clean {
                self.draft = live.clone();
                self.validation_errors.clear();
            } else if self.draft.server.enabled == self.last_live.server.enabled
                && live.server.enabled != self.last_live.server.enabled
            {
                // Quick start/stop toggle performed while other edits are pending.
                self.draft.server.enabled = live.server.enabled;
            }
            self.last_live = live;
        }
        let dark = self.last_live.ui.dark_mode;
        if self.applied_theme_dark != Some(dark) {
            theme::apply(ctx, dark);
            self.applied_theme_dark = Some(dark);
        }
    }

    // -- chrome ------------------------------------------------------------

    fn top_bar(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::top("top-bar").show(ctx, |ui| {
            ui.add_space(2.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new(PRODUCT_NAME).strong().size(15.0));
                ui.label(
                    RichText::new(format!("v{VERSION}"))
                        .size(12.0)
                        .color(ui.visuals().weak_text_color()),
                );
                ui.separator();

                let server = self.shared.server_snapshot();
                if server.running {
                    let endpoint = server.endpoint().unwrap_or_default();
                    widgets::status_badge(
                        ui,
                        &format!("Server running · {endpoint}"),
                        StatusKind::Ok,
                    );
                    if self.last_live.network.ssdp_enabled {
                        if server.ssdp_running {
                            widgets::status_badge(ui, "SSDP advertising", StatusKind::Ok);
                        } else {
                            widgets::status_badge(ui, "SSDP unavailable", StatusKind::Warn);
                        }
                    }
                } else if self.last_live.server.enabled {
                    widgets::status_badge(ui, "Server stopped", StatusKind::Warn);
                } else {
                    widgets::status_badge(ui, "Server disabled", StatusKind::Neutral);
                }

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let dirty = self.draft != self.last_live;
                    if ui
                        .add_enabled(dirty, egui::Button::new("Revert"))
                        .on_hover_text("Discard all unapplied changes")
                        .on_disabled_hover_text("No unapplied changes")
                        .clicked()
                    {
                        self.revert_draft();
                    }
                    if ui
                        .add_enabled(dirty, egui::Button::new(RichText::new("Apply").strong()))
                        .on_hover_text("Validate, save to config.toml and apply (Ctrl+Enter)")
                        .on_disabled_hover_text("No unapplied changes")
                        .clicked()
                    {
                        self.apply_draft();
                    }
                    if ui
                        .button("Validate")
                        .on_hover_text("Check the draft configuration for errors and warnings")
                        .clicked()
                    {
                        self.toggle_validate();
                    }
                    if dirty {
                        widgets::status_badge(ui, "Unapplied changes", StatusKind::Warn);
                    } else {
                        widgets::status_badge(ui, "Configuration saved", StatusKind::Neutral);
                    }
                });
            });
            ui.add_space(2.0);
        });
    }

    fn validation_panel(&mut self, ctx: &egui::Context) {
        let warnings = self.collect_warnings();
        egui::TopBottomPanel::top("validation-panel").show(ctx, |ui| {
            ui.add_space(4.0);
            egui::ScrollArea::vertical()
                .id_salt("validation-scroll")
                .max_height(150.0)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    if self.validation_errors.is_empty() && warnings.is_empty() {
                        widgets::notice(
                            ui,
                            "Validation passed — the draft configuration is valid.",
                            StatusKind::Ok,
                        );
                    }
                    for error in &self.validation_errors {
                        widgets::notice(ui, &format!("Error: {error}"), StatusKind::Error);
                        ui.add_space(2.0);
                    }
                    for warning in &warnings {
                        widgets::notice(ui, &format!("Warning: {warning}"), StatusKind::Warn);
                        ui.add_space(2.0);
                    }
                });
            ui.horizontal(|ui| {
                if ui.button("Close").clicked() {
                    self.show_validation = false;
                }
                widgets::hint(
                    ui,
                    "Errors block Apply. Warnings are informational and do not prevent saving.",
                );
            });
            ui.add_space(4.0);
        });
    }

    fn sidebar(&mut self, ctx: &egui::Context) {
        egui::SidePanel::left("sidebar")
            .resizable(false)
            .exact_width(198.0)
            .show(ctx, |ui| {
                ui.add_space(8.0);
                for page in Page::ALL {
                    let selected = self.page == page;
                    let text = format!("  {}  {}", page.icon(), page.label());
                    let response = ui.add_sized(
                        [ui.available_width(), 32.0],
                        egui::SelectableLabel::new(selected, RichText::new(text).size(14.0)),
                    );
                    if response.clicked() {
                        self.page = page;
                    }
                    ui.add_space(1.0);
                }

                ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
                    ui.add_space(6.0);
                    ui.separator();
                    let server = self.shared.server_snapshot();
                    let media = self.shared.media_snapshot();
                    let devices = self.shared.devices.read().clone();
                    let sessions = self.shared.active_session_count();
                    let server_text = if server.running {
                        server.endpoint().unwrap_or_else(|| "running".into())
                    } else if self.last_live.server.enabled {
                        "stopped".to_string()
                    } else {
                        "disabled".to_string()
                    };
                    ui.add(
                        egui::Label::new(
                            RichText::new(server_text)
                                .monospace()
                                .size(11.5)
                                .color(ui.visuals().weak_text_color()),
                        )
                        .wrap_mode(egui::TextWrapMode::Wrap),
                    );
                    ui.label(
                        RichText::new(format!(
                            "{} item(s) · {}",
                            media.items.len(),
                            format_bytes(media.total_bytes)
                        ))
                        .size(11.5)
                        .color(ui.visuals().weak_text_color()),
                    );
                    ui.label(
                        RichText::new(format!(
                            "{} device(s) online · {} renderer(s)",
                            devices.online_count(),
                            devices.renderer_count()
                        ))
                        .size(11.5)
                        .color(ui.visuals().weak_text_color()),
                    );
                    ui.label(
                        RichText::new(format!("{sessions} active stream(s)"))
                            .size(11.5)
                            .color(ui.visuals().weak_text_color()),
                    );
                    ui.add_space(4.0);
                });
            });
    }

    fn bottom_bar(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::bottom("bottom-bar").show(ctx, |ui| {
            ui.add_space(2.0);
            ui.horizontal(|ui| {
                let scan = self.shared.scan.read().clone();
                let watcher = self.shared.watcher.read().clone();
                if scan.running {
                    ui.spinner();
                    ui.label(RichText::new(scan.summary()).size(12.0));
                } else if watcher.running {
                    widgets::status_badge(
                        ui,
                        &format!("Watcher active · {} folder(s)", watcher.watched_dirs),
                        StatusKind::Ok,
                    );
                } else {
                    widgets::status_badge(ui, "Idle", StatusKind::Neutral);
                }
                let logs = self.shared.logs.read();
                let errors = logs
                    .iter()
                    .filter(|l| l.level == LogLevel::Error)
                    .count();
                let total = logs.len();
                drop(logs);
                if errors > 0 {
                    widgets::status_badge(ui, &format!("{errors} error(s) in log"), StatusKind::Error);
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let uptime = self.shared.uptime_seconds();
                    let h = uptime / 3600;
                    let m = (uptime % 3600) / 60;
                    let s = uptime % 60;
                    ui.label(
                        RichText::new(format!(
                            "uptime {h:02}:{m:02}:{s:02} · {total} log line(s) buffered"
                        ))
                        .size(11.5)
                        .color(ui.visuals().weak_text_color()),
                    );
                });
            });
            ui.add_space(2.0);
        });
    }

    fn shortcuts(&mut self, ctx: &egui::Context) {
        let apply = ctx.input_mut(|i| {
            i.consume_key(egui::Modifiers::COMMAND, egui::Key::Enter)
        });
        if apply && self.draft != self.last_live {
            self.apply_draft();
        }
    }

    fn is_busy(&self) -> bool {
        let server = self.shared.server.read();
        let scanning = self.shared.scan.read().running;
        let playback = self.shared.playback.read().connected;
        server.running || server.ssdp_running || scanning || playback
            || self.shared.active_session_count() > 0
    }

    // -- system tray (Windows) --------------------------------------------

    /// Poll the tray menu, keep the window alive when it is closed and refresh
    /// the menu contents from shared state.
    #[cfg(windows)]
    fn tray_frame(&mut self, ctx: &egui::Context) {
        // Closing the window keeps the application running in the tray;
        // "Quit DLNA-Luna" is the only way to exit.
        if ctx.input(|i| i.viewport().close_requested()) && !self.quitting {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.set_window_visible(ctx, false);
        }

        let actions = self
            .tray
            .as_ref()
            .map(|tray| tray.poll())
            .unwrap_or_default();
        for action in actions {
            self.run_tray_action(ctx, action);
        }

        if let Some(tray) = self.tray.as_mut() {
            tray.sync(&self.shared, self.page, self.window_visible);
        }
    }

    #[cfg(windows)]
    fn set_window_visible(&mut self, ctx: &egui::Context, visible: bool) {
        self.window_visible = visible;
        if visible {
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        } else {
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        }
    }

    /// Execute a tray menu entry using the same command channel as the GUI.
    #[cfg(windows)]
    fn run_tray_action(&mut self, ctx: &egui::Context, action: tray::TrayAction) {
        use crate::core::events::TransportAction;

        match action {
            tray::TrayAction::ToggleWindow => {
                let visible = self.window_visible;
                self.set_window_visible(ctx, !visible);
            }
            tray::TrayAction::Navigate(page) => {
                self.page = page;
                self.set_window_visible(ctx, true);
            }
            tray::TrayAction::ToggleServer => {
                let running = self.shared.server.read().running;
                self.set_server_enabled(!running);
            }
            tray::TrayAction::RefreshDiscovery => {
                let _ = self.cmd_tx.send(Command::RefreshDiscovery);
            }
            tray::TrayAction::RefreshNetwork => {
                let _ = self.cmd_tx.send(Command::RefreshNetwork);
            }
            tray::TrayAction::Play => {
                let _ = self.cmd_tx.send(Command::Transport(TransportAction::Play));
            }
            tray::TrayAction::Pause => {
                let _ = self.cmd_tx.send(Command::Transport(TransportAction::Pause));
            }
            tray::TrayAction::Stop => {
                let _ = self.cmd_tx.send(Command::Transport(TransportAction::Stop));
            }
            tray::TrayAction::VolumeUp => {
                let volume = self.shared.playback.read().volume;
                if let Some(volume) = volume {
                    let _ = self.cmd_tx.send(Command::SetVolume((volume + 10).min(100)));
                }
            }
            tray::TrayAction::VolumeDown => {
                let volume = self.shared.playback.read().volume;
                if let Some(volume) = volume {
                    let _ = self.cmd_tx.send(Command::SetVolume(volume.saturating_sub(10)));
                }
            }
            tray::TrayAction::ToggleMute => {
                let mute = self.shared.playback.read().mute.unwrap_or(false);
                let _ = self.cmd_tx.send(Command::SetMute(!mute));
            }
            tray::TrayAction::ReindexAll => {
                let _ = self.cmd_tx.send(Command::Reindex { directory: None });
            }
            tray::TrayAction::RunDiagnostics => {
                let _ = self.cmd_tx.send(Command::RunDiagnostics);
            }
            tray::TrayAction::ExportDiagnostics => {
                let path = self.shared.paths.data_dir.join(format!(
                    "diagnostics-{}.txt",
                    chrono::Local::now().format("%Y%m%d-%H%M%S")
                ));
                let _ = self.cmd_tx.send(Command::ExportDiagnostics { path });
            }
            tray::TrayAction::ClearLogs => self.shared.clear_logs(),
            tray::TrayAction::Quit => {
                self.quitting = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }
    }
}

impl eframe::App for DesktopApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        #[cfg(windows)]
        self.tray_frame(ctx);
        self.sync_live(ctx);
        self.shortcuts(ctx);

        self.top_bar(ctx);
        if self.show_validation {
            self.validation_panel(ctx);
        }
        self.sidebar(ctx);
        self.bottom_bar(ctx);

        egui::CentralPanel::default().show(ctx, |ui| match self.page {
            Page::Dashboard => dashboard::show(ui, self),
            Page::Network => network::show(ui, self),
            Page::Devices => devices::show(ui, self),
            Page::Library => library::show(ui, self),
            Page::Folders => folders::show(ui, self),
            Page::Streaming => streaming::show(ui, self),
            Page::Logs => logs::show(ui, self),
            Page::Settings => settings::show(ui, self),
        });

        // The folder picker is a modal-style window drawn above the pages.
        if let Some(path) = self.folder_picker.show(ctx) {
            self.new_folder_path = path.display().to_string();
            self.add_folder_from_input();
        }

        widgets::show_toast(ctx, &mut self.toast);

        let interval = if self.is_busy() { 250 } else { 500 };
        ctx.request_repaint_after(Duration::from_millis(interval));
    }
}
