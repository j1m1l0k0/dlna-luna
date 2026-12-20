//! Settings page: server identity and ports, logging, appearance and
//! configuration file actions.

use std::sync::atomic::Ordering;

use eframe::egui::{self, RichText};
use uuid::Uuid;

use crate::core::state::format_base_url;
use crate::gui::widgets::{self, StatusKind, Toast};
use crate::gui::{DesktopApp, Page};
use crate::network::interfaces::resolve_bind_ip;

const LOG_LEVELS: [&str; 5] = ["trace", "debug", "info", "warn", "error"];

pub fn show(ui: &mut egui::Ui, app: &mut DesktopApp) {
    let snapshot = app.shared.network.read().clone();
    let live_server = app.shared.server_snapshot();
    let live = app.last_live.clone();

    egui::ScrollArea::vertical()
        .id_salt("settings-scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.heading("Settings");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let dirty = app.draft != app.last_live;
                    if ui
                        .add_enabled(dirty, egui::Button::new("Revert"))
                        .on_hover_text("Discard all unapplied changes")
                        .clicked()
                    {
                        app.revert_draft();
                    }
                    if ui
                        .add_enabled(dirty, egui::Button::new(RichText::new("Apply changes").strong()))
                        .on_hover_text("Validate and apply the draft configuration")
                        .clicked()
                    {
                        app.apply_draft();
                    }
                    if ui
                        .button("Validate")
                        .on_hover_text("Check the draft configuration without saving")
                        .clicked()
                    {
                        app.toggle_validate();
                    }
                    if dirty {
                        widgets::status_badge(ui, "Unapplied changes", StatusKind::Warn);
                    } else {
                        widgets::status_badge(ui, "In sync with config.toml", StatusKind::Ok);
                    }
                });
            });
            widgets::hint(
                ui,
                "Changes made anywhere in the app are kept as a draft until you click Apply. Applying validates the whole configuration, writes config.toml and reconfigures the running services.",
            );
            ui.add_space(6.0);

            ui.columns(2, |cols| {
                server_card(&mut cols[0], app, &snapshot, &live_server);
                logging_card(&mut cols[1], app, &live);
            });
            ui.add_space(6.0);
            ui.columns(2, |cols| {
                appearance_card(&mut cols[0], app);
                files_card(&mut cols[1], app, &live);
            });
            ui.add_space(6.0);
            about_card(ui);
        });
}

fn server_card(
    ui: &mut egui::Ui,
    app: &mut DesktopApp,
    snapshot: &crate::network::interfaces::NetworkSnapshot,
    live_server: &crate::core::state::ServerStatus,
) {
    widgets::card(ui, "Media Server Identity & Ports", |ui| {
        ui.checkbox(
            &mut app.draft.server.enabled,
            "Run the media server (HTTP + SSDP advertising)",
        );
        widgets::hint(
            ui,
            "When unchecked the server is stopped and renderers cannot reach this app. Discovery and the control point keep working.",
        );
        ui.add_space(4.0);

        egui::Grid::new("server-identity-grid")
            .num_columns(2)
            .spacing([12.0, 6.0])
            .show(ui, |ui| {
                ui.label("Friendly name");
                ui.add(
                    egui::TextEdit::singleline(&mut app.draft.server.friendly_name)
                        .desired_width(300.0)
                        .hint_text("Name shown on TVs and players"),
                );
                ui.end_row();

                ui.label("HTTP port");
                ui.add(
                    egui::DragValue::new(&mut app.draft.server.http_port)
                        .range(1..=65535)
                        .speed(1),
                )
                .on_hover_text("TCP port used for device descriptions, SOAP control and media streaming");
                ui.end_row();

                ui.label("Max connections");
                ui.add(
                    egui::DragValue::new(&mut app.draft.server.max_connections)
                        .range(1..=200)
                        .speed(1),
                )
                .on_hover_text("Concurrent HTTP connections accepted before new requests receive 503");
                ui.end_row();

                ui.label("Model name");
                ui.add(
                    egui::TextEdit::singleline(&mut app.draft.server.model_name)
                        .desired_width(300.0),
                );
                ui.end_row();

                ui.label("Manufacturer");
                ui.add(
                    egui::TextEdit::singleline(&mut app.draft.server.manufacturer)
                        .desired_width(300.0),
                );
                ui.end_row();
            });

        ui.add_space(6.0);
        ui.label(RichText::new("Device UUID").strong());
        ui.horizontal(|ui| {
            ui.add(
                egui::TextEdit::singleline(&mut app.draft.server.uuid)
                    .desired_width(320.0)
                    .font(egui::TextStyle::Monospace),
            );
            if ui
                .button("Generate new")
                .on_hover_text("Changing the UUID makes renderers treat this as a new device")
                .clicked()
            {
                app.draft.server.uuid = Uuid::new_v4().to_string();
                app.toast = Some(Toast::ok(
                    "New UUID generated — click Apply to save (the server will restart)",
                ));
            }
            widgets::copy_button(ui, &app.draft.server.uuid);
        });
        widgets::hint(
            ui,
            "The UUID identifies this server to UPnP devices. Keep it stable so players remember the server and its bookmarks.",
        );

        ui.add_space(6.0);
        let bind = resolve_bind_ip(&app.draft.network, snapshot);
        let advertise = if !bind.is_unspecified() {
            Some(bind)
        } else {
            snapshot.advertise_ip()
        };
        let endpoint = advertise
            .map(|ip| format_base_url(ip, app.draft.server.http_port))
            .unwrap_or_else(|| "(no local address detected)".into());
        widgets::kv_mono(ui, "Draft endpoint", endpoint);
        if live_server.running {
            widgets::kv_mono(
                ui,
                "Running endpoint",
                live_server.endpoint().unwrap_or_else(|| "—".into()),
            );
        }
        if app.draft.server != app.last_live.server {
            ui.add_space(2.0);
            widgets::notice(
                ui,
                "Server settings changed — click Apply to save. Identity or port changes restart the HTTP and SSDP services.",
                StatusKind::Info,
            );
        }
    });
}

fn logging_card(ui: &mut egui::Ui, app: &mut DesktopApp, live: &crate::core::config::AppConfig) {
    widgets::card(ui, "Logging", |ui| {
        ui.horizontal(|ui| {
            ui.label("Log level:");
            let current = app.draft.logging.level.clone();
            egui::ComboBox::from_id_salt("log-level-combo")
                .selected_text(if current.is_empty() {
                    "info".to_string()
                } else {
                    current.clone()
                })
                .width(120.0)
                .show_ui(ui, |ui| {
                    for level in LOG_LEVELS {
                        ui.selectable_value(
                            &mut app.draft.logging.level,
                            level.to_string(),
                            level,
                        );
                    }
                });
            ui.label(
                RichText::new(format!("active: {}", live.logging.level))
                    .size(12.0)
                    .color(ui.visuals().weak_text_color()),
            );
        });
        widgets::hint(
            ui,
            "The log level is applied immediately when you click Apply. Use debug or trace while troubleshooting discovery or streaming, then return to info.",
        );
        ui.add_space(6.0);

        ui.checkbox(
            &mut app.draft.logging.file_enabled,
            "Write daily rolling log files to the log directory",
        );
        widgets::hint(
            ui,
            "Log files rotate daily and the 14 most recent files are kept. Changing this option takes effect the next time the application starts.",
        );
        ui.add_space(6.0);

        egui::Grid::new("logging-settings-grid")
            .num_columns(2)
            .spacing([12.0, 6.0])
            .show(ui, |ui| {
                ui.label("In-app log buffer");
                ui.add(
                    egui::DragValue::new(&mut app.draft.logging.ui_lines)
                        .range(100..=20_000)
                        .speed(100)
                        .suffix(" lines"),
                )
                .on_hover_text("Number of recent log lines kept in memory for the Logs page");
                ui.end_row();
            });

        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.label("Quick log level:");
            let live_level = live.logging.level.clone();
            for level in LOG_LEVELS {
                let selected = live_level == level;
                if ui
                    .selectable_label(selected, level)
                    .on_hover_text("Apply this log level immediately (also saved to config.toml)")
                    .clicked()
                    && !selected
                {
                    let _ = app
                        .cmd_tx
                        .send(crate::core::events::Command::SetLogLevel(level.to_string()));
                    app.draft.logging.level = level.to_string();
                    app.toast = Some(Toast::ok(format!("Log level set to {level}")));
                }
            }
        });
        if app.draft.logging != app.last_live.logging {
            ui.add_space(2.0);
            widgets::notice(
                ui,
                "Logging settings changed — click Apply to save.",
                StatusKind::Info,
            );
        }
    });
}

fn appearance_card(ui: &mut egui::Ui, app: &mut DesktopApp) {
    widgets::card(ui, "Appearance", |ui| {
        ui.checkbox(&mut app.draft.ui.dark_mode, "Dark theme");
        widgets::hint(
            ui,
            "The theme is part of the configuration and changes when you click Apply.",
        );
        ui.add_space(6.0);

        ui.horizontal(|ui| {
            ui.label("Start page:");
            let mut start = Page::from_config_name(&app.draft.ui.start_page);
            egui::ComboBox::from_id_salt("start-page-combo")
                .selected_text(start.label())
                .width(180.0)
                .show_ui(ui, |ui| {
                    for page in Page::ALL {
                        ui.selectable_value(&mut start, page, page.label());
                    }
                });
            if start.label() != app.draft.ui.start_page {
                app.draft.ui.start_page = start.label().to_string();
            }
        });
        widgets::hint(
            ui,
            "The start page is selected when the application launches.",
        );

        ui.add_space(6.0);
        let active_theme = if app.last_live.ui.dark_mode { "dark" } else { "light" };
        widgets::kv(ui, "Active theme", active_theme);
        if app.draft.ui != app.last_live.ui {
            ui.add_space(2.0);
            widgets::notice(
                ui,
                "Appearance changed — click Apply to save and switch the theme.",
                StatusKind::Info,
            );
        }
    });
}

fn files_card(
    ui: &mut egui::Ui,
    app: &mut DesktopApp,
    live: &crate::core::config::AppConfig,
) {
    widgets::card(ui, "Configuration & Data Files", |ui| {
        path_row(ui, "Config file", &app.shared.paths.config_path.display().to_string());
        path_row(ui, "Data directory", &app.shared.paths.data_dir.display().to_string());
        path_row(ui, "Log directory", &app.shared.paths.log_dir.display().to_string());
        path_row(ui, "Database", &app.shared.paths.database_path.display().to_string());
        ui.add_space(4.0);
        widgets::hint(
            ui,
            "config.toml is plain TOML and can also be edited by hand while the application is closed. Invalid files are backed up and replaced with defaults on startup.",
        );
        ui.add_space(6.0);

        ui.horizontal_wrapped(|ui| {
            if ui
                .button("Validate draft")
                .on_hover_text("Check the draft configuration and list errors and warnings")
                .clicked()
            {
                app.toggle_validate();
            }
            if ui
                .add_enabled(app.draft != app.last_live, egui::Button::new("Apply changes"))
                .clicked()
            {
                app.apply_draft();
            }
            if ui
                .add_enabled(app.draft != app.last_live, egui::Button::new("Revert"))
                .clicked()
            {
                app.revert_draft();
            }
            if ui.button("Open data folder").clicked() {
                if let Err(err) = widgets::open_folder(&app.shared.paths.data_dir) {
                    app.toast = Some(Toast::error(format!("Cannot open folder: {err}")));
                }
            }
        });

        ui.add_space(6.0);
        ui.separator();
        ui.label(RichText::new("Runtime snapshot").strong());
        widgets::kv(
            ui,
            "Applied config",
            format!(
                "{} · {} · {} item(s) in library",
                live.server.friendly_name,
                if live.server.enabled { "server enabled" } else { "server disabled" },
                app.shared.media_snapshot().items.len()
            ),
        );
        widgets::kv(
            ui,
            "HTTP requests",
            format!(
                "{} served · {} bytes sent",
                app.shared.http.requests.load(Ordering::Relaxed),
                crate::utils::validation::format_bytes(
                    app.shared.http.bytes_out.load(Ordering::Relaxed)
                )
            ),
        );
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

fn about_card(ui: &mut egui::Ui) {
    widgets::card(ui, "About", |ui| {
        widgets::kv(
            ui,
            "Application",
            format!("{} {}", crate::PRODUCT_NAME, crate::VERSION),
        );
        ui.label(
            RichText::new(
                "A UPnP/DLNA media server, SSDP discovery engine and DLNA control point in one desktop application. \
                 Media is streamed directly from disk with HTTP Range support; FFmpeg transcoding and FFprobe metadata are optional.",
            )
            .size(12.5),
        );
        ui.add_space(4.0);
        widgets::hint(
            ui,
            "Security: media URLs only resolve indexed database IDs under configured roots, device descriptions are only fetched from the LAN IP that announced them, and XML input is size-limited with DTDs rejected.",
        );
    });
}
