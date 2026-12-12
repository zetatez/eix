//! Wire protocol between `eixd` and frontends.
//!
//! Transport is newline-delimited JSON over a Unix socket. A client sends
//! `Request` objects with a monotonic `id`; the daemon answers with `Response`
//! objects and pushes `Notification`s at any time. Notifications carry the
//! structured events described in `docs/DESIGN.md`, never pre-rendered text.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

use crate::{Event, IntegrationState, InterruptPolicy, Session, SessionId, SessionMode};

/// Bumped whenever a change breaks older clients.
pub const PROTOCOL_VERSION: u32 = 1;

/// Where a frontend connects. The Unix socket is the default and is protected
/// by filesystem permissions; TCP is opt-in and requires a token.
///
/// On Windows the local transport is a named pipe rather than a socket file;
/// the variant only exists there so Unix builds keep the same two arms.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", content = "target", rename_all = "snake_case")]
pub enum Endpoint {
    Unix(PathBuf),
    Tcp {
        addr: String,
        token: Option<String>,
    },
    #[cfg(windows)]
    Pipe(String),
}

/// Accept every tag this side knows and ignore ones it does not.
///
/// A newer peer may name a transport this build has never heard of. Failing the
/// whole handshake for that would turn a version skew into a dead client, so an
/// unknown tag falls back to the local default endpoint and the connection
/// attempt reports the real problem.
impl<'de> Deserialize<'de> for Endpoint {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        use serde::de::Error as _;

        let value = Value::deserialize(deserializer)?;
        let Some(kind) = value.get("kind").and_then(Value::as_str) else {
            return Err(D::Error::missing_field("kind"));
        };
        let target = value.get("target").cloned().unwrap_or(Value::Null);
        Ok(match kind {
            "unix" => Self::Unix(serde_json::from_value(target).map_err(D::Error::custom)?),
            "tcp" => {
                #[derive(Deserialize)]
                struct Tcp {
                    addr: String,
                    #[serde(default)]
                    token: Option<String>,
                }
                let tcp: Tcp = serde_json::from_value(target).map_err(D::Error::custom)?;
                Self::Tcp {
                    addr: tcp.addr,
                    token: tcp.token,
                }
            }
            #[cfg(windows)]
            "pipe" => Self::Pipe(serde_json::from_value(target).map_err(D::Error::custom)?),
            // Unknown transport from a newer peer: fall back to the local
            // endpoint instead of failing the handshake.
            _ => Self::local(crate::config::socket_path()),
        })
    }
}

impl Endpoint {
    pub fn new(socket: impl Into<PathBuf>, tcp: Option<String>, token: Option<String>) -> Self {
        match tcp
            .map(|addr| addr.trim().to_string())
            .filter(|addr| !addr.is_empty())
        {
            Some(addr) => Self::Tcp { addr, token },
            None => Self::local(socket.into()),
        }
    }

    /// The local transport for `path`.
    ///
    /// Windows has no socket file, so the path is only an installation
    /// identity: it is hashed into the named pipe that the daemon and every
    /// frontend derive independently, which is why they agree without any
    /// negotiation.
    fn local(path: PathBuf) -> Self {
        #[cfg(windows)]
        {
            Self::Pipe(crate::transport::pipe_name(&path.to_string_lossy()))
        }
        #[cfg(not(windows))]
        {
            Self::Unix(path)
        }
    }

    pub fn is_tcp(&self) -> bool {
        matches!(self, Self::Tcp { .. })
    }

    pub fn token(&self) -> Option<&str> {
        match self {
            Self::Tcp { token, .. } => token.as_deref(),
            Self::Unix(_) => None,
            #[cfg(windows)]
            Self::Pipe(_) => None,
        }
    }

    /// True for the Windows named-pipe transport.
    #[cfg(windows)]
    pub fn is_pipe(&self) -> bool {
        matches!(self, Self::Pipe(_))
    }

    /// Always false off Windows, so callers need no `cfg` of their own.
    #[cfg(not(windows))]
    pub fn is_pipe(&self) -> bool {
        false
    }
}

impl std::fmt::Display for Endpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unix(path) => write!(f, "{}", path.display()),
            Self::Tcp { addr, .. } => write!(f, "tcp://{addr}"),
            #[cfg(windows)]
            Self::Pipe(name) => write!(f, "{name}"),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Request {
    pub id: u64,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

impl Request {
    pub fn new(id: u64, method: impl Into<String>, params: Value) -> Self {
        Self {
            id,
            method: method.into(),
            params,
        }
    }

    pub fn parse(line: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(line)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ErrorObject {
    pub code: String,
    pub message: String,
}

impl ErrorObject {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Response {
    pub id: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ErrorObject>,
}

impl Response {
    pub fn ok<T: Serialize>(id: u64, result: T) -> Self {
        Self {
            id,
            result: Some(serde_json::to_value(result).unwrap_or(Value::Null)),
            error: None,
        }
    }

    pub fn err(id: u64, code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            id,
            result: None,
            error: Some(ErrorObject::new(code, message)),
        }
    }

    pub fn is_error(&self) -> bool {
        self.error.is_some()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Notification {
    pub method: String,
    pub params: Value,
}

impl Notification {
    pub fn new<T: Serialize>(method: impl Into<String>, params: T) -> Self {
        Self::from_value(method, serde_json::to_value(params).unwrap_or(Value::Null))
    }

    /// Build a notification from an already encoded payload. Streaming deltas
    /// and forwarded events are Values already, so this skips a serialization
    /// round-trip on the daemon's hot path.
    pub fn from_value(method: impl Into<String>, params: Value) -> Self {
        Self {
            method: method.into(),
            params,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ServerMessage {
    Response(Response),
    Notification(Notification),
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CreateSessionParams {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub cwd: Option<PathBuf>,
    #[serde(default)]
    pub model: Option<String>,
    /// Create `.worktrees/<name>` and run the session there. Requires `cwd`
    /// (or the daemon's cwd) to be inside a git work tree.
    #[serde(default)]
    pub worktree: Option<bool>,
    /// Session execution mode. Defaults to `full`.
    #[serde(default)]
    pub mode: Option<SessionMode>,
    /// Custom primary agent name. `None` uses the default prompt.
    #[serde(default)]
    pub agent: Option<String>,
}

/// `session.mode`: change a session's execution mode.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModeParams {
    pub session_id: SessionId,
    pub mode: SessionMode,
    /// Hold the new mode in memory only; it is not persisted and reverts on
    /// daemon restart. Recorded as a `mode` event either way.
    #[serde(default)]
    pub temporary: bool,
}

/// `session.interrupt`: change when approval and question cards may interrupt
/// the user. Persisted on the session so every client reads the same policy.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InterruptParams {
    pub session_id: SessionId,
    pub policy: InterruptPolicy,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ForkParams {
    pub session_id: SessionId,
    /// Copy events with `seq < at_seq`. `None` copies the whole history.
    #[serde(default)]
    pub at_seq: Option<u64>,
    /// Defaults to `<root name>~N`.
    #[serde(default)]
    pub name: Option<String>,
    /// `Some(true)` gives the fork its own worktree. `None` (and `Some(false)`)
    /// share the source workspace; eix never creates one implicitly.
    #[serde(default)]
    pub worktree: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RewindParams {
    pub session_id: SessionId,
    /// Restore the workspace to just before this sequence (exclusive). `None`
    /// means "now", which only forks and leaves the workspace alone.
    #[serde(default)]
    pub at_seq: Option<u64>,
    #[serde(default)]
    pub name: Option<String>,
}

/// What `/rewind` rolls back. The default matches the old `/undo` behavior.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RewindScope {
    /// Hide the turn and restore the files it changed.
    #[default]
    Both,
    /// Hide the turn but leave the working tree alone.
    Conversation,
    /// Restore the files but keep the conversation visible.
    Files,
}

impl RewindScope {
    pub fn label(self) -> &'static str {
        match self {
            Self::Both => "conversation and files",
            Self::Conversation => "conversation",
            Self::Files => "files",
        }
    }

    pub fn restores_conversation(self) -> bool {
        matches!(self, Self::Both | Self::Conversation)
    }

    pub fn restores_files(self) -> bool {
        matches!(self, Self::Both | Self::Files)
    }
}

/// `session.rewind_to`: roll back to just before a visible user turn.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RewindToParams {
    pub session_id: SessionId,
    /// Sequence of the user message that starts the discarded range.
    pub at_seq: u64,
    #[serde(default)]
    pub scope: RewindScope,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RewindToResult {
    pub at_seq: u64,
    pub scope: RewindScope,
    /// Number of events hidden. Always 0 for a files-only rewind.
    pub changed: usize,
    #[serde(default)]
    pub files_restored: usize,
    #[serde(default)]
    pub files_removed: usize,
    #[serde(default)]
    pub files_missing: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// `session.revert`: remove one user turn from the conversation and roll back
/// only the file changes that turn made.
///
/// The turn does not have to be the newest: later turns stay visible and keep
/// their own file changes. The removed range is hidden in the store through the
/// `events.undone` marker, so a reload shows the shortened history rather than a
/// filtered view.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RevertParams {
    pub session_id: SessionId,
    /// Sequence of the user message whose turn is removed and rolled back.
    pub at_seq: u64,
    /// Proceed even when the turn contains a commit.
    ///
    /// Off by default: eix never rewrites history, so a caller that would roll
    /// back committed work has to say so explicitly.
    #[serde(default)]
    pub allow_commit_window: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RevertResult {
    pub at_seq: u64,
    /// The removed user message, verbatim, for the input box.
    pub message: String,
    /// True when the turn was already gone, so nothing changed.
    #[serde(default)]
    pub already_gone: bool,
    /// Events hidden by removing the turn.
    #[serde(default)]
    pub events_removed: usize,
    #[serde(default)]
    pub files_reverted: usize,
    /// Files that could not be reverted safely (later edits, missing bytes).
    #[serde(default)]
    pub files_skipped: usize,
    /// Commits found inside the removed turn. Never rewritten.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub commits: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// Result of `session.rewind`. `restored` is false when at least one snapshot
/// could not be applied; `warnings` explains why, including files whose bytes
/// were never captured.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RewindResult {
    pub session: Session,
    pub restored: bool,
    pub snapshots: usize,
    pub files_restored: usize,
    pub files_removed: usize,
    pub files_missing: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// Result of `session.undo` / `session.redo`. `changed` is the number of events
/// whose visibility flipped; the file counters describe the workspace rollback
/// that `/undo` performs from the turn's snapshots.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UndoResult {
    pub changed: usize,
    #[serde(default)]
    pub files_restored: usize,
    #[serde(default)]
    pub files_removed: usize,
    #[serde(default)]
    pub files_missing: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// `session.diff`: the repository diff for the session workspace.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkspaceDiffParams {
    pub session_id: SessionId,
    /// Compare the index to `HEAD` instead of the working tree to `HEAD`.
    #[serde(default)]
    pub staged: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkspaceDiffResult {
    pub diff: String,
    pub files: usize,
    #[serde(default)]
    pub truncated: bool,
    /// Non-fatal notes such as untracked files that `git diff` does not show.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

/// `doctor.report`: human-readable daemon diagnostics, rendered as a text
/// overlay by the TUI. One entry per line.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DoctorReport {
    pub lines: Vec<String>,
}

/// Lifecycle of a session goal. `Active` permits a continuation turn after the
/// current turn ends when persistent mode is on; the other non-complete states
/// stop continuation and stay visible in the status line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum GoalStatus {
    #[default]
    Active,
    /// The user stopped continuation but kept the objective.
    Paused,
    /// The agent reported a blocker that needs the user.
    Blocked,
    UsageLimited,
    BudgetLimited,
    Complete,
}

impl GoalStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Paused => "paused",
            Self::Blocked => "blocked",
            Self::UsageLimited => "usage_limited",
            Self::BudgetLimited => "budget_limited",
            Self::Complete => "complete",
        }
    }

    /// A goal is finished only when complete; paused and blocked goals are
    /// still open and are injected into the model's context.
    pub fn is_complete(self) -> bool {
        self == Self::Complete
    }
}

impl std::str::FromStr for GoalStatus {
    type Err = ();

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Ok(match value {
            "active" => Self::Active,
            "paused" => Self::Paused,
            "blocked" => Self::Blocked,
            "usage_limited" => Self::UsageLimited,
            "budget_limited" => Self::BudgetLimited,
            "complete" | "done" => Self::Complete,
            _ => return Err(()),
        })
    }
}

/// A session goal that persists across turns and is injected into the context.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Goal {
    pub text: String,
    /// Legacy mirror of `status == Complete`, kept so older clients and stored
    /// event payloads keep deserialising.
    pub done: bool,
    #[serde(default)]
    pub status: GoalStatus,
    /// Hard token budget for the goal, if the user set one. `None` means only
    /// the global context guard applies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_budget: Option<i64>,
    #[serde(default)]
    pub tokens_used: i64,
    #[serde(default)]
    pub time_used_seconds: i64,
    pub created_at: i64,
    pub updated_at: i64,
}

impl Goal {
    /// Open means the objective is still being worked on and may continue.
    pub fn is_open(&self) -> bool {
        !self.status.is_complete()
    }

    /// Continuation is only allowed for an active goal with budget left.
    pub fn may_continue(&self) -> bool {
        self.status == GoalStatus::Active
            && self
                .token_budget
                .map(|budget| self.tokens_used < budget)
                .unwrap_or(true)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GoalParams {
    pub session_id: SessionId,
    /// New goal text. Omitted leaves the text unchanged.
    #[serde(default)]
    pub text: Option<String>,
    /// Mark the goal done (or reopen it). Kept for compatibility; `status`
    /// wins when both are present.
    #[serde(default)]
    pub done: Option<bool>,
    /// Explicit lifecycle transition.
    #[serde(default)]
    pub status: Option<GoalStatus>,
    /// Positive token budget; `0` clears it. Omitted leaves it unchanged.
    #[serde(default)]
    pub token_budget: Option<i64>,
    /// Reset usage counters (useful when reopening a goal).
    #[serde(default)]
    pub reset_usage: bool,
    /// Remove the goal entirely; wins over the other fields.
    #[serde(default)]
    pub clear: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GoalResult {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal: Option<Goal>,
}

/// A scheduled or looping prompt.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Schedule {
    pub id: String,
    pub session_id: SessionId,
    /// `loop` repeats every `interval_secs`; `once` fires at `next_at`.
    pub kind: String,
    pub prompt: String,
    #[serde(default)]
    pub interval_secs: u64,
    pub next_at: i64,
    pub created_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScheduleAddParams {
    pub session_id: SessionId,
    pub prompt: String,
    /// `loop` or `once`.
    pub kind: String,
    /// Required for `loop`.
    #[serde(default)]
    pub interval_secs: u64,
    /// Absolute fire time in epoch milliseconds for `once`.
    #[serde(default)]
    pub at: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScheduleListParams {
    #[serde(default)]
    pub session_id: Option<SessionId>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScheduleListResult {
    pub schedules: Vec<Schedule>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScheduleRemoveParams {
    /// Remove one schedule by id.
    #[serde(default)]
    pub id: Option<String>,
    /// Otherwise remove every schedule for a session.
    #[serde(default)]
    pub session_id: Option<SessionId>,
    /// Restrict a session-wide removal to `loop` or `once`.
    #[serde(default)]
    pub kind: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScheduleRemoveResult {
    pub removed: usize,
}

/// `session.worktree.create`: move an existing session into a new git
/// worktree. The session keeps its history; only `cwd`/`worktree` change.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorktreeCreateParams {
    pub session_id: SessionId,
    /// Worktree/branch name; defaults to the session name.
    #[serde(default)]
    pub name: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorktreeRemoveParams {
    pub session_id: SessionId,
    /// Pass `--force` to `git worktree remove` (discards uncommitted files).
    #[serde(default)]
    pub force: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorktreeRemoveResult {
    pub removed: bool,
    pub message: String,
}

/// First request on a TCP connection. Unix sockets are already protected by
/// filesystem permissions and skip this step.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthParams {
    pub token: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthResult {
    pub authenticated: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionRef {
    pub session_id: SessionId,
}

/// `session.attach`: replay a session. When `tail` is set only the newest
/// events are returned, so very long sessions open quickly; older pages can be
/// fetched with `session.events` and `before_seq`.
///
/// `since_seq` asks only for events newer than a sequence the caller already
/// holds. A reconnecting client that remembers its last `seq` gets a resync
/// delta instead of replaying the transcript it already rendered.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AttachParams {
    pub session_id: SessionId,
    #[serde(default)]
    pub tail: Option<usize>,
    #[serde(default)]
    pub since_seq: Option<u64>,
}

/// `session.wait`: block until a session stops working. An orchestrator that
/// hands out work with `prompt.submit` uses this instead of polling
/// `session.get`, so a slow turn costs one call rather than one call per
/// second.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionWaitParams {
    pub session_id: SessionId,
    /// Finish when this turn's `turn.completed` arrives. Without it the call
    /// returns as soon as the session is no longer busy, which also covers the
    /// next queued prompt starting immediately.
    #[serde(default)]
    pub turn_id: Option<String>,
    /// Give up after this many seconds and report `timed_out`. `None` waits
    /// until the session settles; values above a day are clamped.
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    /// Return as soon as the session needs a human (approval, question or
    /// error) instead of blocking until its turn finishes. An orchestrator
    /// that cannot answer cards should leave this off.
    #[serde(default)]
    pub stop_on_attention: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionWaitResult {
    pub session: Session,
    /// The wait hit its deadline; the session is still busy.
    #[serde(default)]
    pub timed_out: bool,
    /// The observed `turn.completed` payload: `cancelled`, `error`, `usage`,
    /// `cost`, `duration_ms` and `rounds`. Absent when the session was already
    /// idle and `turn_id` was not given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn: Option<Value>,
}

/// `session.ready`: request integration for a session worktree.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionReadyParams {
    pub session_id: SessionId,
    /// Commit dirty worktree changes with an eix-generated message before
    /// queuing. Defaults to `integration.auto_commit`.
    #[serde(default)]
    pub auto_commit: Option<bool>,
}

/// `integration.list`: current queue state, optionally for one session.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct IntegrationListParams {
    #[serde(default)]
    pub session_id: Option<SessionId>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IntegrationListResult {
    pub integrations: Vec<IntegrationState>,
}

/// `integration.continue`: clear failure counters and requeue a session.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IntegrationContinueParams {
    pub session_id: SessionId,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubmitParams {
    pub session_id: SessionId,
    pub text: String,
    /// Paths to images attached to this prompt (relative to the session cwd or
    /// inside an allowed `external_directory`).
    #[serde(default)]
    pub images: Vec<String>,
    /// Optional provenance of the prompt, copied into the stored
    /// `user_message`. `None` (the default, and what every local client sends)
    /// is a person typing; the daemon sets `"relay"` for a coordinator wake so
    /// the TUI can render that summary as a relay rather than a user bubble.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
}

/// `session.cd`: move a session to another working directory.
/// `session.model`: pin a session's normal (execute/explore) model from
/// `model.list`. `session.plan_model`: pin the model for its Plan-mode turns.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionModelParams {
    pub session_id: SessionId,
    /// Empty or omitted restores the fallback chain (role, then daemon default).
    #[serde(default)]
    pub model: Option<String>,
}

/// `session.agent`: choose the session's primary agent.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionAgentParams {
    pub session_id: SessionId,
    /// Empty or omitted restores the built-in default.
    #[serde(default)]
    pub agent: Option<String>,
}

/// `config.subagents`: change the runtime concurrency limit for `spawn_agent`.
/// Config reload or a daemon restart restores `[tools] max_parallel_subagents`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubagentConcurrencyParams {
    pub max_parallel_subagents: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubagentConcurrencyResult {
    pub max_parallel_subagents: usize,
}

/// `model.list`: configured models plus a provider auth summary.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelListResult {
    pub models: Vec<crate::ModelInfo>,
    /// True when `models` came from a cache that is past its refresh interval
    /// while a background fetch runs. Frontends can show the rows immediately
    /// and replace them when `model.catalog` arrives.
    #[serde(default)]
    pub stale: bool,
    /// Providers whose automatic catalog fetch failed. Configured models are
    /// still present in `models`.
    #[serde(default)]
    pub warnings: Vec<String>,
    /// Active daemon fallback model (config or `model.use` override).
    #[serde(default)]
    pub default_model: String,
    /// One row per configured provider, so frontends can explain why a model
    /// will fail before the user sends a prompt.
    #[serde(default)]
    pub providers: Vec<ProviderAuthInfo>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ModelListParams {
    /// Ignore the cached catalog and query every provider now. The TUI binds
    /// this to `r` inside the `/model` picker.
    #[serde(default)]
    pub refresh: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderAuthInfo {
    pub key: String,
    pub name: String,
    /// `openai`, `anthropic` or `gemini`.
    pub kind: String,
    pub authenticated: bool,
    /// Where the credential comes from: `config`, `env:NAME`,
    /// `store:api-key`, `store:oauth`, or `missing`.
    pub source: String,
}

/// `model.use`: switch the daemon's fallback model at runtime.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelUseParams {
    /// `None`, empty or `default` restores the configured default.
    #[serde(default)]
    pub model: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelUseResult {
    pub model: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentListResult {
    pub agents: Vec<crate::AgentSpec>,
}

/// `agent.message`: send a message to a running (or idle) sub-agent session.
/// The daemon queues it like a prompt so a busy turn folds it in at its next
/// step.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentMessageParams {
    pub agent_id: SessionId,
    pub message: String,
    /// Sender label shown to the child (`user`, a sibling name, ...). Omitted
    /// means an external client.
    #[serde(default)]
    pub from: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentMessageResult {
    /// True when the target already had a turn running, so the message was
    /// queued for it instead of starting a new turn.
    pub queued: bool,
}

/// `agent.stop`: cancel a sub-agent's turn and drop anything queued behind it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentStopParams {
    pub agent_id: SessionId,
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentStopResult {
    pub stopped: bool,
}

/// `mcp.list`: configured MCP servers and how many tools each exposes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpListResult {
    pub servers: Vec<McpServerInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpServerInfo {
    pub name: String,
    pub enabled: bool,
    pub command: String,
    pub tools: usize,
    #[serde(default)]
    pub resources: usize,
    #[serde(default)]
    pub prompts: usize,
    #[serde(default)]
    pub error: Option<String>,
}

/// `stats`: a compact daemon health/capacity snapshot for dashboards and the
/// HTTP `GET /stats` endpoint.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StatsResult {
    pub version: String,
    pub uptime_secs: u64,
    pub sessions: usize,
    pub archived_sessions: usize,
    pub running_sessions: usize,
    pub events: usize,
    pub db_bytes: u64,
    pub blob_count: usize,
    pub blob_bytes: u64,
    pub skills: usize,
    pub mcp_servers: usize,
    pub default_model: String,
}

/// One diagnostic row from `lsp.workspace`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LspDiagnosticInfo {
    /// Absolute path.
    pub path: PathBuf,
    pub line: u32,
    pub character: u32,
    pub severity: String,
    pub message: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LspWorkspaceResult {
    pub diagnostics: Vec<LspDiagnosticInfo>,
    /// Files that were opened for diagnostics.
    pub files: usize,
    /// Name of the language servers that ran.
    pub servers: Vec<String>,
    /// Files skipped because `max_files` was reached.
    pub skipped: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LspWorkspaceParams {
    pub session_id: SessionId,
    #[serde(default)]
    pub max_files: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionCdParams {
    pub session_id: SessionId,
    pub path: String,
}

/// `context.clear`: reset a session to an empty conversation. Stored events,
/// drafts, goals, schedules, undo snapshots, pending patches and the workspace
/// memory are deleted; the session row (cwd, model, worktree) stays.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextClearParams {
    pub session_id: SessionId,
}

/// `context.info`: a read-only snapshot of the token ledger.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextInfoParams {
    pub session_id: SessionId,
}

/// `session.btw`: a one-off side question, answered in a throwaway context.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BtwParams {
    pub session_id: SessionId,
    pub question: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BtwResult {
    pub btw_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RenameParams {
    pub session_id: SessionId,
    pub name: String,
    /// Who owns the new name. Omitted (or `manual`) pins it: the periodic
    /// auto-rename stops touching this session until the user renames again
    /// with `source = "auto"`, which is the opt-back-in path.
    #[serde(default)]
    pub source: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalDecision {
    Approve,
    Deny,
    /// Approve this call and remember a matching rule. `scope` selects where
    /// the rule is stored.
    Always,
}

/// How long an "Always" choice lasts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalScope {
    /// Do not remember anything.
    Once,
    /// Keep the rule in memory for this session (default).
    #[default]
    Session,
    /// Request project scope. Project config may only tighten permissions, so
    /// an `allow` rule is kept for the current session instead of persisted.
    Project,
    /// Append a rule to the user's global config.
    User,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApprovalRespondParams {
    pub session_id: SessionId,
    pub approval_id: String,
    pub decision: ApprovalDecision,
    #[serde(default)]
    pub reason: Option<String>,
    /// Indices of hunks to apply when approving a write. Omitted or empty
    /// means the whole change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hunks: Option<Vec<usize>>,
    /// Where an `Always` decision is remembered. Ignored for other decisions.
    #[serde(default)]
    pub scope: ApprovalScope,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApprovalResult {
    pub accepted: bool,
}

/// Answer the model's `request_user_input` questions. `input_id` may be empty
/// to target the session's current request. Values are keyed by question id;
/// a free-form "Other" answer is sent as its literal text.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InputRespondParams {
    pub session_id: SessionId,
    #[serde(default)]
    pub input_id: String,
    #[serde(default)]
    pub answers: BTreeMap<String, Vec<String>>,
    /// Legacy single-question shortcut: a zero-based index into the first
    /// question's options. Ignored when `answers` is non-empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub option_index: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InputResult {
    pub accepted: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ApprovalListParams {
    /// Restrict to one session; `None` lists every session with a pending item.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<SessionId>,
}

/// One pending approval, either a blocking tool call or a staged write.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApprovalInfo {
    pub session_id: SessionId,
    pub session_name: String,
    pub approval_id: String,
    /// `tool` for a blocking tool call, `patch` for a staged write.
    pub kind: String,
    pub tool: String,
    pub summary: String,
    /// Child session name when a sub-agent's request was forwarded to this
    /// session's card.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_name: Option<String>,
    #[serde(default)]
    pub created_ms: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ApprovalListResult {
    pub approvals: Vec<ApprovalInfo>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SubscribeParams {
    /// Sessions this connection wants events for. `None` (or an omitted
    /// field) means every session; an empty list silences broadcasts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_ids: Option<Vec<SessionId>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SubscribeResult {
    /// `None` = all sessions; otherwise the ids the connection subscribed to.
    #[serde(default)]
    pub session_ids: Option<Vec<SessionId>>,
}

/// `draft.get` reads the stored prompt; `draft.set` writes it. A `None` or
/// empty `text` clears the draft.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DraftParams {
    pub session_id: SessionId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DraftResult {
    pub session_id: SessionId,
    pub text: String,
    #[serde(default)]
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PatchApplyParams {
    pub session_id: SessionId,
    pub patch_id: String,
    /// Indices of hunks to apply. Omitted or empty means the whole change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hunks: Option<Vec<usize>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PatchRejectParams {
    pub session_id: SessionId,
    pub patch_id: String,
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PatchResult {
    pub accepted: bool,
    #[serde(default)]
    pub applied: bool,
    #[serde(default)]
    pub conflict: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PatchGetParams {
    pub session_id: SessionId,
    pub patch_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PatchGetResult {
    pub session_id: SessionId,
    pub patch_id: String,
    /// Workspace-relative path shown in the UI.
    pub path: String,
    /// The proposed file content, for editing before approval.
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PatchReviseParams {
    pub session_id: SessionId,
    pub patch_id: String,
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventsParams {
    pub session_id: SessionId,
    #[serde(default)]
    pub after_seq: u64,
    /// Return events older than this sequence. Used for paging history.
    #[serde(default)]
    pub before_seq: Option<u64>,
    /// Maximum number of events to return for a paged query.
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextCompactParams {
    pub session_id: SessionId,
    /// Inclusive range of source event sequence numbers. Both `None` means
    /// "every message currently in the context".
    #[serde(default)]
    pub from_seq: Option<u64>,
    #[serde(default)]
    pub to_seq: Option<u64>,
    /// Replacement text. When omitted, a mechanical note is generated (or the
    /// model writes one when `generate` is set).
    #[serde(default)]
    pub summary: Option<String>,
    /// Ask the provider for a real summary of the range instead of the
    /// mechanical placeholder. Used by the `/compact` command.
    #[serde(default)]
    pub generate: bool,
}

/// Acknowledgement for `context.compact`. Compaction runs in the background;
/// the trimmed ledger and the generated summary arrive as `context.compacted`
/// and `session.event` notifications once the model call finishes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextCompactResult {
    pub session_id: SessionId,
    pub accepted: bool,
    /// An already running compaction absorbed this request instead of starting
    /// a second provider call. The merged request runs when the current one
    /// finishes.
    #[serde(default)]
    pub merged: bool,
    pub from_seq: u64,
    pub to_seq: u64,
    pub messages: usize,
    pub tokens: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProcessListParams {
    /// `None` lists processes across every session.
    #[serde(default)]
    pub session_id: Option<SessionId>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProcessOutputParams {
    pub process_id: String,
    #[serde(default)]
    pub max_bytes: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProcessKillParams {
    pub process_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionList {
    pub sessions: Vec<Session>,
    /// Projects the listed sessions belong to. Additive: a daemon that
    /// predates projects omits the field and clients fall back to grouping by
    /// working directory.
    #[serde(default)]
    pub projects: Vec<crate::projects::Project>,
    /// Per-project workload, so `/projects` shows what is happening without a
    /// second request per row.
    #[serde(default)]
    pub counts: Vec<ProjectCounts>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectList {
    pub projects: Vec<crate::projects::Project>,
    /// Per-project workload, so `/projects` can show what is happening without
    /// a second round trip per row.
    #[serde(default)]
    pub counts: Vec<ProjectCounts>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ProjectCounts {
    pub project_id: String,
    #[serde(default)]
    pub sessions: i64,
    #[serde(default)]
    pub running: i64,
    #[serde(default)]
    pub queued: i64,
    /// Sessions waiting on an approval or a question.
    #[serde(default)]
    pub attention: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectRef {
    pub project_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectCoordinatorResult {
    pub project: crate::projects::Project,
    pub session: Session,
}

/// One pending approval, staged write or question from any session in a
/// project. Items are answered through the existing `approval.respond` /
/// `input.respond` with the owning `session_id`, so the coordinator view and
/// the session view share one source of truth and never need to clear each
/// other.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectInboxItem {
    pub session_id: SessionId,
    pub session_name: String,
    /// `tool`, `patch` or `input`.
    pub kind: String,
    /// Approval id, patch id or input id, depending on `kind`.
    pub id: String,
    pub tool: String,
    pub summary: String,
    /// Selectable answers for an `input` item, in the order the model prefers
    /// them. Empty for cards that are confirmed with yes/no.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<String>,
    #[serde(default)]
    pub created_ms: i64,
    /// Waiting behind the card shown for its session.
    ///
    /// One session shows one card at a time, so a backlog is invisible unless
    /// the projection lists it. Answering the head card promotes the next one;
    /// a queued item cannot be answered in place.
    #[serde(default)]
    pub queued: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectInboxResult {
    pub project_id: String,
    pub items: Vec<ProjectInboxItem>,
    /// Cards still queued behind the one shown for their session, also present in
    /// `items` with `queued = true`.
    #[serde(default)]
    pub queued: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskCreateParams {
    pub project_id: String,
    pub title: String,
    #[serde(default)]
    pub body: String,
    /// Paths the task expects to write. Empty means read-only work, which
    /// conflicts with nothing.
    #[serde(default)]
    pub write_set: Vec<crate::projects::WriteIntent>,
    #[serde(default)]
    pub read_set: Vec<std::path::PathBuf>,
    /// Commands the task will run, so the daemon can prove it read-only instead
    /// of trusting a flag. A task with no write set and only reading commands
    /// conflicts with nothing and runs beside writers.
    #[serde(default)]
    pub commands: Vec<String>,
    /// Name of the functional change. Tasks sharing it never run concurrently,
    /// even when they write different files.
    #[serde(default)]
    pub conflict_group: Option<String>,
    #[serde(default)]
    pub priority: i64,
    /// Let the daemon dispatch this task when a worker frees up. `spawn_task`
    /// sets it; a manual `task.create` leaves it false.
    #[serde(default)]
    pub auto_dispatch: bool,
    /// Permission mode for the task's worker. `None` inherits the dispatching
    /// session's mode; `Some` is honoured only if it does not widen it. A
    /// project coordinator is plan-only by construction and does not cap its
    /// workers, so a task it dispatches defaults to the daemon default.
    #[serde(default)]
    pub mode: Option<crate::SessionMode>,
    /// Tasks that must reach `Done` first. Ids from `spawn_task` or the board.
    #[serde(default)]
    pub depends_on: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskUpdateParams {
    pub task_id: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub body: Option<String>,
    /// Replace the write set. Whole files, like `spawn_task`.
    #[serde(default)]
    pub write_set: Option<Vec<crate::projects::WriteIntent>>,
    #[serde(default)]
    pub read_set: Option<Vec<std::path::PathBuf>>,
    /// Replace the commands and re-derive `read_only`.
    #[serde(default)]
    pub commands: Option<Vec<String>>,
    /// Replace the functional-change group. An empty string clears it.
    #[serde(default)]
    pub conflict_group: Option<String>,
    /// Replace the task ids that must finish first.
    #[serde(default)]
    pub depends_on: Option<Vec<String>>,
    #[serde(default)]
    pub priority: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskListParams {
    pub project_id: String,
}

/// One held write lease, so a client can see which paths are busy.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskLease {
    pub path: String,
    pub task_id: String,
    pub session_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskList {
    /// Project the board belongs to. A frontend can hold boards for more than
    /// one project (a coordinator view and a picker), so the answer says which
    /// one it describes.
    #[serde(default)]
    pub project_id: String,
    pub tasks: Vec<crate::projects::Task>,
    #[serde(default)]
    pub leases: Vec<TaskLease>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskResult {
    pub task: crate::projects::Task,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskAssignParams {
    pub task_id: String,
    /// When omitted the daemon routes to the best idle worker of the project.
    #[serde(default)]
    pub session_id: Option<SessionId>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionArchiveParams {
    pub session_id: SessionId,
    pub archived: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionExportResult {
    /// A self-contained JSON document accepted by `session.import`.
    pub json: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionImportParams {
    pub json: String,
    /// Overrides the exported name.
    #[serde(default)]
    pub name: Option<String>,
    /// Overrides the exported working directory.
    #[serde(default)]
    pub cwd: Option<PathBuf>,
}

/// One row of `session.timeline`: a user or assistant event plus a short
/// preview, intended for navigation rather than full rendering.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TimelineItem {
    pub seq: u64,
    pub ts: i64,
    pub kind: String,
    pub preview: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShellRunParams {
    pub session_id: String,
    pub command: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShellRunResult {
    pub ok: bool,
    pub output: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TimelineResult {
    pub items: Vec<TimelineItem>,
}

/// One model-managed task. `status` is `pending`, `in_progress`, `completed`
/// or `cancelled`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TodoItem {
    pub content: String,
    #[serde(default = "default_todo_status")]
    pub status: String,
}

fn default_todo_status() -> String {
    "pending".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TodoList {
    pub items: Vec<TodoItem>,
}

/// Versioned export envelope. Kept in the protocol module so CLI/TUI clients
/// can parse it without a second schema.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionExport {
    pub version: u32,
    pub session: Session,
    pub events: Vec<Event>,
}

pub const SESSION_EXPORT_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionResult {
    pub session: Session,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AttachResult {
    pub session: Session,
    pub events: Vec<Event>,
    /// True when older events exist before the returned tail.
    #[serde(default)]
    pub has_more: bool,
    /// Prompts the daemon accepted while the session was busy and has not run
    /// yet, oldest first. A reconnecting client shows them as queued rows.
    #[serde(default)]
    pub queued: Vec<String>,
    /// The session goal, if one is set. Without it a reconnecting client would
    /// have to ask separately just to restore the goal marker.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal: Option<Goal>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubmitResult {
    pub session: Session,
    /// The started turn. Empty when `queued` is true.
    pub turn_id: String,
    /// A turn was already running, so the daemon queued this prompt and will
    /// start it automatically. `turn.started` arrives with the real turn id.
    #[serde(default)]
    pub queued: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CancelResult {
    pub cancelled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventsResult {
    pub events: Vec<Event>,
    /// True when another older page exists before the returned events.
    #[serde(default)]
    pub has_more: bool,
}

/// `share.create`: mint a browser link for one session. Any previous active
/// share for the session is revoked first, so the password shown by this call
/// is the only one that works afterwards.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShareCreateParams {
    pub session_id: SessionId,
}

/// `share.create` result. The plaintext password is shown once; the daemon
/// stores only a salted hash.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShareCreated {
    pub id: String,
    pub session_id: SessionId,
    pub url: String,
    pub password: String,
    pub created_at: i64,
    /// Set when the URL is only reachable from this machine, for example
    /// because `[server] public_url` is unset and the listener is loopback.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

/// One share row without the password. Used by `share.list`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShareInfo {
    pub id: String,
    pub session_id: SessionId,
    pub url: String,
    pub created_at: i64,
    pub last_used_at: Option<i64>,
    pub active: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShareListResult {
    pub shares: Vec<ShareInfo>,
}

/// `share.stop`: revoke one share by id, or every active share of a session.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShareStopParams {
    #[serde(default)]
    pub share_id: Option<String>,
    #[serde(default)]
    pub session_id: Option<SessionId>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShareStopResult {
    pub revoked: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HelloResult {
    pub protocol: u32,
    pub version: String,
    pub pid: u32,
    pub model: String,
    pub base_url: String,
    pub sessions: usize,
    /// Runtime concurrency cap for `spawn_agent`, so the TUI can show the
    /// current value without an extra request.
    #[serde(default = "default_max_parallel_subagents")]
    pub max_parallel_subagents: usize,
    /// Build identity of the running daemon (`<version>+<sha>[-dirty] <date>`).
    /// Defaulted because daemons older than this field omit it; a missing
    /// value is "unknown", never a protocol error.
    #[serde(default)]
    pub build: String,
    /// Config file the daemon loaded, for the "config is newer" check.
    #[serde(default)]
    pub config_path: String,
    /// When the daemon last replaced its in-memory config, in Unix ms.
    #[serde(default)]
    pub config_loaded_at_ms: u64,
    /// Daemon process start, in Unix ms.
    #[serde(default)]
    pub started_at_ms: u64,
    /// The daemon executable this process started from.
    #[serde(default)]
    pub exe: String,
    /// SHA-256 of that executable at startup; empty when it could not be read.
    #[serde(default)]
    pub sha256: String,
}

fn default_max_parallel_subagents() -> usize {
    crate::DEFAULT_MAX_PARALLEL_SUBAGENTS
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn request_round_trips() {
        let req = Request::new(7, "session.create", json!({"name": "auth"}));
        let line = serde_json::to_string(&req).unwrap();
        let back = Request::parse(&line).unwrap();
        assert_eq!(back.id, 7);
        assert_eq!(back.method, "session.create");
        assert_eq!(back.params["name"], "auth");
    }

    #[test]
    fn submit_params_carry_an_optional_origin() {
        // A client that predates the field, or a person typing, sends nothing.
        let legacy: SubmitParams =
            serde_json::from_value(json!({"session_id": "s1", "text": "hi"})).unwrap();
        assert_eq!(legacy.origin, None);
        assert_eq!(legacy.session_id, "s1");
        let wire = serde_json::to_value(&legacy).unwrap();
        assert!(
            wire.get("origin").is_none(),
            "None must not be serialized: {wire}"
        );

        // The daemon's coordinator wake marks itself for the renderer.
        let relay = SubmitParams {
            session_id: "s1".to_string(),
            text: "report".to_string(),
            images: Vec::new(),
            origin: Some("relay".to_string()),
        };
        let wire = serde_json::to_value(&relay).unwrap();
        assert_eq!(wire["origin"], "relay");
        let back: SubmitParams = serde_json::from_value(wire).unwrap();
        assert_eq!(back.origin, Some("relay".to_string()));
    }

    #[test]
    fn response_and_notification_are_distinguishable() {
        let ok = ServerMessage::Response(Response::ok(1, json!({"x": 1})));
        let line = serde_json::to_string(&ok).unwrap();
        let back: ServerMessage = serde_json::from_str(&line).unwrap();
        assert!(matches!(back, ServerMessage::Response(r) if r.result.is_some()));

        let note =
            ServerMessage::Notification(Notification::new("session.updated", json!({"id": "s"})));
        let line = serde_json::to_string(&note).unwrap();
        let back: ServerMessage = serde_json::from_str(&line).unwrap();
        assert!(matches!(back, ServerMessage::Notification(n) if n.method == "session.updated"));
    }

    #[test]
    fn defaults_are_lenient() {
        let req: Request = serde_json::from_str(r#"{"id":1,"method":"ping"}"#).unwrap();
        assert_eq!(req.params, Value::Null);
        let create: CreateSessionParams = serde_json::from_str("{}").unwrap();
        assert!(create.name.is_none());
        assert!(create.mode.is_none());
    }

    #[test]
    fn session_mode_params_use_the_new_wire_names() {
        let create: CreateSessionParams =
            serde_json::from_value(json!({"cwd": "/tmp", "mode": "full"})).unwrap();
        assert_eq!(create.mode, Some(crate::SessionMode::Full));

        let mode: ModeParams =
            serde_json::from_value(json!({"session_id": "s1", "mode": "plan"})).unwrap();
        assert_eq!(mode.mode, crate::SessionMode::Plan);
        assert!(!mode.temporary);

        // The removed permission field is not an alias.
        let legacy: CreateSessionParams =
            serde_json::from_value(json!({"permission": "read-only"})).unwrap();
        assert!(legacy.mode.is_none());
    }

    #[test]
    fn hello_defaults_subagent_concurrency_for_older_daemons() {
        let hello: HelloResult = serde_json::from_value(json!({
            "protocol": PROTOCOL_VERSION,
            "version": "0.0.0",
            "pid": 1,
            "model": "test",
            "base_url": "http://127.0.0.1:9/v1",
            "sessions": 0,
        }))
        .unwrap();
        assert_eq!(
            hello.max_parallel_subagents,
            crate::DEFAULT_MAX_PARALLEL_SUBAGENTS
        );
        // A pre-build-id daemon must decode, and its empty build is what the
        // handshake turns into "older eixd" rather than an error.
        assert!(hello.build.is_empty());
        assert_eq!(hello.config_loaded_at_ms, 0);
        assert!(hello.sha256.is_empty());
    }

    #[test]
    fn hello_round_trips_the_identity_fields() {
        let reply: HelloResult = serde_json::from_value(json!({
            "protocol": PROTOCOL_VERSION,
            "version": "0.0.0",
            "pid": 42,
            "model": "m",
            "base_url": "http://127.0.0.1:9/v1",
            "sessions": 1,
            "build": "0.0.0+347ca84 2026-11-24",
            "config_path": "/home/me/.config/eix/config.toml",
            "config_loaded_at_ms": 1_700_000_000_000u64,
            "started_at_ms": 1_700_000_000_100u64,
            "exe": "/usr/bin/eixd",
            "sha256": "abc",
        }))
        .unwrap();
        assert_eq!(
            crate::version::short(&reply.build),
            "0.0.0+347ca84",
            "build id survives the wire"
        );
        assert_eq!(reply.config_loaded_at_ms, 1_700_000_000_000);
        assert_eq!(reply.exe, "/usr/bin/eixd");
        let back = serde_json::to_value(&reply).unwrap();
        assert_eq!(back["sha256"], "abc");
    }

    #[test]
    fn a_unix_endpoint_round_trips_through_json() {
        let endpoint = Endpoint::Unix(PathBuf::from("/run/user/1000/eix.sock"));
        let json = serde_json::to_value(&endpoint).unwrap();
        assert_eq!(json["kind"], "unix", "{json}");
        let back: Endpoint = serde_json::from_value(json).unwrap();
        assert_eq!(back, endpoint);
    }

    #[test]
    fn a_tcp_endpoint_keeps_its_token_across_the_wire() {
        let endpoint = Endpoint::Tcp {
            addr: "0.0.0.0:7777".into(),
            token: Some("secret".into()),
        };
        let back: Endpoint =
            serde_json::from_value(serde_json::to_value(&endpoint).unwrap()).unwrap();
        assert_eq!(back, endpoint);
        // A peer that omits the token still decodes.
        let no_token: Endpoint =
            serde_json::from_value(json!({"kind": "tcp", "target": {"addr": "h:1"}})).unwrap();
        assert_eq!(no_token.token(), None);
    }

    /// A newer peer may name a transport this build has never heard of. That
    /// must not kill the handshake, so the decoder falls back to the local
    /// endpoint instead of erroring.
    #[test]
    fn an_unknown_endpoint_kind_falls_back_to_the_local_endpoint() {
        let decoded: Endpoint =
            serde_json::from_value(json!({"kind": "hyperloop", "target": "x"})).unwrap();
        assert_eq!(decoded, Endpoint::local(crate::config::socket_path()));
    }

    #[cfg(windows)]
    #[test]
    fn a_pipe_endpoint_round_trips_through_json() {
        let endpoint = Endpoint::Pipe(r"\\.\pipe\eix-0123456789abcdef".into());
        let back: Endpoint =
            serde_json::from_value(serde_json::to_value(&endpoint).unwrap()).unwrap();
        assert_eq!(back, endpoint);
        assert!(back.is_pipe());
    }
}
