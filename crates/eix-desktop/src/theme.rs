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

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Theme {
    pub mode: Mode,
    /// Scale applied to text drawn inside the transcript/markdown tree.
    /// The rest of the shell keeps its compact size.
    pub text_scale: f32,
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
            text_scale: 1.0,
            bg: Color32::from_rgb(250, 250, 251),
            panel: Color32::from_rgb(246, 246, 248),
            card: Color32::from_rgb(255, 255, 255),
            raised: Color32::from_rgb(241, 242, 244),
            border: Color32::from_rgb(231, 232, 236),
            border_strong: Color32::from_rgb(207, 210, 216),
            text: Color32::from_rgb(20, 22, 26),
            muted: Color32::from_rgb(102, 107, 115),
            dim: Color32::from_rgb(151, 156, 165),
            accent: Color32::from_rgb(43, 98, 228),
            accent_text: Color32::from_rgb(255, 255, 255),
            accent_soft: Color32::from_rgb(238, 243, 255),
            success: Color32::from_rgb(18, 138, 84),
            warning: Color32::from_rgb(169, 106, 0),
            danger: Color32::from_rgb(192, 54, 44),
            code_bg: Color32::from_rgb(246, 247, 249),
            shadow: Color32::from_rgba_premultiplied(0, 0, 0, 12),
        }
    }

    pub fn dark() -> Self {
        Self {
            mode: Mode::Dark,
            text_scale: 1.0,
            bg: Color32::from_rgb(10, 11, 13),
            panel: Color32::from_rgb(14, 15, 18),
            card: Color32::from_rgb(19, 21, 25),
            raised: Color32::from_rgb(28, 31, 37),
            border: Color32::from_rgb(37, 40, 46),
            border_strong: Color32::from_rgb(54, 59, 67),
            text: Color32::from_rgb(232, 234, 238),
            muted: Color32::from_rgb(157, 162, 171),
            dim: Color32::from_rgb(108, 114, 124),
            accent: Color32::from_rgb(124, 162, 255),
            accent_text: Color32::from_rgb(10, 12, 16),
            accent_soft: Color32::from_rgb(25, 35, 55),
            success: Color32::from_rgb(98, 206, 150),
            warning: Color32::from_rgb(226, 177, 92),
            danger: Color32::from_rgb(238, 116, 116),
            code_bg: Color32::from_rgb(8, 9, 11),
            shadow: Color32::from_rgba_premultiplied(0, 0, 0, 110),
        }
    }

    pub fn toggle(self) -> Self {
        match self.mode {
            Mode::Dark => Self::light(),
            Mode::Light => Self::dark(),
        }
    }

    /// A copy whose transcript text scales without touching shell chrome.
    pub fn scaled(mut self, scale: f32) -> Self {
        self.text_scale = if scale.is_finite() {
            scale.clamp(0.8, 1.8)
        } else {
            1.0
        };
        self
    }

    /// Scale an explicit pixel size used inside the conversation.
    pub fn size(&self, base: f32) -> f32 {
        base * self.text_scale
    }

    pub fn proportional(&self, base: f32) -> FontId {
        FontId::proportional(self.size(base))
    }

    pub fn monospace(&self, base: f32) -> FontId {
        FontId::monospace(self.size(base))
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
        style.spacing.item_spacing = egui::vec2(8.0, 6.0);
        style.spacing.button_padding = egui::vec2(12.0, 5.0);
        style.spacing.interact_size.y = 26.0;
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

/// Load the font fallbacks the shell depends on: a monospace face for the
/// small glyph icons (chevrons, arrows, dots) that the proportional face
/// lacks, and a system CJK font so Chinese prompts and paths render.
pub fn install_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    // The bundled proportional font has no `⇤ ▸ ▾` and friends; without this
    // fallback those labels render as tofu boxes.
    if let Some(family) = fonts.families.get_mut(&FontFamily::Proportional) {
        family.insert(1, "Hack".to_owned());
    }

    let candidates = [
        "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/truetype/wqy/wqy-zenhei.ttc",
        "/usr/share/fonts/truetype/arphic/uming.ttc",
        "/System/Library/Fonts/PingFang.ttc",
        "C:\\Windows\\Fonts\\msyh.ttc",
    ];
    if let Some(bytes) = candidates.iter().find_map(|path| std::fs::read(path).ok()) {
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
    }
    ctx.set_fonts(fonts);
}

#[cfg(test)]
mod tests {
    use super::{Mode, Theme};

    #[test]
    fn mode_names_round_trip_and_parse_case_insensitively() {
        assert_eq!(Mode::Dark.name(), "dark");
        assert_eq!(Mode::parse("  LIGHT "), Some(Mode::Light));
        assert_eq!(Mode::parse("sepia"), None);
        assert_eq!(Theme::from_name("dark").unwrap().mode, Mode::Dark);
        assert!(Theme::from_name("nope").is_none());
    }

    #[test]
    fn toggle_swaps_the_palette() {
        let dark = Theme::dark();
        assert_eq!(dark.toggle().mode, Mode::Light);
        assert_eq!(dark.toggle().toggle().mode, Mode::Dark);
    }

    #[test]
    fn scaled_clamps_to_the_documented_range() {
        let theme = Theme::dark().scaled(9.0);
        assert_eq!(theme.text_scale, 1.8);
        assert_eq!(Theme::dark().scaled(0.1).text_scale, 0.8);
        assert_eq!(Theme::dark().scaled(f32::NAN).text_scale, 1.0);
    }

    #[test]
    fn text_scale_only_touches_transcript_sizes() {
        let theme = Theme::dark().scaled(1.5);
        assert!((theme.size(10.0) - 15.0).abs() < 1e-4);
        assert_eq!(theme.monospace(10.0).size, 15.0);
    }
}
