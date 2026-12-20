//! In-app directory browser used to add media folders.
//!
//! Avoids a native file-dialog dependency so the same code works on Windows
//! and Linux with any desktop environment.

use std::path::PathBuf;

use eframe::egui::{self, RichText};

pub struct FolderPicker {
    pub open: bool,
    current: PathBuf,
    path_input: String,
    entries: Vec<PathBuf>,
    error: Option<String>,
}

impl Default for FolderPicker {
    fn default() -> Self {
        Self {
            open: false,
            current: PathBuf::new(),
            path_input: String::new(),
            entries: Vec::new(),
            error: None,
        }
    }
}

fn fallback_dir() -> PathBuf {
    dirs::home_dir()
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."))
}

impl FolderPicker {
    pub fn open_at(&mut self, start: PathBuf) {
        let start = if start.is_dir() {
            start
        } else {
            fallback_dir()
        };
        self.open = true;
        self.navigate(start);
    }

    fn navigate(&mut self, dir: PathBuf) {
        match std::fs::read_dir(&dir) {
            Ok(reader) => {
                let mut entries: Vec<PathBuf> = Vec::new();
                for entry in reader.flatten() {
                    let path = entry.path();
                    if path.is_dir() {
                        entries.push(path);
                    }
                }
                entries.sort_by_key(|p| {
                    p.file_name()
                        .map(|n| n.to_string_lossy().to_ascii_lowercase())
                        .unwrap_or_default()
                });
                self.current = dir;
                self.path_input = self.current.display().to_string();
                self.entries = entries;
                self.error = None;
            }
            Err(err) => {
                self.error = Some(format!("Cannot open {}: {err}", dir.display()));
            }
        }
    }

    /// Draw the picker window. Returns `Some(path)` when the user confirms.
    pub fn show(&mut self, ctx: &egui::Context) -> Option<PathBuf> {
        if !self.open {
            return None;
        }
        let mut chosen = None;
        let mut open = true;
        egui::Window::new("Select folder")
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .default_width(620.0)
            .default_height(480.0)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    if ui.button("Up").clicked() {
                        if let Some(parent) = self.current.parent() {
                            self.navigate(parent.to_path_buf());
                        }
                    }
                    let response = ui.add(
                        egui::TextEdit::singleline(&mut self.path_input)
                            .desired_width(400.0)
                            .hint_text("Type a folder path and press Enter"),
                    );
                    let enter = response.lost_focus()
                        && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    if ui.button("Go").clicked() || enter {
                        let typed = PathBuf::from(self.path_input.trim());
                        if typed.is_dir() {
                            self.navigate(typed);
                        } else {
                            self.error = Some(format!("Not a folder: {}", typed.display()));
                        }
                    }
                });

                #[cfg(windows)]
                {
                    ui.horizontal_wrapped(|ui| {
                        for letter in b'A'..=b'Z' {
                            let drive = format!("{}:\\", letter as char);
                            if std::path::Path::new(&drive).exists()
                                && ui.small_button(format!("{}:", letter as char)).clicked()
                            {
                                self.navigate(PathBuf::from(&drive));
                            }
                        }
                    });
                }

                if let Some(err) = &self.error {
                    ui.colored_label(ui.visuals().error_fg_color, err);
                }
                ui.separator();

                let mut navigate_to: Option<PathBuf> = None;
                egui::ScrollArea::vertical()
                    .id_salt("folder-picker-list")
                    .auto_shrink([false, false])
                    .max_height(300.0)
                    .show(ui, |ui| {
                        if self.entries.is_empty() {
                            ui.label(
                                RichText::new("(no subfolders)")
                                    .color(ui.visuals().weak_text_color()),
                            );
                        }
                        for entry in &self.entries {
                            let name = entry
                                .file_name()
                                .map(|n| n.to_string_lossy().to_string())
                                .unwrap_or_default();
                            if ui.selectable_label(false, format!("{name}/")).clicked() {
                                navigate_to = Some(entry.clone());
                            }
                        }
                    });
                if let Some(dir) = navigate_to {
                    self.navigate(dir);
                }

                ui.separator();
                ui.horizontal(|ui| {
                    if ui.button("Select this folder").clicked() {
                        chosen = Some(self.current.clone());
                        self.open = false;
                    }
                    if ui.button("Cancel").clicked() {
                        self.open = false;
                    }
                    ui.add(
                        egui::Label::new(
                            RichText::new(self.current.display().to_string())
                                .monospace()
                                .size(12.0),
                        )
                        .truncate(),
                    );
                });
            });
        if !open {
            self.open = false;
        }
        chosen
    }
}
