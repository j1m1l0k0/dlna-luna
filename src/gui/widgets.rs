//! Reusable widgets, badges and formatting helpers for the GUI.

use eframe::egui::{self, Color32, RichText, Ui};

use crate::utils::time::now_ms;

/// Transient notification displayed in the top-right corner.
#[derive(Debug, Clone)]
pub struct Toast {
    pub message: String,
    pub error: bool,
    pub created_ms: i64,
}

impl Toast {
    pub fn ok(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            error: false,
            created_ms: now_ms(),
        }
    }

    pub fn error(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            error: true,
            created_ms: now_ms(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusKind {
    Ok,
    Warn,
    Error,
    Info,
    Neutral,
}

fn status_colors(dark: bool, kind: StatusKind) -> (Color32, Color32) {
    match (kind, dark) {
        (StatusKind::Ok, true) => (
            Color32::from_rgb(134, 239, 172),
            Color32::from_rgba_unmultiplied(34, 197, 94, 36),
        ),
        (StatusKind::Ok, false) => (
            Color32::from_rgb(22, 101, 52),
            Color32::from_rgb(220, 252, 231),
        ),
        (StatusKind::Warn, true) => (
            Color32::from_rgb(253, 224, 71),
            Color32::from_rgba_unmultiplied(234, 179, 8, 36),
        ),
        (StatusKind::Warn, false) => (
            Color32::from_rgb(146, 64, 14),
            Color32::from_rgb(254, 243, 199),
        ),
        (StatusKind::Error, true) => (
            Color32::from_rgb(252, 165, 165),
            Color32::from_rgba_unmultiplied(239, 68, 68, 44),
        ),
        (StatusKind::Error, false) => (
            Color32::from_rgb(153, 27, 27),
            Color32::from_rgb(254, 226, 226),
        ),
        (StatusKind::Info, true) => (
            Color32::from_rgb(147, 197, 253),
            Color32::from_rgba_unmultiplied(59, 130, 246, 36),
        ),
        (StatusKind::Info, false) => (
            Color32::from_rgb(30, 64, 175),
            Color32::from_rgb(219, 234, 254),
        ),
        (StatusKind::Neutral, _) => (
            if dark {
                Color32::from_rgb(226, 232, 240)
            } else {
                Color32::from_rgb(30, 41, 59)
            },
            if dark {
                Color32::from_rgb(51, 65, 85)
            } else {
                Color32::from_rgb(226, 232, 240)
            },
        ),
    }
}

/// Draw a small colored pill badge.
pub fn status_badge(ui: &mut Ui, text: &str, kind: StatusKind) {
    let (fg, bg) = status_colors(ui.visuals().dark_mode, kind);
    egui::Frame {
        fill: bg,
        corner_radius: egui::CornerRadius::same(4),
        inner_margin: egui::Margin::symmetric(6, 2),
        ..Default::default()
    }
    .show(ui, |ui| {
        ui.label(RichText::new(text).color(fg).strong().size(12.0));
    });
}

/// A grouped card with a title that spans the available width.
pub fn card<R>(ui: &mut Ui, title: &str, add: impl FnOnce(&mut Ui) -> R) -> R {
    egui::Frame::group(ui.style())
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new(title).strong().size(15.0));
            ui.add_space(4.0);
            add(ui)
        })
        .inner
}

/// Shorten text to at most `max_chars` characters, appending an ellipsis.
pub fn ellipsize(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        text.to_string()
    } else if max_chars <= 1 {
        "…".to_string()
    } else {
        let mut out: String = text.chars().take(max_chars - 1).collect();
        out.push('…');
        out
    }
}

/// Small section heading inside a page.
pub fn section_title(ui: &mut Ui, text: &str) {
    ui.label(RichText::new(text).strong().size(15.0));
}

/// Muted label/value pair with a fixed label column.
pub fn kv(ui: &mut Ui, label: &str, value: impl Into<String>) {
    let value = value.into();
    ui.horizontal(|ui| {
        ui.add_sized(
            [150.0, 18.0],
            egui::Label::new(RichText::new(label).color(ui.visuals().weak_text_color())),
        );
        ui.add(egui::Label::new(value).wrap_mode(egui::TextWrapMode::Wrap));
    });
}

/// Label/value row where the value is rendered as a colored badge.
pub fn kv_badge(ui: &mut Ui, label: &str, text: &str, kind: StatusKind) {
    ui.horizontal(|ui| {
        ui.add_sized(
            [150.0, 18.0],
            egui::Label::new(RichText::new(label).color(ui.visuals().weak_text_color())),
        );
        status_badge(ui, text, kind);
    });
}

/// Color used for a log level token.
pub fn level_color(dark: bool, level: crate::utils::logging::LogLevel) -> Color32 {
    use crate::utils::logging::LogLevel;
    match (level, dark) {
        (LogLevel::Error, _) => Color32::from_rgb(248, 113, 113),
        (LogLevel::Warn, true) => Color32::from_rgb(250, 204, 21),
        (LogLevel::Warn, false) => Color32::from_rgb(161, 98, 7),
        (LogLevel::Info, true) => Color32::from_rgb(125, 211, 252),
        (LogLevel::Info, false) => Color32::from_rgb(3, 105, 161),
        (LogLevel::Debug, true) => Color32::from_rgb(196, 181, 253),
        (LogLevel::Debug, false) => Color32::from_rgb(109, 40, 217),
        (LogLevel::Trace, _) => Color32::from_rgb(148, 163, 184),
    }
}

/// Label/value pair where the value is rendered in monospace (paths, URLs, IDs).
pub fn kv_mono(ui: &mut Ui, label: &str, value: impl Into<String>) {
    let value = value.into();
    ui.horizontal(|ui| {
        ui.add_sized(
            [150.0, 18.0],
            egui::Label::new(RichText::new(label).color(ui.visuals().weak_text_color())),
        );
        ui.add(
            egui::Label::new(RichText::new(value).monospace())
                .wrap_mode(egui::TextWrapMode::Wrap),
        );
    });
}

/// Small button that copies text to the clipboard.
pub fn copy_button(ui: &mut Ui, text: &str) {
    if ui.small_button("Copy").on_hover_text("Copy to clipboard").clicked() {
        ui.ctx().copy_text(text.to_string());
    }
}

/// Muted helper text.
pub fn hint(ui: &mut Ui, text: &str) {
    ui.label(
        RichText::new(text)
            .size(12.0)
            .color(ui.visuals().weak_text_color()),
    );
}

/// Render an inline error/warning/success line.
pub fn notice(ui: &mut Ui, text: &str, kind: StatusKind) {
    let (fg, bg) = status_colors(ui.visuals().dark_mode, kind);
    egui::Frame {
        fill: bg,
        corner_radius: egui::CornerRadius::same(5),
        inner_margin: egui::Margin::symmetric(8, 5),
        ..Default::default()
    }
    .show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.add(
            egui::Label::new(RichText::new(text).color(fg))
                .wrap_mode(egui::TextWrapMode::Wrap),
        );
    });
}

/// Open a directory in the operating system's file manager.
pub fn open_folder(path: &std::path::Path) -> Result<(), String> {
    #[cfg(windows)]
    let mut cmd = {
        let mut c = std::process::Command::new("explorer");
        c.arg(path);
        c
    };
    #[cfg(target_os = "macos")]
    let mut cmd = {
        let mut c = std::process::Command::new("open");
        c.arg(path);
        c
    };
    #[cfg(all(unix, not(target_os = "macos")))]
    let mut cmd = {
        let mut c = std::process::Command::new("xdg-open");
        c.arg(path);
        c
    };
    cmd.spawn()
        .map(|_| ())
        .map_err(|e| format!("could not launch file manager: {e}"))
}

/// Draw the transient toast in the top-right corner.
pub fn show_toast(ctx: &egui::Context, toast: &mut Option<Toast>) {
    let Some(current) = toast.as_ref() else {
        return;
    };
    if now_ms() - current.created_ms > 5000 {
        *toast = None;
        return;
    }
    let kind = if current.error {
        StatusKind::Error
    } else {
        StatusKind::Ok
    };
    let dark = ctx.style().visuals.dark_mode;
    let (fg, bg) = match (kind, dark) {
        (StatusKind::Ok, true) => (
            Color32::from_rgb(134, 239, 172),
            Color32::from_rgb(20, 56, 38),
        ),
        (StatusKind::Ok, false) => (
            Color32::from_rgb(22, 101, 52),
            Color32::from_rgb(220, 252, 231),
        ),
        (StatusKind::Error, true) => (
            Color32::from_rgb(252, 165, 165),
            Color32::from_rgb(68, 24, 24),
        ),
        _ => (
            Color32::from_rgb(153, 27, 27),
            Color32::from_rgb(254, 226, 226),
        ),
    };
    let message = current.message.clone();
    egui::Area::new(egui::Id::new("app-toast"))
        .anchor(egui::Align2::RIGHT_TOP, [-18.0, 64.0])
        .order(egui::Order::Foreground)
        .show(ctx, |ui| {
            egui::Frame {
                fill: bg,
                stroke: egui::Stroke::new(1.0_f32, fg),
                corner_radius: egui::CornerRadius::same(6),
                inner_margin: egui::Margin::symmetric(12, 8),
                ..Default::default()
            }
            .show(ui, |ui| {
                ui.set_max_width(460.0);
                ui.horizontal(|ui| {
                    ui.add(
                        egui::Label::new(RichText::new(&message).color(fg).strong())
                            .wrap_mode(egui::TextWrapMode::Wrap),
                    );
                    if ui.small_button("Dismiss").clicked() {
                        *toast = None;
                    }
                });
            });
        });
}
