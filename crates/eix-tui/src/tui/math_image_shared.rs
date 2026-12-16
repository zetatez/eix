//! The types both `math_image` builds expose.
//!
//! Android compiles [`super::math_image_android`] instead of
//! [`super::math_image`], because `ratatui-image` cannot build there. Callers
//! are the same on both targets and construct `Placement`, `Pending` and
//! `Status` themselves, so the shapes live here once and each build re-exports
//! them. Anything that differs between the builds is a field-level `cfg`, not a
//! second definition: a drifted copy would otherwise stay invisible until
//! somebody compiled for Android.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU16, Ordering};

use ratatui::style::Color;

/// An image encoded for the active terminal protocol. Despite the name it is
/// also used for user attachments and `view_image` thumbnails, not only math.
#[derive(Clone)]
pub struct MathImage {
    /// The encoded image. Android has no protocol to encode into, so the field
    /// only exists where `ratatui-image` does.
    #[cfg(not(target_os = "android"))]
    pub protocol: std::sync::Arc<ratatui_image::protocol::Protocol>,
    pub cols: u16,
    pub rows: u16,
}

/// Which external tool produces the PNG for a source string. Both kinds share
/// the worker pool, the on-disk cache and the pending/relayout protocol; only
/// the rasterizer differs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    /// `latex` + `dvipng`, with the `xelatex` fallback.
    Latex,
    /// `mmdc` (mermaid-cli) rendering a `mermaid` fenced block.
    Mermaid,
}

/// Where a placed image came from, so a magnified view can re-render it at a
/// larger size instead of upscaling the thumbnail.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ImageSource {
    /// Nothing reopenable: a compiled formula or a rendered diagram.
    #[default]
    None,
    /// A local image path (relative to the session cwd when not absolute).
    File(PathBuf),
    /// An inline `data:image/...` URI.
    DataUri(String),
    /// A bare base64 payload (provider-supplied image bytes).
    Base64(String),
    /// An `http://` or `https://` image URL.
    Remote(String),
}

impl ImageSource {
    /// Classify a Markdown image destination or an attachment path.
    pub fn from_dest(dest: &str) -> Self {
        if dest.is_empty() {
            return Self::None;
        }
        if dest.starts_with("data:") {
            return Self::DataUri(dest.to_string());
        }
        if dest.starts_with("http://") || dest.starts_with("https://") {
            return Self::Remote(dest.to_string());
        }
        Self::File(PathBuf::from(dest))
    }
}

/// One image pinned to a rendered transcript line. `line` is relative to the
/// block that produced it; `column` is the first cell of the image.
#[derive(Clone)]
pub struct Placement {
    pub line: usize,
    pub column: u16,
    pub image: MathImage,
    /// Where the image came from; [`ImageSource::None`] for generated images.
    pub source: ImageSource,
}

/// A formula waiting for its PNG. The transcript keeps these so the viewport
/// can request renders and notice when an image becomes available.
#[derive(Clone, Debug)]
pub struct Pending {
    pub kind: Kind,
    pub line: usize,
    pub source: String,
    pub width: usize,
    pub color: Option<Color>,
    /// Inline images are scaled to a single row; display math keeps its own
    /// vertical size.
    pub inline: bool,
}

/// Background work ordering. Formulas inside or near the viewport go first;
/// the rest is warmed after the first frame.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Priority {
    Visible,
    /// Android queues no renders at all, so nothing constructs this variant
    /// there; the desktop module's prewarm pass does.
    #[cfg_attr(target_os = "android", allow(dead_code))]
    Prewarm,
}

/// Why image rendering is on or off. Exposed to the status bar and `/math`.
#[derive(Clone)]
pub struct Status {
    pub enabled: bool,
    /// `kitty`, `sixel`, `iterm2`, or `off`.
    pub protocol: String,
    /// Set when images are disabled or detection failed.
    pub reason: Option<String>,
    pub dpi: u32,
    pub last_error: Option<String>,
}

/// Rows the focused pane can currently show. The viewport sets this on every
/// frame so a tall image is scaled to the space it actually has instead of to
/// a fixed cap, and a short pane never reserves rows it cannot display.
pub static VIEWPORT_ROWS: AtomicU16 = AtomicU16::new(0);

pub fn set_viewport_rows(rows: usize) {
    VIEWPORT_ROWS.store(rows.min(u16::MAX as usize) as u16, Ordering::Relaxed);
}

/// Quantize a pane height for use as a thumbnail row budget. The prompt box
/// grows with the draft, so an exact height would re-render the whole
/// transcript (and re-decode every thumbnail) each time the draft crosses a
/// row boundary.
pub fn viewport_rows(rows: usize) -> usize {
    let rows = rows.max(1);
    // Tiny viewports keep their exact height: rounding a 3-row pane down to a
    // 1-row image budget would make thumbnails useless there.
    if rows < 4 {
        rows
    } else {
        rows - rows % 4
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The row budget is quantized so a draft growing the prompt by one row
    /// does not invalidate the cached transcript.
    #[test]
    fn viewport_rows_are_quantized() {
        assert_eq!(viewport_rows(0), 1);
        assert_eq!(viewport_rows(3), 3);
        assert_eq!(viewport_rows(4), 4);
        assert_eq!(viewport_rows(5), 4);
        assert_eq!(viewport_rows(41), 40);
    }
}
