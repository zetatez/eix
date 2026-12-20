//! Graphics-protocol rendering, stubbed out on Android.
//!
//! `ratatui-image` encodes Kitty, Sixel and iTerm2 images, and its
//! shared-memory path reaches for `rustix::shm`, which rustix does not expose
//! on Android. No crate release fixes that, and a Termux terminal has no
//! graphics protocol to paint into anyway, so Android builds the module
//! without it: every entry point keeps the signature its callers use and
//! reports "no protocol", exactly like a terminal that answers none of the
//! probes. Display math, diagrams and image attachments then fall back to the
//! character grid in [`super::math`].
//!
//! The types and the viewport bookkeeping are shared with `math_image.rs`
//! through [`super::math_image_shared`], so only the entry points below differ
//! between the two builds.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use eix_core::config::{ImagesConfig, MathConfig, MermaidConfig};
use ratatui::style::Color;

pub use super::math_image_shared::{
    set_viewport_rows, viewport_rows, ImageSource, Kind, MathImage, Pending, Placement, Priority,
    Status,
};

const NO_PROTOCOL: &str = "android build has no terminal graphics protocol";

static RAW_SOURCE: AtomicBool = AtomicBool::new(false);
static STATUS: Mutex<Option<Status>> = Mutex::new(None);

/// Probe the terminal and apply `[math]`, `[images]` and `[mermaid]` settings.
/// Always reports that images are unusable, but still honours the settings
/// that decide whether formulas fall back to the character grid or stay raw.
pub fn init(config: &MathConfig, _images: &ImagesConfig, _mermaid: &MermaidConfig) -> bool {
    let env_disabled = std::env::var("EIX_MATH_IMAGES").is_ok_and(|value| {
        matches!(
            value.to_ascii_lowercase().as_str(),
            "0" | "off" | "false" | "no"
        )
    });
    RAW_SOURCE.store(env_disabled || !config.images, Ordering::Relaxed);
    if let Ok(mut status) = STATUS.lock() {
        *status = Some(Status {
            enabled: false,
            protocol: "off".into(),
            reason: Some(NO_PROTOCOL.into()),
            dpi: config.dpi,
            last_error: None,
        });
    }
    false
}

/// Re-run terminal detection and apply fresh settings.
pub fn reload(config: &MathConfig, images: &ImagesConfig, mermaid: &MermaidConfig) -> bool {
    init(config, images, mermaid)
}

pub fn enabled() -> bool {
    false
}

/// True when the user turned math off, so formulas stay as literal TeX.
pub fn raw_source() -> bool {
    RAW_SOURCE.load(Ordering::Relaxed)
}

pub fn status() -> Status {
    STATUS
        .lock()
        .ok()
        .and_then(|status| status.clone())
        .unwrap_or(Status {
            enabled: false,
            protocol: "off".into(),
            reason: Some(NO_PROTOCOL.into()),
            dpi: 200,
            last_error: None,
        })
}

/// Probe replies were never requested, so there is nothing to drain.
pub fn settle_probe() {}

/// Paint an encoded image over the cells its placeholder reserved. Unreachable
/// while [`enabled`] is false; it exists so the draw sites stay shared.
pub fn paint(_frame: &mut ratatui::Frame<'_>, _rect: ratatui::layout::Rect, _image: &MathImage) {}

pub fn render(_source: &str, _width: usize, _color: Option<Color>) -> Option<MathImage> {
    None
}

pub fn render_inline(_source: &str, _width: usize, _color: Option<Color>) -> Option<MathImage> {
    None
}

pub fn render_mermaid(_source: &str, _width: usize) -> Option<MathImage> {
    None
}

pub fn render_file(
    _path: &Path,
    _base: Option<&Path>,
    _max_cols: Option<u16>,
    _max_rows: Option<u16>,
) -> Option<MathImage> {
    None
}

pub fn render_data_uri(
    _uri: &str,
    _max_cols: Option<u16>,
    _max_rows: Option<u16>,
) -> Option<MathImage> {
    None
}

pub fn render_base64(
    _data: &str,
    _max_cols: Option<u16>,
    _max_rows: Option<u16>,
) -> Option<MathImage> {
    None
}

pub fn render_remote(
    _url: &str,
    _max_cols: Option<u16>,
    _max_rows: Option<u16>,
) -> Option<MathImage> {
    None
}

pub fn remote_revision() -> u64 {
    0
}

/// A miss can never turn into an image, so nothing is ever pending.
pub fn pending(
    _kind: Kind,
    _source: &str,
    _width: usize,
    _color: Option<Color>,
    _inline: bool,
) -> bool {
    false
}

pub fn displayable(
    _kind: Kind,
    _source: &str,
    _width: usize,
    _color: Option<Color>,
    _inline: bool,
) -> bool {
    false
}

pub fn request(_kind: Kind, _source: &str, _inline: bool, _priority: Priority) {}

pub fn prewarm() {}
