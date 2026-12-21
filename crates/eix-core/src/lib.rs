//! Core types shared by the eix daemon and every frontend.
//!
//! The daemon is the source of truth for sessions and their append-only event
//! log. Frontends (CLI, TUI, editor plugins) only render state and send
//! commands over the protocol in [`protocol`].

pub mod agents;
pub mod asr;
pub mod auth;
pub mod commands;
pub mod compat;
pub mod config;
pub mod context;
pub mod doctor;
pub mod event;
pub mod log;
pub mod message;
pub mod model_meta;
pub mod oauth;
pub mod opener;
pub mod picker;
pub mod plugin;
pub mod plugin_package;
pub mod process;
pub mod projects;
pub mod protocol;
pub mod redact;
pub mod risk;
pub mod sandbox;
pub mod session;
pub mod skills;
pub mod syntax_lang;
pub mod text;
pub mod transport;
pub mod version;

/// The caller's own build identity: `<version>+<sha>[-dirty] <date>`.
///
/// Crates with a `build.rs` that exports the three `EIX_BUILD_*` variables
/// expand this at their own compile time, so the string always describes the
/// binary that is running. Crates without one use [`version::compose`] with
/// literal fallbacks instead.
#[macro_export]
macro_rules! build_version {
    () => {
        $crate::version::compose(
            env!("CARGO_PKG_VERSION"),
            env!("EIX_BUILD_SHA"),
            env!("EIX_BUILD_DIRTY"),
            env!("EIX_BUILD_DATE"),
        )
    };
}

pub use agents::{find_agent, load_agents, AgentRole, AgentSpec};
pub use commands::{expand as expand_command, load_commands, CustomCommand};
pub use config::{
    load_cli_config, models_endpoint, normalize_theme_name, subagent_concurrency_supported,
    theme_name_is_inherit, theme_preset, ApprovalPolicy, CliConfig, CompatConfig, Config,
    ConfigError, ContextConfig, CustomTheme, FormatterConfig, FormattersConfig, GitChangesConfig,
    GitChangesPosition, GlyphMode, HookConfig, ImagesConfig, IntegrationConfig, LspConfig,
    LspServerConfig, MathConfig, McpConfig, McpServerConfig, MermaidConfig, ModelConfig, ModelInfo,
    ModelRole, ModelRolesConfig, ModelRoute, NotificationsConfig, PermissionAction, PermissionRule,
    ProjectsConfig, PromptProfile, ProviderConfig, ProviderKind, ProviderOAuthConfig,
    ProviderSource, RepoIntegrationConfig, ReviewMode, RuleSource, SandboxMode, ServerConfig,
    SessionNamingConfig, ThemeColor, ThemeConfig, ThemePreset, ThemeSource, ToolsConfig,
    WorktreeConfig, DEFAULT_MAX_PARALLEL_SUBAGENTS, SUBAGENT_CONCURRENCY_OPTIONS, THEME_INHERIT,
    THEME_PRESETS,
};
pub use context::{
    BudgetPlan, ContextCacheInfo, ContextEntryInfo, ContextLedgerResult, ContextSectorInfo, Sector,
    MIN_BUDGET_TOKENS,
};
pub use event::{
    payload, ApprovalRequiredPayload, ApprovalResolvedPayload, AssistantMessagePayload,
    ClassifierAuditPayload, ContextClearedPayload, ContextCompactedPayload, ContextDropPayload,
    ContextPinPayload, ErrorPayload, Event, EventKind, HookRunPayload, HunkInfo, ImageAttachment,
    InputAnsweredPayload, InputOption, InputQuestion, InputRequiredPayload, MessagePhase,
    ModePayload, PatchProposedPayload, PatchResultPayload, PermissionEvaluatedPayload,
    ProcessExitedPayload, ProcessStartedPayload, RevertPayload, SnapshotPayload,
    StatusChangedPayload, ToolCallPayload, ToolResultPayload, UserMessagePayload,
};
pub use message::{
    ChatMessage, FunctionCall, FunctionDefinition, ImagePart, Role, ToolCall, ToolDefinition, Usage,
};
pub use model_meta::{
    looks_like_chat_model, metadata_for, preset as provider_preset, presets as provider_presets,
    ModelMetadata, ProviderPreset,
};
pub use picker::{
    is_data_kind, PickerItem, PickerParams, PickerPreviewParams, PickerPreviewResult, PickerResult,
    DATA_KINDS, KIND_BRANCHES, KIND_FILES, KIND_GIT, KIND_GREP, KIND_IMAGES, KIND_REWIND_PREVIEW,
    KIND_SESSION_PREVIEW, KIND_WORKTREES,
};
pub use plugin::{
    flatten_plugin_groups, ContentBlock, PluginCapability, PluginCommandInfo, PluginCommandList,
    PluginCommandRunParams, PluginCommandRunResult, PluginConfig, PluginDoctorCheck,
    PluginDoctorEntry, PluginDoctorResult, PluginInfo, PluginIntercept, PluginIsolate,
    PluginListResult, PluginLogEntry, PluginLogsParams, PluginLogsResult, PluginManifest,
    PluginPackage, PluginSettingsResult, PluginState, PluginToolCallParams, PluginToolCallResult,
    PluginUiActionParams, PluginUiActionResult, PluginUiListResult, PluginUiPickParams,
    PluginUiPickResult, PluginUiRenderParams, PluginUiRenderResult, PluginUiSurface, RpcError,
    RpcNotification, RpcRequest, RpcResponse, UiAction, UiField, UiNode, UiOption, UiPickerItem,
    PLUGIN_API_VERSION, PLUGIN_COMMAND_PREFIX, PLUGIN_MANIFEST_SCHEMA, PLUGIN_TOOL_PREFIX,
    UI_MAX_DEPTH, UI_MAX_NODES, UI_MAX_TEXT,
};
pub use plugin_package::{
    forget_locked_plugin, install as install_plugin, lockfile_path, pack as pack_plugin,
    verify as verify_plugin, verify_lock, InstalledPlugin, LockedPlugin, PluginLock,
    PluginTrustStore,
};
pub use process::{ProcessInfo, ProcessKillResult, ProcessList, ProcessOutput, ProcessStatus};
pub use projects::{
    rank_candidates, resolve_task_mode, ModeSource, Project, ProjectConventions, ProjectRole,
    RouteCandidate, Task, TaskState, WriteIntent,
};
pub use protocol::{
    AgentListResult, AgentMessageParams, AgentMessageResult, AgentStopParams, AgentStopResult,
    ApprovalDecision, ApprovalInfo, ApprovalListParams, ApprovalListResult, ApprovalRespondParams,
    ApprovalResult, ApprovalScope, AttachParams, AttachResult, AuthParams, AuthResult, BtwParams,
    BtwResult, CancelResult, ContextClearParams, ContextCompactParams, ContextCompactResult,
    ContextInfoParams, CreateSessionParams, DoctorReport, DraftParams, DraftResult, Endpoint,
    EventsParams, EventsResult, ForkParams, Goal, GoalParams, GoalResult, GoalStatus, HelloResult,
    InputRespondParams, InputResult, IntegrationContinueParams, IntegrationListParams,
    IntegrationListResult, InterruptParams, LspDiagnosticInfo, LspWorkspaceParams,
    LspWorkspaceResult, McpListResult, McpServerInfo, ModeParams, ModelListParams, ModelListResult,
    ModelUseParams, ModelUseResult, Notification, PatchApplyParams, PatchGetParams, PatchGetResult,
    PatchRejectParams, PatchResult, PatchReviseParams, ProcessKillParams, ProcessListParams,
    ProcessOutputParams, ProjectCoordinatorResult, ProjectCounts, ProjectInboxItem,
    ProjectInboxResult, ProjectList, ProjectOpenParams, ProjectRef, ProviderAuthInfo, RenameParams,
    Request, Response, RevertParams, RevertResult, RewindParams, RewindResult, RewindScope,
    RewindToParams, RewindToResult, Schedule, ScheduleAddParams, ScheduleListParams,
    ScheduleListResult, ScheduleRemoveParams, ScheduleRemoveResult, ServerMessage,
    SessionAgentParams, SessionArchiveParams, SessionCdParams, SessionExport, SessionExportResult,
    SessionImportParams, SessionList, SessionModelParams, SessionReadyParams, SessionRef,
    SessionResult, SessionWaitParams, SessionWaitResult, ShareCreateParams, ShareCreated,
    ShareInfo, ShareListResult, ShareStopParams, ShareStopResult, ShellRunParams, ShellRunResult,
    StatsResult, SubagentConcurrencyParams, SubagentConcurrencyResult, SubmitParams, SubmitResult,
    SubscribeParams, SubscribeResult, TaskAssignParams, TaskCreateParams, TaskLease, TaskList,
    TaskListParams, TaskResult, TimelineItem, TimelineResult, TodoItem, TodoList, UndoResult,
    WorkspaceDiffParams, WorkspaceDiffResult, WorktreeCreateParams, WorktreeRemoveParams,
    WorktreeRemoveResult, PROTOCOL_VERSION, SESSION_EXPORT_VERSION,
};
pub use risk::{
    analyze_command, assess_command, assess_read_path, assess_write_path, path_is_private_key,
    path_is_secret, CommandAnalysis, CommandSegment, RiskAssessment, RiskCategory, RiskLevel,
};
pub use session::{
    IntegrationState, IntegrationStatus, InterruptPolicy, NameSource, Session, SessionId,
    SessionMode, SessionOrigin, SessionStatus,
};
pub use skills::{available_prompt as available_skills_prompt, find_skill, load_skills, Skill};
pub use text::truncate_ellipsis;

use std::time::{SystemTime, UNIX_EPOCH};

/// Milliseconds since the Unix epoch. All persisted timestamps use this.
pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}
