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
//! The desktop module defines the same items in `math_image.rs`; keep the two
//! in step when a caller starts using a new entry point.

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::sync::Mutex;

use eix_core::config::{ImagesConfig, MathConfig, MermaidConfig};
use ratatui::style::Color;

/// An image the active terminal cannot paint. Callers only ever reserve cells
/// from it, and every constructor here returns `None`, so it is a placeholder
/// for the shared shape rather than a value that gets drawn.
#[derive(Clone)]
pub struct MathImage {
    pub cols: u16,
    pub rows: u16,
}

/// Which external rasterizer produces an image. Only used to key pending work,
/// which is never queued on Android.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    Latex,
    Mermaid,
}

/// One image pinned to a rendered transcript line.
#[derive(Clone)]
pub struct Placement {
    pub line: usize,
    pub column: u16,
    pub image: MathImage,
}

/// A formula waiting for its PNG. Never queued on Android, but the transcript
/// still builds these values, so the fields mirror the desktop module.
#[derive(Clone, Debug)]
pub struct Pending {
    pub kind: Kind,
    pub line: usize,
    pub source: String,
    pub width: usize,
    pub color: Option<Color>,
    pub inline: bool,
}

/// Background work ordering.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Priority {
    Visible,
    /// Never queued here, since no work is started at all; kept so the enum
    /// matches the desktop module.
    #[allow(dead_code)]
    Prewarm,
}

/// Why image rendering is on or off. Exposed to the status bar and `/math`.
#[derive(Clone)]
pub struct Status {
    pub enabled: bool,
    pub protocol: String,
    pub reason: Option<String>,
    pub dpi: u32,
    pub last_error: Option<String>,
}

const NO_PROTOCOL: &str = "android build has no terminal graphics protocol";

static RAW_SOURCE: AtomicBool = AtomicBool::new(false);
static VIEWPORT_ROWS: AtomicU16 = AtomicU16::new(0);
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

pub fn set_viewport_rows(rows: usize) {
    VIEWPORT_ROWS.store(rows.min(u16::MAX as usize) as u16, Ordering::Relaxed);
}

/// Quantize a pane height for use as a thumbnail row budget, matching the
/// desktop module so layout math is identical on both builds.
pub fn viewport_rows(rows: usize) -> usize {
    let rows = rows.max(1);
    if rows < 4 {
        rows
    } else {
        rows - rows % 4
    }
}
