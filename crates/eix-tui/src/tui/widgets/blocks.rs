//! The active-worker block grid at the top of a coordinator pane.
//!
//! One tile per worker session with a queued or running task. The row always
//! fills the pane width: up to five workers split it into equal columns, and
//! beyond five the columns stay at one fifth each while the strip scrolls
//! horizontally instead of wrapping or hiding workers behind a `+K more`
//! marker.

use crate::tui::glyphs;
use crate::tui::theme::Theme;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Line;

/// Fallback danger colour when the theme leaves its `error` slot unset.
///
/// A basic ANSI name rather than an indexed colour, so it still renders on a
/// 16-colour terminal and never collapses into the background on 256.
pub const EMPTY_DANGER: Color = Color::Red;

/// Which of the three "there is nothing to read here yet" states a pane is in.
///
/// The text and glyph are carried together so a caller cannot render the
/// explanation without the marker: on a monochrome terminal, or with
/// `NO_COLOR`, the glyph and the wording are the whole signal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmptyPane {
    /// A thread with no messages yet.
    NewSession,
    /// History is being fetched from the daemon.
    Loading,
    /// The load failed.
    Failed,
}

impl EmptyPane {
    /// Marker and message as one borrowed line: `○ no sessions yet`,
    /// `◌ loading session…`, `! could not load the session`.
    ///
    /// The marker is what carries the state on a terminal without colour, and
    /// it is pre-joined so an empty pane redraws without allocating.
    pub fn line(self) -> &'static str {
        match self {
            Self::NewSession => "○ no sessions yet",
            Self::Loading => "◌ loading session…",
            Self::Failed => "! could not load the session",
        }
    }

    /// What the reader can do next; empty when nothing is actionable.
    pub fn hint(self) -> &'static str {
        match self {
            Self::NewSession => "press n to create one",
            Self::Loading => "",
            // `r` is the layout chord, not a retry key, so the hint names the
            // two keys that really do leave this screen.
            Self::Failed => "press p to pick another one, or n for a new session",
        }
    }

    /// Style for the explanation line. Only the failure is red, and it keeps
    /// the text so colour is never the only difference.
    pub fn style(self, error: Option<Color>) -> Style {
        match self {
            Self::NewSession => Style::default().add_modifier(Modifier::BOLD),
            Self::Loading => Style::default().add_modifier(Modifier::DIM),
            Self::Failed => Style::default().fg(error.unwrap_or(EMPTY_DANGER)),
        }
    }
}

/// How far an unfocused body is blended toward the page: one step down in
/// contrast, not a fade into illegibility.
const PANE_IDLE_OPACITY: f32 = 0.55;

/// Suppress one line of an unfocused pane's body.
///
/// Patching only `line.style` only reaches the spans that leave `fg` unset:
/// a span carrying its own colour keeps full contrast, and one that sets
/// BOLD still renders bright under DIM. An idle pane therefore mixed
/// comment-grey runs with full-strength ones. Blend every span toward the
/// page instead, and drop BOLD, so the whole body steps down by the same
/// amount and keeps its relative colour hierarchy. A page has to be known to
/// blend toward; without one, the terminal's own faint attribute is used.
///
/// Applied to transcript text, never to approval or question cards: a card is
/// the only thing a reader may act on, so [`card_style`] ignores focus.
pub fn suppress_line(line: &mut Line<'static>, theme: Theme) {
    let background = theme.background.or(theme.panel);
    for span in &mut line.spans {
        span.style = match background {
            Some(page) if crate::tui::syntax::rgb(page).is_some() => {
                let style = span.style.remove_modifier(Modifier::BOLD);
                let foreground = style
                    .fg
                    .or(theme.normal)
                    .or(theme.comment)
                    .unwrap_or(Color::Reset);
                blend_style(style, foreground, style.bg.unwrap_or(page))
            }
            _ => span
                .style
                .remove_modifier(Modifier::BOLD)
                .add_modifier(Modifier::DIM),
        };
    }
    line.style = line.style.remove_modifier(Modifier::BOLD);
}

/// Blend `foreground` toward `background`. Non-RGB colours (the inherited
/// terminal palette, 256-colour slots) keep their colour and take DIM instead.
fn blend_style(style: Style, foreground: Color, background: Color) -> Style {
    match (
        crate::tui::syntax::rgb(foreground),
        crate::tui::syntax::rgb(background),
    ) {
        (Some((red, green, blue)), Some((bg_red, bg_green, bg_blue))) => style.fg(Color::Rgb(
            crate::tui::theme::blend_channel(red, bg_red, PANE_IDLE_OPACITY),
            crate::tui::theme::blend_channel(green, bg_green, PANE_IDLE_OPACITY),
            crate::tui::theme::blend_channel(blue, bg_blue, PANE_IDLE_OPACITY),
        )),
        _ => style.fg(foreground).add_modifier(Modifier::DIM),
    }
}

/// Style for an approval or question card. Deliberately independent of focus:
/// dimming the options of an unfocused card would make a decision that needs
/// the user harder to read than the prose around it.
///
/// Still unwired: cards are drawn from `app/mod.rs` (`draw_approval_card`,
/// `draw_input_card`), and `app/view.rs` only calls them for the focused pane,
/// so no card can currently appear dimmed. Wiring this needs those two
/// functions, which are outside this task's files.
#[allow(dead_code)] // Needs `app/mod.rs::draw_approval_card`/`draw_input_card`.
pub fn card_style(normal: Option<Color>) -> Style {
    Style::default().fg(normal.unwrap_or(Color::Reset))
}

/// Most workers that share the row at once; more scroll instead of shrinking.
pub const MAX_COLUMNS: usize = 5;
/// Content rows inside a tile: the title row plus three activity rows.
pub const TILE_CONTENT_ROWS: usize = 4;
/// Four content rows plus the top and bottom border.
pub const TILE_HEIGHT: u16 = TILE_CONTENT_ROWS as u16 + 2;
/// One blank column between tiles, so borders never touch.
pub const GAP: u16 = 1;

/// Tile rows this pane can spare while keeping at least one transcript line.
pub fn max_rows(inner_height: usize) -> usize {
    usize::from(inner_height > TILE_HEIGHT as usize)
}

/// One worker session as the grid shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerTile {
    /// Full session id, so a click can open the tile's session.
    pub session_id: String,
    /// Abbreviated session id.
    pub id: String,
    /// Session name, clipped to the tile.
    pub name: String,
    /// Tasks of this session that are running.
    pub running: usize,
    /// Tasks of this session still queued.
    pub queued: usize,
    /// Whether the worker is running; drives the tile border colour.
    pub busy: bool,
    /// Whether the worker is waiting on the user (approval or question).
    pub attention: bool,
    /// What the worker is doing now: recent calls, elapsed time, the reasoning
    /// tail or the approval it is blocked on. Each line is clipped to the tile.
    pub detail: Vec<String>,
}

impl WorkerTile {
    /// `~2 +1` — running and queued counts in one short token.
    pub fn counts(&self) -> String {
        if self.queued == 0 {
            format!("~{}", self.running)
        } else {
            format!("~{} +{}", self.running, self.queued)
        }
    }

    /// The tile's content lines, already clipped to its inner width.
    ///
    /// The id never shrinks: it is how a reader matches a tile to a session.
    /// The remaining rows carry the live activity, wrapped so a long tool or
    /// approval description stays readable instead of being cut at the border.
    pub fn lines(&self, inner: usize) -> Vec<String> {
        let counts = self.counts();
        let room = inner.saturating_sub(glyphs::width(&counts) + 1);
        let id = glyphs::truncate(&self.id, room);
        let used = glyphs::width(&id);
        let name_room = room.saturating_sub(used + 1);
        let mut text = id;
        if name_room > 0 && !self.name.is_empty() {
            text.push(' ');
            text.push_str(&glyphs::truncate(&self.name, name_room));
        }
        let pad = inner.saturating_sub(glyphs::width(&text) + glyphs::width(&counts));
        let mut lines = vec![format!("{text}{}{counts}", " ".repeat(pad))];
        let room = TILE_CONTENT_ROWS - 1;
        for detail in &self.detail {
            if lines.len() > room {
                break;
            }
            let remaining = room - (lines.len() - 1);
            lines.extend(wrap(detail, inner, remaining));
        }
        lines.resize(TILE_CONTENT_ROWS, String::new());
        lines
    }
}

/// Pack `text` into at most `rows` lines of `width` cells.
///
/// Breaks at a space when one fits, so a tool or path is not sliced mid-word,
/// and ellipsizes the final row when the text is longer than the space.
fn wrap(text: &str, width: usize, rows: usize) -> Vec<String> {
    let mut lines = Vec::new();
    if rows == 0 || width == 0 {
        return lines;
    }
    let mut rest = text.trim();
    while lines.len() < rows && !rest.is_empty() {
        if glyphs::width(rest) <= width || lines.len() + 1 == rows {
            lines.push(glyphs::truncate(rest, width));
            break;
        }
        let mut taken = glyphs::take(rest, width);
        if let Some(space) = taken.rfind(' ') {
            if !taken[..space].trim().is_empty() {
                taken.truncate(space);
            }
        }
        if taken.is_empty() {
            break;
        }
        let consumed = taken.len();
        lines.push(taken);
        rest = rest[consumed..].trim_start();
    }
    lines
}

/// Width of each visible column and how many tiles fit without scrolling.
///
/// Up to `MAX_COLUMNS` workers share the whole width, with the remainder going
/// to the leading columns. A row too narrow for that many columns falls back to
/// as many as fit, so every visible tile keeps at least one cell.
fn metrics(count: usize, width: u16) -> (Vec<u16>, usize) {
    if count == 0 || width == 0 {
        return (Vec::new(), 0);
    }
    // width >= columns * 1 + (columns - 1) * GAP
    let max_fit = ((width + GAP) / (1 + GAP)).max(1) as usize;
    let columns = count.min(MAX_COLUMNS).min(max_fit);
    let gaps = (columns.saturating_sub(1)) as u16 * GAP;
    let available = width.saturating_sub(gaps);
    let base = available / columns as u16;
    let remainder = (available % columns as u16) as usize;
    let widths = (0..columns)
        .map(|slot| base + u16::from(slot < remainder))
        .collect();
    (widths, columns)
}

/// How many tiles fit on the row without scrolling.
pub fn visible_tiles(count: usize, width: u16) -> usize {
    metrics(count, width).1
}

/// Widest first index the strip can scroll to.
pub fn max_scroll(count: usize, width: u16) -> usize {
    count.saturating_sub(visible_tiles(count, width))
}

/// Height the strip occupies for `count` tiles, zero when nothing is shown.
pub fn strip_height(count: usize, width: u16, max_rows: usize) -> u16 {
    if count == 0 || max_rows == 0 || width == 0 {
        0
    } else {
        TILE_HEIGHT
    }
}

/// Rectangles for the tiles visible from `scroll` onward.
pub fn tile_areas(count: usize, area: Rect, scroll: usize) -> Vec<Rect> {
    let (widths, visible) = metrics(count, area.width);
    if visible == 0 {
        return Vec::new();
    }
    let scroll = scroll.min(count.saturating_sub(visible));
    let end = (scroll + visible).min(count);
    let mut x = area.x;
    (scroll..end)
        .enumerate()
        .map(|(slot, _)| {
            let width = widths[slot];
            let rect = Rect {
                x,
                y: area.y,
                width,
                height: TILE_HEIGHT,
            };
            x = x.saturating_add(width).saturating_add(GAP);
            rect
        })
        .collect()
}

/// Inner width of a tile, borders removed.
pub fn tile_inner(width: u16) -> usize {
    width.saturating_sub(2) as usize
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::text::Span;

    fn tile(id: &str, running: usize, queued: usize) -> WorkerTile {
        WorkerTile {
            session_id: id.to_string(),
            id: id.to_string(),
            name: format!("worker-{id}"),
            running,
            queued,
            busy: running > 0,
            attention: false,
            detail: vec!["cargo test · 3s".into()],
        }
    }

    #[test]
    fn a_wide_row_fills_the_width_and_splits_it_evenly() {
        // 70 cells for two tiles and one gap: 35 + 1 + 34.
        let area = Rect::new(0, 0, 70, 9);
        let areas = tile_areas(2, area, 0);
        assert_eq!(areas.len(), 2, "two workers, two tiles");
        assert_eq!(areas[0].y, areas[1].y, "both sit on the one strip row");
        assert_eq!(
            areas.iter().map(|rect| rect.width).collect::<Vec<_>>(),
            vec![35, 34],
            "the row uses every cell and the remainder goes to the first tile"
        );
        assert_eq!(areas[1].right(), area.right(), "the row reaches the edge");
        assert_eq!(visible_tiles(2, 70), 2);
        assert_eq!(max_scroll(2, 70), 0);
    }

    #[test]
    fn five_workers_split_the_whole_width() {
        let areas = tile_areas(5, Rect::new(0, 0, 70, 9), 0);
        assert_eq!(areas.len(), 5, "five columns fit");
        assert_eq!(
            areas.iter().map(|rect| rect.width).collect::<Vec<_>>(),
            vec![14, 13, 13, 13, 13],
        );
        assert_eq!(visible_tiles(5, 70), 5);
        assert_eq!(max_scroll(5, 70), 0);
    }

    #[test]
    fn more_than_five_workers_keep_fifth_columns_and_scroll() {
        // Nine workers stay at 1/5 width; only five are on screen at a time.
        assert_eq!(visible_tiles(9, 70), 5);
        assert_eq!(max_scroll(9, 70), 4);
        let areas = tile_areas(9, Rect::new(0, 0, 70, 9), 0);
        assert_eq!(areas.len(), 5, "only the first window is drawn");
        assert_eq!(
            areas.iter().map(|rect| rect.width).collect::<Vec<_>>(),
            vec![14, 13, 13, 13, 13],
        );
    }

    #[test]
    fn scrolling_moves_the_window_without_running_past_the_end() {
        let area = Rect::new(0, 0, 70, 9);
        let first = tile_areas(9, area, 0);
        let last = tile_areas(9, area, 4);
        assert_eq!(first.len(), last.len(), "the window keeps its width");
        assert_eq!(
            first[0].x, last[0].x,
            "tiles slide their content, not their slot"
        );
        assert!(last.iter().all(|rect| rect.right() <= area.right()));
        // Past the end the offset clamps instead of drawing empty slots.
        assert_eq!(tile_areas(9, area, usize::MAX), last);
    }

    #[test]
    fn no_workers_reserves_no_height() {
        assert_eq!(strip_height(0, 70, 1), 0);
        assert!(tile_areas(0, Rect::new(0, 0, 70, 9), 0).is_empty());
    }

    #[test]
    fn a_cjk_name_stays_inside_the_tile() {
        let mut worker = tile("abcd1234", 1, 0);
        worker.name = "协调者工作".into();
        let inner = tile_inner(14);
        let lines = worker.lines(inner);
        assert_eq!(lines.len(), TILE_CONTENT_ROWS);
        for line in &lines {
            assert!(
                glyphs::width(line) <= inner,
                "line overflowed its tile: {line:?}"
            );
        }
    }

    #[test]
    fn a_tile_is_six_rows_tall_and_shows_four_content_rows() {
        let mut worker = tile("abcd1234", 1, 0);
        worker.detail =
            vec!["apply_patch crates/eix-tui/src/tui/widgets/blocks.rs and run cargo test".into()];
        let lines = worker.lines(12);
        assert_eq!(TILE_HEIGHT, 6, "four content rows plus two borders");
        assert_eq!(lines.len(), TILE_CONTENT_ROWS);
        assert!(lines[0].contains("abcd1234"));
        // A long activity wraps onto the remaining rows instead of being cut.
        assert!(lines[1..].iter().any(|line| line.contains("crates/eix")));
        assert!(lines.iter().all(|line| glyphs::width(line) <= 12));
    }

    #[test]
    fn narrow_widths_do_not_panic_and_never_scroll_backwards() {
        for width in [1u16, 2, 3, 20, 70] {
            let area = Rect::new(0, 0, width, 9);
            for scroll in [0usize, 3, usize::MAX] {
                let areas = tile_areas(3, area, scroll);
                assert!(!areas.is_empty(), "width {width} rendered nothing");
                for rect in &areas {
                    assert!(rect.right() <= area.right(), "width {width} overflowed");
                }
            }
        }
    }

    /// The three empty states must be distinguishable without colour: their
    /// wording and their marker both differ, and only the failure is
    /// actionable and red.
    #[test]
    fn the_three_empty_states_read_differently() {
        use super::{EmptyPane, EMPTY_DANGER};

        let states = [EmptyPane::NewSession, EmptyPane::Loading, EmptyPane::Failed];
        let messages: Vec<&str> = states.iter().map(|state| state.line()).collect();
        for (index, message) in messages.iter().enumerate() {
            assert!(!message.is_empty(), "state {index} has no text");
            let duplicate = messages
                .iter()
                .enumerate()
                .any(|(other, candidate)| other != index && candidate == message);
            assert!(!duplicate, "state {index} repeats {message:?}");
        }
        assert_eq!(EmptyPane::NewSession.line(), "○ no sessions yet");
        assert_eq!(EmptyPane::Loading.line(), "◌ loading session…");
        assert_eq!(EmptyPane::Failed.line(), "! could not load the session");
        assert_eq!(EmptyPane::NewSession.hint(), "press n to create one");

        // The marker is the first glyph of `line()`, which is what carries the
        // state when colour is unavailable.
        let markers: Vec<char> = states
            .iter()
            .map(|state| state.line().chars().next().expect("a marker"))
            .collect();
        assert_eq!(markers, vec!['○', '◌', '!'], "each state has its own glyph");

        assert_eq!(EmptyPane::Loading.hint(), "", "a spinner needs no advice");
        assert!(
            EmptyPane::Failed
                .hint()
                .contains("press p to pick another one"),
            "{}",
            EmptyPane::Failed.hint()
        );
        assert_eq!(EmptyPane::Failed.style(None).fg, Some(EMPTY_DANGER));
        assert_eq!(EMPTY_DANGER, Color::Red, "a basic colour survives 256 mode");
        assert_ne!(
            EmptyPane::Failed.style(None).fg,
            EmptyPane::NewSession.style(None).fg,
            "failure must not look like a fresh thread"
        );
    }

    /// An unfocused body steps every span down by the same amount, including
    /// the runs that carry their own colour: patching only the line style used
    /// to leave those at full contrast beside the grey ones.
    #[test]
    fn an_unfocused_pane_body_is_blended_uniformly() {
        use super::{card_style, suppress_line};

        let page = Color::Rgb(252, 253, 253);
        let ink = Color::Rgb(51, 51, 51);
        let accent = Color::Rgb(30, 102, 245);
        let theme = Theme {
            background: Some(page),
            normal: Some(ink),
            comment: Some(Color::Rgb(153, 153, 153)),
            ..Theme::default()
        };
        let mut line = Line::from(vec![
            Span::raw("plain"),
            Span::styled("heading", Style::default().add_modifier(Modifier::BOLD)),
            Span::styled("accent", Style::default().fg(accent)),
        ]);
        suppress_line(&mut line, theme);

        let blend = |channel: u8, background: u8| {
            crate::tui::theme::blend_channel(channel, background, PANE_IDLE_OPACITY)
        };
        let blended_ink = Color::Rgb(blend(51, 252), blend(51, 253), blend(51, 253));
        // The plain run and the bold one both fall back to the theme's normal
        // colour, so they must land on the same suppressed tone.
        assert_eq!(line.spans[0].style.fg, Some(blended_ink));
        assert_eq!(line.spans[1].style.fg, Some(blended_ink));
        assert_eq!(
            line.spans[2].style.fg,
            Some(Color::Rgb(blend(30, 252), blend(102, 253), blend(245, 253),)),
            "a coloured run is blended, not left at full strength"
        );
        for span in &line.spans {
            assert!(
                !span.style.add_modifier.contains(Modifier::BOLD),
                "BOLD would out-render the blend on a dim terminal"
            );
            assert!(
                !span.style.add_modifier.contains(Modifier::DIM),
                "an RGB page is blended instead of asking the terminal for faint"
            );
        }

        // A card is answerable, so it never takes the suppressed style.
        let card = card_style(Some(ink));
        assert_eq!(card.fg, Some(ink));
    }

    /// Without a known page, there is no colour to blend toward: the terminal
    /// owns the foreground, so the body keeps its colour and takes DIM.
    #[test]
    fn a_body_without_a_known_page_falls_back_to_dim() {
        use super::suppress_line;

        let mut line = Line::from(Span::styled(
            "text",
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        ));
        suppress_line(&mut line, Theme::default());

        let style = line.spans[0].style;
        assert_eq!(style.fg, Some(Color::White));
        assert!(style.add_modifier.contains(Modifier::DIM));
        assert!(!style.add_modifier.contains(Modifier::BOLD));
    }
}
