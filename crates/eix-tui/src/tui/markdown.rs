//! Small Markdown renderer for the transcript.
//!
//! Messages are Markdown, so the transcript renders them into styled
//! `ratatui` lines instead of showing raw `**`, backticks and `[](...)`. The
//! renderer deliberately stays terminal-friendly: links show their target,
//! local images become thumbnails when the terminal speaks Kitty, Sixel or
//! iTerm2 (and a labelled placeholder otherwise). Math uses a real LaTeX
//! image when a graphics protocol is available: display math on its own
//! block, inline math scaled to a single text row. When no image can be
//! drawn, display math falls back to the character-grid layout and inline
//! math to a compact one-line form; with math turned off both stay as the
//! literal TeX the message contained.
//!
//! It intentionally only covers the constructs that make a chat transcript
//! readable: headings, emphasis, inline/fenced code, lists, quotes, rules,
//! links, images, tables, task lists and inline/display math.

use super::glyphs;
use std::path::{Path, PathBuf};

use pulldown_cmark::{Alignment, CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

use super::app::wrap_text;
use super::math;
use super::math_image;
use super::math_image_shared::ImageSource;
use super::syntax::{light_background, CodeHighlighter};
use super::theme::{self, Theme};

// Semantic fallbacks, defined once in `theme.rs` so this file cannot drift from
// the palette the rest of the UI uses. A configured palette still wins through
// `theme.color(..)` at every call site below.
const MUTED: Color = theme::Slot::TextMuted.fallback();
/// Transparent palettes have no accent hue; follow the terminal foreground.
const ACCENT: Color = theme::Slot::PromptAccent.fallback();
const SUCCESS: Color = theme::Slot::Success.fallback();
/// Inline code keeps its own slot: a bar blue that reads on a light page and a
/// lifted variant for dark/transparent pages; neither paints a fill.
const INLINE_CODE_LIGHT: Color = theme::Slot::InlineCodeLight.fallback();
const INLINE_CODE_DARK: Color = theme::Slot::InlineCodeDark.fallback();

/// Render a transcript message. Lines are indented by two cells, matching the
/// transcript's left gutter.
#[cfg(test)]
pub fn render(text: &str, width: usize, theme: Theme) -> Vec<Line<'static>> {
    render_with_indent(text, width, theme, "  ")
}

#[cfg(test)]
pub(crate) fn render_with_indent(
    text: &str,
    width: usize,
    theme: Theme,
    indent: &str,
) -> Vec<Line<'static>> {
    render_with_indent_detailed(text, width, theme, indent, false, None).lines
}

/// Rendered Markdown plus the metadata the transcript needs beyond the text:
/// display-math image placements and, for every rendered math line, the LaTeX
/// source to copy instead of the character approximation.
pub(crate) struct Rendered {
    pub lines: Vec<Line<'static>>,
    pub images: Vec<math_image::Placement>,
    /// Display math that needed a background render when the layout was built.
    pub pending: Vec<math_image::Pending>,
    /// `(line index, LaTeX source)`.
    pub sources: Vec<(usize, String)>,
    /// Clickable link ranges, already mapped to final wrapped lines.
    pub links: Vec<LinkSpan>,
    /// Copy buttons on code-block headers, with the source they copy.
    pub copies: Vec<CopySpan>,
}

/// A link's visible cells on one rendered line. A link that wraps produces
/// one span per line so the click handler only needs a line lookup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LinkSpan {
    pub line: usize,
    pub start: usize,
    pub end: usize,
    pub url: String,
}

/// The copy button on a code block's header line. `content` is the fenced
/// source exactly as parsed, so a click copies the code rather than the
/// highlighted (and possibly wrapped) rows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CopySpan {
    pub line: usize,
    pub start: usize,
    pub end: usize,
    pub content: String,
}

/// `images` is false for callers that discard the metadata (for example the
/// user-message bubble), so they keep the ASCII renderer instead of reserving
/// blank lines for an image nobody draws.
pub(crate) fn render_with_indent_detailed(
    text: &str,
    width: usize,
    theme: Theme,
    indent: &str,
    images: bool,
    base: Option<&Path>,
) -> Rendered {
    render_with_indent_options(text, width, theme, indent, images, true, base)
}

/// Render for a read-only preview. Copy buttons would be drawn but cannot be
/// clicked there, so leave them out instead of showing a dead affordance.
pub(crate) fn render_preview(
    text: &str,
    width: usize,
    theme: Theme,
    indent: &str,
    images: bool,
    base: Option<&Path>,
) -> Rendered {
    render_with_indent_options(text, width, theme, indent, images, false, base)
}

fn render_with_indent_options(
    text: &str,
    width: usize,
    theme: Theme,
    indent: &str,
    images: bool,
    copy_buttons: bool,
    base: Option<&Path>,
) -> Rendered {
    let mut renderer = Renderer::new(width, theme, indent, images, copy_buttons, base);
    renderer.run(text);
    renderer.finish()
}

/// Render with math forced to literal TeX, matching `/math off`.
#[cfg(test)]
fn render_raw(text: &str, width: usize, theme: Theme) -> Vec<Line<'static>> {
    let mut renderer = Renderer::new(width, theme, "  ", true, true, None);
    renderer.raw = true;
    renderer.run(text);
    renderer.finish().lines
}

struct Renderer {
    width: usize,
    theme: Theme,
    indent: String,
    images: bool,
    /// Draw a copy button on each code-block header. Off for previews that
    /// have no click handling.
    copy_buttons: bool,
    /// Keep formulas as literal TeX instead of an image or the 2D grid.
    raw: bool,
    /// Session cwd for relative image paths.
    base: Option<PathBuf>,
    lines: Vec<Line<'static>>,
    placements: Vec<math_image::Placement>,
    pending: Vec<math_image::Pending>,
    sources: Vec<(usize, String)>,
    inline: Vec<Span<'static>>,
    /// Inline math images in source order. `flush` resolves each marker in the
    /// wrapped lines to its final line and column.
    inline_slots: Vec<math_image::MathImage>,
    style: Style,
    style_stack: Vec<Style>,
    quote: usize,
    /// Nesting depth of definition lists, indented like list content.
    deflist: usize,
    /// The current definition-list row is a definition body, so it gets a `: `
    /// marker and continuation lines align under it.
    definition: bool,
    /// A GitHub alert label is sitting in `inline` and has not been flushed
    /// yet. The first paragraph of the quote must not flush it into a line of
    /// its own, or the label would sit above its own text.
    alert_label: bool,
    lists: Vec<ListState>,
    items: Vec<ItemState>,
    heading: Option<HeadingLevel>,
    code: Option<CodeState>,
    /// The stream ended inside a `mermaid` fence, so the pending block is not a
    /// finished diagram and must stay source.
    truncated_mermaid: bool,
    table: Option<TableState>,
    cell: Option<Cell>,
    caps: Vec<Capture>,
    /// Destinations of clickable links, in the order their start markers were
    /// emitted into `inline`. `finish` consumes them while stripping markers.
    link_dests: Vec<String>,
    /// Copy buttons and their code sources.
    copies: Vec<CopySpan>,
}

struct ListState {
    ordered: Option<u64>,
    next: u64,
}

struct ItemState {
    indent: usize,
    marker: String,
    first: bool,
}

/// Zero-width prefix that makes an inline-image span atomic while wrapping.
const INLINE_IMAGE_MARK: char = '\u{200B}';
/// Zero-width delimiters around clickable link text. They survive wrapping
/// with their label, so `finish` can map each link to final line columns.
const LINK_START: char = '\u{200C}';
const LINK_END: char = '\u{200D}';

struct CodeState {
    buffer: String,
    /// Un-highlighted source, accumulated so the copy button copies the fence
    /// exactly as the message contained it.
    source: String,
    highlighter: Option<CodeHighlighter>,
    /// A `mermaid` fence can become an image once its closing fence arrives.
    mermaid: bool,
    /// Line index of the `─── mermaid` header, dropped when the image renders.
    header_line: Option<usize>,
}

struct TableState {
    alignments: Vec<Alignment>,
    rows: Vec<Vec<Cell>>,
    header_rows: usize,
}

/// A table cell before column widths are known. Math stays as segments so the
/// table can try to paint an inline image once it knows how much room a column
/// has; otherwise the literal `$...$` source is shown.
#[derive(Default)]
struct Cell {
    pieces: Vec<CellPiece>,
}

enum CellPiece {
    Text(String),
    Math { source: String, display: bool },
}

impl Cell {
    fn push_text(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        match self.pieces.last_mut() {
            Some(CellPiece::Text(existing)) => existing.push_str(text),
            _ => self.pieces.push(CellPiece::Text(text.to_string())),
        }
    }

    fn push_math(&mut self, source: &str, display: bool) {
        self.pieces.push(CellPiece::Math {
            source: source.to_string(),
            display,
        });
    }
}

struct Capture {
    dest: String,
    label: String,
    /// Length of `inline` before the image/link opened, so an image that is
    /// rendered as a block can remove its placeholder text again.
    inline_start: usize,
    /// The link/image lives inside a table cell, so its text has already been
    /// appended to the cell buffer instead of the inline span list.
    in_cell: bool,
}

impl Renderer {
    fn new(
        width: usize,
        theme: Theme,
        indent: &str,
        images: bool,
        copy_buttons: bool,
        base: Option<&Path>,
    ) -> Self {
        let mut renderer = Self {
            width: width.max(1),
            theme,
            indent: indent.to_string(),
            images,
            copy_buttons,
            raw: math_image::raw_source(),
            base: base.map(PathBuf::from),
            lines: Vec::new(),
            placements: Vec::new(),
            pending: Vec::new(),
            sources: Vec::new(),
            inline: Vec::new(),
            inline_slots: Vec::new(),
            style: Style::default(),
            style_stack: Vec::new(),
            quote: 0,
            deflist: 0,
            definition: false,
            alert_label: false,
            lists: Vec::new(),
            items: Vec::new(),
            heading: None,
            code: None,
            truncated_mermaid: false,
            table: None,
            cell: None,
            caps: Vec::new(),
            link_dests: Vec::new(),
            copies: Vec::new(),
        };
        renderer.style = renderer.base_style();
        renderer
    }

    fn run(&mut self, text: &str) {
        let normalized = normalize_tex_delimiters(text);
        let text = normalized.as_ref();
        let options = Options::ENABLE_TABLES
            | Options::ENABLE_STRIKETHROUGH
            | Options::ENABLE_TASKLISTS
            | Options::ENABLE_MATH
            | Options::ENABLE_FOOTNOTES
            // GitHub alerts (`> [!NOTE]`) only carry their kind with this flag.
            | Options::ENABLE_GFM
            | Options::ENABLE_DEFINITION_LIST
            // Keeps `{#id}` out of the heading text, where it would read as prose.
            | Options::ENABLE_HEADING_ATTRIBUTES;
        // A stream can stop in the middle of a fence. pulldown-cmark still
        // closes the block at end of input, so mark a trailing unclosed
        // `mermaid` fence: rendering half a diagram would spawn `mmdc` on every
        // streamed frame and flicker between an image and its source.
        self.truncated_mermaid = false;
        // Stream the events instead of collecting them into a Vec: this runs on
        // every frame while a message grows, so a per-frame allocation the size
        // of the message is pure overhead.
        let mut events = Parser::new_ext(text, options).peekable();
        let mut truncates_mermaid = trailing_open_fence(text).as_deref() == Some("mermaid");
        while let Some(event) = events.next() {
            let last = events.peek().is_none();
            if last
                && std::mem::take(&mut truncates_mermaid)
                && matches!(event, Event::End(TagEnd::CodeBlock))
            {
                self.truncated_mermaid = true;
            }
            self.event(event);
        }
    }

    fn event(&mut self, event: Event<'_>) {
        match event {
            Event::Start(tag) => self.start(tag),
            Event::End(tag) => self.end(tag),
            Event::Text(text) => self.text(&text),
            Event::Code(text) => {
                let style = Style::default().fg(inline_code(self.theme));
                self.append_styled(&text, style);
                self.capture(&text);
            }
            Event::InlineMath(text) => {
                self.inline_math(&text);
                self.capture(&text);
            }
            Event::DisplayMath(text) => self.display_math(&text),
            Event::Html(text) | Event::InlineHtml(text) => {
                self.append_styled(&text, dim(self.theme));
            }
            Event::FootnoteReference(label) => {
                self.append_styled(&format!("[^{label}]"), dim(self.theme));
            }
            Event::SoftBreak => self.append_styled(" ", self.style),
            Event::HardBreak => self.append_styled("\n", self.style),
            Event::Rule => self.rule(),
            Event::TaskListMarker(checked) => {
                let text = if checked { "[x] " } else { "[ ] " };
                self.append_styled(text, Style::default().fg(accent(self.theme)));
            }
        }
    }

    fn start(&mut self, tag: Tag<'_>) {
        match tag {
            Tag::Paragraph => {
                // An alert label is already in `inline` waiting for this
                // paragraph; flushing here would strand it on its own line.
                if self.alert_label {
                    self.alert_label = false;
                } else {
                    self.flush();
                    self.begin_block();
                }
                self.reset_style();
            }
            Tag::Heading { level, .. } => {
                self.flush();
                self.begin_block();
                self.heading = Some(level);
                self.reset_style();
            }
            Tag::BlockQuote(kind) => {
                self.flush();
                self.begin_block();
                self.quote += 1;
                if let Some(kind) = kind {
                    let label = match kind {
                        pulldown_cmark::BlockQuoteKind::Note => "note",
                        pulldown_cmark::BlockQuoteKind::Tip => "tip",
                        pulldown_cmark::BlockQuoteKind::Important => "important",
                        pulldown_cmark::BlockQuoteKind::Warning => "warning",
                        pulldown_cmark::BlockQuoteKind::Caution => "caution",
                    };
                    self.inline.push(Span::styled(
                        format!("[{label}] "),
                        Style::default()
                            .fg(accent(self.theme))
                            .add_modifier(Modifier::BOLD),
                    ));
                    self.alert_label = true;
                }
                self.reset_style();
            }
            Tag::CodeBlock(kind) => {
                self.flush();
                self.begin_block();
                let (lang, fenced) = match kind {
                    CodeBlockKind::Fenced(lang) => (lang.trim().to_string(), true),
                    CodeBlockKind::Indented => (String::new(), false),
                };
                // Every fenced block gets a header so it always has a place for
                // the copy button; an unlabelled fence is titled `text`.
                let header_line = fenced.then(|| {
                    let label = if lang.is_empty() { "text" } else { &lang };
                    let line = self.lines.len();
                    self.push_line(self.code_header(label));
                    line
                });
                let highlighter = (!lang.is_empty())
                    .then(|| CodeHighlighter::for_language(&lang, self.theme))
                    .flatten();
                self.code = Some(CodeState {
                    buffer: String::new(),
                    source: String::new(),
                    highlighter,
                    mermaid: lang.eq_ignore_ascii_case("mermaid"),
                    header_line,
                });
            }
            Tag::HtmlBlock => {
                self.flush();
                self.begin_block();
                self.reset_style();
            }
            Tag::List(start) => {
                self.flush();
                if self.items.is_empty() {
                    self.ensure_blank();
                }
                self.lists.push(ListState {
                    ordered: start,
                    next: start.unwrap_or(1),
                });
            }
            Tag::Item => {
                self.flush();
                let depth = self.lists.len().saturating_sub(1);
                let marker = match self.lists.last_mut() {
                    Some(list) if list.ordered.is_some() => {
                        let number = list.next;
                        list.next += 1;
                        format!("{number}. ")
                    }
                    _ => format!("{} ", glyphs::current().bullet),
                };
                self.items.push(ItemState {
                    indent: depth * 2,
                    marker,
                    first: true,
                });
            }
            Tag::FootnoteDefinition(label) => {
                self.flush();
                self.begin_block();
                self.inline.push(Span::styled(
                    format!("[^{label}]: "),
                    dim(self.theme).add_modifier(Modifier::BOLD),
                ));
                self.reset_style();
            }
            Tag::DefinitionList => {
                self.flush();
                if self.deflist == 0 {
                    self.begin_block();
                }
                self.deflist += 1;
                self.definition = false;
            }
            Tag::DefinitionListTitle => {
                self.flush();
                // The first title follows the list's opening blank; later
                // titles start a new term after the previous definition.
                if self.definition {
                    self.ensure_blank();
                }
                self.definition = false;
                self.reset_style();
                self.style = self.style.add_modifier(Modifier::BOLD);
            }
            Tag::DefinitionListDefinition => {
                self.flush();
                self.definition = true;
                self.reset_style();
            }
            Tag::Table(alignments) => {
                self.flush();
                self.begin_block();
                self.table = Some(TableState {
                    alignments,
                    rows: Vec::new(),
                    header_rows: 0,
                });
            }
            Tag::TableHead => {}
            Tag::TableRow => {
                if let Some(table) = &mut self.table {
                    table.rows.push(Vec::new());
                }
            }
            Tag::TableCell => self.cell = Some(Cell::default()),
            Tag::Emphasis => self.push_style(Modifier::ITALIC),
            Tag::Strong => self.push_style(Modifier::BOLD),
            Tag::Strikethrough => self.push_style(Modifier::CROSSED_OUT),
            Tag::Superscript | Tag::Subscript => self.push_style(Modifier::BOLD),
            Tag::Link { dest_url, .. } => {
                let clickable =
                    self.cell.is_none() && !dest_url.is_empty() && !dest_url.starts_with('#');
                if self.cell.is_none() {
                    self.style_stack.push(self.style);
                    self.style = self
                        .style
                        .fg(link_color(self.theme))
                        .add_modifier(Modifier::UNDERLINED);
                }
                if clickable {
                    self.link_dests.push(dest_url.to_string());
                    self.inline.push(Span::raw(LINK_START.to_string()));
                }
                self.caps.push(Capture {
                    dest: dest_url.to_string(),
                    label: String::new(),
                    in_cell: self.cell.is_some(),
                    inline_start: 0,
                });
            }
            Tag::Image { dest_url, .. } => {
                // `inline_start` is the index the thumbnail replaces, so it
                // must be recorded *before* the `🖼` placeholder is pushed.
                // Keeping the marker in front of a painted image left a stray
                // icon on the line above every thumbnail.
                let inline_start = self.inline.len();
                if let Some(cell) = &mut self.cell {
                    cell.push_text("🖼 ");
                } else {
                    self.style_stack.push(self.style);
                    self.style = self
                        .style
                        .fg(accent(self.theme))
                        .add_modifier(Modifier::ITALIC);
                    self.inline
                        .push(Span::styled("🖼 ", Style::default().fg(accent(self.theme))));
                }
                self.caps.push(Capture {
                    dest: dest_url.to_string(),
                    label: String::new(),
                    in_cell: self.cell.is_some(),
                    inline_start,
                });
            }
            Tag::MetadataBlock(_) => {}
        }
    }

    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Paragraph => self.flush(),
            TagEnd::Heading(_) => {
                self.flush();
                self.heading = None;
                self.reset_style();
                self.ensure_blank();
            }
            TagEnd::BlockQuote(_) => {
                self.flush();
                self.quote = self.quote.saturating_sub(1);
                self.reset_style();
                self.ensure_blank();
            }
            TagEnd::CodeBlock => self.finish_code(),
            TagEnd::HtmlBlock => self.flush(),
            TagEnd::List(_) => {
                self.flush();
                self.lists.pop();
                if self.lists.is_empty() {
                    self.ensure_blank();
                }
            }
            TagEnd::Item => {
                self.flush();
                self.items.pop();
            }
            TagEnd::FootnoteDefinition => self.flush(),
            TagEnd::DefinitionListTitle => {
                self.flush();
                self.reset_style();
            }
            TagEnd::DefinitionListDefinition => self.flush(),
            TagEnd::DefinitionList => {
                self.flush();
                self.deflist = self.deflist.saturating_sub(1);
                self.definition = false;
                if self.deflist == 0 {
                    self.ensure_blank();
                }
            }
            TagEnd::Table => self.finish_table(),
            TagEnd::TableHead => {
                if let Some(table) = &mut self.table {
                    table.header_rows = table.rows.len();
                }
            }
            TagEnd::TableRow => {}
            TagEnd::TableCell => {
                if let Some(cell) = self.cell.take() {
                    if let Some(table) = &mut self.table {
                        if table.rows.is_empty() {
                            table.rows.push(Vec::new());
                        }
                        table.rows.last_mut().unwrap().push(cell);
                    }
                }
            }
            TagEnd::Emphasis
            | TagEnd::Strong
            | TagEnd::Strikethrough
            | TagEnd::Superscript
            | TagEnd::Subscript => self.pop_style(),
            TagEnd::Link => {
                if let Some(cap) = self.caps.pop() {
                    if !cap.in_cell {
                        self.pop_style();
                    }
                    let label = cap.label.trim();
                    if !cap.dest.is_empty() && label != cap.dest && !cap.dest.starts_with('#') {
                        self.append_styled(&format!(" ({})", cap.dest), dim(self.theme));
                    }
                    if !cap.in_cell && !cap.dest.is_empty() && !cap.dest.starts_with('#') {
                        self.inline.push(Span::raw(LINK_END.to_string()));
                    }
                }
            }
            TagEnd::Image => {
                if let Some(cap) = self.caps.pop() {
                    if !cap.in_cell {
                        self.pop_style();
                    }
                    let label = cap.label.trim().to_string();
                    if !cap.in_cell && self.images && self.image_block(&cap.dest, cap.inline_start)
                    {
                        // The thumbnail (if the local file could be decoded)
                        // replaced the placeholder text.
                    } else if !cap.dest.is_empty() {
                        // An inline payload can be megabytes long; never spill
                        // it into the transcript when it cannot be drawn.
                        let dest = if cap.dest.starts_with("data:") {
                            "inline image"
                        } else {
                            cap.dest.as_str()
                        };
                        if cap.in_cell || !label.is_empty() {
                            self.append_styled(&format!(" ({dest})"), dim(self.theme));
                        } else {
                            self.append_styled(dest, dim(self.theme));
                        }
                    }
                }
            }
            TagEnd::MetadataBlock(_) => {}
        }
    }

    /// Text arrives either for the current block, a fenced code buffer, or a
    /// table cell. Text inside links and images is also captured so the end tag
    /// can decide whether to show the target URL.
    fn text(&mut self, text: &str) {
        if let Some(code) = &mut self.code {
            code.buffer.push_str(text);
            code.source.push_str(text);
            // A Mermaid fence is only meaningful once it closes, so its source
            // stays buffered until `finish_code` decides between an image and
            // the plain block.
            if !code.mermaid {
                self.flush_code_lines();
            }
            return;
        }
        if let Some(cell) = self.cell.as_mut() {
            cell.push_text(text);
            return;
        }
        let style = self.style;
        // Agent output often pastes a bare `https://…` instead of Markdown
        // syntax. Link it in place so the same click works. `caps` is non-empty
        // inside a Markdown link or image label, where the destination is
        // already known and a nested link must not be produced.
        if self.caps.is_empty() {
            let urls = bare_urls(text);
            if !urls.is_empty() {
                let mut rest = 0;
                for (start, end) in urls {
                    self.append_styled(&text[rest..start], style);
                    let link = self
                        .style
                        .fg(link_color(self.theme))
                        .add_modifier(Modifier::UNDERLINED);
                    self.link_dests.push(text[start..end].to_string());
                    self.inline.push(Span::raw(LINK_START.to_string()));
                    self.append_styled(&text[start..end], link);
                    self.inline.push(Span::raw(LINK_END.to_string()));
                    rest = end;
                }
                self.append_styled(&text[rest..], style);
                return;
            }
        }
        self.append_styled(text, style);
        self.capture(text);
    }

    // ----- inline helpers -------------------------------------------------

    fn push_style(&mut self, modifier: Modifier) {
        self.style_stack.push(self.style);
        self.style = self.style.add_modifier(modifier);
    }

    fn pop_style(&mut self) {
        if let Some(style) = self.style_stack.pop() {
            self.style = style;
        }
    }

    fn append_styled(&mut self, text: &str, style: Style) {
        if text.is_empty() {
            return;
        }
        if let Some(cell) = &mut self.cell {
            cell.push_text(text);
        } else {
            self.inline.push(Span::styled(text.to_string(), style));
        }
    }

    fn capture(&mut self, text: &str) {
        if let Some(cap) = self.caps.last_mut() {
            cap.label.push_str(text);
        }
    }

    fn reset_style(&mut self) {
        self.style_stack.clear();
        self.style = self.base_style();
    }

    fn base_style(&self) -> Style {
        if let Some(level) = self.heading {
            let color = match level {
                HeadingLevel::H1 | HeadingLevel::H2 => accent(self.theme),
                HeadingLevel::H3 => text_color(self.theme),
                _ => comment(self.theme),
            };
            return Style::default().fg(color).add_modifier(Modifier::BOLD);
        }
        if self.quote > 0 {
            return Style::default()
                .fg(comment(self.theme))
                .add_modifier(Modifier::ITALIC);
        }
        Style::default().fg(text_color(self.theme))
    }

    // ----- block layout ---------------------------------------------------

    fn begin_block(&mut self) {
        self.ensure_blank();
    }

    fn ensure_blank(&mut self) {
        if let Some(last) = self.lines.last() {
            if glyphs::line_width(last) > 0 {
                self.lines.push(Line::from(""));
            }
        }
    }

    fn prefix_spans(&self, first: bool) -> Vec<Span<'static>> {
        let mut spans = Vec::new();
        if !self.indent.is_empty() {
            spans.push(Span::raw(self.indent.clone()));
        }
        for _ in 0..self.quote {
            spans.push(Span::styled(
                format!("{} ", glyphs::current().vrule),
                dim(self.theme),
            ));
        }
        if let Some(item) = self.items.last() {
            if item.indent > 0 {
                spans.push(Span::raw(" ".repeat(item.indent)));
            }
            if first {
                spans.push(Span::styled(
                    item.marker.clone(),
                    Style::default().fg(accent(self.theme)),
                ));
            } else {
                spans.push(Span::raw(" ".repeat(glyphs::width(item.marker.as_str()))));
            }
        }
        if self.deflist > 0 {
            // Definitions hang one level under their term, and the `: ` marker
            // aligns continuation lines with the definition body.
            spans.push(Span::raw(" ".repeat(self.deflist * 2)));
            if self.definition {
                if first {
                    spans.push(Span::styled(": ", dim(self.theme)));
                } else {
                    spans.push(Span::raw("  "));
                }
            }
        }
        if let Some(level) = self.heading {
            let marker = format!("{} ", "#".repeat(level as usize));
            if first {
                spans.push(Span::styled(marker, dim(self.theme)));
            } else {
                let width = glyphs::width(marker.as_str());
                spans.push(Span::raw(" ".repeat(width)));
            }
        }
        spans
    }

    fn prefix_width(spans: &[Span<'static>]) -> usize {
        spans
            .iter()
            .map(|span| glyphs::width(span.content.as_ref()))
            .sum()
    }

    fn flush(&mut self) {
        // Whatever flushed the label (a paragraph, a list, the closing quote)
        // has now placed it, so a later block must handle its own spacing.
        self.alert_label = false;
        if self.inline.is_empty() {
            return;
        }
        let first_prefix = self.prefix_spans(true);
        let cont_prefix = self.prefix_spans(false);
        let prefix_width = Self::prefix_width(&first_prefix).max(Self::prefix_width(&cont_prefix));
        let avail = self.width.saturating_sub(prefix_width).max(1);
        let wrapped = wrap_spans(&self.inline, avail);
        self.inline.clear();
        let mut slots = std::mem::take(&mut self.inline_slots).into_iter();
        for (index, spans) in wrapped.into_iter().enumerate() {
            let line_no = self.lines.len();
            let prefix = if index == 0 {
                first_prefix.clone()
            } else {
                cont_prefix.clone()
            };
            let mut column = Self::prefix_width(&prefix);
            let mut line = prefix;
            for span in spans {
                let mut rest = span.content.as_ref();
                while let Some(pos) = rest.find(INLINE_IMAGE_MARK) {
                    let before = &rest[..pos];
                    if !before.is_empty() {
                        line.push(Span::styled(before.to_string(), span.style));
                        column += glyphs::width(before);
                    }
                    rest = &rest[pos + INLINE_IMAGE_MARK.len_utf8()..];
                    let Some(image) = slots.next() else {
                        continue;
                    };
                    let cols = usize::from(image.cols.max(1));
                    self.placements.push(math_image::Placement {
                        line: line_no,
                        column: column.min(u16::MAX as usize) as u16,
                        image,
                        // Inline math comes from `inline_slots`, a compiled
                        // formula, so there is no reopenable source.
                        source: ImageSource::None,
                    });
                    line.push(Span::raw(" ".repeat(cols)));
                    column += cols;
                    // The marker is followed by exactly `cols` spaces that
                    // reserve the image's cells. They have just been emitted,
                    // so skip them instead of printing them a second time.
                    rest = skip_placeholder(rest, cols);
                }
                if !rest.is_empty() {
                    line.push(Span::styled(rest.to_string(), span.style));
                    column += glyphs::width(rest);
                }
            }
            self.lines.push(Line::from(line));
        }
        if let Some(item) = self.items.last_mut() {
            item.first = false;
        }
    }

    fn push_line(&mut self, mut spans: Vec<Span<'static>>) {
        // Reuse the normal prefix logic so code/table headers respect lists and
        // quotes. Callers pass only their own marker spans.
        let prefix = self.prefix_spans(true);
        let mut line = prefix;
        line.append(&mut spans);
        self.lines.push(Line::from(line));
        if let Some(item) = self.items.last_mut() {
            item.first = false;
        }
    }

    fn rule(&mut self) {
        self.flush();
        self.ensure_blank();
        let prefix = self.prefix_spans(true);
        let width = self
            .width
            .saturating_sub(Self::prefix_width(&prefix))
            .clamp(1, 60);
        let mut spans = prefix;
        spans.push(Span::styled(
            glyphs::repeat_to(glyphs::current().rule, width),
            dim(self.theme),
        ));
        self.lines.push(Line::from(spans));
        self.ensure_blank();
    }

    /// Try to draw a Markdown image as a terminal thumbnail. Local files,
    /// `file://` URIs, inline `data:image/...` payloads and remote HTTP(S)
    /// images are supported. Remote images are downloaded off the render
    /// thread; the first frame keeps the text placeholder.
    fn image_block(&mut self, dest: &str, inline_start: usize) -> bool {
        if dest.is_empty() {
            return false;
        }
        let first_prefix = self.prefix_spans(true);
        let cont_prefix = self.prefix_spans(false);
        let prefix_width = Self::prefix_width(&first_prefix);
        let avail = self.width.saturating_sub(prefix_width).max(1);
        let cols = Some(avail.min(u16::MAX as usize) as u16);
        let image = if dest.starts_with("data:") {
            math_image::render_data_uri(dest, cols, None)
        } else if dest.starts_with("http://") || dest.starts_with("https://") {
            math_image::render_remote(dest, cols, None)
        } else {
            math_image::render_file(Path::new(dest), self.base.as_deref(), cols, None)
        };
        let Some(image) = image else {
            return false;
        };
        // The renderer already pushed a `🖼` marker and the alt text; drop them
        // now that the image will be drawn as its own block.
        self.inline.truncate(inline_start);
        self.flush();
        if let Some(item) = self.items.last_mut() {
            item.first = false;
        }
        self.ensure_blank();
        let start = self.lines.len();
        let rows = usize::from(image.rows.max(1));
        let cols = usize::from(image.cols);
        let pad = avail.saturating_sub(cols) / 2;
        let column = (prefix_width + pad).min(u16::MAX as usize) as u16;
        for row in 0..rows {
            let mut spans = if row == 0 {
                first_prefix.clone()
            } else {
                cont_prefix.clone()
            };
            if spans.is_empty() {
                spans.push(Span::raw(" "));
            }
            self.lines.push(Line::from(spans));
        }
        self.placements.push(math_image::Placement {
            line: start,
            column,
            image,
            // A Markdown image: the destination is the reopenable source.
            source: ImageSource::from_dest(dest),
        });
        self.ensure_blank();
        true
    }

    /// Draw a `mermaid` fenced block through `mmdc`. Returns `false` while the
    /// chart is still rendering (or when no backend is available), which leaves
    /// the caller to draw the fenced source instead.
    ///
    /// The source is only known once the closing fence arrives, so this runs
    /// from `finish_code` and reuses the display-math layout: a centred block
    /// of placeholder rows that the graphics protocol paints over.
    fn mermaid_block(&mut self, source: &str, header_line: Option<usize>) -> bool {
        if !self.images || source.is_empty() {
            return false;
        }
        let first_prefix = self.prefix_spans(true);
        let cont_prefix = self.prefix_spans(false);
        let prefix_width = Self::prefix_width(&first_prefix);
        let avail = self.width.saturating_sub(prefix_width).max(1);
        let Some(image) = math_image::render_mermaid(source, avail) else {
            if math_image::pending(math_image::Kind::Mermaid, source, avail, None, false) {
                self.pending.push(math_image::Pending {
                    kind: math_image::Kind::Mermaid,
                    // The block starts at the header line; a re-layout
                    // recomputes this from scratch.
                    line: header_line.unwrap_or(self.lines.len()),
                    source: source.to_string(),
                    width: avail,
                    color: None,
                    inline: false,
                });
            }
            return false;
        };
        // The image replaces the whole block, so the language header goes away
        // and only the placeholder rows remain.
        if let Some(header) = header_line {
            self.lines.truncate(header);
        }
        let start = self.lines.len();
        let rows = usize::from(image.rows.max(1));
        let cols = usize::from(image.cols);
        let pad = avail.saturating_sub(cols) / 2;
        let column = (prefix_width + pad).min(u16::MAX as usize) as u16;
        for row in 0..rows {
            let mut spans = if row == 0 {
                first_prefix.clone()
            } else {
                cont_prefix.clone()
            };
            if spans.is_empty() {
                spans.push(Span::raw(" "));
            }
            self.lines.push(Line::from(spans));
        }
        self.placements.push(math_image::Placement {
            line: start,
            column,
            image,
            // A rendered Mermaid diagram has no reopenable image file.
            source: ImageSource::None,
        });
        // Copying the picture yields the Mermaid source that produced it.
        for index in start..self.lines.len() {
            self.sources.push((index, source.to_string()));
        }
        if let Some(item) = self.items.last_mut() {
            item.first = false;
        }
        true
    }

    fn display_math(&mut self, source: &str) {
        // A GFM table has no block context: `$$...$$` inside a cell must stay
        // in the row instead of emitting formula lines above the table.
        if self.cell.is_some() {
            if self.raw {
                self.append_styled(&format!("$${source}$$"), self.style);
            } else if let Some(cell) = &mut self.cell {
                cell.push_math(source, true);
            }
            return;
        }
        self.flush();
        self.ensure_blank();
        let first_prefix = self.prefix_spans(true);
        let cont_prefix = self.prefix_spans(false);
        let prefix_width = Self::prefix_width(&first_prefix);
        let avail = self.width.saturating_sub(prefix_width).max(1);
        let start = self.lines.len();
        let color = math_text_color(self.theme);
        if self.raw {
            for (index, line) in raw_math_lines(source, avail).into_iter().enumerate() {
                let mut spans = if index == 0 {
                    first_prefix.clone()
                } else {
                    cont_prefix.clone()
                };
                spans.push(Span::styled(line, self.style));
                self.lines.push(Line::from(spans));
            }
            if let Some(item) = self.items.last_mut() {
                item.first = false;
            }
            self.ensure_blank();
            return;
        }
        let image = self
            .images
            .then(|| math_image::render(source, avail, color));
        if let Some(Some(image)) = image {
            // Reserve the cells the terminal protocol paints over. The
            // placeholder keeps a non-zero width so block spacing and
            // selection still treat it as a real line.
            let rows = usize::from(image.rows.max(1));
            let cols = usize::from(image.cols);
            let pad = avail.saturating_sub(cols) / 2;
            let column = (prefix_width + pad).min(u16::MAX as usize) as u16;
            for row in 0..rows {
                let mut spans = if row == 0 {
                    first_prefix.clone()
                } else {
                    cont_prefix.clone()
                };
                if spans.is_empty() {
                    spans.push(Span::raw(" "));
                }
                self.lines.push(Line::from(spans));
            }
            self.placements.push(math_image::Placement {
                line: start,
                column,
                image,
                // A compiled display-math formula, regenerated from its TeX
                // source rather than reopened as a file.
                source: ImageSource::None,
            });
            for index in start..self.lines.len() {
                self.sources.push((index, source.to_string()));
            }
        } else {
            if self.images
                && math_image::pending(math_image::Kind::Latex, source, avail, color, false)
            {
                self.pending.push(math_image::Pending {
                    kind: math_image::Kind::Latex,
                    line: start,
                    source: source.to_string(),
                    width: avail,
                    color,
                    inline: false,
                });
            }
            let style = Style::default()
                .fg(accent(self.theme))
                .add_modifier(Modifier::BOLD);
            for (row, line) in math::display(source, avail, style).into_iter().enumerate() {
                let mut spans = if row == 0 {
                    first_prefix.clone()
                } else {
                    cont_prefix.clone()
                };
                spans.extend(line.spans);
                self.lines.push(Line::from(spans));
            }
            // Every physical line of a formula copies back as the formula
            // source; the selection deduplicates consecutive copies.
            for index in start..self.lines.len() {
                self.sources.push((index, source.to_string()));
            }
        }
        if let Some(item) = self.items.last_mut() {
            item.first = false;
        }
        self.ensure_blank();
    }

    /// Inline math becomes a single-row image when the terminal can paint one;
    /// without a graphics protocol it falls back to a compact one-line form.
    /// `/math off` keeps the literal `$...$` source instead.
    fn inline_math(&mut self, source: &str) {
        let real_math = looks_like_math(source);
        if !real_math || self.raw {
            self.append_styled(&format!("${source}$"), self.style);
            return;
        }
        // A table cell keeps the formula as a segment: `finish_table` paints it
        // once column widths are known, or keeps the literal `$...$` source.
        if let Some(cell) = &mut self.cell {
            cell.push_math(source, false);
            return;
        }
        let color = math_text_color(self.theme);
        let width = self.inline_avail();
        if self.images {
            if let Some(image) = math_image::render_inline(source, width, color) {
                let cols = usize::from(image.cols.max(1));
                if image.rows == 1 && cols <= width {
                    let mut content = String::with_capacity(cols + 1);
                    content.push(INLINE_IMAGE_MARK);
                    content.push_str(&" ".repeat(cols));
                    self.inline.push(Span::styled(content, self.style));
                    self.inline_slots.push(image);
                    return;
                }
            } else if math_image::pending(math_image::Kind::Latex, source, width, color, true) {
                self.pending.push(math_image::Pending {
                    kind: math_image::Kind::Latex,
                    // The paragraph has not been flushed yet, so this is its
                    // first line; close enough for viewport scheduling.
                    line: self.lines.len(),
                    source: source.to_string(),
                    width,
                    color,
                    inline: true,
                });
            }
            // Images are available but this formula needs more than one row:
            // keep the source instead of shrinking it into an unreadable
            // single-row picture.
            self.append_styled(&format!("${source}$"), self.style);
            return;
        }
        // No graphics protocol: math is still on, so render a compact
        // single-line form rather than showing raw TeX.
        let style = Style::default()
            .fg(accent(self.theme))
            .add_modifier(Modifier::ITALIC);
        self.append_styled(&math::compact(source), style);
    }

    /// Width available to a paragraph after its list/quote/heading prefix.
    fn inline_avail(&self) -> usize {
        let first = self.prefix_spans(true);
        let cont = self.prefix_spans(false);
        let prefix = Self::prefix_width(&first).max(Self::prefix_width(&cont));
        self.width.saturating_sub(prefix).max(1)
    }

    // ----- fenced code ----------------------------------------------------

    fn code_header(&self, lang: &str) -> Vec<Span<'static>> {
        let mut spans = vec![
            Span::styled(format!("{} ", glyphs::pick("───", "---")), dim(self.theme)),
            Span::styled(
                lang.to_string(),
                Style::default()
                    .fg(accent(self.theme))
                    .add_modifier(Modifier::BOLD),
            ),
        ];
        if let Some(background) = code_background(self.theme) {
            for span in &mut spans {
                span.style = span.style.bg(background);
            }
        }
        spans
    }

    fn code_prefix(&self, first: bool) -> Vec<Span<'static>> {
        let mut spans = Vec::new();
        if !self.indent.is_empty() {
            spans.push(Span::raw(self.indent.clone()));
        }
        for _ in 0..self.quote {
            spans.push(Span::styled(
                format!("{} ", glyphs::current().vrule),
                dim(self.theme),
            ));
        }
        if let Some(item) = self.items.last() {
            if item.indent > 0 {
                spans.push(Span::raw(" ".repeat(item.indent)));
            }
            if first && item.first {
                spans.push(Span::styled(
                    item.marker.clone(),
                    Style::default().fg(accent(self.theme)),
                ));
            } else {
                spans.push(Span::raw(" ".repeat(glyphs::width(item.marker.as_str()))));
            }
        }
        // No gutter on code lines: a leading `│` is copied along with the
        // source, so a block pasted out of the transcript gains a column of
        // vertical bars. Indentation from quotes and list items still applies.
        spans
    }

    fn flush_code_lines(&mut self) {
        let Some(code) = &mut self.code else {
            return;
        };
        let mut complete = Vec::new();
        while let Some(pos) = code.buffer.find('\n') {
            let line = code.buffer.drain(..=pos).collect::<String>();
            complete.push(line.trim_end_matches('\n').to_string());
        }
        for line in complete {
            self.render_code_line(&line);
        }
    }

    fn render_code_line(&mut self, line: &str) {
        let line = line.replace('\t', "    ");
        let first_prefix = self.code_prefix(true);
        let cont_prefix = self.code_prefix(false);
        let prefix_width = Self::prefix_width(&first_prefix).max(Self::prefix_width(&cont_prefix));
        let avail = self.width.saturating_sub(prefix_width).max(1);
        let wrapped: Vec<Vec<Span<'static>>> = {
            let highlighter = self
                .code
                .as_mut()
                .and_then(|code| code.highlighter.as_mut());
            match highlighter {
                Some(highlighter) => wrap_code_spans(&highlighter.spans(&line), avail),
                None => {
                    let style = Style::default().fg(theme::paint_color(
                        self.theme.string.unwrap_or(SUCCESS),
                        theme::depth(),
                    ));
                    wrap_plain(&line, avail)
                        .into_iter()
                        .map(|segment| vec![Span::styled(segment, style)])
                        .collect()
                }
            }
        };
        // A tinted rectangle reads as a code block on a page that otherwise
        // has no borders, so the theme-derived surface is applied to every
        // cell of the row, prefix included, and padded to the render width.
        let background = code_background(self.theme);
        for (index, segment) in wrapped.into_iter().enumerate() {
            let mut spans = if index == 0 {
                first_prefix.clone()
            } else {
                cont_prefix.clone()
            };
            spans.extend(segment);
            let mut line = Line::from(spans);
            if let Some(background) = background {
                for span in &mut line.spans {
                    span.style = span.style.bg(background);
                }
                let used = glyphs::line_width(&line);
                if used < self.width {
                    line.spans.push(Span::styled(
                        " ".repeat(self.width - used),
                        Style::default().bg(background),
                    ));
                }
            }
            self.lines.push(line);
        }
        if let Some(item) = self.items.last_mut() {
            item.first = false;
        }
    }

    fn finish_code(&mut self) {
        // This is the parser's synthetic end event for a fence the stream has
        // not closed yet: keep buffering so a half-written chart is neither
        // rendered nor drawn as source that is still changing.
        if self.truncated_mermaid {
            return;
        }
        if self.code.as_ref().is_some_and(|code| code.mermaid) {
            let source = self
                .code
                .as_ref()
                .map(|code| code.buffer.trim_end_matches('\n').trim().to_string())
                .unwrap_or_default();
            let header = self.code.as_ref().and_then(|code| code.header_line);
            if self.mermaid_block(&source, header) {
                self.code = None;
                self.ensure_blank();
                return;
            }
            // No image yet: draw the fenced source like any other block, which
            // needs the buffered rows flushed line by line first.
            if let Some(code) = &mut self.code {
                code.mermaid = false;
            }
            self.flush_code_lines();
        }
        let Some(code) = self.code.take() else {
            return;
        };
        if !code.buffer.is_empty() {
            let line = code.buffer.trim_end_matches('\n').to_string();
            self.render_code_line(&line);
        }
        // An empty fenced block still deserves a visible row.
        if self
            .lines
            .last()
            .is_some_and(|line| glyphs::line_width(line) == 0)
        {
            self.render_code_line("");
        }
        let source = code.source.trim_end_matches(['\n', '\r']);
        if let Some(line) = code.header_line {
            if self.copy_buttons {
                self.add_copy_button(line, source);
            } else {
                // Previews reach neither click handler, so the header just
                // gets the same tinted width as the rows below it.
                self.pad_code_header(line);
            }
        }
        self.ensure_blank();
    }

    /// Extend a header to the render width with the code-block tint, for
    /// previews that draw the header but have no copy button to fill it.
    fn pad_code_header(&mut self, line: usize) {
        let Some(background) = code_background(self.theme) else {
            return;
        };
        let Some(header) = self.lines.get_mut(line) else {
            return;
        };
        for span in &mut header.spans {
            span.style = span.style.bg(background);
        }
        let used = glyphs::line_width(header);
        if used < self.width {
            header.spans.push(Span::styled(
                " ".repeat(self.width - used),
                Style::default().bg(background),
            ));
        }
    }

    /// Right-align the copy icon on a code block's header line and record the
    /// cells a click must hit.
    fn add_copy_button(&mut self, line: usize, source: &str) {
        if source.is_empty() {
            return;
        }
        let button = glyphs::copy();
        let button_width = glyphs::width(button);
        let Some(header) = self.lines.get_mut(line) else {
            return;
        };
        if let Some(background) = code_background(self.theme) {
            for span in &mut header.spans {
                span.style = span.style.bg(background);
            }
        }
        let used = glyphs::line_width(header);
        let start = self.width.saturating_sub(button_width);
        if used >= start {
            // A long language label already reaches the edge; the header keeps
            // its text and loses the button rather than overwriting it.
            return;
        }
        let background = code_background(self.theme);
        let filler =
            background.map_or_else(Style::default, |background| Style::default().bg(background));
        let mut button_style = Style::default()
            .fg(accent(self.theme))
            .add_modifier(Modifier::BOLD);
        if let Some(background) = background {
            button_style = button_style.bg(background);
        }
        header
            .spans
            .push(Span::styled(" ".repeat(start - used), filler));
        header.spans.push(Span::styled(button, button_style));
        self.copies.push(CopySpan {
            line,
            start,
            end: start + button_width,
            content: source.to_string(),
        });
    }

    // ----- tables ---------------------------------------------------------

    fn finish_table(&mut self) {
        let Some(table) = self.table.take() else {
            return;
        };
        if table.rows.is_empty() {
            return;
        }
        let columns = table.rows.iter().map(Vec::len).max().unwrap_or(0);
        if columns == 0 {
            return;
        }
        let TableState {
            alignments,
            rows,
            header_rows,
        } = table;
        let prefix = self.prefix_spans(false);
        let prefix_width = Self::prefix_width(&prefix);
        // glyphs::current().vrule + per cell: " " + content + " │"
        let borders = 1 + columns * 3;
        let available = self
            .width
            .saturating_sub(prefix_width + borders)
            .max(columns * 3);

        // Try a formula image at the full table width. A column that ends up
        // narrower than the picture falls back to the literal `$...$` source,
        // so a cramped table never reserves cells for an image it cannot draw.
        let mut prepared: Vec<Vec<PreparedCell>> = Vec::with_capacity(rows.len());
        for (row_index, row) in rows.iter().enumerate() {
            // The separator rule is inserted after the header, shifting every
            // following row by one line.
            let after_header = header_rows > 0 && row_index >= header_rows;
            let line = self.lines.len() + row_index + usize::from(after_header);
            let cells = (0..columns)
                .map(|index| match row.get(index) {
                    Some(cell) => self.prepare_cell(cell, available, line),
                    None => PreparedCell::default(),
                })
                .collect();
            prepared.push(cells);
        }

        let mut widths = vec![3usize; columns];
        for row in &prepared {
            for (index, cell) in row.iter().enumerate() {
                widths[index] = widths[index].max(cell.width);
            }
        }
        // Shrink the widest columns until the table fits the pane.
        while widths.iter().sum::<usize>() > available {
            let Some((widest, _)) = widths.iter().enumerate().max_by_key(|(_, width)| **width)
            else {
                break;
            };
            if widths[widest] <= 3 {
                break;
            }
            widths[widest] -= 1;
        }

        for (row_index, row) in prepared.iter().enumerate() {
            let line = self.lines.len();
            let mut spans = prefix.clone();
            spans.push(Span::styled(glyphs::current().vrule, dim(self.theme)));
            for (index, width) in widths.iter().enumerate() {
                let cell = &row[index];
                let align = alignments.get(index).copied().unwrap_or(Alignment::None);
                let (content, images) = if cell.width <= *width {
                    (truncate_cell(&cell.text, *width, align), true)
                } else {
                    // The image does not fit this column; show the source.
                    (truncate_cell(&cell.literal, *width, align), false)
                };
                if images && !cell.images.is_empty() {
                    let pad = cell_pad(width.saturating_sub(cell.width), align);
                    for (offset, image) in &cell.images {
                        let column = prefix_width + 2 + pad + offset;
                        self.placements.push(math_image::Placement {
                            line,
                            column: column.min(u16::MAX as usize) as u16,
                            image: image.clone(),
                            // Table-cell images are compiled inline formulas.
                            source: ImageSource::None,
                        });
                    }
                }
                let style = if row_index < header_rows {
                    Style::default()
                        .fg(accent(self.theme))
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(text_color(self.theme))
                };
                spans.push(Span::styled(" ", dim(self.theme)));
                spans.push(Span::styled(content, style));
                spans.push(Span::styled(
                    format!(" {}", glyphs::current().vrule),
                    dim(self.theme),
                ));
            }
            self.lines.push(Line::from(spans));
            if row_index + 1 == header_rows {
                let mut rule = prefix.clone();
                rule.push(Span::styled(glyphs::pick("├", "+"), dim(self.theme)));
                for (index, width) in widths.iter().enumerate() {
                    rule.push(Span::styled(
                        glyphs::repeat_to(glyphs::current().rule, width + 2),
                        dim(self.theme),
                    ));
                    if index + 1 < widths.len() {
                        rule.push(Span::styled(glyphs::pick("┼", "+"), dim(self.theme)));
                    }
                }
                rule.push(Span::styled(glyphs::pick("┤", "+"), dim(self.theme)));
                self.lines.push(Line::from(rule));
            }
        }
        self.ensure_blank();
    }

    /// Build the text a cell will show, painting formulas as inline images when
    /// the protocol has one ready and keeping the literal source otherwise.
    fn prepare_cell(&mut self, cell: &Cell, cap: usize, line: usize) -> PreparedCell {
        let color = math_text_color(self.theme);
        let mut text = String::new();
        let mut literal = String::new();
        let mut images = Vec::new();
        for piece in &cell.pieces {
            match piece {
                CellPiece::Text(body) => {
                    text.push_str(body);
                    literal.push_str(body);
                }
                CellPiece::Math { source, display } => {
                    let delimiter = if *display { "$$" } else { "$" };
                    let source_text = format!("{delimiter}{source}{delimiter}");
                    literal.push_str(&source_text);
                    let image = if self.images && !self.raw {
                        math_image::render_inline(source, cap, color)
                    } else {
                        None
                    };
                    match image {
                        Some(image) if image.rows == 1 && usize::from(image.cols) <= cap => {
                            let offset = glyphs::width(text.as_str());
                            text.push_str(&" ".repeat(usize::from(image.cols.max(1))));
                            images.push((offset, image));
                        }
                        _ => {
                            if self.images
                                && !self.raw
                                && math_image::pending(
                                    math_image::Kind::Latex,
                                    source,
                                    cap,
                                    color,
                                    true,
                                )
                            {
                                self.pending.push(math_image::Pending {
                                    kind: math_image::Kind::Latex,
                                    line,
                                    source: source.clone(),
                                    width: cap,
                                    color,
                                    inline: true,
                                });
                            }
                            text.push_str(&source_text);
                        }
                    }
                }
            }
        }
        PreparedCell {
            width: glyphs::width(text.as_str()),
            text,
            literal,
            images,
        }
    }

    fn finish(mut self) -> Rendered {
        self.flush();
        if self.table.is_some() {
            self.finish_table();
        }
        // A fence the stream never closed is half a diagram: draw it as source,
        // one line at a time.
        if self.code.as_ref().is_some_and(|code| code.mermaid) {
            if let Some(code) = &mut self.code {
                code.mermaid = false;
            }
            self.truncated_mermaid = false;
            self.flush_code_lines();
        }
        if self.code.is_some() {
            self.finish_code();
        }
        let mut len = self.lines.len();
        while self.lines[..len]
            .last()
            .is_some_and(|line| glyphs::line_width(line) == 0)
        {
            len -= 1;
        }
        self.lines.truncate(len);
        self.placements.retain(|placement| placement.line < len);
        self.pending.retain(|pending| pending.line < len);
        self.sources.retain(|(line, _)| *line < len);
        self.copies.retain(|copy| copy.line < len);
        let links = extract_links(&mut self.lines, &self.link_dests);
        Rendered {
            lines: self.lines,
            images: self.placements,
            pending: self.pending,
            sources: self.sources,
            links,
            copies: self.copies,
        }
    }
}

/// Strip the link markers from every line and return their clickable ranges.
/// A link that wrapped contributes one range per line; the destination queue
/// matches the start markers in emission order.
fn extract_links(lines: &mut [Line<'static>], dests: &[String]) -> Vec<LinkSpan> {
    let mut links = Vec::new();
    let mut open: Option<(usize, String)> = None;
    let mut dests = dests.iter();
    for (line_no, line) in lines.iter_mut().enumerate() {
        let mut column = 0usize;
        for span in &mut line.spans {
            let text = span.content.as_ref();
            if !text.contains(LINK_START) && !text.contains(LINK_END) {
                column += glyphs::width(text);
                continue;
            }
            let mut clean = String::with_capacity(text.len());
            for ch in text.chars() {
                if ch == LINK_START {
                    let url = dests.next().cloned().unwrap_or_default();
                    if !url.is_empty() {
                        open = Some((column, url));
                    }
                } else if ch == LINK_END {
                    if let Some((start, url)) = open.take() {
                        if column > start {
                            links.push(LinkSpan {
                                line: line_no,
                                start,
                                end: column,
                                url,
                            });
                        }
                    }
                } else {
                    clean.push(ch);
                    column += glyphs::char_width(ch);
                }
            }
            span.content = std::borrow::Cow::Owned(clean);
        }
        // A wrapped link continues at the next line's first cell.
        if let Some((start, url)) = open.take() {
            if column > start {
                links.push(LinkSpan {
                    line: line_no,
                    start,
                    end: column,
                    url: url.clone(),
                });
            }
            open = Some((0, url));
        }
    }
    links
}

/// Render plain text that is not Markdown (tool output, reasoning, tool
/// arguments) with its bare URLs clickable. Wrapping happens while the link
/// markers are still in the text, so a URL wider than the pane keeps one
/// destination across its wrapped rows instead of a truncated target.
pub(crate) fn plain_text_lines(
    text: &str,
    width: usize,
    prefix: &str,
    style: Style,
    theme: Theme,
) -> (Vec<Line<'static>>, Vec<LinkSpan>) {
    let avail = width.saturating_sub(glyphs::width(prefix)).max(1);
    let link_style = style
        .fg(link_color(theme))
        .add_modifier(Modifier::UNDERLINED);
    let mut dests: Vec<String> = Vec::new();
    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut any = false;
    for line in text.lines() {
        any = true;
        // Mark the targets in the source line, then wrap by character exactly
        // like the plain renderer, so tool output keeps its current breaks.
        let mut marked = String::new();
        let mut rest = 0;
        for (start, end) in bare_urls(line) {
            marked.push_str(&line[rest..start]);
            marked.push(LINK_START);
            marked.push_str(&line[start..end]);
            marked.push(LINK_END);
            dests.push(line[start..end].to_string());
            rest = end;
        }
        marked.push_str(&line[rest..]);
        for wrapped in wrap_text(&marked, avail) {
            let mut spans = vec![Span::raw(prefix.to_string())];
            spans.extend(marked_spans(&wrapped, style, link_style));
            lines.push(Line::from(spans));
        }
    }
    if !any {
        return (Vec::new(), Vec::new());
    }
    let links = extract_links(&mut lines, &dests);
    (lines, links)
}

/// Split one wrapped line into styled runs, switching to [`link_style`] for
/// text between the link markers.
fn marked_spans(text: &str, style: Style, link_style: Style) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    let mut current = style;
    let mut run = String::new();
    for ch in text.chars() {
        let next = match ch {
            LINK_START => Some(link_style),
            LINK_END => Some(style),
            _ => None,
        };
        if let Some(next) = next {
            if !run.is_empty() {
                spans.push(Span::styled(std::mem::take(&mut run), current));
            }
            current = next;
        } else {
            run.push(ch);
        }
    }
    if !run.is_empty() {
        spans.push(Span::styled(run, current));
    }
    spans
}

/// Byte ranges of bare `http://` / `https://` URLs in plain text. Agents paste
/// links without Markdown syntax, so the renderer links them in place to give
/// the same click target as `[label](url)`.
fn bare_urls(text: &str) -> Vec<(usize, usize)> {
    const SCHEMES: [&str; 2] = ["https://", "http://"];
    let mut found = Vec::new();
    let mut index = 0;
    while index < text.len() {
        let rest = &text[index..];
        let Some(scheme) = SCHEMES
            .iter()
            .find(|scheme| starts_with_ignore_case(rest, scheme))
        else {
            index += rest.chars().next().map_or(1, char::len_utf8);
            continue;
        };
        // A scheme glued to a word (`xhttps://…`) is part of a larger token,
        // not a link.
        let boundary = text[..index]
            .chars()
            .next_back()
            .is_none_or(|prev| !prev.is_alphanumeric() && prev != '/');
        let start = index;
        let mut end = start + scheme.len();
        for ch in text[end..].chars() {
            // Whitespace ends a URL, and markup delimiters and brackets
            // usually belong to the surrounding prose rather than the target.
            if ch.is_whitespace() || matches!(ch, '<' | '>' | '"' | '`' | '|') {
                break;
            }
            end += ch.len_utf8();
        }
        end = trim_url_tail(text, start, end);
        if boundary && end > start + scheme.len() {
            found.push((start, end));
        }
        index = end.max(start + scheme.len());
    }
    found
}

fn starts_with_ignore_case(text: &str, prefix: &str) -> bool {
    text.len() >= prefix.len()
        && text.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
}

/// Language of a fence left open at the end of `text`, if any.
///
/// Used for streaming: pulldown-cmark closes an unterminated block at end of
/// input, so the renderer needs to know whether the source it just received is
/// a finished diagram or the first half of one.
fn trailing_open_fence(text: &str) -> Option<String> {
    // (marker, length, language)
    let mut open: Option<(char, usize, String)> = None;
    for line in text.lines() {
        let line = line.trim_start_matches(' ');
        let Some(marker) = line.chars().next().filter(|ch| *ch == '`' || *ch == '~') else {
            continue;
        };
        let len = line.chars().take_while(|ch| *ch == marker).count();
        if len < 3 {
            continue;
        }
        let rest = &line[len..];
        match &open {
            None => {
                // An info string cannot contain the fence character, which
                // keeps inline code such as ``` `x` ``` from opening a block.
                if !rest.contains(marker) {
                    open = Some((marker, len, rest.trim().to_string()));
                }
            }
            // A closing fence carries no info string and is at least as long as
            // the opener.
            Some((marker_open, len_open, _)) => {
                if marker == *marker_open && len >= *len_open && rest.trim().is_empty() {
                    open = None;
                }
            }
        }
    }
    open.map(|(_, _, lang)| lang)
}

/// Drop sentence punctuation and brackets the prose closed around the URL,
/// keeping one that the URL itself opened (`…/Foo_(bar)`).
fn trim_url_tail(text: &str, start: usize, mut end: usize) -> usize {
    while end > start {
        let Some(ch) = text[..end].chars().next_back() else {
            break;
        };
        let (open, close) = match ch {
            '.' | ',' | ';' | ':' | '!' | '?' | '\'' | '’' => {
                end -= ch.len_utf8();
                continue;
            }
            ')' => ('(', ')'),
            ']' => ('[', ']'),
            '}' => ('{', '}'),
            _ => break,
        };
        let url = &text[start..end];
        if url.matches(open).count() <= url.matches(close).count().saturating_sub(1) {
            end -= ch.len_utf8();
        } else {
            break;
        }
    }
    end
}

// ----- wrapping -----------------------------------------------------------

fn wrap_plain(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut out = Vec::new();
    for line in text.split('\n') {
        if line.is_empty() {
            out.push(String::new());
            continue;
        }
        let mut current = String::new();
        let mut current_width = 0;
        for ch in line.chars() {
            let ch_width = glyphs::char_width(ch);
            if current_width + ch_width > width && !current.is_empty() {
                out.push(std::mem::take(&mut current));
                current_width = 0;
            }
            current.push(ch);
            current_width += ch_width;
        }
        out.push(current);
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}

/// Wrap code without dropping spaces: unlike prose, every character is
/// significant. Styles are preserved across the split.
fn wrap_code_spans(spans: &[Span<'static>], width: usize) -> Vec<Vec<Span<'static>>> {
    let width = width.max(1);
    let mut lines: Vec<Vec<(char, Style)>> = Vec::new();
    let mut current: Vec<(char, Style)> = Vec::new();
    let mut current_width = 0usize;
    for span in spans {
        for ch in span.content.chars() {
            let ch_width = glyphs::char_width(ch);
            if ch_width > 0 && current_width + ch_width > width && !current.is_empty() {
                lines.push(std::mem::take(&mut current));
                current_width = 0;
            }
            current.push((ch, span.style));
            current_width += ch_width;
        }
    }
    if !current.is_empty() || lines.is_empty() {
        lines.push(current);
    }
    lines.into_iter().map(chars_to_spans).collect()
}

/// Drop the `cols` placeholder spaces that follow an inline-image marker.
fn skip_placeholder(rest: &str, cols: usize) -> &str {
    rest.char_indices()
        .nth(cols)
        .map_or("", |(index, _)| &rest[index..])
}

/// Wrap styled spans, preferring breaks at spaces while preserving styles.
fn wrap_spans(spans: &[Span<'static>], width: usize) -> Vec<Vec<Span<'static>>> {
    let width = width.max(1);
    let mut lines: Vec<Vec<(char, Style)>> = Vec::new();
    let mut current: Vec<(char, Style)> = Vec::new();
    let mut current_width = 0usize;

    for span in spans {
        if span.content.starts_with(INLINE_IMAGE_MARK) {
            // The placeholder must stay on one line: splitting it would leave
            // half an image at the end of the previous row.
            let span_width = glyphs::width(span.content.as_ref());
            if current_width > 0 && current_width + span_width > width {
                lines.push(std::mem::take(&mut current));
                current_width = 0;
            }
            for ch in span.content.chars() {
                current.push((ch, span.style));
            }
            current_width += span_width;
            continue;
        }
        for ch in span.content.chars() {
            if ch == '\n' {
                lines.push(std::mem::take(&mut current));
                current_width = 0;
                continue;
            }
            let ch_width = glyphs::char_width(ch);
            if ch_width > 0 && current_width + ch_width > width {
                if let Some(space) = current.iter().rposition(|(ch, _)| *ch == ' ') {
                    let mut rest = current.split_off(space + 1);
                    while current.last().is_some_and(|(ch, _)| *ch == ' ') {
                        current.pop();
                    }
                    lines.push(std::mem::take(&mut current));
                    while rest.first().is_some_and(|(ch, _)| *ch == ' ') {
                        rest.remove(0);
                    }
                    current = rest;
                    current_width = current.iter().map(|(ch, _)| glyphs::char_width(*ch)).sum();
                } else {
                    lines.push(std::mem::take(&mut current));
                    current_width = 0;
                }
                if ch == ' ' {
                    continue;
                }
            }
            current.push((ch, span.style));
            current_width += ch_width;
        }
    }
    if !current.is_empty() || lines.is_empty() {
        lines.push(current);
    }

    lines.into_iter().map(chars_to_spans).collect()
}

fn chars_to_spans(chars: Vec<(char, Style)>) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    let mut run = String::new();
    let mut style = None;
    for (ch, ch_style) in chars {
        if style.is_some() && style != Some(ch_style) {
            spans.push(Span::styled(
                std::mem::take(&mut run),
                style.unwrap_or_default(),
            ));
        }
        style = Some(ch_style);
        run.push(ch);
    }
    if !run.is_empty() {
        spans.push(Span::styled(run, style.unwrap_or_default()));
    }
    spans
}

/// A cell resolved for one table layout: the text to draw and any inline
/// formula images it reserved cells for.
#[derive(Default)]
struct PreparedCell {
    /// Text with blank placeholders where an image will be painted.
    text: String,
    /// The same content with literal `$...$` / `$$...$$` sources, used when a
    /// column is too narrow for the picture.
    literal: String,
    width: usize,
    /// Image positions in columns from the start of `text`.
    images: Vec<(usize, math_image::MathImage)>,
}

/// Leading padding `truncate_cell` adds for an alignment.
fn cell_pad(free: usize, align: Alignment) -> usize {
    match align {
        Alignment::Right => free,
        Alignment::Center => free / 2,
        _ => 0,
    }
}

fn truncate_cell(text: &str, width: usize, align: Alignment) -> String {
    let text = text.replace('\n', " ");
    let text_width = glyphs::width(text.as_str());
    if text_width <= width {
        return match align {
            Alignment::Right => format!("{}{}", " ".repeat(width - text_width), text),
            Alignment::Center => {
                let left = (width - text_width) / 2;
                let right = width - text_width - left;
                format!("{}{text}{}", " ".repeat(left), " ".repeat(right))
            }
            _ => format!("{text}{}", " ".repeat(width - text_width)),
        };
    }
    let mut out = String::new();
    let mut used = 0;
    for ch in text.chars() {
        let ch_width = glyphs::char_width(ch);
        if used + ch_width > width.saturating_sub(1) {
            break;
        }
        out.push(ch);
        used += ch_width;
    }
    out.push('…');
    let used = glyphs::width(out.as_str());
    format!("{out}{}", " ".repeat(width.saturating_sub(used)))
}

// ----- colors -------------------------------------------------------------

fn comment(theme: Theme) -> Color {
    theme::paint_color(theme.comment.unwrap_or(MUTED), theme::depth())
}

fn text_color(theme: Theme) -> Color {
    theme::paint_color(
        theme.normal.unwrap_or(Color::Rgb(220, 223, 228)),
        theme::depth(),
    )
}

fn accent(theme: Theme) -> Color {
    theme::paint_color(theme.function.unwrap_or(ACCENT), theme::depth())
}

/// Surface behind fenced code, derived from the page so the block reads as its
/// own rectangle without introducing a palette the user did not pick.
///
/// Stepping 6% toward the body text gives a faint grey on light pages and a
/// slightly lifted slate on dark ones; using a fixed grey would clash with
/// tinted presets (Ayu's blue-black, Desert's warm grey). A palette with no
/// page color leaves the terminal background alone instead of painting an
/// opaque block over an unknown one.
fn code_background(theme: Theme) -> Option<Color> {
    let (red, green, blue) = super::syntax::rgb(theme.background?)?;
    let (target_red, target_green, target_blue) = theme
        .normal
        .and_then(super::syntax::rgb)
        .unwrap_or_else(|| {
            // No body color: step away from the page toward the opposite end.
            if super::syntax::luminance(theme.background.unwrap_or(Color::Black)) < 0.5 {
                (255, 255, 255)
            } else {
                (0, 0, 0)
            }
        });
    const STEP: f32 = 0.06;
    let blend = |base: u8, target: u8| -> u8 {
        (f32::from(base) * (1.0 - STEP) + f32::from(target) * STEP)
            .round()
            .clamp(0.0, 255.0) as u8
    };
    Some(Color::Rgb(
        blend(red, target_red),
        blend(green, target_green),
        blend(blue, target_blue),
    ))
}

/// Classic web-link blue, nudged for the background it sits on. The familiar
/// `#0000EE` is unreadable on a dark terminal and too heavy on a bright one, so
/// dark backgrounds get a lighter blue and light backgrounds a deeper one.
fn link_color(theme: Theme) -> Color {
    let background = super::diff::base_background(theme);
    if super::syntax::luminance(background) < 0.5 {
        Color::Rgb(0x6C, 0xB6, 0xFF)
    } else {
        Color::Rgb(0x00, 0x00, 0xC0)
    }
}

/// Literal TeX lines for display math when math rendering is off. The
/// delimiters stay so the source round-trips exactly when copied.
pub(crate) fn raw_math_lines(source: &str, width: usize) -> Vec<String> {
    wrap_text(&format!("$${}$$", source.trim()), width)
}

/// Text colour for a LaTeX image. The image is painted over the terminal
/// background, so a transparent theme needs an explicit foreground rather
/// than `Reset`.
///
/// The colour is also part of the compile-cache key, and compiling one formula
/// costs `latex` plus `dvipng` (roughly 150 ms). Bucketing by lightness keeps
/// every theme on one of two keys, so switching colorschemes no longer throws
/// away the whole rendered set.
pub(super) fn math_text_color(theme: Theme) -> Option<Color> {
    if light_background(theme) {
        Some(Color::Rgb(30, 34, 42))
    } else {
        None
    }
}

fn inline_code(theme: Theme) -> Color {
    if light_background(theme) {
        INLINE_CODE_LIGHT
    } else {
        INLINE_CODE_DARK
    }
}

fn dim(theme: Theme) -> Style {
    Style::default().fg(comment(theme))
}

// ----- TeX to Unicode -----------------------------------------------------

/// Rewrite TeX's `\(...\)` and `\[...\]` delimiters to the `$` forms the
/// Markdown parser understands. Fenced blocks and inline code are left alone,
/// and a literal escaped backslash (`\\[`) is not treated as a delimiter.
fn normalize_tex_delimiters(text: &str) -> std::borrow::Cow<'_, str> {
    if !text.contains("\\[")
        && !text.contains("\\]")
        && !text.contains("\\(")
        && !text.contains("\\)")
    {
        return std::borrow::Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut fence: Option<&str> = None;
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim_start();
        // More than three spaces makes an indented code block, not a fence.
        let fence_like = line.len() - trimmed.len() <= 3;
        let marker = if fence_like {
            ["```", "~~~"]
                .into_iter()
                .find(|marker| trimmed.starts_with(marker))
        } else {
            None
        };
        if let Some(marker) = marker {
            match fence {
                None => fence = Some(marker),
                Some(open) if open == marker => fence = None,
                _ => {}
            }
            out.push_str(line);
            continue;
        }
        if fence.is_some() {
            out.push_str(line);
            continue;
        }
        out.push_str(&normalize_tex_line(line));
    }
    std::borrow::Cow::Owned(out)
}

fn normalize_tex_line(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars().peekable();
    let mut code: Option<String> = None;
    while let Some(ch) = chars.next() {
        if ch == '`' {
            let mut run = String::from("`");
            while chars.peek() == Some(&'`') {
                run.push(chars.next().unwrap_or('`'));
            }
            match &code {
                None => code = Some(run.clone()),
                Some(open) if *open == run => code = None,
                _ => {}
            }
            out.push_str(&run);
            continue;
        }
        if code.is_none() && ch == '\\' {
            // `\\[` is a literal backslash followed by `[`, not a delimiter.
            if chars.peek() == Some(&'\\') {
                chars.next();
                out.push_str("\\\\");
                continue;
            }
            match chars.peek() {
                Some('[') | Some(']') => {
                    chars.next();
                    out.push_str("$$");
                    continue;
                }
                Some('(') | Some(')') => {
                    chars.next();
                    out.push('$');
                    continue;
                }
                _ => {}
            }
        }
        out.push(ch);
    }
    out
}

/// Decide whether an inline `$...$` span is real math rather than shell
/// syntax. `$PATH and $HOME` in a shell snippet parses as math, so a span
/// without any math syntax (and longer than one letter) stays literal.
pub(super) fn looks_like_math(source: &str) -> bool {
    let trimmed = source.trim();
    if trimmed.chars().count() == 1 && trimmed.chars().all(char::is_alphabetic) {
        return true;
    }
    trimmed.chars().any(|ch| {
        matches!(
            ch,
            '\\' | '^'
                | '_'
                | '{'
                | '}'
                | '['
                | ']'
                | '('
                | ')'
                | '='
                | '<'
                | '>'
                | '+'
                | '-'
                | '*'
                | '/'
                | '|'
                | '!'
                | ','
                | '\''
        ) || ch.is_ascii_digit()
    })
}

/// Map ASCII set letters (`R`, `N`, ...) to their blackboard-bold forms.
pub(super) fn blackboard(text: &str) -> String {
    text.chars()
        .map(|ch| match ch {
            'C' => 'ℂ',
            'H' => 'ℍ',
            'N' => 'ℕ',
            'P' => 'ℙ',
            'Q' => 'ℚ',
            'R' => 'ℝ',
            'Z' => 'ℤ',
            _ => ch,
        })
        .collect()
}

pub(super) fn symbol(command: &str) -> Option<&'static str> {
    Some(match command {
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
        "varpi" => "ϖ",
        "rho" => "ρ",
        "varrho" => "ϱ",
        "sigma" => "σ",
        "varsigma" => "ς",
        "tau" => "τ",
        "upsilon" => "υ",
        "phi" => "φ",
        "varphi" => "ϕ",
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
        "pm" => "±",
        "mp" => "∓",
        "times" => "×",
        "div" => "÷",
        "cdot" => "·",
        "ast" => "∗",
        "star" => "⋆",
        "circ" => "∘",
        "bullet" => "•",
        "le" | "leq" => "≤",
        "ge" | "geq" => "≥",
        "ne" | "neq" => "≠",
        "approx" => "≈",
        "equiv" => "≡",
        "sim" => "∼",
        "propto" => "∝",
        "infty" => "∞",
        "partial" => "∂",
        "nabla" => "∇",
        "sum" => "∑",
        "prod" => "∏",
        "coprod" => "∐",
        "int" => "∫",
        "iint" => "∬",
        "iiint" => "∭",
        "oint" => "∮",
        "to" | "rightarrow" => "→",
        "leftarrow" | "gets" => "←",
        "leftrightarrow" => "↔",
        "Rightarrow" => "⇒",
        "Leftarrow" => "⇐",
        "Leftrightarrow" => "⇔",
        "mapsto" => "↦",
        "uparrow" => "↑",
        "downarrow" => "↓",
        "in" => "∈",
        "notin" => "∉",
        "ni" => "∋",
        "subset" => "⊂",
        "subseteq" => "⊆",
        "supset" => "⊃",
        "supseteq" => "⊇",
        "cup" => "∪",
        "cap" => "∩",
        "setminus" => "∖",
        "emptyset" | "varnothing" => "∅",
        "forall" => "∀",
        "exists" => "∃",
        "nexists" => "∄",
        "neg" | "lnot" => "¬",
        "land" | "wedge" => "∧",
        "lor" | "vee" => "∨",
        "oplus" => "⊕",
        "otimes" => "⊗",
        "perp" => "⊥",
        "parallel" => "∥",
        "angle" => "∠",
        "degree" => "°",
        "prime" => "′",
        "ldots" | "dots" => "…",
        "cdots" => "⋯",
        "vdots" => "⋮",
        "ddots" => "⋱",
        "langle" => "⟨",
        "rangle" => "⟩",
        "lceil" => "⌈",
        "rceil" => "⌉",
        "lfloor" => "⌊",
        "rfloor" => "⌋",
        "lvert" | "rvert" | "vert" => "|",
        "Vert" => "‖",
        "ell" => "ℓ",
        "hbar" => "ℏ",
        "Re" => "ℜ",
        "Im" => "ℑ",
        "aleph" => "ℵ",
        "therefore" => "∴",
        "because" => "∵",
        "checkmark" => "✓",
        "varkappa" => "ϰ",
        "digamma" => "ϝ",
        "hslash" => "ℏ",
        "imath" => "ı",
        "jmath" => "ȷ",
        "wp" => "℘",
        "complement" => "∁",
        "cong" => "≅",
        "simeq" => "≃",
        "asymp" => "≍",
        "approxeq" => "≊",
        "doteq" => "≐",
        "ll" => "≪",
        "gg" => "≫",
        "prec" => "≺",
        "succ" => "≻",
        "preceq" => "≼",
        "succeq" => "≽",
        "subsetneq" => "⊊",
        "supsetneq" => "⊋",
        "nsubseteq" => "⊈",
        "nsupseteq" => "⊉",
        "sqsubset" => "⊏",
        "sqsupset" => "⊐",
        "sqsubseteq" => "⊑",
        "sqsupseteq" => "⊒",
        "nleq" => "≰",
        "ngeq" => "≱",
        "nparallel" => "∦",
        "nmid" => "∤",
        "mid" => "∣",
        "implies" => "⟹",
        "impliedby" => "⟸",
        "iff" => "⟺",
        "longrightarrow" => "⟶",
        "longleftarrow" => "⟵",
        "longleftrightarrow" => "⟷",
        "updownarrow" => "↕",
        "Uparrow" => "⇑",
        "Downarrow" => "⇓",
        "Updownarrow" => "⇕",
        "ominus" => "⊖",
        "odot" => "⊙",
        "oslash" => "⊘",
        "uplus" => "⊎",
        "sqcup" => "⊔",
        "sqcap" => "⊓",
        "amalg" => "⨿",
        "dagger" => "†",
        "ddagger" => "‡",
        "S" => "§",
        "P" => "¶",
        "copyright" => "©",
        "pounds" => "£",
        "euro" => "€",
        "yen" => "¥",
        "triangle" => "△",
        "triangledown" => "▽",
        "triangleleft" => "◁",
        "triangleright" => "▷",
        "square" => "□",
        "blacksquare" => "■",
        "diamond" => "⋄",
        "lozenge" => "◊",
        "measuredangle" => "∡",
        "sphericalangle" => "∢",
        "top" => "⊤",
        "bot" => "⊥",
        "vdash" => "⊢",
        "dashv" => "⊣",
        "models" => "⊨",
        "smile" => "⌣",
        "frown" => "⌢",
        "lgroup" => "⟮",
        "rgroup" => "⟯",
        "lbrace" => "{",
        "rbrace" => "}",
        "lbrack" => "[",
        "rbrack" => "]",
        "backslash" => "∖",
        "dotsb" | "dotsc" | "dotsm" | "dotsi" | "dotso" => "…",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::tui::syntax::luminance;

    fn text(lines: &[Line<'static>]) -> String {
        lines
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn renders_headings_emphasis_and_lists() {
        let rendered = render(
            "# Title\n\nA **bold** and *soft* word.\n\n- one\n- two\n\n1. first\n2. second",
            60,
            Theme::default(),
        );
        let output = text(&rendered);
        assert!(output.contains("# Title"));
        assert!(output.contains("A bold and soft word."));
        assert!(output.contains("• one"));
        assert!(output.contains("1. first"));
        assert!(output.contains("2. second"));
        assert!(!output.contains("**"));
    }

    #[test]
    fn renders_links_and_images() {
        let output = text(&render(
            "See [the docs](https://example.com/docs) and ![diagram](img/flow.png).",
            80,
            Theme::default(),
        ));
        assert!(output.contains("the docs (https://example.com/docs)"));
        assert!(output.contains("🖼 diagram (img/flow.png)"));
    }

    #[test]
    fn gfm_alerts_keep_their_label() {
        let output = text(&render(
            "> [!NOTE]\n> the build is cached\n\n> [!WARNING]\n> deleting is permanent",
            60,
            Theme::default(),
        ));
        assert!(output.contains("[note] the build is cached"), "{output}");
        assert!(
            output.contains("[warning] deleting is permanent"),
            "{output}"
        );
    }

    #[test]
    fn definition_lists_indent_definitions_under_their_term() {
        let output = text(&render(
            "Term one\n: first definition\n\nTerm two\n: second definition",
            60,
            Theme::default(),
        ));
        assert!(output.contains("Term one"), "{output}");
        assert!(output.contains(": first definition"), "{output}");
        assert!(output.contains("Term two"), "{output}");
        assert!(output.contains(": second definition"), "{output}");
        // The `: ` marker is generated by the renderer, never literal source.
        assert!(!output.contains("\n: \n"), "{output}");
    }

    #[test]
    fn heading_attributes_are_stripped_from_the_text() {
        let output = text(&render(
            "## Install {#install}\n\nbody",
            60,
            Theme::default(),
        ));
        assert!(output.contains("## Install"), "{output}");
        assert!(!output.contains("{#install}"), "{output}");
    }

    #[test]
    fn records_clickable_links_with_display_columns() {
        let rendered = render_with_indent_detailed(
            "See [the docs](https://example.com/docs) now",
            80,
            Theme::default(),
            "",
            false,
            None,
        );
        let output = text(&rendered.lines);
        assert!(
            !output.contains(LINK_START) && !output.contains(LINK_END),
            "{output}"
        );
        let link = rendered.links.first().expect("clickable link");
        assert_eq!(link.line, 0);
        assert_eq!(link.url, "https://example.com/docs");
        assert_eq!(link.start, 4, "label starts after 'See '");
        assert!(link.end > link.start + 8, "target suffix stays clickable");
        assert_eq!(
            rendered.lines[0]
                .spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>(),
            "See the docs (https://example.com/docs) now"
        );
    }

    #[test]
    fn bare_urls_in_prose_are_clickable() {
        let rendered = render_with_indent_detailed(
            "Docs at https://example.com/a?b=1, see (https://example.com/b).",
            80,
            Theme::default(),
            "",
            false,
            None,
        );
        let urls: Vec<&str> = rendered
            .links
            .iter()
            .map(|link| link.url.as_str())
            .collect();
        assert_eq!(
            urls,
            ["https://example.com/a?b=1", "https://example.com/b"],
            "bare URLs link, trailing prose punctuation does not"
        );
        assert_eq!(
            text(&rendered.lines),
            "Docs at https://example.com/a?b=1, see (https://example.com/b)."
        );
        let first = &rendered.links[0];
        assert_eq!(first.line, 0);
        assert_eq!(first.start, "Docs at ".len());
        assert_eq!(first.end, first.start + "https://example.com/a?b=1".len());
    }

    #[test]
    fn urls_in_code_and_link_labels_stay_single_and_inert() {
        let rendered = render_with_indent_detailed(
            "[https://example.com/x](https://example.com/x)\n\n`https://example.com/y`\n\n```\nhttps://example.com/z\n```",
            80,
            Theme::default(),
            "",
            false,
            None,
        );
        let urls: Vec<&str> = rendered
            .links
            .iter()
            .map(|link| link.url.as_str())
            .collect();
        assert_eq!(urls, ["https://example.com/x"], "{urls:?}");
    }

    #[test]
    fn a_bare_url_wider_than_the_pane_stays_clickable_per_line() {
        let rendered = render_with_indent_detailed(
            "https://example.com/very/long/path",
            16,
            Theme::default(),
            "",
            false,
            None,
        );
        assert!(
            rendered.links.len() > 1,
            "long URL should wrap: {:?}",
            rendered.links
        );
        assert!(rendered
            .links
            .iter()
            .all(|link| link.url == "https://example.com/very/long/path"));
        assert!(rendered.links.iter().all(|link| link.start < link.end));
        // The markers never leak into the visible text even when split.
        let visible: String = rendered
            .lines
            .iter()
            .flat_map(|line| line.spans.iter())
            .map(|span| span.content.as_ref())
            .collect();
        assert_eq!(visible.trim(), "https://example.com/very/long/path");
    }

    #[test]
    fn wrapped_links_span_each_line() {
        let rendered = render_with_indent_detailed(
            "Read [the long documentation page](https://example.com/very/long) now",
            24,
            Theme::default(),
            "",
            false,
            None,
        );
        assert!(
            rendered.links.len() > 1,
            "link should wrap: {:?}",
            rendered.links
        );
        assert!(rendered
            .links
            .iter()
            .all(|link| link.url == "https://example.com/very/long"));
        assert!(
            rendered
                .links
                .windows(2)
                .all(|pair| pair[1].line > pair[0].line),
            "one span per wrapped line: {:?}",
            rendered.links
        );
        for link in &rendered.links {
            assert!(link.start < link.end, "empty span: {link:?}");
        }
    }

    #[test]
    fn anchors_and_table_links_are_not_clickable() {
        let rendered = render_with_indent_detailed(
            "[jump](#section)\n\n| link |\n| - |\n| [docs](https://example.com) |",
            60,
            Theme::default(),
            "",
            false,
            None,
        );
        assert!(rendered.links.is_empty(), "{:?}", rendered.links);
        assert!(text(&rendered.lines).contains("(https://example.com)"));
    }

    #[test]
    fn inline_image_fallback_hides_the_payload() {
        let output = text(&render(
            "![cat](data:image/png;base64,aGVsbG8=)",
            80,
            Theme::default(),
        ));
        assert!(output.contains("🖼 cat (inline image)"), "{output}");
        assert!(!output.contains("aGVsbG8="), "{output}");
    }

    #[test]
    fn renders_inline_and_fenced_code() {
        let output = text(&render(
            "Use `cargo test`.\n\n```rust\nfn main() {\n    println!(\"hi\");\n}\n```",
            60,
            Theme::default(),
        ));
        assert!(output.contains("Use cargo test."));
        assert!(output.contains("rust"));
        assert!(output.contains("fn main() {"));
        assert!(output.contains("    println!(\"hi\");"));
    }

    #[test]
    fn fenced_code_has_no_copy_gutter() {
        let output = text(&render(
            "```rust\nfn main() {\n    println!(\"hi\");\n}\n```",
            60,
            Theme::default(),
        ));
        for line in output.lines() {
            assert!(
                !line.trim_start().starts_with(glyphs::current().vrule),
                "code rows must not start with a copyable gutter: {line:?}"
            );
        }
        assert!(output.contains("fn main() {"), "{output}");
    }

    #[test]
    fn code_blocks_take_a_tinted_background_from_the_palette() {
        let dark = Theme {
            background: Some(Color::Rgb(16, 20, 28)),
            normal: Some(Color::Rgb(191, 189, 182)),
            ..Theme::default()
        };
        let light = Theme {
            background: Some(Color::Rgb(252, 252, 252)),
            normal: Some(Color::Rgb(92, 97, 102)),
            ..Theme::default()
        };
        let dark_tint = code_background(dark).expect("dark tint");
        let light_tint = code_background(light).expect("light tint");
        // The step goes toward the body text: darker on a light page, lighter
        // on a dark one.
        assert!(luminance(light_tint) < luminance(Color::Rgb(252, 252, 252)));
        assert!(luminance(dark_tint) > luminance(Color::Rgb(16, 20, 28)));

        // Every cell of the block — header, button, padding, code — carries the
        // same tint, so the block looks like one rectangle rather than stripes.
        let rendered =
            render_with_indent_detailed("```rust\nfn main() {}\n```", 40, dark, "  ", true, None);
        assert!(rendered.lines.iter().all(|line| line.width() == 40));
        for line in &rendered.lines {
            for span in &line.spans {
                assert_eq!(
                    span.style.bg,
                    Some(dark_tint),
                    "unpainted cell in {:?}",
                    text(std::slice::from_ref(line))
                );
            }
        }

        // With no page color there is nothing safe to derive from, and the
        // terminal background keeps showing through.
        let default = render("```rust\nfn main() {}\n```", 40, Theme::default());
        assert!(default
            .iter()
            .flat_map(|line| &line.spans)
            .all(|span| span.style.bg.is_none()));
    }

    #[test]
    fn code_header_carries_a_copy_button_for_the_fence() {
        let source = "fn main() {\n    println!(\"hi\");\n}";
        let rendered = render_with_indent_detailed(
            &format!("```rust\n{source}\n```"),
            60,
            Theme::default(),
            "  ",
            true,
            None,
        );
        let output = text(&rendered.lines);
        assert!(output.contains(glyphs::copy()), "{output}");
        let copy = rendered.copies.first().expect("copy button");
        assert_eq!(copy.line, 0);
        assert_eq!(copy.content, source);
        // The button is right-aligned to the render width.
        assert_eq!(copy.start, 60 - glyphs::width(glyphs::copy()));
        assert_eq!(copy.end, 60);
        assert_eq!(glyphs::line_width(&rendered.lines[0]), 60);
    }

    #[test]
    fn untagged_fence_gets_a_header_and_copy_button() {
        let rendered = render_with_indent_detailed(
            "```\nplain code\n```",
            40,
            Theme::default(),
            "  ",
            true,
            None,
        );
        let output = text(&rendered.lines);
        assert!(output.contains("text"), "{output}");
        assert!(output.contains(glyphs::copy()), "{output}");
        assert_eq!(
            rendered.copies.first().map(|copy| copy.content.as_str()),
            Some("plain code")
        );
    }

    #[test]
    fn preview_rendering_skips_copy_buttons() {
        let rendered = render_preview(
            "```rust\nfn main() {}\n```",
            60,
            Theme::default(),
            "  ",
            true,
            None,
        );
        assert!(rendered.copies.is_empty());
        assert!(!text(&rendered.lines).contains(glyphs::copy()));
    }

    #[test]
    fn inline_code_is_blue_without_a_background() {
        let code_span = |theme| {
            let rendered = render("Run `git commit` first.", 60, theme);
            rendered
                .iter()
                .flat_map(|line| &line.spans)
                .find(|span| span.content.as_ref() == "git commit")
                .cloned()
                .expect("inline code span")
        };

        let dark = code_span(Theme::default());
        assert_eq!(dark.style.fg, Some(INLINE_CODE_DARK));
        assert_eq!(dark.style.bg, None, "inline code must stay transparent");
        assert!(
            matches!(dark.style.fg, Some(Color::Rgb(r, g, b)) if b > r && b > g),
            "inline code should be blue, got {:?}",
            dark.style.fg
        );

        let light = Theme {
            background: Some(Color::Rgb(250, 250, 250)),
            ..Theme::default()
        };
        let light = code_span(light);
        assert_eq!(light.style.fg, Some(INLINE_CODE_LIGHT));
        assert_eq!(light.style.bg, None, "inline code must stay transparent");
    }

    #[test]
    fn fenced_code_uses_syntax_colors() {
        let rendered = render(
            "```rust\nfn main() { let x = 1; }\n```",
            80,
            Theme::default(),
        );
        let line = rendered
            .iter()
            .find(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
                    .contains("fn main")
            })
            .expect("code line");
        let colors: std::collections::HashSet<_> = line
            .spans
            .iter()
            .filter(|span| !span.content.trim().is_empty() && !span.content.contains('│'))
            .map(|span| span.style.fg)
            .collect();
        assert!(colors.len() > 1, "expected syntax colors, got {line:?}");
    }

    #[test]
    fn code_wrapping_keeps_every_space() {
        let spans = vec![Span::raw("let x = 1;")];
        let wrapped = wrap_code_spans(&spans, 4);
        let joined = wrapped
            .iter()
            .flatten()
            .map(|span| span.content.as_ref())
            .collect::<String>();
        assert_eq!(joined, "let x = 1;");
    }

    #[test]
    fn wrapped_highlighted_code_stays_within_the_pane() {
        let rendered = render(
            "```rust\nfn main() { let value = \"a very long string that needs wrapping\"; }\n```",
            32,
            Theme::default(),
        );
        assert!(rendered.iter().all(|line| line.width() <= 32));
    }

    #[test]
    fn display_math_without_a_protocol_records_copy_sources() {
        let rendered =
            render_with_indent_detailed("$$\\frac{a}{b}$$", 40, Theme::default(), "  ", true, None);
        assert!(rendered.images.is_empty());
        assert!(!rendered.lines.is_empty());
        assert_eq!(rendered.sources.len(), rendered.lines.len());
        assert!(rendered
            .sources
            .iter()
            .all(|(_, source)| source == "\\frac{a}{b}"));
    }

    /// The LaTeX text each math event hands to the renderer, with the
    /// delimiters already removed. Parsed with the same flag `run` uses, so
    /// this pins the boundary rather than the fallback layout.
    fn math_events(text: &str) -> Vec<(bool, String)> {
        Parser::new_ext(text, Options::ENABLE_MATH)
            .filter_map(|event| match event {
                Event::InlineMath(source) => Some((false, source.into_string())),
                Event::DisplayMath(source) => Some((true, source.into_string())),
                _ => None,
            })
            .collect()
    }

    /// Euler's identity, the canonical case that mixes `^`, `{}` and `\pi`.
    /// A regression in delimiter scanning would split it or hand the renderer
    /// a mangled source, so the text is pinned character for character.
    #[test]
    fn euler_identity_reaches_the_renderer_as_one_inline_formula() {
        let events = math_events("$e^{i\\pi} + 1 = 0$");
        assert_eq!(
            events,
            vec![(false, "e^{i\\pi} + 1 = 0".to_string())],
            "one inline formula, delimiters stripped, whitespace preserved"
        );
        assert!(looks_like_math("e^{i\\pi} + 1 = 0"));
    }

    /// The same formula through the laid-out renderer must not keep the
    /// dollar signs, and must stay on a single row when it carries no images.
    #[test]
    fn euler_identity_renders_without_dollar_signs() {
        let rendered = render("before $e^{i\\pi} + 1 = 0$ after", 90, Theme::default());
        let output = text(&rendered);
        assert_eq!(output.lines().count(), 1, "{output}");
        assert!(!output.contains('$'), "{output}");
        // `render` indents by two spaces; the prose itself must be untouched.
        assert!(output.trim_start().starts_with("before "), "{output}");
        assert!(output.trim_end().ends_with(" after"), "{output}");
    }

    /// Display math keeps its inner text and drops the `$$` fence; `\,` and
    /// `\tfrac` must survive untouched for the rasterizer.
    #[test]
    fn display_integral_drops_the_fence_and_keeps_backslashes() {
        let source = "\\int_0^1 x\\,dx = \\tfrac{1}{2}";
        let events = math_events(&format!("$$\n{source}\n$$"));
        assert_eq!(events.len(), 1, "{events:?}");
        let (display, latex) = &events[0];
        assert!(*display, "a `$$` block is display math");
        assert_eq!(latex.trim(), source);

        let rendered = render_with_indent_detailed(
            &format!("$$\n{source}\n$$"),
            60,
            Theme::default(),
            "",
            false,
            None,
        );
        assert!(rendered.images.is_empty());
        assert!(
            !rendered.sources.is_empty(),
            "copy sources record the formula"
        );
        // A `$$` block spanning lines keeps its inner newlines in the event,
        // so compare the trimmed source.
        assert!(
            rendered
                .sources
                .iter()
                .all(|(_, text)| text.trim() == source),
            "{:?}",
            rendered.sources
        );
    }

    /// An escaped dollar is money, not the start of a formula.
    #[test]
    fn an_escaped_dollar_does_not_open_a_formula() {
        assert!(math_events("\\$5").is_empty());
        let rendered = render("costs \\$5 today", 40, Theme::default());
        let output = text(&rendered);
        assert!(output.contains("$5"), "{output}");
    }

    /// A lone opening `$` has no partner, so it stays literal text instead of
    /// swallowing the rest of the line.
    #[test]
    fn an_unclosed_dollar_stays_plain_text() {
        assert!(math_events("$e^{i\\pi}").is_empty());
        let rendered = render("starts $e^{i\\pi} and stops", 60, Theme::default());
        let output = text(&rendered);
        assert!(output.contains("$"), "{output}");
        assert!(output.contains("and stops"), "{output}");
    }

    #[test]
    fn renders_inline_and_display_math() {
        let output = text(&render(
            "Inline $x^2 + y_1$ and display:\n\n$$\\frac{a+b}{c} \\le \\sqrt{x} \\to \\infty$$",
            80,
            Theme::default(),
        ));
        assert!(output.contains("Inline"), "{output}");
        // Without a graphics protocol inline math is flattened to one row.
        assert!(output.contains("x^2 + y_1"), "{output}");
        assert!(!output.contains("$x^2"), "{output}");
        assert!(output.contains("a + b"));
        assert!(output.contains("───────"));
        assert!(output.contains("≤"));
        assert!(output.contains("√x"));
        assert!(output.contains("→ ∞"));
    }

    #[test]
    fn inline_math_stays_on_one_line() {
        let rendered = render("before $x^2$ after", 80, Theme::default());
        let output = text(&rendered);
        assert_eq!(output.lines().count(), 1, "{output}");
        assert!(output.contains("before x^2 after"), "{output}");
    }

    #[test]
    fn inline_math_is_not_flattened() {
        let rendered = render("value $\\frac{a+b}{c}$ end", 80, Theme::default());
        let output = text(&rendered);
        assert_eq!(output.lines().count(), 1, "{output}");
        assert!(output.contains("value (a+b)/c end"), "{output}");
    }

    #[test]
    fn inline_math_off_keeps_the_tex_source() {
        assert_eq!(
            text(&render_raw("before $x^2$ after", 80, Theme::default())),
            "  before $x^2$ after"
        );
    }

    #[test]
    fn shell_variables_are_not_treated_as_math() {
        let output = text(&render("echo $PATH and $HOME", 80, Theme::default()));
        assert!(output.contains("$PATH and $HOME"), "{output}");
    }

    #[test]
    fn math_off_renders_display_math_as_tex() {
        let output = text(&render_raw(
            "before\n\n$$\nx^a+y^b=z^c\n$$\n\nafter",
            60,
            Theme::default(),
        ));
        assert!(output.contains("$$x^a+y^b=z^c$$"), "{output}");
        assert!(output.contains("before"), "{output}");
        assert!(output.contains("after"), "{output}");
    }

    #[test]
    fn math_off_keeps_display_math_literal() {
        assert_eq!(raw_math_lines(r"x^a+y^b=z^c", 80), vec![r"$$x^a+y^b=z^c$$"]);
        let wrapped = raw_math_lines(&"x+y".repeat(10), 12);
        assert!(
            wrapped.iter().all(|line| glyphs::width(line) <= 12),
            "{wrapped:?}"
        );
        assert_eq!(wrapped.concat(), format!("$${}$$", "x+y".repeat(10)));
    }

    #[test]
    fn math_text_color_buckets_by_lightness_so_cache_keys_stay_stable() {
        // The ink is part of the in-memory encoded-image key, so two light
        // themes must agree and two dark themes must agree; otherwise browsing
        // colorschemes re-encodes every formula for each palette.
        let light = |normal: Color| Theme {
            background: Some(Color::Rgb(250, 250, 250)),
            normal: Some(normal),
            ..Theme::default()
        };
        let dark = |normal: Color| Theme {
            background: Some(Color::Rgb(24, 26, 31)),
            normal: Some(normal),
            ..Theme::default()
        };
        assert_eq!(
            math_text_color(light(Color::Rgb(76, 79, 105))),
            math_text_color(light(Color::Rgb(31, 35, 40)))
        );
        assert!(math_text_color(light(Color::Rgb(76, 79, 105))).is_some());
        assert_eq!(
            math_text_color(dark(Color::Rgb(205, 214, 244))),
            math_text_color(dark(Color::Rgb(248, 248, 242)))
        );
    }

    #[test]
    fn inline_image_marker_spaces_are_skipped_once() {
        let rest = " ".repeat(4);
        assert_eq!(skip_placeholder(&rest, 4), "");
        assert_eq!(skip_placeholder("    next", 4), "next");
        // A short remainder (for example a clipped placeholder) is consumed
        // whole rather than panicking.
        assert_eq!(skip_placeholder("  ", 4), "");
    }

    #[test]
    fn wraps_styled_text_without_exceeding_width() {
        let theme = Theme::default();
        let rendered = render("word ".repeat(40).trim(), 30, theme);
        assert!(rendered.iter().all(|line| line.width() <= 30));
    }

    #[test]
    fn table_columns_stay_within_width() {
        let rendered = render(
            "| a | b |\n| - | - |\n| a very long cell | another long cell |",
            40,
            Theme::default(),
        );
        assert!(rendered.iter().all(|line| line.width() <= 40));
        let output = text(&rendered);
        assert!(output.contains("a very long"));
    }

    #[test]
    fn links_and_images_inside_table_cells_stay_in_the_cell() {
        let rendered = render(
            "| name | link |\n| - | - |\n| docs | [site](https://e.com) |\n| pic | ![alt](a.png) |",
            80,
            Theme::default(),
        );
        let output = text(&rendered);
        assert!(output.contains("site (https://e.com)"));
        assert!(output.contains("🖼 alt (a.png)"));
        assert!(rendered.iter().all(|line| line.width() <= 80));
    }

    #[test]
    fn display_math_inside_a_table_cell_stays_in_the_row() {
        let rendered = render(
            "| a | b |\n| - | - |\n| $$x^2$$ | y |",
            40,
            Theme::default(),
        );
        let output = text(&rendered);
        assert!(output.contains("$$x^2$$"), "{output}");
        assert!(output.contains("│ a"), "{output}");
        // The formula must not leak above the table as standalone lines.
        assert_eq!(rendered.len(), 3, "{output}");
    }

    #[test]
    fn math_inside_table_cells_falls_back_to_the_literal_source() {
        // Without a ready image the cell shows the original TeX, not an ASCII
        // paraphrase that loses the formula.
        let rendered = render(
            "| formula | value |\n| - | - |\n| $x^2$ | $\\frac{a}{b}$ |",
            60,
            Theme::default(),
        );
        let output = text(&rendered);
        assert!(output.contains("$x^2$"), "{output}");
        assert!(output.contains("$\\frac{a}{b}$"), "{output}");
        assert!(rendered.iter().all(|line| line.width() <= 60));
    }

    #[test]
    fn code_blocks_keep_their_list_marker() {
        let output = text(&render(
            "- item\n\n  ```rust\n  fn main() {}\n  ```",
            50,
            Theme::default(),
        ));
        assert!(output.contains("• ─── rust"));
        assert!(output.contains("fn main() {}"));
        // The source is copied clean: no `│` gutter leaks into the code rows.
        assert!(!output.contains("│ fn main() {}"), "{output}");
    }

    #[test]
    fn mermaid_blocks_fall_back_to_their_source() {
        let source = "```mermaid\nflowchart LR\n  A-->B\n```";
        // Without a graphics backend there is nothing to paint, so the block
        // keeps its fence and highlighted source.
        for images in [false, true] {
            let rendered =
                render_with_indent_detailed(source, 60, Theme::default(), "  ", images, None);
            let output = text(&rendered.lines);
            assert!(output.contains("─── mermaid"), "{output}");
            assert!(output.contains("flowchart LR"), "{output}");
            assert!(output.contains("A-->B"), "{output}");
            assert!(rendered.images.is_empty(), "{output}");
        }
    }

    #[test]
    fn mermaid_source_is_buffered_until_the_fence_closes() {
        // A partially streamed chart must not be drawn line by line: nothing is
        // emitted for the body before the closing fence arrives.
        let mut renderer = Renderer::new(60, Theme::default(), "  ", true, false, None);
        renderer.run("```mermaid\nflowchart LR\n");
        let partial = text(&renderer.lines);
        assert!(!partial.contains("flowchart LR"), "{partial}");

        let complete = text(&renderer.finish().lines);
        assert!(complete.contains("flowchart LR"), "{complete}");
    }

    #[test]
    fn inline_dollars_from_shell_snippets_stay_literal() {
        let output = text(&render(
            "Use $PATH and $HOME here, but see $x$ and $E = mc^2$.",
            80,
            Theme::default(),
        ));
        assert!(output.contains("$PATH and $HOME"), "{output}");
        // Real math is rendered even when the terminal has no image support.
        assert!(output.contains("see x and"), "{output}");
        assert!(output.contains("E = mc^2"), "{output}");
        assert!(!output.contains("$x$"), "{output}");
    }

    #[test]
    fn display_math_wraps_to_the_pane() {
        let rendered = render(
            "$$a + b + c + d + e + f + g + h + i + j + k + l + m$$",
            20,
            Theme::default(),
        );
        assert!(rendered.iter().all(|line| line.width() <= 20));
    }

    #[test]
    fn display_math_uses_two_dimensional_layout() {
        let cases = [
            ("\\frac{a+b}{c}", vec!["a + b", "───────", "c"]),
            ("\\sqrt{\\frac{a}{b}}", vec!["√", "─"]),
            (
                "\\begin{pmatrix} a & b \\\\ c & d \\end{pmatrix}",
                vec!["⎛", "⎞", "⎝", "⎠"],
            ),
            (
                "\\lim_{x \\to 0} \\frac{\\sin x}{x} = 1",
                vec!["lim", "x → 0", "sin x"],
            ),
            ("\\sum_{i=1}^{n} i", vec!["∑", "i = 1"]),
            ("\\int_0^1 x^2 \\, dx", vec!["∫", "0", "1", "x"]),
            ("\\left( \\frac{a}{b} \\right)", vec!["⎛", "⎞"]),
        ];
        for (formula, needles) in cases {
            let rendered = render(&format!("$${formula}$$"), 80, Theme::default());
            assert!(
                rendered.iter().all(|line| glyphs::line_width(line) <= 80),
                "{formula} exceeded the pane"
            );
            let output = text(&rendered);
            for needle in needles {
                assert!(output.contains(needle), "{formula}\n{output}");
            }
        }
    }

    #[test]
    fn display_math_inserts_tex_spacing() {
        let output = text(&render("$$E=mc^2, \\quad x=-1$$", 40, Theme::default()));
        assert!(output.contains("E = mc"), "{output}");
        assert!(!output.contains('²'), "{output}");
        assert!(output.contains("x = -1"), "{output}");
    }

    #[test]
    fn display_math_renders_alignment_environments() {
        let aligned = text(&render(
            "$$\\begin{aligned} x &= 1 \\\\ 100 &= 2 \\end{aligned}$$",
            60,
            Theme::default(),
        ));
        assert!(aligned.contains("  x = 1"), "{aligned}");
        assert!(aligned.contains("100 = 2"), "{aligned}");

        let cases = text(&render(
            "$$\\begin{cases} x & x > 0 \\\\ -x & x \\le 0 \\end{cases}$$",
            60,
            Theme::default(),
        ));
        assert!(cases.contains('⎧'), "{cases}");
        assert!(cases.contains('⎩'), "{cases}");
        assert!(cases.contains("x > 0"), "{cases}");
        assert!(cases.contains("x ≤ 0"), "{cases}");
    }

    #[test]
    fn tex_bracket_delimiters_render_as_math() {
        let inline = text(&render(r"Inline \(x^2 + y^2\) here.", 60, Theme::default()));
        assert!(inline.contains("x^2 + y^2"), "{inline}");
        assert!(!inline.contains("\\("), "{inline}");

        let display = text(&render("\\[\n\\frac{a}{b}\n\\]", 40, Theme::default()));
        assert!(display.contains('─'), "{display}");
        assert!(!display.contains("\\["), "{display}");

        // Fenced blocks, inline code and an escaped backslash stay literal.
        let fenced = text(&render(
            "```\n\\(x\\) and \\[y\\]\n```",
            60,
            Theme::default(),
        ));
        assert!(fenced.contains("\\(x\\)"), "{fenced}");
        assert!(fenced.contains("\\[y\\]"), "{fenced}");

        let code = text(&render(r"Use `\(x\)` literally.", 60, Theme::default()));
        assert!(code.contains(r"\(x\)"), "{code}");

        let escaped = text(&render(r"A literal \\(not math\\).", 60, Theme::default()));
        assert!(escaped.contains(r"\(not math\)"), "{escaped}");
    }

    #[test]
    fn math_layout_fits_the_pane_in_both_width_tables() {
        // East-asian-ambiguous runes (`─ │ √ ⏟ ∑`) are one cell in a Western
        // font and two in a CJK one. Every rule is built from the measured
        // width, so the layout must stay inside the pane either way.
        let cases = [
            r"\frac{\partial L}{\partial w} = \sum_{i=1}^{n} x_i",
            r"\int_0^1 x^2 \, dx = \frac{1}{3}",
            r"\begin{pmatrix} a & b \\ c & d \end{pmatrix}",
            r"e^{i\pi} + 1 = 0",
            r"\left( \frac{a}{b} \right)^2",
            r"\begin{cases} x & x > 0 \\ -x & x \le 0 \end{cases}",
            r"\boxed{E = mc^2} + \underbrace{a+b}_{c}",
            r"\sqrt[3]{x} + \overline{AB} + \hat{x} + \vec{v}",
            r"中文字符 + x^2",
            r"\text{hello world} = \mathrm{d}x",
            r"\lim_{x \to \infty} \frac{1}{x} = 0",
        ];
        for ambiguous in [false, true] {
            glyphs::with_ambiguous_wide(ambiguous, || {
                for case in cases {
                    for width in [8usize, 12, 20, 30, 40, 60, 80] {
                        let rendered = render(&format!("$${case}$$"), width, Theme::default());
                        for line in &rendered {
                            let output: String = line
                                .spans
                                .iter()
                                .map(|span| span.content.as_ref())
                                .collect();
                            assert!(
                                glyphs::line_width(line) <= width,
                                "ambig={ambiguous} width={width} case={case}: {output:?}"
                            );
                        }
                    }
                }
            });
        }
    }

    #[test]
    fn math_symbols_ignore_the_decorative_glyph_set() {
        // `\square` and `\bullet` are maths, not list bullets. Translating
        // them with the ASCII decoration set turned a square into `o`.
        glyphs::with_set(eix_core::GlyphMode::Ascii, || {
            let output = text(&render(r"$$\square + \bullet$$", 40, Theme::default()));
            assert!(output.contains('□'), "{output}");
            assert!(output.contains('•'), "{output}");
        });
    }
}
