//! The active-worker block grid at the top of a coordinator pane.
//!
//! One tile per worker session with a queued or running task. Tiles share the
//! pane width up to a readable cap; when the row cannot hold every worker at
//! its minimum width, the strip scrolls horizontally instead of wrapping or
//! hiding workers behind a `+K more` marker.

use crate::tui::glyphs;
use ratatui::layout::Rect;

/// Narrowest a tile may become before the row starts scrolling.
pub const MIN_TILE_WIDTH: u16 = 26;
/// A single worker stops growing here so it never spans the whole pane.
pub const MAX_TILE_WIDTH: u16 = 40;
/// Two content rows plus the top and bottom border.
pub const TILE_HEIGHT: u16 = 4;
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
    /// What the worker is doing now: the current tool, elapsed time or the
    /// approval it is blocked on. Clipped to the tile when drawn.
    pub detail: String,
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

    /// The tile's two content lines, already clipped to its inner width.
    ///
    /// The id never shrinks: it is how a reader matches a tile to a session.
    /// The second line carries the live activity, which is the reason the tile
    /// is taller than the title row.
    pub fn lines(&self, inner: usize) -> (String, String) {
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
        (
            format!("{text}{}{counts}", " ".repeat(pad)),
            glyphs::truncate(&self.detail, inner),
        )
    }
}

/// Width shared by the tiles and how many fit without scrolling.
fn metrics(count: usize, width: u16) -> (u16, usize) {
    if count == 0 || width == 0 {
        return (0, 0);
    }
    let count = u16::try_from(count).unwrap_or(u16::MAX);
    let share = width.saturating_sub(count.saturating_sub(1) * GAP) / count;
    if share >= MIN_TILE_WIDTH {
        // Every worker fits: widen the tiles up to the readable cap.
        (share.min(MAX_TILE_WIDTH), count as usize)
    } else {
        // The row cannot hold them all, so pin the width and scroll.
        let visible = ((width + GAP) / (MIN_TILE_WIDTH + GAP)).max(1) as usize;
        (MIN_TILE_WIDTH, visible.min(count as usize))
    }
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
    let (width, visible) = metrics(count, area.width);
    if visible == 0 {
        return Vec::new();
    }
    let scroll = scroll.min(count.saturating_sub(visible));
    let end = (scroll + visible).min(count);
    (scroll..end)
        .enumerate()
        .filter_map(|(slot, _)| {
            let x = area.x + slot as u16 * (width + GAP);
            // Let the last tile of a narrow row take the leftover cells instead
            // of running past the edge.
            let width = width.min(area.right().saturating_sub(x));
            (width > 0).then_some(Rect {
                x,
                y: area.y,
                width,
                height: TILE_HEIGHT,
            })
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

    fn tile(id: &str, running: usize, queued: usize) -> WorkerTile {
        WorkerTile {
            session_id: id.to_string(),
            id: id.to_string(),
            name: format!("worker-{id}"),
            running,
            queued,
            busy: running > 0,
            attention: false,
            detail: "cargo test · 3s".into(),
        }
    }

    #[test]
    fn a_wide_row_shares_its_width_and_keeps_every_tile_on_one_row() {
        // 70 cells for two 34-wide tiles plus the gap: both fit, no scroll.
        let area = Rect::new(0, 0, 70, 9);
        let areas = tile_areas(2, area, 0);
        assert_eq!(areas.len(), 2, "two workers, two tiles");
        assert_eq!(areas[0].y, areas[1].y, "both sit on the one strip row");
        assert!(areas.iter().all(|rect| rect.right() <= area.right()));
        assert_eq!(visible_tiles(2, 70), 2);
        assert_eq!(max_scroll(2, 70), 0);
    }

    #[test]
    fn overflowing_workers_keep_their_minimum_width_and_scroll() {
        // Nine workers cannot fit at 26 cells each in 70 cells.
        assert_eq!(visible_tiles(9, 70), 2);
        assert_eq!(max_scroll(9, 70), 7);
        let areas = tile_areas(9, Rect::new(0, 0, 70, 9), 0);
        assert_eq!(areas.len(), 2, "only the first window is drawn");
        assert_eq!(areas[0].width, MIN_TILE_WIDTH);
    }

    #[test]
    fn scrolling_moves_the_window_without_running_past_the_end() {
        let area = Rect::new(0, 0, 70, 9);
        let first = tile_areas(9, area, 0);
        let last = tile_areas(9, area, 7);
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
        let inner = tile_inner(MIN_TILE_WIDTH);
        let (top, detail) = worker.lines(inner);
        assert!(
            glyphs::width(&top) <= inner,
            "title overflowed its tile: {top:?}"
        );
        assert!(
            glyphs::width(&detail) <= inner,
            "detail overflowed its tile: {detail:?}"
        );
    }

    #[test]
    fn narrow_widths_do_not_panic_and_never_scroll_backwards() {
        for width in [1u16, 20, MIN_TILE_WIDTH] {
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
}
