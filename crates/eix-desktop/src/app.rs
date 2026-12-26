//! Desktop application state.
//!
//! The window is a projection of the daemon: sockets provide the truth, this
//! module keeps just enough view state to render the transcript, composer and
//! the two blocking cards (approval and question). Every action is sent as a
//! command to the background pump.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use eix_core::{
    ApprovalInfo, ApprovalRequiredPayload, AttachResult, ContextLedgerResult, Endpoint,
    Event as StoredEvent, EventKind, Goal, HelloResult, HunkInfo, InputQuestion,
    InputRequiredPayload, InterruptPolicy, ModelInfo, ModelListResult, Project, Session,
    SessionMode, SessionStatus, TodoItem, WorkspaceDiffResult,
};
use serde::Deserialize;
use serde_json::Value;

use crate::backend::{Backend, Command, Event};
use crate::settings::Settings;
use crate::theme::Theme;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Connection {
    Connecting,
    Ready,
    Failed,
    Closed,
}

/// Events rendered at once by default. Longer sessions keep the newest slice
/// and reveal the rest through the "show earlier" affordance, so a frame never
/// lays out a thousand messages.
pub const DEFAULT_TRANSCRIPT_WINDOW: usize = 200;
/// How many more events each "show earlier" click adds.
pub const TRANSCRIPT_WINDOW_STEP: usize = 200;

/// Events one frame may drain. A full `session.list` plus a backlog can be
/// thousands of entries; handling them all in one `update` would stall the
/// frame that draws them. Anything past the cap is left in the channel and a
/// repaint is requested, so the backlog drains over successive frames.
pub const MAX_EVENTS_PER_FRAME: usize = 256;

/// How long a status toast stays up (`ui.rs` clears it at the same age).
pub const NOTICE_TTL: Duration = Duration::from_secs(5);
/// Repaint cadence while a mermaid diagram renders off the UI thread.
pub const MERMAID_INTERVAL: Duration = Duration::from_millis(250);
/// Repaint cadence while a command in the terminal panel is producing output.
pub const TERMINAL_INTERVAL: Duration = Duration::from_millis(50);
/// Repaint cadence while the first frame waits for the daemon handshake.
pub const CONNECTING_INTERVAL: Duration = Duration::from_millis(50);

/// The inputs that decide when the next frame is due.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RepaintState {
    /// How long the current toast has left before it expires.
    pub notice_left: Option<Duration>,
    pub mermaid_pending: bool,
    /// A turn is streaming: events drive the repaint, so no timer is needed.
    pub streaming: bool,
    pub terminal_running: bool,
    pub connecting: bool,
}

/// When to ask egui for the next frame, if ever.
///
/// `None` means "wait for something to happen": idle windows and streaming
/// turns both repaint from the event channel instead of a tick, which is what
/// keeps an idle window at 0 fps instead of 4.
pub fn next_repaint(state: RepaintState) -> Option<Duration> {
    if let Some(left) = state.notice_left.filter(|left| !left.is_zero()) {
        return Some(left);
    }
    if state.mermaid_pending {
        return Some(MERMAID_INTERVAL);
    }
    if state.streaming {
        return None;
    }
    if state.terminal_running {
        return Some(TERMINAL_INTERVAL);
    }
    if state.connecting {
        return Some(CONNECTING_INTERVAL);
    }
    None
}

/// Move the open view into the cache and bring the target one back.
///
/// Restoring from the cache means a switch draws the transcript it had last
/// time on the same frame, instead of a blank window until `session.attach`
/// returns; the attach response then replaces it with the daemon's truth.
fn switch_view(
    current: &mut Option<View>,
    cache: &mut HashMap<String, View>,
    folds: &mut HashMap<String, HashSet<String>>,
    expanded: &mut HashSet<String>,
    target: &str,
) {
    if let Some(view) = current.take() {
        folds.insert(view.session.id.clone(), std::mem::take(expanded));
        cache.insert(view.session.id.clone(), view);
    }
    if let Some(folds) = folds.remove(target) {
        *expanded = folds;
    } else {
        expanded.clear();
    }
    *current = cache.remove(target);
    // A restored view that was at the bottom re-enters sticky mode on this very
    // frame: the transcript's scroll area is keyed globally, so without this the
    // restored thread would draw mid-way up until the user scrolled.
    if let Some(view) = current.as_mut() {
        if view.scroll_offset.is_none_or(|offset| offset < 1.0) {
            view.scroll_bottom = true;
        }
    }
}

/// Drain at most `cap` events, returning how many were handled.
///
/// Split out of the frame loop so the cap is testable without an egui context.
pub fn drain_at_most(
    recv: &mut impl FnMut() -> Option<Event>,
    cap: usize,
    handle: &mut impl FnMut(Event),
) -> usize {
    let mut drained = 0;
    while drained < cap {
        let Some(event) = recv() else {
            break;
        };
        handle(event);
        drained += 1;
    }
    drained
}

pub struct View {
    pub session: Session,
    pub events: Vec<StoredEvent>,
    pub last_seq: u64,
    pub has_more: bool,
    /// Lowercased payload text for each event, computed once so search does not
    /// re-serialize the whole log on every frame.
    pub search_text: HashMap<u64, String>,
    /// Measured height of each rendered event block. Events outside the
    /// viewport are allocated from this cache instead of being laid out again.
    pub heights: HashMap<u64, f32>,
    /// Column width the heights were measured at. A resize invalidates them.
    pub heights_width: f32,
    /// Number of trailing events kept in the render window.
    pub window: usize,
    pub stream: Option<StreamState>,
    pub retry: Option<String>,
    pub status_note: String,
    pub approval: Option<ApprovalCard>,
    pub input: Option<InputCard>,
    pub context: Option<ContextLedgerResult>,
    pub follow: bool,
    /// One-shot request to move the transcript to the newest message.
    pub scroll_bottom: bool,
    /// Distance from the bottom the transcript last reported, so switching back
    /// can re-stick a view that was following and leave a scrolled-up one alone.
    pub scroll_offset: Option<f32>,
    pub goal: Option<Goal>,
    pub queued: Vec<String>,
    pub todos: Vec<TodoItem>,
}

pub struct StreamState {
    pub turn_id: String,
    pub text: String,
    pub reasoning: String,
}

pub struct ApprovalCard {
    pub approval_id: String,
    pub call_id: String,
    pub tool: String,
    pub summary: String,
    pub diff: Option<String>,
    pub hunks: Vec<HunkInfo>,
    pub selected: Vec<bool>,
    pub risk: String,
    pub reasons: Vec<String>,
    pub rule: Option<String>,
    pub justification: Option<String>,
    pub sandbox: String,
    pub reason: String,
    pub metadata_only: bool,
}

pub struct InputCard {
    pub input_id: String,
    pub call_id: String,
    pub questions: Vec<InputQuestion>,
    pub selected: Vec<Option<usize>>,
    pub other: Vec<String>,
    pub use_other: Vec<bool>,
}

impl View {
    pub fn new(attached: AttachResult) -> Self {
        let mut events = attached.events;
        events.sort_by_key(|event| event.seq);
        events.dedup_by_key(|event| event.seq);
        let last_seq = events.iter().map(|event| event.seq).max().unwrap_or(0);
        let mut view = Self {
            session: attached.session,
            events,
            last_seq,
            has_more: attached.has_more,
            search_text: HashMap::new(),
            heights: HashMap::new(),
            heights_width: 0.0,
            window: DEFAULT_TRANSCRIPT_WINDOW,
            stream: None,
            retry: None,
            status_note: String::new(),
            approval: None,
            input: None,
            context: None,
            follow: true,
            scroll_bottom: false,
            scroll_offset: None,
            goal: attached.goal,
            queued: attached.queued,
            todos: Vec::new(),
        };
        view.reindex_search();
        view.restore_pending_cards();
        view
    }

    /// Build the per-event search index. Called once when events are loaded, and
    /// incrementally afterwards, instead of re-serializing payloads each frame.
    fn reindex_search(&mut self) {
        self.search_text.clear();
        self.search_text.reserve(self.events.len());
        for event in &self.events {
            self.search_text
                .insert(event.seq, event.payload.to_string().to_ascii_lowercase());
        }
    }

    fn restore_pending_cards(&mut self) {
        // Keep insertion order so the newest unresolved card wins, the same way
        // replay stops showing a card once its resolution event appears.
        let mut approvals: Vec<ApprovalRequiredPayload> = Vec::new();
        let mut inputs: Vec<InputRequiredPayload> = Vec::new();
        for event in &self.events {
            match event.kind {
                EventKind::ApprovalRequired => {
                    if let Ok(payload) =
                        serde_json::from_value::<ApprovalRequiredPayload>(event.payload.clone())
                    {
                        approvals.push(payload);
                    }
                }
                EventKind::ApprovalResolved => {
                    if let Some(id) = event.payload.get("approval_id").and_then(Value::as_str) {
                        approvals.retain(|payload| payload.approval_id != id);
                    }
                }
                EventKind::InputRequired => {
                    if let Ok(payload) =
                        serde_json::from_value::<InputRequiredPayload>(event.payload.clone())
                    {
                        inputs.push(payload);
                    }
                }
                EventKind::InputAnswered => {
                    if let Some(id) = event.payload.get("input_id").and_then(Value::as_str) {
                        inputs.retain(|payload| payload.input_id != id);
                    }
                }
                _ => {}
            }
        }
        if self.session.status == SessionStatus::AwaitingApproval {
            self.approval = approvals.pop().map(ApprovalCard::from_payload);
        }
        if self.session.status == SessionStatus::AwaitingInput {
            self.input = inputs.pop().map(InputCard::from_payload);
        }
    }

    pub fn push_event(&mut self, event: StoredEvent) {
        if event.seq <= self.last_seq && self.events.iter().any(|seen| seen.seq == event.seq) {
            return;
        }
        self.last_seq = self.last_seq.max(event.seq);
        self.search_text
            .insert(event.seq, event.payload.to_string().to_ascii_lowercase());
        // While the user reads older history, keep the rendered window anchored:
        // growing it with the log means appending an event never drops the
        // oldest visible one and shifts the content under the cursor.
        if !self.follow {
            self.window = self.window.saturating_add(1);
        }
        self.events.push(event);
    }

    pub fn prepend_events(&mut self, older: Vec<StoredEvent>) {
        if older.is_empty() {
            return;
        }
        let before = self.events.len();
        self.events.extend(older);
        self.events.sort_by_key(|event| event.seq);
        self.events.dedup_by_key(|event| event.seq);
        // The render window counts back from the newest event. Without growing
        // it by the number of newly inserted events, loading older history would
        // leave the same tail visible and look like nothing happened.
        self.window = self.window.saturating_add(self.events.len() - before);
        self.reindex_search();
    }

    pub fn is_running(&self) -> bool {
        self.session.status.is_busy() || self.stream.is_some()
    }
}

impl ApprovalCard {
    pub fn from_payload(payload: ApprovalRequiredPayload) -> Self {
        let summary = if payload.tool == "exec_command" {
            payload
                .arguments
                .get("cmd")
                .or_else(|| payload.arguments.get("command"))
                .and_then(Value::as_str)
                .map(|command| format!("$ {command}"))
                .unwrap_or_else(|| payload.summary.clone())
        } else {
            payload.summary.clone()
        };
        let selected = vec![true; payload.hunks.len()];
        Self {
            approval_id: payload.approval_id,
            call_id: payload.call_id,
            tool: payload.tool,
            summary,
            diff: payload.diff,
            hunks: payload.hunks,
            selected,
            risk: payload.risk,
            reasons: payload.reasons,
            rule: payload.rule,
            justification: payload.justification,
            sandbox: payload.sandbox.clone(),
            reason: String::new(),
            metadata_only: false,
        }
    }

    pub fn from_info(info: ApprovalInfo) -> Self {
        Self {
            approval_id: info.approval_id,
            call_id: String::new(),
            tool: info.tool,
            summary: info.summary,
            diff: None,
            hunks: Vec::new(),
            selected: Vec::new(),
            risk: String::new(),
            reasons: Vec::new(),
            rule: None,
            justification: None,
            sandbox: String::new(),
            reason: String::new(),
            metadata_only: true,
        }
    }

    pub fn selected_hunks(&self) -> Option<Vec<usize>> {
        if self.hunks.is_empty() {
            return None;
        }
        let picked: Vec<usize> = self
            .selected
            .iter()
            .enumerate()
            .filter_map(|(index, selected)| selected.then_some(index))
            .collect();
        if picked.len() == self.hunks.len() {
            None
        } else {
            Some(picked)
        }
    }
}

impl InputCard {
    pub fn from_payload(payload: InputRequiredPayload) -> Self {
        let count = payload.questions.len();
        Self {
            input_id: payload.input_id,
            call_id: payload.call_id,
            questions: payload.questions,
            selected: vec![Some(0); count],
            other: vec![String::new(); count],
            use_other: vec![false; count],
        }
    }

    pub fn ready(&self) -> bool {
        // A card with no questions cannot be answered; keep the button off
        // instead of indexing an empty answer list.
        !self.questions.is_empty()
            && self.questions.iter().enumerate().all(|(index, _)| {
                if self.use_other.get(index).copied().unwrap_or(false) {
                    self.other
                        .get(index)
                        .is_some_and(|text| !text.trim().is_empty())
                } else {
                    self.selected.get(index).is_some_and(Option::is_some)
                }
            })
    }

    pub fn answers(&self) -> BTreeMap<String, Vec<String>> {
        let mut answers = BTreeMap::new();
        for (index, question) in self.questions.iter().enumerate() {
            let value = if self.use_other[index] {
                self.other[index].trim().to_string()
            } else {
                self.selected[index]
                    .and_then(|selected| question.options.get(selected))
                    .map(|option| option.label.clone())
                    .unwrap_or_default()
            };
            if !value.is_empty() {
                answers.insert(question.id.clone(), vec![value]);
            }
        }
        answers
    }
}

pub enum Overlay {
    Palette(PaletteState),
    /// Every read-only surface: one window, its body selected by `kind`.
    Sheet(SheetState),
    /// Every "are you sure" surface: one window, its question by `kind`.
    Confirm(ConfirmState),
    Models(ModelState),
    Diff(DiffState),
    TextPrompt(TextPromptState),
    Image(ImageState),
    Settings(SettingsState),
}

/// Which read-only sheet is open. A payload-less sheet differs only by title
/// and body, so it is a field rather than a variant of its own.
pub enum SheetKind {
    Help,
    Context,
    Details,
    Export(ExportState),
    Fork(ForkState),
    NewSession(NewSessionState),
    OpenProject(ProjectPickerState),
}

pub struct SheetState {
    pub kind: SheetKind,
}

/// Which confirmation is open, and what it will remove.
pub enum ConfirmKind {
    Delete(String),
    DeleteProject(String),
    WorktreeRemove(WorktreeRemoveState),
}

pub struct ConfirmState {
    pub kind: ConfirmKind,
}

impl From<SheetKind> for Overlay {
    fn from(kind: SheetKind) -> Self {
        Self::Sheet(SheetState { kind })
    }
}

impl From<ConfirmKind> for Overlay {
    fn from(kind: ConfirmKind) -> Self {
        Self::Confirm(ConfirmState { kind })
    }
}

pub struct SettingsState {
    pub default_model: String,
    pub zoom: f32,
    pub transcript_scale: f32,
}

pub struct WorktreeRemoveState {
    pub session_id: String,
    pub name: String,
    pub force: bool,
}

#[derive(Clone, Copy)]
pub struct ImageState {
    pub id: egui::TextureId,
    pub size: egui::Vec2,
}

pub struct DiffState {
    pub staged: bool,
    pub result: Option<WorkspaceDiffResult>,
}

pub struct ExportState {
    pub session_name: String,
    pub json: String,
    pub saved: Option<String>,
}

pub struct ForkState {
    pub name: String,
    pub worktree: bool,
}

pub struct PaletteState {
    pub query: String,
    pub selected: usize,
}

pub struct ModelState {
    pub query: String,
    pub selected: usize,
    pub models: Vec<ModelInfo>,
    pub default_model: String,
    pub stale: bool,
    pub warnings: Vec<String>,
}

pub struct NewSessionState {
    pub name: String,
    pub cwd: String,
    pub model: String,
    pub worktree: bool,
    pub mode: SessionMode,
}

/// A tiny directory browser. Starting a thread in a directory is how a project
/// comes into existence, so picking the folder is the project entry point.
pub struct ProjectPickerState {
    pub path: PathBuf,
    /// Subdirectories of `path`, sorted for display.
    pub entries: Vec<PathBuf>,
    pub error: Option<String>,
}

impl ProjectPickerState {
    pub fn refresh(&mut self) {
        self.entries.clear();
        self.error = None;
        match std::fs::read_dir(&self.path) {
            Ok(read) => {
                for entry in read.flatten() {
                    let path = entry.path();
                    if path.is_dir() {
                        self.entries.push(path);
                    }
                }
                self.entries.sort_by_key(|path| {
                    path.file_name()
                        .map(|name| name.to_string_lossy().to_lowercase())
                        .unwrap_or_default()
                });
            }
            Err(err) => self.error = Some(err.to_string()),
        }
    }
}

pub enum TextAction {
    Rename,
    Cwd,
    Worktree,
}

pub struct TextPromptState {
    pub title: String,
    pub value: String,
    pub action: TextAction,
}

pub struct App {
    pub(crate) backend: Backend,
    /// Kept so a reconnect can wake the window the same way `Backend::spawn` does.
    pub(crate) egui_ctx: egui::Context,
    pub(crate) endpoint: Endpoint,
    pub(crate) data_dir: PathBuf,
    pub(crate) config: Option<PathBuf>,
    pub connection: Connection,
    pub hello: Option<HelloResult>,
    /// The sandbox network switch as it actually takes effect, derived from
    /// the config on connect/reconnect only (never per frame).
    pub sandbox_net: Option<crate::sandbox_net::SandboxNet>,
    /// What the sandbox backend can isolate here. Read once per connection
    /// because it is a build/platform fact, not config state.
    pub sandbox_iso: crate::sandbox_net::Isolation,
    /// Config generation. Bumped whenever the window saves a config change, so
    /// derived state (the sandbox badge) recomputes on the next frame instead
    /// of keeping whatever it read at connect time.
    pub config_rev: u64,
    /// Fold state per session. `expanded` below is the *active* set; switching
    /// away parks it here and switching back restores it, so two threads never
    /// share fold keys and a switch never shows an all-collapsed or a blank
    /// transcript.
    expanded_by_session: HashMap<String, HashSet<String>>,
    /// A mermaid render is in flight, so the window must repaint until it
    /// resolves. `crate::mermaid` does not expose an in-flight counter yet.
    pub mermaid_pending: bool,
    /// The one derived sandbox value. `sandbox_net`/`sandbox_iso` above are
    /// projections of it, kept because `ui.rs` reads them by name; this is what
    /// `derive_sandbox` caches against `config_rev`.
    sandbox_facts: Option<crate::sandbox_net::SandboxFacts>,
    /// The daemon's reported start time, reused by every later derivation so a
    /// config save does not need a fresh `hello`.
    daemon_started_ms: Option<u64>,
    /// The config file the daemon says it loaded, so a re-derivation reads the
    /// same file instead of the window's own guess.
    daemon_config: Option<PathBuf>,
    /// Last view of each session, so switching back shows its transcript on the
    /// same frame instead of a blank window while `session.attach` is in flight.
    view_cache: HashMap<String, View>,
    /// A close was requested while a turn was still running. The first close
    /// is refused with a warning; a second one quits anyway.
    pub pending_close: bool,
    pub sessions: Vec<Session>,
    /// Projects reported by `session.list`. Empty on daemons that predate
    /// projects, in which case the rail groups sessions by working directory.
    pub projects: Vec<Project>,
    /// Project keys whose thread list is collapsed. Persisted per machine.
    pub collapsed_projects: HashSet<String>,
    pub current: Option<View>,
    pub drafts: HashMap<String, String>,
    pub composer: String,
    pub history: Vec<String>,
    pub history_index: Option<usize>,
    pub attachments: Vec<String>,
    /// Attachments stashed when the user switches away from a thread, so a
    /// pasted image never leaks into another conversation.
    attachment_drafts: HashMap<String, Vec<String>>,
    pub overlay: Option<Overlay>,
    pub sidebar: bool,
    pub sidebar_filter: String,
    pub show_archived: bool,
    pub theme: Theme,
    /// Extra scale for conversation text only (settings slider).
    pub transcript_scale: f32,
    /// Palette currently installed into the egui context. Re-applying the whole
    /// style every frame is pure overhead, so `update` only does it on change.
    pub applied_theme: Theme,
    pub notice: Option<(String, Instant)>,
    pub error: Option<String>,
    pub expanded: HashSet<String>,
    pub pending_create: bool,
    pub model_cache: Option<ModelListResult>,
    pub focus_composer: bool,
    pub initial_session: Option<String>,
    pub new_cwd: PathBuf,
    pub palette_selected: usize,
    pub overlay_focus: bool,
    pub search: String,
    pub search_open: bool,
    pub draft_dirty: Option<(String, Instant)>,
    pub settings: Settings,
    pub terminal: crate::terminal::Terminal,
    pub zoom: f32,
    /// Grouping shown by the session rail. Rebuilt only when the list or the
    /// filter changes, so a repaint never sorts or filters the whole list.
    pub(crate) group_cache: crate::ui::GroupCache,
    /// Bumped on every session-list mutation; the grouping cache compares them
    /// instead of hashing the list.
    pub sessions_rev: u64,
    pub projects_rev: u64,
}

impl App {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        endpoint: Endpoint,
        data_dir: PathBuf,
        config: Option<PathBuf>,
        initial_session: Option<String>,
    ) -> Self {
        crate::theme::install_fonts(&cc.egui_ctx);
        let settings = crate::settings::load(&data_dir);
        crate::mermaid::set_enabled(settings.mermaid);
        let theme = Theme::from_name(&settings.theme).unwrap_or_default();
        theme.apply(&cc.egui_ctx);
        cc.egui_ctx.set_zoom_factor(settings.font_scale);

        let backend = Backend::spawn(
            endpoint.clone(),
            data_dir.clone(),
            config.clone(),
            cc.egui_ctx.clone(),
        );
        let new_cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        // Drop only stale pastes: files a queued prompt still points at must
        // survive the restart.
        let cleanup = prune_paste_files(&data_dir);
        let mut app = Self {
            backend,
            egui_ctx: cc.egui_ctx.clone(),
            endpoint,
            data_dir,
            config,
            connection: Connection::Connecting,
            hello: None,
            sandbox_net: None,
            sandbox_iso: crate::sandbox_net::Isolation::current(),
            config_rev: 0,
            expanded_by_session: HashMap::new(),
            mermaid_pending: false,
            sandbox_facts: None,
            daemon_started_ms: None,
            daemon_config: None,
            view_cache: HashMap::new(),
            pending_close: false,
            sessions: Vec::new(),
            projects: Vec::new(),
            collapsed_projects: settings
                .collapsed_projects
                .iter()
                .cloned()
                .collect::<HashSet<_>>(),
            current: None,
            drafts: HashMap::new(),
            composer: String::new(),
            history: Vec::new(),
            history_index: None,
            attachments: Vec::new(),
            attachment_drafts: HashMap::new(),
            overlay: None,
            sidebar: settings.sidebar,
            sidebar_filter: String::new(),
            show_archived: settings.show_archived,
            theme,
            transcript_scale: settings.transcript_scale,
            applied_theme: theme,
            notice: None,
            error: None,
            expanded: HashSet::new(),
            pending_create: false,
            model_cache: None,
            focus_composer: true,
            initial_session,
            new_cwd: new_cwd.clone(),
            palette_selected: 0,
            overlay_focus: true,
            search: String::new(),
            search_open: false,
            draft_dirty: None,
            terminal: crate::terminal::Terminal::new(new_cwd),
            zoom: settings.font_scale,
            group_cache: crate::ui::GroupCache::default(),
            sessions_rev: 0,
            projects_rev: 0,
            settings,
        };
        if cleanup > 0 {
            app.notice = Some((
                format!("cleaned {cleanup} stale pasted image(s)"),
                Instant::now(),
            ));
        }
        app
    }

    pub fn reconnect(&mut self) {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        self.sandbox_net = Some(crate::sandbox_net::observe(
            self.config.as_deref(),
            &cwd,
            None,
        ));
        self.backend = Backend::spawn(
            self.endpoint.clone(),
            self.data_dir.clone(),
            self.config.clone(),
            self.egui_ctx.clone(),
        );
        self.connection = Connection::Connecting;
        self.sessions.clear();
        self.sessions_rev = self.sessions_rev.wrapping_add(1);
        self.current = None;
        self.error = None;
        self.notice = Some(("reconnecting to eixd…".into(), Instant::now()));
    }

    pub fn composer_id() -> egui::Id {
        egui::Id::new("eix-desktop-composer")
    }

    pub fn current_id(&self) -> Option<&str> {
        self.current.as_ref().map(|view| view.session.id.as_str())
    }

    pub fn set_notice(&mut self, message: impl Into<String>) {
        self.notice = Some((message.into(), Instant::now()));
    }

    pub fn set_error(&mut self, message: impl Into<String>) {
        let message = message.into();
        self.error = Some(message.clone());
        self.set_notice(message);
    }

    /// Attach a raster image from the system clipboard. Returns `false` when
    /// the clipboard holds text only, so the composer keeps its normal paste.
    pub fn paste_clipboard_image(&mut self) -> bool {
        let Some(image) = arboard::Clipboard::new()
            .ok()
            .and_then(|mut clipboard| clipboard.get_image().ok())
        else {
            return false;
        };
        let Some(rgba) = image::RgbaImage::from_raw(
            image.width as u32,
            image.height as u32,
            image.bytes.into_owned(),
        ) else {
            return false;
        };
        // The daemon's path guard only accepts files inside the workspace,
        // the configured external roots, or its spill tree. A paste elsewhere
        // under the data dir was rejected before the turn ever started.
        let dir = paste_dir(&self.data_dir);
        if std::fs::create_dir_all(&dir).is_err() {
            return false;
        }
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|delta| delta.as_millis())
            .unwrap_or(0);
        let path = dir.join(format!("paste-{stamp}.png"));
        if rgba.save(&path).is_err() {
            return false;
        }
        self.attachments.push(path.display().to_string());
        self.set_notice("image attached");
        true
    }

    pub fn persist_settings(&mut self) {
        self.settings.theme = self.theme.name().to_string();
        self.settings.sidebar = self.sidebar;
        self.settings.show_archived = self.show_archived;
        self.settings.font_scale = self.zoom;
        self.settings.transcript_scale = self.transcript_scale;
        self.settings.collapsed_projects = self.collapsed_projects.iter().cloned().collect();
        crate::mermaid::set_enabled(self.settings.mermaid);
        crate::settings::save(&self.data_dir, &self.settings);
        // The saved file may have changed a key the badge reads, so the next
        // frame must derive the sandbox facts again instead of showing the
        // value it captured at connect time.
        self.config_rev = self.config_rev.wrapping_add(1);
        self.refresh_sandbox();
    }

    /// Re-derive the sandbox badge from the one source of truth.
    ///
    /// `derive_sandbox` returns the cached facts untouched while `config_rev`
    /// is unchanged, so calling this every frame would still cost one integer
    /// compare and no file read; it is called from the events that can change
    /// the answer (hello, settings save, explicit refresh).
    pub fn refresh_sandbox(&mut self) {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let config = self.daemon_config.clone().or_else(|| self.config.clone());
        let facts = crate::sandbox_net::derive_sandbox(
            self.config_rev,
            self.sandbox_facts.as_ref(),
            config.as_deref(),
            &cwd,
            self.daemon_started_ms,
        );
        self.sandbox_net = Some(facts.net.clone());
        self.sandbox_iso = facts.iso;
        self.sandbox_facts = Some(facts);
    }

    pub fn set_zoom(&mut self, zoom: f32, ctx: &egui::Context) {
        let zoom = zoom.clamp(0.8, 1.4);
        if (zoom - self.zoom).abs() < f32::EPSILON {
            return;
        }
        self.zoom = zoom;
        self.settings.font_scale = zoom;
        ctx.set_zoom_factor(zoom);
        crate::settings::save(&self.data_dir, &self.settings);
    }

    pub fn open_settings(&mut self) {
        self.overlay = Some(Overlay::Settings(SettingsState {
            default_model: self.settings.default_model.clone().unwrap_or_default(),
            zoom: self.zoom,
            transcript_scale: self.transcript_scale,
        }));
    }

    /// Bump the conversation text scale and drop cached heights, since every
    /// measured event changes size with the font.
    pub fn adjust_transcript_scale(&mut self, delta: f32) {
        let next = (self.transcript_scale + delta).clamp(0.8, 1.8);
        if (next - self.transcript_scale).abs() < f32::EPSILON {
            return;
        }
        self.transcript_scale = next;
        if let Some(view) = self.current.as_mut() {
            view.heights.clear();
        }
        self.set_notice(format!("conversation text {:.0}%", next * 100.0));
        self.persist_settings();
    }

    pub fn open_new_session_in(&mut self, cwd: String, worktree: bool) {
        self.overlay = Some(
            SheetKind::NewSession(NewSessionState {
                name: String::new(),
                cwd,
                model: self.settings.default_model.clone().unwrap_or_default(),
                worktree,
                mode: SessionMode::Build,
            })
            .into(),
        );
        self.overlay_focus = true;
    }

    /// Open the new-thread dialog in the current project root, or in the
    /// process directory when nothing is open yet.
    pub fn open_new_thread(&mut self) {
        let cwd = self
            .current
            .as_ref()
            .and_then(|view| {
                self.project_for(&view.session)
                    .map(|project| project.root.clone())
                    .or_else(|| Some(view.session.cwd.display().to_string()))
            })
            .or_else(|| self.projects.first().map(|project| project.root.clone()))
            .unwrap_or_else(|| self.new_cwd.display().to_string());
        self.open_new_session_in(cwd, false);
    }

    /// Open the directory browser at the current project (or the home folder).
    pub fn open_project_picker(&mut self) {
        let start = self
            .current
            .as_ref()
            .map(|view| view.session.cwd.clone())
            .or_else(|| {
                self.projects
                    .first()
                    .map(|project| PathBuf::from(&project.root))
            })
            .or_else(home_dir)
            .unwrap_or_else(|| self.new_cwd.clone());
        let mut state = ProjectPickerState {
            path: start,
            entries: Vec::new(),
            error: None,
        };
        state.refresh();
        self.overlay = Some(SheetKind::OpenProject(state).into());
        self.overlay_focus = true;
    }

    /// The project a session belongs to, when the daemon reports one.
    pub fn project_for(&self, session: &Session) -> Option<&Project> {
        let id = session.project_id.as_deref()?;
        self.projects.iter().find(|project| project.id == id)
    }

    pub fn toggle_theme(&mut self) {
        self.theme = self.theme.toggle();
        self.persist_settings();
        self.set_notice(match self.theme.mode {
            crate::theme::Mode::Dark => "dark theme",
            crate::theme::Mode::Light => "light theme",
        });
    }

    pub fn toggle_sidebar(&mut self) {
        self.sidebar = !self.sidebar;
        self.persist_settings();
    }

    pub fn submit(&mut self, text: String) {
        let text = text.trim_end().to_string();
        // The daemon accepts image-only prompts, so only a completely empty
        // composer (no text and no attachments) is a no-op.
        if text.trim().is_empty() && self.attachments.is_empty() {
            return;
        }
        if let Some((id, argument)) = crate::commands::parse_slash(&text) {
            self.run_command(id, argument);
            self.composer.clear();
            return;
        }
        let Some(view) = self.current.as_ref() else {
            self.set_error("no thread is open; press Ctrl+N to create one");
            return;
        };
        let session_id = view.session.id.clone();
        if !text.trim().is_empty() {
            self.history.push(text.clone());
            if self.history.len() > 200 {
                self.history.remove(0);
            }
        }
        self.history_index = None;
        self.composer.clear();
        self.drafts.remove(&session_id);
        self.backend.send(Command::DraftSet {
            session_id: session_id.clone(),
            text: String::new(),
        });
        let images = std::mem::take(&mut self.attachments);
        // The files stay on disk: when the daemon queues the prompt it only
        // reads the images once the running turn finishes, which can be far
        // later than the submit response. Leftovers are pruned by age.
        self.backend.send(Command::Submit {
            session_id,
            text,
            images,
        });
        if let Some(view) = self.current.as_mut() {
            view.follow = true;
            view.status_note = "sending…".into();
        }
    }

    pub fn abort(&mut self) {
        if let Some(view) = self.current.as_ref() {
            let id = view.session.id.clone();
            self.backend.send(Command::Cancel(id));
            self.set_notice("abort requested");
        }
    }

    pub fn run_command(&mut self, id: &str, argument: &str) {
        match id {
            "new" => self.open_new_session(argument),
            "open" => self.open_project_picker(),
            "sessions" => {
                self.sidebar = true;
                self.overlay = None;
            }
            "model" => {
                if argument.trim().is_empty() {
                    self.open_models();
                } else if let Some(view) = self.current.as_ref() {
                    self.backend.send(Command::SetModel {
                        session_id: view.session.id.clone(),
                        model: Some(argument.trim().to_string()),
                    });
                }
            }
            "mode" => {
                if argument.trim().is_empty() {
                    self.cycle_mode();
                } else if let Some(mode) = parse_mode(argument) {
                    self.set_mode(mode);
                } else {
                    self.set_error(format!("unknown mode `{}`", argument.trim()));
                }
            }
            "interrupt" => {
                if argument.trim().is_empty() {
                    self.cycle_interrupt();
                } else if let Some(policy) = parse_interrupt(argument) {
                    self.set_interrupt(policy);
                } else {
                    self.set_error(format!("unknown interrupt policy `{}`", argument.trim()));
                }
            }
            "abort" => self.abort(),
            "context" => self.overlay = Some(SheetKind::Context.into()),
            "compact" => {
                if let Some(view) = self.current.as_ref() {
                    self.backend
                        .send(Command::CompactContext(view.session.id.clone()));
                    self.set_notice("compacting context…");
                }
            }
            "clear" => {
                if let Some(view) = self.current.as_ref() {
                    self.backend
                        .send(Command::ClearContext(view.session.id.clone()));
                    self.set_notice("context cleared for the next request");
                }
            }
            "rename" => {
                if let Some(view) = self.current.as_ref() {
                    if argument.trim().is_empty() {
                        self.overlay = Some(Overlay::TextPrompt(TextPromptState {
                            title: "Rename thread".into(),
                            value: view.session.name.clone(),
                            action: TextAction::Rename,
                        }));
                        self.overlay_focus = true;
                    } else {
                        self.backend.send(Command::Rename {
                            session_id: view.session.id.clone(),
                            name: argument.trim().to_string(),
                        });
                    }
                }
            }
            "cwd" => {
                if let Some(view) = self.current.as_ref() {
                    if argument.trim().is_empty() {
                        self.overlay = Some(Overlay::TextPrompt(TextPromptState {
                            title: "Change working directory".into(),
                            value: view.session.cwd.display().to_string(),
                            action: TextAction::Cwd,
                        }));
                        self.overlay_focus = true;
                    } else {
                        self.backend.send(Command::SetCwd {
                            session_id: view.session.id.clone(),
                            path: argument.trim().to_string(),
                        });
                    }
                }
            }
            "archive" => {
                if let Some(view) = self.current.as_ref() {
                    let archived = !view.session.archived;
                    self.backend.send(Command::Archive {
                        session_id: view.session.id.clone(),
                        archived,
                    });
                    self.set_notice(if archived {
                        "thread archived"
                    } else {
                        "thread restored"
                    });
                }
            }
            "delete" => {
                if let Some(view) = self.current.as_ref() {
                    self.overlay = Some(ConfirmKind::Delete(view.session.id.clone()).into());
                }
            }
            "details" => self.overlay = Some(SheetKind::Details.into()),
            "diff" => {
                if let Some(view) = self.current.as_ref() {
                    let id = view.session.id.clone();
                    self.backend.send(Command::Diff {
                        session_id: id,
                        staged: false,
                    });
                    self.overlay = Some(Overlay::Diff(DiffState {
                        staged: false,
                        result: None,
                    }));
                }
            }
            "search" => {
                self.search_open = true;
                self.overlay = None;
                self.overlay_focus = true;
            }
            "undo" => {
                if let Some(view) = self.current.as_ref() {
                    let id = view.session.id.clone();
                    self.backend.send(Command::Undo(id));
                    self.set_notice("undoing the last turn…");
                }
            }
            "redo" => {
                if let Some(view) = self.current.as_ref() {
                    let id = view.session.id.clone();
                    self.backend.send(Command::Redo(id));
                    self.set_notice("redoing the last undo…");
                }
            }
            "fork" => {
                if self.current.is_some() {
                    self.overlay = Some(
                        SheetKind::Fork(ForkState {
                            name: String::new(),
                            worktree: false,
                        })
                        .into(),
                    );
                    self.overlay_focus = true;
                }
            }
            "export" => {
                if let Some(view) = self.current.as_ref() {
                    let id = view.session.id.clone();
                    self.backend.send(Command::Export(id));
                    self.set_notice("exporting thread…");
                }
            }
            "theme" => {
                self.toggle_theme();
            }
            "settings" => self.open_settings(),
            "text-larger" => self.adjust_transcript_scale(0.05),
            "text-smaller" => self.adjust_transcript_scale(-0.05),
            "terminal" => {
                self.terminal.toggle();
                if self.terminal.visible {
                    self.set_notice("terminal panel opened · Ctrl+` toggles");
                }
            }
            "worktree" => {
                if let Some(view) = self.current.as_ref() {
                    if view.session.worktree.is_some() {
                        let name = view
                            .session
                            .worktree
                            .as_ref()
                            .and_then(|path| path.file_name())
                            .map(|name| name.to_string_lossy().to_string())
                            .unwrap_or_else(|| view.session.name.clone());
                        self.overlay = Some(
                            ConfirmKind::WorktreeRemove(WorktreeRemoveState {
                                session_id: view.session.id.clone(),
                                name,
                                force: false,
                            })
                            .into(),
                        );
                    } else {
                        self.overlay = Some(Overlay::TextPrompt(TextPromptState {
                            title: "Create worktree".into(),
                            value: view.session.name.clone(),
                            action: TextAction::Worktree,
                        }));
                        self.overlay_focus = true;
                    }
                }
            }
            "help" => self.overlay = Some(SheetKind::Help.into()),
            "quit" => std::process::exit(0),
            _ => {}
        }
    }

    pub fn cycle_mode(&mut self) {
        let Some(view) = self.current.as_ref() else {
            return;
        };
        let next = match view.session.mode {
            SessionMode::Chat => SessionMode::Plan,
            SessionMode::Plan => SessionMode::Build,
            SessionMode::Build => SessionMode::Auto,
            SessionMode::Auto => SessionMode::Full,
            SessionMode::Full => SessionMode::Chat,
        };
        self.set_mode(next);
    }

    pub fn set_mode(&mut self, mode: SessionMode) {
        if let Some(view) = self.current.as_ref() {
            self.backend.send(Command::SetMode {
                session_id: view.session.id.clone(),
                mode,
            });
            self.set_notice(format!("mode → {}", mode.label()));
        }
    }

    pub fn cycle_interrupt(&mut self) {
        let Some(view) = self.current.as_ref() else {
            return;
        };
        let next = match view.session.interrupt {
            InterruptPolicy::Always => InterruptPolicy::Focused,
            InterruptPolicy::Focused => InterruptPolicy::Never,
            InterruptPolicy::Never => InterruptPolicy::Always,
        };
        self.set_interrupt(next);
    }

    pub fn set_interrupt(&mut self, policy: InterruptPolicy) {
        if let Some(view) = self.current.as_ref() {
            self.backend.send(Command::SetInterrupt {
                session_id: view.session.id.clone(),
                policy,
            });
            self.set_notice(format!("interrupt policy → {}", policy.as_str()));
        }
    }

    pub fn open_models(&mut self) {
        self.backend.send(Command::ListModels { refresh: false });
        let mut state = ModelState {
            query: String::new(),
            selected: 0,
            models: Vec::new(),
            default_model: String::new(),
            stale: false,
            warnings: Vec::new(),
        };
        if let Some(cache) = &self.model_cache {
            state.models = cache.models.clone();
            state.default_model = cache.default_model.clone();
            state.stale = cache.stale;
            state.warnings = cache.warnings.clone();
        }
        self.overlay = Some(Overlay::Models(state));
        self.overlay_focus = true;
    }

    pub fn open_new_session(&mut self, name: &str) {
        self.overlay = Some(
            SheetKind::NewSession(NewSessionState {
                name: name.trim().to_string(),
                cwd: self.new_cwd.display().to_string(),
                model: self.settings.default_model.clone().unwrap_or_default(),
                worktree: false,
                mode: SessionMode::Build,
            })
            .into(),
        );
        self.overlay_focus = true;
    }

    /// Remove an attachment from the composer, deleting the transient paste
    /// immediately because it was never handed to the daemon.
    /// Forget everything the composer held for a thread that no longer
    /// exists, so the automatically selected replacement starts clean.
    pub fn forget_session_draft(&mut self, session_id: &str) {
        if self.current_id() != Some(session_id) {
            self.drafts.remove(session_id);
            self.attachment_drafts.remove(session_id);
            return;
        }
        self.current = None;
        self.composer.clear();
        self.attachments.clear();
        self.drafts.remove(session_id);
        self.attachment_drafts.remove(session_id);
        self.draft_dirty = None;
        self.focus_composer = true;
    }

    pub fn remove_attachment(&mut self, index: usize) {
        if index < self.attachments.len() {
            let path = self.attachments.remove(index);
            if let Some(path) = paste_path(&self.data_dir, &path) {
                let _ = std::fs::remove_file(path);
            }
        }
    }

    pub fn open_palette(&mut self, from_slash: bool) {
        self.palette_selected = 0;
        let _ = from_slash;
        self.overlay = Some(Overlay::Palette(PaletteState {
            query: String::new(),
            selected: 0,
        }));
        self.overlay_focus = true;
    }

    pub fn select_session(&mut self, session_id: &str) {
        if self.current_id() == Some(session_id) {
            self.focus_composer = true;
            return;
        }
        if let Some(current) = self.current.as_ref() {
            self.drafts
                .insert(current.session.id.clone(), self.composer.clone());
            if self.attachments.is_empty() {
                self.attachment_drafts.remove(&current.session.id);
            } else {
                self.attachment_drafts.insert(
                    current.session.id.clone(),
                    std::mem::take(&mut self.attachments),
                );
            }
            self.backend.send(Command::DraftSet {
                session_id: current.session.id.clone(),
                text: self.composer.clone(),
            });
        }
        self.composer.clear();
        self.composer = self.drafts.remove(session_id).unwrap_or_default();
        self.attachments = self
            .attachment_drafts
            .remove(session_id)
            .unwrap_or_default();
        // Swap the view on this frame: the cache holds what the target looked
        // like last time, so the transcript is never blank while attach runs.
        switch_view(
            &mut self.current,
            &mut self.view_cache,
            &mut self.expanded_by_session,
            &mut self.expanded,
            session_id,
        );
        self.backend.send(Command::Attach(session_id.to_string()));
        self.focus_composer = true;
    }

    /// Drain up to `MAX_EVENTS_PER_FRAME` events, then repaint for the rest.
    ///
    /// A `session.list` of a few thousand sessions would otherwise be handled
    /// inside the frame that is supposed to draw the result, and the window
    /// would freeze while it applied them.
    fn poll_backend(&mut self, ctx: &egui::Context) {
        // The cap lives in `drain_at_most`, which the tests exercise directly:
        // draining into a batch first keeps the backend borrow separate from
        // the `&mut self` each handler needs.
        let mut batch: Vec<Event> = Vec::new();
        let mut recv = || self.backend.try_recv();
        let drained = drain_at_most(&mut recv, MAX_EVENTS_PER_FRAME, &mut |event| {
            batch.push(event)
        });
        for event in batch {
            self.handle_event(event, ctx);
        }
        if drained == MAX_EVENTS_PER_FRAME {
            // Still backed up: one more frame continues where this one stopped.
            ctx.request_repaint();
        }
    }

    fn handle_event(&mut self, event: Event, ctx: &egui::Context) {
        match event {
            Event::Hello(hello) => {
                // The daemon names the file it actually loaded; prefer that over
                // this process's own resolution so the display cannot diverge.
                let daemon_config = (!hello.config_path.trim().is_empty())
                    .then(|| PathBuf::from(&hello.config_path));
                self.daemon_config = daemon_config;
                self.daemon_started_ms = Some(hello.started_at_ms);
                // A new daemon means new facts; force the derivation to re-read
                // rather than reuse whatever the previous socket produced.
                self.sandbox_facts = None;
                self.refresh_sandbox();
                self.hello = Some(hello);
                self.connection = Connection::Ready;
                self.pending_create = false;
                // A reconnect starts from a clean slate: no card from the dead
                // socket survives, and the list is re-pulled so the header and
                // footer stop showing the previous connection's state.
                self.error = None;
                self.drop_stale_cards();
                for command in ready_commands(self.current.as_ref()) {
                    self.backend.send(command);
                }
            }
            Event::Sessions { sessions, projects } => {
                self.sessions = sessions;
                self.projects = projects;
                self.sessions_rev += 1;
                self.projects_rev += 1;
                self.sort_sessions();
                // Keep the open thread's metadata in step with the list; the
                // refreshed status is what ends the busy repaint loop.
                if let Some(id) = self.current_id().map(str::to_string) {
                    if let Some(session) = self.sessions.iter().find(|session| session.id == id) {
                        if let Some(view) = self.current.as_mut() {
                            view.session = session.clone();
                        }
                    }
                }
                if self.current.is_none() {
                    // Prefer a live thread: opening the window should not land
                    // on something the user archived last week.
                    let wanted = self
                        .initial_session
                        .clone()
                        .filter(|id| self.sessions.iter().any(|session| &session.id == id))
                        .or_else(|| {
                            self.sessions
                                .iter()
                                .find(|session| !session.archived)
                                .or_else(|| self.sessions.first())
                                .map(|session| session.id.clone())
                        });
                    if let Some(id) = wanted {
                        self.initial_session = None;
                        self.select_session(&id);
                    }
                }
            }
            Event::ProjectDeleted(project_id) => {
                self.projects.retain(|project| project.id != project_id);
                self.projects_rev += 1;
                self.collapsed_projects.remove(&project_id);
                self.set_notice("project removed · threads and files kept");
            }
            Event::Attached(attached) => {
                let attached = *attached;
                let id = attached.session.id.clone();
                if let Some(existing) = self.sessions.iter_mut().find(|session| session.id == id) {
                    *existing = attached.session.clone();
                }
                self.current = Some(View::new(attached));
                self.sessions_rev += 1;
                self.sessions
                    .sort_by_key(|session| std::cmp::Reverse(session.updated_at));
                if let Some(view) = self.current.as_ref() {
                    self.composer = self.drafts.remove(&view.session.id).unwrap_or_default();
                    self.terminal.set_cwd(view.session.cwd.clone());
                }
                self.backend.send(Command::ContextInfo(id.clone()));
                self.backend.send(Command::Approvals(Some(id.clone())));
                self.backend.send(Command::Todos(id.clone()));
                self.backend.send(Command::DraftGet(id));
                self.focus_composer = true;
                self.error = None;
            }
            Event::Session(session) => {
                let created = self.pending_create;
                self.pending_create = false;
                self.upsert_session(session.clone());
                if created {
                    self.select_session(&session.id);
                } else if self.current_id() == Some(session.id.as_str()) {
                    // Rename, cd and archive answer with the stored session;
                    // without copying it back the header kept the old name and
                    // working directory.
                    self.terminal.set_cwd(session.cwd.clone());
                    if let Some(view) = self.current.as_mut() {
                        view.session = session;
                    }
                }
            }
            Event::Models(models) => {
                self.model_cache = Some(models.clone());
                if let Some(Overlay::Models(state)) = self.overlay.as_mut() {
                    state.models = models.models;
                    state.default_model = models.default_model;
                    state.stale = models.stale;
                    state.warnings = models.warnings;
                }
            }
            Event::Context { session_id, ledger } => {
                if self.current_id() == Some(session_id.as_str()) {
                    if let Some(view) = self.current.as_mut() {
                        view.context = Some(*ledger);
                    }
                }
            }
            Event::Approvals {
                session_id,
                approvals,
            } => {
                let relevant = session_id
                    .as_deref()
                    .is_none_or(|id| self.current_id() == Some(id));
                if relevant {
                    let Some(pending) = approvals.first() else {
                        // The daemon no longer holds an approval for this
                        // thread (it was answered from another client, or the
                        // turn ended): drop the card instead of leaving a dead
                        // prompt on screen.
                        if let Some(view) = self.current.as_mut() {
                            view.approval = None;
                        }
                        return;
                    };
                    let already = self
                        .current
                        .as_ref()
                        .and_then(|view| view.approval.as_ref())
                        .is_some_and(|card| card.approval_id == pending.approval_id);
                    if !already {
                        if let Some(view) = self.current.as_mut() {
                            view.approval = Some(ApprovalCard::from_info(pending.clone()));
                        }
                    }
                }
            }
            Event::History {
                session_id,
                events,
                has_more,
            } => {
                if self.current_id() == Some(session_id.as_str()) {
                    if let Some(view) = self.current.as_mut() {
                        view.prepend_events(events);
                        view.has_more = has_more;
                    }
                }
            }
            Event::Todos { session_id, items } => {
                if self.current_id() == Some(session_id.as_str()) {
                    if let Some(view) = self.current.as_mut() {
                        view.todos = items;
                    }
                }
            }
            Event::Undone {
                session_id,
                redo,
                result,
            } => {
                let mut note = if redo {
                    format!("redo: {} event(s) restored", result.changed)
                } else {
                    format!("undo: {} event(s) hidden", result.changed)
                };
                if result.files_restored > 0 || result.files_removed > 0 {
                    note.push_str(&format!(
                        " · {} restored, {} removed",
                        result.files_restored, result.files_removed
                    ));
                }
                if !result.warnings.is_empty() {
                    note.push_str(&format!(" · {} warning(s)", result.warnings.len()));
                }
                self.set_notice(note);
                // Only reload the transcript if this thread is still on
                // screen; attaching would otherwise switch the user back from
                // whatever they opened since.
                if self.current_id() == Some(session_id.as_str()) {
                    self.backend.send(Command::Attach(session_id));
                }
                self.backend.send(Command::RefreshSessions);
            }
            Event::Forked(session) => {
                let id = session.id.clone();
                self.upsert_session(session);
                self.set_notice("thread forked");
                self.select_session(&id);
            }
            Event::Diff {
                session_id,
                staged,
                result,
            } => {
                if self.current_id() == Some(session_id.as_str()) {
                    match self.overlay.as_mut() {
                        // Ignore a late answer for the other tab: it would
                        // otherwise overwrite the diff the user is looking at.
                        Some(Overlay::Diff(state)) if state.staged == staged => {
                            state.result = Some(result);
                        }
                        Some(Overlay::Diff(_)) => {}
                        _ => {
                            self.overlay = Some(Overlay::Diff(DiffState {
                                staged,
                                result: Some(result),
                            }));
                        }
                    }
                }
            }
            Event::Exported { session_id, json } => {
                if self.current_id() == Some(session_id.as_str()) {
                    let name = self
                        .current
                        .as_ref()
                        .map(|view| view.session.name.clone())
                        .unwrap_or_else(|| "thread".into());
                    let saved = save_export(&self.data_dir, &name, &json).ok();
                    if let Some(path) = saved.as_deref() {
                        self.set_notice(format!("exported to {path}"));
                    }
                    self.overlay = Some(
                        SheetKind::Export(ExportState {
                            session_name: name,
                            json,
                            saved,
                        })
                        .into(),
                    );
                }
            }
            Event::Draft { session_id, text } => {
                if self.current_id() == Some(session_id.as_str())
                    && self.composer.trim().is_empty()
                    && !text.is_empty()
                {
                    self.composer = text.clone();
                    self.drafts.insert(session_id, text);
                }
            }
            Event::WorktreeCreated(session) => {
                let id = session.id.clone();
                self.upsert_session(session);
                self.set_notice("worktree created");
                self.backend.send(Command::Attach(id));
            }
            Event::WorktreeRemoved {
                session_id,
                removed,
                message,
            } => {
                if removed {
                    self.set_notice(message);
                    self.backend.send(Command::RefreshSessions);
                    if self.current_id() == Some(session_id.as_str()) {
                        self.backend.send(Command::Attach(session_id));
                    }
                } else {
                    self.set_error(message);
                }
            }
            Event::Notification(notification) => self.notification(notification),
            Event::Error { context, message } => {
                if context == "connect" || context == "hello" {
                    // The socket never became usable; leaving the window in
                    // "connecting" spins the 50 ms repaint loop forever.
                    self.connection = Connection::Failed;
                }
                // A failed create must not select whichever session reports
                // next.
                self.pending_create = false;
                self.set_error(format!("{context}: {message}"));
                ctx.request_repaint();
            }
            Event::Closed(reason) => {
                self.connection = Connection::Closed;
                // Nothing on this socket can complete or be answered any more,
                // so every view drops its live state instead of spinning at
                // 50 ms for a turn that will never finish.
                for view in self.current.iter_mut() {
                    mark_disconnected(view, &reason);
                }
                self.set_error(format!("daemon connection closed: {reason}"));
            }
            Event::ApprovalResult {
                session_id,
                accepted,
                ..
            } => {
                if self.current_id() == Some(session_id.as_str()) {
                    if !accepted {
                        // The response was already resolved or expired while
                        // the card had been cleared optimistically.
                        self.set_error("the approval was no longer pending");
                    }
                    // A session can hold more than one request (queued tool
                    // calls, sub-agents); reload so the next card is shown.
                    self.backend.send(Command::Approvals(Some(session_id)));
                }
            }
            Event::InputResult {
                session_id,
                accepted,
                ..
            } => {
                if !accepted && self.current_id() == Some(session_id.as_str()) {
                    self.set_error("the question was no longer pending");
                    self.backend.send(Command::Attach(session_id));
                }
            }
            Event::Resynced { session_id, events } => {
                if self.current_id() == Some(session_id.as_str()) {
                    let added = events.len();
                    if let Some(view) = self.current.as_mut() {
                        for event in events {
                            view.push_event(event);
                        }
                        if added > 0 {
                            view.restore_pending_cards();
                        }
                    }
                    self.set_notice(if added == 0 {
                        "resynced · no events were missed".to_string()
                    } else {
                        format!("resynced · {added} missed event(s)")
                    });
                }
            }
        }
    }

    fn notification(&mut self, notification: eix_core::Notification) {
        let params = &notification.params;
        match notification.method.as_str() {
            "session.updated" => {
                if let Ok(session) = serde_json::from_value::<Session>(params.clone()) {
                    let id = session.id.clone();
                    self.upsert_session(session.clone());
                    if let Some(view) = self.current.as_mut() {
                        if view.session.id == id {
                            view.session = session;
                        }
                    }
                }
            }
            "session.attention" => {
                if let (Some(session_id), Some(status)) = (
                    params.get("session_id").and_then(Value::as_str),
                    params.get("status").and_then(Value::as_str),
                ) {
                    if let Ok(status) = status.parse::<SessionStatus>() {
                        if let Some(session) = self
                            .sessions
                            .iter_mut()
                            .find(|session| session.id == session_id)
                        {
                            session.status = status;
                        }
                        if self.current_id() == Some(session_id) {
                            if let Some(view) = self.current.as_mut() {
                                view.session.status = status;
                            }
                            if status.needs_attention() {
                                self.set_notice(format!("session {}", status.as_str()));
                            }
                        }
                    }
                }
            }
            "turn.started" => {
                if let Ok(started) = serde_json::from_value::<TurnRef>(params.clone()) {
                    if self.current_id() == Some(started.session_id.as_str()) {
                        if let Some(view) = self.current.as_mut() {
                            if view
                                .stream
                                .as_ref()
                                .is_none_or(|stream| stream.turn_id != started.turn_id)
                            {
                                view.stream = Some(StreamState {
                                    turn_id: started.turn_id,
                                    text: String::new(),
                                    reasoning: String::new(),
                                });
                            }
                            view.retry = None;
                            view.session.status = SessionStatus::Running;
                            view.status_note = "running".into();
                            // A turn that starts from the queue consumes the
                            // row that was waiting for it.
                            if !view.queued.is_empty() {
                                view.queued.remove(0);
                            }
                            view.follow = true;
                        }
                    }
                }
            }
            "message.delta" | "reasoning.delta" => {
                if let Ok(delta) = serde_json::from_value::<DeltaParams>(params.clone()) {
                    if self.current_id() == Some(delta.session_id.as_str()) {
                        if let Some(view) = self.current.as_mut() {
                            let reasoning = notification.method == "reasoning.delta";
                            if view
                                .stream
                                .as_ref()
                                .is_none_or(|stream| stream.turn_id != delta.turn_id)
                            {
                                view.stream = Some(StreamState {
                                    turn_id: delta.turn_id.clone(),
                                    text: String::new(),
                                    reasoning: String::new(),
                                });
                            }
                            if let Some(stream) = view.stream.as_mut() {
                                if reasoning {
                                    stream.reasoning.push_str(&delta.delta);
                                } else {
                                    stream.text.push_str(&delta.delta);
                                }
                            }
                            view.retry = None;
                            view.session.status = SessionStatus::Running;
                        }
                    }
                }
            }
            "message.reset" => {
                if let Ok(reset) = serde_json::from_value::<TurnRef>(params.clone()) {
                    if self.current_id() == Some(reset.session_id.as_str()) {
                        if let Some(view) = self.current.as_mut() {
                            if view
                                .stream
                                .as_ref()
                                .is_some_and(|stream| stream.turn_id == reset.turn_id)
                            {
                                view.stream = None;
                            }
                        }
                    }
                }
            }
            "turn.retrying" => {
                if let Ok(retry) = serde_json::from_value::<TurnRetrying>(params.clone()) {
                    if self.current_id() == Some(retry.session_id.as_str()) {
                        if let Some(view) = self.current.as_mut() {
                            if view
                                .stream
                                .as_ref()
                                .is_some_and(|stream| stream.turn_id == retry.turn_id)
                            {
                                view.stream = None;
                            }
                            let delay = retry.delay_ms as f64 / 1000.0;
                            let progress = if retry.max_attempts == 0 {
                                format!("retrying {}", retry.attempt)
                            } else {
                                format!("retrying {}/{}", retry.attempt, retry.max_attempts)
                            };
                            let reason = if retry.reason.is_empty() {
                                String::new()
                            } else {
                                format!(": {}", retry.reason)
                            };
                            view.retry = Some(format!("{progress} in {delay:.1}s{reason}"));
                            view.status_note = "retrying".into();
                        }
                    }
                }
            }
            "turn.completed" => {
                if let Ok(done) = serde_json::from_value::<TurnCompleted>(params.clone()) {
                    if self.current_id() == Some(done.session_id.as_str()) {
                        if let Some(view) = self.current.as_mut() {
                            if view
                                .stream
                                .as_ref()
                                .is_some_and(|stream| stream.turn_id != done.turn_id)
                            {
                                return;
                            }
                            view.stream = None;
                            view.retry = None;
                            view.follow = true;
                            // A question cannot outlive its turn. A blocking
                            // approval is reloaded below in case the daemon
                            // still holds one; a staged patch is kept until
                            // the user answers it.
                            view.input = None;
                            if view.session.status != SessionStatus::AwaitingApproval {
                                view.approval = None;
                            }
                            if let Some(error) = done.error {
                                view.status_note = "error".into();
                                self.set_error(error);
                            } else if done.cancelled {
                                view.status_note = "cancelled".into();
                            } else {
                                view.status_note = match done.cost {
                                    Some(cost) => format!("idle · ${cost:.4}"),
                                    None => "idle".into(),
                                };
                            }
                        }
                        self.backend.send(Command::RefreshSessions);
                        let id = done.session_id.clone();
                        self.backend.send(Command::ContextInfo(id.clone()));
                        self.backend.send(Command::Approvals(Some(id.clone())));
                        self.backend.send(Command::Todos(id));
                    }
                }
            }
            "session.event" => {
                if let Ok(event) = serde_json::from_value::<StoredEvent>(params.clone()) {
                    if self.current_id() == Some(event.session_id.as_str()) {
                        self.handle_stored_event(event);
                    }
                }
            }
            "tool.approval_required" => {
                let session_id = params
                    .get("session_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                if let Ok(payload) =
                    serde_json::from_value::<ApprovalRequiredPayload>(params.clone())
                {
                    if self.current_id() == Some(session_id.as_str()) {
                        if let Some(view) = self.current.as_mut() {
                            view.follow = true;
                            view.approval = Some(ApprovalCard::from_payload(payload));
                            view.session.status = SessionStatus::AwaitingApproval;
                        }
                    }
                }
            }
            "tool.approval_queued" => {
                if let Some(summary) = params.get("summary").and_then(Value::as_str) {
                    self.set_notice(format!("approval queued: {summary}"));
                }
            }
            "tool.completed" => {
                if let (Some(session_id), Some(call_id)) = (
                    params.get("session_id").and_then(Value::as_str),
                    params.get("call_id").and_then(Value::as_str),
                ) {
                    if self.current_id() == Some(session_id) {
                        if let Some(view) = self.current.as_mut() {
                            if view
                                .approval
                                .as_ref()
                                .is_some_and(|card| card.call_id == call_id)
                            {
                                view.approval = None;
                            }
                            if view
                                .input
                                .as_ref()
                                .is_some_and(|card| card.call_id == call_id)
                            {
                                view.input = None;
                            }
                        }
                    }
                }
            }
            "input.required" => {
                let session_id = params
                    .get("session_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                if let Ok(payload) = serde_json::from_value::<InputRequiredPayload>(params.clone())
                {
                    if self.current_id() == Some(session_id.as_str()) {
                        if let Some(view) = self.current.as_mut() {
                            view.follow = true;
                            view.input = Some(InputCard::from_payload(payload));
                            view.session.status = SessionStatus::AwaitingInput;
                        }
                    }
                }
            }
            "prompt.queued" => {
                if let Some(session_id) = params.get("session_id").and_then(Value::as_str) {
                    if self.current_id() == Some(session_id) {
                        if let Some(view) = self.current.as_mut() {
                            view.status_note = "queued · waiting for the running turn".into();
                        }
                    }
                }
            }
            "prompt.failed" => {
                let session_id = params.get("session_id").and_then(Value::as_str);
                let mine = session_id.is_none_or(|id| self.current_id() == Some(id));
                if mine {
                    if let Some(error) = params.get("error").and_then(Value::as_str) {
                        self.set_error(error);
                    }
                }
                // The daemon skips one queued prompt when its images cannot be
                // read, so drop the row it will never run.
                if mine {
                    if let Some(view) = self.current.as_mut() {
                        if !view.queued.is_empty() {
                            view.queued.remove(0);
                        }
                    }
                }
            }
            "prompt.steered" => {
                // Queued prompts folded into the running turn leave the queue;
                // without this the rows stayed on screen after they had run.
                let session_id = params.get("session_id").and_then(Value::as_str);
                let count = params.get("count").and_then(Value::as_u64).unwrap_or(0) as usize;
                if session_id.is_none_or(|id| self.current_id() == Some(id)) {
                    if let Some(view) = self.current.as_mut() {
                        view.queued.drain(..count.min(view.queued.len()));
                    }
                }
            }
            "prompt.cancelled" => {
                let session_id = params.get("session_id").and_then(Value::as_str);
                if session_id.is_none_or(|id| self.current_id() == Some(id)) {
                    if let Some(view) = self.current.as_mut() {
                        view.status_note = "cancelled".into();
                        // Cancelling drops the whole queue, so the rows are
                        // stale immediately.
                        view.queued.clear();
                    }
                }
            }
            "context.compacting" => {
                if let Some(session_id) = params.get("session_id").and_then(Value::as_str) {
                    if self.current_id() == Some(session_id) {
                        if let Some(view) = self.current.as_mut() {
                            view.status_note = "compacting context…".into();
                        }
                    }
                }
            }
            "context.compact_failed" => {
                if let Some(error) = params.get("error").and_then(Value::as_str) {
                    self.set_error(format!("compaction failed: {error}"));
                }
            }
            "context.compact_skipped" => {
                self.set_notice("compaction skipped: it would free too little");
            }
            "patch.proposed" => {
                if let Some(path) = params.get("path").and_then(Value::as_str) {
                    self.set_notice(format!("patch staged: {path}"));
                }
            }
            "patch.applied" | "patch.rejected" | "patch.conflict" => {
                if let Some(path) = params.get("path").and_then(Value::as_str) {
                    self.set_notice(format!("{}: {path}", notification.method));
                }
            }
            "model.updated" => {
                if let Some(model) = params.get("model").and_then(Value::as_str) {
                    if let Some(hello) = self.hello.as_mut() {
                        hello.model = model.to_string();
                    }
                    self.set_notice(format!("default model → {model}"));
                }
            }
            "model.catalog" => {
                if let Some(models) = params.get("models").cloned() {
                    if let Ok(models) = serde_json::from_value::<Vec<ModelInfo>>(models) {
                        if let Some(Overlay::Models(state)) = self.overlay.as_mut() {
                            state.models = models;
                        }
                    }
                }
            }
            "config.error" => {
                if let Some(error) = params.get("error").and_then(Value::as_str) {
                    self.set_error(format!("config error: {error}"));
                }
            }
            "config.warning" => {
                if let Some(message) = params.get("message").and_then(Value::as_str) {
                    self.set_notice(format!("config warning: {message}"));
                }
            }
            "session.reset" => {
                if let Some(session_id) = params.get("session_id").and_then(Value::as_str) {
                    if self.current_id() == Some(session_id) {
                        self.backend.send(Command::Attach(session_id.to_string()));
                    }
                }
            }
            "stream.lagged" => {
                // Notifications were dropped, not just delayed: pull the stored
                // events after the newest seq so the transcript heals instead
                // of silently missing turns.
                if let Some(view) = self.current.as_ref() {
                    if !view.events.is_empty() {
                        self.backend.send(Command::Resync {
                            session_id: view.session.id.clone(),
                            after_seq: view.last_seq,
                        });
                    }
                }
                let skipped = params
                    .get("skipped")
                    .map(|value| format!(" ({value})"))
                    .unwrap_or_default();
                self.set_notice(format!("stream lagged{skipped}; resyncing…"));
            }
            "agent.spawned" | "agent.completed" => {
                if let Some(name) = params.get("name").and_then(Value::as_str) {
                    self.set_notice(format!("sub-agent {name}"));
                }
            }
            "integration.updated" => {
                if let Some(status) = params.get("status").and_then(Value::as_str) {
                    self.set_notice(format!("integration · {status}"));
                }
            }
            _ => {}
        }
    }

    fn handle_stored_event(&mut self, event: StoredEvent) {
        let kind = event.kind;
        let payload = event.payload.clone();
        if let Some(view) = self.current.as_mut() {
            view.push_event(event);
        }
        match kind {
            EventKind::AssistantMessage => {
                if let Some(view) = self.current.as_mut() {
                    view.stream = None;
                    if let Ok(message) =
                        serde_json::from_value::<eix_core::AssistantMessagePayload>(payload.clone())
                    {
                        if message.cancelled {
                            view.status_note = "cancelled".into();
                        }
                    }
                }
            }
            EventKind::Error => {
                if let Some(message) = payload.get("message").and_then(Value::as_str) {
                    self.set_error(message.to_string());
                }
            }
            EventKind::ContextCompacted => {
                if let Some(view) = self.current.as_mut() {
                    view.status_note = "context compacted".into();
                }
                if let Some(id) = self.current_id().map(str::to_string) {
                    self.backend.send(Command::ContextInfo(id));
                }
            }
            EventKind::ApprovalRequired => {
                if let Ok(payload) =
                    serde_json::from_value::<ApprovalRequiredPayload>(payload.clone())
                {
                    if let Some(view) = self.current.as_mut() {
                        view.approval = Some(ApprovalCard::from_payload(payload));
                        view.session.status = SessionStatus::AwaitingApproval;
                        view.follow = true;
                    }
                }
            }
            EventKind::ApprovalResolved => {
                if let Some(id) = payload.get("approval_id").and_then(Value::as_str) {
                    if let Some(view) = self.current.as_mut() {
                        if view
                            .approval
                            .as_ref()
                            .is_some_and(|card| card.approval_id == id)
                        {
                            view.approval = None;
                        }
                    }
                }
            }
            EventKind::InputRequired => {
                if let Ok(payload) = serde_json::from_value::<InputRequiredPayload>(payload.clone())
                {
                    if let Some(view) = self.current.as_mut() {
                        view.input = Some(InputCard::from_payload(payload));
                        view.session.status = SessionStatus::AwaitingInput;
                        view.follow = true;
                    }
                }
            }
            EventKind::InputAnswered => {
                if let Some(id) = payload.get("input_id").and_then(Value::as_str) {
                    if let Some(view) = self.current.as_mut() {
                        if view.input.as_ref().is_some_and(|card| card.input_id == id) {
                            view.input = None;
                        }
                    }
                }
            }
            EventKind::Mode => {
                if let Some(mode) = payload.get("to").and_then(Value::as_str) {
                    if let Some(mode) = parse_mode(mode) {
                        if let Some(view) = self.current.as_mut() {
                            view.session.mode = mode;
                        }
                    }
                }
            }
            EventKind::StatusChanged => {
                if let Some(status) = payload.get("to").and_then(Value::as_str) {
                    if let Ok(status) = status.parse::<SessionStatus>() {
                        if let Some(view) = self.current.as_mut() {
                            view.session.status = status;
                        }
                    }
                }
            }
            _ => {}
        }
    }

    fn upsert_session(&mut self, session: Session) {
        if let Some(existing) = self
            .sessions
            .iter_mut()
            .find(|existing| existing.id == session.id)
        {
            *existing = session;
        } else {
            self.sessions.push(session);
        }
        self.sessions_rev += 1;
        self.sort_sessions();
    }

    fn sort_sessions(&mut self) {
        self.sessions
            .sort_by_key(|session| std::cmp::Reverse(session.updated_at));
    }

    fn flush_draft(&mut self) {
        let Some((session_id, at)) = self.draft_dirty.clone() else {
            return;
        };
        if at.elapsed() < Duration::from_millis(700) {
            return;
        }
        if self.current_id() == Some(session_id.as_str()) {
            self.backend.send(Command::DraftSet {
                session_id: session_id.clone(),
                text: self.composer.clone(),
            });
            self.drafts
                .insert(session_id.clone(), self.composer.clone());
        }
        self.draft_dirty = None;
    }
}

#[derive(Deserialize)]
struct TurnRef {
    session_id: String,
    turn_id: String,
}

#[derive(Deserialize)]
struct DeltaParams {
    session_id: String,
    turn_id: String,
    #[serde(default)]
    delta: String,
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
    reason: String,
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
}

fn parse_mode(value: &str) -> Option<SessionMode> {
    Some(match value.trim().to_ascii_lowercase().as_str() {
        "chat" => SessionMode::Chat,
        "plan" => SessionMode::Plan,
        "build" => SessionMode::Build,
        "auto" => SessionMode::Auto,
        "full" => SessionMode::Full,
        _ => return None,
    })
}

fn parse_interrupt(value: &str) -> Option<InterruptPolicy> {
    Some(match value.trim().to_ascii_lowercase().as_str() {
        "always" => InterruptPolicy::Always,
        "focused" => InterruptPolicy::Focused,
        "never" => InterruptPolicy::Never,
        _ => return None,
    })
}

/// Where composer pastes are written: the daemon's spill tree, which its path
/// guard accepts even though it sits outside the workspace.
fn paste_dir(data_dir: &std::path::Path) -> PathBuf {
    data_dir.join("spill").join("pasted")
}

/// Delete composer pastes that no recent turn can reference.
///
/// Submitted images become content-addressed blobs, so the source file is
/// disposable, but a queued prompt may still point at it long after the submit
/// returned. Age is the only safe signal the desktop has at startup.
fn prune_paste_files(data_dir: &std::path::Path) -> usize {
    const MAX_AGE: Duration = Duration::from_secs(30 * 24 * 60 * 60);
    let dir = paste_dir(data_dir);
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        if !name.to_string_lossy().starts_with("paste-") {
            continue;
        }
        let recent = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age < MAX_AGE);
        if !recent && std::fs::remove_file(&path).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// Resolve a composer attachment to a transient paste under the data dir.
fn paste_path(data_dir: &std::path::Path, raw: &str) -> Option<PathBuf> {
    let path = PathBuf::from(raw);
    let dir = paste_dir(data_dir);
    let name = path.file_name()?.to_string_lossy();
    (name.starts_with("paste-") && path.parent() == Some(dir.as_path())).then_some(path)
}

fn save_export(data_dir: &std::path::Path, name: &str, json: &str) -> std::io::Result<String> {
    let safe: String = name
        .chars()
        .map(|ch| {
            if ch.is_alphanumeric() || ch == '-' || ch == '_' || ch == '.' {
                ch
            } else {
                '-'
            }
        })
        .collect();
    let safe = safe.trim_matches('-');
    let safe = if safe.is_empty() { "session" } else { safe };
    let dir = data_dir.join("exports");
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(format!("{safe}.json"));
    std::fs::write(&path, json)?;
    Ok(path.display().to_string())
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_backend(ctx);
        let terminal_changed = self.terminal.poll();
        self.flush_draft();
        if self.applied_theme != self.theme {
            self.theme.apply(ctx);
            self.applied_theme = self.theme;
        }
        self.handle_shortcuts(ctx);
        self.draw(ctx);
        self.guard_close(ctx);
        if terminal_changed {
            // A command printed something; that is an event, not a tick.
            ctx.request_repaint();
        }
        let state = RepaintState {
            notice_left: self
                .notice
                .as_ref()
                .map(|(_, at)| NOTICE_TTL.saturating_sub(at.elapsed())),
            mermaid_pending: self.mermaid_pending,
            streaming: self.current.as_ref().is_some_and(|view| view.is_running()),
            terminal_running: self.terminal.running,
            connecting: self.connection == Connection::Connecting,
        };
        // `None` means an idle window: no timer, no wakeup, 0% CPU until the
        // backend or the user produces something.
        if let Some(wait) = next_repaint(state) {
            ctx.request_repaint_after(wait);
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.persist_settings();
    }
}

impl App {
    /// Refuse the first close while a turn is still running.
    ///
    /// Closing mid-turn leaves the daemon working for a window that is gone,
    /// so the first request is cancelled and explained; a second close during
    /// the same session quits, which is the escape hatch a stuck turn needs.
    pub(crate) fn guard_close(&mut self, ctx: &egui::Context) {
        if !ctx.input(|input| input.viewport().close_requested()) {
            return;
        }
        let busy =
            self.terminal.running || self.current.as_ref().is_some_and(|view| view.is_running());
        if !busy || self.pending_close {
            return;
        }
        ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
        self.pending_close = true;
        self.set_notice("a turn is still running · close again to quit anyway");
        some_confirm_window(ctx, &mut self.pending_close);
    }
}

/// The one-dialog confirmation drawn from this module.
///
/// `ui.rs` owns the window chrome; this keeps the close guard self-contained so
/// it can be exercised without the full draw pass.
pub(crate) fn some_confirm_window(ctx: &egui::Context, pending: &mut bool) {
    let mut stay = false;
    egui::Window::new("Turn still running")
        .id(egui::Id::new("eix-close-confirm"))
        .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
        .collapsible(false)
        .resizable(false)
        .show(ctx, |ui| {
            ui.label("The agent is still working. Quit and abandon the turn?");
            ui.horizontal(|ui| {
                if ui.button("Quit").clicked() {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
                if ui.button("Keep working").clicked() {
                    stay = true;
                }
            });
        });
    if stay {
        *pending = false;
    }
}

/// The commands a fresh connection needs before the window is truthful.
///
/// The list fills the rail, header and footer; the attach re-opens whatever
/// thread was on screen when the socket died.
pub(crate) fn ready_commands(view: Option<&View>) -> Vec<Command> {
    let mut commands = vec![Command::RefreshSessions];
    if let Some(view) = view {
        commands.push(Command::Attach(view.session.id.clone()));
    }
    commands
}

/// Drop the live state of a view whose socket is gone.
///
/// A half-written turn cannot finish and a card cannot be answered once the
/// connection is dead, so keeping either only makes the window spin at 50 ms
/// (or invite a click that goes nowhere). The reason is parked in
/// `status_note` so the header can explain the disconnect without `ui.rs`
/// needing a new field.
pub(crate) fn mark_disconnected(view: &mut View, reason: &str) {
    view.stream = None;
    view.retry = None;
    view.approval = None;
    view.input = None;
    if view.session.status.is_busy() {
        view.session.status = SessionStatus::Idle;
    }
    view.status_note = format!("disconnected: {reason}");
}

impl View {
    /// Clear cards the dead socket can no longer resolve.
    pub(crate) fn drop_cards(&mut self) {
        self.approval = None;
        self.input = None;
    }
}

impl App {
    /// Clear cards the dead socket can no longer resolve.
    pub(crate) fn drop_stale_cards(&mut self) {
        if let Some(view) = self.current.as_mut() {
            view.drop_cards();
        }
    }
}

// Silence unused imports that are part of the public state surface.
#[allow(dead_code)]
fn _keep_types(_: ModelListResult, _: HunkInfo, _: Instant) {}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .or_else(|| std::env::var_os("USERPROFILE").filter(|value| !value.is_empty()))
        .map(PathBuf::from)
}

/// The surfaces `Esc` may close, innermost last.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Layer {
    Overlay,
    SearchText,
    Search,
    Sidebar,
    ComposerFocus,
}

/// Pop exactly one layer: the innermost that is open.
pub(crate) fn escape_target(
    overlay: bool,
    search_open: bool,
    search_text: bool,
    sidebar: bool,
) -> Layer {
    if overlay {
        Layer::Overlay
    } else if search_open && search_text {
        Layer::SearchText
    } else if search_open {
        Layer::Search
    } else if sidebar {
        Layer::Sidebar
    } else {
        Layer::ComposerFocus
    }
}

/// Pop one element off a layer stack; used by the Esc tests to pin "one layer".
#[cfg(test)]
pub(crate) fn pop_layer(layers: &mut Vec<Layer>) -> Option<Layer> {
    layers.pop()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `Esc` pops one layer per press, innermost first, and never answers a
    /// pending card.
    #[test]
    fn escape_pops_exactly_one_layer() {
        // Overlay over search-with-text over the rail.
        assert_eq!(escape_target(true, true, true, true), Layer::Overlay);
        // Overlay gone: the typed search text goes next, alone.
        assert_eq!(escape_target(false, true, true, true), Layer::SearchText);
        // Text gone: the search box itself closes, the rail stays open.
        assert_eq!(escape_target(false, true, false, true), Layer::Search);
        // Search gone: now the rail.
        assert_eq!(escape_target(false, false, false, true), Layer::Sidebar);
        assert_eq!(
            escape_target(false, false, false, false),
            Layer::ComposerFocus
        );
    }

    /// Three stacked layers unwind one at a time: 3 → 2 → 1 → 0.
    #[test]
    fn three_stacked_layers_unwind_one_per_call() {
        let mut layers = vec![Layer::Sidebar, Layer::Search, Layer::Overlay];
        assert_eq!(pop_layer(&mut layers), Some(Layer::Overlay));
        assert_eq!(layers.len(), 2);
        assert_eq!(pop_layer(&mut layers), Some(Layer::Search));
        assert_eq!(layers.len(), 1);
        assert_eq!(pop_layer(&mut layers), Some(Layer::Sidebar));
        assert_eq!(layers.len(), 0);
        assert_eq!(pop_layer(&mut layers), None, "an empty stack stays empty");
    }

    fn view(id: &str) -> View {
        View::new(AttachResult {
            session: Session::new(id, "session", "/tmp"),
            events: Vec::new(),
            has_more: false,
            queued: Vec::new(),
            goal: None,
        })
    }

    /// After a disconnect nothing on that socket may look live: the stream,
    /// the cards, and the busy status all have to go, and the reason must be
    /// readable in the header note.
    #[test]
    fn a_disconnect_clears_every_live_bit_of_the_view() {
        let mut view = view("s1");
        view.stream = Some(StreamState {
            turn_id: "t1".into(),
            text: "half".into(),
            reasoning: String::new(),
        });
        view.retry = Some("retrying".into());
        view.approval = Some(ApprovalCard {
            approval_id: "a1".into(),
            call_id: "c1".into(),
            tool: "exec_command".into(),
            summary: "rm".into(),
            diff: None,
            hunks: Vec::new(),
            selected: Vec::new(),
            risk: "high".into(),
            reasons: Vec::new(),
            rule: None,
            justification: None,
            sandbox: String::new(),
            reason: String::new(),
            metadata_only: false,
        });
        view.input = Some(InputCard {
            input_id: "i1".into(),
            call_id: "c2".into(),
            questions: Vec::new(),
            selected: Vec::new(),
            other: Vec::new(),
            use_other: Vec::new(),
        });
        view.session.status = SessionStatus::Running;

        mark_disconnected(&mut view, "daemon closed the connection");

        assert!(view.stream.is_none(), "a dead socket has no live turn");
        assert!(view.retry.is_none());
        assert!(view.approval.is_none(), "an unanswerable card must go");
        assert!(view.input.is_none(), "an unanswerable question must go");
        assert_eq!(
            view.session.status,
            SessionStatus::Idle,
            "a running turn cannot stay busy after a disconnect"
        );
        assert_eq!(
            view.status_note,
            "disconnected: daemon closed the connection"
        );
    }

    /// A new connection asks for the session list, and re-opens the thread it
    /// was showing, so the rail and transcript do not keep pre-disconnect data.
    #[test]
    fn a_ready_connection_pulls_the_snapshot_and_reattaches() {
        let commands = ready_commands(None);
        assert_eq!(commands.len(), 1);
        assert!(
            matches!(commands[0], Command::RefreshSessions),
            "the first command refreshes session.list"
        );

        let view = view("s7");
        let commands = ready_commands(Some(&view));
        assert_eq!(commands.len(), 2);
        assert!(matches!(commands[0], Command::RefreshSessions));
        match &commands[1] {
            Command::Attach(id) => assert_eq!(id, "s7"),
            other => panic!("expected Attach(s7), got {other:?}"),
        }
    }

    /// An idle window asks for no frame at all; a toast asks for exactly the
    /// time it has left; a streaming turn waits for an event instead of a tick.
    #[test]
    fn the_repaint_demand_matches_what_is_pending() {
        let idle = RepaintState {
            notice_left: None,
            mermaid_pending: false,
            streaming: false,
            terminal_running: false,
            connecting: false,
        };
        assert_eq!(next_repaint(idle), None, "idle costs no wakeups");

        let notice = RepaintState {
            notice_left: Some(Duration::from_millis(1200)),
            ..idle
        };
        assert_eq!(next_repaint(notice), Some(Duration::from_millis(1200)));

        // An expired toast must not keep a timer alive.
        let expired = RepaintState {
            notice_left: Some(Duration::ZERO),
            ..idle
        };
        assert_eq!(next_repaint(expired), None);

        let mermaid = RepaintState {
            mermaid_pending: true,
            ..idle
        };
        assert_eq!(next_repaint(mermaid), Some(MERMAID_INTERVAL));
        assert_eq!(MERMAID_INTERVAL, Duration::from_millis(250));

        let streaming = RepaintState {
            streaming: true,
            ..idle
        };
        assert_eq!(
            next_repaint(streaming),
            None,
            "a live turn repaints on the event that arrives"
        );

        let connecting = RepaintState {
            connecting: true,
            ..idle
        };
        assert_eq!(next_repaint(connecting), Some(CONNECTING_INTERVAL));
    }

    /// The frame drains at most the cap and leaves the rest for the next one.
    #[test]
    fn a_frame_drains_at_most_the_cap() {
        assert_eq!(MAX_EVENTS_PER_FRAME, 256);
        let mut pending: Vec<Event> = (0..300).map(|_| Event::Closed("x".into())).collect();
        let take = |pending: &mut Vec<Event>| {
            if pending.is_empty() {
                None
            } else {
                Some(pending.remove(0))
            }
        };

        let mut handled = 0;
        let drained = drain_at_most(
            &mut || take(&mut pending),
            MAX_EVENTS_PER_FRAME,
            &mut |_| handled += 1,
        );
        assert_eq!(drained, 256, "one frame stops at the cap");
        assert_eq!(handled, 256, "every drained event is handled");
        assert_eq!(pending.len(), 44, "the backlog survives to the next frame");

        let mut handled = 0;
        let rest = drain_at_most(
            &mut || take(&mut pending),
            MAX_EVENTS_PER_FRAME,
            &mut |_| handled += 1,
        );
        assert_eq!(rest, 44, "the next frame finishes the backlog");
        assert_eq!(pending.len(), 0);
    }

    /// Switching threads swaps the view on the same frame (no blank window),
    /// parks and restores each thread's fold set, and keeps a scrolled-up view
    /// where it was instead of forcing it to the bottom.
    #[test]
    fn switching_threads_restores_the_view_and_its_folds() {
        let mut current = Some(view("s1"));
        let mut cache: HashMap<String, View> = HashMap::new();
        let mut folds: HashMap<String, HashSet<String>> = HashMap::new();
        let mut expanded: HashSet<String> = HashSet::new();

        // s1 is scrolled up by 120px and has one block unfolded.
        current.as_mut().unwrap().scroll_offset = Some(120.0);
        expanded.insert("block-7".to_string());
        cache.insert("s2".to_string(), view("s2"));

        switch_view(&mut current, &mut cache, &mut folds, &mut expanded, "s2");

        // The target is on screen immediately, not after `session.attach`.
        assert_eq!(current.as_ref().map(|v| v.session.id.as_str()), Some("s2"));
        // s1's folds are parked under its own id, not shared with s2.
        assert_eq!(
            folds.get("s1").map(|set| set.contains("block-7")),
            Some(true)
        );
        assert!(expanded.is_empty(), "s2 had no folds of its own");

        // Going back returns s1 with its own folds and its scroll position.
        switch_view(&mut current, &mut cache, &mut folds, &mut expanded, "s1");
        let s1 = current.as_ref().expect("s1 is restored");
        assert_eq!(s1.session.id, "s1");
        assert_eq!(s1.scroll_offset, Some(120.0));
        assert!(
            !s1.scroll_bottom,
            "a scrolled-up view must not be forced to the bottom"
        );
        assert!(expanded.contains("block-7"), "s1's folds come back");
        // s2 was parked in turn, so its view is still available.
        assert!(cache.contains_key("s2"));
    }
}
