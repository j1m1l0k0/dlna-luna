//! Logging & diagnostics page: live log viewer with filters and the
//! diagnostics report with export.

use std::collections::BTreeSet;
use std::sync::atomic::Ordering;

use eframe::egui::{self, RichText};

use crate::core::events::Command;
use crate::core::state::UiLogLine;
use crate::gui::widgets::{self, StatusKind, Toast};
use crate::gui::DesktopApp;
use crate::network::connectivity::DiagnosticStatus;
use crate::streaming::transcoder::ffmpeg_available;
use crate::utils::logging::LogLevel;
use crate::utils::time::{format_local, format_local_short, format_relative};
use crate::utils::validation::command_exists;
use crate::{PRODUCT_NAME, VERSION};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogsTab {
    Logs,
    Diagnostics,
}

#[derive(Default)]
pub struct LogFilterCache {
    valid: bool,
    log_len: usize,
    first_ts: i64,
    last_ts: i64,
    level: Option<LogLevel>,
    query: String,
    target: Option<String>,
    pub indices: Vec<usize>,
    pub targets: Vec<String>,
}

impl LogFilterCache {
    pub fn ensure(
        &mut self,
        logs: &[UiLogLine],
        level: Option<LogLevel>,
        query: &str,
        target: Option<&str>,
    ) {
        let len = logs.len();
        let first_ts = logs.first().map(|l| l.timestamp_ms).unwrap_or(0);
        let last_ts = logs.last().map(|l| l.timestamp_ms).unwrap_or(0);
        let identity_changed =
            !self.valid || self.log_len != len || self.first_ts != first_ts || self.last_ts != last_ts;
        if identity_changed {
            let mut set = BTreeSet::new();
            for line in logs {
                set.insert(line.target.clone());
            }
            self.targets = set.into_iter().collect();
        }
        let filters_changed = identity_changed
            || self.level != level
            || self.query != query
            || self.target.as_deref() != target;
        if !filters_changed {
            return;
        }
        let needle = query.trim().to_lowercase();
        let mut indices = Vec::new();
        for (idx, line) in logs.iter().enumerate() {
            if let Some(min) = level {
                if line.level < min {
                    continue;
                }
            }
            if let Some(t) = target {
                if line.target != t {
                    continue;
                }
            }
            if !needle.is_empty() {
                let msg_match = line.message.to_lowercase().contains(&needle);
                let target_match = line.target.to_lowercase().contains(&needle);
                if !msg_match && !target_match {
                    continue;
                }
            }
            indices.push(idx);
        }
        self.indices = indices;
        self.level = level;
        self.query = query.to_string();
        self.target = target.map(str::to_string);
        self.log_len = len;
        self.first_ts = first_ts;
        self.last_ts = last_ts;
        self.valid = true;
    }
}

pub fn show(ui: &mut egui::Ui, app: &mut DesktopApp) {
    ui.horizontal(|ui| {
        ui.heading("Logs & Diagnostics");
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.selectable_value(&mut app.logs_tab, LogsTab::Diagnostics, "Diagnostics");
            ui.selectable_value(&mut app.logs_tab, LogsTab::Logs, "Application Logs");
        });
    });
    ui.add_space(4.0);

    match app.logs_tab {
        LogsTab::Logs => logs_tab(ui, app),
        LogsTab::Diagnostics => diagnostics_tab(ui, app),
    }
}

fn logs_tab(ui: &mut egui::Ui, app: &mut DesktopApp) {
    let logs: Vec<UiLogLine> = app.shared.logs.read().iter().cloned().collect();
    let total = logs.len();

    // Refresh targets + filtered index cache.
    let target_owned = app.log_target.clone();
    {
        let mut cache = std::mem::take(&mut app.log_cache);
        cache.ensure(
            &logs,
            app.log_level_filter,
            &app.log_query,
            target_owned.as_deref(),
        );
        app.log_cache = cache;
    }

    // Toolbar row 1: level filter + target.
    ui.horizontal_wrapped(|ui| {
        ui.label("Level:");
        ui.selectable_value(&mut app.log_level_filter, None, "All");
        ui.selectable_value(&mut app.log_level_filter, Some(LogLevel::Info), "Info+");
        ui.selectable_value(&mut app.log_level_filter, Some(LogLevel::Debug), "Debug+");
        ui.selectable_value(&mut app.log_level_filter, Some(LogLevel::Warn), "Warn+");
        ui.selectable_value(&mut app.log_level_filter, Some(LogLevel::Error), "Errors");
        ui.separator();
        ui.label("Target:");
        let target_label = app.log_target.clone().unwrap_or_else(|| "All targets".into());
        egui::ComboBox::from_id_salt("log-target-combo")
            .selected_text(widgets::ellipsize(&target_label, 34))
            .width(220.0)
            .show_ui(ui, |ui| {
                if ui
                    .selectable_label(app.log_target.is_none(), "All targets")
                    .clicked()
                {
                    app.log_target = None;
                }
                for target in &app.log_cache.targets {
                    let selected = app.log_target.as_deref() == Some(target.as_str());
                    if ui.selectable_label(selected, target).clicked() {
                        app.log_target = Some(target.clone());
                    }
                }
            });
        if app.log_target.is_some() && !app.log_cache.targets.iter().any(|t| app.log_target.as_deref() == Some(t.as_str())) {
            app.log_target = None;
        }
    });

    // Toolbar row 2: search, auto-scroll, copy, clear.
    ui.horizontal_wrapped(|ui| {
        ui.label("Search:");
        ui.add(
            egui::TextEdit::singleline(&mut app.log_query)
                .desired_width(240.0)
                .hint_text("Text in message or target"),
        );
        ui.checkbox(&mut app.log_auto_scroll, "Auto-scroll");
        let shown = app.log_cache.indices.len();
        widgets::status_badge(
            ui,
            &format!("Showing {shown} of {total} lines"),
            StatusKind::Neutral,
        );
        if ui
            .button("Copy visible")
            .on_hover_text("Copy the filtered log lines to the clipboard")
            .clicked()
        {
            let mut text = String::new();
            for &idx in &app.log_cache.indices {
                if let Some(line) = logs.get(idx) {
                    text.push_str(&format!(
                        "{} {:<5} {} {}\n",
                        format_local(line.timestamp_ms),
                        line.level.label(),
                        line.target,
                        line.message
                    ));
                }
            }
            ui.ctx().copy_text(text);
            app.toast = Some(Toast::ok(format!("Copied {shown} log line(s) to clipboard")));
        }
        if ui
            .button("Clear")
            .on_hover_text("Clear the in-memory log buffer (log files are not affected)")
            .clicked()
        {
            app.shared.clear_logs();
            app.toast = Some(Toast::ok("In-memory log buffer cleared"));
        }
    });
    ui.add_space(2.0);

    if total == 0 {
        widgets::notice(
            ui,
            "No log lines recorded yet. Application activity, discovery, library scans and HTTP requests are logged here in real time.",
            StatusKind::Info,
        );
        return;
    }
    if app.log_cache.indices.is_empty() {
        widgets::hint(ui, "No log lines match the current filters.");
        return;
    }

    let row_height = 19.0;
    let rows = app.log_cache.indices.len();
    let available_height = ui.available_height().max(160.0);
    let dark = ui.visuals().dark_mode;

    egui::ScrollArea::vertical()
        .id_salt("log-viewer-scroll")
        .auto_shrink([false, false])
        .max_height(available_height)
        .stick_to_bottom(app.log_auto_scroll)
        .show_rows(ui, row_height, rows, |ui, range| {
            ui.spacing_mut().item_spacing.y = 1.0;
            for row in range {
                let Some(&idx) = app.log_cache.indices.get(row) else {
                    continue;
                };
                let Some(line) = logs.get(idx) else {
                    continue;
                };
                ui.horizontal(|ui| {
                    ui.add_sized(
                        [64.0, 17.0],
                        egui::Label::new(
                            RichText::new(format_local_short(line.timestamp_ms))
                                .monospace()
                                .size(11.5)
                                .color(ui.visuals().weak_text_color()),
                        ),
                    );
                    ui.add_sized(
                        [46.0, 17.0],
                        egui::Label::new(
                            RichText::new(line.level.label())
                                .monospace()
                                .size(11.5)
                                .color(widgets::level_color(dark, line.level)),
                        ),
                    );
                    ui.add_sized(
                        [150.0, 17.0],
                        egui::Label::new(
                            RichText::new(widgets::ellipsize(&line.target, 22))
                                .monospace()
                                .size(11.5)
                                .color(ui.visuals().weak_text_color()),
                        ),
                    )
                    .on_hover_text(&line.target);
                    ui.add(
                        egui::Label::new(
                            RichText::new(&line.message)
                                .monospace()
                                .size(11.5)
                                .color(widgets::level_color(dark, line.level)),
                        )
                        .truncate(),
                    )
                    .on_hover_text(&line.message);
                });
            }
        });
}

fn diagnostics_tab(ui: &mut egui::Ui, app: &mut DesktopApp) {
    let diagnostics = app.shared.diagnostics.read().clone();
    let server = app.shared.server_snapshot();
    let network = app.shared.network.read().clone();
    let config = app.shared.config_snapshot();
    let uptime = app.shared.uptime_seconds();

    egui::ScrollArea::vertical()
        .id_salt("diagnostics-scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            widgets::card(ui, "Network & Server Diagnostics", |ui| {
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .button("▶ Run diagnostics")
                        .on_hover_text("Re-check interfaces, ports and multicast, and send an SSDP probe")
                        .clicked()
                    {
                        let _ = app.cmd_tx.send(Command::RunDiagnostics);
                        app.toast = Some(Toast::ok("Running diagnostics…"));
                    }
                    ui.label(
                        RichText::new(format!(
                            "Last run: {}",
                            diagnostics
                                .last_run_ms
                                .map(|ts| format!("{} ({})", format_local(ts), format_relative(ts)))
                                .unwrap_or_else(|| "never".into())
                        ))
                        .size(12.0)
                        .color(ui.visuals().weak_text_color()),
                    );
                });
                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    ui.label("Export to:");
                    ui.add(
                        egui::TextEdit::singleline(&mut app.export_path)
                            .desired_width(420.0)
                            .hint_text("Path of the diagnostics text file"),
                    );
                    if ui
                        .button("Export diagnostics")
                        .on_hover_text("Write a report with server, network, devices, sessions, configuration and recent logs")
                        .clicked()
                    {
                        let trimmed = app.export_path.trim().to_string();
                        if trimmed.is_empty() {
                            app.toast = Some(Toast::error("Enter an export file path first"));
                        } else {
                            let path = std::path::PathBuf::from(trimmed);
                            let _ = app.cmd_tx.send(Command::ExportDiagnostics { path: path.clone() });
                            app.toast = Some(Toast::ok(format!(
                                "Exporting diagnostics to {} — see logs for the result",
                                path.display()
                            )));
                        }
                    }
                });
                ui.add_space(6.0);

                if diagnostics.entries.is_empty() {
                    widgets::hint(
                        ui,
                        "No diagnostics have been recorded yet. Diagnostics also run automatically at startup.",
                    );
                } else {
                    for entry in &diagnostics.entries {
                        let kind = match entry.status {
                            DiagnosticStatus::Ok => StatusKind::Ok,
                            DiagnosticStatus::Warn => StatusKind::Warn,
                            DiagnosticStatus::Error => StatusKind::Error,
                            DiagnosticStatus::Info => StatusKind::Info,
                        };
                        egui::Frame::group(ui.style()).show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal_wrapped(|ui| {
                                widgets::status_badge(ui, entry.status.label(), kind);
                                ui.label(RichText::new(&entry.name).strong());
                            });
                            ui.add(
                                egui::Label::new(RichText::new(&entry.detail).size(12.5))
                                    .wrap_mode(egui::TextWrapMode::Wrap),
                            );
                        });
                        ui.add_space(3.0);
                    }
                }
            });
            ui.add_space(6.0);

            widgets::card(ui, "Application & Paths", |ui| {
                widgets::kv(ui, "Product", format!("{PRODUCT_NAME} {VERSION}"));
                widgets::kv(
                    ui,
                    "Platform",
                    format!("{} / {}", std::env::consts::OS, std::env::consts::ARCH),
                );
                widgets::kv(
                    ui,
                    "Uptime",
                    format!(
                        "{}s (started {})",
                        uptime,
                        format_local(app.shared.started_at_ms)
                    ),
                );
                path_row(ui, "Config file", &app.shared.paths.config_path.display().to_string());
                path_row(ui, "Data directory", &app.shared.paths.data_dir.display().to_string());
                path_row(ui, "Log directory", &app.shared.paths.log_dir.display().to_string());
                path_row(ui, "Database", &app.shared.paths.database_path.display().to_string());
                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    if ui.button("📂 Open data folder").clicked() {
                        if let Err(err) = widgets::open_folder(&app.shared.paths.data_dir) {
                            app.toast = Some(Toast::error(format!("Cannot open folder: {err}")));
                        }
                    }
                    widgets::hint(
                        ui,
                        "Diagnostics reports include the current configuration and the most recent log lines. Review them before sharing.",
                    );
                });
            });
            ui.add_space(6.0);

            widgets::card(ui, "Runtime Summary", |ui| {
                widgets::kv(
                    ui,
                    "Media server",
                    if server.running {
                        format!(
                            "running at {} (bind {}, SSDP {})",
                            server.endpoint().unwrap_or_else(|| "?".into()),
                            server.bind_address,
                            if server.ssdp_running { "advertising" } else { "not advertising" }
                        )
                    } else {
                        "stopped".to_string()
                    },
                );
                widgets::kv(
                    ui,
                    "Network",
                    format!(
                        "{} · IPv4 {} · IPv6 {} · {} adapter(s)",
                        network.selected_name.as_deref().unwrap_or("no interface"),
                        network
                            .selected_ipv4
                            .map(|i| i.to_string())
                            .unwrap_or_else(|| "none".into()),
                        network
                            .selected_ipv6
                            .map(|i| i.to_string())
                            .unwrap_or_else(|| "none".into()),
                        network.interfaces.len()
                    ),
                );
                let log_level = app.shared.config.read().logging.level.clone();
                widgets::kv(
                    ui,
                    "Logging",
                    format!(
                        "level {log_level} · file logging {} · {} buffered lines",
                        if config.logging.file_enabled { "enabled" } else { "disabled" },
                        app.shared.logs.read().len()
                    ),
                );
                widgets::kv(
                    ui,
                    "HTTP counters",
                    format!(
                        "{} requests · {} in flight · {} sent",
                        app.shared.http.requests.load(Ordering::Relaxed),
                        app.shared.http.inflight.load(Ordering::Relaxed),
                        crate::utils::validation::format_bytes(
                            app.shared.http.bytes_out.load(Ordering::Relaxed)
                        )
                    ),
                );
                widgets::kv(
                    ui,
                    "FFmpeg / FFprobe",
                    format!(
                        "FFmpeg {} · FFprobe {} (transcoding {})",
                        if ffmpeg_available(&config.streaming) { "found" } else { "not found" },
                        if command_exists(&config.streaming.ffprobe_path) { "found" } else { "not found" },
                        if config.streaming.transcoding_enabled { "enabled" } else { "disabled" }
                    ),
                );
            });
        });
}

fn path_row(ui: &mut egui::Ui, label: &str, value: &str) {
    ui.horizontal(|ui| {
        ui.add_sized(
            [150.0, 18.0],
            egui::Label::new(RichText::new(label).color(ui.visuals().weak_text_color())),
        );
        ui.add(
            egui::Label::new(RichText::new(value).monospace().size(12.0))
                .wrap_mode(egui::TextWrapMode::Wrap),
        );
        widgets::copy_button(ui, value);
    });
}
