//! Network configuration page: detected interfaces and binding settings.

use eframe::egui::{self, RichText};

use crate::core::events::Command;
use crate::gui::widgets::{self, StatusKind, Toast};
use crate::gui::DesktopApp;
use crate::network::interfaces::{bind_address_is_local, resolve_bind_ip, NetworkSnapshot};
use crate::network::network_manager::{binding_warnings, preflight_check};
use crate::utils::time::format_relative;

pub fn show(ui: &mut egui::Ui, app: &mut DesktopApp) {
    let snapshot = app.shared.network.read().clone();
    let server = app.shared.server_snapshot();

    egui::ScrollArea::vertical()
        .id_salt("network-scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.heading("Network");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .button("⟳ Refresh interfaces")
                        .on_hover_text("Re-enumerate interfaces and follow address changes")
                        .clicked()
                    {
                        let _ = app.cmd_tx.send(Command::RefreshNetwork);
                        app.toast = Some(Toast::ok("Refreshing network interfaces…"));
                    }
                });
            });
            widgets::hint(
                ui,
                "The application only reads network information. It never changes OS network or firewall settings.",
            );
            ui.add_space(6.0);

            ui.columns(2, |cols| {
                interfaces_column(&mut cols[0], app, &snapshot);
                settings_column(&mut cols[1], app, &snapshot, &server);
            });
        });
}

fn interfaces_column(ui: &mut egui::Ui, app: &mut DesktopApp, snapshot: &NetworkSnapshot) {
    widgets::card(ui, "Detected Interfaces", |ui| {
        widgets::kv(
            ui,
            "Hostname",
            if snapshot.hostname.is_empty() { "—" } else { &snapshot.hostname },
        );
        widgets::kv(
            ui,
            "Selected interface",
            snapshot.selected_name.as_deref().unwrap_or("none"),
        );
        widgets::kv(
            ui,
            "Selected IPv4",
            snapshot
                .selected_ipv4
                .map(|ip| ip.to_string())
                .unwrap_or_else(|| "none".into()),
        );
        widgets::kv(
            ui,
            "Selected IPv6",
            snapshot
                .selected_ipv6
                .map(|ip| ip.to_string())
                .unwrap_or_else(|| "none".into()),
        );
        widgets::kv(
            ui,
            "Default gateway",
            snapshot
                .default_gateway
                .map(|ip| format!("{ip} ({})", snapshot.gateway_interface.as_deref().unwrap_or("?")))
                .unwrap_or_else(|| "none detected".into()),
        );
        widgets::kv(
            ui,
            "Snapshot",
            if snapshot.refreshed_ms > 0 {
                format_relative(snapshot.refreshed_ms)
            } else {
                "not refreshed yet".into()
            },
        );
        if let Some(err) = &snapshot.error {
            ui.add_space(4.0);
            widgets::notice(ui, err, StatusKind::Error);
        }
        ui.separator();

        if snapshot.interfaces.is_empty() {
            widgets::hint(ui, "No network interfaces were reported by the operating system.");
            return;
        }

        let mut use_interface: Option<(String, String)> = None;
        for iface in &snapshot.interfaces {
            let selected = snapshot.selected_name.as_deref() == Some(iface.name.as_str());
            let frame = egui::Frame::group(ui.style()).fill(if selected {
                ui.visuals().faint_bg_color
            } else {
                egui::Color32::TRANSPARENT
            });
            frame.show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new(iface.display_name()).strong());
                    if selected {
                        widgets::status_badge(ui, "Selected", StatusKind::Info);
                    }
                    if iface.is_loopback {
                        widgets::status_badge(ui, "Loopback", StatusKind::Neutral);
                    }
                    if !iface.is_up {
                        widgets::status_badge(ui, "Down", StatusKind::Warn);
                    }
                    if iface.has_private_ipv4() {
                        widgets::status_badge(ui, "LAN", StatusKind::Ok);
                    }
                });
                if iface.ipv4.is_empty() && iface.ipv6.is_empty() {
                    widgets::hint(ui, "No addresses assigned.");
                }
                for a in &iface.ipv4 {
                    ui.label(
                        RichText::new(format!("IPv4  {}/{}", a.address, a.prefix_len))
                            .monospace()
                            .size(12.0),
                    );
                }
                for a in &iface.ipv6 {
                    ui.label(
                        RichText::new(format!("IPv6  {}/{}", a.address, a.prefix_len))
                            .monospace()
                            .size(12.0),
                    );
                }
                ui.horizontal(|ui| {
                    if !selected || app.draft.network.auto_interface {
                        if ui
                            .small_button("Use this interface")
                            .on_hover_text("Advertise this interface's address (click Apply to save)")
                            .clicked()
                        {
                            use_interface = Some((iface.name.clone(), iface.display_name()));
                        }
                    } else {
                        widgets::hint(ui, "Explicitly selected in configuration.");
                    }
                });
            });
            ui.add_space(4.0);
        }
        if let Some((name, display)) = use_interface {
            app.draft.network.auto_interface = false;
            app.draft.network.interface_name = name;
            app.toast = Some(Toast::ok(format!(
                "Interface set to {display} — click Apply to save"
            )));
        }
    });
}

fn settings_column(
    ui: &mut egui::Ui,
    app: &mut DesktopApp,
    snapshot: &NetworkSnapshot,
    server: &crate::core::state::ServerStatus,
) {
    widgets::card(ui, "Network Configuration", |ui| {
        ui.checkbox(
            &mut app.draft.network.auto_interface,
            "Select interface automatically",
        );
        widgets::hint(
            ui,
            "Automatic selection prefers the default-route adapter, then the first private IPv4 adapter.",
        );
        ui.add_space(4.0);

        if app.draft.network.auto_interface {
            ui.horizontal(|ui| {
                ui.label("Interface:");
                ui.label(
                    RichText::new(snapshot.selected_name.as_deref().unwrap_or("none detected"))
                        .monospace(),
                );
            });
        } else {
            ui.horizontal(|ui| {
                ui.label("Interface:");
                let current = if app.draft.network.interface_name.is_empty() {
                    "Select an interface…".to_string()
                } else {
                    app.draft.network.interface_name.clone()
                };
                egui::ComboBox::from_id_salt("network-interface-combo")
                    .selected_text(current)
                    .width(280.0)
                    .show_ui(ui, |ui| {
                        for iface in &snapshot.interfaces {
                            ui.selectable_value(
                                &mut app.draft.network.interface_name,
                                iface.name.clone(),
                                iface.display_name(),
                            );
                        }
                    });
            });
        }
        ui.add_space(6.0);

        ui.label(RichText::new("Bind address").strong());
        ui.horizontal(|ui| {
            ui.add(
                egui::TextEdit::singleline(&mut app.draft.network.bind_address)
                    .desired_width(190.0)
                    .hint_text("0.0.0.0"),
            );
            if ui
                .small_button("0.0.0.0 (all IPv4)")
                .on_hover_text("Listen on every IPv4 interface; advertised address follows the selected interface")
                .clicked()
            {
                app.draft.network.bind_address = "0.0.0.0".into();
            }
            if ui
                .small_button(":: (all IPv6)")
                .on_hover_text("Listen on every IPv6 interface (SSDP advertising requires IPv4)")
                .clicked()
            {
                app.draft.network.bind_address = "::".into();
            }
        });
        ui.horizontal_wrapped(|ui| {
            if let Some(iface) = snapshot.selected_interface() {
                for a in &iface.ipv4 {
                    let value = a.address.to_string();
                    if ui.small_button(format!("Use {}", a.address)).clicked() {
                        app.draft.network.bind_address = value;
                    }
                }
                for a in &iface.ipv6 {
                    let value = a.address.to_string();
                    if ui.small_button(format!("Use {}", a.address)).clicked() {
                        app.draft.network.bind_address = value;
                    }
                }
            }
        });
        widgets::hint(
            ui,
            "A wildcard address (0.0.0.0) keeps the server reachable when the DHCP address changes. A concrete local address restricts the listener to that interface.",
        );
        if let Ok(bind) = app.draft.network.bind_address.trim().parse::<std::net::IpAddr>() {
            let resolved = resolve_bind_ip(&app.draft.network, snapshot);
            let mut text = format!("Resolved listener: {resolved}");
            if !bind.is_unspecified() && !bind_address_is_local(bind, snapshot) {
                text.push_str(" — not assigned to a local interface");
            }
            widgets::hint(ui, &text);
        }

        ui.add_space(6.0);
        ui.checkbox(
            &mut app.draft.network.ipv6_enabled,
            "Enable IPv6 support",
        );
        widgets::hint(
            ui,
            "IPv6 addresses are enumerated and can be bound explicitly (for example :: or a ULA address). SSDP discovery and advertising use IPv4 only.",
        );

        ui.add_space(6.0);
        ui.checkbox(&mut app.draft.network.ssdp_enabled, "Advertise via SSDP");
        widgets::hint(
            ui,
            "Without SSDP advertising the server is still reachable by direct URL, but TVs and players will not discover it automatically.",
        );

        ui.add_space(6.0);
        egui::Grid::new("network-settings-grid")
            .num_columns(2)
            .spacing([12.0, 6.0])
            .show(ui, |ui| {
                ui.label("SSDP port (UDP)");
                ui.add(
                    egui::DragValue::new(&mut app.draft.network.ssdp_port)
                        .range(1..=65535)
                        .speed(1),
                );
                ui.end_row();

                ui.label("Multicast address");
                ui.add(
                    egui::TextEdit::singleline(&mut app.draft.network.multicast_address)
                        .desired_width(170.0),
                );
                ui.end_row();

                ui.label("Multicast TTL");
                ui.add(
                    egui::DragValue::new(&mut app.draft.network.multicast_ttl)
                        .range(1..=255)
                        .speed(1),
                );
                ui.end_row();

                ui.label("Advertisement interval");
                ui.add(
                    egui::DragValue::new(&mut app.draft.network.advertise_interval_seconds)
                        .range(60..=86400)
                        .speed(5)
                        .suffix(" s"),
                );
                ui.end_row();
            });

        ui.add_space(6.0);
        ui.label(RichText::new("Port check").strong());
        let same_ports = server.running
            && server.http_port == app.draft.server.http_port
            && server.ssdp_port == app.draft.network.ssdp_port;
        if same_ports {
            widgets::kv_badge(
                ui,
                "HTTP port",
                &format!("TCP {} in use by this server", server.http_port),
                StatusKind::Ok,
            );
            widgets::kv_badge(
                ui,
                "SSDP port",
                &format!("UDP {} active", server.ssdp_port),
                if server.ssdp_running {
                    StatusKind::Ok
                } else {
                    StatusKind::Warn
                },
            );
        } else {
            let mut check_cfg = app.draft.clone();
            check_cfg.server.http_port = app.draft.server.http_port;
            let check = preflight_check(&check_cfg, snapshot);
            widgets::kv_badge(
                ui,
                "HTTP port",
                &check.http_detail,
                if check.http_ok { StatusKind::Ok } else { StatusKind::Error },
            );
            widgets::kv_badge(
                ui,
                "SSDP port",
                &check.ssdp_detail,
                if check.ssdp_ok { StatusKind::Ok } else { StatusKind::Warn },
            );
        }

        let warnings = binding_warnings(&app.draft, snapshot);
        if !warnings.is_empty() {
            ui.add_space(4.0);
            for warning in warnings {
                widgets::notice(ui, &warning, StatusKind::Warn);
            }
        }
    });
}
