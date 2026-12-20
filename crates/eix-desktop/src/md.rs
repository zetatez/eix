//! A deliberately small Markdown renderer.
//!
//! eix desktop is a coding surface, not a document viewer. It handles the
//! parts a model actually emits: paragraphs, headings, bullets, tables, quotes,
//! fenced code, inline code/emphasis and inline LaTeX. Unknown syntax is shown
//! literally instead of being hidden.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use egui::{
    text::LayoutJob, Color32, Frame, Label, Margin, RichText, Stroke, TextFormat, TextWrapMode, Ui,
};

use crate::app::ImageState;
use crate::theme::Theme;

/// Derive a stable per-widget salt. Tables in different messages often share
/// the same local line number, so the salt must come from the caller.
pub fn salt(value: impl std::hash::Hash) -> u64 {
    use std::hash::Hasher;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish()
}

/// One parsed block of a message.
///
/// Parsing is the part that needs no `Ui`: which lines open a fence, where a
/// table starts and ends, and how each row splits into cells. Rendering the
/// blocks is the part that does. Splitting them lets a repaint or a scroll
/// reuse the parse instead of walking the text again.
#[derive(Clone, Debug, PartialEq)]
enum Block {
    Code {
        code: String,
        language: String,
    },
    Table {
        rows: Vec<Vec<String>>,
        id: usize,
    },
    /// `raw` is the original line, shown literally when the caller has no
    /// media context to resolve a figure.
    Image {
        raw: String,
        alt: String,
        target: String,
    },
    Line(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct ParseKey {
    text: u64,
    theme: u64,
    width: u32,
    salt: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct SegmentKey {
    text: u64,
    theme: u64,
    color: [u8; 4],
}

/// Small bounded LRU: each entry records the tick it was last used at, so a hit
/// is one hash lookup and a write. A miss at capacity scans for the smallest
/// tick once and evicts it.
///
/// The previous key-ordered deque made every cache hit scan the order to move
/// the key to the back (`O(capacity)`, up to 1024 segment keys here). On a long
/// transcript with many inline runs that scan, not the parse itself, was the
/// per-frame cost.
#[derive(Clone, Debug)]
struct Lru<K: Eq + std::hash::Hash + Clone, V> {
    map: HashMap<K, (V, u64)>,
    capacity: usize,
    tick: u64,
}

impl<K: Eq + std::hash::Hash + Clone, V: Clone> Lru<K, V> {
    fn new(capacity: usize) -> Self {
        Self {
            map: HashMap::new(),
            capacity,
            tick: 0,
        }
    }

    fn get(&mut self, key: &K) -> Option<V> {
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        let (value, used) = self.map.get_mut(key)?;
        *used = tick;
        Some(value.clone())
    }

    fn insert(&mut self, key: K, value: V) {
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        if let Some(slot) = self.map.get_mut(&key) {
            *slot = (value, tick);
            return;
        }
        if self.map.len() >= self.capacity {
            if let Some(oldest) = self
                .map
                .iter()
                .min_by_key(|(_, (_, used))| *used)
                .map(|(key, _)| key.clone())
            {
                self.map.remove(&oldest);
            }
        }
        self.map.insert(key, (value, tick));
    }
}

/// Parses kept for the next frames. `docs` holds whole-message block lists and
/// `segments` the inline tokenisation of each text run; both are pure functions
/// of their key, so a hit renders exactly what a fresh parse would.
struct Caches {
    docs: Lru<ParseKey, Arc<Vec<Block>>>,
    segments: Lru<SegmentKey, Arc<Vec<Segment>>>,
    doc_hits: usize,
    doc_misses: usize,
    seg_hits: usize,
    seg_misses: usize,
}

impl Default for Caches {
    fn default() -> Self {
        Self {
            docs: Lru::new(DOC_CACHE_CAPACITY),
            segments: Lru::new(SEGMENT_CACHE_CAPACITY),
            doc_hits: 0,
            doc_misses: 0,
            seg_hits: 0,
            seg_misses: 0,
        }
    }
}

/// Bounded so a long session cannot pin every message in memory.
const DOC_CACHE_CAPACITY: usize = 256;
const SEGMENT_CACHE_CAPACITY: usize = 1024;

thread_local! {
    /// One UI thread draws every frame, so a thread-local cache is the storage
    /// that survives a frame. egui's temp data is dropped at the end of each
    /// frame, which would turn every repaint into a miss.
    static CACHES: RefCell<Caches> = RefCell::new(Caches::default());
}

fn with_caches<R>(f: impl FnOnce(&mut Caches) -> R) -> R {
    CACHES.with(|caches| f(&mut caches.borrow_mut()))
}

/// Cumulative `(doc hits, doc misses, segment hits, segment misses)`.
#[cfg(test)]
fn cache_stats() -> (usize, usize, usize, usize) {
    with_caches(|caches| {
        (
            caches.doc_hits,
            caches.doc_misses,
            caches.seg_hits,
            caches.seg_misses,
        )
    })
}

/// Give each test a clean slate; the cache is thread-local and tests share it.
#[cfg(test)]
fn reset_caches() {
    with_caches(|caches| *caches = Caches::default());
}

fn text_hash(text: &str) -> u64 {
    use std::hash::Hash as _;
    use std::hash::Hasher;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

/// Everything in [`Theme`] that changes a rendered byte: mode, text scale and
/// palette. Without this a palette switch would keep showing the old colours.
fn theme_signature(theme: &Theme) -> u64 {
    use std::hash::Hash as _;
    use std::hash::Hasher as _;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    theme.mode.name().hash(&mut hasher);
    theme.text_scale.to_bits().hash(&mut hasher);
    for color in [
        theme.bg,
        theme.text,
        theme.muted,
        theme.dim,
        theme.accent,
        theme.accent_text,
        theme.accent_soft,
        theme.code_bg,
        theme.card,
        theme.border,
        theme.border_strong,
        theme.success,
        theme.warning,
        theme.danger,
        theme.raised,
    ] {
        color.to_array().hash(&mut hasher);
    }
    hasher.finish()
}

/// Block list for one message, served from the LRU when text, theme, wrapped
/// width and caller salt all match an earlier frame.
fn parsed(text: &str, theme: &Theme, width: f32, salt: u64) -> Arc<Vec<Block>> {
    let key = ParseKey {
        text: text_hash(text),
        theme: theme_signature(theme),
        width: width.max(0.0).round() as u32,
        salt,
    };
    let hit = with_caches(|caches| {
        let hit = caches.docs.get(&key);
        if hit.is_some() {
            caches.doc_hits += 1;
        } else {
            caches.doc_misses += 1;
        }
        hit
    });
    if let Some(hit) = hit {
        return hit;
    }
    let blocks = Arc::new(parse_blocks(text));
    with_caches(|caches| caches.docs.insert(key, blocks.clone()));
    blocks
}

fn parse_blocks(text: &str) -> Vec<Block> {
    let lines: Vec<&str> = text.lines().collect();
    let mut blocks = Vec::new();
    let mut code = String::new();
    let mut code_language = String::new();
    let mut in_code = false;
    let mut i = 0;

    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") {
            if in_code {
                blocks.push(Block::Code {
                    code: std::mem::take(&mut code),
                    language: std::mem::take(&mut code_language),
                });
                in_code = false;
            } else {
                in_code = true;
                code_language = trimmed.trim_start_matches('`').trim().to_string();
            }
            i += 1;
            continue;
        }
        if in_code {
            code.push_str(line);
            code.push('\n');
            i += 1;
            continue;
        }
        if let Some((alt, target)) = image_line(trimmed) {
            blocks.push(Block::Image {
                raw: line.to_string(),
                alt: alt.to_string(),
                target: target.to_string(),
            });
            i += 1;
            continue;
        }
        if trimmed.starts_with('|') {
            let start = i;
            while i < lines.len() && lines[i].trim_start().starts_with('|') {
                i += 1;
            }
            let rows: Vec<Vec<String>> = lines[start..i]
                .iter()
                .map(|line| table_cells(line))
                .collect();
            blocks.push(Block::Table { rows, id: start });
            continue;
        }
        if let Some(block) = gather_display_math(&lines, &mut i) {
            blocks.push(Block::Line(block));
            continue;
        }
        blocks.push(Block::Line(line.to_string()));
        i += 1;
    }
    if in_code && !code.is_empty() {
        blocks.push(Block::Code {
            code,
            language: code_language,
        });
    }
    blocks
}

/// Inline tokenisation for one run of text, cached by text, theme and colour.
fn segments_cached(text: &str, theme: &Theme, body_color: Color32) -> Arc<Vec<Segment>> {
    let key = SegmentKey {
        text: text_hash(text),
        theme: theme_signature(theme),
        color: body_color.to_array(),
    };
    let hit = with_caches(|caches| {
        let hit = caches.segments.get(&key);
        if hit.is_some() {
            caches.seg_hits += 1;
        } else {
            caches.seg_misses += 1;
        }
        hit
    });
    if let Some(hit) = hit {
        return hit;
    }
    let parsed = Arc::new(segments(text, theme, body_color));
    with_caches(|caches| caches.segments.insert(key, parsed.clone()));
    parsed
}

/// Where a message's images resolve from, and where their click goes.
#[derive(Clone, Copy)]
pub struct Media<'a> {
    /// Working directory of the session the message belongs to.
    pub cwd: &'a Path,
    /// Daemon data directory (attachment fallbacks live here).
    pub data_dir: &'a Path,
}

/// Render a message. Returns the image the user clicked, if any, so the
/// caller can open the viewer without threading a mutable borrow through the
/// whole markdown tree.
pub fn markdown(
    ui: &mut Ui,
    text: &str,
    theme: &Theme,
    salt: u64,
    media: Option<Media<'_>>,
) -> Option<ImageState> {
    let blocks = parsed(text, theme, ui.available_width(), salt);
    let mut clicked_image = None;
    for block in blocks.iter() {
        match block {
            Block::Code { code, language } => code_block(ui, code, language, theme),
            Block::Table { rows, id } => table(ui, rows, theme, *id, salt),
            Block::Image { raw, alt, target } => match media {
                Some(media) => {
                    if let Some(state) = image_block(ui, alt, target, theme, media) {
                        clicked_image = clicked_image.or(Some(state));
                    }
                }
                // Reasoning and tool arguments have no media context; show the
                // path literally instead of pretending the image is there.
                None => line_block(ui, raw, theme),
            },
            Block::Line(line) => line_block(ui, line, theme),
        }
    }
    clicked_image
}

/// A line that is nothing but one Markdown image: `![alt](path)`.
///
/// Inline images mixed into prose are rare in model answers and would fight
/// the text-flow layout, so only standalone lines are lifted into a figure.
pub fn image_line(line: &str) -> Option<(&str, &str)> {
    let rest = line.strip_prefix("![")?;
    let (alt, rest) = rest.split_once("](")?;
    let (target, tail) = rest.split_once(')')?;
    if !tail.trim().is_empty() {
        return None;
    }
    let target = target.trim();
    // Drop an optional `"title"` after the path.
    let target = if target.starts_with('<') {
        target
            .strip_prefix('<')
            .and_then(|rest| rest.split_once('>'))
            .map(|(path, _)| path)
            .unwrap_or(target)
    } else {
        target.split_whitespace().next().unwrap_or(target)
    };
    if target.is_empty() {
        return None;
    }
    Some((alt.trim(), target))
}

fn image_block(
    ui: &mut Ui,
    alt: &str,
    target: &str,
    theme: &Theme,
    media: Media<'_>,
) -> Option<ImageState> {
    let remote = target.starts_with("http://") || target.starts_with("https://");
    let path = if remote {
        None
    } else {
        resolve_image_path(media, target)
    };
    let loaded = path
        .as_deref()
        .and_then(|path| crate::images::file(ui.ctx(), path));
    let Some(loaded) = loaded else {
        // Missing file or remote URL: a quiet chip with the target, so the
        // message still reads instead of leaving a broken-image glyph.
        let label = if alt.is_empty() {
            file_name(target)
        } else {
            alt.to_owned()
        };
        ui.add_space(3.0);
        Frame::new()
            .fill(theme.raised)
            .stroke(Stroke::new(1.0_f32, theme.border))
            .corner_radius(7)
            .inner_margin(Margin::symmetric(9, 5))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("▧").size(theme.size(10.5)).color(theme.dim));
                    ui.label(
                        RichText::new(label)
                            .size(theme.size(10.5))
                            .color(theme.muted),
                    );
                    ui.label(
                        RichText::new(if remote { "remote" } else { "missing" })
                            .size(theme.size(9.5))
                            .color(theme.dim),
                    );
                });
            })
            .response
            .on_hover_text(if remote {
                format!("remote image, not loaded: {target}")
            } else {
                format!("cannot read image: {target}")
            });
        ui.add_space(3.0);
        return None;
    };

    // Figures stay inside a comfortable measure: a full-width image would
    // shout louder than the prose it illustrates.
    let max_width = ui.available_width().clamp(120.0, 820.0);
    let size = crate::images::fit(loaded.size, max_width, 440.0);
    ui.add_space(4.0);
    let response = ui
        .add(
            egui::Image::new((loaded.id, size))
                .corner_radius(egui::CornerRadius::same(8))
                .sense(egui::Sense::click()),
        )
        .on_hover_cursor(egui::CursorIcon::ZoomIn);
    if !alt.is_empty() {
        ui.add_space(2.0);
        ui.label(RichText::new(alt).size(theme.size(10.0)).color(theme.dim));
    }
    ui.add_space(3.0);
    response.clicked().then_some(ImageState {
        id: loaded.id,
        size: loaded.size,
    })
}

fn resolve_image_path(media: Media<'_>, target: &str) -> Option<PathBuf> {
    let target = target
        .strip_prefix("file://")
        .filter(|rest| rest.starts_with('/'))
        .unwrap_or(target);
    let path = PathBuf::from(target);
    let candidates = if path.is_absolute() {
        vec![path]
    } else {
        vec![media.cwd.join(&path), media.data_dir.join(&path)]
    };
    candidates.into_iter().find(|candidate| candidate.is_file())
}

fn file_name(target: &str) -> String {
    Path::new(target)
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| target.to_owned())
}

fn gather_display_math(lines: &[&str], i: &mut usize) -> Option<String> {
    let first = lines[*i].trim();
    let (open, close) = if first.starts_with("$$") {
        ("$$", "$$")
    } else if first.starts_with("\\[") {
        ("\\[", "\\]")
    } else {
        return None;
    };
    let rest = first[open.len()..].trim();
    // A complete one-line block already parses through the normal path.
    if rest.ends_with(close) {
        return None;
    }
    let mut body = rest.to_string();
    *i += 1;
    while *i < lines.len() {
        let line = lines[*i].trim();
        if let Some(end) = line.strip_suffix(close) {
            if !body.is_empty() {
                body.push('\n');
            }
            body.push_str(end.trim());
            *i += 1;
            return Some(format!("{open}{body}{close}"));
        }
        body.push('\n');
        body.push_str(line);
        *i += 1;
    }
    Some(format!("{open}{body}"))
}

fn line_block(ui: &mut Ui, line: &str, theme: &Theme) {
    let trimmed = line.trim();
    // `horizontal_wrapped` hands children a wide layout, so compute the
    // usable width once and pass it to the inline job explicitly.
    let wrap = (ui.available_width() - 4.0).max(120.0);
    if trimmed.is_empty() {
        ui.add_space(4.0);
        return;
    }
    if trimmed == "---" || trimmed == "***" || trimmed == "___" {
        ui.separator();
        return;
    }
    if let Some(level) = heading_level(trimmed) {
        let size = match level {
            1 => 21.5,
            2 => 18.0,
            3 => 16.0,
            _ => 15.0,
        };
        let body = trimmed.trim_start_matches('#').trim_start();
        let body = math_plain(body);
        ui.add_space(if level <= 2 { 4.0 } else { 2.0 });
        ui.add(
            Label::new(
                RichText::new(body)
                    .size(theme.size(size))
                    .strong()
                    .color(theme.text),
            )
            .wrap(),
        );
        if level <= 2 {
            let rect = ui.min_rect();
            let y = ui.cursor().top() - ui.spacing().item_spacing.y * 0.5;
            ui.painter().hline(
                rect.x_range(),
                y,
                Stroke::new(1.0_f32, theme.border.gamma_multiply(0.7)),
            );
        }
        ui.add_space(2.0);
        return;
    }
    if let Some(body) = trimmed.strip_prefix('>') {
        Frame::new()
            .fill(theme.raised.gamma_multiply(0.55))
            .corner_radius(7)
            .inner_margin(Margin::symmetric(11, 6))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                inline_prefixed_at(
                    ui,
                    "▍  ",
                    theme.accent.gamma_multiply(0.8),
                    body.trim(),
                    theme,
                    Some(theme.muted),
                    wrap - 22.0,
                );
            });
        return;
    }
    if let Some(body) = trimmed
        .strip_prefix("- ")
        .or_else(|| trimmed.strip_prefix("* "))
        .or_else(|| trimmed.strip_prefix("+ "))
    {
        if let Some(task) = body.strip_prefix("[ ] ") {
            inline_prefixed_at(ui, "☐  ", theme.muted, task, theme, None, wrap);
            return;
        }
        if let Some(task) = body
            .strip_prefix("[x] ")
            .or_else(|| body.strip_prefix("[X] "))
        {
            inline_prefixed_at(ui, "☑  ", theme.success, task, theme, None, wrap);
            return;
        }
        inline_prefixed_at(ui, "•  ", theme.accent, body, theme, None, wrap);
        return;
    }
    if let Some((number, body)) = numbered(trimmed) {
        inline_prefixed_at(
            ui,
            &format!("{number}.  "),
            theme.accent,
            body,
            theme,
            None,
            wrap,
        );
        return;
    }
    inline_at(ui, trimmed, theme, None, wrap);
}

fn heading_level(line: &str) -> Option<usize> {
    let hashes = line.chars().take_while(|ch| *ch == '#').count();
    if (1..=6).contains(&hashes) && line[hashes..].starts_with(' ') {
        Some(hashes)
    } else {
        None
    }
}

fn numbered(line: &str) -> Option<(&str, &str)> {
    let digits = line.chars().take_while(|ch| ch.is_ascii_digit()).count();
    if digits == 0 {
        return None;
    }
    let rest = &line[digits..];
    let rest = rest
        .strip_prefix(". ")
        .or_else(|| rest.strip_prefix(") "))?;
    Some((&line[..digits], rest))
}

fn inline_at(ui: &mut Ui, text: &str, theme: &Theme, override_color: Option<Color32>, width: f32) {
    inline_flow(ui, text, theme, override_color, width, None);
}

/// Render a list/quote line with a coloured marker in the same wrapping job,
/// so the marker cannot push the text past the column edge.
fn inline_prefixed_at(
    ui: &mut Ui,
    prefix: &str,
    prefix_color: Color32,
    text: &str,
    theme: &Theme,
    override_color: Option<Color32>,
    width: f32,
) {
    inline_flow(
        ui,
        text,
        theme,
        override_color,
        width,
        Some((prefix, prefix_color)),
    );
}

/// One piece of an inline paragraph: either text with its Markdown style, or
/// a LaTeX fragment that should be rasterized.
#[derive(Clone, Debug, PartialEq)]
enum Segment {
    Text { text: String, format: TextFormat },
    Math { latex: String, display: bool },
}

enum Placed {
    Text(egui::Pos2, std::sync::Arc<egui::Galley>),
    Math(egui::Rect, egui::TextureId),
}

fn layout(
    ui: &Ui,
    content: &str,
    format: TextFormat,
    max_width: f32,
) -> std::sync::Arc<egui::Galley> {
    let mut job = LayoutJob::default();
    job.wrap.max_width = max_width;
    job.append(content, 0.0, format);
    ui.fonts(|fonts| fonts.layout_job(job))
}

/// Greedy flow of text galleys and math images.
///
/// egui's `LayoutJob` cannot contain images, so we lay out each text run at the
/// remaining width and position it manually. A run that wraps internally
/// leaves the cursor after its last row, which lets the following math glyph
/// sit naturally at the end of the paragraph.
struct Flow {
    x: f32,
    y: f32,
    row_height: f32,
    line_height: f32,
    width: f32,
    items: Vec<Placed>,
}

impl Flow {
    fn new(width: f32, line_height: f32) -> Self {
        Self {
            x: 0.0,
            y: 0.0,
            row_height: 0.0,
            line_height,
            width,
            items: Vec::new(),
        }
    }

    fn newline(&mut self) {
        if self.x > 0.0 || self.row_height > 0.0 {
            self.y += self.row_height.max(self.line_height);
            self.x = 0.0;
            self.row_height = 0.0;
        }
    }

    fn text(&mut self, ui: &Ui, content: &str, format: TextFormat) {
        if content.is_empty() {
            return;
        }
        let remaining = (self.width - self.x).max(8.0);
        let galley = layout(ui, content, format.clone(), remaining);
        let first_width = galley
            .rows
            .first()
            .map(|row| row.rect.width())
            .unwrap_or(0.0);
        // A run that wraps while starting mid-line would keep using the narrow
        // remainder for every following row, producing a one-word column. Start
        // it on a fresh line at full width instead.
        if self.x > 0.0 && (galley.rows.len() > 1 || self.x + first_width > self.width + 0.5) {
            self.newline();
            let galley = layout(ui, content, format, self.width);
            self.place(galley);
        } else {
            self.place(galley);
        }
    }

    fn text_in(&mut self, ui: &Ui, content: &str, format: TextFormat, max_width: f32) {
        if content.is_empty() {
            return;
        }
        let galley = layout(ui, content, format, max_width);
        self.place(galley);
    }

    fn place(&mut self, galley: std::sync::Arc<egui::Galley>) {
        if galley.rows.is_empty() {
            return;
        }
        let first_height = galley.rows[0].rect.height();
        let last = galley.rows.last().expect("non-empty rows");
        let last_height = last.rect.height();
        let last_width = last.rect.width();
        self.items
            .push(Placed::Text(egui::pos2(self.x, self.y), galley.clone()));
        if galley.rows.len() > 1 {
            self.y += galley.rect.height() - last_height;
            self.x += last_width;
        } else {
            self.x += last_width;
        }
        self.row_height = self.row_height.max(first_height.max(last_height));
    }

    fn image(&mut self, id: egui::TextureId, mut size: egui::Vec2, display: bool) {
        if display {
            self.newline();
            if size.x > self.width {
                size *= self.width / size.x;
            }
            let x = ((self.width - size.x) / 2.0).max(0.0);
            self.items.push(Placed::Math(
                egui::Rect::from_min_size(egui::pos2(x, self.y + 4.0), size),
                id,
            ));
            self.y += size.y + 10.0;
            self.x = 0.0;
            self.row_height = 0.0;
            return;
        }
        if size.x > self.width {
            size *= self.width / size.x;
        }
        // A math image that does not fit on the current line starts a new one.
        // Leave a little room for trailing punctuation so a lone symbol is not
        // stranded at the right edge while its sentence continues below.
        if self.x > 0.0 && self.x + size.x + 18.0 > self.width {
            self.newline();
        }
        let top = self.y + (self.row_height - size.y).max(0.0);
        self.items.push(Placed::Math(
            egui::Rect::from_min_size(egui::pos2(self.x, top), size),
            id,
        ));
        self.row_height = self.row_height.max(size.y + 2.0);
        self.x += size.x + 3.0;
    }

    fn height(&self) -> f32 {
        (self.y + self.row_height).max(self.line_height)
    }

    fn paint(self, ui: &mut Ui, color: Color32) {
        let height = self.height();
        let (rect, _) =
            ui.allocate_exact_size(egui::vec2(self.width, height), egui::Sense::hover());
        let painter = ui.painter();
        for item in self.items {
            match item {
                Placed::Text(pos, galley) => {
                    painter.galley(rect.min + pos.to_vec2(), galley, color);
                }
                Placed::Math(local, id) => {
                    painter.image(
                        id,
                        egui::Rect::from_min_size(rect.min + local.min.to_vec2(), local.size()),
                        egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                        Color32::WHITE,
                    );
                }
            }
        }
    }
}

fn inline_flow(
    ui: &mut Ui,
    text: &str,
    theme: &Theme,
    override_color: Option<Color32>,
    width: f32,
    prefix: Option<(&str, Color32)>,
) {
    let body_color = override_color.unwrap_or(theme.text);
    let line_height = theme.size(22.0);
    let mut flow = Flow::new(width, line_height);
    if let Some((prefix, color)) = prefix {
        flow.text(
            ui,
            prefix,
            TextFormat {
                font_id: theme.proportional(14.5),
                line_height: Some(line_height),
                color,
                ..Default::default()
            },
        );
    }

    // The inline tokenisation is the per-line hot path: every visible line
    // would otherwise re-scan its characters on each repaint.
    for segment in segments_cached(text, theme, body_color).iter() {
        match segment {
            Segment::Text { text, format } => flow.text(ui, text, format.clone()),
            Segment::Math { latex, display } => {
                let image = crate::math::render(
                    ui.ctx(),
                    latex,
                    *display,
                    body_color,
                    if *display { 16.0 } else { 15.0 },
                );
                match image {
                    Some(image) => flow.image(image.id, image.size, *display),
                    None => flow.text_in(
                        ui,
                        &math_text(latex),
                        TextFormat {
                            font_id: theme.monospace(12.5),
                            color: theme.accent,
                            background: theme.accent_soft,
                            ..Default::default()
                        },
                        (width - flow.x).max(40.0),
                    ),
                }
            }
        }
    }
    flow.paint(ui, body_color);
}

fn segments(text: &str, theme: &Theme, body_color: Color32) -> Vec<Segment> {
    let chars: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let mut buffer = String::new();
    let mut code = false;
    let mut strong = false;
    let mut italic = false;
    let mut i = 0;

    let flush =
        |out: &mut Vec<Segment>, buffer: &mut String, code: bool, strong: bool, italic: bool| {
            if buffer.is_empty() {
                return;
            }
            let mut format = TextFormat {
                font_id: if code {
                    theme.monospace(12.5)
                } else if strong {
                    theme.proportional(15.0)
                } else {
                    theme.proportional(14.5)
                },
                line_height: Some(if code {
                    theme.size(19.0)
                } else {
                    theme.size(22.0)
                }),
                color: if code {
                    theme.accent
                } else if strong {
                    theme.text
                } else {
                    body_color
                },
                background: if code {
                    theme.raised
                } else {
                    Color32::TRANSPARENT
                },
                ..Default::default()
            };
            if italic && !code {
                format.italics = true;
            }
            out.push(Segment::Text {
                text: buffer.clone(),
                format,
            });
            buffer.clear();
        };

    while i < chars.len() {
        let ch = chars[i];
        if ch == '`' {
            flush(&mut out, &mut buffer, code, strong, italic);
            code = !code;
            i += 1;
            continue;
        }
        // `\( ... \)` and `\[ ... \]` are the other common inline math forms.
        if ch == '\\' && !code && i + 1 < chars.len() && matches!(chars[i + 1], '(' | '[') {
            let display = chars[i + 1] == '[';
            let close = if display { ']' } else { ')' };
            let mut end = None;
            let mut j = i + 2;
            while j + 1 < chars.len() {
                if chars[j] == '\\' && chars[j + 1] == close {
                    end = Some(j);
                    break;
                }
                j += 1;
            }
            if let Some(end) = end {
                let raw: String = chars[i + 2..end].iter().collect();
                if !raw.trim().is_empty() {
                    flush(&mut out, &mut buffer, code, strong, italic);
                    out.push(Segment::Math {
                        latex: raw,
                        display,
                    });
                }
                i = end + 2;
                continue;
            }
        }
        if ch == '$' && !code {
            let display = i + 1 < chars.len() && chars[i + 1] == '$';
            let opener = if display { 2 } else { 1 };
            let mut end = None;
            let mut j = i + opener;
            while j < chars.len() {
                if chars[j] == '$' && (!display || (j + 1 < chars.len() && chars[j + 1] == '$')) {
                    end = Some(j);
                    break;
                }
                j += 1;
            }
            if let Some(end) = end {
                let raw: String = chars[i + opener..end].iter().collect();
                if !raw.trim().is_empty() {
                    flush(&mut out, &mut buffer, code, strong, italic);
                    out.push(Segment::Math {
                        latex: raw,
                        display,
                    });
                }
                i = end + opener;
                continue;
            }
        }
        if ch == '*' && !code && i + 1 < chars.len() && chars[i + 1] == '*' {
            flush(&mut out, &mut buffer, code, strong, italic);
            strong = !strong;
            i += 2;
            continue;
        }
        // A single `*` is emphasis only when it opens on a word and closes
        // after one. Without the whitespace checks, prose like `2 * 3` or
        // `a * b` italicised the rest of the paragraph.
        if ch == '*' && !code && !italic {
            let opens = chars.get(i + 1).is_some_and(|next| !next.is_whitespace());
            if opens && chars[i + 1..].contains(&'*') {
                flush(&mut out, &mut buffer, code, strong, italic);
                italic = true;
                i += 1;
                continue;
            }
        }
        if ch == '*' && !code && italic {
            let closes = i > 0 && !chars[i - 1].is_whitespace();
            if closes {
                flush(&mut out, &mut buffer, code, strong, italic);
                italic = false;
                i += 1;
                continue;
            }
        }
        buffer.push(ch);
        i += 1;
    }
    flush(&mut out, &mut buffer, code, strong, italic);
    out
}

/// Table cells size to their content, so columns stay aligned instead of
/// wrapping to the width of the header row.
fn inline_extend(ui: &mut Ui, text: &str, theme: &Theme) {
    let job = inline_job(text, theme, Some(theme.muted), f32::INFINITY, None);
    ui.add(Label::new(job).wrap_mode(TextWrapMode::Extend));
}

fn inline_job(
    text: &str,
    theme: &Theme,
    override_color: Option<Color32>,
    max_width: f32,
    prefix: Option<(&str, Color32)>,
) -> LayoutJob {
    let body_color = override_color.unwrap_or(theme.text);
    let mut job = LayoutJob::default();
    job.wrap.max_width = max_width;
    if let Some((prefix, color)) = prefix {
        job.append(
            prefix,
            0.0,
            TextFormat {
                font_id: theme.proportional(14.5),
                line_height: Some(theme.size(20.0)),
                color,
                ..Default::default()
            },
        );
    }

    let chars: Vec<char> = text.chars().collect();
    let mut buffer = String::new();
    let mut code = false;
    let mut strong = false;
    let mut italic = false;
    let mut i = 0;

    while i < chars.len() {
        let ch = chars[i];
        if ch == '`' {
            flush(
                &mut job,
                &mut buffer,
                code,
                strong,
                italic,
                theme,
                body_color,
            );
            code = !code;
            i += 1;
            continue;
        }
        if ch == '$' && !code {
            let display = i + 1 < chars.len() && chars[i + 1] == '$';
            let opener = if display { 2 } else { 1 };
            let mut end = None;
            let mut j = i + opener;
            while j < chars.len() {
                if chars[j] == '$' && (!display || (j + 1 < chars.len() && chars[j + 1] == '$')) {
                    end = Some(j);
                    break;
                }
                j += 1;
            }
            if let Some(end) = end {
                let raw: String = chars[i + opener..end].iter().collect();
                if !raw.trim().is_empty() {
                    flush(
                        &mut job,
                        &mut buffer,
                        code,
                        strong,
                        italic,
                        theme,
                        body_color,
                    );
                    let rendered = math_text(&raw);
                    let format = TextFormat {
                        font_id: theme.monospace(12.5),
                        color: theme.accent,
                        background: theme.accent_soft,
                        ..Default::default()
                    };
                    if display {
                        job.append("\n", 0.0, TextFormat::default());
                    }
                    job.append(&rendered, 0.0, format);
                    if display {
                        job.append("\n", 0.0, TextFormat::default());
                    }
                }
                i = end + opener;
                continue;
            }
        }
        if ch == '*' && !code && i + 1 < chars.len() && chars[i + 1] == '*' {
            flush(
                &mut job,
                &mut buffer,
                code,
                strong,
                italic,
                theme,
                body_color,
            );
            strong = !strong;
            i += 2;
            continue;
        }
        if ch == '*' && !code && chars[i + 1..].contains(&'*') && !italic {
            // A single asterisk only starts emphasis when another one closes
            // it, so multiplication like `2*3` survives.
            flush(
                &mut job,
                &mut buffer,
                code,
                strong,
                italic,
                theme,
                body_color,
            );
            italic = true;
            i += 1;
            continue;
        }
        if ch == '*' && !code && italic {
            flush(
                &mut job,
                &mut buffer,
                code,
                strong,
                italic,
                theme,
                body_color,
            );
            italic = false;
            i += 1;
            continue;
        }
        buffer.push(ch);
        i += 1;
    }
    flush(
        &mut job,
        &mut buffer,
        code,
        strong,
        italic,
        theme,
        body_color,
    );
    if job.sections.is_empty() {
        job.append(
            text,
            0.0,
            TextFormat {
                font_id: theme.proportional(14.5),
                line_height: Some(theme.size(20.0)),
                color: body_color,
                ..Default::default()
            },
        );
    }
    job
}

fn flush(
    job: &mut LayoutJob,
    buffer: &mut String,
    code: bool,
    strong: bool,
    italic: bool,
    theme: &Theme,
    body_color: Color32,
) {
    if buffer.is_empty() {
        return;
    }
    let mut format = TextFormat {
        font_id: if code {
            theme.monospace(12.5)
        } else if strong {
            theme.proportional(15.0)
        } else {
            theme.proportional(14.5)
        },
        line_height: Some(if code {
            theme.size(19.0)
        } else {
            theme.size(20.0)
        }),
        color: if code {
            theme.accent
        } else if strong {
            theme.text
        } else {
            body_color
        },
        background: if code {
            theme.raised
        } else {
            Color32::TRANSPARENT
        },
        ..Default::default()
    };
    if italic && !code {
        format.italics = true;
    }
    job.append(buffer, 0.0, format);
    buffer.clear();
}

/// Rows arrive pre-split from the parse cache, so a repaint reuses the cell
/// split instead of re-scanning every line of the table.
fn table(ui: &mut Ui, rows: &[Vec<String>], theme: &Theme, id: usize, salt: u64) {
    if rows.is_empty() {
        return;
    }
    // A table is the one place a long line may scroll sideways instead of
    // wrapping into a one-word-wide column.
    egui::ScrollArea::horizontal()
        .id_salt(("eix-md-table-scroll", salt, id))
        .show(ui, |ui| {
            egui::Frame::new()
                .fill(theme.card)
                .stroke(Stroke::new(1.0_f32, theme.border))
                .corner_radius(9)
                .inner_margin(egui::Margin::symmetric(10, 7))
                .show(ui, |ui| {
                    egui::Grid::new(("eix-md-table", salt, id))
                        .striped(true)
                        .spacing([16.0, 5.0])
                        .show(ui, |ui| {
                            let mut header = true;
                            for cells in rows {
                                if cells.iter().all(|cell| is_table_separator(cell)) {
                                    header = false;
                                    continue;
                                }
                                for cell in cells {
                                    if header {
                                        ui.add(
                                            Label::new(
                                                RichText::new(cell)
                                                    .size(theme.size(12.5))
                                                    .strong()
                                                    .color(theme.text),
                                            )
                                            .wrap_mode(TextWrapMode::Extend),
                                        );
                                    } else {
                                        inline_extend(ui, cell, theme);
                                    }
                                }
                                ui.end_row();
                                header = false;
                            }
                        });
                });
        });
    ui.add_space(2.0);
}

fn table_cells(line: &str) -> Vec<String> {
    let trimmed = line.trim().trim_matches('|');
    trimmed
        .split('|')
        .map(|cell| cell.trim().to_string())
        .collect()
}

fn is_table_separator(cell: &str) -> bool {
    let cell = cell.trim();
    !cell.is_empty()
        && cell.chars().all(|ch| ch == '-' || ch == ':' || ch == ' ')
        && cell.contains('-')
}

fn code_block(ui: &mut Ui, code: &str, language: &str, theme: &Theme) {
    if language.eq_ignore_ascii_case("mermaid") {
        match crate::mermaid::try_render(ui, code, theme) {
            crate::mermaid::Outcome::Rendered => return,
            crate::mermaid::Outcome::Unavailable(err) => {
                draw_code(ui, code, language, theme, Some(&err));
                return;
            }
            crate::mermaid::Outcome::NotMermaid => {}
        }
    }
    draw_code(ui, code, language, theme, None);
}

fn draw_code(ui: &mut Ui, code: &str, language: &str, theme: &Theme, note: Option<&str>) {
    let code = code.trim_end_matches('\n');
    egui::Frame::new()
        .fill(theme.code_bg)
        .stroke(Stroke::new(1.0_f32, theme.border))
        .corner_radius(egui::CornerRadius::same(10))
        .inner_margin(egui::Margin::symmetric(12, 9))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("●")
                        .size(theme.size(6.0))
                        .color(theme.accent.gamma_multiply(0.75)),
                );
                ui.label(
                    RichText::new(if language.is_empty() {
                        "code"
                    } else {
                        language
                    })
                    .monospace()
                    .size(theme.size(10.0))
                    .color(theme.muted),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add(
                            egui::Button::new(
                                RichText::new("copy").size(theme.size(9.5)).color(theme.dim),
                            )
                            .frame(false),
                        )
                        .on_hover_text("copy this block")
                        .clicked()
                    {
                        ui.ctx().copy_text(code.to_string());
                    }
                });
            });
            let rule_y = ui.cursor().top() - 2.0;
            ui.painter().hline(
                ui.min_rect().x_range(),
                rule_y,
                Stroke::new(1.0_f32, theme.border.gamma_multiply(0.6)),
            );
            ui.add_space(4.0);
            if let Some(note) = note {
                ui.add(
                    Label::new(
                        RichText::new(format!("mermaid unavailable · {note}"))
                            .size(theme.size(10.0))
                            .color(theme.warning),
                    )
                    .wrap(),
                );
            }
            let mut job = crate::syntax::code_job(
                code,
                language,
                matches!(theme.mode, crate::theme::Mode::Dark),
                ui.available_width(),
            );
            for section in &mut job.sections {
                section.format.font_id.size = theme.size(12.0);
                section.format.line_height = Some(theme.size(19.0));
            }
            ui.add(Label::new(job).wrap());
        });
    ui.add_space(6.0);
}

/// Replace math delimiters with the compact Unicode approximation. Used where
/// inline images would upset the surrounding layout, such as headings and table
/// cells.
pub fn math_plain(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '$' {
            let display = i + 1 < chars.len() && chars[i + 1] == '$';
            let opener = if display { 2 } else { 1 };
            let mut end = None;
            let mut j = i + opener;
            while j < chars.len() {
                if chars[j] == '$' && (!display || (j + 1 < chars.len() && chars[j + 1] == '$')) {
                    end = Some(j);
                    break;
                }
                j += 1;
            }
            if let Some(end) = end {
                out.push_str(&math_text(
                    &chars[i + opener..end].iter().collect::<String>(),
                ));
                i = end + opener;
                continue;
            }
        }
        if chars[i] == '\\' && i + 1 < chars.len() && matches!(chars[i + 1], '(' | '[') {
            let close = if chars[i + 1] == '[' { ']' } else { ')' };
            let mut end = None;
            let mut j = i + 2;
            while j + 1 < chars.len() {
                if chars[j] == '\\' && chars[j + 1] == close {
                    end = Some(j);
                    break;
                }
                j += 1;
            }
            if let Some(end) = end {
                out.push_str(&math_text(&chars[i + 2..end].iter().collect::<String>()));
                i = end + 2;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

/// Render one inline LaTeX fragment as readable Unicode.
///
/// This is not a TeX engine. It covers the commands agent replies actually
/// emit: symbols, fractions, roots, scripts, font wrappers and accents. The
/// format is compact so prose keeps its normal line height.
pub fn math_text(raw: &str) -> String {
    let chars: Vec<char> = raw.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        match ch {
            '\\' => {
                if i + 1 < chars.len() && chars[i + 1] == '\\' {
                    out.push('\n');
                    i += 2;
                    continue;
                }
                if i + 1 < chars.len() && !chars[i + 1].is_ascii_alphabetic() {
                    // Escaped punctuation such as `\{`, `\,`.
                    let escaped = chars[i + 1];
                    match escaped {
                        ',' | ';' | ':' | ' ' | '!' => out.push(' '),
                        other => out.push(other),
                    }
                    i += 2;
                    continue;
                }
                i += 1;
                let name_start = i;
                while i < chars.len() && chars[i].is_ascii_alphabetic() {
                    i += 1;
                }
                let name: String = chars[name_start..i].iter().collect();
                match name.as_str() {
                    "frac" | "tfrac" | "dfrac" => {
                        let numerator = read_argument(&chars, &mut i);
                        let denominator = read_argument(&chars, &mut i);
                        out.push_str(&format!(
                            "({})/({})",
                            math_text(&numerator),
                            math_text(&denominator)
                        ));
                    }
                    "sqrt" => {
                        // An optional root index is rare; drop `[n]` but keep
                        // the body readable.
                        skip_bracket(&chars, &mut i);
                        let body = read_argument(&chars, &mut i);
                        out.push_str(&format!("√({})", math_text(&body)));
                    }
                    "text" | "mathrm" | "operatorname" | "mathbf" | "mathit" | "mathsf"
                    | "mathcal" | "boldsymbol" => {
                        let body = read_argument(&chars, &mut i);
                        out.push_str(&math_text(&body));
                    }
                    "mathbb" => {
                        let body = read_argument(&chars, &mut i);
                        for letter in body.chars() {
                            out.push(match letter {
                                'R' => 'ℝ',
                                'C' => 'ℂ',
                                'N' => 'ℕ',
                                'Z' => 'ℤ',
                                'Q' => 'ℚ',
                                'P' => 'ℙ',
                                'H' => 'ℍ',
                                other => other,
                            });
                        }
                    }
                    "vec" | "bar" | "hat" | "tilde" | "dot" | "overline" => {
                        let body = read_argument(&chars, &mut i);
                        let base = math_text(&body);
                        let combining = match name.as_str() {
                            "vec" => '\u{20d7}',
                            "hat" => '\u{0302}',
                            "tilde" => '\u{0303}',
                            "dot" => '\u{0307}',
                            _ => '\u{0304}',
                        };
                        out.push_str(&base);
                        out.push(combining);
                    }
                    "left" | "right" | "big" | "Big" | "bigg" | "Bigg" | "bigl" | "bigr"
                    | "Bigl" | "Bigr" | "limits" | "nolimits" => {}
                    "" => {}
                    _ => match math_symbol(&name) {
                        Some(symbol) => out.push_str(symbol),
                        None => out.push_str(&name),
                    },
                }
            }
            '^' | '_' => {
                let superscript = ch == '^';
                i += 1;
                let body = read_argument(&chars, &mut i);
                match script(&body, superscript) {
                    Some(mapped) => out.push_str(&mapped),
                    None => {
                        out.push(if superscript { '^' } else { '_' });
                        out.push('(');
                        out.push_str(&math_text(&body));
                        out.push(')');
                    }
                }
            }
            '{' | '}' => {
                i += 1;
            }
            '&' => {
                out.push(' ');
                i += 1;
            }
            ch if ch.is_whitespace() => {
                if !out.is_empty() && !out.ends_with(' ') {
                    out.push(' ');
                }
                i += 1;
            }
            ch => {
                out.push(ch);
                i += 1;
            }
        }
    }
    out.trim().to_string()
}

fn read_argument(chars: &[char], i: &mut usize) -> String {
    while *i < chars.len() && chars[*i].is_whitespace() {
        *i += 1;
    }
    if *i >= chars.len() {
        return String::new();
    }
    if chars[*i] == '\\' {
        // A command used as an argument, such as `^\infty`.
        let start = *i;
        *i += 1;
        while *i < chars.len() && chars[*i].is_ascii_alphabetic() {
            *i += 1;
        }
        return chars[start..*i].iter().collect();
    }
    if chars[*i] != '{' {
        let value = chars[*i].to_string();
        *i += 1;
        return value;
    }
    *i += 1;
    let start = *i;
    let mut depth = 1;
    while *i < chars.len() {
        match chars[*i] {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    let value = chars[start..*i].iter().collect();
                    *i += 1;
                    return value;
                }
            }
            _ => {}
        }
        *i += 1;
    }
    chars[start..].iter().collect()
}

fn skip_bracket(chars: &[char], i: &mut usize) {
    while *i < chars.len() && chars[*i].is_whitespace() {
        *i += 1;
    }
    if *i < chars.len() && chars[*i] == '[' {
        while *i < chars.len() && chars[*i] != ']' {
            *i += 1;
        }
        if *i < chars.len() {
            *i += 1;
        }
    }
}

fn script(body: &str, superscript: bool) -> Option<String> {
    let mut mapped = String::new();
    for ch in body.chars() {
        mapped.push(if superscript {
            match ch {
                '0' => '⁰',
                '1' => '¹',
                '2' => '²',
                '3' => '³',
                '4' => '⁴',
                '5' => '⁵',
                '6' => '⁶',
                '7' => '⁷',
                '8' => '⁸',
                '9' => '⁹',
                '+' => '⁺',
                '-' | '−' => '⁻',
                '=' => '⁼',
                '(' => '⁽',
                ')' => '⁾',
                'n' => 'ⁿ',
                'i' => 'ⁱ',
                _ => return None,
            }
        } else {
            match ch {
                '0' => '₀',
                '1' => '₁',
                '2' => '₂',
                '3' => '₃',
                '4' => '₄',
                '5' => '₅',
                '6' => '₆',
                '7' => '₇',
                '8' => '₈',
                '9' => '₉',
                '+' => '₊',
                '-' | '−' => '₋',
                '=' => '₌',
                '(' => '₍',
                ')' => '₎',
                'a' => 'ₐ',
                'e' => 'ₑ',
                'i' => 'ᵢ',
                'j' => 'ⱼ',
                'k' => 'ₖ',
                'm' => 'ₘ',
                'n' => 'ₙ',
                'o' => 'ₒ',
                'r' => 'ᵣ',
                's' => 'ₛ',
                't' => 'ₜ',
                'u' => 'ᵤ',
                'v' => 'ᵥ',
                'x' => 'ₓ',
                _ => return None,
            }
        });
    }
    Some(mapped)
}

fn math_symbol(name: &str) -> Option<&'static str> {
    Some(match name {
        "alpha" => "α",
        "beta" => "β",
        "gamma" => "γ",
        "delta" => "δ",
        "epsilon" => "ε",
        "varepsilon" => "ε",
        "zeta" => "ζ",
        "eta" => "η",
        "theta" => "θ",
        "vartheta" => "ϑ",
        "iota" => "ι",
        "kappa" => "κ",
        "lambda" => "λ",
        "mu" => "μ",
        "nu" => "ν",
        "xi" => "ξ",
        "omicron" => "ο",
        "pi" => "π",
        "rho" => "ρ",
        "varrho" => "ϱ",
        "sigma" => "σ",
        "varsigma" => "ς",
        "tau" => "τ",
        "upsilon" => "υ",
        "phi" => "φ",
        "varphi" => "φ",
        "chi" => "χ",
        "psi" => "ψ",
        "omega" => "ω",
        "Gamma" => "Γ",
        "Delta" => "Δ",
        "Theta" => "Θ",
        "Lambda" => "Λ",
        "Xi" => "Ξ",
        "Pi" => "Π",
        "Sigma" => "Σ",
        "Upsilon" => "Υ",
        "Phi" => "Φ",
        "Psi" => "Ψ",
        "Omega" => "Ω",
        "sum" => "∑",
        "prod" => "∏",
        "coprod" => "∐",
        "int" => "∫",
        "iint" => "∬",
        "oint" => "∮",
        "infty" => "∞",
        "partial" => "∂",
        "nabla" => "∇",
        "cdot" => "·",
        "times" => "×",
        "div" => "÷",
        "pm" => "±",
        "mp" => "∓",
        "le" | "leq" => "≤",
        "ge" | "geq" => "≥",
        "ne" | "neq" => "≠",
        "approx" => "≈",
        "equiv" => "≡",
        "sim" => "∼",
        "propto" => "∝",
        "to" | "rightarrow" => "→",
        "leftarrow" => "←",
        "leftrightarrow" => "↔",
        "Rightarrow" | "implies" => "⇒",
        "Leftarrow" => "⇐",
        "Leftrightarrow" | "iff" => "⇔",
        "mapsto" => "↦",
        "in" => "∈",
        "notin" => "∉",
        "ni" => "∋",
        "subset" => "⊂",
        "supset" => "⊃",
        "subseteq" => "⊆",
        "supseteq" => "⊇",
        "cup" => "∪",
        "cap" => "∩",
        "emptyset" | "varnothing" => "∅",
        "forall" => "∀",
        "exists" => "∃",
        "neg" | "lnot" => "¬",
        "land" | "wedge" => "∧",
        "lor" | "vee" => "∨",
        "oplus" => "⊕",
        "otimes" => "⊗",
        "ell" => "ℓ",
        "hbar" => "ℏ",
        "Re" => "ℜ",
        "Im" => "ℑ",
        "aleph" => "ℵ",
        "cdots" | "dots" | "ldots" => "…",
        "prime" => "′",
        "degree" => "°",
        "angle" => "∠",
        "perp" => "⊥",
        "parallel" => "∥",
        "circ" => "∘",
        "star" => "⋆",
        "bullet" => "•",
        "setminus" => "∖",
        "langle" => "⟨",
        "rangle" => "⟩",
        "lceil" => "⌈",
        "rceil" => "⌉",
        "lfloor" => "⌊",
        "rfloor" => "⌋",
        "quad" | "qquad" => " ",
        "log" | "ln" | "sin" | "cos" | "tan" | "max" | "min" | "lim" | "sup" | "inf" | "det"
        | "exp" | "arg" | "dim" | "ker" | "deg" | "gcd" | "hom" | "Pr" => {
            return Some(match name {
                "log" => "log",
                "ln" => "ln",
                "sin" => "sin",
                "cos" => "cos",
                "tan" => "tan",
                "max" => "max",
                "min" => "min",
                "lim" => "lim",
                "sup" => "sup",
                "inf" => "inf",
                "det" => "det",
                "exp" => "exp",
                "arg" => "arg",
                "dim" => "dim",
                "ker" => "ker",
                "deg" => "deg",
                "gcd" => "gcd",
                "hom" => "hom",
                _ => "Pr",
            });
        }
        _ => return None,
    })
}

/// Tool output keeps its original whitespace and never interprets Markdown.
pub fn plain(ui: &mut Ui, text: &str, theme: &Theme, color: Color32) {
    egui::Frame::new()
        .fill(theme.code_bg)
        .stroke(Stroke::new(1.0_f32, theme.border))
        .corner_radius(egui::CornerRadius::same(6))
        .inner_margin(egui::Margin::same(8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.add(
                Label::new(
                    RichText::new(text)
                        .monospace()
                        .size(theme.size(12.0))
                        .color(color),
                )
                .wrap(),
            );
        });
}

#[cfg(test)]
mod tests {
    use super::{cache_stats, math_text, parsed, reset_caches, segments, Block, Lru, Segment};

    #[test]
    fn the_lru_keeps_recent_entries_and_evicts_the_oldest() {
        let mut lru: Lru<u8, u8> = Lru::new(2);
        lru.insert(1, 10);
        lru.insert(2, 20);
        assert_eq!(lru.get(&1), Some(10));
        lru.insert(3, 30);
        assert_eq!(lru.get(&2), None, "the untouched entry is evicted");
        assert_eq!(lru.get(&1), Some(10));
        assert_eq!(lru.get(&3), Some(30));
    }

    /// Repaint with the same message: the second pass must reuse the parse.
    #[test]
    fn identical_input_hits_the_parse_cache() {
        reset_caches();
        let theme = crate::theme::Theme::dark();
        let text = "# Title\n\nprose with *emphasis*\n\n```rust\nfn main() {}\n```\n";

        let first = parsed(text, &theme, 640.0, 7);
        let (hits, misses, _, _) = cache_stats();
        assert_eq!((hits, misses), (0, 1), "first pass must parse");

        let second = parsed(text, &theme, 640.0, 7);
        let (hits, misses, _, _) = cache_stats();
        assert_eq!((hits, misses), (1, 1), "second pass must hit");
        assert_eq!(first, second, "a hit must render the same blocks");
        assert!(matches!(first.as_slice()[..], [Block::Line(_), ..]));
    }

    #[test]
    fn text_change_misses_the_parse_cache() {
        reset_caches();
        let theme = crate::theme::Theme::dark();
        let a = parsed("alpha", &theme, 640.0, 7);
        let b = parsed("beta", &theme, 640.0, 7);
        let (hits, misses, _, _) = cache_stats();
        assert_eq!((hits, misses), (0, 2), "different text is a new entry");
        assert_ne!(a, b);
    }

    #[test]
    fn theme_change_misses_the_parse_cache() {
        reset_caches();
        let dark = crate::theme::Theme::dark();
        let light = crate::theme::Theme::light();
        let _ = parsed("alpha", &dark, 640.0, 7);
        let _ = parsed("alpha", &light, 640.0, 7);
        let (hits, misses, _, _) = cache_stats();
        assert_eq!((hits, misses), (0, 2), "a palette switch must not reuse");
    }

    #[test]
    fn width_change_misses_the_parse_cache() {
        reset_caches();
        let theme = crate::theme::Theme::dark();
        let _ = parsed("alpha", &theme, 640.0, 7);
        let _ = parsed("alpha", &theme, 641.0, 7);
        let (hits, misses, _, _) = cache_stats();
        assert_eq!((hits, misses), (0, 2), "re-wrapped text must be reparsed");
    }

    #[test]
    fn inline_segments_are_cached_per_text() {
        reset_caches();
        let theme = crate::theme::Theme::dark();
        let first = super::segments_cached("one `two` three", &theme, theme.text);
        let second = super::segments_cached("one `two` three", &theme, theme.text);
        let (_, _, hits, misses) = cache_stats();
        assert_eq!((hits, misses), (1, 1));
        assert_eq!(first, second);
    }

    #[test]
    fn single_stars_in_prose_do_not_italicise() {
        let theme = crate::theme::Theme::dark();
        let rendered = |text: &str| {
            let mut italic = false;
            let mut body = String::new();
            for segment in segments(text, &theme, theme.text) {
                if let Segment::Text { text, format } = segment {
                    if format.italics {
                        italic = true;
                    }
                    body.push_str(&text);
                }
            }
            (body, italic)
        };
        let (body, italic) = rendered("3 * 4 = 12");
        assert_eq!(body, "3 * 4 = 12");
        assert!(!italic);

        let (body, _) = rendered("this is *very* important");
        assert_eq!(body, "this is very important");
    }

    #[test]
    fn math_fragments_become_readable() {
        assert_eq!(math_text(r"\frac{1}{2}"), "(1)/(2)");
        assert_eq!(math_text(r"\tfrac12"), "(1)/(2)");
        assert_eq!(math_text(r"3\times10^{12}"), "3×10¹²");
        assert_eq!(math_text(r"\mathrm{Re}(s)>1"), "Re(s)>1");
        assert_eq!(math_text(r"\sum_{n=1}^{\infty}"), "∑ₙ₌₁^(∞)");
        assert_eq!(math_text(r"\sqrt{x}"), "√(x)");
        assert_eq!(math_text(r"\zeta"), "ζ");
    }
}
