//! Fogbreak Carmel Stone / Monterey Shale palette and Geist typography overlay for egui.
#![forbid(unsafe_code)]
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unimplemented,
    clippy::todo,
    clippy::unreachable
)]

use egui::{Color32, Context, FontFamily, FontId, Stroke, TextStyle, Visuals};
use fogbreak_craft_theme::{
    CARMEL_STONE_RGB, FOGBREAK_TEAL_RGB, FONT_FAMILY_MONO, FONT_FAMILY_SANS, MONTEREY_SHALE_RGB,
    ThemePalette, clamp_font_size, palette,
};

const fn rgb(c: [u8; 3]) -> Color32 {
    Color32::from_rgb(c[0], c[1], c[2])
}

pub const MONTEREY_SHALE: Color32 = rgb(MONTEREY_SHALE_RGB);
pub const CARMEL_STONE: Color32 = rgb(CARMEL_STONE_RGB);
pub const FOGBREAK_TEAL: Color32 = rgb(FOGBREAK_TEAL_RGB);

pub fn apply_palette(ctx: &Context, dark: bool) {
    let p: ThemePalette = palette(dark);
    let mut visuals = if dark { Visuals::dark() } else { Visuals::light() };
    let bg = rgb(p.background);
    let surface = rgb(p.surface);
    let text = rgb(p.text);
    let border = rgb(p.border);
    let accent = rgb(p.accent);

    visuals.dark_mode = p.dark;
    visuals.window_fill = surface;
    visuals.panel_fill = bg;
    visuals.faint_bg_color = bg;
    visuals.extreme_bg_color = bg;
    visuals.override_text_color = Some(text);
    visuals.warn_fg_color = rgb(p.warn);
    visuals.error_fg_color = rgb(p.bad);
    visuals.selection.bg_fill = accent;
    visuals.selection.stroke = Stroke::new(1.0, text);
    visuals.widgets.noninteractive.bg_fill = surface;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, border);
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, text);
    visuals.widgets.inactive.bg_fill = surface;
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, border);
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0, text);
    visuals.widgets.active.bg_fill = accent;
    visuals.widgets.active.fg_stroke = Stroke::new(1.0, Color32::WHITE);
    visuals.hyperlink_color = accent;
    ctx.set_visuals(visuals);
    enforce_geist_typography(ctx);
}

pub fn enforce_geist_typography(ctx: &Context) {
    let _sans_family = FONT_FAMILY_SANS;
    let _mono_family = FONT_FAMILY_MONO;
    ctx.all_styles_mut(|style| {
        for (text_style, font_id) in style.text_styles.iter_mut() {
            font_id.size = clamp_font_size(font_id.size);
            if *text_style == TextStyle::Monospace {
                font_id.family = FontFamily::Monospace;
            }
        }
        style
            .text_styles
            .entry(TextStyle::Small)
            .or_insert_with(|| FontId::new(clamp_font_size(12.0), FontFamily::Proportional))
            .size = clamp_font_size(12.0);
        style
            .text_styles
            .entry(TextStyle::Body)
            .or_insert_with(|| FontId::new(clamp_font_size(13.0), FontFamily::Proportional))
            .size = clamp_font_size(13.0);
        style
            .text_styles
            .entry(TextStyle::Button)
            .or_insert_with(|| FontId::new(clamp_font_size(13.0), FontFamily::Proportional))
            .size = clamp_font_size(13.0);
        style
            .text_styles
            .entry(TextStyle::Monospace)
            .or_insert_with(|| FontId::new(clamp_font_size(12.0), FontFamily::Monospace))
            .size = clamp_font_size(12.0);
    });
}
