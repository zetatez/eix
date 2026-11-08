//! Every non-ASCII rune the TUI paints, and the one width table it measures
//! with.
//!
//! Two things used to go wrong. Decorative glyphs were written inline, some of
//! them from the Nerd Font private-use area, emoji or geometric sets a font may
//! not carry, so the terminal painted `.notdef` boxes. And widths came from
//! several `unicode-width` call sites that all disagreed with a CJK font about
//! the east-asian-ambiguous characters (`━ ● ▸` are one cell in a Western font
//! and two in a CJK one), so a line could overflow and lose its tail.
//!
//! Everything here is decided once at startup. [`Glyphs`] holds the two sets;
//! [`current`] returns the resolved one. Use [`width`], [`line_width`],
//! [`truncate`], [`take`] and [`pad`] instead of reaching for `unicode-width` or
//! `Line::width`, so a single table decides every cell count.

use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use ratatui::buffer::Cell;
use ratatui::style::Style;
use ratatui::symbols::border::Set as BorderSet;
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthChar;

use eix_core::{GlyphMode, ThemeConfig};

/// The decorative runes. `UNICODE` keeps the current look, restricted to
/// characters a plain monospace font carries (box drawing, `·`, `•`, `▸`, `…`,
/// `→`); `ASCII` stays inside 7 bits for a terminal whose locale is not UTF-8.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Glyphs {
    /// Badge for a project coordinator in a session list or pane title.
    pub coordinator: &'static str,
    /// Badge for a session that owns a worktree; reads as a branch off a trunk.
    pub worktree: &'static str,
    pub bullet: &'static str,
    /// Separator between the fields of a status line.
    pub separator: &'static str,
    /// Leader between a report's label and its figure.
    pub leader: &'static str,
    /// Vertical caret before a section heading.
    pub caret: &'static str,
    /// Horizontal rule filling the rest of a heading or a band.
    pub rule: &'static str,
    /// Vertical rule between two bands.
    pub vrule: &'static str,
    /// Filled and empty cells of a progress or level meter.
    pub block_full: &'static str,
    pub block_empty: &'static str,
    /// Timestamp in a tool header.
    pub ellipsis: &'static str,
    /// Node/selection pointer in a tree or list.
    pub pointer: &'static str,
    pub arrow: &'static str,
    /// Idle session: a hollow marker, not a filled status dot.
    pub idle: &'static str,
    /// Marker before a folded note.
    pub note: &'static str,
    /// Marker before the live thinking window.
    pub thinking: &'static str,
    /// Marker for rows hidden above or below a folded block.
    pub hidden: &'static str,
    /// Show a list or help entry as selected.
    pub selected: &'static str,
    pub spinner: [&'static str; 10],
    pub ok: &'static str,
    pub failed: &'static str,
    pub warning: &'static str,
    pub running: &'static str,
}

pub const UNICODE: Glyphs = Glyphs {
    coordinator: "◆",
    worktree: "├",
    bullet: "•",
    separator: " · ",
    leader: "·",
    caret: "▍",
    rule: "─",
    vrule: "│",
    block_full: "█",
    block_empty: "░",
    ellipsis: "…",
    pointer: "▸",
    arrow: "→",
    idle: "□",
    note: "◇",
    thinking: "▸",
    hidden: "⋮",
    selected: "❯",
    spinner: ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"],
    ok: "●",
    failed: "✗",
    warning: "▲",
    running: "◐",
};

pub const ASCII: Glyphs = Glyphs {
    coordinator: "*",
    worktree: "|",
    bullet: "*",
    separator: " - ",
    leader: "-",
    caret: "|",
    rule: "-",
    vrule: "|",
    block_full: "#",
    block_empty: ".",
    ellipsis: "...",
    pointer: ">",
    arrow: "->",
    idle: "o",
    note: "o",
    thinking: ">",
    hidden: ":",
    selected: ">",
    spinner: ["|", "/", "-", "\\", "|", "/", "-", "\\", "|", "/"],
    ok: "+",
    failed: "x",
    warning: "!",
    running: ">",
};

/// Which glyph set and which east-asian-ambiguous width were asked for.
const AUTO: u8 = 0;
const ASCII_MODE: u8 = 1;
const UNICODE_MODE: u8 = 2;

static MODE: AtomicU8 = AtomicU8::new(AUTO);
static AMBIGUOUS_WIDE: AtomicBool = AtomicBool::new(false);

/// Resolve the glyph set and the ambiguous width from config, the environment
/// and the locale; the first call wins. `EIX_GLYPHS` outranks the config file.
pub fn init(config: &ThemeConfig) {
    let (mode, ambiguous) = resolve(config, |key| std::env::var(key).ok());
    MODE.store(mode, Ordering::Relaxed);
    AMBIGUOUS_WIDE.store(ambiguous, Ordering::Relaxed);
}

fn resolve(config: &ThemeConfig, env: impl Fn(&str) -> Option<String>) -> (u8, bool) {
    let env_mode = env("EIX_GLYPHS").and_then(|value| parse_mode(&value));
    let mode = env_mode
        .or(match config.glyphs {
            GlyphMode::Ascii => Some(ASCII_MODE),
            GlyphMode::Unicode => Some(UNICODE_MODE),
            GlyphMode::Auto => None,
        })
        .unwrap_or_else(|| {
            if locale_is_utf8(
                env("LC_ALL").as_deref(),
                env("LC_CTYPE").as_deref(),
                env("LANG").as_deref(),
            ) && env("TERM").as_deref() != Some("dumb")
            {
                UNICODE_MODE
            } else {
                ASCII_MODE
            }
        });
    (mode, config.ambiguous_wide)
}

fn parse_mode(value: &str) -> Option<u8> {
    match value.trim().to_ascii_lowercase().as_str() {
        "ascii" | "plain" => Some(ASCII_MODE),
        "unicode" | "utf8" | "utf-8" => Some(UNICODE_MODE),
        _ => None,
    }
}

/// First non-empty of `LC_ALL`, `LC_CTYPE`, `LANG` decides. An unset or empty
/// locale leaves the terminal at its own default, which is not necessarily
/// UTF-8, so it reads as ASCII.
fn locale_is_utf8(lc_all: Option<&str>, lc_ctype: Option<&str>, lang: Option<&str>) -> bool {
    let value = [lc_all, lc_ctype, lang]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|value| !value.is_empty());
    let Some(value) = value else { return false };
    value.to_ascii_lowercase().replace('-', "").contains("utf8")
}

fn mode_now() -> u8 {
    match MODE.load(Ordering::Relaxed) {
        AUTO => {
            // Nothing ran `init`. Tests get a fixed set so their assertions do
            // not depend on the developer's locale; a real run resolves the
            // environment the same way `init` would.
            let mode = if cfg!(test) {
                UNICODE_MODE
            } else {
                let (mode, _) = resolve(&ThemeConfig::default(), |key| std::env::var(key).ok());
                mode
            };
            MODE.store(mode, Ordering::Relaxed);
            mode
        }
        mode => mode,
    }
}

/// The resolved glyph set.
pub fn current() -> &'static Glyphs {
    if mode_now() == ASCII_MODE {
        &ASCII
    } else {
        &UNICODE
    }
}

/// Whether the Unicode set is in use. Callers that build a string from several
/// runes in one allocation ask once instead of per rune.
pub fn is_unicode() -> bool {
    mode_now() != ASCII_MODE
}

/// One-off decoration that does not earn a field on [`Glyphs`]: `unicode` when
/// the set is Unicode, `ascii` otherwise. Both must already be safe for their
/// set, so no private-use or emoji rune reaches a terminal through here.
pub fn pick(unicode: &'static str, ascii: &'static str) -> &'static str {
    if is_unicode() {
        unicode
    } else {
        ascii
    }
}

/// East-asian-ambiguous characters (`━ ● ▸`, many punctuation marks) are one
/// cell in a Western font and two in a CJK one. `false` keeps the Western
/// reading, which is what most terminals do with most fonts.
pub fn ambiguous_wide() -> bool {
    AMBIGUOUS_WIDE.load(Ordering::Relaxed)
}

/// Private-use scalars are what a Nerd Font icon collapses to in a plain font;
/// they are never emitted, and never counted.
fn is_private_use(ch: char) -> bool {
    matches!(ch, '\u{e000}'..='\u{f8ff}' | '\u{f0000}'..='\u{ffffd}' | '\u{100000}'..='\u{10fffd}')
}

/// Width of one scalar in cells. Control characters and private-use scalars are
/// zero, combining marks are zero, emoji are two.
pub fn char_width(ch: char) -> usize {
    char_width_with(ch, ambiguous_wide())
}

fn char_width_with(ch: char, ambiguous: bool) -> usize {
    if ch.is_control() || is_private_use(ch) {
        return 0;
    }
    if ambiguous {
        UnicodeWidthChar::width_cjk(ch).unwrap_or(0)
    } else {
        UnicodeWidthChar::width(ch).unwrap_or(0)
    }
}

/// Width of a string in cells.
pub fn width(text: &str) -> usize {
    width_with(text, ambiguous_wide())
}

fn width_with(text: &str, ambiguous: bool) -> usize {
    text.chars().map(|ch| char_width_with(ch, ambiguous)).sum()
}

/// Width of a styled span in cells.
pub fn span_width(span: &Span<'_>) -> usize {
    width(span.content.as_ref())
}

/// Width of a rendered line in cells. Replaces `Line::width`, whose table does
/// not know about the ambiguous setting.
pub fn line_width(line: &Line<'_>) -> usize {
    line.spans.iter().map(span_width).sum()
}

/// Copy `text` up to `max` cells. A wide scalar that would straddle the edge is
/// dropped, so the result is never wider than `max`.
pub fn take(text: &str, max: usize) -> String {
    take_with(text, max, ambiguous_wide())
}

fn take_with(text: &str, max: usize, ambiguous: bool) -> String {
    let mut out = String::new();
    let mut used = 0;
    for ch in text.chars() {
        let cells = char_width_with(ch, ambiguous);
        if used + cells > max {
            break;
        }
        used += cells;
        out.push(ch);
    }
    out
}

/// Cut `text` to `max` cells, ending with the set's ellipsis. The result,
/// ellipsis included, is never wider than `max`; `max == 0` yields no text.
pub fn truncate(text: &str, max: usize) -> String {
    truncate_with(text, max, current(), ambiguous_wide())
}

fn truncate_with(text: &str, max: usize, glyphs: &Glyphs, ambiguous: bool) -> String {
    if max == 0 {
        return String::new();
    }
    if width_with(text, ambiguous) <= max {
        return text.to_string();
    }
    let ellipsis = glyphs.ellipsis;
    let ellipsis_width = width_with(ellipsis, ambiguous);
    if max <= ellipsis_width {
        return take_with(ellipsis, max, ambiguous);
    }
    let mut out = take_with(text, max - ellipsis_width, ambiguous);
    // A trailing space before the ellipsis reads as a gap.
    while out.ends_with(' ') {
        out.pop();
    }
    out.push_str(ellipsis);
    out
}

/// Pad `text` with spaces to `width` cells; wider text is returned unchanged.
pub fn pad(text: &str, cells: usize) -> String {
    let used = width(text);
    let mut out = String::with_capacity(text.len() + cells.saturating_sub(used));
    out.push_str(text);
    out.push_str(&" ".repeat(cells.saturating_sub(used)));
    out
}

/// Clip one line to `width` cells, cutting the span that straddles the edge.
pub fn clip_line(line: Line<'static>, width: usize) -> Line<'static> {
    if width == 0 {
        return Line::default();
    }
    let mut used = 0;
    let mut spans = Vec::new();
    for span in line.spans {
        let cells = span_width(&span);
        if used + cells <= width {
            used += cells;
            spans.push(span);
            continue;
        }
        let remaining = width.saturating_sub(used);
        if remaining > 0 {
            spans.push(Span::styled(
                truncate(span.content.as_ref(), remaining),
                span.style,
            ));
        }
        break;
    }
    Line::from(spans)
}

/// Box borders for the current set: rounded box drawing, or `+ - |` in ASCII.
pub fn border_set() -> BorderSet<'static> {
    if is_unicode() {
        ratatui::symbols::border::ROUNDED
    } else {
        BorderSet {
            top_left: "+",
            top_right: "+",
            bottom_left: "+",
            bottom_right: "+",
            vertical_left: "|",
            vertical_right: "|",
            horizontal_top: "-",
            horizontal_bottom: "-",
        }
    }
}

/// Heavy border for the focused pane.
pub fn focus_border_set() -> BorderSet<'static> {
    if is_unicode() {
        ratatui::symbols::border::THICK
    } else {
        border_set()
    }
}

/// A themed cell carrying one glyph, for the manual row builders.
pub fn cell(text: &str, style: Style) -> Cell {
    let mut cell = Cell::default();
    cell.set_symbol(text).set_style(style);
    cell
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ascii_set_emits_only_seven_bit_text() {
        let glyphs = &ASCII;
        let all = [
            glyphs.coordinator,
            glyphs.worktree,
            glyphs.bullet,
            glyphs.separator,
            glyphs.leader,
            glyphs.caret,
            glyphs.ellipsis,
            glyphs.pointer,
            glyphs.arrow,
            glyphs.idle,
            glyphs.selected,
            glyphs.ok,
            glyphs.failed,
            glyphs.warning,
        ];
        for text in all {
            assert!(
                text.bytes().all(|byte| byte < 0x80),
                "{text:?} is not ASCII"
            );
        }
        for frame in glyphs.spinner {
            assert!(frame.is_ascii(), "{frame:?} is not ASCII");
        }
    }

    #[test]
    fn unicode_set_avoids_private_use_and_emoji() {
        let glyphs = &UNICODE;
        let all = [
            glyphs.coordinator,
            glyphs.worktree,
            glyphs.bullet,
            glyphs.separator,
            glyphs.leader,
            glyphs.caret,
            glyphs.ellipsis,
            glyphs.pointer,
            glyphs.arrow,
            glyphs.idle,
            glyphs.selected,
            glyphs.ok,
            glyphs.failed,
            glyphs.warning,
        ];
        for text in all {
            for ch in text.chars() {
                assert!(!is_private_use(ch), "{text:?} is private use");
                // Emoji presentation and the pictographic planes are out: they
                // are the runes a fallback chain most often lacks.
                assert!(
                    !matches!(ch, '\u{1f000}'..='\u{1faff}' | '\u{2600}'..='\u{27bf}'),
                    "{text:?} carries an emoji"
                );
            }
        }
    }

    #[test]
    fn decorative_runes_measure_one_cell_either_way() {
        // The glyphs from the report: a bar, a bullet, a pointer, a cross and
        // the separator dot.
        let runes = ["━", "•", "▸", "✕", "·"];
        for rune in runes {
            let narrow = width_with(rune, false);
            let wide = width_with(rune, true);
            assert!(narrow <= wide, "{rune}: {narrow} > {wide}");
            assert!(narrow >= 1, "{rune} vanished");
            assert!(wide <= 2, "{rune} is wider than an emoji");
        }
        // Western reading: each is one cell, the width the glyph sets rely on.
        for rune in ["•", "·", "▸", "━"] {
            assert_eq!(width_with(rune, false), 1, "{rune} is not one cell");
        }
        // Ambiguous widened: the same runes are two cells in a CJK font.
        for rune in ["•", "▸", "━"] {
            assert_eq!(width_with(rune, true), 2, "{rune} does not widen");
        }
        // ASCII punctuation never widens.
        assert_eq!(width_with("*", true), 1);
        assert_eq!(width_with("-", true), 1);
    }

    #[test]
    fn combining_marks_and_private_use_count_as_zero() {
        assert_eq!(width_with("e\u{301}", false), 1);
        assert_eq!(width_with("\u{e0b0}", false), 0);
        assert_eq!(width_with("\u{f09d1}", false), 0);
    }

    #[test]
    fn emoji_is_two_cells() {
        assert_eq!(width_with("🖼", false), 2);
        assert_eq!(width_with("⏳", false), 2);
    }

    #[test]
    fn truncation_lands_on_exactly_n_columns() {
        // Both ambiguous settings and both glyph sets must clamp the same way.
        for ambiguous in [false, true] {
            for glyphs in [&UNICODE, &ASCII] {
                let samples = [
                    "世界会被自动保留为互斥的最近一次尝试",
                    "the quick brown fox jumps over 世界 🖼 的图像",
                    "e\u{301}cole\u{301} combining marks everywhere",
                    "mixed 世界 🖼 ✕ ▸ ━ text with a long tail",
                ];
                for text in samples {
                    let natural = width_with(text, ambiguous);
                    for max in 0..24 {
                        let cut = truncate_with(text, max, glyphs, ambiguous);
                        let cells = width_with(&cut, ambiguous);
                        assert!(cells <= max, "{text:?} at {max}: {cut:?} is {cells} cells");
                        if natural <= max {
                            assert_eq!(cut, text, "{text:?} shrank inside {max}");
                        }
                    }
                    let taken = take_with(text, 7, ambiguous);
                    assert!(width_with(&taken, ambiguous) <= 7, "{taken:?} overflows");
                }
            }
        }
        assert_eq!(pad("x", 5).chars().count(), 5);
        assert_eq!(pad("世", 5).chars().count(), 4);
    }

    #[test]
    fn truncation_keeps_existing_ellipsis_behaviour() {
        // `truncate` cut to `max` *including* the ellipsis; keep that.
        let unicode = |text, max| truncate_with(text, max, &UNICODE, false);
        assert_eq!(unicode("abcdef", 4), "abc…");
        assert_eq!(unicode("世界abc", 5), "世界…");
        assert_eq!(unicode("abc", 10), "abc");
        assert_eq!(unicode("abc", 0), "");
        assert_eq!(
            width_with(&unicode("世界世界世界", 5), false),
            5,
            "a CJK cut must land on the last cell"
        );
    }

    #[test]
    fn ascii_mode_truncates_with_an_ascii_ellipsis() {
        assert_eq!(truncate_with("abcdef", 6, &ASCII, false), "abc...");
        assert!(truncate_with("abcdef", 4, &ASCII, false).is_ascii());
    }

    #[test]
    fn selection_prefers_the_environment_locale() {
        let config = ThemeConfig::default();
        let lookup = |pairs: &'static [(&'static str, &'static str)]| {
            move |key: &str| {
                pairs
                    .iter()
                    .find(|(name, _)| *name == key)
                    .map(|(_, value)| value.to_string())
            }
        };
        // A UTF-8 locale keeps the Unicode set.
        assert_eq!(
            resolve(&config, lookup(&[("LANG", "en_US.UTF-8")])).0,
            UNICODE_MODE
        );
        // LC_ALL outranks LC_CTYPE outranks LANG.
        assert_eq!(
            resolve(
                &config,
                lookup(&[
                    ("LC_ALL", "C"),
                    ("LC_CTYPE", "en_US.UTF-8"),
                    ("LANG", "en_US.UTF-8")
                ])
            )
            .0,
            ASCII_MODE
        );
        assert_eq!(
            resolve(
                &config,
                lookup(&[("LC_CTYPE", "ja_JP.utf8"), ("LANG", "C")])
            )
            .0,
            UNICODE_MODE
        );
        // An unset locale, and a dumb terminal, fall back to ASCII.
        assert_eq!(resolve(&config, lookup(&[])).0, ASCII_MODE);
        assert_eq!(
            resolve(
                &config,
                lookup(&[("LANG", "en_US.UTF-8"), ("TERM", "dumb")])
            )
            .0,
            ASCII_MODE
        );
        // The env var outranks the config file.
        let mut forced = ThemeConfig::default();
        forced.glyphs = GlyphMode::Unicode;
        assert_eq!(
            resolve(
                &forced,
                lookup(&[("EIX_GLYPHS", "ascii"), ("LANG", "en_US.UTF-8")])
            )
            .0,
            ASCII_MODE
        );
        assert_eq!(resolve(&forced, lookup(&[("LANG", "C")])).0, UNICODE_MODE);
    }
}
