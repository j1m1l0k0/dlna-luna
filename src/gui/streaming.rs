//! Streaming page: renderer selection, capability-gated remote control,
//! active sessions and streaming/transcoding settings.

use eframe::egui::{self, RichText};

use crate::core::events::{Command, TransportAction};
use crate::core::state::ServerStatus;
use crate::discovery::device_registry::DeviceRegistry;
use crate::gui::widgets::{self, ellipsize, StatusKind, Toast};
use crate::gui::{DesktopApp, Page};
use crate::streaming::controller::PlaybackState;
use crate::streaming::session::SessionInfo;
use crate::streaming::transcoder::ffmpeg_available;
use crate::utils::time::format_relative;
use crate::utils::validation::{command_exists, format_bytes, format_duration_ms};

pub fn show(ui: &mut egui::Ui, app: &mut DesktopApp) {
    let playback = app.shared.playback.read().clone();
    let devices = app.shared.devices.read().clone();
    let server = app.shared.server_snapshot();
    let (sessions, total_sessions, completed_bytes, max_sessions_live) = {
        let reg = app.shared.sessions.read();
        let live = app.last_live.streaming.max_sessions;
        (reg.snapshot(), reg.total_sessions, reg.total_bytes, live)
    };

    sync_local_controls(app, &playback);

    egui::ScrollArea::vertical()
        .id_salt("streaming-scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.heading("Streaming & Remote Control");
            ui.add_space(4.0);

            ui.columns(2, |cols| {
                renderer_card(&mut cols[0], app, &playback, &devices, &server);
                remote_card(&mut cols[1], app, &playback, &server);
            });
            ui.add_space(6.0);

            sessions_card(
                ui,
                &sessions,
                total_sessions,
                completed_bytes,
                max_sessions_live,
                &server,
            );
            ui.add_space(6.0);

            ui.columns(2, |cols| {
                streaming_settings_card(&mut cols[0], app);
                tools_card(&mut cols[1], app);
            });
        });
}

fn sync_local_controls(app: &mut DesktopApp, playback: &PlaybackState) {
    if !app.seek_dirty {
        if playback.position_ms != app.seek_synced_pos_ms {
            app.seek_seconds = playback.position_ms as f64 / 1000.0;
            app.seek_synced_pos_ms = playback.position_ms;
        }
        let duration_s = playback.duration_ms as f64 / 1000.0;
        if duration_s > 0.0 {
            app.seek_seconds = app.seek_seconds.clamp(0.0, duration_s);
        }
    }
    if !app.volume_dirty && playback.volume != app.volume_synced {
        app.volume_value = playback.volume.unwrap_or(0).min(100);
        app.volume_synced = playback.volume;
    }
}

fn renderer_card(
    ui: &mut egui::Ui,
    app: &mut DesktopApp,
    playback: &PlaybackState,
    devices: &DeviceRegistry,
    server: &ServerStatus,
) {
    widgets::card(ui, "Renderer", |ui| {
        // Online renderers, plus the selected one even if it went offline.
        let mut renderers: Vec<(String, String, bool)> = devices
            .online_renderers()
            .into_iter()
            .map(|d| {
                (
                    d.udn.clone(),
                    format!("{} — {}", d.display_name(), d.address),
                    true,
                )
            })
            .collect();
        if let Some(selected) = playback.renderer_udn.as_deref() {
            if !renderers.iter().any(|(udn, _, _)| udn == selected) {
                renderers.push((
                    selected.to_string(),
                    format!("{} (offline)", playback.renderer_name),
                    false,
                ));
            }
        }

        let mut selection: Option<Option<String>> = None;
        ui.horizontal(|ui| {
            ui.label("Active renderer:");
            let selected_text = if playback.has_renderer() {
                playback.renderer_name.clone()
            } else {
                "No renderer selected".to_string()
            };
            egui::ComboBox::from_id_salt("renderer-selector")
                .selected_text(ellipsize(&selected_text, 38))
                .width(320.0)
                .show_ui(ui, |ui| {
                    if ui
                        .selectable_label(!playback.has_renderer(), "None (clear selection)")
                        .clicked()
                    {
                        selection = Some(None);
                    }
                    for (udn, label, online) in &renderers {
                        let is_selected = playback.renderer_udn.as_deref() == Some(udn.as_str());
                        let text = if *online {
                            label.clone()
                        } else {
                            label.clone()
                        };
                        if ui.selectable_label(is_selected, text).clicked() && !is_selected {
                            selection = Some(Some(udn.clone()));
                        }
                    }
                });
        });
        if let Some(choice) = selection {
            match &choice {
                Some(udn) => {
                    let name = renderers
                        .iter()
                        .find(|(u, _, _)| u == udn)
                        .map(|(_, label, _)| label.clone())
                        .unwrap_or_else(|| udn.clone());
                    let _ = app
                        .cmd_tx
                        .send(Command::SelectRenderer(Some(udn.clone())));
                    app.toast = Some(Toast::ok(format!("Renderer selected: {name}")));
                }
                None => {
                    let _ = app.cmd_tx.send(Command::SelectRenderer(None));
                    app.toast = Some(Toast::ok("Renderer selection cleared"));
                }
            }
        }
        if renderers.is_empty() {
            ui.add_space(2.0);
            widgets::hint(
                ui,
                "No online renderers discovered yet. Power on a DLNA/UPnP renderer on the same network, allow UDP 1900 through the firewall, and use Refresh discovery on the Devices page.",
            );
        }
        ui.add_space(4.0);

        if !playback.has_renderer() {
            widgets::hint(
                ui,
                "Select a renderer above to see its transport state and enable remote control.",
            );
            ui.add_space(4.0);
            if ui.button("Open Devices").clicked() {
                app.page = Page::Devices;
            }
            return;
        }

        ui.horizontal_wrapped(|ui| {
            if playback.connected {
                widgets::status_badge(ui, "Connected", StatusKind::Ok);
            } else {
                widgets::status_badge(ui, "Offline", StatusKind::Error);
            }
            let state_kind = if !playback.connected {
                StatusKind::Error
            } else if playback.is_playing() {
                StatusKind::Ok
            } else if playback.is_paused() {
                StatusKind::Warn
            } else {
                StatusKind::Neutral
            };
            widgets::status_badge(ui, playback.state_label(), state_kind);
            if !playback.transport_status.is_empty() {
                widgets::status_badge(
                    ui,
                    &format!("Status: {}", playback.transport_status),
                    StatusKind::Neutral,
                );
            }
        });
        widgets::kv(ui, "Renderer", &playback.renderer_name);
        widgets::kv(
            ui,
            "Last updated",
            if playback.last_updated_ms > 0 {
                format_relative(playback.last_updated_ms)
            } else {
                "never".into()
            },
        );
        widgets::kv(
            ui,
            "Media",
            if playback.media_title.is_empty() {
                "—".to_string()
            } else {
                playback.media_title.clone()
            },
        );
        if !playback.media_url.is_empty() {
            ui.horizontal(|ui| {
                ui.add_sized(
                    [150.0, 18.0],
                    egui::Label::new(
                        RichText::new("Media URL").color(ui.visuals().weak_text_color()),
                    ),
                );
                ui.add(
                    egui::Label::new(RichText::new(ellipsize(&playback.media_url, 46)).monospace().size(11.5))
                        .truncate(),
                )
                .on_hover_text(&playback.media_url);
                widgets::copy_button(ui, &playback.media_url);
            });
        }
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
        if let Some(err) = &playback.last_error {
            ui.add_space(4.0);
            widgets::notice(ui, err, StatusKind::Warn);
        }
        if !server.running {
            ui.add_space(4.0);
            widgets::notice(
                ui,
                "The media server is stopped. Renderers cannot fetch media until it is started.",
                StatusKind::Warn,
            );
        }
        ui.add_space(4.0);
        if ui.button("Open Devices").clicked() {
            app.page = Page::Devices;
        }
    });
}

fn remote_card(
    ui: &mut egui::Ui,
    app: &mut DesktopApp,
    playback: &PlaybackState,
    _server: &ServerStatus,
) {
    widgets::card(ui, "Remote Control", |ui| {
        if !playback.has_renderer() {
            widgets::hint(
                ui,
                "Remote controls appear here once a renderer is selected. Only the controls supported by the device are shown.",
            );
            return;
        }
        let caps = playback.capabilities;
        let usable = playback.connected;
        let offline_hint = "The renderer is offline";

        // --- Transport ---
        ui.label(RichText::new("Transport").strong());
        let can_play = caps.transport_control && playback.supports_action("Play");
        let can_pause = caps.pause && playback.supports_action("Pause");
        let can_stop = caps.transport_control && playback.supports_action("Stop");
        if caps.transport_control || caps.pause {
            ui.horizontal(|ui| {
                if caps.transport_control {
                    if ui
                        .add_enabled(usable && can_play, egui::Button::new("▶ Play"))
                        .on_hover_text("Send AVTransport Play")
                        .on_disabled_hover_text(if usable {
                            "The renderer does not accept Play in its current state"
                        } else {
                            offline_hint
                        })
                        .clicked()
                    {
                        let _ = app.cmd_tx.send(Command::Transport(TransportAction::Play));
                    }
                }
                if caps.pause {
                    if ui
                        .add_enabled(usable && can_pause, egui::Button::new("⏸ Pause"))
                        .on_hover_text("Send AVTransport Pause (falls back to Stop on renderers without Pause)")
                        .on_disabled_hover_text(if usable {
                            "The renderer does not accept Pause in its current state"
                        } else {
                            offline_hint
                        })
                        .clicked()
                    {
                        let _ = app.cmd_tx.send(Command::Transport(TransportAction::Pause));
                    }
                }
                if caps.transport_control {
                    if ui
                        .add_enabled(usable && can_stop, egui::Button::new("⏹ Stop"))
                        .on_hover_text("Send AVTransport Stop")
                        .on_disabled_hover_text(if usable {
                            "The renderer does not accept Stop in its current state"
                        } else {
                            offline_hint
                        })
                        .clicked()
                    {
                        let _ = app.cmd_tx.send(Command::Transport(TransportAction::Stop));
                    }
                }
            });
            if playback.transport_actions.is_some() && !(can_play && can_pause && can_stop) {
                widgets::hint(
                    ui,
                    "The renderer reports limited transport actions in its current state; unavailable buttons are disabled.",
                );
            }
        } else {
            widgets::hint(ui, "This renderer does not advertise AVTransport transport controls.");
        }
        if let Some(position) = playback.resume_position_ms {
            widgets::hint(
                ui,
                &format!(
                    "Pause was emulated by stopping; Play resumes at {}.",
                    format_duration_ms(position)
                ),
            );
        }

        // --- Seek / position ---
        ui.add_space(6.0);
        ui.label(RichText::new("Position").strong());
        let duration_s = (playback.duration_ms.max(playback.position_ms) as f64 / 1000.0).max(0.0);
        if caps.seek && playback.duration_ms > 0 {
            ui.horizontal(|ui| {
                let max = duration_s.max(0.001);
                let slider = egui::Slider::new(&mut app.seek_seconds, 0.0..=max)
                    .show_value(false);
                let resp = ui.add_enabled(usable, slider);
                if resp.changed() {
                    app.seek_dirty = true;
                }
                ui.label(
                    RichText::new(format!(
                        "{} / {}",
                        format_duration_ms((app.seek_seconds.max(0.0) * 1000.0) as u64),
                        format_duration_ms(playback.duration_ms)
                    ))
                    .monospace()
                    .size(12.0),
                );
            });
            ui.horizontal(|ui| {
                if ui
                    .add_enabled(usable, egui::Button::new("Seek"))
                    .on_hover_text("Seek to the slider position (AVTransport Seek, REL_TIME)")
                    .on_disabled_hover_text(offline_hint)
                    .clicked()
                {
                    let target = app.seek_seconds.max(0.0);
                    let _ = app.cmd_tx.send(Command::Seek(target));
                    app.seek_dirty = false;
                    app.toast = Some(Toast::ok(format!(
                        "Seek requested: {}",
                        format_duration_ms((target * 1000.0) as u64)
                    )));
                }
                widgets::hint(ui, "Drag the slider, then click Seek.");
            });
        } else {
            let frac = if playback.duration_ms > 0 {
                (playback.position_ms as f32 / playback.duration_ms as f32).clamp(0.0, 1.0)
            } else {
                0.0
            };
            ui.add(
                egui::ProgressBar::new(frac)
                    .desired_width(ui.available_width())
                    .show_percentage(),
            );
            if !caps.seek {
                widgets::hint(ui, "Seeking is not supported by this renderer.");
            } else if playback.duration_ms == 0 {
                widgets::hint(
                    ui,
                    "Seeking becomes available once the renderer reports the media duration.",
                );
            }
        }

        // --- Volume ---
        ui.add_space(6.0);
        ui.label(RichText::new("Audio").strong());
        if caps.volume {
            ui.horizontal(|ui| {
                ui.label("Volume:");
                let resp = ui.add_enabled(
                    usable,
                    egui::Slider::new(&mut app.volume_value, 0..=100).suffix("%"),
                );
                if resp.changed() {
                    app.volume_dirty = true;
                }
                if resp.drag_stopped() && usable {
                    let _ = app.cmd_tx.send(Command::SetVolume(app.volume_value));
                    app.volume_dirty = false;
                }
                let reported = playback
                    .volume
                    .map(|v| format!("reported {v}%"))
                    .unwrap_or_else(|| "reported —".into());
                widgets::hint(ui, &reported);
                if ui
                    .add_enabled(usable && app.volume_dirty, egui::Button::new("Set volume"))
                    .on_hover_text("Send RenderingControl SetVolume for the Master channel")
                    .on_disabled_hover_text(if !usable {
                        offline_hint
                    } else {
                        "Move the slider first"
                    })
                    .clicked()
                {
                    let _ = app.cmd_tx.send(Command::SetVolume(app.volume_value));
                    app.volume_dirty = false;
                }
            });
        } else {
            widgets::hint(ui, "This renderer does not support volume control (RenderingControl GetVolume/SetVolume).");
        }
        if caps.mute {
            let mut muted = playback.mute.unwrap_or(false);
            if ui
                .add_enabled(usable, egui::Checkbox::new(&mut muted, "Mute"))
                .on_disabled_hover_text(offline_hint)
                .changed()
            {
                let _ = app.cmd_tx.send(Command::SetMute(muted));
            }
            widgets::hint(
                ui,
                &match playback.mute {
                    Some(true) => "Renderer reports: muted".to_string(),
                    Some(false) => "Renderer reports: unmuted".to_string(),
                    None => "Mute state not reported yet".to_string(),
                },
            );
        } else {
            widgets::hint(ui, "This renderer does not support mute control.");
        }

        if !usable {
            ui.add_space(4.0);
            widgets::notice(
                ui,
                "The selected renderer is offline. Controls are disabled until it is rediscovered.",
                StatusKind::Warn,
            );
        }
    });
}

fn sessions_card(
    ui: &mut egui::Ui,
    sessions: &[SessionInfo],
    total_sessions: u64,
    completed_bytes: u64,
    max_sessions: usize,
    server: &ServerStatus,
) {
    widgets::card(ui, "Active Streaming Sessions", |ui| {
        ui.horizontal_wrapped(|ui| {
            widgets::status_badge(
                ui,
                &format!("{} active / {} max", sessions.len(), max_sessions),
                if sessions.is_empty() { StatusKind::Neutral } else { StatusKind::Ok },
            );
            widgets::status_badge(ui, &format!("{total_sessions} transfers started"), StatusKind::Neutral);
            widgets::status_badge(ui, &format!("{} completed", format_bytes(completed_bytes)), StatusKind::Neutral);
            if !server.running {
                widgets::status_badge(ui, "Server stopped", StatusKind::Warn);
            }
        });
        ui.add_space(4.0);
        if sessions.is_empty() {
            widgets::hint(
                ui,
                "No active streams. When a player fetches media (direct or transcoded) the transfer appears here with live progress.",
            );
            return;
        }

        ui.horizontal(|ui| {
            let headers = [
                ("#", 34.0),
                ("Title", 210.0),
                ("Remote", 130.0),
                ("Mode", 76.0),
                ("Range", 110.0),
                ("Progress", 170.0),
                ("Sent", 130.0),
                ("Elapsed", 64.0),
            ];
            for (label, width) in headers {
                ui.add_sized(
                    [width, 16.0],
                    egui::Label::new(
                        RichText::new(label)
                            .size(11.5)
                            .strong()
                            .color(ui.visuals().weak_text_color()),
                    ),
                );
            }
        });
        ui.separator();
        egui::ScrollArea::vertical()
            .id_salt("sessions-scroll")
            .max_height(200.0)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for s in sessions {
                    ui.horizontal(|ui| {
                        ui.add_sized([34.0, 20.0], egui::Label::new(RichText::new(format!("#{}", s.id)).monospace().size(11.5)));
                        ui.add_sized(
                            [210.0, 20.0],
                            egui::Label::new(RichText::new(&s.title).size(12.0)).truncate(),
                        )
                        .on_hover_text(&s.title);
                        ui.add_sized(
                            [130.0, 20.0],
                            egui::Label::new(RichText::new(&s.remote_addr).monospace().size(11.0)).truncate(),
                        );
                        ui.allocate_ui_with_layout(
                            egui::vec2(76.0, 20.0),
                            egui::Layout::left_to_right(egui::Align::Center),
                            |ui| {
                                if s.transcoded {
                                    widgets::status_badge(ui, "transcode", StatusKind::Info);
                                } else {
                                    widgets::status_badge(ui, "direct", StatusKind::Neutral);
                                }
                            },
                        );
                        ui.add_sized(
                            [110.0, 20.0],
                            egui::Label::new(
                                RichText::new(format!("{}-{}", s.range_start, s.range_end))
                                    .monospace()
                                    .size(11.0),
                            )
                            .truncate(),
                        );
                        ui.allocate_ui_with_layout(
                            egui::vec2(170.0, 20.0),
                            egui::Layout::left_to_right(egui::Align::Center),
                            |ui| match s.progress() {
                                Some(p) => {
                                    ui.add(
                                        egui::ProgressBar::new(p)
                                            .desired_width(150.0)
                                            .desired_height(10.0)
                                            .show_percentage(),
                                    );
                                }
                                None => {
                                    ui.label(
                                        RichText::new("streaming…")
                                            .size(11.5)
                                            .color(ui.visuals().weak_text_color()),
                                    );
                                }
                            },
                        );
                        let sent = if s.total_bytes > 0 {
                            format!("{} / {}", format_bytes(s.bytes_sent), format_bytes(s.total_bytes))
                        } else {
                            format_bytes(s.bytes_sent)
                        };
                        ui.add_sized([130.0, 20.0], egui::Label::new(RichText::new(sent).size(11.5)).truncate());
                        ui.add_sized(
                            [64.0, 20.0],
                            egui::Label::new(
                                RichText::new(format_duration_ms(s.elapsed_ms().max(0) as u64)).size(11.5),
                            ),
                        );
                    });
                }
            });
    });
}

fn streaming_settings_card(ui: &mut egui::Ui, app: &mut DesktopApp) {
    widgets::card(ui, "Streaming Settings", |ui| {
        ui.checkbox(
            &mut app.draft.streaming.range_requests,
            "Enable HTTP Range requests (206 Partial Content)",
        );
        widgets::hint(
            ui,
            "Direct streaming is always preferred and never loads a whole file into memory. Range support lets players seek and resume; most renderers require it.",
        );
        ui.add_space(4.0);
        egui::Grid::new("streaming-settings-grid")
            .num_columns(2)
            .spacing([12.0, 6.0])
            .show(ui, |ui| {
                ui.label("Stream buffer size");
                ui.add(
                    egui::DragValue::new(&mut app.draft.streaming.buffer_size_kb)
                        .range(16..=16384)
                        .speed(16)
                        .suffix(" KB"),
                )
                .on_hover_text("Chunk size used when reading files or FFmpeg output; applies to new streams");
                ui.end_row();

                ui.label("Maximum concurrent sessions");
                ui.add(
                    egui::DragValue::new(&mut app.draft.streaming.max_sessions)
                        .range(1..=256)
                        .speed(1),
                )
                .on_hover_text("Requests beyond this limit receive HTTP 503 with Retry-After");
                ui.end_row();
            });
        ui.add_space(4.0);
        widgets::hint(
            ui,
            &format!(
                "Applied: Range {} · buffer {} KB · {} sessions max",
                if app.last_live.streaming.range_requests { "enabled" } else { "disabled" },
                app.last_live.streaming.buffer_size_kb,
                app.last_live.streaming.max_sessions
            ),
        );
        if app.draft.streaming != app.last_live.streaming {
            widgets::notice(
                ui,
                "Streaming settings changed — click Apply to save.",
                StatusKind::Info,
            );
        }
    });
}

fn tools_card(ui: &mut egui::Ui, app: &mut DesktopApp) {
    widgets::card(ui, "Transcoding & Metadata Tools", |ui| {
        ui.checkbox(
            &mut app.draft.streaming.transcoding_enabled,
            "Offer FFmpeg transcoding for non-MP4 video",
        );
        widgets::hint(
            ui,
            "When enabled, video items that are not MP4 get an additional transcoded MP4 resource (H.264/AAC) for renderers that cannot decode the original. Output is streamed directly from FFmpeg; no temporary files are written.",
        );
        ui.add_space(4.0);

        ui.horizontal(|ui| {
            ui.label("FFmpeg path:");
            ui.add(
                egui::TextEdit::singleline(&mut app.draft.streaming.ffmpeg_path)
                    .desired_width(230.0)
                    .hint_text("ffmpeg"),
            );
            if ffmpeg_available(&app.draft.streaming) {
                widgets::status_badge(ui, "Found", StatusKind::Ok);
            } else {
                widgets::status_badge(ui, "Not found", StatusKind::Warn);
            }
        });
        ui.horizontal(|ui| {
            ui.label("FFprobe path:");
            ui.add(
                egui::TextEdit::singleline(&mut app.draft.streaming.ffprobe_path)
                    .desired_width(230.0)
                    .hint_text("ffprobe"),
            );
            if command_exists(&app.draft.streaming.ffprobe_path) {
                widgets::status_badge(ui, "Found", StatusKind::Ok);
            } else {
                widgets::status_badge(ui, "Not found", StatusKind::Warn);
            }
        });
        ui.checkbox(
            &mut app.draft.streaming.auto_download_ffmpeg,
            "Download FFmpeg/FFprobe automatically when missing",
        );
        widgets::hint(
            ui,
            &format!(
                "The tools are downloaded from the official static builds into {} and added to PATH at startup. No archive content is executed during installation.",
                app.shared.paths.bin_dir.display()
            ),
        );
        ui.add_space(4.0);

        egui::Grid::new("tools-settings-grid")
            .num_columns(2)
            .spacing([12.0, 6.0])
            .show(ui, |ui| {
                ui.label("Probe timeout");
                ui.add(
                    egui::DragValue::new(&mut app.draft.streaming.probe_timeout_seconds)
                        .range(1..=120)
                        .speed(1)
                        .suffix(" s"),
                );
                ui.end_row();

                ui.label("Transcode video bitrate");
                ui.add(
                    egui::DragValue::new(&mut app.draft.streaming.transcode_video_bitrate_kbps)
                        .range(200..=50_000)
                        .speed(100)
                        .suffix(" kbps"),
                );
                ui.end_row();

                ui.label("Transcode audio bitrate");
                ui.add(
                    egui::DragValue::new(&mut app.draft.streaming.transcode_audio_bitrate_kbps)
                        .range(32..=512)
                        .speed(8)
                        .suffix(" kbps"),
                );
                ui.end_row();
            });

        ui.add_space(4.0);
        if !ffmpeg_available(&app.draft.streaming) {
            widgets::notice(
                ui,
                "FFmpeg was not found. Transcoding is unavailable (requests return 503) and video metadata falls back to the built-in MP4 parser or extension-based labels. Install FFmpeg and set its path to enable transcoding.",
                StatusKind::Warn,
            );
        }
        if app.draft.streaming != app.last_live.streaming {
            widgets::notice(
                ui,
                "Tool settings changed — click Apply to save.",
                StatusKind::Info,
            );
        }
    });
}
