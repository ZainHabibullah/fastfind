//! Look and feel: the Windows 11 (Fluent) look, in light and dark. The
//! window follows the system setting unless the user picked a theme. The
//! palettes are applied to egui's styles at startup; custom drawing (search
//! field, drive list, tabs, details pane) reads the same palette.

use eframe::egui::{
    self, Color32, CornerRadius, FontFamily, FontId, Margin, Shadow, Stroke, TextStyle, Theme, Vec2,
};

#[derive(Clone, Copy, Debug)]
pub struct Palette {
    /// Window background (the "Mica" grey).
    pub bg: Color32,
    /// Content card on the background.
    pub card: Color32,
    /// Text boxes and standard buttons.
    pub field: Color32,
    pub field_border: Color32,
    pub accent: Color32,
    /// Text on an accent-filled button.
    pub on_accent: Color32,
    pub text: Color32,
    pub text_strong: Color32,
    pub text_dim: Color32,
    pub text_faint: Color32,
    /// Hover fill on the window background (drive list, tabs).
    pub hover_bg: Color32,
    /// Hover fill on the card (rows).
    pub hover: Color32,
    pub selected: Color32,
    pub separator: Color32,
    pub match_text: Color32,
    /// Background of the rounded tag behind matched text.
    pub match_bg: Color32,
    /// Matched text in the folder column (no tag).
    pub match_path: Color32,
    pub folder: Color32,
    pub file: Color32,
    pub ok: Color32,
    pub info: Color32,
    pub warn: Color32,
    pub error: Color32,
}

const fn rgb(r: u8, g: u8, b: u8) -> Color32 {
    Color32::from_rgb(r, g, b)
}

pub const DARK: Palette = Palette {
    bg: rgb(32, 32, 32),
    card: rgb(43, 43, 43),
    field: rgb(45, 45, 45),
    field_border: rgb(62, 62, 62),
    accent: rgb(96, 205, 255),
    on_accent: rgb(0, 38, 61),
    text: rgb(255, 255, 255),
    text_strong: rgb(255, 255, 255),
    text_dim: rgb(200, 200, 200),
    text_faint: rgb(157, 157, 157),
    hover_bg: rgb(45, 45, 45),
    hover: rgb(52, 52, 52),
    selected: rgb(47, 61, 72),
    separator: rgb(58, 58, 58),
    match_text: rgb(255, 224, 138),
    match_bg: rgb(92, 74, 18),
    match_path: rgb(226, 190, 110),
    folder: rgb(240, 184, 64),
    file: rgb(170, 170, 170),
    ok: rgb(108, 203, 95),
    info: rgb(96, 205, 255),
    warn: rgb(252, 185, 0),
    error: rgb(255, 153, 164),
};

pub const LIGHT: Palette = Palette {
    bg: rgb(243, 243, 243),
    card: rgb(255, 255, 255),
    field: rgb(255, 255, 255),
    field_border: rgb(224, 224, 224),
    accent: rgb(0, 95, 184),
    on_accent: rgb(255, 255, 255),
    text: rgb(27, 27, 27),
    text_strong: rgb(0, 0, 0),
    text_dim: rgb(92, 92, 92),
    text_faint: rgb(112, 112, 112),
    hover_bg: rgb(234, 234, 234),
    hover: rgb(245, 245, 245),
    selected: rgb(232, 240, 249),
    separator: rgb(229, 229, 229),
    match_text: rgb(92, 61, 0),
    match_bg: rgb(253, 231, 168),
    match_path: rgb(150, 84, 0),
    folder: rgb(232, 165, 48),
    file: rgb(118, 118, 118),
    ok: rgb(15, 123, 15),
    info: rgb(0, 95, 184),
    warn: rgb(157, 93, 0),
    error: rgb(196, 43, 28),
};

pub fn palette(dark: bool) -> &'static Palette {
    if dark {
        &DARK
    } else {
        &LIGHT
    }
}

/// Height of one result row.
pub const ROW_HEIGHT: f32 = 32.0;
/// Font size of the search field.
pub const SEARCH_FONT: f32 = 14.0;
/// Corner radius of controls / of cards and menus (Windows 11 values).
pub const RADIUS: u8 = 4;
pub const CARD_RADIUS: u8 = 8;

pub fn install(ctx: &egui::Context) {
    // FASTFIND_THEME=light|dark, else the saved choice, else the system.
    let dark = match std::env::var("FASTFIND_THEME").as_deref() {
        Ok("light") => Some(false),
        Ok("dark") => Some(true),
        _ => crate::settings::load().theme,
    };
    match dark {
        Some(true) => ctx.set_theme(egui::ThemePreference::Dark),
        Some(false) => ctx.set_theme(egui::ThemePreference::Light),
        None => {}
    }
    for (theme, p) in [(Theme::Dark, &DARK), (Theme::Light, &LIGHT)] {
        ctx.style_mut_of(theme, |s| {
            s.text_styles = [
                (
                    TextStyle::Heading,
                    FontId::new(20.0, FontFamily::Proportional),
                ),
                (TextStyle::Body, FontId::new(14.0, FontFamily::Proportional)),
                (
                    TextStyle::Button,
                    FontId::new(14.0, FontFamily::Proportional),
                ),
                (
                    TextStyle::Small,
                    FontId::new(12.0, FontFamily::Proportional),
                ),
                (
                    TextStyle::Monospace,
                    FontId::new(13.0, FontFamily::Monospace),
                ),
            ]
            .into();
            s.spacing.item_spacing = Vec2::new(8.0, 4.0);
            s.spacing.button_padding = Vec2::new(11.0, 5.0);
            s.spacing.menu_margin = Margin::same(4);
            s.spacing.interact_size.y = 32.0;
            // A slim, always-visible scroll bar (the list can be millions long).
            s.spacing.scroll = egui::style::ScrollStyle::solid();
            s.spacing.scroll.bar_width = 8.0;
            s.spacing.scroll.bar_inner_margin = 2.0;
            s.spacing.scroll.handle_min_length = 28.0;

            let v = &mut s.visuals;
            v.panel_fill = p.bg;
            v.window_fill = p.card;
            v.extreme_bg_color = p.card;
            v.faint_bg_color = p.card;
            v.override_text_color = None;
            v.hyperlink_color = p.accent;
            v.warn_fg_color = p.warn;
            v.error_fg_color = p.error;
            v.selection.bg_fill = p.accent.gamma_multiply(0.35);
            v.selection.stroke = Stroke::new(1.0, p.accent);
            v.window_corner_radius = CornerRadius::same(CARD_RADIUS);
            v.menu_corner_radius = CornerRadius::same(CARD_RADIUS);
            v.window_stroke = Stroke::new(1.0, p.separator);
            let shadow_alpha = if theme == Theme::Dark { 110 } else { 36 };
            v.popup_shadow = Shadow {
                offset: [0, 8],
                blur: 16,
                spread: 0,
                color: Color32::from_black_alpha(shadow_alpha),
            };

            let w = &mut v.widgets;
            w.noninteractive.bg_fill = p.bg;
            w.noninteractive.weak_bg_fill = p.bg;
            w.noninteractive.bg_stroke = Stroke::new(1.0, p.separator);
            w.noninteractive.fg_stroke = Stroke::new(1.0, p.text);
            // Standard Windows buttons: a filled, bordered control.
            for (wv, fill) in [
                (&mut w.inactive, p.field),
                (&mut w.hovered, p.hover),
                (&mut w.active, p.hover_bg),
                (&mut w.open, p.hover),
            ] {
                wv.bg_fill = fill;
                wv.weak_bg_fill = fill;
                wv.bg_stroke = Stroke::new(1.0, p.field_border);
                wv.fg_stroke = Stroke::new(1.0, p.text);
                wv.corner_radius = CornerRadius::same(RADIUS);
                wv.expansion = 0.0;
            }

            let t = &mut v.table;
            t.striped = false;
            t.stripe_fill = Some(p.card);
            t.header_fill = p.card;
            t.hovered_row_fill = Some(p.hover);
            t.selected_row_fill = Some(p.selected);
            t.outer_stroke = Stroke::NONE;
            t.header_stroke = Stroke::new(1.0, p.separator);
            t.row_stroke = Stroke::NONE;
            t.column_stroke = Stroke::NONE;
            t.resize_stroke = Some(Stroke::new(1.0, p.separator));
            t.cell_margin = Margin::symmetric(8, 0);
        });
    }
}

/// Makes the native title bar follow the app's theme (dark title bar in
/// dark mode on Windows 10 1809+ and 11).
pub fn sync_title_bar(ctx: &egui::Context, dark: bool) {
    ctx.send_viewport_cmd(egui::ViewportCommand::SetTheme(if dark {
        egui::SystemTheme::Dark
    } else {
        egui::SystemTheme::Light
    }));
}

/// The window icon (the same art as the icon embedded in the exe file).
pub fn app_icon() -> egui::IconData {
    const N: usize = 64;
    egui::IconData {
        rgba: crate::icon_art::rgba(N),
        width: N as u32,
        height: N as u32,
    }
}
