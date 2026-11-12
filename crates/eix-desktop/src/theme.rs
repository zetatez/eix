//! The desktop palette and egui styling.
//!
//! The default follows the current Codex desktop look: a near-black canvas,
//! a slightly lighter rail, neutral grey text, hairline borders and rounded
//! controls. Colour is reserved for state (running, waiting, errors) and for
//! the one interactive accent, rather than tinting large surfaces.

use egui::{Color32, CornerRadius, FontFamily, FontId, Shadow, Stroke, TextStyle, Visuals};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Dark,
    Light,
}

impl Mode {
    pub fn name(self) -> &'static str {
        match self {
            Mode::Dark => "dark",
            Mode::Light => "light",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "dark" => Some(Mode::Dark),
            "light" => Some(Mode::Light),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Theme {
    pub mode: Mode,
    pub bg: Color32,
    pub panel: Color32,
    pub card: Color32,
    pub raised: Color32,
    pub border: Color32,
    pub border_strong: Color32,
    pub text: Color32,
    pub muted: Color32,
    pub dim: Color32,
    pub accent: Color32,
    /// Text/icon colour placed on an accent-filled control.
    pub accent_text: Color32,
    pub accent_soft: Color32,
    pub success: Color32,
    pub warning: Color32,
    pub danger: Color32,
    pub code_bg: Color32,
    pub shadow: Color32,
}

impl Default for Theme {
    fn default() -> Self {
        Self::dark()
    }
}

impl Theme {
    pub fn light() -> Self {
        Self {
            mode: Mode::Light,
            bg: Color32::from_rgb(255, 255, 255),
            panel: Color32::from_rgb(250, 250, 250),
            card: Color32::from_rgb(255, 255, 255),
            raised: Color32::from_rgb(244, 244, 244),
            border: Color32::from_rgb(229, 229, 229),
            border_strong: Color32::from_rgb(209, 209, 209),
            text: Color32::from_rgb(23, 23, 23),
            muted: Color32::from_rgb(107, 107, 107),
            dim: Color32::from_rgb(154, 154, 154),
            accent: Color32::from_rgb(37, 99, 235),
            accent_text: Color32::from_rgb(255, 255, 255),
            accent_soft: Color32::from_rgb(238, 243, 255),
            success: Color32::from_rgb(18, 138, 84),
            warning: Color32::from_rgb(169, 106, 0),
            danger: Color32::from_rgb(192, 54, 44),
            code_bg: Color32::from_rgb(246, 246, 246),
            shadow: Color32::from_rgba_premultiplied(0, 0, 0, 18),
        }
    }

    pub fn dark() -> Self {
        Self {
            mode: Mode::Dark,
            bg: Color32::from_rgb(13, 13, 13),
            panel: Color32::from_rgb(17, 17, 17),
            card: Color32::from_rgb(23, 23, 23),
            raised: Color32::from_rgb(31, 31, 31),
            border: Color32::from_rgb(42, 42, 42),
            border_strong: Color32::from_rgb(61, 61, 61),
            text: Color32::from_rgb(236, 236, 236),
            muted: Color32::from_rgb(163, 163, 163),
            dim: Color32::from_rgb(115, 115, 115),
            accent: Color32::from_rgb(126, 166, 255),
            accent_text: Color32::from_rgb(13, 13, 13),
            accent_soft: Color32::from_rgb(26, 36, 51),
            success: Color32::from_rgb(111, 211, 154),
            warning: Color32::from_rgb(224, 176, 96),
            danger: Color32::from_rgb(240, 122, 122),
            code_bg: Color32::from_rgb(10, 10, 10),
            shadow: Color32::from_rgba_premultiplied(0, 0, 0, 110),
        }
    }

    pub fn toggle(self) -> Self {
        match self.mode {
            Mode::Dark => Self::light(),
            Mode::Light => Self::dark(),
        }
    }

    pub fn name(&self) -> &'static str {
        self.mode.name()
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Mode::parse(name).map(|mode| match mode {
            Mode::Dark => Self::dark(),
            Mode::Light => Self::light(),
        })
    }

    pub fn apply(&self, ctx: &egui::Context) {
        let mut style = (*ctx.style()).clone();
        let mut visuals = match self.mode {
            Mode::Dark => Visuals::dark(),
            Mode::Light => Visuals::light(),
        };
        visuals.override_text_color = Some(self.text);
        visuals.panel_fill = self.panel;
        visuals.window_fill = self.card;
        visuals.extreme_bg_color = self.code_bg;
        visuals.faint_bg_color = self.raised;
        visuals.code_bg_color = self.code_bg;
        visuals.window_stroke = Stroke::new(1.0_f32, self.border);
        visuals.window_corner_radius = CornerRadius::same(14);
        visuals.menu_corner_radius = CornerRadius::same(10);
        visuals.hyperlink_color = self.accent;
        visuals.warn_fg_color = self.warning;
        visuals.error_fg_color = self.danger;
        visuals.selection.bg_fill = self.accent_soft;
        visuals.selection.stroke = Stroke::new(1.0_f32, self.accent);
        visuals.window_shadow = Shadow {
            offset: [0, 8],
            blur: 28,
            spread: 0,
            color: self.shadow,
        };
        visuals.popup_shadow = Shadow {
            offset: [0, 4],
            blur: 18,
            spread: 0,
            color: self.shadow,
        };

        visuals.widgets.noninteractive.bg_fill = self.panel;
        visuals.widgets.noninteractive.weak_bg_fill = self.panel;
        visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, self.border);
        visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, self.text);
        visuals.widgets.noninteractive.corner_radius = CornerRadius::same(8);

        visuals.widgets.inactive.bg_fill = self.card;
        visuals.widgets.inactive.weak_bg_fill = self.raised;
        visuals.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, self.border);
        visuals.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, self.text);
        visuals.widgets.inactive.corner_radius = CornerRadius::same(8);

        visuals.widgets.hovered.bg_fill = self.raised;
        visuals.widgets.hovered.weak_bg_fill = self.raised;
        visuals.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, self.border_strong);
        visuals.widgets.hovered.fg_stroke = Stroke::new(1.0_f32, self.text);
        visuals.widgets.hovered.corner_radius = CornerRadius::same(8);

        visuals.widgets.active.bg_fill = self.accent_soft;
        visuals.widgets.active.weak_bg_fill = self.accent_soft;
        visuals.widgets.active.bg_stroke = Stroke::new(1.0_f32, self.accent);
        visuals.widgets.active.fg_stroke = Stroke::new(1.0_f32, self.accent);
        visuals.widgets.active.corner_radius = CornerRadius::same(8);

        visuals.widgets.open.bg_fill = self.raised;
        visuals.widgets.open.weak_bg_fill = self.raised;
        visuals.widgets.open.bg_stroke = Stroke::new(1.0_f32, self.border_strong);
        visuals.widgets.open.fg_stroke = Stroke::new(1.0_f32, self.text);
        visuals.widgets.open.corner_radius = CornerRadius::same(8);

        style.visuals = visuals;
        style.spacing.item_spacing = egui::vec2(7.0, 5.0);
        style.spacing.button_padding = egui::vec2(10.0, 5.0);
        style.spacing.interact_size.y = 24.0;
        style.spacing.scroll.bar_width = 8.0;
        style.spacing.scroll.floating = true;
        style.spacing.scroll.bar_inner_margin = 3.0;
        style.spacing.scroll.dormant_background_opacity = 0.0;
        style
            .text_styles
            .insert(TextStyle::Body, FontId::new(14.0, FontFamily::Proportional));
        style.text_styles.insert(
            TextStyle::Button,
            FontId::new(13.0, FontFamily::Proportional),
        );
        style.text_styles.insert(
            TextStyle::Small,
            FontId::new(11.5, FontFamily::Proportional),
        );
        style.text_styles.insert(
            TextStyle::Monospace,
            FontId::new(12.5, FontFamily::Monospace),
        );
        style.text_styles.insert(
            TextStyle::Heading,
            FontId::new(20.0, FontFamily::Proportional),
        );
        ctx.set_style(style);
    }
}

/// Load a system CJK font as a fallback so Chinese prompts and paths render.
pub fn install_fonts(ctx: &egui::Context) {
    let candidates = [
        "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/truetype/wqy/wqy-zenhei.ttc",
        "/usr/share/fonts/truetype/arphic/uming.ttc",
        "/System/Library/Fonts/PingFang.ttc",
        "C:\\Windows\\Fonts\\msyh.ttc",
    ];
    let Some(bytes) = candidates.iter().find_map(|path| std::fs::read(path).ok()) else {
        return;
    };

    let mut fonts = egui::FontDefinitions::default();
    fonts.font_data.insert(
        "eix-cjk".to_owned(),
        std::sync::Arc::new(egui::FontData::from_owned(bytes)),
    );
    for family in [FontFamily::Proportional, FontFamily::Monospace] {
        fonts
            .families
            .entry(family)
            .or_default()
            .push("eix-cjk".to_owned());
    }
    ctx.set_fonts(fonts);
}
