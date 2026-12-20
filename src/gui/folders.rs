//! Directory management page: configured media folders, library scan settings
//! and live scan/watcher status.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use eframe::egui::{self, RichText};

use crate::core::events::Command;
use crate::gui::widgets::{self, StatusKind, Toast};
use crate::gui::DesktopApp;
use crate::library::scanner::ScanProgress;
use crate::library::watcher::WatcherStatus;
use crate::utils::time::{format_local, format_relative};
use crate::utils::validation::{format_bytes, normalize_canonical};

pub fn show(ui: &mut egui::Ui, app: &mut DesktopApp) {
    let scan = app.shared.scan.read().clone();
    let watcher = app.shared.watcher.read().clone();
    let snapshot = app.shared.media_snapshot();

    // Indexed items and bytes per configured root.
    let mut root_stats: HashMap<PathBuf, (usize, u64)> = HashMap::new();
    for item in &snapshot.items {
        let entry = root_stats
            .entry(normalize_canonical(&item.root))
            .or_insert((0, 0));
        entry.0 += 1;
        entry.1 = entry.1.saturating_add(item.size);
    }

    let live_enabled_roots: HashSet<PathBuf> = app
        .last_live
        .library
        .directories
        .iter()
        .filter(|d| d.enabled)
        .map(|d| normalize_canonical(Path::new(&d.path)))
        .collect();
    let library_dirty = app.draft.library != app.last_live.library;

    egui::ScrollArea::vertical()
        .id_salt("folders-scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.heading("Media Folders");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .button("⟳ Reindex all")
                        .on_hover_text("Reconcile every enabled media directory with the database")
                        .clicked()
                    {
                        let _ = app.cmd_tx.send(Command::Reindex { directory: None });
                        app.toast = Some(Toast::ok("Full library reindex requested"));
                    }
                });
            });
            widgets::hint(
                ui,
                "Folders are scanned recursively (when enabled), watched for live changes, and served strictly from the configured roots. Temporary and partial files (.tmp, .part, .crdownload, hidden files) are skipped.",
            );
            ui.add_space(4.0);

            if library_dirty {
                ui.horizontal_wrapped(|ui| {
                    widgets::notice(
                        ui,
                        "Library settings or folders have unapplied changes. Click Apply to save, scan new folders, remove excluded ones and restart the watcher.",
                        StatusKind::Info,
                    );
                    if ui.button("Apply library changes").clicked() {
                        app.apply_draft();
                    }
                });
                ui.add_space(4.0);
            }

            library_settings_card(ui, app);
            ui.add_space(6.0);
            directories_card(ui, app, &root_stats, &live_enabled_roots);
            ui.add_space(6.0);
            status_card(ui, &scan, &watcher);
        });
}

fn library_settings_card(ui: &mut egui::Ui, app: &mut DesktopApp) {
    widgets::card(ui, "Library Settings", |ui| {
        ui.checkbox(
            &mut app.draft.library.auto_scan,
            "Scan automatically on startup",
        );
        ui.checkbox(
            &mut app.draft.library.recursive,
            "Recursive by default for newly added folders",
        );
        widgets::hint(
            ui,
            "Each folder can override recursion individually below. Changes are saved when you click Apply.",
        );
        ui.add_space(4.0);
        egui::Grid::new("library-settings-grid")
            .num_columns(2)
            .spacing([12.0, 6.0])
            .show(ui, |ui| {
                ui.label("File stability delay");
                ui.add(
                    egui::DragValue::new(&mut app.draft.library.stability_delay_ms)
                        .range(0..=60_000)
                        .speed(50)
                        .suffix(" ms"),
                )
                .on_hover_text(
                    "Files modified more recently than this are re-checked after the delay and skipped if still changing (in-progress copies).",
                );
                ui.end_row();

                ui.label("Maximum file size");
                ui.add(
                    egui::DragValue::new(&mut app.draft.library.max_file_size_mb)
                        .range(0..=1_000_000)
                        .speed(10)
                        .suffix(" MB"),
                )
                .on_hover_text("0 = unlimited. Files larger than this are not indexed.");
                ui.end_row();
            });
    });
}

fn directories_card(
    ui: &mut egui::Ui,
    app: &mut DesktopApp,
    root_stats: &HashMap<PathBuf, (usize, u64)>,
    live_enabled_roots: &HashSet<PathBuf>,
) {
    widgets::card(ui, "Configured Folders", |ui| {
        if app.draft.library.directories.is_empty() {
            widgets::notice(
                ui,
                "No media folders configured yet. Add a folder below, then click Apply to index it.",
                StatusKind::Info,
            );
            ui.add_space(4.0);
        }

        let len = app.draft.library.directories.len();
        let mut remove_idx: Option<usize> = None;
        let mut reindex_path: Option<String> = None;

        for i in 0..len {
            let dir = app.draft.library.directories[i].clone();
            let canonical = normalize_canonical(Path::new(&dir.path));
            let exists = Path::new(&dir.path).is_dir();
            let (count, bytes) = root_stats.get(&canonical).copied().unwrap_or((0, 0));
            let live_enabled = live_enabled_roots.contains(&canonical);
            let mut enabled = dir.enabled;
            let mut recursive = dir.recursive;

            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal_wrapped(|ui| {
                    ui.add(
                        egui::Label::new(RichText::new(&dir.path).monospace().strong())
                            .wrap_mode(egui::TextWrapMode::Wrap),
                    );
                });
                ui.horizontal_wrapped(|ui| {
                    if !exists {
                        widgets::status_badge(ui, "Missing", StatusKind::Error);
                    } else if !dir.enabled {
                        widgets::status_badge(ui, "Disabled", StatusKind::Neutral);
                    } else if live_enabled {
                        widgets::status_badge(ui, "Active", StatusKind::Ok);
                    } else {
                        widgets::status_badge(ui, "Pending apply", StatusKind::Warn);
                    }
                    widgets::status_badge(
                        ui,
                        &format!("{count} items · {}", format_bytes(bytes)),
                        StatusKind::Neutral,
                    );
                    if dir.recursive {
                        widgets::status_badge(ui, "Recursive", StatusKind::Info);
                    } else {
                        widgets::status_badge(ui, "Top-level only", StatusKind::Neutral);
                    }
                });
                ui.horizontal_wrapped(|ui| {
                    ui.checkbox(&mut enabled, "Enabled");
                    ui.checkbox(&mut recursive, "Recursive");
                    let reindex_hover = if live_enabled && exists {
                        "Rescan this folder now"
                    } else if !exists {
                        "Folder is missing"
                    } else if !dir.enabled {
                        "Enable the folder and apply first"
                    } else {
                        "Apply the configuration first"
                    };
                    let can_reindex = live_enabled && exists;
                    if ui
                        .add_enabled(can_reindex, egui::Button::new("Reindex"))
                        .on_hover_text(reindex_hover)
                        .on_disabled_hover_text(reindex_hover)
                        .clicked()
                    {
                        reindex_path = Some(dir.path.clone());
                    }
                    if ui
                        .button("Remove")
                        .on_hover_text("Remove this folder from the configuration (click Apply to delete its indexed entries)")
                        .clicked()
                    {
                        remove_idx = Some(i);
                    }
                    if !exists && enabled {
                        ui.label(
                            RichText::new("Folder is missing — disable it or restore the folder before applying.")
                                .size(12.0)
                                .color(ui.visuals().warn_fg_color),
                        );
                    }
                });
            });

            if enabled != dir.enabled || recursive != dir.recursive {
                app.draft.library.directories[i].enabled = enabled;
                app.draft.library.directories[i].recursive = recursive;
            }
            ui.add_space(4.0);
        }

        if let Some(i) = remove_idx {
            let removed = app.draft.library.directories.remove(i);
            app.toast = Some(Toast::ok(format!(
                "Removed {} — click Apply to delete its indexed entries",
                removed.path
            )));
        }
        if let Some(path) = reindex_path {
            let _ = app.cmd_tx.send(Command::Reindex {
                directory: Some(path.clone()),
            });
            app.toast = Some(Toast::ok(format!("Reindex requested for {path}")));
        }

        ui.separator();
        ui.label(RichText::new("Add a folder").strong());
        ui.horizontal_wrapped(|ui| {
            ui.checkbox(&mut app.add_recursive, "Recursive");
            if ui
                .button("📁 Browse…")
                .on_hover_text("Pick a folder with the built-in folder browser")
                .clicked()
            {
                let typed = PathBuf::from(app.new_folder_path.trim());
                let start = if typed.is_dir() {
                    typed
                } else {
                    dirs::home_dir().unwrap_or_else(|| PathBuf::from("."))
                };
                app.folder_picker.open_at(start);
            }
            let resp = ui.add(
                egui::TextEdit::singleline(&mut app.new_folder_path)
                    .desired_width(360.0)
                    .hint_text("Or type a folder path, e.g. D:\\Media"),
            );
            let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            if ui.button("Add folder").clicked() || enter {
                app.add_folder_from_input();
            }
        });
        widgets::hint(
            ui,
            "Added folders are not saved until you click Apply. Indexed media is served only from these roots; files are never served by arbitrary path.",
        );
    });
}

fn status_card(ui: &mut egui::Ui, scan: &ScanProgress, watcher: &WatcherStatus) {
    widgets::card(ui, "Scanning & Watching", |ui| {
        ui.horizontal_wrapped(|ui| {
            if scan.running {
                ui.spinner();
                widgets::status_badge(ui, &scan.mode, StatusKind::Info);
            } else {
                widgets::status_badge(ui, "Scanner idle", StatusKind::Neutral);
            }
            if watcher.running {
                widgets::status_badge(
                    ui,
                    &format!("Watcher running ({} folder(s))", watcher.watched_dirs),
                    StatusKind::Ok,
                );
            } else {
                widgets::status_badge(ui, "Watcher stopped", StatusKind::Neutral);
            }
        });
        ui.add_space(2.0);
        widgets::kv(ui, "Last scan", scan.summary());
        if scan.started_ms > 0 {
            let started = format_local(scan.started_ms);
            let finished = if scan.finished_ms > 0 {
                format_local(scan.finished_ms)
            } else if scan.running {
                "in progress".to_string()
            } else {
                "—".to_string()
            };
            widgets::kv(ui, "Timing", format!("started {started} · finished {finished}"));
        }
        if scan.roots_total > 0 {
            let frac = (scan.roots_done as f32 / scan.roots_total as f32).clamp(0.0, 1.0);
            ui.add(
                egui::ProgressBar::new(frac)
                    .desired_width(ui.available_width())
                    .text(format!("{}/{} root(s) processed", scan.roots_done, scan.roots_total)),
            );
        }
        widgets::kv(
            ui,
            "Counters",
            format!(
                "{} seen · {} indexed · {} removed · {} error(s)",
                scan.files_seen, scan.files_indexed, scan.files_removed, scan.errors
            ),
        );
        if scan.running && !scan.current_path.is_empty() {
            widgets::kv_mono(ui, "Current", &scan.current_path);
        }
        if let Some(err) = &scan.last_error {
            widgets::notice(ui, &format!("Last scan error: {err}"), StatusKind::Warn);
        }
        if let Some(ts) = watcher.last_event_ms {
            widgets::kv(
                ui,
                "Last live event",
                format!("{} ({})", format_local(ts), format_relative(ts)),
            );
        }
        if let Some(err) = &watcher.error {
            widgets::notice(ui, &format!("Watcher: {err}"), StatusKind::Warn);
        }
    });
}
