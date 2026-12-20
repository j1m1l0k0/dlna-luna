//! Visual theme for the desktop UI.

use eframe::egui::{self, Color32};

/// Apply the dark or light theme with a compact, desktop-friendly spacing.
pub fn apply(ctx: &egui::Context, dark: bool) {
    let mut visuals = if dark {
        egui::Visuals::dark()
    } else {
        egui::Visuals::light()
    };
    if dark {
        visuals.panel_fill = Color32::from_rgb(20, 23, 30);
        visuals.window_fill = Color32::from_rgb(26, 30, 39);
        visuals.faint_bg_color = Color32::from_rgb(30, 35, 46);
        visuals.extreme_bg_color = Color32::from_rgb(13, 15, 20);
        visuals.selection.bg_fill = Color32::from_rgb(38, 99, 199);
        visuals.hyperlink_color = Color32::from_rgb(110, 168, 254);
    } else {
        visuals.panel_fill = Color32::from_rgb(244, 246, 250);
        visuals.window_fill = Color32::from_rgb(255, 255, 255);
        visuals.faint_bg_color = Color32::from_rgb(234, 238, 245);
        visuals.extreme_bg_color = Color32::from_rgb(255, 255, 255);
        visuals.selection.bg_fill = Color32::from_rgb(37, 99, 235);
        visuals.hyperlink_color = Color32::from_rgb(29, 78, 216);
    }
    ctx.set_visuals(visuals);

    let mut style = (*ctx.style()).clone();
    style.spacing.item_spacing = egui::vec2(8.0, 6.0);
    style.spacing.button_padding = egui::vec2(10.0, 5.0);
    style.spacing.interact_size.y = 26.0;
    ctx.set_style(style);
}
