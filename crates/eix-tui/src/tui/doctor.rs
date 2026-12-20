//! Shared rendering for `doctor.report`.
//!
//! The daemon reports diagnostics as flat `label value` lines so the protocol
//! stays simple and older clients keep working. Both `/doctor` and
//! `eix doctor` group those lines into sections and align the values here.

use super::glyphs;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

/// Sections in display order. Unknown labels fall into `details`.
const SECTIONS: &[&str] = &[
    "paths",
    "runtime",
    "storage",
    "model",
    "tools",
    "compatibility",
    "context",
    "details",
];

/// A single display row. `Plain` and `Styled` renderers walk the same rows so
/// scroll offsets stay valid whichever view is active.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Row {
    Summary,
    Blank,
    Section(&'static str),
    Field {
        label: String,
        value: String,
    },
    /// One `ok` / `warn` / `fail` conclusion from `eix doctor`.
    Verdict {
        level: &'static str,
        label: String,
        message: String,
    },
    Note(String),
    Warning(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DoctorReport {
    rows: Vec<Row>,
    /// `warning` rows plus checks that are not `ok`; both need attention.
    problems: usize,
    warnings: usize,
    label_width: usize,
}

/// Colors for the TUI text overlay. Kept as plain values so this module does
/// not depend on the app's theme helpers.
#[derive(Clone, Copy)]
pub(crate) struct Palette {
    pub accent: Color,
    pub text: Color,
    pub muted: Color,
    pub ok: Color,
    pub warn: Color,
    pub danger: Color,
}

impl DoctorReport {
    /// Group flat `label value` lines into sections. Values keep their internal
    /// whitespace; only the first run of whitespace separates the label.
    pub fn parse(lines: &[String]) -> Self {
        let mut buckets: Vec<(&'static str, Vec<(String, String)>)> = SECTIONS
            .iter()
            .map(|section| (*section, Vec::new()))
            .collect();
        let mut notes = Vec::new();
        let mut warnings = Vec::new();
        let mut verdicts = Vec::new();

        for line in lines {
            let line = line.trim_end();
            if line.trim().is_empty() {
                continue;
            }
            if let Some((level, label, message)) = split_verdict(line) {
                verdicts.push((level, label, message));
                continue;
            }
            if let Some(rest) = line.strip_prefix("warning").and_then(|rest| {
                if rest.starts_with(char::is_whitespace) {
                    Some(rest.trim())
                } else {
                    None
                }
            }) {
                warnings.push(rest.to_string());
                continue;
            }
            let Some((label, value)) = split_label(line) else {
                notes.push(line.trim().to_string());
                continue;
            };
            let section = section_for(&label);
            if let Some(bucket) = buckets.iter_mut().find(|(name, _)| *name == section) {
                bucket.1.push((label, value));
            } else {
                notes.push(line.trim().to_string());
            }
        }

        // Build sections explicitly so a section header lands before its rows
        // even when the input interleaves labels from different sections.
        let mut rows = vec![Row::Summary, Row::Blank];
        if !verdicts.is_empty() {
            rows.push(Row::Section("checks"));
            rows.extend(
                verdicts
                    .into_iter()
                    .map(|(level, label, message)| Row::Verdict {
                        level,
                        label,
                        message,
                    }),
            );
            rows.push(Row::Blank);
        }
        let mut label_width = 0;
        for (name, fields) in buckets {
            if fields.is_empty() {
                continue;
            }
            rows.push(Row::Section(name));
            for (label, value) in fields {
                label_width = label_width.max(glyphs::width(label.as_str()));
                rows.push(Row::Field { label, value });
            }
            rows.push(Row::Blank);
        }
        if !notes.is_empty() {
            rows.push(Row::Section("notes"));
            rows.extend(notes.into_iter().map(Row::Note));
            rows.push(Row::Blank);
        }
        if !warnings.is_empty() {
            rows.push(Row::Section("warnings"));
            rows.extend(warnings.iter().cloned().map(Row::Warning));
            rows.push(Row::Blank);
        }
        // Drop the trailing spacer so the overlay does not open on a blank row.
        while matches!(rows.last(), Some(Row::Blank)) {
            rows.pop();
        }

        let failed_checks = rows
            .iter()
            .filter(|row| matches!(row, Row::Verdict { level, .. } if *level != "ok"))
            .count();
        Self {
            rows,
            problems: warnings.len() + failed_checks,
            warnings: warnings.len(),
            label_width: label_width.max(6),
        }
    }

    pub(crate) fn summary(&self) -> String {
        match self.problems {
            0 => "all checks passed".to_string(),
            // Keep the long-standing wording when the only problems are
            // `warning` lines from the config report.
            1 if self.warnings == 1 => "1 warning needs attention".to_string(),
            1 => "1 check needs attention".to_string(),
            n if n == self.warnings => format!("{n} warnings need attention"),
            n => format!("{n} checks need attention"),
        }
    }

    pub(crate) fn plain(&self) -> String {
        let mut out = String::new();
        for row in &self.rows {
            out.push_str(&self.plain_row(row, false));
            out.push('\n');
        }
        out
    }

    /// CLI rendering with optional ANSI colors.
    pub fn ansi(&self, colors: bool) -> String {
        let mut out = String::new();
        for row in &self.rows {
            out.push_str(&self.plain_row(row, colors));
            out.push('\n');
        }
        out
    }

    fn plain_row(&self, row: &Row, colors: bool) -> String {
        let paint = |text: &str, code: &str| {
            if colors {
                format!("\x1b[{code}m{text}\x1b[0m")
            } else {
                text.to_string()
            }
        };
        match row {
            Row::Summary => {
                let (mark, code) = if self.problems == 0 {
                    (glyphs::pick("✓", "+"), "32")
                } else {
                    ("!", "33")
                };
                format!("{} {}", paint(mark, code), self.summary())
            }
            Row::Blank => String::new(),
            Row::Section(name) => format!("  {}", paint(name, "1;36")),
            Row::Field { label, value } => {
                let tone = value_tone(label, value);
                let label = pad_label(label, self.label_width);
                let value = match tone {
                    Tone::Normal => value.clone(),
                    Tone::Ok => paint(value, "32"),
                    Tone::Warn => paint(value, "33"),
                    Tone::Danger => paint(value, "31"),
                };
                format!("    {}  {value}", paint(&label, "90"))
            }
            Row::Verdict {
                level,
                label,
                message,
            } => {
                let code = match *level {
                    "ok" => "32",
                    "warn" => "33",
                    _ => "31",
                };
                let label = pad_label(label, self.label_width);
                format!(
                    "{:<4}  {}  {}",
                    paint(level, code),
                    paint(&label, "90"),
                    paint(message, code)
                )
            }
            Row::Note(text) => format!("    {}", paint(text, "90")),
            Row::Warning(text) => format!("    {} {}", paint("!", "31"), paint(text, "33")),
        }
    }

    /// Styled rows for the TUI overlay.
    pub(crate) fn styled(&self, palette: Palette) -> Vec<Line<'static>> {
        let mut lines = Vec::with_capacity(self.rows.len());
        for row in &self.rows {
            let line = match row {
                Row::Summary => {
                    let (mark, color) = if self.warnings == 0 {
                        (glyphs::pick("✓ ", "+ "), palette.ok)
                    } else {
                        ("! ", palette.warn)
                    };
                    Line::from(vec![
                        Span::styled(
                            mark.to_string(),
                            Style::default().fg(color).add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(
                            self.summary(),
                            Style::default()
                                .fg(palette.text)
                                .add_modifier(Modifier::BOLD),
                        ),
                    ])
                }
                Row::Blank => Line::from(""),
                Row::Section(name) => Line::from(vec![
                    Span::styled(
                        glyphs::pick("▍ ", "| "),
                        Style::default().fg(palette.accent),
                    ),
                    Span::styled(
                        name.to_string(),
                        Style::default()
                            .fg(palette.accent)
                            .add_modifier(Modifier::BOLD),
                    ),
                ]),
                Row::Field { label, value } => {
                    let color = match value_tone(label, value) {
                        Tone::Normal => palette.text,
                        Tone::Ok => palette.ok,
                        Tone::Warn => palette.warn,
                        Tone::Danger => palette.danger,
                    };
                    Line::from(vec![
                        Span::styled("    ".to_string(), Style::default().fg(palette.muted)),
                        Span::styled(
                            pad_label(label, self.label_width),
                            Style::default().fg(palette.muted),
                        ),
                        Span::styled("  ".to_string(), Style::default().fg(palette.muted)),
                        Span::styled(value.clone(), Style::default().fg(color)),
                    ])
                }
                Row::Verdict {
                    level,
                    label,
                    message,
                } => {
                    let color = match *level {
                        "ok" => palette.ok,
                        "warn" => palette.warn,
                        _ => palette.danger,
                    };
                    Line::from(vec![
                        Span::styled(
                            format!("{level:<4} "),
                            Style::default().fg(color).add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(
                            pad_label(label, self.label_width),
                            Style::default().fg(palette.muted),
                        ),
                        Span::styled("  ".to_string(), Style::default().fg(palette.muted)),
                        Span::styled(message.clone(), Style::default().fg(color)),
                    ])
                }
                Row::Note(text) => Line::from(Span::styled(
                    format!("    {text}"),
                    Style::default().fg(palette.muted),
                )),
                Row::Warning(text) => Line::from(vec![
                    Span::styled(
                        "    ! ".to_string(),
                        Style::default()
                            .fg(palette.danger)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(text.clone(), Style::default().fg(palette.warn)),
                ]),
            };
            lines.push(line);
        }
        lines
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tone {
    Normal,
    Ok,
    Warn,
    Danger,
}

/// Color values that carry a pass/fail signal instead of leaving the reader to
/// parse the sentence.
fn value_tone(label: &str, value: &str) -> Tone {
    match label {
        "key" if value.starts_with("absent") => Tone::Warn,
        "key" if value.starts_with("present") => Tone::Ok,
        "config" | "eixd" if value.contains("missing") => Tone::Warn,
        "config" if value.starts_with("ERROR") => Tone::Danger,
        "daemon" if value.contains("unreachable") => Tone::Danger,
        "sandbox" if value.contains("unavailable") => Tone::Warn,
        _ => Tone::Normal,
    }
}

fn section_for(label: &str) -> &'static str {
    match label {
        "socket" | "data" | "config" | "eixd" => "paths",
        "daemon" | "sessions" => "runtime",
        // The `storage` verdict's own rows: the trees it measured and the file
        // system behind them.
        "snapshots" | "eix.sqlite3" | "processes" | "blobs" | "models" | "disk" => "storage",
        "model" | "api" | "key" => "model",
        "sandbox" | "input" | "snapshot" | "rules" | "classify" => "tools",
        "compations" | "compat" => "compatibility",
        "context" => "context",
        _ => "details",
    }
}

fn split_label(line: &str) -> Option<(String, String)> {
    let line = line.trim_start();
    let end = line.find(char::is_whitespace)?;
    let label = &line[..end];
    let value = line[end..].trim();
    if label.is_empty() || value.is_empty() {
        return None;
    }
    Some((label.to_string(), value.to_string()))
}

/// Recognise `ok  label  message`, `warn ...` and `fail ...`.
///
/// The prefix carries the verdict, so it must be followed by whitespace and
/// then by a label; `okay ...` stays a plain field.
fn split_verdict(line: &str) -> Option<(&'static str, String, String)> {
    let (level, rest) = ["ok", "warn", "fail"]
        .into_iter()
        .find_map(|level| line.strip_prefix(level).map(|rest| (level, rest)))?;
    if !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let (label, message) = split_label(rest)?;
    Some((level, label, message))
}

fn pad_label(label: &str, width: usize) -> String {
    let used = glyphs::width(label);
    let mut padded = label.to_string();
    padded.extend(std::iter::repeat_n(' ', width.saturating_sub(used)));
    padded
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines() -> Vec<String> {
        vec![
            "socket   /tmp/eix.sock".into(),
            "data     /tmp/data".into(),
            "config   /tmp/config.toml (missing, defaults)".into(),
            "daemon   eixd 0.1.0 pid 42 protocol 1 uptime 3s".into(),
            "model    provider/model".into(),
            "api      http://127.0.0.1".into(),
            "key      present".into(),
            "sandbox  bubblewrap (available)".into(),
            "classify auto in auto mode · session model".into(),
            "compations off (native .eix only)".into(),
            "context  32000 tokens · AGENTS.md found · workspace summary on".into(),
            "sessions 2".into(),
            "warning  API key is stored in the config file".into(),
        ]
    }

    #[test]
    fn groups_flat_lines_into_sections() {
        let report = DoctorReport::parse(&lines());
        let sections: Vec<&str> = report
            .rows
            .iter()
            .filter_map(|row| match row {
                Row::Section(name) => Some(*name),
                _ => None,
            })
            .collect();
        assert_eq!(
            sections,
            [
                "paths",
                "runtime",
                "model",
                "tools",
                "compatibility",
                "context",
                "warnings"
            ]
        );
        assert!(report.summary().contains("1 warning"));
        assert_eq!(report.warnings, 1);
    }

    #[test]
    fn aligns_labels_and_keeps_values_intact() {
        let report = DoctorReport::parse(&lines());
        let text = report.plain();
        assert!(text.contains("    socket      /tmp/eix.sock"), "{text}");
        assert!(text.contains("  compations"), "{text}");
        assert!(
            text.contains("    classify    auto in auto mode · session model"),
            "{text}"
        );
        assert!(text.contains("! API key is stored"), "{text}");
    }

    #[test]
    fn unparsable_lines_become_notes() {
        let report = DoctorReport::parse(&["broken".into()]);
        let text = report.plain();
        assert!(text.contains("notes"), "{text}");
        assert!(text.contains("    broken"), "{text}");
    }

    #[test]
    fn clean_report_has_no_warning_section() {
        let report = DoctorReport::parse(&["socket /tmp/eix.sock".into()]);
        let text = report.plain();
        assert!(text.contains("all checks passed"), "{text}");
        assert!(!text.contains("warnings"), "{text}");
    }

    #[test]
    fn verdict_lines_render_under_checks_and_drive_the_summary() {
        let report = DoctorReport::parse(&[
            "ok    client      0.0.0+347ca84 2026-11-24 protocol 1 /usr/bin/eix".into(),
            "warn  binary      the daemon reports no build id (older eixd)".into(),
            "socket /tmp/eix.sock".into(),
        ]);
        let text = report.plain();
        assert!(text.contains("  checks"), "{text}");
        assert!(
            text.contains("ok    client  0.0.0+347ca84 2026-11-24 protocol 1 /usr/bin/eix"),
            "{text}"
        );
        assert!(
            text.contains("warn  binary  the daemon reports no build id (older eixd)"),
            "{text}"
        );
        // A failing check must never sit beside "all checks passed".
        assert!(text.contains("! 1 check needs attention"), "{text}");
        assert!(!text.contains("all checks passed"), "{text}");
        // Verdicts are not swallowed by the field parser.
        assert!(!text.contains("fiel"), "{text}");

        let clean = DoctorReport::parse(&["ok    daemon      eixd pid 1".into()]);
        assert!(
            clean.plain().contains("all checks passed"),
            "{}",
            clean.plain()
        );
    }
}
