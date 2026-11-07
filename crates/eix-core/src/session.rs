//! Sessions are persistent daemon-side entities. Frontends attach to them and
//! render their event log; they never own session state.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::now_ms;

pub type SessionId = String;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionStatus {
    Idle,
    Running,
    AwaitingApproval,
    AwaitingInput,
    Error,
    Paused,
}

/// How eagerly an approval or question card may pull a client away from what
/// the user is doing. It is stored per session so every client agrees, and it
/// never changes whether the daemon asks: a blocked turn waits either way.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InterruptPolicy {
    /// Any card takes the keyboard, whichever pane it came from.
    Always,
    /// Only the pane the user is already reading interrupts them.
    #[default]
    Focused,
    /// Nothing moves; cards wait and the client counts them.
    Never,
}

impl InterruptPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Always => "always",
            Self::Focused => "focused",
            Self::Never => "never",
        }
    }

    /// Display label used by pickers and the status bar.
    pub fn label(self) -> &'static str {
        match self {
            Self::Always => "Always",
            Self::Focused => "Focused",
            Self::Never => "Never",
        }
    }

    /// Parse a stored or requested value. Unknown names are rejected so a typo
    /// cannot silently pick a different policy.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "always" => Some(Self::Always),
            "focused" => Some(Self::Focused),
            "never" => Some(Self::Never),
            _ => None,
        }
    }

    /// Whether a request from this pane may take the keyboard and scroll the
    /// transcript. `is_focused` is true when the request's session is the pane
    /// the user is already looking at.
    pub fn may_interrupt(self, is_focused: bool) -> bool {
        match self {
            Self::Always => true,
            Self::Focused => is_focused,
            Self::Never => false,
        }
    }
}

impl std::str::FromStr for InterruptPolicy {
    type Err = ();

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse(value).ok_or(())
    }
}

/// How much the agent may stop and ask the user at all.
///
/// [`InterruptPolicy`] decides whether a card that already exists may pull a
/// client away; this decides whether there is a card. It is stored per session
/// so the turn loop, the tool list and every attached client read the same
/// answer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AskPolicy {
    /// Raise every card the permission rules ask for and let the model ask
    /// clarifying questions. This is the historical behaviour.
    #[default]
    Always,
    /// Decide low and medium risk calls alone; still ask before high and
    /// critical risk calls, and still allow clarifying questions.
    Risky,
    /// Never ask. The agent picks the best feasible option, states the
    /// assumption, verifies the result itself and fixes it when verification
    /// fails. Explicit deny rules and secret paths still stop the turn.
    Never,
}

impl AskPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Always => "always",
            Self::Risky => "risky",
            Self::Never => "never",
        }
    }

    /// Display label used by pickers and the status bar.
    pub fn label(self) -> &'static str {
        match self {
            Self::Always => "Always ask",
            Self::Risky => "Ask when risky",
            Self::Never => "Never ask",
        }
    }

    /// One-line explanation shown beside the label in the picker.
    pub fn hint(self) -> &'static str {
        match self {
            Self::Always => "every card waits for you",
            Self::Risky => "decide routine calls alone, ask before risky ones",
            Self::Never => "decide alone, state assumptions, verify the result",
        }
    }

    /// Parse a stored or requested value. Unknown names are rejected so a typo
    /// cannot silently pick a different policy.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "always" | "ask" => Some(Self::Always),
            "risky" | "auto" => Some(Self::Risky),
            "never" | "none" => Some(Self::Never),
            _ => None,
        }
    }

    /// Whether the agent may ask the user anything at all: clarifying
    /// questions, approval cards, or a staged patch waiting for sign-off.
    pub fn allows_questions(self) -> bool {
        !matches!(self, Self::Never)
    }

    /// Whether a call classified as `high_risk` still needs a card.
    ///
    /// `Never` auto-approves whatever the permission rules would have asked;
    /// explicit denies are evaluated before this and are unaffected.
    pub fn needs_approval(self, high_risk: bool) -> bool {
        match self {
            Self::Always => true,
            Self::Risky => high_risk,
            Self::Never => false,
        }
    }

    /// Directive injected into the turn when questions are disabled. The agent
    /// still has to be useful: it picks the most defensible option, checks its
    /// own work, and reports the assumption instead of stopping to ask.
    pub fn self_directed_notice(self) -> Option<&'static str> {
        (!self.allows_questions()).then_some(
            "Questions are disabled for this session (`/ask never`). Do not call \
             `request_user_input`; it will be rejected. When a choice is ambiguous, pick the \
             most defensible option, state the assumption in one line, then verify the result \
             yourself (tests, builds, or a read-back) and continue. Only stop for a real \
             blocker that no feasible option can get past.",
        )
    }
}

impl std::str::FromStr for AskPolicy {
    type Err = ();

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse(value).ok_or(())
    }
}

impl SessionStatus {
    pub fn symbol(self) -> &'static str {
        match self {
            Self::Idle => "○",
            Self::Running => "●",
            Self::AwaitingApproval => "⚠",
            Self::AwaitingInput => "◐",
            Self::Error => "✗",
            Self::Paused => "◌",
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Running => "running",
            Self::AwaitingApproval => "awaiting_approval",
            Self::AwaitingInput => "awaiting_input",
            Self::Error => "error",
            Self::Paused => "paused",
        }
    }

    pub fn needs_attention(self) -> bool {
        matches!(
            self,
            Self::AwaitingApproval | Self::AwaitingInput | Self::Error
        )
    }

    pub fn is_busy(self) -> bool {
        matches!(
            self,
            Self::Running | Self::AwaitingApproval | Self::AwaitingInput
        )
    }
}

impl std::str::FromStr for SessionStatus {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "idle" => Ok(Self::Idle),
            "running" => Ok(Self::Running),
            "awaiting_approval" => Ok(Self::AwaitingApproval),
            "awaiting_input" => Ok(Self::AwaitingInput),
            "error" => Ok(Self::Error),
            "paused" => Ok(Self::Paused),
            _ => Err(()),
        }
    }
}

/// Where a session came from. Lets the UI mark forks and sub-agents without
/// guessing from the name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionOrigin {
    /// Created directly by the user.
    #[default]
    User,
    /// Branch copied from another session (`session.fork` / `session.rewind`).
    Fork,
    /// Child session started by the `spawn_agent` tool.
    Agent,
}

impl SessionOrigin {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Fork => "fork",
            Self::Agent => "agent",
        }
    }
}

impl std::str::FromStr for SessionOrigin {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "user" => Ok(Self::User),
            "fork" => Ok(Self::Fork),
            "agent" => Ok(Self::Agent),
            _ => Err(()),
        }
    }
}

/// The execution mode of a session.
///
/// The mode is the single source of truth for what a session may do. Tools,
/// risk analysis and explicit rules can tighten a decision but never widen the
/// mode's capability ceiling.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionMode {
    /// Chat only: no file or shell access, but web search/fetch are allowed.
    Chat,
    /// Hard read-only: no writes and only read-only shell commands.
    Plan,
    /// Workspace-write with static risk analysis. Risky calls ask by default.
    #[default]
    Build,
    /// Workspace-write. Unruled default `ask` results are screened statically
    /// first: statically low-risk asks go to the user, and only analyzer-flagged
    /// risk reaches the intent-aware classifier; only a confident, in-scope
    /// `allow` runs without prompting. It does not grant Full-level external
    /// path writes.
    Auto,
    /// Full behavior: unruled asks are allowed, external writes are
    /// permitted (except secret-path and catastrophic hard denies), and build
    /// commands fall back to unsandboxed execution when no sandbox is
    /// available.
    Full,
}

impl SessionMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Chat => "chat",
            Self::Plan => "plan",
            Self::Build => "build",
            Self::Auto => "auto",
            Self::Full => "full",
        }
    }

    /// Display label used by the TUI.
    pub fn label(self) -> &'static str {
        match self {
            Self::Chat => "Chat",
            Self::Plan => "Plan",
            Self::Build => "Build",
            Self::Auto => "Auto",
            Self::Full => "Full",
        }
    }

    /// Chat-only mode: the model may answer from knowledge and the web, but
    /// must not read or write anything in the workspace.
    pub fn is_chat(self) -> bool {
        matches!(self, Self::Chat)
    }

    /// Hard read-only mode.
    pub fn is_read_only(self) -> bool {
        matches!(self, Self::Plan)
    }

    /// True for modes that may mutate the workspace.
    pub fn can_write(self) -> bool {
        matches!(self, Self::Build | Self::Auto | Self::Full)
    }

    /// True when unruled default `ask` calls run without prompting. `Auto`
    /// deliberately does not qualify: it sends those calls through the
    /// classifier instead of blanket-allowing them.
    pub fn allows_unruled_asks(self) -> bool {
        matches!(self, Self::Full)
    }

    /// True when unruled default `ask` calls may be sent to the classifier
    /// after the static screen flags them as risky.
    pub fn uses_classifier(self) -> bool {
        matches!(self, Self::Auto)
    }

    /// True when file tools may leave the workspace without an extra guard.
    pub fn allows_external_writes(self) -> bool {
        matches!(self, Self::Full)
    }

    /// True when a build command may run without a sandbox.
    pub fn allows_unsandboxed_exec(self) -> bool {
        matches!(self, Self::Full)
    }

    /// True for modes that automatically apply workspace edits.
    pub fn applies_workspace_edits(self) -> bool {
        matches!(self, Self::Build | Self::Auto)
    }
}

impl std::str::FromStr for SessionMode {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "chat" => Ok(Self::Chat),
            "plan" => Ok(Self::Plan),
            "build" => Ok(Self::Build),
            "auto" => Ok(Self::Auto),
            "full" => Ok(Self::Full),
            _ => Err(()),
        }
    }
}

/// Integration state for a session worktree. Kept separate from the turn
/// status so a failed merge never makes the session look busy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IntegrationStatus {
    /// The session is still being worked on.
    #[default]
    Pending,
    /// Explicitly ready, or auto-ready after idling.
    Ready,
    /// Pulling the base branch and updating remote refs.
    Syncing,
    /// Rebasing the session branch onto the base branch.
    Rebasing,
    /// An agent turn is resolving conflicts or a failing test.
    Repairing,
    /// Running the project test command in the rebased worktree.
    Testing,
    /// Fast-forwarding the base branch.
    Merging,
    /// The branch is part of the base branch.
    Merged,
    /// A transient failure; the queue will try again.
    Retrying,
}

impl IntegrationStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Ready => "ready",
            Self::Syncing => "syncing",
            Self::Rebasing => "rebasing",
            Self::Repairing => "repairing",
            Self::Testing => "testing",
            Self::Merging => "merging",
            Self::Merged => "merged",
            Self::Retrying => "retrying",
        }
    }

    pub fn symbol(self) -> &'static str {
        match self {
            Self::Pending => "·",
            Self::Ready => "→",
            Self::Syncing => "⇣",
            Self::Rebasing => "↻",
            Self::Repairing => "✎",
            Self::Testing => "✓",
            Self::Merging => "⇢",
            Self::Merged => "●",
            Self::Retrying => "…",
        }
    }

    pub fn is_active(self) -> bool {
        matches!(
            self,
            Self::Syncing | Self::Rebasing | Self::Repairing | Self::Testing | Self::Merging
        )
    }
}

impl std::str::FromStr for IntegrationStatus {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "pending" => Ok(Self::Pending),
            "ready" => Ok(Self::Ready),
            "syncing" => Ok(Self::Syncing),
            "rebasing" => Ok(Self::Rebasing),
            "repairing" => Ok(Self::Repairing),
            "testing" => Ok(Self::Testing),
            "merging" => Ok(Self::Merging),
            "merged" => Ok(Self::Merged),
            "retrying" => Ok(Self::Retrying),
            _ => Err(()),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct IntegrationState {
    pub session_id: SessionId,
    pub status: IntegrationStatus,
    #[serde(default)]
    pub stage: Option<String>,
    #[serde(default)]
    pub base_branch: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub log_path: Option<PathBuf>,
    #[serde(default)]
    pub ready_at: Option<i64>,
    #[serde(default)]
    pub next_retry_at: Option<i64>,
    #[serde(default)]
    pub attempts: u32,
    #[serde(default)]
    pub merged_commit: Option<String>,
    #[serde(default)]
    pub worktree_disabled: bool,
    pub updated_at: i64,
}

impl IntegrationState {
    pub fn new(session_id: impl Into<SessionId>) -> Self {
        Self {
            session_id: session_id.into(),
            status: IntegrationStatus::Pending,
            stage: None,
            base_branch: None,
            error: None,
            log_path: None,
            ready_at: None,
            next_retry_at: None,
            attempts: 0,
            merged_commit: None,
            worktree_disabled: false,
            updated_at: now_ms(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Session {
    pub id: SessionId,
    pub name: String,
    pub cwd: PathBuf,
    pub status: SessionStatus,
    /// Model pinned to this session for normal turns and exploration.
    /// `None` means "use the configured `execute` role, or the daemon default
    /// when no role is set".
    #[serde(default)]
    pub model: Option<String>,
    /// Model pinned to this session for Plan-mode turns. `None` falls back to
    /// the configured `plan` role, then [`Self::model`].
    #[serde(default)]
    pub plan_model: Option<String>,
    /// Session this one was forked from (or the parent of a sub-agent).
    #[serde(default)]
    pub parent_id: Option<String>,
    /// Source sequence the fork copied up to (exclusive). `None` for a root.
    #[serde(default)]
    pub forked_from_seq: Option<u64>,
    /// Git worktree bound to this session, when one was created for it.
    #[serde(default)]
    pub worktree: Option<PathBuf>,
    /// How the session came to exist (`user` / `fork` / `agent`).
    #[serde(default)]
    pub origin: SessionOrigin,
    /// Session-level execution mode. This is the single capability ceiling.
    #[serde(default)]
    pub mode: SessionMode,
    /// Custom primary agent name (Markdown-defined). `None` uses the default
    /// prompt. Agents no longer carry a mode or permission of their own.
    #[serde(default)]
    pub agent: Option<String>,
    /// How eagerly a client may interrupt the user for this session's approval
    /// and question cards. Stored on the session so every client agrees, and
    /// independent of `mode`: it never changes whether the daemon asks.
    #[serde(default)]
    pub interrupt: InterruptPolicy,
    /// How much the agent may stop and ask the user at all. Independent of
    /// `interrupt`, which only decides whether an existing card may pull focus.
    #[serde(default)]
    pub ask: AskPolicy,
    /// Hidden from the default session list, events kept.
    #[serde(default)]
    pub archived: bool,
    /// Project this session belongs to. `None` means "not assigned", which keeps
    /// the pre-project behavior for every existing row.
    #[serde(default)]
    pub project_id: Option<String>,
    /// Coordination role inside the project.
    #[serde(default)]
    pub role: crate::projects::ProjectRole,
    pub created_at: i64,
    pub updated_at: i64,
}

impl Session {
    pub fn new(id: impl Into<SessionId>, name: impl Into<String>, cwd: impl Into<PathBuf>) -> Self {
        let now = now_ms();
        Self {
            id: id.into(),
            name: name.into(),
            cwd: cwd.into(),
            status: SessionStatus::Idle,
            model: None,
            plan_model: None,
            parent_id: None,
            forked_from_seq: None,
            worktree: None,
            origin: SessionOrigin::User,
            mode: SessionMode::default(),
            agent: None,
            interrupt: InterruptPolicy::default(),
            ask: AskPolicy::default(),
            archived: false,
            project_id: None,
            role: crate::projects::ProjectRole::default(),
            created_at: now,
            updated_at: now,
        }
    }

    /// True when the session runs in its own git worktree.
    pub fn has_worktree(&self) -> bool {
        self.worktree.is_some()
    }

    /// Whether this session is bound to the given working directory. Paths are
    /// canonicalized when possible so symlinked launch directories still match.
    pub fn cwd_matches(&self, cwd: &Path) -> bool {
        fn normalize(path: &Path) -> PathBuf {
            path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
        }
        normalize(&self.cwd) == normalize(cwd)
    }

    pub fn is_agent(&self) -> bool {
        self.origin == SessionOrigin::Agent
    }

    /// A project coordinator. It coordinates and reports; it never edits, so
    /// it is created in Plan mode and kept out of the global session list.
    pub fn is_coordinator(&self) -> bool {
        self.role == crate::projects::ProjectRole::Coordinator
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attention_states() {
        assert!(SessionStatus::AwaitingApproval.needs_attention());
        assert!(SessionStatus::AwaitingInput.needs_attention());
        assert!(!SessionStatus::Running.needs_attention());
        assert!(!SessionStatus::Idle.needs_attention());
    }

    #[test]
    fn symbols_are_distinct() {
        let all = [
            SessionStatus::Idle,
            SessionStatus::Running,
            SessionStatus::AwaitingApproval,
            SessionStatus::AwaitingInput,
            SessionStatus::Error,
            SessionStatus::Paused,
        ];
        let mut symbols: Vec<_> = all.iter().map(|s| s.symbol()).collect();
        symbols.sort();
        symbols.dedup();
        assert_eq!(symbols.len(), all.len());
    }

    #[test]
    fn status_round_trips_through_str() {
        let all = [
            SessionStatus::Idle,
            SessionStatus::Running,
            SessionStatus::AwaitingApproval,
            SessionStatus::AwaitingInput,
            SessionStatus::Error,
            SessionStatus::Paused,
        ];
        for status in all {
            assert_eq!(status.as_str().parse::<SessionStatus>(), Ok(status));
        }
    }

    #[test]
    fn session_modes_round_trip_and_define_capabilities() {
        let all = [
            SessionMode::Chat,
            SessionMode::Plan,
            SessionMode::Build,
            SessionMode::Auto,
            SessionMode::Full,
        ];
        for mode in all {
            assert_eq!(mode.as_str().parse::<SessionMode>(), Ok(mode));
        }
        assert!("workspace-write".parse::<SessionMode>().is_err());
        assert!("nonsense".parse::<SessionMode>().is_err());
        assert!(SessionMode::Chat.is_chat());
        assert!(!SessionMode::Chat.can_write());
        assert!(!SessionMode::Chat.is_read_only());
        assert!(!SessionMode::Chat.uses_classifier());
        assert!(SessionMode::Plan.is_read_only());
        assert!(!SessionMode::Plan.can_write());
        assert!(SessionMode::Build.can_write());
        assert!(!SessionMode::Build.allows_unruled_asks());
        assert!(!SessionMode::Auto.allows_unruled_asks());
        assert!(SessionMode::Auto.uses_classifier());
        assert!(!SessionMode::Plan.uses_classifier());
        assert!(!SessionMode::Build.uses_classifier());
        assert!(SessionMode::Full.allows_unruled_asks());
        assert!(!SessionMode::Full.uses_classifier());
        assert!(!SessionMode::Auto.allows_external_writes());
        assert!(SessionMode::Full.allows_external_writes());
        assert!(SessionMode::Build.applies_workspace_edits());
        assert!(SessionMode::Auto.applies_workspace_edits());
        assert!(!SessionMode::Plan.applies_workspace_edits());
    }

    #[test]
    fn session_mode_serde_uses_plain_mode_names() {
        assert_eq!(
            serde_json::to_string(&SessionMode::Full).unwrap(),
            "\"full\""
        );
        assert_eq!(
            serde_json::from_str::<SessionMode>("\"plan\"").unwrap(),
            SessionMode::Plan
        );
        assert_eq!(SessionMode::default(), SessionMode::Build);
    }

    #[test]
    fn session_matches_its_working_directory() {
        let cwd = std::env::current_dir().expect("cwd");
        let session = Session::new("s1", "here", cwd.clone());
        assert!(session.cwd_matches(&cwd));
        assert!(!session.cwd_matches(&std::env::temp_dir().join("eix-other-cwd")));
    }
}
