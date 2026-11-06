//! `/stats` sidebar: charts built from data the client already has.
//!
//! Two sources feed this: the daemon's context ledger (per-sector budgets,
//! trimming, cache accounting) and the focused pane's event log (provider
//! usage per assistant step, tool call timings, patch sizes). Nothing here
//! talks to the network or re-reads files, so the overlay opens instantly.
//!
//! Plots use braille cells, where one character carries a 2x4 dot grid. That
//! buys eight times the vertical resolution of a block character at the same
//! width, which is what makes a six-row context curve readable in a terminal.

use super::*;

/// Widest a plot gets, however much room the overlay has. Past this the
/// braille columns outrun the data's resolution: a 20-step history has 40
/// horizontal dots, so extra cells only repeat them.
const MAX_CHART_WIDTH: usize = 72;
const CHART_HEIGHT: usize = 6;
/// Narrowest report worth drawing. A sidebar takes a fifth of the frame, and on
/// a small terminal that leaves very little after both borders; below this
/// there is nothing to plot, only rows to clip.
pub(super) const MIN_WIDTH: usize = 8;
/// A wide terminal's sidebar, used by the width tests as the "not compact" case.
#[cfg(test)]
pub(super) const DEFAULT_WIDTH: usize = 74;
/// Rows kept for the two ranked lists. Both are already sorted, so the tail is
/// the least interesting part.
const TOP_TOOLS: usize = 6;
const TOP_FILES: usize = 8;
/// Steps the status-bar meter traces. Sixteen steps is a full screen of tool
/// calls; older ones have already been answered by the totals beside the trace.
const METER_STEPS: usize = 16;
/// Cells the meter spends on the trace. Two braille dots share one cell, so
/// eight cells carry the sixteen steps at one dot per step.
const METER_WIDTH: usize = 8;
/// Events the meter reads back before giving up on finding the turn's start.
/// A turn with more tool traffic than this has its trace truncated rather than
/// making every status-bar draw walk a transcript that never ends.
const METER_SCAN_LIMIT: usize = 512;

/// `/stats` is a sidebar, so its width is a share of the frame rather than a
/// dialog size: a fifth of the terminal, floored so a narrow terminal still has
/// room for a braille column and its label, and leaving the panes at least ten
/// columns of their own.
pub(super) fn sidebar_width(total: u16) -> u16 {
    let share = (total as u32 * 20 / 100) as u16;
    share.max(16).min(total.saturating_sub(10)).max(1)
}

/// Sector colours. The palette's accent/ok/warn/danger cannot separate seven
/// categories, so this is its own ramp chosen to stay legible on both dark and
/// light backgrounds.
const SECTOR_COLORS: [Color; 7] = [
    Color::Rgb(96, 165, 250),
    Color::Rgb(45, 212, 191),
    Color::Rgb(167, 139, 250),
    Color::Rgb(250, 204, 21),
    Color::Rgb(248, 113, 113),
    Color::Rgb(52, 211, 153),
    Color::Rgb(148, 163, 184),
];

#[derive(Debug, Clone, Default)]
pub(super) struct Data {
    pub total_tokens: usize,
    pub budget_tokens: usize,
    pub untrimmed_tokens: usize,
    pub trimmed: usize,
    pub sectors: Vec<SectorUsage>,
    pub cache: CacheUsage,
    /// Provider usage per assistant step, oldest first.
    pub steps: Vec<StepUsage>,
    /// Tool calls that both started and finished, slowest first.
    pub tools: Vec<ToolTiming>,
    /// Patches applied in the session, largest first.
    pub files: Vec<FileChange>,
}

/// Cells for a `+`/`−` row: the busiest file fills the bar and the others are
/// scaled against it, split by the added/removed ratio. Integer division keeps
/// the row within `width`.
fn diff_cells(added: usize, removed: usize, largest: usize, width: usize) -> (usize, usize) {
    let total = added + removed;
    if width == 0 || total == 0 || largest == 0 {
        return (0, 0);
    }
    let span = (total.saturating_mul(width) / largest).min(width);
    let plus = added.saturating_mul(span) / total;
    (plus, span - plus)
}

#[derive(Debug, Clone)]
pub(super) struct SectorUsage {
    pub name: String,
    pub tokens: usize,
}

#[derive(Debug, Clone, Default)]
pub(super) struct CacheUsage {
    pub prompt: u64,
    pub read: u64,
    pub written: u64,
}

#[derive(Debug, Clone, Copy, Default)]
pub(super) struct StepUsage {
    pub prompt: u64,
    pub cached: u64,
    pub total: u64,
}

/// What the status bar reports while (or after) a turn runs.
#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct Meter {
    /// One-row braille trace of the trailing turn, oldest step first.
    pub spark: String,
    /// Tokens billed across those steps.
    pub tokens: u64,
}

/// Usage for the status bar, read from the end of the log backwards.
///
/// The trace covers one turn: reading stops at the user message that started
/// it, so the meter always describes the turn that is running (or the one that
/// ran last) instead of shrinking into the noise of the whole session. Steps
/// that reported no tokens are skipped rather than drawn as troughs.
pub(super) fn meter(events: &[SessionEvent]) -> Option<Meter> {
    let mut steps: Vec<f64> = Vec::new();
    let mut tokens = 0u64;
    for event in events.iter().rev().take(METER_SCAN_LIMIT) {
        match event.kind {
            EventKind::UserMessage => break,
            EventKind::AssistantMessage => {
                let Some(usage) = event.payload.get("usage").and_then(|usage| {
                    serde_json::from_value::<eix_core::Usage>(usage.clone()).ok()
                }) else {
                    continue;
                };
                let total = if usage.total_tokens > 0 {
                    usage.total_tokens
                } else {
                    usage.prompt_tokens.saturating_add(usage.completion_tokens)
                };
                if total == 0 {
                    continue;
                }
                tokens = tokens.saturating_add(total);
                steps.push(total as f64);
                if steps.len() == METER_STEPS {
                    break;
                }
            }
            _ => {}
        }
    }
    if steps.is_empty() {
        return None;
    }
    steps.reverse();
    let max = steps.iter().copied().fold(0.0, f64::max);
    // One dot column per step: braille packs two columns into a cell, so the
    // chart is asked for half as many cells as there are steps.
    let width = steps.len().div_ceil(2).clamp(1, METER_WIDTH);
    let spark = braille_chart(&steps, max, width, 1)
        .pop()
        .map(|row| row.trim_end().to_string())
        .unwrap_or_default();
    Some(Meter { spark, tokens })
}

#[derive(Debug, Clone)]
pub(super) struct ToolTiming {
    pub label: String,
    pub ms: u64,
}

#[derive(Debug, Clone)]
pub(super) struct FileChange {
    pub path: String,
    pub added: usize,
    pub removed: usize,
}

impl CacheUsage {
    fn hit_rate(&self) -> Option<f64> {
        (self.prompt > 0).then(|| self.read as f64 / self.prompt as f64)
    }
}

impl Data {
    fn is_empty(&self) -> bool {
        self.total_tokens == 0
            && self.sectors.is_empty()
            && self.steps.is_empty()
            && self.tools.is_empty()
            && self.files.is_empty()
    }
}

/// Fold the ledger and the event log into one report. `events` are the
/// focused session's, already replayed by the pane.
pub(super) fn collect(info: &eix_core::ContextLedgerResult, events: &[SessionEvent]) -> Data {
    let mut data = Data {
        total_tokens: info.total_tokens,
        budget_tokens: info.budget_tokens,
        untrimmed_tokens: info.untrimmed_tokens,
        trimmed: info.trimmed,
        sectors: info
            .sectors
            .iter()
            .map(|sector| SectorUsage {
                name: sector.sector.as_str().to_string(),
                tokens: sector.tokens,
            })
            .collect(),
        cache: CacheUsage {
            prompt: info.cache.prompt_tokens,
            read: info.cache.cache_read_tokens,
            written: info.cache.cache_creation_tokens,
        },
        ..Data::default()
    };

    // In-flight calls in issue order: the daemon serializes `apply_patch` and
    // `exec_command`, but a sub-agent call may overlap.
    let mut pending: Vec<(String, String, i64)> = Vec::new();
    let mut files: Vec<FileChange> = Vec::new();
    for event in events {
        match event.kind {
            EventKind::AssistantMessage => {
                if let Some(usage) = event
                    .payload
                    .get("usage")
                    .and_then(|usage| serde_json::from_value::<eix_core::Usage>(usage.clone()).ok())
                {
                    let total = if usage.total_tokens > 0 {
                        usage.total_tokens
                    } else {
                        usage.prompt_tokens.saturating_add(usage.completion_tokens)
                    };
                    data.steps.push(StepUsage {
                        prompt: usage.prompt_tokens,
                        cached: usage.cache_read_tokens,
                        total,
                    });
                }
            }
            EventKind::ToolCall => {
                let Some(tool) = event.payload.get("tool").and_then(Value::as_str) else {
                    continue;
                };
                let call_id = event
                    .payload
                    .get("call_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let arguments = event.payload.get("arguments");
                pending.push((
                    call_id.to_string(),
                    tool_call_summary(tool, arguments),
                    event.ts,
                ));
            }
            EventKind::ToolResult => {
                let Some(call_id) = event.payload.get("call_id").and_then(Value::as_str) else {
                    continue;
                };
                let Some(index) = pending.iter().position(|(id, _, _)| id == call_id) else {
                    continue;
                };
                let (_, label, started) = pending.remove(index);
                data.tools.push(ToolTiming {
                    label,
                    ms: (event.ts - started).max(0) as u64,
                });
            }
            // A rejected or conflicted patch still changed what the turn
            // touched, and its diff is what the heatmap measures.
            EventKind::PatchProposed | EventKind::PatchApplied => {
                let Some(path) = event.payload.get("path").and_then(Value::as_str) else {
                    continue;
                };
                let diff = event
                    .payload
                    .get("diff")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let (added, removed) = count_changed_lines(diff);
                match files.iter_mut().find(|file| file.path == path) {
                    Some(file) => {
                        file.added += added;
                        file.removed += removed;
                    }
                    None => files.push(FileChange {
                        path: path.to_string(),
                        added,
                        removed,
                    }),
                }
            }
            _ => {}
        }
    }

    data.tools.sort_by_key(|tool| std::cmp::Reverse(tool.ms));
    data.tools.truncate(TOP_TOOLS);
    files.sort_by(|a, b| {
        (b.added + b.removed)
            .cmp(&(a.added + a.removed))
            .then_with(|| a.path.cmp(&b.path))
    });
    files.truncate(TOP_FILES);
    data.files = files;
    data
}

/// Count `+`/`-` lines of a unified diff, skipping the `+++`/`---` headers.
fn count_changed_lines(diff: &str) -> (usize, usize) {
    let mut added = 0;
    let mut removed = 0;
    for line in diff.lines() {
        if line.starts_with("+++") || line.starts_with("---") {
            continue;
        }
        if line.starts_with('+') {
            added += 1;
        } else if line.starts_with('-') {
            removed += 1;
        }
    }
    (added, removed)
}

/// One-line label for a tool call: the command, the path, or the tool name.
/// The slowest-call list is read at a glance, so the label has to name the
/// thing that took the time rather than repeat the tool.
fn tool_call_summary(tool: &str, arguments: Option<&Value>) -> String {
    let arguments = arguments.unwrap_or(&Value::Null);
    for key in ["cmd", "command", "path", "file", "url", "pattern", "query"] {
        if let Some(value) = arguments.get(key).and_then(Value::as_str) {
            if !value.is_empty() {
                return format!("{tool} · {value}");
            }
        }
    }
    tool.to_string()
}

/// Widest a figure may get before it is cut. It is a share of the panel rather
/// than the widest value on screen: a limit sized from content would move
/// whenever one number grew a digit, and the sidebar is redrawn on every step.
/// The floor keeps a token pair like `1.3k` whole on the narrowest sidebar.
fn value_col(width: usize) -> usize {
    (width / 2).clamp(4, 9)
}

/// One row of the sidebar's table: the label on the left, its figure
/// right-aligned on the panel's last cell, and a dim dotted leader filling the
/// distance between them. The leader is what makes the columns read as columns:
/// without it the gap between a four-cell label and an eight-cell figure is
/// just whitespace, and the eye has nothing to follow across rows.
///
/// The leader takes whatever the label and the figure leave, so a short figure
/// gets more dots instead of a hole between the dots and the number. The row is
/// budgeted to `width` exactly, which is why every figure in the report ends on
/// the same cell.
fn leader_row(
    label: &str,
    label_style: Style,
    value: String,
    value_style: Style,
    leader_style: Style,
    width: usize,
) -> Line<'static> {
    // A figure wider than its share of the row is cut rather than allowed to
    // push the label off the left edge.
    let value = truncate(&value, value_col(width));
    let value_width = UnicodeWidthStr::width(value.as_str());
    // The label keeps what the figure and the leader's two gutters leave. One
    // cell is the floor: a label cut to nothing would leave a row of dots with
    // no name on it.
    let label = truncate(label, width.saturating_sub(value_width + 3).max(1));
    let label_width = UnicodeWidthStr::width(label.as_str());
    let gap = width.saturating_sub(label_width + value_width);
    let mut spans = vec![Span::styled(label, label_style)];
    if gap >= 3 {
        spans.push(Span::raw(" "));
        spans.push(Span::styled("·".repeat(gap - 2), leader_style));
        spans.push(Span::raw(" "));
    } else {
        // Too tight for a leader: the gap becomes plain padding, which still
        // lands the figure on the last cell.
        spans.push(Span::raw(" ".repeat(gap)));
    }
    spans.push(Span::styled(value, value_style));
    Line::from(spans)
}

/// One metric: a short label and its figure, with the leader dimmed so the
/// labels and the numbers stay the only high-contrast content on the row.
fn metric_row(
    label: &str,
    value: String,
    width: usize,
    label_style: Style,
    value_style: Style,
) -> Line<'static> {
    leader_row(
        label,
        label_style,
        value,
        value_style,
        label_style.add_modifier(Modifier::DIM),
        width,
    )
}

/// Pad `spans` so `tail` ends on the last cell of a `width`-cell row. Every
/// ranked row goes through here, which is what keeps one numeric column across
/// the two lists even when a name or a diff is shorter than its neighbours. The
/// pad never has a floor: a minimum gap would push the tail past the edge on a
/// very narrow sidebar, and clipping there would cut the unit off the number,
/// while no space at all would weld the two columns into `c2500ms`. The head is
/// shortened instead, and one cell stays reserved for the gap.
fn append_right(mut spans: Vec<Span<'static>>, tail: Span<'static>, width: usize) -> Line<'static> {
    append_right_spans(spans.split_off(0), vec![tail], width)
}

/// [`append_right`] for a tail that needs more than one colour, such as
/// `+3 −1`. The tail is never truncated: it is the whole measurement, and a
/// budget that squeezes it would turn `+3` into `+…`. The head gives up its
/// cells instead.
fn append_right_spans(
    mut spans: Vec<Span<'static>>,
    tail: Vec<Span<'static>>,
    width: usize,
) -> Line<'static> {
    let tail_width: usize = tail
        .iter()
        .map(|span| UnicodeWidthStr::width(span.content.as_ref()))
        .sum();
    let budget = width.saturating_sub(tail_width + 1);
    truncate_spans(&mut spans, budget);
    let used: usize = spans
        .iter()
        .map(|span| UnicodeWidthStr::width(span.content.as_ref()))
        .sum();
    // `truncate_spans` already reserved a cell for this gap, so the subtraction
    // lands on at least one and the tail never pushes the row past `width`.
    let pad = width.saturating_sub(used + tail_width);
    spans.push(Span::raw(" ".repeat(pad)));
    spans.extend(tail);
    Line::from(spans)
}

/// Cut `spans` down to `budget` cells, dropping whole spans once the budget runs
/// out and cutting the one that straddles the edge.
fn truncate_spans(spans: &mut Vec<Span<'static>>, budget: usize) {
    let mut used = 0;
    let mut keep = 0;
    for (index, span) in spans.iter().enumerate() {
        let span_width = UnicodeWidthStr::width(span.content.as_ref());
        if used + span_width <= budget {
            used += span_width;
            keep = index + 1;
            continue;
        }
        let room = budget.saturating_sub(used);
        if room > 0 {
            spans[index] = Span::styled(truncate(&span.content, room), span.style);
            keep = index + 1;
        }
        break;
    }
    spans.truncate(keep);
}

/// A section heading: the same table row in the section's colour, used for the
/// ranked lists where the figure on the right is the section's total.
fn section_row(
    label: &str,
    value: String,
    width: usize,
    label_style: Style,
    rule_style: Style,
) -> Line<'static> {
    leader_row(label, label_style, value, label_style, rule_style, width)
}

/// Cells of tree stub in front of a ranked name on a wide sidebar.
const RANKED_LEAD: usize = 2;

/// Columns for one ranked row: the name column and the cells its bar gets.
/// Both come from the row width and the figure's width, never from the name's,
/// so every bar starts on one column and every figure ends on another. The stub
/// and the bar are dropped rather than squeezed when the sidebar is narrow: a
/// three-cell bar is decoration, not a measurement.
fn ranked_columns(width: usize, tail: usize, roomy: bool) -> (usize, usize) {
    let lead = if roomy { RANKED_LEAD } else { 0 };
    // The gap between the head and the figure is part of the budget: without
    // it the head fills the row and the bar's last cell is dropped for an
    // ellipsis, which reads as a clipped measurement instead of a full one.
    let free = width.saturating_sub(tail + lead + 2);
    if !roomy || free < 12 {
        return (free.max(1), 0);
    }
    let bars = (free / 2).clamp(5, 16);
    (free - bars, bars)
}

/// Render one report at `width` columns. Returns plain rows so [`TextView`]
/// can scroll them and styled rows for the frame; both always have the same
/// length.
///
/// A sidebar is a fifth of the frame, so every row is a label and a number:
/// the plots carry the shape and the numbers carry the scale, leaving the
/// explaining to the docs. Only the width decides whether a row gets a meter,
/// so resizing the terminal never changes how many rows there are.
pub(super) fn report(data: &Data, theme: Theme, width: usize) -> Vec<Line<'static>> {
    let accent = composer_accent(theme);
    let muted = composer_muted(theme);
    let text = composer_text(theme);
    let ok = composer_success(theme);
    let warn = composer_warn(theme);
    let danger = composer_danger(theme);
    let style = |color: Color| Style::default().fg(color);
    let mut rows: Vec<Line<'static>> = Vec::new();
    // A dialog narrower than the grid still gets one instead of arithmetic that
    // collapses to zero; the clip at the end is the backstop.
    let width = width.max(MIN_WIDTH);
    // Plots take the panel's whole width: the axis gutter squeezed the curve
    // into two thirds of a sidebar that is already only a fifth of the frame,
    // and its numbers repeated the scale the `peak` row already gives.
    let chart = width.clamp(4, MAX_CHART_WIDTH);
    // A ranked row is a stub, a name, a bar and a right-aligned figure. On a
    // sidebar too narrow for all four the bar goes and the figure keeps the
    // edge, which is the only part of the row that cannot be inferred.
    let roomy = width >= 30;
    let rule = style(muted);

    if data.is_empty() {
        rows.push(Line::from(vec![Span::styled("no data yet", style(muted))]));
        // The sidebar is narrow, so even this sentence has to be clipped.
        return rows
            .into_iter()
            .map(|line| clip_line(line, width))
            .collect();
    }

    // One stacked bar shows who owns the window; the legend names them.
    let used: usize = data.sectors.iter().map(|sector| sector.tokens).sum();

    // --- how full the window is ---------------------------------------------
    // Fullness comes from the ledger's own total: the sector sum grows as the
    // window slims and would drift past the budget while pressure stayed put.
    let total = data.total_tokens.max(used);
    let percent = total
        .saturating_mul(100)
        .checked_div(data.budget_tokens.max(1))
        .unwrap_or(0);
    rows.push(metric_row(
        "ctx",
        format!("{}/{}", human(total), human(data.budget_tokens)),
        width,
        style(muted),
        style(text).add_modifier(Modifier::BOLD),
    ));
    // The share of the budget is a shape, not a figure: a full-width meter
    // under the count shows how close the window is to full at a glance, and
    // its colour says whether that is worth worrying about.
    let fill = total as f64 / data.budget_tokens.max(1) as f64;
    let fill_color = if percent >= 80 {
        danger
    } else if percent >= 50 {
        warn
    } else {
        accent
    };
    rows.push(Line::from(Span::styled(
        bar(fill, width.min(MAX_CHART_WIDTH)),
        style(fill_color),
    )));
    rows.push(Line::from(""));
    if let Some(rate) = data.cache.hit_rate() {
        let hit_style = style(if rate >= 0.5 { ok } else { warn }).add_modifier(Modifier::BOLD);
        rows.push(metric_row(
            "hit",
            format!("{:.0}%", rate * 100.0),
            width,
            style(muted),
            hit_style,
        ));
        // What the cache wrote is a second measurement, not a suffix: on its own
        // row it keeps the percent column readable at sidebar widths.
        if data.cache.written > 0 {
            let written = data.cache.written as usize;
            rows.push(metric_row(
                "write",
                human(written),
                width,
                style(muted),
                style(text),
            ));
        }
    }
    if data.trimmed > 0 || data.untrimmed_tokens > data.total_tokens {
        // The arrow carries the before/after; the count of dropped entries
        // would be a third number on a row that already has two.
        rows.push(metric_row(
            "trim",
            format!(
                "{}→{}",
                human(data.untrimmed_tokens),
                human(data.total_tokens)
            ),
            width,
            style(muted),
            style(warn),
        ));
    }
    rows.push(Line::from(""));

    if used > 0 {
        let shares: Vec<f64> = data
            .sectors
            .iter()
            .map(|sector| sector.tokens as f64 / used as f64)
            .collect();
        let cells = stacked_cells(&shares, width.min(MAX_CHART_WIDTH));
        let mut spans = Vec::new();
        for (index, count) in cells.into_iter().enumerate() {
            if count == 0 {
                continue;
            }
            spans.push(Span::styled(
                "█".repeat(count),
                style(SECTOR_COLORS[index % SECTOR_COLORS.len()]),
            ));
        }
        rows.push(Line::from(spans));
        rows.push(Line::from(""));
        // The legend rows use the same two columns as the metrics: the colour
        // square and the name on the left, the token count right-aligned to the
        // panel's last cell, and the same leader between them. The square is the
        // legend for the stacked bar, so the share is not drawn a second time as
        // a bar of its own.
        for (index, sector) in data.sectors.iter().enumerate() {
            let color = SECTOR_COLORS[index % SECTOR_COLORS.len()];
            rows.push(leader_row(
                &format!("■ {}", sector.name),
                style(color),
                human(sector.tokens),
                style(text),
                style(muted),
                width,
            ));
        }
        rows.push(Line::from(""));
    }

    // --- context pressure ---------------------------------------------------
    if data.steps.len() >= 2 {
        // The prompt size *is* the context sent on that step, so this is the
        // real pressure curve rather than a running sum of step costs.
        let pressure: Vec<f64> = data.steps.iter().map(|step| step.prompt as f64).collect();
        let top = data.budget_tokens.max(1) as f64;
        let peak = pressure.iter().copied().fold(0.0, f64::max);
        let spent: u64 = data.steps.iter().map(|step| step.total).sum();
        // The curve and the peak share the top of the plot; what they cannot
        // show is what the session has spent in total, so that gets its own row
        // rather than riding three fields deep on the peak row.
        rows.push(metric_row(
            "peak",
            human(peak as usize),
            width,
            style(muted),
            style(text).add_modifier(Modifier::BOLD),
        ));
        rows.push(metric_row(
            "spend",
            human(spent as usize),
            width,
            style(muted),
            style(text),
        ));
        // The plot runs edge to edge: an axis gutter would squeeze the curve
        // into two thirds of a sidebar that is already only a fifth of the
        // frame, and its numbers repeat the scale the `peak` row gives.
        for line in braille_chart(&pressure, top, chart, CHART_HEIGHT) {
            rows.push(Line::from(Span::styled(line, style(accent))));
        }
        rows.push(Line::from(""));
    }

    // --- cache efficiency per step -----------------------------------------
    let rates: Vec<f64> = data
        .steps
        .iter()
        .map(|step| {
            if step.prompt == 0 {
                0.0
            } else {
                step.cached as f64 / step.prompt as f64
            }
        })
        .collect();
    if rates.iter().any(|rate| *rate > 0.0) {
        // The plot below is the per-step view; one number says where it sits on
        // average, which the eye cannot average out of two braille rows.
        let mean = rates.iter().sum::<f64>() / rates.len() as f64;
        rows.push(metric_row(
            "step",
            format!("{:.0}%", mean * 100.0),
            width,
            style(muted),
            style(ok),
        ));
        for line in braille_chart(&rates, 1.0, chart, 2) {
            rows.push(Line::from(Span::styled(line, style(ok))));
        }
        rows.push(Line::from(""));
    }

    // --- tool latency -------------------------------------------------------
    if !data.tools.is_empty() {
        let slowest = data.tools.first().map(|tool| tool.ms).unwrap_or(1).max(1);
        // The duration column is sized to the widest one, so every figure ends
        // on the same cell and the bars all start on another.
        let tail_col = data
            .tools
            .iter()
            .map(|tool| duration(tool.ms).chars().count())
            .max()
            .unwrap_or(1);
        let (name_col, bars) = ranked_columns(width, tail_col, roomy);
        rows.push(section_row(
            &format!("slow {}", data.tools.len()),
            duration(slowest),
            width,
            style(muted),
            rule,
        ));
        for tool in &data.tools {
            let share = tool.ms as f64 / slowest as f64;
            let color = if tool.ms * 4 > slowest * 3 {
                danger
            } else if tool.ms * 4 > slowest {
                warn
            } else {
                ok
            };
            let mut spans = vec![Span::styled(
                format!(
                    "{}{:<name_col$} ",
                    if roomy { "└ " } else { "" },
                    truncate(&tool.label, name_col)
                ),
                style(text),
            )];
            if bars > 0 {
                spans.push(Span::styled(bar(share, bars), style(color)));
            }
            rows.push(append_right(
                spans,
                Span::styled(format!("{:>tail_col$}", duration(tool.ms)), style(color)),
                width,
            ));
        }
        rows.push(Line::from(""));
    }

    // --- diff heatmap -------------------------------------------------------
    if !data.files.is_empty() {
        let largest = data
            .files
            .iter()
            .map(|file| file.added + file.removed)
            .max()
            .unwrap_or(1)
            .max(1);
        let totals = format!(
            "+{} −{}",
            data.files.iter().map(|file| file.added).sum::<usize>(),
            data.files.iter().map(|file| file.removed).sum::<usize>()
        );
        // The counts are the only columns here, so reserve their widest value:
        // `+3 −1` and `+128 −64` then read as one column per side instead of
        // shifting the row with the number's length.
        let added_col = data
            .files
            .iter()
            .map(|file| file.added.to_string().len())
            .max()
            .unwrap_or(1);
        let removed_col = data
            .files
            .iter()
            .map(|file| file.removed.to_string().len())
            .max()
            .unwrap_or(1);
        // `+N −M` is the tail, so the name gets what the two counts and their
        // signs leave behind.
        let (name_col, bars) = ranked_columns(width, added_col + removed_col + 3, roomy);
        rows.push(section_row(
            &format!("patch {}", data.files.len()),
            totals,
            width,
            style(muted),
            rule,
        ));
        for file in &data.files {
            let mut spans = vec![Span::styled(
                format!(
                    "{}{:<name_col$} ",
                    if roomy { "└ " } else { "" },
                    truncate(&file.path, name_col)
                ),
                style(text),
            )];
            if bars > 0 {
                let (added, removed) = diff_cells(file.added, file.removed, largest, bars);
                spans.push(Span::styled("+".repeat(added), style(ok)));
                spans.push(Span::styled("−".repeat(removed), style(danger)));
            }
            rows.push(append_right_spans(
                spans,
                vec![
                    Span::styled(format!("+{:>added_col$} ", file.added), style(ok)),
                    Span::styled(format!("−{:>removed_col$}", file.removed), style(danger)),
                ],
                width,
            ));
        }
    }
    // Summary lines and file names vary in length, so the width budget above
    // cannot cover them by itself; clip last so no row can push the grid out
    // of a narrow dialog.
    rows.into_iter()
        .map(|line| clip_line(line, width))
        .collect()
}

/// Clip one row to `width` display cells. Spans keep their styles, and the cut
/// span gets the ellipsis `truncate` adds, so a clipped file name still reads
/// as truncated rather than as a different path.
fn clip_line(line: Line<'static>, width: usize) -> Line<'static> {
    let mut out: Vec<Span<'static>> = Vec::new();
    let mut used = 0;
    for span in line.spans {
        if used >= width {
            break;
        }
        let span_width = UnicodeWidthStr::width(span.content.as_ref());
        if used + span_width <= width {
            used += span_width;
            out.push(span);
            continue;
        }
        let text = truncate(span.content.as_ref(), width - used);
        out.push(Span::styled(text, span.style));
        break;
    }
    Line::from(out)
}

/// Whole cells per share, so a stacked bar never splits one cell across two
/// colours (which would render as a blend or a wrong width). Leftover cells go
/// to the largest remainders, keeping the bar exactly `width` wide.
fn stacked_cells(shares: &[f64], width: usize) -> Vec<usize> {
    let mut cells: Vec<usize> = shares
        .iter()
        .map(|share| (share.clamp(0.0, 1.0) * width as f64).floor() as usize)
        .collect();
    let used: usize = cells.iter().sum();
    // Only non-empty segments compete for the rounding leftovers; a sector
    // with no tokens must not gain a cell just because it rounded up.
    let mut remainder: Vec<(usize, f64)> = shares
        .iter()
        .enumerate()
        .filter(|(_, share)| **share > 0.0)
        .map(|(index, share)| {
            let exact = share.clamp(0.0, 1.0) * width as f64;
            (index, exact - exact.floor())
        })
        .collect();
    remainder.sort_by(|a, b| b.1.total_cmp(&a.1));
    for (index, _) in remainder.into_iter().take(width.saturating_sub(used)) {
        cells[index] += 1;
    }
    cells
}

/// A horizontal meter of `width` cells, using a partial block at the boundary
/// so short values stay visible instead of rounding to nothing.
fn bar(value: f64, width: usize) -> String {
    const PARTIAL: [&str; 8] = ["", "▏", "▎", "▍", "▌", "▋", "▊", "▉"];
    if width == 0 {
        return String::new();
    }
    let exact = value.clamp(0.0, 1.0) * width as f64;
    let whole = (exact.floor() as usize).min(width);
    let mut out = "█".repeat(whole);
    if whole < width {
        let index = ((exact - whole as f64) * 8.0).round() as usize;
        out.push_str(PARTIAL[index.min(7)]);
    }
    out
}

/// A filled area plot on a braille dot grid: `width` cells by `height` cells,
/// each cell carrying 2x4 dots. Values are clamped at `max`, which is normally
/// the budget, so the top edge of the plot means "full".
fn braille_chart(values: &[f64], max: f64, width: usize, height: usize) -> Vec<String> {
    if values.is_empty() || width == 0 || height == 0 {
        return Vec::new();
    }
    let dots_x = width * 2;
    let dots_y = height * 4;
    let max = if max > 0.0 { max } else { 1.0 };
    let mut columns = vec![0usize; dots_x];
    for (x, column) in columns.iter_mut().enumerate() {
        let index = x.saturating_mul(values.len()) / dots_x;
        let value = values.get(index).copied().unwrap_or(0.0).max(0.0);
        let filled = ((value / max) * dots_y as f64).round() as usize;
        *column = filled.min(dots_y);
    }
    let mut rows = Vec::with_capacity(height);
    for row in 0..height {
        let mut line = String::with_capacity(width);
        for cell in 0..width {
            let mut bits = 0u32;
            for dx in 0..2 {
                let x = cell * 2 + dx;
                let filled = columns.get(x).copied().unwrap_or(0);
                for dy in 0..4 {
                    // Dot `dy` counts from the bottom of this character cell.
                    let from_bottom = (height - 1 - row) * 4 + dy;
                    if from_bottom >= filled {
                        continue;
                    }
                    bits |= match (dx, dy) {
                        (0, 0) => 0x01,
                        (0, 1) => 0x02,
                        (0, 2) => 0x04,
                        (0, 3) => 0x40,
                        (1, 0) => 0x08,
                        (1, 1) => 0x10,
                        (1, 2) => 0x20,
                        _ => 0x80,
                    };
                }
            }
            line.push(char::from_u32(0x2800 + bits).unwrap_or(' '));
        }
        // Braille blank (U+2800) is not a space; a blank cell should not carry
        // dot-column advances that could confuse copy or selection.
        rows.push(if line.chars().all(|c| c == '\u{2800}') {
            " ".repeat(width)
        } else {
            line
        });
    }
    rows
}

/// Compact token counts: `912`, `4.2k`, `1.3M`. Small numbers stay exact
/// because a budget report is read closely.
pub(super) fn human(tokens: usize) -> String {
    match tokens {
        0..=999 => tokens.to_string(),
        1_000..=999_999 => format!("{:.1}k", tokens as f64 / 1_000.0),
        _ => format!("{:.1}M", tokens as f64 / 1_000_000.0),
    }
}

/// Milliseconds below a second, seconds below a minute, then minutes. Tool
/// calls are usually short, so the sub-second case has to stay precise.
fn duration(ms: u64) -> String {
    match ms {
        0..=999 => format!("{ms}ms"),
        1_000..=59_999 => format!("{:.1}s", ms as f64 / 1_000.0),
        _ => format!("{:.1}m", ms as f64 / 60_000.0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(seq: u64, ts: i64, kind: EventKind, payload: Value) -> SessionEvent {
        // `Event::new` stamps the current time; latency plots need the ts the
        // test chose, so it is assigned afterwards.
        let mut event = SessionEvent::new("s1", seq, kind, payload);
        event.ts = ts;
        event
    }

    #[test]
    fn a_stacked_bar_is_exactly_as_wide_as_asked() {
        for shares in [
            vec![0.5, 0.5],
            vec![0.33, 0.33, 0.34],
            vec![1.0],
            vec![0.01, 0.01, 0.98],
        ] {
            let width = 37;
            let cells = stacked_cells(&shares, width);
            assert_eq!(cells.iter().sum::<usize>(), width, "{shares:?}");
        }
        // An empty sector stays empty instead of absorbing rounding leftovers.
        assert_eq!(stacked_cells(&[0.0, 1.0], 10), vec![0, 10]);
        assert_eq!(stacked_cells(&[0.0, 0.0], 10), vec![0, 0]);
    }

    #[test]
    fn a_full_scale_chart_fills_every_dot() {
        let rows = braille_chart(&[1.0, 1.0], 1.0, 3, 2);
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|row| row.chars().all(|c| c == '⣿')));
        // Zero leaves the character grid blank rather than drawing a floor.
        let rows = braille_chart(&[0.0], 1.0, 2, 1);
        assert!(rows.iter().all(|row| row.chars().all(|c| c == ' ')));
    }

    #[test]
    fn the_chart_scales_to_the_given_maximum() {
        // Half the budget fills a full character cell's four dots.
        let rows = braille_chart(&[0.5], 1.0, 1, 1);
        let cell = rows[0].chars().next().expect("one cell");
        assert_eq!((cell as u32 - 0x2800).count_ones(), 4, "{rows:?}");
        // And a quarter fills two, so the scale really is linear.
        let rows = braille_chart(&[0.25], 1.0, 1, 1);
        let cell = rows[0].chars().next().expect("one cell");
        assert_eq!((cell as u32 - 0x2800).count_ones(), 2, "{rows:?}");
    }

    #[test]
    fn tool_calls_are_paired_by_call_id_and_sorted_slowest_first() {
        let events = vec![
            event(
                1,
                1_000,
                EventKind::ToolCall,
                serde_json::json!({
                    "call_id": "a", "tool": "exec_command",
                    "arguments": {"cmd": "rg foo"},
                }),
            ),
            event(
                2,
                1_100,
                EventKind::ToolCall,
                serde_json::json!({
                    "call_id": "b", "tool": "exec_command",
                    "arguments": {"cmd": "cargo test"},
                }),
            ),
            event(
                3,
                1_200,
                EventKind::ToolResult,
                serde_json::json!({"call_id": "a", "tool": "exec_command", "ok": true}),
            ),
            event(
                4,
                4_600,
                EventKind::ToolResult,
                serde_json::json!({"call_id": "b", "tool": "exec_command", "ok": true}),
            ),
        ];
        let data = collect(&eix_core::ContextLedgerResult::default(), &events);
        assert_eq!(data.tools.len(), 2);
        assert_eq!(data.tools[0].ms, 3_500);
        assert!(data.tools[0].label.contains("cargo test"));
        assert_eq!(data.tools[1].ms, 200);
    }

    #[test]
    fn patch_sizes_skip_diff_headers_and_add_up_per_file() {
        let diff = "--- a/x.rs\n+++ b/x.rs\n@@ -1,2 +1,3 @@\n-old\n+new\n+extra\n keep\n";
        assert_eq!(count_changed_lines(diff), (2, 1));

        let events = vec![
            event(
                1,
                0,
                EventKind::PatchProposed,
                serde_json::json!({"path": "x.rs", "diff": diff}),
            ),
            event(
                2,
                0,
                EventKind::PatchApplied,
                serde_json::json!({"path": "x.rs", "diff": diff}),
            ),
        ];
        let data = collect(&eix_core::ContextLedgerResult::default(), &events);
        assert_eq!(data.files.len(), 1);
        assert_eq!(data.files[0].added, 4);
        assert_eq!(data.files[0].removed, 2);
    }

    #[test]
    fn usage_per_step_becomes_the_pressure_series() {
        let events = vec![
            event(
                1,
                0,
                EventKind::AssistantMessage,
                serde_json::json!({"text": "", "model": "m",
                    "usage": {"prompt_tokens": 1000, "completion_tokens": 100, "total_tokens": 1100}}),
            ),
            event(
                2,
                0,
                EventKind::AssistantMessage,
                serde_json::json!({"text": "", "model": "m",
                    "usage": {"prompt_tokens": 2000, "completion_tokens": 200, "total_tokens": 2200,
                              "cache_read_tokens": 1500}}),
            ),
        ];
        let data = collect(&eix_core::ContextLedgerResult::default(), &events);
        assert_eq!(data.steps.len(), 2);
        assert_eq!(data.steps[1].cached, 1500);
        assert_eq!(data.steps[1].total, 2200);
    }

    #[test]
    fn token_and_duration_labels_stay_readable() {
        assert_eq!(human(912), "912");
        assert_eq!(human(4_200), "4.2k");
        assert_eq!(human(1_250_000), "1.2M");
        assert_eq!(duration(240), "240ms");
        assert_eq!(duration(3_500), "3.5s");
        assert_eq!(duration(90_000), "1.5m");
    }

    #[test]
    fn an_empty_session_says_so_instead_of_drawing_nothing() {
        let data = collect(&eix_core::ContextLedgerResult::default(), &[]);
        let rows = report(&data, Theme::default(), DEFAULT_WIDTH);
        assert_eq!(rows.len(), 1);
        assert!(text_line(&rows[0]).contains("no data yet"));
    }

    /// A session with every section populated, for width tests.
    fn busy() -> Data {
        let mut info = eix_core::ContextLedgerResult {
            total_tokens: 900,
            budget_tokens: 1_000,
            untrimmed_tokens: 1_200,
            trimmed: 3,
            cache: eix_core::ContextCacheInfo {
                prompt_tokens: 2_000,
                cache_read_tokens: 1_500,
                cache_creation_tokens: 200,
                steps: 2,
            },
            ..eix_core::ContextLedgerResult::default()
        };
        for (index, sector) in [
            eix_core::Sector::System,
            eix_core::Sector::History,
            eix_core::Sector::Tools,
        ]
        .into_iter()
        .enumerate()
        {
            info.sectors.push(eix_core::ContextSectorInfo {
                sector,
                tokens: 100 * (index + 1),
                budget_tokens: 1_000,
                entries: index + 1,
                pinned: 0,
                dropped: 0,
            });
        }
        let events = vec![
            event(
                1,
                0,
                EventKind::AssistantMessage,
                serde_json::json!({"text": "", "model": "m",
                    "usage": {"prompt_tokens": 400, "completion_tokens": 40, "cache_read_tokens": 100}}),
            ),
            event(
                2,
                0,
                EventKind::AssistantMessage,
                serde_json::json!({"text": "", "model": "m",
                    "usage": {"prompt_tokens": 800, "completion_tokens": 40, "cache_read_tokens": 600}}),
            ),
            event(
                3,
                0,
                EventKind::ToolCall,
                serde_json::json!({"call_id": "a", "tool": "exec_command",
                    "arguments": {"cmd": "cargo test --workspace"}}),
            ),
            event(
                4,
                2_500,
                EventKind::ToolResult,
                serde_json::json!({"call_id": "a", "tool": "exec_command", "ok": true}),
            ),
            event(
                5,
                0,
                EventKind::PatchApplied,
                serde_json::json!({"path": "crates/eix-tui/src/tui/app/insights.rs",
                    "diff": "+a\n+b\n-c\n"}),
            ),
        ];
        collect(&info, &events)
    }

    #[test]
    fn every_metric_ends_its_value_in_the_same_column() {
        // Labels differ in length (`ctx`, `write`) and so do the numbers
        // (`900/1.0k`, `75%`), so the figure is right-aligned to the panel's
        // last cell and the leader takes the slack. Sizing the value side from
        // its own content would step the figures in and out from row to row,
        // which is what made the panel read as a paragraph of numbers instead of
        // a table.
        let labels = ["ctx", "hit", "write", "trim", "peak", "spend", "step"];
        for width in [22, 40, DEFAULT_WIDTH] {
            let mut checked = 0;
            for row in report(&busy(), Theme::default(), width) {
                let text = text_line(&row);
                let Some(label) = text.split_whitespace().next() else {
                    continue;
                };
                if !labels.contains(&label) {
                    continue;
                }
                let cells: Vec<char> = text.chars().collect();
                // The leader's right-hand gutter is the only thing between the
                // dots and the figure, so the label side never butts against a
                // number.
                let last_dot = cells.iter().rposition(|cell| *cell == '·').unwrap();
                assert_eq!(
                    cells.get(last_dot + 1),
                    Some(&' '),
                    "width {width}: no gutter after the leader of {label:?} in {text:?}"
                );
                assert!(
                    width - (last_dot + 2) <= value_col(width),
                    "width {width}: {label:?} leaves its value {} cells: {text:?}",
                    width - (last_dot + 2)
                );
                // The figure ends on the panel's last cell, which is also where
                // the section totals and the legend counts end.
                let end = UnicodeWidthStr::width(text.trim_end());
                assert!(
                    end == width,
                    "width {width}: {label:?} ends its value on column {end}: {text:?}"
                );
                checked += 1;
            }
            assert!(
                checked >= labels.len(),
                "width {width}: saw only {checked} metrics"
            );
        }
    }

    #[test]
    fn the_leader_runs_between_the_columns_without_touching_either() {
        // The leader is the only thing marking the two columns as columns; if it
        // touched the label or the figure the row would read as one long word.
        for width in [22, 40, DEFAULT_WIDTH] {
            for row in report(&busy(), Theme::default(), width) {
                let text = text_line(&row);
                if !text.contains('·') {
                    continue;
                }
                let cells: Vec<char> = text.chars().collect();
                let first = cells.iter().position(|cell| *cell == '·').unwrap();
                let last = cells.iter().rposition(|cell| *cell == '·').unwrap();
                assert!(
                    first > 0 && cells[first - 1] == ' ',
                    "width {width}: leader touches the label in {text:?}"
                );
                assert_eq!(
                    cells.get(last + 1),
                    Some(&' '),
                    "width {width}: leader touches the value in {text:?}"
                );
            }
        }
    }

    #[test]
    fn every_ranked_row_ends_in_the_same_column() {
        for width in [22, 24, 32, 40, 80] {
            for row in report(&busy(), Theme::default(), width) {
                eprintln!("[{width:>2}] {}", text_line(&row));
            }
            eprintln!();
        }
        // Tool and file rows have no meter column: the name takes what it needs
        // and the figure is pushed to the last cell. A bar of varying length
        // must not drag that figure left or right.
        let data = busy();
        // Rows are matched by the figure the data contributes rather than by
        // their spacing: a tool label can carry a ` · cmd` suffix, which is still
        // one row with one figure on the end.
        let mut tails: Vec<String> = data.tools.iter().map(|tool| duration(tool.ms)).collect();
        tails.extend(data.files.iter().map(|file| format!("−{}", file.removed)));
        for width in [MIN_WIDTH, 14, 22, 40, DEFAULT_WIDTH] {
            let rows = report(&data, Theme::default(), width);
            let mut ends = Vec::new();
            for row in &rows {
                let text = text_line(row);
                let trimmed = text.trim_end();
                if tails.iter().any(|tail| trimmed.ends_with(tail.as_str())) {
                    ends.push(UnicodeWidthStr::width(trimmed));
                }
            }
            assert!(!ends.is_empty(), "width {width}: no ranked rows found");
            assert_eq!(
                ends.iter()
                    .copied()
                    .collect::<std::collections::BTreeSet<_>>()
                    .len(),
                1,
                "width {width}: ranked rows end in different columns: {ends:?}"
            );
            let end = ends[0];
            assert!(
                end == width || end == width - 1,
                "width {width}: ranked rows end on column {end}"
            );
        }
    }

    #[test]
    fn no_row_explains_in_prose_what_the_numbers_already_show() {
        // The sidebar is a fifth of the frame: a sentence per section pushes
        // the plots out of it. Words belong in the docs; rows carry a label and
        // its data.
        for width in [MIN_WIDTH, 22, DEFAULT_WIDTH, 200] {
            for row in report(&busy(), Theme::default(), width) {
                let text = text_line(&row);
                for prose in [
                    "entr(ies)",
                    "step(s)",
                    "file(s)",
                    "call(s)",
                    "automatically",
                    "prompt size per step",
                ] {
                    assert!(
                        !text.contains(prose),
                        "width {width}: {prose:?} in {text:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn no_row_is_wider_than_the_overlay() {
        // The sidebar loses two border cells, so on the smallest terminal the
        // app runs in (80 columns) the real budget is 14.
        for width in [MIN_WIDTH, 14, 22, 40, DEFAULT_WIDTH, 120, 240] {
            let rows = report(&busy(), Theme::default(), width);
            for row in &rows {
                let text = text_line(row);
                let cells = UnicodeWidthStr::width(text.as_str());
                assert!(
                    cells <= width.max(MIN_WIDTH),
                    "width {width}: {cells} cells in {text:?}"
                );
            }
        }
    }

    #[test]
    fn a_narrow_overlay_shrinks_the_plots_instead_of_clipping_them() {
        let wide = report(&busy(), Theme::default(), 200);
        let narrow = report(&busy(), Theme::default(), MIN_WIDTH);
        assert_eq!(
            wide.len(),
            narrow.len(),
            "row count does not depend on width"
        );
        let widest = |rows: &[Line<'static>]| {
            rows.iter()
                .map(|row| UnicodeWidthStr::width(text_line(row).as_str()))
                .max()
                .unwrap_or(0)
        };
        assert!(widest(&narrow) < widest(&wide));
        assert!(widest(&wide) <= 200);
    }

    #[test]
    fn the_sidebar_takes_a_fifth_and_leaves_the_panes_room() {
        // A fifth of the frame on the terminals people actually use.
        assert_eq!(sidebar_width(120), 24);
        assert_eq!(sidebar_width(200), 40);
        // A narrow terminal keeps a floor the braille grid can still use...
        assert_eq!(sidebar_width(80), 16);
        // ...but the panes never drop below ten columns for it.
        assert_eq!(sidebar_width(24), 14);
        assert_eq!(sidebar_width(0), 1);
    }

    #[test]
    fn the_sidebar_clips_rows_to_its_own_width() {
        // The sidebar is drawn narrower than DEFAULT_WIDTH, so every row has to
        // fit the area it is given without the renderer truncating it.
        for total in [80, 120, 200] {
            let width = usize::from(sidebar_width(total) - 2);
            for row in report(&busy(), Theme::default(), width) {
                let text = text_line(&row);
                let cells = UnicodeWidthStr::width(text.as_str());
                assert!(cells <= width, "width {width}: {cells} cells in {text:?}");
            }
        }
    }
}
