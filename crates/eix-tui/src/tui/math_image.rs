//! Render display math through the terminal's graphics protocol.
//!
//! The renderer shells out to a local LaTeX installation (`latex` + `dvipng`,
//! with an `xelatex` fallback for UTF-8/CJK formulas), then hands the PNG to
//! `ratatui-image`, which speaks Kitty, Sixel or iTerm2. When no protocol is
//! available, or the external tools are missing, callers fall back to the
//! character-grid renderer in [`super::math`].
//!
//! `mermaid` fenced blocks ride the same pipeline: [`Kind::Mermaid`] jobs shell
//! out to `mmdc` instead of TeX, and share the worker pool, the PNG cache and
//! the pending/relayout protocol. A missing `mmdc` or a failed render simply
//! leaves the block as its syntax-highlighted source.
//!
//! Images are cached by formula, available width and colour so scrolling and
//! redraws do not re-run LaTeX.
//!
//! Compilation is asynchronous: [`render`] only consumes PNGs that are already
//! in memory or on disk and returns `None` on a miss, so the first frame shows
//! the ASCII fallback. A small worker pool compiles visible formulas first,
//! then the rest of the session at low priority. [`displayable`] tells the UI
//! when a re-layout would replace a fallback with its image.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::io::{Cursor, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, SystemTime};

use base64::Engine as _;
use eix_core::config::{ImagesConfig, MathConfig, MermaidConfig};
use image::{imageops, DynamicImage, Rgba, RgbaImage};
use ratatui::layout::Size;
use ratatui::style::Color;
#[cfg(unix)]
use ratatui_image::picker::cap_parser::{Parser, QueryStdioOptions, Response};
use ratatui_image::picker::{Picker, ProtocolType};
use ratatui_image::protocol::Protocol;
#[cfg(unix)]
use ratatui_image::FontSize;
use ratatui_image::{FilterType, Resize};
use sha2::{Digest, Sha256};
use std::process::Stdio;

/// An image encoded for the active terminal protocol. Despite the name it is
/// also used for user attachments and `view_image` thumbnails, not only math.
#[derive(Clone)]
pub struct MathImage {
    pub protocol: Arc<Protocol>,
    pub cols: u16,
    pub rows: u16,
}

/// Paint an encoded image over the cells its placeholder reserved. Clipping
/// keeps a scrolled image inside the pane that owns it.
pub fn paint(frame: &mut ratatui::Frame<'_>, rect: ratatui::layout::Rect, image: &MathImage) {
    frame.render_widget(
        ratatui_image::Image::new(&image.protocol).allow_clipping(true),
        rect,
    );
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

/// One image pinned to a rendered transcript line. `line` is relative to the
/// block that produced it; `column` is the first cell of the image.
#[derive(Clone)]
pub struct Placement {
    pub line: usize,
    pub column: u16,
    pub image: MathImage,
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
    Prewarm,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct CacheKey {
    kind: Kind,
    source: String,
    width: usize,
    color: Option<Color>,
    /// Inline math is scaled to one row, so it cannot share an encoded image
    /// with the same formula rendered as display math.
    inline: bool,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct FileKey {
    path: String,
    max_cols: u16,
    max_rows: u16,
    /// Modification time so an edited file is re-read instead of serving a
    /// stale thumbnail from the cache.
    modified: Option<u128>,
}

/// Everything that changes the generated PNG. Inline math is compiled in text
/// style with a baseline strut, so it needs its own image.
///
/// The ink is deliberately absent: every formula is compiled once in
/// [`CANONICAL_INK`] and recoloured in memory for the theme, so switching
/// colorschemes never runs `latex` again.
#[derive(Clone, PartialEq, Eq, Hash)]
struct RenderKey {
    kind: Kind,
    source: String,
    inline: bool,
}

impl RenderKey {
    fn new(kind: Kind, source: &str, inline: bool) -> Self {
        Self {
            kind,
            source: source.to_string(),
            inline,
        }
    }
}

type RenderCache = HashMap<RenderKey, Result<Vec<u8>, String>>;

/// Bump when the generated PNG changes for the same source (preamble layout,
/// package list, engine flags, ...). The digest is part of every cache file
/// name, so old entries are simply ignored and pruned later.
const CACHE_VERSION: u32 = 6;

/// Ink every formula is compiled with. The PNG is recoloured in memory to the
/// theme's formula colour before it is handed to the terminal, which keeps the
/// compile cache independent of the palette.
const CANONICAL_INK: &str = "D8DEE9";

/// Upper bound for `~/.cache/eix/math`. A typical formula PNG is a few KiB,
/// so this holds thousands of renders.
const CACHE_MAX_BYTES: u64 = 64 * 1024 * 1024;

/// Inline math is fitted to the text row, which can be much taller than a
/// 10pt em at the user's display DPI. Rendering at least at this DPI keeps
/// that fit a downscale.
const INLINE_DPI_FLOOR: u32 = 300;

static CACHE_PRUNED: AtomicBool = AtomicBool::new(false);

#[derive(Clone)]
struct Settings {
    /// `[math].images`; general image thumbnails stay available regardless.
    math_images: bool,
    dpi: u32,
    max_source_bytes: usize,
    min_scale: f64,
    max_rows: u32,
    /// `[math].inline_scale`; clamped so a bad layer cannot make inline math
    /// overlap neighbouring rows.
    inline_scale: f64,
    /// `[images].thumbnail_width_ratio`; capped to `(0, 1]` so a bad layer
    /// cannot hide thumbnails by accident. Math formulas are laid out from
    /// their own cell budget, so this only caps raster images.
    thumbnail_width_ratio: f64,
    preamble: String,
    /// Persist rendered PNGs across runs. `EIX_MATH_CACHE=0` disables both
    /// reading and writing the on-disk cache.
    cache: bool,
    /// `[mermaid].images`; general image thumbnails stay available regardless.
    mermaid_images: bool,
    /// `[mermaid].command`: executable name or path for `mmdc`.
    mermaid_command: String,
    /// Charts larger than this on either edge are refused before rendering.
    mermaid_max_pixels: u32,
    mermaid_timeout: Duration,
}

impl Settings {
    fn from_config(config: &MathConfig, images: &ImagesConfig, mermaid: &MermaidConfig) -> Self {
        // `EIX_MATH_DPI` predates the config file and stays as an override for
        // scripts and quick experiments.
        let dpi = std::env::var("EIX_MATH_DPI")
            .ok()
            .and_then(|value| value.parse::<u32>().ok())
            .filter(|dpi| (50..=1200).contains(dpi))
            .unwrap_or(config.dpi);
        let cache = !std::env::var("EIX_MATH_CACHE").is_ok_and(|value| {
            matches!(
                value.to_ascii_lowercase().as_str(),
                "0" | "off" | "false" | "no"
            )
        });
        let command = mermaid.command.trim();
        Self {
            math_images: config.images,
            dpi,
            max_source_bytes: config.max_source_bytes,
            min_scale: f64::from(config.min_scale),
            max_rows: config.max_rows,
            inline_scale: f64::from(config.inline_scale.clamp(0.5, 1.5)),
            thumbnail_width_ratio: {
                let ratio = f64::from(images.thumbnail_width_ratio);
                if ratio > 0.0 && ratio <= 1.0 {
                    ratio
                } else {
                    THUMBNAIL_WIDTH_RATIO_FALLBACK
                }
            },
            preamble: config.preamble.clone(),
            cache,
            mermaid_images: mermaid.images,
            mermaid_command: if command.is_empty() {
                MermaidConfig::default().command
            } else {
                command.to_string()
            },
            mermaid_max_pixels: mermaid.max_pixels.max(16),
            mermaid_timeout: Duration::from_secs(mermaid.timeout_secs.clamp(1, 600)),
        }
    }

    /// DPI used to rasterize a formula. Inline math is scaled up to fill the
    /// text row, so it keeps a higher floor: the render is then downsampled
    /// (crisp) instead of enlarged (soft), even on a terminal with large cells.
    fn render_dpi(&self, inline: bool) -> u32 {
        if inline {
            self.dpi.max(INLINE_DPI_FLOOR)
        } else {
            self.dpi
        }
    }

    /// Whether a kind of source should be drawn as an image at all.
    fn images_for(&self, kind: Kind) -> bool {
        match kind {
            Kind::Latex => self.math_images,
            Kind::Mermaid => self.mermaid_images,
        }
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self::from_config(
            &MathConfig::default(),
            &ImagesConfig::default(),
            &MermaidConfig::default(),
        )
    }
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

struct Job {
    kind: Kind,
    source: String,
    inline: bool,
}

/// Background compile queue. Visible formulas are always taken before warmed
/// ones, and `active` deduplicates requests across panes and redraws.
#[derive(Default)]
struct Queue {
    visible: VecDeque<Job>,
    prewarm: VecDeque<Job>,
    active: HashSet<RenderKey>,
    shutdown: bool,
}

/// State shared with the compiler threads: the PNG cache and the queue. The
/// terminal picker stays on the UI thread; workers only produce PNG bytes.
struct Shared {
    settings: Settings,
    renders: Mutex<RenderCache>,
    known: Mutex<HashSet<RenderKey>>,
    /// Formulas discovered by the renderer and not yet offered to the warm
    /// queue. Draining this per frame keeps `prewarm` proportional to new
    /// formulas instead of the whole session.
    discovered: Mutex<VecDeque<RenderKey>>,
    /// Formulas whose compile failed. The ASCII fallback stays and the next
    /// frame does not retry them.
    failed: Mutex<HashSet<RenderKey>>,
    queue: Mutex<Queue>,
    wake: Condvar,
}

impl Shared {
    fn new(settings: Settings) -> Self {
        Self {
            settings,
            renders: Mutex::new(HashMap::new()),
            known: Mutex::new(HashSet::new()),
            discovered: Mutex::new(VecDeque::new()),
            failed: Mutex::new(HashSet::new()),
            queue: Mutex::new(Queue::default()),
            wake: Condvar::new(),
        }
    }

    /// PNG bytes from memory or disk. Missing means "needs a compile".
    fn cached_png(
        &self,
        kind: Kind,
        source: &str,
        inline: bool,
    ) -> Option<Result<Vec<u8>, String>> {
        let key = RenderKey::new(kind, source, inline);
        if let Ok(cache) = self.renders.lock() {
            if let Some(cached) = cache.get(&key) {
                return Some(cached.clone());
            }
        }
        let path = disk_path(&self.settings, kind, source, inline)?;
        let png = read_cached_png(&path)?;
        let cached = Ok(png);
        if let Ok(mut cache) = self.renders.lock() {
            cache.insert(key, cached.clone());
        }
        Some(cached)
    }

    fn is_ready(&self, kind: Kind, source: &str, inline: bool) -> bool {
        self.renders
            .lock()
            .ok()
            .and_then(|cache| {
                cache
                    .get(&RenderKey::new(kind, source, inline))
                    .map(Result::is_ok)
            })
            .unwrap_or(false)
    }

    /// Queue one formula. Returns whether new work was added.
    fn enqueue(&self, kind: Kind, source: &str, inline: bool, priority: Priority) -> bool {
        let key = RenderKey::new(kind, source, inline);
        if !self.settings.images_for(kind) || self.is_ready(kind, source, inline) {
            return false;
        }
        if self
            .failed
            .lock()
            .map(|failed| failed.contains(&key))
            .unwrap_or(false)
        {
            return false;
        }
        let Ok(mut queue) = self.queue.lock() else {
            return false;
        };
        if queue.shutdown {
            return false;
        }
        if queue.active.contains(&key) {
            // A visible request must not sit behind warmed formulas.
            if priority == Priority::Visible {
                if let Some(index) = queue.prewarm.iter().position(|job| {
                    job.kind == kind && job.source == source && job.inline == inline
                }) {
                    if let Some(job) = queue.prewarm.remove(index) {
                        queue.visible.push_back(job);
                    }
                }
            }
            return false;
        }
        queue.active.insert(key);
        let job = Job {
            kind,
            source: source.to_string(),
            inline,
        };
        match priority {
            Priority::Visible => queue.visible.push_back(job),
            Priority::Prewarm => queue.prewarm.push_back(job),
        }
        drop(queue);
        self.wake.notify_one();
        true
    }
}

/// Owns the compiler threads. Dropping the service (for example `/math
/// reload`) asks them to stop after the current formula.
struct Workers {
    shared: Arc<Shared>,
}

impl Workers {
    fn spawn(shared: Arc<Shared>) -> Self {
        let count = std::thread::available_parallelism()
            .map(std::num::NonZeroUsize::get)
            .unwrap_or(1)
            .clamp(1, 4);
        for index in 0..count {
            let worker = Arc::clone(&shared);
            let _ = std::thread::Builder::new()
                .name(format!("eix-math-{index}"))
                .spawn(move || compile_worker(worker));
        }
        Self { shared }
    }
}

impl Drop for Workers {
    fn drop(&mut self) {
        if let Ok(mut queue) = self.shared.queue.lock() {
            queue.shutdown = true;
            queue.visible.clear();
            queue.prewarm.clear();
        }
        self.shared.wake.notify_all();
    }
}

fn compile_worker(shared: Arc<Shared>) {
    loop {
        let job = {
            let Ok(mut queue) = shared.queue.lock() else {
                return;
            };
            loop {
                if queue.shutdown {
                    return;
                }
                if let Some(job) = queue
                    .visible
                    .pop_front()
                    .or_else(|| queue.prewarm.pop_front())
                {
                    break job;
                }
                queue = match shared.wake.wait(queue) {
                    Ok(queue) => queue,
                    Err(_) => return,
                };
            }
        };
        let key = RenderKey::new(job.kind, &job.source, job.inline);
        if shared
            .cached_png(job.kind, &job.source, job.inline)
            .is_none()
        {
            let rendered = match job.kind {
                Kind::Latex => latex_png(&job.source, &shared.settings, job.inline),
                Kind::Mermaid => mermaid_png(&job.source, &shared.settings),
            };
            match &rendered {
                Ok(png) => {
                    if let Some(path) =
                        disk_path(&shared.settings, job.kind, &job.source, job.inline)
                    {
                        store_cached_png(&path, png);
                    }
                }
                Err(error) => {
                    record_error(&job.source, error);
                    if let Ok(mut failed) = shared.failed.lock() {
                        failed.insert(key.clone());
                    }
                }
            }
            if let Ok(mut cache) = shared.renders.lock() {
                cache.insert(key.clone(), rendered);
            }
        } else if !shared.is_ready(job.kind, &job.source, job.inline) {
            // A cached failure (for example a corrupt on-disk entry) must not
            // be retried on every frame.
            if let Ok(mut failed) = shared.failed.lock() {
                failed.insert(key.clone());
            }
        }
        if let Ok(mut queue) = shared.queue.lock() {
            queue.active.remove(&key);
        }
    }
}

struct Service {
    picker: Picker,
    settings: Settings,
    cache: Mutex<HashMap<CacheKey, Option<MathImage>>>,
    files: Mutex<HashMap<FileKey, Option<MathImage>>>,
    remote: Remote,
    shared: Arc<Shared>,
    _workers: Workers,
}

static SERVICE: OnceLock<Mutex<Option<Service>>> = OnceLock::new();
/// The user disabled math (`/math off` or `[math] images = false`) or the
/// `EIX_MATH_IMAGES=0` kill switch is set. Formulas keep their literal TeX
/// instead of using an image or the 2D ASCII grid.
static RAW_SOURCE: AtomicBool = AtomicBool::new(false);
static STATUS: Mutex<Status> = Mutex::new(Status {
    enabled: false,
    protocol: String::new(),
    reason: None,
    dpi: 200,
    last_error: None,
});
static SEQ: AtomicU64 = AtomicU64::new(0);

/// Probe the terminal and apply `[math]`, `[images]` and `[mermaid]` settings.
/// Returns whether real images are usable. Safe to call again to re-probe after
/// switching terminal or changing configuration.
pub fn init(config: &MathConfig, images: &ImagesConfig, mermaid: &MermaidConfig) -> bool {
    let env_disabled = std::env::var("EIX_MATH_IMAGES").is_ok_and(|value| {
        matches!(
            value.to_ascii_lowercase().as_str(),
            "0" | "off" | "false" | "no"
        )
    });
    RAW_SOURCE.store(env_disabled || !config.images, Ordering::Relaxed);
    let settings = Settings::from_config(config, images, mermaid);
    let dpi = settings.dpi;

    let (service, protocol, reason) = if env_disabled {
        (
            None,
            "off".to_string(),
            Some("EIX_MATH_IMAGES=0".to_string()),
        )
    } else {
        match Service::new(settings) {
            Ok(service) => {
                let protocol = protocol_name(service.picker.protocol_type()).to_string();
                let reason = (!config.images).then(|| "math.images = false".to_string());
                (Some(service), protocol, reason)
            }
            Err(reason) => (None, "off".to_string(), Some(reason)),
        }
    };
    let enabled = service.is_some();
    if let Ok(mut status) = STATUS.lock() {
        *status = Status {
            enabled,
            protocol,
            reason,
            dpi,
            last_error: status.last_error.clone(),
        };
    }
    let slot = SERVICE.get_or_init(|| Mutex::new(None));
    if let Ok(mut slot) = slot.lock() {
        *slot = service;
    }
    enabled
}

/// Re-run terminal detection and apply fresh settings.
pub fn reload(config: &MathConfig, images: &ImagesConfig, mermaid: &MermaidConfig) -> bool {
    init(config, images, mermaid)
}

pub fn enabled() -> bool {
    SERVICE
        .get()
        .and_then(|slot| slot.lock().ok().map(|slot| slot.is_some()))
        .unwrap_or(false)
}

/// True when the user turned math off, so formulas should stay as literal
/// TeX (`$...$`, `$$...$$`) instead of an image or the 2D ASCII grid.
pub fn raw_source() -> bool {
    RAW_SOURCE.load(Ordering::Relaxed)
}

pub fn status() -> Status {
    let mut status = STATUS
        .lock()
        .map(|status| status.clone())
        .unwrap_or_else(|_| Status {
            enabled: false,
            protocol: "off".into(),
            reason: Some("status lock poisoned".into()),
            dpi: 200,
            last_error: None,
        });
    status.last_error = LAST_ERROR
        .lock()
        .ok()
        .and_then(|error| error.clone())
        .or(status.last_error);
    status
}

static LAST_ERROR: Mutex<Option<String>> = Mutex::new(None);

fn protocol_name(protocol: ProtocolType) -> &'static str {
    match protocol {
        ProtocolType::Kitty => "kitty",
        ProtocolType::Sixel => "sixel",
        ProtocolType::Iterm2 => "iterm2",
        ProtocolType::Halfblocks => "halfblocks",
    }
}

/// Probe the terminal for a graphics protocol and a usable cell size.
///
/// `ratatui-image` only keeps a detected protocol when the terminal also
/// answers the XTWINOPS cell-size query (`CSI 16 t`). Terminals such as `st`
/// answer the Kitty query but not `CSI 16 t`, so they are reported as
/// `Halfblocks` even though they can display images. Fall back to probing the
/// capability directly and taking the cell size from `TIOCGWINSZ`, which `st`
/// fills in correctly.
fn probe_picker() -> Result<Picker, String> {
    let picker = Picker::from_query_stdio();
    // `from_query_stdio` returns at the first `DSR` reply, so a terminal that
    // answers the queries out of order can leave a `DA1`/Kitty reply behind.
    #[cfg(unix)]
    drain_replies(PROBE_QUIET, PROBE_CAP);
    let picker = picker.map_err(|error| format!("terminal probe: {error}"))?;
    if !matches!(picker.protocol_type(), ProtocolType::Halfblocks) {
        return Ok(picker);
    }
    #[cfg(unix)]
    {
        let Some(responses) = probe_graphics() else {
            return Ok(picker);
        };
        if detected_kitty(&responses) {
            // A terminal that answers `CSI 16 t` knows its cell size better
            // than `TIOCGWINSZ` does, so trust the reply first and keep the
            // ioctl as the fallback for terminals that only report it there.
            let Some((width, height)) = reported_cell_size(&responses).or_else(cell_pixels) else {
                return Err(
                    "Kitty graphics detected, but the terminal reports no pixel cell size".into(),
                );
            };
            return Ok(kitty_picker(width, height));
        }
    }
    Ok(picker)
}

#[cfg(unix)]
fn detected_kitty(responses: &[Response]) -> bool {
    responses
        .iter()
        .any(|response| matches!(response, Response::Kitty))
}

/// Cell size from the XTWINOPS reply, when the terminal sent one.
#[cfg(unix)]
fn reported_cell_size(responses: &[Response]) -> Option<(u16, u16)> {
    responses.iter().find_map(|response| match response {
        Response::CellSize(Some((width, height))) => Some((*width, *height)),
        _ => None,
    })
}

/// Build a Kitty picker with an explicit cell size, bypassing the
/// `ratatui-image` detection path that requires `CSI 16 t`.
#[cfg(unix)]
fn kitty_picker(width: u16, height: u16) -> Picker {
    #[allow(deprecated)]
    let mut picker = Picker::from_fontsize(FontSize::new(width.max(1), height.max(1)));
    picker.set_protocol_type(ProtocolType::Kitty);
    picker
}

/// Re-run the graphics part of the `ratatui-image` probe, ignoring the cell
/// size. The query is built by the same parser so tmux passthrough handling
/// stays consistent.
#[cfg(unix)]
fn probe_graphics() -> Option<Vec<Response>> {
    let is_tmux = std::env::var("TERM").is_ok_and(|term| term.starts_with("tmux"))
        || std::env::var("TERM_PROGRAM").is_ok_and(|program| program == "tmux");
    let query = Parser::query(is_tmux, QueryStdioOptions::default());
    let _raw = RawMode::enable();
    let mut out = std::io::stdout();
    out.write_all(query.as_bytes()).ok()?;
    out.flush().ok()?;

    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
    let mut parser = Parser::new();
    let mut responses = Vec::new();
    let mut buf = [0u8; 256];
    loop {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        // Read bytes, not crossterm events: a CSI reply is not a key press, and
        // crossterm's `read` would wait forever for an event that never comes
        // after consuming bytes it could not parse. `RawMode` leaves stdin
        // non-blocking, so a ready fd cannot stall the loop.
        if !wait_readable(remaining) {
            break;
        }
        let count = read_stdin(&mut buf);
        if count == 0 {
            break;
        }
        for byte in &buf[..count] {
            responses.extend(parser.push(char::from(*byte)));
        }
        if responses
            .last()
            .is_some_and(|response| matches!(response, Response::Status))
        {
            // Keep draining for a short quiet window: a reply that arrives
            // after the status report must not reach the event stream as key
            // presses and end up in the prompt.
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            drain_replies(PROBE_QUIET.min(remaining), remaining);
            break;
        }
    }
    (!responses.is_empty()).then_some(responses)
}

#[cfg(unix)]
const PROBE_QUIET: std::time::Duration = std::time::Duration::from_millis(30);
#[cfg(unix)]
const PROBE_CAP: std::time::Duration = std::time::Duration::from_millis(250);

/// Read and discard terminal replies left over from the capability probes.
///
/// Both probes stop at the `DSR` reply, so a terminal that answers the queries
/// out of order can leave a `DA1`/Kitty reply in the input queue. Once the
/// event stream starts reading, those bytes surface as key presses and land in
/// the prompt. Call this after the probes and before the event loop starts.
pub fn settle_probe() {
    #[cfg(unix)]
    drain_replies(PROBE_QUIET, PROBE_CAP);
}

/// Read until the input queue has been quiet for `quiet`, capped by `cap`.
#[cfg(unix)]
fn drain_replies(quiet: std::time::Duration, cap: std::time::Duration) {
    let deadline = std::time::Instant::now() + cap;
    let mut buf = [0u8; 256];
    loop {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        if !wait_readable(quiet.min(remaining)) {
            break;
        }
        if read_stdin(&mut buf) == 0 {
            break;
        }
    }
}

/// Wait up to `timeout` for stdin to become readable, without consuming it.
#[cfg(unix)]
fn wait_readable(timeout: std::time::Duration) -> bool {
    let mut fd = libc::pollfd {
        fd: libc::STDIN_FILENO,
        events: libc::POLLIN,
        revents: 0,
    };
    let millis = timeout.as_millis().min(i32::MAX as u128) as i32;
    let ready = unsafe { libc::poll(&mut fd, 1, millis) };
    ready > 0 && (fd.revents & libc::POLLIN) != 0
}

/// Read whatever stdin has ready. `RawMode` puts the fd in non-blocking mode,
/// so this returns 0 rather than waiting when the queue is empty.
#[cfg(unix)]
fn read_stdin(buf: &mut [u8]) -> usize {
    loop {
        let count = unsafe { libc::read(libc::STDIN_FILENO, buf.as_mut_ptr().cast(), buf.len()) };
        if count > 0 {
            return count as usize;
        }
        if count == 0 {
            return 0;
        }
        if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        return 0;
    }
}

/// Cell size in pixels from the terminal's window report. Several terminals
/// (notably `st`) only report it there, not through the XTWINOPS query.
#[cfg(unix)]
fn cell_pixels() -> Option<(u16, u16)> {
    let window = crossterm::terminal::window_size().ok()?;
    cell_from_window(window.columns, window.rows, window.width, window.height)
}

/// Terminal size, falling back to the conventional 80x24 when the report is
/// unusable (no tty, or a driver that answers zeroes).
#[cfg(unix)]
fn terminal_size_or_default(columns: u16, rows: u16) -> (u16, u16) {
    if columns == 0 || rows == 0 {
        (80, 24)
    } else {
        (columns, rows)
    }
}

/// Pixel cell size from a window report; `None` when the pixels are unknown.
#[cfg(unix)]
fn cell_from_window(columns: u16, rows: u16, width: u16, height: u16) -> Option<(u16, u16)> {
    let (columns, rows) = terminal_size_or_default(columns, rows);
    if width == 0 || height == 0 {
        return None;
    }
    Some(((width / columns).max(1), (height / rows).max(1)))
}

/// Temporarily switch stdin to non-canonical, non-echoing mode while waiting
/// for probe replies, restoring the mode that was active before the probe.
///
/// This must restore *that* mode, not the process's original one: the TUI has
/// already put the terminal in raw mode, and calling `disable_raw_mode` here
/// would drop it back to canonical mode with echo on. The prompt would then be
/// line-buffered, every probe reply would be echoed into the composer, and the
/// echoed escape bytes would scribble over the box.
#[cfg(unix)]
struct RawMode {
    fd: i32,
    original: libc::termios,
}

#[cfg(unix)]
impl RawMode {
    fn enable() -> Option<Self> {
        let fd = libc::STDIN_FILENO;
        let mut original: libc::termios = unsafe { std::mem::zeroed() };
        if unsafe { libc::tcgetattr(fd, &mut original) } != 0 {
            return None;
        }
        let mut raw = original;
        raw.c_lflag &= !(libc::ICANON | libc::ECHO);
        raw.c_cc[libc::VMIN] = 0;
        raw.c_cc[libc::VTIME] = 0;
        if unsafe { libc::tcsetattr(fd, libc::TCSANOW, &raw) } != 0 {
            return None;
        }
        Some(Self { fd, original })
    }
}

#[cfg(unix)]
impl Drop for RawMode {
    fn drop(&mut self) {
        unsafe { libc::tcsetattr(self.fd, libc::TCSANOW, &self.original) };
    }
}

#[cfg(all(test, unix))]
mod seam_tests {
    use super::*;

    /// The TUI owns the terminal and enabled raw mode before the probe. The
    /// probe must restore the termios it found; `disable_raw_mode` would return
    /// the terminal to canonical mode with echo on, so the composer would be
    /// line-buffered and probe replies would be echoed over it.
    #[test]
    fn the_probe_keeps_the_raw_mode_the_tui_enabled() {
        let source = include_str!("math_image.rs");
        let needle = concat!("crossterm::terminal::disable_raw", "_mode");
        assert!(
            !source.contains(needle),
            "probes must restore their own termios, not disable the TUI's raw mode"
        );
        assert!(source.contains("tcgetattr") && source.contains("tcsetattr"));
    }

    /// A degenerate report falls back to the conventional 80x24.
    #[test]
    fn zero_terminal_size_falls_back_to_80x24() {
        assert_eq!(terminal_size_or_default(0, 0), (80, 24));
        assert_eq!(terminal_size_or_default(120, 0), (80, 24));
        assert_eq!(terminal_size_or_default(0, 40), (80, 24));
    }

    /// A real report is kept verbatim.
    #[test]
    fn a_real_terminal_size_is_kept() {
        assert_eq!(terminal_size_or_default(120, 40), (120, 40));
        assert_eq!(terminal_size_or_default(1, 1), (1, 1));
    }

    /// Unknown pixels mean "no cell size", never a division surprise.
    #[test]
    fn unknown_pixel_size_yields_no_cell_size() {
        assert_eq!(cell_from_window(80, 24, 0, 0), None);
        assert_eq!(cell_from_window(0, 0, 0, 480), None);
        // 800x480 over 80x24 is 10x20.
        assert_eq!(cell_from_window(80, 24, 800, 480), Some((10, 20)));
        // A zero column count falls back to 80 before dividing.
        assert_eq!(cell_from_window(0, 24, 800, 480), Some((10, 20)));
    }
}

/// Lay out `source` as a display-math image that fits in `width` cells. Only
/// cached PNGs are used: a miss returns `None` immediately and queues
/// background work, so the caller keeps the ASCII fallback for this frame.
pub fn render(source: &str, width: usize, color: Option<Color>) -> Option<MathImage> {
    render_mode(Kind::Latex, source, width, color, false)
}

/// Lay out `source` as a single-row image embedded in a text line. Returns
/// `None` when the formula would be too tall or too wide to fit.
pub fn render_inline(source: &str, width: usize, color: Option<Color>) -> Option<MathImage> {
    render_mode(Kind::Latex, source, width, color, true)
}

/// Lay out a `mermaid` fenced block as a display image that fits in `width`
/// cells. Like [`render`], a cache miss returns `None` immediately and queues a
/// background `mmdc` run, so the caller keeps the fenced source for this frame.
pub fn render_mermaid(source: &str, width: usize) -> Option<MathImage> {
    render_mode(Kind::Mermaid, source, width, None, false)
}

fn render_mode(
    kind: Kind,
    source: &str,
    width: usize,
    color: Option<Color>,
    inline: bool,
) -> Option<MathImage> {
    let slot = SERVICE.get()?.lock().ok()?;
    let service = slot.as_ref()?;
    if !service.settings.images_for(kind) {
        return None;
    }
    let key = CacheKey {
        kind,
        source: source.to_string(),
        width,
        color,
        inline,
    };
    if let Some(cached) = service.cache.lock().ok()?.get(&key) {
        return cached.clone();
    }
    let Some(png) = service.shared.cached_png(kind, source, inline) else {
        // Remember the formula so `prewarm` can fill it after the first
        // frame without blocking the layout that discovered it.
        let render_key = RenderKey::new(kind, source, inline);
        let fresh = service
            .shared
            .known
            .lock()
            .map(|mut known| known.insert(render_key.clone()))
            .unwrap_or(false);
        if fresh {
            if let Ok(mut discovered) = service.shared.discovered.lock() {
                discovered.push_back(render_key);
            }
        }
        return None;
    };
    let rendered =
        match png.and_then(|bytes| service.encode_for(kind, &bytes, width, color, inline)) {
            Ok(image) => Some(image),
            Err(error) => {
                record_error(source, &error);
                None
            }
        };
    if let Ok(mut cache) = service.cache.lock() {
        cache.insert(key, rendered.clone());
    }
    rendered
}

/// True when a re-layout would now draw this formula: either its PNG is ready
/// and this width is not encoded yet, or another pane already encoded it while
/// this pane still holds the ASCII fallback.
pub fn displayable(
    kind: Kind,
    source: &str,
    width: usize,
    color: Option<Color>,
    inline: bool,
) -> bool {
    let Some(slot) = SERVICE.get() else {
        return false;
    };
    let Ok(slot) = slot.lock() else {
        return false;
    };
    let Some(service) = slot.as_ref() else {
        return false;
    };
    let key = CacheKey {
        kind,
        source: source.to_string(),
        width,
        color,
        inline,
    };
    let encoded = service
        .cache
        .lock()
        .ok()
        .and_then(|cache| cache.get(&key).cloned());
    match encoded {
        Some(Some(_)) => true,
        // A cached failure would only fall back to ASCII again.
        Some(None) => false,
        None => service.shared.is_ready(kind, source, inline),
    }
}

/// True when a miss for this exact layout is still waiting for a compile, so
/// the transcript should keep a pending entry for it.
pub fn pending(kind: Kind, source: &str, width: usize, color: Option<Color>, inline: bool) -> bool {
    let Some(slot) = SERVICE.get() else {
        return false;
    };
    let Ok(slot) = slot.lock() else {
        return false;
    };
    let Some(service) = slot.as_ref() else {
        return false;
    };
    if !service.settings.images_for(kind) {
        return false;
    }
    let key = CacheKey {
        kind,
        source: source.to_string(),
        width,
        color,
        inline,
    };
    service
        .cache
        .lock()
        .map(|cache| !cache.contains_key(&key))
        .unwrap_or(false)
}

/// Queue a formula for background compilation.
pub fn request(kind: Kind, source: &str, inline: bool, priority: Priority) {
    let Some(shared) = current_shared() else {
        return;
    };
    shared.enqueue(kind, source, inline, priority);
}

/// Offer formulas discovered by the last render to the low-priority queue.
/// Called after every frame; only newly seen formulas cost anything, so the
/// first frame can paint immediately and the rest follow in the background.
///
/// Mermaid charts are left out on purpose: each one spawns a headless Chromium,
/// so prewarming a long transcript would keep a core busy launching browsers
/// for diagrams nobody is looking at. They are rendered once they scroll into
/// view, which goes through [`request`] with [`Priority::Visible`].
pub fn prewarm() {
    let Some(shared) = current_shared() else {
        return;
    };
    let discovered: Vec<RenderKey> = shared
        .discovered
        .lock()
        .map(|mut discovered| discovered.drain(..).collect())
        .unwrap_or_default();
    for key in discovered.into_iter().filter(|key| key.kind == Kind::Latex) {
        shared.enqueue(key.kind, &key.source, key.inline, Priority::Prewarm);
    }
}

fn current_shared() -> Option<Arc<Shared>> {
    let slot = SERVICE.get()?.lock().ok()?;
    slot.as_ref().map(|service| Arc::clone(&service.shared))
}

const THUMBNAIL_COLS: u16 = 40;
/// Share of the pane width a raster thumbnail may occupy when
/// `[images].thumbnail_width_ratio` is unusable. A screenshot or figure needs
/// most of the pane to stay readable, while a full-width image reads as a wall
/// of pixels and pushes the conversation out of view.
const THUMBNAIL_WIDTH_RATIO_FALLBACK: f64 = 0.62;
/// Raster thumbnails are capped by rows as well as columns. Screenshots are
/// typically much wider than tall, so a small row cap silently wins over the
/// width fit and shrinks the image to a blurry stamp; keep this generous
/// enough that a normal screenshot fills the available width.
const THUMBNAIL_ROWS: u16 = 40;
/// Largest local file handed to the decoder. Decoding is bounded separately by
/// [`decode_limits`], so a big payload whose pixels fit the budget still
/// renders; only a file past this size is refused before it is read at all.
const MAX_THUMBNAIL_BYTES: u64 = 128 * 1024 * 1024;
/// Network downloads and inline payloads keep the tighter cap: they sit in
/// memory as raw bytes for the whole session.
const MAX_REMOTE_BYTES: u64 = 32 * 1024 * 1024;
/// Cap on what a single decode may allocate. The decoder refuses an image that
/// would need more, so a pathological one falls back to the text placeholder
/// instead of exhausting memory.
fn decode_limits() -> image::Limits {
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(512 * 1024 * 1024);
    limits
}

/// Pixel box a thumbnail is drawn in, from the cell caps and the font size.
fn thumbnail_box(max_cols: u16, max_rows: u16, cell: (u16, u16)) -> (u32, u32) {
    (
        u32::from(max_cols.max(1)) * u32::from(cell.0.max(1)),
        u32::from(max_rows.max(1)) * u32::from(cell.1.max(1)),
    )
}

/// Cap the columns an image may take to `ratio` of what the caller offered, so
/// a wide pane does not turn every screen into a wall of pixels.
fn width_budget(avail: u16, ratio: f64) -> u16 {
    let avail = avail.max(1);
    let ratio = if ratio > 0.0 && ratio <= 1.0 {
        ratio
    } else {
        THUMBNAIL_WIDTH_RATIO_FALLBACK
    };
    let cols = (f64::from(avail) * ratio).round() as u16;
    cols.clamp(1, avail)
}

/// Shrink a decode that is bigger than the box it will be drawn in.
///
/// The protocol encoder would scale it down anyway, but it would first spend
/// Lanczos over every decoded pixel: a 40-megapixel photo then costs far more
/// time and memory than a box filter down to the few hundred pixels the pane
/// actually shows.
fn shrink_to_box(
    decoded: DynamicImage,
    cell: (u16, u16),
    max_cols: u16,
    max_rows: u16,
) -> DynamicImage {
    let (target_w, target_h) = thumbnail_box(max_cols, max_rows, cell);
    if decoded.width() <= target_w && decoded.height() <= target_h {
        return decoded;
    }
    let (w, h) = fit_within(decoded.width(), decoded.height(), target_w, target_h);
    DynamicImage::ImageRgba8(imageops::thumbnail(&decoded, w, h))
}

/// Largest `width`x`height` that fits inside the box with the same aspect
/// ratio. Resizing straight to the box would stretch an image that is not
/// shaped like the pane.
fn fit_within(width: u32, height: u32, box_w: u32, box_h: u32) -> (u32, u32) {
    let width = width.max(1);
    let height = height.max(1);
    let scale = (f64::from(box_w.max(1)) / f64::from(width))
        .min(f64::from(box_h.max(1)) / f64::from(height))
        .min(1.0);
    (
        ((f64::from(width) * scale).round() as u32).clamp(1, box_w.max(1)),
        ((f64::from(height) * scale).round() as u32).clamp(1, box_h.max(1)),
    )
}
/// Rows the focused pane can currently show. The viewport sets this on every
/// frame so a tall image is scaled to the space it actually has instead of to
/// a fixed cap, and a short pane never reserves rows it cannot display.
static VIEWPORT_ROWS: AtomicU16 = AtomicU16::new(0);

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

/// Row budget for a thumbnail: an explicit cap wins, otherwise the pane height,
/// otherwise the fixed default.
fn row_budget_for(max_rows: Option<u16>, viewport: u16) -> u16 {
    max_rows
        .or_else(|| (viewport > 0).then_some(viewport))
        .unwrap_or(THUMBNAIL_ROWS)
        .max(1)
}

fn row_budget(max_rows: Option<u16>) -> u16 {
    row_budget_for(max_rows, VIEWPORT_ROWS.load(Ordering::Relaxed))
}
const REMOTE_TIMEOUT: Duration = Duration::from_secs(15);
/// Keep the raw download cache bounded; a long session may reference hundreds
/// of distinct images.
const REMOTE_CACHE_ENTRIES: usize = 64;

/// Download state shared by the renderer and the one HTTP worker. Rendering
/// never blocks on the network: a miss queues a fetch and keeps the text
/// placeholder until the next frame sees the cached bytes.
struct RemoteShared {
    cache: Mutex<HashMap<String, Option<Arc<Vec<u8>>>>>,
    queued: Mutex<HashSet<String>>,
    revision: AtomicU64,
}

struct Remote {
    shared: Arc<RemoteShared>,
    tx: Sender<String>,
}

impl RemoteShared {
    fn finish(&self, url: String, bytes: Option<Vec<u8>>) {
        if let Ok(mut cache) = self.cache.lock() {
            cache.insert(url.clone(), bytes.map(Arc::new));
            while cache.len() > REMOTE_CACHE_ENTRIES {
                let victim = cache
                    .keys()
                    .find(|key| key.as_str() != url.as_str())
                    .cloned();
                match victim {
                    Some(victim) => {
                        cache.remove(&victim);
                    }
                    None => break,
                }
            }
        }
        if let Ok(mut queued) = self.queued.lock() {
            queued.remove(&url);
        }
        self.revision.fetch_add(1, Ordering::Relaxed);
    }
}

impl Remote {
    fn new() -> Self {
        let shared = Arc::new(RemoteShared {
            cache: Mutex::new(HashMap::new()),
            queued: Mutex::new(HashSet::new()),
            revision: AtomicU64::new(0),
        });
        let (tx, rx) = mpsc::channel();
        let worker = Arc::clone(&shared);
        let _ = std::thread::Builder::new()
            .name("eix-image-http".into())
            .spawn(move || remote_worker(worker, rx));
        Self { shared, tx }
    }

    fn cached(&self, url: &str) -> Option<Option<Arc<Vec<u8>>>> {
        self.shared.cache.lock().ok()?.get(url).cloned()
    }

    fn request(&self, url: &str) {
        let Ok(mut queued) = self.shared.queued.lock() else {
            return;
        };
        if !queued.insert(url.to_string()) {
            return;
        }
        if self.tx.send(url.to_string()).is_err() {
            queued.remove(url);
        }
    }
}

fn remote_worker(shared: Arc<RemoteShared>, rx: Receiver<String>) {
    let client = reqwest::blocking::Client::builder()
        .user_agent(format!("eix/{}", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(5))
        .timeout(REMOTE_TIMEOUT)
        .build();
    let Ok(client) = client else {
        while let Ok(url) = rx.recv() {
            shared.finish(url, None);
        }
        return;
    };
    while let Ok(url) = rx.recv() {
        let bytes = fetch_remote(&client, &url);
        shared.finish(url, bytes);
    }
}

fn fetch_remote(client: &reqwest::blocking::Client, url: &str) -> Option<Vec<u8>> {
    let response = client.get(url).send().ok()?;
    if !response.status().is_success()
        || response
            .content_length()
            .is_some_and(|len| len > MAX_REMOTE_BYTES)
    {
        return None;
    }
    // `Content-Length` is advisory; stop reading at the cap even when the
    // server omits it or lies about it.
    let mut bytes = Vec::new();
    response
        .take(MAX_REMOTE_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() as u64 <= MAX_REMOTE_BYTES).then_some(bytes)
}

fn is_remote_url(url: &str) -> bool {
    url.starts_with("http://") || url.starts_with("https://")
}

/// Render a local raster image as a thumbnail. Supports png/jpeg/gif/webp when
/// the corresponding `image` features are enabled. Returns `None` when images
/// are disabled, the file is unreadable, or the format is unsupported.
///
/// `base` is the directory a relative path is resolved against (the session's
/// cwd); absolute paths and `file://` URIs ignore it.
pub fn render_file(
    path: &Path,
    base: Option<&Path>,
    max_cols: Option<u16>,
    max_rows: Option<u16>,
) -> Option<MathImage> {
    let resolved = resolve_image_path(path, base)?;
    let slot = SERVICE.get()?.lock().ok()?;
    let service = slot.as_ref()?;
    let max_cols = width_budget(
        max_cols.unwrap_or(THUMBNAIL_COLS).max(1),
        service.settings.thumbnail_width_ratio,
    );
    let max_rows = row_budget(max_rows);
    let metadata = fs::metadata(&resolved).ok()?;
    // Do not decode an enormous file into memory just to preview it.
    if metadata.len() > MAX_THUMBNAIL_BYTES {
        return None;
    }
    let modified = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| duration.as_nanos());
    let key = FileKey {
        path: resolved.to_string_lossy().into_owned(),
        max_cols,
        max_rows,
        modified,
    };
    if let Some(cached) = service.files.lock().ok()?.get(&key) {
        return cached.clone();
    }
    let rendered = service.render_file_uncached(&resolved, max_cols, max_rows);
    if rendered.is_none() {
        record_error(&key.path, "could not decode image for the terminal");
    }
    if let Ok(mut cache) = service.files.lock() {
        cache.insert(key, rendered.clone());
    }
    rendered
}

/// Render an inline `data:image/...;base64,...` URI as a thumbnail. The
/// decoded bytes stay in the same file cache as disk thumbnails, keyed by a
/// content hash, so a re-layout does not decode the same image again.
pub fn render_data_uri(
    uri: &str,
    max_cols: Option<u16>,
    max_rows: Option<u16>,
) -> Option<MathImage> {
    let bytes = decode_data_uri(uri)?;
    render_bytes(&bytes, max_cols, max_rows)
}

/// Render provider-supplied base64 image bytes (no `data:` prefix).
pub fn render_base64(
    data: &str,
    max_cols: Option<u16>,
    max_rows: Option<u16>,
) -> Option<MathImage> {
    if data.len() as u64 > MAX_REMOTE_BYTES * 3 {
        return None;
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data.trim())
        .ok()?;
    render_bytes(&bytes, max_cols, max_rows)
}

/// Render a remote image from the HTTP cache. A miss queues a background
/// download and returns `None`, so the caller keeps its placeholder for this
/// frame; [`remote_revision`] changes once a download finishes.
pub fn render_remote(url: &str, max_cols: Option<u16>, max_rows: Option<u16>) -> Option<MathImage> {
    if !is_remote_url(url) {
        return None;
    }
    let slot = SERVICE.get()?.lock().ok()?;
    let service = slot.as_ref()?;
    match service.remote.cached(url) {
        Some(Some(bytes)) => service.render_cached_bytes(&bytes, max_cols, max_rows),
        Some(None) => None,
        None => {
            service.remote.request(url);
            None
        }
    }
}

/// Monotonic counter bumped whenever a remote download succeeds or fails.
/// The viewport compares it to decide when a re-layout can replace a
/// placeholder with the downloaded image.
pub fn remote_revision() -> u64 {
    SERVICE
        .get()
        .and_then(|slot| slot.lock().ok())
        .and_then(|slot| {
            slot.as_ref()
                .map(|service| service.remote.shared.revision.load(Ordering::Relaxed))
        })
        .unwrap_or(0)
}

fn decode_data_uri(uri: &str) -> Option<Vec<u8>> {
    let rest = uri.strip_prefix("data:")?;
    let (meta, payload) = rest.split_once(',')?;
    if !meta.starts_with("image/") {
        return None;
    }
    // Refuse an oversized payload before allocating its decoded bytes. Base64
    // is 4/3 of the binary size; percent-encoding is at most 3x.
    if payload.len() as u64 > MAX_REMOTE_BYTES * 3 {
        return None;
    }
    if meta
        .split(';')
        .any(|part| part.eq_ignore_ascii_case("base64"))
    {
        base64::engine::general_purpose::STANDARD
            .decode(payload.trim())
            .ok()
    } else {
        Some(percent_decode_bytes(payload))
    }
}

fn render_bytes(bytes: &[u8], max_cols: Option<u16>, max_rows: Option<u16>) -> Option<MathImage> {
    let slot = SERVICE.get()?.lock().ok()?;
    let service = slot.as_ref()?;
    service.render_cached_bytes(bytes, max_cols, max_rows)
}

/// Try the path as written, then relative to `base` (the session cwd) and
/// finally the process working directory. `file://` URIs from drag-and-drop
/// are decoded as well.
fn resolve_image_path(path: &Path, base: Option<&Path>) -> Option<PathBuf> {
    if path.is_file() {
        return Some(path.to_path_buf());
    }
    let text = path.to_string_lossy();
    if let Some(uri) = text.strip_prefix("file://") {
        let uri = uri.strip_prefix("localhost").unwrap_or(uri);
        let decoded = percent_decode(uri);
        let path = PathBuf::from(decoded);
        if path.is_file() {
            return Some(path);
        }
    }
    if let Some(base) = base {
        let relative = base.join(path);
        if relative.is_file() {
            return Some(relative);
        }
    }
    let relative = std::env::current_dir().ok()?.join(path);
    relative.is_file().then_some(relative)
}

fn percent_decode_bytes(text: &str) -> Vec<u8> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            if let (Some(high), Some(low)) = (hex(bytes[index + 1]), hex(bytes[index + 2])) {
                out.push(high * 16 + low);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    out
}

fn percent_decode(text: &str) -> String {
    String::from_utf8_lossy(&percent_decode_bytes(text)).into_owned()
}

fn hex(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn record_error(source: &str, error: &str) {
    let line = source.lines().next().unwrap_or_default();
    let message = format!("{error} (source: {line})");
    if let Ok(mut last) = LAST_ERROR.lock() {
        *last = Some(message.clone());
    }
    log_failure(source, error);
}

/// Append a compact diagnostic to `<data>/eix/math.log`. TeX failures are
/// cached, so this writes once per distinct formula.
fn log_failure(source: &str, error: &str) {
    let Some(dir) = dirs::data_dir().map(|dir| dir.join("eix")) else {
        return;
    };
    if fs::create_dir_all(&dir).is_err() {
        return;
    }
    let path = dir.join("math.log");
    if fs::metadata(&path).is_ok_and(|meta| meta.len() > 1024 * 1024) {
        let _ = fs::rename(&path, dir.join("math.log.1"));
    }
    let Ok(mut file) = fs::OpenOptions::new().create(true).append(true).open(&path) else {
        return;
    };
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or_default();
    let first = source.lines().next().unwrap_or_default();
    let _ = writeln!(file, "[{seconds}] {error}\n  {first}");
}

/// Rendered PNGs live in the OS cache directory, so reopening a session can
/// skip both TeX and `dvipng`. The file name is a digest of everything that
/// affects the PNG, which makes the cache safe to share between panes,
/// processes and terminal sizes.
fn math_cache_dir() -> Option<PathBuf> {
    dirs::cache_dir()
        .or_else(dirs::data_dir)
        .map(|dir| dir.join("eix").join("math"))
}

fn cache_digest(kind: Kind, source: &str, inline: bool, settings: &Settings) -> String {
    let mut hasher = Sha256::new();
    hasher.update(CACHE_VERSION.to_le_bytes());
    hasher.update([match kind {
        Kind::Latex => 0,
        Kind::Mermaid => 1,
    }]);
    hasher.update([u8::from(inline)]);
    hasher.update(settings.render_dpi(inline).to_le_bytes());
    hasher.update((source.len() as u64).to_le_bytes());
    hasher.update(source.as_bytes());
    // A Mermaid chart is independent of the TeX preamble, so only LaTeX
    // digests include it. The ink colour is not part of the key: formulas are
    // compiled in CANONICAL_INK and recoloured in memory for the theme.
    if kind == Kind::Latex {
        hasher.update((settings.preamble.len() as u64).to_le_bytes());
        hasher.update(settings.preamble.as_bytes());
    }
    let digest = hasher.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

fn cache_path(kind: Kind, source: &str, inline: bool, settings: &Settings) -> Option<PathBuf> {
    let dir = math_cache_dir()?;
    Some(dir.join(format!(
        "{}.png",
        cache_digest(kind, source, inline, settings)
    )))
}

/// Cache file for a formula, or `None` when persistence is disabled.
fn disk_path(settings: &Settings, kind: Kind, source: &str, inline: bool) -> Option<PathBuf> {
    settings
        .cache
        .then(|| cache_path(kind, source, inline, settings))
        .flatten()
}

/// Read a cached PNG, discarding entries that are not complete PNG files
/// (for example left behind by an interrupted older version).
fn read_cached_png(path: &Path) -> Option<Vec<u8>> {
    const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";
    let bytes = fs::read(path).ok()?;
    if !bytes.starts_with(PNG_SIGNATURE) {
        let _ = fs::remove_file(path);
        return None;
    }
    Some(bytes)
}

/// Write through a unique temporary file so a concurrent reader never sees a
/// partial PNG.
fn store_cached_png(path: &Path, png: &[u8]) {
    let Some(dir) = path.parent() else {
        return;
    };
    if fs::create_dir_all(dir).is_err() {
        return;
    }
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let temp = dir.join(format!(".{}.{}.tmp", std::process::id(), seq));
    if fs::write(&temp, png).is_err() {
        let _ = fs::remove_file(&temp);
        return;
    }
    if fs::rename(&temp, path).is_err() {
        let _ = fs::remove_file(&temp);
        return;
    }
    if !CACHE_PRUNED.swap(true, Ordering::Relaxed) {
        prune_cache(dir);
    }
}

/// Keep the cache under [`CACHE_MAX_BYTES`], dropping the oldest entries.
/// Runs once per process after the first new render.
fn prune_cache(dir: &Path) {
    fn modified(path: &Path) -> SystemTime {
        fs::metadata(path)
            .and_then(|meta| meta.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH)
    }

    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<(SystemTime, u64, PathBuf)> = Vec::new();
    let mut total: u64 = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        total += meta.len();
        files.push((modified(&path), meta.len(), path));
    }
    if total <= CACHE_MAX_BYTES {
        return;
    }
    files.sort_by_key(|(time, _, _)| *time);
    let target = CACHE_MAX_BYTES / 4 * 3;
    for (_, len, path) in files {
        if total <= target {
            break;
        }
        if fs::remove_file(&path).is_ok() {
            total = total.saturating_sub(len);
        }
    }
}

impl Service {
    fn new(settings: Settings) -> Result<Self, String> {
        let picker = probe_picker()?;
        if matches!(picker.protocol_type(), ProtocolType::Halfblocks) {
            return Err("no Kitty/Sixel/iTerm2 graphics protocol detected".into());
        }
        let shared = Arc::new(Shared::new(settings.clone()));
        let workers = Workers::spawn(Arc::clone(&shared));
        Ok(Self {
            picker,
            settings,
            cache: Mutex::new(HashMap::new()),
            files: Mutex::new(HashMap::new()),
            remote: Remote::new(),
            shared,
            _workers: workers,
        })
    }

    /// Decode a compiled PNG, recolour its ink for the theme, and encode it for
    /// this terminal and width. The stored PNG is always compiled in
    /// [`CANONICAL_INK`], so a colorscheme switch costs a decode and a resize
    /// instead of another `latex` run.
    fn encode_for(
        &self,
        kind: Kind,
        image: &[u8],
        width: usize,
        color: Option<Color>,
        inline: bool,
    ) -> Result<MathImage, String> {
        let width = width.clamp(1, u16::MAX as usize) as u16;
        let decoded = image::load_from_memory(image)
            .map_err(|error| format!("could not decode the image: {error}"))?;
        let decoded = if kind == Kind::Latex {
            tint(decoded.to_rgba8(), color)
        } else {
            decoded.to_rgba8()
        };
        if inline {
            return self.encode_inline(decoded, width);
        }
        self.fit(
            image::DynamicImage::ImageRgba8(decoded),
            width,
            self.settings.max_rows,
            self.settings.min_scale,
            self.settings.min_scale,
        )
    }

    /// Compose an inline formula onto a transparent canvas the size of one
    /// text row. The formula is scaled to the surrounding prose and placed so
    /// its baseline matches the text baseline; letting `ratatui-image` fit the
    /// bare PNG would top-align it and make short formulas float.
    fn encode_inline(&self, decoded: RgbaImage, max_cols: u16) -> Result<MathImage, String> {
        let font = self.picker.font_size();
        let cell_w = f64::from(font.width.max(1));
        let cell_h = f64::from(font.height.max(1));
        let font_width = u32::from(font.width.max(1));
        let font_height = u32::from(font.height.max(1));
        let dpi = self.settings.render_dpi(true);

        // The marker rule is ordinary ink, so the tight crop keeps it; its top
        // edge is the TeX baseline. Without it a descender-less formula would
        // be aligned by its ink bottom and sit too low.
        let (formula, baseline) = match inline_marker(&decoded, dpi)
            .and_then(|marker| strip_inline_marker(&decoded, &marker))
        {
            Some((formula, baseline)) => (formula, f64::from(baseline)),
            None => {
                // A formula compiled through the display fallback has no
                // marker; bottom-align it so it still sits on the baseline.
                let formula = crop_ink(&decoded).unwrap_or(decoded);
                let baseline = f64::from(formula.height());
                (formula, baseline)
            }
        };

        let scale = inline_scale_factor(
            formula.width(),
            formula.height(),
            cell_w,
            cell_h,
            max_cols,
            dpi,
            self.settings.inline_scale,
        );
        if scale <= 0.0 {
            return Err("formula does not fit on one text row".into());
        }
        let width = (f64::from(formula.width()) * scale).round().max(1.0) as u32;
        let height = (f64::from(formula.height()) * scale).round().max(1.0) as u32;
        let cols = width.div_ceil(font_width).max(1);
        let mut canvas = RgbaImage::from_pixel(cols * font_width, font_height, Rgba([0, 0, 0, 0]));
        let resized = imageops::resize(&formula, width, height, FilterType::Lanczos3);
        // Center the ink in its cell-aligned canvas. Reserving cells is
        // unavoidable, and splitting the leftover pixels keeps the formula
        // from looking detached from the text that follows it.
        let x = i64::from((cols * font_width).saturating_sub(width) / 2);
        let cell_baseline = (cell_h * 0.8).round();
        let top = (cell_baseline - baseline * scale).round();
        let top = top.clamp(0.0, (cell_h - f64::from(height)).max(0.0));
        imageops::overlay(&mut canvas, &resized, x, top as i64);
        let protocol = self
            .picker
            .new_protocol(
                DynamicImage::ImageRgba8(canvas),
                Size::new(cols as u16, 1),
                Resize::Fit(Some(FilterType::Lanczos3)),
            )
            .map_err(|error| format!("terminal protocol: {error}"))?;
        let size = protocol.size();
        Ok(MathImage {
            protocol: Arc::new(protocol),
            cols: size.width.max(1),
            rows: 1,
        })
    }

    fn render_file_uncached(&self, path: &Path, max_cols: u16, max_rows: u16) -> Option<MathImage> {
        let bytes = fs::read(path).ok()?;
        self.render_bytes_uncached(&bytes, max_cols, max_rows)
    }

    fn render_bytes_uncached(
        &self,
        bytes: &[u8],
        max_cols: u16,
        max_rows: u16,
    ) -> Option<MathImage> {
        let mut reader = image::ImageReader::new(Cursor::new(bytes))
            .with_guessed_format()
            .ok()?;
        reader.limits(decode_limits());
        let decoded = reader.decode().ok()?;
        let font = self.picker.font_size();
        let decoded = shrink_to_box(decoded, (font.width, font.height), max_cols, max_rows);
        self.fit(decoded, max_cols, max_rows.into(), 0.0, 0.0).ok()
    }

    /// Decode already-fetched bytes (inline payload or HTTP body) and cache the
    /// result by content hash. Callers must hold the `SERVICE` lock.
    fn render_cached_bytes(
        &self,
        bytes: &[u8],
        max_cols: Option<u16>,
        max_rows: Option<u16>,
    ) -> Option<MathImage> {
        let max_cols = width_budget(
            max_cols.unwrap_or(THUMBNAIL_COLS).max(1),
            self.settings.thumbnail_width_ratio,
        );
        let max_rows = row_budget(max_rows);
        if bytes.is_empty() || bytes.len() as u64 > MAX_REMOTE_BYTES {
            return None;
        }
        let digest = Sha256::digest(bytes);
        let path = format!(
            "data:image:{}",
            digest
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        );
        let key = FileKey {
            path: path.clone(),
            max_cols,
            max_rows,
            modified: None,
        };
        if let Some(cached) = self.files.lock().ok()?.get(&key) {
            return cached.clone();
        }
        let rendered = self.render_bytes_uncached(bytes, max_cols, max_rows);
        if rendered.is_none() {
            record_error(&path, "could not decode inline image for the terminal");
        }
        if let Ok(mut cache) = self.files.lock() {
            cache.insert(key, rendered.clone());
        }
        rendered
    }

    /// Scale `decoded` into the cell box. Formula images refuse to shrink below
    /// `min_width_scale` so a very wide expression falls back to the character
    /// renderer; `min_height_scale` guards the vertical shrink. Raster
    /// thumbnails pass `0.0` for both and fit freely.
    fn fit(
        &self,
        decoded: image::DynamicImage,
        max_cols: u16,
        max_rows: u32,
        min_width_scale: f64,
        min_height_scale: f64,
    ) -> Result<MathImage, String> {
        let font = self.picker.font_size();
        let font_width = u32::from(font.width.max(1));
        let font_height = u32::from(font.height.max(1));
        let natural_cols = decoded.width().div_ceil(font_width).max(1);
        let natural_rows = decoded.height().div_ceil(font_height).max(1);
        let (cols, rows) = layout_size(
            natural_cols,
            natural_rows,
            max_cols,
            max_rows,
            min_width_scale,
            min_height_scale,
        )?;
        let protocol = self
            .picker
            .new_protocol(
                decoded,
                Size::new(cols, rows),
                Resize::Fit(Some(FilterType::Lanczos3)),
            )
            .map_err(|error| format!("terminal protocol: {error}"))?;
        let size = protocol.size();
        Ok(MathImage {
            protocol: Arc::new(protocol),
            cols: size.width.max(1),
            rows: size.height.max(1),
        })
    }
}

/// Fit a natural cell size into `max_cols` x `max_rows`.
///
/// Raster thumbnails shrink freely. Formula images refuse to shrink below
/// `min_width_scale`/`min_height_scale` so an over-wide or over-tall
/// expression falls back to the character renderer instead of becoming
/// unreadable.
fn layout_size(
    natural_cols: u32,
    natural_rows: u32,
    max_cols: u16,
    max_rows: u32,
    min_width_scale: f64,
    min_height_scale: f64,
) -> Result<(u16, u16), String> {
    let natural_cols = f64::from(natural_cols.max(1));
    let natural_rows = f64::from(natural_rows.max(1));
    let mut scale = (f64::from(max_cols) / natural_cols).min(1.0);
    if min_width_scale > 0.0 && scale < min_width_scale && natural_cols > f64::from(max_cols) {
        return Err(format!(
            "formula is {natural_cols:.0} cells wide; would shrink below {:.0}%",
            min_width_scale * 100.0
        ));
    }
    // Very tall formulas are scaled to the pane height. If that would take
    // them below `min_height_scale`, keep the character renderer instead of
    // drawing an unreadable thumbnail.
    if max_rows > 0 && natural_rows * scale > f64::from(max_rows) {
        let height_scale = f64::from(max_rows) / natural_rows;
        if min_height_scale > 0.0 && height_scale < min_height_scale {
            return Err(format!(
                "formula is {natural_rows:.0} cells tall; would shrink below {:.0}%",
                min_height_scale * 100.0
            ));
        }
        scale = height_scale;
    }
    Ok((
        ((natural_cols * scale).ceil() as u16).max(1),
        ((natural_rows * scale).ceil() as u16).max(1),
    ))
}

/// Optional packages shared by both engines. Each one is only loaded when
/// the local TeX installation provides it, so a minimal TeX Live still works.
const OPTIONAL_PACKAGES: &[&str] = &[
    "mathtools",
    "bm",
    "cancel",
    "mathrsfs",
    "mhchem",
    "siunitx",
    "dsfont",
    "bbm",
    "braket",
    "upgreek",
];

/// Packages loaded only for sources that need them. pgfplots is slow to load,
/// so a normal fraction should not pay for it.
fn conditional_packages(source: &str) -> Vec<&'static str> {
    let lower = source.to_ascii_lowercase();
    let mut packages = Vec::new();
    if lower.contains("tikz") || lower.contains("\\begin{axis}") {
        packages.push("pgfplots");
    }
    packages
}

/// Compile one formula to a transparent PNG. The document uses `standalone`
/// so the output is tightly cropped around the formula.
///
/// `latex` + `dvipng` is the fast path. When it fails (CJK, literal Unicode,
/// TikZ, or a macro from the configured preamble) retry through `xelatex` +
/// `pdftocairo`, which understands UTF-8 and CJK fonts.
fn latex_png(source: &str, settings: &Settings, inline: bool) -> Result<Vec<u8>, String> {
    if source.trim().is_empty() {
        return Err("empty formula".into());
    }
    if source.len() > settings.max_source_bytes {
        return Err(format!(
            "formula is {} bytes; math.max_source_bytes is {}",
            source.len(),
            settings.max_source_bytes
        ));
    }
    if unsafe_latex(source) {
        return Err("formula uses a command that is blocked for safety".into());
    }
    let dir = TempDir::create().ok_or_else(|| "could not create a temp directory".to_string())?;
    let dpi = settings.render_dpi(inline).to_string();
    let raw = source.trim();
    let bodies = if inline {
        // Text style keeps fractions and operators at prose size. The short
        // rule before the formula is rendered as ordinary ink, so the tight
        // crop keeps it: its top edge marks the TeX baseline and lets the UI
        // align the PNG with the surrounding text. A zero-width strut would
        // be cropped away. The display form below is only a fallback for
        // constructs that reject inline math.
        let body = format!(
            "$\\rule[-0.22em]{{1pt}}{{0.22em}}{}$",
            inline_math_source(raw)
        );
        vec![body, format!("\\[ {} \\]", inline_math_source(raw))]
    } else if is_display_environment(raw) {
        // `\[...\]` is a display environment, so `\tag`, `\label` and most
        // constructs behave like they do in the model's own document. Raw
        // display environments (`align`, `gather`, TikZ, ...) cannot be
        // nested inside it, so try those verbatim first.
        vec![raw.to_string(), format!("\\[ {raw} \\]")]
    } else {
        vec![format!("\\[ {raw} \\]"), raw.to_string()]
    };
    let classic = if needs_pdf_driver(raw) {
        // `dvipng` ignores TikZ/pgf PostScript specials but still exits
        // successfully, leaving only the node text stacked on itself. Use the
        // PDF driver for drawings so the picture is actually rendered.
        Err("TikZ/pgf drawings need the PDF driver".to_string())
    } else {
        compile_dvi(&dir, &bodies, &dpi, settings)
    };
    match classic {
        Ok(png) => Ok(png),
        Err(classic_error) => match compile_unicode(&dir, &bodies, &dpi, settings) {
            Ok(png) => Ok(png),
            Err(unicode_error) => Err(format!("latex: {classic_error}; xelatex: {unicode_error}")),
        },
    }
}

/// Render one `mermaid` fenced block to a transparent PNG through `mmdc`.
///
/// The source goes through a file rather than stdin so the child can be killed
/// on timeout without also having to drain a half-written pipe. Chromium
/// startup dominates the cost, which is why the timeout is measured in tens of
/// seconds and the job runs on the background pool.
fn mermaid_png(source: &str, settings: &Settings) -> Result<Vec<u8>, String> {
    if source.trim().is_empty() {
        return Err("empty mermaid diagram".into());
    }
    let dir = TempDir::create().ok_or_else(|| "could not create a temp directory".to_string())?;
    let input = dir.path.join("diagram.mmd");
    let output = dir.path.join("diagram.png");
    // `mmdc` reads `.mmd` input verbatim; a Markdown wrapper would make every
    // chart depend on fence parsing instead.
    fs::write(&input, source)
        .map_err(|error| format!("could not write mermaid source: {error}"))?;

    // A command that was only just written can still lose the race at `exec`:
    // any concurrent fork inherits the open write handle, and the kernel then
    // answers `ETXTBSY` instead of loading it. That window closes in
    // microseconds, so a short retry beats reporting a bogus failure.
    let mut busy = 0;
    let mut child = loop {
        match Command::new(&settings.mermaid_command)
            .arg("--input")
            .arg(&input)
            .arg("--output")
            .arg(&output)
            .arg("--backgroundColor")
            .arg("transparent")
            .arg("--quiet")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
        {
            Ok(child) => break child,
            Err(error) if error.kind() == std::io::ErrorKind::ExecutableFileBusy && busy < 20 => {
                busy += 1;
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(error) => {
                return Err(match error.kind() {
                    std::io::ErrorKind::NotFound => format!(
                        "{} not found; install mermaid-cli or set mermaid.command",
                        settings.mermaid_command
                    ),
                    _ => format!("could not run {}: {error}", settings.mermaid_command),
                })
            }
        }
    };

    let deadline = std::time::Instant::now() + settings.mermaid_timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!(
                        "mmdc did not finish within {}s",
                        settings.mermaid_timeout.as_secs()
                    ));
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(error) => return Err(format!("could not wait for mmdc: {error}")),
        }
    };
    if !status.success() {
        // `mmdc` reports the real reason (bad syntax, missing Chrome, ...) on
        // stderr; keep the tail of it so `/math status` can explain the
        // fallback instead of only saying "failed".
        let stderr = child
            .stderr
            .take()
            .map(|mut pipe| {
                let mut text = String::new();
                let _ = pipe.read_to_string(&mut text);
                text
            })
            .unwrap_or_default();
        let detail = stderr
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .unwrap_or("no diagnostic output");
        return Err(format!("mmdc exited with {status}: {detail}"));
    }

    let png = fs::read(&output).map_err(|error| format!("mmdc produced no PNG: {error}"))?;
    let decoded = image::load_from_memory(&png)
        .map_err(|error| format!("could not decode mmdc PNG: {error}"))?;
    let limit = settings.mermaid_max_pixels;
    if decoded.width() > limit || decoded.height() > limit {
        return Err(format!(
            "diagram is {}x{}px; mermaid.max_pixels is {limit}",
            decoded.width(),
            decoded.height()
        ));
    }
    Ok(png)
}

/// Scale that fits an inline formula to one text row.
///
/// `standalone` uses a 10pt base font, so one em is `dpi * 10 / 72.27` pixels.
/// The formula targets `inline_scale` of the row height (`1.0` keeps the
/// original 0.84 em, which reads like the surrounding prose): the scale is
/// intentionally not capped at the native raster size, so a large terminal
/// font does not leave the math small. Width and row-height limits still
/// apply, and the caller rejects a zero result.
fn inline_scale_factor(
    formula_width: u32,
    formula_height: u32,
    cell_w: f64,
    cell_h: f64,
    max_cols: u16,
    dpi: u32,
    inline_scale: f64,
) -> f64 {
    let em_px = f64::from(dpi) * 10.0 / 72.27;
    let target = cell_h * 0.84 * inline_scale;
    let scale = target / em_px;
    let scale = scale.min(f64::from(max_cols) * cell_w / f64::from(formula_width.max(1)));
    scale.min(cell_h / f64::from(formula_height.max(1)))
}

/// The baseline marker prepended to inline formulas by [`latex_png`]. It is a
/// solid rule whose top edge is the TeX baseline; `dvipng -T tight` crops to
/// ink, so a zero-width strut would disappear while this rule survives.
struct InlineMarker {
    /// Horizontal position of the rule's left edge.
    left: u32,
    /// Rule width in pixels.
    width: u32,
    /// Baseline row in the full PNG.
    baseline: u32,
}

/// Find the inline baseline marker at the left edge of a compiled PNG.
///
/// Returns `None` when the image has no marker (for example a display-style
/// fallback), so the caller can fall back to bottom alignment.
fn inline_marker(image: &RgbaImage, dpi: u32) -> Option<InlineMarker> {
    let (width, height) = image.dimensions();
    if width == 0 || height == 0 {
        return None;
    }
    let alpha = |x: u32, y: u32| image.get_pixel(x, y)[3];
    let left = (0..width).find(|&x| (0..height).any(|y| alpha(x, y) > 0))?;
    let baseline = (0..height).find(|&y| alpha(left, y) > 0)?;
    let bottom = (0..height).rev().find(|&y| alpha(left, y) > 0)?;
    // The rule is 0.22em tall. Rasterization rounds its edges, so allow a few
    // pixels of slack and reject anything that is clearly a glyph instead.
    let expected_height = (f64::from(dpi) * 0.22 * 10.0 / 72.27).round().max(1.0) as u32;
    let marker_height = bottom - baseline + 1;
    if marker_height + 1 < expected_height || marker_height > expected_height + 3 {
        return None;
    }
    let mut marker_width = 0;
    while left + marker_width < width
        && (baseline..=bottom).all(|y| alpha(left + marker_width, y) > 0)
    {
        marker_width += 1;
    }
    let expected_width = (f64::from(dpi) / 72.27).ceil().max(1.0) as u32;
    if marker_width == 0 || marker_width > expected_width + 3 {
        return None;
    }
    Some(InlineMarker {
        left,
        width: marker_width,
        baseline,
    })
}

/// Crop the marker off and trim to the formula's ink, keeping the row that
/// `baseline` refers to. Returns the formula image and its baseline row.
fn strip_inline_marker(image: &RgbaImage, marker: &InlineMarker) -> Option<(RgbaImage, u32)> {
    let (width, height) = image.dimensions();
    let start = marker.left + marker.width;
    if start >= width {
        return None;
    }
    let mut top = height;
    let mut bottom = 0;
    let mut right = 0;
    let mut found = false;
    for y in 0..height {
        for x in start..width {
            if image.get_pixel(x, y)[3] > 0 {
                found = true;
                top = top.min(y);
                bottom = bottom.max(y);
                right = right.max(x);
            }
        }
    }
    if !found || marker.baseline < top || marker.baseline > bottom + 1 {
        return None;
    }
    let cropped =
        imageops::crop_imm(image, start, top, right + 1 - start, bottom + 1 - top).to_image();
    Some((cropped, marker.baseline - top))
}

/// Trim transparent edges from an image that has no baseline marker.
fn crop_ink(image: &RgbaImage) -> Option<RgbaImage> {
    let (width, height) = image.dimensions();
    let mut left = width;
    let mut top = height;
    let mut right = 0;
    let mut bottom = 0;
    let mut found = false;
    for y in 0..height {
        for x in 0..width {
            if image.get_pixel(x, y)[3] > 0 {
                found = true;
                left = left.min(x);
                top = top.min(y);
                right = right.max(x);
                bottom = bottom.max(y);
            }
        }
    }
    if !found {
        return None;
    }
    Some(imageops::crop_imm(image, left, top, right + 1 - left, bottom + 1 - top).to_image())
}

/// Rewrite display-only TeX so an inline formula keeps text metrics: display
/// fractions and binomials become their `t...` variants and forced limits are
/// dropped.
fn inline_math_source(source: &str) -> String {
    source
        .replace("\\displaystyle", "")
        .replace("\\dfrac", "\\tfrac")
        .replace("\\dbinom", "\\tbinom")
        .replace("\\limits", "\\nolimits")
}

/// LaTeX document preamble. `unicode` selects the `xelatex` variant, which
/// swaps `amssymb` for `unicode-math` and adds CJK font support.
///
/// The document is always inked in [`CANONICAL_INK`]; the caller recolours the
/// resulting PNG for the current palette, so the palette never enters the
/// compile cache.
fn preamble(unicode: bool, settings: &Settings, source: &str) -> String {
    let mut preamble = String::from("\\documentclass[border=1pt,varwidth]{standalone}\n");
    if unicode {
        preamble.push_str("\\usepackage{amsmath}\n\\usepackage{unicode-math}\n");
        // `bm` is incompatible with `unicode-math`, so provide the command
        // through its bold-symbol equivalent. The same applies to the
        // `doublestroke`/`bbm` blackboard-bold spellings.
        preamble.push_str("\\providecommand{\\bm}[1]{\\symbf{#1}}\n");
        preamble.push_str("\\providecommand{\\mathds}[1]{\\symbb{#1}}\n");
        preamble.push_str("\\providecommand{\\mathbbm}[1]{\\symbb{#1}}\n");
    } else {
        preamble.push_str("\\usepackage{amsmath,amssymb}\n");
    }
    preamble.push_str("\\usepackage{xcolor}\n");
    for package in OPTIONAL_PACKAGES {
        // `bm`, `dsfont` and `bbm` clash with `unicode-math`; the preamble
        // above already supplies compatible aliases for their commands.
        if unicode && matches!(*package, "bm" | "dsfont" | "bbm") {
            continue;
        }
        preamble.push_str(&format!(
            "\\IfFileExists{{{package}.sty}}{{\\usepackage{{{package}}}}}{{}}\n"
        ));
    }
    for package in conditional_packages(source) {
        preamble.push_str(&format!(
            "\\IfFileExists{{{package}.sty}}{{\\usepackage{{{package}}}}}{{}}\n"
        ));
    }
    if unicode {
        // CJK text in `\text{...}` needs an explicit font. Pick the first
        // common Noto/Source Han family available on the system.
        preamble.push_str(
            "\\IfFileExists{xeCJK.sty}{\\usepackage{xeCJK}\
             \\IfFontExistsTF{Noto Sans CJK SC}{\\setCJKmainfont{Noto Sans CJK SC}}{\
             \\IfFontExistsTF{Noto Sans CJK TC}{\\setCJKmainfont{Noto Sans CJK TC}}{\
             \\IfFontExistsTF{Source Han Sans CN}{\\setCJKmainfont{Source Han Sans CN}}{\
             \\IfFontExistsTF{Source Han Sans SC}{\\setCJKmainfont{Source Han Sans SC}}{}}}}}{}\n",
        );
        // `amssymb` aliases that `unicode-math` spells differently.
        preamble.push_str(
            "\\providecommand{\\square}{\\mdlgwhtsquare}\n\
             \\providecommand{\\blacksquare}{\\smblksquare}\n\
             \\providecommand{\\lozenge}{\\mdlgwhtlozenge}\n\
             \\providecommand{\\blacklozenge}{\\mdlgblklozenge}\n\
             \\providecommand{\\centerdot}{\\mathbin{\\cdot}}\n\
             \\providecommand{\\smallsetminus}{\\setminus}\n\
             \\providecommand{\\nleqslant}{\\nleq}\n\
             \\providecommand{\\ngeqslant}{\\ngeq}\n\
             \\providecommand{\\ntriangleleft}{\\not\\triangleleft}\n\
             \\providecommand{\\shortmid}{\\mid}\n\
             \\providecommand{\\shortparallel}{\\parallel}\n\
             \\providecommand{\\circledR}{\\textregistered}\n\
             \\providecommand{\\yen}{\\mathyen}\n",
        );
    }
    // `preamble` is trusted config (project layers cannot set it). It may
    // define project macros or load additional packages.
    if !settings.preamble.trim().is_empty() {
        preamble.push_str(&settings.preamble);
        preamble.push('\n');
    }
    preamble.push_str(&format!(
        "\\begin{{document}}\n\\color[HTML]{{{CANONICAL_INK}}}\n"
    ));
    preamble
}

/// Fast path: `latex` + `dvipng`.
fn compile_dvi(
    dir: &TempDir,
    bodies: &[String],
    dpi: &str,
    settings: &Settings,
) -> Result<Vec<u8>, String> {
    let preamble = preamble(false, settings, &bodies.join("\n"));
    let mut last_error = String::from("latex produced no output");
    for body in bodies {
        let document = format!("{preamble}{body}\n\\end{{document}}\n");
        if fs::write(dir.path.join("formula.tex"), document).is_err() {
            last_error = "could not write formula.tex".into();
            continue;
        }
        let _ = fs::remove_file(dir.path.join("formula.png"));
        let latex = Command::new("latex")
            .args([
                "-interaction=nonstopmode",
                "-halt-on-error",
                "-no-shell-escape",
                "formula.tex",
            ])
            .current_dir(&dir.path)
            .output()
            .map_err(|error| format!("could not run latex: {error}"))?;
        if !latex.status.success() {
            last_error = tex_error(&dir.path, "formula.log");
            continue;
        }
        let dvipng = Command::new("dvipng")
            .args([
                "-T",
                "tight",
                "-D",
                dpi,
                "-bg",
                "Transparent",
                "-o",
                "formula.png",
                "formula.dvi",
            ])
            .current_dir(&dir.path)
            .output()
            .map_err(|error| format!("could not run dvipng: {error}"))?;
        if !dvipng.status.success() {
            last_error = "dvipng failed".into();
            continue;
        }
        if let Ok(png) = fs::read(dir.path.join("formula.png")) {
            return Ok(png);
        }
        last_error = "dvipng produced no PNG".into();
    }
    Err(last_error)
}

/// UTF-8 path: `xelatex` + PDF-to-PNG conversion.
fn compile_unicode(
    dir: &TempDir,
    bodies: &[String],
    dpi: &str,
    settings: &Settings,
) -> Result<Vec<u8>, String> {
    let preamble = preamble(true, settings, &bodies.join("\n"));
    let mut last_error = String::from("xelatex produced no output");
    for body in bodies {
        let document = format!("{preamble}{body}\n\\end{{document}}\n");
        if fs::write(dir.path.join("formula.tex"), document).is_err() {
            last_error = "could not write formula.tex".into();
            continue;
        }
        let _ = fs::remove_file(dir.path.join("formula.png"));
        let xelatex = Command::new("xelatex")
            .args([
                "-interaction=nonstopmode",
                "-halt-on-error",
                "-no-shell-escape",
                "formula.tex",
            ])
            .current_dir(&dir.path)
            .output()
            .map_err(|error| format!("could not run xelatex: {error}"))?;
        if !xelatex.status.success() {
            last_error = tex_error(&dir.path, "formula.log");
            continue;
        }
        // poppler is the usual provider; prefer `pdftocairo` (transparent
        // background) and fall back to `pdftoppm` for lean installations.
        let converters: [(&str, &[&str]); 2] = [
            (
                "pdftocairo",
                &[
                    "-png",
                    "-transp",
                    "-singlefile",
                    "-r",
                    dpi,
                    "formula.pdf",
                    "formula",
                ],
            ),
            (
                "pdftoppm",
                &["-png", "-singlefile", "-r", dpi, "formula.pdf", "formula"],
            ),
        ];
        let converted = converters.iter().any(|(tool, args)| {
            Command::new(tool)
                .args(*args)
                .current_dir(&dir.path)
                .output()
                .is_ok_and(|output| output.status.success())
        });
        if !converted {
            last_error = "pdftocairo/pdftoppm failed".into();
            continue;
        }
        if let Ok(png) = fs::read(dir.path.join("formula.png")) {
            return Ok(png);
        }
        last_error = "PDF conversion produced no PNG".into();
    }
    Err(last_error)
}

/// Extract the first useful TeX error from a log file.
fn tex_error(dir: &Path, name: &str) -> String {
    let Ok(log) = fs::read_to_string(dir.join(name)) else {
        return format!("{name} missing");
    };
    for line in log.lines() {
        if let Some(error) = line.strip_prefix("! ") {
            return error.trim().to_string();
        }
    }
    // dvipng/pdflatex sometimes only leave a generic "Emergency stop".
    log.lines()
        .rev()
        .find(|line| line.starts_with('!'))
        .map(|line| line.trim_start_matches('!').trim().to_string())
        .unwrap_or_else(|| "TeX failed without an error line".into())
}

/// TikZ and pgf draw through PostScript specials that `dvipng` drops without
/// reporting an error. Route them to the PDF driver instead of accepting a
/// pile of node labels as a successful render.
fn needs_pdf_driver(source: &str) -> bool {
    let lower = source.to_ascii_lowercase();
    lower.contains("tikz")
        || lower.contains("\\begin{axis}")
        || lower.contains("\\pgf")
        || lower.contains("\\begin{pgfpicture}")
}

/// Display environments that must be emitted directly instead of inside
/// `\[...\]`. `aligned`, `cases` and matrix environments still need the math
/// wrapper and deliberately are not listed here.
fn is_display_environment(source: &str) -> bool {
    const ENVIRONMENTS: &[&str] = &[
        "align",
        "align*",
        "equation",
        "equation*",
        "gather",
        "gather*",
        "multline",
        "multline*",
        "eqnarray",
        "eqnarray*",
        "displaymath",
        "math",
    ];
    let source = source.trim_start();
    ENVIRONMENTS
        .iter()
        .any(|environment| source.starts_with(&format!("\\begin{{{environment}}}")))
}

/// Formula text is model output. Keep it from escaping the math expression or
/// reading local files even though shell escape is disabled.
fn unsafe_latex(source: &str) -> bool {
    const DENY: &[&str] = &[
        "\\input",
        "\\include",
        "\\openin",
        "\\openout",
        "\\write",
        "\\read",
        "\\catcode",
        "\\special",
        "\\end{document}",
        "\\begin{document}",
    ];
    let lower = source.to_ascii_lowercase();
    DENY.iter().any(|needle| lower.contains(needle))
}

/// Ink the compiled PNG is tinted with. `None` means the theme leaves the
/// formula on the terminal foreground, which suits dark pages.
fn ink_rgb(color: Option<Color>) -> [u8; 3] {
    match color {
        Some(Color::Rgb(red, green, blue)) => [red, green, blue],
        // Transparent themes use the terminal foreground; a light gray stays
        // readable on the dark backgrounds those themes usually run on.
        _ => [0xD8, 0xDE, 0xE9],
    }
}

/// Recolour the canonical ink in a compiled formula to `color`, keeping the
/// anti-aliased alpha. dvipng writes the ink unpremultiplied, so every partial
/// pixel still carries the exact canonical RGB; colours a formula sets itself
/// (`\textcolor`) are left alone.
fn tint(mut image: RgbaImage, color: Option<Color>) -> RgbaImage {
    let [red, green, blue] = ink_rgb(color);
    if [red, green, blue] == ink_rgb(None) {
        return image;
    }
    let canonical = ink_rgb(None);
    for pixel in image.pixels_mut() {
        if pixel[3] > 0 && [pixel[0], pixel[1], pixel[2]] == canonical {
            *pixel = Rgba([red, green, blue, pixel[3]]);
        }
    }
    image
}

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn create() -> Option<Self> {
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("eix-math-{}-{seq}", std::process::id()));
        fs::create_dir_all(&path).ok()?;
        Some(Self { path })
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// True when any of `tools` answers a version probe. In CI the math job
    /// sets `EIX_REQUIRE_TEX`, which turns a missing toolchain into a failure
    /// instead of a silent skip.
    fn require_tool(tools: &[&str]) -> bool {
        let found = tools.iter().any(|tool| {
            ["--version", "-v"].iter().any(|flag| {
                Command::new(tool)
                    .arg(flag)
                    .output()
                    .is_ok_and(|output| output.status.success())
            })
        });
        if !found && std::env::var_os("EIX_REQUIRE_TEX").is_some() {
            panic!("EIX_REQUIRE_TEX is set but none of {tools:?} is installed");
        }
        found
    }

    #[test]
    fn remote_images_are_cached_and_bump_the_revision() {
        assert!(is_remote_url("https://example.test/a.png"));
        assert!(is_remote_url("http://example.test/a.png"));
        assert!(!is_remote_url("file:///tmp/a.png"));
        assert!(!is_remote_url("data:image/png;base64,QUJD"));
        assert!(!is_remote_url("/tmp/a.png"));

        let shared = RemoteShared {
            cache: Mutex::new(HashMap::new()),
            queued: Mutex::new(HashSet::new()),
            revision: AtomicU64::new(0),
        };
        let url = "https://example.test/a.png";
        assert!(shared.cache.lock().unwrap().get(url).is_none());
        shared.finish(url.to_string(), Some(b"png".to_vec()));
        assert_eq!(shared.revision.load(Ordering::Relaxed), 1);
        assert!(shared.cache.lock().unwrap().get(url).unwrap().is_some());
        // A failed download is cached too, so the renderer stops retrying.
        shared.finish(url.to_string(), None);
        assert_eq!(shared.revision.load(Ordering::Relaxed), 2);
        assert!(shared.cache.lock().unwrap().get(url).unwrap().is_none());

        // The cache is bounded and never evicts the entry just inserted.
        for index in 0..REMOTE_CACHE_ENTRIES + 8 {
            let url = format!("https://example.test/{index}.png");
            shared.finish(url.clone(), Some(vec![index as u8]));
            assert!(shared.cache.lock().unwrap().contains_key(&url));
        }
        assert_eq!(
            shared.cache.lock().unwrap().len(),
            REMOTE_CACHE_ENTRIES,
            "cache should stay bounded"
        );
    }

    #[test]
    fn render_remote_never_blocks_without_a_service() {
        // The terminal picker is not initialized in unit tests, so the call
        // must return immediately instead of trying the network.
        assert!(render_remote("https://example.test/a.png", Some(10), None).is_none());
        assert_eq!(remote_revision(), 0);
    }

    #[test]
    fn render_base64_rejects_invalid_payloads() {
        // Invalid base64 never reaches the terminal even with a service.
        assert!(render_base64("not base64!", Some(10), None).is_none());
        assert!(render_base64("", Some(10), None).is_none());
    }

    #[test]
    fn decodes_base64_and_percent_data_uris() {
        assert_eq!(
            decode_data_uri("data:image/png;base64,aGVsbG8=").as_deref(),
            Some(b"hello".as_slice())
        );
        assert_eq!(
            decode_data_uri("data:image/svg+xml,%3Csvg%3E").as_deref(),
            Some(b"<svg>".as_slice())
        );
        assert!(decode_data_uri("data:text/plain;base64,aGVsbG8=").is_none());
        assert!(decode_data_uri("https://example.com/a.png").is_none());
    }

    #[test]
    fn rejects_latex_file_access() {
        assert!(unsafe_latex("\\input{/etc/passwd}"));
        assert!(unsafe_latex("x \\end{document} y"));
        assert!(unsafe_latex("\\write18{rm -rf /}"));
        assert!(!unsafe_latex("\\frac{a}{b}"));
    }

    #[test]
    fn drawings_take_the_pdf_driver_instead_of_dvipng() {
        assert!(needs_pdf_driver(
            "\\begin{tikzpicture}\\draw (0,0) -- (1,1);\\end{tikzpicture}"
        ));
        assert!(needs_pdf_driver("\\begin{axis}\\addplot {x};\\end{axis}"));
        assert!(!needs_pdf_driver("\\frac{a}{b}"));
        assert!(!needs_pdf_driver("\\begin{align} a &= b \\end{align}"));
    }

    #[test]
    fn tikz_picture_renders_at_its_real_size() {
        let has_xelatex = require_tool(&["xelatex"]);
        let has_convert = require_tool(&["pdftocairo", "pdftoppm"]);
        if !has_xelatex || !has_convert {
            return;
        }
        // A tall drawing used to come back ~40px high: `dvipng` rendered the
        // labels but not the canvas. The PDF path keeps the drawing height.
        let source = "\\begin{tikzpicture}\\draw (0,0) -- (0,10);\
                      \\node at (0,5) {nontrivial zeros};\\end{tikzpicture}";
        let png = latex_png(source, &Settings::default(), false).expect("tikz png");
        let image = image::load_from_memory(&png).expect("decode").to_rgba8();
        assert!(
            image.height() > 300,
            "drawing collapsed to {}px",
            image.height()
        );
    }

    /// Terminals that answer the Kitty query without `CSI 16 t` must still
    /// come out as a Kitty picker, sized from the kernel's cell pixels.
    #[cfg(unix)]
    #[test]
    fn kitty_probe_keeps_protocol_without_cell_size() {
        assert!(detected_kitty(&[Response::Kitty]));
        assert!(!detected_kitty(&[Response::Sixel]));
        assert!(!detected_kitty(&[]));

        let picker = kitty_picker(17, 33);
        assert_eq!(picker.protocol_type(), ProtocolType::Kitty);
        assert_eq!(picker.font_size().width, 17);
        assert_eq!(picker.font_size().height, 33);
    }

    #[test]
    fn layout_refuses_unreadable_formulas() {
        // A 200-cell-wide formula in a 40-cell pane would be 20% scale.
        let error = layout_size(200, 5, 40, 60, 0.5, 0.5).unwrap_err();
        assert!(error.contains("wide"), "{error}");
        // Tall formulas shrink to the height limit instead of being clipped.
        assert_eq!(layout_size(10, 100, 40, 60, 0.5, 0.5).unwrap(), (6, 60));
        // But not below the minimum readable scale.
        let error = layout_size(10, 100, 40, 10, 0.5, 0.5).unwrap_err();
        assert!(error.contains("tall"), "{error}");
        // Thumbnails have no minimum scale and fit both axes.
        assert_eq!(layout_size(100, 100, 40, 10, 0.0, 0.0).unwrap(), (10, 10));
        // Inline math has no height floor: a two-row fraction is compressed
        // into the single text row instead of falling back to raw `$...$`.
        assert_eq!(layout_size(10, 2, 40, 1, 0.5, 0.0).unwrap(), (5, 1));
        // A too-wide inline formula still keeps the width floor.
        let error = layout_size(200, 2, 40, 1, 0.5, 0.0).unwrap_err();
        assert!(error.contains("wide"), "{error}");
    }

    /// A screenshot-shaped raster must fill the pane width instead of being
    /// crushed by the row cap. The old 12-row default turned a 260x80 cell
    /// image into 39x12 in a 110-cell pane, which terminals then scale back up
    /// and display as a blurry stamp.
    #[test]
    fn screenshot_thumbnails_fill_the_available_width() {
        let (cols, rows) =
            layout_size(260, 80, 110, THUMBNAIL_ROWS.into(), 0.0, 0.0).expect("thumbnail fits");
        assert_eq!(cols, 110);
        let natural_for_width = (80.0_f64 * 110.0 / 260.0).ceil() as u16;
        assert_eq!(rows, natural_for_width);
    }

    /// A tall image must shrink to the pane height instead of overflowing it,
    /// and the pane height takes over from the fixed default once published.
    #[test]
    fn thumbnails_fit_the_published_viewport_height() {
        assert_eq!(row_budget_for(None, 0), THUMBNAIL_ROWS);
        assert_eq!(row_budget_for(None, 24), 24);
        // An explicit caller cap still wins over the viewport.
        assert_eq!(row_budget_for(Some(5), 24), 5);
        assert_eq!(row_budget_for(Some(0), 24), 1);

        let (cols, rows) = layout_size(100, 100, 110, row_budget_for(None, 24).into(), 0.0, 0.0)
            .expect("thumbnail fits");
        assert_eq!((cols, rows), (24, 24));
    }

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

    /// An oversized photo is shrunk to the pane's pixel box before the
    /// protocol encoder runs Lanczos over it; a decode that already fits is
    /// passed through untouched.
    #[test]
    fn oversized_thumbnails_shrink_to_the_pane_box() {
        assert_eq!(thumbnail_box(40, 10, (9, 18)), (360, 180));
        let big = DynamicImage::ImageRgba8(RgbaImage::new(4000, 3000));
        let shrunk = shrink_to_box(big, (9, 18), 40, 10);
        assert!(
            shrunk.width() <= 360 && shrunk.height() <= 180,
            "{shrunk:?}"
        );
        let small = DynamicImage::ImageRgba8(RgbaImage::new(100, 50));
        let kept = shrink_to_box(small, (9, 18), 40, 10);
        assert_eq!((kept.width(), kept.height()), (100, 50));
    }

    /// The pre-encode shrink keeps the source aspect ratio instead of
    /// stretching the image to the box, which is not shaped like the pane.
    #[test]
    fn shrinking_a_decode_keeps_its_aspect_ratio() {
        let shot = DynamicImage::ImageRgba8(RgbaImage::new(4000, 1000));
        let shrunk = shrink_to_box(shot, (9, 18), 40, 10);
        assert_eq!((shrunk.width(), shrunk.height()), (360, 90));

        let tall = DynamicImage::ImageRgba8(RgbaImage::new(1000, 4000));
        let shrunk = shrink_to_box(tall, (9, 18), 40, 10);
        assert_eq!((shrunk.width(), shrunk.height()), (45, 180));
    }

    /// A wide pane must not blow the image up to its full width, and the cap
    /// never widens a narrow pane. The share comes from
    /// `[images].thumbnail_width_ratio`; an unusable value falls back to 62%.
    #[test]
    fn thumbnails_take_a_share_of_the_pane_width() {
        assert_eq!(width_budget(200, 0.62), 124);
        assert_eq!(width_budget(110, 0.62), 68);
        assert_eq!(width_budget(110, 1.0), 110);
        assert_eq!(width_budget(110, 0.25), 28);
        assert_eq!(width_budget(1, 0.62), 1);
        assert_eq!(width_budget(0, 0.62), 1);
        // Out-of-range values keep the default instead of hiding images.
        assert_eq!(width_budget(200, 0.0), 124);
        assert_eq!(width_budget(200, 1.5), 124);
    }

    /// The ratio reaches `Settings` from `[images]`, and a bad layer value is
    /// clamped there as well.
    #[test]
    fn settings_carry_the_configured_thumbnail_width_ratio() {
        let mut images = ImagesConfig {
            thumbnail_width_ratio: 0.35,
            ..ImagesConfig::default()
        };
        let mermaid = MermaidConfig::default();
        assert_eq!(
            Settings::from_config(&MathConfig::default(), &images, &mermaid).thumbnail_width_ratio,
            f64::from(0.35_f32)
        );
        images.thumbnail_width_ratio = 0.0;
        assert_eq!(
            Settings::from_config(&MathConfig::default(), &images, &mermaid).thumbnail_width_ratio,
            THUMBNAIL_WIDTH_RATIO_FALLBACK
        );
    }

    #[test]
    fn resolves_relative_images_against_the_session_cwd() {
        let dir = TempDir::create().expect("temp dir");
        fs::write(dir.path.join("plot.png"), b"not a real image").expect("write");
        assert_eq!(
            resolve_image_path(Path::new("plot.png"), Some(&dir.path)),
            Some(dir.path.join("plot.png"))
        );
        assert!(resolve_image_path(Path::new("missing.png"), Some(&dir.path)).is_none());
    }

    #[test]
    fn ink_rgb_maps_themes_to_two_inks() {
        assert_eq!(ink_rgb(Some(Color::Rgb(30, 34, 42))), [30, 34, 42]);
        // Transparent themes leave the formula on the terminal foreground.
        assert_eq!(ink_rgb(None), [0xD8, 0xDE, 0xE9]);
    }

    #[test]
    fn tint_recolours_the_canonical_ink_and_keeps_alpha() {
        let mut image = RgbaImage::from_pixel(3, 1, Rgba([0xD8, 0xDE, 0xE9, 255]));
        image.put_pixel(1, 0, Rgba([0xD8, 0xDE, 0xE9, 128]));
        image.put_pixel(2, 0, Rgba([0xFF, 0x00, 0x00, 255]));
        let tinted = tint(image.clone(), Some(Color::Rgb(30, 34, 42)));
        assert_eq!(*tinted.get_pixel(0, 0), Rgba([30, 34, 42, 255]));
        assert_eq!(*tinted.get_pixel(1, 0), Rgba([30, 34, 42, 128]));
        // A colour the formula sets itself survives the tint.
        assert_eq!(*tinted.get_pixel(2, 0), Rgba([0xFF, 0x00, 0x00, 255]));
        // The dark bucket keeps the compiled PNG untouched.
        assert_eq!(tint(image.clone(), None), image);
    }

    #[test]
    fn compiled_formulas_are_inked_canonically_and_tint_per_theme() {
        if !require_tool(&["latex", "dvipng"]) {
            return;
        }
        let png = latex_png(r"\frac{a}{b}", &Settings::default(), false).expect("png");
        let image = image::load_from_memory(&png).expect("decode").to_rgba8();
        // dvipng keeps the ink in the RGB channels even for anti-aliased
        // pixels, so the most common opaque colour is the canonical ink. If a
        // palette ever leaked into the preamble again this would drift.
        let dominant = |image: &RgbaImage| {
            let mut counts: HashMap<[u8; 3], usize> = HashMap::new();
            for pixel in image.pixels().filter(|pixel| pixel[3] == 255) {
                *counts.entry([pixel[0], pixel[1], pixel[2]]).or_default() += 1;
            }
            counts
                .into_iter()
                .max_by_key(|(_, count)| *count)
                .map(|(ink, _)| ink)
                .expect("opaque ink")
        };
        assert_eq!(dominant(&image), ink_rgb(None));
        // Recolouring for a light page does not need the formula recompiled.
        assert_eq!(
            dominant(&tint(image, Some(Color::Rgb(30, 34, 42)))),
            [30, 34, 42]
        );
    }

    #[test]
    fn cache_key_tracks_render_inputs() {
        let base = Settings::default();
        let source = r"\frac{a}{b}";
        let digest = cache_digest(Kind::Latex, source, false, &base);
        assert_eq!(digest, cache_digest(Kind::Latex, source, false, &base));
        assert_ne!(
            digest,
            cache_digest(Kind::Latex, r"\frac{a}{c}", false, &base)
        );
        // Inline math is compiled differently, so it must not share a file.
        assert_ne!(digest, cache_digest(Kind::Latex, source, true, &base));

        let mut changed = base.clone();
        changed.dpi += 1;
        assert_ne!(digest, cache_digest(Kind::Latex, source, false, &changed));

        let mut changed = base.clone();
        changed.preamble.push_str("\\newcommand{\\R}{\\mathbb{R}}");
        assert_ne!(digest, cache_digest(Kind::Latex, source, false, &changed));

        // The same text as a Mermaid chart is a different render, so the two
        // kinds must never share a cache file.
        assert_ne!(digest, cache_digest(Kind::Mermaid, source, false, &base));
        // Only LaTeX output depends on the preamble.
        assert_eq!(
            cache_digest(Kind::Mermaid, "graph LR\n  A-->B", false, &base),
            cache_digest(Kind::Mermaid, "graph LR\n  A-->B", false, &changed)
        );
    }

    #[test]
    fn disk_cache_round_trips_and_rejects_junk() {
        let dir = TempDir::create().expect("temp dir");
        let path = dir.path.join("formula.png");
        let png = b"\x89PNG\r\n\x1a\nrendered";
        store_cached_png(&path, png);
        assert_eq!(read_cached_png(&path).as_deref(), Some(png.as_slice()));

        fs::write(&path, b"junk").expect("write");
        assert!(read_cached_png(&path).is_none());
        assert!(!path.exists(), "corrupt entries must be removed");
    }

    /// A missing `mmdc` must surface as an install hint; the caller turns the
    /// error into the fenced source, so the message is only ever logged.
    #[test]
    fn mermaid_without_the_command_reports_how_to_install_it() {
        let mermaid = MermaidConfig {
            command: "eix-no-such-mmdc-binary".into(),
            ..MermaidConfig::default()
        };
        let settings =
            Settings::from_config(&MathConfig::default(), &ImagesConfig::default(), &mermaid);
        let error = mermaid_png("flowchart LR\n  A-->B", &settings).expect_err("no binary");
        assert!(error.contains("not found"), "{error}");
        assert!(error.contains("mermaid.command"), "{error}");
    }

    #[test]
    fn mermaid_rejects_an_empty_diagram_before_spawning() {
        let settings = Settings::default();
        let error = mermaid_png("  \n ", &settings).expect_err("empty source");
        assert!(error.contains("empty mermaid diagram"), "{error}");
    }

    /// Only executable names and timeouts reach the renderer; a blank command
    /// falls back to `mmdc` so an empty config value cannot disable the path
    /// with a confusing error.
    #[test]
    fn settings_normalize_mermaid_limits() {
        let mermaid = MermaidConfig {
            command: "  ".into(),
            max_pixels: 4,
            timeout_secs: 0,
            ..MermaidConfig::default()
        };
        let settings =
            Settings::from_config(&MathConfig::default(), &ImagesConfig::default(), &mermaid);
        assert_eq!(settings.mermaid_command, "mmdc");
        assert_eq!(settings.mermaid_max_pixels, 16);
        assert_eq!(settings.mermaid_timeout, Duration::from_secs(1));
    }

    /// Write an executable stand-in for `mmdc`. Tests drive the real spawn,
    /// timeout and PNG checks without needing Node or a headless Chromium.
    #[cfg(unix)]
    fn stub_command(dir: &TempDir, body: &str) -> String {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.path.join("fake-mmdc");
        fs::write(&path, format!("#!/bin/sh\n{body}\n")).expect("write stub");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod stub");
        path.to_string_lossy().into_owned()
    }

    #[cfg(unix)]
    fn mermaid_settings(command: &str, max_pixels: u32, timeout_secs: u64) -> Settings {
        let mermaid = MermaidConfig {
            command: command.into(),
            max_pixels,
            timeout_secs,
            ..MermaidConfig::default()
        };
        Settings::from_config(&MathConfig::default(), &ImagesConfig::default(), &mermaid)
    }

    /// The diagram the stub writes, so the assertions can compare byte for byte.
    #[cfg(unix)]
    fn stub_diagram(dir: &TempDir, size: u32) -> PathBuf {
        let path = dir.path.join("diagram.png");
        RgbaImage::from_pixel(size, size, Rgba([1, 2, 3, 255]))
            .save(&path)
            .expect("write png");
        path
    }

    #[cfg(unix)]
    #[test]
    fn mermaid_png_uses_the_configured_command_and_output() {
        let dir = TempDir::create().expect("temp dir");
        let diagram = stub_diagram(&dir, 8);
        let command = stub_command(
            &dir,
            &format!(
                r#"out=
while [ $# -gt 0 ]; do
  case "$1" in
    --output) out=$2; shift 2 ;;
    *) shift ;;
  esac
done
cp '{}' "$out""#,
                diagram.display()
            ),
        );
        let png = mermaid_png(
            "flowchart LR\n  A-->B",
            &mermaid_settings(&command, 4096, 60),
        )
        .expect("stub renders");
        assert_eq!(png, fs::read(&diagram).expect("read png"));
    }

    /// A chart that exceeds the limit is refused after decoding, so a runaway
    /// `mmdc` run cannot push an enormous raster into the terminal encoder.
    #[cfg(unix)]
    #[test]
    fn mermaid_png_refuses_diagrams_over_max_pixels() {
        let dir = TempDir::create().expect("temp dir");
        let diagram = stub_diagram(&dir, 32);
        let command = stub_command(&dir, &format!("cp '{}' \"$4\"", diagram.display()));
        // The stub ignores the flags and writes over whatever `--output` names,
        // which is argv slot 4 in the fixed argument order used here.
        let error = mermaid_png("graph TD\n  A-->B", &mermaid_settings(&command, 16, 60))
            .expect_err("too large");
        assert!(error.contains("mermaid.max_pixels"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn mermaid_png_reports_the_first_stderr_line() {
        let dir = TempDir::create().expect("temp dir");
        let command = stub_command(
            &dir,
            "echo '  ' >&2\necho 'Parse error on line 2' >&2\nexit 3",
        );
        let error = mermaid_png("graph TD\n  A--", &mermaid_settings(&command, 4096, 60))
            .expect_err("fails");
        assert!(error.contains("exited with"), "{error}");
        assert!(error.contains("Parse error on line 2"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn mermaid_png_kills_a_hung_command() {
        let dir = TempDir::create().expect("temp dir");
        // `exec` so the kill reaches the sleeping process itself instead of
        // leaving an orphan behind the shell.
        let command = stub_command(&dir, "exec sleep 30");
        let started = std::time::Instant::now();
        let error = mermaid_png("graph TD\n  A-->B", &mermaid_settings(&command, 4096, 1))
            .expect_err("times out");
        assert!(error.contains("did not finish within 1s"), "{error}");
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "stub was not killed"
        );
    }

    #[test]
    fn latex_pipeline_handles_common_math_constructs() {
        if !require_tool(&["latex"]) {
            return;
        }
        let samples = [
            r"\frac{a}{b}",
            r"\begin{align} a &= b \\ c &= d \end{align}",
            r"\begin{aligned} a &= b \\ c &= d \end{aligned}",
            r"\bm{x} + \operatorname{rank}(A)",
            r"\cancel{x}",
            r"\ce{H2O}",
            r"\SI{5}{\meter}",
            r"\tag{1} x = 1",
            r"\mathds{1} + \square + \blacksquare",
            r"\braket{a|b}",
        ];
        for sample in samples {
            assert!(
                latex_png(sample, &Settings::default(), false).is_ok(),
                "failed to render {sample}"
            );
        }
    }

    #[test]
    fn latex_pipeline_handles_unicode_and_cjk_text() {
        let has_xelatex = require_tool(&["xelatex"]);
        let has_convert = require_tool(&["pdftocairo", "pdftoppm"]);
        if !has_xelatex || !has_convert {
            return;
        }
        let mut samples = vec![
            r"x \le y \text{ and } z \ge 0".to_string(),
            r"\begin{align} \alpha &= \beta \\ \gamma &= \delta \end{align}".to_string(),
            r"\bm{x} + \mathds{1}".to_string(),
        ];
        let has_cjk = Command::new("fc-list")
            .args([":lang=zh", "family"])
            .output()
            .is_ok_and(|output| output.status.success() && !output.stdout.is_empty());
        if has_cjk {
            samples.push(r"\zeta(s)=\prod_{p\ \text{为素数}}\frac{1}{1-p^{-s}}".to_string());
            samples.push(r"f(x) \le 1 \text{ 当 } x \to 0".to_string());
        }
        for sample in samples {
            assert!(
                latex_png(&sample, &Settings::default(), false).is_ok(),
                "failed to render {sample}"
            );
        }
    }

    #[test]
    fn inline_math_source_uses_text_metrics() {
        let source = inline_math_source(
            r"\displaystyle \dfrac{a}{b} + \dbinom{n}{k} + \sum_{i=1}^n x_i \limits",
        );
        assert!(!source.contains("\\displaystyle"), "{source}");
        assert!(!source.contains("\\dfrac"), "{source}");
        assert!(!source.contains("\\dbinom"), "{source}");
        assert!(!source.contains("\\limits"), "{source}");
        assert!(source.contains("\\tfrac"), "{source}");
        assert!(source.contains("\\tbinom"), "{source}");
    }

    #[test]
    fn inline_marker_locates_the_baseline_and_is_stripped() {
        let mut image = RgbaImage::from_pixel(40, 30, Rgba([0, 0, 0, 0]));
        // Baseline marker: two pixels wide, rows 20..=26 below the baseline.
        for y in 20..=26 {
            for x in 0..2 {
                image.put_pixel(x, y, Rgba([255, 255, 255, 255]));
            }
        }
        // Formula ink: a glyph above the baseline and a descender below it.
        for y in 8..=22 {
            image.put_pixel(5, y, Rgba([255, 255, 255, 255]));
        }
        let marker = inline_marker(&image, 200).expect("marker");
        assert_eq!(marker.left, 0);
        assert_eq!(marker.width, 2);
        assert_eq!(marker.baseline, 20);

        let (formula, baseline) = strip_inline_marker(&image, &marker).expect("strip");
        assert_eq!(formula.dimensions(), (4, 15));
        assert_eq!(baseline, 12);
    }

    #[test]
    fn inline_png_carries_a_baseline_marker() {
        if !require_tool(&["latex", "dvipng"]) {
            return;
        }
        let png = latex_png(r"\frac{a}{b}+x^2", &Settings::default(), true).expect("inline png");
        let image = image::load_from_memory(&png).expect("decode").to_rgba8();
        assert!(inline_marker(&image, Settings::default().render_dpi(true)).is_some());
    }

    #[test]
    fn inline_scale_targets_the_text_row_without_a_native_cap() {
        // A large row used to clamp at the 10pt native raster height and leave
        // the formula visually small; now it scales with the row.
        let small_row = inline_scale_factor(400, 10, 15.0, 34.0, 80, 300, 1.0);
        let large_row = inline_scale_factor(400, 10, 15.0, 60.0, 80, 300, 1.0);
        assert!(
            large_row > small_row,
            "{large_row} should exceed {small_row}"
        );
        // `inline_scale` is a multiplier on the same target.
        let scaled = inline_scale_factor(400, 10, 15.0, 34.0, 80, 300, 1.25);
        assert!(
            (scaled / small_row - 1.25).abs() < 1e-9,
            "{scaled} vs {small_row}"
        );
        // Width and row height remain hard limits.
        assert_eq!(
            inline_scale_factor(4000, 40, 15.0, 34.0, 10, 300, 1.0),
            10.0 * 15.0 / 4000.0
        );
        assert_eq!(
            inline_scale_factor(40, 4000, 15.0, 34.0, 80, 300, 1.0),
            34.0 / 4000.0
        );
    }

    #[test]
    fn inline_math_is_shorter_than_display_math() {
        if !require_tool(&["latex"]) {
            return;
        }
        let settings = Settings::default();
        let source = r"\frac{a}{b} + \sum_{i=1}^n x_i";
        let display = latex_png(source, &settings, false).expect("display png");
        let inline = latex_png(source, &settings, true).expect("inline png");
        let display = image::load_from_memory(&display).expect("decode display");
        let inline = image::load_from_memory(&inline).expect("decode inline");
        assert!(
            inline.height() < display.height(),
            "inline {}px should be shorter than display {}px",
            inline.height(),
            display.height()
        );
    }

    #[test]
    fn latex_pipeline_produces_a_png_when_tex_is_installed() {
        if !require_tool(&["latex"]) {
            return;
        }
        let png = latex_png("\\frac{a}{b}", &Settings::default(), false);
        assert!(
            png.is_ok_and(|bytes| bytes.starts_with(b"\x89PNG")),
            "expected a PNG from latex + dvipng"
        );
    }

    /// A formula already rendered must not be queued again: the check happens
    /// before any work is handed to a worker, so the submit counter stays 0.
    #[test]
    fn a_cached_formula_is_never_queued_for_a_compile() {
        // Set the flag explicitly instead of trusting `MathConfig::default()`:
        // the assertions below must not depend on a host-或-layer default.
        let mut settings = Settings::default();
        settings.math_images = true;
        let shared = Shared::new(settings);
        assert!(shared.settings.images_for(Kind::Latex));
        let source = r"\frac{a}{b}";
        shared.renders.lock().unwrap().insert(
            RenderKey::new(Kind::Latex, source, false),
            Ok(vec![0x89, 0x50, 0x4e, 0x47]),
        );
        assert!(shared.is_ready(Kind::Latex, source, false));

        assert!(!shared.enqueue(Kind::Latex, source, false, Priority::Visible));
        let queue = shared.queue.lock().unwrap();
        assert_eq!(queue.active.len(), 0, "nothing may be in flight");
        assert_eq!(queue.visible.len(), 0, "no job may be queued");
    }

    /// Three requests for one formula while it compiles produce exactly one
    /// in-flight task, not three.
    #[test]
    fn three_requests_for_one_formula_queue_a_single_job() {
        let mut settings = Settings::default();
        settings.math_images = true;
        let shared = Shared::new(settings);
        let source = r"\sqrt{2}";

        assert!(shared.enqueue(Kind::Latex, source, false, Priority::Visible));
        assert!(!shared.enqueue(Kind::Latex, source, false, Priority::Visible));
        assert!(!shared.enqueue(Kind::Latex, source, false, Priority::Visible));

        let queue = shared.queue.lock().unwrap();
        assert_eq!(queue.visible.len(), 1);
        assert_eq!(queue.prewarm.len(), 0);
        assert_eq!(queue.active.len(), 1);
    }

    /// The in-memory layout cache is keyed by theme colour and width as well as
    /// the source, so a theme switch cannot serve the previous palette.
    #[test]
    fn the_layout_key_separates_theme_colour_and_width() {
        let key = |color, width| CacheKey {
            kind: Kind::Latex,
            source: r"\pi r^2".to_string(),
            width,
            color,
            inline: false,
        };
        let dark = key(None, 40);
        let light = key(Some(Color::Rgb(30, 34, 42)), 40);
        // `CacheKey` has no `Debug` (it is an internal map key), so compare
        // values directly instead of through `assert_ne!`.
        assert!(dark != light, "theme colour must be part of the key");
        assert!(
            light != key(Some(Color::Rgb(1, 2, 3)), 40),
            "two dark inks must not share a slot"
        );
        assert!(dark != key(None, 41), "width must be part of the key");

        // The on-disk key is palette-independent on purpose: formulas compile
        // in one canonical ink and are recoloured in memory, so only the
        // render inputs (dpi here) change the file.
        let base = Settings::default();
        let mut zoomed = base.clone();
        zoomed.dpi += 1;
        assert_ne!(
            cache_digest(Kind::Latex, r"\pi r^2", false, &base),
            cache_digest(Kind::Latex, r"\pi r^2", false, &zoomed)
        );
    }

    /// A formula whose compile failed keeps the ASCII fallback: it is never
    /// requeued, and the marker left for the status bar names the error and the
    /// source line instead of panicking.
    #[test]
    fn a_failed_formula_falls_back_instead_of_retrying() {
        let mut settings = Settings::default();
        settings.math_images = true;
        let shared = Shared::new(settings);
        let source = r"\bad{";
        shared
            .failed
            .lock()
            .unwrap()
            .insert(RenderKey::new(Kind::Latex, source, false));

        assert!(!shared.enqueue(Kind::Latex, source, false, Priority::Visible));
        assert_eq!(shared.queue.lock().unwrap().active.len(), 0);

        record_error(source, "latex exited 1");
        let marker = LAST_ERROR.lock().unwrap().clone().expect("marker");
        if let Ok(mut last) = LAST_ERROR.lock() {
            *last = None;
        }
        assert!(marker.contains("latex exited 1"), "{marker}");
        assert!(marker.contains(r"source: \bad{"), "{marker}");
    }
}
