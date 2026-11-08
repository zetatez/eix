//! Colors used by the transcript, approval cards and tool output.
//!
//! Historically these were sampled from the embedded editor's colorscheme. The
//! prompt is a self-contained Vim-style editor now, so the struct is a plain
//! optional palette: every consumer falls back to a fixed color when a field is
//! `None`.

use std::collections::HashSet;
use std::sync::{Mutex, OnceLock};

use ratatui::style::Color;

use eix_core::{ThemeColor, ThemeConfig};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Theme {
    /// Whole-terminal background. Only set when the chosen palette has a
    /// `background` slot, so the fallback stays "whatever the terminal is
    /// already using".
    pub background: Option<Color>,
    pub normal: Option<Color>,
    pub comment: Option<Color>,
    pub string: Option<Color>,
    pub function: Option<Color>,
    pub error: Option<Color>,
    pub diff_add: Option<Color>,
    pub diff_delete: Option<Color>,
    /// Bubble/menu background.
    pub panel: Option<Color>,
    /// Alternate-row tint, for palettes that stand for ruled paper. `None`
    /// keeps the page flat.
    pub stripe: Option<Color>,
    /// Name of the preset or custom palette this came from, if any.
    pub preset: Option<&'static str>,
}

impl Theme {
    /// Build a palette from config. `preset` names a built-in palette or an
    /// entry in `[theme.custom]`; a slot the chosen palette leaves unset falls
    /// back to the color its consumer uses without any theme.
    ///
    /// Colors are parsed by `[theme]` validation at load time, so a typo is a
    /// startup error rather than a slot that keeps its fallback.
    pub fn from_config(config: &ThemeConfig) -> Self {
        let source = config.source();
        let slot = |name: &str| {
            source
                .as_ref()
                .and_then(|source| source.slot(name))
                .and_then(parse_color)
        };
        Self {
            background: slot("background"),
            normal: slot("normal"),
            comment: slot("comment"),
            string: slot("string"),
            function: slot("function"),
            error: slot("error"),
            diff_add: slot("diff_add"),
            diff_delete: slot("diff_delete"),
            panel: slot("panel"),
            stripe: slot("stripe"),
            preset: source.as_ref().map(|source| intern(source.name())),
        }
    }
}

/// `Theme` is `Copy` and travels by value through every draw call, so the name
/// stays a `&'static str` even when it came from `[theme.custom]`. Names are
/// interned once each, which bounds the leak to the number of distinct palettes
/// a session ever selects.
fn intern(name: &str) -> &'static str {
    static NAMES: OnceLock<Mutex<HashSet<&'static str>>> = OnceLock::new();
    let mut names = NAMES
        .get_or_init(|| Mutex::new(HashSet::new()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(name) = names.get(name) {
        return name;
    }
    let leaked: &'static str = Box::leak(name.to_string().into_boxed_str());
    names.insert(leaked);
    leaked
}

/// Parse `#rrggbb`, an ANSI index, or a common color name.
pub fn parse_color(value: &str) -> Option<Color> {
    Some(match ThemeColor::parse(value)? {
        ThemeColor::Black => Color::Black,
        ThemeColor::Red => Color::Red,
        ThemeColor::Green => Color::Green,
        ThemeColor::Yellow => Color::Yellow,
        ThemeColor::Blue => Color::Blue,
        ThemeColor::Magenta => Color::Magenta,
        ThemeColor::Cyan => Color::Cyan,
        ThemeColor::Gray => Color::Gray,
        ThemeColor::DarkGray => Color::DarkGray,
        ThemeColor::White => Color::White,
        ThemeColor::LightRed => Color::LightRed,
        ThemeColor::LightGreen => Color::LightGreen,
        ThemeColor::LightYellow => Color::LightYellow,
        ThemeColor::LightBlue => Color::LightBlue,
        ThemeColor::LightMagenta => Color::LightMagenta,
        ThemeColor::LightCyan => Color::LightCyan,
        ThemeColor::Rgb(red, green, blue) => Color::Rgb(red, green, blue),
        ThemeColor::Indexed(index) => Color::Indexed(index),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_names_hex_and_indices() {
        assert_eq!(parse_color("cyan"), Some(Color::Cyan));
        assert_eq!(parse_color("dark-grey"), Some(Color::DarkGray));
        assert_eq!(parse_color("#0a0b0c"), Some(Color::Rgb(10, 11, 12)));
        assert_eq!(parse_color("123"), Some(Color::Indexed(123)));
        assert_eq!(parse_color("not-a-color"), None);
    }

    #[test]
    fn every_builtin_preset_resolves_all_slots() {
        for preset in eix_core::THEME_PRESETS {
            let theme = Theme::from_config(&ThemeConfig {
                preset: Some(preset.name.to_string()),
                ..Default::default()
            });
            assert_eq!(theme.preset, Some(preset.name));
            for (slot, color) in [
                ("background", theme.background),
                ("normal", theme.normal),
                ("comment", theme.comment),
                ("string", theme.string),
                ("function", theme.function),
                ("error", theme.error),
                ("diff_add", theme.diff_add),
                ("diff_delete", theme.diff_delete),
                ("panel", theme.panel),
            ] {
                assert!(color.is_some(), "{} did not resolve {slot}", preset.name);
            }
        }
    }

    #[test]
    fn custom_palettes_resolve_without_inventing_slots() {
        let custom = eix_core::CustomTheme {
            background: Some("#fbfaf6".into()),
            normal: Some("#1b1a17".into()),
            function: Some("blue".into()),
            panel: Some("235".into()),
            ..Default::default()
        };
        let theme = Theme::from_config(&ThemeConfig {
            preset: Some("Journal".into()),
            custom: std::collections::BTreeMap::from([("journal".to_string(), custom)]),
            ..Default::default()
        });

        // The configured key is what the picker and status line show.
        assert_eq!(theme.preset, Some("journal"));
        assert_eq!(theme.background, Some(Color::Rgb(251, 250, 246)));
        assert_eq!(theme.function, Some(Color::Blue));
        assert_eq!(theme.panel, Some(Color::Indexed(235)));
        // Unset slots keep the consumer's own fallback rather than a made-up
        // color, so a partial palette still looks like a deliberate choice.
        assert_eq!(theme.comment, None);
        assert_eq!(theme.error, None);

        // An unknown preset is transparent, not a silent black-on-black theme.
        let missing = Theme::from_config(&ThemeConfig {
            preset: Some("nope".into()),
            ..Default::default()
        });
        assert_eq!(missing, Theme::default());
    }

    #[test]
    fn the_inherit_preset_leaves_every_slot_on_the_terminal() {
        let theme = Theme::from_config(&ThemeConfig {
            preset: Some("inherit".into()),
            ..Default::default()
        });
        // Not just equal colors: no named palette, so `uses_terminal_palette`
        // still draws a transparent prompt.
        assert_eq!(theme, Theme::default());
        assert_eq!(theme.preset, None);
    }
}
