//! Vim-style side-by-side diff rows and rendering.
//!
//! The daemon sends unified diffs (`-`/`+`/context lines). For display we pair
//! each run of deletions with the corresponding additions, so the old file is
//! on the left and the new file is on the right. File and hunk headers stay
//! full-width so multi-file patches (and the review checkbox) stay legible.

use super::glyphs;
use eix_core::HunkInfo;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

use super::syntax::{luminance, CodeHighlighter};
use super::theme::{self, Depth, Slot, Theme};

/// Column divider between the old and new side of a side-by-side diff.
fn separator() -> &'static str {
    glyphs::split_sep()
}
const MIN_TEXT_WIDTH: usize = 6;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum DiffRow {
    /// A hunk header. `index` is set when the header maps to a selectable hunk.
    Hunk {
        index: Option<usize>,
        header: String,
    },
    /// A file boundary from a multi-file unified diff.
    File(String),
    /// A non-diff line, e.g. "diff omitted" for a huge file.
    Meta(String),
    /// One aligned row. Either side can be empty.
    Line {
        old_no: Option<usize>,
        new_no: Option<usize>,
        old: Option<String>,
        new: Option<String>,
    },
}

/// Syntax highlighting for a whole unified diff shown in the read-only text
/// overlay, one row per input line so the caller's scroll offsets stay valid.
///
/// Unlike the side-by-side renderer there is a single column, so deletions and
/// additions are tinted instead of placed next to each other. Each side keeps
/// its own parser state: the left field consumes `-` and context lines, the
/// right one `+` and context lines, and both restart at every file header.
pub(super) fn highlight_diff(
    lines: &[String],
    path_hint: Option<&str>,
    theme: Theme,
    base: Color,
) -> Vec<Line<'static>> {
    let depth = theme::depth();
    let plain = depth == Depth::Plain;
    let (add_bg, delete_bg) = diff_backgrounds(base, theme, depth);
    // Semantic slots through the depth ladder: a preset overrides the slot, and
    // the terminal's own capability decides whether it becomes RGB, a 256/16
    // index, or no colour at all. `Reset` is "whatever the terminal uses", so a
    // monochrome session sees no hue from this file at all.
    let body = if plain {
        Color::Reset
    } else {
        theme.slot_color(Slot::Text, depth)
    };
    let ink = |slot: Slot| {
        if plain {
            body
        } else {
            theme.paint(slot, depth).unwrap_or(body)
        }
    };
    let text_fg = body;
    let muted = ink(Slot::TextMuted);
    let add_fg = ink(Slot::DiffAddFg);
    let delete_fg = ink(Slot::DiffDeleteFg);
    let header_fg = ink(Slot::Accent);
    // An untracked file is shown as bare `+`-prefixed contents, so the caller
    // passes its path; tracked diffs name their file in the headers below.
    let mut old = path_hint.map(|path| CodeHighlighter::new(path, theme));
    let mut new = path_hint.map(|path| CodeHighlighter::new(path, theme));
    let mut rows = Vec::with_capacity(lines.len());
    for raw in lines {
        let expanded = raw.replace('\t', "    ");
        let line = expanded.as_str();
        // File header for one untracked file, written by the git changes window
        // as `── ? src/a.rs`; the path is what the highlighter needs.
        if let Some(rest) = line.strip_prefix(glyphs::file_header()) {
            if let Some(path) = rest.split_whitespace().last() {
                old = Some(CodeHighlighter::new(path, theme));
                new = Some(CodeHighlighter::new(path, theme));
            }
            rows.push(plain_row(
                line,
                Style::default().fg(header_fg).add_modifier(Modifier::BOLD),
                base,
            ));
            continue;
        }
        if let Some(rest) = line.strip_prefix("--- ") {
            reset_highlighters(&mut old, &mut new, rest, theme);
            rows.push(plain_row(line, Style::default().fg(delete_fg), base));
            continue;
        }
        if let Some(rest) = line.strip_prefix("+++ ") {
            reset_highlighters(&mut old, &mut new, rest, theme);
            rows.push(plain_row(line, Style::default().fg(add_fg), base));
            continue;
        }
        if line.starts_with("@@") {
            rows.push(plain_row(line, Style::default().fg(header_fg), base));
            continue;
        }
        if is_meta_line(line) {
            rows.push(plain_row(line, Style::default().fg(muted), base));
            continue;
        }
        let Some(marker) = line.chars().next() else {
            rows.push(plain_row(line, Style::default().fg(text_fg), base));
            continue;
        };
        // The marker is a char, not a byte: a diff line can start with a
        // multi-byte character (`马…`), and slicing at index 1 would panic
        // inside it. Skip exactly the marker's own length.
        let text = &line[marker.len_utf8()..];
        let (marker_fg, background, highlighter) = match marker {
            '+' => (
                if plain { text_fg } else { add_fg },
                if plain { base } else { add_bg },
                Some(&mut new),
            ),
            '-' => (
                if plain { text_fg } else { delete_fg },
                if plain { base } else { delete_bg },
                Some(&mut old),
            ),
            ' ' => {
                // A context line feeds both sides so neither parser drifts.
                if let Some(old) = old.as_mut() {
                    old.spans(text);
                }
                (muted, base, Some(&mut new))
            }
            // Not diff syntax at all, e.g. "git diff failed".
            _ => {
                rows.push(plain_row(line, Style::default().fg(text_fg), base));
                continue;
            }
        };
        let mut spans = Vec::new();
        spans.push(Span::styled(
            marker.to_string(),
            Style::default().fg(marker_fg).bg(background),
        ));
        // In plain mode the syntax colours would be invisible anyway; keep the
        // body ink so the marker stays the only difference.
        let body = if plain { None } else { highlighter };
        spans.extend(content_spans(body, text, text_fg, background));
        rows.push(Line::from(spans));
    }
    rows
}

fn reset_highlighters(
    old: &mut Option<CodeHighlighter>,
    new: &mut Option<CodeHighlighter>,
    header_path: &str,
    theme: Theme,
) {
    let path = diff_file_name(header_path);
    if path.is_empty() || path == "/dev/null" {
        return;
    }
    *old = Some(CodeHighlighter::new(&path, theme));
    *new = Some(CodeHighlighter::new(&path, theme));
}

fn is_meta_line(line: &str) -> bool {
    const PREFIXES: [&str; 13] = [
        "diff --git ",
        "index ",
        "new file mode ",
        "deleted file mode ",
        "old mode ",
        "new mode ",
        "similarity index ",
        "rename from ",
        "rename to ",
        "copy from ",
        "copy to ",
        "Binary files ",
        "\\ No newline",
    ];
    PREFIXES.iter().any(|prefix| line.starts_with(prefix))
}

fn plain_row(text: &str, style: Style, base: Color) -> Line<'static> {
    Line::from(Span::styled(text.to_string(), style.bg(base)))
}

fn content_spans(
    highlighter: Option<&mut Option<CodeHighlighter>>,
    text: &str,
    fallback: Color,
    background: Color,
) -> Vec<Span<'static>> {
    let Some(highlighter) = highlighter.and_then(Option::as_mut) else {
        return vec![Span::styled(
            text.to_string(),
            Style::default().fg(fallback).bg(background),
        )];
    };
    highlighter
        .spans(text)
        .into_iter()
        .map(|span| Span::styled(span.content.into_owned(), span.style.bg(background)))
        .collect()
}

/// Build aligned rows for a review card. Hunk previews are authoritative when
/// present; otherwise parse the raw unified diff.
pub(super) fn rows(hunks: &[HunkInfo], diff: Option<&str>) -> Vec<DiffRow> {
    if !hunks.is_empty() {
        let mut rows = Vec::new();
        for (index, hunk) in hunks.iter().enumerate() {
            rows.push(DiffRow::Hunk {
                index: Some(index),
                header: match hunk.path.as_deref() {
                    Some(path) if !path.is_empty() => {
                        format!("{path} · {}", hunk.header)
                    }
                    _ => hunk.header.clone(),
                },
            });
            let body = hunk_body(hunk);
            let (old_start, new_start) = parse_header(&hunk.header)
                .map(|header| (header.old_start, header.new_start))
                .unwrap_or((1, 1));
            push_lines(&mut rows, &body, old_start, new_start);
        }
        return rows;
    }
    let Some(diff) = diff else {
        return Vec::new();
    };
    parse_unified(diff)
}

/// First display row of every hunk, for `[`/`]` navigation.
pub(super) fn hunk_offsets(hunks: &[HunkInfo]) -> Vec<usize> {
    let mut offsets = Vec::with_capacity(hunks.len());
    let mut line = 0;
    for hunk in hunks {
        offsets.push(line);
        line += 1 + body_row_count(hunk);
    }
    offsets
}

fn body_row_count(hunk: &HunkInfo) -> usize {
    let body = hunk_body(hunk);
    let (old_start, new_start) = parse_header(&hunk.header)
        .map(|header| (header.old_start, header.new_start))
        .unwrap_or((1, 1));
    let mut rows = Vec::new();
    push_lines(&mut rows, &body, old_start, new_start);
    rows.len()
}

fn hunk_body(hunk: &HunkInfo) -> Vec<&str> {
    let mut lines: Vec<&str> = hunk.lines.iter().map(String::as_str).collect();
    if lines.first().is_some_and(|line| line.starts_with("@@")) {
        lines.remove(0);
    }
    lines
}

fn parse_unified(diff: &str) -> Vec<DiffRow> {
    let mut rows = Vec::new();
    let mut current: Option<HunkHeader> = None;
    let mut old_left = 0;
    let mut new_left = 0;
    let mut body: Vec<&str> = Vec::new();
    let mut old_path: Option<String> = None;
    for line in diff.lines() {
        if line.starts_with("@@") {
            flush_hunk(&mut rows, &mut body, current);
            match parse_header(line) {
                Some(header) => {
                    rows.push(DiffRow::Hunk {
                        index: None,
                        header: line.to_string(),
                    });
                    old_left = header.old_count;
                    new_left = header.new_count;
                    current = Some(header);
                }
                None => {
                    rows.push(DiffRow::Meta(line.to_string()));
                    current = None;
                }
            }
            continue;
        }
        if current.is_some() && (old_left > 0 || new_left > 0) {
            body.push(line);
            match line.chars().next() {
                Some(' ') => {
                    old_left = old_left.saturating_sub(1);
                    new_left = new_left.saturating_sub(1);
                }
                Some('-') => old_left = old_left.saturating_sub(1),
                Some('+') => new_left = new_left.saturating_sub(1),
                _ => {}
            }
            continue;
        }
        if current.is_some() {
            flush_hunk(&mut rows, &mut body, current);
            current = None;
        }
        if let Some(path) = line.strip_prefix("--- ") {
            old_path = Some(diff_file_name(path));
            continue;
        }
        if let Some(path) = line.strip_prefix("+++ ") {
            let new_path = diff_file_name(path);
            let path = if new_path == "/dev/null" {
                old_path.take()
            } else {
                old_path = None;
                Some(new_path)
            };
            if let Some(path) = path.filter(|path| !path.is_empty() && path != "/dev/null") {
                rows.push(DiffRow::File(path));
            }
            continue;
        }
        if !line.starts_with("diff --git")
            && !line.starts_with("index ")
            && !line.starts_with("---")
            && !line.starts_with("+++")
            && !line.trim().is_empty()
        {
            rows.push(DiffRow::Meta(line.to_string()));
        }
    }
    flush_hunk(&mut rows, &mut body, current);
    rows
}

/// Strip the `a/` / `b/` prefix and any trailing timestamp from a unified-diff
/// file header. Quoted paths are left untouched.
fn diff_file_name(raw: &str) -> String {
    let raw = raw.split('\t').next().unwrap_or(raw).trim();
    raw.strip_prefix("a/")
        .or_else(|| raw.strip_prefix("b/"))
        .unwrap_or(raw)
        .to_string()
}

fn flush_hunk(rows: &mut Vec<DiffRow>, body: &mut Vec<&str>, header: Option<HunkHeader>) {
    if let Some(header) = header {
        if !body.is_empty() {
            push_lines(rows, body, header.old_start, header.new_start);
            body.clear();
        }
    }
}

#[derive(Clone, Copy)]
struct HunkHeader {
    old_start: usize,
    new_start: usize,
    old_count: usize,
    new_count: usize,
}

fn parse_header(header: &str) -> Option<HunkHeader> {
    let mut parts = header.split_whitespace();
    if parts.next()? != "@@" {
        return None;
    }
    let old = parts.next()?.strip_prefix('-')?;
    let new = parts.next()?.strip_prefix('+')?;
    let (old_start, old_count) = parse_range(old);
    let (new_start, new_count) = parse_range(new);
    Some(HunkHeader {
        old_start,
        new_start,
        old_count,
        new_count,
    })
}

fn parse_range(range: &str) -> (usize, usize) {
    let mut parts = range.split(',');
    let start = parts
        .next()
        .and_then(|value| value.parse().ok())
        .unwrap_or(1);
    let count = parts
        .next()
        .and_then(|value| value.parse().ok())
        .unwrap_or(1);
    (start, count)
}

fn push_lines(rows: &mut Vec<DiffRow>, lines: &[&str], old_start: usize, new_start: usize) {
    let mut old_no = old_start;
    let mut new_no = new_start;
    let mut deletions: Vec<(usize, String)> = Vec::new();
    let mut additions: Vec<(usize, String)> = Vec::new();

    for line in lines {
        let mut chars = line.chars();
        let sign = chars.next();
        let text = chars.as_str();
        match sign {
            Some(' ') => {
                flush_changes(rows, &mut deletions, &mut additions);
                rows.push(DiffRow::Line {
                    old_no: Some(old_no),
                    new_no: Some(new_no),
                    old: Some(text.to_string()),
                    new: Some(text.to_string()),
                });
                old_no += 1;
                new_no += 1;
            }
            Some('-') => {
                deletions.push((old_no, text.to_string()));
                old_no += 1;
            }
            Some('+') => {
                additions.push((new_no, text.to_string()));
                new_no += 1;
            }
            // "\ No newline at end of file" has no side-by-side content.
            Some('\\') => {}
            // Be forgiving of a diff that lost its leading context space.
            None => {
                flush_changes(rows, &mut deletions, &mut additions);
                rows.push(DiffRow::Line {
                    old_no: Some(old_no),
                    new_no: Some(new_no),
                    old: Some(String::new()),
                    new: Some(String::new()),
                });
                old_no += 1;
                new_no += 1;
            }
            Some(_) => {
                flush_changes(rows, &mut deletions, &mut additions);
                rows.push(DiffRow::Meta(line.to_string()));
            }
        }
    }
    flush_changes(rows, &mut deletions, &mut additions);
}

fn flush_changes(
    rows: &mut Vec<DiffRow>,
    deletions: &mut Vec<(usize, String)>,
    additions: &mut Vec<(usize, String)>,
) {
    let paired = deletions.len().max(additions.len());
    for index in 0..paired {
        let (old_no, old) = deletions
            .get(index)
            .map(|(number, text)| (Some(*number), Some(text.clone())))
            .unwrap_or((None, None));
        let (new_no, new) = additions
            .get(index)
            .map(|(number, text)| (Some(*number), Some(text.clone())))
            .unwrap_or((None, None));
        rows.push(DiffRow::Line {
            old_no,
            new_no,
            old,
            new,
        });
    }
    deletions.clear();
    additions.clear();
}

/// Background used by transcript diff blocks. Presets normally set a real
/// background; when they only set body text, infer the terminal polarity so
/// syntax colors and the green/red tints agree.
pub(super) fn base_background(theme: Theme) -> Color {
    theme.background.or(theme.panel).unwrap_or_else(|| {
        if theme.normal.is_some_and(|color| luminance(color) < 0.4) {
            Color::White
        } else {
            Color::Black
        }
    })
}

/// Base for diff rows. The inherit theme has no palette of its own, so diffs
/// keep the terminal background instead of painting an opaque one.
pub(super) fn diff_base(theme: Theme) -> Color {
    if theme == Theme::default() {
        Color::Reset
    } else {
        base_background(theme)
    }
}

fn layout(rows: &[DiffRow], width: usize, indent: &str) -> Option<(usize, usize)> {
    let indent_width = glyphs::width(indent);
    let available = width.saturating_sub(indent_width);
    let separator_width = glyphs::width(separator());
    let col_width = available.saturating_sub(separator_width) / 2;
    let max_no = rows
        .iter()
        .filter_map(|row| match row {
            DiffRow::Line {
                old_no: Some(old),
                new_no: Some(new),
                ..
            } => Some((*old).max(*new)),
            DiffRow::Line {
                old_no: Some(old), ..
            } => Some(*old),
            DiffRow::Line {
                new_no: Some(new), ..
            } => Some(*new),
            _ => None,
        })
        .max()
        .unwrap_or(0);
    let num_width = max_no.to_string().len().max(3);
    // "number space marker space"
    let prefix_width = num_width + 3;
    let text_width = col_width.saturating_sub(prefix_width);
    (text_width >= MIN_TEXT_WIDTH).then_some((num_width, text_width))
}

/// Renders aligned rows with one stateful syntax highlighter per side.
pub(super) struct DiffRenderer {
    indent: String,
    theme: Theme,
    base_bg: Color,
    add_bg: Color,
    delete_bg: Color,
    num_width: usize,
    text_width: usize,
    full_width: usize,
    old_highlighter: CodeHighlighter,
    new_highlighter: CodeHighlighter,
}

impl DiffRenderer {
    /// Whether both sides can get a readable code column at this width.
    pub(super) fn can_render(rows: &[DiffRow], width: usize, indent: &str) -> bool {
        layout(rows, width, indent).is_some()
    }

    /// `None` when the width cannot give both sides a readable code column.
    pub(super) fn new(
        rows: &[DiffRow],
        width: usize,
        path: &str,
        theme: Theme,
        indent: &str,
        base_bg: Color,
    ) -> Option<Self> {
        let (num_width, text_width) = layout(rows, width, indent)?;
        let (add_bg, delete_bg) = diff_backgrounds(base_bg, theme, theme::depth());
        Some(Self {
            indent: indent.to_string(),
            theme,
            base_bg,
            add_bg,
            delete_bg,
            num_width,
            text_width,
            full_width: width.saturating_sub(glyphs::width(indent)),
            old_highlighter: CodeHighlighter::new(path, theme),
            new_highlighter: CodeHighlighter::new(path, theme),
        })
    }

    pub(super) fn render(
        &mut self,
        rows: &[DiffRow],
        interactive: bool,
        selected: &[bool],
        cursor: usize,
    ) -> Vec<Line<'static>> {
        rows.iter()
            .map(|row| match row {
                DiffRow::Hunk { index, header } => {
                    self.hunk_line(*index, header, interactive, selected, cursor)
                }
                DiffRow::File(path) => {
                    // Multi-file patches can mix languages; switch the
                    // stateful highlighters at every file boundary.
                    self.old_highlighter = CodeHighlighter::new(path, self.theme);
                    self.new_highlighter = CodeHighlighter::new(path, self.theme);
                    self.file_line(path)
                }
                DiffRow::Meta(text) => self.meta_line(text),
                DiffRow::Line {
                    old_no,
                    new_no,
                    old,
                    new,
                } => self.line_row(*old_no, *new_no, old.as_deref(), new.as_deref()),
            })
            .collect()
    }

    fn hunk_line(
        &self,
        index: Option<usize>,
        header: &str,
        interactive: bool,
        selected: &[bool],
        cursor: usize,
    ) -> Line<'static> {
        let (text, style) = if interactive {
            let focused = index == Some(cursor);
            let checked = index
                .and_then(|index| selected.get(index).copied())
                .unwrap_or(true);
            let marker = if focused {
                glyphs::pick("▸ ", "> ")
            } else {
                "  "
            };
            let check = if checked { "[x] " } else { "[ ] " };
            let style = if focused {
                Style::default()
                    .fg(self.theme.slot_color(Slot::Warning, theme::depth()))
                    .add_modifier(Modifier::BOLD)
            } else if checked {
                Style::default().fg(self.theme.slot_color(Slot::Accent, theme::depth()))
            } else {
                Style::default().fg(self.theme.slot_color(Slot::TextMuted, theme::depth()))
            };
            (format!("{marker}{check}{header}"), style)
        } else {
            (
                header.to_string(),
                Style::default().fg(self.theme.slot_color(Slot::Accent, theme::depth())),
            )
        };
        self.full_line(&text, style)
    }

    fn file_line(&self, path: &str) -> Line<'static> {
        self.full_line(
            &format!("{}{path}", glyphs::file_header()),
            Style::default()
                .fg(self.theme.slot_color(Slot::Accent, theme::depth()))
                .add_modifier(Modifier::BOLD),
        )
    }

    fn meta_line(&self, text: &str) -> Line<'static> {
        self.full_line(
            text,
            Style::default().fg(self.theme.slot_color(Slot::TextMuted, theme::depth())),
        )
    }

    fn full_line(&self, text: &str, style: Style) -> Line<'static> {
        let text = truncate_cells(text, self.full_width);
        let text = pad_to(&text, self.full_width);
        Line::from(vec![
            Span::styled(self.indent.clone(), Style::default().bg(self.base_bg)),
            Span::styled(text, style.bg(self.base_bg)),
        ])
    }

    fn line_row(
        &mut self,
        old_no: Option<usize>,
        new_no: Option<usize>,
        old: Option<&str>,
        new: Option<&str>,
    ) -> Line<'static> {
        let old_changed = old.is_some() && new != old;
        let new_changed = new.is_some() && old != new;
        let old_bg = if old_changed {
            self.delete_bg
        } else {
            self.base_bg
        };
        let new_bg = if new_changed {
            self.add_bg
        } else {
            self.base_bg
        };

        let mut spans = vec![Span::styled(
            self.indent.clone(),
            Style::default().bg(self.base_bg),
        )];
        spans.extend(side_spans(
            &mut self.old_highlighter,
            old_no,
            if old_changed { "-" } else { " " },
            old,
            old_bg,
            self.num_width,
            self.text_width,
            self.theme,
        ));
        spans.push(Span::styled(
            separator(),
            Style::default()
                .fg(self.theme.slot_color(Slot::TextMuted, theme::depth()))
                .bg(self.base_bg),
        ));
        spans.extend(side_spans(
            &mut self.new_highlighter,
            new_no,
            if new_changed { "+" } else { " " },
            new,
            new_bg,
            self.num_width,
            self.text_width,
            self.theme,
        ));
        Line::from(spans)
    }
}

#[allow(clippy::too_many_arguments)]
fn side_spans(
    highlighter: &mut CodeHighlighter,
    number: Option<usize>,
    marker: &'static str,
    text: Option<&str>,
    background: Color,
    num_width: usize,
    text_width: usize,
    theme: Theme,
) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    let Some(text) = text else {
        spans.push(Span::styled(
            " ".repeat(num_width + 3 + text_width),
            Style::default().bg(background),
        ));
        return spans;
    };
    let number = number
        .map(|number| format!("{number:>num_width$}"))
        .unwrap_or_else(|| " ".repeat(num_width));
    let marker_color = if marker == "-" {
        theme.slot_color(Slot::DiffDeleteFg, theme::depth())
    } else if marker == "+" {
        theme.slot_color(Slot::DiffAddFg, theme::depth())
    } else {
        theme.slot_color(Slot::TextMuted, theme::depth())
    };
    spans.push(Span::styled(
        format!("{number} "),
        Style::default()
            .fg(theme.slot_color(Slot::TextMuted, theme::depth()))
            .bg(background),
    ));
    spans.push(Span::styled(
        marker,
        Style::default().fg(marker_color).bg(background),
    ));
    spans.push(Span::styled(" ", Style::default().bg(background)));

    let expanded = text.replace('\t', "    ");
    let mut used = 0;
    for span in highlighter.spans(&expanded) {
        if used >= text_width {
            break;
        }
        let content = span.content.into_owned();
        let width = glyphs::width(content.as_str());
        if used + width <= text_width {
            used += width;
            spans.push(Span::styled(content, span.style.bg(background)));
            continue;
        }
        let remaining = text_width - used;
        let mut clipped = take_cells(&content, remaining.saturating_sub(1));
        clipped.push('…');
        used += glyphs::width(clipped.as_str());
        spans.push(Span::styled(clipped, span.style.bg(background)));
        break;
    }
    if used < text_width {
        spans.push(Span::styled(
            " ".repeat(text_width - used),
            Style::default().bg(background),
        ));
    }
    spans
}

/// Row tint for added and deleted lines.
///
/// The tint comes from the semantic slots, so a page that is dark gets the dark
/// pair and a light page the light pair; the foreground stays
/// `DiffAddFg`/`DiffDeleteFg`, which a preset *can* override, because an ink is
/// readable on either. The background slots deliberately have no `[theme]` key:
/// a preset's `diff_add` is a saturated ink, and painting a row with it would
/// leave the text unreadable.
fn diff_backgrounds(base: Color, theme: Theme, depth: Depth) -> (Color, Color) {
    // A reset base means the terminal background; an opaque row would cover
    // whatever the user chose there.
    if base == Color::Reset || depth == Depth::Plain {
        return (Color::Reset, Color::Reset);
    }
    let (add, delete) = if luminance(base) > 0.6 {
        // A 16-colour terminal has no second green/red pair: the light tints
        // quantise onto `Success`(10) and `Danger`(9), so a tinted row would
        // read as status green/red. Drop the fill and let the `+`/`-` markers
        // carry the change.
        if depth == Depth::Ansi16 {
            return (Color::Reset, Color::Reset);
        }
        (Slot::DiffAddBgLight, Slot::DiffDeleteBgLight)
    } else {
        (Slot::DiffAddBg, Slot::DiffDeleteBg)
    };
    (
        theme.paint(add, depth).unwrap_or(Color::Reset),
        theme.paint(delete, depth).unwrap_or(Color::Reset),
    )
}

fn truncate_cells(text: &str, max: usize) -> String {
    glyphs::truncate(text, max)
}

fn take_cells(text: &str, max: usize) -> String {
    glyphs::take(text, max)
}

fn pad_to(text: &str, width: usize) -> String {
    glyphs::pad(text, width)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hunk(header: &str, body: &[&str]) -> HunkInfo {
        let mut lines = vec![header.to_string()];
        lines.extend(body.iter().map(|line| line.to_string()));
        HunkInfo {
            index: 0,
            header: header.to_string(),
            lines,
            path: None,
        }
    }

    fn text(line: &Line<'static>) -> String {
        line.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    #[test]
    fn pairs_deletions_and_additions_on_one_row() {
        let hunk = hunk(
            "@@ -10,3 +10,3 @@",
            &[" context", "-before", "+after", " tail"],
        );
        let rows = rows(&[hunk], None);
        assert_eq!(
            rows,
            vec![
                DiffRow::Hunk {
                    index: Some(0),
                    header: "@@ -10,3 +10,3 @@".into(),
                },
                DiffRow::Line {
                    old_no: Some(10),
                    new_no: Some(10),
                    old: Some("context".into()),
                    new: Some("context".into()),
                },
                DiffRow::Line {
                    old_no: Some(11),
                    new_no: Some(11),
                    old: Some("before".into()),
                    new: Some("after".into()),
                },
                DiffRow::Line {
                    old_no: Some(12),
                    new_no: Some(12),
                    old: Some("tail".into()),
                    new: Some("tail".into()),
                },
            ]
        );
    }

    #[test]
    fn unpaired_runs_leave_one_side_blank() {
        let hunk = hunk("@@ -1,2 +1,1 @@", &["-one", "-two", "+three"]);
        let rows = rows(&[hunk], None);
        assert_eq!(
            rows[1],
            DiffRow::Line {
                old_no: Some(1),
                new_no: Some(1),
                old: Some("one".into()),
                new: Some("three".into()),
            }
        );
        assert_eq!(
            rows[2],
            DiffRow::Line {
                old_no: Some(2),
                new_no: None,
                old: Some("two".into()),
                new: None,
            }
        );
    }

    #[test]
    fn parses_plain_unified_diff_with_file_header() {
        let diff = "\
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -1,2 +1,2 @@
-old
+new
 same
";
        let rows = rows(&[], Some(diff));
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[0], DiffRow::File("src/lib.rs".into()));
        assert_eq!(
            rows[1],
            DiffRow::Hunk {
                index: None,
                header: "@@ -1,2 +1,2 @@".into(),
            }
        );
        assert_eq!(
            rows[2],
            DiffRow::Line {
                old_no: Some(1),
                new_no: Some(1),
                old: Some("old".into()),
                new: Some("new".into()),
            }
        );
    }

    #[test]
    fn multi_file_patch_keeps_each_file_boundary() {
        let diff = "\
--- a/one.rs
+++ b/one.rs
@@ -1 +1 @@
-old one
+new one
--- a/two.rs
+++ b/two.rs
@@ -3 +3 @@
-old two
+new two
";
        let rows = rows(&[], Some(diff));
        let files: Vec<&str> = rows
            .iter()
            .filter_map(|row| match row {
                DiffRow::File(path) => Some(path.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(files, vec!["one.rs", "two.rs"]);
    }

    #[test]
    fn deletion_header_uses_the_old_path() {
        let diff = "\
--- a/old.rs
+++ /dev/null
@@ -1 +0,0 @@
-removed
";
        let rows = rows(&[], Some(diff));
        assert_eq!(rows[0], DiffRow::File("old.rs".into()));
    }

    #[test]
    fn hunk_offsets_use_aligned_row_counts() {
        let first = hunk("@@ -1,2 +1,2 @@", &["-a", "+b"]);
        let second = hunk("@@ -10,1 +10,1 @@", &[" same"]);
        assert_eq!(hunk_offsets(&[first, second]), vec![0, 2]);
        assert_eq!(
            rows(
                &[
                    hunk("@@ -1,2 +1,2 @@", &["-a", "+b"]),
                    hunk("@@ -10,1 +10,1 @@", &[" same"]),
                ],
                None
            )
            .len(),
            4
        );
    }

    #[test]
    fn renders_old_on_the_left_and_new_on_the_right() {
        let hunk = hunk("@@ -1,1 +1,1 @@", &["-let answer = 1;", "+let answer = 2;"]);
        let rows = rows(&[hunk], None);
        let mut renderer = DiffRenderer::new(
            &rows,
            100,
            "src/lib.rs",
            Theme::default(),
            "",
            Color::Rgb(20, 20, 20),
        )
        .expect("wide enough");
        let lines = renderer.render(&rows, false, &[], 0);
        let row = text(&lines[1]);
        assert!(row.contains("let answer = 1;"));
        assert!(row.contains("let answer = 2;"));
        assert!(row.find("let answer = 1;") < row.find("let answer = 2;"));
        assert!(row.contains('│'));
    }

    #[test]
    fn narrow_width_falls_back() {
        let hunk = hunk("@@ -1,1 +1,1 @@", &["-a", "+b"]);
        let rows = rows(&[hunk], None);
        assert!(DiffRenderer::new(&rows, 12, "a.rs", Theme::default(), "", Color::Black).is_none());
    }

    fn lines(raw: &[&str]) -> Vec<String> {
        raw.iter().map(|line| (*line).to_string()).collect()
    }

    fn colors(row: &Line<'static>) -> Vec<Option<Color>> {
        row.spans.iter().map(|span| span.style.fg).collect()
    }

    #[test]
    fn highlight_diff_keeps_a_row_per_line_and_tints_both_sides() {
        let raw = lines(&[
            "diff --git a/src/lib.rs b/src/lib.rs",
            "--- a/src/lib.rs",
            "+++ b/src/lib.rs",
            "@@ -1,1 +1,1 @@",
            "-let old = 1;",
            "+let new = 2;",
        ]);
        let base = Color::Rgb(18, 18, 18);
        let rows = highlight_diff(&raw, None, Theme::default(), base);
        // One row per input line keeps the overlay's scroll offsets valid.
        assert_eq!(rows.len(), raw.len());
        let (add_bg, delete_bg) = diff_backgrounds(base, Theme::default(), theme::depth());
        assert_eq!(rows[4].spans[0].content.as_ref(), "-");
        assert_eq!(rows[4].spans[0].style.bg, Some(delete_bg));
        assert_eq!(rows[5].spans[0].content.as_ref(), "+");
        assert_eq!(rows[5].spans[0].style.bg, Some(add_bg));
        // The marker is decoration; the code itself still reads as a diff.
        assert_eq!(text(&rows[4]), "-let old = 1;");
        assert_eq!(text(&rows[5]), "+let new = 2;");
    }

    #[test]
    fn reset_diff_backgrounds_do_not_tint_the_terminal() {
        assert_eq!(
            diff_backgrounds(Color::Reset, Theme::default(), theme::depth()),
            (Color::Reset, Color::Reset)
        );
    }

    /// At 256 colours the row tints must be the semantic pair (23 and 59), and
    /// they must differ from each other and from the page.
    #[test]
    fn diff_rows_are_tinted_with_the_semantic_backgrounds() {
        let raw = lines(&["@@ -1,1 +1,1 @@", "-let old = 1;", "+let new = 2;"]);
        let theme = Theme::default();
        let base = Color::Rgb(18, 18, 18);
        let (delete, add) = theme::with_depth(Depth::Ansi256, || {
            let rows = highlight_diff(&raw, None, theme, base);
            (rows[1].spans[0].style.bg, rows[2].spans[0].style.bg)
        });
        assert_eq!(add, Some(Color::Indexed(23)), "add tint");
        assert_eq!(delete, Some(Color::Indexed(59)), "delete tint");
        assert_ne!(add, delete, "add and delete must not share a tint");
        assert_ne!(add, Some(base), "the tint must differ from the page");
    }

    #[test]
    fn light_presets_use_the_light_diff_tints() {
        let base = Color::Rgb(255, 255, 255);
        for preset in ["light-github", "light-eix"] {
            let theme = Theme::from_config(&eix_core::ThemeConfig {
                preset: Some(preset.to_string()),
                ..Default::default()
            });
            let (add_bg, delete_bg) = diff_backgrounds(base, theme, Depth::TrueColor);
            assert_eq!(add_bg, Slot::DiffAddBgLight.fallback(), "{preset} add tint");
            assert_eq!(
                delete_bg,
                Slot::DiffDeleteBgLight.fallback(),
                "{preset} delete tint"
            );
            assert_eq!(add_bg, Color::Rgb(205, 248, 216));
            assert_eq!(delete_bg, Color::Rgb(255, 220, 220));
        }
    }

    /// At 16 colours the light tints would quantise onto `Success`(10) and
    /// `Danger`(9): the rows drop their fill and keep the `+`/`-` markers.
    #[test]
    fn sixteen_colors_drop_the_light_diff_tint_and_keep_the_markers() {
        let theme = Theme::default();
        let base = Color::Rgb(250, 250, 250);
        assert_eq!(
            diff_backgrounds(base, theme, Depth::Ansi16),
            (Color::Reset, Color::Reset)
        );
        let add_light = theme.slot_color(Slot::DiffAddBgLight, Depth::Ansi16);
        let delete_light = theme.slot_color(Slot::DiffDeleteBgLight, Depth::Ansi16);
        let success = theme.slot_color(Slot::Success, Depth::Ansi16);
        let danger = theme.slot_color(Slot::Danger, Depth::Ansi16);
        assert_eq!(add_light, Color::Reset);
        assert_eq!(delete_light, Color::Reset);
        assert_eq!(success, Color::Indexed(10));
        assert_eq!(danger, Color::Indexed(9));
        assert_ne!(theme::ansi16(add_light), theme::ansi16(success));
        assert_ne!(theme::ansi16(delete_light), theme::ansi16(danger));

        let raw = lines(&["@@ -1,1 +1,1 @@", "-old", "+new"]);
        let (delete, add) = theme::with_depth(Depth::Ansi16, || {
            let rows = highlight_diff(&raw, None, theme, base);
            (rows[1].clone(), rows[2].clone())
        });
        assert_eq!(delete.spans[0].content.as_ref(), "-");
        assert_eq!(add.spans[0].content.as_ref(), "+");
        assert_eq!(delete.spans[0].style.bg, Some(Color::Reset));
        assert_eq!(add.spans[0].style.bg, Some(Color::Reset));
        assert_eq!(delete.spans[0].style.fg, Some(Color::Indexed(9)));
        assert_eq!(add.spans[0].style.fg, Some(Color::Indexed(10)));
    }

    /// `NO_COLOR` drops the tint entirely; the `+`/`-` markers are what carries
    /// the change.
    #[test]
    fn plain_depth_drops_the_tint_and_keeps_the_markers() {
        let raw = lines(&["@@ -1,1 +1,1 @@", "-old", "+new"]);
        let theme = Theme::default();
        let base = Color::Rgb(18, 18, 18);
        let (delete, add) = theme::with_depth(Depth::Plain, || {
            let rows = highlight_diff(&raw, None, theme, base);
            (
                (
                    rows[1].spans[0].content.to_string(),
                    rows[1].spans[0].style.bg,
                ),
                (
                    rows[2].spans[0].content.to_string(),
                    rows[2].spans[0].style.bg,
                ),
            )
        });
        assert_eq!(delete.0, "-");
        assert_eq!(add.0, "+");
        // No semantic tint survives: the row keeps the page background.
        assert_eq!(delete.1, Some(base));
        assert_eq!(add.1, Some(base));
        assert!(theme.paint(Slot::DiffAddFg, Depth::Plain).is_none());
    }

    #[test]
    fn highlight_diff_survives_a_multibyte_first_character() {
        // A diff line whose first character is not a marker (`马` is three
        // bytes) must fall through as plain text instead of slicing inside it.
        let raw = lines(&["马 eix", "+马 added"]);
        let base = Color::Rgb(18, 18, 18);
        let rows = highlight_diff(&raw, None, Theme::default(), base);
        assert_eq!(rows.len(), 2);
        assert_eq!(text(&rows[0]), "马 eix");
        // A real marker still loses exactly its own byte, not a fixed one.
        assert_eq!(text(&rows[1]), "+马 added");
        assert_eq!(rows[1].spans[0].content.as_ref(), "+");
        assert_eq!(rows[1].spans[1].content.as_ref(), "马 added");
    }

    #[test]
    fn diff_base_is_transparent_only_for_the_inherit_theme() {
        assert_eq!(diff_base(Theme::default()), Color::Reset);
        let themed = Theme {
            background: Some(Color::Rgb(18, 18, 18)),
            ..Default::default()
        };
        assert_eq!(diff_base(themed), Color::Rgb(18, 18, 18));
    }

    #[test]
    fn inherit_diffs_keep_the_terminal_background() {
        let raw = lines(&[
            "--- a/src/lib.rs",
            "+++ b/src/lib.rs",
            "@@ -1,1 +1,1 @@",
            "-let old = 1;",
            "+let new = 2;",
        ]);
        let rows = highlight_diff(&raw, None, Theme::default(), diff_base(Theme::default()));
        let backgrounds: Vec<_> = rows
            .iter()
            .flat_map(|row| row.spans.iter().map(|span| span.style.bg))
            .collect();
        assert!(!backgrounds.is_empty());
        assert!(
            backgrounds
                .iter()
                .all(|bg| bg.is_none() || *bg == Some(Color::Reset)),
            "inherit diffs must not paint a background: {backgrounds:?}"
        );
    }

    #[test]
    fn highlight_diff_colors_code_with_syntax_colors() {
        let raw = lines(&[
            "--- a/src/lib.rs",
            "+++ b/src/lib.rs",
            "@@ -1,1 +1,1 @@",
            "-let old = 1;",
            "+let new = 2;",
        ]);
        let theme = Theme::default();
        let rows = highlight_diff(&raw, None, theme, Color::Black);
        // The unstyled fallbacks are semantic slots too, and several are RGB, so
        // "is RGB" no longer proves a parse. A span must differ from both the
        // body ink and the diff ink to count as a syntax colour.
        let body = theme.color(Slot::Text);
        let syntax = |row: &Line<'static>, ink: Color| {
            row.spans
                .iter()
                .filter_map(|span| span.style.fg)
                .any(|color| color != body && color != ink)
        };
        assert!(
            syntax(&rows[3], theme.color(Slot::DiffDeleteFg)),
            "deleted code should be highlighted"
        );
        assert!(
            syntax(&rows[4], theme.color(Slot::DiffAddFg)),
            "added code should be highlighted"
        );
    }

    #[test]
    fn highlight_diff_uses_the_path_hint_for_headerless_text() {
        // An untracked file arrives as bare `+` lines with no `+++` header, so
        // the path passed by the git changes window is the only syntax signal.
        let raw = lines(&["+fn main() {}", "+let answer = 1;"]);
        let theme = Theme::default();
        let add_ink = theme.color(Slot::DiffAddFg);
        let hinted = highlight_diff(&raw, Some("src/lib.rs"), theme, Color::Black);
        assert!(
            colors(&hinted[0])
                .iter()
                .any(|color| color.is_some_and(|color| color != add_ink)),
            "the path hint should select a syntax"
        );
        let plain = highlight_diff(&raw, None, theme, Color::Black);
        let body = theme.color(Slot::Text);
        assert!(
            colors(&plain[0])
                .iter()
                .all(|color| color.is_none_or(|color| color == add_ink || color == body)),
            "without a syntax the row stays on the fallback color"
        );
    }

    #[test]
    fn highlight_diff_restarts_the_parser_at_each_file() {
        // The first file opens a block comment it never closes. The second
        // file must not inherit that state.
        let multi = lines(&[
            "--- a/src/a.rs",
            "+++ b/src/a.rs",
            "@@ -1,1 +1,1 @@",
            "+/* open comment",
            "--- a/src/b.rs",
            "+++ b/src/b.rs",
            "@@ -1,1 +1,1 @@",
            "+fn second() {}",
        ]);
        let solo = lines(&[
            "--- a/src/b.rs",
            "+++ b/src/b.rs",
            "@@ -1,1 +1,1 @@",
            "+fn second() {}",
        ]);
        let multi = highlight_diff(&multi, None, Theme::default(), Color::Black);
        let solo = highlight_diff(&solo, None, Theme::default(), Color::Black);
        assert_eq!(colors(&multi[7]), colors(&solo[3]));
    }
}
