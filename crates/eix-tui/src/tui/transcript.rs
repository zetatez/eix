//! Chat-style transcript rendering.
//!
//! The transcript is a conversation, not a log: user turns sit on the right in
//! a rounded bubble, while agent output stays on the left. The agent's chain
//! of thought and every tool invocation render as compact headers that expand
//! into their details, and the same line map powers click-to-fold. Blocks still
//! streaming live under a synthetic [`FoldId::Live`] key so they collapse once
//! the turn is stored.

use super::glyphs;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use eix_core::{
    ApprovalRequiredPayload, AssistantMessagePayload, ContextCompactedPayload,
    Event as SessionEvent, EventKind, HookRunPayload, ImageAttachment, InputRequiredPayload,
    MessagePhase, PatchProposedPayload, PatchResultPayload, ToolCallPayload, ToolResultPayload,
    UserMessagePayload,
};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use serde::Deserialize;
use serde_json::Value;

use super::app::{tool_call_summary, truncate, wrap_text};
use super::markdown;
use super::math_image;
use super::math_image_shared::ImageSource;
use super::theme::{self, Slot, Theme};

/// Tool output is capped so a verbose command cannot flood the transcript.
/// File-change diffs are not capped: they stay open by default so a write is
/// never silently folded away, and the daemon already bounds their size.
const OUTPUT_ROWS: usize = 40;

/// Height of the live Thinking viewport. The box stays this size while the
/// model streams, so a long chain of thought scrolls instead of pushing the
/// rest of the transcript down on every delta.
const THINKING_WINDOW_ROWS: usize = 12;

/// Left rule for the thinking timeline. The live window and the expanded
/// transcript share it, so removing the box does not change the text layout.
fn thinking_indent() -> String {
    format!("    {} ", glyphs::current().vrule)
}

/// Timeline nodes for the first thought, a heading, a new paragraph and the
/// truncated top of the live window. Keep them small and muted: the rule should
/// guide the eye without competing with the reasoning text.
fn thinking_start() -> String {
    format!("    {} ", glyphs::pick("◦", "o"))
}

fn thinking_heading() -> String {
    format!("    {} ", glyphs::current().thinking)
}

fn thinking_point() -> String {
    format!("    {} ", glyphs::current().leader)
}

fn thinking_hidden() -> String {
    format!("    {} ", glyphs::current().hidden)
}

/// Marker before the Thinking header and activity rows. The Nerd Font brain
/// (U+EAB0/PUA) painted `.notdef` in any font without Nerd Fonts, so the
/// marker now comes from the glyph set: a pointer in Unicode, `>` in ASCII.
pub(crate) fn thinking_icon() -> &'static str {
    glyphs::current().thinking
}

/// Opacity of the outermost, second and third rows of the live window. A
/// terminal cannot blur glyphs, so the fade is a color blend toward the pane
/// background; this gives the newest line a soft entrance and lets the oldest
/// line disappear as it scrolls out.
const THINKING_FADE: [f32; 3] = [0.18, 0.48, 0.76];

/// Identity of a foldable block. Stored blocks use the `seq` of their event so
/// the fold survives reloads; the in-flight turn uses [`FoldId::Live`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FoldId {
    Event(u64),
    /// A turn's collapsed collection of commentary and tool activity, keyed by
    /// the sequence of its first stored event.
    Activity(u64),
    Live,
}

/// Streaming state of the focused turn, borrowed for one render.
pub struct Live<'a> {
    pub reasoning: &'a str,
    pub text: &'a str,
    /// Summary an in-flight compaction has written so far. It describes the
    /// history being replaced, so it renders above the live turn.
    pub compaction: Option<&'a str>,
}

/// Completion metadata shown under a finished turn's final answer.
#[derive(Debug, Clone, PartialEq)]
pub struct TurnFooter {
    pub duration_ms: u64,
    pub rounds: u32,
    pub tool_calls: u32,
    pub tokens: u64,
    pub cost: Option<f64>,
}

/// Runtime state of a child agent spawned by `spawn_agent`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubagentStatus {
    Running,
    Completed,
    Failed,
}

/// A child agent associated with one `spawn_agent` tool call in its parent.
///
/// The child has its own session and event stream. Keeping those events here
/// lets the parent transcript show a compact, live activity window without
/// opening a second pane for the child.
#[derive(Debug, Clone)]
pub struct Subagent {
    pub call_id: String,
    pub name: String,
    pub status: SubagentStatus,
    pub events: Vec<SessionEvent>,
    /// The child's latest assistant answer.
    pub result: Option<String>,
    pub error: Option<String>,
    /// Thinking streamed by the child's current turn. Stored assistant events
    /// carry the same text, so `push_event` clears this buffer to avoid
    /// showing it twice in the activity feed.
    pub reasoning: String,
    /// Turn that owns [`Subagent::reasoning`]; a new turn starts a new buffer.
    pub reasoning_turn: String,
    /// Answer text streamed by the child's current turn, shown live in the
    /// sub-agent picker. The stored assistant event clears it.
    pub text: String,
    /// Turn that owns [`Subagent::text`].
    pub text_turn: String,
}

impl Subagent {
    pub fn new(call_id: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            call_id: call_id.into(),
            name: name.into(),
            status: SubagentStatus::Running,
            events: Vec::new(),
            result: None,
            error: None,
            reasoning: String::new(),
            reasoning_turn: String::new(),
            text: String::new(),
            text_turn: String::new(),
        }
    }

    /// Keep the latest assistant text as the result, and remember errors for
    /// the completed card. Activity lines are derived from `events` at render
    /// time so this stays cheap and replay-friendly.
    pub fn push_event(&mut self, event: SessionEvent) {
        match event.kind {
            EventKind::AssistantMessage => {
                if let Ok(payload) = AssistantMessagePayload::deserialize(&event.payload) {
                    // The stored message already carries this turn's
                    // reasoning; drop the live copies so the feed does not
                    // repeat them.
                    self.reasoning.clear();
                    self.reasoning_turn.clear();
                    self.text.clear();
                    self.text_turn.clear();
                    let text = payload.text.trim();
                    if !text.is_empty() {
                        self.result = Some(text.to_string());
                    }
                }
            }
            EventKind::Error => {
                if let Some(message) = event.payload.get("message").and_then(Value::as_str) {
                    self.error = Some(message.to_string());
                }
            }
            _ => {}
        }
        self.events.push(event);
    }

    pub fn complete(&mut self, ok: bool, result: Option<String>, error: Option<String>) {
        self.reasoning.clear();
        self.reasoning_turn.clear();
        self.text.clear();
        self.text_turn.clear();
        self.status = if ok {
            SubagentStatus::Completed
        } else {
            SubagentStatus::Failed
        };
        if ok {
            // A retried turn may have left an intermediate error behind.
            self.error = None;
        }
        if let Some(result) = result.filter(|text| !text.trim().is_empty()) {
            self.result = Some(result);
        }
        if let Some(error) = error.filter(|text| !text.trim().is_empty()) {
            self.error = Some(error);
        }
    }
}

/// One rendered line plus the block that owns it (for click-to-fold).
pub struct Transcript {
    pub lines: Vec<Line<'static>>,
    pub slots: Vec<Option<Fold>>,
    /// Stored user-message sequence -> first rendered line.
    pub user_lines: Vec<(u64, usize)>,
    /// Display-math images, anchored to `lines`.
    pub math: Vec<math_image::Placement>,
    /// Display math that is still waiting for its PNG. The viewport uses these
    /// to request renders and to notice when an image can replace its ASCII
    /// fallback.
    pub math_pending: Vec<math_image::Pending>,
    /// Line -> LaTeX source, so copying a rendered formula yields the source.
    pub copy: Vec<(usize, String)>,
    /// Clickable link ranges, in final transcript coordinates.
    pub links: Vec<markdown::LinkSpan>,
    /// Copy icons on code-block headers, with the source they copy.
    pub copies: Vec<markdown::CopySpan>,
    /// Queued-prompt rows: `(line, queue index)` for every wrapped line of a
    /// queued prompt, so a double click can map a row back to its queue entry.
    pub queued_lines: Vec<(usize, usize)>,
}

/// Fold target for a line: which block, and whether it is currently open.
#[derive(Debug, Clone, Copy)]
pub struct Fold {
    pub id: FoldId,
    pub open: bool,
}

/// A tool invocation assembled from its call/approval/result/patch events.
struct ToolBlock {
    /// `seq` of the `tool_call` event (or the first event seen for this call).
    seq: u64,
    call_id: String,
    tool: String,
    arguments: Value,
    result: Option<ToolResultPayload>,
    approval: Option<ApprovalRequiredPayload>,
    /// Decision recorded by a forwarded sub-agent approval. The child's tool
    /// result lives in the child session, so the parent block would otherwise
    /// claim "needs approval" forever.
    approval_resolved: Option<String>,
    patch: Option<PatchBlock>,
}

struct PatchBlock {
    path: String,
    diff: Option<String>,
    /// None while the patch is only staged.
    outcome: Option<PatchOutcome>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PatchOutcome {
    Applied,
    Rejected,
    Conflict,
}

/// Where a `user_message` came from.
///
/// A coordinator's "finished work follows" prompt is delivered as a
/// `user_message` on the protocol, but it is not something a human typed, and
/// right-aligning it in a chat bubble read as the user talking. Synthetic goal
/// kickoffs, continuations and reminders are daemon-injected for the same
/// reason. `origin` on the payload says which it is; a payload without one is a
/// real user turn, so an older daemon keeps today's right-aligned bubble.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum MessageOrigin {
    #[default]
    User,
    /// Injected by the daemon (coordinator wake, relayed report).
    Relay,
}

impl MessageOrigin {
    /// Read the marker from a raw payload. Only known daemon-injected origins
    /// divert a message, so a typo in the field cannot silently re-align user
    /// text.
    fn from_payload(payload: &serde_json::Value) -> Self {
        match payload.get("origin").and_then(serde_json::Value::as_str) {
            Some("relay" | "goal" | "goal_reminder") => Self::Relay,
            _ => Self::User,
        }
    }
}

/// Intermediate representation, built in one pass before rendering.
enum Block {
    User {
        seq: u64,
        text: String,
        images: Vec<ImageAttachment>,
        origin: MessageOrigin,
    },
    Assistant {
        seq: u64,
        text: String,
        reasoning: Option<String>,
        cancelled: bool,
        images: Vec<ImageAttachment>,
        /// True for a narration message that precedes tool calls, so the
        /// transcript can fold it into the turn's activity instead of giving it
        /// the same weight as the final answer.
        commentary: bool,
    },
    Tool(Box<ToolBlock>),
    Note {
        text: String,
    },
    /// A compaction summary. Automatic compactions fold to a single divider so
    /// a long session does not grow by a wall of summary text; manual ones open
    /// because the user asked for that summary. Clicking either header toggles
    /// the body.
    Compaction {
        seq: u64,
        summary: String,
        /// Automatic summary that absorbed the previous one. It folds by
        /// default and replaces older summary blocks.
        rolling: bool,
    },
    Error {
        text: String,
    },
}

/// Render a session's events (plus any in-flight deltas) together with any
/// child-agent activity known to the UI. Test callers use the same path as the
/// live transcript.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub fn render_with_subagents(
    events: &[SessionEvent],
    live: Option<Live<'_>>,
    queued: &[QueuedPrompt],
    folds: &HashMap<FoldId, bool>,
    width: usize,
    theme: Theme,
    tick: u64,
    subagents: &HashMap<String, Subagent>,
    base: Option<&Path>,
) -> Transcript {
    let tail_width = width.saturating_sub(2).max(1);
    let mut out = render_history_with_subagents(events, folds, width, theme, subagents, base);
    append_tail(&mut out, live, queued, folds, tail_width, theme, tick, base);
    out
}

/// Render a standalone event log, used by the sub-agent picker preview. The
/// child has no nested `spawn_agent` cards, so the subagent map is empty.
pub fn render_events(
    events: &[SessionEvent],
    width: usize,
    theme: Theme,
    base: Option<&Path>,
) -> Transcript {
    let width = width.saturating_sub(2).max(1);
    let mut blocks = Vec::new();
    let mut tool_index = Vec::new();
    collect_into(events, &mut blocks, &mut tool_index);
    let no_folds = HashMap::new();
    let no_subagents = HashMap::new();
    let rows = build_rows(&blocks);
    let no_completions = HashMap::new();
    let mut out = Transcript::new();
    for row in rows {
        let piece = render_row(
            row,
            &blocks,
            &no_folds,
            width,
            theme,
            &no_subagents,
            base,
            &no_completions,
        );
        append_piece(&mut out, piece);
    }
    out
}

/// Render only the stored history. The UI caches this and renders the live
/// tail separately, so streaming deltas do not reparse the whole session.
#[cfg(test)]
pub fn render_history_with_subagents(
    events: &[SessionEvent],
    folds: &HashMap<FoldId, bool>,
    width: usize,
    theme: Theme,
    subagents: &HashMap<String, Subagent>,
    base: Option<&Path>,
) -> Transcript {
    // Keep a two-cell gutter on the right so queued prompts never touch the
    // pane border.
    let width = width.saturating_sub(2).max(1);
    render_blocks(collect(events), folds, width, theme, subagents, base)
}

/// One hook running right now, after the TUI's reveal delay has passed.
pub struct LiveHook<'a> {
    pub plugin: &'a str,
    pub point: &'a str,
}

/// Append the delayed "hook running" rows to a live tail. They live only in
/// the tail cache: a silent success removes them without touching the log.
pub fn append_live_hooks(out: &mut Transcript, hooks: &[LiveHook<'_>], width: usize, theme: Theme) {
    if hooks.is_empty() {
        return;
    }
    let width = width.saturating_sub(2).max(1);
    for hook in hooks {
        let marker = glyphs::pick("◌", "~").chars().next().unwrap_or('~');
        note(
            out,
            marker,
            &format!("{} · {} hook running", hook.plugin, hook.point),
            comment(theme),
            width,
        );
    }
}

fn hook_run_line(plugin: &str, point: &str, text: &str, ok: bool) -> String {
    let text = text.trim();
    if ok {
        format!("{plugin} · {point}: {text}")
    } else {
        format!("{plugin} · {point} failed: {text}")
    }
}

/// Render the in-flight turn and queued prompts. This is cheap to call on
/// every frame because it only looks at text that is still changing.
/// Render the in-flight turn and queued prompts. This is cheap to call on
/// every frame because it only looks at text that is still changing.
pub fn render_tail(
    live: Option<Live<'_>>,
    queued: &[QueuedPrompt],
    folds: &HashMap<FoldId, bool>,
    width: usize,
    theme: Theme,
    tick: u64,
    base: Option<&Path>,
) -> Transcript {
    let width = width.saturating_sub(2).max(1);
    let mut out = Transcript {
        lines: Vec::new(),
        slots: Vec::new(),
        user_lines: Vec::new(),
        math: Vec::new(),
        math_pending: Vec::new(),
        copy: Vec::new(),
        links: Vec::new(),
        copies: Vec::new(),
        queued_lines: Vec::new(),
    };
    append_tail(&mut out, live, queued, folds, width, theme, tick, base);
    out
}

#[cfg(test)]
fn render_blocks(
    blocks: Vec<Collected>,
    folds: &HashMap<FoldId, bool>,
    width: usize,
    theme: Theme,
    subagents: &HashMap<String, Subagent>,
    base: Option<&Path>,
) -> Transcript {
    let mut out = Transcript::new();
    for collected in blocks {
        let piece = render_block(
            &collected.block,
            folds,
            width,
            theme,
            subagents,
            true,
            base,
            None,
        );
        append_piece(&mut out, piece);
    }
    out
}

/// Render one presentation row: either a single block, possibly with a
/// completion footer, or a collapsed/expanded activity group.
#[allow(clippy::too_many_arguments)]
fn render_row(
    row: Row,
    blocks: &[Collected],
    folds: &HashMap<FoldId, bool>,
    width: usize,
    theme: Theme,
    subagents: &HashMap<String, Subagent>,
    base: Option<&Path>,
    completions: &HashMap<u64, TurnFooter>,
) -> Transcript {
    match row {
        Row::Single(index) => {
            let collected = &blocks[index];
            let footer = match &collected.block {
                Block::Assistant {
                    seq,
                    commentary: false,
                    ..
                } => completions.get(seq),
                _ => None,
            };
            render_block(
                &collected.block,
                folds,
                width,
                theme,
                subagents,
                true,
                base,
                footer,
            )
        }
        Row::Activity(activity) => {
            render_activity(blocks, activity, folds, width, theme, subagents, base)
        }
    }
}

/// Intermediate activity for one turn. A turn that has reached its final answer
/// folds this row to a count summary; while the turn is still working, or when
/// a tool failed or is awaiting approval, it stays open so progress and errors
/// remain visible.
fn render_activity(
    blocks: &[Collected],
    activity: Activity,
    folds: &HashMap<FoldId, bool>,
    width: usize,
    theme: Theme,
    subagents: &HashMap<String, Subagent>,
    base: Option<&Path>,
) -> Transcript {
    let id = FoldId::Activity(activity.seq);
    let counts = activity_counts(blocks, activity);
    let attention = activity_needs_attention(blocks, activity);
    let open = folds
        .get(&id)
        .copied()
        .unwrap_or(attention || !activity.followed_by_answer);
    let fold = Fold { id, open };
    let mut out = Transcript::new();
    let arrow = if open {
        glyphs::pick("▾", "v")
    } else {
        glyphs::pick("▸", ">")
    };
    let header = format!("  {} {}", arrow, counts.summary());
    let style = Style::default().fg(comment(theme));
    out.push(
        Line::from(Span::styled(truncate(&header, width), style)),
        Some(fold),
    );
    if open {
        for collected in &blocks[activity.start..activity.end] {
            let piece = render_block(
                &collected.block,
                folds,
                width,
                theme,
                subagents,
                true,
                base,
                None,
            );
            append_piece(&mut out, piece);
        }
    }
    out.blank();
    out
}

#[derive(Default)]
struct ActivityCounts {
    thoughts: usize,
    searches: usize,
    commands: usize,
    edits: usize,
    tools: usize,
    updates: usize,
}

fn count_label(count: usize, one: &str, many: &str) -> String {
    if count == 1 {
        format!("{count} {one}")
    } else {
        format!("{count} {many}")
    }
}

impl ActivityCounts {
    fn summary(&self) -> String {
        let mut parts = Vec::new();
        if self.thoughts > 0 {
            parts.push(count_label(self.thoughts, "thought", "thoughts"));
        }
        if self.searches > 0 {
            parts.push(count_label(self.searches, "search", "searches"));
        }
        if self.commands > 0 {
            parts.push(count_label(self.commands, "command", "commands"));
        }
        if self.edits > 0 {
            parts.push(count_label(self.edits, "edit", "edits"));
        }
        if self.tools > 0 {
            parts.push(count_label(self.tools, "tool call", "tool calls"));
        }
        if parts.is_empty() {
            if self.updates > 0 {
                parts.push(count_label(self.updates, "update", "updates"));
            } else {
                parts.push("activity".to_string());
            }
        }
        format!("Activity · {}", parts.join(" · "))
    }
}

fn activity_counts(blocks: &[Collected], activity: Activity) -> ActivityCounts {
    let mut counts = ActivityCounts::default();
    for collected in &blocks[activity.start..activity.end] {
        match &collected.block {
            Block::Assistant {
                text, reasoning, ..
            } => {
                if reasoning
                    .as_deref()
                    .is_some_and(|value| !value.trim().is_empty())
                {
                    counts.thoughts += 1;
                }
                if !text.trim().is_empty() {
                    counts.updates += 1;
                }
            }
            Block::Tool(tool) => match tool.tool.as_str() {
                "apply_patch" => counts.edits += 1,
                "exec_command" => counts.commands += 1,
                "web_search" | "web_fetch" | "tool_search" | "lsp" => counts.searches += 1,
                _ => counts.tools += 1,
            },
            _ => {}
        }
    }
    counts
}

fn activity_needs_attention(blocks: &[Collected], activity: Activity) -> bool {
    blocks[activity.start..activity.end]
        .iter()
        .any(|collected| {
            let Block::Tool(tool) = &collected.block else {
                return false;
            };
            failed_result(tool)
                || tool.result.is_none()
                || tool
                    .patch
                    .as_ref()
                    .and_then(|patch| patch.outcome)
                    .is_some_and(|outcome| outcome != PatchOutcome::Applied)
        })
}

fn format_duration(milliseconds: u64) -> String {
    let seconds = milliseconds as f64 / 1000.0;
    if seconds < 60.0 {
        let rounded = format!("{seconds:.1}");
        let trimmed = rounded.strip_suffix(".0").unwrap_or(&rounded);
        format!("{trimmed}s")
    } else {
        let total = milliseconds / 1000;
        let minutes = total / 60;
        let rest = total % 60;
        if rest == 0 {
            format!("{minutes}m")
        } else {
            format!("{minutes}m {rest}s")
        }
    }
}

fn format_tokens(tokens: u64) -> String {
    let compact = |value: f64, suffix: &str| {
        let rounded = format!("{value:.1}");
        let trimmed = rounded.strip_suffix(".0").unwrap_or(&rounded);
        format!("{trimmed}{suffix}")
    };
    if tokens < 1_000 {
        tokens.to_string()
    } else if tokens < 1_000_000 {
        compact(tokens as f64 / 1_000.0, "k")
    } else {
        compact(tokens as f64 / 1_000_000.0, "m")
    }
}

/// One quiet rule under a finished answer, carrying the turn's cost in time,
/// rounds, tool calls and tokens. It lives in the transcript rather than only
/// the status bar so a long turn has a visible end.
fn completion_summary(out: &mut Transcript, footer: &TurnFooter, width: usize, theme: Theme) {
    out.blank();
    let mut parts = vec![format!(
        "Worked for {}",
        format_duration(footer.duration_ms)
    )];
    if footer.rounds > 0 {
        parts.push(count_label(footer.rounds as usize, "round", "rounds"));
    }
    if footer.tool_calls > 0 {
        parts.push(count_label(
            footer.tool_calls as usize,
            "tool call",
            "tool calls",
        ));
    }
    if footer.tokens > 0 {
        parts.push(format!("{} tokens", format_tokens(footer.tokens)));
    }
    if let Some(cost) = footer.cost {
        parts.push(format!("${cost:.4}"));
    }
    let line = format!(
        "  {} {}",
        glyphs::pick("──", "--"),
        parts.join(glyphs::current().separator)
    );
    out.push(
        Line::from(Span::styled(truncate(&line, width), dim(theme))),
        None,
    );
    out.blank();
}

/// Render one block on its own. Keeping blocks independent is what lets the
/// UI re-render just the block whose fold state or content changed.
#[allow(clippy::too_many_arguments)]
fn render_block(
    block: &Block,
    folds: &HashMap<FoldId, bool>,
    width: usize,
    theme: Theme,
    subagents: &HashMap<String, Subagent>,
    images: bool,
    base: Option<&Path>,
    footer: Option<&TurnFooter>,
) -> Transcript {
    let mut out = Transcript::new();
    match block {
        Block::User {
            seq,
            text,
            images,
            origin,
        } => {
            let line = out.lines.len();
            match origin {
                MessageOrigin::User => {
                    user_message(&mut out, text, images, width, theme, base);
                    out.user_lines.push((*seq, line));
                }
                // A relayed report is not the user speaking, so it takes the
                // agent's left-anchored column instead of a right-side bubble.
                // It keeps no `user_lines` entry: that list drives the
                // rewind/fork menu on the user's own turns.
                MessageOrigin::Relay => {
                    assistant_message(&mut out, text, images, false, width, theme, true, base);
                }
            }
        }
        Block::Assistant {
            seq,
            text,
            reasoning,
            cancelled,
            images: attachments,
            commentary: _,
        } => {
            if let Some(reasoning) = reasoning.as_deref().filter(|r| !r.trim().is_empty()) {
                thinking(
                    &mut out,
                    FoldId::Event(*seq),
                    reasoning,
                    false,
                    width,
                    theme,
                    folds,
                    images,
                );
            }
            if !text.is_empty() || !attachments.is_empty() {
                assistant_message(
                    &mut out,
                    text,
                    attachments,
                    *cancelled,
                    width,
                    theme,
                    images,
                    base,
                );
            }
            if let Some(footer) = footer {
                completion_summary(&mut out, footer, width, theme);
            }
        }
        Block::Tool(block) => {
            let subagent = (block.tool == "spawn_agent")
                .then(|| {
                    subagents
                        .values()
                        .find(|subagent| subagent.call_id == block.call_id)
                })
                .flatten();
            match subagent {
                Some(subagent) => subagent_block(&mut out, block, subagent, width, theme, folds),
                None => tool_block(&mut out, block, width, theme, folds, base),
            }
        }
        Block::Note { text } => note(&mut out, '◇', text, comment(theme), width),
        Block::Compaction {
            seq,
            summary,
            rolling,
        } => compaction_summary(
            &mut out,
            FoldId::Event(*seq),
            summary,
            *rolling,
            folds,
            width,
            theme,
            images,
            base,
        ),
        Block::Error { text } => note(
            &mut out,
            '!',
            text,
            theme::paint_color(theme.error.unwrap_or(DANGER), theme::depth()),
            width,
        ),
    }
    out
}

/// Join one rendered block onto another, collapsing the blank line that both
/// sides may contribute. Rendering blocks separately must not change spacing.
#[allow(clippy::too_many_arguments)]
fn append_piece_parts(
    lines: &mut Vec<Line<'static>>,
    slots: &mut Vec<Option<Fold>>,
    user_lines: &mut Vec<(u64, usize)>,
    math: &mut Vec<math_image::Placement>,
    math_pending: &mut Vec<math_image::Pending>,
    copy: &mut Vec<(usize, String)>,
    links: &mut Vec<markdown::LinkSpan>,
    copies: &mut Vec<markdown::CopySpan>,
    piece: Transcript,
) {
    let skip = usize::from(
        lines
            .last()
            .is_some_and(|line| glyphs::line_width(line) == 0)
            && piece
                .lines
                .first()
                .is_some_and(|line| glyphs::line_width(line) == 0),
    );
    let base = lines.len();
    lines.extend(piece.lines.into_iter().skip(skip));
    slots.extend(piece.slots.into_iter().skip(skip));
    for (seq, line) in piece.user_lines {
        user_lines.push((seq, base + line.saturating_sub(skip)));
    }
    for mut placement in piece.math {
        if placement.line < skip {
            continue;
        }
        placement.line = base + placement.line - skip;
        math.push(placement);
    }
    for mut pending in piece.math_pending {
        if pending.line < skip {
            continue;
        }
        pending.line = base + pending.line - skip;
        math_pending.push(pending);
    }
    for (line, source) in piece.copy {
        if line < skip {
            continue;
        }
        copy.push((base + line - skip, source));
    }
    for mut link in piece.links {
        if link.line < skip {
            continue;
        }
        link.line = base + link.line - skip;
        links.push(link);
    }
    for mut copy in piece.copies {
        if copy.line < skip {
            continue;
        }
        copy.line = base + copy.line - skip;
        copies.push(copy);
    }
}

fn append_piece(dst: &mut Transcript, piece: Transcript) {
    let mut lines = std::mem::take(&mut dst.lines);
    let mut slots = std::mem::take(&mut dst.slots);
    let mut user_lines = std::mem::take(&mut dst.user_lines);
    let mut math = std::mem::take(&mut dst.math);
    let mut math_pending = std::mem::take(&mut dst.math_pending);
    let mut copy = std::mem::take(&mut dst.copy);
    let mut links = std::mem::take(&mut dst.links);
    let mut copies = std::mem::take(&mut dst.copies);
    append_piece_parts(
        &mut lines,
        &mut slots,
        &mut user_lines,
        &mut math,
        &mut math_pending,
        &mut copy,
        &mut links,
        &mut copies,
        piece,
    );
    dst.lines = lines;
    dst.slots = slots;
    dst.user_lines = user_lines;
    dst.math = math;
    dst.math_pending = math_pending;
    dst.copy = copy;
    dst.links = links;
    dst.copies = copies;
}

/// One turn's intermediate activity: narration, thinking and grouped tool
/// calls. It folds to a one-line count summary once a final answer follows.
#[derive(Debug, Clone, Copy)]
struct Activity {
    start: usize,
    end: usize,
    seq: u64,
    followed_by_answer: bool,
}

/// A rendered row in the history. Most blocks map one-to-one; consecutive
/// intermediate blocks collapse into one [`Activity`] row.
#[derive(Debug, Clone, Copy)]
enum Row {
    Single(usize),
    Activity(Activity),
}

fn is_activity_barrier_tool(tool: &str) -> bool {
    matches!(
        tool,
        "spawn_agent"
            | "spawn_task"
            | "route_task"
            | "cancel_task"
            | "update_task"
            | "task_report"
            | "list_tasks"
            | "spawn_worker"
            | "view_image"
            | "update_plan"
            | "request_user_input"
            | "ask_user"
    )
}

fn is_activity_member(block: &Block) -> bool {
    match block {
        Block::Assistant { commentary, .. } => *commentary,
        Block::Tool(tool) => !is_activity_barrier_tool(&tool.tool),
        _ => false,
    }
}

/// Whether any final answer follows this activity before a new turn begins.
/// A barrier tool between the activity and the answer does not reopen the
/// earlier work; its own card stays visible on its own.
fn has_answer_after(blocks: &[Collected], end: usize) -> bool {
    for collected in blocks.iter().skip(end) {
        match &collected.block {
            Block::User { .. }
            | Block::Note { .. }
            | Block::Compaction { .. }
            | Block::Error { .. } => return false,
            Block::Assistant {
                commentary: false, ..
            } => return true,
            _ => {}
        }
    }
    false
}

fn build_rows(blocks: &[Collected]) -> Vec<Row> {
    let mut rows = Vec::new();
    let mut index = 0;
    while index < blocks.len() {
        if is_activity_member(&blocks[index].block) {
            let start = index;
            while index < blocks.len() && is_activity_member(&blocks[index].block) {
                index += 1;
            }
            let end = index;
            let seq = block_seq(&blocks[start].block).unwrap_or(blocks[start].rev);
            rows.push(Row::Activity(Activity {
                start,
                end,
                seq,
                followed_by_answer: has_answer_after(blocks, end),
            }));
        } else {
            rows.push(Row::Single(index));
            index += 1;
        }
    }
    rows
}

fn block_seq(block: &Block) -> Option<u64> {
    match block {
        Block::User { seq, .. } | Block::Assistant { seq, .. } => Some(*seq),
        Block::Tool(tool) => Some(tool.seq),
        Block::Compaction { seq, .. } => Some(*seq),
        Block::Note { .. } | Block::Error { .. } => None,
    }
}

fn hash_mix(hash: u64, value: u64) -> u64 {
    (hash ^ value).wrapping_mul(0x100000001b3)
}

fn fold_fingerprint(folds: &HashMap<FoldId, bool>, id: FoldId) -> u64 {
    match folds.get(&id) {
        None => 0,
        Some(false) => 1,
        Some(true) => 2,
    }
}

fn block_foldable(block: &Block) -> bool {
    match block {
        Block::Assistant { reasoning, .. } => reasoning
            .as_deref()
            .is_some_and(|text| !text.trim().is_empty()),
        Block::Tool(_) | Block::Compaction { .. } => true,
        _ => false,
    }
}

fn footer_fingerprint(footer: &TurnFooter) -> u64 {
    let mut hash = 0xcbf29ce484222325;
    hash = hash_mix(hash, footer.duration_ms);
    hash = hash_mix(hash, u64::from(footer.rounds));
    hash = hash_mix(hash, u64::from(footer.tool_calls));
    hash = hash_mix(hash, footer.tokens);
    match footer.cost {
        Some(cost) => hash_mix(hash_mix(hash, cost.to_bits()), 1),
        None => hash_mix(hash, 0),
    }
}

/// Identity of a rendered row's output. `rev` changes whenever its source
/// events change, so an unchanged row is never re-parsed or re-rendered; only
/// the row whose fold state or footer flipped is.
#[derive(Clone, Copy, PartialEq, Eq)]
struct BlockKey {
    rev: u64,
    fold: u64,
    subagents_rev: u64,
    footer: u64,
}

fn row_key(
    row: Row,
    blocks: &[Collected],
    folds: &HashMap<FoldId, bool>,
    subagents_rev: u64,
    completions: &HashMap<u64, TurnFooter>,
) -> BlockKey {
    match row {
        Row::Single(index) => {
            let collected = &blocks[index];
            let (seq, foldable) = match &collected.block {
                Block::User { seq, .. } => (*seq, false),
                Block::Assistant { seq, reasoning, .. } => (
                    *seq,
                    reasoning
                        .as_deref()
                        .is_some_and(|text| !text.trim().is_empty()),
                ),
                Block::Tool(tool) => (tool.seq, true),
                Block::Compaction { seq, .. } => (*seq, true),
                _ => (0, false),
            };
            let footer = match &collected.block {
                Block::Assistant {
                    seq,
                    commentary: false,
                    ..
                } => completions
                    .get(seq)
                    .map(footer_fingerprint)
                    .unwrap_or_default(),
                _ => 0,
            };
            BlockKey {
                rev: collected.rev,
                fold: if foldable {
                    fold_fingerprint(folds, FoldId::Event(seq))
                } else {
                    0
                },
                subagents_rev: match &collected.block {
                    Block::Tool(tool) if tool.tool == "spawn_agent" => subagents_rev,
                    _ => 0,
                },
                footer,
            }
        }
        Row::Activity(activity) => {
            let mut rev = 0xcbf29ce484222325;
            let mut fold = fold_fingerprint(folds, FoldId::Activity(activity.seq));
            let mut subagents = 0;
            rev = hash_mix(rev, u64::from(activity.followed_by_answer));
            for collected in &blocks[activity.start..activity.end] {
                rev = hash_mix(rev, collected.rev);
                if let Some(seq) = block_seq(&collected.block) {
                    rev = hash_mix(rev, seq);
                    if block_foldable(&collected.block) {
                        fold = hash_mix(fold, fold_fingerprint(folds, FoldId::Event(seq)));
                    }
                }
                if matches!(&collected.block, Block::Tool(tool) if tool.tool == "spawn_agent") {
                    subagents = subagents_rev;
                }
            }
            BlockKey {
                rev,
                fold,
                subagents_rev: subagents,
                footer: 0,
            }
        }
    }
}

/// Cached history rendering. New events only invalidate the rows they touch;
/// fold toggles only invalidate the toggled row, and its suffix is repaired by
/// re-rendering from that row onward.
#[derive(Default)]
pub struct HistoryCache {
    width: usize,
    /// Rows the pane had room for when the thumbnails were laid out.
    rows: usize,
    theme: Theme,
    base: Option<PathBuf>,
    events_rev: u64,
    subagents_rev: u64,
    completions_rev: u64,
    folds: HashMap<FoldId, bool>,
    keys: Vec<BlockKey>,
    starts: Vec<usize>,
    /// Collected blocks, kept between renders so appended events only pay for
    /// themselves instead of re-deserializing the whole session.
    blocks: Vec<Collected>,
    tool_index: Vec<(String, usize)>,
    consumed: usize,
    first_seq: Option<u64>,
    last_seq: Option<u64>,
    pub lines: Vec<Line<'static>>,
    pub slots: Vec<Option<Fold>>,
    pub user_lines: Vec<(u64, usize)>,
    pub math: Vec<math_image::Placement>,
    pub math_pending: Vec<math_image::Pending>,
    pub copy: Vec<(usize, String)>,
    pub links: Vec<markdown::LinkSpan>,
    pub copies: Vec<markdown::CopySpan>,
    /// Bumped by the viewport when a pending formula became displayable, so
    /// the next render replaces its ASCII fallback with the image.
    math_rev: u64,
}

impl HistoryCache {
    #[allow(clippy::too_many_arguments)]
    pub fn needs_render(
        &self,
        width: usize,
        rows: usize,
        theme: Theme,
        events_rev: u64,
        subagents_rev: u64,
        folds: &HashMap<FoldId, bool>,
        base: Option<&Path>,
        math_rev: u64,
        completions_rev: u64,
    ) -> bool {
        self.width == 0
            || self.width != width
            || self.rows != rows
            || self.theme != theme
            || self.base.as_deref() != base
            || self.events_rev != events_rev
            || self.subagents_rev != subagents_rev
            || self.folds != *folds
            || self.math_rev != math_rev
            || self.completions_rev != completions_rev
    }

    #[allow(clippy::too_many_arguments)]
    pub fn render(
        &mut self,
        events: &[SessionEvent],
        folds: &HashMap<FoldId, bool>,
        width: usize,
        rows: usize,
        theme: Theme,
        subagents: &HashMap<String, Subagent>,
        subagents_rev: u64,
        events_rev: u64,
        base: Option<&Path>,
        math_rev: u64,
        completions: &HashMap<u64, TurnFooter>,
        completions_rev: u64,
    ) {
        // Reuse collected blocks when the event log only grew. A history page
        // prepended at the front or a fork/truncation changes the prefix, so
        // those fall back to a full collect.
        let appendable = self.consumed <= events.len()
            && self.consumed > 0
            && events.first().map(|event| event.seq) == self.first_seq
            && events.get(self.consumed - 1).map(|event| event.seq) == self.last_seq;
        if !appendable {
            self.blocks.clear();
            self.tool_index.clear();
            collect_into(events, &mut self.blocks, &mut self.tool_index);
            self.consumed = events.len();
        } else if self.consumed < events.len() {
            collect_into(
                &events[self.consumed..],
                &mut self.blocks,
                &mut self.tool_index,
            );
            self.consumed = events.len();
        }
        self.first_seq = events.first().map(|event| event.seq);
        self.last_seq = events.last().map(|event| event.seq);
        let rows_now = build_rows(&self.blocks);
        // Build keys only while comparing the cached prefix, then for the suffix
        // that actually gets replayed. Allocating a key for every row on every
        // streaming event was the largest part of an otherwise incremental render.
        // The row budget sizes thumbnails, so a change reflows every row that
        // holds one; treat it like a width change rather than diffing keys.
        let common = if width != self.width || rows != self.rows || theme != self.theme {
            0
        } else {
            let mut common = 0;
            while common < self.keys.len() && common < rows_now.len() {
                let key = row_key(
                    rows_now[common],
                    &self.blocks,
                    folds,
                    subagents_rev,
                    completions,
                );
                if self.keys[common] != key {
                    break;
                }
                common += 1;
            }
            // A formula that just became drawable only changes the row that
            // held its placeholder. Replaying the whole transcript once per
            // finished image is what makes a session with several formulas
            // stutter, so rebuild from that row onward and keep the prefix.
            if math_rev != self.math_rev {
                if let Some(first) = self.earliest_pending_block() {
                    common = common.min(first);
                }
            }
            common
        };
        // A width/theme change or a newly displayable image invalidates every
        // row; otherwise reuse the matching prefix and repair only the suffix.
        if common < self.keys.len() {
            let cut = self.starts.get(common).copied().unwrap_or(self.lines.len());
            self.lines.truncate(cut);
            self.slots.truncate(cut);
            self.user_lines.retain(|(_, line)| *line < cut);
            self.math.retain(|placement| placement.line < cut);
            self.math_pending.retain(|pending| pending.line < cut);
            self.copy.retain(|(line, _)| *line < cut);
            self.links.retain(|link| link.line < cut);
            self.copies.retain(|copy| copy.line < cut);
            self.keys.truncate(common);
            self.starts.truncate(common);
        }
        for row in rows_now.iter().skip(common) {
            self.starts.push(self.lines.len());
            self.keys.push(row_key(
                *row,
                &self.blocks,
                folds,
                subagents_rev,
                completions,
            ));
            let piece = render_row(
                *row,
                &self.blocks,
                folds,
                width,
                theme,
                subagents,
                base,
                completions,
            );
            append_piece_parts(
                &mut self.lines,
                &mut self.slots,
                &mut self.user_lines,
                &mut self.math,
                &mut self.math_pending,
                &mut self.copy,
                &mut self.links,
                &mut self.copies,
                piece,
            );
        }
        self.width = width;
        self.rows = rows;
        self.theme = theme;
        self.base = base.map(PathBuf::from);
        self.events_rev = events_rev;
        self.subagents_rev = subagents_rev;
        self.folds = folds.clone();
        self.math_rev = math_rev;
        self.completions_rev = completions_rev;
    }

    /// Index of the first row that still shows a formula placeholder. The
    /// pending list is line-ordered, so its first entry names the earliest row
    /// a finished compile can change.
    fn earliest_pending_block(&self) -> Option<usize> {
        let first = self.math_pending.first()?.line;
        let mut block = 0;
        while self
            .starts
            .get(block + 1)
            .is_some_and(|&start| start <= first)
        {
            block += 1;
        }
        Some(block)
    }
}

/// One dot phase every other 200ms tick, so the placeholder cycles `.`, `..`,
/// `...` at a readable pace instead of flickering on every redraw.
const WAITING_DOT_TICKS: u64 = 2;

pub(crate) fn waiting_dots(tick: u64) -> &'static str {
    match (tick / WAITING_DOT_TICKS) % 3 {
        0 => ".",
        1 => "..",
        _ => "...",
    }
}

#[allow(clippy::too_many_arguments)]
fn append_tail(
    out: &mut Transcript,
    live: Option<Live<'_>>,
    queued: &[QueuedPrompt],
    folds: &HashMap<FoldId, bool>,
    width: usize,
    theme: Theme,
    tick: u64,
    base: Option<&Path>,
) {
    if let Some(live) = live {
        if let Some(summary) = live.compaction.filter(|text| !text.trim().is_empty()) {
            compaction_live(out, summary, width, theme, true, base);
        }
        if !live.reasoning.is_empty() {
            // The box is live only until the answer starts streaming; after
            // that the reasoning block collapses like a stored one, while a
            // click can still expand the full text.
            thinking(
                out,
                FoldId::Live,
                live.reasoning,
                live.text.is_empty(),
                width,
                theme,
                folds,
                true,
            );
        }
        if !live.text.is_empty() {
            assistant_message(out, live.text, &[], false, width, theme, true, base);
        } else if live.reasoning.is_empty()
            && live.compaction.is_none_or(|text| text.trim().is_empty())
        {
            // A compaction in flight is the only thing on screen; the dots
            // would claim the model is answering when it is summarizing.
            assistant_turn(
                out,
                waiting_dots(tick),
                &[],
                false,
                width,
                theme,
                true,
                base,
            );
        }
    }
    if !queued.is_empty() {
        out.blank();
        for (index, prompt) in queued.iter().enumerate() {
            queued_prompt(out, index, prompt, width, theme);
        }
    }
}

/// A prompt parked under the live turn until its session goes idle. When the
/// user cancels the turn the queue is discarded: those entries stay on screen
/// struck through so the drop is visible, but they are never sent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueuedPrompt {
    pub text: String,
    pub cancelled: bool,
    /// Accepted by the daemon's queue while a turn was running. It renders like
    /// any other parked prompt, but is display-only: the local queue never
    /// flushes it, and the `UserMessage` the daemon records removes it.
    pub accepted: bool,
}

/// One collected block plus the event sequence that last changed it. The
/// sequence is unique per block, so it doubles as a cache key for rendering.
struct Collected {
    block: Block,
    rev: u64,
}

/// Flatten the whole event log. Used by tests; the UI appends incrementally.
#[cfg(test)]
fn collect(events: &[SessionEvent]) -> Vec<Collected> {
    let mut blocks = Vec::new();
    let mut tool_index = Vec::new();
    collect_into(events, &mut blocks, &mut tool_index);
    blocks
}

/// Apply a slice of events to an existing block list, merging tool
/// call/results. Appending to a cache avoids re-deserializing the whole log for
/// every new event.
fn collect_into(
    events: &[SessionEvent],
    blocks: &mut Vec<Collected>,
    tool_index: &mut Vec<(String, usize)>,
) {
    macro_rules! push_block {
        ($rev:expr, $block:expr) => {
            blocks.push(Collected {
                block: $block,
                rev: $rev,
            })
        };
    }

    for event in events {
        match event.kind {
            EventKind::UserMessage => {
                if let Ok(payload) = UserMessagePayload::deserialize(&event.payload) {
                    push_block!(
                        event.seq,
                        Block::User {
                            seq: event.seq,
                            text: payload.text,
                            images: payload.images,
                            origin: MessageOrigin::from_payload(&event.payload),
                        }
                    );
                }
            }
            EventKind::AssistantMessage => {
                if let Ok(payload) = AssistantMessagePayload::deserialize(&event.payload) {
                    // Older logs have no phase. A message carrying tool calls
                    // was narration; a plain answer was final. A cancelled
                    // stream stays visible as the partial answer the user saw.
                    let commentary = match payload.phase {
                        Some(phase) => phase == MessagePhase::Commentary,
                        None => !payload.cancelled && !payload.tool_calls.is_empty(),
                    };
                    push_block!(
                        event.seq,
                        Block::Assistant {
                            seq: event.seq,
                            text: payload.text,
                            reasoning: payload.reasoning,
                            cancelled: payload.cancelled,
                            images: payload.images,
                            commentary,
                        }
                    );
                }
            }
            EventKind::ToolCall => {
                if let Ok(payload) = ToolCallPayload::deserialize(&event.payload) {
                    let slot = blocks.len();
                    tool_index.push((payload.call_id.clone(), slot));
                    push_block!(
                        event.seq,
                        Block::Tool(Box::new(ToolBlock {
                            seq: event.seq,
                            call_id: payload.call_id,
                            tool: payload.tool,
                            arguments: payload.arguments,
                            result: None,
                            approval: None,
                            approval_resolved: None,
                            patch: None,
                        }))
                    );
                }
            }
            EventKind::ApprovalRequired => {
                if let Ok(payload) = ApprovalRequiredPayload::deserialize(&event.payload) {
                    match tool_slot(blocks, tool_index, &payload.call_id) {
                        Some(slot) => {
                            blocks[slot].rev = event.seq;
                            if let Block::Tool(block) = &mut blocks[slot].block {
                                block.approval = Some(payload);
                            }
                        }
                        None => {
                            let call_id = payload.call_id.clone();
                            let arguments = payload.arguments.clone();
                            let tool = payload.tool.clone();
                            push_block!(
                                event.seq,
                                Block::Tool(Box::new(ToolBlock {
                                    seq: event.seq,
                                    call_id,
                                    tool,
                                    arguments,
                                    result: None,
                                    approval: Some(payload),
                                    approval_resolved: None,
                                    patch: None,
                                }))
                            )
                        }
                    }
                }
            }
            EventKind::ApprovalResolved => {
                if let Ok(payload) = eix_core::ApprovalResolvedPayload::deserialize(&event.payload)
                {
                    if let Some(slot) = tool_slot(blocks, tool_index, &payload.call_id) {
                        blocks[slot].rev = event.seq;
                        if let Block::Tool(block) = &mut blocks[slot].block {
                            block.approval_resolved = Some(payload.decision);
                        }
                    }
                }
            }
            EventKind::PatchProposed => {
                if let Ok(payload) = PatchProposedPayload::deserialize(&event.payload) {
                    let patch = PatchBlock {
                        path: payload.path,
                        diff: payload.diff,
                        outcome: None,
                    };
                    match tool_slot(blocks, tool_index, &payload.call_id) {
                        Some(slot) => {
                            blocks[slot].rev = event.seq;
                            if let Block::Tool(block) = &mut blocks[slot].block {
                                block.patch = Some(patch);
                            }
                        }
                        None => push_block!(
                            event.seq,
                            Block::Tool(Box::new(ToolBlock {
                                seq: event.seq,
                                call_id: payload.call_id,
                                tool: payload.tool,
                                arguments: Value::Null,
                                result: None,
                                approval: None,
                                approval_resolved: None,
                                patch: Some(patch),
                            }))
                        ),
                    }
                }
            }
            EventKind::PatchApplied | EventKind::PatchRejected | EventKind::PatchConflict => {
                if let Ok(payload) = PatchResultPayload::deserialize(&event.payload) {
                    let outcome = match event.kind {
                        EventKind::PatchApplied => PatchOutcome::Applied,
                        EventKind::PatchRejected => PatchOutcome::Rejected,
                        _ => PatchOutcome::Conflict,
                    };
                    match tool_slot(blocks, tool_index, &payload.call_id) {
                        Some(slot) => {
                            blocks[slot].rev = event.seq;
                            if let Block::Tool(block) = &mut blocks[slot].block {
                                match &mut block.patch {
                                    Some(patch) => {
                                        patch.outcome = Some(outcome);
                                        if let Some(diff) = payload.diff.clone() {
                                            patch.diff = Some(diff);
                                        }
                                        if patch.path.is_empty() {
                                            patch.path = payload.path.clone();
                                        }
                                    }
                                    None => {
                                        block.patch = Some(PatchBlock {
                                            path: payload.path.clone(),
                                            diff: payload.diff.clone(),
                                            outcome: Some(outcome),
                                        })
                                    }
                                }
                            }
                        }
                        None => push_block!(
                            event.seq,
                            Block::Tool(Box::new(ToolBlock {
                                seq: event.seq,
                                call_id: payload.call_id,
                                tool: "apply_patch".into(),
                                arguments: Value::Null,
                                result: None,
                                approval: None,
                                approval_resolved: None,
                                patch: Some(PatchBlock {
                                    path: payload.path,
                                    diff: payload.diff,
                                    outcome: Some(outcome),
                                }),
                            }))
                        ),
                    }
                }
            }
            EventKind::ToolResult => {
                if let Ok(payload) = ToolResultPayload::deserialize(&event.payload) {
                    match tool_slot(blocks, tool_index, &payload.call_id) {
                        Some(slot) => {
                            blocks[slot].rev = event.seq;
                            if let Block::Tool(block) = &mut blocks[slot].block {
                                block.result = Some(payload);
                            }
                        }
                        None => push_block!(
                            event.seq,
                            Block::Tool(Box::new(ToolBlock {
                                seq: event.seq,
                                call_id: payload.call_id.clone(),
                                tool: payload.tool.clone(),
                                arguments: Value::Null,
                                result: Some(payload),
                                approval: None,
                                approval_resolved: None,
                                patch: None,
                            }))
                        ),
                    }
                }
            }
            // Mode changes are session metadata: keep them out of the
            // conversation transcript. The status bar and the event log still
            // expose the current mode and its audit trail.
            EventKind::Mode => {}
            EventKind::ContextCompacted => {
                if let Ok(payload) = ContextCompactedPayload::deserialize(&event.payload) {
                    let summary = payload.summary.trim();
                    if !summary.is_empty() {
                        // A rolling summary already contains the previous one,
                        // so the earlier block would repeat text that is inside
                        // this one. Manual compactions leave the previous
                        // summary alone and keep both blocks.
                        if payload.rolling {
                            let before = blocks.len();
                            blocks.retain(|block| !matches!(block.block, Block::Compaction { .. }));
                            if blocks.len() != before {
                                // Dropping blocks shifts every later slot, so
                                // the call-id index must be rebuilt or a later
                                // tool result would merge into the wrong card.
                                tool_index.clear();
                                for (index, collected) in blocks.iter().enumerate() {
                                    if let Block::Tool(block) = &collected.block {
                                        tool_index.push((block.call_id.clone(), index));
                                    }
                                }
                            }
                        }
                        push_block!(
                            event.seq,
                            Block::Compaction {
                                seq: event.seq,
                                summary: summary.to_string(),
                                rolling: payload.rolling,
                            }
                        );
                    }
                }
            }
            EventKind::ContextCleared => {
                push_block!(
                    event.seq,
                    Block::Note {
                        text: "context cleared · earlier turns stay here but are no longer sent"
                            .into(),
                    }
                );
            }
            EventKind::Error => {
                push_block!(
                    event.seq,
                    Block::Error {
                        text: event
                            .payload
                            .get("message")
                            .and_then(Value::as_str)
                            .unwrap_or("unknown error")
                            .to_string(),
                    }
                );
            }
            EventKind::Integration => {
                if let Some(text) = event.payload.get("text").and_then(Value::as_str) {
                    if !text.trim().is_empty() {
                        push_block!(
                            event.seq,
                            Block::Note {
                                text: text.to_string(),
                            }
                        );
                    }
                }
            }
            EventKind::Revert => {
                if let Some(text) = event.payload.get("text").and_then(Value::as_str) {
                    if !text.trim().is_empty() {
                        push_block!(
                            event.seq,
                            Block::Note {
                                text: format!("{} {text}", glyphs::pick("↩", "<")),
                            }
                        );
                    }
                }
            }
            EventKind::HookRun => {
                if let Ok(payload) = HookRunPayload::deserialize(&event.payload) {
                    if payload.ok {
                        if let Some(output) = payload
                            .output
                            .as_deref()
                            .filter(|text| !text.trim().is_empty())
                        {
                            push_block!(
                                event.seq,
                                Block::Note {
                                    text: hook_run_line(
                                        &payload.plugin,
                                        &payload.point,
                                        output,
                                        true
                                    ),
                                }
                            );
                        }
                    } else {
                        let error = payload
                            .error
                            .as_deref()
                            .filter(|text| !text.trim().is_empty())
                            .unwrap_or("hook failed");
                        push_block!(
                            event.seq,
                            Block::Error {
                                text: hook_run_line(&payload.plugin, &payload.point, error, false),
                            }
                        );
                    }
                }
            }
            _ => {}
        }
    }
}

fn tool_slot(blocks: &[Collected], index: &[(String, usize)], call_id: &str) -> Option<usize> {
    index
        .iter()
        .rev()
        .find(|(id, _)| id == call_id)
        .map(|(_, slot)| *slot)
        .filter(|slot| matches!(blocks.get(*slot).map(|c| &c.block), Some(Block::Tool(_))))
}

impl Transcript {
    pub(crate) fn new() -> Self {
        Self {
            lines: Vec::new(),
            slots: Vec::new(),
            user_lines: Vec::new(),
            math: Vec::new(),
            math_pending: Vec::new(),
            copy: Vec::new(),
            links: Vec::new(),
            copies: Vec::new(),
            queued_lines: Vec::new(),
        }
    }

    fn push(&mut self, line: Line<'static>, slot: Option<Fold>) {
        self.lines.push(line);
        self.slots.push(slot);
    }

    /// Append a Markdown render, shifting its image anchors and copy sources
    /// onto this transcript's existing line numbers.
    fn push_rendered(&mut self, rendered: markdown::Rendered) {
        let base = self.lines.len();
        let len = rendered.lines.len();
        for line in rendered.lines {
            self.push(line, None);
        }
        for mut placement in rendered.images {
            placement.line += base;
            self.math.push(placement);
        }
        for mut pending in rendered.pending {
            pending.line += base;
            self.math_pending.push(pending);
        }
        for (line, source) in rendered.sources {
            if line < len {
                self.copy.push((base + line, source));
            }
        }
        for mut link in rendered.links {
            if link.line < len {
                link.line += base;
                self.links.push(link);
            }
        }
        for mut copy in rendered.copies {
            if copy.line < len {
                copy.line += base;
                self.copies.push(copy);
            }
        }
    }

    /// Up to `rows` blank separators, never doubling an existing one.
    ///
    /// A section break asks for more air than a turn break, and the collapse
    /// rule still holds: the extras are trimmed so two blocks can never add up to
    /// a double gap already the author intended.
    fn gap(&mut self, rows: usize) {
        // Nothing to separate at the top of a transcript: a leading block must
        // not open with the section air that belongs *between* blocks.
        if self.lines.is_empty() {
            return;
        }
        let mut have = 0;
        for line in self.lines.iter().rev() {
            if glyphs::line_width(line) != 0 {
                break;
            }
            have += 1;
        }
        for _ in have..rows {
            self.push(Line::from(""), None);
        }
    }

    /// One blank separator, never two in a row.
    fn blank(&mut self) {
        self.gap(TURN_GAP);
    }
}

const TEXT: Color = Color::Rgb(220, 223, 228);
const MUTED: Color = Color::Rgb(110, 116, 129);
/// Transparent palettes have no accent hue; follow the terminal foreground.
const ACCENT: Color = Color::Reset;
const SUCCESS: Color = Color::Rgb(126, 199, 149);
const DANGER: Color = Color::Rgb(231, 130, 132);
const WARN: Color = Color::Rgb(229, 192, 123);

fn comment(theme: Theme) -> Color {
    theme::paint_color(theme.comment.unwrap_or(MUTED), theme::depth())
}

fn text_color(theme: Theme) -> Color {
    theme::paint_color(theme.normal.unwrap_or(TEXT), theme::depth())
}

fn accent(theme: Theme) -> Color {
    theme::paint_color(theme.function.unwrap_or(ACCENT), theme::depth())
}

fn dim(theme: Theme) -> Style {
    Style::default().fg(comment(theme))
}

fn italic_dim(theme: Theme) -> Style {
    Style::default()
        .fg(comment(theme))
        .add_modifier(Modifier::ITALIC)
}

/// Prefix spaces so a line ends at the right edge. The padding stays in the
/// spans so mouse selection and search use the same coordinates as the screen.
fn right_align(mut line: Line<'static>, width: usize) -> Line<'static> {
    let padding = width.saturating_sub(glyphs::line_width(&line));
    if padding > 0 {
        line.spans.insert(0, Span::raw(" ".repeat(padding)));
    }
    line
}

/// Horizontal padding inside the bubble's left/right borders.
const BUBBLE_PAD: usize = 1;

/// The text column a paragraph is laid out in: exactly the pane width.
///
/// There is deliberately no ceiling. A conversation should fill the window the
/// reader gave it — a fixed cap (96, then 200) made a 250-column terminal render
/// prose as a narrow strip with a wall of whitespace beside it. Only a tiny pane
/// is floored, so wrapping never degenerates to one cell per line.
fn readable_width(width: usize) -> usize {
    width.max(8)
}

/// Blank rows between a turn's last block and the next turn.
const TURN_GAP: usize = 1;
/// Blank rows before a section heading (compaction summary, note, error).
const SECTION_GAP: usize = 2;

/// Column every block in a pane starts in.
///
/// The thinking header, a tool card's icon, a note's marker and the pane title
/// all lead with two spaces, so their first glyph sits at column 2. The agent's
/// prose uses the same column: one left edge for every block in a pane. It is a
/// fixed offset rather than a share of the width, because a centred column
/// pushed the prose to the right of everything else — at 300 cells it started
/// at column 102 and the transcript looked broken. The measure itself fills the
/// pane from here to its right edge, at any width.
const BODY_LEFT: usize = 2;

/// Longest content line that still leaves room for both borders and the
/// inner horizontal padding.
fn bubble_content_limit(width: usize) -> usize {
    let width = readable_width(width);
    let available = width.saturating_sub(2 * (BUBBLE_PAD + 1)).max(1);
    let preferred = (width * 3 / 4).max(8);
    preferred.min(available).max(1)
}

fn with_panel(style: Style, panel: Option<Color>) -> Style {
    match panel {
        Some(panel) => Style::default().bg(panel).patch(style),
        None => style,
    }
}

fn bubble_border_style(theme: Theme) -> Style {
    with_panel(Style::default().fg(accent(theme)), theme.panel)
}

/// Draw a right-aligned rounded bubble around the rendered content. Padding
/// and borders are normal spans, so click selection, search, and horizontal
/// positioning all see exactly what is drawn.
#[allow(clippy::too_many_arguments)]
fn push_bubble(
    out: &mut Transcript,
    mut content: Vec<Line<'static>>,
    mut sources: Vec<(usize, String)>,
    mut placements: Vec<math_image::Placement>,
    mut pending: Vec<math_image::Pending>,
    mut links: Vec<markdown::LinkSpan>,
    mut copies: Vec<markdown::CopySpan>,
    width: usize,
    theme: Theme,
) {
    // Keep zero-width placeholder rows that an image is painted over. Trimming
    // them would drop an image-only turn (or the leading image of a turn that
    // also has text) before `push_bubble` transfers its placement.
    let image_covers = |line: usize| {
        placements.iter().any(|placement| {
            line >= placement.line
                && line < placement.line + usize::from(placement.image.rows.max(1))
        })
    };
    let mut removed = 0;
    while content
        .first()
        .is_some_and(|line| glyphs::line_width(line) == 0)
        && !image_covers(removed)
    {
        content.remove(0);
        removed += 1;
    }
    while content
        .last()
        .is_some_and(|line| glyphs::line_width(line) == 0)
    {
        let line = removed + content.len() - 1;
        if image_covers(line) {
            break;
        }
        content.pop();
    }
    if content.is_empty() {
        out.blank();
        return;
    }

    let mut content_width = content.iter().map(Line::width).max().unwrap_or(0);
    for placement in &placements {
        let column = usize::from(placement.column);
        let cols = usize::from(placement.image.cols);
        // The formula was centred inside the Markdown render width, so keep
        // that width; otherwise shrinking to the text would right-align it.
        content_width = content_width.max(column + cols).max(2 * column + cols);
    }
    let content_width = content_width.max(1);
    let box_width = content_width + 2 * (BUBBLE_PAD + 1);
    // A user bubble sits against the right edge of the transcript, so the gap
    // between it and the pane border is the same two cells the agent's prose
    // leaves on the left. Measuring against `width` (not a capped readable
    // measure) keeps it there on a very wide terminal too.
    let body_pad = width.saturating_sub(box_width);

    let border = bubble_border_style(theme);
    let panel = with_panel(Style::default(), theme.panel);

    let base = out.lines.len();
    let mut top = Vec::new();
    if body_pad > 0 {
        top.push(Span::raw(" ".repeat(body_pad)));
    }
    top.push(Span::styled(
        format!(
            "{}{}{}",
            glyphs::pick("┌", "+"),
            glyphs::repeat_to(glyphs::current().rule, content_width + 2 * BUBBLE_PAD),
            glyphs::pick("┐", "+"),
        ),
        border,
    ));
    out.push(Line::from(top), None);

    for line in content {
        let line_width = glyphs::line_width(&line);
        let mut spans = Vec::with_capacity(line.spans.len() + 3);
        if body_pad > 0 {
            spans.push(Span::raw(" ".repeat(body_pad)));
        }
        spans.push(Span::styled(glyphs::current().vrule, border));
        spans.push(Span::styled(" ".repeat(BUBBLE_PAD), panel));
        for mut span in line.spans {
            span.style = with_panel(span.style, theme.panel);
            spans.push(span);
        }
        if line_width < content_width {
            spans.push(Span::styled(" ".repeat(content_width - line_width), panel));
        }
        spans.push(Span::styled(" ".repeat(BUBBLE_PAD), panel));
        spans.push(Span::styled(glyphs::current().vrule, border));
        out.push(Line::from(spans), None);
    }

    // The top border occupies one line; content starts below it. The bubble
    // adds `body_pad`, the left border and its inner padding before content.
    let left = body_pad + 1 + BUBBLE_PAD;
    sources.retain(|(line, _)| *line >= removed);
    for (line, source) in sources {
        out.copy.push((base + 1 + line - removed, source));
    }
    links.retain(|link| link.line >= removed);
    for mut link in links {
        link.line = base + 1 + link.line - removed;
        link.start += left;
        link.end += left;
        out.links.push(link);
    }
    copies.retain(|copy| copy.line >= removed);
    for mut copy in copies {
        copy.line = base + 1 + copy.line - removed;
        copy.start += left;
        copy.end += left;
        out.copies.push(copy);
    }
    placements.retain(|placement| placement.line >= removed);
    for mut placement in placements {
        placement.line = base + 1 + placement.line - removed;
        placement.column = (left + usize::from(placement.column)).min(u16::MAX as usize) as u16;
        out.math.push(placement);
    }
    pending.retain(|pending| pending.line >= removed);
    for mut pending in pending {
        pending.line = base + 1 + pending.line - removed;
        out.math_pending.push(pending);
    }

    let mut bottom = Vec::new();
    if body_pad > 0 {
        bottom.push(Span::raw(" ".repeat(body_pad)));
    }
    bottom.push(Span::styled(
        format!(
            "{}{}{}",
            glyphs::pick("└", "+"),
            glyphs::repeat_to(glyphs::current().rule, content_width + 2 * BUBBLE_PAD),
            glyphs::pick("┘", "+"),
        ),
        border,
    ));
    out.push(Line::from(bottom), None);
}

/// A user turn: Markdown wrapped in a right-aligned boxed bubble, opposite the
/// left-aligned agent output.
fn user_message(
    out: &mut Transcript,
    text: &str,
    images: &[ImageAttachment],
    width: usize,
    theme: Theme,
    base: Option<&Path>,
) {
    let content_width = bubble_content_limit(width);
    let (mut content, mut placements) = thumbnail_rows(images, content_width, theme, base);
    let image_lines = content.len();
    let mut sources = Vec::new();
    let mut math_pending = Vec::new();
    let mut links = Vec::new();
    let mut copies = Vec::new();
    let text = text.trim_end();
    if !text.is_empty() {
        // The bubble supplies its own horizontal padding, so render without
        // the transcript's usual two-cell left gutter. Display math still uses
        // a LaTeX image; `push_bubble` translates its anchors into the box.
        let rendered = markdown::render_with_indent_detailed(
            text,
            content_width.max(1),
            theme,
            "",
            true,
            base,
        );
        content.extend(rendered.lines);
        sources.extend(
            rendered
                .sources
                .into_iter()
                .map(|(line, source)| (image_lines + line, source)),
        );
        placements.extend(rendered.images.into_iter().map(|mut placement| {
            placement.line += image_lines;
            placement
        }));
        math_pending.extend(rendered.pending.into_iter().map(|mut pending| {
            pending.line += image_lines;
            pending
        }));
        links.extend(rendered.links.into_iter().map(|mut link| {
            link.line += image_lines;
            link
        }));
        copies.extend(rendered.copies.into_iter().map(|mut copy| {
            copy.line += image_lines;
            copy
        }));
    }
    push_bubble(
        out,
        content,
        sources,
        placements,
        math_pending,
        links,
        copies,
        width,
        theme,
    );
    out.blank();
}

/// Agent output: rendered as Markdown, indented only enough to breathe, with
/// no role label.
#[allow(clippy::too_many_arguments)]
fn assistant_message(
    out: &mut Transcript,
    text: &str,
    attachments: &[ImageAttachment],
    cancelled: bool,
    width: usize,
    theme: Theme,
    images: bool,
    base: Option<&Path>,
) {
    assistant_turn(
        out,
        text,
        attachments,
        cancelled,
        width,
        theme,
        images,
        base,
    );
}

/// One agent turn. The prose shares [`BODY_LEFT`] with the thinking header and
/// every tool card, so the pane reads as one column; the user's turn is the only
/// block that moves to the right, which is what tells the two speakers apart.
#[allow(clippy::too_many_arguments)]
fn assistant_turn(
    out: &mut Transcript,
    text: &str,
    attachments: &[ImageAttachment],
    cancelled: bool,
    width: usize,
    theme: Theme,
    images: bool,
    base: Option<&Path>,
) {
    // The offset is part of the *indent* rather than a narrower paragraph rect:
    // the spaces really occupy those cells, so mouse columns, search highlights
    // and image placements keep one coordinate system.
    let measure = readable_width(width);
    let margin = BODY_LEFT;
    let indent = " ".repeat(margin);
    let total = (margin + measure).min(width);
    let mut rendered = markdown::render_with_indent_detailed(
        text.trim_end_matches('\n'),
        total.max(1),
        theme,
        &indent,
        images,
        base,
    );
    if rendered.lines.is_empty() && attachments.is_empty() {
        // Carries the indent, so an empty turn still occupies its column.
        rendered.lines.push(Line::from(indent.clone()));
    }
    if cancelled {
        if let Some(last) = rendered.lines.last_mut() {
            last.spans.push(Span::styled("  · cancelled", dim(theme)));
        }
    }
    out.push_rendered(rendered);
    for (index, attachment) in attachments.iter().enumerate() {
        push_image_attachment(out, attachment, index + 1, width, theme, base);
    }
    out.blank();
}

/// Place a provider-returned or user-attached image outside a chat bubble.
/// Undrawable images keep a one-line label instead of disappearing.
fn push_image_attachment(
    out: &mut Transcript,
    attachment: &ImageAttachment,
    number: usize,
    width: usize,
    theme: Theme,
    base: Option<&Path>,
) {
    let prefix_width = BODY_INDENT.len();
    let avail = width.saturating_sub(prefix_width).max(1);
    let Some(image) = render_attachment(attachment, avail, base) else {
        out.push(
            Line::from(vec![
                Span::raw(BODY_INDENT),
                Span::styled(format!("[image {number}]"), dim(theme)),
            ]),
            None,
        );
        return;
    };
    let start = out.lines.len();
    let rows = usize::from(image.rows.max(1));
    let cols = usize::from(image.cols);
    let pad = avail.saturating_sub(cols) / 2;
    for _ in 0..rows {
        out.push(Line::from(Span::raw(BODY_INDENT)), None);
    }
    out.math.push(math_image::Placement {
        line: start,
        column: (prefix_width + pad).min(u16::MAX as usize) as u16,
        image,
        source: attachment_source(attachment),
    });
}

/// The reopenable origin of an attachment, mirroring `render_attachment`'s
/// branch order so a magnified view can reproduce what was drawn.
fn attachment_source(attachment: &ImageAttachment) -> ImageSource {
    if !attachment.data.is_empty() {
        ImageSource::Base64(attachment.data.clone())
    } else if attachment.path.starts_with("http://") || attachment.path.starts_with("https://") {
        ImageSource::Remote(attachment.path.clone())
    } else if attachment.path.starts_with("data:") {
        ImageSource::DataUri(attachment.path.clone())
    } else if !attachment.path.is_empty() {
        ImageSource::File(PathBuf::from(&attachment.path))
    } else {
        ImageSource::None
    }
}

/// Resolve one attachment to a thumbnail. Inline payloads are decoded
/// directly; URLs are downloaded by the image worker and local paths are read
/// from disk relative to the session cwd.
fn render_attachment(
    attachment: &ImageAttachment,
    width: usize,
    base: Option<&Path>,
) -> Option<math_image::MathImage> {
    let cols = Some(width.min(u16::MAX as usize) as u16);
    if !attachment.data.is_empty() {
        math_image::render_base64(&attachment.data, cols, None)
    } else if attachment.path.starts_with("http://") || attachment.path.starts_with("https://") {
        math_image::render_remote(&attachment.path, cols, None)
    } else if attachment.path.starts_with("data:") {
        math_image::render_data_uri(&attachment.path, cols, None)
    } else if !attachment.path.is_empty() {
        math_image::render_file(Path::new(&attachment.path), base, cols, None)
    } else {
        None
    }
}

/// A one-line status note (context changes, errors).
fn note(out: &mut Transcript, marker: char, text: &str, color: Color, width: usize) {
    // A section break gets more air than a turn break, so the eye can tell
    // "new topic" from "new speaker". `gap` folds this into any separator the
    // previous block already left, so the total is `SECTION_GAP`, never a sum.
    out.gap(SECTION_GAP);
    let prefix = format!("  {marker} ");
    let prefix_width = glyphs::width(prefix.as_str());
    let style = Style::default().fg(color);
    let wrapped = wrap_text(text, width.saturating_sub(prefix_width).max(1));
    for (index, segment) in wrapped.into_iter().enumerate() {
        let lead = if index == 0 {
            Span::styled(prefix.clone(), style.add_modifier(Modifier::BOLD))
        } else {
            Span::raw(" ".repeat(prefix_width))
        };
        out.push(Line::from(vec![lead, Span::styled(segment, style)]), None);
    }
    out.blank();
}

/// A stored compaction: one quiet divider, folded for automatic summaries and
/// open for manual ones. Expanding it shows the Markdown the next model
/// continues from, which is the only record of what replaced the history.
///
/// In-flight compactions use [`compaction_live`] instead: their text is still
/// arriving, so folding it would hide the progress the user is waiting for.
#[allow(clippy::too_many_arguments)]
fn compaction_summary(
    out: &mut Transcript,
    id: FoldId,
    summary: &str,
    automatic: bool,
    folds: &HashMap<FoldId, bool>,
    width: usize,
    theme: Theme,
    images: bool,
    base: Option<&Path>,
) {
    let indent = "    ";
    let content_width = width.saturating_sub(indent.len()).max(1);
    let body = display_summary(summary);
    // Automatic summaries start folded so a long session does not grow by a
    // wall of text; a manual compaction opens because the user asked for it.
    let open = folds.get(&id).copied().unwrap_or(!automatic);
    let fold = Fold { id, open };
    let rows = body
        .lines()
        .map(|line| wrap_text(line, content_width).len())
        .sum::<usize>()
        .max(1);
    out.gap(SECTION_GAP);
    let style = Style::default().fg(comment(theme));
    let header = if rows == 1 {
        "context compacted · 1 line".to_string()
    } else {
        format!("context compacted · {rows} lines")
    };
    out.push(
        Line::from(vec![
            Span::styled("  ◇ ".to_string(), style.add_modifier(Modifier::BOLD)),
            Span::styled(header, style),
        ]),
        Some(fold),
    );
    if open {
        let rendered =
            markdown::render_with_indent_detailed(body, content_width, theme, indent, images, base);
        out.push_rendered(rendered);
    }
    out.blank();
}

/// A compaction that is still writing its summary. The text streams in, so it
/// stays fully visible; the stored event replaces it with the foldable divider
/// once the daemon finishes.
fn compaction_live(
    out: &mut Transcript,
    summary: &str,
    width: usize,
    theme: Theme,
    images: bool,
    base: Option<&Path>,
) {
    note(out, '◇', "context compacted", comment(theme), width);
    let indent = "    ";
    let content_width = width.saturating_sub(indent.len()).max(1);
    let rendered = markdown::render_with_indent_detailed(
        display_summary(summary),
        content_width,
        theme,
        indent,
        images,
        base,
    );
    out.push_rendered(rendered);
    out.blank();
}

/// Stored summaries start with the instruction addressed to the model that
/// continues the task. The user-facing summary is everything after it; without
/// stripping it, the text would also gain the prefix the moment the live
/// (prefix-free) block is replaced by the stored one.
fn display_summary(summary: &str) -> &str {
    summary
        .strip_prefix(eix_core::event::COMPACTION_PREFIX)
        .map(str::trim_start)
        .unwrap_or(summary)
}

/// The "Thinking" module: a collapsible, quietly styled header over the chain
/// of thought. While the model is still thinking, the body is a fixed-height
/// window that tails the latest output. Once thinking ends the block collapses;
/// expanding it later shows the complete reasoning, not just the window.
/// Reasoning models also emit `$$...$$` formulas, so both views use the same
/// image/2D renderer as assistant output instead of printing raw TeX.
#[allow(clippy::too_many_arguments)]
fn thinking(
    out: &mut Transcript,
    id: FoldId,
    text: &str,
    thinking: bool,
    width: usize,
    theme: Theme,
    folds: &HashMap<FoldId, bool>,
    images: bool,
) {
    let inner = width.saturating_sub(6).max(1);
    // Active thinking opens its fixed window; a finished block starts folded.
    let open = folds.get(&id).copied().unwrap_or(thinking);
    let fold = Fold { id, open };
    let closed_lines = || {
        text.trim_end()
            .lines()
            .map(|line| wrap_text(line, inner).len())
            .sum::<usize>()
            .max(1)
    };
    let icon = thinking_icon();
    let header = if thinking {
        format!("  {icon} Thinking…")
    } else {
        let lines = closed_lines();
        if lines == 1 {
            format!("  {icon} Thinking · 1 line")
        } else {
            format!("  {icon} Thinking · {lines} lines")
        }
    };
    out.push(
        Line::from(Span::styled(header, italic_dim(theme))),
        Some(fold),
    );
    if open {
        if thinking {
            thinking_window(out, text.trim_end(), width, theme, fold);
        } else {
            let indent = thinking_indent();
            let mut rich = rich_text(
                text.trim_end(),
                width,
                theme,
                &indent,
                italic_dim(theme),
                images,
            );
            decorate_thinking_timeline(&mut rich.lines, theme, false, &indent);
            let base_line = out.lines.len();
            for line in rich.lines {
                out.push(line, Some(fold));
            }
            for mut placement in rich.math {
                placement.line += base_line;
                out.math.push(placement);
            }
            for mut pending in rich.pending {
                pending.line += base_line;
                out.math_pending.push(pending);
            }
            for (line, source) in rich.sources {
                out.copy.push((base_line + line, source));
            }
            for mut link in rich.links {
                link.line += base_line;
                out.links.push(link);
            }
        }
    }
    out.blank();
}

/// Draw the fixed-height live viewport as a timeline: a left rule instead of a
/// box, with only the tail of the stream visible. A long reasoning stream never
/// grows the transcript.
fn thinking_window(out: &mut Transcript, text: &str, width: usize, theme: Theme, fold: Fold) {
    let indent = thinking_indent();
    // Only the newest rows are drawn. Rendering the whole reasoning buffer and
    // throwing all but twelve rows away made the cost of every streaming delta
    // grow with the whole turn. Keep enough chars to cover the window plus
    // markdown/math context around it.
    let keep = width
        .saturating_mul(THINKING_WINDOW_ROWS.saturating_mul(8))
        .max(1_024);
    let rich = rich_text(
        bounded_tail(text, keep),
        width,
        theme,
        &indent,
        italic_dim(theme),
        false,
    );
    let start = rich.lines.len().saturating_sub(THINKING_WINDOW_ROWS);
    let mut rows = Vec::with_capacity(THINKING_WINDOW_ROWS);
    for index in 0..THINKING_WINDOW_ROWS {
        rows.push(
            rich.lines
                .get(start + index)
                .cloned()
                .unwrap_or_else(|| Line::from(Span::raw(indent.clone()))),
        );
    }
    decorate_thinking_timeline(&mut rows, theme, start > 0, &indent);
    for (index, line) in rows.into_iter().enumerate() {
        let distance = index.min(THINKING_WINDOW_ROWS - 1 - index);
        let opacity = THINKING_FADE.get(distance).copied().unwrap_or(1.0);
        out.push(fade_line(line, theme, opacity), Some(fold));
    }
}

/// Replace the left rule with a node when a rendered line starts a new idea.
/// The classifier only uses visible structure (heading, paragraph break), so it
/// stays cheap and never second-guesses the model's prose.
fn decorate_thinking_timeline(
    lines: &mut [Line<'static>],
    theme: Theme,
    truncated_above: bool,
    indent: &str,
) {
    let mut previous_blank = true;
    let mut seen_content = false;
    for (index, line) in lines.iter_mut().enumerate() {
        let Some(prefix) = line.spans.first() else {
            continue;
        };
        if prefix.content.as_ref() != indent {
            continue;
        }
        let body: String = line
            .spans
            .iter()
            .skip(1)
            .map(|span| span.content.as_ref())
            .collect();
        let blank = body.trim().is_empty();
        let node = if truncated_above && index == 0 {
            Some(thinking_hidden())
        } else if blank {
            None
        } else if body.trim_start().starts_with('#') {
            Some(thinking_heading())
        } else if !seen_content {
            Some(thinking_start())
        } else if previous_blank {
            Some(thinking_point())
        } else {
            None
        };
        line.spans[0] = match node {
            Some(glyph) => Span::styled(glyph, dim(theme)),
            None => Span::styled(indent.to_string(), dim(theme)),
        };
        if !blank {
            seen_content = true;
        }
        previous_blank = blank;
    }
}

/// Blend a line toward the pane background. Terminals have no alpha channel,
/// so opacity is approximated per span; non-RGB colors fall back to `DIM`.
fn fade_line(mut line: Line<'static>, theme: Theme, opacity: f32) -> Line<'static> {
    if opacity >= 1.0 {
        return line;
    }
    let background = super::diff::base_background(theme);
    for span in &mut line.spans {
        let style = span.style;
        let foreground = style.fg.unwrap_or_else(|| comment(theme));
        span.style = match (
            super::syntax::rgb(foreground),
            super::syntax::rgb(background),
        ) {
            (Some((red, green, blue)), Some((bg_red, bg_green, bg_blue))) => style.fg(Color::Rgb(
                crate::tui::theme::blend_channel(red, bg_red, opacity),
                crate::tui::theme::blend_channel(green, bg_green, opacity),
                crate::tui::theme::blend_channel(blue, bg_blue, opacity),
            )),
            _ => style.add_modifier(Modifier::DIM),
        };
    }
    line
}

/// A piece of plain text with the display-math spans pulled out.
enum MathSegment<'a> {
    Text(&'a str),
    Display(&'a str),
}

/// Split `text` on `$$...$$`. Unclosed delimiters stay literal text.
fn math_segments(text: &str) -> Vec<MathSegment<'_>> {
    let bytes = text.as_bytes();
    let mut segments = Vec::new();
    let mut start = 0;
    let mut index = 0;
    while index + 1 < bytes.len() {
        if bytes[index] == b'$' && bytes[index + 1] == b'$' && !is_escaped(bytes, index) {
            if let Some(close) = text[index + 2..].find("$$") {
                let close = index + 2 + close;
                if close > index + 2 {
                    if start < index {
                        segments.push(MathSegment::Text(&text[start..index]));
                    }
                    segments.push(MathSegment::Display(&text[index + 2..close]));
                    index = close + 2;
                    start = index;
                    continue;
                }
            }
        }
        index += 1;
    }
    if start < text.len() {
        segments.push(MathSegment::Text(&text[start..]));
    }
    if segments.is_empty() {
        segments.push(MathSegment::Text(text));
    }
    segments
}

fn is_escaped(bytes: &[u8], index: usize) -> bool {
    let mut backslashes = 0;
    let mut cursor = index;
    while cursor > 0 && bytes[cursor - 1] == b'\\' {
        backslashes += 1;
        cursor -= 1;
    }
    backslashes % 2 == 1
}

struct Rich {
    lines: Vec<Line<'static>>,
    math: Vec<math_image::Placement>,
    pending: Vec<math_image::Pending>,
    /// Line -> LaTeX source, so copying a formula in plain tool output or
    /// reasoning still yields the source rather than the ASCII approximation.
    sources: Vec<(usize, String)>,
    /// Clickable bare URLs found in the plain text.
    links: Vec<markdown::LinkSpan>,
}

/// Render plain text (tool output, reasoning) while turning `$$...$$` into a
/// display-math image or the 2D character layout. Inline `$...$` stays literal.
fn rich_text(
    text: &str,
    width: usize,
    theme: Theme,
    prefix: &str,
    style: Style,
    images: bool,
) -> Rich {
    rich_text_inner(
        text,
        width,
        theme,
        prefix,
        style,
        images,
        math_image::raw_source(),
    )
}

#[allow(clippy::too_many_arguments)]
fn rich_text_inner(
    text: &str,
    width: usize,
    theme: Theme,
    prefix: &str,
    style: Style,
    images: bool,
    raw: bool,
) -> Rich {
    let prefix_width = glyphs::width(prefix);
    let avail = width.saturating_sub(prefix_width).max(1);
    let mut rich = Rich {
        lines: Vec::new(),
        math: Vec::new(),
        pending: Vec::new(),
        sources: Vec::new(),
        links: Vec::new(),
    };
    let color = markdown::math_text_color(theme);
    for segment in math_segments(text) {
        match segment {
            MathSegment::Text(text) => {
                let (lines, links) = markdown::plain_text_lines(text, width, prefix, style, theme);
                let base = rich.lines.len();
                for mut link in links {
                    link.line += base;
                    rich.links.push(link);
                }
                rich.lines.extend(lines);
            }
            MathSegment::Display(source) => {
                if raw {
                    for line in markdown::raw_math_lines(source, avail) {
                        rich.lines.push(Line::from(vec![
                            Span::raw(prefix.to_string()),
                            Span::styled(line, style),
                        ]));
                    }
                    continue;
                }
                let image = images.then(|| math_image::render(source, avail, color));
                let start = rich.lines.len();
                if let Some(Some(image)) = image {
                    let rows = usize::from(image.rows.max(1));
                    let cols = usize::from(image.cols);
                    let pad = avail.saturating_sub(cols) / 2;
                    let column = (prefix_width + pad).min(u16::MAX as usize) as u16;
                    for _ in 0..rows {
                        rich.lines.push(Line::from(Span::raw(prefix.to_string())));
                    }
                    rich.math.push(math_image::Placement {
                        line: start,
                        column,
                        image,
                        // Compiled display math: regenerated from TeX, not reopened.
                        source: ImageSource::None,
                    });
                } else {
                    if images
                        && math_image::pending(math_image::Kind::Latex, source, avail, color, false)
                    {
                        rich.pending.push(math_image::Pending {
                            kind: math_image::Kind::Latex,
                            line: start,
                            source: source.to_string(),
                            width: avail,
                            color,
                            inline: false,
                        });
                    }
                    for line in super::math::display(source, avail, style) {
                        let mut spans = vec![Span::raw(prefix.to_string())];
                        spans.extend(line.spans);
                        rich.lines.push(Line::from(spans));
                    }
                }
                for line in start..rich.lines.len() {
                    rich.sources.push((line, source.to_string()));
                }
            }
        }
    }
    rich
}

/// A tool invocation: a compact summary with the status on the following line,
/// expanding into args, approval diff and output. The summary is one line; a
/// long shell command moves into the body, which otherwise stays quiet: four
/// spaces, no `input`/`output` labels.
fn tool_block(
    out: &mut Transcript,
    block: &ToolBlock,
    width: usize,
    theme: Theme,
    folds: &HashMap<FoldId, bool>,
    base: Option<&Path>,
) {
    let id = FoldId::Event(block.seq);
    // File-writing tools keep their vimdiff-style preview visible after the
    // call finishes, and a successful `view_image` keeps its thumbnail: the
    // picture is the whole point of that call, so folding it away would hide
    // the result behind a summary line. Failed calls open so their actual error
    // is visible; other in-flight calls open so their arguments are visible,
    // and successful finished calls collapse to the summary line.
    let failed = failed_result(block);
    let default_open = is_file_change_tool(&block.tool)
        || is_image_preview(block)
        || failed
        || (block.result.is_none() && (block.approval.is_none() || is_command_tool(&block.tool)));
    let open = folds.get(&id).copied().unwrap_or(default_open);
    let fold = Fold { id, open };

    let color = status_color(block, theme);
    let status_label = status_label(block);
    // `output` is the provider view: it may be elided in the middle. Say so on
    // the status line instead of letting the model's clipped copy look whole.
    let status = match block.result.as_ref() {
        Some(result) if result.truncated => format!("{status_label} · truncated"),
        _ => status_label.to_string(),
    };
    // A routed task answers with its lifecycle state and id. That is more
    // useful than "ok", and it tells the reader which task the card is about.
    let (status, color) = task_status(block, theme).unwrap_or((status, color));
    let shell = is_command_tool(&block.tool);
    let shell_failed = shell && failed;
    let shell_success = shell && !failed && block.result.is_some();
    // A failed shell command gets the failed glyph so the outcome does not rely
    // on colour alone. Successful commands keep their tool icon and the normal
    // text colour: success is the default state rather than something to colour.
    let icon = if shell_failed {
        glyphs::current().failed
    } else {
        tool_icon(&block.tool, &block.arguments)
    };
    let shell_text_style = if shell_failed {
        Style::default().fg(color)
    } else if shell_success {
        Style::default().fg(text_color(theme))
    } else if shell {
        Style::default().fg(color).add_modifier(Modifier::BOLD)
    } else {
        Style::default()
            .fg(text_color(theme))
            .add_modifier(Modifier::BOLD)
    };
    let shell_lead_style = if shell_failed {
        Style::default().fg(color)
    } else if shell_success {
        dim(theme)
    } else if shell {
        Style::default().fg(color)
    } else {
        dim(theme)
    };
    // Two spaces plus a fixed two-cell icon column.
    let prefix_width = 5;
    let summary = if shell {
        collapsed_command_summary(command_text(block))
    } else {
        tool_summary(block)
    };
    let room = width.saturating_sub(prefix_width + 1).max(8);
    // Collapsed cards keep one truncated command line. Expanded shell cards
    // wrap the full command in the header so the command appears exactly once.
    // Finished shell cards encode failure with red text and a failed icon, and
    // keep successful commands in the normal text colour instead of an extra
    // ok/failed status row.
    let command = if open && shell {
        command_text(block).trim_end()
    } else {
        ""
    };
    if !command.is_empty() {
        push_command_header(
            out,
            icon,
            command,
            width,
            shell_text_style,
            shell_lead_style,
            fold,
        );
    } else {
        // Collapsed summaries use all the room the pane gives them; shell
        // summaries still truncate on a word or shell-separator boundary.
        let summary = if shell {
            truncate_command(&summary, room)
        } else {
            truncate(&summary, room)
        };
        out.push(
            Line::from(vec![
                Span::styled(format!("  {}", icon_cell(icon)), shell_lead_style),
                Span::styled(summary, shell_text_style),
            ]),
            Some(fold),
        );
    }

    // Finished shell cards already encode success/failure in the command
    // colour and expand failures in place, so the extra status row is only
    // kept while a command is running/awaiting approval or when truncation
    // needs to be called out.
    let finished_shell = shell
        && block.result.is_some()
        && !block.result.as_ref().is_some_and(|result| result.truncated);
    if !finished_shell {
        // Keep statuses under the command instead of right-aligning them: user
        // turns also live on the right, so a second right edge looks noisy.
        let status = truncate(&status, width.saturating_sub(prefix_width + 2).max(4));
        let status_line = Line::from(vec![
            Span::raw(" ".repeat(prefix_width)),
            Span::styled(
                format!("{} ", status_dot(block)),
                Style::default().fg(color),
            ),
            Span::styled(status, Style::default().fg(color)),
        ]);
        out.push(status_line, Some(fold));
    }

    if open {
        // `push_*` subtracts `BODY_INDENT` itself, so pass the full line width.
        if matches!(block.tool.as_str(), "spawn_task" | "update_task") {
            push_task_detail(out, block, width, theme, fold);
        } else if is_command_tool(&block.tool) {
            // The header already wraps the full command; the body adds only
            // the working directory, never a second copy of the command.
            push_command_cwd(out, block, width, theme, fold);
        } else {
            push_body(out, &detail_text(block), width, theme, fold);
        }
        let patch_diff = block.patch.as_ref().and_then(|patch| patch.diff.as_deref());
        if let Some(approval) = &block.approval {
            push_body(out, &approval.summary, width, theme, fold);
            // A rendered patch result carries the bytes that actually landed
            // on disk (including formatting). Prefer it over the pre-approval
            // preview so the card does not show stale content.
            if patch_diff.is_none() {
                if let Some(diff) = &approval.diff {
                    push_diff(out, diff_path(block), diff, width, theme, fold);
                }
            }
        }
        if let Some(diff) = patch_diff {
            push_diff(out, diff_path(block), diff, width, theme, fold);
        }
        if block.tool == "view_image" && block.result.as_ref().is_some_and(|result| result.ok) {
            if let Some(path) = block.arguments.get("path").and_then(Value::as_str) {
                push_thumbnail(out, Path::new(path), base, width, fold);
            }
        }
        if let Some(result) = &block.result {
            match block.tool.as_str() {
                // The card's status line already carries the task and state;
                // the raw `{task_id, state, session_id}` adds nothing.
                "spawn_task" | "route_task" | "cancel_task" | "update_task" => {}
                "task_report" => push_task_report(out, result, width, theme, fold),
                "list_tasks" => push_task_board(out, result, width, theme, fold),
                "spawn_worker" => {
                    if let Some(id) = task_field(&result.output, "session_id") {
                        push_task_kv(out, "worker", &id, width, theme, fold);
                    }
                }
                _ if shell && failed => {
                    // A failed command's reason is usually at the end (stderr
                    // and the exit-code footer), so keep the tail visible.
                    push_output_tail(out, result.output.trim_end(), width, theme, fold)
                }
                _ => push_output(out, result.output.trim_end(), width, theme, fold),
            }
            // The daemon spills the complete result to disk when the provider
            // view is elided; point at it so the user can read the rest.
            if let Some(spill) = result.spill.as_deref() {
                push_body(out, &format!("full output: {spill}"), width, theme, fold);
            }
        } else if let Some(decision) = &block.approval_resolved {
            push_body(
                out,
                &format!("approval {decision} in the parent session"),
                width,
                theme,
                fold,
            );
        } else if block.approval.is_some() {
            push_body(
                out,
                "approval required — press y to approve, n to deny",
                width,
                theme,
                fold,
            );
        } else {
            push_body(out, "…", width, theme, fold);
        }
    }
    out.blank();
}

/// The live window stays a fixed height while the child works. It shows the
/// newest activity at the bottom so updates replace the viewport in place
/// instead of growing the transcript.
const SUBAGENT_WINDOW_ROWS: usize = 5;
/// Completed agents show only their answer; long answers are capped.
const SUBAGENT_RESULT_ROWS: usize = 12;

/// A child agent rendered in place of the parent's `spawn_agent` tool card.
fn subagent_block(
    out: &mut Transcript,
    block: &ToolBlock,
    subagent: &Subagent,
    width: usize,
    theme: Theme,
    folds: &HashMap<FoldId, bool>,
) {
    let id = FoldId::Event(block.seq);
    let open = folds.get(&id).copied().unwrap_or(true);
    let fold = Fold { id, open };

    let finished = subagent.status != SubagentStatus::Running || block.result.is_some();
    let failed = subagent.status == SubagentStatus::Failed
        || subagent.error.is_some()
        || block.result.as_ref().is_some_and(|result| !result.ok);
    let (label, dot, color) = if !finished {
        ("running", glyphs::current().running, accent(theme))
    } else if failed {
        (
            "failed",
            glyphs::current().failed,
            theme::paint_color(theme.error.unwrap_or(DANGER), theme::depth()),
        )
    } else {
        (
            "done",
            glyphs::current().ok,
            theme::paint_color(theme.diff_add.unwrap_or(SUCCESS), theme::depth()),
        )
    };

    let name = if subagent.name.trim().is_empty() {
        block
            .arguments
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| !name.trim().is_empty())
            .unwrap_or("agent")
    } else {
        subagent.name.as_str()
    };
    let prefix = format!("  {dot} {} ", glyphs::pick("↳", "\\"));
    let prefix_width = glyphs::width(prefix.as_str());
    let label_width = label.len() + 3; // glyphs::sep() + label
    let name = truncate(
        name,
        width.saturating_sub(prefix_width + label_width).max(4),
    );
    out.push(
        Line::from(vec![
            Span::styled(prefix, Style::default().fg(color)),
            Span::styled(
                name,
                Style::default()
                    .fg(text_color(theme))
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(format!(" · {label}"), Style::default().fg(color)),
        ]),
        Some(fold),
    );

    if open {
        if finished {
            subagent_result(out, block, subagent, width, theme, fold);
        } else {
            subagent_window(out, subagent, width, theme, fold);
        }
    }
    out.blank();
}

/// Draw the fixed-height live viewport for a running child agent.
fn subagent_window(
    out: &mut Transcript,
    subagent: &Subagent,
    width: usize,
    theme: Theme,
    fold: Fold,
) {
    let box_width = width.saturating_sub(BODY_INDENT.len()).max(6);
    let inner_width = box_width.saturating_sub(4).max(1);
    // Activity lines are the child's stored events. Its current thinking is
    // streamed as deltas and stored later, so append the live tail here and
    // let the window scroll it into view like any other newest row.
    let mut rows: Vec<(String, bool)> = subagent_activity(subagent)
        .into_iter()
        .map(|text| (text, false))
        .collect();
    if !subagent.reasoning.trim().is_empty() {
        rows.push((format!("{} Thinking…", thinking_icon()), true));
        rows.extend(
            wrapped_tail(
                &subagent.reasoning,
                inner_width,
                SUBAGENT_WINDOW_ROWS.saturating_sub(2),
            )
            .into_iter()
            .map(|line| (line, true)),
        );
    }
    if rows.is_empty() {
        rows.push(("waiting for agent…".to_string(), false));
    }
    if rows.len() > SUBAGENT_WINDOW_ROWS {
        let keep = SUBAGENT_WINDOW_ROWS.saturating_sub(1);
        rows = rows.split_off(rows.len().saturating_sub(keep));
        rows.insert(0, ("…".to_string(), false));
    }

    out.push(
        Line::from(Span::styled(
            format!(
                "{BODY_INDENT}{}{}{}",
                glyphs::pick("┌", "+"),
                glyphs::repeat_to(glyphs::current().rule, box_width.saturating_sub(2)),
                glyphs::pick("┐", "+"),
            ),
            dim(theme),
        )),
        Some(fold),
    );
    for index in 0..SUBAGENT_WINDOW_ROWS {
        let (text, thinking) = rows
            .get(index)
            .map(|(text, thinking)| (text.as_str(), *thinking))
            .unwrap_or(("", false));
        let text = truncate(text, inner_width);
        let padding = inner_width.saturating_sub(glyphs::width(text.as_str()));
        let style = if text.is_empty() || text == "waiting for agent…" {
            dim(theme)
        } else if thinking {
            italic_dim(theme)
        } else {
            Style::default().fg(text_color(theme))
        };
        out.push(
            Line::from(vec![
                Span::raw(BODY_INDENT),
                Span::styled(format!("{} ", glyphs::current().vrule), dim(theme)),
                Span::styled(text, style),
                Span::raw(" ".repeat(padding)),
                Span::styled(format!(" {}", glyphs::current().vrule), dim(theme)),
            ]),
            Some(fold),
        );
    }
    out.push(
        Line::from(Span::styled(
            format!(
                "{BODY_INDENT}{}{}{}",
                glyphs::pick("└", "+"),
                glyphs::repeat_to(glyphs::current().rule, box_width.saturating_sub(2)),
                glyphs::pick("┘", "+"),
            ),
            dim(theme),
        )),
        Some(fold),
    );
}

/// Last `chars` characters of `text`, starting after the first newline when
/// the head was cut so the tail does not begin mid-line. `text.len()` is a
/// cheap upper bound: when it fits, nothing is scanned.
fn bounded_tail(text: &str, chars: usize) -> &str {
    if chars == 0 || text.len() <= chars {
        return text;
    }
    let start = text
        .char_indices()
        .rev()
        .nth(chars - 1)
        .map(|(index, _)| index)
        .unwrap_or(0);
    let tail = &text[start..];
    match tail.find('\n') {
        Some(index) if index + 1 < tail.len() => &tail[index + 1..],
        _ => tail,
    }
}

/// Wrap the end of `text` into at most `rows` lines. Thinking grows without
/// bound while it streams, and only the visible tail is drawn, so keep the
/// work proportional to the window instead of the whole buffer.
fn wrapped_tail(text: &str, width: usize, rows: usize) -> Vec<String> {
    if rows == 0 {
        return Vec::new();
    }
    // Two cells per row of slack: wrapping re-measures the exact lines below.
    let keep = width
        .saturating_mul(rows)
        .saturating_mul(2)
        .max(width)
        .max(1);
    let truncated = text.chars().nth(keep).is_some();
    let mut chars: Vec<char> = text.chars().rev().take(keep).collect();
    chars.reverse();
    let tail: String = chars.into_iter().collect();
    // A truncated head may start mid-line; drop that partial row so the first
    // drawn line is whole. Untruncated text keeps every line.
    let tail = if truncated {
        match tail.split_once('\n') {
            Some((_, rest)) => rest,
            None => tail.as_str(),
        }
    } else {
        tail.as_str()
    };
    let mut lines: Vec<String> = tail
        .lines()
        .flat_map(|line| wrap_text(line, width))
        .collect();
    if lines.len() > rows {
        lines = lines.split_off(lines.len() - rows);
    }
    lines
}

/// After completion the child's process disappears; only its answer remains.
fn subagent_result(
    out: &mut Transcript,
    block: &ToolBlock,
    subagent: &Subagent,
    width: usize,
    theme: Theme,
    fold: Fold,
) {
    let error = subagent
        .error
        .as_deref()
        .filter(|text| !text.trim().is_empty())
        .or_else(|| {
            block
                .result
                .as_ref()
                .filter(|result| !result.ok && !result.output.trim().is_empty())
                .map(|result| result.output.as_str())
        });
    let text = if let Some(error) = error {
        error.trim()
    } else {
        subagent
            .result
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .or_else(|| {
                block
                    .result
                    .as_ref()
                    .map(|result| agent_result_body(&result.output))
                    .filter(|text| !text.is_empty())
            })
            .unwrap_or("(no result)")
    };
    let color = if error.is_some() {
        theme::paint_color(theme.error.unwrap_or(DANGER), theme::depth())
    } else {
        text_color(theme)
    };
    let style = if text == "(no result)" {
        dim(theme)
    } else {
        Style::default().fg(color)
    };
    // The child agent's answer reads like a message from the other side of the
    // conversation, so it is right-aligned against the same edge the user's
    // bubble ends at.
    let wrapped: Vec<String> = text
        .lines()
        .flat_map(|line| wrap_text(line, width.max(1)))
        .collect();
    for segment in wrapped.iter().take(SUBAGENT_RESULT_ROWS) {
        out.push(
            right_align(Line::from(Span::styled(segment.clone(), style)), width),
            Some(fold),
        );
    }
    if wrapped.len() > SUBAGENT_RESULT_ROWS {
        out.push(
            right_align(Line::from(Span::styled("…", dim(theme))), width),
            Some(fold),
        );
    }
}

/// Compact activity feed for the live window. This intentionally keeps only
/// the first line of each event so the viewport stays a fixed size.
pub(crate) fn subagent_activity(subagent: &Subagent) -> Vec<String> {
    subagent.events.iter().flat_map(activity_lines).collect()
}

/// The newest line the compact card/window would show, without formatting the
/// whole event log. Used by the sub-agent picker rows.
pub(crate) fn last_activity(subagent: &Subagent) -> Option<String> {
    subagent
        .events
        .iter()
        .rev()
        .find_map(|event| activity_lines(event).pop())
}

fn activity_lines(event: &SessionEvent) -> Vec<String> {
    let mut lines = Vec::new();
    match event.kind {
        EventKind::UserMessage => {
            if let Ok(payload) = UserMessagePayload::deserialize(&event.payload) {
                let text = first_line(&payload.text);
                if !text.is_empty() {
                    lines.push(format!("{} {text}", glyphs::pick("▶", ">")));
                }
            }
        }
        EventKind::AssistantMessage => {
            if let Ok(payload) = AssistantMessagePayload::deserialize(&event.payload) {
                if let Some(reasoning) = payload
                    .reasoning
                    .as_deref()
                    .filter(|text| !text.trim().is_empty())
                {
                    lines.push(format!("{} {}", thinking_icon(), first_line(reasoning)));
                }
                let text = first_line(&payload.text);
                if !text.is_empty() {
                    lines.push(format!("{} {text}", glyphs::pick("✎", "e")));
                }
            }
        }
        EventKind::ToolCall => {
            if let Ok(payload) = ToolCallPayload::deserialize(&event.payload) {
                lines.push(format!(
                    "{} {}",
                    tool_icon(&payload.tool, &payload.arguments),
                    tool_call_summary(&payload.tool, &payload.arguments)
                ));
            }
        }
        EventKind::ToolResult => {
            if let Ok(payload) = ToolResultPayload::deserialize(&event.payload) {
                let marker = if payload.ok && !payload.denied {
                    glyphs::pick("✓", "+")
                } else {
                    glyphs::current().failed
                };
                let output = first_line(&payload.output);
                if output.is_empty() {
                    lines.push(format!("{marker} {}", payload.tool));
                } else {
                    lines.push(format!("{marker} {}: {output}", payload.tool));
                }
            }
        }
        EventKind::ApprovalRequired => {
            if let Ok(payload) = ApprovalRequiredPayload::deserialize(&event.payload) {
                lines.push(format!(
                    "{} approval: {}",
                    glyphs::current().warning,
                    first_line(&payload.summary)
                ));
            }
        }
        EventKind::InputRequired => {
            if let Ok(payload) = InputRequiredPayload::deserialize(&event.payload) {
                if let Some(question) = payload.questions.first() {
                    let extra = payload.questions.len().saturating_sub(1);
                    let suffix = if extra > 0 {
                        format!(" (+{extra} more)")
                    } else {
                        String::new()
                    };
                    lines.push(format!("? {}{suffix}", first_line(&question.question)));
                }
            }
        }
        EventKind::HookRun => {
            if let Ok(payload) = HookRunPayload::deserialize(&event.payload) {
                if payload.ok {
                    if let Some(output) = payload.output.as_deref() {
                        lines.push(format!(
                            "{} {} · {}",
                            glyphs::current().note,
                            payload.plugin,
                            first_line(output)
                        ));
                    }
                } else {
                    let error = payload.error.as_deref().unwrap_or("hook failed");
                    lines.push(format!(
                        "{} {} · {} failed: {}",
                        glyphs::current().failed,
                        payload.plugin,
                        payload.point,
                        first_line(error)
                    ));
                }
            }
        }
        EventKind::Error => {
            if let Some(message) = event.payload.get("message").and_then(Value::as_str) {
                lines.push(format!("! {}", first_line(message)));
            }
        }
        _ => {}
    }
    lines
}

fn first_line(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default()
        .to_string()
}

/// The parent's tool result wraps the child answer with a status line. Strip
/// that prefix when it is the fallback source for the result-only card.
fn agent_result_body(output: &str) -> &str {
    if let Some((_, body)) = output.split_once("finished:\n") {
        body.trim()
    } else {
        output.trim()
    }
}

/// A queued prompt waits here until the running turn finishes. Every wrapped
/// row records the queue entry it belongs to, so the whole prompt is clickable.
/// Entries a cancel discarded are struck through: they are shown once, then
/// cleared when the next turn starts.
fn queued_prompt(
    out: &mut Transcript,
    index: usize,
    prompt: &QueuedPrompt,
    width: usize,
    theme: Theme,
) {
    let prefix = if prompt.cancelled {
        glyphs::pick("  ⏳ cancelled  ", "  ~ cancelled  ")
    } else {
        glyphs::pick("  ⏳ queued  ", "  ~ queued  ")
    };
    let prefix_width = glyphs::width(prefix);
    let mut head = Style::default().fg(theme::paint_color(
        theme.function.unwrap_or(WARN),
        theme::depth(),
    ));
    let mut body = dim(theme);
    if prompt.cancelled {
        head = head.add_modifier(Modifier::CROSSED_OUT);
        body = body.add_modifier(Modifier::CROSSED_OUT);
    }
    let wrapped = wrap_text(&prompt.text, width.saturating_sub(prefix_width).max(1));
    for (part, segment) in wrapped.into_iter().enumerate() {
        let lead = if part == 0 {
            Span::styled(prefix, head)
        } else {
            Span::raw(" ".repeat(prefix_width))
        };
        let line = out.lines.len();
        out.push(
            right_align(Line::from(vec![lead, Span::styled(segment, body)]), width),
            None,
        );
        out.queued_lines.push((line, index));
    }
}

fn status_dot(block: &ToolBlock) -> &'static str {
    match status_label(block) {
        "ok" | "applied" | "approved" => glyphs::current().ok,
        "failed" | "rejected" | "conflict" | "denied" => glyphs::current().failed,
        "needs approval" | "staged" => glyphs::current().warning,
        "running" => glyphs::current().running,
        _ => glyphs::current().bullet,
    }
}

fn tool_summary(block: &ToolBlock) -> String {
    if block.arguments.is_null() {
        if let Some(patch) = &block.patch {
            format!("{} {}", block.tool, patch.path)
        } else {
            block.tool.clone()
        }
    } else {
        tool_call_summary(&block.tool, &block.arguments)
    }
}

/// Pad an icon to the fixed two-cell column used by tool headers. Emoji and
/// plain glyphs mix widths, so the padding is measured instead of assumed.
fn icon_cell(icon: &str) -> String {
    let pad = 2usize.saturating_sub(glyphs::width(icon));
    format!("{icon}{} ", " ".repeat(pad))
}

/// Glyph shown before a tool's summary. A uniform dot hides what the agent is
/// doing; the tool family is recognizable at a glance, and shell commands are
/// classified by the program they run.
fn tool_icon(tool: &str, arguments: &Value) -> &'static str {
    match tool {
        "exec_command" => command_icon(
            arguments
                .get("cmd")
                .or_else(|| arguments.get("command"))
                .and_then(Value::as_str)
                .unwrap_or_default(),
        ),
        "apply_patch" => glyphs::pick("✎", "e"),
        "write_stdin" => glyphs::pick("↵", "<"),
        "view_image" => glyphs::pick("▣", "#"),
        "use_skill" => glyphs::pick("❏", "["),
        "update_plan" => glyphs::pick("☑", "+"),
        "get_context_remaining" => glyphs::pick("◔", "o"),
        "memory" => glyphs::pick("▥", "#"),
        "ready" => glyphs::pick("✓", "+"),
        "web_fetch" => glyphs::pick("⇣", "v"),
        "web_search" => glyphs::pick("⌕", "f"),
        "lsp" => glyphs::pick("✚", "+"),
        "spawn_agent" => glyphs::pick("◈", "*"),
        "list_agents" => glyphs::pick("☰", "#"),
        "followup_task" => glyphs::pick("↻", ">"),
        "new_context" => glyphs::pick("◌", "c"),
        "spawn_task" => glyphs::current().coordinator,
        "route_task" => glyphs::pick("▶", ">"),
        "cancel_task" => glyphs::current().failed,
        "update_task" => glyphs::pick("✎", "e"),
        "task_report" => glyphs::pick("▤", "#"),
        "list_tasks" => glyphs::pick("▦", "#"),
        "spawn_worker" => glyphs::current().idle,
        "request_user_input" => "?",
        "tool_search" => glyphs::pick("⌗", "#"),
        name if name.starts_with("mcp_") => glyphs::pick("⊞", "#"),
        name if name.starts_with(eix_core::PLUGIN_TOOL_PREFIX) => glyphs::pick("❖", "*"),
        _ => glyphs::current().note,
    }
}

/// Classify a shell command by the first program it runs that has a known
/// icon. Chains are common (`cd repo && rg ...`), and complex commands often
/// hide the real work inside a `for ...; do ...; done` loop, so the command is
/// split into segments and shell keywords, wrappers and assignments are
/// skipped. If nothing is recognized the generic command glyph is used.
fn command_icon(command: &str) -> &'static str {
    for segment in command.split(['|', ';', '&']) {
        let mut skip_path = false;
        for raw in segment.split_whitespace() {
            let word = raw.trim_matches(|c: char| {
                matches!(c, '(' | ')' | '{' | '}' | '!' | ';' | '$' | '\'' | '"')
            });
            if word.is_empty() {
                continue;
            }
            if skip_path {
                skip_path = false;
                continue;
            }
            // Environment assignments (`FOO=bar`) are not the program.
            if word.contains('=') && !word.starts_with('-') {
                continue;
            }
            let program = word.rsplit('/').next().unwrap_or(word);
            match program {
                // A compound header (`for x in ...`) only sets up the body;
                // the work happens in the following `do ...` segment.
                "for" | "while" | "until" | "if" | "case" | "select" | "function" | "in" => {
                    break;
                }
                // Compound keywords are punctuation for our purposes.
                "do" | "then" | "else" | "elif" | "done" | "fi" | "esac" => continue,
                // `cd repo` only changes directory; the next segment does the
                // work, so consume the path and keep looking.
                "cd" | "pushd" | "popd" => {
                    skip_path = true;
                    continue;
                }
                "sudo" | "env" | "time" | "nohup" | "command" | "exec" | "builtin" | "nice" => {
                    continue;
                }
                _ => {
                    if let Some(icon) = program_icon(program) {
                        return icon;
                    }
                    // Unknown program: keep scanning, a later segment may be
                    // the one that actually does the work.
                }
            }
        }
    }
    ">_"
}

fn program_icon(program: &str) -> Option<&'static str> {
    match program {
        "cat" | "bat" | "sed" | "head" | "tail" | "nl" | "less" | "more" | "awk" => {
            Some(glyphs::pick("▤", "#"))
        }
        "rg" | "grep" | "ag" | "ack" => Some(glyphs::pick("⌕", "f")),
        "find" | "fd" | "ls" | "tree" | "eza" | "exa" => Some(glyphs::pick("▦", "#")),
        "cargo" | "make" | "cmake" | "rustc" | "npm" | "pnpm" | "yarn" | "pytest" | "go" => {
            Some(glyphs::pick("⚒", "w"))
        }
        "curl" | "wget" => Some(glyphs::pick("⇄", "~")),
        "git" => Some(glyphs::current().worktree),
        _ => None,
    }
}

/// Whether a finished call should open by default so its error is visible.
/// A shell command that exited non-zero is a failure even when the tool itself
/// returned normally: its output carries the `exit code: N` footer.
fn failed_result(block: &ToolBlock) -> bool {
    block
        .result
        .as_ref()
        .is_some_and(|result| result.denied || !result.ok)
        || command_failed(block)
}

/// `true` when a finished `exec_command` exited with a non-zero status.
fn command_failed(block: &ToolBlock) -> bool {
    is_command_tool(&block.tool)
        && block
            .result
            .as_ref()
            .is_some_and(|result| command_exit_code(&result.output).is_some_and(|code| code != 0))
}

/// Exit code appended by the daemon's process formatter. Read from the end so
/// a command whose own output mentions `exit code:` is not misclassified.
fn command_exit_code(output: &str) -> Option<i32> {
    let (_, tail) = output.rsplit_once("exit code: ")?;
    tail.lines().next()?.trim().parse().ok()
}

fn status_label(block: &ToolBlock) -> &'static str {
    if let Some(outcome) = block.patch.as_ref().and_then(|patch| patch.outcome) {
        return match outcome {
            PatchOutcome::Applied => "applied",
            PatchOutcome::Rejected => "rejected",
            PatchOutcome::Conflict => "conflict",
        };
    }
    if let Some(result) = &block.result {
        return if result.denied {
            "denied"
        } else if result.ok && !command_failed(block) {
            "ok"
        } else {
            "failed"
        };
    }
    if block.approval.is_some() {
        return match block.approval_resolved.as_deref() {
            Some("approve") => "approved",
            Some("deny") => "denied",
            Some(_) => "cancelled",
            None => "needs approval",
        };
    }
    if block.patch.is_some() {
        return "staged";
    }
    "running"
}

/// Colour of a tool card's status line.
///
/// A dispatched `spawn_task` that is still in flight is the one card that reads
/// as *work in progress the reader started*, so it takes the theme's success
/// green instead of the generic accent. The colour comes from the semantic slot,
/// so `[theme]` still decides which green this is and a 16-colour terminal gets
/// its own downsampled one. The status glyph is unchanged: the green is an extra
/// encoding, not the only one.
fn status_color(block: &ToolBlock, theme: Theme) -> Color {
    let label = status_label(block);
    if label == "running" && block.tool == "spawn_task" {
        return theme.slot_color(Slot::Success, theme::depth());
    }
    match label {
        "ok" | "applied" | "approved" => {
            theme::paint_color(theme.diff_add.unwrap_or(SUCCESS), theme::depth())
        }
        "failed" | "rejected" | "conflict" | "denied" => {
            theme::paint_color(theme.error.unwrap_or(DANGER), theme::depth())
        }
        "needs approval" | "staged" => {
            theme::paint_color(theme.function.unwrap_or(WARN), theme::depth())
        }
        _ => accent(theme),
    }
}

/// Tools the coordinator uses to route and inspect work. They share a card so
/// the transcript reads as tasks rather than as JSON blobs.
fn is_task_tool(tool: &str) -> bool {
    matches!(
        tool,
        "spawn_task"
            | "route_task"
            | "cancel_task"
            | "update_task"
            | "task_report"
            | "list_tasks"
            | "spawn_worker"
    )
}

fn result_json(output: &str) -> Option<Value> {
    serde_json::from_str(output.trim()).ok()
}

fn task_field(output: &str, key: &str) -> Option<String> {
    result_json(output).and_then(|value| value.get(key).and_then(Value::as_str).map(str::to_string))
}

fn task_state_color(state: &str, theme: Theme) -> Color {
    match state {
        "done" => theme::paint_color(theme.diff_add.unwrap_or(SUCCESS), theme::depth()),
        "failed" => theme::paint_color(theme.error.unwrap_or(DANGER), theme::depth()),
        "cancelled" => comment(theme),
        "queued" => theme::paint_color(theme.function.unwrap_or(WARN), theme::depth()),
        _ => accent(theme),
    }
}

/// The lifecycle state a routing call returned, plus the task id (and worker
/// for a dispatch). `None` for other tools or when the call failed, so the
/// generic status label stays in charge.
fn task_status(block: &ToolBlock, theme: Theme) -> Option<(String, Color)> {
    if !is_task_tool(&block.tool) {
        return None;
    }
    let result = block.result.as_ref()?;
    if !result.ok {
        return None;
    }
    let value = result_json(&result.output)?;
    if block.tool == "list_tasks" {
        let count = value.as_array().map_or(0, Vec::len);
        let noun = if count == 1 { "task" } else { "tasks" };
        return Some((format!("{count} {noun}"), accent(theme)));
    }
    let state = value.get("state")?.as_str()?;
    let separator = glyphs::current().separator;
    let mut text = state.to_string();
    if let Some(id) = value.get("task_id").and_then(Value::as_str) {
        text.push_str(separator);
        text.push_str(&short_id(id));
    }
    if matches!(block.tool.as_str(), "spawn_task" | "route_task") {
        if let Some(session) = value.get("session_id").and_then(Value::as_str) {
            text.push(' ');
            text.push_str(glyphs::current().arrow);
            text.push(' ');
            text.push_str(&short_id(session));
        }
    }
    // The write set is the routing promise. Surface its size on the collapsed
    // card so a reader can see how much the task owns without expanding it.
    if matches!(block.tool.as_str(), "spawn_task" | "update_task") {
        let writes = block
            .arguments
            .get("write_set")
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        if writes > 0 {
            text.push_str(separator);
            text.push_str(&format!(
                "{writes} path{}",
                if writes == 1 { "" } else { "s" }
            ));
        }
    }
    // A running `spawn_task` is the card that reads as work in progress, so it
    // takes the success green from the semantic slot. Every other tool and
    // every other lifecycle state keeps `task_state_color`.
    let color = if block.tool == "spawn_task" && state == "running" {
        theme.slot_color(Slot::Success, theme::depth())
    } else {
        task_state_color(state, theme)
    };
    Some((text, color))
}

/// Task and session ids are already opaque; keep the first eight characters
/// without an ellipsis so two ids on one card stay easy to compare.
fn short_id(id: &str) -> String {
    id.chars().take(8).collect()
}

/// Expanded body of `spawn_task`/`update_task`: the instruction, then the
/// fields routing and the worker actually use. The title is already the header.
fn push_task_detail(
    out: &mut Transcript,
    block: &ToolBlock,
    width: usize,
    theme: Theme,
    fold: Fold,
) {
    let Some(args) = block.arguments.as_object() else {
        return;
    };
    let strings = |key: &str| -> Vec<String> {
        args.get(key)
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    };
    let mut body_printed = false;
    if let Some(body) = args
        .get("body")
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())
    {
        push_text(out, body.trim(), Some(TASK_BODY_ROWS), width, theme, fold);
        body_printed = true;
    }
    let mut fields: Vec<(&str, String)> = Vec::new();
    let writes = strings("write_set");
    if !writes.is_empty() {
        fields.push(("writes", compact_list(&writes, 3)));
    }
    let reads = strings("read_set");
    if !reads.is_empty() {
        fields.push(("reads", compact_list(&reads, 3)));
    }
    let commands = strings("commands");
    if !commands.is_empty() {
        fields.push(("runs", compact_list(&commands, 2)));
    }
    let mut order = Vec::new();
    if let Some(priority) = args.get("priority").and_then(Value::as_i64) {
        if priority != 0 {
            order.push(format!("priority {priority}"));
        }
    }
    if let Some(group) = args
        .get("conflict_group")
        .and_then(Value::as_str)
        .filter(|group| !group.is_empty())
    {
        order.push(format!("group {group}"));
    }
    let depends = strings("depends_on");
    if !depends.is_empty() {
        let ids: Vec<String> = depends.iter().map(|id| short_id(id)).collect();
        order.push(format!("after {}", ids.join(", ")));
    }
    if !order.is_empty() {
        fields.push(("order", order.join(glyphs::current().separator)));
    }
    // The instruction is prose and the rest is metadata; one blank row keeps
    // them from reading as a single paragraph.
    if body_printed && !fields.is_empty() {
        out.blank();
    }
    for (label, value) in fields {
        push_task_kv(out, label, &value, width, theme, fold);
    }
}

/// The complete worker report behind a `task_report` call. The JSON fields are
/// laid out like the board row they belong to, then the report text.
fn push_task_report(
    out: &mut Transcript,
    result: &ToolResultPayload,
    width: usize,
    theme: Theme,
    fold: Fold,
) {
    let Some(value) = result_json(&result.output) else {
        push_output(out, result.output.trim_end(), width, theme, fold);
        return;
    };
    let text = |key: &str| {
        value
            .get(key)
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
    };
    if let Some(title) = text("title") {
        push_task_kv(out, "task", title, width, theme, fold);
    }
    let separator = glyphs::current().separator;
    let mut meta = Vec::new();
    if let Some(attempts) = value.get("attempts").and_then(Value::as_i64) {
        if attempts > 0 {
            meta.push(format!("{attempts} attempt(s)"));
        }
    }
    if let Some(session) = text("session_id") {
        meta.push(format!("worker {}", short_id(session)));
    }
    if let Some(blocked) = text("blocked_reason") {
        meta.push(format!("blocked: {blocked}"));
    }
    if !meta.is_empty() {
        push_task_kv(out, "run", &meta.join(separator), width, theme, fold);
    }
    let writes = json_strings(&value, "write_set");
    if !writes.is_empty() {
        push_task_kv(out, "writes", &compact_list(&writes, 3), width, theme, fold);
    }
    let commands = json_strings(&value, "commands");
    if !commands.is_empty() {
        push_task_kv(out, "runs", &compact_list(&commands, 2), width, theme, fold);
    }
    if let Some(report) = text("report") {
        push_text(out, report.trim(), Some(OUTPUT_ROWS), width, theme, fold);
    }
}

/// A compact board: one row per task, ordered as the daemon returned it.
fn push_task_board(
    out: &mut Transcript,
    result: &ToolResultPayload,
    width: usize,
    theme: Theme,
    fold: Fold,
) {
    let Some(rows) = result_json(&result.output).and_then(|value| value.as_array().cloned()) else {
        push_output(out, result.output.trim_end(), width, theme, fold);
        return;
    };
    if rows.is_empty() {
        push_body(out, "no tasks", width, theme, fold);
        return;
    }
    for row in rows.iter().take(TASK_BOARD_ROWS) {
        let state = row.get("state").and_then(Value::as_str).unwrap_or("?");
        let id = row.get("task_id").and_then(Value::as_str).unwrap_or("");
        let title = row.get("title").and_then(Value::as_str).unwrap_or("");
        let session = row.get("session_id").and_then(Value::as_str);
        let dot = match state {
            "done" => glyphs::current().ok,
            "failed" => glyphs::current().failed,
            "running" => glyphs::current().running,
            "cancelled" => glyphs::current().note,
            _ => glyphs::current().idle,
        };
        let color = task_state_color(state, theme);
        let id = short_id(id);
        let tail = match session {
            Some(session) => format!("{title}  {}", short_id(session)),
            None => title.to_string(),
        };
        let fixed = 2 + TASK_STATE_WIDTH + id.chars().count() + 2;
        let tail = truncate(
            &tail,
            width.saturating_sub(BODY_INDENT.len() + fixed).max(8),
        );
        out.push(
            Line::from(vec![
                Span::raw(BODY_INDENT),
                Span::styled(format!("{dot} "), Style::default().fg(color)),
                Span::styled(format!("{:<TASK_STATE_WIDTH$} ", state), dim(theme)),
                Span::styled(format!("{id}  "), dim(theme)),
                Span::styled(tail, Style::default().fg(text_color(theme))),
            ]),
            Some(fold),
        );
    }
    if rows.len() > TASK_BOARD_ROWS {
        out.push(
            Line::from(Span::styled(
                format!("{BODY_INDENT}… {} more", rows.len() - TASK_BOARD_ROWS),
                dim(theme),
            )),
            Some(fold),
        );
    }
}

fn json_strings(value: &Value, key: &str) -> Vec<String> {
    value
        .get(key)
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// Join a list for one card line, naming what was cut.
fn compact_list(items: &[String], limit: usize) -> String {
    let shown: Vec<&str> = items.iter().take(limit).map(String::as_str).collect();
    let shown = shown.join(", ");
    if items.len() > limit {
        format!("{shown} (+{} more)", items.len() - limit)
    } else {
        shown
    }
}

/// One `label  value` row of a task card. Continuation lines align under the
/// value column so a wrapped write set still reads as one field.
fn push_task_kv(
    out: &mut Transcript,
    label: &str,
    value: &str,
    width: usize,
    theme: Theme,
    fold: Fold,
) {
    if value.trim().is_empty() {
        return;
    }
    let label = format!("{label:<TASK_LABEL_WIDTH$}");
    let value_width = width
        .saturating_sub(BODY_INDENT.len() + TASK_LABEL_WIDTH)
        .max(8);
    for (index, segment) in wrap_text(value, value_width).into_iter().enumerate() {
        let mut spans = vec![Span::raw(BODY_INDENT)];
        if index == 0 {
            spans.push(Span::styled(label.clone(), dim(theme)));
        } else {
            spans.push(Span::raw(" ".repeat(TASK_LABEL_WIDTH)));
        }
        spans.push(Span::styled(
            segment,
            Style::default().fg(text_color(theme)),
        ));
        out.push(Line::from(spans), Some(fold));
    }
}

/// Worker instruction rows shown before the fields when a task card expands.
const TASK_BODY_ROWS: usize = 12;
/// Width of the label column in a task card.
const TASK_LABEL_WIDTH: usize = 8;
/// Width of the lifecycle column in the rendered board.
const TASK_STATE_WIDTH: usize = 9;
/// Rows of a `list_tasks` board kept on screen; the picker shows the rest.
const TASK_BOARD_ROWS: usize = 30;

/// Expanded tool bodies stay close to the left edge; the fold chevron and
/// summary already provide the visual hierarchy.
const BODY_INDENT: &str = "    ";

fn is_command_tool(tool: &str) -> bool {
    matches!(tool, "exec_command")
}

/// Summary for a collapsed shell card. Leading `cd <dir> &&` (or `;`) only
/// sets the working directory; the expanded card still shows it verbatim, but
/// the compact line jumps to the command that does the work.
fn collapsed_command_summary(command: &str) -> String {
    let compact = command.split_whitespace().collect::<Vec<_>>().join(" ");
    format!("$ {}", strip_leading_cd(&compact))
}

/// Truncate a shell summary at a word or separator boundary when one is close
/// enough to the cap. Hard cutting mid-token makes every long command end on
/// an arbitrary letter and lines up all the ellipses in one column.
fn truncate_command(text: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    if glyphs::width(text) <= max {
        return text.to_string();
    }
    let ellipsis = glyphs::current().ellipsis;
    let budget = max.saturating_sub(glyphs::width(ellipsis));
    if budget == 0 {
        return glyphs::truncate(ellipsis, max);
    }
    let mut used = 0;
    let mut end = 0;
    for (index, ch) in text.char_indices() {
        let cells = glyphs::char_width(ch);
        if used + cells > budget {
            break;
        }
        used += cells;
        end = index + ch.len_utf8();
    }
    let prefix = &text[..end];
    // Prefer cutting before a shell separator (`&&`, `||`, `|`, `;`) while it
    // is still close to the cap, so a chained command ends at a command
    // boundary instead of halfway through the next segment. Quoted separators
    // do not count.
    let separator = last_shell_separator(text, end)
        .map(|at| text[..at].trim_end())
        .filter(|head| glyphs::width(head) >= budget * 2 / 3)
        .filter(|head| !head.is_empty());
    if let Some(head) = separator {
        return format!("{head}{ellipsis}");
    }
    let candidate = if prefix.chars().last().is_some_and(char::is_whitespace) {
        prefix.trim_end()
    } else {
        prefix
            .rfind(char::is_whitespace)
            .map_or(prefix, |cut| prefix[..cut].trim_end())
    };
    let head = (glyphs::width(candidate) >= budget * 2 / 3).then(|| {
        let candidate = candidate.trim_end_matches(['&', '|', ';']).trim_end();
        (!candidate.is_empty()).then_some(candidate)
    });
    let body = match head {
        Some(Some(head)) => head,
        _ => prefix.trim_end(),
    };
    format!("{body}{ellipsis}")
}

/// Byte offset of the last unquoted shell separator (`&&`, `||`, `|`, `;`).
fn last_shell_separator(command: &str, limit: usize) -> Option<usize> {
    let bytes = command.as_bytes();
    let mut quote = None;
    let mut escaped = false;
    let mut last = None;
    let mut index = 0;
    while index < bytes.len() && index < limit {
        let byte = bytes[index];
        if escaped {
            escaped = false;
            index += 1;
            continue;
        }
        if byte == b'\\' && quote != Some(b'\'') {
            escaped = true;
            index += 1;
            continue;
        }
        if let Some(open) = quote {
            if byte == open {
                quote = None;
            }
            index += 1;
            continue;
        }
        match byte {
            b'\'' | b'"' => {
                quote = Some(byte);
                index += 1;
            }
            b';' => {
                last = Some(index);
                index += 1;
            }
            b'|' => {
                last = Some(index);
                index += if bytes.get(index + 1) == Some(&b'|') {
                    2
                } else {
                    1
                };
            }
            b'&' if bytes.get(index + 1) == Some(&b'&') => {
                last = Some(index);
                index += 2;
            }
            _ => index += 1,
        }
    }
    last
}

fn strip_leading_cd(mut command: &str) -> &str {
    command = command.trim_start();
    while let Some((start, len, separator)) = first_command_separator(command) {
        let segment = command[..start].trim();
        let after = command[start + len..].trim_start();
        if !matches!(separator, "&&" | ";") || after.is_empty() || !is_cd_segment(segment) {
            break;
        }
        command = after;
    }
    command
}

/// First unquoted `;` or `&&` in a single-line command, with its byte range.
fn first_command_separator(command: &str) -> Option<(usize, usize, &'static str)> {
    let bytes = command.as_bytes();
    let mut quote = None;
    let mut escaped = false;
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        if escaped {
            escaped = false;
            index += 1;
            continue;
        }
        if byte == b'\\' && quote != Some(b'\'') {
            escaped = true;
            index += 1;
            continue;
        }
        if let Some(open) = quote {
            if byte == open {
                quote = None;
            }
            index += 1;
            continue;
        }
        match byte {
            b'\'' | b'"' => {
                quote = Some(byte);
                index += 1;
            }
            b';' => return Some((index, 1, ";")),
            b'&' if bytes.get(index + 1) == Some(&b'&') => return Some((index, 2, "&&")),
            _ => index += 1,
        }
    }
    None
}

fn is_cd_segment(segment: &str) -> bool {
    let mut words = segment.split_whitespace();
    matches!(words.next(), Some("cd")) && words.next().is_some()
}

fn command_text(block: &ToolBlock) -> &str {
    block
        .arguments
        .get("cmd")
        .and_then(Value::as_str)
        .or_else(|| block.arguments.get("command").and_then(Value::as_str))
        .unwrap_or_default()
}

/// Wrapped full command used as an expanded `exec_command` header. The icon and
/// `$` prompt occupy the first line; continuation lines align under the command
/// text, so the command is shown once instead of duplicating a truncated summary.
fn push_command_header(
    out: &mut Transcript,
    icon: &str,
    command: &str,
    width: usize,
    style: Style,
    lead_style: Style,
    fold: Fold,
) {
    let prefix = format!("  {}$ ", icon_cell(icon));
    let hang = " ".repeat(glyphs::width(prefix.as_str()));
    let room = width.saturating_sub(glyphs::width(prefix.as_str())).max(1);
    let mut first = true;
    for line in command.lines() {
        for segment in wrap_command(line, room) {
            let lead = if first { prefix.clone() } else { hang.clone() };
            out.push(
                Line::from(vec![
                    Span::styled(lead, lead_style),
                    Span::styled(segment, style),
                ]),
                Some(fold),
            );
            first = false;
        }
    }
}

/// Tools whose result is a reviewable file change. Their compact card already
/// prints the path, so the expanded body is just the side-by-side diff.
pub(super) fn is_file_change_tool(tool: &str) -> bool {
    matches!(tool, "apply_patch")
}

/// A `view_image` call that produced a thumbnail. The card's body is the
/// picture itself, so it opens by default: a folded card would show a summary
/// line where the caller expected to see the image.
fn is_image_preview(block: &ToolBlock) -> bool {
    block.tool == "view_image"
        && block.result.as_ref().is_some_and(|result| result.ok)
        && block
            .arguments
            .get("path")
            .and_then(Value::as_str)
            .is_some()
}

/// The expanded argument detail, tailored to the tool. The header already
/// carries the path or ids, so the body never repeats them. The full shell
/// command is handled by `push_command_body` instead.
fn detail_text(block: &ToolBlock) -> String {
    let string = |key: &str| {
        block
            .arguments
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
    };
    match block.tool.as_str() {
        // `exec_command` has its own header/body renderer (`push_command_header`
        // + `push_command_cwd`), which shows the whole command once and adds the
        // working directory.
        // The diff preview carries the change; raw old/new strings or
        // `patchText` would only duplicate it.
        "apply_patch" | "view_image" => String::new(),
        // The header already names the task id or board; there is no argument
        // detail worth repeating. `spawn_task`/`update_task` have their own
        // body renderer.
        "route_task" | "cancel_task" | "task_report" | "list_tasks" | "spawn_worker" => {
            String::new()
        }
        "spawn_agent" => {
            let name = string("name");
            let prompt = string("prompt");
            if name.is_empty() {
                prompt.to_string()
            } else {
                format!("{name}: {prompt}")
            }
        }
        "ask_user" => {
            let mut text = string("question").to_string();
            if let Some(options) = block.arguments.get("options").and_then(Value::as_array) {
                for (index, option) in options.iter().enumerate() {
                    let label = option.get("label").and_then(Value::as_str).unwrap_or("");
                    let description = option
                        .get("description")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let recommended = if index == 0 { " (recommended)" } else { "" };
                    if description.is_empty() {
                        text.push_str(&format!("\n  {}. {label}{recommended}", index + 1));
                    } else {
                        text.push_str(&format!(
                            "\n  {}. {label} — {description}{recommended}",
                            index + 1
                        ));
                    }
                }
            }
            text
        }
        _ => block
            .arguments
            .as_object()
            .map(|_| serde_json::to_string_pretty(&block.arguments).unwrap_or_default())
            .unwrap_or_default(),
    }
}

/// The working directory below an expanded shell card. The command itself is
/// wrapped in the header above, so this body never repeats it.
fn push_command_cwd(
    out: &mut Transcript,
    block: &ToolBlock,
    _width: usize,
    theme: Theme,
    fold: Fold,
) {
    let string = |key: &str| {
        block
            .arguments
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
    };
    let cwd = {
        let cwd = string("workdir");
        if cwd.is_empty() {
            string("cwd")
        } else {
            cwd
        }
    };
    if !cwd.is_empty() {
        out.push(
            Line::from(vec![
                Span::raw(BODY_INDENT),
                Span::styled(format!("cwd: {cwd}"), dim(theme)),
            ]),
            Some(fold),
        );
    }
}

/// Wrap one command line, preferring breaks at spaces and shell separators
/// (`&&`, `||`, `|`, `;`) over cutting a token in half. Only a token wider than
/// the room is split, and then at a character boundary.
fn wrap_command(line: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let chars: Vec<char> = line.chars().collect();
    let mut out = Vec::new();
    let mut start = 0;
    while start < chars.len() {
        let mut end = start;
        let mut used = 0;
        while end < chars.len() {
            let cell = glyphs::char_width(chars[end]);
            if used + cell > width {
                break;
            }
            used += cell;
            end += 1;
        }
        // A single glyph wider than the room still has to consume something.
        if end == start {
            end = (start + 1).min(chars.len());
        }
        if end == chars.len() {
            out.push(chars[start..end].iter().collect());
            break;
        }
        // Back up to the last space or the end of a separator run, so a flag or
        // a path is not cut mid-token unless it cannot fit on a line at all.
        let mut cut = end;
        for i in (start + 1..=end).rev() {
            let prev = chars[i - 1];
            let after_separator = matches!(prev, '&' | '|' | ';')
                && chars
                    .get(i)
                    .is_none_or(|next| !matches!(next, '&' | '|' | ';'));
            if prev.is_whitespace() || after_separator {
                cut = i;
                break;
            }
        }
        let segment: String = chars[start..cut].iter().collect::<String>();
        let segment = segment.trim_end().to_string();
        if !segment.is_empty() || !out.is_empty() {
            out.push(segment);
        }
        start = cut;
        while start < chars.len() && chars[start].is_whitespace() {
            start += 1;
        }
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}

fn push_body(out: &mut Transcript, text: &str, width: usize, theme: Theme, fold: Fold) {
    push_text(out, text, None, width, theme, fold);
}

/// Tool output, capped at [`OUTPUT_ROWS`] with a trailing ellipsis. Output can
/// contain formulas (for example from `pdftotext` or a notebook), so it uses
/// the math-aware text renderer.
fn push_output(out: &mut Transcript, text: &str, width: usize, theme: Theme, fold: Fold) {
    push_output_window(out, text, width, theme, fold, false);
}

/// Failed command output keeps its tail instead of its head, because stderr
/// and the exit-code footer sit at the end. A leading ellipsis marks the rows
/// that were left out.
fn push_output_tail(out: &mut Transcript, text: &str, width: usize, theme: Theme, fold: Fold) {
    push_output_window(out, text, width, theme, fold, true);
}

fn push_output_window(
    out: &mut Transcript,
    text: &str,
    width: usize,
    theme: Theme,
    fold: Fold,
    tail: bool,
) {
    if text.is_empty() {
        return;
    }
    let mut rich = rich_text(
        text,
        width,
        theme,
        BODY_INDENT,
        Style::default().fg(text_color(theme)),
        true,
    );
    let limit = OUTPUT_ROWS;
    let total = rich.lines.len();
    let truncated = total > limit;
    let start = if truncated && tail { total - limit } else { 0 };
    let end = (start + limit).min(total);
    if truncated && tail {
        out.push(
            Line::from(Span::styled(format!("{BODY_INDENT}…"), dim(theme))),
            Some(fold),
        );
    }
    let base = out.lines.len();
    for line in rich.lines.drain(start..end) {
        out.push(line, Some(fold));
    }
    for mut placement in rich.math {
        let rows = usize::from(placement.image.rows);
        if placement.line >= start && placement.line + rows <= end {
            placement.line = placement.line - start + base;
            out.math.push(placement);
        }
    }
    for mut pending in rich.pending {
        if pending.line >= start && pending.line < end {
            pending.line = pending.line - start + base;
            out.math_pending.push(pending);
        }
    }
    for (line, source) in rich.sources {
        if line >= start && line < end {
            out.copy.push((base + line - start, source));
        }
    }
    for mut link in rich.links {
        if link.line >= start && link.line < end {
            link.line = link.line - start + base;
            out.links.push(link);
        }
    }
    if truncated && !tail {
        out.push(
            Line::from(Span::styled(format!("{BODY_INDENT}…"), dim(theme))),
            Some(fold),
        );
    }
}

/// Reserve cells for a local image and pin the thumbnail to them. Used for
/// `view_image` results; unreadable or remote paths render nothing here.
fn push_thumbnail(
    out: &mut Transcript,
    path: &Path,
    base: Option<&Path>,
    width: usize,
    fold: Fold,
) {
    let prefix_width = BODY_INDENT.len();
    let avail = width.saturating_sub(prefix_width).max(1);
    let Some(image) =
        math_image::render_file(path, base, Some(avail.min(u16::MAX as usize) as u16), None)
    else {
        return;
    };
    let start = out.lines.len();
    let rows = usize::from(image.rows.max(1));
    let cols = usize::from(image.cols);
    let pad = avail.saturating_sub(cols) / 2;
    for _ in 0..rows {
        out.push(Line::from(Span::raw(BODY_INDENT)), Some(fold));
    }
    out.math.push(math_image::Placement {
        line: start,
        column: (prefix_width + pad).min(u16::MAX as usize) as u16,
        image,
        source: ImageSource::File(path.to_path_buf()),
    });
}

/// Thumbnail rows for user attachments inside a chat bubble. Attachments that
/// cannot be decoded keep a numbered `[image N]` placeholder line.
fn thumbnail_rows(
    images: &[ImageAttachment],
    width: usize,
    theme: Theme,
    base: Option<&Path>,
) -> (Vec<Line<'static>>, Vec<math_image::Placement>) {
    let mut lines = Vec::new();
    let mut placements = Vec::new();
    for (index, attachment) in images.iter().enumerate() {
        let Some(image) = render_attachment(attachment, width, base) else {
            lines.push(Line::from(Span::styled(
                format!("[image {}]", index + 1),
                Style::default().fg(comment(theme)),
            )));
            continue;
        };
        let start = lines.len();
        let rows = usize::from(image.rows.max(1));
        let cols = usize::from(image.cols);
        let pad = width.saturating_sub(cols) / 2;
        for _ in 0..rows {
            lines.push(Line::from(""));
        }
        placements.push(math_image::Placement {
            line: start,
            column: pad.min(u16::MAX as usize) as u16,
            image,
            source: attachment_source(attachment),
        });
    }
    (lines, placements)
}

fn push_text(
    out: &mut Transcript,
    text: &str,
    max_lines: Option<usize>,
    width: usize,
    theme: Theme,
    fold: Fold,
) {
    if text.is_empty() {
        return;
    }
    let prefix_width = BODY_INDENT.len();
    let limit = max_lines.unwrap_or(usize::MAX);
    let lines: Vec<&str> = text.lines().collect();
    for line in lines.iter().take(limit) {
        for segment in wrap_text(line, width.saturating_sub(prefix_width).max(1)) {
            out.push(
                Line::from(vec![
                    Span::raw(BODY_INDENT),
                    Span::styled(segment, Style::default().fg(text_color(theme))),
                ]),
                Some(fold),
            );
        }
    }
    if lines.len() > limit {
        out.push(
            Line::from(Span::styled(format!("{BODY_INDENT}…"), dim(theme))),
            Some(fold),
        );
    }
}

/// The target path for syntax detection. Patches carry it directly; approval
/// cards only expose the tool arguments.
fn diff_path(block: &ToolBlock) -> &str {
    block
        .patch
        .as_ref()
        .map(|patch| patch.path.as_str())
        .filter(|path| !path.is_empty())
        .or_else(|| block.arguments.get("path").and_then(Value::as_str))
        .unwrap_or("")
}

/// Side-by-side diff preview with syntax highlighting. Narrow panes fall back
/// to the unified view so both code columns stay readable.
fn push_diff(out: &mut Transcript, path: &str, diff: &str, width: usize, theme: Theme, fold: Fold) {
    let rows = super::diff::rows(&[], Some(diff));
    let base_bg = super::diff::diff_base(theme);
    if !rows.is_empty() {
        if let Some(mut renderer) =
            super::diff::DiffRenderer::new(&rows, width, path, theme, BODY_INDENT, base_bg)
        {
            for line in renderer.render(&rows, false, &[], 0) {
                out.push(line, Some(fold));
            }
            return;
        }
    }

    let add = theme::paint_color(theme.diff_add.unwrap_or(SUCCESS), theme::depth());
    let delete = theme::paint_color(theme.diff_delete.unwrap_or(DANGER), theme::depth());
    for line in diff.lines() {
        let color = if line.starts_with('+') && !line.starts_with("+++") {
            add
        } else if line.starts_with('-') && !line.starts_with("---") {
            delete
        } else if line.starts_with("@@") {
            accent(theme)
        } else {
            comment(theme)
        };
        for segment in wrap_text(line, width.saturating_sub(BODY_INDENT.len()).max(1)) {
            out.push(
                Line::from(vec![
                    Span::raw(BODY_INDENT),
                    Span::styled(segment, Style::default().fg(color)),
                ]),
                Some(fold),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(not(target_os = "android"))]
    use ratatui::layout::Size;
    #[cfg(not(target_os = "android"))]
    use ratatui_image::picker::Picker;
    #[cfg(not(target_os = "android"))]
    use ratatui_image::Resize;

    #[cfg(not(target_os = "android"))]
    fn test_image(cols: u16, rows: u16) -> math_image::MathImage {
        let picker = Picker::halfblocks();
        let decoded = image::DynamicImage::new_rgba8(u32::from(cols) * 10, u32::from(rows) * 20);
        let protocol = picker
            .new_protocol(decoded, Size::new(cols, rows), Resize::Fit(None))
            .expect("protocol");
        math_image::MathImage {
            protocol: std::sync::Arc::new(protocol),
            cols,
            rows,
        }
    }

    /// Android has no protocol to encode into, so the placement tests only
    /// need the cells an image would reserve.
    #[cfg(target_os = "android")]
    fn test_image(cols: u16, rows: u16) -> math_image::MathImage {
        math_image::MathImage { cols, rows }
    }

    fn all_text(out: &Transcript) -> String {
        out.lines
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

    /// Cells before the first non-space glyph on a rendered line.
    fn leading_spaces(line: &Line<'static>) -> usize {
        let raw: String = line
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect();
        raw.len() - raw.trim_start_matches(' ').len()
    }

    #[test]
    fn thinking_renders_display_math_instead_of_raw_tex() {
        let mut out = Transcript::new();
        let mut folds = HashMap::new();
        folds.insert(FoldId::Live, true);
        thinking(
            &mut out,
            FoldId::Live,
            "we need $$\\frac{a}{b}$$ here",
            false,
            60,
            Theme::default(),
            &folds,
            false,
        );
        let text = all_text(&out);
        assert!(!text.contains("$$"), "{text}");
        assert!(text.contains('─') || text.contains("a/b"), "{text}");
    }

    #[test]
    fn live_thinking_fades_at_the_window_edges() {
        let mut out = Transcript::new();
        let text = (1..=THINKING_WINDOW_ROWS)
            .map(|line| format!("line {line}"))
            .collect::<Vec<_>>()
            .join("\n");
        thinking(
            &mut out,
            FoldId::Live,
            &text,
            true,
            40,
            Theme::default(),
            &HashMap::new(),
            false,
        );
        let color = |row: usize| out.lines[row].spans.last().unwrap().style.fg;
        let top = color(1).unwrap();
        let middle = color(1 + THINKING_WINDOW_ROWS / 2).unwrap();
        let bottom = color(THINKING_WINDOW_ROWS).unwrap();
        assert_ne!(top, middle);
        assert_ne!(bottom, middle);
        assert_eq!(top, bottom);
    }

    #[test]
    fn tool_output_keeps_inline_math_literal() {
        let rich = rich_text(
            "cost $x^2$ vs $PATH and $HOME",
            60,
            Theme::default(),
            "",
            Style::default(),
            false,
        );
        let text = rich
            .lines
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("$x^2$"), "{text}");
        assert!(text.contains("$PATH"), "{text}");
        assert!(text.contains("$HOME"), "{text}");
    }

    #[test]
    fn rich_text_keeps_plain_lines_and_math_together() {
        let rich = rich_text(
            "before\n$$x = 1$$\nafter",
            40,
            Theme::default(),
            "    ",
            Style::default(),
            false,
        );
        let text = rich
            .lines
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("before"), "{text}");
        assert!(text.contains("after"), "{text}");
        assert!(!text.contains("$$"), "{text}");
    }

    #[test]
    fn raw_math_keeps_display_math_literal() {
        let rich = rich_text_inner(
            "before\n$$x = 1$$\nafter",
            40,
            Theme::default(),
            "    ",
            Style::default(),
            true,
            true,
        );
        let text = rich
            .lines
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("$$x = 1$$"), "{text}");
        assert!(rich.math.is_empty(), "{text}");
    }

    #[test]
    fn assistant_image_parts_keep_a_label_when_undrawable() {
        let events = vec![SessionEvent {
            session_id: "s".into(),
            seq: 1,
            ts: 0,
            kind: EventKind::AssistantMessage,
            payload: serde_json::json!({
                "text": "",
                "model": "m",
                "images": [
                    {"path": "", "mime": "image/png", "data": "QUJD", "bytes": 3},
                    {"path": "https://example.test/a.png", "mime": ""}
                ]
            }),
        }];
        let out = render_events(&events, 60, Theme::default(), None);
        let text = all_text(&out);
        // No terminal graphics service in unit tests: both images keep a
        // one-line label instead of vanishing with the empty text.
        // Undrawable attachments keep numbered placeholders in image order,
        // never the old `[image] inline image` / `[image] path` forms.
        assert!(text.contains("[image 1]"), "{text}");
        assert!(text.contains("[image 2]"), "{text}");
        assert!(!text.contains("[image]"), "{text}");
        assert!(!text.contains("inline image"), "{text}");
        assert!(!text.contains("https://example.test/a.png"), "{text}");
    }

    #[test]
    fn user_attachments_accept_inline_payloads() {
        let attachment = ImageAttachment {
            path: String::new(),
            mime: "image/png".into(),
            data: "QUJD".into(),
            blob: None,
            bytes: Some(3),
        };
        let mut out = Transcript::new();
        user_message(
            &mut out,
            "",
            std::slice::from_ref(&attachment),
            40,
            Theme::default(),
            None,
        );
        let text = all_text(&out);
        assert!(text.contains("[image 1]"), "{text}");
        assert!(!text.contains("[image]"), "{text}");
        assert!(!text.contains("inline image"), "{text}");
        assert!(!text.contains("QUJD"), "base64 must stay hidden: {text}");
    }

    #[test]
    fn bubble_keeps_image_only_turns() {
        let mut out = Transcript::new();
        // User attachments reserve their rows with empty placeholder lines.
        let content = vec![Line::from(""), Line::from("")];
        let placement = math_image::Placement {
            line: 0,
            column: 0,
            image: test_image(2, 2),
            source: ImageSource::File(PathBuf::from("fixture.png")),
        };
        push_bubble(
            &mut out,
            content,
            Vec::new(),
            vec![placement],
            Vec::new(),
            Vec::new(),
            Vec::new(),
            40,
            Theme::default(),
        );
        let placement = out.math.first().expect("image-only placement");
        // The top border occupies line 0; both placeholder rows survive.
        assert_eq!(placement.line, 1);
        assert_eq!(placement.column, 36);
    }

    #[test]
    fn bubble_shifts_links_into_the_box() {
        let mut out = Transcript::new();
        let content = vec![Line::from("text")];
        let link = markdown::LinkSpan {
            line: 0,
            start: 0,
            end: 4,
            url: "https://e.com".to_string(),
        };
        push_bubble(
            &mut out,
            content,
            Vec::new(),
            Vec::new(),
            Vec::new(),
            vec![link],
            Vec::new(),
            40,
            Theme::default(),
        );
        let link = out.links.first().expect("link");
        // Top border at line 0; the box's left padding precedes the content.
        assert_eq!(link.line, 1);
        assert_eq!((link.start, link.end), (34, 38));
    }

    #[test]
    fn tool_icons_classify_tools_and_leading_commands() {
        let command = |cmd: &str| tool_icon("exec_command", &serde_json::json!({ "cmd": cmd }));
        assert_eq!(command("cat src/main.rs"), "▤");
        assert_eq!(command("sed -n '1,20p' src/lib.rs"), "▤");
        assert_eq!(command("rg -n TODO src"), "⌕");
        assert_eq!(command("ls -la"), "▦");
        assert_eq!(command("cargo test -p eix-tui"), "⚒");
        assert_eq!(command("curl https://example.com"), "⇄");
        assert_eq!(command("/usr/bin/git status"), glyphs::current().worktree);
        assert_eq!(command("./scripts/deploy.sh"), ">_");
        assert_eq!(command(""), ">_");
        // Chains look past `cd` and wrappers to the program that does the work.
        assert_eq!(
            command("cd /home/shiyi/git/eix && rg -n 'pub struct' -A 12 src"),
            "⌕"
        );
        assert_eq!(command("sudo git status"), glyphs::current().worktree);
        assert_eq!(command("FOO=1 cargo test"), "⚒");
        // Compound commands: the header clause is skipped and the loop body
        // decides the icon.
        assert_eq!(
            command(
                "cd docs && for f in context.md http-api.md mcp.md permissions.md; do \
                 sed -i 's/x/y/g' \"$f\"; done"
            ),
            "▤"
        );
        assert_eq!(command("if true; then cargo test; fi"), "⚒");
        // An unclassified program like `echo` does not hide a later command.
        assert_eq!(command("echo hi && rg TODO src"), "⌕");

        assert_eq!(tool_icon("apply_patch", &Value::Null), "✎");
        assert_eq!(tool_icon("web_search", &Value::Null), "⌕");
        assert_eq!(tool_icon("web_fetch", &Value::Null), "⇣");
        assert_eq!(tool_icon("spawn_agent", &Value::Null), "◈");
        assert_eq!(
            tool_icon("spawn_task", &Value::Null),
            glyphs::current().coordinator
        );
        assert_eq!(tool_icon("route_task", &Value::Null), "▶");
        assert_eq!(
            tool_icon("cancel_task", &Value::Null),
            glyphs::current().failed
        );
        assert_eq!(tool_icon("update_task", &Value::Null), "✎");
        assert_eq!(tool_icon("task_report", &Value::Null), "▤");
        assert_eq!(tool_icon("list_tasks", &Value::Null), "▦");
        assert_eq!(tool_icon("mcp__github__create_issue", &Value::Null), "⊞");
        assert_eq!(
            tool_icon(
                concat!("plugin__", "demo__deploy"),
                &serde_json::json!({ "cmd": "cat x" })
            ),
            "❖"
        );
    }

    #[test]
    fn collapsed_command_truncates_at_a_token_boundary() {
        let command = "$ cargo test --package eix-tui --all-targets -- --nocapture";
        let truncated = truncate_command(command, 40);
        let kept = truncated
            .strip_suffix(glyphs::current().ellipsis)
            .expect("ellipsis");
        assert!(glyphs::width(&truncated) <= 40, "{truncated}");
        assert!(command.starts_with(kept), "{truncated}");
        assert!(command[kept.len()..].starts_with(' '), "{truncated}");
        assert_eq!(kept, "$ cargo test --package eix-tui");

        // Connectors stay in the hidden part instead of dangling before `…`.
        let chained = truncate_command("$ cargo build && cargo test --all-targets", 18);
        let kept = chained
            .strip_suffix(glyphs::current().ellipsis)
            .expect("ellipsis");
        assert!(!kept.ends_with('&'), "{chained}");
        assert_eq!(kept, "$ cargo build");

        // Near the cap, a shell separator wins so the next command is not
        // shown in half.
        let chained = truncate_command("$ cargo build --release && cargo test --all-targets", 35);
        assert_eq!(
            chained,
            format!("$ cargo build --release{}", glyphs::current().ellipsis)
        );
        assert!(glyphs::width(&chained) <= 35, "{chained}");

        // A separator too far back gives way to using more columns at the
        // last word boundary.
        let far = truncate_command("$ a && cargo test --all-targets -- --nocapture", 40);
        let kept = far
            .strip_suffix(glyphs::current().ellipsis)
            .expect("ellipsis");
        assert_eq!(kept, "$ a && cargo test --all-targets --");
        assert!(glyphs::width(&far) <= 40, "{far}");

        // `&&` inside quotes is not a separator.
        let quoted = truncate_command("$ echo \"a && b\" && cargo test --all-targets", 24);
        assert_eq!(
            quoted,
            format!("$ echo \"a && b\"{}", glyphs::current().ellipsis)
        );

        // A single very long token still has to be cut to fit the cap.
        let token = format!("$ echo {}", "x".repeat(100));
        let hard = truncate_command(&token, 24);
        assert!(glyphs::width(&hard) <= 24, "{hard}");
        assert!(hard.ends_with(glyphs::current().ellipsis), "{hard}");
    }

    #[test]
    fn collapsed_command_strips_only_leading_cd_segments() {
        assert_eq!(
            collapsed_command_summary("cd /repo && rg -n TODO src"),
            "$ rg -n TODO src"
        );
        assert_eq!(
            collapsed_command_summary("cd \"/my repo\" && cd sub; cargo test"),
            "$ cargo test"
        );
        assert_eq!(
            collapsed_command_summary("cd /repo &&\n  cargo test"),
            "$ cargo test"
        );
        // A lone `cd`, a guard, or a quoted `&&` is not a directory prefix.
        assert_eq!(collapsed_command_summary("cd /repo"), "$ cd /repo");
        assert_eq!(
            collapsed_command_summary("cd /repo || exit 1"),
            "$ cd /repo || exit 1"
        );
        assert_eq!(
            collapsed_command_summary("echo 'cd /repo && x'"),
            "$ echo 'cd /repo && x'"
        );
    }

    #[test]
    fn icon_cell_keeps_a_two_cell_column() {
        assert_eq!(glyphs::width(thinking_icon()), 1);
        assert_eq!(glyphs::width(icon_cell("▤").as_str()), 3);
        assert_eq!(glyphs::width(icon_cell(">_").as_str()), 3);
        assert_eq!(
            glyphs::width(icon_cell(glyphs::current().worktree).as_str()),
            3
        );
    }

    #[test]
    fn tool_header_places_the_icon_before_the_summary() {
        let mut out = Transcript::new();
        let block = ToolBlock {
            seq: 1,
            call_id: "c1".into(),
            tool: "exec_command".into(),
            arguments: serde_json::json!({ "cmd": "rg -n TODO src" }),
            result: None,
            approval: None,
            approval_resolved: None,
            patch: None,
        };
        tool_block(
            &mut out,
            &block,
            60,
            Theme::default(),
            &HashMap::new(),
            None,
        );
        let header = all_text(&out);
        // Two-space indent, a fixed icon column, then the summary.
        assert_eq!(
            header.lines().next(),
            Some("  ⌕  $ rg -n TODO src"),
            "{header}"
        );
        assert!(header.contains("◐ running"), "{header}");
        assert!(!header.contains('▾') && !header.contains('▸'), "{header}");
    }

    fn task_block(tool: &str, arguments: Value, output: Option<&str>) -> ToolBlock {
        ToolBlock {
            seq: 7,
            call_id: "c1".into(),
            tool: tool.into(),
            arguments,
            result: output.map(|output| ToolResultPayload {
                call_id: "c1".into(),
                tool: tool.into(),
                ok: true,
                denied: false,
                truncated: false,
                output: output.into(),
                duration_ms: Some(1),
                spill: None,
            }),
            approval: None,
            approval_resolved: None,
            patch: None,
        }
    }

    fn render_task(block: &ToolBlock, open: bool) -> String {
        let mut folds = HashMap::new();
        if open {
            folds.insert(FoldId::Event(block.seq), true);
        }
        let mut out = Transcript::new();
        tool_block(&mut out, block, 72, Theme::default(), &folds, None);
        all_text(&out)
    }

    #[test]
    fn spawn_task_card_names_the_work_and_its_routing() {
        let block = task_block(
            "spawn_task",
            serde_json::json!({
                "title": "Add retry backoff",
                "body": "Implement exponential backoff with jitter for the HTTP client.",
                "write_set": ["crates/eixd/src/http.rs", "crates/eixd/src/lib.rs"],
                "commands": ["cargo test -p eixd --lib"],
                "priority": 2,
                "conflict_group": "http-retry"
            }),
            None,
        );
        // The call is in flight, so the instruction stays open.
        let text = render_task(&block, false);
        assert!(text.contains("spawn_task  Add retry backoff"), "{text}");
        assert!(text.contains("Implement exponential backoff"), "{text}");
        assert!(text.contains("crates/eixd/src/http.rs"), "{text}");
        assert!(text.contains("cargo test -p eixd --lib"), "{text}");
        assert!(text.contains("priority 2"), "{text}");
        assert!(text.contains("group http-retry"), "{text}");
        // The card must never fall back to the raw argument object.
        assert!(!text.contains("write_set"), "{text}");
        assert!(!text.contains('{'), "{text}");
    }

    #[test]
    fn a_dispatched_task_collapses_to_state_id_and_worker() {
        let block = task_block(
            "spawn_task",
            serde_json::json!({ "title": "Add retry backoff", "body": "long instruction" }),
            Some(r#"{"task_id":"3f9a2c1b99","state":"queued","session_id":"session42abc"}"#),
        );
        let text = render_task(&block, false);
        assert!(text.contains("spawn_task  Add retry backoff"), "{text}");
        assert!(text.contains("queued"), "{text}");
        assert!(text.contains("3f9a2c1b"), "{text}");
        assert!(text.contains("session4"), "{text}");
        // Finished calls fold the body away, like other tool cards.
        assert!(!text.contains("long instruction"), "{text}");
    }

    #[test]
    fn expanding_a_task_card_reveals_the_instruction() {
        let block = task_block(
            "spawn_task",
            serde_json::json!({
                "title": "Add retry backoff",
                "body": "long instruction",
                "write_set": ["crates/eixd/src/http.rs"]
            }),
            Some(r#"{"task_id":"3f9a2c1b99","state":"running"}"#),
        );
        let text = render_task(&block, true);
        assert!(text.contains("long instruction"), "{text}");
        assert!(text.contains("crates/eixd/src/http.rs"), "{text}");
    }

    #[test]
    fn task_report_card_lays_out_the_report() {
        let block = task_block(
            "task_report",
            serde_json::json!({ "task_id": "3f9a2c1b99" }),
            Some(
                r#"{"task_id":"3f9a2c1b99","title":"Add retry backoff","state":"done","attempts":2,"session_id":"session42abc","blocked_reason":null,"commands":["cargo test -p eixd"],"write_set":["crates/eixd/src/http.rs"],"report":"Added jittered backoff and a retry cap.\nTests pass."}"#,
            ),
        );
        let text = render_task(&block, true);
        assert!(text.contains("done"), "{text}");
        assert!(text.contains("Add retry backoff"), "{text}");
        assert!(text.contains("2 attempt(s)"), "{text}");
        assert!(text.contains("cargo test -p eixd"), "{text}");
        assert!(text.contains("Added jittered backoff"), "{text}");
        assert!(!text.contains("\"report\""), "{text}");
    }

    #[test]
    fn list_tasks_card_renders_the_board_as_rows() {
        let block = task_block(
            "list_tasks",
            serde_json::json!({}),
            Some(
                r#"[{"task_id":"3f9a2c1b99","title":"Add retry backoff","state":"running","session_id":"session42abc"},{"task_id":"9b17c0de11","title":"Fix flaky test","state":"done"}]"#,
            ),
        );
        let text = render_task(&block, true);
        assert!(text.contains("2 tasks"), "{text}");
        assert!(text.contains("Add retry backoff"), "{text}");
        assert!(text.contains("Fix flaky test"), "{text}");
        assert!(text.contains("3f9a2c1b"), "{text}");
        assert!(!text.contains("task_id"), "{text}");
    }

    #[test]
    fn a_finished_image_preview_keeps_its_body_open() {
        let result = |ok: bool| {
            Some(ToolResultPayload {
                call_id: "c1".into(),
                tool: "view_image".into(),
                ok,
                denied: false,
                truncated: false,
                output: "1200x800 png".into(),
                duration_ms: Some(3),
                spill: None,
            })
        };
        let render = |ok: bool| {
            let mut out = Transcript::new();
            let block = ToolBlock {
                seq: 1,
                call_id: "c1".into(),
                tool: "view_image".into(),
                arguments: serde_json::json!({ "path": "assets/figure.png" }),
                result: result(ok),
                approval: None,
                approval_resolved: None,
                patch: None,
            };
            tool_block(
                &mut out,
                &block,
                80,
                Theme::default(),
                &HashMap::new(),
                None,
            );
            all_text(&out)
        };

        // The picture is the result, so the card opens without a fold entry.
        assert!(render(true).contains("1200x800 png"));
        // A failed call opens too so its error is visible instead of hiding
        // behind a folded summary.
        assert!(render(false).contains("1200x800 png"));
    }

    #[test]
    fn command_chain_skips_cd_before_picking_the_icon() {
        let mut out = Transcript::new();
        let block = ToolBlock {
            seq: 1,
            call_id: "c1".into(),
            tool: "exec_command".into(),
            arguments: serde_json::json!({
                "cmd": "cd /home/shiyi/git/eix && rg -n 'pub struct VoiceConfig' -A 12 crates/eix-core/src/config.rs",
            }),
            result: None,
            approval: None,
            approval_resolved: None,
            patch: None,
        };
        tool_block(
            &mut out,
            &block,
            120,
            Theme::default(),
            &HashMap::new(),
            None,
        );
        let header = all_text(&out);
        assert!(header.contains("  ⌕  $ cd"), "{header}");
        assert!(!header.contains('❯'), "{header}");
    }

    #[test]
    fn a_command_wraps_at_shell_separators_and_keeps_tokens_whole() {
        let parts = wrap_command("echo first && echo second", 12);
        assert_eq!(parts, vec!["echo first", "&& echo", "second"]);
        assert!(
            parts.iter().all(|part| glyphs::width(part) <= 12),
            "{parts:?}"
        );

        // A token that cannot fit is split, but only as a last resort.
        let long = "y".repeat(20);
        let parts = wrap_command(&long, 8);
        assert_eq!(parts.len(), 3, "{parts:?}");
        assert!(
            parts.iter().all(|part| glyphs::width(part) <= 8),
            "{parts:?}"
        );
    }

    #[test]
    fn thinking_header_uses_the_brain_icon() {
        let mut out = Transcript::new();
        let mut folds = HashMap::new();
        folds.insert(FoldId::Live, true);
        thinking(
            &mut out,
            FoldId::Live,
            "plan",
            true,
            60,
            Theme::default(),
            &folds,
            false,
        );
        let text = all_text(&out);
        assert!(
            text.contains(&format!("{} Thinking…", thinking_icon())),
            "{text}"
        );
    }

    #[test]
    fn bubble_shifts_math_images_into_the_box() {
        let mut out = Transcript::new();
        let content = vec![Line::from("text"), Line::from(" ")];
        let placement = math_image::Placement {
            line: 1,
            column: 2,
            image: test_image(2, 1),
            source: ImageSource::None,
        };
        push_bubble(
            &mut out,
            content,
            Vec::new(),
            vec![placement],
            Vec::new(),
            Vec::new(),
            Vec::new(),
            40,
            Theme::default(),
        );
        let placement = out.math.first().expect("placement");
        // Top border at line 0, so the content image lands on line 2.
        assert_eq!(placement.line, 2);
        // content_width(6) leaves body_pad(30); then left border, bubble
        // padding and the original column(2).
        assert_eq!(placement.column, 34);
    }
    /// Prose fills the pane at every width: there is no ceiling left to hit.
    #[test]
    fn prose_width_follows_the_pane_with_no_ceiling() {
        assert_eq!(
            readable_width(120),
            120,
            "a 120-cell pane must fill, not stop at a fixed column"
        );
        assert_eq!(readable_width(96), 96);
        assert_eq!(readable_width(200), 200);
        assert_eq!(readable_width(250), 250, "the reported 250-column window");
        assert_eq!(readable_width(400), 400, "no cap at any real width");
        assert_eq!(readable_width(60), 60, "a narrow pane keeps all its cells");
        // A tiny pane still gets a usable column instead of collapsing to zero.
        assert_eq!(readable_width(3), 8);
        // The body is left-anchored at the shared block edge, never centred:
        // a centred column pushed it far right of the thinking header and cards.
        assert_eq!(BODY_LEFT, 2, "the shared left edge is column 2");

        // An agent paragraph wraps at the pane width, never at a fixed column.
        let text = "word ".repeat(120);
        let mut out = Transcript::new();
        assistant_message(
            &mut out,
            &text,
            &[],
            false,
            300,
            Theme::default(),
            false,
            None,
        );
        let (widest, narrowest_lead) = out
            .lines
            .iter()
            .filter(|line| glyphs::line_width(line) > 0)
            .fold((0usize, usize::MAX), |(wide, lead), line| {
                (
                    wide.max(glyphs::line_width(line)),
                    lead.min(leading_spaces(line)),
                )
            });
        // The prose column excludes the left edge and the two-cell anchor.
        let column = widest.saturating_sub(narrowest_lead + 2);
        assert!(
            column <= 300,
            "the prose column is {column} cells, past the 300-cell pane"
        );
        assert!(
            column > 40,
            "the paragraph should still use the column: {column}"
        );
        // Left-anchored, not centred: every line starts at the block edge and
        // wrapping fills the pane rather than stopping at a fixed column.
        assert_eq!(
            narrowest_lead, BODY_LEFT,
            "the body starts at the block edge"
        );
        let right = 300 - widest;
        assert!(
            right < 5,
            "a 300-cell pane must be filled, not stopped early: {right} left over"
        );
    }

    /// The user's own turn keeps a bubble and the agent's does not: the
    /// distinction must be visible without colour.
    #[test]
    fn a_user_turn_is_boxed_and_an_assistant_turn_is_not() {
        let theme = Theme::default();
        let mut out = Transcript::new();
        user_message(&mut out, "hello there", &[], 60, theme, None);
        let user = all_text(&out);
        assert!(
            user.contains('┌') || user.contains('+'),
            "no bubble: {user}"
        );

        let mut agent = Transcript::new();
        assistant_message(
            &mut agent,
            "hello there",
            &[],
            false,
            60,
            theme,
            false,
            None,
        );
        let assistant = all_text(&agent);
        assert!(
            !assistant.contains('┌') && !assistant.contains('+'),
            "the agent turn must not be boxed: {assistant}"
        );
        assert!(assistant.contains("hello there"), "{assistant}");
        // The two speakers are told apart by layout alone: the agent's prose is
        // a plain left-aligned column with no role glyph in front of it.
        let agent_lines: Vec<String> = agent
            .lines
            .iter()
            .filter(|line| glyphs::line_width(line) > 0)
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect();
        assert!(!agent_lines.is_empty(), "no agent text lines");
        for line in &agent_lines {
            let body = line.trim_start_matches(' ');
            let column = line.len() - body.len();
            assert_eq!(
                column, BODY_LEFT,
                "the body left the shared block edge: {line:?}"
            );
            assert!(
                !body.starts_with('|'),
                "the agent body must not open with a rail: {line:?}"
            );
        }
        assert!(
            !user.contains('|'),
            "neither side should need a rail: {user}"
        );
    }

    fn tool_fixture(result: Option<ToolResultPayload>) -> ToolBlock {
        ToolBlock {
            seq: 1,
            call_id: "call_1".to_string(),
            tool: "exec_command".to_string(),
            arguments: serde_json::json!({"command": "cargo test"}),
            result,
            approval: None,
            approval_resolved: None,
            patch: None,
        }
    }

    /// Tool cards are not code blocks: a finished call shows its output in the
    /// card body but offers no copy affordance on the status row.
    #[test]
    fn a_tool_card_offers_no_copy_button() {
        let theme = Theme::default();
        let block = tool_fixture(Some(ToolResultPayload {
            call_id: "call_1".into(),
            tool: "exec_command".into(),
            ok: true,
            denied: false,
            output: "line one\nline two".into(),
            truncated: false,
            duration_ms: None,
            spill: None,
        }));
        let mut out = Transcript::new();
        tool_block(&mut out, &block, 60, theme, &HashMap::new(), None);

        assert!(out.copies.is_empty(), "tool cards must not copy");
        let text = all_text(&out);
        assert!(!text.contains("[copy]"), "{text}");
        assert!(!text.contains("⧉"), "{text}");
    }

    /// A tool's state is readable without colour: the glyph changes *and* the
    /// colour changes, so an 8-colour terminal and a colour-blind reader both
    /// still see which call failed.
    #[test]
    fn a_tool_state_is_encoded_by_symbol_and_colour() {
        let theme = Theme::default();
        let ok = tool_fixture(Some(ToolResultPayload {
            call_id: "call_1".into(),
            tool: "exec_command".into(),
            ok: true,
            denied: false,
            output: "passed".into(),
            truncated: false,
            duration_ms: None,
            spill: None,
        }));
        let failed = tool_fixture(Some(ToolResultPayload {
            call_id: "call_1".into(),
            tool: "exec_command".into(),
            ok: false,
            denied: false,
            output: "boom".into(),
            truncated: false,
            duration_ms: None,
            spill: None,
        }));
        let running = tool_fixture(None);

        assert_ne!(
            status_dot(&ok),
            status_dot(&failed),
            "ok and failed must not share a glyph"
        );
        assert_ne!(
            status_dot(&ok),
            status_dot(&running),
            "running must not look like success"
        );
        assert_ne!(
            status_color(&ok, theme),
            status_color(&failed, theme),
            "ok and failed must not share a colour"
        );
        assert_eq!(status_label(&ok), "ok");
        assert_eq!(status_label(&failed), "failed");
        assert_eq!(status_label(&running), "running");
    }

    /// A non-zero shell exit is a failed command even when the tool call itself
    /// returned `ok`; the output's footer is the source of truth.
    #[test]
    fn command_failure_reads_the_exit_code_footer() {
        let ok = tool_fixture(Some(ToolResultPayload {
            call_id: "call_1".into(),
            tool: "exec_command".into(),
            ok: true,
            denied: false,
            output: "passed\n\nexit code: 0".into(),
            truncated: false,
            duration_ms: None,
            spill: None,
        }));
        let exit_failed = tool_fixture(Some(ToolResultPayload {
            call_id: "call_1".into(),
            tool: "exec_command".into(),
            ok: true,
            denied: false,
            output: "error: boom\n\nexit code: 2".into(),
            truncated: false,
            duration_ms: None,
            spill: None,
        }));
        let tool_failed = tool_fixture(Some(ToolResultPayload {
            call_id: "call_1".into(),
            tool: "exec_command".into(),
            ok: false,
            denied: false,
            output: "spawn failed".into(),
            truncated: false,
            duration_ms: None,
            spill: None,
        }));

        assert!(!failed_result(&ok));
        assert!(failed_result(&exit_failed));
        assert!(failed_result(&tool_failed));
        assert_eq!(status_label(&ok), "ok");
        assert_eq!(status_label(&exit_failed), "failed");
        assert_eq!(status_label(&tool_failed), "failed");
        assert_eq!(
            command_exit_code("echo exit code: 1\n\nexit code: 0"),
            Some(0),
            "only the daemon's trailing footer counts"
        );
        assert_eq!(command_exit_code("still running"), None);
    }

    /// Successful shell headers use normal text without bold or green; failed
    /// ones use the theme error colour and a failed glyph instead of the tool
    /// icon, still without a separate ok/failed row.
    #[test]
    fn finished_shell_headers_reflect_outcome_without_extra_colour() {
        let theme = Theme::default();
        let result = |output: &str| {
            Some(ToolResultPayload {
                call_id: "call_1".into(),
                tool: "exec_command".into(),
                ok: true,
                denied: false,
                output: output.into(),
                truncated: false,
                duration_ms: None,
                spill: None,
            })
        };
        let ok = tool_fixture(result("passed\n\nexit code: 0"));
        let failed = tool_fixture(result("boom\n\nexit code: 1"));
        let command_span = |block: &ToolBlock| {
            let mut out = Transcript::new();
            tool_block(&mut out, block, 60, theme, &HashMap::new(), None);
            out.lines
                .iter()
                .flat_map(|line| line.spans.iter())
                .find(|span| span.content.contains("cargo test"))
                .cloned()
                .expect("command span")
        };

        let ok_span = command_span(&ok);
        assert_eq!(ok_span.style.fg, Some(text_color(theme)));
        assert!(
            !ok_span.style.add_modifier.contains(Modifier::BOLD),
            "successful commands must not be bold"
        );

        let failed_span = command_span(&failed);
        assert_eq!(failed_span.style.fg, Some(status_color(&failed, theme)));
        assert_ne!(
            ok_span.style.fg, failed_span.style.fg,
            "success and failure must not share a colour"
        );

        let mut out = Transcript::new();
        tool_block(&mut out, &failed, 60, theme, &HashMap::new(), None);
        let text = all_text(&out);
        assert!(
            text.contains(glyphs::current().failed),
            "failed command shows the failed glyph: {text}"
        );
        assert!(text.contains("$ cargo test"), "{text}");
        assert!(!text.contains("● ok"), "{text}");
        assert!(!text.contains("● failed"), "{text}");
    }

    /// A dispatched `spawn_task` that is still in flight reads as work in
    /// progress: it takes the theme's success green, while every other tool and
    /// every finished card keeps the colour it had.
    #[test]
    fn a_running_spawn_task_is_green_and_nothing_else_is() {
        let theme = Theme::default();
        let spawning = task_block(
            "spawn_task",
            serde_json::json!({ "title": "Add retry backoff" }),
            None,
        );
        let dispatched = task_block(
            "spawn_task",
            serde_json::json!({ "title": "Add retry backoff" }),
            Some(r#"{"task_id":"3f9a2c1b99","state":"running"}"#),
        );
        // `task_status` reads a result, so a dispatched-but-running card is the
        // one that shows up in flight; an undispatched call has no result either.
        assert_eq!(status_label(&spawning), "running");
        assert_eq!(status_label(&dispatched), "ok");
        assert_eq!(
            task_status(&dispatched, theme).map(|(_, color)| color),
            Some(theme.color(Slot::Success)),
            "a dispatched card reports its lifecycle state and stays green while running"
        );

        // The green is the semantic slot's own value, not a literal here.
        assert_eq!(status_color(&spawning, theme), theme.color(Slot::Success));
        assert_eq!(status_color(&spawning, theme), Color::Rgb(86, 182, 110));
        // Before this change that card used the generic accent, which is `Reset`
        // on the default theme: a real difference, so the test has teeth.
        assert_ne!(status_color(&spawning, theme), Color::Reset);

        // Other tools keep the accent, in flight or not.
        let other = tool_fixture(None);
        assert_eq!(status_color(&other, theme), Color::Reset);
        assert_ne!(
            status_color(&other, theme),
            theme.color(Slot::Success),
            "only spawn_task turns green"
        );

        // A finished spawn_task keeps its finished colour (that path is `ok`).
        let finished = task_block(
            "spawn_task",
            serde_json::json!({ "title": "Add retry backoff" }),
            Some(r#"{"task_id":"3f9a2c1b99","state":"done"}"#),
        );
        assert_eq!(status_label(&finished), "ok");
        assert_ne!(status_color(&finished, theme), theme.color(Slot::Success));

        // The glyph is untouched: the green is an added encoding, not the only
        // one, so a monochrome terminal still shows a running mark.
        assert_eq!(status_dot(&spawning), glyphs::current().running);
        assert_eq!(status_dot(&spawning), status_dot(&other));
        assert_ne!(status_dot(&spawning), glyphs::current().ok);
    }

    /// `[theme]` decides which green: a palette that sets `string` overrides
    /// the slot, so the card is not hard-wired to one RGB.
    #[test]
    fn a_palette_overrides_the_running_green() {
        let spawning = task_block(
            "spawn_task",
            serde_json::json!({ "title": "Add retry backoff" }),
            None,
        );
        let custom = Theme {
            string: Some(Color::Rgb(1, 2, 3)),
            ..Theme::default()
        };
        assert_eq!(status_color(&spawning, custom), Color::Rgb(1, 2, 3));
        assert_eq!(custom.color(Slot::Success), Color::Rgb(1, 2, 3));
        // The palette's own green, not the default fallback.
        assert_ne!(status_color(&spawning, custom), Color::Rgb(86, 182, 110));
    }

    /// A dispatched card is coloured by [`task_status`], which overrides
    /// [`status_color`]; the green has to come from there too, or the card the
    /// reader actually sees stays on the accent.
    #[test]
    fn a_dispatched_running_spawn_task_is_green_through_task_status() {
        let theme = Theme::default();
        let running = task_block(
            "spawn_task",
            serde_json::json!({ "title": "Add retry backoff" }),
            Some(r#"{"task_id":"3f9a2c1b99","state":"running"}"#),
        );
        let (label, color) = task_status(&running, theme).expect("a dispatched card");
        // The label carries the lifecycle plus the task id, so only the prefix
        // is the status itself.
        assert!(label.starts_with("running"), "{label}");
        assert_eq!(color, theme.color(Slot::Success));
        assert_eq!(color, Color::Rgb(86, 182, 110));
        // The old lifecycle colour for `running`, which this replaces.
        assert_eq!(accent(theme), Color::Reset);
        assert_ne!(color, accent(theme));

        // Other lifecycles of the same tool keep `task_state_color`.
        let queued = task_block(
            "spawn_task",
            serde_json::json!({}),
            Some(r#"{"task_id":"3f9a2c1b99","state":"queued"}"#),
        );
        assert_eq!(
            task_status(&queued, theme).map(|(_, color)| color),
            Some(theme.function.unwrap_or(WARN))
        );
        let done = task_block(
            "spawn_task",
            serde_json::json!({}),
            Some(r#"{"task_id":"3f9a2c1b99","state":"done"}"#),
        );
        assert_eq!(
            task_status(&done, theme).map(|(_, color)| color),
            Some(theme.diff_add.unwrap_or(SUCCESS))
        );

        // Another task tool in flight keeps the accent: only spawn_task is green.
        let routing = task_block(
            "route_task",
            serde_json::json!({}),
            Some(r#"{"task_id":"3f9a2c1b99","state":"running"}"#),
        );
        assert_eq!(
            task_status(&routing, theme).map(|(_, color)| color),
            Some(accent(theme))
        );
        assert_ne!(
            task_status(&routing, theme).map(|(_, color)| color),
            Some(theme.color(Slot::Success))
        );
    }

    /// Consecutive turns are separated by exactly one blank row, however many
    /// blocks each turn contributes.
    #[test]
    fn turns_are_separated_by_exactly_one_blank_row() {
        let theme = Theme::default();
        let mut out = Transcript::new();
        let mut user = Transcript::new();
        user_message(&mut user, "first question", &[], 60, theme, None);
        append_piece(&mut out, user);
        let mut agent = Transcript::new();
        assistant_message(
            &mut agent,
            "first answer",
            &[],
            false,
            60,
            theme,
            false,
            None,
        );
        append_piece(&mut out, agent);

        let blanks = out
            .lines
            .windows(2)
            .filter(|pair| glyphs::line_width(&pair[0]) == 0 && glyphs::line_width(&pair[1]) == 0)
            .count();
        assert_eq!(blanks, 0, "two blank rows in a row: {:?}", all_text(&out));
        let empty = out
            .lines
            .iter()
            .filter(|line| glyphs::line_width(line) == 0)
            .count();
        // The transcript may end with one trailing blank row; the separator
        // between the turns is what must be exactly one.
        let trailing = out
            .lines
            .last()
            .is_some_and(|line| glyphs::line_width(line) == 0);
        let separator = empty - usize::from(trailing);
        assert_eq!(separator, 1, "one separator between the two turns");

        // A section break gets more air than a turn break, so "new speaker" and
        // "new topic" do never look the same. The second block is a note, which
        // asks for `SECTION_GAP` and tops the turn's single blank up to it.
        assert_eq!(TURN_GAP, 1);
        assert_eq!(SECTION_GAP, 2);
        let mut with_note = Transcript::new();
        let mut first = Transcript::new();
        assistant_message(&mut first, "answer", &[], false, 60, theme, false, None);
        append_piece(&mut with_note, first);
        note(&mut with_note, '◇', "new section", comment(theme), 60);
        let heading = with_note
            .lines
            .iter()
            .position(|line| {
                line.spans
                    .iter()
                    .any(|span| span.content.contains("new section"))
            })
            .expect("the note line");
        let before = with_note.lines[..heading]
            .iter()
            .rev()
            .take_while(|line| glyphs::line_width(line) == 0)
            .count();
        assert_eq!(
            before, SECTION_GAP,
            "a section break is wider than a turn break"
        );
    }

    /// The agent's prose is a plain column: every row starts at the shared
    /// block edge and none of them open with a role glyph.
    #[test]
    fn agent_rows_share_the_block_edge_without_a_rail() {
        let theme = Theme::default();
        let text = "A paragraph long enough that it must wrap across several rows, \
                    because a measure of sixty cells cannot hold it in one.\n\n\
                    1. first item\n2. second item\n\n```rust\nfn main() {}\n```";
        let mut out = Transcript::new();
        assistant_message(&mut out, text, &[], false, 60, theme, false, None);
        assert_eq!(BODY_LEFT, 2, "the fixture pins the body to the block edge");

        let rows: Vec<String> = out
            .lines
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect();
        let filled: Vec<&String> = rows.iter().filter(|row| !row.trim().is_empty()).collect();
        assert!(
            filled.len() >= 6,
            "the fixture must wrap and carry a list and a fence: {rows:#?}"
        );

        for row in &filled {
            let column = row.len() - row.trim_start().len();
            assert!(
                column >= BODY_LEFT,
                "a text row left the shared column: {row:?}"
            );
            assert!(!row.contains('|'), "a text row kept a rail: {row:?}");
        }
    }

    /// The waiting dots are the *absence* of a turn; they render in the same
    /// plain column as the prose, with no role glyph in front.
    #[test]
    fn the_waiting_dots_render_in_the_body_column() {
        let theme = Theme::default();
        for tick in [0u64, 2, 4] {
            let dots = waiting_dots(tick);
            let mut out = Transcript::new();
            assistant_turn(&mut out, dots, &[], false, 60, theme, false, None);
            let rows: Vec<String> = out
                .lines
                .iter()
                .map(|line| {
                    line.spans
                        .iter()
                        .map(|span| span.content.as_ref())
                        .collect::<String>()
                })
                .collect();
            assert!(
                rows.iter().any(|row| row.contains(dots)),
                "tick {tick} dropped its dots: {rows:#?}"
            );
            assert!(
                rows.iter().all(|row| !row.contains('|')),
                "tick {tick} put a rail on the waiting dots: {rows:#?}"
            );
            assert!(
                rows.iter()
                    .filter(|row| !row.trim().is_empty())
                    .all(|row| row.starts_with(&" ".repeat(BODY_LEFT))),
                "tick {tick} left the body column: {rows:#?}"
            );
        }
    }

    /// The body, a thinking header and a tool card share one left edge.
    ///
    /// The body used to be centred: at 300 cells it started at column 102 while
    /// the thinking header sat at column 2, so a pane read as two ragged
    /// columns. Both now start at [`BODY_LEFT`].
    #[test]
    fn the_body_and_every_other_block_share_the_left_edge() {
        let theme = Theme::default();
        let width = 300;

        let mut thinking_out = Transcript::new();
        thinking(
            &mut thinking_out,
            FoldId::Event(1),
            "pondering",
            false,
            width,
            theme,
            &HashMap::new(),
            false,
        );
        let header = thinking_out.lines.first().expect("a thinking header");
        let thinking_column = leading_spaces(header);
        assert_eq!(thinking_column, 2, "a thinking header starts at column 2");

        let mut body = Transcript::new();
        assistant_message(
            &mut body,
            "the agent answers",
            &[],
            false,
            width,
            theme,
            false,
            None,
        );
        let first_body = body
            .lines
            .iter()
            .find(|line| glyphs::line_width(line) > 0)
            .expect("a body line");
        let body_column = leading_spaces(first_body);
        assert_eq!(body_column, thinking_column, "the body left the block edge");
        assert_eq!(body_column, BODY_LEFT);

        let mut card = Transcript::new();
        tool_block(
            &mut card,
            &tool_fixture(None),
            width,
            theme,
            &HashMap::new(),
            None,
        );
        let card_head = card.lines.first().expect("a tool header");
        assert_eq!(
            leading_spaces(card_head),
            2,
            "a tool card starts at column 2"
        );
    }

    /// Frame evidence: a thinking block and an agent answer share one edge.
    ///
    /// Rendered at 120 columns and printed row by row with a column ruler, so
    /// the alignment can be checked by eye as well as by the assertion.
    #[test]
    fn a_thinking_block_and_the_answer_start_in_the_same_column() {
        let theme = Theme::default();
        let events = vec![SessionEvent::new(
            "s1",
            1,
            EventKind::AssistantMessage,
            serde_json::json!({
                "text": "The retry helper belongs in http.rs: it is the only place \
                         that already knows the connection deadline, and a helper \
                         anywhere else would have to take the deadline as a \
                         parameter it cannot validate.",
                "model": "test",
                "reasoning": "Weighing where the retry belongs.",
            }),
        )];
        let out = render_events(&events, 120, theme, None);
        let rows: Vec<String> = out
            .lines
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect();

        let thinking_row = rows
            .iter()
            .find(|row| row.contains("Thinking"))
            .expect("a thinking header");
        let body_row = rows
            .iter()
            .find(|row| row.contains("The retry helper belongs"))
            .expect("an answer row");
        // The thinking header leads with two spaces; the body starts at the same
        // `BODY_LEFT`. Both first glyphs land on the one shared edge, which is
        // the whole point of left-anchoring the body.
        let thinking_col = thinking_row.len() - thinking_row.trim_start().len();
        let body_col = body_row.len() - body_row.trim_start().len();
        assert_eq!(thinking_col, 2, "the thinking header starts at the inset");
        assert_eq!(
            body_col, thinking_col,
            "the body must start on the header's edge, not across the pane"
        );
    }

    /// The human's prompt is a right-side bubble; everything the daemon or the
    /// agent says stays on the left.
    ///
    /// A real prompt keeps its box on the right edge of the pane; the agent's
    /// answer is left-anchored; and a relayed coordinator report — delivered as
    /// a `user_message` but marked `origin: "relay"` — reads as the daemon
    /// speaking, so it takes the agent's column instead of the bubble. All
    /// three are in one frame, so none of them depends on another.
    #[test]
    fn user_is_right_aligned_while_the_agent_and_a_relayed_report_are_left() {
        let theme = Theme::default();
        let events = vec![
            SessionEvent::new(
                "s1",
                1,
                EventKind::UserMessage,
                serde_json::json!({"text": "typed by the human"}),
            ),
            SessionEvent::new(
                "s1",
                2,
                EventKind::AssistantMessage,
                serde_json::json!({"text": "the agent answers", "model": "test"}),
            ),
            SessionEvent::new(
                "s1",
                3,
                EventKind::UserMessage,
                serde_json::json!({
                    "text": "Finished work follows. The worker's report is the evidence.",
                    "origin": "relay",
                }),
            ),
        ];
        let out = render_events(&events, 120, theme, None);
        let rows: Vec<String> = out
            .lines
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect();
        let column_of = |needle: &str| -> (usize, String) {
            let row = rows
                .iter()
                .find(|row| row.contains(needle))
                .unwrap_or_else(|| panic!("no row with {needle:?}: {rows:#?}"));
            (row.len() - row.trim_start().len(), row.clone())
        };

        // The human's prompt is on the right half and runs to the pane edge.
        let (user_col, user_row) = column_of("typed by the human");
        assert!(
            user_col >= 60,
            "a real prompt must start past the midline: column {user_col} in {user_row:?}"
        );
        assert!(
            glyphs::width(&user_row) >= 110,
            "the bubble must reach the right edge: {user_row:?}"
        );
        // The bubble's top border is its own row, so the content row proves the
        // box by opening with a side border rather than a corner.
        assert!(
            user_row.trim_start().starts_with('│') || user_row.trim_start().starts_with('|'),
            "a real prompt keeps its bubble: {user_row:?}"
        );
        assert!(
            rows.iter()
                .any(|row| row.contains('┌') || row.contains('+')),
            "the bubble's top border is missing: {rows:#?}"
        );

        // The agent's answer is at the shared block edge, with no role glyph.
        let (agent_col, agent_row) = column_of("the agent answers");
        assert_eq!(agent_col, BODY_LEFT, "the answer left the block edge");
        assert!(
            !agent_row.trim_start().starts_with('|'),
            "the answer must not open with a rail: {agent_row:?}"
        );

        // The relayed report sits in the *same* column as the answer, and is
        // not a bubble: before this change it was on the right, like a prompt.
        let (relay_col, relay_row) = column_of("Finished work follows");
        assert_eq!(
            relay_col, agent_col,
            "a relayed report must share the agent's column: {relay_row:?}"
        );
        assert_eq!(relay_col, BODY_LEFT);
        assert!(
            !relay_row.contains('┌') && !relay_row.contains('+'),
            "a relayed report must not reuse the user bubble: {relay_row:?}"
        );
        // And it is not the user's turn for rewind/fork purposes.
        assert!(
            out.user_lines.iter().all(|(seq, _)| *seq == 1),
            "only the human's prompt counts as a user turn: {:?}",
            out.user_lines
        );
    }
    /// Widest row whose left edge is the body's block edge.
    fn widest_body_row(out: &Transcript) -> usize {
        out.lines
            .iter()
            .filter(|line| glyphs::line_width(line) > 0 && leading_spaces(line) == BODY_LEFT)
            .map(glyphs::line_width)
            .max()
            .unwrap_or(0)
    }

    /// The prose fills the pane at any width, so a wide window has no dead
    /// column on the right. Fixed caps (96, then 200) left the body as a narrow
    /// strip with a wall of whitespace beside it on a 250-column terminal.
    #[test]
    fn the_body_fills_the_pane_at_any_width() {
        let theme = Theme::default();
        for width in [400usize, 300, 250, 200, 120] {
            let mut out = Transcript::new();
            assistant_message(
                &mut out,
                &"word ".repeat(400),
                &[],
                false,
                width,
                theme,
                false,
                None,
            );
            let widest = widest_body_row(&out);
            let rail_and_anchor = BODY_LEFT + 2;
            // Wrapping rounds down to the last whole word, so the slack is a
            // few cells rather than zero. Past that it is a gutter again.
            assert!(
                width.saturating_sub(widest) < 5,
                "a {width}-cell pane wrapped at {widest}, leaving {} columns empty",
                width.saturating_sub(widest)
            );
            assert!(
                widest <= width,
                "the body overflowed a {width}-cell pane: {widest}"
            );
            // Nothing is held back by a fixed ceiling any more.
            assert!(
                widest + 5 >= width,
                "a {width}-cell pane still stopped at {widest}"
            );
            assert_eq!(rail_and_anchor, 4);
        }
    }

    /// A user bubble right-aligns against the same edge the pane fills to, so
    /// on a wide pane it is not stranded on the left.
    #[test]
    fn a_user_bubble_right_aligns_with_the_filled_pane() {
        let theme = Theme::default();
        for width in [200usize, 120, 60] {
            let mut out = Transcript::new();
            user_message(&mut out, "hi there", &[], width, theme, None);
            let widest = out.lines.iter().map(glyphs::line_width).max().unwrap_or(0);
            assert!(
                widest <= width,
                "the bubble overflowed a {width}-cell pane: {widest}"
            );
            assert!(
                width.saturating_sub(widest) <= 2,
                "the bubble's right edge left {} columns: {widest} of {width}",
                width.saturating_sub(widest)
            );
            let left = out
                .lines
                .iter()
                .filter(|line| glyphs::line_width(line) > 0)
                .map(leading_spaces)
                .min()
                .unwrap_or(usize::MAX);
            assert!(
                left > BODY_LEFT,
                "a user bubble must not sit on the agent's edge on a {width}-cell pane"
            );
        }
    }

    /// A finished child agent's answer reads as the other side of the
    /// conversation, so it ends on the same right edge as a user bubble.
    #[test]
    fn a_subagent_result_right_aligns() {
        let theme = Theme::default();
        let events = vec![
            SessionEvent::new(
                "s1",
                1,
                EventKind::ToolCall,
                serde_json::json!({
                    "call_id": "c1",
                    "tool": "spawn_agent",
                    "arguments": {"name": "worker"},
                }),
            ),
            SessionEvent::new(
                "s1",
                2,
                EventKind::ToolResult,
                serde_json::json!({
                    "call_id": "c1",
                    "tool": "spawn_agent",
                    "ok": true,
                    "output": "finished:\nthe subagent answer",
                }),
            ),
        ];
        let mut subagent = Subagent::new("c1", "worker");
        subagent.status = SubagentStatus::Completed;
        subagent.result = Some("the subagent answer".to_string());
        let subagents = HashMap::from([("c1".to_string(), subagent)]);
        let out = render_with_subagents(
            &events,
            None,
            &[],
            &HashMap::new(),
            120,
            theme,
            0,
            &subagents,
            None,
        );
        let row = out
            .lines
            .iter()
            .find(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
                    .contains("the subagent answer")
            })
            .unwrap_or_else(|| panic!("no subagent answer row: {:#?}", out.lines));
        assert_eq!(
            glyphs::line_width(row),
            120 - 2,
            "the subagent answer must reach the pane's right edge"
        );
        assert!(
            leading_spaces(row) > BODY_LEFT,
            "the subagent answer must not sit on the agent's edge"
        );
    }

    /// A narrow pane keeps its old geometry: starts at the block edge, no
    /// extra indent, and nothing spills past the width.
    #[test]
    fn a_narrow_pane_still_starts_at_the_block_edge() {
        let theme = Theme::default();
        let mut out = Transcript::new();
        assistant_message(
            &mut out,
            &"word ".repeat(80),
            &[],
            false,
            60,
            theme,
            false,
            None,
        );
        let filled: Vec<&Line<'static>> = out
            .lines
            .iter()
            .filter(|line| glyphs::line_width(line) > 0)
            .collect();
        assert!(!filled.is_empty());
        for line in &filled {
            assert_eq!(
                leading_spaces(line),
                BODY_LEFT,
                "a narrow pane must never indent past the block edge"
            );
            assert!(
                glyphs::line_width(line) <= 60,
                "a narrow pane overflowed: {}",
                glyphs::line_width(line)
            );
        }
    }

    #[test]
    fn bounded_tail_keeps_a_whole_line_and_multibyte_chars() {
        // Short text is returned untouched, without scanning.
        assert_eq!(bounded_tail("hello", 16), "hello");
        // The cut lands inside a multibyte char; the suffix must still be valid
        // and start at a line boundary.
        let text = "old line\n新的一行在这里\nlast line";
        let tail = bounded_tail(text, 12);
        assert!(tail.ends_with("last line"));
        assert!(tail.starts_with("last line"), "{tail:?}");
        // A single very long line has no boundary to drop, so its tail is used.
        let one = "x".repeat(500);
        assert_eq!(bounded_tail(&one, 10).chars().count(), 10);
    }

    /// Every block kind stays inside a 200-cell pane.
    #[test]
    fn every_block_kind_fits_a_wide_pane() {
        let theme = Theme::default();
        let text = "A paragraph that is long enough to wrap more than once on a \
                    two-hundred column pane, because a single sentence can run on.\n\n\
                    - first item\n- second item\n\n\
                    | a | b |\n|---|---|\n| one | two |\n\n\
                    ```rust\nfn main() { let value = 1; }\n```";
        let mut out = Transcript::new();
        assistant_message(&mut out, text, &[], false, 200, theme, false, None);
        assert!(
            out.lines.iter().all(|line| glyphs::line_width(line) <= 200),
            "a block overflowed the pane"
        );
    }
    fn assistant_event(
        seq: u64,
        text: &str,
        tool_calls: bool,
        phase: Option<MessagePhase>,
    ) -> SessionEvent {
        SessionEvent::new(
            "s1",
            seq,
            EventKind::AssistantMessage,
            serde_json::json!({
                "text": text,
                "model": "m",
                "reasoning": "plan the step",
                "cancelled": false,
                "tool_calls": if tool_calls {
                    vec![serde_json::json!({
                        "id": "c1",
                        "type": "function",
                        "function": {
                            "name": "read_file",
                            "arguments": "{\"file_path\":\"src/lib.rs\"}"
                        }
                    })]
                } else {
                    Vec::<serde_json::Value>::new()
                },
                "phase": phase.map(|phase| serde_json::to_value(phase).unwrap()),
            }),
        )
    }

    fn tool_events(ok: bool) -> [SessionEvent; 2] {
        [
            SessionEvent::new(
                "s1",
                3,
                EventKind::ToolCall,
                serde_json::json!({
                    "call_id": "c1",
                    "tool": "read_file",
                    "arguments": {"file_path": "src/lib.rs"},
                }),
            ),
            SessionEvent::new(
                "s1",
                4,
                EventKind::ToolResult,
                serde_json::json!({
                    "call_id": "c1",
                    "tool": "read_file",
                    "ok": ok,
                    "denied": false,
                    "output": "file body",
                }),
            ),
        ]
    }

    #[test]
    fn commentary_and_tools_fold_into_activity_before_the_answer() {
        let theme = Theme::default();
        let mut events = vec![
            SessionEvent::new(
                "s1",
                1,
                EventKind::UserMessage,
                serde_json::json!({"text": "read the file"}),
            ),
            assistant_event(2, "checking the file", true, Some(MessagePhase::Commentary)),
            assistant_event(
                5,
                "the file is fine",
                false,
                Some(MessagePhase::FinalAnswer),
            ),
        ];
        events.extend(tool_events(true));
        events.sort_by_key(|event| event.seq);

        let folded = render_events(&events, 80, theme, None);
        let text = all_text(&folded);
        assert!(
            text.contains("Activity ·"),
            "missing activity summary: {text}"
        );
        assert!(text.contains("1 tool call"), "{text}");
        assert!(!text.contains("1 read"), "read_file is gone: {text}");
        assert!(text.contains("the file is fine"), "{text}");
        assert!(
            !text.contains("checking the file"),
            "commentary must fold: {text}"
        );
        assert!(!text.contains("file body"), "tool detail must fold: {text}");
        assert!(folded
            .slots
            .iter()
            .flatten()
            .any(|fold| matches!(fold.id, FoldId::Activity(2))));

        let mut folds = HashMap::new();
        folds.insert(FoldId::Activity(2), true);
        let expanded =
            render_history_with_subagents(&events, &folds, 80, theme, &HashMap::new(), None);
        let expanded_text = all_text(&expanded);
        assert!(
            expanded_text.contains("checking the file"),
            "{expanded_text}"
        );
        assert!(expanded_text.contains("read_file"), "{expanded_text}");
        assert!(
            expanded_text.contains("the file is fine"),
            "{expanded_text}"
        );
    }

    #[test]
    fn failed_activity_stays_open_after_the_answer() {
        let theme = Theme::default();
        let mut events = vec![
            SessionEvent::new(
                "s1",
                1,
                EventKind::UserMessage,
                serde_json::json!({"text": "read the file"}),
            ),
            assistant_event(2, "checking the file", true, Some(MessagePhase::Commentary)),
            assistant_event(5, "it failed", false, Some(MessagePhase::FinalAnswer)),
        ];
        events.extend(tool_events(false));
        events.sort_by_key(|event| event.seq);

        let rendered = render_events(&events, 80, theme, None);
        let text = all_text(&rendered);
        assert!(text.contains("it failed"), "{text}");
        assert!(
            text.contains("file body"),
            "failed tool output must stay visible: {text}"
        );
    }

    #[test]
    fn old_logs_infer_commentary_from_tool_calls() {
        let theme = Theme::default();
        let events = vec![
            assistant_event(1, "working on it", true, None),
            assistant_event(2, "done", false, None),
        ];
        let rendered = render_events(&events, 80, theme, None);
        let text = all_text(&rendered);
        assert!(text.contains("Activity ·"), "{text}");
        assert!(text.contains("done"), "{text}");
        assert!(!text.contains("working on it"), "{text}");
    }

    #[test]
    fn completion_summary_formats_time_rounds_tools_tokens_and_cost() {
        let mut out = Transcript::new();
        let footer = TurnFooter {
            duration_ms: 1500,
            rounds: 2,
            tool_calls: 3,
            tokens: 1500,
            cost: Some(0.012),
        };
        completion_summary(&mut out, &footer, 120, Theme::default());
        let text = all_text(&out);
        assert!(text.contains("Worked for 1.5s"), "{text}");
        assert!(text.contains("2 rounds"), "{text}");
        assert!(text.contains("3 tool calls"), "{text}");
        assert!(text.contains("1.5k tokens"), "{text}");
        assert!(text.contains("$0.0120"), "{text}");
        assert_eq!(format_duration(65_000), "1m 5s");
        assert_eq!(format_duration(120_000), "2m");
        assert_eq!(format_tokens(999), "999");
        assert_eq!(format_tokens(2_000_000), "2m");
    }
}
