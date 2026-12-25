//! TUI state and rendering.
//!
//! The prompt is a self-contained Vim-style editor (see [`super::editor`]);
//! there is no embedded editor process.

use crate::tui::glyphs;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use eix_core::{
    ApprovalDecision, ApprovalRequiredPayload, AssistantMessagePayload, AttachResult,
    ContextCompactedPayload, Event as SessionEvent, EventKind, GitChangesPosition, HelloResult,
    HunkInfo, InputAnsweredPayload, InputQuestion, InputRequiredPayload, IntegrationState,
    IntegrationStatus, InterruptPolicy, ModelInfo, PatchProposedPayload, PickerItem, ProcessInfo,
    ProcessList, ProcessOutput, ProcessStatus, Session, SessionMode, SessionStatus, SubmitResult,
    TodoItem, ToolCallPayload, ToolResultPayload, UserMessagePayload, THEME_PRESETS,
};
use ratatui::buffer::{CellDiffOption, CellWidth};
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, Borders, Clear, List, ListItem, ListState, Padding, Paragraph, Wrap,
};
use ratatui::Frame;
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::mpsc::UnboundedSender;

use super::controller::{Command, Event};
use super::diff::DiffRow;
use super::editor::{Editor, Mode, Outcome};
use super::keys::{KeyAction, Keybinds};
use super::markdown;
use super::math_image;
use super::theme::{self, Theme};
use super::transcript::{self, FoldId, Subagent, SubagentStatus};
use super::workspace::{ActiveWorkspace, WorkspaceLayout};

mod approval;
mod command;
mod config_file;
mod event;
mod git_changes;
mod help;
mod insights;
mod lifecycle;
mod notification;
mod overlay;
mod overlay_draw;
mod plugin_ui;
mod prompt;
mod prompts;
mod search;
mod session;
mod stats;
mod status;
mod view;

#[cfg(test)]
mod tests;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Focus {
    Transcript,
    Input,
    /// The optional git changes panel beside the panes.
    GitChanges,
}

/// Three `Esc` presses within this window abort the focused turn (or leave
/// the prompt for the transcript when idle). Keep it forgiving: the presses
/// can take a moment.
const ESC_WINDOW: Duration = Duration::from_millis(1000);

/// Two `Ctrl-W` presses within this window focus the next pane.
const CTRL_W_WINDOW: Duration = Duration::from_millis(1000);

/// Keep the Vim `:` history bounded for long-running clients.
const CMDLINE_HISTORY_LIMIT: usize = 100;

/// Width of the command name column in the `/` menu and the Ctrl-P palette.
/// Sharing it keeps the description/annotation column aligned in both places.
const COMMAND_NAME_WIDTH: usize = 22;

/// Maximum label column for picker rows that also render a detail. Labels
/// longer than this are truncated so the detail column stays visible.
const PICKER_LABEL_MAX: usize = 28;

/// Maximum key column in the searchable help/key reference.
const HELP_KEY_MAX: usize = 28;

/// Picker value for "no preset" (keep the terminal palette). Shared
/// with [`super::prefs`], which stores the picked scheme across restarts.
const THEME_INHERIT_VALUE: &str = super::prefs::INHERIT_THEME;

/// How long each spinner frame stays on screen. The event loop shortens its
/// tick to this while a session is running so the rotation stays smooth.
pub(super) const SPINNER_FRAME: Duration = Duration::from_millis(100);
/// Levels kept for the dictation waveform. The capture helper reports one
/// level per 20 ms frame, so 96 samples cover the two seconds the popup shows
/// and stay cheap to shift on every frame.
pub(super) const VOICE_WAVE_SAMPLES: usize = 96;

/// "Build" is the longest execution-mode label. Pad every mode badge to this
/// width so the rest of the statusline never moves when the mode changes.
const SESSION_MODE_WIDTH: usize = 5;

/// Re-read the focused session's git branch at this interval.
const GIT_BRANCH_REFRESH: Duration = Duration::from_secs(5);
/// How often the `/stats` sidebar re-reads the daemon-side ledger. The plots
/// built from the session's own events are rebuilt every draw, so this only
/// has to keep the token budget and cache counters fresh.
pub(super) const STATS_REFRESH: Duration = Duration::from_secs(1);

/// Start loading the previous history page when the viewport is this close to
/// the top, and wait until it scrolls further down before arming another page.
const HISTORY_PRELOAD_LINES: usize = 3;
const HISTORY_REARM_LINES: usize = 12;

/// Scrolling down to within this many lines of the tail resumes auto-follow.
/// It gives the user a little slack without making a deliberate pause jump.
const FOLLOW_SNAP_LINES: usize = 2;

/// A prompt `/command`. Typed as a whole message line and never sent to the
/// model. `args` is a display hint; parsing is intentionally forgiving.
/// `template` is set for user-defined commands loaded from Markdown.
#[derive(Clone)]
struct CommandSpec {
    name: String,
    args: String,
    description: String,
    template: Option<String>,
    agent: Option<String>,
    model: Option<String>,
    /// Plugin action commands call `plugin.command.run` instead of submitting
    /// a prompt locally.
    action: bool,
}

fn builtin(name: &str, args: &str, description: &str) -> CommandSpec {
    CommandSpec {
        name: name.to_string(),
        args: args.to_string(),
        description: description.to_string(),
        template: None,
        agent: None,
        model: None,
        action: false,
    }
}

/// A built-in command whose body is a prompt template.
fn builtin_prompt(name: &str, args: &str, description: &str, template: &str) -> CommandSpec {
    CommandSpec {
        name: name.to_string(),
        args: args.to_string(),
        description: description.to_string(),
        template: Some(template.to_string()),
        agent: None,
        model: None,
        action: false,
    }
}

/// Old slash-command spellings that stay accepted, mapped to the canonical
/// name. Aliases are transparent in the menu: typing one shows only its
/// canonical command.
const COMMAND_ALIASES: &[(&str, &str)] = &[
    ("quit", "q"),
    ("undo", "rewind"),
    ("files", "fzf"),
    ("status", "stats"),
];

fn command_alias(name: &str) -> Option<&'static str> {
    COMMAND_ALIASES
        .iter()
        .find(|(alias, _)| alias.eq_ignore_ascii_case(name))
        .map(|(_, canonical)| *canonical)
}

/// Built-in prompt commands, in menu order.
fn builtin_commands() -> Vec<CommandSpec> {
    vec![
        builtin("help", "[query]", "search the key and command reference"),
        builtin(
            "new",
            "",
            "create an empty session and open it in a new pane",
        ),
        builtin(
            "new-worktree",
            "[name]",
            "move this session into a new git worktree",
        ),
        builtin(
            "ready",
            "",
            "queue this worktree for rebase, tests and merge",
        ),
        builtin("integrate", "", "show this session's integration state"),
        builtin("fzf", "", "browse and insert workspace files"),
        builtin(
            "grep",
            "[query]",
            "search file contents and insert @path:line",
        ),
        builtin("processes", "", "list and inspect background processes"),
        builtin(
            "voice",
            "[on|off|file PATH]",
            "dictate with the microphone, or transcribe an audio file",
        ),
        builtin("approvals", "", "open the approval inbox"),
        builtin("project", "", "open the project board and its coordinator"),
        builtin("tasks", "", "routed tasks of this project · r route · x cancel"),
        builtin("abort", "", "abort the focused session's running turn"),
        builtin("clear", "", "delete this session's history, context and memory"),
        builtin("compact", "", "summarize the history to free context"),
        builtin(
            "btw",
            "<question>",
            "ask a one-off question without touching history",
        ),
        builtin(
            "side",
            "[session-id|off]",
            "peek at a sub-agent transcript without leaving this session",
        ),
        builtin(
            "copy",
            "[all]",
            "copy the last answer, or the whole transcript, to the clipboard",
        ),
        builtin("cd", "[path]", "change the session cwd, with directory completion"),
        builtin("init", "", "draft an AGENTS.md for this workspace"),
        builtin(
            "sessions",
            "",
            "focus an open session or open it in a new pane",
        ),
        builtin(
            "projects",
            "",
            "browse sessions by working directory, newest first",
        ),
        builtin(
            "model",
            "[id]",
            "search providers/models and switch this session",
        ),
        builtin(
            "model-plan",
            "[id]",
            "choose the model used by this session's Plan-mode turns",
        ),
        builtin("agents", "[name]", "choose the session's primary agent"),
        builtin(
            "subagents",
            "[n|limit]",
            "monitor live sub-agents or set the max parallel spawn_agent calls",
        ),
        builtin(
            "mcp",
            "",
            "browse MCP servers; Space toggles the highlighted one on or off",
        ),
        builtin(
            "plugins",
            "[name|logs|doctor|start|stop|restart|enable|disable|uninstall|set|open|action|act|pick]",
            "inspect plugins, logs/doctor, lifecycle, settings and UI panels",
        ),
        builtin("reload", "", "re-read the daemon config files"),
        builtin(
            "config",
            "",
            "open the config in $EDITOR, in a window of this terminal",
        ),
        builtin(
            "math",
            "[on|off|reload|status]",
            "show or change display-math image rendering",
        ),
        builtin(
            "timeline",
            "",
            "search this session's user input history and jump",
        ),
        builtin("archive", "", "hide this session from the picker"),
        builtin("delete", "", "delete the focused session immediately"),
        builtin(
            "rewind",
            "[n|chat|files]",
            "roll back to an earlier checkpoint (conversation, files or both)",
        ),
        builtin(
            "revert",
            "[n|e<seq>]",
            "remove one request, roll back only its file changes and put the text back in the prompt",
        ),
        builtin(
            "redo",
            "",
            "restore the most recently rewound turn and its files",
        ),
        builtin(
            "context",
            "[all]",
            "show the context token ledger and budget",
        ),
        builtin(
            "stats",
            "",
            "plot context pressure, cache reuse, tool latency and patch size",
        ),
        builtin(
            "effort",
            "[low|medium|high]",
            "set reasoning effort; empty opens a picker",
        ),
        builtin(
            "interrupt",
            "[always|focused|never]",
            "choose when approval and question cards may interrupt you",
        ),
        builtin("rename", "<name>", "rename this session"),
        builtin(
            "diff",
            "[staged]",
            "browse changed files with per-file diff previews",
        ),
        builtin("doctor", "", "show daemon and config diagnostics"),
        builtin(
            "share",
            "[stop]",
            "create a web link where guests can read and continue this session",
        ),
        builtin(
            "goal",
            "[text|done|reopen|clear]",
            "set a goal that persists across turns",
        ),
        builtin(
            "loop",
            "[interval prompt|stop]",
            "repeat a prompt on an interval while the session is idle",
        ),
        builtin(
            "schedule",
            "[when prompt|stop [id]]",
            "run a prompt once at +duration or HH:MM",
        ),
        builtin_prompt(
            "code-review",
            "[focus]",
            "review the current diff for correctness and tests",
            prompts::CODE_REVIEW,
        ),
        builtin_prompt(
            "security-review",
            "[focus]",
            "audit the current diff for security issues",
            prompts::SECURITY_REVIEW,
        ),
        builtin_prompt(
            "simplify",
            "[scope]",
            "simplify the changed code without changing behaviour",
            prompts::SIMPLIFY,
        ),
        builtin_prompt(
            "verify",
            "[scope]",
            "verify the change with builds, tests and a live check",
            prompts::VERIFY,
        ),
        builtin(
            "skills",
            "[name] [args]",
            "browse skills; Enter inserts @name instead of the body",
        ),
        builtin("todos", "", "browse the model's task list"),
        builtin(
            "image",
            "[path|clear]",
            "search images to attach, or attach a path directly",
        ),
        builtin("colorscheme", "", "choose a colorscheme with live preview"),
        builtin(
            "editor",
            "[vim|plain]",
            "switch the prompt editor: Vim modal, or plain with arrow keys and Ctrl chords",
        ),
        builtin(
            "perm",
            "[chat|plan|build|auto|full]",
            "choose the session permission mode in a search picker",
        ),
        builtin(
            "fork",
            "[name]",
            "fork this session; empty opens a picker to fork before a user message",
        ),
        builtin(
            "branch",
            "[name]",
            "fork this session and switch this pane to the new branch",
        ),
        builtin("exit", "", "save the draft and quit eix"),
        builtin("q", "", "save the draft and quit eix"),
        builtin(
            "close",
            "",
            "save the draft and close this session (quits on the last pane)",
        ),
    ]
}

/// Merge built-ins with user commands. A custom command with the same name
/// replaces the built-in entry rather than creating a duplicate.
fn merge_commands(
    cwd: &std::path::Path,
    compat: &eix_core::CompatConfig,
    plugins: &[eix_core::PluginCommandInfo],
) -> Vec<CommandSpec> {
    let mut commands = builtin_commands();
    let custom: Vec<_> = eix_core::load_commands(cwd, compat);
    for command in custom {
        let spec = CommandSpec {
            name: command.name.clone(),
            args: String::new(),
            description: command.description,
            template: Some(command.template),
            agent: command.agent,
            model: command.model,
            action: false,
        };
        if let Some(existing) = commands.iter_mut().find(|item| item.name == spec.name) {
            *existing = spec;
        } else {
            commands.push(spec);
        }
    }
    for command in plugins {
        let spec = CommandSpec {
            name: command.name.clone(),
            args: command.args.clone(),
            description: command.description.clone(),
            template: (!command.action).then(|| command.prompt.clone()),
            agent: None,
            model: None,
            action: command.action,
        };
        // Plugin names are namespaced, but a user can still create a Markdown
        // command under the same path. Built-ins and user commands win: a
        // plugin must never silently replace either.
        if !commands.iter().any(|item| item.name == spec.name) {
            commands.push(spec);
        }
    }
    commands
}

/// Rows the attachment strip under the draft needs: none without images, one
/// text line of `[image N]` tags otherwise. Taken out of the prompt's
/// twelve-row cap, never on top of it.
pub(super) fn attachment_rows(images: &[String]) -> usize {
    usize::from(!images.is_empty())
}

/// One-line text list of the pending attachments for the strip, e.g.
/// `[image 1] [image 2]`. No thumbnail is drawn and no file name is shown: the
/// numbers follow the `[image N]` placeholders still present in the draft, so
/// deleting a placeholder drops that tag and keeps the remaining numbers. A
/// draft with no placeholder lists the attachments as `1..N`. Sized to the
/// strip so the tags cannot spill into the border.
pub(super) fn attachment_label(images: &[String], text: &str, width: usize) -> String {
    if images.is_empty() {
        return String::new();
    }
    let placeholders = event::image_placeholders(text);
    let numbers: Vec<usize> = if placeholders.is_empty() {
        (1..=images.len()).collect()
    } else {
        placeholders
            .into_iter()
            .filter(|number| *number <= images.len())
            .collect()
    };
    let label = numbers
        .iter()
        .map(|number| format!("[image {number}]"))
        .collect::<Vec<_>>()
        .join(" ");
    truncate(&label, width)
}

/// Prompt height: at least [`super::editor::PROMPT_ROWS`] content rows plus the
/// two borders. Long drafts grow the box up to twelve total rows before the
/// editor starts scrolling, and short terminals always keep transcript rows.
#[cfg(test)]
fn prompt_input_height(area_height: u16, area_width: u16, input: &Editor) -> u16 {
    let inner_width = area_width.saturating_sub(4).max(1) as usize;
    let rows = input.wrap(inner_width).segments.len();
    prompt_input_height_for_rows(area_height, rows, 0)
}

fn prompt_input_height_for_rows(area_height: u16, rows: usize, strip: usize) -> u16 {
    // Ten editor rows + two borders = twelve rows total. Attachments come out
    // of that budget instead of growing the box past the cap.
    const PROMPT_MAX_ROWS: usize = 10;
    let min_rows = super::editor::PROMPT_ROWS as usize;
    let cap = PROMPT_MAX_ROWS.saturating_sub(strip).max(min_rows);
    let visible = rows.clamp(min_rows, cap) as u16;
    (visible + 2 + strip as u16).min(area_height.saturating_sub(5).max(4))
}

// Keep the prompt readable without a separate panel: its chrome paints over
// the theme canvas (or the terminal background) instead of an opaque composer
// box.
const COMPOSER_BADGE_TEXT: Color = theme::Slot::BadgeInk.fallback();
const COMPOSER_BADGE_TEXT_LIGHT: Color = theme::Slot::BadgeInkLight.fallback();
/// Selected-row tint. Still a module constant because `overlay_draw` and the
/// git-changes renderer outside this file read it; the value now comes from the
/// semantic slot instead of a local literal.
const COMPOSER_SELECTION: Color = theme::Slot::SelectionBg.fallback();
/// Keep accent text/badges legible on themed backgrounds without abandoning
/// their hue. Bold status text is checked against the WCAG large-text floor.
const MIN_ACCENT_CONTRAST: f32 = 3.0;

/// A mouse text selection in transcript-line/cell coordinates.
#[derive(Clone, Copy, Debug)]
struct TextSelection {
    anchor: (usize, usize),
    cursor: (usize, usize),
    dragging: bool,
    moved: bool,
}

/// Visual tone for a transient top-right notification.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ToastTone {
    Success,
    Warning,
}

/// Short-lived top-right notification. Only failures that have no other UI
/// surface, background attention, copy confirmations and layout changes use
/// this; successful commands and popup navigation are already visible where
/// they happen.
struct Toast {
    text: String,
    tone: ToastTone,
    expires_at: Instant,
}

/// Notifications never wait for a previous one to finish. Each record expires
/// independently, so a burst can stack while a new message appears at once.
const COPY_TOAST_DISPLAY: Duration = Duration::from_millis(1500);
const LAYOUT_TOAST_DISPLAY: Duration = Duration::from_millis(1500);
const WARNING_TOAST_DISPLAY: Duration = Duration::from_secs(3);
const ATTENTION_TOAST_DISPLAY: Duration = Duration::from_secs(3);
const RELOAD_TOAST_DISPLAY: Duration = Duration::from_millis(1500);
/// Keep the top-right corner from becoming a long-lived notification log.
const MAX_TOAST_DISPLAY: Duration = Duration::from_secs(3);
const MAX_TOASTS: usize = 8;

/// Whether a status change is a failure the user cannot otherwise see. Normal
/// progress, successful command feedback and popup contents stay silent.
fn status_needs_warning(status: &str) -> bool {
    const MARKERS: &[&str] = &[
        "failed",
        "error",
        "stale",
        "conflict",
        "cannot ",
        "usage:",
        "editor:",
        "dropped ",
        "only staged",
        "wait for ",
        "still loading",
        "out of range",
        "no session",
        "no previous search",
        "no matches",
        "no earlier prompts",
        "no queued prompt",
        "no pending approval",
        "no diff to review",
        "no hunks selected",
        "no file to open",
        "no integration state",
        "no model",
        "no longer listed",
        "attach a session",
        "does not exist",
        "not running",
        "not loaded",
        "not open",
    ];
    let status = status.trim();
    // A retry is progress: the eventual failure arrives through the error
    // dialog, so do not turn each attempt into a warning toast.
    !status.is_empty()
        && !status.contains("retrying ")
        && MARKERS.iter().any(|marker| status.contains(marker))
}

/// How long a running hook must stay in flight before the TUI reveals it.
const HOOK_REVEAL_DELAY: Duration = Duration::from_millis(500);

fn hooks_fingerprint(hooks: &[&LiveHookState]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    hooks.len().hash(&mut hasher);
    for hook in hooks {
        hook.hook_id.hash(&mut hasher);
        hook.plugin.hash(&mut hasher);
        hook.point.hash(&mut hasher);
    }
    hasher.finish()
}

/// Inputs of the live tail render. Streaming text only grows, so lengths plus
/// the reasoning fold and queued prompts are enough to know the cached tail is
/// still current.
struct TailKey {
    width: usize,
    /// Rows the pane had room for when the tail was laid out.
    rows: usize,
    theme: Theme,
    text_len: usize,
    reasoning_len: usize,
    /// Length of the compaction summary streaming into the tail.
    compaction_len: usize,
    reasoning_open: Option<bool>,
    /// Fingerprint of the queued prompts: how many there are, how many a
    /// cancel struck through, and the last prompt's text length. Prompts are
    /// immutable once parked, so this catches every change the tail renders
    /// without copying the queue on each frame.
    queued: (usize, usize, usize),
    /// Waiting dots advance with the 200 ms tick and only matter while the
    /// model has produced nothing yet.
    dots: Option<&'static str>,
    /// Bumped when a tail formula became drawable.
    math_rev: u64,
    /// Fingerprint of the hook rows currently revealed in the live tail.
    hooks: u64,
    /// Length of the optimistic user bubble shown while a prompt is in flight.
    pending_bubble: usize,
}

/// A hook still running in the session, keyed by the daemon's hook id. It is
/// hidden for a short delay so quick silent hooks never flash on screen.
struct LiveHookState {
    hook_id: String,
    plugin: String,
    point: String,
    started: Instant,
}

struct SessionView {
    session: Session,
    events: Vec<SessionEvent>,
    /// Bumped whenever `events` changes so the render cache can be reused.
    events_rev: u64,
    /// Child agents spawned by this session, keyed by their child session id.
    subagents: HashMap<String, Subagent>,
    /// Bumped whenever a child agent's state changes.
    subagents_rev: u64,
    /// Bumped when a display-math image in the history became drawable.
    math_rev: u64,
    /// Completion footers keyed by the final assistant event's sequence.
    completions: HashMap<u64, transcript::TurnFooter>,
    /// Bumped when `completions` changes so the history cache notices.
    completions_rev: u64,
    /// Same as `math_rev`, but for the live tail.
    tail_math_rev: u64,
    /// Last global remote-image revision seen by this pane.
    remote_rev: u64,
    history_cache: Option<transcript::HistoryCache>,
    /// Cached live tail (streaming text, reasoning and queued prompts).
    tail: transcript::Transcript,
    tail_key: Option<TailKey>,
    /// Total rendered lines (history + tail), used for scroll bounds without
    /// materialising the text of every line.
    line_count: usize,
    /// Rows the transcript viewport covered in the last frame. Written by
    /// `view.rs` while drawing, read by the status bar to turn the scroll
    /// offset into a percentage. Zero means "not laid out yet".
    viewport_rows: usize,
    /// Whether `text_lines` matches the current history and tail. It is rebuilt
    /// lazily for search, copy and click-to-fold.
    text_lines_valid: bool,
    /// Bumped whenever `text_lines` is rebuilt. Search results key on it, so a
    /// cached hit list can never outlive the text it was computed from.
    text_lines_rev: u64,
    /// Bounded per-query search cache (hits plus lower-cased lines).
    search_cache: SearchCache,
    /// Full transcript scans this pane has run. Tests assert that a repeated
    /// query does not increment it.
    search_scans: u64,
    /// Older stored events exist before the first loaded event.
    history_has_more: bool,
    /// A history request is in flight.
    history_loading: bool,
    history_jump: Option<u64>,
    /// Cleared while a page loads so one page cannot immediately request more.
    history_armed: bool,
    /// `(old history line count, old scroll)` captured before prepending, so
    /// the viewport keeps its place when the new page is rendered.
    history_anchor: Option<(usize, usize)>,
    stream: Option<StreamState>,
    /// Summary being written by an in-flight compaction, streamed from the
    /// daemon. Cleared when the `ContextCompacted` event lands and the stored
    /// block takes over.
    compaction: Option<String>,
    scroll: usize,
    follow: bool,
    /// `follow` before an approval/question card forced the pane to its tail.
    /// Restored once the card is answered or resolved.
    follow_before_card: Option<bool>,
    /// Explicit open/closed state for collapsible Thinking and tool blocks.
    folds: HashMap<FoldId, bool>,
    /// Line -> foldable block map from the last draw, used for click-to-fold.
    slots: Vec<Option<transcript::Fold>>,
    /// Plain text for every transcript line from the last draw, used when a
    /// mouse selection is copied.
    text_lines: Vec<String>,
    /// Line -> LaTeX source for rendered display math, merged from the history
    /// cache and the live tail.
    copy_overrides: HashMap<usize, String>,
    /// Clickable link ranges for the current transcript.
    links: Vec<markdown::LinkSpan>,
    /// Copy buttons on code-block headers, in transcript coordinates.
    code_copies: Vec<markdown::CopySpan>,
    /// Stored user-message sequence -> first rendered line, for `/timeline`.
    user_lines: Vec<(u64, usize)>,
    /// Transcript line -> queued prompt index, for double-click cancellation.
    queued_lines: Vec<Option<usize>>,
    /// Active mouse selection, if any.
    selection: Option<TextSelection>,
    /// A turn completed while this session was in the background and the user
    /// has not focused it since. Drawn as a green title so a finished pane is
    /// easy to spot without opening a notification.
    unread: bool,
    /// Hooks running in this session. Live-only: silent successes disappear
    /// without ever becoming transcript events.
    live_hooks: Vec<LiveHookState>,
}

impl SessionView {
    fn new(session: Session, events: Vec<SessionEvent>) -> Self {
        Self {
            session,
            events,
            events_rev: 0,
            subagents: HashMap::new(),
            subagents_rev: 0,
            math_rev: 0,
            completions: HashMap::new(),
            completions_rev: 0,
            tail_math_rev: 0,
            remote_rev: 0,
            history_cache: None,
            tail: transcript::Transcript::new(),
            tail_key: None,
            line_count: 0,
            viewport_rows: 0,
            text_lines_valid: true,
            text_lines_rev: 0,
            search_cache: SearchCache::default(),
            search_scans: 0,
            history_has_more: false,
            history_loading: false,
            history_jump: None,
            history_armed: true,
            history_anchor: None,
            stream: None,
            compaction: None,
            scroll: 0,
            follow: true,
            follow_before_card: None,
            folds: HashMap::new(),
            slots: Vec::new(),
            text_lines: Vec::new(),
            copy_overrides: HashMap::new(),
            links: Vec::new(),
            code_copies: Vec::new(),
            user_lines: Vec::new(),
            queued_lines: Vec::new(),
            selection: None,
            unread: false,
            live_hooks: Vec::new(),
        }
    }

    /// Append events newer than the newest one already held. Used after a
    /// dropped-notification gap: the pane keeps its rendered history and only
    /// gains the missed tail instead of being rebuilt from scratch.
    fn merge_events(&mut self, events: Vec<SessionEvent>) -> usize {
        let newest = self.events.iter().map(|event| event.seq).max().unwrap_or(0);
        let before = self.events.len();
        for event in events {
            if event.seq > newest {
                self.events.push(event);
            }
        }
        let added = self.events.len() - before;
        if added > 0 {
            self.events_rev = self.events_rev.wrapping_add(1);
            self.history_cache = None;
            self.text_lines_valid = false;
        }
        added
    }

    /// Drop everything `/clear` removes: stored events, subagent cards, render
    /// caches, streaming tail, folds, selection and scroll position. The
    /// session metadata itself is kept.
    fn reset(&mut self) {
        self.events.clear();
        self.events_rev = self.events_rev.wrapping_add(1);
        self.subagents.clear();
        self.subagents_rev = self.subagents_rev.wrapping_add(1);
        self.math_rev = self.math_rev.wrapping_add(1);
        self.completions.clear();
        self.completions_rev = self.completions_rev.wrapping_add(1);
        self.tail_math_rev = self.tail_math_rev.wrapping_add(1);
        self.history_cache = None;
        self.tail = transcript::Transcript::new();
        self.tail_key = None;
        self.line_count = 0;
        self.text_lines_valid = false;
        self.history_has_more = false;
        self.history_loading = false;
        self.history_armed = true;
        self.history_anchor = None;
        self.stream = None;
        self.compaction = None;
        self.scroll = 0;
        self.follow = true;
        self.folds.clear();
        self.slots.clear();
        self.text_lines.clear();
        self.copy_overrides.clear();
        self.links.clear();
        self.code_copies.clear();
        self.user_lines.clear();
        self.selection = None;
        self.unread = false;
        self.live_hooks.clear();
    }

    /// Rebuild the cached history when its inputs changed. The cache compares
    /// per-block identities, so a new event or a single fold toggle only
    /// re-renders the blocks it actually touched.
    fn ensure_history(&mut self, width: usize, rows: usize, theme: Theme) {
        // Keep the same two-cell right gutter the live tail reserves, so a
        // right-aligned block does not change columns when the turn is stored.
        let width = width.saturating_sub(2).max(1);
        let stale = self.history_cache.as_ref().is_none_or(|cache| {
            cache.needs_render(
                width,
                rows,
                theme,
                self.events_rev,
                self.subagents_rev,
                &self.folds,
                Some(self.session.cwd.as_path()),
                self.math_rev,
                self.completions_rev,
            )
        });
        if !stale {
            return;
        }
        let cache = self
            .history_cache
            .get_or_insert_with(transcript::HistoryCache::default);
        cache.render(
            &self.events,
            &self.folds,
            width,
            rows,
            theme,
            &self.subagents,
            self.subagents_rev,
            self.events_rev,
            Some(self.session.cwd.as_path()),
            self.math_rev,
            &self.completions,
            self.completions_rev,
        );
        self.slots = cache.slots.clone();
        self.user_lines = cache.user_lines.clone();
        self.text_lines_valid = false;
    }

    /// What the live tail should render. A running turn with no streamed text
    /// still needs a placeholder: after a tool result is stored the stream is
    /// cleared, and the model can spend a while producing the next step.
    fn live(&self) -> Option<transcript::Live<'_>> {
        let compaction = self.compaction.as_deref();
        match self.stream.as_ref() {
            Some(stream) => Some(transcript::Live {
                reasoning: &stream.reasoning,
                text: &stream.text,
                compaction,
            }),
            None if self.session.status == SessionStatus::Running || compaction.is_some() => {
                Some(transcript::Live {
                    reasoning: "",
                    text: "",
                    compaction,
                })
            }
            None => None,
        }
    }

    /// Render the in-flight turn only when its inputs changed. A 200 ms tick or
    /// an unrelated notification no longer re-parses a streaming message.
    fn ensure_tail(
        &mut self,
        width: usize,
        rows: usize,
        theme: Theme,
        tick: u64,
        queued: &[transcript::QueuedPrompt],
        pending_bubble: Option<&str>,
    ) {
        let (text_len, reasoning_len) = self
            .stream
            .as_ref()
            .map(|stream| (stream.text.len(), stream.reasoning.len()))
            .unwrap_or((0, 0));
        let compaction_len = self.compaction.as_ref().map(String::len).unwrap_or(0);
        let dots = if self
            .live()
            .is_some_and(|live| live.text.is_empty() && live.reasoning.is_empty())
            && self.compaction.is_none()
        {
            Some(transcript::waiting_dots(tick))
        } else {
            None
        };
        let reasoning_open = self.folds.get(&FoldId::Live).copied();
        let queued_key = queued_fingerprint(queued);
        let visible_hooks: Vec<&LiveHookState> = self
            .live_hooks
            .iter()
            .filter(|hook| hook.started.elapsed() >= HOOK_REVEAL_DELAY)
            .collect();
        let hooks_key = hooks_fingerprint(&visible_hooks);
        let bubble_len = pending_bubble.map(str::len).unwrap_or(0);
        if let Some(key) = self.tail_key.as_ref() {
            if key.width == width
                && key.rows == rows
                && key.theme == theme
                && key.text_len == text_len
                && key.reasoning_len == reasoning_len
                && key.compaction_len == compaction_len
                && key.reasoning_open == reasoning_open
                && key.dots == dots
                && key.queued == queued_key
                && key.math_rev == self.tail_math_rev
                && key.hooks == hooks_key
                && key.pending_bubble == bubble_len
            {
                return;
            }
        }
        let live = self.live();
        let mut tail = transcript::render_tail(
            live,
            queued,
            &self.folds,
            width,
            theme,
            tick,
            Some(self.session.cwd.as_path()),
        );
        let hook_rows: Vec<transcript::LiveHook<'_>> = visible_hooks
            .iter()
            .map(|hook| transcript::LiveHook {
                plugin: &hook.plugin,
                point: &hook.point,
            })
            .collect();
        transcript::append_live_hooks(&mut tail, &hook_rows, width, theme);
        if self.session.is_agent() && self.session.parent_id.is_some() {
            tail.lines.push(parent_link_line(theme));
            tail.slots.push(None);
        }
        if let Some(text) = pending_bubble {
            append_pending_bubble(&mut tail, text, width, theme);
        }
        self.tail = tail;
        self.tail_key = Some(TailKey {
            width,
            rows,
            theme,
            text_len,
            reasoning_len,
            compaction_len,
            reasoning_open,
            queued: queued_key,
            dots,
            math_rev: self.tail_math_rev,
            hooks: hooks_key,
            pending_bubble: bubble_len,
        });
        self.text_lines_valid = false;
    }

    /// Queue the pending formulas that intersect the visible line range. The
    /// viewport is known only after layout, so this runs at the end of a pane
    /// draw rather than inside the Markdown renderer.
    fn request_visible_math(&self, start: usize, end: usize, history_len: usize) {
        if start >= end {
            return;
        }
        if let Some(cache) = self.history_cache.as_ref() {
            for pending in &cache.math_pending {
                if pending.line >= start && pending.line < end {
                    math_image::request(
                        pending.kind,
                        &pending.source,
                        pending.inline,
                        math_image::Priority::Visible,
                    );
                }
            }
        }
        for pending in &self.tail.math_pending {
            let line = history_len + pending.line;
            if line >= start && line < end {
                math_image::request(
                    pending.kind,
                    &pending.source,
                    pending.inline,
                    math_image::Priority::Visible,
                );
            }
        }
    }

    /// Re-layout when a formula in the viewport can now be drawn. Images that
    /// finished off-screen stay pending until they are scrolled into view,
    /// which keeps prewarming from causing invisible redraws.
    fn bump_math_if_ready(&mut self, start: usize, end: usize, history_len: usize) -> bool {
        if start >= end {
            return false;
        }
        let history_ready = self.history_cache.as_ref().is_some_and(|cache| {
            cache.math_pending.iter().any(|pending| {
                pending.line >= start
                    && pending.line < end
                    && math_image::displayable(
                        pending.kind,
                        &pending.source,
                        pending.width,
                        pending.color,
                        pending.inline,
                    )
            })
        });
        let tail_ready = self.tail.math_pending.iter().any(|pending| {
            let line = history_len + pending.line;
            line >= start
                && line < end
                && math_image::displayable(
                    pending.kind,
                    &pending.source,
                    pending.width,
                    pending.color,
                    pending.inline,
                )
        });
        if history_ready {
            self.math_rev = self.math_rev.wrapping_add(1);
        }
        if tail_ready {
            self.tail_math_rev = self.tail_math_rev.wrapping_add(1);
        }
        history_ready || tail_ready
    }

    /// Plain text for search/copy/fold clicks. Building it on demand keeps the
    /// per-event path free of a `String` per rendered line.
    fn ensure_text_lines(&mut self) {
        if self.text_lines_valid {
            return;
        }
        let mut lines = Vec::with_capacity(self.line_count);
        let mut copy = HashMap::new();
        let mut links = Vec::new();
        let mut copies = Vec::new();
        let mut history_len = 0;
        if let Some(cache) = self.history_cache.as_ref() {
            history_len = cache.lines.len();
            lines.extend(cache.lines.iter().map(text_line));
            copy.extend(cache.copy.iter().cloned());
            links.extend(cache.links.iter().cloned());
            copies.extend(cache.copies.iter().cloned());
        }
        lines.extend(self.tail.lines.iter().map(text_line));
        let mut queued = vec![None; lines.len()];
        for (line, index) in &self.tail.queued_lines {
            if let Some(slot) = queued.get_mut(history_len + *line) {
                *slot = Some(*index);
            }
        }
        self.queued_lines = queued;
        copy.extend(
            self.tail
                .copy
                .iter()
                .map(|(line, source)| (history_len + line, source.clone())),
        );
        links.extend(self.tail.links.iter().cloned().map(|mut link| {
            link.line += history_len;
            link
        }));
        copies.extend(self.tail.copies.iter().cloned().map(|mut copy| {
            copy.line += history_len;
            copy
        }));
        self.text_lines = lines;
        self.copy_overrides = copy;
        self.links = links;
        self.code_copies = copies;
        self.text_lines_valid = true;
        self.text_lines_rev = self.text_lines_rev.wrapping_add(1);
    }

    /// Queued prompt index rendered on `line`, if that row belongs to one.
    fn queued_at(&mut self, line: usize) -> Option<usize> {
        self.ensure_text_lines();
        self.queued_lines.get(line).copied().flatten()
    }

    /// User-message sequence whose bubble covers the cell at `line`/`column`.
    /// Bubbles are contiguous and right-aligned, so the click must land inside
    /// the box: a click on the empty space beside it stays a text selection.
    fn user_at(&mut self, line: usize, column: usize) -> Option<u64> {
        self.ensure_text_lines();
        let text = self.text_lines.get(line)?;
        let leading = text.len() - text.trim_start_matches(' ').len();
        if column < leading {
            return None;
        }
        self.user_lines.iter().rev().find_map(|(seq, start)| {
            (*start <= line
                && (*start..=line).all(|row| {
                    self.text_lines
                        .get(row)
                        .is_some_and(|text| is_user_bubble_row(text))
                }))
            .then_some(*seq)
        })
    }

    /// The first clickable link covering `column` on `line`, if any.
    fn link_at(&self, line: usize, column: usize) -> Option<&str> {
        self.links
            .iter()
            .find(|link| {
                link.line == line
                    && column >= link.start
                    && column < link.end
                    && is_openable_url(&link.url)
            })
            .map(|link| link.url.as_str())
    }

    /// The code source copied by a copy button covering `column` on `line`.
    fn code_copy_at(&self, line: usize, column: usize) -> Option<&str> {
        self.code_copies
            .iter()
            .find(|copy| copy.line == line && column >= copy.start && column < copy.end)
            .map(|copy| copy.content.as_str())
    }

    /// Child agents in a stable order for the picker. Sorting by name keeps
    /// rows from moving when a child changes status.
    fn subagents_sorted(&self) -> Vec<(&str, &Subagent)> {
        let mut agents: Vec<(&str, &Subagent)> = self
            .subagents
            .iter()
            .map(|(id, agent)| (id.as_str(), agent))
            .collect();
        agents.sort_by(|a, b| {
            a.1.name
                .cmp(&b.1.name)
                .then_with(|| a.1.call_id.cmp(&b.1.call_id))
                .then_with(|| a.0.cmp(b.0))
        });
        agents
    }

    fn upsert_subagent(&mut self, agent_id: String, call_id: String, name: String) {
        match self.subagents.get_mut(&agent_id) {
            Some(subagent) => {
                if !call_id.is_empty() {
                    subagent.call_id = call_id;
                }
                if !name.is_empty() {
                    subagent.name = name;
                }
            }
            None => {
                self.subagents
                    .insert(agent_id, Subagent::new(call_id, name));
            }
        }
        self.subagents_rev = self.subagents_rev.wrapping_add(1);
    }

    fn push_subagent_event(&mut self, agent_id: &str, event: SessionEvent) -> bool {
        let Some(subagent) = self.subagents.get_mut(agent_id) else {
            return false;
        };
        subagent.push_event(event);
        self.subagents_rev = self.subagents_rev.wrapping_add(1);
        true
    }

    /// Append a streamed child delta. The card shows thinking live; the picker
    /// preview shows both thinking and the answer. Stored assistant events
    /// clear these buffers.
    fn push_subagent_delta(&mut self, agent_id: &str, turn_id: &str, reasoning: bool, delta: &str) {
        let Some(subagent) = self.subagents.get_mut(agent_id) else {
            return;
        };
        if reasoning {
            if subagent.reasoning_turn != turn_id {
                subagent.reasoning.clear();
                subagent.reasoning_turn.clear();
                subagent.reasoning_turn.push_str(turn_id);
            }
            subagent.reasoning.push_str(delta);
        } else {
            if subagent.text_turn != turn_id {
                subagent.text.clear();
                subagent.text_turn.clear();
                subagent.text_turn.push_str(turn_id);
            }
            subagent.text.push_str(delta);
        }
        self.subagents_rev = self.subagents_rev.wrapping_add(1);
    }

    /// Drop the live buffers when the turn is reset or retried. A retry
    /// streams the reasoning and answer again from the start.
    fn clear_subagent_reasoning(&mut self, agent_id: &str, turn_id: &str) {
        let Some(subagent) = self.subagents.get_mut(agent_id) else {
            return;
        };
        let mut changed = false;
        if subagent.reasoning_turn == turn_id {
            subagent.reasoning.clear();
            subagent.reasoning_turn.clear();
            changed = true;
        }
        if subagent.text_turn == turn_id {
            subagent.text.clear();
            subagent.text_turn.clear();
            changed = true;
        }
        if changed {
            self.subagents_rev = self.subagents_rev.wrapping_add(1);
        }
    }

    fn complete_subagent(
        &mut self,
        agent_id: &str,
        call_id: &str,
        name: &str,
        ok: bool,
        result: Option<String>,
        error: Option<String>,
    ) {
        if !self.subagents.contains_key(agent_id) {
            let call_id = call_id.to_string();
            let name = name.to_string();
            if call_id.is_empty() && name.is_empty() {
                return;
            }
            self.subagents
                .insert(agent_id.to_string(), Subagent::new(call_id, name));
        }
        if let Some(subagent) = self.subagents.get_mut(agent_id) {
            subagent.complete(ok, result, error);
            self.subagents_rev = self.subagents_rev.wrapping_add(1);
        }
    }

    /// Resolve a rendered `spawn_agent` card back to the child session id.
    fn subagent_session_for_fold(&self, fold: FoldId) -> Option<&str> {
        let FoldId::Event(seq) = fold else {
            return None;
        };
        let event = self.events.iter().find(|event| event.seq == seq)?;
        if event.kind != EventKind::ToolCall
            || event.payload.get("tool").and_then(Value::as_str) != Some("spawn_agent")
        {
            return None;
        }
        let call_id = event.payload.get("call_id").and_then(Value::as_str)?;
        self.subagents
            .iter()
            .find(|(_, subagent)| subagent.call_id == call_id)
            .map(|(session_id, _)| session_id.as_str())
    }

    /// A parent `spawn_agent` tool result is the final fallback when the
    /// `agent.completed` notification was missed or predates this pane.
    fn finish_subagent_by_call(&mut self, call_id: &str, ok: bool, output: &str) {
        let Some(subagent) = self
            .subagents
            .values_mut()
            .find(|subagent| subagent.call_id == call_id)
        else {
            return;
        };
        if subagent.status == SubagentStatus::Running {
            subagent.complete(ok, None, (!ok).then(|| output.to_string()));
            self.subagents_rev = self.subagents_rev.wrapping_add(1);
        }
    }

    /// Find the pending approval or staged patch in the replayable log. A
    /// blocking tool approval wins (the turn is paused on it); otherwise the
    /// oldest pending patch is shown so stacked writes apply in order.
    fn pending_approval(&self) -> Option<PendingApproval> {
        let mut resolved_calls = HashSet::new();
        let mut resolved_patches = HashSet::new();
        for event in &self.events {
            match event.kind {
                EventKind::ToolResult => {
                    // Only the id is needed here; reading it from the payload
                    // avoids cloning the (possibly large) tool output.
                    if let Some(call_id) = event.payload.get("call_id").and_then(Value::as_str) {
                        resolved_calls.insert(call_id.to_string());
                    }
                }
                // A forwarded sub-agent approval settled; the child's tool
                // result lives in the child session, so this is the parent's
                // only resolution signal.
                EventKind::ApprovalResolved => {
                    if let Some(call_id) = event.payload.get("call_id").and_then(Value::as_str) {
                        resolved_calls.insert(call_id.to_string());
                    }
                }
                EventKind::PatchApplied | EventKind::PatchRejected | EventKind::PatchConflict => {
                    if let Some(patch_id) = event.payload.get("patch_id").and_then(Value::as_str) {
                        resolved_patches.insert(patch_id.to_string());
                    }
                }
                _ => {}
            }
        }
        let mut tool = None;
        let mut patch = None;
        for event in &self.events {
            match event.kind {
                EventKind::ApprovalRequired if tool.is_none() => {
                    if let Ok(payload) = ApprovalRequiredPayload::deserialize(&event.payload) {
                        if !resolved_calls.contains(&payload.call_id) {
                            // Shell approvals carry a deliberately short
                            // daemon summary. Keep the real command line so the
                            // card can show it in full instead of approving a
                            // truncated command.
                            let mut summary = if matches!(payload.tool.as_str(), "exec_command") {
                                payload
                                    .arguments
                                    .get("cmd")
                                    .or_else(|| payload.arguments.get("command"))
                                    .and_then(serde_json::Value::as_str)
                                    .map(|command| format!("$ {command}"))
                                    .unwrap_or(payload.summary)
                            } else {
                                payload.summary
                            };
                            let risk = payload.risk.to_ascii_uppercase();
                            if !risk.is_empty() {
                                summary = format!("[{risk}] {summary}");
                            }
                            for reason in &payload.reasons {
                                summary.push_str(&format!("\n{reason}"));
                            }
                            if !payload.risk_categories.is_empty() {
                                summary.push_str(&format!(
                                    "\nrisk: {}",
                                    payload.risk_categories.join(", ")
                                ));
                            }
                            if !payload.sandbox.is_empty() {
                                summary.push_str(&format!("\nsandbox: {}", payload.sandbox));
                            }
                            if let Some(rule) = payload.rule.as_deref() {
                                summary
                                    .push_str(&format!("\nrule: {rule} ({})", payload.rule_source));
                            }
                            if let Some(justification) = payload.justification.as_deref() {
                                summary.push_str(&format!("\nwhy: {justification}"));
                            }
                            let path = payload
                                .arguments
                                .get("path")
                                .and_then(serde_json::Value::as_str)
                                .map(str::to_string);
                            if !payload.scopes.is_empty() {
                                summary
                                    .push_str(&format!("\nscopes: {}", payload.scopes.join(", ")));
                            }
                            if payload.scopes.len() <= 1 {
                                summary.push_str(NO_ALWAYS_MARKER);
                            }
                            tool = Some(PendingApproval {
                                kind: PendingKind::Tool,
                                approval_id: payload.approval_id,
                                call_id: payload.call_id,
                                tool: payload.tool,
                                summary,
                                diff: payload.diff,
                                path,
                                selected: vec![true; payload.hunks.len()],
                                hunks: payload.hunks,
                                cursor: 0,
                                diagnostics: payload.diagnostics,
                            });
                        }
                    }
                }
                EventKind::PatchProposed => {
                    if let Ok(payload) = PatchProposedPayload::deserialize(&event.payload) {
                        if !resolved_patches.contains(&payload.patch_id) {
                            // A later proposal for the same patch (an edit
                            // before approval) supersedes the earlier one.
                            patch = Some(PendingApproval {
                                kind: PendingKind::Patch,
                                approval_id: payload.patch_id,
                                call_id: payload.call_id,
                                tool: payload.tool,
                                summary: payload.summary,
                                diff: payload.diff,
                                path: Some(payload.path),
                                selected: vec![true; payload.hunks.len()],
                                hunks: payload.hunks,
                                cursor: 0,
                                // A staged patch is checked when it is
                                // proposed, not when it is decided.
                                diagnostics: Vec::new(),
                            });
                        }
                    }
                }
                _ => {}
            }
        }
        tool.or(patch)
    }

    /// Find the newest unanswered `ask_user` question in the replayable log.
    fn pending_input(&self) -> Option<PendingInput> {
        let mut answered = HashSet::new();
        for event in &self.events {
            if event.kind != EventKind::InputAnswered {
                continue;
            }
            if let Ok(payload) = InputAnsweredPayload::deserialize(&event.payload) {
                answered.insert(payload.input_id);
            }
        }
        let mut pending = None;
        for event in &self.events {
            if event.kind != EventKind::InputRequired {
                continue;
            }
            if let Ok(payload) = InputRequiredPayload::deserialize(&event.payload) {
                if !answered.contains(&payload.input_id) {
                    pending = Some(PendingInput::new(
                        payload.input_id,
                        payload.call_id,
                        payload.questions,
                    ));
                }
            }
        }
        pending
    }
}

struct StreamState {
    turn_id: String,
    text: String,
    reasoning: String,
}

impl StreamState {
    fn new(turn_id: String) -> Self {
        Self {
            turn_id,
            text: String::new(),
            reasoning: String::new(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PickerKind {
    /// Focus an open session or open it in a new pane.
    Sessions,
    /// Browse sessions grouped by working directory, newest project first.
    Projects,
    /// Insert a workspace file after `@` in the prompt.
    Files,
    /// Attach a workspace image and insert it as `@path` in the prompt.
    Images,
    /// Search workspace file contents and insert `@path:line`.
    Grep,
    /// Insert a git worktree path or branch name into the prompt.
    Git,
    /// Client-side command palette (`Ctrl-P`).
    Commands,
    /// Pin the focused session to a configured model.
    Models,
    /// Pin the focused session's Plan-mode model.
    PlanModels,
    /// Select the focused session's primary agent.
    Agents,
    /// Adjust the daemon's runtime subagent concurrency limit.
    Subagents,
    /// Browse the focused session's child agents with live activity.
    SubagentActivity,
    /// Choose the focused session's execution mode.
    Modes,
    /// Search this session's user-message history and jump to it.
    Timeline,
    /// Pick an earlier user turn to rewind to.
    Rewind,
    /// Pick an earlier user turn whose file changes should be undone.
    Revert,
    /// Confirm removing one user turn before the daemon changes anything.
    RevertConfirm,
    /// Pick what a rewind restores (conversation, files, or both).
    RewindScope,
    /// Browse installed skills, with a body preview.
    Skills,
    /// Preview and apply a color preset.
    Themes,
    /// Configured MCP servers and their tool counts.
    Mcp,
    /// The focused session's current task list.
    Todos,
    /// Routed tasks of the focused session's project.
    Tasks,
    /// Search the project coordinators and open one.
    Coordinators,
    /// Rows provided by a plugin through `ui/pick`.
    Plugin,
    /// Pick the user message to fork before.
    Fork,
    /// Choose what to do with a clicked user message: revert its files, fork
    /// before it, or rewind the session to it.
    MessageActions,
    /// Pick the reasoning effort for the current model.
    Effort,
    /// Choose how eagerly a pending card may interrupt the user, and whether
    /// the agent may ask at all.
    Interrupt,
    /// Choose the prompt key map: Vim modal or plain typing.
    Editor,
    /// Browse the workspace diff, one row per changed file.
    Diff,
    /// Search the git window's own keys.
    GitHelp,
}

/// Provider behind an open `PickerKind::Plugin` overlay.
#[derive(Clone, Debug)]
struct PluginPickerProvider {
    plugin: String,
    id: String,
    title: String,
}

/// A plugin-rendered surface currently shown in the text overlay.
#[derive(Clone, Debug)]
struct PluginPanelRef {
    plugin: String,
    id: String,
    surface: String,
    title: String,
}

impl PickerKind {
    /// Daemon provider backing this kind, if any.
    fn data_kind(self) -> Option<&'static str> {
        match self {
            Self::Files => Some(eix_core::KIND_FILES),
            Self::Images => Some(eix_core::KIND_IMAGES),
            Self::Grep => Some(eix_core::KIND_GREP),
            Self::Git => Some(eix_core::KIND_GIT),
            Self::Coordinators => None,
            Self::Sessions
            | Self::Projects
            | Self::Commands
            | Self::Models
            | Self::PlanModels
            | Self::Agents
            | Self::Subagents
            | Self::SubagentActivity
            | Self::Modes
            | Self::Timeline
            | Self::Rewind
            | Self::Revert
            | Self::RevertConfirm
            | Self::RewindScope
            | Self::Skills
            | Self::Themes
            | Self::Mcp
            | Self::Todos
            | Self::Tasks
            | Self::Plugin
            | Self::Fork
            | Self::MessageActions
            | Self::Effort
            | Self::Interrupt
            | Self::Editor
            | Self::Diff
            | Self::GitHelp => None,
        }
    }

    /// Provider used for the row's lazy right-pane preview, if any.
    fn preview_kind(self) -> Option<&'static str> {
        match self {
            Self::Files => Some(eix_core::KIND_FILES),
            Self::Sessions => Some(eix_core::KIND_SESSION_PREVIEW),
            Self::Rewind => Some(eix_core::KIND_REWIND_PREVIEW),
            _ => None,
        }
    }

    /// Whether the picker splits into a list and a right-hand preview. The
    /// message-action menu is three short rows, so it uses the full width.
    fn shows_preview(self) -> bool {
        !matches!(self, Self::MessageActions)
    }

    /// Whether `Tab` marks rows here so `Enter` acts on all of them at once.
    /// The diff picker is absent because it reuses `Space` for hunk picks and
    /// only hunks carry an applicable patch.
    fn takes_marks(self) -> bool {
        matches!(
            self,
            Self::Files | Self::Images | Self::Grep | Self::Skills | Self::Sessions
        )
    }

    fn title(self) -> &'static str {
        match self {
            Self::Sessions => "sessions — focus or open in a new pane",
            Self::Projects => "projects — newest sessions",
            Self::Files => "files — insert after @",
            Self::Images => "images — attach and insert after @",
            Self::Grep => "grep — file contents",
            Self::Git => "git — worktree/branch",
            Self::Commands => "commands",
            Self::Models => "model — search and switch",
            Self::PlanModels => "plan model — search and switch",
            Self::Agents => "agents — choose the primary agent",
            Self::Subagents => "subagents — parallel limit",
            Self::SubagentActivity => "subagents — live activity",
            Self::Modes => "mode — choose session execution",
            Self::Timeline => "timeline — user input history",
            Self::Rewind => "rewind — pick a checkpoint",
            Self::Revert => "revert — pick a user message to undo",
            Self::RevertConfirm => "revert — remove this request and roll back its files",
            Self::RewindScope => "rewind — what to restore",
            Self::Skills => "skills — preview and insert @mention",
            Self::Themes => "colorschemes — live preview",
            Self::Mcp => "mcp — servers and tools",
            Self::Todos => "todos — model task list",
            Self::Tasks => "tasks — routed work in this project",
            Self::Plugin => "plugin picker",
            Self::Fork => "fork — pick a user message",
            Self::MessageActions => "message — revert, rewind, fork or copy here",
            Self::Effort => "effort — reasoning level",
            Self::Interrupt => "interrupt — when the agent may interrupt you",
            Self::Editor => "editor — prompt key map",
            Self::Diff => "diff — changed files",
            Self::Coordinators => "coordinators — search a project and open its coordinator",
            Self::GitHelp => "git changes — keys",
        }
    }

    fn hint(self) -> &'static str {
        match self {
            Self::Sessions => "Enter focus or open · Tab marks for multi-open · ↑/↓ or C-j/C-k/C-n/C-p · Esc close",
            Self::Projects => {
                "type to search · Enter pick a session · ↑/↓ or C-j/C-k/C-n/C-p · Esc close"
            }
            Self::Files => "Enter insert · Tab marks for multi-insert · ↑/↓ or C-j/C-k/C-n/C-p · Esc close",
            Self::Images => {
                "type to search · Enter attach and insert @path · Tab marks · ↑/↓ or C-j/C-k/C-n/C-p · Esc close"
            }
            Self::Grep => "type to search · Enter insert @path:line · Tab marks · Esc close",
            Self::Git => "Enter insert · ↑/↓ or C-j/C-k/C-n/C-p · Esc close",
            Self::Commands => "Enter run · ↑/↓ or C-j/C-k/C-n/C-p · Esc close",
            Self::Models => "type to search · Enter switch · Esc close",
            Self::PlanModels => "type to search · Enter switch · Esc close",
            Self::Agents => "Enter select · ↑/↓ or C-j/C-k/C-n/C-p · Esc close",
            Self::Subagents => "Enter apply · ↑/↓ or C-j/C-k/C-n/C-p · Esc close",
            Self::SubagentActivity => {
                "type to search · Enter open child pane · ↑/↓ or C-j/C-k/C-n/C-p · Esc close"
            }
            Self::Modes => "type to search · Enter apply · Esc close",
            Self::Timeline => "type to search · C-j/C-k or C-n/C-p · Enter jump · Esc close",
            Self::Rewind => "type to search · Enter choose checkpoint · Esc close",
            Self::Revert => "type to search · Enter undo this request's files · Esc close",
            Self::RevertConfirm => "Enter confirm · Esc cancel",
            Self::RewindScope => "Enter rewind · ↑/↓ choose scope · Esc close",
            Self::Skills => "Enter insert @name · Tab marks · preview on the right · Esc close",
            Self::Themes => "Enter apply · ↑/↓ live preview · Esc cancel",
            Self::Mcp => "type to search · Space toggle · Enter close · ↑/↓ or C-j/C-k/C-n/C-p select · Esc close",
        Self::Todos => "Enter close · ↑/↓ or C-j/C-k/C-n/C-p select · Esc close",
        Self::Tasks => "Enter close · ↑/↓ or C-j/C-k/C-n/C-p select · Esc close",
        Self::Plugin => "type to search · Enter choose · Esc close",
            Self::Fork => "type to search · Enter fork before it · Esc close",
            Self::MessageActions => "Enter run · ↑/↓ choose an action · Esc close",
            Self::Effort => "Enter apply · ↑/↓ or C-j/C-k/C-n/C-p select · Esc close",
            Self::Interrupt => "Enter apply · ↑/↓ select · Esc close",
            Self::Editor => "Enter apply · ↑/↓ select · Esc close",
            Self::Diff => {
                "type to search · Space picks a hunk · Enter stages the picks (or opens the file) · Esc close"
            }
            Self::Coordinators => {
                "type to search · Enter opens the coordinator · ↑/↓ select · Esc close"
            }
            Self::GitHelp => "type to search a key · Esc close",
        }
    }
}

#[derive(Default)]
struct PickerPreview {
    /// Row value the current text/loading state belongs to.
    key: Option<String>,
    text: Option<String>,
    /// Markdown/math render of `text` or of the selected child agent. Session
    /// and child previews use this so display math and images survive instead
    /// of being flattened into a `Vec<String>`.
    rendered: Option<PreviewRendered>,
    /// Width `rendered` was built for; a pane resize rebuilds it lazily.
    rendered_width: usize,
    error: Option<String>,
    loading: bool,
}

#[derive(Default, Clone)]
struct PreviewRendered {
    lines: Vec<Line<'static>>,
    math: Vec<super::math_image::Placement>,
    /// Approximate plain-text size, used to trim an old activity head.
    bytes: usize,
}

impl PreviewRendered {
    /// Keep only the newest `height` display lines, shifting image anchors.
    fn tail(mut self, height: usize) -> Self {
        let keep = height.max(1);
        if self.lines.len() > keep {
            let cut = self.lines.len() - keep;
            self.lines.drain(..cut);
            self.math.retain(|placement| placement.line >= cut);
            for placement in &mut self.math {
                placement.line -= cut;
            }
        }
        self
    }
}

/// Filtered row indices, recomputed only when the query or the source rows
/// change. Fuzzy matching over a large file list used to run on every frame.
#[derive(Default)]
struct PickerFilterCache {
    kind: Option<PickerKind>,
    query: String,
    items_rev: u64,
    sessions_rev: u64,
    subagents_rev: u64,
    rows: Vec<usize>,
    /// Fuzzy score for each row in `rows`, shown when the query starts with
    /// `#`. Empty for provider-ordered kinds (grep/plugin) that do not run the
    /// client matcher.
    scores: Vec<i32>,
    valid: bool,
}

struct Picker {
    kind: PickerKind,
    query: String,
    selected: usize,
    /// Provider for `PickerKind::Plugin`; `None` for built-in kinds.
    provider: Option<PluginPickerProvider>,
    /// Restrict a session picker to one working directory. Set when `/projects`
    /// drills into a project, so the rows and search stay inside that project.
    scope: Option<std::path::PathBuf>,
    /// Rows for data providers and the command palette. Session kinds read
    /// `App::sessions` directly so live status changes show through.
    items: Vec<PickerItem>,
    /// Bumped on every row replacement so the filter cache can notice it.
    items_rev: u64,
    filter: PickerFilterCache,
    /// First visible row of the list window.
    scroll: usize,
    /// True until the daemon answers a data kind, so the overlay can say
    /// "loading" instead of "no matches".
    loading: bool,
    /// Lazy right-pane content for the selected file/session.
    preview: PickerPreview,
    /// Request queued by the last draw; the event loop sends it after drawing.
    preview_request: Option<(String, Option<String>, String)>,
    /// Row values picked with `Tab`. Multi-select covers files, images,
    /// grep rows, skills and sessions; the diff picker uses `Space` for hunks
    /// and keeps that meaning. Marks live on the row, not the cursor, so they
    /// survive scrolling and filtering.
    marks: Vec<String>,
}

impl Picker {
    fn new(kind: PickerKind) -> Self {
        Self {
            kind,
            query: String::new(),
            selected: 0,
            provider: None,
            scope: None,
            items: Vec::new(),
            items_rev: 0,
            filter: PickerFilterCache::default(),
            scroll: 0,
            loading: false,
            preview: PickerPreview::default(),
            preview_request: None,
            marks: Vec::new(),
        }
    }

    fn set_items(&mut self, items: Vec<PickerItem>) {
        self.items = items;
        self.items_rev = self.items_rev.wrapping_add(1);
    }

    fn clear_items(&mut self) {
        self.set_items(Vec::new());
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AttachSlot {
    Existing(usize),
    New,
}

struct PendingAttach {
    session_id: String,
    slot: AttachSlot,
}

/// A tool call or staged patch the daemon is holding until the user decides.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PendingKind {
    /// A blocking tool call (`exec_command`) waiting in the turn loop.
    Tool,
    /// A staged `apply_patch` proposal; the turn has already continued.
    Patch,
    /// A `request_user_input` question. It needs an option, not a yes/no, so
    /// the inbox opens the owning session to answer it.
    Question,
}

/// Marker appended to cards where the daemon refuses a persistent "Always"
/// (high/critical risk or a forced ask).
const NO_ALWAYS_MARKER: &str = "\nAlways is unavailable for this call";

/// A tool call or staged patch the daemon is holding until the user decides.
#[derive(Clone)]
struct PendingApproval {
    kind: PendingKind,
    approval_id: String,
    /// Tool call that produced this card, used to match `tool.completed`.
    call_id: String,
    tool: String,
    summary: String,
    diff: Option<String>,
    /// Workspace-relative target path, when the tool has one.
    path: Option<String>,
    /// Per-hunk preview for file-writing tools.
    hunks: Vec<HunkInfo>,
    /// Whether each hunk is selected; parallel to `hunks`.
    selected: Vec<bool>,
    /// Highlighted row in the action list.
    cursor: usize,
    /// Errors the pending write would introduce, from the language server.
    /// Empty when no server handled the file or the patch added no error.
    diagnostics: Vec<eix_core::LspDiagnosticInfo>,
}

/// A retry the daemon is waiting out, drawn at the bottom of its pane.
///
/// This is deliberately not an event: the log stays a record of what the model
/// said, and a backoff is transport noise. It is not a card either — nobody has
/// to confirm it — but the user does need to know why nothing is happening and
/// how long the wait is.
#[derive(Debug, Clone)]
pub(super) struct RetryBanner {
    /// `transient`, `rate_limited`, `quota`, `auth`, `context_length`, ...
    pub kind: String,
    /// Attempt that just failed, one-based.
    pub attempt: u32,
    /// Zero during the extended recovery phase, which has no fixed denominator.
    pub max_attempts: u32,
    /// Full backoff the daemon asked for, for the progress bar and the count.
    pub delay: Duration,
    /// When the next attempt starts.
    pub resume_at: Instant,
    /// Why the last attempt failed, already redacted by the daemon.
    pub reason: String,
}

impl RetryBanner {
    /// Seconds left before the next attempt. Never negative, so a late tick
    /// reads `0.0s` instead of wrapping.
    pub(super) fn remaining(&self) -> f32 {
        self.resume_at
            .saturating_duration_since(Instant::now())
            .as_secs_f32()
    }

    /// Share of the wait already served, for the progress bar. Zero when the
    /// daemon asked for no delay, so the bar reads as "starting now".
    pub(super) fn progress(&self) -> f32 {
        if self.delay.is_zero() {
            return 1.0;
        }
        (1.0 - self.remaining() / self.delay.as_secs_f32()).clamp(0.0, 1.0)
    }
}

/// A row in the approval card's action list. The first action is the
/// recommendation and Enter picks it without moving the cursor.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ApprovalAction {
    Approve,
    Always,
    Deny,
    Reason,
    Review,
    Open,
    Edit,
}

impl PendingApproval {
    fn actions(&self) -> Vec<ApprovalAction> {
        let mut actions = vec![ApprovalAction::Approve];
        if !self.summary.starts_with("[HIGH]")
            && !self.summary.starts_with("[CRITICAL]")
            && !self.summary.contains(NO_ALWAYS_MARKER)
        {
            actions.push(ApprovalAction::Always);
        }
        if self.diff.as_deref().is_some_and(|diff| !diff.is_empty()) {
            actions.push(ApprovalAction::Review);
        }
        if self.path.is_some() {
            actions.push(ApprovalAction::Open);
        }
        if self.kind == PendingKind::Patch {
            actions.push(ApprovalAction::Edit);
        }
        actions.push(ApprovalAction::Deny);
        actions.push(ApprovalAction::Reason);
        actions
    }

    fn action_label(&self, action: ApprovalAction) -> String {
        let patch = self.kind == PendingKind::Patch;
        match action {
            ApprovalAction::Approve if patch => "Apply change".to_string(),
            ApprovalAction::Approve => "Approve".to_string(),
            ApprovalAction::Always if patch => "Apply and always allow".to_string(),
            ApprovalAction::Always => "Always allow".to_string(),
            ApprovalAction::Deny if patch => "Reject".to_string(),
            ApprovalAction::Deny => "Deny".to_string(),
            ApprovalAction::Reason if patch => "Reject with reason…".to_string(),
            ApprovalAction::Reason => "Deny with reason…".to_string(),
            ApprovalAction::Review if self.hunks.is_empty() => "Review diff".to_string(),
            ApprovalAction::Review => "Review hunks".to_string(),
            ApprovalAction::Open => "Open file".to_string(),
            ApprovalAction::Edit => "Edit staged content".to_string(),
        }
    }
}

/// One `request_user_input` request waiting for answers. Each question is a
/// tab; the automatic "Other" row at the end of every option list opens a
/// free-form editor.
#[derive(Clone)]
struct PendingInput {
    input_id: String,
    /// Tool call that produced the questions, used to match `tool.completed`.
    call_id: String,
    questions: Vec<InputQuestion>,
    /// Visible question tab.
    tab: usize,
    /// Highlighted row per question, including the trailing "Other" row.
    cursors: Vec<usize>,
    /// Free-form text per question.
    other: Vec<String>,
    /// Committed answer per question (`None` until answered).
    answers: Vec<Option<String>>,
    /// Set while the "Other" row is being edited.
    editing: bool,
}

/// One recent step in a worker's live activity.
#[derive(Debug, Clone)]
struct WorkerStep {
    /// The call this step tracked, so a late result can match it.
    call_id: String,
    /// One-line tool summary, already rendered for humans.
    summary: String,
    started: Instant,
    /// `None` while the call runs, `Some(ok)` once its result arrived.
    done: Option<bool>,
}

/// The live view of one worker, as the coordinator's tile shows it.
///
/// A worker with no pane still streams its turn, so the strip keeps the last
/// few steps and the tail of its reasoning. Both are bounded: a long turn must
/// not grow this map without limit just because the tile shows one line.
#[derive(Debug, Clone, Default)]
struct WorkerActivity {
    /// Recent steps, oldest first.
    steps: VecDeque<WorkerStep>,
    /// Tail of the reasoning stream, shown while no call is running.
    thinking: String,
}

/// Steps kept per worker. The tile shows the last two calls, so a couple of
/// older ones stay for the moment a running call's result arrives late.
const WORKER_ACTIVITY_STEPS: usize = 6;

/// Characters of reasoning kept per worker. The tile renders one line, and the
/// full text remains in the worker's own transcript.
const WORKER_THINKING_TAIL: usize = 480;

impl WorkerActivity {
    /// Record a tool call that just started. Reasoning before a call is done:
    /// the call is now the step the worker is on.
    fn start_call(&mut self, call_id: String, summary: String) {
        self.thinking.clear();
        self.steps.push_back(WorkerStep {
            call_id,
            summary,
            started: Instant::now(),
            done: None,
        });
        while self.steps.len() > WORKER_ACTIVITY_STEPS {
            self.steps.pop_front();
        }
    }

    /// Mark the matching call finished. A late result from an older parallel
    /// call must not close the step now running.
    fn finish_call(&mut self, call_id: &str, ok: bool) {
        if let Some(step) = self
            .steps
            .iter_mut()
            .rev()
            .find(|step| step.call_id == call_id && step.done.is_none())
        {
            step.done = Some(ok);
        }
    }

    /// Append streaming reasoning, keeping only the tail the tile can use.
    fn push_thinking(&mut self, delta: &str) {
        self.thinking.push_str(delta);
        if self.thinking.len() > WORKER_THINKING_TAIL {
            let mut cut = self.thinking.len() - WORKER_THINKING_TAIL;
            while cut < self.thinking.len() && !self.thinking.is_char_boundary(cut) {
                cut += 1;
            }
            self.thinking.drain(..cut);
        }
    }

    /// The tile's activity rows, newest last.
    ///
    /// The newest call is the current step; a finished one keeps its status.
    /// Reasoning is shown only when nothing is running, because a call is the
    /// more useful answer to "what is it doing now".
    fn lines(&self) -> Vec<String> {
        let mut lines = Vec::new();
        let start = self.steps.len().saturating_sub(2);
        for step in self.steps.iter().skip(start) {
            let status = match step.done {
                None => format!(" · {}", short_elapsed(step.started.elapsed().as_secs())),
                Some(true) => " · done".to_string(),
                Some(false) => " · failed".to_string(),
            };
            lines.push(format!("{}{status}", step.summary));
        }
        if lines.len() < 3 && !self.thinking.trim().is_empty() {
            let text = self
                .thinking
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            lines.push(format!("thinking: {text}"));
        }
        lines.truncate(3);
        lines
    }
}

impl PendingInput {
    fn new(input_id: String, call_id: String, questions: Vec<InputQuestion>) -> Self {
        let count = questions.len();
        Self {
            input_id,
            call_id,
            questions,
            tab: 0,
            cursors: vec![0; count],
            other: vec![String::new(); count],
            answers: vec![None; count],
            editing: false,
        }
    }

    fn row_count(&self, tab: usize) -> usize {
        self.questions
            .get(tab)
            .map(|question| question.options.len() + 1)
            .unwrap_or(0)
    }

    fn is_other(&self, tab: usize) -> bool {
        let question = self.questions.get(tab);
        question.is_some_and(|question| self.cursors[tab] >= question.options.len())
    }

    fn all_answered(&self) -> bool {
        self.answers.iter().all(Option::is_some)
    }

    /// Advance to the next unanswered tab. Returns false when every question
    /// already has an answer.
    fn next_unanswered(&mut self) -> bool {
        let count = self.questions.len();
        for offset in 1..=count {
            let tab = (self.tab + offset) % count;
            if self.answers[tab].is_none() {
                self.tab = tab;
                self.editing = false;
                return true;
            }
        }
        false
    }

    /// Answers keyed by question id, in the shape `input.respond` expects.
    fn answer_map(&self) -> std::collections::BTreeMap<String, Vec<String>> {
        self.questions
            .iter()
            .zip(&self.answers)
            .filter_map(|(question, answer)| {
                answer
                    .as_ref()
                    .map(|answer| (question.id.clone(), vec![answer.clone()]))
            })
            .collect()
    }
}

/// Inline reason for denying an approval (`r` on the card). The buffer is the
/// same one the `:` command line uses, so editing (including CJK) stays
/// cursor-correct.
struct ReasonPrompt {
    session_id: String,
    input: CmdLine,
}

/// Vim-style `:` command line. The cursor is a character index so editing
/// stays correct for CJK and other multibyte text.
struct CmdLine {
    /// Prompt character: `:` normally, or the normal-mode search key (`/`,
    /// `?`, `#`) that opened this command line.
    prompt: char,
    text: String,
    cursor: usize,
}

impl CmdLine {
    fn new(prompt: char) -> Self {
        Self {
            prompt,
            text: String::new(),
            cursor: 0,
        }
    }

    fn cursor_byte(&self) -> usize {
        self.text
            .char_indices()
            .nth(self.cursor)
            .map(|(index, _)| index)
            .unwrap_or(self.text.len())
    }

    fn insert_char(&mut self, ch: char) {
        let index = self.cursor_byte();
        self.text.insert(index, ch);
        self.cursor += 1;
    }

    fn insert_str(&mut self, text: &str) {
        let text: String = text
            .chars()
            .map(|ch| if ch.is_control() { ' ' } else { ch })
            .collect();
        if text.is_empty() {
            return;
        }
        let index = self.cursor_byte();
        self.text.insert_str(index, &text);
        self.cursor += text.chars().count();
    }

    fn set_text(&mut self, text: String) {
        self.cursor = text.chars().count();
        self.text = text;
    }

    fn backspace(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let end = self.cursor_byte();
        let start = self.text[..end]
            .char_indices()
            .next_back()
            .map(|(index, _)| index)
            .unwrap_or(0);
        self.text.replace_range(start..end, "");
        self.cursor -= 1;
    }

    fn delete(&mut self) {
        let start = self.cursor_byte();
        let Some(ch) = self.text[start..].chars().next() else {
            return;
        };
        self.text.replace_range(start..start + ch.len_utf8(), "");
    }

    fn left(&mut self) {
        self.cursor = self.cursor.saturating_sub(1);
    }

    fn right(&mut self) {
        self.cursor = (self.cursor + 1).min(self.text.chars().count());
    }

    fn home(&mut self) {
        self.cursor = 0;
    }

    fn end(&mut self) {
        self.cursor = self.text.chars().count();
    }

    fn kill_to_start(&mut self) {
        let end = self.cursor_byte();
        self.text.replace_range(..end, "");
        self.cursor = 0;
    }

    fn kill_to_end(&mut self) {
        let start = self.cursor_byte();
        self.text.truncate(start);
    }

    fn kill_word(&mut self) {
        let end = self.cursor_byte();
        let mut start = end;
        let before = &self.text[..end];
        for (index, ch) in before.char_indices().rev() {
            if ch.is_whitespace() {
                start = index;
            } else {
                break;
            }
        }
        let trimmed = &self.text[..start];
        for (index, ch) in trimmed.char_indices().rev() {
            if ch.is_whitespace() {
                break;
            }
            start = index;
        }
        self.text.replace_range(start..end, "");
        self.cursor = self.text[..start].chars().count();
    }
}

/// A `/btw` side question: answered with a throwaway context so the main
/// conversation and its ledger stay untouched.
struct BtwView {
    session_id: String,
    btw_id: String,
    question: String,
    text: String,
    error: Option<String>,
    done: bool,
    scroll: usize,
}

/// A read-only side view of another session, usually a running sub-agent. It
/// renders a snapshot of the child's event log in a floating box so the user
/// can watch it without opening a pane or leaving the current prompt.
struct SideView {
    session_id: String,
    title: String,
    events: Vec<SessionEvent>,
    has_more: bool,
    loading: bool,
    scroll: usize,
}

/// Cross-session list of pending approvals, opened with `Space a`.
struct InboxView {
    items: Vec<InboxItem>,
    cursor: usize,
    /// True until the daemon's project-wide list lands; the cached rows stay
    /// visible meanwhile so opening the popup is never a blank frame.
    loading: bool,
}

struct InboxItem {
    session_id: String,
    session_name: String,
    /// Id to answer with: `approval_id` for a tool or patch card, `input_id`
    /// for a question.
    card_id: String,
    /// Selectable answers of a question card, in the model's preferred order.
    /// Empty for cards answered with yes/no.
    options: Vec<String>,
    tool: String,
    summary: String,
    kind: PendingKind,
}

/// Parsed diff rows for the newest approval render. Parsing a large unified
/// diff allocates a row per line, so keep it until the approval changes.
struct DiffRowsCache {
    rev: u64,
    session: String,
    rows: Vec<DiffRow>,
}

/// Rendered side-by-side body for the approval card.
struct CardDiffCache {
    rev: u64,
    session: String,
    width: usize,
    theme: Theme,
    shown: usize,
    lines: Vec<Line<'static>>,
}

/// Rendered interactive diff for the full-screen review. Scrolling does not
/// invalidate it; only the hunk cursor, selection or width do.
struct DiffBodyCache {
    rev: u64,
    session: String,
    width: usize,
    theme: Theme,
    interactive: bool,
    selected: Vec<bool>,
    cursor: usize,
    lines: Vec<Line<'static>>,
}

/// Full-screen review of an approval's diff, opened with `d`.
struct DiffView {
    session_id: String,
    scroll: usize,
    /// Hunk under the selection cursor.
    cursor: usize,
    /// Last rendered body width. Zero until the first frame.
    width: usize,
}

/// Read-only scrollable text overlay used by `/diff`, `/doctor` and the
/// schedule listing.
struct TextView {
    title: String,
    lines: Vec<String>,
    /// Lines scrolled from the top. `usize::MAX` means "stay at the end";
    /// drawing clamps it to the last page.
    scroll: usize,
    /// Structured diagnostics, when this is the `/doctor` overlay. The plain
    /// `lines` stay authoritative for scrolling; drawing swaps in styled rows.
    doctor: Option<crate::tui::doctor::DoctorReport>,
    /// Syntax-highlighted rows, when this is a diff. `lines` stay authoritative
    /// for scrolling and only the visible page is copied out of `rows`.
    diff: Option<DiffBody>,
}

/// A transcript image opened for closer viewing.
///
/// Only the state lives here: the drawing slice reads it, and this slice owns
/// the keys that close it.
pub(super) struct ImageView {
    pub session_id: String,
    pub source: math_image::ImageSource,
    pub label: String,
    /// Dialog rectangle from the last draw, so a click outside can close it.
    pub rect: Rect,
    /// Magnified render for the dialog's inner box, computed once on open.
    pub magnified: Option<math_image::MathImage>,
    /// Whether the one-shot magnified render has been attempted.
    pub rendered: bool,
}

/// State behind the `/stats` sidebar. It is not modal by design: the charts sit
/// beside the panes, no key is intercepted while they are open, and the numbers
/// track whichever pane has focus.
struct StatsSidebar {
    /// Session the numbers belong to. A different focused pane switches this.
    session_id: String,
    /// Ledger the daemon last reported. `None` until the first reply, so the
    /// sidebar can open instantly and fill in.
    info: Option<eix_core::ContextLedgerResult>,
    /// Charts rebuilt whenever `rev` or `info` changes.
    data: insights::Data,
    /// `SessionView::events_rev` the charts were built from. Rebuilding walks
    /// every event, so it only runs when the transcript actually changed.
    rev: u64,
    /// When the ledger was last asked for. `None` means "ask on the next
    /// tick", which is what opening the sidebar and switching panes need.
    requested: Option<Instant>,
}

impl StatsSidebar {
    fn new(session_id: String) -> Self {
        Self {
            session_id,
            info: None,
            data: insights::Data::default(),
            rev: u64::MAX,
            requested: None,
        }
    }
}

/// A highlighted diff, plus the palette it was built with. Highlighting costs a
/// syntect parse per line, so it runs once per open (and once per palette
/// change) instead of once per frame.
struct DiffBody {
    /// Palette the rows were built with; `None` before the first draw.
    theme: Option<Theme>,
    /// File the whole body belongs to, used when the text is one untracked
    /// file's contents rather than a patch with its own headers.
    path_hint: Option<String>,
    rows: Vec<Line<'static>>,
}

impl TextView {
    fn new(title: impl Into<String>, text: &str) -> Self {
        let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
        if lines.is_empty() {
            lines.push(String::new());
        }
        Self {
            title: title.into(),
            lines,
            scroll: 0,
            doctor: None,
            diff: None,
        }
    }

    /// Highlight this view as a unified diff. `path_hint` names the file when
    /// the text carries no `---`/`+++` headers of its own.
    fn with_diff(mut self, path_hint: Option<String>) -> Self {
        self.diff = Some(DiffBody {
            theme: None,
            path_hint,
            rows: Vec::new(),
        });
        self
    }

    /// Highlighted rows for `theme`, rebuilt only when the palette moved.
    fn highlighted(&mut self, theme: Theme, base: Color) -> &[Line<'static>] {
        let Some(diff) = self.diff.as_mut() else {
            return &[];
        };
        if diff.theme != Some(theme) {
            diff.theme = Some(theme);
            diff.rows = crate::tui::diff::highlight_diff(
                &self.lines,
                diff.path_hint.as_deref(),
                theme,
                base,
            );
        }
        &diff.rows
    }
}

/// Full-screen background process list, opened with `P` from the transcript.
struct ProcessView {
    session_id: String,
    processes: Vec<ProcessInfo>,
    cursor: usize,
    /// Tail of the selected process.
    tail: String,
    /// Process the tail belongs to, so late chunks can be filtered.
    tail_id: Option<String>,
    /// Lines scrolled up from the end (0 follows the output).
    scroll: usize,
}

/// Live tail kept in the view; older bytes are dropped.
const PROCESS_TAIL_BYTES: usize = 128 * 1024;

impl ProcessView {
    fn new(session_id: String) -> Self {
        Self {
            session_id,
            processes: Vec::new(),
            cursor: 0,
            tail: String::new(),
            tail_id: None,
            scroll: 0,
        }
    }

    fn selected(&self) -> Option<&ProcessInfo> {
        self.processes.get(self.cursor)
    }

    /// Replace the list, keeping the cursor on the same process.
    fn set_list(&mut self, list: ProcessList) {
        let selected = self.selected().map(|process| process.id.clone());
        self.processes = list.processes;
        if let Some(id) = selected {
            if let Some(index) = self.processes.iter().position(|process| process.id == id) {
                self.cursor = index;
            }
        }
        self.cursor = self.cursor.min(self.processes.len().saturating_sub(1));
        if self.processes.is_empty() {
            self.tail.clear();
            self.tail_id = None;
            self.scroll = 0;
        }
    }

    fn set_tail(&mut self, output: ProcessOutput) {
        self.tail = output.text;
        self.tail_id = Some(output.process_id);
        self.scroll = 0;
    }

    /// Append a live chunk when it belongs to the shown process.
    fn append(&mut self, process_id: &str, chunk: &str) {
        if self.tail_id.as_deref() != Some(process_id) {
            return;
        }
        self.tail.push_str(chunk);
        if self.tail.len() > PROCESS_TAIL_BYTES {
            let mut cut = self.tail.len() - PROCESS_TAIL_BYTES;
            while !self.tail.is_char_boundary(cut) {
                cut += 1;
            }
            self.tail = self.tail.split_off(cut);
        }
    }

    /// Reflect a `process.exited` notification in the list.
    fn mark_exited(&mut self, process_id: &str, status: ProcessStatus, exit_code: Option<i32>) {
        if let Some(process) = self
            .processes
            .iter_mut()
            .find(|process| process.id == process_id)
        {
            process.status = status;
            process.exit_code = exit_code;
        }
    }
}

/// Vim-style search inside the focused session's rendered transcript.
#[derive(Clone, Debug)]
struct TranscriptSearch {
    session_id: String,
    query: String,
    /// Absolute rendered-line indices.
    matches: Vec<usize>,
    /// Index into `matches`.
    current: usize,
    /// Search direction; used only for status text.
    forward: bool,
}

/// How many distinct queries one pane remembers. A user cycles between a
/// handful of searches; past that the oldest entry is evicted.
const SEARCH_CACHE_QUERIES: usize = 8;

/// One cached query: the hit positions for a session, query and text revision.
struct SearchEntry {
    session_id: String,
    query: String,
    rev: u64,
    hits: Rc<Vec<usize>>,
}

/// Bounded per-query search cache.
///
/// `/`, `n` and `N` used to lower-case and scan the whole transcript every
/// time. The key carries the session, the query and `text_lines_rev`, so a hit
/// can never outlive the text it was computed from. The lower-cased copy is
/// held once per `(session, rev)` and replaced when the text changes, so it
/// does not accumulate a copy per query.
#[derive(Default)]
struct SearchCache {
    /// `(session, rev)` the lower-cased lines below belong to.
    lowered_key: Option<(String, u64)>,
    lowered: Option<Rc<Vec<String>>>,
    entries: VecDeque<SearchEntry>,
}

impl SearchCache {
    /// Hits for `query`, or `None` when they still have to be computed.
    fn lookup(&mut self, session_id: &str, query: &str, rev: u64) -> Option<Rc<Vec<usize>>> {
        let index = self.entries.iter().position(|entry| {
            entry.session_id == session_id && entry.query == query && entry.rev == rev
        })?;
        let entry = self.entries.remove(index).expect("position just found");
        let hits = Rc::clone(&entry.hits);
        self.entries.push_back(entry);
        Some(hits)
    }

    /// Compute and store the hits for `query`, evicting the oldest entry.
    fn store(
        &mut self,
        session_id: &str,
        query: &str,
        rev: u64,
        lines: &[String],
    ) -> Rc<Vec<usize>> {
        let lowered = match &self.lowered_key {
            Some((session, cached_rev)) if session == session_id && *cached_rev == rev => {
                Rc::clone(self.lowered.as_ref().expect("key set with the lines"))
            }
            _ => {
                let lowered = Rc::new(lines.iter().map(|line| line.to_lowercase()).collect());
                self.lowered_key = Some((session_id.to_string(), rev));
                self.lowered = Some(Rc::clone(&lowered));
                lowered
            }
        };
        let hits = Rc::new(
            lowered
                .iter()
                .enumerate()
                .filter_map(|(line, text)| text.contains(query).then_some(line))
                .collect(),
        );
        self.entries.push_back(SearchEntry {
            session_id: session_id.to_string(),
            query: query.to_string(),
            rev,
            hits: Rc::clone(&hits),
        });
        while self.entries.len() > SEARCH_CACHE_QUERIES {
            self.entries.pop_front();
        }
        hits
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }
}

/// Horizontal layout keeps the first pane plus this many following panes visible.
const HORIZONTAL_TAIL_PANES: usize = 4;

/// How open sessions are arranged in the body.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PaneLayout {
    /// One column of panes; the first pane gets most of the height and the
    /// following panes compact when the terminal is short.
    Horizontal,
    /// A session tab bar with only the active session below it.
    Tabby,
    /// A spiral tiling that gives the active pane the most space.
    Fibonacci,
    /// The other fibonacci tiling: every pane takes the top-left half of the
    /// remaining rectangle, so panes step diagonally toward the bottom-right.
    FibonacciDiagonal,
    /// void's `layout_grid`: a centered grid with ceil(sqrt(n)) columns and
    /// the last row's panes centred under it.
    Grid,
    /// A master pane on top and the remaining panes stacked as rows below it.
    StackHori,
    /// A master pane on top and the remaining panes side by side below it.
    StackVert,
    /// A master pane across the bottom and the remaining panes side by side
    /// above it. The master is still pane 1; only its edge is flipped.
    Buttom,
    /// dwm's `layout_hacker`: equally sized cards cascading from the top-left,
    /// with the focused card on top.
    Hacker,
    /// All panes in one row of columns; each column fills the height and the
    /// widths shrink geometrically from left to right (2:1, 4:2:1, ...).
    Columns,
}

impl PaneLayout {
    fn label(self) -> &'static str {
        match self {
            Self::Horizontal => "horizontal",
            Self::Tabby => "tabby",
            Self::Fibonacci => "fibonacci",
            Self::FibonacciDiagonal => "fibonacci-diagonal",
            Self::Grid => "grid",
            Self::StackHori => "stack-hori",
            Self::StackVert => "stack-vert",
            Self::Buttom => "buttom",
            Self::Hacker => "hacker",
            Self::Columns => "columns",
        }
    }

    /// Parse a `[layout] enabled` entry. `_` is accepted in place of `-` so
    /// the void-style names work unchanged.
    fn from_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().replace('_', "-").as_str() {
            "horizontal" => Some(Self::Horizontal),
            "tabby" => Some(Self::Tabby),
            "fibonacci" => Some(Self::Fibonacci),
            "fibonacci-diagonal" | "fibonacci-dwindle" | "dwindle" => Some(Self::FibonacciDiagonal),
            "grid" => Some(Self::Grid),
            "stack-hori" | "stack-horizontal" => Some(Self::StackHori),
            "stack-vert" | "stack-vertical" => Some(Self::StackVert),
            "buttom" | "main-bottom" | "bottom-master" => Some(Self::Buttom),
            "hacker" => Some(Self::Hacker),
            "columns" | "column" | "columns-only" | "col" => Some(Self::Columns),
            _ => None,
        }
    }

    /// Cycle order used when `[layout] enabled` is absent, and the startup
    /// default (`[0]`). The master-below stack comes first so a fresh launch
    /// opens on it; the rest keep their previous relative order.
    fn default_order() -> Vec<Self> {
        vec![
            Self::Buttom,
            Self::Fibonacci,
            Self::FibonacciDiagonal,
            Self::Grid,
            Self::StackHori,
            Self::StackVert,
            Self::Hacker,
            Self::Tabby,
            Self::Horizontal,
            Self::Columns,
        ]
    }

    fn workspace_layout(self) -> WorkspaceLayout {
        match self {
            Self::Horizontal => WorkspaceLayout::Horizontal,
            Self::Tabby => WorkspaceLayout::Tabby,
            Self::Fibonacci => WorkspaceLayout::Fibonacci,
            Self::FibonacciDiagonal => WorkspaceLayout::FibonacciDiagonal,
            Self::Grid => WorkspaceLayout::Grid,
            Self::StackHori => WorkspaceLayout::StackHori,
            Self::StackVert => WorkspaceLayout::StackVert,
            Self::Buttom => WorkspaceLayout::Buttom,
            Self::Hacker => WorkspaceLayout::Hacker,
            Self::Columns => WorkspaceLayout::Columns,
        }
    }

    fn from_workspace_layout(layout: WorkspaceLayout) -> Self {
        match layout {
            WorkspaceLayout::Horizontal => Self::Horizontal,
            WorkspaceLayout::Tabby => Self::Tabby,
            WorkspaceLayout::Fibonacci => Self::Fibonacci,
            WorkspaceLayout::FibonacciDiagonal => Self::FibonacciDiagonal,
            WorkspaceLayout::Grid => Self::Grid,
            WorkspaceLayout::StackHori => Self::StackHori,
            WorkspaceLayout::StackVert => Self::StackVert,
            WorkspaceLayout::Buttom => Self::Buttom,
            WorkspaceLayout::Hacker => Self::Hacker,
            WorkspaceLayout::Columns => Self::Columns,
        }
    }
}

pub struct App {
    pub should_quit: bool,
    pub exit_message: Option<String>,
    hello: Option<HelloResult>,
    /// Runtime `spawn_agent` concurrency cap reported by the daemon.
    subagent_concurrency: usize,
    /// Latest `model.list` catalog, kept for the prompt header's model,
    /// provider and variant labels.
    models: Vec<ModelInfo>,
    /// Providers whose catalog fetch failed, as last reported. `/model` shows
    /// them as rows so every reason is readable, never just the first.
    model_warnings: Vec<String>,
    /// Latest `mcp.list` rows, used by the MCP picker's Space toggle.
    mcp_servers: Vec<eix_core::McpServerInfo>,
    /// Optimistic enable/disable targets waiting for the debounce window to
    /// close: server name -> (target enabled, when pressed).
    mcp_pending: HashMap<String, (bool, Instant)>,
    /// The last enabled state the daemon confirmed for each MCP server; used
    /// to roll a failed optimistic toggle back.
    mcp_confirmed: HashMap<String, bool>,
    /// Servers optimistically enabled whose connection and tool count the
    /// daemon has not confirmed yet. Their picker row says `connect` instead
    /// of a stale `0 tool(s)` until the next `mcp.list` carries real numbers.
    mcp_connecting: HashSet<String>,
    sessions: Vec<Session>,
    /// Projects reported by the daemon. Empty when the daemon predates
    /// projects, in which case `/projects` falls back to grouping by cwd.
    projects: Vec<eix_core::Project>,
    /// Per-project workload from the same `session.list` answer, so a
    /// `/projects` row can say what is running without another request.
    project_counts: Vec<eix_core::ProjectCounts>,
    /// Boards fetched by `task.list`, keyed by project id. The coordinator
    /// picker previews several projects at once, so this cache is the one
    /// place its preview reads task state from.
    project_boards: HashMap<String, eix_core::TaskList>,
    selected: usize,
    /// Open panes in a stable order. Focus moves to the previous/next pane or
    /// jumps directly to a session, but sessions never change panes on their
    /// own.
    views: Vec<SessionView>,
    /// Index into `views` of the focused pane.
    focused: usize,
    /// Session pane arrangement. Session order is always `views` order.
    layout: PaneLayout,
    /// Enabled layouts in `Space l` cycle order. Always non-empty; when
    /// `[layout] enabled` is absent this is `PaneLayout::default_order()`.
    layout_order: Vec<PaneLayout>,
    /// A saved layout has been applied (or the user switched one by hand).
    /// Until then the startup default is the first enabled layout.
    layout_restored: bool,
    pending_attach: Option<PendingAttach>,
    initial_session: Option<String>,
    /// Directory the client was launched from. Used to pick the workspace's
    /// coordinator when there is no saved layout; `None` falls back to the
    /// process cwd.
    launch_cwd: Option<PathBuf>,
    /// Coordinator resolved for the launch directory by `project.open` before
    /// the first session list arrives. The first list opens this one (unless
    /// a saved layout wins), even when the directory is a repository subdir
    /// or linked worktree whose path does not equal the project root.
    startup_coordinator: Option<String>,
    /// A `project.open` request is part of startup and its answer must wait
    /// for the first session list instead of opening a pane immediately.
    startup_coordinator_pending: bool,
    /// Session ids to re-open as panes after the first session list arrives.
    restore_sessions: Vec<String>,
    /// Restore ids still waiting for the previous attach to finish.
    restore_queue: Vec<String>,
    /// Sessions picked together and still waiting for a free attach slot.
    attach_queue: Vec<String>,
    /// Pane to focus after all restored panes have attached.
    restore_focused: Option<String>,
    /// Set when `:q` / `:qa` intentionally closes the client's panes.
    clear_active_on_quit: bool,
    initialized: bool,
    creating: bool,
    submitting: bool,
    pending_prompt: Option<String>,
    input: Editor,
    focus: Focus,
    picker: Option<Picker>,
    /// A live picker query changed and should be sent on the next tick.
    picker_query_due: bool,
    help: bool,
    /// Restrict the help overlay to one `HELP_SECTIONS` title.
    help_scope: Option<&'static str>,
    /// Interactive filter for the help overlay.
    help_query: String,
    /// Selected row in the filtered help list.
    help_selected: usize,
    /// Checkpoint chosen in the `/rewind` picker, waiting for a scope choice.
    pending_rewind: Option<u64>,
    /// User message whose bubble was clicked, waiting for an action choice.
    pending_message_seq: Option<u64>,
    /// Sessions created by this client during this run. On quit, unused ones
    /// are deleted so opening a pane without typing does not pollute history.
    created_sessions: HashSet<String>,
    /// Images attached with `/image`, sent with the next prompt.
    pending_images: Vec<String>,
    /// Where pasted clipboard images are written: the daemon's spill directory,
    /// which its path guard already accepts.
    pasted_dir: PathBuf,
    /// Images belonging to an in-flight prompt, restored if submit fails.
    inflight_images: Vec<String>,
    /// `<Space>` was pressed in the transcript; the next key is a leader action.
    pending_leader: bool,
    /// Status text replaced by the leader hint, restored on the next key.
    leader_status_backup: Option<String>,
    /// Text selected with the mouse, waiting for the event loop to copy it to
    /// the system clipboard.
    pending_clipboard: Option<String>,
    /// Top-right notifications, oldest first. The newest record is drawn on
    /// the top row; each one expires independently.
    toasts: Vec<Toast>,
    /// Status text last observed, so repeated assignments do not retrigger the
    /// warning check even though most call sites write `status` directly.
    last_seen_status: String,
    /// Older-history request picked up by the event loop after drawing.
    pending_history: Option<(String, u64)>,
    /// Pane rectangles from the last draw, used to pick a focus direction.
    pane_areas: Vec<Rect>,
    /// Visible coordinator worker tiles from the last draw, as `(rect, session
    /// id)`. A click on one opens that worker's session in a new pane.
    worker_tile_areas: Vec<(Rect, String)>,
    /// Worker-strip rectangles from the last draw, keyed by coordinator session.
    /// The wheel slides the row horizontally when it cannot show every worker.
    worker_strip_areas: Vec<(Rect, String)>,
    /// Horizontal offset of each coordinator's worker strip. Nonzero only when
    /// the workers do not fit the pane width.
    worker_strip_scroll: HashMap<String, usize>,
    /// Worker tile under the cursor, so it can draw a hover border.
    worker_tile_hover: Option<String>,
    /// Live activity for every worker, keyed by session id. Fed from the
    /// daemon's broadcast events even when the worker has no pane open.
    worker_activity: HashMap<String, WorkerActivity>,
    /// Tab-strip hit boxes from the last draw, keyed by view index.
    tab_areas: Vec<(Rect, usize)>,
    /// Visible picker rows from the last draw, as `(rect, filtered index)`.
    /// Mouse clicks resolve against these while a picker is open.
    picker_row_areas: Vec<(Rect, usize)>,
    /// Optional git changes panel beside the panes.
    git_changes: git_changes::GitChanges,
    /// In-flight background `git status` for the git changes window.
    git_changes_scan: Option<git_changes::Scan>,
    /// When the changes were scanned, so `tick` can refresh them on a timer.
    git_changes_scanned_at: Option<Instant>,
    /// Latest integration state keyed by session id, fed by daemon events.
    integrations: HashMap<String, IntegrationState>,
    /// Tool calls waiting on a decision, keyed by session id.
    approvals: HashMap<String, PendingApproval>,
    /// Bumped whenever the pending approval set is replaced.
    approval_rev: u64,
    /// Rows/body caches shared by the card and the full-screen diff review.
    diff_rows: Option<DiffRowsCache>,
    card_diff: Option<CardDiffCache>,
    diff_body: Option<DiffBodyCache>,
    /// `ask_user` questions waiting on an answer, keyed by session id.
    inputs: HashMap<String, PendingInput>,
    /// Persistent goal per session, as the daemon last reported it. Kept here
    /// so the statusline can show the focused session's goal without a poll.
    goals: HashMap<String, eix_core::Goal>,
    /// Full-screen diff review, when open.
    diff_view: Option<DiffView>,
    /// Read-only text overlay (`/diff`, `/doctor`, `/schedule` listing).
    text_view: Option<TextView>,
    /// Transcript image opened for closer viewing, when open.
    image_view: Option<ImageView>,
    /// `/stats` charts. Deliberately not a `TextView`: the sidebar takes no
    /// keys, follows the focused pane and repolls while it is open.
    stats_sidebar: Option<StatsSidebar>,
    /// Full-screen background process list, when open.
    process_view: Option<ProcessView>,
    /// Vim-style `/` / `?` search within the focused transcript.
    transcript_search: Option<TranscriptSearch>,
    /// A retry the daemon is waiting out, drawn at the foot of its pane. Keyed
    /// by session so a background pane keeps its own wait; it is UI state, not
    /// an event, so nothing here reaches the transcript or the log.
    retries: HashMap<String, RetryBanner>,
    /// `turn.metrics` notifications waiting for their `turn.completed`, keyed
    /// by turn id so concurrent sessions do not overwrite each other.
    turn_metrics: HashMap<String, TurnMetrics>,
    status: String,
    /// True while the controller reports a request waiting past
    /// `RPC_SLOW_AFTER`; the status bar middle shows `waiting for daemon…`.
    rpc_slow: bool,
    /// `/voice` state: `Some(level)` while the microphone is being read.
    voice: Option<f32>,
    /// Utterances this prompt is waiting on: `asr.finish` is acknowledged at
    /// once and the transcript lands later, so the insert path has to outlive
    /// the microphone. Matching on the id also keeps another client's
    /// dictation out, because the daemon broadcasts `asr.final` to everyone.
    voice_utterances: Vec<String>,
    /// Every transcript inserted during the current dictation, in order. One
    /// rewrite pass runs over it once capture ends, instead of one per pause.
    voice_dictation: String,
    /// Text handed to the single rewrite pass, kept so the cleaned version can
    /// replace exactly that suffix of the draft.
    voice_refining: Option<String>,
    /// Raw transcript already inserted for an utterance, keyed by id. The
    /// daemon sends the cleaned rewrite afterwards as a second `asr.final`
    /// marked `refined`, and that one replaces this text instead of appending.
    voice_inserted: std::collections::HashMap<String, String>,
    /// Live hypothesis for an utterance this prompt started, with the char
    /// count earlier partials already agreed on. Rendered above the draft and
    /// never inserted: only `asr.final` writes into the buffer.
    voice_preview: Option<(String, usize)>,
    /// The hold-to-dictate key is down. Cleared by the release, so a terminal
    /// that never reports one cannot leave capture running.
    voice_hold: bool,
    /// Recent input levels, oldest first, newest last. The dictation popup
    /// draws them as a waveform; kept apart from `voice` so the level meter in
    /// the status bar and the scrolling history cannot disagree.
    voice_wave: VecDeque<f32>,
    error: Option<String>,
    /// Config problems the user has not dismissed yet. Kept apart from
    /// `error` because a successful request clears that one, and a setting
    /// that was ignored is exactly the kind of report that must survive.
    config_problem: Option<String>,
    /// A staged memory note from a sub-agent. It already reached the parent
    /// model; this card is the user's one-key chance to keep it durable.
    memory_suggestion: Option<MemorySuggestion>,
    /// The error dialog ended the session: dismissing it quits instead of
    /// returning to a UI that can no longer reach the daemon.
    quit_on_dismiss: bool,
    connected: bool,
    /// True while the controller is reconnecting after a dropped connection;
    /// the UI stays usable and keeps its panes, draft and pending submit.
    reconnecting: bool,
    /// Last disconnect reason, shown once the retry gives up.
    last_reconnect_reason: Option<String>,
    tick: u64,
    /// Braille frame index for running sessions. Advanced from wall-clock
    /// time in `tick`, not by tick count, so a late tick cannot slow the
    /// rotation down.
    spinner: u64,
    spinner_at: Instant,
    /// Cached branch of the focused session's cwd for the prompt header.
    git_cwd: Option<std::path::PathBuf>,
    git_branch: Option<String>,
    git_checked: Option<Instant>,
    /// In-flight `git rev-parse` for `git_cwd`; polled by `refresh_git_branch`
    /// so spawning the process never blocks the event loop.
    git_probe: Option<(
        std::path::PathBuf,
        std::sync::mpsc::Receiver<Option<String>>,
    )>,
    /// Ring the terminal bell when a background pane needs attention.
    pub bell: bool,
    /// New-session defaults from cli.json.
    pub default_model: Option<String>,
    pub default_agent: Option<String>,
    pub default_mode: Option<String>,
    /// Set when a notification should ring; cleared by the event loop.
    ring: bool,
    /// Session whose daemon draft is being loaded into a fresh buffer.
    draft_loading: Option<String>,
    /// Last draft submitted from the prompt (session id, text), kept so a
    /// failed turn can put it back into the buffer.
    pending_draft: Option<(String, String)>,
    /// Session the prompt currently belongs to, for daemon drafts.
    input_session: Option<String>,
    /// Text last written to the daemon, so `tick` only saves real changes.
    last_saved_draft: String,
    /// Open reason input for a denial.
    reason_prompt: Option<ReasonPrompt>,
    /// Ask the event loop to clear ratatui's cached frame after an editor.
    force_clear: bool,
    /// Cross-session approvals overlay.
    inbox: Option<InboxView>,
    /// Colors used by the transcript and approval cards.
    pub(crate) theme: Theme,
    /// `[theme]` as loaded from config, kept so `/colorscheme` can re-derive a
    /// palette from another preset or from `[theme.custom]`.
    pub(crate) theme_config: eix_core::ThemeConfig,
    /// `[math]` as loaded from config, used by `/math reload`.
    pub(crate) math_config: eix_core::MathConfig,
    /// `[images]` as loaded from config, used by `/math reload` to reapply the
    /// thumbnail width share.
    pub(crate) images_config: eix_core::ImagesConfig,
    /// `[mermaid]` as loaded from config, used by `/math reload` to reapply the
    /// `mmdc` settings.
    pub(crate) mermaid_config: eix_core::MermaidConfig,
    /// Explicit `--config` path, re-read by `/math reload` so edits apply
    /// without restarting the TUI.
    pub(crate) config_path: Option<std::path::PathBuf>,
    /// Palette/config captured when the theme picker opened. Esc restores it;
    /// Enter keeps the previewed selection.
    theme_picker_backup: Option<(eix_core::ThemeConfig, Theme)>,
    /// Colorscheme under the picker cursor, applied on the next tick. Every
    /// theme change re-renders the whole transcript, so a held arrow key must
    /// not pay that cost once per row.
    theme_preview: Option<Theme>,
    /// Transcript-mode key overrides from `[keys]`.
    pub(crate) keybinds: Keybinds,
    /// `[git_changes.open]`: how `o` launches a file, in declaration order.
    pub(crate) open_rules: Vec<eix_core::opener::OpenRule>,
    /// When the previous `Esc` reached the prompt, for the triple-Esc
    /// "leave the input" gesture.
    esc_at: Option<Instant>,
    /// How many `Esc` presses arrived in the current streak. Reset by any
    /// other key and by `reset_esc`.
    esc_count: u8,
    /// When the previous normal-mode `Ctrl-W` arrived, for the double-press
    /// "focus the next pane" gesture.
    ctrl_w_at: Option<Instant>,
    /// Previous plain click `(at, pane, line, column)`, for the double-click
    /// gesture that cancels a queued prompt.
    last_click: Option<(Instant, usize, usize, usize)>,
    /// Prompt history cursor: `None` is the live draft, `Some(i)` is `i`
    /// entries back from the newest submitted prompt.
    history_index: Option<usize>,
    /// Draft captured when history browsing started, restored by Ctrl-J past
    /// the newest entry.
    history_draft: String,
    /// Submitted prompts for the focused session, keyed by `(session id,
    /// events revision)` so browsing does not rescan the whole event log on
    /// every Ctrl-J/Ctrl-K.
    history_entries: Option<(String, u64, Rc<Vec<String>>)>,
    /// Prompts submitted while their session was busy, keyed by session id.
    /// Locally buffered entries are drained one at a time by `tick`; entries
    /// the daemon already accepted are display-only until their `UserMessage`
    /// lands. Entries a cancel discarded stay here struck through until the
    /// next turn clears them.
    queues: HashMap<String, Vec<transcript::QueuedPrompt>>,
    /// Interrupted turns noticed while attaching. `tick` continues them one at
    /// a time once no other submit is in flight.
    pending_resumes: VecDeque<String>,
    /// Sessions an interrupted turn was already resumed for during this run,
    /// so a failed attempt cannot retry on every tick.
    resumed_sessions: HashSet<String>,
    /// A queued prompt whose `prompt.submit` is in flight, kept so a `busy`
    /// race can put it back at the head of the queue.
    queued_inflight: Option<(String, String)>,
    /// Session whose prompt submit is currently in flight (if any).
    submitting_session: Option<String>,
    /// Session id and last event sequence before its prompt was submitted.
    /// Lets `submitted` tell whether the daemon already appended the
    /// `UserMessage`, even if that notification beat the RPC response.
    submitting_seq: Option<(String, u64)>,
    /// Selected row in the `/` command menu.
    command_cursor: usize,
    /// Last `/cd` prefix seen by the keyboard handler. When it changes, the
    /// shared suggestion cursor resets so a stale selection cannot switch to an
    /// unexpected directory.
    cd_prefix_snapshot: Option<String>,
    /// Built-in and user-defined Markdown commands, in menu order.
    commands: Vec<CommandSpec>,
    /// Prompt commands advertised by server plugins.
    plugin_commands: Vec<eix_core::PluginCommandInfo>,
    /// Plugins currently failed or degraded, shown in the statusline.
    plugin_failed: Vec<String>,
    plugin_degraded: Vec<String>,
    /// Plugin-rendered surface currently open, used by `/plugins act`.
    plugin_panel: Option<PluginPanelRef>,
    /// Opt-in resources from other agent harnesses.
    compat: eix_core::CompatConfig,
    /// `/` command menu was dismissed with Esc for the current draft.
    command_dismissed: bool,
    /// Active Vim-style `:` command line; when present it owns the keyboard.
    cmdline: Option<CmdLine>,
    /// The dynamic command menu only appears after the user asks for it with Tab.
    cmdline_menu_armed: bool,
    /// Filter snapshot captured when the menu opens. Keeping it lets Tab
    /// complete the first match without discarding the other matches, so
    /// Ctrl-J/K can still move through the full list.
    cmdline_menu_prefix: Option<String>,
    /// Explicitly selected menu row; `None` means the first match.
    cmdline_menu_cursor: Option<usize>,
    /// Executed command-line entries, newest last.
    cmdline_history: Vec<String>,
    /// `Some(i)` browses history `i` entries back from newest; `None` is the
    /// live command-line draft.
    cmdline_history_index: Option<usize>,
    /// Draft captured when command-line history browsing starts.
    cmdline_history_draft: String,
    /// Streaming `/btw` side answer, shown above the prompt.
    btw: Option<BtwView>,
    /// Read-only transcript peek at another session (a sub-agent side view).
    side: Option<SideView>,
}

/// Rows for the `/subagents` picker. The runtime override exposes exactly the
/// supported levels instead of a free-form value.
fn subagent_picker_items(current: usize) -> Vec<PickerItem> {
    eix_core::SUBAGENT_CONCURRENCY_OPTIONS
        .into_iter()
        .map(|value| {
            let label = if value == current {
                format!("{value}  (current)")
            } else {
                value.to_string()
            };
            PickerItem::new(value.to_string())
                .with_label(label)
                .with_detail("maximum concurrent spawn_agent calls")
        })
        .collect()
}

/// Rows for the interactive `/perm` picker.
fn mode_picker_items(current: SessionMode) -> Vec<PickerItem> {
    [
        (
            SessionMode::Chat,
            "chat only; no file or shell access, web search allowed",
        ),
        (
            SessionMode::Plan,
            "hard read-only; no writes and only read-only shell commands",
        ),
        (
            SessionMode::Build,
            "workspace-write; risky commands ask, workspace edits apply",
        ),
        (
            SessionMode::Auto,
            "workspace-write; allow unruled default asks (no external writes)",
        ),
        (
            SessionMode::Full,
            "full access; external writes allowed, unsandboxed fallback",
        ),
    ]
    .into_iter()
    .map(|(mode, detail)| {
        let label = if mode == current {
            format!("{}  (current)", mode.label())
        } else {
            mode.label().to_string()
        };
        PickerItem::new(mode.as_str())
            .with_label(label)
            .with_detail(detail)
    })
    .collect()
}

fn timeline_timestamp(ts: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ts)
        .map(|dt| {
            dt.with_timezone(&chrono::Local)
                .format("%m-%d %H:%M")
                .to_string()
        })
        .unwrap_or_else(|| "—".to_string())
}

/// Rows for `/timeline`: only this session's user messages, newest first.
/// The full text is used for fuzzy search and the right-side preview.
fn timeline_picker_items(events: &[SessionEvent]) -> Vec<PickerItem> {
    events
        .iter()
        .rev()
        .filter(|event| event.kind == EventKind::UserMessage)
        .filter_map(|event| {
            let payload = UserMessagePayload::deserialize(&event.payload).ok()?;
            let text = payload.text.trim();
            let preview = if text.is_empty() {
                if payload.images.is_empty() {
                    "[image 1]".to_string()
                } else {
                    (1..=payload.images.len())
                        .map(|number| format!("[image {number}]"))
                        .collect::<Vec<_>>()
                        .join(" ")
                }
            } else {
                text.chars().take(4_000).collect()
            };
            let first = preview.lines().next().unwrap_or("[image 1]");
            Some(
                PickerItem::new(event.seq.to_string())
                    .with_label(format!(
                        "{}  {}",
                        timeline_timestamp(event.ts),
                        truncate(first, 64)
                    ))
                    .with_detail(preview.clone())
                    .with_preview(preview),
            )
        })
        .collect()
}

/// Rows for `/effort`; the values match `App::set_reasoning`'s accepted set.
fn effort_picker_items() -> Vec<PickerItem> {
    [
        ("low", "minimum reasoning; fastest"),
        ("medium", "default; the model's base variant"),
        ("high", "more reasoning; slower"),
    ]
    .into_iter()
    .map(|(value, detail)| {
        PickerItem::new(value)
            .with_label(value)
            .with_detail(detail)
            .with_preview(format!("{value}\n\n{detail}"))
    })
    .collect()
}

/// Rows for `/editor`. Plain editing is for people who do not want modes at
/// all, so each preview states exactly which keys change.
fn editor_picker_items(current: bool) -> Vec<PickerItem> {
    [
        (
            crate::tui::prefs::EDITOR_VIM,
            "Vim modal: Esc for normal mode, i to type",
            "Motion and operators work on the draft: hjkl, gg/G, dw/dd, ciw, visual \
             selection and `.` to repeat. A single Esc leaves insert mode and three \
             Esc presses within the window abort the running turn.",
        ),
        (
            crate::tui::prefs::EDITOR_PLAIN,
            "Plain typing: arrows and Ctrl chords, no modes",
            "Every printable key types, so d/w/x are just letters. Arrows, Home and \
             End move the caret; Backspace, Delete, Ctrl-W, Ctrl-U and Ctrl-K edit like \
             a shell prompt. Esc hands the keyboard back to the transcript on the first \
             press, and Enter still sends.",
        ),
    ]
    .into_iter()
    .map(|(flavour, detail, preview)| {
        let plain = flavour == crate::tui::prefs::EDITOR_PLAIN;
        let label = if plain == current {
            format!("{flavour}  (current)")
        } else {
            flavour.to_string()
        };
        PickerItem::new(flavour)
            .with_label(label)
            .with_detail(detail)
            .with_preview(format!("{flavour}\n\n{preview}"))
    })
    .collect()
}

/// Rows for `/interrupt`. Each preview spells out what the choice does, since
/// the status bar no longer carries a policy badge.
fn interrupt_picker_items(current: InterruptPolicy) -> Vec<PickerItem> {
    [
        (
            InterruptPolicy::Always,
            "jump to any pane that needs an answer",
            "A card takes the keyboard and sheets the pane to itself, whichever \
             session it came from. The terminal bell still follows `--bell`.",
        ),
        (
            InterruptPolicy::Focused,
            "only interrupt for the pane you are reading",
            "The visible pane still takes the keyboard. A background pane's card \
             waits in its own pane and the status bar counts it.",
        ),
        (
            InterruptPolicy::Never,
            "never ask; keep working until blocked",
            "No approval cards and no question tool. The agent picks the best \
             feasible option, states the assumption, verifies the result itself \
             and continues until a real blocker remains. Explicit deny rules, \
             secret paths and catastrophic commands still stop the turn.",
        ),
    ]
    .into_iter()
    .map(|(policy, detail, preview)| {
        let label = if policy == current {
            format!("{}  (current)", policy.label())
        } else {
            policy.label().to_string()
        };
        PickerItem::new(policy.as_str())
            .with_label(label)
            .with_detail(detail)
            .with_preview(format!("{}\n\n{preview}", policy.label()))
    })
    .collect()
}

/// What `/rewind` restores after a checkpoint is chosen.
fn rewind_scope_picker_items() -> Vec<PickerItem> {
    [
        (
            "both",
            "conversation and files",
            "Hide the turn and put the workspace back.",
        ),
        (
            "chat",
            "conversation only",
            "Hide the turn but leave the working tree as it is.",
        ),
        (
            "files",
            "files only",
            "Restore the workspace but keep the conversation visible.",
        ),
    ]
    .into_iter()
    .map(|(value, label, detail)| {
        PickerItem::new(value)
            .with_label(label)
            .with_detail(detail)
            .with_preview(detail)
    })
    .collect()
}

/// Actions offered after clicking a user message. The message itself is the
/// checkpoint: every action rolls back to the state before it was sent.
fn message_action_picker_items() -> Vec<PickerItem> {
    [
        (
            "revert",
            "revert",
            "remove this request and undo only its file changes",
        ),
        (
            "rewind",
            "rewind",
            "roll the conversation and files back to here",
        ),
        ("fork", "fork", "copy the history before it into a new pane"),
        ("copy", "copy", "copy this message's text to the clipboard"),
    ]
    .into_iter()
    .map(|(value, label, detail)| PickerItem::new(value).with_label(label).with_detail(detail))
    .collect()
}

/// Confirmation rows for `/revert`.
///
/// Cancel is a real row so Esc is not the only way out of a mis-click, and it
/// comes first: Enter on a freshly opened list never changes anything.
fn revert_confirm_items(at_seq: Option<u64>) -> Vec<PickerItem> {
    let what = match at_seq {
        Some(seq) => format!("remove e{seq}"),
        None => "remove this request".to_string(),
    };
    vec![
        PickerItem::new("cancel")
            .with_label("cancel")
            .with_detail("keep the conversation and files as they are"),
        PickerItem::new("revert")
            .with_label("revert")
            .with_detail(format!("{what} and undo only its file changes"))
            .with_preview(format!(
                "{what} from the conversation and roll back the files it changed. \
                 Later requests stay visible and keep their own changes. The message \
                 comes back in the input box for editing; a file edited elsewhere is \
                 left alone and listed. A commit is never rewritten."
            )),
    ]
}

/// Rows for the `/colorscheme` picker. The first row clears the preset; built-in
/// palettes follow, grouped light before dark and sorted by scheme name; user
/// palettes from `[theme.custom]` come last, alphabetically.
fn theme_picker_items(custom: &BTreeMap<String, eix_core::CustomTheme>) -> Vec<PickerItem> {
    let mut items = vec![PickerItem::new(THEME_INHERIT_VALUE)
        .with_label(THEME_INHERIT_VALUE)
        .with_detail("transparent · terminal palette")
        .with_preview(
            "inherit\n\nUse the terminal background and palette. The prompt has no separate fill.",
        )];
    let mut presets: Vec<_> = THEME_PRESETS.iter().collect();
    presets.sort_by_key(|preset| {
        let (brightness, scheme) = preset
            .name
            .split_once('-')
            .unwrap_or(("light", preset.name));
        (brightness == "dark", scheme)
    });
    items.extend(presets.into_iter().map(|preset| {
        let slots = [
            ("normal", preset.normal),
            ("comment", preset.comment),
            ("string", preset.string),
            ("function", preset.function),
            ("error", preset.error),
            ("diff_add", preset.diff_add),
            ("diff_delete", preset.diff_delete),
            ("panel", preset.panel),
            ("background", preset.background),
            ("stripe", preset.stripe),
        ];
        PickerItem::new(preset.name)
            .with_label(preset.name)
            .with_detail(preset.description)
            .with_preview(theme_preview(preset.name, preset.description, slots))
    }));
    items.extend(custom.iter().map(|(name, palette)| {
        PickerItem::new(name)
            .with_label(name)
            .with_detail("[theme.custom]")
            .with_preview(theme_preview(name, "custom palette", palette.slots()))
    }));
    items
}

fn theme_preview(
    name: &str,
    description: &str,
    slots: [(&'static str, Option<&str>); 10],
) -> String {
    let mut preview = format!("{name}\n\n{description}");
    for (slot, value) in slots {
        preview.push_str(&format!("\n{slot:<12}{}", value.unwrap_or("—")));
    }
    preview
}

/// Rows for `/model` and `/model-plan`. `@default` clears the session's pin.
///
/// Providers whose catalog fetch failed are appended as header rows: a model
/// missing from the list is usually a failed provider, and showing only the
/// first reason in the status line leaves the rest undiscoverable.
fn model_picker_items(
    models: &[eix_core::ModelInfo],
    command: &str,
    warnings: &[String],
) -> Vec<PickerItem> {
    let preview = format!(
        "Clear this session's {} override.\n\nUse /{command} to pin a model again.",
        if command == "model-plan" {
            "Plan-mode model"
        } else {
            "model"
        }
    );
    let mut items = vec![PickerItem::new("@default")
        .with_label("@default")
        .with_detail("daemon default")
        .with_preview(preview)];
    for model in models {
        // The configured default model belongs to the built-in `default`
        // provider even when its id starts with a model-family prefix.
        let provider = if model.default {
            "default".to_string()
        } else {
            model.provider.clone()
        };
        // The model id is the bold first column. The provider is rendered as
        // the aligned second column by `picker_rows`.
        let mut preview = vec![
            model.id.clone(),
            model.name.clone(),
            format!("provider  {provider}"),
        ];
        if model.default {
            preview.push("default   yes".to_string());
        }
        if !model.variants.is_empty() {
            preview.push(format!("variants  {}", model.variants.join(", ")));
        }
        if let Some(context) = model.context_tokens {
            preview.push(format!("context   {context} tokens"));
        }
        if let Some(input) = model.input_cost {
            preview.push(format!("input     ${input:.2} / 1M tokens"));
        }
        if let Some(output) = model.output_cost {
            preview.push(format!("output    ${output:.2} / 1M tokens"));
        }
        items.push(
            PickerItem::new(&model.id)
                .with_label(model.display_id())
                .with_detail(provider.clone())
                .with_preview(preview.join("\n")),
        );
        // A variant is a separate row so it is discoverable without knowing
        // the `id#variant` syntax.
        for variant in &model.variants {
            let id = format!("{}#{variant}", model.id);
            let label = format!("{}#{variant}", model.display_id());
            items.push(
                PickerItem::new(&id)
                    .with_label(label)
                    .with_detail(provider.clone())
                    .with_preview(format!(
                        "{id}\n{} ({}) with reasoning variant `{variant}`.",
                        model.name, provider
                    )),
            );
        }
    }
    if !warnings.is_empty() {
        items.push(command_header("unavailable providers"));
        for warning in warnings {
            items.push(
                PickerItem::new(format!("{COMMAND_HEADER_MARK}{warning}"))
                    .with_label(warning.clone())
                    .with_detail("catalog failed")
                    .with_preview(format!(
                        "{warning}\n\nThis provider contributes no models to the list.\n\
                         Check the key with `eix auth list` and the endpoint with `eix provider list`."
                    )),
            );
        }
    }
    items
}

/// Rows for `/agents`, limited to primary-capable agents.
fn agent_picker_items(agents: &[eix_core::AgentSpec]) -> Vec<PickerItem> {
    agents
        .iter()
        .filter(|agent| agent.role.can_primary())
        .map(|agent| {
            let mut detail = agent.description.clone();
            detail.push_str(&format!("  · {}", agent.role.as_str()));
            if let Some(model) = &agent.model {
                detail.push_str(&format!("  · {model}"));
            }
            let mut preview = vec![
                agent.name.clone(),
                String::new(),
                agent.description.clone(),
                format!("role        {}", agent.role.as_str()),
            ];
            if let Some(model) = &agent.model {
                preview.push(format!("model       {model}"));
            }
            if !agent.prompt.is_empty() {
                preview.push(String::new());
                preview.push(agent.prompt.clone());
            }
            if let Some(source) = &agent.source {
                preview.push(String::new());
                preview.push(format!("source      {}", source.display()));
            }
            PickerItem::new(&agent.name)
                .with_detail(detail)
                .with_preview(preview.join("\n"))
        })
        .collect()
}

/// Value prefix of a hunk row in the diff picker: the row stages its hunk.
const DIFF_HUNK_PREFIX: &str = "<hunk>";
/// A staged memory note waiting for a keep/discard decision.
struct MemorySuggestion {
    session_id: String,
    text: String,
    source: String,
}

/// Same, for a row that would unstage: `/diff staged` reads the index.
const DIFF_HUNK_STAGED_PREFIX: &str = "<hunk-staged>";
/// Separates the file path from the hunk number inside a hunk row's value. A
/// control character, so no real path can collide with it.
const DIFF_HUNK_SEPARATOR: char = '\u{1}';

/// `(path, staged)` for a diff picker hunk row, `None` for any other row.
fn diff_hunk_row(value: &str) -> Option<(&str, bool)> {
    let (rest, staged) = match value.strip_prefix(DIFF_HUNK_STAGED_PREFIX) {
        Some(rest) => (rest, true),
        None => (value.strip_prefix(DIFF_HUNK_PREFIX)?, false),
    };
    let (path, _) = rest.rsplit_once(DIFF_HUNK_SEPARATOR)?;
    Some((path, staged))
}

/// One `git apply` patch from the picked hunk rows: the direction (true means
/// unstage) and the concatenated patch. `None` when nothing was picked, a pick
/// no longer exists, or the picks mix both directions — `git apply` takes one
/// direction per invocation.
fn picked_hunk_patch(items: &[PickerItem], marks: &[String]) -> Option<(bool, String)> {
    let mut direction: Option<bool> = None;
    let mut patch = String::new();
    for mark in marks {
        let (_, staged) = diff_hunk_row(mark)?;
        match direction {
            Some(existing) if existing != staged => return None,
            Some(_) => {}
            None => direction = Some(staged),
        }
        let item = items.iter().find(|item| &item.value == mark)?;
        patch.push_str(item.preview.as_deref()?);
        if !patch.ends_with('\n') {
            patch.push('\n');
        }
    }
    direction
        .filter(|_| !patch.is_empty())
        .map(|staged| (staged, patch))
}

/// Rows for `/diff`: one per file with that file's unified diff as preview,
/// followed by one row per hunk so a single change can be staged on its own.
fn diff_picker_items(diff: &str, notes: &[String], staged: bool) -> Vec<PickerItem> {
    let mut items = Vec::new();
    let mut section: Vec<&str> = Vec::new();
    for line in diff.lines() {
        if line.starts_with("diff --git ") && !section.is_empty() {
            push_diff_item(&mut items, &section, staged);
            section.clear();
        }
        section.push(line);
    }
    if !section.is_empty() {
        push_diff_item(&mut items, &section, staged);
    }
    if !notes.is_empty() {
        items.push(
            PickerItem::new("<notes>")
                .with_label("diff notes")
                .with_detail(format!("{} note(s)", notes.len()))
                .with_preview(notes.join("\n")),
        );
    }
    if items.is_empty() {
        items.push(
            PickerItem::new("<none>")
                .with_label("no changes")
                .with_detail("working tree clean")
                .with_preview("(no changes in the working tree)"),
        );
    }
    items
}

fn push_diff_item(items: &mut Vec<PickerItem>, section: &[&str], staged: bool) {
    let header = section.first().copied().unwrap_or_default();
    let path = diff_section_path(section, header);
    let added = section
        .iter()
        .filter(|line| line.starts_with('+') && !line.starts_with("+++"))
        .count();
    let removed = section
        .iter()
        .filter(|line| line.starts_with('-') && !line.starts_with("---"))
        .count();
    let binary = section.iter().any(|line| line.starts_with("Binary files "));
    let detail = if binary && added == 0 && removed == 0 {
        "binary".to_string()
    } else {
        format!("+{added} -{removed}")
    };
    items.push(
        PickerItem::new(path.clone())
            .with_label(path.clone())
            .with_detail(detail)
            .with_preview(section.join("\n")),
    );
    items.extend(diff_hunk_rows(section, &path, staged));
}

/// Split one file's section into hunk rows, each carrying a patch `git apply`
/// accepts on its own: the file header plus exactly one `@@` block.
fn diff_hunk_rows(section: &[&str], path: &str, staged: bool) -> Vec<PickerItem> {
    let Some(first) = section.iter().position(|line| line.starts_with("@@")) else {
        // A binary section, or a pure rename: nothing to stage by hunk.
        return Vec::new();
    };
    let header = &section[..first];
    let starts: Vec<usize> = section
        .iter()
        .enumerate()
        .skip(first)
        .filter(|(_, line)| line.starts_with("@@"))
        .map(|(index, _)| index)
        .collect();
    let prefix = if staged {
        DIFF_HUNK_STAGED_PREFIX
    } else {
        DIFF_HUNK_PREFIX
    };
    starts
        .iter()
        .enumerate()
        .map(|(number, &start)| {
            let end = starts.get(number + 1).copied().unwrap_or(section.len());
            let body = &section[start..end];
            let added = body.iter().filter(|line| line.starts_with('+')).count();
            let removed = body.iter().filter(|line| line.starts_with('-')).count();
            let mut patch = String::new();
            for line in header.iter().chain(body.iter()) {
                patch.push_str(line);
                patch.push('\n');
            }
            PickerItem::new(format!("{prefix}{path}{DIFF_HUNK_SEPARATOR}{}", number + 1))
                .with_label(format!(
                    "    hunk {}  {}",
                    number + 1,
                    body.first().copied().unwrap_or_default()
                ))
                .with_detail(format!("+{added} -{removed}"))
                .with_preview(patch)
        })
        .collect()
}

fn diff_section_path(section: &[&str], header: &str) -> String {
    for line in section {
        if let Some(path) = diff_path_line(line, "+++ ", "b/") {
            return path;
        }
    }
    for line in section {
        if let Some(path) = diff_path_line(line, "--- ", "a/") {
            return path;
        }
    }
    header
        .strip_prefix("diff --git ")
        .and_then(diff_header_path)
        .unwrap_or_else(|| "unknown".to_string())
}

/// Extract `b/...` (or `a/...`) from a `+++` / `---` line, including git's
/// quoted form for paths with spaces.
fn diff_path_line(line: &str, prefix: &str, strip: &str) -> Option<String> {
    let rest = line.strip_prefix(prefix)?.trim();
    let rest = rest
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
        .unwrap_or(rest);
    let path = rest.strip_prefix(strip)?;
    (!path.is_empty() && path != "dev/null").then(|| path.to_string())
}

/// Fallback for binary sections, which carry no `+++` / `---` lines.
fn diff_header_path(rest: &str) -> Option<String> {
    if let Some(rest) = rest.strip_prefix('"') {
        let end = rest.find('"')?;
        let after = rest[end + 1..].trim();
        let path = after.strip_prefix('"')?;
        let path = path.strip_suffix('"').unwrap_or(path);
        return Some(path.strip_prefix("b/").unwrap_or(path).to_string());
    }
    rest.rsplit_once(" b/").map(|(_, path)| path.to_string())
}

fn mcp_picker_items(
    servers: &[eix_core::McpServerInfo],
    connecting: &HashSet<String>,
) -> Vec<PickerItem> {
    servers
        .iter()
        .map(|server| {
            let state = if !server.enabled {
                "disabled".to_string()
            } else if server.error.is_some() {
                "error".to_string()
            } else if connecting.contains(&server.name) {
                "connect".to_string()
            } else {
                format!("{} tool(s)", server.tools)
            };
            let mark = if server.enabled { "[x]" } else { "[ ]" };
            let mut preview = vec![
                server.name.clone(),
                format!("command   {}", server.command),
                format!("tools     {}", server.tools),
                format!("state     {state}"),
            ];
            if server.resources > 0 {
                preview.push(format!("resources {}", server.resources));
            }
            if server.prompts > 0 {
                preview.push(format!("prompts   {}", server.prompts));
            }
            if let Some(error) = &server.error {
                preview.push(String::new());
                preview.push(format!("error: {error}"));
            }
            PickerItem::new(&server.name)
                .with_label(format!("{mark} {}", server.name))
                .with_detail(state)
                .with_preview(preview.join("\n"))
        })
        .collect()
}

/// One row per routed task, grouped by state in the detail column so a reader
/// can scan "what is running" without opening anything.
fn task_picker_items(board: &eix_core::TaskList) -> Vec<PickerItem> {
    board
        .tasks
        .iter()
        .map(|task| {
            let mark = match task.state {
                eix_core::TaskState::Queued => "[ ]",
                eix_core::TaskState::Running => "[~]",
                eix_core::TaskState::Done => "[x]",
                eix_core::TaskState::Failed => "[!]",
                eix_core::TaskState::Cancelled => "[-]",
            };
            let paths: Vec<String> = task
                .write_set
                .iter()
                .map(|intent| intent.path.display().to_string())
                .collect();
            let mut detail = task.state.as_str().to_string();
            // The mode a task runs under is resolved at creation, so showing
            // its source explains why a task is narrower than the project
            // default instead of leaving it a mystery.
            detail.push_str(&format!(
                " · mode {} ({})",
                task.mode.as_str(),
                task.mode_source.as_str()
            ));
            if let Some(group) = task.conflict_group.as_deref() {
                detail.push_str(&format!(" · group {group}"));
            }
            if let Some(session) = task.session_id.as_deref() {
                detail.push_str(&format!(" · {}", short_id(session)));
            }
            if task.attempts > 0 {
                detail.push_str(&format!(" · {} attempt(s)", task.attempts));
            }
            if task.blocked_reason.is_some() {
                detail.push_str(" · blocked");
            }
            let mut preview = vec![task.title.clone()];
            if !task.body.trim().is_empty() {
                preview.push(String::new());
                preview.push(task.body.clone());
            }
            if !paths.is_empty() {
                preview.push(String::new());
                preview.push(format!("writes: {}", paths.join(", ")));
            }
            if task.read_only {
                preview.push(String::new());
                preview.push("read-only: runs beside writers".to_string());
            }
            if let Some(reason) = task.blocked_reason.as_deref() {
                preview.push(String::new());
                preview.push(format!("blocked: {reason}"));
            }
            if let Some(result) = task.result_summary.as_deref() {
                preview.push(String::new());
                preview.push(format!("result: {result}"));
            }
            let leased: Vec<&str> = board
                .leases
                .iter()
                .filter(|lease| lease.task_id == task.id)
                .map(|lease| lease.path.as_str())
                .collect();
            if !leased.is_empty() {
                preview.push(format!("leased: {}", leased.join(", ")));
            }
            PickerItem::new(&task.id)
                .with_label(format!("{mark} {}", task.title))
                .with_detail(detail)
                .with_preview(preview.join("\n"))
        })
        .collect()
}

fn todo_picker_items(items: &[TodoItem]) -> Vec<PickerItem> {
    items
        .iter()
        .map(|item| {
            let mark = match item.status.as_str() {
                "completed" => "[x]",
                "in_progress" => "[~]",
                "cancelled" => "[-]",
                _ => "[ ]",
            };
            PickerItem::new(&item.content)
                .with_label(format!("{mark} {}", item.content))
                .with_detail(item.status.clone())
                .with_preview(format!("{}\n\nstatus: {}", item.content, item.status))
        })
        .collect()
}

fn skill_picker_items(skills: &[eix_core::Skill]) -> Vec<PickerItem> {
    skills
        .iter()
        .map(|skill| {
            let mut detail = skill.description.clone();
            if !skill.allowed_tools.is_empty() {
                detail.push_str(&format!(" · tools: {}", skill.allowed_tools.join(", ")));
            }
            let mut preview = vec![skill.name.clone(), String::new(), skill.description.clone()];
            if !skill.allowed_tools.is_empty() {
                preview.push(format!("allowed tools: {}", skill.allowed_tools.join(", ")));
            }
            preview.push(format!("source: {}", skill.source.display()));
            preview.push(String::new());
            preview.push(skill.body.clone());
            PickerItem::new(&skill.name)
                .with_detail(detail)
                .with_preview(preview.join("\n"))
        })
        .collect()
}

/// Command-palette group. Declaration order is display order: common commands
/// first, then the remaining categories, with user/plugin commands last.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum CommandCategory {
    Common,
    Files,
    Conversation,
    Sessions,
    Tools,
    Review,
    Settings,
    Custom,
}

impl CommandCategory {
    fn title(self) -> &'static str {
        match self {
            Self::Common => "common",
            Self::Files => "files & search",
            Self::Conversation => "conversation",
            Self::Sessions => "sessions",
            Self::Tools => "tools",
            Self::Review => "review",
            Self::Settings => "settings",
            Self::Custom => "custom",
        }
    }
}

/// Names that predate user-defined commands. Unknown names (Markdown commands
/// and plugin actions) fall into `custom`.
fn command_category(name: &str) -> CommandCategory {
    match name {
        "help" | "fzf" | "grep" | "sessions" | "abort" | "perm" => CommandCategory::Common,
        "diff" | "image" => CommandCategory::Files,
        "btw" | "clear" | "compact" | "context" | "stats" | "goal" | "init" | "loop" | "redo"
        | "rewind" | "revert" | "schedule" | "timeline" | "side" | "copy" => {
            CommandCategory::Conversation
        }
        "new" | "new-worktree" | "ready" | "integrate" | "cd" | "projects" | "rename"
        | "archive" | "delete" | "fork" | "branch" | "close" | "exit" | "q" => {
            CommandCategory::Sessions
        }
        "processes" | "approvals" | "agents" | "mcp" | "plugins" | "skills" | "subagents"
        | "todos" | "voice" | "tasks" | "project" => CommandCategory::Tools,
        "code-review" | "security-review" | "simplify" | "verify" => CommandCategory::Review,
        "effort" | "colorscheme" | "config" | "doctor" | "math" | "model" | "model-plan"
        | "reload" | "share" | "interrupt" | "editor" => CommandCategory::Settings,
        _ => CommandCategory::Custom,
    }
}

/// Sentinel carried by a palette header row. Command names never contain it.
const COMMAND_HEADER_MARK: char = '\u{1}';

fn command_header(title: &str) -> PickerItem {
    PickerItem::new(format!("{COMMAND_HEADER_MARK}{title}")).with_label(title)
}

fn is_command_header(item: &PickerItem) -> bool {
    item.value.starts_with(COMMAND_HEADER_MARK)
}

/// Rows for the `Ctrl-P` command palette. It is generated from the same
/// built-in/user command list as the prompt's `/` menu, so both stay in sync.
/// `value` is the command name dispatched as `/name`; category headers are
/// rendered as dim rows and skipped by selection.
fn command_items(commands: &[CommandSpec]) -> Vec<PickerItem> {
    let mut ordered: Vec<&CommandSpec> = commands.iter().collect();
    // Stable sort: builtin order survives inside each category.
    ordered.sort_by_key(|spec| command_category(&spec.name));
    let mut items = Vec::with_capacity(commands.len() + 8);
    let mut current = None;
    for spec in ordered {
        let category = command_category(&spec.name);
        if current != Some(category) {
            items.push(command_header(category.title()));
            current = Some(category);
        }
        let label = command_label(spec, "/");
        items.push(
            PickerItem::new(&spec.name)
                .with_label(label.clone())
                .with_detail(&spec.description)
                .with_preview(format!("{label}\n\n{}", spec.description)),
        );
    }
    items
}

/// The display form used by the `/` and `:` menus and the command palette.
fn command_label(spec: &CommandSpec, prefix: &str) -> String {
    if spec.args.is_empty() {
        format!("{prefix}{}", spec.name)
    } else {
        format!("{prefix}{} {}", spec.name, spec.args)
    }
}

#[derive(Deserialize)]
struct DeltaParams {
    session_id: String,
    turn_id: String,
    delta: String,
}

#[derive(Deserialize)]
struct TurnRef {
    session_id: String,
    turn_id: String,
}

#[derive(Deserialize)]
struct PromptQueued {
    session_id: String,
    #[serde(default)]
    position: usize,
}

#[derive(Deserialize)]
struct PromptSteered {
    session_id: String,
}

#[derive(Deserialize)]
struct PromptFailed {
    session_id: String,
    #[serde(default)]
    error: String,
}

#[derive(Deserialize)]
struct PromptCancelled {
    session_id: String,
    #[serde(default)]
    dropped: usize,
}

#[derive(Deserialize)]
struct TurnRetrying {
    session_id: String,
    turn_id: String,
    #[serde(default)]
    attempt: u32,
    #[serde(default)]
    max_attempts: u32,
    #[serde(default)]
    delay_ms: u64,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    reason: String,
}

#[derive(Debug, Clone, Deserialize)]
struct TurnMetrics {
    #[serde(default)]
    turn_id: String,
    #[serde(default)]
    rounds: u32,
    #[serde(default)]
    tool_calls: u32,
    #[serde(default)]
    tokens: u64,
    #[serde(default)]
    duration_ms: u64,
}

#[derive(Deserialize)]
struct TurnCompleted {
    session_id: String,
    turn_id: String,
    #[serde(default)]
    cancelled: bool,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    cost: Option<f64>,
    #[serde(default)]
    duration_ms: u64,
    #[serde(default)]
    rounds: u32,
}

#[derive(Deserialize)]
struct BtwDeltaParams {
    session_id: String,
    btw_id: String,
    delta: String,
}

#[derive(Deserialize)]
struct BtwCompletedParams {
    session_id: String,
    btw_id: String,
    #[serde(default)]
    text: String,
    #[serde(default)]
    error: Option<String>,
}

fn default_allow_always() -> bool {
    true
}

#[derive(Deserialize)]
struct ApprovalParams {
    session_id: String,
    approval_id: String,
    #[serde(default)]
    call_id: String,
    tool: String,
    summary: String,
    #[serde(default)]
    arguments: serde_json::Value,
    #[serde(default)]
    diff: Option<String>,
    #[serde(default)]
    hunks: Vec<HunkInfo>,
    #[serde(default)]
    risk: String,
    #[serde(default)]
    risk_categories: Vec<String>,
    #[serde(default)]
    reasons: Vec<String>,
    #[serde(default)]
    rule: Option<String>,
    #[serde(default)]
    justification: Option<String>,
    #[serde(default)]
    rule_source: String,
    #[serde(default)]
    sandbox: String,
    #[serde(default)]
    scopes: Vec<String>,
    #[serde(default = "default_allow_always")]
    allow_always: bool,
    /// Errors the pending write would introduce, from the language server.
    #[serde(default)]
    diagnostics: Vec<eix_core::LspDiagnosticInfo>,
}

#[derive(Deserialize)]
struct InputParams {
    session_id: String,
    input_id: String,
    #[serde(default)]
    call_id: String,
    #[serde(default)]
    questions: Vec<InputQuestion>,
}

#[derive(Deserialize)]
struct PatchProposedParams {
    session_id: String,
    path: String,
}

#[derive(Deserialize)]
struct PatchOutcomeParams {
    session_id: String,
    path: String,
}

#[derive(Deserialize)]
struct ToolCompleted {
    session_id: String,
    #[serde(default)]
    call_id: String,
}

#[derive(Deserialize)]
struct AgentSpawnedParams {
    session_id: String,
    agent_id: String,
    #[serde(default)]
    call_id: String,
    #[serde(default)]
    name: String,
}

#[derive(Deserialize)]
struct AgentLockParams {
    #[serde(default)]
    name: String,
    #[serde(default)]
    tool: String,
    #[serde(default)]
    acquired: bool,
}

#[derive(Deserialize)]
struct ApprovalQueuedParams {
    #[serde(default)]
    summary: String,
}

#[derive(Deserialize)]
struct AgentCompletedParams {
    session_id: String,
    agent_id: String,
    #[serde(default)]
    call_id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    ok: bool,
    #[serde(default)]
    result: Option<String>,
    #[serde(default)]
    error: Option<String>,
}

#[derive(Deserialize)]
struct AgentStoppedParams {
    agent_id: String,
    #[serde(default)]
    reason: Option<String>,
}

#[derive(Deserialize)]
struct AttentionParams {
    session_id: String,
    status: SessionStatus,
}

#[derive(Deserialize)]
struct ProcessChunkParams {
    session_id: String,
    process_id: String,
    #[serde(default)]
    chunk: String,
}

#[derive(Deserialize)]
struct ProcessExitedParams {
    session_id: String,
    process_id: String,
    status: ProcessStatus,
    #[serde(default)]
    exit_code: Option<i32>,
}

pub(super) fn tool_call_summary(tool: &str, arguments: &Value) -> String {
    let string = |key: &str| {
        arguments
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
    };
    match tool {
        "exec_command" => {
            let command = arguments
                .get("cmd")
                .and_then(Value::as_str)
                .unwrap_or_else(|| string("command"));
            format!("$ {command}")
        }
        "write_stdin" => format!("stdin {}", truncate(string("session_id"), 12)),
        "view_image" => format!("image {}", string("path")),
        "apply_patch" => {
            let text = ["patchText", "patch", "input"]
                .iter()
                .find_map(|key| arguments.get(*key).and_then(Value::as_str))
                .unwrap_or_default();
            let files: Vec<&str> = text
                .lines()
                .filter_map(|line| {
                    line.strip_prefix("*** Add File: ")
                        .or_else(|| line.strip_prefix("*** Update File: "))
                        .or_else(|| line.strip_prefix("*** Delete File: "))
                        .map(str::trim)
                })
                .collect();
            match files.as_slice() {
                [] => "apply_patch".to_string(),
                [file] => format!("apply_patch {file}"),
                files => format!("apply_patch ({} files)", files.len()),
            }
        }
        "spawn_agent" => {
            let name = string("name");
            let prompt = truncate(string("prompt"), 60);
            if name.is_empty() {
                format!("agent: {prompt}")
            } else {
                format!("agent {name}: {prompt}")
            }
        }
        // The coordinator's routing tools take and return ids. Show the title
        // for the one call that creates the work, and a short id otherwise;
        // the raw argument object is noise in the transcript.
        "spawn_task" => {
            let title = string("title");
            if title.is_empty() {
                "spawn_task".to_string()
            } else {
                format!("spawn_task  {title}")
            }
        }
        "route_task" | "cancel_task" | "update_task" | "task_report" => {
            let id: String = string("task_id").chars().take(8).collect();
            if id.is_empty() {
                tool.to_string()
            } else {
                format!("{tool}  {id}")
            }
        }
        "list_tasks" => "list_tasks  board".to_string(),
        "spawn_worker" => {
            let name = string("name");
            if name.is_empty() {
                "spawn_worker".to_string()
            } else {
                format!("spawn_worker  {name}")
            }
        }
        "ask_user" => format!("? {}", truncate(string("question"), 80)),
        _ => {
            let compact = serde_json::to_string(arguments).unwrap_or_default();
            format!("{tool} {}", truncate(&compact, 80))
        }
    }
}

pub(super) fn wrap_text(text: &str, width: usize) -> Vec<String> {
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

/// Append an optimistic user bubble for a prompt that is still in flight.
///
/// Same right-aligned rounded box as a stored user message, so the swap to
/// the daemon's `UserMessage` event is invisible: the bubble is drawn under
/// the live turn and removed the moment the stored event lands.
fn append_pending_bubble(out: &mut transcript::Transcript, text: &str, width: usize, theme: Theme) {
    let width = width.saturating_sub(2).max(1);
    let content_width = ((width * 3 / 4).max(8))
        .min(width.saturating_sub(4).max(1))
        .max(1);
    let wrapped = wrap_text(text.trim_end(), content_width);
    let content_width = wrapped
        .iter()
        .map(|line| glyphs::width(line.as_str()))
        .max()
        .unwrap_or(0)
        .max(1);
    let box_width = content_width + 4;
    let body_pad = width.saturating_sub(box_width);
    let border = Style::default()
        .fg(composer_accent(theme))
        .bg(theme.panel.unwrap_or(Color::Reset));
    let panel = Style::default().bg(theme.panel.unwrap_or(Color::Reset));

    let mut top = Vec::new();
    if body_pad > 0 {
        top.push(Span::raw(" ".repeat(body_pad)));
    }
    top.push(Span::styled(
        format!(
            "{}{}{}",
            glyphs::pick("┌", "+"),
            glyphs::repeat_to(glyphs::current().rule, content_width + 2),
            glyphs::pick("┐", "+"),
        ),
        border,
    ));
    out.lines.push(Line::from(top));
    out.slots.push(None);

    for line in &wrapped {
        let line_width = glyphs::width(line.as_str());
        let mut spans = Vec::with_capacity(5);
        if body_pad > 0 {
            spans.push(Span::raw(" ".repeat(body_pad)));
        }
        spans.push(Span::styled(glyphs::current().vrule, border));
        spans.push(Span::styled(" ", panel));
        spans.push(Span::styled(line.clone(), panel));
        if line_width < content_width {
            spans.push(Span::styled(" ".repeat(content_width - line_width), panel));
        }
        spans.push(Span::styled(" ", panel));
        spans.push(Span::styled(glyphs::current().vrule, border));
        out.lines.push(Line::from(spans));
        out.slots.push(None);
    }

    let mut bottom = Vec::new();
    if body_pad > 0 {
        bottom.push(Span::raw(" ".repeat(body_pad)));
    }
    bottom.push(Span::styled(
        format!(
            "{}{}{}",
            glyphs::pick("└", "+"),
            glyphs::repeat_to(glyphs::current().rule, content_width + 2),
            glyphs::pick("┘", "+"),
        ),
        border,
    ));
    out.lines.push(Line::from(bottom));
    out.slots.push(None);
}

struct HelpEntry {
    key: &'static str,
    description: &'static str,
}

struct HelpSection {
    title: &'static str,
    /// Which overlay shows this section: "commands", "keys" or "notes".
    scope: &'static str,
    entries: &'static [HelpEntry],
}

impl HelpEntry {
    /// Every whitespace-separated term must appear in the key or description.
    fn matches(&self, query: &str) -> bool {
        if query.is_empty() {
            return true;
        }
        let key = self.key.to_lowercase();
        let description = self.description.to_lowercase();
        query
            .split_whitespace()
            .all(|term| key.contains(term) || description.contains(term))
    }
}

const HELP_SECTIONS: &[HelpSection] = &[
    HelpSection {
        title: "common",
        scope: "commands",
        entries: &[
            HelpEntry {
                key: "/help",
                description: "search the command and key reference",
            },
            HelpEntry {
                key: "/new",
                description: "open an empty session in a new pane",
            },
            HelpEntry {
                key: "/sessions",
                description: "choose an existing session for a new pane",
            },
            HelpEntry {
                key: "/fzf",
                description: "search workspace files and insert a path",
            },
            HelpEntry {
                key: "/grep",
                description: "search file contents and insert @path:line (/grep query)",
            },
            HelpEntry {
                key: "/abort",
                description: "abort the focused session's running turn",
            },
            HelpEntry {
                key: "/perm",
                description: "choose Plan · Build · Auto · Full in a search picker",
            },
            HelpEntry {
                key: "/interrupt [always|focused|never]",
                description: "when approval and question cards may pull you away; empty opens a picker",
            },
            HelpEntry {
                key: "!<cmd>",
                description: "run a shell command in the session cwd (sandboxed, snapshotted)",
            },
        ],
    },
    HelpSection {
        title: "files & search",
        scope: "commands",
        entries: &[
            HelpEntry {
                key: "/diff [staged]",
                description: "search changed files, with a per-file diff preview on the right",
            },
            HelpEntry {
                key: "/image [path|clear]",
                description: "search images to attach and insert @path; paste/drop or Ctrl-V also attaches, including clipboard screenshots",
            },
        ],
    },
    HelpSection {
        title: "conversation",
        scope: "commands",
        entries: &[
            HelpEntry {
                key: "/compact",
                description: "compress the conversation into a summary; no arguments",
            },
            HelpEntry {
                key: "/btw",
                description: "one-off answer (/btw <question>); kept out of the conversation",
            },
            HelpEntry {
                key: "/side [session-id|off]",
                description: "read-only side view of a sub-agent transcript; click a ↳ header or use /side",
            },
            HelpEntry {
                key: "/copy [all]",
                description: "copy the last answer, or the whole transcript, to the clipboard",
            },
            HelpEntry {
                key: "/clear",
                description: "delete this session's history, context and memory",
            },
            HelpEntry {
                key: "/context [all]",
                description: "show the context token ledger, budget and sector usage",
            },
            HelpEntry {
                key: "/stats",
                description: "charts for context pressure, cache reuse, tool latency and patch size",
            },
            HelpEntry {
                key: "/timeline",
                description: "search this session's user inputs; Enter jumps to the message",
            },
            HelpEntry {
                key: "/rewind [n|both|chat|files]",
                description: "roll back to an earlier checkpoint; /undo still works as an alias",
            },
            HelpEntry {
                key: "/revert",
                description: "search your earlier requests and undo only one request's file changes, keeping the conversation and appending a revert marker",
            },
            HelpEntry {
                key: "/redo",
                description: "restore the most recently rewound turn and its files",
            },
            HelpEntry {
                key: "/goal [objective|pause|resume|clear]",
                description: "keep working until an objective is met; a reviewer checks each turn",
            },
            HelpEntry {
                key: "/loop <interval> <prompt>",
                description: "repeat a prompt while idle; /loop stop clears them",
            },
            HelpEntry {
                key: "/schedule <+duration|HH:MM> <prompt>",
                description: "run a prompt once; /schedule stop [id] clears them",
            },
            HelpEntry {
                key: "/cd",
                description: "change the working directory (/cd <path>); lists matching subdirectories while typing",
            },
        ],
    },
    HelpSection {
        title: "sessions",
        scope: "commands",
        entries: &[
            HelpEntry {
                key: "/projects",
                description: "browse sessions grouped by working directory, newest first",
            },
            HelpEntry {
                key: "/rename <name>",
                description: "rename this session",
            },
            HelpEntry {
                key: "/fork",
                description: "pick a user message to fork before (/fork name forks everything)",
            },
            HelpEntry {
                key: "/branch",
                description: "fork this session and switch this pane to the new branch",
            },
            HelpEntry {
                key: "/init",
                description: "draft AGENTS.md; you review before sending",
            },
            HelpEntry {
                key: "/config",
                description: "edit the config in $EDITOR, in a window of this terminal",
            },
            HelpEntry {
                key: "/new-worktree",
                description: "move the current session into an isolated git worktree",
            },
            HelpEntry {
                key: "/ready",
                description: "queue this worktree for rebase, tests and merge",
            },
            HelpEntry {
                key: "/integrate",
                description: "show this session's integration state",
            },
            HelpEntry {
                key: "/archive",
                description: "hide the session from the picker",
            },
            HelpEntry {
                key: "/delete",
                description: "delete the focused session immediately",
            },
            HelpEntry {
                key: "/close",
                description: "save the draft and close the focused session (the last one quits eix)",
            },
            HelpEntry {
                key: "/exit",
                description: "save the draft and quit eix",
            },
            HelpEntry {
                key: "/q",
                description: "save the draft and quit eix (/quit also works)",
            },
        ],
    },
    HelpSection {
        title: "tools",
        scope: "commands",
        entries: &[
            HelpEntry {
                key: "/skills [name] [args]",
                description: "browse skills with a preview, or insert one with arguments",
            },
            HelpEntry {
                key: "/processes",
                description: "inspect background processes",
            },
            HelpEntry {
                key: "/approvals",
                description: "open the pending-approval inbox",
            },
            HelpEntry {
                key: "/project",
                description: "open this project's coordinator as a pane",
            },
            HelpEntry {
                key: "/tasks",
                description: "routed tasks · r dispatches, x cancels",
            },
            HelpEntry {
                key: "/mcp",
                description: "browse MCP servers and their tools",
            },
            HelpEntry {
                key: "/todos",
                description: "browse the model's current task list",
            },
            HelpEntry {
                key: "/voice [on|off|file PATH]",
                description: "dictate into the prompt, or transcribe an audio file",
            },
            HelpEntry {
                key: "/agents",
                description: "choose the session's primary agent",
            },
            HelpEntry {
                key: "/subagents",
                description: "monitor live sub-agents or set the max parallel spawn_agent calls",
            },
            HelpEntry {
                key: "/plugins",
                description: "inspect plugins, logs/doctor, lifecycle, settings and UI panels",
            },
        ],
    },
    HelpSection {
        title: "review",
        scope: "commands",
        entries: &[
            HelpEntry {
                key: "/code-review",
                description: "review the current diff for correctness, regressions and tests",
            },
            HelpEntry {
                key: "/security-review",
                description: "audit the current diff for injection, secrets and authorization gaps",
            },
            HelpEntry {
                key: "/simplify",
                description: "simplify the changed code without changing behaviour",
            },
            HelpEntry {
                key: "/verify",
                description: "build, test and exercise the change; report evidence",
            },
        ],
    },
    HelpSection {
        title: "settings",
        scope: "commands",
        entries: &[
            HelpEntry {
                key: "/model",
                description: "search providers/models and switch this session",
            },
            HelpEntry {
                key: "/model-plan",
                description: "choose the model used by this session's Plan-mode turns",
            },
            HelpEntry {
                key: "/effort [low|medium|high]",
                description: "set this session's reasoning effort",
            },
            HelpEntry {
                key: "/colorscheme",
                description: "browse colorschemes with live preview; Enter applies, Esc restores",
            },
            HelpEntry {
                key: "/editor [vim|plain]",
                description: "prompt key map: Vim modal, or plain typing with arrows and Ctrl chords",
            },
            HelpEntry {
                key: "/math",
                description: "show or change display-math image rendering",
            },
            HelpEntry {
                key: "/doctor",
                description: "show daemon, config, sandbox and snapshot diagnostics",
            },
            HelpEntry {
                key: "/share [stop]",
                description: "create a password-protected web link for guests, or revoke it",
            },
            HelpEntry {
                key: "/reload",
                description: "re-read the daemon config files",
            },
        ],
    },
    HelpSection {
        title: "essentials",
        scope: "keys",
        entries: &[
            HelpEntry {
                key: "i",
                description: "focus the prompt in insert mode",
            },
            HelpEntry {
                key: "Esc",
                description: "prompt: normal mode (keeps focus)",
            },
            HelpEntry {
                key: "Esc Esc Esc",
                description: "normal mode: abort the running turn, or leave for the transcript",
            },
            HelpEntry {
                key: "Enter",
                description: "insert: send (queued while busy); normal / transcript: promote the focused session to first",
            },
            HelpEntry {
                key: "q",
                description: "prompt normal & transcript: close the focused pane (the last one stays)",
            },
            HelpEntry {
                key: "Ctrl-P",
                description: "command palette (any mode, including insert)",
            },
            HelpEntry {
                key: "F1",
                description: "toggle this searchable help anywhere",
            },
            HelpEntry {
                key: "help search",
                description: "type to filter entries · ↑/↓ select · Ctrl-U clears · Esc closes",
            },
            HelpEntry {
                key: "Z / Ctrl-C / Ctrl-D",
                description: "quit (Z in normal/transcript; Ctrl-C/D in any mode; draft is saved first)",
            },
            HelpEntry {
                key: "mouse",
                description: "click folds Thinking / tool blocks; left or right click your own message to revert, rewind, fork or copy it (rows are clickable); click a subagent card to open it; click ← parent agent in a child to return; wheel scrolls",
            },
        ],
    },
    HelpSection {
        title: "sessions & panes",
        scope: "keys",
        entries: &[
            HelpEntry {
                key: "Space o",
                description: "focus an open session or open it in a new pane",
            },
            HelpEntry {
                key: "Space n",
                description: "new session; reuse the focused session's worktree if present",
            },
            HelpEntry {
                key: "Space W",
                description: "move this session into a fresh git worktree",
            },
            HelpEntry {
                key: "< / >",
                description: "prompt normal & transcript: previous / next pane",
            },
            HelpEntry {
                key: "Ctrl-W Ctrl-W",
                description: "prompt normal & transcript: focus the next pane (wraps around)",
            },
            HelpEntry {
                key: "Ctrl-1 … Ctrl-9",
                description: "focus the Nth open session / tabby tab (Ctrl-7 opens the model picker on some terminals)",
            },
            HelpEntry {
                key: "session order",
                description: "normal Enter promotes the focused session to first; Ctrl-1…9 jumps directly, < / > or Ctrl-W Ctrl-W moves prev/next",
            },
        ],
    },
    HelpSection {
        title: "files & history",
        scope: "keys",
        entries: &[
            HelpEntry {
                key: "Space f",
                description: "prompt & transcript: workspace file picker (inserts @path)",
            },
            HelpEntry {
                key: "Space s",
                description: "prompt & transcript: search file contents and insert @path:line",
            },
            HelpEntry {
                key: "Space w",
                description: "toggle the /stats sidebar beside the panes",
            },
            HelpEntry {
                key: "Space h",
                description: "search this session's user-input history and jump",
            },
            HelpEntry {
                key: "@ (in prompt)",
                description: "workspace file picker",
            },
            HelpEntry {
                key: "Ctrl-g",
                description: "toggle the git changes window: the whole frame becomes the panel and the diff preview, with no prompt box; Esc/i/q returns to the sessions, which is where Ctrl-g works again: no chord reaches inside it except Ctrl-g (three bands are always on screen: top 1 files/worktrees/submodules, middle 2 branches/remote branches/tags, bottom 3 commits/reflog/stash; h/l step to the band above/below and wrap around; ]/[ cycles the band the cursor is in · files: j/k move, Space or s stage, u unstage, d discard, c commit in a dialog, Tab folds a directory, z folds a stage, / filters, p puts the path in the prompt · worktrees: n adds one from a typed path, d removes it · branches: Enter checks out, m merges, n new in a dialog, d delete · remote branches/tags/reflog: Enter previews, tags d deletes · commits: c copies the commit, v cherry-picks it onto the checked-out branch, V aborts a conflicted pick · stash: a apply, x pop, d drop, S stash · F fetch, L pull, P push, r refresh, Enter/o opens the full text)",
            },
        ],
    },
    HelpSection {
        title: "prompt editing",
        scope: "keys",
        entries: &[
            HelpEntry {
                key: ":",
                description: "normal mode: open the command line (:q closes the pane, :qa quits)",
            },
            HelpEntry {
                key: "Ctrl-J",
                description: "newline (insert mode); works in every terminal",
            },
            HelpEntry {
                key: "Shift-Enter / Alt-Enter",
                description: "newline with Enter (Alt-Enter also works without kitty keyboard support)",
            },
            HelpEntry {
                key: "j / k",
                description: "normal mode: move between lines in the draft",
            },
            HelpEntry {
                key: "Ctrl-J / Ctrl-K",
                description: "normal mode: browse submitted prompts (newer / older)",
            },
            HelpEntry {
                key: "Tab",
                description: "cycle Chat → Plan → Build → Auto → Full → Chat",
            },
            HelpEntry {
                key: "Shift-Tab",
                description: "cycle the other way: Build → Plan → Chat → Full → Auto → Build",
            },
            HelpEntry {
                key: "Ctrl-T",
                description: "cycle reasoning (default medium): low / medium / high",
            },
            HelpEntry {
                key: "Ctrl-/",
                description: "open the searchable model picker (Ctrl-_ / Ctrl-7 also work)",
            },
            HelpEntry {
                key: "/editor plain",
                description: "drop the modal key map: every key types, arrows and Ctrl chords edit, Esc leaves the prompt",
            },
        ],
    },
    HelpSection {
        title: "transcript",
        scope: "keys",
        entries: &[
            HelpEntry {
                key: "j / k",
                description: "scroll focused transcript",
            },
            HelpEntry {
                key: "g / G",
                description: "top / follow tail",
            },
            HelpEntry {
                key: "PageUp / PageDown",
                description: "page the transcript (Ctrl-B / Ctrl-U and Ctrl-F also work)",
            },
            HelpEntry {
                key: "/ · ? · #",
                description: "search this transcript (/ forward; ?/# backward; n/N next/prev; Esc clears)",
            },
        ],
    },
    HelpSection {
        title: "approvals & questions",
        scope: "keys",
        entries: &[
            HelpEntry {
                key: "y / n",
                description: "approve / deny a pending tool call (card shortcut)",
            },
            HelpEntry {
                key: "Ctrl-J / Ctrl-K · Enter",
                description: "pending card: move the checkbox selection / run or answer the highlighted item",
            },
            HelpEntry {
                key: "1-9 · j / k",
                description: "answer a question directly / move the card selection",
            },
            HelpEntry {
                key: "d",
                description: "review the pending diff full screen (Space toggles hunks)",
            },
            HelpEntry {
                key: "e / o",
                description: "edit the staged content / open the real file",
            },
            HelpEntry {
                key: "r",
                description: "deny the pending approval with a reason",
            },
            HelpEntry {
                key: "Space a",
                description: "approvals inbox across sessions",
            },
        ],
    },
    HelpSection {
        title: "layout & tools",
        scope: "keys",
        entries: &[
            HelpEntry {
                key: "Space v / Space t / Space r",
                description: "horizontal / tabby / fibonacci layout",
            },
            HelpEntry {
                key: "Space d",
                description: "hacker layout: dwm-style cascading cards",
            },
            HelpEntry {
                key: "Space l",
                description: "cycle the enabled layouts in configured order",
            },
            HelpEntry {
                key: "Space b",
                description: "background processes (x kills, r refreshes)",
            },
            HelpEntry {
                key: "Space c",
                description: "prompt & transcript: colorscheme picker",
            },
            HelpEntry {
                key: "Space x",
                description: "abort focused turn",
            },
            HelpEntry {
                key: "[keys]",
                description: "override global/TUI actions and leader chords in config.toml; `leader` changes the prefix",
            },
        ],
    },
    HelpSection {
        title: "notes",
        scope: "notes",
        entries: &[
            HelpEntry {
                key: "prompt",
                description: "modal: Enter sends in insert; normal mode has vim motions, d/c/y, visual (v/V) and u/C-r",
            },
            HelpEntry {
                key: "ask_user",
                description: "approval/question cards use - [ ] / - [x] rows; the first option is recommended.",
            },
            HelpEntry {
                key: "links",
                description: "click http(s), mailto and file links in a transcript to open them, including bare URLs in assistant text; relative links and anchors stay inert",
            },
            HelpEntry {
                key: "images",
                description: "attachments, remote images and provider images render on Kitty/Sixel/iTerm2 terminals; otherwise a text placeholder remains",
            },
            HelpEntry {
                key: "mouse",
                description: "click a block header to fold; drag to select and copy; the wheel scrolls the pane under the pointer",
            },
        ],
    },
];

enum HelpRow {
    Blank,
    Section(&'static str),
    Entry(&'static HelpEntry),
}

fn help_rows_in(query: &str, scope: Option<&str>) -> Vec<HelpRow> {
    let query = query.trim().to_lowercase();
    let mut rows = Vec::new();
    for section in HELP_SECTIONS {
        if scope.is_some_and(|scope| scope != section.scope) {
            continue;
        }
        let matched: Vec<&HelpEntry> = section
            .entries
            .iter()
            .filter(|entry| entry.matches(&query))
            .collect();
        if matched.is_empty() {
            continue;
        }
        if !rows.is_empty() {
            rows.push(HelpRow::Blank);
        }
        rows.push(HelpRow::Section(section.title));
        rows.extend(matched.into_iter().map(HelpRow::Entry));
    }
    rows
}

#[cfg(test)]
fn help_entry_count(query: &str) -> usize {
    help_entry_count_in(query, None)
}

fn help_entry_count_in(query: &str, scope: Option<&str>) -> usize {
    let query = query.trim().to_lowercase();
    HELP_SECTIONS
        .iter()
        .filter(|section| scope.is_none_or(|scope| scope == section.scope))
        .flat_map(|section| section.entries.iter())
        .filter(|entry| entry.matches(&query))
        .count()
}

fn draw_help(
    frame: &mut Frame,
    area: Rect,
    query: &str,
    selected: usize,
    scope: Option<&str>,
    theme: Theme,
) {
    let dialog_bg = dialog_background(theme);
    let accent = composer_accent(theme);
    let text = composer_text(theme);
    let muted = composer_muted(theme);
    let selection = composer_selection(theme);
    let rows = help_rows_in(query, scope);
    let matches = help_entry_count_in(query, scope);
    let total: usize = HELP_SECTIONS
        .iter()
        .filter(|section| scope.is_none_or(|scope| scope == section.scope))
        .map(|section| section.entries.len())
        .sum();
    // Size the key column from the whole scope, not the filtered rows, so
    // descriptions do not jump horizontally while the user types.
    let key_width = HELP_SECTIONS
        .iter()
        .filter(|section| scope.is_none_or(|scope| scope == section.scope))
        .flat_map(|section| section.entries.iter())
        .map(|entry| glyphs::width(entry.key))
        .max()
        .unwrap_or(0)
        .min(HELP_KEY_MAX);

    let rect = search_dialog_rect(area);
    clear_overlay(frame, rect);
    let title = if scope.is_some() {
        format!(" keys · {matches}/{total} ")
    } else {
        format!(" help · {matches}/{total} ")
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(accent).bg(dialog_bg))
        .title_style(
            Style::default()
                .fg(accent)
                .bg(dialog_bg)
                .add_modifier(Modifier::BOLD),
        )
        .style(Style::default().bg(dialog_bg))
        .title(title)
        .title_bottom(Span::styled(
            " type to search · ↑/↓ select · Esc close ",
            Style::default().fg(muted).bg(dialog_bg),
        ));
    let inner = block.inner(rect);
    frame.render_widget(block, rect);
    let list_area = draw_search_field(frame, inner, query, accent, text, muted, dialog_bg);
    let width = list_area.width as usize;

    let selected_row = rows
        .iter()
        .enumerate()
        .filter(|(_, row)| matches!(row, HelpRow::Entry(_)))
        .nth(selected)
        .map(|(index, _)| index);
    let visible = list_area.height as usize;
    let start = selected_row
        .map(|index| index.saturating_add(1).saturating_sub(visible))
        .unwrap_or(0);

    let mut ordinal = rows
        .iter()
        .take(start)
        .filter(|row| matches!(row, HelpRow::Entry(_)))
        .count();
    let lines: Vec<Line> = if rows.is_empty() {
        vec![Line::from(Span::styled(
            format!("  no matching help for {:?}", query.trim()),
            Style::default().fg(muted),
        ))]
    } else {
        rows.iter()
            .enumerate()
            .skip(start)
            .map(|(index, row)| match row {
                HelpRow::Blank => Line::from(""),
                HelpRow::Section(title) => {
                    let count = rows[index + 1..]
                        .iter()
                        .take_while(|row| !matches!(row, HelpRow::Section(_)))
                        .filter(|row| matches!(row, HelpRow::Entry(_)))
                        .count();
                    let used = 2 + glyphs::width(title) + 2;
                    let rule = width.saturating_sub(used + count.to_string().len() + 1);
                    Line::from(vec![
                        Span::styled(glyphs::pick("▍ ", "| "), Style::default().fg(accent)),
                        Span::styled(
                            *title,
                            Style::default().fg(accent).add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(format!("  {} ", count), Style::default().fg(muted)),
                        Span::styled(
                            glyphs::repeat_to(glyphs::current().rule, rule),
                            Style::default().fg(muted),
                        ),
                    ])
                }
                HelpRow::Entry(entry) => {
                    let is_selected = ordinal == selected;
                    ordinal += 1;
                    let key = pad_to(&truncate(entry.key, key_width), key_width);
                    let used = 2 + key_width + 1 + glyphs::width(entry.description);
                    let mut line = Line::from(vec![
                        Span::styled(
                            if is_selected {
                                glyphs::pick("› ", "> ")
                            } else {
                                "  "
                            },
                            Style::default().fg(if is_selected { accent } else { muted }),
                        ),
                        Span::styled(
                            format!("{key} "),
                            Style::default().fg(accent).add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(entry.description, Style::default().fg(text)),
                    ]);
                    if is_selected {
                        if width > used {
                            line.spans.push(Span::styled(
                                " ".repeat(width - used),
                                Style::default().bg(selection),
                            ));
                        }
                        line = line.style(Style::default().bg(selection));
                    }
                    line
                }
            })
            .collect()
    };
    frame.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .style(Style::default().fg(text).bg(dialog_bg)),
        list_area,
    );
    repaint_overlay(frame, rect);
}

fn process_line(
    process: &ProcessInfo,
    selected: bool,
    width: usize,
    theme: Theme,
) -> Line<'static> {
    let marker = if selected {
        glyphs::current().pointer
    } else {
        " "
    };
    let (tag, color) = match process.status {
        ProcessStatus::Running => ("run ", composer_success(theme)),
        ProcessStatus::Exited => ("exit", composer_muted(theme)),
        ProcessStatus::Killed => ("kill", composer_warn(theme)),
        ProcessStatus::Failed => ("fail", composer_danger(theme)),
    };
    let code = process
        .exit_code
        .map(|code| format!(" ({code})"))
        .unwrap_or_default();
    let text = format!(
        "{marker} {tag}{code} {} {}",
        short_id(&process.id),
        process.command
    );
    let style = if selected {
        Style::default()
            .bg(composer_selection(theme))
            .fg(color)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(color)
    };
    Line::from(Span::styled(truncate(&text, width), style))
}

/// Tile `count` panes inside `area`. One pane is fullscreen, two split
/// vertically, three use a tall left pane plus two stacked on the right, and
/// everything else uses a near-square grid.
/// Adjacent panes share one line: the left pane owns the right border, and
/// each pane's top border separates it from the pane above. The prompt's top
/// border closes the transcript, so panes never draw their own bottom edge;
/// this keeps the conversation and input box one line apart instead of two.
fn pane_borders(areas: &[Rect], index: usize) -> Borders {
    let Some(rect) = areas.get(index).copied() else {
        let mut borders = Borders::ALL;
        borders.remove(Borders::BOTTOM);
        return borders;
    };
    let overlaps = |a_start: u16, a_len: u16, b_start: u16, b_len: u16| {
        a_start < b_start.saturating_add(b_len) && b_start < a_start.saturating_add(a_len)
    };

    let mut borders = Borders::ALL;
    borders.remove(Borders::BOTTOM);
    for (other_index, other) in areas.iter().enumerate() {
        if other_index == index {
            continue;
        }
        let left_neighbour = other.x.saturating_add(other.width) == rect.x
            && overlaps(other.y, other.height, rect.y, rect.height);
        if left_neighbour {
            borders.remove(Borders::LEFT);
        }
    }
    borders
}

/// All-columns layout: every pane sits in one row of columns filling the
/// full height, with geometrically shrinking widths from left to right
/// (weights 2^(n-1), 2^(n-2), ..., 1). Column boundaries are rounded
/// cumulatively so the widths always sum to `area.width`; every visible
/// column keeps at least 1 cell (extra panes beyond `area.width` are dropped,
/// since one cell cannot be split further).
fn columns_pane_rects(area: Rect, count: usize) -> Vec<Rect> {
    if count == 0 {
        return Vec::new();
    }
    if count == 1 {
        return vec![area];
    }
    let width = usize::from(area.width);
    if width == 0 {
        return (0..count)
            .map(|_| Rect::new(area.x, area.y, 0, area.height))
            .collect();
    }
    let visible = count.min(width);
    let mut widths = vec![0usize; visible];
    if visible <= 40 {
        // u64 holds 2^40, so the exact geometric weights fit without overflow.
        let total: u64 = (1u64 << visible) - 1;
        let mut cumulative = 0u64;
        let mut previous_end = 0usize;
        for (index, width_slot) in widths.iter_mut().enumerate() {
            let weight = 1u64 << (visible - 1 - index);
            cumulative += weight;
            let end = ((width as u64 * cumulative + total / 2) / total) as usize;
            *width_slot = end - previous_end;
            previous_end = end;
        }
    } else {
        // Pathological column counts: one cell each, and the remainder goes
        // to the widest (leftmost) column so every column still fits.
        widths.fill(1);
        widths[0] += width - visible;
    }
    // Every visible column must keep at least one cell. When rounding leaves a
    // trailing column empty, shrink the widest earlier column that can spare
    // it (leftmost first), never letting any column drop below 1.
    for index in 0..visible {
        while widths[index] == 0 {
            let Some(donor) = (0..index).find(|&earlier| widths[earlier] > 1) else {
                break;
            };
            widths[donor] -= 1;
            widths[index] += 1;
        }
    }
    let mut rects = Vec::with_capacity(visible);
    let mut x = u32::from(area.x);
    for width_slot in widths {
        rects.push(Rect::new(x as u16, area.y, width_slot as u16, area.height));
        x += width_slot as u32;
    }
    rects
}

fn layout_pane_rects(layout: PaneLayout, area: Rect, count: usize) -> Vec<Rect> {
    match layout {
        PaneLayout::Horizontal => horizontal_pane_rects(area, count),
        PaneLayout::Fibonacci => fibonacci_pane_rects(area, count),
        PaneLayout::FibonacciDiagonal => fibonacci_diagonal_pane_rects(area, count),
        PaneLayout::Grid => grid_pane_rects(area, count),
        PaneLayout::StackHori => stack_pane_rects(area, count, true, false),
        PaneLayout::StackVert => stack_pane_rects(area, count, false, false),
        PaneLayout::Buttom => stack_pane_rects(area, count, false, true),
        PaneLayout::Hacker => hacker_pane_rects(area, count),
        PaneLayout::Columns => columns_pane_rects(area, count),
        PaneLayout::Tabby => vec![area],
    }
}

/// Order panes are painted in. Cascading cards overlap, so the focused pane
/// goes last to stay on top; the other layouts are disjoint and keep their
/// stable order.
fn pane_draw_order(layout: PaneLayout, mut indices: Vec<usize>, focused: usize) -> Vec<usize> {
    if layout == PaneLayout::Hacker {
        if let Some(position) = indices.iter().position(|index| *index == focused) {
            let focused = indices.remove(position);
            indices.push(focused);
        }
    }
    indices
}

/// One column, with the first pane taking over half the height.
fn horizontal_pane_rects(area: Rect, count: usize) -> Vec<Rect> {
    match count {
        0 => Vec::new(),
        1 => vec![area],
        _ => {
            let rest = count - 1;
            let height = area.height as usize;
            // Keep the first pane at its normal 55% share regardless of how
            // many panes are open. The panes below split the remainder and
            // compact to title-only rows when space is short.
            let first = if height >= count * 2 {
                (height * 55 / 100).max(1).min(height.saturating_sub(rest))
            } else if height >= count {
                // Too short for a 55% first pane; distribute evenly and give
                // the remainder to the first pane.
                height / count + height % count
            } else {
                // More panes than rows: show the first pane and whatever fits.
                height
            };
            let mut constraints = Vec::with_capacity(count);
            constraints.push(Constraint::Length(first as u16));
            constraints.extend((0..rest).map(|_| Constraint::Fill(1)));
            Layout::vertical(constraints).split(area).to_vec()
        }
    }
}

/// Spiral tiling: each pane takes a slice of the remaining rectangle. Cuts
/// cycle left, top, right, bottom and every split halves the remaining
/// rectangle, so the first pane gets a full-height half and the rest spiral
/// inward.
fn fibonacci_pane_rects(area: Rect, count: usize) -> Vec<Rect> {
    if count == 0 {
        return Vec::new();
    }
    let mut rects = Vec::with_capacity(count);
    let mut remaining = area;
    for index in 0..count {
        if index + 1 == count {
            rects.push(remaining);
            break;
        }
        let (vertical, take_second) = match index % 4 {
            0 => (true, false),
            1 => (false, false),
            2 => (true, true),
            _ => (false, true),
        };
        let parts = if vertical {
            Layout::horizontal([Constraint::Percentage(50), Constraint::Percentage(50)])
                .split(remaining)
        } else {
            Layout::vertical([Constraint::Percentage(50), Constraint::Percentage(50)])
                .split(remaining)
        };
        if take_second {
            rects.push(parts[1]);
            remaining = parts[0];
        } else {
            rects.push(parts[0]);
            remaining = parts[1];
        }
    }
    rects
}

/// Fibonacci-diagonal tiling: the other half of the fibonacci pair. Each pane
/// takes the top-left half of the remaining rectangle and the last pane fills
/// what is left, so panes step toward the bottom-right instead of spiraling
/// around it.
fn fibonacci_diagonal_pane_rects(area: Rect, count: usize) -> Vec<Rect> {
    if count == 0 {
        return Vec::new();
    }
    let mut rects = Vec::with_capacity(count);
    let mut remaining = area;
    for index in 0..count {
        if index + 1 == count {
            rects.push(remaining);
            break;
        }
        let parts = if index % 2 == 0 {
            Layout::horizontal([Constraint::Percentage(50), Constraint::Percentage(50)])
                .split(remaining)
        } else {
            Layout::vertical([Constraint::Percentage(50), Constraint::Percentage(50)])
                .split(remaining)
        };
        rects.push(parts[0]);
        remaining = parts[1];
    }
    rects
}

/// void's `layout_grid`: `ceil(sqrt(n))` columns, `ceil(n / columns)` rows, and
/// the grid centred in the body. When the last row is partial its panes are
/// shifted right to centre them under the full grid.
fn grid_pane_rects(area: Rect, count: usize) -> Vec<Rect> {
    if count == 0 {
        return Vec::new();
    }
    let n = count as u32;
    let mut cols = 1u32;
    while cols * cols < n {
        cols += 1;
    }
    let rows = n.div_ceil(cols);
    let width = u32::from(area.width);
    let height = u32::from(area.height);
    let cell_w = width / cols;
    let cell_h = height / rows;
    let offset_x = (width - cols * cell_w) / 2;
    let offset_y = (height - rows * cell_h) / 2;
    let mut rects = Vec::with_capacity(count);
    for i in 0..n {
        let mut x = u32::from(area.x) + offset_x + (i % cols) * cell_w;
        let y = u32::from(area.y) + offset_y + (i / cols) * cell_h;
        // Centre a partial last row under the columns above it.
        if i >= cols * (rows - 1) && n != cols * rows {
            let empty = cols - n % cols;
            x += ((cell_w + offset_x) * empty) / 2;
        }
        rects.push(Rect::new(x as u16, y as u16, cell_w as u16, cell_h as u16));
    }
    rects
}

/// Share of the body the master pane takes above the stack.
const STACK_MASTER_PERCENT: u16 = 50;

/// void's `layout_stack_hori` / `layout_stack_vert`: one master pane across
/// one edge, then the remaining panes split the space on the other side.
/// `rows` stacks them vertically with a full-width row each; otherwise they
/// sit side by side in columns. `master_bottom` moves the master pane below
/// the row, keeping it first in the pane order.
fn stack_pane_rects(area: Rect, count: usize, rows: bool, master_bottom: bool) -> Vec<Rect> {
    if count == 0 {
        return Vec::new();
    }
    if count == 1 {
        return vec![area];
    }
    let master_height = if area.height == 0 {
        0
    } else {
        ((u32::from(area.height) * u32::from(STACK_MASTER_PERCENT) / 100) as u16)
            .max(1)
            .min(area.height)
    };
    let stack_height = area.height.saturating_sub(master_height);
    let (master_y, stack_top) = if master_bottom {
        (area.y.saturating_add(stack_height), area.y)
    } else {
        (area.y, area.y.saturating_add(master_height))
    };
    let slaves = count - 1;
    let mut rects = Vec::with_capacity(count);
    rects.push(Rect::new(area.x, master_y, area.width, master_height));
    // Hand the rounding remainder to the last pane, like void's running
    // `(size - used) / remaining` split. Rows split the stack height, columns
    // split the body width.
    let total = if rows { stack_height } else { area.width };
    let mut position = if rows { stack_top } else { area.x };
    let mut left = total;
    for index in 0..slaves {
        let remaining = (slaves - index) as u16;
        let size = left / remaining;
        if rows {
            rects.push(Rect::new(area.x, position, area.width, size));
        } else {
            rects.push(Rect::new(position, stack_top, size, stack_height));
        }
        position = position.saturating_add(size);
        left = left.saturating_sub(size);
    }
    rects
}

/// Share of the body each hacker card occupies, in percent.
const HACKER_CARD_PERCENT: i32 = 80;

/// dwm's `layout_hacker`: each pane is a card four fifths of the body wide
/// and tall. The newest card sits near the top-left and older cards cascade
/// back toward it, step by step; a card whose cascade would leave the body
/// snaps to the center so nothing is drawn off screen.
fn hacker_pane_rects(area: Rect, count: usize) -> Vec<Rect> {
    if count == 0 {
        return Vec::new();
    }
    let width = i32::from(area.width);
    let height = i32::from(area.height);
    let card_width = (width * HACKER_CARD_PERCENT / 100).max(4).min(width);
    let card_height = (height * HACKER_CARD_PERCENT / 100).max(1).min(height);
    let left = i32::from(area.x);
    let top = i32::from(area.y);
    let center_x = left + (width - card_width) / 2;
    let center_y = top + (height - card_height) / 2;
    let initial_x = left + (width / 100).max(1);
    let initial_y = top + (height / 100).max(1);
    let step_x = (width / 32).max(1);
    let step_y = (height / 32).max(1);
    (0..count)
        .map(|index| {
            let back = (count - index - 1) as i32;
            let mut x = initial_x + back * step_x;
            let mut y = initial_y + back * step_y;
            if y + card_height > top + height || x + card_width > left + width {
                x = center_x;
                y = center_y;
            }
            Rect::new(
                x.max(left) as u16,
                y.max(top) as u16,
                card_width as u16,
                card_height as u16,
            )
        })
        .collect()
}

/// Line index where each hunk starts in the review body.
fn review_unified_hunk_offsets(approval: &PendingApproval) -> Vec<usize> {
    let mut offsets = Vec::with_capacity(approval.hunks.len());
    let mut line = 0;
    for hunk in &approval.hunks {
        offsets.push(line);
        line += hunk.lines.len().max(1);
    }
    offsets
}

/// Number of lines the unified fallback renders.
fn review_unified_total(approval: &PendingApproval) -> usize {
    if approval.hunks.is_empty() {
        approval
            .diff
            .as_deref()
            .map(|diff| diff.lines().count())
            .unwrap_or(0)
    } else {
        approval
            .hunks
            .iter()
            .map(|hunk| hunk.lines.len().max(1))
            .sum()
    }
}

/// Hand the terminal to `$VISUAL`/`$EDITOR` (default `nvim`) and return to the
/// alternate screen. The caller sets `force_clear` so ratatui repaints.
fn run_editor(path: &std::path::Path) -> anyhow::Result<()> {
    let editor = std::env::var("VISUAL")
        .or_else(|_| std::env::var("EDITOR"))
        .unwrap_or_else(|_| "nvim".to_string());
    let mut parts = editor.split_whitespace();
    let program = parts.next().unwrap_or("nvim");
    let mut command = std::process::Command::new(program);
    command.args(parts).arg(path);
    run_with_terminal(&mut command)
}

/// Hand the terminal to `command` and take it back when it exits, so an editor
/// or an interactive rebase can drive the screen. The caller sets `force_clear`
/// so ratatui repaints afterwards.
fn run_with_terminal(command: &mut std::process::Command) -> anyhow::Result<()> {
    use crossterm::terminal::{disable_raw_mode, enable_raw_mode};
    use std::io::Write;

    let mut stdout = std::io::stdout();
    disable_raw_mode().ok();
    crate::tui::leave_screen(&mut stdout).ok();
    stdout.flush().ok();
    let status = command.status();
    enable_raw_mode().ok();
    // Every mode comes back, not just the alternate screen: the child turns
    // off the ones it does not know (nvim clears mouse reporting on exit), so
    // restoring a subset would leave the wheel and key-up reports dead for the
    // rest of the session.
    crate::tui::enter_screen(&mut stdout).ok();
    stdout.flush().ok();
    match status {
        Ok(status) if status.success() => Ok(()),
        Ok(status) => Err(anyhow::anyhow!("editor exited with {status}")),
        Err(err) => Err(anyhow::anyhow!(
            "cannot launch {}: {err}",
            command.get_program().to_string_lossy()
        )),
    }
}

/// Risk label for an approval card (DESIGN 9.3): shell commands are called
/// out separately from workspace writes and read-only tools.
fn risk_level_color(level: &str, theme: Theme) -> Color {
    match level.to_ascii_uppercase().as_str() {
        "LOW" => composer_success(theme),
        "MEDIUM" => composer_warn(theme),
        "HIGH" | "CRITICAL" => composer_danger(theme),
        _ => composer_warn(theme),
    }
}

fn approval_risk(tool: &str, theme: Theme) -> (&'static str, Color) {
    match tool {
        "exec_command" => ("shell", composer_danger(theme)),
        "apply_patch" => ("workspace-write", composer_warn(theme)),
        "spawn_agent" => ("agent", composer_accent(theme)),
        _ => ("read", composer_success(theme)),
    }
}

/// Map `Ctrl-N`/`Ctrl-P` (and the vim `Ctrl-J`/`Ctrl-K`) onto plain `j`/`k`
/// for list overlays whose letters already mean next/previous.
fn next_prev_key(key: KeyEvent) -> KeyEvent {
    if !key.modifiers.contains(KeyModifiers::CONTROL) {
        return key;
    }
    match key.code {
        KeyCode::Char('n') | KeyCode::Char('j') => {
            KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE)
        }
        KeyCode::Char('p') | KeyCode::Char('k') => {
            KeyEvent::new(KeyCode::Char('k'), KeyModifiers::NONE)
        }
        _ => key,
    }
}

/// Step a list cursor by `delta`, wrapping past either end. Picker-style
/// overlays browse as a cycle: after the last row comes the first one, and
/// `k`/`p` on the first row lands on the last.
fn wrap_step(current: usize, len: usize, delta: isize) -> usize {
    if len == 0 {
        return 0;
    }
    (current.min(len - 1) as isize + delta).rem_euclid(len as isize) as usize
}

/// Nearest selectable row at or after `target`, walking in `direction` (and
/// wrapping) past command-palette category headers.
fn selectable_after(selectable: &[bool], target: isize, direction: isize) -> usize {
    let len = selectable.len();
    if len == 0 {
        return 0;
    }
    let step = if direction < 0 { -1 } else { 1 };
    let mut pos = target.rem_euclid(len as isize);
    for _ in 0..len {
        if selectable[pos as usize] {
            return pos as usize;
        }
        pos = (pos + step).rem_euclid(len as isize);
    }
    pos as usize
}

impl App {
    fn draw_approval_card(&mut self, frame: &mut Frame, area: Rect, index: usize) {
        let theme = self.theme;
        let dialog_bg = dialog_background(theme);
        if area.width < 24 || area.height < 6 {
            return;
        }
        // Borrowed, not copied: `views`, `approvals` and `diff_rows` are
        // disjoint fields, so the key can stay a slice of the pane's id while
        // the parse cache is refilled.
        let session_id = self.views[index].session.id.as_str();
        if !self.approvals.contains_key(session_id) {
            return;
        }
        let cache_current = self
            .diff_rows
            .as_ref()
            .is_some_and(|cache| cache.rev == self.approval_rev && cache.session == session_id);
        if !cache_current {
            self.diff_rows = self
                .approvals
                .get(session_id)
                .map(|approval| DiffRowsCache {
                    rev: self.approval_rev,
                    session: session_id.to_string(),
                    rows: crate::tui::diff::rows(&approval.hunks, approval.diff.as_deref()),
                });
        }
        let Some(approval) = self.approvals.get(session_id) else {
            return;
        };
        let rows = self
            .diff_rows
            .as_ref()
            .map(|cache| cache.rows.as_slice())
            .unwrap_or(&[]);
        let file_change = transcript::is_file_change_tool(&approval.tool);
        let actions = approval.actions();
        let cursor = approval.cursor.min(actions.len().saturating_sub(1));
        let inner = area.width.saturating_sub(4) as usize;
        let side_by_side = (!rows.is_empty())
            .then(|| {
                super::diff::DiffRenderer::new(
                    rows,
                    inner,
                    approval.path.as_deref().unwrap_or(""),
                    theme,
                    "",
                    dialog_bg,
                )
            })
            .flatten();
        let diff_len = if side_by_side.is_some() {
            rows.len()
        } else {
            approval.diff.as_deref().unwrap_or("").lines().count()
        };
        // The summary can be a full shell command. Wrap it instead of cutting it
        // off, but keep the action list and hint on screen. The daemon prefixes
        // new approvals with `[RISK]`; older/restored cards fall back to the tool
        // heuristic.
        let (risk, risk_color, body) = match approval
            .summary
            .strip_prefix('[')
            .and_then(|rest| rest.split_once("] "))
        {
            Some((level, body)) => (level, risk_level_color(level, theme), body),
            None => {
                let (risk, color) = approval_risk(&approval.tool, theme);
                (risk, color, approval.summary.as_str())
            }
        };
        let risk_label = format!("  [{risk}]");
        let prefix_width = 2; // `⚠ ` or `! `
        let body_width = inner
            .saturating_sub(prefix_width + glyphs::width(risk_label.as_str()))
            .max(8);
        let mut summary_lines = wrap_text(body, body_width);
        let max_height = area.height.saturating_sub(1) as usize;
        let capacity = max_height.saturating_sub(2); // rows inside the borders
        let hint_rows = 1;
        // The summary can be a full shell command. Wrap it, but never let it push
        // the action list or hint off the card.
        let summary_cap = capacity.saturating_sub(actions.len() + hint_rows).max(1);
        if summary_lines.len() > summary_cap {
            summary_lines.truncate(summary_cap.saturating_sub(1));
            summary_lines.push("…".to_string());
        }
        let summary_rows = summary_lines.len();
        // On a short pane, scroll the action list instead of clipping the
        // highlighted row. The diff only gets space after all actions fit.
        let action_rows = actions
            .len()
            .min(capacity.saturating_sub(summary_rows + hint_rows))
            .max(1);
        let action_start = if action_rows >= actions.len() {
            0
        } else {
            cursor
                .saturating_sub(action_rows.saturating_sub(1))
                .min(actions.len().saturating_sub(action_rows))
        };
        let diff_budget = capacity.saturating_sub(summary_rows + action_rows + hint_rows);
        // An error the patch would introduce is the reason to stop reading the
        // diff, so it claims rows before the diff does instead of scrolling
        // away with it.
        let diagnostic_rows = if approval.diagnostics.is_empty() {
            0
        } else {
            (approval.diagnostics.len() + 1).min(diff_budget)
        };
        let diff_budget = diff_budget.saturating_sub(diagnostic_rows);
        let diff_reserve = usize::from(diff_len > 0 && diff_budget > 0);
        // File changes use the whole review budget: the card is the primary
        // vimdiff-style view for apply_patch. Other tools keep the
        // compact 8-row preview so a long command result does not take over.
        let max_diff = diff_budget.saturating_sub(diff_reserve);
        let max_diff = if file_change {
            max_diff
        } else {
            max_diff.min(8)
        };
        let shown = diff_len.min(max_diff);
        let truncated = diff_len > shown && diff_budget > 0;
        // Leave the pane's title row visible and never underflow `y` on a pane
        // that starts at the top of the screen.
        let content_rows = summary_rows
            + action_rows
            + shown
            + usize::from(truncated)
            + diagnostic_rows
            + hint_rows;
        let height = (content_rows + 2).min(max_height).max(3) as u16;
        let rect = Rect {
            x: area.x + 1,
            y: area.y + area.height - height - 1,
            width: area.width.saturating_sub(2),
            height,
        };
        clear_overlay(frame, rect);
        frame.render_widget(Block::default().style(Style::default().bg(dialog_bg)), rect);

        let mut lines = Vec::with_capacity(content_rows);
        for (index, summary) in summary_lines.into_iter().enumerate() {
            let mut spans = Vec::new();
            if index == 0 {
                spans.push(Span::styled(
                    glyphs::pick("⚠ ", "! "),
                    Style::default()
                        .fg(composer_warn(theme))
                        .add_modifier(Modifier::BOLD),
                ));
                spans.push(Span::styled(
                    summary,
                    Style::default().fg(composer_warn(theme)),
                ));
                spans.push(Span::styled(
                    risk_label.clone(),
                    Style::default().fg(risk_color),
                ));
            } else {
                spans.push(Span::raw("  "));
                spans.push(Span::styled(
                    summary,
                    Style::default().fg(composer_warn(theme)),
                ));
            }
            lines.push(Line::from(spans));
        }
        if let Some(mut renderer) = side_by_side {
            let cache_hit = self.card_diff.as_ref().is_some_and(|cache| {
                cache.rev == self.approval_rev
                    && cache.session == session_id
                    && cache.width == inner
                    && cache.theme == theme
                    && cache.shown == shown
            });
            if !cache_hit {
                let rendered = renderer.render(&rows[..rows.len().min(shown)], false, &[], 0);
                self.card_diff = Some(CardDiffCache {
                    rev: self.approval_rev,
                    session: session_id.to_string(),
                    width: inner,
                    theme,
                    shown,
                    lines: rendered,
                });
            }
            if let Some(cache) = self.card_diff.as_ref() {
                lines.extend(cache.lines.iter().cloned());
            }
        } else {
            for line in approval.diff.as_deref().unwrap_or("").lines().take(shown) {
                lines.push(Line::from(Span::styled(
                    truncate(line, inner),
                    diff_line_style(line, theme),
                )));
            }
        }
        if truncated {
            lines.push(Line::from(Span::styled(
                "… diff truncated",
                Style::default().fg(composer_muted(theme)),
            )));
        }
        // Errors the patch would introduce. Shown as the language server reads
        // the post-patch buffer, so the count is what the write would add, not
        // what the file already had.
        if diagnostic_rows > 0 {
            let count = approval.diagnostics.len();
            lines.push(Line::from(Span::styled(
                truncate(
                    &format!(
                        "{} this patch introduces {count} error{}",
                        glyphs::current().failed,
                        if count == 1 { "" } else { "s" }
                    ),
                    inner,
                ),
                Style::default()
                    .fg(composer_danger(theme))
                    .add_modifier(Modifier::BOLD),
            )));
            for diagnostic in approval.diagnostics.iter().take(diagnostic_rows - 1) {
                let path = diagnostic
                    .path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("?");
                lines.push(Line::from(Span::styled(
                    truncate(
                        &format!("  {path}:{}: {}", diagnostic.line + 1, diagnostic.message),
                        inner,
                    ),
                    Style::default().fg(composer_danger(theme)),
                )));
            }
        }
        let selected_bg = composer_warn(theme);
        let selected_style = Style::default()
            .fg(badge_text_color(selected_bg))
            .bg(selected_bg)
            .add_modifier(Modifier::BOLD);
        for (index, action) in actions
            .iter()
            .enumerate()
            .skip(action_start)
            .take(action_rows)
        {
            let check = if index == cursor { "x" } else { " " };
            let mut text = format!("- [{check}] {}", approval.action_label(*action));
            if index == 0 {
                text.push_str("  ★ recommended");
            }
            let text = truncate(&text, inner);
            let style = if index == cursor {
                selected_style
            } else {
                Style::default().fg(approval_action_color(*action, theme))
            };
            lines.push(Line::from(Span::styled(pad_to(&text, inner), style)));
        }
        lines.push(Line::from(Span::styled(
            truncate(
                "Ctrl-J/K or j/k select · Enter confirm · 1-9 jump · y/n · x cancel",
                inner,
            ),
            Style::default().fg(composer_muted(theme)),
        )));

        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(composer_warn(theme)))
            .title(format!(" approval · {} ", approval.tool));
        frame.render_widget(
            Paragraph::new(lines)
                .block(block)
                .style(Style::default().bg(dialog_bg)),
            rect,
        );
    }
}

fn approval_action_color(action: ApprovalAction, theme: Theme) -> Color {
    match action {
        ApprovalAction::Approve | ApprovalAction::Always => composer_success(theme),
        ApprovalAction::Deny | ApprovalAction::Reason => composer_danger(theme),
        ApprovalAction::Review | ApprovalAction::Open | ApprovalAction::Edit => {
            composer_accent(theme)
        }
    }
}

/// Render an `ask_user` question as a keyboard-driven option picker.
fn draw_input_card(frame: &mut Frame, area: Rect, pending: &PendingInput, theme: Theme) {
    let dialog_bg = dialog_background(theme);
    if area.width < 24 || area.height < 6 {
        return;
    }
    let tab = pending.tab.min(pending.questions.len().saturating_sub(1));
    let Some(question) = pending.questions.get(tab) else {
        return;
    };
    let rows = question.options.len() + 1;
    // Borders + tabs + prompt + rows + help.
    let height = (rows + 5)
        .min(area.height.saturating_sub(1) as usize)
        .max(5) as u16;
    let rect = Rect {
        x: area.x + 1,
        y: area.y + area.height - height - 1,
        width: area.width.saturating_sub(2),
        height,
    };
    clear_overlay(frame, rect);
    frame.render_widget(Block::default().style(Style::default().bg(dialog_bg)), rect);
    let inner = rect.width.saturating_sub(2) as usize;
    let cursor = pending.cursors[tab].min(rows.saturating_sub(1));
    let accent = composer_accent(theme);
    let selected_style = if matches!(accent, Color::Rgb(..)) {
        Style::default()
            .fg(badge_text_color(accent))
            .bg(accent)
            .add_modifier(Modifier::BOLD)
    } else {
        // Transparent palettes keep the terminal background and mark the
        // selection with the same low-contrast fill as other lists.
        Style::default()
            .fg(composer_text(theme))
            .bg(composer_selection(theme))
            .add_modifier(Modifier::BOLD)
    };

    // One tab per question, marked with the answer state so a multi-question
    // request shows progress at a glance.
    let mut tabs = Vec::new();
    for (index, item) in pending.questions.iter().enumerate() {
        let mark = match &pending.answers[index] {
            Some(_) => "✓",
            None => "·",
        };
        let label = format!(" {mark} {} ", truncate(&item.header, 16));
        let style = if index == tab {
            selected_style
        } else if pending.answers[index].is_some() {
            Style::default().fg(composer_success(theme))
        } else {
            Style::default().fg(composer_muted(theme))
        };
        tabs.push(Span::styled(label, style));
    }
    let mut lines = vec![
        Line::from(tabs),
        Line::from(vec![
            Span::styled(
                "? ",
                Style::default()
                    .fg(composer_accent(theme))
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                truncate(&question.question, inner.saturating_sub(2)),
                Style::default().fg(composer_warn(theme)),
            ),
        ]),
    ];
    // Small panes clip the card; keep the highlighted row visible instead of
    // always rendering the first N rows.
    let visible = (height as usize).saturating_sub(5).max(1);
    let start = cursor.saturating_sub(visible.saturating_sub(1));
    for (index, option) in question
        .options
        .iter()
        .enumerate()
        .skip(start)
        .take(visible)
    {
        let check = if index == cursor { "x" } else { " " };
        let mut text = format!("- [{check}] {}", option.label);
        if let Some(description) = option
            .description
            .as_deref()
            .map(str::trim)
            .filter(|description| !description.is_empty())
        {
            text.push_str(" — ");
            text.push_str(description);
        }
        if index == 0 {
            text.push_str("  ★ recommended");
        }
        let text = truncate(&text, inner);
        let style = if index == cursor {
            selected_style
        } else if index == 0 {
            Style::default().fg(composer_success(theme))
        } else {
            Style::default()
        };
        lines.push(Line::from(Span::styled(pad_to(&text, inner), style)));
    }
    // The synthetic free-form row is always last.
    let other_index = question.options.len();
    if other_index >= start && other_index < start + visible {
        let editing = pending.editing && other_index == cursor;
        let value = pending.other[tab].trim();
        let mut text = if value.is_empty() {
            "- [ ] Other…".to_string()
        } else {
            format!("- [ ] Other: {value}")
        };
        if editing {
            text.push_str(glyphs::current().caret);
        }
        let text = truncate(&text, inner);
        let style = if other_index == cursor {
            selected_style
        } else {
            Style::default().fg(composer_muted(theme))
        };
        lines.push(Line::from(Span::styled(pad_to(&text, inner), style)));
    }
    lines.push(Line::from(Span::styled(
        truncate(
            if pending.editing {
                "type answer · Enter confirm · Esc cancel"
            } else {
                "Tab switch · j/k select · Enter answer · 1-3 jump · x cancel"
            },
            inner,
        ),
        Style::default().fg(composer_muted(theme)),
    )));

    let title = if pending.questions.len() > 1 {
        format!(" questions {}/{} ", tab + 1, pending.questions.len())
    } else {
        " question ".to_string()
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(composer_accent(theme)))
        .title(title);
    frame.render_widget(
        Paragraph::new(lines)
            .block(block)
            .style(Style::default().bg(dialog_bg)),
        rect,
    );
}

/// Pad a single-line string with spaces to `width` terminal cells.
fn pad_to(text: &str, width: usize) -> String {
    glyphs::pad(text, width)
}

fn diff_line_style(line: &str, theme: Theme) -> Style {
    let depth = theme::depth();
    if line.starts_with("@@") {
        Style::default().fg(theme.slot_color(theme::Slot::Accent, depth))
    } else if line.starts_with("+++") || line.starts_with("---") {
        Style::default().fg(theme.slot_color(theme::Slot::TextMuted, depth))
    } else if line.starts_with('+') {
        Style::default().fg(theme.slot_color(theme::Slot::DiffAddFg, depth))
    } else if line.starts_with('-') {
        Style::default().fg(theme.slot_color(theme::Slot::DiffDeleteFg, depth))
    } else {
        Style::default().fg(theme.slot_color(theme::Slot::Text, depth))
    }
}

/// Draw the query row and separator shared by the theme picker and help/keys.
/// Returns the remaining area for results.
fn draw_search_field(
    frame: &mut Frame,
    area: Rect,
    query: &str,
    accent: Color,
    text: Color,
    muted: Color,
    dialog_bg: Color,
) -> Rect {
    let chunks = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(0),
    ])
    .split(area);
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(glyphs::pick("❯ ", "> "), Style::default().fg(accent)),
            Span::styled(query.to_string(), Style::default().fg(text)),
        ]))
        .style(Style::default().bg(dialog_bg)),
        chunks[0],
    );
    frame.render_widget(
        Paragraph::new(glyphs::repeat_to(
            glyphs::current().rule,
            chunks[1].width as usize,
        ))
        .style(Style::default().fg(muted).bg(dialog_bg)),
        chunks[1],
    );
    chunks[2]
}

/// Shared size for searchable popups such as the theme picker and help/keys.
fn search_dialog_rect(area: Rect) -> Rect {
    search_dialog_rect_for(area, None)
}

/// A dialog that shrinks to `rows` instead of taking the usual 70% of the
/// screen. Used by short lists such as the message-action menu.
fn search_dialog_rect_fitting(area: Rect, rows: usize) -> Rect {
    search_dialog_rect_for(area, Some(rows))
}

fn search_dialog_rect_for(area: Rect, rows: Option<usize>) -> Rect {
    // Leave at least one cell of margin around the dialog when the screen can
    // afford it, so the outer border is never flush with the terminal edge
    // where a status line or a clipped corner could hide it.
    let max_width = area.width.saturating_sub(2).max(3.min(area.width));
    let max_height = area.height.saturating_sub(2).max(3.min(area.height));
    let width = (area.width as u32 * 8 / 10)
        .max(44)
        .min(u32::from(max_width)) as u16;
    let mut height = (area.height as u32 * 7 / 10)
        .max(12)
        .min(u32::from(max_height)) as u16;
    if let Some(rows) = rows {
        // Two borders, the search line, its separator and the hint row take
        // five rows.
        let needed = rows.saturating_add(5).min(max_height as usize) as u16;
        height = height.min(needed);
    }
    centered(area, width, height)
}

fn centered(area: Rect, width: u16, height: u16) -> Rect {
    let x = area.x + area.width.saturating_sub(width) / 2;
    let y = area.y + area.height.saturating_sub(height) / 2;
    Rect {
        x,
        y,
        width: width.min(area.width),
        height: height.min(area.height),
    }
}

/// Clear an overlay rectangle without leaving half of a wide glyph behind on
/// the edge it shares with the content underneath.
///
/// A CJK grapheme just left of the dialog has its second cell inside the
/// cleared rect. Clearing only the inside half leaves the leading cell in the
/// buffer (and on the terminal), so the terminal keeps drawing the wide glyph
/// across the border cell and the border disappears. Turning that leading cell
/// into a plain space first makes the terminal erase the glyph cleanly.
fn clear_overlay(frame: &mut Frame, rect: Rect) {
    let area = frame.area().intersection(rect);
    if area.is_empty() {
        return;
    }
    let buffer = frame.buffer_mut();
    let buffer_area = *buffer.area();
    if area.left() > buffer_area.left() {
        let x = area.left() - 1;
        for y in area.top()..area.bottom() {
            let cell = &mut buffer[(x, y)];
            if cell.cell_width() > 1 {
                cell.set_symbol(" ");
            }
        }
    }
    frame.render_widget(Clear, rect);
}

/// Drop the always-update hints an overlay left in the previous frame. The
/// hints live in ratatui's double buffer, so without this pass a closed popup
/// would keep forcing its old rectangle through the diff forever.
fn clear_repaint_hints(frame: &mut Frame) {
    let area = frame.area();
    let buffer = frame.buffer_mut();
    for y in area.top()..area.bottom() {
        for x in area.left()..area.right() {
            let cell = &mut buffer[(x, y)];
            if cell.diff_option == CellDiffOption::AlwaysUpdate {
                cell.set_diff_option(CellDiffOption::None);
            }
        }
    }
}

/// Re-send every cell an overlay owns on the next diff, even the unchanged
/// ones. Ratatui trusts its previous buffer, but the terminal can disagree:
/// the image pipeline paints over cells with escape sequences and some
/// terminals keep stale glyphs where a popup was drawn, which showed up as
/// transcript text leaking through a picker's border. Cells already claimed by
/// an external renderer (the image placeholders) keep their own option so the
/// image inside a preview survives.
fn repaint_overlay(frame: &mut Frame, rect: Rect) {
    let area = frame.area().intersection(rect);
    if area.is_empty() {
        return;
    }
    let buffer = frame.buffer_mut();
    for y in area.top()..area.bottom() {
        for x in area.left()..area.right() {
            let cell = &mut buffer[(x, y)];
            if cell.diff_option == CellDiffOption::None {
                cell.set_diff_option(CellDiffOption::AlwaysUpdate);
            }
        }
    }
}

fn short_id(id: &str) -> &str {
    id.get(..8).unwrap_or(id)
}

/// Compact age for a worker tile: `42s`, `3m`, `1h`.
fn short_elapsed(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3_600 {
        format!("{}m", secs / 60)
    } else {
        format!("{}h", secs / 3_600)
    }
}

/// Cheap identity of the queued prompts for [`TailKey`].
///
/// A parked prompt is never edited in place: it is appended, struck through by
/// a cancel, or dropped. Length, the cancelled count and the last prompt's text
/// length therefore change on every transition the tail renders, while costing
/// three integers instead of copying every queued string per frame.
fn queued_fingerprint(queued: &[transcript::QueuedPrompt]) -> (usize, usize, usize) {
    (
        queued.len(),
        queued.iter().filter(|prompt| prompt.cancelled).count(),
        queued.last().map(|prompt| prompt.text.len()).unwrap_or(0),
    )
}

/// A prompt run, highlighted while the visual selection covers it.
fn selection_span(text: String, selected: bool, theme: Theme) -> Span<'static> {
    if selected {
        Span::styled(
            text,
            Style::default()
                .fg(composer_text(theme))
                .bg(composer_selection(theme)),
        )
    } else {
        Span::raw(text)
    }
}

/// `provider/model` -> `model`, keeping the banner short.
fn short_model(model: &str) -> &str {
    let model = match model.rsplit_once('#') {
        Some((base, "none")) => base,
        _ => model,
    };
    model
        .rsplit_once('/')
        .map(|(_, tail)| tail)
        .unwrap_or(model)
}

/// Split `model#variant` into its routing id and reasoning variant.
fn split_model_variant(selection: &str) -> (&str, Option<&str>) {
    match selection.rsplit_once('#') {
        Some((id, variant)) if !variant.is_empty() => (id, Some(variant)),
        _ => (selection, None),
    }
}

/// Compact completion state for the footer. Token totals and throughput stay
/// out of the status bar; usage is still recorded in the event log.
fn turn_summary(done: &TurnCompleted) -> String {
    match done.cost {
        Some(cost) => format!("idle · ${cost:.4}"),
        None => "idle".to_string(),
    }
}

/// Current git branch for `cwd`, or a short commit hash when HEAD is detached.
fn read_git_branch(cwd: &std::path::Path) -> Option<String> {
    let branch = git_stdout(cwd, &["rev-parse", "--abbrev-ref", "HEAD"])?;
    if branch == "HEAD" {
        return git_stdout(cwd, &["rev-parse", "--short", "HEAD"]).map(|sha| format!("@{sha}"));
    }
    Some(branch)
}

fn git_stdout(cwd: &std::path::Path, args: &[&str]) -> Option<String> {
    let output = std::process::Command::new("git")
        .args(args)
        .current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!text.is_empty()).then_some(text)
}

/// Replace a leading `$HOME` with `~`.
fn compact_path(path: &str) -> String {
    // `HOME` is not set on Windows, where the home directory comes from
    // `USERPROFILE`; `dirs` checks both and returns the same path the
    // session was created with.
    match dirs::home_dir() {
        Some(home) if !home.as_os_str().is_empty() => {
            let home = home.to_string_lossy();
            match path.strip_prefix(home.as_ref()) {
                // The remainder keeps the platform's separator; the status
                // bar always reads as a slash path.
                Some(rest) => format!("~{}", rest.replace('\\', "/")),
                None => path.to_string(),
            }
        }
        _ => path.to_string(),
    }
}

/// Clickable footer shown at the end of a child agent's transcript.
fn parent_link_line(theme: Theme) -> Line<'static> {
    let muted = composer_muted(theme);
    Line::from(vec![
        Span::styled("  ← ", Style::default().fg(muted)),
        Span::styled(
            "parent agent",
            Style::default()
                .fg(composer_accent(theme))
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(" · click to return", Style::default().fg(muted)),
    ])
}

/// Whether a transcript line is the clickable parent link.
fn is_parent_link(text: &str) -> bool {
    text.trim_start().starts_with("← parent agent")
}

/// Schemes a click may hand to the desktop opener. Relative paths and any
/// other scheme stay inert so a rendered document cannot launch commands.
fn is_openable_url(url: &str) -> bool {
    let url = url.trim().to_ascii_lowercase();
    ["http://", "https://", "mailto:", "file://"]
        .iter()
        .any(|scheme| url.starts_with(scheme))
}

/// Glyph that marks a project coordinator wherever sessions are listed.
///
/// A coordinator is an ordinary session — listed, searchable and openable like
/// any other — so the only thing that distinguishes it is this badge.
fn coordinator_mark() -> &'static str {
    glyphs::current().coordinator
}

/// Picker marker column before the session id: the coordinator badge first,
/// then `⑂` for worktrees. Subagent sessions are reached from their parent
/// transcript and are not listed at all.
fn origin_marker(session: &Session) -> &'static str {
    if session.is_coordinator() {
        coordinator_mark()
    } else if session.has_worktree() {
        glyphs::current().worktree
    } else {
        ""
    }
}

pub(super) fn truncate(text: &str, max: usize) -> String {
    glyphs::truncate(text, max)
}

/// The prompt, status bar and bottom chrome get the theme's page background
/// when a palette sets one. The default `inherit` palette sets neither
/// `background` nor `panel`, so they stay transparent and let the terminal
/// canvas show through.
fn composer_background(theme: Theme) -> Color {
    theme.background.or(theme.panel).unwrap_or(Color::Reset)
}

/// Background for floating dialogs. Presets may set a full-terminal
/// background or a panel color; the default `inherit` palette sets neither, so
/// it falls back to the opaque [`theme::Slot::OverlayBg`] — a dialog must not
/// let the transcript show through its frame.
fn dialog_background(theme: Theme) -> Color {
    theme
        .background
        .or(theme.panel)
        .unwrap_or_else(|| theme.slot_color(theme::Slot::OverlayBg, theme::depth()))
}

fn composer_text(theme: Theme) -> Color {
    theme.slot_color(theme::Slot::PromptText, theme::depth())
}

fn composer_muted(theme: Theme) -> Color {
    theme.slot_color(theme::Slot::PromptMuted, theme::depth())
}

fn composer_border(theme: Theme) -> Color {
    theme.slot_color(theme::Slot::QuietBorder, theme::depth())
}

fn composer_accent(theme: Theme) -> Color {
    theme.slot_color(theme::Slot::PromptAccent, theme::depth())
}

fn composer_focus(theme: Theme) -> Color {
    theme.slot_color(theme::Slot::PromptAccent, theme::depth())
}

/// Raw accent colour for a focused pane or its title, before depth
/// quantisation. `inherit` leaves `PromptAccent` on the terminal foreground
/// (`Reset`), so fall back to the semantic accent in that case.
fn focus_color(theme: Theme) -> Color {
    let focus = theme.color(theme::Slot::PromptAccent);
    if focus == Color::Reset {
        theme.color(theme::Slot::Accent)
    } else {
        focus
    }
}

/// Frame colour for a focused pane or its title.
fn composer_frame(theme: Theme) -> Color {
    theme::paint_color(focus_color(theme), theme::depth())
}

fn composer_warn(theme: Theme) -> Color {
    theme.slot_color(theme::Slot::PromptWarn, theme::depth())
}

fn composer_success(theme: Theme) -> Color {
    theme.slot_color(theme::Slot::DiffAddFg, theme::depth())
}

fn composer_danger(theme: Theme) -> Color {
    theme.slot_color(theme::Slot::DiffDeleteFg, theme::depth())
}

/// Quiet borders for unfocused panes and the blurred prompt. Presets use their
/// own muted tone; the transparent default stays a low-contrast slate.
fn composer_inactive_border(theme: Theme) -> Color {
    theme.slot_color(theme::Slot::QuietBorder, theme::depth())
}

/// A quiet seam: the border tone mixed into the page background. `amount` is
/// how much of the border tone survives. Blend in RGB before applying the
/// terminal depth, otherwise 256-colour slots arrive as indices and collapse
/// back to the page colour.
fn seam_color(theme: Theme, amount: f32) -> Color {
    match theme.background {
        Some(background) => {
            let border = theme.color(theme::Slot::QuietBorder);
            let blended = blend_color(background, border, amount);
            theme::paint_color(blended, theme::depth())
        }
        None => composer_inactive_border(theme),
    }
}

/// Border for panes that do not own focus. Internal dividers separate two
/// transcripts, so they keep slightly more of the border tone than the outer
/// frame while staying readable at every colour depth.
fn composer_pane_border(theme: Theme) -> Color {
    seam_color(theme, 0.85)
}

/// The body's outer edge sits against the terminal itself, so it can fade
/// further than the dividers between panes.
fn composer_outer_border(theme: Theme) -> Color {
    seam_color(theme, 0.65)
}

/// Frame for the prompt box. Focus keeps a trace of the accent so the caret's
/// target is still obvious; a blurred prompt fades further than a pane divider
/// because nothing is being separated.
fn composer_input_border(theme: Theme, focused: bool) -> Color {
    if !focused {
        return seam_color(theme, 0.65);
    }
    match theme.background {
        Some(background) => {
            let blended = blend_color(background, focus_color(theme), 0.85);
            theme::paint_color(blended, theme::depth())
        }
        // `inherit` leaves `PromptAccent` on the terminal foreground (`Reset`),
        // so fall back to the semantic accent to keep a visible frame.
        None => composer_frame(theme),
    }
}

/// Selected rows get a low-alpha accent tint so both light and dark presets
/// stay readable. The default transparent palette keeps its fixed slate.
fn composer_selection(theme: Theme) -> Color {
    let Some(base) = theme.panel.or(theme.background) else {
        return theme.slot_color(theme::Slot::SelectionBg, theme::depth());
    };
    let blended = blend_color(base, theme.color(theme::Slot::Accent), 0.22);
    theme::paint_color(blended, theme::depth())
}

fn blend_color(base: Color, tint: Color, amount: f32) -> Color {
    let (Some((br, bg, bb)), Some((tr, tg, tb))) = (theme::rgb(base), theme::rgb(tint)) else {
        return base;
    };
    let mix = |from: u8, to: u8| {
        (f32::from(from) + (f32::from(to) - f32::from(from)) * amount).round() as u8
    };
    Color::Rgb(mix(br, tr), mix(bg, tg), mix(bb, tb))
}

/// Session state on the prompt banner uses the same restrained palette as the
/// transcript instead of the brighter ANSI colors.
fn composer_status_color(status: SessionStatus, theme: Theme) -> Color {
    match status {
        // The running spinner keeps the accent blue: progress should not read
        // as success.
        SessionStatus::Idle => composer_success(theme),
        SessionStatus::Running => composer_accent(theme),
        SessionStatus::AwaitingApproval => composer_warn(theme),
        SessionStatus::AwaitingInput => composer_accent(theme),
        SessionStatus::Error => composer_danger(theme),
        SessionStatus::Paused => composer_text(theme),
    }
}

/// Colour for a session's status icon. The hollow square is the "turn
/// finished" mark: it stays orange while the finished turn has not been looked
/// at, and turns success green once the user has seen that pane. The orange is
/// the house accent rather than the theme's `string` slot, because `light-eix`
/// paints `string` and `diff_add` the same green.
fn status_icon_color(status: SessionStatus, unread: bool, theme: Theme) -> Color {
    match status {
        SessionStatus::Idle if unread => readable_mode_color(
            theme.slot_color(theme::Slot::PromptUnread, theme::depth()),
            theme,
        ),
        _ => composer_status_color(status, theme),
    }
}

/// The five execution modes use five different colors: Chat is cyan, Plan is
/// read-only amber, Build is workspace-write blue, Auto is screen-then-classifier
/// light orange and Full is unguarded pink. Chat and Auto keep their own colors
/// because the theme palettes have no slot that stays distinct from every
/// other mode color.
fn session_mode_color(mode: SessionMode, theme: Theme) -> Color {
    let color = match mode {
        SessionMode::Chat => theme.slot_color(theme::Slot::PromptChat, theme::depth()),
        SessionMode::Plan => composer_warn(theme),
        SessionMode::Build => composer_accent(theme),
        SessionMode::Auto => theme.slot_color(theme::Slot::PromptUnread, theme::depth()),
        SessionMode::Full => composer_danger(theme),
    };
    readable_mode_color(color, theme)
}

/// Insert is the active writing mode (green), normal is the Vim home mode
/// (blue), visual is a selection (amber). Blurred mode badges stay quiet.
fn composer_mode_color(mode: Mode, theme: Theme) -> Color {
    match mode {
        Mode::Insert => composer_success(theme),
        Mode::Normal => composer_accent(theme),
        Mode::Visual | Mode::VisualLine | Mode::VisualBlock => composer_warn(theme),
    }
}

/// Pick dark or light badge text using WCAG contrast. ANSI colors keep the
/// default dark text because their RGB values depend on the terminal palette.
fn badge_text_color(background: Color) -> Color {
    let Color::Rgb(red, green, blue) = background else {
        return COMPOSER_BADGE_TEXT;
    };
    let ink = |slot: theme::Slot| match slot.fallback() {
        Color::Rgb(red, green, blue) => relative_luminance(red, green, blue),
        _ => 0.0,
    };
    let background = relative_luminance(red, green, blue);
    let dark = ink(theme::Slot::BadgeInk);
    let light = ink(theme::Slot::BadgeInkLight);
    if contrast_ratio(background, light) > contrast_ratio(background, dark) {
        COMPOSER_BADGE_TEXT_LIGHT
    } else {
        COMPOSER_BADGE_TEXT
    }
}

fn relative_luminance(red: u8, green: u8, blue: u8) -> f32 {
    fn channel(value: u8) -> f32 {
        let value = value as f32 / 255.0;
        if value <= 0.04045 {
            value / 12.92
        } else {
            ((value + 0.055) / 1.055).powf(2.4)
        }
    }
    0.2126 * channel(red) + 0.7152 * channel(green) + 0.0722 * channel(blue)
}

fn contrast_ratio(first: f32, second: f32) -> f32 {
    let (lighter, darker) = if first > second {
        (first, second)
    } else {
        (second, first)
    };
    (lighter + 0.05) / (darker + 0.05)
}

/// Darken accents on light backgrounds (and lighten them on dark ones) until
/// they reach the minimum statusline contrast. Presets keep their hue; custom
/// themes without an explicit background are left untouched.
fn readable_mode_color(color: Color, theme: Theme) -> Color {
    let Some(Color::Rgb(background_red, background_green, background_blue)) = theme.background
    else {
        return color;
    };
    let Color::Rgb(red, green, blue) = color else {
        return color;
    };
    let background = relative_luminance(background_red, background_green, background_blue);
    let light = background > 0.6;
    let mut channels = [red, green, blue];
    for _ in 0..64 {
        if contrast_ratio(
            relative_luminance(channels[0], channels[1], channels[2]),
            background,
        ) >= MIN_ACCENT_CONTRAST
        {
            break;
        }
        for channel in &mut channels {
            *channel = if light {
                (*channel as f32 * 0.92) as u8
            } else {
                (*channel as f32 + (255.0 - *channel as f32) * 0.08) as u8
            };
        }
    }
    Color::Rgb(channels[0], channels[1], channels[2])
}

fn composer_mode_style(mode: Mode, focused: bool, theme: Theme) -> Style {
    let color = if focused {
        composer_mode_color(mode, theme)
    } else {
        // Blurred badges keep deliberately low contrast.
        composer_border(theme)
    };
    if uses_terminal_palette(theme) || !matches!(color, Color::Rgb(..)) {
        // A transparent palette (or an ANSI color) cannot carry the fixed badge
        // text color, so invert the terminal colors instead of painting a fill.
        let modifier = if focused {
            Modifier::BOLD | Modifier::REVERSED
        } else {
            Modifier::DIM | Modifier::REVERSED
        };
        return Style::default().add_modifier(modifier);
    }
    Style::default()
        .fg(badge_text_color(color))
        .bg(color)
        .add_modifier(Modifier::BOLD)
}

/// True when the palette is the transparent default: no preset, no background
/// and no accent slot, so nothing should be filled.
fn uses_terminal_palette(theme: Theme) -> bool {
    theme.preset.is_none() && theme.background.is_none() && theme.function.is_none()
}

fn truncate_line(line: Line<'static>, width: usize) -> Line<'static> {
    glyphs::clip_line(line, width)
}

fn text_line(line: &Line<'static>) -> String {
    line.spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect()
}

/// Whether a rendered transcript row belongs to a user-message bubble. The
/// bubble is a rounded box, so its rows start with a border glyph after the
/// right-alignment padding.
fn is_user_bubble_row(text: &str) -> bool {
    let text = text.trim_start();
    (text.starts_with('┌') && text.contains('┐'))
        || (text.starts_with('│') && text.ends_with('│'))
        || (text.starts_with('└') && text.contains('┘'))
}

fn normalize_selection(selection: &TextSelection) -> ((usize, usize), (usize, usize)) {
    let mut start = selection.anchor;
    let mut end = selection.cursor;
    if start > end {
        std::mem::swap(&mut start, &mut end);
    }
    (start, end)
}

/// Extract the selected cells from the plain transcript lines. Cell columns
/// make the result line up with the reverse-video highlight, including for
/// wide glyphs.
///
/// Rendered display math is copied as its LaTeX source. A formula spans
/// several physical lines, so consecutive lines with the same source are
/// emitted once.
fn selection_text(
    lines: &[String],
    copy: &HashMap<usize, String>,
    selection: &TextSelection,
) -> String {
    let ((start_line, start_col), (end_line, end_col)) = normalize_selection(selection);
    if start_line >= lines.len() || start_line > end_line {
        return String::new();
    }
    let end_line = end_line.min(lines.len().saturating_sub(1));
    let mut selected = Vec::new();
    let mut last_source: Option<&str> = None;
    for (index, line) in lines
        .iter()
        .enumerate()
        .skip(start_line)
        .take(end_line + 1 - start_line)
    {
        if let Some(source) = copy.get(&index) {
            if last_source != Some(source.as_str()) {
                selected.push(source.clone());
                last_source = Some(source.as_str());
            }
            continue;
        }
        last_source = None;
        let from = if index == start_line { start_col } else { 0 };
        let to = if index == end_line {
            end_col
        } else {
            usize::MAX
        };
        selected.push(slice_cells(line, from, to).trim_end().to_string());
    }
    selected.join("\n").trim_end().to_string()
}

fn slice_cells(text: &str, start: usize, end: usize) -> String {
    let mut out = String::new();
    let mut column = 0usize;
    for ch in text.chars() {
        let width = glyphs::char_width(ch);
        let selected = if width == 0 {
            column >= start && column < end
        } else {
            column < end && column.saturating_add(width) > start
        };
        if selected {
            out.push(ch);
        }
        column = column.saturating_add(width);
    }
    out
}

#[cfg(test)]
fn highlight_selection(lines: &mut [Line<'static>], selection: &TextSelection) {
    highlight_selection_window(lines, selection, 0);
}

/// Highlight a visible window whose first line is `first_line` in the full
/// transcript.
fn highlight_selection_window(
    lines: &mut [Line<'static>],
    selection: &TextSelection,
    first_line: usize,
) {
    let ((start_line, start_col), (end_line, end_col)) = normalize_selection(selection);
    if start_line == end_line && start_col == end_col {
        return;
    }
    for (offset, line) in lines.iter_mut().enumerate() {
        let index = first_line.saturating_add(offset);
        if index < start_line || index > end_line {
            continue;
        }
        let from = if index == start_line { start_col } else { 0 };
        let to = if index == end_line {
            end_col
        } else {
            usize::MAX
        };
        *line = highlight_line(line, from, to);
    }
}

fn highlight_line(line: &Line<'static>, start: usize, end: usize) -> Line<'static> {
    let mut spans = Vec::new();
    let mut column = 0usize;
    for span in &line.spans {
        let mut run = String::new();
        let mut selected_run = false;
        for ch in span.content.chars() {
            let width = glyphs::char_width(ch);
            let selected = if width == 0 {
                column >= start && column < end
            } else {
                column < end && column.saturating_add(width) > start
            };
            if run.is_empty() {
                selected_run = selected;
            } else if selected != selected_run {
                let style = if selected_run {
                    span.style.add_modifier(Modifier::REVERSED)
                } else {
                    span.style
                };
                spans.push(Span::styled(std::mem::take(&mut run), style));
                selected_run = selected;
            }
            run.push(ch);
            column = column.saturating_add(width);
        }
        if !run.is_empty() {
            let style = if selected_run {
                span.style.add_modifier(Modifier::REVERSED)
            } else {
                span.style
            };
            spans.push(Span::styled(run, style));
        }
    }
    Line {
        style: line.style,
        alignment: line.alignment,
        spans,
    }
}

fn fuzzy_score(query: &str, haystack: &str) -> Option<i32> {
    let mut haystack = haystack.chars();
    let mut score = 0;
    let mut previous_match = None;
    let mut position = 0usize;
    for needle in query.chars() {
        let mut found = false;
        for hay in haystack.by_ref() {
            position += 1;
            if hay == needle {
                score += if previous_match == Some(position - 1) {
                    3
                } else {
                    1
                };
                previous_match = Some(position);
                found = true;
                break;
            }
        }
        if !found {
            return None;
        }
    }
    Some(score)
}

/// Picker query interpretation. A leading `#` asks the list to show each
/// row's fuzzy score (the "match degree") while the rest is matched normally.
/// Provider-sorted kinds keep `#` literal because the daemon owns their
/// matching and the TUI never sees the score.
fn picker_query_parts(kind: PickerKind, raw: &str) -> (bool, String) {
    let trimmed = raw.trim().to_lowercase();
    if matches!(kind, PickerKind::Grep | PickerKind::Plugin) {
        return (false, trimmed);
    }
    match trimmed.strip_prefix('#') {
        Some(rest) => (true, rest.trim_start().to_string()),
        None => (false, trimmed),
    }
}

/// Parse a drag-and-drop / clipboard paste as image paths. Returns `None` when
/// the paste is ordinary text, so callers can fall back to the editor.
fn parse_image_paths(text: &str, cwd: &std::path::Path) -> Option<Vec<String>> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    if !trimmed.contains('\n') {
        if let Some(path) = normalize_image_path(trimmed, cwd) {
            return Some(vec![path]);
        }
    }
    let tokens = shell_words(trimmed);
    if tokens.is_empty() {
        return None;
    }
    let mut paths = Vec::new();
    for token in tokens {
        paths.push(normalize_image_path(&token, cwd)?);
    }
    Some(paths)
}

fn normalize_image_path(raw: &str, cwd: &std::path::Path) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    let path = if let Some(uri) = raw.strip_prefix("file://") {
        let uri = uri.strip_prefix("localhost").unwrap_or(uri);
        std::path::PathBuf::from(percent_decode(uri))
    } else if let Some(rest) = raw.strip_prefix("~/") {
        dirs::home_dir()?.join(rest)
    } else {
        let relative = std::path::Path::new(raw);
        if relative.is_absolute() {
            relative.to_path_buf()
        } else {
            cwd.join(relative)
        }
    };
    let extension = path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if !matches!(extension.as_str(), "png" | "jpg" | "jpeg" | "gif" | "webp") {
        return None;
    }
    if !path.is_file() {
        return None;
    }
    // Keep relative tokens relative so the daemon's workspace path checks see
    // the same path the user dropped. File URIs and `~` have to be expanded
    // because the daemon does not parse either form.
    if raw.starts_with("file://") || raw.starts_with("~/") {
        Some(path.to_string_lossy().into_owned())
    } else {
        Some(raw.to_string())
    }
}

/// Minimal shell-like tokenizer: whitespace separators, single/double quotes
/// and backslash escapes. Good enough for paths pasted by terminal emulators.
fn shell_words(text: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut chars = text.chars().peekable();
    let mut quote: Option<char> = None;
    while let Some(ch) = chars.next() {
        match quote {
            Some(active) if ch == active => quote = None,
            Some(_) => current.push(ch),
            None if ch == '\'' || ch == '"' => quote = Some(ch),
            None if ch == '\\' => {
                if let Some(next) = chars.next() {
                    current.push(next);
                }
            }
            None if ch.is_whitespace() => {
                if !current.is_empty() {
                    words.push(std::mem::take(&mut current));
                }
            }
            None => current.push(ch),
        }
    }
    if !current.is_empty() {
        words.push(current);
    }
    words
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            if let Ok(byte) = u8::from_str_radix(&value[index + 1..index + 3], 16) {
                out.push(byte);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod color_tests {
    use super::*;

    /// The composer no longer carries its own literals: each role resolves to
    /// the semantic slot, so a `[theme]` preset overrides it exactly as before
    /// and an unset slot falls back to the value defined in `theme.rs`.
    #[test]
    fn composer_roles_read_their_semantic_slots() {
        let bare = Theme::default();
        assert_eq!(composer_text(bare), Color::Rgb(220, 223, 228));
        assert_eq!(composer_warn(bare), Color::Rgb(229, 192, 123));
        assert_eq!(composer_danger(bare), Color::Rgb(231, 130, 132));
        assert_eq!(composer_success(bare), Color::Rgb(126, 199, 149));
        assert_eq!(composer_accent(bare), Color::Reset);
        assert_eq!(composer_border(bare), Color::DarkGray);
        for slot in [
            theme::Slot::PromptText,
            theme::Slot::PromptWarn,
            theme::Slot::DiffDeleteFg,
            theme::Slot::DiffAddFg,
        ] {
            assert_eq!(bare.color(slot), slot.fallback(), "{}", slot.name());
        }

        // A preset still wins: the slot maps onto the schema keys it always
        // followed, so theming did not become a read-only constant.
        let themed = Theme::from_config(&eix_core::ThemeConfig {
            preset: Some("dark-github".into()),
            ..Default::default()
        });
        assert_eq!(composer_text(themed), themed.normal.expect("normal"));
        // `PromptWarn` has no `[theme]` key: it keeps its amber fallback on
        // every preset instead of sharing the palette's `string` ink with
        // `Success`.
        assert_eq!(
            composer_warn(themed),
            theme::Slot::PromptWarn.fallback(),
            "warning keeps its own amber fallback under a preset"
        );
        assert_eq!(composer_accent(themed), themed.function.expect("function"));
        assert_ne!(composer_text(themed), composer_text(bare));
    }

    /// `NO_COLOR` means the status is carried by the glyph, not the colour:
    /// at `Plain` depth every slot paints nothing, and the marker still differs
    /// between the states.
    #[test]
    fn plain_depth_drops_composer_colour_but_keeps_the_marker() {
        let theme = Theme::default();
        for slot in [
            theme::Slot::PromptText,
            theme::Slot::PromptWarn,
            theme::Slot::DiffAddFg,
            theme::Slot::DiffDeleteFg,
        ] {
            assert_eq!(
                theme.paint(slot, theme::Depth::Plain),
                None,
                "{}",
                slot.name()
            );
        }
        let glyphs = glyphs::current();
        assert!(!glyphs.ok.is_empty() && !glyphs.failed.is_empty());
        assert_ne!(glyphs.ok, glyphs.failed);
    }

    /// Every composer colour goes through the depth ladder: truecolor keeps
    /// the palette value, 256-colour terminals get xterm indices, 16-colour
    /// terminals quantise to the ANSI ramp, and `Plain` paints nothing.
    #[test]
    fn composer_colours_downgrade_to_the_terminal_depth() {
        let theme = Theme::default();
        // Truecolor matches the resolved slot value exactly.
        assert_eq!(composer_text(theme), theme.color(theme::Slot::PromptText));
        assert_eq!(composer_warn(theme), theme.color(theme::Slot::PromptWarn));
        assert_eq!(composer_text(theme), Color::Rgb(220, 223, 228));

        // 256 colours: xterm indices, not raw RGB.
        let text256 = theme::with_depth(theme::Depth::Ansi256, || composer_text(theme));
        assert_eq!(text256, Color::Indexed(188));
        assert!(matches!(text256, Color::Indexed(_)));
        let warn256 = theme::with_depth(theme::Depth::Ansi256, || composer_warn(theme));
        assert_eq!(warn256, Color::Indexed(186));

        // 16 colours: the base ANSI ramp; the transparent accent stays `Reset`.
        let warn16 = theme::with_depth(theme::Depth::Ansi16, || composer_warn(theme));
        assert_eq!(warn16, Color::Indexed(11));
        let accent16 = theme::with_depth(theme::Depth::Ansi16, || composer_accent(theme));
        assert_eq!(accent16, Color::Reset);

        // `Plain` paints no hue at all, so the caller's glyph/text fallback
        // carries the meaning.
        assert_eq!(
            theme::with_depth(theme::Depth::Plain, || composer_text(theme)),
            Color::Reset
        );
        assert_eq!(
            theme::with_depth(theme::Depth::Plain, || composer_warn(theme)),
            Color::Reset
        );
    }
}
