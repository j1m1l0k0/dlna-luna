//! Discovered devices page: SSDP device list, details and discovery settings.

use eframe::egui::{self, RichText};

use crate::core::events::Command;
use crate::core::state::ServerStatus;
use crate::discovery::device_registry::{DeviceCapabilities, DeviceRegistry, UpnpDevice};
use crate::gui::widgets::{self, ellipsize, StatusKind, Toast};
use crate::gui::DesktopApp;
use crate::streaming::controller::PlaybackState;
use crate::utils::time::{format_local, format_relative, now_ms};

pub fn show(ui: &mut egui::Ui, app: &mut DesktopApp) {
    let devices = app.shared.devices.read().clone();
    let playback = app.shared.playback.read().clone();
    let server = app.shared.server_snapshot();
    let now = now_ms();

    // Drop a stale selection if the device is no longer known.
    if let Some(selected) = app.selected_device.clone() {
        if devices.find_by_udn(&selected).is_none() {
            app.selected_device = None;
        }
    }

    egui::ScrollArea::vertical()
        .id_salt("devices-scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.heading("Discovered Devices");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .button("⟳ Refresh discovery")
                        .on_hover_text("Send an SSDP M-SEARCH burst immediately")
                        .clicked()
                    {
                        let _ = app.cmd_tx.send(Command::RefreshDiscovery);
                        app.toast = Some(Toast::ok("Discovery refresh requested"));
                    }
                });
            });
            ui.horizontal_wrapped(|ui| {
                widgets::status_badge(
                    ui,
                    &format!("{} online", devices.online_count()),
                    StatusKind::Ok,
                );
                widgets::status_badge(
                    ui,
                    &format!("{} renderer(s) online", devices.renderer_count()),
                    StatusKind::Info,
                );
                widgets::status_badge(
                    ui,
                    &format!("{} known", devices.len()),
                    StatusKind::Neutral,
                );
                if !app.last_live.discovery.enabled {
                    widgets::status_badge(ui, "Discovery disabled", StatusKind::Warn);
                }
            });
            if !app.last_live.discovery.enabled {
                ui.add_space(4.0);
                widgets::notice(
                    ui,
                    "SSDP discovery is disabled in the applied configuration. Enable it below and click Apply to discover devices.",
                    StatusKind::Warn,
                );
            }
            ui.add_space(6.0);

            let total_w = ui.available_width();
            let left_w = (total_w * 0.56).clamp(380.0, 720.0);
            ui.horizontal_top(|ui| {
                ui.allocate_ui_with_layout(
                    egui::vec2(left_w, 0.0),
                    egui::Layout::top_down(egui::Align::LEFT),
                    |ui| {
                        ui.set_width(left_w);
                        device_list(ui, app, &devices, &playback, now);
                    },
                );
                ui.add_space(6.0);
                ui.separator();
                ui.add_space(6.0);
                ui.vertical(|ui| {
                    device_details(ui, app, &devices, &playback, &server, now);
                });
            });

            ui.add_space(10.0);
            discovery_settings(ui, app);
        });
}

fn device_list(
    ui: &mut egui::Ui,
    app: &mut DesktopApp,
    devices: &DeviceRegistry,
    playback: &PlaybackState,
    now: i64,
) {
    widgets::card(ui, "SSDP Devices", |ui| {
        if devices.devices.is_empty() {
            widgets::hint(
                ui,
                "No devices discovered yet. Make sure discovery is enabled and that UDP 1900 (multicast 239.255.255.250) is allowed through the firewall. Some networks block multicast; use Refresh discovery after a device joins.",
            );
            return;
        }

        let mut list: Vec<&UpnpDevice> = devices.devices.iter().collect();
        list.sort_by(|a, b| {
            let a_online = a.is_online_at(now);
            let b_online = b.is_online_at(now);
            b_online
                .cmp(&a_online)
                .then_with(|| b.is_renderer().cmp(&a.is_renderer()))
                .then_with(|| {
                    a.display_name()
                        .to_ascii_lowercase()
                        .cmp(&b.display_name().to_ascii_lowercase())
                })
        });

        // Header row.
        ui.horizontal(|ui| {
            ui.add_sized([66.0, 16.0], egui::Label::new(RichText::new("Status").size(11.5).color(ui.visuals().weak_text_color())));
            ui.add_sized([200.0, 16.0], egui::Label::new(RichText::new("Name").size(11.5).color(ui.visuals().weak_text_color())));
            ui.add_sized([104.0, 16.0], egui::Label::new(RichText::new("Type").size(11.5).color(ui.visuals().weak_text_color())));
            ui.add_sized([128.0, 16.0], egui::Label::new(RichText::new("Address").size(11.5).color(ui.visuals().weak_text_color())));
            ui.label(RichText::new("Last seen").size(11.5).color(ui.visuals().weak_text_color()));
        });
        ui.separator();

        let mut clicked: Option<String> = None;
        egui::ScrollArea::vertical()
            .id_salt("device-list-scroll")
            .max_height(420.0)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for device in list {
                    let online = device.is_online_at(now);
                    let selected = app.selected_device.as_deref() == Some(device.udn.as_str());
                    let is_current_renderer =
                        playback.renderer_udn.as_deref() == Some(device.udn.as_str());
                    ui.horizontal(|ui| {
                            ui.allocate_ui_with_layout(
                                egui::vec2(66.0, 20.0),
                                egui::Layout::left_to_right(egui::Align::Center),
                                |ui| {
                                    if online {
                                        widgets::status_badge(ui, "online", StatusKind::Ok);
                                    } else {
                                        widgets::status_badge(ui, "offline", StatusKind::Neutral);
                                    }
                                },
                            );
                            let name = if is_current_renderer {
                                format!("▶ {}", ellipsize(&device.display_name(), 28))
                            } else {
                                ellipsize(&device.display_name(), 30)
                            };
                            ui.allocate_ui_with_layout(
                                egui::vec2(200.0, 20.0),
                                egui::Layout::left_to_right(egui::Align::Center),
                                |ui| {
                                    if ui
                                        .selectable_label(selected, RichText::new(name).strong())
                                        .on_hover_text(device.display_name())
                                        .clicked()
                                    {
                                        clicked = Some(device.udn.clone());
                                    }
                                },
                            );
                            ui.add_sized(
                                [104.0, 18.0],
                                egui::Label::new(RichText::new(device.kind_label()).size(12.0)).truncate(),
                            );
                            ui.add_sized(
                                [128.0, 18.0],
                                egui::Label::new(
                                    RichText::new(format!("{}:{}", device.address, device.port))
                                        .monospace()
                                        .size(11.5),
                                )
                                .truncate(),
                            );
                            ui.add(
                                egui::Label::new(
                                    RichText::new(if online {
                                        format_relative(device.last_seen_ms)
                                    } else {
                                        format!("offline · seen {}", format_relative(device.last_seen_ms))
                                    })
                                    .size(11.5)
                                    .color(ui.visuals().weak_text_color()),
                                )
                                .truncate(),
                            );
                        });
                }
            });

        if let Some(udn) = clicked {
            if app.selected_device.as_deref() == Some(udn.as_str()) {
                app.selected_device = None;
            } else {
                app.selected_device = Some(udn);
            }
        }
    });
}

fn device_details(
    ui: &mut egui::Ui,
    app: &mut DesktopApp,
    devices: &DeviceRegistry,
    playback: &PlaybackState,
    server: &ServerStatus,
    now: i64,
) {
    let Some(selected) = app.selected_device.as_deref() else {
        widgets::card(ui, "Device Details", |ui| {
            widgets::hint(
                ui,
                "Select a device from the list to inspect its description, services and capabilities.",
            );
        });
        return;
    };
    let Some(device) = devices.find_by_udn(selected) else {
        return;
    };
    let online = device.is_online_at(now);
    let is_selected_renderer = playback.renderer_udn.as_deref() == Some(device.udn.as_str());

    widgets::card(ui, "Device Details", |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new(device.display_name()).strong().size(15.0));
            widgets::status_badge(
                ui,
                device.kind_label(),
                if device.is_renderer() {
                    StatusKind::Info
                } else {
                    StatusKind::Neutral
                },
            );
            if online {
                widgets::status_badge(ui, "Online", StatusKind::Ok);
            } else {
                widgets::status_badge(ui, "Offline", StatusKind::Neutral);
            }
            if is_selected_renderer {
                widgets::status_badge(ui, "Selected renderer", StatusKind::Info);
            }
        });
        ui.add_space(4.0);
        widgets::kv_mono(ui, "UDN", &device.udn);
        widgets::kv(ui, "Device type", &device.device_type);
        widgets::kv(
            ui,
            "Manufacturer",
            if device.manufacturer.is_empty() { "—" } else { &device.manufacturer },
        );
        widgets::kv(
            ui,
            "Model",
            format!(
                "{} {}",
                device.model_name,
                device.model_number
            )
            .trim()
            .to_string(),
        );
        if !device.model_description.is_empty() {
            widgets::kv(ui, "Description", &device.model_description);
        }
        if let Some(serial) = &device.serial_number {
            widgets::kv(ui, "Serial number", serial);
        }
        widgets::kv(ui, "Address", format!("{}:{}", device.address, device.port));
        widgets::kv(
            ui,
            "Hostname",
            device.hostname.as_deref().unwrap_or("—"),
        );
        widgets::kv_mono(ui, "Location", &device.location);
        widgets::kv(ui, "Server header", if device.server.is_empty() { "—" } else { &device.server });
        widgets::kv(
            ui,
            "First seen",
            format_local(device.first_seen_ms),
        );
        widgets::kv(
            ui,
            "Last seen",
            format!("{} ({})", format_local(device.last_seen_ms), format_relative(device.last_seen_ms)),
        );
        if online {
            let remaining = (device.expires_at_ms - now).max(0) / 1000;
            widgets::kv(ui, "Lease expires", format!("in {remaining}s"));
        } else {
            widgets::kv(ui, "Lease expires", "expired");
        }
        if let Some(boot) = &device.boot_id {
            widgets::kv(ui, "Boot ID", boot);
        }
        if let Some(icon) = &device.icon_url {
            widgets::kv_mono(ui, "Icon", icon);
        }

        ui.add_space(6.0);
        ui.label(RichText::new("Capabilities").strong());
        capability_badges(ui, &device.capabilities);

        ui.add_space(6.0);
        ui.label(RichText::new(format!("Services ({})", device.services.len())).strong());
        if device.services.is_empty() {
            widgets::hint(ui, "No services were listed in the device description.");
        }
        for service in &device.services {
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(RichText::new(service.short_type()).strong());
                widgets::kv_mono(ui, "Type", &service.service_type);
                widgets::kv_mono(ui, "Service ID", &service.service_id);
                if let Some(url) = &service.control_url {
                    widgets::kv_mono(ui, "Control URL", url);
                }
                if let Some(url) = &service.scpd_url {
                    widgets::kv_mono(ui, "SCPD URL", url);
                }
                if let Some(url) = &service.event_sub_url {
                    widgets::kv_mono(ui, "Event URL", url);
                }
            });
            ui.add_space(3.0);
        }

        ui.add_space(6.0);
        if device.is_renderer() && device.capabilities.av_transport {
            if is_selected_renderer {
                widgets::hint(ui, "This renderer is selected for remote control.");
            } else if ui
                .button("Use as renderer")
                .on_hover_text("Select this device for playback control on the Streaming page")
                .clicked()
            {
                let _ = app.cmd_tx.send(Command::SelectRenderer(Some(device.udn.clone())));
                app.toast = Some(Toast::ok(format!(
                    "Renderer selected: {}",
                    device.display_name()
                )));
            }
            if !server.running {
                widgets::hint(
                    ui,
                    "The media server is stopped. Start it before sending media to this renderer.",
                );
            }
        } else if device.is_server() {
            widgets::hint(
                ui,
                "This device is a media server (ContentDirectory), not a renderer, so it cannot be remote-controlled from here.",
            );
        }
    });
}

fn capability_badges(ui: &mut egui::Ui, caps: &DeviceCapabilities) {
    let items: [(&str, bool, StatusKind); 10] = [
        ("AVTransport", caps.av_transport, StatusKind::Info),
        ("RenderingControl", caps.rendering_control, StatusKind::Info),
        ("ConnectionManager", caps.connection_manager, StatusKind::Neutral),
        ("ContentDirectory", caps.content_directory, StatusKind::Neutral),
        ("MediaReceiverRegistrar", caps.media_receiver_registrar, StatusKind::Neutral),
        ("Transport control", caps.transport_control, StatusKind::Ok),
        ("Pause", caps.pause, StatusKind::Ok),
        ("Seek", caps.seek, StatusKind::Ok),
        ("Volume", caps.volume, StatusKind::Ok),
        ("Mute", caps.mute, StatusKind::Ok),
    ];
    let mut any = false;
    ui.horizontal_wrapped(|ui| {
        for (label, enabled, kind) in items {
            if enabled {
                any = true;
                widgets::status_badge(ui, label, kind);
            }
        }
    });
    if !any {
        widgets::hint(ui, "No recognized UPnP services were advertised.");
    }
}

fn discovery_settings(ui: &mut egui::Ui, app: &mut DesktopApp) {
    widgets::card(ui, "Discovery Settings", |ui| {
        ui.checkbox(
            &mut app.draft.discovery.enabled,
            "Enable SSDP discovery (M-SEARCH and NOTIFY listening)",
        );
        widgets::hint(
            ui,
            "Discovery sends M-SEARCH bursts to 239.255.255.250:1900 and listens for NOTIFY announcements. Device descriptions are fetched only from the source IP of the SSDP packet.",
        );
        ui.add_space(4.0);
        ui.add_enabled_ui(app.draft.discovery.enabled, |ui| {
            egui::Grid::new("discovery-settings-grid")
                .num_columns(2)
                .spacing([12.0, 6.0])
                .show(ui, |ui| {
                    ui.label("Search interval");
                    ui.add(
                        egui::DragValue::new(&mut app.draft.discovery.interval_seconds)
                            .range(5..=3600)
                            .speed(1)
                            .suffix(" s"),
                    )
                    .on_hover_text("Time between M-SEARCH bursts");
                    ui.end_row();

                    ui.label("Response timeout");
                    ui.add(
                        egui::DragValue::new(&mut app.draft.discovery.timeout_seconds)
                            .range(1..=30)
                            .speed(1)
                            .suffix(" s"),
                    )
                    .on_hover_text("How long to collect SSDP responses after each burst; must be shorter than the interval");
                    ui.end_row();

                    ui.label("Offline after");
                    ui.add(
                        egui::DragValue::new(&mut app.draft.discovery.offline_after_seconds)
                            .range(10..=3600)
                            .speed(5)
                            .suffix(" s"),
                    )
                    .on_hover_text("A device is marked offline after this long without an SSDP sighting");
                    ui.end_row();

                    ui.label("Maximum devices");
                    ui.add(
                        egui::DragValue::new(&mut app.draft.discovery.max_devices)
                            .range(1..=4096)
                            .speed(1),
                    )
                    .on_hover_text("Upper bound on the device registry; oldest offline entries are dropped first");
                    ui.end_row();
                });
        });
        ui.add_space(2.0);
        widgets::hint(
            ui,
            &format!(
                "Applied settings: {}",
                if app.last_live.discovery.enabled {
                    format!(
                        "every {}s, {}s timeout, offline after {}s",
                        app.last_live.discovery.interval_seconds,
                        app.last_live.discovery.timeout_seconds,
                        app.last_live.discovery.offline_after_seconds
                    )
                } else {
                    "discovery disabled".to_string()
                }
            ),
        );
        if app.draft.discovery != app.last_live.discovery {
            ui.add_space(2.0);
            widgets::notice(
                ui,
                "Discovery settings changed — click Apply in the top bar to save and restart discovery.",
                StatusKind::Info,
            );
        }
    });
}
