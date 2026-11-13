//! The active-worker block grid at the top of a coordinator pane.
//!
//! One fixed-width tile per worker session with a queued or running task. Tiles
//! wrap by measured width, and a run that does not fit ends in a `+K more` tile
//! instead of spilling into the transcript.

use crate::tui::glyphs;
use ratatui::layout::Rect;

/// Outer tile width, borders included.
pub const TILE_WIDTH: u16 = 22;
/// One content row plus the top and bottom border.
pub const TILE_HEIGHT: u16 = 3;
/// One blank column between tiles, so borders never touch.
pub const GAP: u16 = 1;
/// Most tile rows a pane may give up; the conversation keeps the rest.
pub const MAX_ROWS: usize = 2;

/// Tile rows this pane can spare while keeping at least one transcript line.
pub fn max_rows(inner_height: usize) -> usize {
    (inner_height.saturating_sub(1) / TILE_HEIGHT as usize).min(MAX_ROWS)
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

    /// The tile's one content line, already clipped to its inner width.
    pub fn line(&self, inner: usize) -> String {
        let counts = self.counts();
        // The id never shrinks: it is how a reader matches a tile to a session.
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
        format!("{text}{}{counts}", " ".repeat(pad))
    }
}

/// How many tiles fit side by side in `width`.
pub fn per_row(width: u16) -> usize {
    if width < TILE_WIDTH {
        return 1;
    }
    let step = TILE_WIDTH + GAP;
    ((width + GAP) / step).max(1) as usize
}

/// Rows needed for `count` tiles at `width`, and how many actually fit.
///
/// Returns `(rows, shown)`: `shown < count` means the last row ends in a
/// `+K more` tile, so the caller renders `shown` tiles plus that marker.
pub fn fit(count: usize, width: u16, max_rows: usize) -> (usize, usize) {
    if count == 0 || max_rows == 0 {
        return (0, 0);
    }
    let per_row = per_row(width);
    let rows = count.div_ceil(per_row);
    if rows <= max_rows {
        return (rows, count);
    }
    // The final row must carry the `+K more` tile, so it holds one fewer.
    let shown = per_row * (max_rows - 1) + per_row.saturating_sub(1);
    (max_rows, shown.min(count))
}

/// Height the strip occupies for `count` tiles, zero when there is nothing.
pub fn strip_height(count: usize, width: u16, max_rows: usize) -> u16 {
    let (rows, _) = fit(count, width, max_rows);
    if rows == 0 {
        return 0;
    }
    rows as u16 * TILE_HEIGHT
}

/// Rectangles for the visible tiles, plus the `+K more` tile when clipped.
pub fn tile_areas(count: usize, area: Rect, max_rows: usize) -> Vec<Rect> {
    let (rows, shown) = fit(count, area.width, max_rows);
    if rows == 0 {
        return Vec::new();
    }
    let per_row = per_row(area.width);
    let mut areas = Vec::new();
    for slot in 0..shown {
        let row = slot / per_row;
        let column = slot % per_row;
        // Let the last tile of a narrow row take the leftover cells instead of
        // running past the edge.
        let x = area.x + column as u16 * (TILE_WIDTH + GAP);
        let width = TILE_WIDTH.min(area.right().saturating_sub(x));
        if width == 0 {
            break;
        }
        areas.push(Rect {
            x,
            y: area.y + row as u16 * TILE_HEIGHT,
            width,
            height: TILE_HEIGHT,
        });
    }
    if shown < count {
        let row = shown / per_row;
        let column = shown % per_row;
        let x = area.x + column as u16 * (TILE_WIDTH + GAP);
        let width = TILE_WIDTH.min(area.right().saturating_sub(x));
        if width > 0 {
            areas.push(Rect {
                x,
                y: area.y + row as u16 * TILE_HEIGHT,
                width,
                height: TILE_HEIGHT,
            });
        }
    }
    areas
}

/// Text for the `+K more` tile.
pub fn more_label(hidden: usize) -> String {
    format!("+{hidden} more")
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
        }
    }

    #[test]
    fn a_wide_row_holds_several_tiles_and_never_exceeds_the_width() {
        // 70 cells fits three 22-wide tiles with their gaps.
        assert_eq!(per_row(70), 3);
        let area = Rect::new(0, 0, 70, 9);
        let areas = tile_areas(2, area, 3);
        assert_eq!(areas.len(), 2, "two workers, two tiles");
        assert_eq!(areas[0].y, areas[1].y, "both sit on the first row");
        assert!(areas.iter().all(|rect| rect.right() <= area.right()));
    }

    #[test]
    fn five_tiles_at_three_per_row_wrap_into_three_then_two() {
        let area = Rect::new(0, 0, 70, 12);
        let areas = tile_areas(5, area, 4);
        assert_eq!(areas.len(), 5);
        let first_row = areas.iter().filter(|r| r.y == area.y).count();
        assert_eq!(first_row, 3, "three tiles on the first row");
        assert_eq!(areas.len() - first_row, 2, "then two");
    }

    #[test]
    fn narrow_widths_put_one_tile_per_row_and_do_not_panic() {
        for width in [1u16, 20] {
            let area = Rect::new(0, 0, width, 9);
            let areas = tile_areas(3, area, 3);
            assert!(!areas.is_empty(), "width {width} rendered nothing");
            for (index, rect) in areas.iter().enumerate() {
                assert!(rect.right() <= area.right(), "width {width} overflowed");
                if index > 0 {
                    assert!(rect.y > areas[index - 1].y || rect.height == 0);
                }
            }
        }
    }

    #[test]
    fn no_workers_reserves_no_height() {
        assert_eq!(strip_height(0, 70, 3), 0);
        assert!(tile_areas(0, Rect::new(0, 0, 70, 9), 3).is_empty());
    }

    #[test]
    fn a_clipped_run_ends_in_a_more_tile_with_the_right_count() {
        // Nine tiles, two rows of three: five show, four hide.
        let (rows, shown) = fit(9, 70, 2);
        assert_eq!(rows, 2);
        assert_eq!(shown, 5);
        assert_eq!(more_label(9 - shown), "+4 more");
        // The marker gets its own rectangle after the visible tiles.
        let areas = tile_areas(9, Rect::new(0, 0, 70, 6), 2);
        assert_eq!(areas.len(), 6, "five tiles plus the marker");
    }

    #[test]
    fn a_cjk_name_stays_inside_the_tile() {
        let mut worker = tile("abcd1234", 1, 0);
        worker.name = "协调者工作".into();
        let inner = tile_inner(TILE_WIDTH);
        assert!(
            glyphs::width(&worker.line(inner)) <= inner,
            "content overflowed its tile: {:?}",
            worker.line(inner)
        );
    }
}
