use super::*;

mod keys;
mod menus;
pub(super) mod open;
mod ops;
mod state;
mod view;

/// Page background for the git-changes window and its right-hand preview.
///
/// A palette with a page or panel colour fills it, matching both sides of the
/// window; the transparent `inherit` theme has neither and returns `Reset`, so
/// the terminal background shows through instead of an opaque overlay
/// fallback.
fn git_changes_background(theme: Theme) -> Color {
    theme.background.or(theme.panel).unwrap_or(Color::Reset)
}
