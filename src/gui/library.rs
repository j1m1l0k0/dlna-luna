//! Media library page: searchable, sortable, virtualized table of indexed media
//! with push-to-renderer and URL copy actions.

use eframe::egui::{self, RichText};

use crate::core::events::Command;
use crate::core::state::ServerStatus;
use crate::dlna::content_directory::direct_media_url;
use crate::gui::widgets::{self, ellipsize, StatusKind, Toast};
use crate::gui::DesktopApp;
use crate::library::media_index::{LibrarySnapshot, MediaItem, MediaKind};
use crate::streaming::controller::PlaybackState;
use crate::utils::time::ms_to_local;
use crate::utils::validation::{
    format_bitrate, format_bytes, format_duration_ms,
};

const ROW_HEIGHT: f32 = 24.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LibrarySort {
    Title,
    Kind,
    Size,
    Duration,
    Modified,
}

impl LibrarySort {
    fn label(self) -> &'static str {
        match self {
            Self::Title => "Title",
            Self::Kind => "Kind",
            Self::Size => "Size",
            Self::Duration => "Duration",
            Self::Modified => "Modified",
        }
    }
}

pub struct LibraryPageState {
    pub query: String,
    pub kind_filter: Option<MediaKind>,
    pub sort: LibrarySort,
    pub ascending: bool,
    pub selected_item: Option<i64>,
    cached_revision: u64,
    cached_query: String,
    cached_kind: Option<MediaKind>,
    cached_sort: LibrarySort,
    cached_asc: bool,
    cached_valid: bool,
    indices: Vec<usize>,
    matching_bytes: u64,
}

impl Default for LibraryPageState {
    fn default() -> Self {
        Self {
            query: String::new(),
            kind_filter: None,
            sort: LibrarySort::Title,
            ascending: true,
            selected_item: None,
            cached_revision: u64::MAX,
            cached_query: String::new(),
            cached_kind: None,
            cached_sort: LibrarySort::Title,
            cached_asc: true,
            cached_valid: false,
            indices: Vec::new(),
            matching_bytes: 0,
        }
    }
}

impl LibraryPageState {
    fn ensure_cache(&mut self, snapshot: &LibrarySnapshot) {
        let up_to_date = self.cached_valid
            && self.cached_revision == snapshot.revision
            && self.cached_query == self.query
            && self.cached_kind == self.kind_filter
            && self.cached_sort == self.sort
            && self.cached_asc == self.ascending;
        if up_to_date {
            return;
        }
        let needle = self.query.trim().to_lowercase();
        let mut indices: Vec<usize> = Vec::new();
        let mut bytes = 0u64;
        for (idx, item) in snapshot.items.iter().enumerate() {
            if let Some(kind) = self.kind_filter {
                if item.kind != kind {
                    continue;
                }
            }
            if !needle.is_empty() {
                let hay_title = item.title.to_lowercase();
                let hay_name = item.name.to_lowercase();
                let hay_path = item.path.to_string_lossy().to_lowercase();
                if !hay_title.contains(&needle)
                    && !hay_name.contains(&needle)
                    && !hay_path.contains(&needle)
                {
                    continue;
                }
            }
            bytes = bytes.saturating_add(item.size);
            indices.push(idx);
        }
        let asc = self.ascending;
        let sort = self.sort;
        let items = &snapshot.items;
        indices.sort_by(|&a, &b| {
            let ia = &items[a];
            let ib = &items[b];
            let ord = match sort {
                LibrarySort::Title => ia
                    .title
                    .to_lowercase()
                    .cmp(&ib.title.to_lowercase())
                    .then_with(|| ia.path.cmp(&ib.path)),
                LibrarySort::Kind => kind_order(ia.kind)
                    .cmp(&kind_order(ib.kind))
                    .then_with(|| ia.title.to_lowercase().cmp(&ib.title.to_lowercase())),
                LibrarySort::Size => ia
                    .size
                    .cmp(&ib.size)
                    .then_with(|| ia.title.to_lowercase().cmp(&ib.title.to_lowercase())),
                LibrarySort::Duration => ia
                    .duration_ms
                    .unwrap_or(0)
                    .cmp(&ib.duration_ms.unwrap_or(0))
                    .then_with(|| ia.title.to_lowercase().cmp(&ib.title.to_lowercase())),
                LibrarySort::Modified => ia
                    .modified_ms
                    .cmp(&ib.modified_ms)
                    .then_with(|| ia.title.to_lowercase().cmp(&ib.title.to_lowercase())),
            };
            if asc {
                ord
            } else {
                ord.reverse()
            }
        });
        self.indices = indices;
        self.matching_bytes = bytes;
        self.cached_revision = snapshot.revision;
        self.cached_query = self.query.clone();
        self.cached_kind = self.kind_filter;
        self.cached_sort = self.sort;
        self.cached_asc = self.ascending;
        self.cached_valid = true;
        // Clear a stale selection that no longer exists in the snapshot.
        if let Some(sel) = self.selected_item {
            if snapshot.item_by_id(sel).is_none() {
                self.selected_item = None;
            }
        }
    }
}

fn kind_order(kind: MediaKind) -> u8 {
    match kind {
        MediaKind::Video => 0,
        MediaKind::Audio => 1,
        MediaKind::Image => 2,
        MediaKind::Other => 3,
    }
}

fn kind_status(kind: MediaKind) -> StatusKind {
    match kind {
        MediaKind::Video => StatusKind::Info,
        MediaKind::Audio => StatusKind::Ok,
        MediaKind::Image => StatusKind::Warn,
        MediaKind::Other => StatusKind::Neutral,
    }
}

pub fn show(ui: &mut egui::Ui, app: &mut DesktopApp) {
    let snapshot = app.shared.media_snapshot();
    let server = app.shared.server_snapshot();
    let playback = app.shared.playback.read().clone();
    let scan = app.shared.scan.read().clone();

    app.library.ensure_cache(&snapshot);

    ui.horizontal(|ui| {
        ui.heading("Media Library");
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui
                .button("⟳ Reindex all")
                .on_hover_text("Reconcile every enabled media directory with the database")
                .clicked()
            {
                let _ = app.cmd_tx.send(Command::Reindex { directory: None });
                app.toast = Some(Toast::ok("Full library reindex requested"));
            }
            if let Some(udn) = playback.renderer_udn.as_ref() {
                widgets::status_badge(
                    ui,
                    &format!("Renderer: {}", ellipsize(&playback.renderer_name, 26)),
                    if playback.connected { StatusKind::Info } else { StatusKind::Warn },
                );
                let _ = udn;
            } else {
                widgets::status_badge(ui, "No renderer selected", StatusKind::Neutral);
            }
        });
    });

    // Statistics line.
    let mut counts = [0usize; 4];
    for item in &snapshot.items {
        counts[match item.kind {
            MediaKind::Video => 0,
            MediaKind::Audio => 1,
            MediaKind::Image => 2,
            MediaKind::Other => 3,
        }] += 1;
    }
    ui.horizontal_wrapped(|ui| {
        widgets::status_badge(ui, &format!("{} items", snapshot.items.len()), StatusKind::Neutral);
        widgets::status_badge(ui, &format!("{} video", counts[0]), StatusKind::Info);
        widgets::status_badge(ui, &format!("{} audio", counts[1]), StatusKind::Ok);
        widgets::status_badge(ui, &format!("{} image", counts[2]), StatusKind::Warn);
        widgets::status_badge(ui, &format!("{} other", counts[3]), StatusKind::Neutral);
        widgets::status_badge(ui, &format!("{} total", format_bytes(snapshot.total_bytes)), StatusKind::Neutral);
        widgets::status_badge(ui, &format!("index rev {}", snapshot.revision), StatusKind::Neutral);
        if scan.running {
            ui.spinner();
            ui.label(
                RichText::new(scan.summary())
                    .size(12.0)
                    .color(ui.visuals().weak_text_color()),
            );
        }
    });
    ui.add_space(4.0);

    // Filter / sort toolbar.
    ui.horizontal_wrapped(|ui| {
        ui.label("Search:");
        ui.add(
            egui::TextEdit::singleline(&mut app.library.query)
                .desired_width(240.0)
                .hint_text("Title, filename or path"),
        );
        ui.separator();
        ui.label("Kind:");
        ui.selectable_value(&mut app.library.kind_filter, None, "All");
        ui.selectable_value(&mut app.library.kind_filter, Some(MediaKind::Video), "Video");
        ui.selectable_value(&mut app.library.kind_filter, Some(MediaKind::Audio), "Audio");
        ui.selectable_value(&mut app.library.kind_filter, Some(MediaKind::Image), "Image");
        ui.selectable_value(&mut app.library.kind_filter, Some(MediaKind::Other), "Other");
        ui.separator();
        ui.label("Sort:");
        egui::ComboBox::from_id_salt("library-sort-combo")
            .selected_text(app.library.sort.label())
            .width(110.0)
            .show_ui(ui, |ui| {
                for sort in [
                    LibrarySort::Title,
                    LibrarySort::Kind,
                    LibrarySort::Size,
                    LibrarySort::Duration,
                    LibrarySort::Modified,
                ] {
                    ui.selectable_value(&mut app.library.sort, sort, sort.label());
                }
            });
        let arrow = if app.library.ascending { "Ascending ▲" } else { "Descending ▼" };
        if ui
            .button(arrow)
            .on_hover_text("Toggle sort direction")
            .clicked()
        {
            app.library.ascending = !app.library.ascending;
        }
        if !app.library.query.is_empty() || app.library.kind_filter.is_some() {
            if ui.button("Clear filters").clicked() {
                app.library.query.clear();
                app.library.kind_filter = None;
            }
        }
    });
    ui.horizontal_wrapped(|ui| {
        let filtered = app.library.indices.len();
        let total = snapshot.items.len();
        if filtered == total {
            ui.label(
                RichText::new(format!("Showing all {total} items · {}", format_bytes(app.library.matching_bytes)))
                    .size(12.0)
                    .color(ui.visuals().weak_text_color()),
            );
        } else {
            ui.label(
                RichText::new(format!(
                    "Showing {filtered} of {total} items · {}",
                    format_bytes(app.library.matching_bytes)
                ))
                .size(12.0)
                .color(ui.visuals().weak_text_color()),
            );
        }
    });
    ui.add_space(2.0);

    if snapshot.items.is_empty() {
        widgets::notice(
            ui,
            "The media library is empty. Add media folders on the Folders page and click Apply — files are indexed automatically.",
            StatusKind::Info,
        );
        ui.add_space(6.0);
        if ui.button("Go to Folders").clicked() {
            app.page = crate::gui::Page::Folders;
        }
        return;
    }

    // Selected item summary.
    if let Some(item) = app
        .library
        .selected_item
        .and_then(|id| snapshot.item_by_id(id))
        .cloned()
    {
        selected_item_card(ui, app, &item, &server, &playback);
        ui.add_space(4.0);
    }

    if app.library.indices.is_empty() {
        widgets::hint(ui, "No items match the current search and filters.");
        return;
    }

    // Column widths.
    let avail = ui.available_width();
    let kind_w = 58.0;
    let dur_w = 56.0;
    let res_w = 82.0;
    let size_w = 70.0;
    let mod_w = 112.0;
    let act_w = 138.0;
    let spacing = ui.spacing().item_spacing.x;
    let title_w = (avail - (kind_w + dur_w + res_w + size_w + mod_w + act_w) - spacing * 7.0).max(120.0);

    ui.horizontal(|ui| {
        header_cell(ui, title_w, "Title");
        header_cell(ui, kind_w, "Kind");
        header_cell(ui, dur_w, "Duration");
        header_cell(ui, res_w, "Resolution");
        header_cell(ui, size_w, "Size");
        header_cell(ui, mod_w, "Modified");
        header_cell(ui, act_w, "Actions");
    });
    ui.separator();

    let can_play = server.running
        && playback.has_renderer()
        && playback.connected;
    let play_hint = if !server.running {
        "Start the media server first"
    } else if !playback.has_renderer() {
        "Select a renderer on the Streaming page first"
    } else if !playback.connected {
        "The selected renderer is offline"
    } else {
        "Send this item to the selected renderer"
    };
    let base_url = server.endpoint();
    let title_chars = ((title_w - 12.0) / 7.2).max(8.0) as usize;

    let mut play_request: Option<i64> = None;
    let mut copy_url: Option<String> = None;
    let rows = app.library.indices.len();
    let max_height = ui.available_height().max(160.0);

    egui::ScrollArea::vertical()
        .id_salt("library-table-scroll")
        .auto_shrink([false, false])
        .max_height(max_height)
        .show_rows(ui, ROW_HEIGHT, rows, |ui, range| {
            ui.spacing_mut().item_spacing.y = 2.0;
            for row in range {
                let idx = app.library.indices[row];
                let Some(item) = snapshot.items.get(idx) else {
                    continue;
                };
                let selected = app.library.selected_item == Some(item.id);
                ui.horizontal(|ui| {
                    ui.allocate_ui_with_layout(
                        egui::vec2(title_w, 20.0),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            if ui
                                .selectable_label(selected, RichText::new(ellipsize(&item.title, title_chars)).strong())
                                .on_hover_text(item.path.display().to_string())
                                .clicked()
                            {
                                if selected {
                                    app.library.selected_item = None;
                                } else {
                                    app.library.selected_item = Some(item.id);
                                }
                            }
                        },
                    );
                    ui.add_sized(
                        [kind_w, 20.0],
                        egui::Label::new(
                            RichText::new(item.kind.label())
                                .size(12.0)
                                .color(level_color_for_kind(ui.visuals().dark_mode, item.kind)),
                        ),
                    );
                    let dur = item
                        .duration_ms
                        .map(format_duration_ms)
                        .unwrap_or_else(|| "—".into());
                    ui.add_sized([dur_w, 20.0], egui::Label::new(RichText::new(dur).size(12.0)).truncate());
                    ui.add_sized(
                        [res_w, 20.0],
                        egui::Label::new(RichText::new(item.resolution_label()).size(12.0)).truncate(),
                    );
                    ui.add_sized(
                        [size_w, 20.0],
                        egui::Label::new(RichText::new(format_bytes(item.size)).size(12.0)).truncate(),
                    );
                    let modified = ms_to_local(item.modified_ms)
                        .format("%Y-%m-%d %H:%M")
                        .to_string();
                    ui.add_sized(
                        [mod_w, 20.0],
                        egui::Label::new(
                            RichText::new(modified)
                                .size(11.5)
                                .color(ui.visuals().weak_text_color()),
                        )
                        .truncate(),
                    );
                    ui.allocate_ui_with_layout(
                        egui::vec2(act_w, 20.0),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            let playable_kind =
                                matches!(item.kind, MediaKind::Video | MediaKind::Audio);
                            let play_enabled = can_play && playable_kind;
                            let hover = if !playable_kind {
                                "Only audio and video items can be sent to a renderer"
                            } else {
                                play_hint
                            };
                            if ui
                                .add_enabled(play_enabled, egui::Button::new("▶ Play").small())
                                .on_hover_text(hover)
                                .on_disabled_hover_text(hover)
                                .clicked()
                            {
                                play_request = Some(item.id);
                            }
                            let url_enabled = base_url.is_some();
                            let copy_hover = if url_enabled {
                                "Copy the direct HTTP media URL"
                            } else {
                                "Start the media server to get a media URL"
                            };
                            if ui
                                .add_enabled(url_enabled, egui::Button::new("Copy URL").small())
                                .on_hover_text(copy_hover)
                                .on_disabled_hover_text(copy_hover)
                                .clicked()
                            {
                                if let Some(base) = &base_url {
                                    copy_url = Some(direct_media_url(base, item));
                                }
                            }
                        },
                    );
                });
            }
        });

    if let Some(media_id) = play_request {
        if let Some(udn) = playback.renderer_udn.clone() {
            let _ = app.cmd_tx.send(Command::PlayMedia {
                renderer_udn: udn,
                media_id,
            });
            app.toast = Some(Toast::ok("Sending media to renderer…"));
        }
    }
    if let Some(url) = copy_url {
        ui.ctx().copy_text(url);
        app.toast = Some(Toast::ok("Media URL copied to clipboard"));
    }
}

fn level_color_for_kind(dark: bool, kind: MediaKind) -> egui::Color32 {
    match (kind, dark) {
        (MediaKind::Video, true) => egui::Color32::from_rgb(125, 211, 252),
        (MediaKind::Video, false) => egui::Color32::from_rgb(3, 105, 161),
        (MediaKind::Audio, true) => egui::Color32::from_rgb(134, 239, 172),
        (MediaKind::Audio, false) => egui::Color32::from_rgb(22, 101, 52),
        (MediaKind::Image, true) => egui::Color32::from_rgb(253, 224, 71),
        (MediaKind::Image, false) => egui::Color32::from_rgb(146, 64, 14),
        (MediaKind::Other, _) => egui::Color32::from_rgb(148, 163, 184),
    }
}

fn header_cell(ui: &mut egui::Ui, width: f32, text: &str) {
    ui.add_sized(
        [width, 16.0],
        egui::Label::new(
            RichText::new(text)
                .size(11.5)
                .strong()
                .color(ui.visuals().weak_text_color()),
        ),
    );
}

fn selected_item_card(
    ui: &mut egui::Ui,
    app: &mut DesktopApp,
    item: &MediaItem,
    server: &ServerStatus,
    playback: &PlaybackState,
) {
    widgets::card(ui, &format!("Selected: {}", ellipsize(&item.title, 70)), |ui| {
        ui.horizontal_wrapped(|ui| {
            widgets::status_badge(ui, item.kind.label(), kind_status(item.kind));
            widgets::status_badge(ui, &item.mime, StatusKind::Neutral);
            if let Some(pn) = item.dlna_profile() {
                widgets::status_badge(ui, pn, StatusKind::Info);
            }
            if server.running {
                if let Some(base) = server.endpoint() {
                    let url = direct_media_url(&base, item);
                    if ui.small_button("Copy URL").clicked() {
                        ui.ctx().copy_text(url.clone());
                        app.toast = Some(Toast::ok("Media URL copied to clipboard"));
                    }
                    ui.add(
                        egui::Label::new(
                            RichText::new(ellipsize(&url, 80))
                                .monospace()
                                .size(11.5)
                                .color(ui.visuals().weak_text_color()),
                        )
                        .truncate(),
                    );
                }
            }
            if let Some(udn) = playback.renderer_udn.clone() {
                let can_play = server.running
                    && playback.connected
                    && matches!(item.kind, MediaKind::Video | MediaKind::Audio);
                if ui
                    .add_enabled(can_play, egui::Button::new("▶ Play on renderer"))
                    .on_hover_text("Send this item to the selected renderer")
                    .clicked()
                {
                    let _ = app.cmd_tx.send(Command::PlayMedia {
                        renderer_udn: udn,
                        media_id: item.id,
                    });
                    app.toast = Some(Toast::ok("Sending media to renderer…"));
                }
            }
        });
        egui::Grid::new("selected-item-grid")
            .num_columns(4)
            .spacing([14.0, 4.0])
            .show(ui, |ui| {
                meta_pair(ui, "Duration", &item.duration_ms.map(format_duration_ms).unwrap_or_else(|| "—".into()));
                meta_pair(ui, "Resolution", &item.resolution_label());
                ui.end_row();
                meta_pair(ui, "Codecs", &item.codecs_label());
                meta_pair(
                    ui,
                    "Container",
                    item.container.as_deref().unwrap_or("—"),
                );
                ui.end_row();
                meta_pair(
                    ui,
                    "Bitrate",
                    &item.bitrate.map(format_bitrate).unwrap_or_else(|| "—".into()),
                );
                meta_pair(
                    ui,
                    "Frame rate",
                    &item
                        .frame_rate
                        .map(|f| format!("{f:.2} fps"))
                        .unwrap_or_else(|| "—".into()),
                );
                ui.end_row();
                meta_pair(ui, "Size", &format!("{} ({} bytes)", format_bytes(item.size), item.size));
                meta_pair(ui, "Object ID", &item.object_id);
                ui.end_row();
            });
        widgets::kv_mono(ui, "Path", item.path.display().to_string());
        widgets::kv_mono(ui, "Library root", item.root.display().to_string());
    });
}

fn meta_pair(ui: &mut egui::Ui, label: &str, value: &str) {
    ui.label(
        RichText::new(label)
            .size(12.0)
            .color(ui.visuals().weak_text_color()),
    );
    ui.label(RichText::new(value).size(12.0));
}
