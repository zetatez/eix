//! Pane layout and safe-area insets, with no egui types so the decisions can be
//! tested on a host.

/// Android reports insets in physical pixels; the integration converts them to
/// egui points before calling [`apply_insets`].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Insets {
    pub left: f32,
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Area {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Area {
    pub fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }
}

/// From this width up a rail and a transcript can share a row.
pub const TWO_PANE_MIN_WIDTH: f32 = 600.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Rail and transcript side by side.
    TwoPane,
    /// One pane at a time; the rail is a full-width layer over the chat.
    Compact,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Layout {
    pub mode: Mode,
    /// Rail shown at start. In compact mode the chat wins: the user came to
    /// read, and the toggle is one tap away.
    pub rail_on_start: bool,
}

/// Handheld landscape splits; everything else, including a tall phone, stays
/// compact. Width must beat height, so a square window is not "landscape".
pub fn for_viewport(width: f32, height: f32) -> Layout {
    if width >= TWO_PANE_MIN_WIDTH && width > height {
        Layout {
            mode: Mode::TwoPane,
            rail_on_start: true,
        }
    } else {
        Layout {
            mode: Mode::Compact,
            rail_on_start: false,
        }
    }
}

/// Shrink a window rect by the system bars and cutout. A negative inset would
/// grow the rect, so it is clamped away.
pub fn apply_insets(area: Area, insets: Insets) -> Area {
    let left = insets.left.max(0.0);
    let top = insets.top.max(0.0);
    let right = insets.right.max(0.0);
    let bottom = insets.bottom.max(0.0);
    Area {
        x: area.x + left,
        y: area.y + top,
        w: (area.w - left - right).max(0.0),
        h: (area.h - top - bottom).max(0.0),
    }
}

#[cfg(test)]
mod tests {
    use super::{apply_insets, for_viewport, Area, Insets, Mode, TWO_PANE_MIN_WIDTH};

    #[test]
    fn a_handheld_in_landscape_splits_into_two_panes() {
        let layout = for_viewport(780.0, 360.0);
        assert_eq!(layout.mode, Mode::TwoPane);
        assert!(layout.rail_on_start);
    }

    #[test]
    fn a_portrait_phone_stays_compact_even_when_wide_enough() {
        let layout = for_viewport(TWO_PANE_MIN_WIDTH + 60.0, 1000.0);
        assert_eq!(layout.mode, Mode::Compact);
        assert!(!layout.rail_on_start);
    }

    #[test]
    fn a_square_window_is_compact() {
        assert_eq!(for_viewport(800.0, 800.0).mode, Mode::Compact);
    }

    #[test]
    fn a_narrow_landscape_window_is_compact() {
        assert_eq!(
            for_viewport(TWO_PANE_MIN_WIDTH - 1.0, 300.0).mode,
            Mode::Compact
        );
    }

    #[test]
    fn insets_shrink_the_usable_area() {
        let area = apply_insets(
            Area::new(0.0, 0.0, 800.0, 400.0),
            Insets {
                left: 10.0,
                top: 20.0,
                right: 10.0,
                bottom: 40.0,
            },
        );
        assert_eq!(area, Area::new(10.0, 20.0, 780.0, 340.0));
    }

    #[test]
    fn oversized_insets_clamp_to_zero_instead_of_going_negative() {
        let area = apply_insets(
            Area::new(0.0, 0.0, 100.0, 100.0),
            Insets {
                left: 60.0,
                top: 60.0,
                right: 60.0,
                bottom: 60.0,
            },
        );
        assert_eq!(area.w, 0.0);
        assert_eq!(area.h, 0.0);
    }
}
