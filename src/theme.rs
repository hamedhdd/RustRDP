use std::sync::Arc;

use eframe::egui::{
    self, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Margin, Shadow,
    Stroke, TextStyle, ThemePreference,
};

// Windows 11 Fluent 2 Dark (Mica-inspired) Design Tokens
pub const MICA_RAIL: Color32 = Color32::from_rgb(24, 24, 26); // #18181A (NavigationView backdrop)
pub const LAYER_BG: Color32 = Color32::from_rgb(32, 32, 34); // #202022 (SolidBackgroundFillColorBase)
pub const CARD_BG: Color32 = Color32::from_rgb(43, 43, 46); // #2B2B2E (CardBackgroundFillColorDefault)
pub const CARD_FOOTER: Color32 = Color32::from_rgb(37, 38, 43); // #25262B
pub const CARD_FOOTER_HOVER: Color32 = Color32::from_rgb(47, 49, 56); // #2F3138
pub const CONTROL_BG: Color32 = Color32::from_rgb(45, 45, 48); // #2D2D30 (ControlFillColorDefault)
pub const CONTROL_HOVER: Color32 = Color32::from_rgb(56, 56, 61); // #38383D (ControlFillColorSecondary)
pub const CONTROL_ACTIVE: Color32 = Color32::from_rgb(39, 39, 43); // #27272B (ControlFillColorTertiary)
pub const SURFACE_OVERLAY: Color32 = Color32::from_rgb(44, 44, 48); // #2C2C30 (Flyout / Modal)

pub const TEXT_PRIMARY: Color32 = Color32::from_rgb(245, 245, 247); // #F5F5F7
pub const TEXT_SECONDARY: Color32 = Color32::from_rgb(194, 196, 202); // #C2C4CA
pub const TEXT_MUTED: Color32 = Color32::from_rgb(142, 144, 152); // #8E9098

pub const STROKE_SUBTLE: Color32 = Color32::from_rgba_premultiplied(255, 255, 255, 18); // ~7%
pub const STROKE_CONTROL: Color32 = Color32::from_rgba_premultiplied(255, 255, 255, 30); // ~12%
pub const STROKE_STRONG: Color32 = Color32::from_rgba_premultiplied(255, 255, 255, 52); // ~20%

/// Windows 11 Dark Mode Accent (`#60CDFF`) with high-contrast black ink (`#000000`).
pub const ACCENT: Color32 = Color32::from_rgb(96, 205, 255); // #60CDFF
pub const ACCENT_TEXT: Color32 = Color32::from_rgb(10, 12, 16);

pub const LIVE_GREEN: Color32 = Color32::from_rgb(108, 203, 95); // #6CCB5F
pub const ERR_BG: Color32 = Color32::from_rgb(68, 39, 38); // #442726
pub const ERR_BORDER: Color32 = Color32::from_rgb(142, 68, 67); // #8E4443
pub const ERR_TEXT: Color32 = Color32::from_rgb(255, 153, 164); // #FF99A4

/// Installs native Windows 11 fonts (`Segoe UI` + `Cascadia Mono`) when available,
/// and applies the Windows 11 Fluent 2 Dark visual theme.
pub fn configure_windows11_theme(ctx: &egui::Context) {
    load_native_fonts(ctx);
    // Keep Ctrl+Plus / Ctrl+Minus / Ctrl+0 free for remote RDP sessions instead of UI zoom.
    ctx.options_mut(|o| o.zoom_with_keyboard = false);

    ctx.options_mut(|o| {
        o.theme_preference = ThemePreference::Dark;
    });

    let mut style = (*ctx.style()).clone();
    style.spacing.item_spacing = egui::vec2(8.0, 8.0);
    style.spacing.button_padding = egui::vec2(12.0, 6.0);
    style.spacing.interact_size = egui::vec2(36.0, 32.0);
    style.spacing.window_margin = Margin::same(16);
    style.spacing.menu_margin = Margin::same(6);

    style.text_styles = [
        (TextStyle::Heading, FontId::new(22.0, FontFamily::Proportional)),
        (TextStyle::Body, FontId::new(13.5, FontFamily::Proportional)),
        (TextStyle::Button, FontId::new(13.0, FontFamily::Proportional)),
        (TextStyle::Small, FontId::new(11.5, FontFamily::Proportional)),
        (TextStyle::Monospace, FontId::new(12.5, FontFamily::Monospace)),
    ]
    .into();

    let mut visuals = egui::Visuals::dark();
    visuals.override_text_color = Some(TEXT_PRIMARY);
    visuals.panel_fill = LAYER_BG;
    visuals.window_fill = SURFACE_OVERLAY;
    visuals.window_corner_radius = CornerRadius::same(8);
    visuals.window_stroke = Stroke::new(1.0, STROKE_CONTROL);
    visuals.window_shadow = Shadow {
        offset: [0, 8],
        blur: 24,
        spread: 0,
        color: Color32::from_black_alpha(120),
    };
    visuals.popup_shadow = Shadow {
        offset: [0, 6],
        blur: 16,
        spread: 0,
        color: Color32::from_black_alpha(110),
    };
    visuals.extreme_bg_color = CONTROL_BG;
    visuals.faint_bg_color = CARD_BG;

    // Fluent 2 control geometry: 4px control radius, subtle 1px elevation strokes
    visuals.widgets.noninteractive.bg_fill = CARD_BG;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, STROKE_SUBTLE);
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, TEXT_SECONDARY);
    visuals.widgets.noninteractive.corner_radius = CornerRadius::same(4);

    visuals.widgets.inactive.bg_fill = CONTROL_BG;
    visuals.widgets.inactive.weak_bg_fill = CONTROL_BG;
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, STROKE_CONTROL);
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0, TEXT_PRIMARY);
    visuals.widgets.inactive.corner_radius = CornerRadius::same(4);

    visuals.widgets.hovered.bg_fill = CONTROL_HOVER;
    visuals.widgets.hovered.weak_bg_fill = CONTROL_HOVER;
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, STROKE_STRONG);
    visuals.widgets.hovered.fg_stroke = Stroke::new(1.0, TEXT_PRIMARY);
    visuals.widgets.hovered.corner_radius = CornerRadius::same(4);

    visuals.widgets.active.bg_fill = CONTROL_ACTIVE;
    visuals.widgets.active.bg_stroke = Stroke::new(1.5, ACCENT);
    visuals.widgets.active.fg_stroke = Stroke::new(1.0, TEXT_PRIMARY);
    visuals.widgets.active.corner_radius = CornerRadius::same(4);

    visuals.widgets.open.bg_fill = CONTROL_HOVER;
    visuals.widgets.open.bg_stroke = Stroke::new(1.0, ACCENT);
    visuals.widgets.open.fg_stroke = Stroke::new(1.0, TEXT_PRIMARY);
    visuals.widgets.open.corner_radius = CornerRadius::same(4);

    visuals.selection.bg_fill = Color32::from_rgba_unmultiplied(96, 205, 255, 56);
    visuals.selection.stroke = Stroke::new(1.0, ACCENT);

    style.visuals = visuals;
    ctx.set_style(style);
}

fn load_native_fonts(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();

    #[cfg(windows)]
    {
        if let Some(bytes) = read_first_existing(&[
            r"C:\Windows\Fonts\segoeui.ttf",
            r"C:\Windows\Fonts\SegUIVar.ttf",
        ]) {
            fonts
                .font_data
                .insert("segoe_ui".to_owned(), Arc::new(FontData::from_owned(bytes)));
            if let Some(family) = fonts.families.get_mut(&FontFamily::Proportional) {
                family.insert(0, "segoe_ui".to_owned());
            }
        }

        if let Some(bytes) = read_first_existing(&[
            r"C:\Windows\Fonts\CascadiaMono.ttf",
            r"C:\Windows\Fonts\consola.ttf",
        ]) {
            fonts.font_data.insert(
                "cascadia_mono".to_owned(),
                Arc::new(FontData::from_owned(bytes)),
            );
            if let Some(family) = fonts.families.get_mut(&FontFamily::Monospace) {
                family.insert(0, "cascadia_mono".to_owned());
            }
        }
    }

    ctx.set_fonts(fonts);
}

#[cfg(windows)]
fn read_first_existing(paths: &[&str]) -> Option<Vec<u8>> {
    for p in paths {
        if let Ok(bytes) = std::fs::read(p) {
            return Some(bytes);
        }
    }
    None
}
