//! Dashboard: at-a-glance status of the server, library, network, devices,
//! playback and diagnostics.

use std::sync::atomic::Ordering;

use eframe::egui::{self, RichText};

use crate::core::events::{Command, TransportAction};
use crate::core::state::UiLogLine;
use crate::gui::widgets::{self, StatusKind};
use crate::gui::{DesktopApp, Page};
use crate::library::media_index::MediaKind;
use crate::network::connectivity::{subnet_label, DiagnosticStatus};
use crate::utils::time::format_relative;
use crate::utils::validation::{format_bytes, format_duration_ms};

pub fn show(ui: &mut egui::Ui, app: &mut DesktopApp) {
    let server = app.shared.server_snapshot();
    let network = app.shared.network.read().clone();
    let devices = app.shared.devices.read().clone();
    let media = app.shared.media_snapshot();
    let scan = app.shared.scan.read().clone();
    let watcher = app.shared.watcher.read().clone();
    let playback = app.shared.playback.read().clone();
    let diagnostics = app.shared.diagnostics.read().clone();
    let (sessions, total_sessions, completed_bytes) = {
        let reg = app.shared.sessions.read();
        (reg.snapshot(), reg.total_sessions, reg.total_bytes)
    };
    let requests = app.shared.http.requests.load(Ordering::Relaxed);
    let inflight = app.shared.http.inflight.load(Ordering::Relaxed);
    let bytes_out = app.shared.http.bytes_out.load(Ordering::Relaxed);
    let recent_logs: Vec<UiLogLine> = {
        let logs = app.shared.logs.read();
        logs.iter().rev().take(10).rev().cloned().collect()
    };
    let uptime = app.shared.uptime_seconds();
    let live = app.shared.config_snapshot();

    egui::ScrollArea::vertical()
        .id_salt("dashboard-scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.heading("Dashboard");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    widgets::status_badge(
                        ui,
                        &format!("Uptime {}", format_uptime(uptime)),
                        StatusKind::Neutral,
                    );
                });
            });
            ui.add_space(4.0);

            // Row 1: server + library
            ui.columns(2, |cols| {
                server_card(&mut cols[0], app, &server, &live);
                library_card(
                    &mut cols[1],
                    app,
                    &media,
                    &scan,
                    &watcher,
                );
            });
            ui.add_space(6.0);

            // Row 2: network + discovery
            ui.columns(2, |cols| {
                network_card(&mut cols[0], app, &network);
                discovery_card(&mut cols[1], app, &devices, &playback, &live);
            });
            ui.add_space(6.0);

            // Row 3: playback + active sessions
            ui.columns(2, |cols| {
                playback_card(&mut cols[0], app, &playback, &server);
                sessions_card(&mut cols[1], app, &sessions, total_sessions, completed_bytes, &live);
            });
            ui.add_space(6.0);

            // Row 4: diagnostics + recent logs
            ui.columns(2, |cols| {
                diagnostics_card(&mut cols[0], app, &diagnostics, &server, requests, inflight, bytes_out);
                logs_card(&mut cols[1], app, &recent_logs);
            });
        });
}

fn format_uptime(seconds: u64) -> String {
    let h = seconds / 3600;
    let m = (seconds % 3600) / 60;
    let s = seconds % 60;
    if h > 0 {
        format!("{h}h {m:02}m")
    } else if m > 0 {
        format!("{m}m {s:02}s")
    } else {
        format!("{s}s")
    }
}

fn server_card(
    ui: &mut egui::Ui,
    app: &mut DesktopApp,
    server: &crate::core::state::ServerStatus,
    live: &crate::core::config::AppConfig,
) {
    widgets::card(ui, "Media Server", |ui| {
        if server.running {
            widgets::kv_badge(ui, "Status", "Running", StatusKind::Ok);
        } else if live.server.enabled {
            widgets::kv_badge(ui, "Status", "Stopped", StatusKind::Warn);
        } else {
            widgets::kv_badge(ui, "Status", "Disabled", StatusKind::Neutral);
        }
        widgets::kv(ui, "Friendly name", &server.friendly_name);
        ui.horizontal(|ui| {
            ui.add_sized(
                [150.0, 18.0],
                egui::Label::new(
                    RichText::new("Endpoint").color(ui.visuals().weak_text_color()),
                ),
            );
            match server.endpoint() {
                Some(ep) => {
                    ui.add(
                        egui::Label::new(RichText::new(&ep).monospace())
                            .wrap_mode(egui::TextWrapMode::Wrap),
                    );
                    widgets::copy_button(ui, &ep);
                }
                None => {
                    ui.label("—");
                }
            }
        });
        widgets::kv(
            ui,
            "Listen address",
            format!("{}:{}", server.bind_address, server.http_port),
        );
        let ssdp_text = if !live.network.ssdp_enabled {
            "Disabled in settings".to_string()
        } else if server.ssdp_running {
            format!("Advertising on UDP {}", server.ssdp_port)
        } else {
            "Not advertising".to_string()
        };
        widgets::kv(ui, "SSDP", ssdp_text);
        widgets::kv(
            ui,
            "HTTP requests",
            format!(
                "{requests} total, {inflight} in flight",
                requests = app.shared.http.requests.load(Ordering::Relaxed),
                inflight = app.shared.http.inflight.load(Ordering::Relaxed)
            ),
        );

        if let Some(err) = &server.error {
            ui.add_space(4.0);
            widgets::notice(ui, &format!("Server error: {err}"), StatusKind::Error);
        }
        if let Some(err) = &server.ssdp_error {
            ui.add_space(4.0);
            widgets::notice(ui, &format!("SSDP: {err}"), StatusKind::Warn);
        }

        ui.add_space(6.0);
        ui.horizontal(|ui| {
            let enabled = app.draft.server.enabled;
            let label = if enabled { "⏹ Stop server" } else { "▶ Start server" };
            if ui
                .button(label)
                .on_hover_text("Start or stop the HTTP and SSDP services without closing the app")
                .clicked()
            {
                app.set_server_enabled(!enabled);
            }
            if ui.button("Network settings").clicked() {
                app.page = Page::Network;
            }
        });
    });
}

fn library_card(
    ui: &mut egui::Ui,
    app: &mut DesktopApp,
    media: &crate::library::media_index::LibrarySnapshot,
    scan: &crate::library::scanner::ScanProgress,
    watcher: &crate::library::watcher::WatcherStatus,
) {
    widgets::card(ui, "Media Library", |ui| {
        let mut counts = [0usize; 4];
        for item in &media.items {
            counts[match item.kind {
                MediaKind::Video => 0,
                MediaKind::Audio => 1,
                MediaKind::Image => 2,
                MediaKind::Other => 3,
            }] += 1;
        }
        widgets::kv(ui, "Indexed items", media.items.len().to_string());
        widgets::kv(
            ui,
            "Breakdown",
            format!(
                "{} video · {} audio · {} image · {} other",
                counts[0], counts[1], counts[2], counts[3]
            ),
        );
        widgets::kv(ui, "Total size", format_bytes(media.total_bytes));
        widgets::kv(
            ui,
            "Folders",
            format!("{} virtual folders ({} configured roots)", media.folders.len(), app.last_live.library.directories.iter().filter(|d| d.enabled).count()),
        );

        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.add_sized(
                [150.0, 18.0],
                egui::Label::new(RichText::new("Scan").color(ui.visuals().weak_text_color())),
            );
            if scan.running {
                ui.spinner();
                widgets::status_badge(ui, &scan.mode, StatusKind::Info);
            } else {
                widgets::status_badge(ui, "Idle", StatusKind::Neutral);
            }
        });
        ui.label(RichText::new(scan.summary()).size(12.5));
        if scan.running {
            if scan.roots_total > 0 {
                let frac = scan.roots_done as f32 / scan.roots_total as f32;
                ui.add(
                    egui::ProgressBar::new(frac.clamp(0.0, 1.0))
                        .desired_width(ui.available_width())
                        .text(format!("{}/{} roots", scan.roots_done, scan.roots_total)),
                );
            }
            if !scan.current_path.is_empty() {
                ui.add(
                    egui::Label::new(
                        RichText::new(&scan.current_path)
                            .monospace()
                            .size(11.5)
                            .color(ui.visuals().weak_text_color()),
                    )
                    .truncate(),
                );
            }
        }
        if let Some(err) = &scan.last_error {
            widgets::notice(ui, &format!("Last scan error: {err}"), StatusKind::Warn);
        }

        ui.add_space(2.0);
        ui.horizontal(|ui| {
            ui.add_sized(
                [150.0, 18.0],
                egui::Label::new(RichText::new("Watcher").color(ui.visuals().weak_text_color())),
            );
            if watcher.running {
                widgets::status_badge(
                    ui,
                    &format!("Watching {} folder(s)", watcher.watched_dirs),
                    StatusKind::Ok,
                );
            } else if app.last_live.library.directories.iter().any(|d| d.enabled) {
                widgets::status_badge(ui, "Not watching", StatusKind::Warn);
            } else {
                widgets::status_badge(ui, "No folders configured", StatusKind::Neutral);
            }
            if let Some(ts) = watcher.last_event_ms {
                ui.label(
                    RichText::new(format!("last event {}", format_relative(ts)))
                        .size(12.0)
                        .color(ui.visuals().weak_text_color()),
                );
            }
        });
        if let Some(err) = &watcher.error {
            widgets::notice(ui, &format!("Watcher: {err}"), StatusKind::Warn);
        }

        ui.add_space(6.0);
        ui.horizontal(|ui| {
            if ui
                .button("⟳ Reindex library")
                .on_hover_text("Reconcile every enabled media directory with the database")
                .clicked()
            {
                let _ = app.cmd_tx.send(Command::Reindex { directory: None });
                app.toast = Some(widgets::Toast::ok("Full library reindex requested"));
            }
            if ui.button("Manage folders").clicked() {
                app.page = Page::Folders;
            }
        });
    });
}

fn network_card(
    ui: &mut egui::Ui,
    app: &mut DesktopApp,
    network: &crate::network::interfaces::NetworkSnapshot,
) {
    widgets::card(ui, "Network", |ui| {
        widgets::kv(ui, "Hostname", if network.hostname.is_empty() { "—" } else { &network.hostname });
        widgets::kv(
            ui,
            "Selected interface",
            network.selected_name.as_deref().unwrap_or("none"),
        );
        widgets::kv(
            ui,
            "IPv4 address",
            network
                .selected_ipv4
                .map(|ip| ip.to_string())
                .unwrap_or_else(|| "none".into()),
        );
        widgets::kv(
            ui,
            "IPv6 address",
            network
                .selected_ipv6
                .map(|ip| ip.to_string())
                .unwrap_or_else(|| "none".into()),
        );
        widgets::kv(
            ui,
            "Default gateway",
            network
                .default_gateway
                .map(|ip| ip.to_string())
                .unwrap_or_else(|| "none".into()),
        );
        widgets::kv(
            ui,
            "Subnet",
            subnet_label(network).unwrap_or_else(|| "—".into()),
        );
        widgets::kv(ui, "Adapters", network.interfaces.len().to_string());
        if let Some(err) = &network.error {
            widgets::notice(ui, &format!("Interface enumeration: {err}"), StatusKind::Error);
        }
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            if ui
                .button("⟳ Refresh network")
                .on_hover_text("Re-enumerate interfaces, refresh diagnostics and follow address changes")
                .clicked()
            {
                let _ = app.cmd_tx.send(Command::RefreshNetwork);
                app.toast = Some(widgets::Toast::ok("Refreshing network interfaces…"));
            }
            if ui.button("Network settings").clicked() {
                app.page = Page::Network;
            }
        });
    });
}

fn discovery_card(
    ui: &mut egui::Ui,
    app: &mut DesktopApp,
    devices: &crate::discovery::device_registry::DeviceRegistry,
    playback: &crate::streaming::controller::PlaybackState,
    live: &crate::core::config::AppConfig,
) {
    widgets::card(ui, "Discovery & Renderers", |ui| {
        widgets::kv(
            ui,
            "Online devices",
            format!("{} of {} known", devices.online_count(), devices.len()),
        );
        widgets::kv(
            ui,
            "Online renderers",
            devices.renderer_count().to_string(),
        );
        ui.horizontal(|ui| {
            ui.add_sized(
                [150.0, 18.0],
                egui::Label::new(
                    RichText::new("Selected renderer").color(ui.visuals().weak_text_color()),
                ),
            );
            if playback.has_renderer() {
                ui.label(RichText::new(&playback.renderer_name).strong());
            } else {
                ui.label("None");
            }
        });
        widgets::kv(
            ui,
            "Discovery",
            if live.discovery.enabled {
                format!(
                    "Every {}s, {}s timeout, offline after {}s",
                    live.discovery.interval_seconds,
                    live.discovery.timeout_seconds,
                    live.discovery.offline_after_seconds
                )
            } else {
                "Disabled in settings".to_string()
            },
        );
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            if ui
                .button("⟳ Refresh discovery")
                .on_hover_text("Send an SSDP M-SEARCH burst immediately")
                .clicked()
            {
                let _ = app.cmd_tx.send(Command::RefreshDiscovery);
                app.toast = Some(widgets::Toast::ok("Discovery refresh requested"));
            }
            if ui.button("View devices").clicked() {
                app.page = Page::Devices;
            }
            if ui.button("Streaming").clicked() {
                app.page = Page::Streaming;
            }
        });
    });
}

fn playback_card(
    ui: &mut egui::Ui,
    app: &mut DesktopApp,
    playback: &crate::streaming::controller::PlaybackState,
    server: &crate::core::state::ServerStatus,
) {
    widgets::card(ui, "Playback", |ui| {
        if !playback.has_renderer() {
            widgets::hint(
                ui,
                "No renderer selected. Discover a DLNA renderer (TV, speaker, media player) on the Devices page, then select it in Streaming to control it remotely.",
            );
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                if ui.button("Choose a renderer").clicked() {
                    app.page = Page::Streaming;
                }
                if ui.button("View devices").clicked() {
                    app.page = Page::Devices;
                }
            });
            return;
        }

        widgets::kv(ui, "Renderer", &playback.renderer_name);
        ui.horizontal(|ui| {
            ui.add_sized(
                [150.0, 18.0],
                egui::Label::new(
                    RichText::new("State").color(ui.visuals().weak_text_color()),
                ),
            );
            let kind = if !playback.connected {
                StatusKind::Error
            } else if playback.is_playing() {
                StatusKind::Ok
            } else if playback.is_paused() {
                StatusKind::Warn
            } else {
                StatusKind::Neutral
            };
            let label = if playback.connected {
                playback.state_label().to_string()
            } else {
                format!("{} (offline)", playback.state_label())
            };
            widgets::status_badge(ui, &label, kind);
        });
        widgets::kv(
            ui,
            "Position",
            format!(
                "{} / {}",
                format_duration_ms(playback.position_ms),
                if playback.duration_ms > 0 {
                    format_duration_ms(playback.duration_ms)
                } else {
                    "—".into()
                }
            ),
        );
        if playback.duration_ms > 0 {
            let frac = (playback.position_ms as f32 / playback.duration_ms as f32).clamp(0.0, 1.0);
            ui.add(
                egui::ProgressBar::new(frac)
                    .desired_width(ui.available_width())
                    .show_percentage(),
            );
        }
        widgets::kv(
            ui,
            "Media",
            if playback.media_title.is_empty() {
                "—".to_string()
            } else {
                playback.media_title.clone()
            },
        );
        if let Some(err) = &playback.last_error {
            ui.add_space(2.0);
            widgets::notice(ui, err, StatusKind::Warn);
        }

        ui.add_space(6.0);
        let caps = playback.capabilities;
        let usable = playback.connected && server.running;
        ui.horizontal(|ui| {
            if caps.transport_control {
                if ui
                    .add_enabled(usable, egui::Button::new("▶ Play"))
                    .clicked()
                {
                    let _ = app.cmd_tx.send(Command::Transport(TransportAction::Play));
                }
            }
            if caps.pause {
                if ui
                    .add_enabled(usable, egui::Button::new("⏸ Pause"))
                    .clicked()
                {
                    let _ = app.cmd_tx.send(Command::Transport(TransportAction::Pause));
                }
            }
            if caps.transport_control {
                if ui
                    .add_enabled(usable, egui::Button::new("⏹ Stop"))
                    .clicked()
                {
                    let _ = app.cmd_tx.send(Command::Transport(TransportAction::Stop));
                }
            }
            if ui.button("Full controls").clicked() {
                app.page = Page::Streaming;
            }
        });
        if !server.running {
            widgets::hint(
                ui,
                "The media server is stopped; renderers cannot fetch media until it is started.",
            );
        }
    });
}

fn sessions_card(
    ui: &mut egui::Ui,
    app: &mut DesktopApp,
    sessions: &[crate::streaming::session::SessionInfo],
    total_sessions: u64,
    completed_bytes: u64,
    live: &crate::core::config::AppConfig,
) {
    widgets::card(ui, "Streaming Sessions", |ui| {
        widgets::kv(
            ui,
            "Active sessions",
            format!("{} / {} max", sessions.len(), live.streaming.max_sessions),
        );
        widgets::kv(ui, "Transfers started", total_sessions.to_string());
        widgets::kv(ui, "Completed bytes", format_bytes(completed_bytes));
        ui.add_space(4.0);
        if sessions.is_empty() {
            widgets::hint(ui, "No active streams. Requests appear here while a player is fetching media.");
        } else {
            for session in sessions.iter().take(6) {
                ui.horizontal(|ui| {
                    let kind = if session.transcoded { "transcode" } else { "direct" };
                    widgets::status_badge(ui, kind, if session.transcoded { StatusKind::Info } else { StatusKind::Neutral });
                    ui.add(
                        egui::Label::new(RichText::new(&session.title).strong()).truncate(),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            RichText::new(format!(
                                "{} / {}",
                                format_bytes(session.bytes_sent),
                                if session.total_bytes > 0 {
                                    format_bytes(session.total_bytes)
                                } else {
                                    "?".into()
                                }
                            ))
                            .size(12.0)
                            .color(ui.visuals().weak_text_color()),
                        );
                    });
                });
                match session.progress() {
                    Some(p) => {
                        ui.add(
                            egui::ProgressBar::new(p)
                                .desired_width(ui.available_width())
                                .desired_height(6.0),
                        );
                    }
                    None => {
                        ui.label(
                            RichText::new(format!("from {}", session.remote_addr))
                                .size(11.5)
                                .color(ui.visuals().weak_text_color()),
                        );
                    }
                }
            }
            if sessions.len() > 6 {
                widgets::hint(ui, &format!("… and {} more active session(s)", sessions.len() - 6));
            }
        }
        ui.add_space(6.0);
        if ui.button("Streaming controls").clicked() {
            app.page = Page::Streaming;
        }
    });
}

fn diagnostics_card(
    ui: &mut egui::Ui,
    app: &mut DesktopApp,
    diagnostics: &crate::network::connectivity::DiagnosticsReport,
    server: &crate::core::state::ServerStatus,
    requests: u64,
    inflight: u64,
    bytes_out: u64,
) {
    widgets::card(ui, "Diagnostics", |ui| {
        widgets::kv(
            ui,
            "Last run",
            diagnostics
                .last_run_ms
                .map(format_relative)
                .unwrap_or_else(|| "not run yet".into()),
        );
        let mut ok = 0;
        let mut warn = 0;
        let mut err = 0;
        for entry in &diagnostics.entries {
            match entry.status {
                DiagnosticStatus::Ok => ok += 1,
                DiagnosticStatus::Warn => warn += 1,
                DiagnosticStatus::Error => err += 1,
                DiagnosticStatus::Info => {}
            }
        }
        widgets::kv(
            ui,
            "Checks",
            format!("{ok} ok · {warn} warning(s) · {err} error(s)"),
        );
        widgets::kv(
            ui,
            "HTTP traffic",
            format!("{requests} requests · {} sent", format_bytes(bytes_out)),
        );
        widgets::kv(
            ui,
            "In-flight requests",
            format!("{inflight} (server {})", if server.running { "running" } else { "stopped" }),
        );
        if !diagnostics.entries.is_empty() {
            ui.add_space(4.0);
            let mut shown = 0;
            for entry in &diagnostics.entries {
                let (kind, important) = match entry.status {
                    DiagnosticStatus::Error => (StatusKind::Error, true),
                    DiagnosticStatus::Warn => (StatusKind::Warn, true),
                    _ => (StatusKind::Ok, false),
                };
                if !important {
                    continue;
                }
                shown += 1;
                if shown > 4 {
                    break;
                }
                ui.horizontal_wrapped(|ui| {
                    widgets::status_badge(ui, entry.status.label(), kind);
                    ui.label(RichText::new(&entry.name).strong());
                });
                ui.add(
                    egui::Label::new(
                        RichText::new(&entry.detail)
                            .size(12.0)
                            .color(ui.visuals().weak_text_color()),
                    )
                    .wrap_mode(egui::TextWrapMode::Wrap),
                );
            }
            if shown == 0 {
                widgets::hint(ui, "All diagnostic checks passed.");
            }
        }
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            if ui.button("Run diagnostics").clicked() {
                let _ = app.cmd_tx.send(Command::RunDiagnostics);
                app.toast = Some(widgets::Toast::ok("Running diagnostics…"));
            }
            if ui.button("Logs & diagnostics").clicked() {
                app.page = Page::Logs;
            }
        });
    });
}

fn logs_card(ui: &mut egui::Ui, app: &mut DesktopApp, recent: &[UiLogLine]) {
    widgets::card(ui, "Recent Activity", |ui| {
        if recent.is_empty() {
            widgets::hint(ui, "No log lines yet.");
        } else {
            for line in recent {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(crate::utils::time::format_local_short(line.timestamp_ms))
                            .monospace()
                            .size(11.5)
                            .color(ui.visuals().weak_text_color()),
                    );
                    ui.label(
                        RichText::new(format!("{:<5}", line.level.label()))
                            .monospace()
                            .size(11.5)
                            .color(widgets::level_color(ui.visuals().dark_mode, line.level)),
                    );
                    ui.add(
                        egui::Label::new(RichText::new(&line.message).size(12.0)).truncate(),
                    );
                });
            }
        }
        ui.add_space(6.0);
        if ui.button("Open logs & diagnostics").clicked() {
            app.page = Page::Logs;
        }
    });
}
