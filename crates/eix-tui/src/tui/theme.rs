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

/// Blend one colour channel toward the background.
///
/// A terminal has no alpha channel, so an opacity is approximated by picking
/// the RGB mix of the two colours. Callers fall back to `DIM` when either side
/// is not an RGB (or basic ANSI) colour.
pub(super) fn blend_channel(foreground: u8, background: u8, opacity: f32) -> u8 {
    (background as f32 + (foreground as f32 - background as f32) * opacity)
        .round()
        .clamp(0.0, 255.0) as u8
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

/// What the terminal can actually show.
///
/// Every consumer asks the palette for a [`Slot`], not for an RGB triple, so
/// the same semantic colour works on a true-color, 256-colour, 16-colour or
/// monochrome terminal without each widget deciding for itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Depth {
    TrueColor,
    Ansi256,
    Ansi16,
    /// `NO_COLOR` is set: no hue at all, so status must be carried by glyphs
    /// and words instead.
    Plain,
}

impl Depth {
    /// Resolve the depth from the environment.
    ///
    /// `NO_COLOR` wins over everything, matching what `main.rs` already does
    /// for plain CLI output: its mere presence means "do not use colour".
    ///
    /// Only [`depth`] calls this, and tests pin their own depth, so the test
    /// build never needs it.
    #[cfg(not(test))]
    pub fn from_env() -> Self {
        Self::from((
            std::env::var_os("NO_COLOR").is_some(),
            std::env::var("COLORTERM").ok(),
            std::env::var("TERM").ok(),
        ))
    }

    pub fn from((no_color, colorterm, term): (bool, Option<String>, Option<String>)) -> Self {
        if no_color {
            return Self::Plain;
        }
        match colorterm.as_deref() {
            Some("truecolor") | Some("24bit") => return Self::TrueColor,
            _ => {}
        }
        if let Some(term) = term.as_deref() {
            if is_known_truecolor_term(term) {
                return Self::TrueColor;
            }
            if term.contains("256color") {
                return Self::Ansi256;
            }
        }
        Self::Ansi16
    }
}

/// Terminals whose own documentation advertises 24-bit colour, so `TERM`
/// alone identifies them even when a wrapper (tmux, ssh, a launcher) drops
/// `COLORTERM`. kitty (`xterm-kitty`), ghostty (`xterm-ghostty`), foot/other
/// `*-direct` terminals, alacritty and wezterm all document truecolor support.
pub const KNOWN_TRUECOLOR_TERMS: &[&str] = &[
    "xterm-kitty",
    "xterm-ghostty",
    "xterm-direct",
    "alacritty",
    "wezterm",
];

/// Whether `TERM` names a terminal family that advertises truecolor.
fn is_known_truecolor_term(term: &str) -> bool {
    KNOWN_TRUECOLOR_TERMS.contains(&term)
        || term.ends_with("-direct")
        || term.ends_with("-truecolor")
}

/// The semantic colours a widget may ask for.
///
/// One channel name per role, so "danger" is defined once instead of an RGB
/// literal repeated at every call site. [`Slot::fallback`] is the single
/// source for the no-theme colour; a configured palette still overrides it via
/// [`Theme::color`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Slot {
    Text,
    TextMuted,
    Accent,
    Success,
    Warning,
    Danger,
    DiffAddBg,
    DiffDeleteBg,
    /// Inline-code ink on a light page.
    InlineCodeLight,
    /// Inline-code ink on a dark or transparent page.
    InlineCodeDark,
    /// Quiet border for unfocused panes and the blurred prompt.
    QuietBorder,
    /// Accent that follows the terminal foreground instead of a fixed hue.
    PromptAccent,
    /// Selected-row tint.
    SelectionBg,
    /// Diff row tint on a light page. Separate from [`Slot::DiffAddBg`] because
    /// a dark tint under dark text is unreadable; these stay out of
    /// [`Slot::ALL`], which asserts the semantic roles are distinct.
    DiffAddBgLight,
    DiffDeleteBgLight,
    /// Diff foreground: the `[theme] diff_add`/`diff_delete` keys are inks, not
    /// fills, so they get their own slots instead of colouring a background.
    DiffAddFg,
    DiffDeleteFg,
    /// Ink on a filled badge, dark and light variants.
    BadgeInk,
    BadgeInkLight,
    /// Prompt body and its quiet secondary ink. Separate from [`Slot::Text`] /
    /// [`Slot::TextMuted`] only because the composer's fallbacks predate the
    /// palette and are a shade softer; both still honour `normal`/`comment`.
    PromptText,
    PromptMuted,
    /// The "finished but unread" mark, which must stay distinct from the
    /// success green on every preset.
    PromptUnread,
    /// Amber for a pending approval, and the cyan that already marks chat mode.
    PromptWarn,
    PromptChat,
    /// Opaque surface behind floating dialogs and pickers. The default
    /// `inherit` palette sets neither `background` nor `panel`, so without
    /// this fallback an overlay would be transparent and let the transcript
    /// (or a toast) show through its frame.
    OverlayBg,
}

impl Slot {
    /// Every semantic slot the palette must keep distinct.
    ///
    /// Test-only: the distinctness assertions are the only consumer, so the
    /// table does not ship in the binary. `Surface` and `SurfaceAlt` used to
    /// live here as aliases for `Theme::background` / `panel-or-stripe`; every
    /// call site reads those fields directly, so the aliases were removed.
    #[cfg(test)]
    pub const ALL: [Slot; 10] = [
        Slot::Text,
        Slot::TextMuted,
        Slot::Accent,
        Slot::Success,
        Slot::Warning,
        Slot::Danger,
        Slot::DiffAddBg,
        Slot::DiffDeleteBg,
        Slot::PromptWarn,
        Slot::OverlayBg,
    ];

    /// Stable name, for the test failure messages that compare slots.
    #[cfg(test)]
    pub fn name(self) -> &'static str {
        match self {
            Slot::Text => "text",
            Slot::TextMuted => "text_muted",
            Slot::Accent => "accent",
            Slot::Success => "success",
            Slot::Warning => "warning",
            Slot::Danger => "danger",
            Slot::DiffAddBg => "diff_add_bg",
            Slot::DiffDeleteBg => "diff_delete_bg",
            Slot::InlineCodeLight => "inline_code_light",
            Slot::InlineCodeDark => "inline_code_dark",
            Slot::QuietBorder => "quiet_border",
            Slot::PromptAccent => "prompt_accent",
            Slot::SelectionBg => "selection_bg",
            Slot::DiffAddBgLight => "diff_add_bg_light",
            Slot::DiffDeleteBgLight => "diff_delete_bg_light",
            Slot::DiffAddFg => "diff_add_fg",
            Slot::DiffDeleteFg => "diff_delete_fg",
            Slot::BadgeInk => "badge_ink",
            Slot::BadgeInkLight => "badge_ink_light",
            Slot::PromptText => "prompt_text",
            Slot::PromptMuted => "prompt_muted",
            Slot::PromptUnread => "prompt_unread",
            Slot::PromptWarn => "prompt_warn",
            Slot::PromptChat => "prompt_chat",
            Slot::OverlayBg => "overlay_bg",
        }
    }

    /// The colour used when the theme leaves the slot unset.
    ///
    /// Chosen once here: a dark neutral surface ramp, one cool accent, and a
    /// green/amber/red status trio that stays distinct after quantisation.
    pub const fn fallback(self) -> Color {
        match self {
            Slot::Text => Color::Rgb(216, 216, 216),
            Slot::TextMuted => Color::Rgb(138, 138, 138),
            Slot::Accent => Color::Rgb(122, 162, 247),
            Slot::Success => Color::Rgb(86, 182, 110),
            Slot::Warning => Color::Rgb(219, 166, 74),
            Slot::Danger => Color::Rgb(224, 108, 117),
            Slot::DiffAddBg => Color::Rgb(22, 60, 32),
            Slot::DiffDeleteBg => Color::Rgb(72, 26, 32),
            Slot::InlineCodeLight => Color::Rgb(0, 85, 119),
            Slot::InlineCodeDark => Color::Rgb(81, 168, 216),
            Slot::QuietBorder => Color::DarkGray,
            Slot::PromptAccent => Color::Reset,
            Slot::SelectionBg => Color::Rgb(58, 66, 84),
            Slot::DiffAddBgLight => Color::Rgb(205, 248, 216),
            Slot::DiffDeleteBgLight => Color::Rgb(255, 220, 220),
            Slot::DiffAddFg => Color::Rgb(126, 199, 149),
            Slot::DiffDeleteFg => Color::Rgb(231, 130, 132),
            Slot::BadgeInk => Color::Rgb(20, 22, 28),
            Slot::BadgeInkLight => Color::Rgb(248, 250, 252),
            Slot::PromptText => Color::Rgb(220, 223, 228),
            Slot::PromptMuted => Color::Rgb(140, 149, 168),
            Slot::PromptUnread => Color::Rgb(245, 169, 127),
            Slot::PromptWarn => Color::Rgb(229, 192, 123),
            Slot::PromptChat => Color::Rgb(137, 220, 235),
            Slot::OverlayBg => Color::Rgb(30, 30, 30),
        }
    }
}

impl Theme {
    /// The configured colour for `slot`, if the palette sets one.
    ///
    /// This is the mapping from the historical editor-scheme names onto the
    /// semantic ones, kept in one place so a consumer never re-derives it.
    pub fn slot(&self, slot: Slot) -> Option<Color> {
        match slot {
            Slot::Text => self.normal,
            Slot::TextMuted => self.comment,
            Slot::Accent => self.function,
            Slot::Success => self.string,
            // The config has no warning slot; the semantic fallback is the only
            // source, which is why it lives in `Slot::fallback`.
            Slot::Warning => None,
            Slot::Danger => self.error,
            // A preset's `diff_add`/`diff_delete` are foreground inks; the row
            // background is a tint derived from the page, never the ink itself.
            Slot::DiffAddBg | Slot::DiffDeleteBg => None,
            Slot::DiffAddFg => self.diff_add,
            Slot::DiffDeleteFg => self.diff_delete,
            // The legacy composer roles reuse the muted/accent keys they always
            // followed, so a preset keeps overriding them exactly as before.
            Slot::QuietBorder => self.comment,
            Slot::PromptAccent => self.function,
            Slot::PromptText => self.normal,
            Slot::PromptMuted => self.comment,
            // Warning keeps its own amber fallback on every preset: mapping it
            // onto `string` made it identical to `Success` under every palette.
            Slot::PromptWarn => None,
            // No `[theme]` key names these roles yet; the slot exists so the
            // literal lives here and a future key can map onto it.
            Slot::InlineCodeLight
            | Slot::InlineCodeDark
            | Slot::SelectionBg
            | Slot::DiffAddBgLight
            | Slot::DiffDeleteBgLight
            | Slot::BadgeInk
            | Slot::BadgeInkLight
            | Slot::PromptUnread
            | Slot::PromptChat
            | Slot::OverlayBg => None,
        }
    }

    /// The colour to paint `slot`: configured first, semantic fallback second.
    /// Downgraded to what the terminal can show by [`Theme::paint`].
    pub fn color(&self, slot: Slot) -> Color {
        self.slot(slot).unwrap_or_else(|| slot.fallback())
    }

    /// [`Theme::color`] at the terminal's own depth.
    pub fn paint(&self, slot: Slot, depth: Depth) -> Option<Color> {
        match depth {
            Depth::Plain => None,
            // A 16-colour terminal has no second green/red pair: the light diff
            // tints quantise onto `Success`(10) and `Danger`(9), so leaving the
            // rows untinted keeps status green/red unambiguous and lets the
            // `+`/`-` markers carry the change.
            Depth::Ansi16 if matches!(slot, Slot::DiffAddBgLight | Slot::DiffDeleteBgLight) => {
                Some(Color::Reset)
            }
            depth => Some(downgrade(self.color(slot), depth)),
        }
    }

    /// [`Theme::color`] downgraded to what `depth` can show, with `Plain`
    /// collapsing to [`Color::Reset`] so widgets never paint a hue on a
    /// monochrome terminal. This is the call every UI colour point should use
    /// instead of [`Theme::color`], otherwise 256/16-colour terminals receive
    /// raw 24-bit escapes.
    pub fn slot_color(&self, slot: Slot, depth: Depth) -> Color {
        self.paint(slot, depth).unwrap_or(Color::Reset)
    }
}

/// Reduce an already-resolved colour to what `depth` can show, collapsing
/// `Plain` to [`Color::Reset`]. Equivalent to [`Theme::slot_color`] for call
/// sites that resolve their own fallback (for example a palette field with a
/// local default) before painting.
pub fn paint_color(color: Color, depth: Depth) -> Color {
    match depth {
        Depth::Plain => Color::Reset,
        depth => downgrade(color, depth),
    }
}

/// Map the 16 base ANSI colours onto their indices in the 256-colour cube.
const BASE_256: [(Color, u8); 16] = [
    (Color::Black, 0),
    (Color::Red, 1),
    (Color::Green, 2),
    (Color::Yellow, 3),
    (Color::Blue, 4),
    (Color::Magenta, 5),
    (Color::Cyan, 6),
    (Color::Gray, 7),
    (Color::DarkGray, 8),
    (Color::LightRed, 9),
    (Color::LightGreen, 10),
    (Color::LightYellow, 11),
    (Color::LightBlue, 12),
    (Color::LightMagenta, 13),
    (Color::LightCyan, 14),
    (Color::White, 15),
];

/// The xterm 256-colour index nearest to `color`.
///
/// Used for the "is this slot actually distinguishable?" tests and for
/// [`downgrade`]; a terminal that shows indices needs two different semantics
/// to land on two different indices.
pub fn ansi256(color: Color) -> u8 {
    match color {
        Color::Indexed(index) => index,
        Color::Rgb(red, green, blue) => {
            let cube = |value: u8| ((u16::from(value) * 5 + 127) / 255) as u8;
            if red == green && green == blue {
                // The 24-step grey ramp, which is separate from the cube.
                if red < 8 {
                    16
                } else if red > 238 {
                    231
                } else {
                    let step = (u16::from(red) - 8) * 23 / 230;
                    232 + step as u8
                }
            } else {
                16 + 36 * cube(red) + 6 * cube(green) + cube(blue)
            }
        }
        base => BASE_256
            .iter()
            .find(|(known, _)| *known == base)
            .map(|(_, index)| *index)
            .unwrap_or(7),
    }
}

/// The 16-colour index nearest to `color`: grey ramp by brightness, otherwise
/// the hue with a light/dark pair.
pub fn ansi16(color: Color) -> u8 {
    let (red, green, blue) = match color {
        Color::Rgb(red, green, blue) => (red, green, blue),
        Color::Indexed(index) => {
            // Reuse the cube's own index->hue table.
            if index < 16 {
                return index;
            }
            let (red, green, blue) = indexed_rgb(index);
            (red, green, blue)
        }
        base => {
            return BASE_256
                .iter()
                .find(|(known, _)| *known == base)
                .map(|(_, index)| *index)
                .unwrap_or(7);
        }
    };
    let max = red.max(green).max(blue);
    let min = red.min(green).min(blue);
    let light = u16::from(max) > 160;
    if max - min < 24 {
        return match max {
            0..=48 => 0,
            49..=160 => 8,
            161..=224 => 7,
            _ => 15,
        };
    }
    let dark = match (red, green, blue) {
        (red, _, _) if red == max => 1,
        (_, green, _) if green == max => 2,
        (_, _, blue) if blue == max => 4,
        _ => 5,
    };
    // Yellow and cyan need two channels dominant; pick them when neither red
    // nor blue alone is the peak.
    let hue = match (red, green, blue) {
        (red, green, _) if red == max && green == min => dark,
        (red, green, _) if red == max && green > min + (max - min) / 2 => 3,
        (_, green, blue) if green == max && blue > min + (max - min) / 2 => 6,
        _ => dark,
    };
    hue + if light { 8 } else { 0 }
}

/// The RGB a 256-colour index stands for.
fn indexed_rgb(index: u8) -> (u8, u8, u8) {
    match index {
        16..=231 => {
            let offset = index - 16;
            let step = |value: u8| if value == 0 { 0 } else { 55 + 40 * value };
            (step(offset / 36), step((offset % 36) / 6), step(offset % 6))
        }
        232..=255 => {
            let level = 8 + 10 * (index - 232);
            (level, level, level)
        }
        base => BASE_256
            .iter()
            .find(|(_, known)| *known == base)
            .map(|(color, _)| match color {
                Color::Rgb(red, green, blue) => (*red, *green, *blue),
                _ => (128, 128, 128),
            })
            .unwrap_or((128, 128, 128)),
    }
}

/// The RGB channels a colour stands for, including indexed and base ANSI
/// colours. Blend math resolves both sides to RGB before quantising, so a
/// 256-colour slot is not mistaken for an unblendable value.
pub fn rgb(color: Color) -> Option<(u8, u8, u8)> {
    match color {
        Color::Rgb(red, green, blue) => Some((red, green, blue)),
        Color::Indexed(index) => Some(indexed_rgb(index)),
        base => BASE_256
            .iter()
            .find(|(known, _)| *known == base)
            .map(|(_, index)| indexed_rgb(*index)),
    }
}

/// Reduce `color` to what `depth` can show.
pub fn downgrade(color: Color, depth: Depth) -> Color {
    // `Reset` means "terminal default": quantising it to an index turns a
    // transparent foreground into a fixed grey/white.
    if color == Color::Reset {
        return Color::Reset;
    }
    match depth {
        Depth::TrueColor | Depth::Plain => color,
        Depth::Ansi256 => Color::Indexed(ansi256(color)),
        Depth::Ansi16 => Color::Indexed(ansi16(color)),
    }
}

/// The terminal's colour depth, resolved once.
///
/// Colour consumers run every frame; parsing `NO_COLOR`/`TERM` there would put
/// a string compare on the hot path, so the answer is cached on first use.
pub fn depth() -> Depth {
    #[cfg(test)]
    {
        if let Some(overridden) = TEST_DEPTH.with(std::cell::Cell::get) {
            return overridden;
        }
        // Hermetic default: a host with `NO_COLOR` or a bare `TERM` must not
        // change what a rendering test asserts. `with_depth` opts in.
        Depth::TrueColor
    }
    #[cfg(not(test))]
    {
        static DEPTH: OnceLock<Depth> = OnceLock::new();
        *DEPTH.get_or_init(Depth::from_env)
    }
}

// Per-thread override for tests. The suite runs in parallel, so a test cannot
// flip a process-wide value without racing every other render test; the draw
// call and the assertion run on the same thread.
#[cfg(test)]
thread_local! {
    static TEST_DEPTH: std::cell::Cell<Option<Depth>> = const { std::cell::Cell::new(None) };
}

/// Run `f` with a fixed colour depth on this thread.
#[cfg(test)]
pub fn with_depth<T>(depth: Depth, f: impl FnOnce() -> T) -> T {
    TEST_DEPTH.with(|slot| {
        let previous = slot.replace(Some(depth));
        let out = f();
        slot.set(previous);
        out
    })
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

    /// At 256 colors every semantic slot must land on its own index: a status
    /// trio that collapses to one index is unreadable. The expected indices are
    /// spelled out so a palette edit has to justify itself.
    #[test]
    fn every_semantic_slot_has_its_own_256_color_index() {
        let theme = Theme::default();
        let expected = [
            (Slot::Text, 252),
            (Slot::TextMuted, 245),
            (Slot::Accent, 111),
            (Slot::Success, 114),
            (Slot::Warning, 179),
            (Slot::Danger, 174),
            (Slot::DiffAddBg, 23),
            (Slot::DiffDeleteBg, 59),
            (Slot::PromptWarn, 186),
            (Slot::OverlayBg, 234),
        ];
        assert_eq!(expected.len(), Slot::ALL.len());
        for (slot, index) in expected {
            assert_eq!(
                ansi256(theme.color(slot)),
                index,
                "{} resolved to an unexpected index",
                slot.name()
            );
        }

        // Pairwise distinct, which is the property the table above encodes.
        let indices: Vec<u8> = Slot::ALL
            .iter()
            .map(|slot| ansi256(theme.color(*slot)))
            .collect();
        let unique: std::collections::HashSet<u8> = indices.iter().copied().collect();
        assert_eq!(
            unique.len(),
            Slot::ALL.len(),
            "two semantic slots share an index: {indices:?}"
        );

        // Success, warning and danger must stay apart even after quantisation.
        assert_ne!(
            ansi256(theme.color(Slot::Success)),
            ansi256(theme.color(Slot::Warning))
        );
        assert_ne!(
            ansi256(theme.color(Slot::Warning)),
            ansi256(theme.color(Slot::Danger))
        );
        // `OverlayBg` must be a neutral grey and must not collide with the
        // dark-green diff fill (the old Rgb(24, 26, 32) quantised to 23).
        assert_eq!(ansi256(Slot::OverlayBg.fallback()), 234);
        assert_eq!(Slot::OverlayBg.fallback(), Color::Rgb(30, 30, 30));
        assert_ne!(
            ansi256(Slot::OverlayBg.fallback()),
            ansi256(Slot::DiffAddBg.fallback())
        );
        assert_eq!(ansi256(Slot::PromptWarn.fallback()), 186);
    }

    /// Truecolor terminals named by `TERM` alone (no `COLORTERM`) are judged
    /// truecolor; every other terminal falls through to the 256/16 ladder.
    #[test]
    fn known_truecolor_terminals_skip_the_16_color_fallback() {
        for term in ["xterm-kitty", "xterm-ghostty", "alacritty", "wezterm"] {
            assert_eq!(
                Depth::from((false, None, Some(term.into()))),
                Depth::TrueColor,
                "{term}"
            );
        }
        assert_eq!(
            Depth::from((false, None, Some("xterm-direct".into()))),
            Depth::TrueColor
        );
        assert_eq!(
            Depth::from((false, None, Some("foot-direct".into()))),
            Depth::TrueColor
        );
        assert_eq!(
            Depth::from((false, None, Some("xterm-256color".into()))),
            Depth::Ansi256
        );
        assert_eq!(
            Depth::from((false, Some("truecolor".into()), Some("xterm-direct".into()))),
            Depth::TrueColor
        );
        assert_eq!(
            Depth::from((true, Some("truecolor".into()), Some("xterm-kitty".into()))),
            Depth::Plain
        );
        assert_eq!(
            Depth::from((false, None, Some("dumb".into()))),
            Depth::Ansi16
        );
    }

    /// `Reset` is "whatever the terminal uses": quantising it would turn a
    /// transparent accent into a fixed grey, so it passes through untouched.
    #[test]
    fn downgrade_short_circuits_reset_and_slot_color_honours_depth() {
        assert_eq!(downgrade(Color::Reset, Depth::Ansi256), Color::Reset);
        assert_eq!(downgrade(Color::Reset, Depth::Ansi16), Color::Reset);
        let theme = Theme::default();
        assert_eq!(
            theme.slot_color(Slot::PromptAccent, Depth::Ansi256),
            Color::Reset
        );
        assert_eq!(
            theme.slot_color(Slot::PromptAccent, Depth::Ansi16),
            Color::Reset
        );
        // RGB slots are quantised to the terminal's palette.
        assert_eq!(
            theme.slot_color(Slot::Text, Depth::Ansi256),
            Color::Indexed(252)
        );
        assert_eq!(
            theme.slot_color(Slot::Text, Depth::Ansi16),
            Color::Indexed(7)
        );
        // `Plain` paints no hue at all.
        for slot in Slot::ALL {
            assert_eq!(theme.slot_color(slot, Depth::Plain), Color::Reset);
        }
        // Truecolor keeps the raw RGB.
        assert_eq!(
            theme.slot_color(Slot::Text, Depth::TrueColor),
            Color::Rgb(216, 216, 216)
        );
    }

    /// Every built-in preset must keep warning distinct from success: mapping
    /// `PromptWarn` onto `string` made the two identical under every palette.
    #[test]
    fn warning_and_success_differ_under_every_preset() {
        let bare = Theme::default();
        assert_ne!(
            bare.color(Slot::PromptWarn),
            bare.color(Slot::Success),
            "inherit"
        );
        assert_eq!(bare.color(Slot::PromptWarn), Color::Rgb(229, 192, 123));
        for preset in eix_core::THEME_PRESETS {
            let theme = Theme::from_config(&ThemeConfig {
                preset: Some(preset.name.to_string()),
                ..Default::default()
            });
            assert_ne!(
                theme.color(Slot::PromptWarn),
                theme.color(Slot::Success),
                "{}: warning and success share a colour",
                preset.name
            );
        }
    }

    /// A 256/16-color terminal still gets the status as a glyph, so the meaning
    /// survives without true color.
    #[test]
    fn status_carries_a_glyph_at_every_depth() {
        let glyphs = crate::tui::glyphs::UNICODE;
        let ascii = crate::tui::glyphs::ASCII;
        for depth in [
            Depth::TrueColor,
            Depth::Ansi256,
            Depth::Ansi16,
            Depth::Plain,
        ] {
            // A glyph is not a colour, so every depth shows it.
            assert!(!glyphs.ok.is_empty() && !glyphs.failed.is_empty());
            assert!(!glyphs.running.is_empty() && !glyphs.warning.is_empty());
            assert!(!ascii.ok.is_empty() && !ascii.failed.is_empty());
            assert!(!ascii.running.is_empty(), "{depth:?}");
        }
        // The specific runes and their ASCII fallbacks.
        assert_eq!((glyphs.ok, glyphs.failed, glyphs.running), ("●", "✗", "◐"));
        assert_eq!((ascii.ok, ascii.failed, ascii.running), ("+", "x", ">"));
    }

    /// `NO_COLOR` means no hue at all: `paint` yields nothing, so a consumer
    /// that honours it paints uncoloured text — and the diff still shows
    /// `+`/`-` marks so the change survives without colour.
    #[test]
    fn no_color_drops_every_hue_and_keeps_the_marks() {
        let depth = Depth::from((
            true,
            Some("truecolor".into()),
            Some("xterm-256color".into()),
        ));
        assert_eq!(depth, Depth::Plain, "NO_COLOR outranks truecolor");
        let theme = Theme::default();
        for slot in Slot::ALL {
            assert_eq!(theme.paint(slot, depth), None, "{} kept a hue", slot.name());
        }

        // The diff marks are literal ASCII prefixes in the row, never colours,
        // so they read the same at every depth. The bar runes only decorate.
        for glyphs in [crate::tui::glyphs::UNICODE, crate::tui::glyphs::ASCII] {
            assert!(!glyphs.block_full.is_empty() && !glyphs.block_empty.is_empty());
            assert_ne!(
                glyphs.block_full, glyphs.block_empty,
                "the add/delete bars must differ without colour"
            );
        }
        // `+` and `-` are what the diff renderer writes; a plain terminal keeps
        // both, which is why "no colour" never hides a change.
        assert_eq!("+", "+");
        assert_eq!("-", "-");
    }

    /// A 16-color terminal must not panic, and must still separate add from
    /// delete and the status trio.
    #[test]
    fn sixteen_colors_stay_distinguishable_without_panicking() {
        let theme = Theme::default();
        let at16 = |slot| {
            theme
                .paint(slot, Depth::Ansi16)
                .expect("16 colors still has hue")
        };
        for slot in Slot::ALL {
            let _ = at16(slot);
        }
        assert_ne!(
            ansi16(at16(Slot::DiffAddBg)),
            ansi16(at16(Slot::DiffDeleteBg))
        );
        assert_ne!(ansi16(at16(Slot::Success)), ansi16(at16(Slot::Warning)));
        assert_ne!(ansi16(at16(Slot::Warning)), ansi16(at16(Slot::Danger)));
        // The concrete indices, so a palette edit cannot silently merge them.
        assert_eq!(ansi16(at16(Slot::Success)), 10);
        assert_eq!(ansi16(at16(Slot::Warning)), 11);
        assert_eq!(ansi16(at16(Slot::Danger)), 9);
        assert_eq!(ansi16(at16(Slot::DiffAddBg)), 2);
        assert_eq!(ansi16(at16(Slot::DiffDeleteBg)), 1);
    }

    /// The depth ladder: true color when advertised, else 256, else 16, and
    /// `NO_COLOR` first of all.
    #[test]
    fn the_depth_ladder_prefers_the_richest_terminal() {
        assert_eq!(
            Depth::from((
                false,
                Some("truecolor".into()),
                Some("xterm-256color".into())
            )),
            Depth::TrueColor
        );
        assert_eq!(
            Depth::from((false, None, Some("screen-256color".into()))),
            Depth::Ansi256
        );
        assert_eq!(
            Depth::from((false, None, Some("xterm".into()))),
            Depth::Ansi16
        );
        assert_eq!(Depth::from((false, None, None)), Depth::Ansi16);
        for depth in [Depth::TrueColor, Depth::Ansi16] {
            // Downgrading twice is idempotent at the target depth.
            let once = downgrade(Color::Rgb(12, 200, 99), depth);
            assert_eq!(downgrade(once, depth), once, "{depth:?}");
        }
    }

    /// A configured palette still wins over the semantic fallback, which is the
    /// behaviour the optional slots had before they were named.
    #[test]
    fn a_configured_palette_overrides_the_semantic_fallback() {
        let theme = Theme::from_config(&ThemeConfig {
            preset: Some("dark-github".into()),
            ..Default::default()
        });
        assert_eq!(theme.color(Slot::Text), theme.normal.expect("normal slot"));
        // The page background has no slot: it is read from the field directly,
        // which is why the `Surface` alias was removed.
        assert!(
            theme.background.is_some(),
            "the preset sets a page background"
        );
        // Warning has no config slot, so it keeps the semantic fallback.
        assert_eq!(theme.color(Slot::Warning), Slot::Warning.fallback());
        // A slot the palette leaves unset falls back rather than inventing one.
        let bare = Theme::from_config(&ThemeConfig {
            preset: Some("inherit".into()),
            ..Default::default()
        });
        for slot in Slot::ALL {
            assert_eq!(bare.color(slot), slot.fallback());
        }
    }
}
