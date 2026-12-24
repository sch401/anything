use std::sync::Arc;

use eframe::egui::{self, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, Stroke, Vec2};

use crate::config::ThemeKind;

#[derive(Debug, Clone, Copy)]
pub struct ThemePalette {
    pub dark: bool,
    pub bg_chrome: Color32,
    pub bg_surface: Color32,
    pub bg_panel: Color32,
    pub bg_header: Color32,
    pub bg_hover: Color32,
    pub bg_selected: Color32,
    pub bg_pill_active: Color32,
    pub bg_match_pill: Color32,
    pub bg_bar_track: Color32,
    pub bg_bar_fill: Color32,
    pub border_subtle: Color32,
    pub border_input: Color32,
    pub accent_blue: Color32,
    pub accent_blue_dark: Color32,
    pub text_primary: Color32,
    pub text_secondary: Color32,
    pub text_muted: Color32,
    pub status_ok: Color32,
    pub status_warn: Color32,
    pub status_err: Color32,
}

impl ThemePalette {
    pub fn for_kind(kind: ThemeKind) -> Self {
        match kind {
            ThemeKind::Light => Self {
                dark: false,
                bg_chrome: Color32::from_rgb(245, 248, 252),
                bg_surface: Color32::from_rgb(255, 255, 255),
                bg_panel: Color32::from_rgb(249, 250, 251),
                bg_header: Color32::from_rgb(248, 250, 252),
                bg_hover: Color32::from_rgb(241, 245, 249),
                bg_selected: Color32::from_rgb(229, 241, 255),
                bg_pill_active: Color32::from_rgb(224, 237, 253),
                bg_match_pill: Color32::from_rgb(205, 229, 255),
                bg_bar_track: Color32::from_rgb(238, 242, 246),
                bg_bar_fill: Color32::from_rgb(59, 130, 246),
                border_subtle: Color32::from_rgb(226, 232, 240),
                border_input: Color32::from_rgb(203, 213, 225),
                accent_blue: Color32::from_rgb(0, 103, 192),
                accent_blue_dark: Color32::from_rgb(0, 78, 146),
                text_primary: Color32::from_rgb(15, 23, 42),
                text_secondary: Color32::from_rgb(71, 85, 105),
                text_muted: Color32::from_rgb(88, 104, 126),
                status_ok: Color32::from_rgb(15, 125, 83),
                status_warn: Color32::from_rgb(166, 89, 5),
                status_err: Color32::from_rgb(220, 38, 38),
            },
            ThemeKind::Dark => Self {
                dark: true,
                bg_chrome: Color32::from_rgb(24, 24, 27),
                bg_surface: Color32::from_rgb(17, 17, 20),
                bg_panel: Color32::from_rgb(22, 23, 27),
                bg_header: Color32::from_rgb(28, 29, 34),
                bg_hover: Color32::from_rgb(35, 38, 46),
                bg_selected: Color32::from_rgb(28, 52, 84),
                bg_pill_active: Color32::from_rgb(25, 55, 92),
                bg_match_pill: Color32::from_rgb(35, 76, 125),
                bg_bar_track: Color32::from_rgb(39, 39, 46),
                bg_bar_fill: Color32::from_rgb(113, 184, 255),
                border_subtle: Color32::from_rgb(45, 47, 56),
                border_input: Color32::from_rgb(63, 66, 78),
                accent_blue: Color32::from_rgb(113, 184, 255),
                accent_blue_dark: Color32::from_rgb(146, 201, 255),
                text_primary: Color32::from_rgb(241, 245, 249),
                text_secondary: Color32::from_rgb(179, 189, 204),
                text_muted: Color32::from_rgb(161, 173, 192),
                status_ok: Color32::from_rgb(34, 197, 94),
                status_warn: Color32::from_rgb(245, 158, 11),
                status_err: Color32::from_rgb(239, 68, 68),
            },
            ThemeKind::Classic => Self {
                dark: false,
                bg_chrome: Color32::from_rgb(240, 240, 240),
                bg_surface: Color32::from_rgb(255, 255, 255),
                bg_panel: Color32::from_rgb(247, 247, 247),
                bg_header: Color32::from_rgb(244, 244, 244),
                bg_hover: Color32::from_rgb(229, 243, 255),
                bg_selected: Color32::from_rgb(204, 232, 255),
                bg_pill_active: Color32::from_rgb(204, 232, 255),
                bg_match_pill: Color32::from_rgb(194, 224, 255),
                bg_bar_track: Color32::from_rgb(230, 230, 230),
                bg_bar_fill: Color32::from_rgb(0, 120, 215),
                border_subtle: Color32::from_rgb(217, 217, 217),
                border_input: Color32::from_rgb(173, 173, 173),
                accent_blue: Color32::from_rgb(0, 120, 215),
                accent_blue_dark: Color32::from_rgb(0, 90, 158),
                text_primary: Color32::from_rgb(10, 10, 10),
                text_secondary: Color32::from_rgb(68, 68, 68),
                text_muted: Color32::from_rgb(112, 112, 112),
                status_ok: Color32::from_rgb(16, 124, 16),
                status_warn: Color32::from_rgb(194, 109, 0),
                status_err: Color32::from_rgb(196, 43, 28),
            },
        }
    }
}

pub const ICON_FOLDER_FILL: Color32 = Color32::from_rgb(248, 197, 71);
pub const ICON_FOLDER_STROKE: Color32 = Color32::from_rgb(202, 138, 4);

pub fn install_fonts(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();
    #[cfg(windows)]
    if let Some(data) = std::env::var_os("LOCALAPPDATA")
        .map(std::path::PathBuf::from)
        .and_then(|root| {
            let dir = root.join(r"Microsoft\Windows\Fonts");
            std::fs::read(dir.join("SarasaUiSC-Regular.ttf"))
                .or_else(|_| std::fs::read(dir.join("PingFang-Regular.ttf"))).ok()
        })
        .or_else(|| std::fs::read(r"C:\Windows\Fonts\SarasaUiSC-Regular.ttf").ok())
        .or_else(|| std::fs::read(r"C:\Windows\Fonts\msyh.ttc").ok())
    {
        fonts.font_data.insert("interface".into(), Arc::new(FontData::from_owned(data)));
        fonts.families.entry(FontFamily::Proportional).or_default().insert(0, "interface".into());
        fonts.families.entry(FontFamily::Monospace).or_default().push("interface".into());
    }

    #[cfg(windows)]
    if let Ok(data) = std::fs::read(r"C:\Windows\Fonts\SegoeIcons.ttf")
        .or_else(|_| std::fs::read(r"C:\Windows\Fonts\segmdl2.ttf"))
    {
        fonts.font_data.insert("fluent".into(), Arc::new(FontData::from_owned(data)));
        fonts.families.insert(FontFamily::Name("fluent".into()), vec!["fluent".into()]);
    }
    ctx.set_fonts(fonts);
}

/// Hot-swaps the active `egui::Visuals` palette at runtime with zero restart required.
pub fn apply_theme(ctx: &egui::Context, kind: ThemeKind) -> ThemePalette {
    let p = ThemePalette::for_kind(kind);
    let theme = if p.dark { egui::Theme::Dark } else { egui::Theme::Light };
    ctx.set_theme(theme);
    let mut style = (*ctx.style_of(theme)).clone();
    let mut v = if p.dark {
        egui::Visuals::dark()
    } else {
        egui::Visuals::light()
    };

    style.text_styles = [
        (egui::TextStyle::Heading, egui::FontId::proportional(16.0)),
        (egui::TextStyle::Body, egui::FontId::proportional(13.0)),
        (egui::TextStyle::Button, egui::FontId::proportional(13.0)),
        (egui::TextStyle::Small, egui::FontId::proportional(12.0)),
        (egui::TextStyle::Monospace, egui::FontId::monospace(13.0)),
    ].into();
    style.spacing.interact_size.y = 26.0;
    style.spacing.icon_width = 14.0;
    style.spacing.icon_width_inner = 9.0;
    style.spacing.combo_height = 204.0;
    style.spacing.window_margin = egui::Margin::same(12);
    style.spacing.menu_margin = egui::Margin::same(7);
    v.window_fill = p.bg_surface;
    v.widgets.open.weak_bg_fill = p.bg_pill_active;
    v.widgets.open.bg_stroke = Stroke::NONE;
    v.widgets.open.fg_stroke = Stroke::new(1.0, p.accent_blue);
    v.window_highlight_topmost = false;
    v.hyperlink_color = p.accent_blue;
    v.error_fg_color = p.status_err;
    v.warn_fg_color = p.status_warn;
    v.panel_fill = p.bg_chrome;
    v.extreme_bg_color = p.bg_surface;
    v.faint_bg_color = p.bg_panel;
    v.code_bg_color = p.bg_panel;

    v.window_stroke = Stroke::new(1.0, p.border_input);
    v.window_corner_radius = CornerRadius::same(9);
    v.window_shadow = egui::epaint::Shadow {
        offset: [0, 4], blur: 18, spread: 0,
        color: Color32::from_black_alpha(if p.dark { 78 } else { 32 }),
    };
    v.popup_shadow = v.window_shadow;

    v.selection.bg_fill = p.bg_selected;
    v.selection.stroke = Stroke::new(1.0, p.accent_blue);

    v.widgets.noninteractive.bg_fill = p.bg_chrome;
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, p.border_subtle);
    v.widgets.noninteractive.fg_stroke = Stroke::new(1.0, p.text_primary);
    v.widgets.noninteractive.corner_radius = CornerRadius::same(4);

    v.widgets.inactive.bg_fill = p.bg_surface;
    v.widgets.inactive.weak_bg_fill = p.bg_panel;
    v.widgets.inactive.bg_stroke = Stroke::new(1.0, p.border_input);
    v.widgets.inactive.fg_stroke = Stroke::new(1.0, p.text_primary);
    v.widgets.inactive.corner_radius = CornerRadius::same(5);

    v.widgets.hovered.bg_fill = p.bg_hover;
    v.widgets.hovered.weak_bg_fill = p.bg_hover;
    v.widgets.hovered.bg_stroke = Stroke::new(1.0, p.border_input);
    v.widgets.hovered.fg_stroke = Stroke::new(1.0, p.text_primary);
    v.widgets.hovered.corner_radius = CornerRadius::same(6);

    v.widgets.active.bg_fill = p.bg_selected;
    v.widgets.active.weak_bg_fill = p.bg_selected;
    v.widgets.active.bg_stroke = Stroke::new(1.0, p.accent_blue_dark);
    v.widgets.active.fg_stroke = Stroke::new(1.0, p.text_primary);
    v.widgets.active.corner_radius = CornerRadius::same(6);

    style.visuals = v;
    style.spacing.item_spacing = Vec2::new(8.0, 5.0);
    style.spacing.button_padding = Vec2::new(10.0, 4.0);
    style.spacing.scroll = egui::style::ScrollStyle {
        bar_width: 9.0,
        ..Default::default()
    };

    ctx.set_style_of(theme, style);
    p
}
