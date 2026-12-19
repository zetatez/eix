//! Built-in tools and the workspace sandbox.
//!
//! Tools receive JSON arguments from the model, never a pre-rendered command.
//! Reading, searching and listing go through `exec_command`; edits go through
//! `apply_patch`. Both mutate the workspace only after the approval gate in
//! `server` allows the concrete call.

use std::ops::Range;
use std::path::{Component, Path, PathBuf};

use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use eix_core::{sandbox, Config, HunkInfo, SandboxMode, ToolCall, ToolDefinition};
use regex::Regex;
use serde_json::{json, Value};
use similar::{ChangeTag, TextDiff};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolOutcome {
    pub ok: bool,
    pub output: String,
    pub duration_ms: u64,
}

/// Resolve patch headers without reading file contents, before taking locks.
pub fn patch_lock_paths(args: &Value, cwd: &Path, config: &Config) -> Result<Vec<PathBuf>> {
    let text = patch_text(args).context("apply_patch needs a patch")?;
    let mut paths = Vec::new();
    for line in strip_heredoc(&text).lines() {
        for prefix in [
            "*** Add File:",
            "*** Update File:",
            "*** Delete File:",
            "*** Move to:",
        ] {
            if let Some(raw) = hunk_path(line, prefix) {
                paths.push(resolve_path_in(cwd, raw, config)?);
            }
        }
    }
    Ok(paths)
}

/// The files a shell line provably writes, when that set is complete.
///
/// `None` means "not provable": the caller must take the whole-directory lock,
/// because a missed path would let two sessions write one file at the same time.
/// Returning `Some` is therefore only allowed when every segment is a proven
/// read and the only writes are redirection targets — those are enumerated
/// exactly by the analyzer, so nothing can be missed.
pub fn command_lock_paths(args: &Value, cwd: &Path, config: &Config) -> Option<Vec<PathBuf>> {
    let command = args
        .get("cmd")
        .or_else(|| args.get("command"))
        .and_then(Value::as_str)?;
    if command.trim().is_empty() {
        return None;
    }
    let analysis = eix_core::risk::analyze_command(command);
    // Command substitution, subshells and `xargs` can hide a writer. The
    // analyzer treats a substitution as a marker on an argument, which does not
    // make the line `dynamic`, so check the raw text too: `echo $(rm x) >
    // out.txt` writes `out.txt` *and* whatever the substitution touches.
    let hides_a_command = |text: &str| text.contains("$(") || text.contains('`');
    if analysis.dynamic
        || hides_a_command(command)
        || analysis
            .segments
            .iter()
            .any(|segment| hides_a_command(&segment.raw))
    {
        return None;
    }
    // Any writer among the segments means the write set is not just the
    // redirections: `tee`, `sed -i` and friends name their targets in argv.
    if !analysis
        .segments
        .iter()
        .all(|segment| eix_core::risk::assess_command(&segment.raw, cwd).is_read_only())
    {
        return None;
    }
    let mut paths = Vec::new();
    for target in &analysis.redirections {
        if target == "/dev/null" {
            continue;
        }
        // A target this code cannot resolve might be anywhere, so it is not a
        // provable set either.
        paths.push(resolve_path_in(cwd, target, config).ok()?);
    }
    // No redirection means nothing is written, and the caller must not take a
    // lock at all. Returning an empty set would read as "unknown scope" and
    // serialize the whole directory, which is exactly what a proven read must
    // not do.
    (!paths.is_empty()).then_some(paths)
}

/// True when a shell line is proven read-only, for callers that must never
/// execute a write. Unlike the permission pipeline, this is a hard gate: a
/// segment the analyzer cannot prove read-only, a hidden subcommand, or a
/// redirection to anything but `/dev/null` all fail.
pub fn command_is_read_only(args: &Value, cwd: &Path) -> bool {
    let Some(command) = args
        .get("cmd")
        .or_else(|| args.get("command"))
        .and_then(Value::as_str)
    else {
        return false;
    };
    if command.trim().is_empty() {
        return false;
    }
    let analysis = eix_core::risk::analyze_command(command);
    let hides_a_command = |text: &str| text.contains("$(") || text.contains('`');
    if analysis.dynamic
        || hides_a_command(command)
        || analysis
            .segments
            .iter()
            .any(|segment| hides_a_command(&segment.raw))
    {
        return false;
    }
    if analysis.segments.is_empty()
        || !analysis
            .segments
            .iter()
            .all(|segment| eix_core::risk::assess_command(&segment.raw, cwd).is_read_only())
    {
        return false;
    }
    analysis
        .redirections
        .iter()
        .all(|target| target == "/dev/null")
}

/// Single source of truth for tool policy. Definitions stay separate because
/// they are large JSON schemas, but every list/approval decision derives from
/// this table so a new tool cannot silently drift between them.
#[derive(Debug, Clone, Copy)]
struct ToolSpec {
    name: &'static str,
    /// May be used by a sub-agent. Mutating tools are serialized by the
    /// daemon's per-workspace write lock and ask the parent's UI for approval.
    subagent_allowed: bool,
    /// Safe to run concurrently with other read-only tools in one batch.
    parallel_safe: bool,
    /// Deferred behind `tool_search` instead of the base turn.
    optional: bool,
    /// Usable in chat mode, where the workspace is unavailable.
    chat: bool,
    /// Kept in the read-only planning pass.
    planning: bool,
    /// Always mutates, so it can never join a read-only segment.
    hard_mutating: bool,
    /// How a coordinator sees this tool.
    face: ToolFace,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToolFace {
    /// Ordinary sessions get it; a coordinator does not.
    Normal,
    /// Both ordinary sessions and a coordinator get it.
    Shared,
    /// Only a coordinator gets it.
    CoordinatorOnly,
}

impl ToolSpec {
    const fn new(name: &'static str) -> Self {
        Self {
            name,
            subagent_allowed: false,
            parallel_safe: false,
            optional: false,
            chat: false,
            planning: false,
            hard_mutating: false,
            face: ToolFace::Normal,
        }
    }

    const fn subagent(self) -> Self {
        Self {
            subagent_allowed: true,
            ..self
        }
    }

    const fn parallel(self) -> Self {
        Self {
            parallel_safe: true,
            ..self
        }
    }

    const fn optional(self) -> Self {
        Self {
            optional: true,
            ..self
        }
    }

    const fn chat(self) -> Self {
        Self { chat: true, ..self }
    }

    const fn planning(self) -> Self {
        Self {
            planning: true,
            ..self
        }
    }

    const fn hard_mutating(self) -> Self {
        Self {
            hard_mutating: true,
            ..self
        }
    }

    const fn shared(self) -> Self {
        Self {
            face: ToolFace::Shared,
            ..self
        }
    }

    const fn coordinator_only(self) -> Self {
        Self {
            face: ToolFace::CoordinatorOnly,
            ..self
        }
    }
}

const TOOL_SPECS: &[ToolSpec] = &[
    // One deferred entry for every language-server capability: the action
    // argument selects navigation or diagnostics.
    ToolSpec::new("lsp").subagent().optional(),
    // Children may edit, but only one child writes at a time; the daemon takes
    // the workspace write lock around the call.
    ToolSpec::new("apply_patch").subagent().hard_mutating(),
    // A child may run any command the permission pipeline allows; the daemon
    // serializes its writes and forwards an `ask` to the parent UI.
    ToolSpec::new("exec_command").subagent().planning().shared(),
    ToolSpec::new("write_stdin").subagent().hard_mutating(),
    ToolSpec::new("view_image")
        .subagent()
        .parallel()
        .optional()
        .shared(),
    // Read-only and bounded; children benefit from the same line window.
    ToolSpec::new("read_file").subagent().parallel().shared(),
    ToolSpec::new("use_skill").subagent().planning(),
    ToolSpec::new("update_plan").subagent().chat().shared(),
    ToolSpec::new("get_context_remaining")
        .subagent()
        .optional()
        .chat()
        .shared(),
    ToolSpec::new("memory").subagent().optional().shared(),
    ToolSpec::new("ready"),
    ToolSpec::new("web_fetch")
        .subagent()
        .parallel()
        .optional()
        .chat()
        .planning()
        .shared(),
    ToolSpec::new("web_search")
        .subagent()
        .parallel()
        .optional()
        .chat()
        .planning()
        .shared(),
    ToolSpec::new("spawn_agent").optional(),
    ToolSpec::new("agent_message").subagent().optional(),
    ToolSpec::new("stop_agent").optional(),
    // Session-control tools a parent uses around delegation. Deferred with
    // `spawn_agent`: a session that never delegates should not pay for them.
    ToolSpec::new("list_agents").optional(),
    ToolSpec::new("followup_task").optional(),
    ToolSpec::new("new_context").optional(),
    // Only a project coordinator routes work; the schema is filtered out of
    // every other session's list.
    ToolSpec::new("spawn_task").coordinator_only(),
    ToolSpec::new("route_task").coordinator_only(),
    ToolSpec::new("cancel_task").coordinator_only(),
    ToolSpec::new("list_tasks").coordinator_only(),
    ToolSpec::new("task_report").coordinator_only().parallel(),
    ToolSpec::new("update_task").coordinator_only(),
    ToolSpec::new("spawn_worker").coordinator_only(),
    ToolSpec::new("report").coordinator_only(),
    ToolSpec::new("answer_approval").coordinator_only(),
    ToolSpec::new("answer_question").coordinator_only(),
    ToolSpec::new("request_user_input").chat().shared(),
    ToolSpec::new("tool_search").subagent(),
    // MCP meta tools reach outside the workspace, so they are parent-only. They
    // are deferred like the other optional capabilities and only enter the
    // catalog when a server is configured: an MCP session rarely reads a
    // resource, so paying for these schemas on every request is wasteful.
    ToolSpec::new("mcp_list_resources").optional(),
    ToolSpec::new("mcp_read_resource").optional(),
    ToolSpec::new("mcp_prompt").optional(),
    // Session goals persist across turns and are injected into the prompt.
    // They change daemon state, not files, so they bypass approval like
    // `update_plan` and `memory`. Parent-only: a sub-agent works on one task,
    // not on the session's goal.
    ToolSpec::new("goals_get_goal").shared(),
    ToolSpec::new("goals_create_goal").shared(),
    ToolSpec::new("goals_update_goal").shared(),
    // Time and waiting are read-only daemon state: visible in chat too, so a
    // chat session can answer "what time is it" without shell access. `sleep`
    // and `wait_for_environment` are not parallel-safe: they occupy the turn
    // and observe the turn's cancellation.
    ToolSpec::new("curr_time").chat().shared(),
    ToolSpec::new("sleep").chat().shared(),
    ToolSpec::new("wait_for_environment").chat().shared(),
];

fn spec(tool: &str) -> Option<&'static ToolSpec> {
    TOOL_SPECS.iter().find(|spec| spec.name == tool)
}

/// Tool definitions sent to the provider. Keep descriptions short: they are
/// paid for on every request. The schemas are built once and the cached list is
/// shared by `Arc`, so a turn with several tool rounds never pays for a deep
/// copy of the JSON schemas.
pub fn definitions() -> Arc<[ToolDefinition]> {
    static DEFINITIONS: OnceLock<Arc<[ToolDefinition]>> = OnceLock::new();
    Arc::clone(DEFINITIONS.get_or_init(|| build_definitions().into()))
}

/// Tools a read-only planning pass may call. Keeping this list small cuts the
/// planner's schema cost; the executor still sees the full turn tool list.
/// `exec_command` is gated by the permission pipeline in Plan mode, so the
/// planner can inspect the workspace but cannot edit it.
pub fn planning_definitions() -> Arc<[ToolDefinition]> {
    static PLANNING: OnceLock<Arc<[ToolDefinition]>> = OnceLock::new();
    Arc::clone(PLANNING.get_or_init(|| {
        definitions()
            .iter()
            .filter(|tool| spec(&tool.function.name).is_some_and(|spec| spec.planning))
            .cloned()
            .collect::<Vec<_>>()
            .into()
    }))
}

/// Optional tools that stay out of the base turn and are discovered through
/// `tool_search`. They cover capabilities that may not exist in a session
/// (network, images, a language server), so paying for them on every request
/// buys nothing. Sub-agents discover allowed capabilities the same way.
pub fn is_optional(tool: &str) -> bool {
    spec(tool).is_some_and(|spec| spec.optional)
}

/// Tools only a coordinator may call.
pub fn is_coordinator_only(tool: &str) -> bool {
    spec(tool).is_some_and(|spec| spec.face == ToolFace::CoordinatorOnly)
}

/// Schemas for a coordinator turn: the same list a normal session sees, plus
/// the routing and reporting tools. The role is enforced by the prompt, not by
/// withholding capabilities: a leader that cannot inspect or run anything
/// cannot judge a report or recover from a stuck task.
pub fn coordinator_definitions_for(approvals: bool, asks: bool) -> Arc<[ToolDefinition]> {
    // The routing schemas are not in `definitions()`: every other session pays
    // for its tool list on each request, and none of them can call these.
    static VARIANTS: OnceLock<[Arc<[ToolDefinition]>; 4]> = OnceLock::new();
    let variants = VARIANTS.get_or_init(|| {
        std::array::from_fn(|index| {
            let approvals = index & 1 != 0;
            let asks = index & 2 != 0;
            turn_definitions_for(approvals, asks)
                .iter()
                .cloned()
                .chain(coordinator_only_definitions().iter().cloned())
                .collect::<Vec<_>>()
                .into()
        })
    });
    Arc::clone(&variants[usize::from(approvals) | (usize::from(asks) << 1)])
}

/// Schemas only a coordinator ever sees.
fn coordinator_only_definitions() -> Vec<ToolDefinition> {
    static DEFINITIONS: OnceLock<Vec<ToolDefinition>> = OnceLock::new();
    DEFINITIONS
        .get_or_init(|| {
            vec![
                ToolDefinition::function(
                    "spawn_task",
                    "Create a task in this project and dispatch it to a worker session. Write an \
                     end-to-end task: the worker inspects, implements, verifies and reports in one \
                     turn. Do not split discovery and implementation into separate tasks, and do \
                     not create a second task just to verify work whose commands already ran. A \
                     read-only probe is the exception: empty write set, one precise question, and \
                     a one-line answer; use it when the answer gates what you dispatch, not to \
                     rehearse the work. \
                     Returns `{task_id, state}`; the task id is what `route_task` and `cancel_task` \
                     take. Creating a task with the same title and write set, or the same group and \
                     write set, as unfinished work returns that task instead of adding a duplicate. \
                     Say which paths it writes so routing can run it beside unrelated work; tasks \
                     sharing `conflict_group` never run at the same time.",
                    json!({
                        "type": "object",
                        "properties": {
                            "title": {"type": "string", "description": "One line: what the task does."},
                            "body": {"type": "string", "description": "Complete instruction: goal, relevant context, constraints, acceptance criteria, and verification. Everything the worker needs to finish in one turn."},
                            "write_set": {
                                "type": "array",
                                "description": "Repository-relative paths this task expects to write.",
                                "items": {"type": "string"}
                            },
                            "read_set": {
                                "type": "array",
                                "description": "Repository-relative paths it needs to read.",
                                "items": {"type": "string"}
                            },
                            "commands": {
                                "type": "array",
                                "description": "Commands it will run. Only read-only commands with no write set make the task a pure read.",
                                "items": {"type": "string"}
                            },
                            "conflict_group": {
                                "type": "string",
                                "description": "Name of the functional change; tasks in one group are serialized."
                            },
                            "depends_on": {
                                "type": "array",
                                "description": "Task ids that must reach done before this one runs.",
                                "items": {"type": "string"}
                            },
                            "priority": {"type": "integer", "description": "Higher runs first (default 0)."}
                        },
                        "required": ["title", "body"]
                    }),
                ),
                ToolDefinition::function(
                    "route_task",
                    "Dispatch an already-created queued task. Returns `{task_id, state}`. `queued` \
                     means every worker is busy with conflicting work; the task keeps its place \
                     and runs later. `no_worker` means the project has no worker session at all, \
                     so retrying cannot help.",
                    json!({
                        "type": "object",
                        "properties": {
                            "task_id": {"type": "string", "description": "Task id from `spawn_task` or the task board."}
                        },
                        "required": ["task_id"]
                    }),
                ),
                ToolDefinition::function(
                    "cancel_task",
                    "Cancel a queued or running task and release its write leases. Use it to clear \
                     a task that was dispatched by mistake or can never run. Returns \
                     `{task_id, state}` with state `cancelled`.",
                    json!({
                        "type": "object",
                        "properties": {
                            "task_id": {"type": "string", "description": "Task id from `spawn_task` or the task board."}
                        },
                        "required": ["task_id"]
                    }),
                ),
                ToolDefinition::function(
                    "list_tasks",
                    "Return this project's task board as JSON: id, title, state, attempts, session, \
                     blocked reason, and the worker's final result. The board is already injected \
                     at the start of every turn; call this only when the user asks for detail that \
                     is not shown there. Never poll a running task.",
                    json!({"type": "object", "properties": {}}),
                ),
                ToolDefinition::function(
                    "task_report",
                    "Read one task's complete worker report by id. The wake and the board show a \
                     bounded excerpt; use this only when the user asks for a detail the excerpt \
                     cut off. It returns the stored report unchanged, plus the task state and \
                     declared verification commands. Do not use it to re-check finished work.",
                    json!({
                        "type": "object",
                        "properties": {
                            "task_id": {"type": "string", "description": "Task id from `spawn_task` or the task board."}
                        },
                        "required": ["task_id"]
                    }),
                ),
                ToolDefinition::function(
                    "update_task",
                    "Change a queued task before it runs: title, body, write set, read set, commands, \
                     conflict group, or priority. Running and finished tasks cannot be edited; \
                     cancel and spawn a replacement instead. Returns the updated task.",
                    json!({
                        "type": "object",
                        "properties": {
                            "task_id": {"type": "string", "description": "Task id from `spawn_task` or the task board."},
                            "title": {"type": "string"},
                            "body": {"type": "string"},
                            "write_set": {
                                "type": "array",
                                "description": "Replacement repository-relative paths this task writes.",
                                "items": {"type": "string"}
                            },
                            "read_set": {
                                "type": "array",
                                "description": "Replacement repository-relative paths it reads.",
                                "items": {"type": "string"}
                            },
                            "commands": {
                                "type": "array",
                                "description": "Replacement commands; re-derives whether the task is a pure read.",
                                "items": {"type": "string"}
                            },
                            "conflict_group": {"type": "string", "description": "Functional change name; empty clears it."},
                            "depends_on": {
                                "type": "array",
                                "description": "Replacement task ids that must reach done first.",
                                "items": {"type": "string"}
                            },
                            "priority": {"type": "integer"}
                        },
                        "required": ["task_id"]
                    }),
                ),
                ToolDefinition::function(
                    "spawn_worker",
                    "Create an idle worker session in this project so queued tasks can run. Use it \
                     when the board says no worker can take the work. Returns the session id.",
                    json!({
                        "type": "object",
                        "properties": {
                            "name": {"type": "string", "description": "Optional worker name."}
                        }
                    }),
                ),
                ToolDefinition::function(
                    "report",
                    "Record a status note for this project. The note is shown on the task board and \
                     in this session's transcript. Use it to explain what is running, blocked or \
                     finished.",
                    json!({
                        "type": "object",
                        "properties": {
                            "text": {"type": "string", "description": "Markdown status note."}
                        },
                        "required": ["text"]
                    }),
                ),
                ToolDefinition::function(
                    "answer_approval",
                    "Answer a worker's pending approval card. Pass the owning session id and \
                     approval id from the board or a card notice. Do not decide on the worker's \
                     behalf: send the user's answer unchanged. Returns `{accepted}`; false means \
                     the card was already answered elsewhere or is stale.",
                    json!({
                        "type": "object",
                        "properties": {
                            "session_id": {"type": "string", "description": "Worker session that owns the card."},
                            "approval_id": {"type": "string", "description": "Approval id from the card."},
                            "decision": {
                                "type": "string",
                                "enum": ["approve", "deny", "always"],
                                "description": "The user's answer, unchanged."
                            },
                            "reason": {"type": "string", "description": "Optional reason for a denial."},
                            "hunks": {
                                "type": "array",
                                "description": "For a staged patch: hunk indexes to approve. Omit to apply the whole patch.",
                                "items": {"type": "integer"}
                            }
                        },
                        "required": ["session_id", "approval_id", "decision"]
                    }),
                ),
                ToolDefinition::function(
                    "answer_question",
                    "Answer a worker's pending question. Pass the owning session id and input id \
                     from the board or a card notice. Do not paraphrase or decide: send the user's \
                     answers unchanged. Returns `{accepted}`; false means the question was already \
                     answered elsewhere or is stale.",
                    json!({
                        "type": "object",
                        "properties": {
                            "session_id": {"type": "string", "description": "Worker session that asked."},
                            "input_id": {"type": "string", "description": "Input id from the card."},
                            "answers": {
                                "type": "object",
                                "description": "Question id mapped to the selected answer values, exactly as the user gave them.",
                                "additionalProperties": {
                                    "type": "array",
                                    "items": {"type": "string"}
                                }
                            }
                        },
                        "required": ["session_id", "input_id", "answers"]
                    }),
                ),
            ]
        })
        .clone()
}

/// True when a sub-agent may call this tool. Mutating tools are allowed (the
/// daemon serializes their writes), but nested agents, interactive questions
/// and worktree integration are not.
pub fn subagent_allowed(tool: &str) -> bool {
    spec(tool).is_some_and(|spec| spec.subagent_allowed)
}

/// Tools a chat-mode session may call. Everything else is denied, including
/// when a user rule would otherwise allow it; the mode is a ceiling.
pub fn chat_allowed(tool: &str) -> bool {
    spec(tool).is_some_and(|spec| spec.chat)
}

/// Schemas for a chat-mode turn: web access plus the small state-only helpers.
/// `tool_search` is omitted on purpose so MCP/plugin catalogs never appear.
pub fn chat_definitions() -> Arc<[ToolDefinition]> {
    static CHAT: OnceLock<Arc<[ToolDefinition]>> = OnceLock::new();
    Arc::clone(CHAT.get_or_init(|| {
        definitions()
            .iter()
            .filter(|tool| chat_allowed(&tool.function.name))
            .cloned()
            .collect::<Vec<_>>()
            .into()
    }))
}

/// [`chat_definitions`] with the session's interrupt policy applied.
///
/// Must agree with the daemon's refusal in the turn loop: a schema that is
/// advertised but always rejected only burns a round.
pub fn chat_definitions_for(asks: bool) -> Arc<[ToolDefinition]> {
    static VARIANTS: OnceLock<[Arc<[ToolDefinition]>; 2]> = OnceLock::new();
    let variants = VARIANTS.get_or_init(|| {
        std::array::from_fn(|index| {
            let mut tools = chat_definitions().to_vec();
            if index == 0 {
                tools.retain(|tool| tool.function.name != "request_user_input");
            }
            tools.into()
        })
    });
    Arc::clone(&variants[usize::from(asks)])
}

/// Optional built-in schemas, for the deferred catalog.
pub fn optional_definitions() -> Arc<[ToolDefinition]> {
    static OPTIONAL: OnceLock<Arc<[ToolDefinition]>> = OnceLock::new();
    Arc::clone(OPTIONAL.get_or_init(|| {
        definitions()
            .iter()
            .filter(|tool| is_optional(&tool.function.name))
            .cloned()
            .collect::<Vec<_>>()
            .into()
    }))
}

/// Schemas for one turn. `approvals` is false in Full mode, where no call is
/// ever prompted: the approval-only `exec_command` fields and the
/// `request_user_input` schema cannot fire, so they are not advertised.
///
/// This depends on the session mode, which is fixed for the turn. A mode switch
/// between turns rewrites the tool prefix once; keeping the fields is not worth
/// the tokens on every Full-mode request.
pub fn turn_definitions(approvals: bool) -> Arc<[ToolDefinition]> {
    static ASK: OnceLock<Arc<[ToolDefinition]>> = OnceLock::new();
    static AUTONOMOUS: OnceLock<Arc<[ToolDefinition]>> = OnceLock::new();
    let cache = if approvals { &ASK } else { &AUTONOMOUS };
    Arc::clone(cache.get_or_init(|| {
        let mut tools = definitions().to_vec();
        // Optional capabilities are always deferred, in every mode: a
        // session that never needs the web should never pay for it.
        tools.retain(|tool| !is_optional(&tool.function.name));
        if !approvals {
            tools.retain(|tool| tool.function.name != "request_user_input");
            for tool in &mut tools {
                if tool.function.name == "exec_command" {
                    strip_approval_fields(&mut tool.function.parameters);
                }
            }
        }
        tools.into()
    }))
}

/// [`turn_definitions`] with the session's interrupt policy applied.
///
/// `asks == false` (`interrupt = never`) drops `request_user_input`,
/// so the model never spends a round on a question the session would reject
/// anyway; it has to pick the best feasible approach and verify it itself.
pub fn turn_definitions_for(approvals: bool, asks: bool) -> Arc<[ToolDefinition]> {
    static VARIANTS: OnceLock<[Arc<[ToolDefinition]>; 4]> = OnceLock::new();
    let variants = VARIANTS.get_or_init(|| {
        std::array::from_fn(|index| {
            let approvals = index & 1 != 0;
            let asks = index & 2 != 0;
            let mut tools = turn_definitions(approvals).to_vec();
            if !asks {
                tools.retain(|tool| tool.function.name != "request_user_input");
            }
            tools.into()
        })
    });
    Arc::clone(&variants[usize::from(approvals) | (usize::from(asks) << 1)])
}

/// Drop the fields that only matter when a call may be shown to the user.
fn strip_approval_fields(parameters: &mut Value) {
    if let Some(properties) = parameters
        .get_mut("properties")
        .and_then(Value::as_object_mut)
    {
        for field in [
            "sandbox_permissions",
            "additional_permissions",
            "justification",
            "prefix_rule",
        ] {
            properties.remove(field);
        }
    }
}

fn build_definitions() -> Vec<ToolDefinition> {
    vec![
        ToolDefinition::function(
            "apply_patch",
            "Edit files with one patch in `input` using Codex's grammar: `*** Begin Patch` ... \
             `*** End Patch`, with `*** Add File:`, `*** Update File:`, `*** Delete File:` and \
             optional `*** Move to:`. Update lines start with ` `, `-` or `+`; `@@` separates \
             hunks; `*** End of File` anchors to the end. A ```diff fence is accepted. Batch edits \
             to unrelated files in one patch. Workspace edits apply immediately; external writes \
             may need approval.",
            json!({
                "type": "object",
                "properties": {
                    "input": {"type": "string", "description": "*** Begin Patch ... *** End Patch (```diff fence ok)."}
                },
                "required": ["input"]
            }),
        ),
        ToolDefinition::function(
            "exec_command",
            "Run a shell command for search, builds, tests and analysis; use read_file for source \
             and apply_patch for edits. Independent read-only commands in one response run in \
             parallel. Returns output or a session id for a still-running command: never rerun a \
             command that returned a session id, continue with write_stdin instead. Large output \
             keeps the start and end. Quote paths with spaces; put `--` before names starting \
             with `-`.",
            json!({
                "type": "object",
                "properties": {
                    "cmd": {"type": "string", "description": "Shell command to execute."},
                    "workdir": {"type": "string", "description": "Working dir (default: turn cwd)."},
                    "tty": {"type": "boolean", "description": "Allocate a PTY."},
                    "shell": {"type": "string", "description": "Shell binary (default: user shell)."},
                    "login": {"type": "boolean", "description": "Login shell (default true)."},
                    "yield_time_ms": {"type": "integer", "description": "Wait before yielding, 250-30000 (default 10000)."},
                    "timeout_ms": {"type": "integer", "description": "Hard runtime cap; omit to return a session id for long-running work."},
                    "max_output_tokens": {"type": "integer", "description": "Output token budget (default 4000)."},
                    "sandbox_permissions": {"type": "string", "enum": ["use_default", "with_additional_permissions", "require_escalated"], "description": "Sandbox override; require_escalated needs approval."},
                    "additional_permissions": {"type": "object", "description": "Extra access for this command.", "properties": {"network": {"type": "object", "properties": {"enabled": {"type": "boolean"}}}, "file_system": {"type": "object", "properties": {"read": {"type": "array", "items": {"type": "string"}}, "write": {"type": "array", "items": {"type": "string"}}}}}},
                    "justification": {"type": "string", "description": "Question shown with the approval request; required for require_escalated."},
                    "prefix_rule": {"type": "array", "items": {"type": "string"}, "description": "Categorical argv prefix to remember; never for interpreters, rm, or heredocs."}
                },
                "required": ["cmd"]
            }),
        ),
        ToolDefinition::function(
            "write_stdin",
            "Write characters to an existing exec_command session. With empty chars it waits \
             until exit or the suggested check, then reports new output, progress and ETA; do not \
             poll in a loop.",
            json!({
                "type": "object",
                "properties": {
                    "session_id": {"type": "string", "description": "Running exec_command session id."},
                    "chars": {"type": "string", "description": "Bytes to write; omit or empty to poll. Send input to answer an interactive prompt."},
                    "yield_time_ms": {"type": "integer", "description": "Upper bound on the wait; defaults to the suggested check."},
                    "max_output_tokens": {"type": "integer", "description": "Output token budget."}
                },
                "required": ["session_id"]
            }),
        ),
        ToolDefinition::function(
            "view_image",
            "Load a workspace image for inspection.",
            json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "Workspace-relative image path."},
                    "detail": {"type": "string", "enum": ["high", "original"], "description": "Image detail (default high)."}
                },
                "required": ["path"]
            }),
        ),
        ToolDefinition::function(
            "read_file",
            "Read a workspace text file with 1-indexed line numbers; prefer it over `cat`/`sed`. \
             When the location is unknown, search with exec_command `rg` first, then read the \
             needed range in one call (`limit` up to 2000) rather than dumping the whole file. \
             `offset` (default 1) and `limit` (default 800) select a window; continue from the \
             reported next line. Refuses binary files, secret paths and files over 8 MiB.",
            json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "Workspace-relative or absolute file path."},
                    "offset": {"type": "integer", "minimum": 1, "description": "First line to return (default 1)."},
                    "limit": {"type": "integer", "minimum": 1, "maximum": 2000, "description": "Maximum lines to return (default 800)."}
                },
                "required": ["path"]
            }),
        ),
        ToolDefinition::function(
            "use_skill",
            "Load a skill's full instructions before matching work.",
            json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string", "description": "Skill name from <available_skills>."},
                    "arguments": {"type": "string", "description": "Optional $ARGUMENTS / $1..$9 values."}
                },
                "required": ["name"]
            }),
        ),
        ToolDefinition::function(
            "update_plan",
            "Update the task plan for multi-phase or ambiguous work. Skip straightforward or single-step tasks. At most one step in_progress.",
            json!({
                "type": "object",
                "properties": {
                    "explanation": {"type": "string", "description": "Optional explanation for this plan update."},
                    "plan": {
                        "type": "array",
                        "description": "The list of steps",
                        "items": {
                            "type": "object",
                            "properties": {
                                "step": {"type": "string", "description": "Task step text."},
                                "status": {"type": "string", "enum": ["pending", "in_progress", "completed"], "description": "Step status."}
                            },
                            "required": ["step", "status"]
                        }
                    }
                },
                "required": ["plan"]
            }),
        ),
        ToolDefinition::function(
            "get_context_remaining",
            "Report the tokens left in the context budget. Low headroom means compaction will \
             summarize older turns, not that the task should stop or shrink.",
            json!({
                "type": "object",
                "properties": {}
            }),
        ),
        ToolDefinition::function(
            "ready",
            "Queue this worktree for integration after commits and tests pass.",
            json!({
                "type": "object",
                "properties": {}
            }),
        ),
        ToolDefinition::function(
            "memory",
            "Persist durable repository facts across sessions. Never store secrets.",
            json!({
                "type": "object",
                "properties": {
                    "action": {"type": "string", "enum": ["add", "replace", "clear"]},
                    "text": {"type": "string", "description": "Markdown note; the replacement when `old` is given."},
                    "old": {"type": "string", "description": "replace: unique fragment to substitute."}
                },
                "required": ["action"]
            }),
        ),
        ToolDefinition::function(
            "web_fetch",
            "Fetch an http(s) URL as readable text (about 100 KB max).",
            json!({
                "type": "object",
                "properties": {
                    "url": {"type": "string", "description": "Absolute http(s) URL."}
                },
                "required": ["url"]
            }),
        ),
        ToolDefinition::function(
            "web_search",
            "Search the web and return result titles and URLs.",
            json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string"},
                    "max_results": {"type": "integer", "description": "Max results (default 5, max 10)."}
                },
                "required": ["query"]
            }),
        ),
        ToolDefinition::function(
            "lsp",
            "Query a language server for one file; `action` picks definition, references, \
             hover, document_symbols or diagnostics. Navigation needs `line` and \
             `column`; the last two need only `path`.",
            json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["definition", "references", "hover", "document_symbols", "diagnostics"],
                        "description": "Query to run."
                    },
                    "path": {"type": "string", "description": "File path."},
                    "line": {"type": "integer", "minimum": 1, "description": "One-based line."},
                    "column": {"type": "integer", "minimum": 1, "description": "One-based UTF-16 column."},
                    "include_declaration": {"type": "boolean", "description": "references: include the declaration (default true)."}
                },
                "required": ["action", "path"]
            }),
        ),
        ToolDefinition::function(
            "spawn_agent",
            "Delegate a focused, independent task to a sub-agent so it runs in parallel; returns \
             its answer. Give the complete task because the child sees only this prompt. Children \
             share your workspace and permission mode; approvals appear on your UI.",
            json!({
                "type": "object",
                "properties": {
                    "prompt": {"type": "string", "description": "Focused task."},
                    "name": {"type": "string", "description": "Short label."},
                    "agent": {"type": "string", "description": "Sub-agent name from /agents."}
                },
                "required": ["prompt"]
            }),
        ),
        ToolDefinition::function(
            "agent_message",
            "Message a sub-agent you work with; it arrives as a tagged user message.",
            json!({
                "type": "object",
                "properties": {
                    "agent_id": {"type": "string"},
                    "message": {"type": "string"}
                },
                "required": ["agent_id", "message"]
            }),
        ),
        ToolDefinition::function(
            "stop_agent",
            "Stop a sub-agent you spawned: cancel its turn and drop queued work.",
            json!({
                "type": "object",
                "properties": {
                    "agent_id": {"type": "string"},
                    "reason": {"type": "string"}
                },
                "required": ["agent_id"]
            }),
        ),
        ToolDefinition::function(
            "list_agents",
            "List the sub-agents this session spawned, with their ids, names, live status \
             and agent type. Use it to recover an id after a parallel `spawn_agent` batch.",
            json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
        ),
        ToolDefinition::function(
            "followup_task",
            "Send a new task to a sub-agent you spawned earlier and wait for its answer. The \
             child keeps its own history and workspace, so this is cheaper than `spawn_agent` \
             when continuing the same line of work. The child must be idle.",
            json!({
                "type": "object",
                "properties": {
                    "agent_id": {"type": "string", "description": "Id from spawn_agent or list_agents."},
                    "prompt": {"type": "string", "description": "Complete task for this turn."}
                },
                "required": ["agent_id", "prompt"]
            }),
        ),
        ToolDefinition::function(
            "new_context",
            "Start a fresh context window at your next turn: earlier messages stay in the \
             transcript but are no longer sent to the model. Call it when the conversation is \
             long and the next step needs only a self-contained summary; finish this turn \
             normally.",
            json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
        ),
        ToolDefinition::function(
            "request_user_input",
            "Ask one to three short questions and wait for the answers.",
            json!({
                "type": "object",
                "properties": {
                    "questions": {
                        "type": "array",
                        "description": "Questions to ask; prefer 1, max 3.",
                        "minItems": 1,
                        "maxItems": 3,
                        "items": {
                            "type": "object",
                            "properties": {
                                "id": {"type": "string", "description": "Stable snake_case id."},
                                "header": {"type": "string", "description": "Short label (<=12 chars)."},
                                "question": {"type": "string", "description": "One sentence."},
                                "options": {
                                    "type": "array",
                                    "minItems": 2,
                                    "maxItems": 3,
                                    "description": "2-3 exclusive choices; recommended first, labelled \"(Recommended)\"; the client adds a free-form \"Other\".",
                                    "items": {
                                        "type": "object",
                                        "properties": {
                                            "label": {"type": "string", "description": "1-5 words."},
                                            "description": {"type": "string", "description": "One sentence on the impact."}
                                        },
                                        "required": ["label", "description"]
                                    }
                                }
                            },
                            "required": ["id", "header", "question", "options"]
                        }
                    }
                },
                "required": ["questions"]
            }),
        ),
        ToolDefinition::function(
            "tool_search",
            "Search tools that are not loaded yet (MCP, plugin and optional built-ins: web, images, LSP, sub-agents, agent follow-ups, memory, context) and expose the best matches for the next model call. For MCP discovery always use this instead of listing resources.",
            json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "Search query for deferred tools."},
                    "limit": {"type": "integer", "description": "Maximum number of tools to return. Defaults to 8."}
                },
                "required": ["query"]
            }),
        ),
        ToolDefinition::function(
            "mcp_list_resources",
            "List MCP resources; set `templates` for RFC 6570 resource templates. \
             Expand a template URI and read it with `mcp_read_resource`.",
            json!({
                "type": "object",
                "properties": {
                    "server": {"type": "string", "description": "Server; omit for all."},
                    "templates": {"type": "boolean", "description": "List resource templates instead."}
                }
            }),
        ),
        ToolDefinition::function(
            "mcp_read_resource",
            "Read one MCP resource by URI.",
            json!({
                "type": "object",
                "properties": {
                    "server": {"type": "string", "description": "MCP server."},
                    "uri": {"type": "string", "description": "Resource URI."}
                },
                "required": ["server", "uri"]
            }),
        ),
        ToolDefinition::function(
            "mcp_prompt",
            "List MCP prompt templates or expand one with `arguments`.",
            json!({
                "type": "object",
                "properties": {
                    "action": {"type": "string", "enum": ["list", "get"], "description": "List or expand."},
                    "server": {"type": "string", "description": "MCP server; required for get."},
                    "name": {"type": "string", "description": "Prompt name; get only."},
                    "arguments": {"type": "object", "description": "Prompt arguments."}
                },
                "required": ["action"]
            }),
        ),
        ToolDefinition::function(
            "goals_get_goal",
            "Read the session's persistent goal; a goal survives turns and is injected into the \
             prompt. Returns `no goal set` when none exists.",
            json!({
                "type": "object",
                "properties": {}
            }),
        ),
        ToolDefinition::function(
            "goals_create_goal",
            "Create the session's goal with an objective. Fails when a \
             goal exists; use goals_update_goal to change it.",
            json!({
                "type": "object",
                "properties": {
                    "objective": {"type": "string", "description": "What to accomplish; max 4000 chars."}
                },
                "required": ["objective"]
            }),
        ),
        ToolDefinition::function(
            "goals_update_goal",
            "Change objective or status; omitted fields keep their value. At least \
             one field is required.",
            json!({
                "type": "object",
                "properties": {
                    "objective": {"type": "string", "description": "New objective; max 4000 chars."},
                    "status": {"type": "string", "enum": ["active", "paused", "complete"], "description": "New goal status."}
                }
            }),
        ),
        ToolDefinition::function(
            "curr_time",
            "Return the current local and UTC time as RFC 3339 strings, the timezone offset \
             and the Unix epoch seconds.",
            json!({
                "type": "object",
                "properties": {}
            }),
        ),
        ToolDefinition::function(
            "sleep",
            "Wait for a bounded duration (1 ms to 12 hours). Returns the elapsed milliseconds \
             and whether the turn was cancelled. Do not poll while waiting.",
            json!({
                "type": "object",
                "properties": {
                    "duration_ms": {"type": "integer", "minimum": 1, "maximum": 43200000, "description": "Milliseconds to wait."}
                },
                "required": ["duration_ms"]
            }),
        ),
        ToolDefinition::function(
            "wait_for_environment",
            "Wait until an execution environment is ready. `local` is always ready.",
            json!({
                "type": "object",
                "properties": {
                    "environment_id": {"type": "string", "description": "Environment id, e.g. `local`."}
                },
                "required": ["environment_id"]
            }),
        ),
    ]
}

/// Tools a sub-agent may use. Children may edit (the daemon serializes their
/// writes and forwards approvals to the parent's UI), but they still cannot
/// spawn nested agents, ask the user questions, or mark a worktree ready.
pub fn subagent_definitions(approvals: bool) -> Arc<[ToolDefinition]> {
    static VARIANTS: OnceLock<[Arc<[ToolDefinition]>; 2]> = OnceLock::new();
    let variants = VARIANTS.get_or_init(|| {
        std::array::from_fn(|index| {
            turn_definitions(index == 1)
                .iter()
                .filter(|tool| subagent_allowed(&tool.function.name))
                .cloned()
                .collect::<Vec<_>>()
                .into()
        })
    });
    Arc::clone(&variants[usize::from(approvals)])
}

/// [`subagent_definitions`] with the session's interrupt policy applied.
pub fn subagent_definitions_for(approvals: bool, asks: bool) -> Arc<[ToolDefinition]> {
    static VARIANTS: OnceLock<[Arc<[ToolDefinition]>; 4]> = OnceLock::new();
    let variants = VARIANTS.get_or_init(|| {
        std::array::from_fn(|index| {
            let approvals = index & 1 != 0;
            let asks = index & 2 != 0;
            turn_definitions_for(approvals, asks)
                .iter()
                .filter(|tool| subagent_allowed(&tool.function.name))
                .cloned()
                .collect::<Vec<_>>()
                .into()
        })
    });
    Arc::clone(&variants[usize::from(approvals) | (usize::from(asks) << 1)])
}

pub fn is_known(tool: &str) -> bool {
    spec(tool).is_some()
}

/// Read-only tools that can safely run concurrently in one assistant batch.
/// They do not mutate the workspace or daemon state and do not block on the
/// user, so a model that requests several independent reads does not pay their
/// latency sequentially.
pub fn parallel_safe(tool: &str) -> bool {
    spec(tool).is_some_and(|spec| spec.parallel_safe)
}

/// Common tool names other harnesses and model families use for the same
/// built-in action. Only consulted when the exact name is not a known tool, so
/// a plugin or MCP tool keeps its own name.
const TOOL_NAME_ALIASES: &[(&str, &str)] = &[
    ("bash", "exec_command"),
    ("shell", "exec_command"),
    ("exec", "exec_command"),
    ("run_command", "exec_command"),
    ("run_shell", "exec_command"),
    ("terminal", "exec_command"),
    ("read", "read_file"),
    ("view_file", "read_file"),
    ("patch", "apply_patch"),
    ("apply_diff", "apply_patch"),
    ("stdin", "write_stdin"),
    ("send_stdin", "write_stdin"),
    ("search_tools", "tool_search"),
    ("skill", "use_skill"),
    ("ask_user", "request_user_input"),
    ("question", "request_user_input"),
    ("ask_user_question", "request_user_input"),
    ("plan", "update_plan"),
    ("todo_write", "update_plan"),
    ("update_todo", "update_plan"),
];

fn canonical_tool_name(name: &str) -> Option<&'static str> {
    let trimmed = name.trim();
    if let Some(spec) = TOOL_SPECS.iter().find(|spec| spec.name == trimmed) {
        return Some(spec.name);
    }
    let lower = trimmed.to_ascii_lowercase();
    if let Some(spec) = TOOL_SPECS.iter().find(|spec| spec.name == lower) {
        return Some(spec.name);
    }
    TOOL_NAME_ALIASES
        .iter()
        .find(|(alias, _)| *alias == lower)
        .map(|(_, canonical)| *canonical)
}

/// Strip a surrounding Markdown fence from a JSON payload. Models sometimes
/// send ```json ... ``` even when the API asks for raw JSON arguments.
fn strip_json_fence(raw: &str) -> &str {
    let trimmed = raw.trim();
    if !trimmed.starts_with("```") {
        return trimmed;
    }
    let Some(newline) = trimmed.find('\n') else {
        return trimmed;
    };
    let body = &trimmed[newline + 1..];
    body.trim_end()
        .strip_suffix("```")
        .map(str::trim_end)
        .unwrap_or(body)
}

/// Remove trailing commas before `}` or `]` outside JSON strings. Hand-written
/// or locally pasted JSON commonly leaves one; serde_json otherwise rejects
/// the whole call over a single character.
fn strip_trailing_commas(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut in_string = false;
    let mut escaped = false;
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        if in_string {
            out.push(byte);
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_string = false;
            }
            index += 1;
            continue;
        }
        if byte == b'"' {
            in_string = true;
            out.push(byte);
            index += 1;
            continue;
        }
        if byte == b',' {
            let mut next = index + 1;
            while next < bytes.len() && bytes[next].is_ascii_whitespace() {
                next += 1;
            }
            if next < bytes.len() && matches!(bytes[next], b'}' | b']') {
                index += 1;
                continue;
            }
        }
        out.push(byte);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Parse a tool call's arguments while repairing shapes providers emit in
/// practice: empty string for a no-argument tool, `null`, a JSON string that
/// wraps another JSON object, a Markdown fence, or trailing commas.
/// Double-encoded non-JSON text is returned as `Value::String` so a caller
/// with a text-shaped tool (apply_patch) can still use it.
fn parse_arguments_loosely(raw: &str) -> Option<Value> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Some(json!({}));
    }
    let mut candidate = strip_json_fence(trimmed).to_string();
    let mut unwrapped = false;
    for _ in 0..3 {
        let parsed = serde_json::from_str::<Value>(&candidate)
            .ok()
            .or_else(|| serde_json::from_str::<Value>(&strip_trailing_commas(&candidate)).ok());
        let Some(value) = parsed else {
            return unwrapped.then_some(Value::String(candidate));
        };
        match value {
            Value::Null => return Some(json!({})),
            Value::String(inner) => {
                let next = strip_json_fence(inner.trim()).to_string();
                if next.is_empty() {
                    return Some(json!({}));
                }
                candidate = next;
                unwrapped = true;
            }
            other => return Some(other),
        }
    }
    None
}

/// Move the first present alias to its canonical key when the canonical key is
/// absent. Existing canonical values always win.
fn take_alias(object: &mut serde_json::Map<String, Value>, canonical: &str, aliases: &[&str]) {
    if object.contains_key(canonical) {
        return;
    }
    for alias in aliases {
        if let Some(value) = object.remove(*alias) {
            object.insert(canonical.to_string(), value);
            return;
        }
    }
}

/// Repair wire-format slips for a known tool without relaxing argument
/// validation. Missing fields still fail in the handlers; this only fixes the
/// common aliases and scalar-as-string shapes that would otherwise waste a
/// round on an avoidable error.
fn normalize_tool_arguments(tool: &str, object: &mut serde_json::Map<String, Value>) {
    match tool {
        "exec_command" => {
            take_alias(object, "cmd", &["command", "script", "cmdline"]);
            take_alias(
                object,
                "workdir",
                &["cwd", "work_dir", "working_directory", "directory"],
            );
            take_alias(object, "yield_time_ms", &["yieldTimeMs", "yield_time"]);
            take_alias(object, "timeout_ms", &["timeoutMs", "timeout"]);
            take_alias(object, "max_output_tokens", &["maxOutputTokens"]);
        }
        "read_file" => {
            take_alias(
                object,
                "path",
                &["file_path", "filePath", "file", "filename"],
            );
            take_alias(object, "offset", &["start_line", "startLine"]);
            take_alias(object, "limit", &["line_count", "lineCount"]);
        }
        "write_stdin" => {
            take_alias(
                object,
                "session_id",
                &["sessionId", "session", "process_id", "processId", "id"],
            );
            take_alias(object, "chars", &["input", "text", "data"]);
            take_alias(object, "yield_time_ms", &["yieldTimeMs"]);
            take_alias(object, "max_output_tokens", &["maxOutputTokens"]);
        }
        "apply_patch" => {
            take_alias(
                object,
                "input",
                &["patchText", "patch_text", "patch", "text", "diff"],
            );
        }
        "sleep" => {
            take_alias(object, "duration_ms", &["durationMs", "duration", "ms"]);
        }
        "wait_for_environment" => {
            take_alias(
                object,
                "environment_id",
                &["environmentId", "environment", "id"],
            );
        }
        "spawn_agent" => {
            take_alias(
                object,
                "prompt",
                &["task", "message", "instructions", "instruction"],
            );
        }
        "tool_search" => {
            take_alias(object, "query", &["q", "search", "query_text"]);
        }
        "use_skill" => {
            take_alias(object, "name", &["skill", "skill_name"]);
        }
        _ => {}
    }
    const INT_KEYS: &[&str] = &[
        "offset",
        "limit",
        "yield_time_ms",
        "timeout_ms",
        "max_output_tokens",
        "max_results",
        "duration_ms",
        "line",
        "column",
        "priority",
    ];
    for key in INT_KEYS {
        if let Some(Value::String(text)) = object.get(*key) {
            if let Ok(number) = text.trim().parse::<u64>() {
                object.insert((*key).to_string(), json!(number));
            }
        }
    }
    for key in ["tty", "login", "templates", "include_declaration"] {
        if let Some(Value::String(text)) = object.get(key) {
            match text.trim().to_ascii_lowercase().as_str() {
                "true" => {
                    object.insert(key.to_string(), Value::Bool(true));
                }
                "false" => {
                    object.insert(key.to_string(), Value::Bool(false));
                }
                _ => {}
            }
        }
    }
}

/// Normalize one provider tool call in place before it is recorded, prefetched
/// or executed. This is deliberately conservative: tool names only change
/// when the original is unknown, unknown tools keep their arguments untouched
/// except for JSON framing repair, and handlers still validate required fields.
/// Whether a streamed call's raw arguments are syntactically complete, used to
/// drop calls cut at the output-token limit before [`repair_tool_call`] can
/// salvage an unfinished payload. `apply_patch` accepts raw patch text as a
/// provider quirk, so it is complete only when both grammar sentinels survived.
pub fn length_cut_arguments_complete(call: &ToolCall) -> bool {
    if parse_arguments_loosely(&call.function.arguments).is_some() {
        return true;
    }
    if canonical_tool_name(&call.function.name) == Some("apply_patch") {
        let text = strip_heredoc(&call.function.arguments);
        let lines: Vec<&str> = text.trim().lines().collect();
        return lines.first().map(|line| line.trim()) == Some("*** Begin Patch")
            && lines.last().map(|line| line.trim()) == Some("*** End Patch");
    }
    false
}

pub fn repair_tool_call(call: &mut ToolCall) {
    let canonical = canonical_tool_name(&call.function.name);
    let known = canonical.is_some();
    if let Some(name) = canonical {
        call.function.name = name.to_string();
    }
    let parsed = parse_arguments_loosely(&call.function.arguments);
    let rewritten = match parsed {
        Some(Value::Object(mut object)) => {
            if known {
                normalize_tool_arguments(&call.function.name, &mut object);
            }
            Some(Value::Object(object))
        }
        Some(Value::String(text)) if call.function.name == "apply_patch" => {
            Some(json!({ "input": text }))
        }
        None if call.function.name == "apply_patch"
            && !call.function.arguments.trim().is_empty() =>
        {
            Some(json!({ "input": call.function.arguments }))
        }
        _ => None,
    };
    if let Some(value) = rewritten {
        if let Ok(serialized) = serde_json::to_string(&value) {
            call.function.arguments = serialized;
        }
    }
}

/// Tools that always mutate. They are never parallel-safe, but a sub-agent may
/// use them: the daemon serializes the write and forwards approvals to the
/// parent.
/// `exec_command` is deliberately not here: read-only shell commands such as
/// `git status` are useful, and the permission engine rejects mutating ones.
pub fn hard_mutating(tool: &str) -> bool {
    spec(tool).is_some_and(|spec| spec.hard_mutating)
}

/// One-line description shown in the approval card / notification.
pub fn summarize(tool: &str, args: &Value) -> String {
    match tool {
        "lsp" => format!(
            "lsp {} {}",
            string_arg(args, "action"),
            string_arg(args, "path")
        ),
        "view_image" => format!("view_image {}", string_arg(args, "path")),
        "apply_patch" => {
            let text = patch_text(args).unwrap_or_default();
            let files = text
                .lines()
                .filter(|line| {
                    line.starts_with("*** Add File:")
                        || line.starts_with("*** Update File:")
                        || line.starts_with("*** Delete File:")
                })
                .count();
            format!(
                "apply_patch ({files} file{})",
                if files == 1 { "" } else { "s" }
            )
        }
        "exec_command" => {
            let command = args
                .get("cmd")
                .or_else(|| args.get("command"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            format!("exec_command: {}", truncate(command, 120))
        }
        "write_stdin" => {
            let id = args
                .get("session_id")
                .and_then(|value| {
                    value
                        .as_str()
                        .map(str::to_string)
                        .or_else(|| value.as_u64().map(|id| id.to_string()))
                })
                .unwrap_or_default();
            format!("write_stdin {}", truncate(&id, 12))
        }
        "spawn_agent" => {
            let name = optional_string(args, "name").unwrap_or("agent");
            format!("spawn_agent {name}")
        }
        "agent_message" | "stop_agent" => {
            let id = optional_string(args, "agent_id").unwrap_or_default();
            format!("{tool} {}", truncate(id, 12))
        }
        "followup_task" => {
            let id = optional_string(args, "agent_id").unwrap_or_default();
            format!("followup_task {}", truncate(id, 12))
        }
        "list_agents" => "list_agents".to_string(),
        "new_context" => "new_context".to_string(),
        "ready" => "ready for integration".to_string(),
        "spawn_task" => {
            let title = optional_string(args, "title").unwrap_or("task");
            format!("spawn_task {title}")
        }
        "route_task" => {
            let id = optional_string(args, "task_id").unwrap_or_default();
            format!("route_task {}", truncate(id, 12))
        }
        "cancel_task" => {
            let id = optional_string(args, "task_id").unwrap_or_default();
            format!("cancel_task {}", truncate(id, 12))
        }
        "list_tasks" => "list_tasks".to_string(),
        "task_report" => {
            let id = optional_string(args, "task_id").unwrap_or_default();
            format!("task_report {}", truncate(id, 12))
        }
        "read_file" => format!(
            "read_file {}",
            optional_string(args, "path")
                .or_else(|| optional_string(args, "file_path"))
                .unwrap_or_default()
        ),
        "update_task" => {
            let id = optional_string(args, "task_id").unwrap_or_default();
            format!("update_task {}", truncate(id, 12))
        }
        "spawn_worker" => {
            let name = optional_string(args, "name").unwrap_or("worker");
            format!("spawn_worker {name}")
        }
        "report" => {
            let text = optional_string(args, "text").unwrap_or_default();
            format!("report: {}", truncate(text, 80))
        }
        "answer_approval" => {
            let decision = optional_string(args, "decision").unwrap_or("approve");
            let id = optional_string(args, "approval_id").unwrap_or_default();
            format!("answer_approval {decision} {}", truncate(id, 12))
        }
        "answer_question" => {
            let id = optional_string(args, "input_id").unwrap_or_default();
            format!("answer_question {}", truncate(id, 12))
        }
        "update_plan" => {
            let steps = args
                .get("plan")
                .and_then(Value::as_array)
                .map(Vec::len)
                .unwrap_or(0);
            format!(
                "update_plan ({steps} step{})",
                if steps == 1 { "" } else { "s" }
            )
        }
        "request_user_input" => {
            let questions = args
                .get("questions")
                .and_then(Value::as_array)
                .map(Vec::len)
                .unwrap_or(0);
            let first = args
                .get("questions")
                .and_then(Value::as_array)
                .and_then(|questions| questions.first())
                .and_then(|question| question.get("question"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            format!(
                "request_user_input ({questions} question{}): {}",
                if questions == 1 { "" } else { "s" },
                truncate(first, 100)
            )
        }
        "tool_search" => {
            let query = string_arg(args, "query");
            format!("tool_search: {}", truncate(&query, 100))
        }
        "goals_get_goal" => "goals_get_goal".to_string(),
        "goals_create_goal" => format!(
            "goals_create_goal: {}",
            truncate(&string_arg(args, "objective"), 100)
        ),
        "goals_update_goal" => match optional_string(args, "status") {
            Some(status) if !status.is_empty() => {
                format!("goals_update_goal status={}", truncate(status, 40))
            }
            _ => format!(
                "goals_update_goal: {}",
                truncate(optional_string(args, "objective").unwrap_or_default(), 100)
            ),
        },
        "curr_time" => "curr_time".to_string(),
        "sleep" => format!(
            "sleep {}ms",
            args.get("duration_ms")
                .and_then(Value::as_i64)
                .unwrap_or_default()
        ),
        "wait_for_environment" => format!(
            "wait_for_environment {}",
            truncate(
                optional_string(args, "environment_id").unwrap_or_default(),
                40
            )
        ),
        other if other.starts_with(eix_core::PLUGIN_TOOL_PREFIX) => {
            // Plugin arguments are opaque to the host, so show a bounded JSON
            // preview in the approval card instead of only the tool name.
            let args = serde_json::to_string(args).unwrap_or_default();
            format!("{other} {}", truncate(&args, 200))
        }
        other => other.to_string(),
    }
}

/// Parse and validate a `request_user_input` call. Questions are ordered as
/// the model sent them; options are ordered best-first.
pub fn request_user_input_args(args: &Value) -> Result<Vec<eix_core::InputQuestion>> {
    use eix_core::{InputOption, InputQuestion};

    let raw = args
        .get("questions")
        .and_then(Value::as_array)
        .context("request_user_input needs a questions array")?;
    if !(1..=3).contains(&raw.len()) {
        bail!("request_user_input needs 1-3 questions");
    }
    let mut questions = Vec::with_capacity(raw.len());
    let mut seen = std::collections::HashSet::new();
    for (index, value) in raw.iter().enumerate() {
        let id = value
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .with_context(|| format!("questions[{index}].id must be non-empty"))?;
        if !seen.insert(id.to_string()) {
            bail!("questions[{index}].id {id:?} is duplicated");
        }
        let header = value
            .get("header")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|header| !header.is_empty())
            .with_context(|| format!("questions[{index}].header must be non-empty"))?;
        let question = value
            .get("question")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|question| !question.is_empty())
            .with_context(|| format!("questions[{index}].question must be non-empty"))?;
        let raw_options = value
            .get("options")
            .and_then(Value::as_array)
            .with_context(|| format!("questions[{index}].options must be an array"))?;
        if !(2..=3).contains(&raw_options.len()) {
            bail!("questions[{index}].options needs 2-3 choices");
        }
        let mut options = Vec::with_capacity(raw_options.len());
        for option in raw_options {
            let label = option
                .get("label")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|label| !label.is_empty())
                .with_context(|| format!("questions[{index}].options need a label"))?;
            let description = option
                .get("description")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|description| !description.is_empty())
                .map(str::to_string);
            options.push(InputOption {
                label: label.to_string(),
                description,
            });
        }
        questions.push(InputQuestion {
            id: id.to_string(),
            header: header.to_string(),
            question: question.to_string(),
            options,
        });
    }
    Ok(questions)
}

/// A proposed single-file write, kept in memory between showing the diff and
/// user's decision. It carries the original contents (for the stale-write
/// check and for unselected hunks) and the hunk boundaries.
#[derive(Debug, Clone)]
pub struct WritePlan {
    path: PathBuf,
    label: String,
    old: String,
    new: String,
    hunks: Vec<Hunk>,
    diff: String,
    /// True when `new` already came back from the configured formatter.
    /// Applying the plan then skips a second formatter pass so a
    /// non-idempotent command cannot mutate the approved content again.
    formatted: bool,
}

#[derive(Debug, Clone)]
struct Hunk {
    old: Range<usize>,
    new: Range<usize>,
    info: HunkInfo,
}

impl WritePlan {
    pub fn diff(&self) -> &str {
        &self.diff
    }

    /// Absolute path of the file this plan will write.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Workspace-relative label shown in the UI.
    pub fn label(&self) -> &str {
        &self.label
    }

    /// Contents the plan was based on (staged or on disk).
    pub fn old(&self) -> &str {
        &self.old
    }

    /// Contents the plan will write.
    pub fn new_content(&self) -> &str {
        &self.new
    }

    /// False when applying the plan would rewrite identical bytes.
    pub fn changes(&self) -> bool {
        self.old != self.new
    }

    /// Whether `new_content` has already been formatted for this preview.
    pub fn formatted(&self) -> bool {
        self.formatted
    }

    /// Mark an existing plan as preformatted, e.g. when it was rebuilt from a
    /// staged patch whose bytes were formatted before review.
    pub fn mark_formatted(mut self) -> Self {
        self.formatted = true;
        self
    }

    pub fn hunk_infos(&self) -> Vec<HunkInfo> {
        self.hunks.iter().map(|hunk| hunk.info.clone()).collect()
    }

    /// Refuse to write when the file changed after the diff was generated.
    pub async fn verify_unchanged(&self) -> Result<()> {
        let current = tokio::fs::read(&self.path).await.unwrap_or_default();
        if current != self.old.as_bytes() {
            bail!(
                "{} changed after the diff was shown; review and approve again",
                self.label
            );
        }
        Ok(())
    }

    /// The result of applying `selected` hunks to the original contents.
    /// `None` or an empty selection means the whole change.
    pub fn apply(&self, selected: Option<&[usize]>) -> String {
        let Some(selected) = selected.filter(|selected| !selected.is_empty()) else {
            return self.new.clone();
        };
        if self.hunks.is_empty() {
            return self.new.clone();
        }
        let old = split_lines(&self.old);
        let new = split_lines(&self.new);
        let mut out = String::with_capacity(self.new.len());
        let mut cursor = 0;
        for (index, hunk) in self.hunks.iter().enumerate() {
            for line in &old[cursor..hunk.old.start] {
                out.push_str(line);
            }
            let lines = if selected.contains(&index) {
                &new[hunk.new.clone()]
            } else {
                &old[hunk.old.clone()]
            };
            for line in lines {
                out.push_str(line);
            }
            cursor = hunk.old.end;
        }
        for line in &old[cursor..] {
            out.push_str(line);
        }
        out
    }

    async fn write(&self, selected: Option<&[usize]>) -> Result<String> {
        let content = self.apply(selected);
        if let Some(parent) = self.path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .with_context(|| format!("cannot create {}", display(parent, &self.path)))?;
        }
        crate::fsutil::write_atomic_async(&self.path, content.as_bytes())
            .await
            .with_context(|| format!("cannot write {}", self.label))?;
        Ok(format!("wrote {} bytes to {}", content.len(), self.label))
    }
}

/// Assemble the diff and hunk preview from already-known contents.
pub fn build_plan(
    path: PathBuf,
    label: String,
    old: String,
    new: String,
    config: &Config,
) -> WritePlan {
    let mut hunks = Vec::new();
    let diff = if old.len() > 2_000_000 || new.len() > 2_000_000 {
        format!("{label}: diff omitted (file larger than 2 MB)\n")
    } else {
        let text_diff = TextDiff::from_lines(old.as_str(), &new);
        for (index, ops) in text_diff.grouped_ops(3).iter().enumerate() {
            let old_start = ops.first().map(|op| op.old_range().start).unwrap_or(0);
            let old_end = ops.last().map(|op| op.old_range().end).unwrap_or(old_start);
            let new_start = ops.first().map(|op| op.new_range().start).unwrap_or(0);
            let new_end = ops.last().map(|op| op.new_range().end).unwrap_or(new_start);
            let header = format!(
                "@@ -{},{} +{},{} @@",
                old_start + 1,
                old_end - old_start,
                new_start + 1,
                new_end - new_start
            );
            let mut lines = vec![header.clone()];
            for op in ops {
                for change in text_diff.iter_changes(op) {
                    let sign = match change.tag() {
                        ChangeTag::Delete => '-',
                        ChangeTag::Insert => '+',
                        ChangeTag::Equal => ' ',
                    };
                    let value = change.value();
                    let value = value.strip_suffix('\n').unwrap_or(value);
                    let value = value.strip_suffix('\r').unwrap_or(value);
                    lines.push(format!("{sign}{value}"));
                }
            }
            hunks.push(Hunk {
                old: old_start..old_end,
                new: new_start..new_end,
                info: HunkInfo {
                    index,
                    header,
                    lines,
                    path: None,
                },
            });
        }
        unified_diff(&label, &old, &new)
    };

    WritePlan {
        path,
        label,
        old,
        new,
        hunks,
        diff: cap_output(diff, config.tools.max_output_bytes),
        formatted: false,
    }
}

/// Rebuild a direct-write plan from the file as it exists now. Post-write
/// formatters may have changed the bytes, and the review diff should show what
/// actually landed on disk while still diffing against the pre-write base.
pub async fn refresh_plan(plan: &WritePlan, config: &Config) -> WritePlan {
    let new = match tokio::fs::read(&plan.path).await {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(_) => plan.new.clone(),
    };
    build_plan(
        plan.path.clone(),
        plan.label.clone(),
        plan.old.clone(),
        new,
        config,
    )
}

/// Run the configured formatter over proposed bytes before the user sees the
/// approval diff. The formatted result becomes the staged content too, so the
/// preview and the bytes eventually written agree, and `apply_plan` can skip a
/// second formatter pass.
pub async fn format_plan(plan: WritePlan, cwd: &Path, config: &Config) -> WritePlan {
    let Some(formatted) = format_content(config, cwd, plan.path(), plan.new_content()).await else {
        return plan;
    };
    if formatted == plan.new_content() {
        return plan.mark_formatted();
    }
    build_plan(
        plan.path.clone(),
        plan.label.clone(),
        plan.old.clone(),
        formatted,
        config,
    )
    .mark_formatted()
}

/// Rebuild a multi-file patch diff after the writes and formatters finished.
pub async fn refresh_patch_diff(ops: &[PatchOp], config: &Config) -> String {
    let mut diff = String::new();
    for op in ops {
        let new = if op.delete {
            String::new()
        } else {
            match tokio::fs::read(&op.path).await {
                Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
                Err(_) => op.new.clone(),
            }
        };
        let plan = build_plan(
            op.path.clone(),
            op.label.clone(),
            op.old.clone(),
            new,
            config,
        );
        if !diff.is_empty() && !diff.ends_with('\n') {
            diff.push('\n');
        }
        diff.push_str(plan.diff());
    }
    diff
}

/// Write the approved whole change or the selected hunks, then run the same
/// post-write formatter as direct tool execution.
pub async fn apply_plan(
    plan: &WritePlan,
    selected: Option<&[usize]>,
    cwd: &Path,
    config: &Config,
) -> ToolOutcome {
    let started = Instant::now();
    match plan.write(selected).await {
        Ok(mut output) => {
            // A reviewed plan already carries formatted bytes. Running the
            // formatter again would let a non-idempotent command change the
            // exact content the user approved.
            if !plan.formatted() {
                if let Some(note) = format_file(config, cwd, plan.path()).await {
                    output.push_str(&note);
                }
            }
            ToolOutcome {
                ok: true,
                output,
                duration_ms: elapsed_ms(started),
            }
        }
        Err(err) => ToolOutcome {
            ok: false,
            output: format!("{err:#}"),
            duration_ms: elapsed_ms(started),
        },
    }
}

/// Split text the same way `similar` does for `from_lines`: keep the line
/// endings, and treat `\n`, `\r\n`, and a lone `\r` as separators.
fn split_lines(text: &str) -> Vec<&str> {
    let bytes = text.as_bytes();
    let mut lines = Vec::new();
    let mut start = 0;
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'\r' if bytes.get(index + 1) == Some(&b'\n') => {
                index += 2;
                lines.push(&text[start..index]);
                start = index;
            }
            b'\r' | b'\n' => {
                index += 1;
                lines.push(&text[start..index]);
                start = index;
            }
            _ => index += 1,
        }
    }
    if start < text.len() {
        lines.push(&text[start..]);
    }
    lines
}

fn unified_diff(path: &str, old: &str, new: &str) -> String {
    let mut out = TextDiff::from_lines(old, new)
        .unified_diff()
        .context_radius(3)
        .header(&format!("a/{path}"), &format!("b/{path}"))
        .to_string();
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out
}

pub async fn execute(tool: &str, args: &Value, cwd: &Path, config: &Config) -> ToolOutcome {
    execute_with_cancel(tool, args, cwd, config, None).await
}

/// Like [`execute`], but long-running commands observe the turn's cancellation
/// flag and are killed instead of blocking until `command_timeout_secs`.
pub async fn execute_with_cancel(
    tool: &str,
    args: &Value,
    cwd: &Path,
    config: &Config,
    cancel: Option<&crate::cancel::Cancel>,
) -> ToolOutcome {
    execute_in(tool, args, cwd, config, cancel, None, false).await
}

/// Execute a tool with an explicit sandbox workspace root. Worktree sessions
/// pass the worktree root so a cwd inside `go/` can still see `.git`.
pub async fn execute_in(
    tool: &str,
    args: &Value,
    cwd: &Path,
    config: &Config,
    cancel: Option<&crate::cancel::Cancel>,
    sandbox_root: Option<&Path>,
    full_access: bool,
) -> ToolOutcome {
    let started = Instant::now();
    // Full is the user's blanket opt-in to any directory. The risk layer still
    // denies secret paths and catastrophic commands, so widening resolution
    // here cannot reach anything the permission gate refused.
    let widened;
    let config = if full_access {
        widened = with_full_path_access(config);
        &widened
    } else {
        config
    };
    let result = match tool {
        "use_skill" => use_skill(args, cwd, config),
        "web_fetch" => webfetch(args).await,
        "web_search" => websearch(args).await,
        "update_plan" | "request_user_input" | "tool_search" | "goals_get_goal"
        | "goals_create_goal" | "goals_update_goal" => {
            Err(anyhow::anyhow!("{tool} is handled by the daemon"))
        }
        "apply_patch" => patch(args, cwd, config).await,
        // The daemon routes model `exec_command` calls through the process
        // registry. This synchronous path serves `shell.run` and other host
        // callers that want a bounded command.
        "exec_command" => exec_command(args, cwd, config, cancel, sandbox_root).await,
        "write_stdin" | "view_image" => Err(anyhow::anyhow!("{tool} is handled by the daemon")),
        "mcp_list_resources" | "mcp_read_resource" | "mcp_prompt" => {
            Err(anyhow::anyhow!("{tool} is handled by the daemon"))
        }
        other => Err(anyhow::anyhow!("unknown tool {other:?}")),
    };
    match result {
        Ok(output) => ToolOutcome {
            ok: true,
            output,
            duration_ms: elapsed_ms(started),
        },
        Err(err) => ToolOutcome {
            ok: false,
            output: format!("{err:#}"),
            duration_ms: elapsed_ms(started),
        },
    }
}

const DEFAULT_FORMATTER_TIMEOUT_SECS: u64 = 30;

#[derive(Debug, Clone, Copy)]
struct BuiltinFormatter {
    command: &'static str,
    extensions: &'static [&'static str],
}

/// Built-in formatters, tried in order after explicit config entries. A
/// missing executable is skipped silently, so this table can name popular
/// formatters without turning every write into a "command not found" note.
///
/// Commands must append the file path (`$1`) and format in place. TypeScript
/// is handled by Prettier/Biome/Deno rather than a separate `tsc` pass.
const BUILTIN_FORMATTERS: &[BuiltinFormatter] = &[
    BuiltinFormatter {
        command: "rustfmt --edition 2021",
        extensions: &["rs"],
    },
    BuiltinFormatter {
        command: "gofmt -w",
        extensions: &["go"],
    },
    BuiltinFormatter {
        command: "ruff format",
        extensions: &["py", "pyi"],
    },
    BuiltinFormatter {
        command: "black --quiet",
        extensions: &["py", "pyi"],
    },
    BuiltinFormatter {
        command: "prettier --write",
        extensions: &[
            "js", "jsx", "mjs", "cjs", "ts", "tsx", "mts", "cts", "json", "jsonc", "json5", "yaml",
            "yml", "md", "mdx", "html", "htm", "css", "scss", "less", "graphql", "gql", "vue",
        ],
    },
    BuiltinFormatter {
        command: "biome format --write",
        extensions: &[
            "js", "jsx", "mjs", "cjs", "ts", "tsx", "mts", "cts", "json", "jsonc",
        ],
    },
    BuiltinFormatter {
        command: "deno fmt",
        extensions: &[
            "js", "jsx", "mjs", "cjs", "ts", "tsx", "mts", "cts", "json", "jsonc", "md", "yaml",
            "yml", "html", "css",
        ],
    },
    BuiltinFormatter {
        command: "yamlfix",
        extensions: &["yaml", "yml"],
    },
    BuiltinFormatter {
        command: "taplo fmt",
        extensions: &["toml"],
    },
    BuiltinFormatter {
        command: "shfmt -w",
        extensions: &["sh", "bash", "zsh", "ksh"],
    },
    BuiltinFormatter {
        command: "stylua",
        extensions: &["lua"],
    },
    BuiltinFormatter {
        command: "google-java-format -i",
        extensions: &["java"],
    },
    BuiltinFormatter {
        command: "buf format -w",
        extensions: &["proto"],
    },
    BuiltinFormatter {
        command: "clang-format -i",
        extensions: &[
            "c", "h", "cc", "cpp", "cxx", "hpp", "hxx", "hh", "mm", "java", "cs", "proto", "cu",
            "cuh",
        ],
    },
    BuiltinFormatter {
        command: "sqlfluff format --dialect ansi",
        extensions: &["sql"],
    },
    BuiltinFormatter {
        command: "pg_format -i",
        extensions: &["sql"],
    },
    BuiltinFormatter {
        command: "hclfmt -w",
        extensions: &["tf", "tfvars", "hcl"],
    },
    BuiltinFormatter {
        command: "alejandra",
        extensions: &["nix"],
    },
    BuiltinFormatter {
        command: "nixfmt",
        extensions: &["nix"],
    },
    BuiltinFormatter {
        command: "nixpkgs-fmt",
        extensions: &["nix"],
    },
    BuiltinFormatter {
        command: "ktlint -F",
        extensions: &["kt", "kts"],
    },
    BuiltinFormatter {
        command: "ktfmt",
        extensions: &["kt", "kts"],
    },
    BuiltinFormatter {
        command: "swiftformat",
        extensions: &["swift"],
    },
    BuiltinFormatter {
        command: "swift-format format --in-place",
        extensions: &["swift"],
    },
    BuiltinFormatter {
        command: "dart format",
        extensions: &["dart"],
    },
    BuiltinFormatter {
        command: "mix format",
        extensions: &["ex", "exs"],
    },
    BuiltinFormatter {
        command: "ormolu --mode inplace",
        extensions: &["hs", "lhs"],
    },
    BuiltinFormatter {
        command: "fourmolu -i",
        extensions: &["hs", "lhs"],
    },
    BuiltinFormatter {
        command: "stylish-haskell -i",
        extensions: &["hs", "lhs"],
    },
    BuiltinFormatter {
        command: "ocamlformat -i",
        extensions: &["ml", "mli"],
    },
    BuiltinFormatter {
        command: "scalafmt -i",
        extensions: &["scala", "sc"],
    },
    BuiltinFormatter {
        command: "rubocop -a",
        extensions: &["rb"],
    },
    BuiltinFormatter {
        command: "standardrb --fix",
        extensions: &["rb"],
    },
    BuiltinFormatter {
        command: "phpcbf",
        extensions: &["php"],
    },
    BuiltinFormatter {
        command: "php-cs-fixer fix",
        extensions: &["php"],
    },
    BuiltinFormatter {
        command: "Rscript -e 'styler::style_file(commandArgs(TRUE)[1])'",
        extensions: &["r"],
    },
    BuiltinFormatter {
        command: "zig fmt",
        extensions: &["zig"],
    },
    BuiltinFormatter {
        command: "nimpretty",
        extensions: &["nim"],
    },
    BuiltinFormatter {
        command: "v fmt -w",
        extensions: &["v"],
    },
    BuiltinFormatter {
        command: "crystal tool format",
        extensions: &["cr"],
    },
    BuiltinFormatter {
        command: "fantomas",
        extensions: &["fs", "fsx", "fsi"],
    },
    BuiltinFormatter {
        command: "gleam format",
        extensions: &["gleam"],
    },
    BuiltinFormatter {
        command: "elm-format --yes",
        extensions: &["elm"],
    },
    BuiltinFormatter {
        command: "cljfmt fix",
        extensions: &["clj", "cljs", "cljc", "edn"],
    },
    BuiltinFormatter {
        command: "forge fmt",
        extensions: &["sol"],
    },
    BuiltinFormatter {
        command: "cairo-format -i",
        extensions: &["cairo"],
    },
    BuiltinFormatter {
        command: "gdformat",
        extensions: &["gd"],
    },
    BuiltinFormatter {
        command: "jsonnetfmt -i",
        extensions: &["jsonnet", "libsonnet"],
    },
    BuiltinFormatter {
        command: "cmake-format -i",
        extensions: &["cmake"],
    },
];

fn builtin_formatters_for(path: &Path) -> impl Iterator<Item = &'static BuiltinFormatter> {
    let extension = path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(str::to_ascii_lowercase);
    BUILTIN_FORMATTERS.iter().filter(move |formatter| {
        extension.as_deref().is_some_and(|extension| {
            formatter
                .extensions
                .iter()
                .any(|candidate| candidate.eq_ignore_ascii_case(extension))
        })
    })
}

fn builtin_formatter_for(path: &Path) -> Option<&'static BuiltinFormatter> {
    builtin_formatters_for(path).find(|formatter| command_available(formatter.command))
}

/// Check the executable without spawning a shell. Built-in commands are
/// skipped when their program is not on `PATH`.
fn command_available(command: &str) -> bool {
    let Some(program) = command.split_whitespace().next() else {
        return false;
    };
    let program = program.trim_matches(|ch| ch == '\'' || ch == '"');
    if program.is_empty() {
        return false;
    }
    if program.contains('/') || program.contains(std::path::MAIN_SEPARATOR) {
        return Path::new(program).is_file();
    }
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path).any(|dir| {
        dir.join(program).is_file()
            || (cfg!(windows) && dir.join(format!("{program}.exe")).is_file())
    })
}

/// Resolve the formatter command and timeout for one path.
fn formatter_for(path: &Path, config: &Config) -> Option<(String, u64)> {
    match config.formatter.entry_for(path) {
        Some(formatter) => {
            let command = formatter.command.as_deref()?.trim();
            if command.is_empty() {
                return None;
            }
            // Config entries normally win. If their executable is missing,
            // fall through to the built-in candidates instead of failing every
            // write; this is what lets a stale `ruff` entry use `black`, etc.
            if config.formatter_defaults && !command_available(command) {
                builtin_formatter_for(path)
                    .map(|builtin| (builtin.command.to_string(), DEFAULT_FORMATTER_TIMEOUT_SECS))
            } else {
                Some((command.to_string(), formatter.timeout_secs))
            }
        }
        None if config.formatter_defaults => {
            let formatter = builtin_formatter_for(path)?;
            Some((
                formatter.command.to_string(),
                DEFAULT_FORMATTER_TIMEOUT_SECS,
            ))
        }
        None => None,
    }
}

/// The formatter runs through a POSIX shell, which does not understand a
/// Windows verbatim `\\?\` path or its backslashes.
fn formatter_path(path: &Path) -> String {
    let text = path.to_string_lossy().into_owned();
    if cfg!(windows) {
        let plain = text.strip_prefix(r"\\?\").unwrap_or(&text).to_string();
        plain.replace('\\', "/")
    } else {
        text
    }
}

async fn run_formatter(
    command: &str,
    timeout_secs: u64,
    cwd: &Path,
    path: &Path,
) -> std::result::Result<(), String> {
    let mut process = tokio::process::Command::new("sh");
    process
        .arg("-c")
        .arg(format!("{command} \"$1\""))
        .arg("sh")
        .arg(formatter_path(path))
        .current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    match tokio::time::timeout(Duration::from_secs(timeout_secs), process.output()).await {
        Err(_) => Err(format!("timed out after {timeout_secs}s")),
        Ok(Err(err)) => Err(format!("failed: {err}")),
        Ok(Ok(output)) if !output.status.success() => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let stderr = stderr.trim();
            Err(if stderr.is_empty() {
                format!("exited with {}", output.status)
            } else {
                format!("failed: {}", cap_output(stderr.to_string(), 2000))
            })
        }
        Ok(Ok(_)) => Ok(()),
    }
}

/// Run the configured formatter, or the first available built-in formatter
/// for the file's extension, on a file that was just written. Returns an
/// optional note for the tool output; failures never undo the write.
pub async fn format_file(config: &Config, cwd: &Path, path: &Path) -> Option<String> {
    let (command, timeout_secs) = formatter_for(path, config)?;
    run_formatter(&command, timeout_secs, cwd, path)
        .await
        .err()
        .map(|err| format!("\n[formatter {err}]"))
}

/// Format proposed bytes without touching the real target. The temporary file
/// lives beside the target (or in `cwd` when the parent does not exist yet) so
/// project-local formatter configuration still applies. Returns the formatted
/// text on success, including when the formatter made no changes.
pub async fn format_content(
    config: &Config,
    cwd: &Path,
    path: &Path,
    content: &str,
) -> Option<String> {
    if content.len() > 2_000_000 {
        return None;
    }
    let (command, timeout_secs) = formatter_for(path, config)?;
    let extension = path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or_default();
    let directory = path
        .parent()
        .filter(|parent| parent.is_dir())
        .unwrap_or(cwd);
    let name = if extension.is_empty() {
        format!(".eix-preview-{}", uuid::Uuid::new_v4())
    } else {
        format!(".eix-preview-{}.{}", uuid::Uuid::new_v4(), extension)
    };
    let temp = directory.join(name);
    if tokio::fs::write(&temp, content.as_bytes()).await.is_err() {
        return None;
    }
    let result = run_formatter(&command, timeout_secs, cwd, &temp).await;
    let formatted = match result {
        Ok(()) => tokio::fs::read(&temp)
            .await
            .ok()
            .and_then(|bytes| String::from_utf8(bytes).ok()),
        Err(_) => None,
    };
    let _ = tokio::fs::remove_file(&temp).await;
    formatted
}

/// Minimal HTML -> text conversion for `webfetch` / `websearch`.
fn html_to_text(html: &str) -> String {
    static SCRIPTS: OnceLock<Regex> = OnceLock::new();
    static TAGS: OnceLock<Regex> = OnceLock::new();
    let scripts = SCRIPTS.get_or_init(|| {
        Regex::new(r"(?is)<(script|style)[^>]*>.*?</(script|style)>").expect("static regex")
    });
    let without_scripts = scripts.replace_all(html, " ");
    let tags = TAGS.get_or_init(|| Regex::new(r"(?s)<[^>]+>").expect("static regex"));
    let text = tags.replace_all(&without_scripts, " ");
    let text = text
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&nbsp;", " ");
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let hex = &input[index + 1..index + 3];
            if let Ok(byte) = u8::from_str_radix(hex, 16) {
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

fn web_client() -> Result<reqwest::Client> {
    // The client pools connections and owns a TLS backend; rebuilding it for
    // every fetch paid setup cost and prevented keep-alive between calls.
    static CLIENT: OnceLock<Result<reqwest::Client, String>> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .timeout(Duration::from_secs(20))
                .user_agent(concat!("eix/", env!("CARGO_PKG_VERSION")))
                .build()
                .map_err(|err| format!("cannot build HTTP client: {err}"))
        })
        .clone()
        .map_err(|err| anyhow!(err))
}

async fn webfetch(args: &Value) -> Result<String> {
    let url = required_string(args, "url")?;
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        bail!("url must start with http:// or https://");
    }
    let response = web_client()?
        .get(url)
        .send()
        .await
        .with_context(|| format!("cannot fetch {url}"))?;
    let status = response.status();
    if !status.is_success() {
        bail!("{url} returned HTTP {status}");
    }
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let body = response
        .text()
        .await
        .with_context(|| format!("cannot read {url}"))?;
    let text = if content_type.contains("html") {
        html_to_text(&body)
    } else {
        body
    };
    Ok(cap_output(text, 100_000))
}

async fn websearch(args: &Value) -> Result<String> {
    let query = required_string(args, "query")?;
    let max = args
        .get("max_results")
        .and_then(Value::as_u64)
        .unwrap_or(5)
        .clamp(1, 10) as usize;
    let url = format!(
        "https://html.duckduckgo.com/html/?q={}",
        percent_encode(query)
    );
    let response = web_client()?
        .get(&url)
        .send()
        .await
        .context("websearch request failed")?;
    if !response.status().is_success() {
        bail!("websearch returned HTTP {}", response.status());
    }
    let body = response
        .text()
        .await
        .context("cannot read websearch results")?;
    static LINK: OnceLock<Regex> = OnceLock::new();
    let link = LINK.get_or_init(|| {
        Regex::new(r#"(?is)<a[^>]*class="[^"]*result__a[^"]*"[^>]*href="([^"]+)"[^>]*>(.*?)</a>"#)
            .expect("static regex")
    });
    let mut out = String::new();
    let mut count = 0;
    for capture in link.captures_iter(&body) {
        let mut href = capture[1].to_string();
        if let Some(index) = href.find("uddg=") {
            let encoded = href[index + 5..].split('&').next().unwrap_or_default();
            href = percent_decode(encoded);
        }
        if href.starts_with("//") {
            href.insert_str(0, "https:");
        }
        let title = html_to_text(&capture[2]);
        if title.is_empty() || href.is_empty() {
            continue;
        }
        count += 1;
        out.push_str(&format!("{count}. {title}\n   {href}\n"));
        if count >= max {
            break;
        }
    }
    if out.is_empty() {
        bail!("websearch returned no results for {query:?}");
    }
    Ok(cap_output(out, 20_000))
}

fn use_skill(args: &Value, cwd: &Path, config: &Config) -> Result<String> {
    let name = required_string(args, "name")?;
    let arguments = args
        .get("arguments")
        .and_then(Value::as_str)
        .unwrap_or_default();
    match eix_core::find_skill(cwd, name, &config.compations) {
        Some(skill) => {
            let body = eix_core::expand_command(&skill.body, arguments);
            let restriction = if skill.allowed_tools.is_empty() {
                String::new()
            } else {
                format!(
                    "\nAllowed tools for the rest of this turn: {}\n",
                    skill.allowed_tools.join(", ")
                )
            };
            Ok(format!("# skill: {}\n{restriction}\n{body}", skill.name))
        }
        None => {
            let names: Vec<String> = eix_core::load_skills(cwd, &config.compations)
                .into_iter()
                .map(|skill| skill.name)
                .collect();
            if names.is_empty() {
                bail!("unknown skill {name:?}; no skills are installed")
            }
            bail!("unknown skill {name:?}; available: {}", names.join(", "))
        }
    }
}

/// One file operation parsed from an `apply_patch` call.
#[derive(Debug, Clone)]
pub struct PatchOp {
    pub path: PathBuf,
    pub label: String,
    pub old: String,
    pub new: String,
    pub delete: bool,
    /// `*** Move to:` destination for an update hunk.
    pub move_to: Option<PathBuf>,
    pub move_label: Option<String>,
}

#[derive(Debug)]
struct PatchChunk {
    context: Option<String>,
    old: Vec<String>,
    new: Vec<String>,
    end_of_file: bool,
}

fn is_hunk_header(line: &str) -> bool {
    line.starts_with("*** Add File:")
        || line.starts_with("*** Delete File:")
        || line.starts_with("*** Update File:")
}

/// Read a hunk path, accepting both `*** Update File: path` and the
/// `*** Update File:path` form some models emit.
fn hunk_path<'a>(line: &'a str, prefix: &str) -> Option<&'a str> {
    let raw = line.strip_prefix(prefix)?.trim();
    (!raw.is_empty()).then_some(raw)
}

fn patch_targets_path(op: &PatchOp, path: &Path) -> bool {
    op.path == path || op.move_to.as_deref() == Some(path)
}

/// Parse and validate an apply_patch document against the current workspace.
/// The grammar follows Codex: `*** Begin Patch`, Add/Update/Delete hunks,
/// optional `*** Move to:` and `*** End of File`, then `*** End Patch`.
pub async fn patch_ops(patch_text: &str, cwd: &Path, config: &Config) -> Result<Vec<PatchOp>> {
    let patch_text = strip_heredoc(patch_text);
    let all: Vec<&str> = patch_text.trim().lines().collect();
    let first = all.first().map(|line| line.trim()).unwrap_or_default();
    let last = all.last().map(|line| line.trim()).unwrap_or_default();
    if first != "*** Begin Patch" {
        bail!("the first line of the patch must be '*** Begin Patch'");
    }
    if last != "*** End Patch" {
        bail!("the last line of the patch must be '*** End Patch'");
    }
    let lines = &all[1..all.len() - 1];
    let mut index = 0;
    let mut ops = Vec::new();
    // Every hunk is resolved before anything is written, so a patch that some
    // file cannot take must report each such file at once instead of one per
    // retry. Parsing continues past a bad hunk to collect the rest.
    let mut failures: Vec<String> = Vec::new();
    while index < lines.len() {
        let line = lines[index];
        if line.trim().is_empty() {
            index += 1;
            continue;
        }
        if let Some(raw) = hunk_path(line, "*** Add File:") {
            let path = resolve_path_in(cwd, raw, config)?;
            if ops.iter().any(|op| patch_targets_path(op, &path)) {
                bail!("multiple operations target {}", display(&path, cwd));
            }
            index += 1;
            let mut body = String::new();
            while index < lines.len() && !is_hunk_header(lines[index]) {
                let Some(content) = lines[index].strip_prefix('+') else {
                    bail!(
                        "invalid Add File line {}: every line must start with '+'",
                        index + 2
                    );
                };
                body.push_str(content);
                body.push('\n');
                index += 1;
            }
            if body.is_empty() {
                bail!("Add File {} has no lines", display(&path, cwd));
            }
            let old = match tokio::fs::read(&path).await {
                Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
                Err(err) => {
                    return Err(err).with_context(|| format!("cannot read {}", display(&path, cwd)))
                }
            };
            ops.push(PatchOp {
                label: display(&path, cwd),
                path,
                old,
                new: body,
                delete: false,
                move_to: None,
                move_label: None,
            });
            continue;
        }
        if let Some(raw) = hunk_path(line, "*** Delete File:") {
            let path = resolve_path_in(cwd, raw, config)?;
            if ops.iter().any(|op| patch_targets_path(op, &path)) {
                bail!("multiple operations target {}", display(&path, cwd));
            }
            let old = tokio::fs::read(&path)
                .await
                .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
                .with_context(|| format!("Failed to read {}", display(&path, cwd)))?;
            ops.push(PatchOp {
                label: display(&path, cwd),
                path,
                old,
                new: String::new(),
                delete: true,
                move_to: None,
                move_label: None,
            });
            index += 1;
            continue;
        }
        if let Some(raw) = hunk_path(line, "*** Update File:") {
            let path = resolve_path_in(cwd, raw, config)?;
            index += 1;
            let mut move_to = None;
            if index < lines.len() {
                if let Some(raw) = hunk_path(lines[index], "*** Move to:") {
                    let dest = resolve_path_in(cwd, raw, config)?;
                    if dest == path || ops.iter().any(|op| patch_targets_path(op, &dest)) {
                        bail!("multiple operations target {}", display(&dest, cwd));
                    }
                    move_to = Some(dest);
                    index += 1;
                }
            }
            let mut chunks = Vec::new();
            let mut chunk: Option<PatchChunk> = None;
            while index < lines.len() && !is_hunk_header(lines[index]) {
                let hline = lines[index];
                if hline == "@@" || hline.starts_with("@@ ") {
                    if let Some(finished) = chunk.take() {
                        if !finished.old.is_empty() || !finished.new.is_empty() {
                            chunks.push(finished);
                        }
                    }
                    chunk = Some(PatchChunk {
                        context: hline
                            .strip_prefix("@@ ")
                            .map(str::trim)
                            .filter(|context| !context.is_empty())
                            .map(str::to_string),
                        old: Vec::new(),
                        new: Vec::new(),
                        end_of_file: false,
                    });
                    index += 1;
                    continue;
                }
                if hline.trim() == "*** End of File" {
                    let Some(current) = chunk.as_mut() else {
                        bail!("Update hunk does not contain any lines");
                    };
                    if current.old.is_empty() && current.new.is_empty() {
                        bail!("Update hunk does not contain any lines");
                    }
                    current.end_of_file = true;
                    index += 1;
                    continue;
                }
                if chunk.as_ref().is_some_and(|chunk| chunk.end_of_file) {
                    if hline.trim().is_empty() {
                        index += 1;
                        continue;
                    }
                    bail!("expected update hunk to start with a @@ context marker, got: {hline:?}");
                }
                let current = chunk.get_or_insert_with(|| PatchChunk {
                    context: None,
                    old: Vec::new(),
                    new: Vec::new(),
                    end_of_file: false,
                });
                match hline.chars().next() {
                    Some(' ') => {
                        let rest = &hline[1..];
                        current.old.push(rest.to_string());
                        current.new.push(rest.to_string());
                    }
                    Some('-') => current.old.push(hline[1..].to_string()),
                    Some('+') => current.new.push(hline[1..].to_string()),
                    None => {
                        current.old.push(String::new());
                        current.new.push(String::new());
                    }
                    _ => bail!(
                        "unexpected line in update hunk: {hline:?}; every line should start with ' ', '+' or '-'"
                    ),
                }
                index += 1;
            }
            if let Some(finished) = chunk.take() {
                if !finished.old.is_empty() || !finished.new.is_empty() {
                    chunks.push(finished);
                }
            }
            if chunks.is_empty() {
                bail!(
                    "Update file hunk for path '{}' is empty",
                    display(&path, cwd)
                );
            }
            let label = display(&path, cwd);
            if ops
                .iter()
                .any(|op| op.path != path && op.move_to.as_deref() == Some(path.as_path()))
            {
                bail!("multiple operations target {label}");
            }
            if let Some(existing) = ops.iter_mut().find(|op| op.path == path) {
                // Models often split one file into several `*** Update File:`
                // sections. Apply them in order to the already-updated body
                // instead of rejecting the whole patch.
                if existing.delete || existing.move_to.is_some() || move_to.is_some() {
                    bail!("multiple operations target {label}");
                }
                match apply_chunks(&existing.new, &chunks, &label) {
                    Ok(new) => existing.new = new,
                    Err(failure) => failures.push(failure),
                }
            } else {
                let old = tokio::fs::read(&path)
                    .await
                    .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
                    .with_context(|| format!("Failed to read {label}"))?;
                let new = match apply_chunks(&old, &chunks, &label) {
                    Ok(new) => new,
                    Err(failure) => {
                        failures.push(failure);
                        continue;
                    }
                };
                let move_label = move_to.as_ref().map(|dest| display(dest, cwd));
                ops.push(PatchOp {
                    label,
                    path,
                    old,
                    new,
                    delete: false,
                    move_to,
                    move_label,
                });
            }
            continue;
        }
        bail!("'{line}' is not a valid hunk header");
    }
    if failures.len() == 1 {
        // One bad hunk keeps the historical single-file message shape.
        bail!("{}", failures.remove(0));
    }
    if !failures.is_empty() {
        bail!(
            "the patch was not applied; {} file(s) have hunks that do not fit:\n{}",
            failures.len(),
            failures.join("\n")
        );
    }
    if ops.is_empty() {
        bail!("patch contains no Add/Update/Delete File sections");
    }
    Ok(ops)
}

/// Resolve every chunk for one file, or report the first that does not.
///
/// Chunks depend on each other (each applies to the body the previous one
/// produced), so a file stops at its first failure. The caller collects these
/// per-file messages across the whole patch, so one document reports every
/// problem at once instead of one per retry.
fn apply_chunks(
    content: &str,
    chunks: &[PatchChunk],
    label: &str,
) -> std::result::Result<String, String> {
    let mut current = content.to_string();
    for (position, chunk) in chunks.iter().enumerate() {
        match apply_patch_chunk(&current, chunk) {
            Ok(next) => current = next,
            Err(err) => {
                let hint = hunk_hint(&current, chunk)
                    .map(|hint| format!("\n{hint}"))
                    .unwrap_or_default();
                return Err(format!(
                    "cannot apply hunk to {label}: hunk {}: {err}{hint}",
                    position + 1
                ));
            }
        }
    }
    Ok(current)
}

/// Point at the closest matching lines when a hunk misses, so the model can
/// correct the patch without re-reading the file.
fn hunk_hint(content: &str, chunk: &PatchChunk) -> Option<String> {
    let needle = chunk.old.first()?.trim();
    if needle.chars().count() < 4 {
        return None;
    }
    let lines: Vec<&str> = content.lines().collect();
    let index = lines
        .iter()
        .position(|line| line.trim() == needle)
        .or_else(|| {
            lines
                .iter()
                .position(|line| line.trim().eq_ignore_ascii_case(needle))
        })
        .or_else(|| {
            lines.iter().position(|line| {
                let candidate = line.trim();
                !candidate.is_empty()
                    && (candidate.starts_with(needle) || needle.starts_with(candidate))
            })
        })?;
    let start = index.saturating_sub(1);
    let end = (index + 2).min(lines.len());
    let snippet = lines[start..end]
        .iter()
        .enumerate()
        .map(|(offset, line)| format!("{:>5}: {line}", start + offset + 1))
        .collect::<Vec<_>>()
        .join("\n");
    Some(format!(
        "hunk did not match; nearest lines:\n{snippet}\nCheck the exact text and indentation before retrying."
    ))
}

/// Accept the heredoc or Markdown code-fence wrapper models often add around
/// a patch, even though the tool argument already is the patch text.
fn strip_heredoc(patch: &str) -> String {
    let trimmed = patch.trim();
    let trimmed = strip_code_fence(trimmed);
    let Some(rest) = trimmed
        .strip_prefix("<<'EOF'")
        .or_else(|| trimmed.strip_prefix("<<\"EOF\""))
        .or_else(|| trimmed.strip_prefix("<<EOF"))
    else {
        return trimmed.to_string();
    };
    let rest = rest.strip_suffix("EOF").unwrap_or(rest);
    strip_code_fence(rest.trim()).to_string()
}

fn strip_code_fence(text: &str) -> &str {
    let Some(rest) = text.strip_prefix("```") else {
        return text;
    };
    // Drop the fence's optional language tag (`diff`, `patch`, ...).
    let Some((_, body)) = rest.split_once('\n') else {
        return text;
    };
    body.trim_end().strip_suffix("```").unwrap_or(body).trim()
}

/// Apply one update chunk, matching Codex's exact -> rstrip -> trim search.
fn apply_patch_chunk(content: &str, chunk: &PatchChunk) -> Result<String> {
    let trailing_newline = content.ends_with('\n');
    let mut lines: Vec<String> = content.lines().map(str::to_string).collect();
    let mut search_start = 0;
    if let Some(context) = &chunk.context {
        let Some(index) = seek_lines(&lines, std::slice::from_ref(context), 0, false) else {
            bail!("failed to find context {context:?}");
        };
        search_start = index + 1;
    }
    if chunk.old.is_empty() {
        lines.extend(chunk.new.iter().cloned());
    } else {
        let starts = seek_lines_all(&lines, &chunk.old, search_start, chunk.end_of_file);
        let start = match starts.as_slice() {
            [] => bail!("hunk context was not found"),
            [only] => *only,
            several => {
                // Two places match equally well, so which one the patch means
                // is a guess. Guessing is how a patch lands in the wrong
                // function; refuse and let the author disambiguate.
                let places: Vec<String> = several
                    .iter()
                    .map(|index| (index + 1).to_string())
                    .collect();
                bail!(
                    "hunk context matches {} places (lines {}); \
                     add more surrounding context, or anchor it with \
                     '*** End of File'",
                    several.len(),
                    places.join(", ")
                );
            }
        };
        lines.splice(start..start + chunk.old.len(), chunk.new.iter().cloned());
    }
    let mut out = lines.join("\n");
    if trailing_newline || chunk.old.is_empty() {
        out.push('\n');
    }
    Ok(out)
}

fn seek_lines(
    lines: &[String],
    pattern: &[String],
    start: usize,
    end_of_file: bool,
) -> Option<usize> {
    seek_lines_all(lines, pattern, start, end_of_file)
        .first()
        .copied()
}

/// Every offset where `pattern` matches under the first tier that matches.
///
/// Tiers are tried in order — exact (minus `\r`), then trailing-whitespace
/// insensitive, then fully trimmed — and only the winning tier's offsets are
/// returned. A caller that finds more than one cannot know which the patch
/// meant, so the hunk must not be applied.
fn seek_lines_all(
    lines: &[String],
    pattern: &[String],
    start: usize,
    end_of_file: bool,
) -> Vec<usize> {
    if pattern.is_empty() {
        return vec![start];
    }
    if pattern.len() > lines.len() {
        return Vec::new();
    }
    let search_start = if end_of_file && lines.len() >= pattern.len() {
        lines.len() - pattern.len()
    } else {
        start
    };
    for mode in 0..3 {
        let mut hits = Vec::new();
        for index in search_start..=lines.len() - pattern.len() {
            let matched = pattern.iter().enumerate().all(|(offset, expected)| {
                let actual = &lines[index + offset];
                match mode {
                    0 => actual.trim_end_matches('\r') == expected.trim_end_matches('\r'),
                    1 => actual.trim_end() == expected.trim_end(),
                    _ => actual.trim() == expected.trim(),
                }
            });
            if matched {
                hits.push(index);
            }
        }
        if !hits.is_empty() {
            return hits;
        }
    }
    Vec::new()
}

/// Format every replacement in a patch before it is shown for approval. The
/// returned operations are also what gets applied, so the preview, the staged
/// bytes, and the final file all describe the same content.
pub async fn format_patch_ops(mut ops: Vec<PatchOp>, cwd: &Path, config: &Config) -> Vec<PatchOp> {
    for op in &mut ops {
        if op.delete {
            continue;
        }
        let target = op.move_to.as_deref().unwrap_or(&op.path).to_path_buf();
        if let Some(formatted) = format_content(config, cwd, &target, &op.new).await {
            op.new = formatted;
        }
    }
    ops
}

/// Render parsed patch operations as one unified diff.
pub fn patch_diff(ops: &[PatchOp], config: &Config) -> String {
    let mut out = String::new();
    for op in ops {
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        if op.delete {
            out.push_str(&format!("--- a/{}\n+++ /dev/null\n", op.label));
            for line in op.old.lines() {
                out.push_str(&format!("-{line}\n"));
            }
        } else if let Some(move_label) = &op.move_label {
            out.push_str(&unified_diff(
                &format!("{} -> {move_label}", op.label),
                &op.old,
                &op.new,
            ));
        } else {
            out.push_str(&unified_diff(&op.label, &op.old, &op.new));
        }
    }
    cap_output(out, config.tools.max_output_bytes)
}

/// Preview a multi-file patch as one unified diff.
pub async fn patch_preview(patch_text: &str, cwd: &Path, config: &Config) -> Result<String> {
    let ops = patch_ops(patch_text, cwd, config).await?;
    Ok(patch_diff(&ops, config))
}

/// Write the exact operations previously formatted for review. Unlike the raw
/// `patch` tool this does not run formatters again.
pub async fn apply_patch_ops(ops: &[PatchOp]) -> ToolOutcome {
    let started = Instant::now();
    match write_patch_ops(ops).await {
        Ok((written, deleted)) => ToolOutcome {
            ok: true,
            output: format!("patched {written} file(s), deleted {deleted} file(s)"),
            duration_ms: elapsed_ms(started),
        },
        Err(err) => ToolOutcome {
            ok: false,
            output: format!("{err:#}"),
            duration_ms: elapsed_ms(started),
        },
    }
}

/// Apply only the hunks whose flat indexes are in `selected`. Unselected
/// hunks keep the pre-patch bytes, and a file with no selected hunk is not
/// touched at all. Deletions and moves are all-or-nothing (one selectable
/// entry each): deselecting them leaves the original in place.
pub async fn apply_patch_ops_selected(
    ops: &[PatchOp],
    selected: &[usize],
    config: &Config,
) -> ToolOutcome {
    let started = Instant::now();
    let selected_ops = match select_patch_ops(ops, selected, config) {
        Ok(ops) => ops,
        Err(err) => {
            return ToolOutcome {
                ok: false,
                output: format!("{err:#}"),
                duration_ms: elapsed_ms(started),
            }
        }
    };
    if selected_ops.is_empty() {
        return ToolOutcome {
            ok: true,
            output: "no hunks selected; no file changed".to_string(),
            duration_ms: elapsed_ms(started),
        };
    }
    let mut outcome = apply_patch_ops(&selected_ops).await;
    outcome.duration_ms = elapsed_ms(started);
    outcome
}

/// One selectable hunk per entry, in patch order. Multi-file patches get a
/// flat index across files; `path` names the file so the review card can
/// show which file a checkbox belongs to.
pub fn patch_hunks(ops: &[PatchOp], config: &Config) -> Vec<HunkInfo> {
    let mut out: Vec<HunkInfo> = Vec::new();
    for op in ops {
        if op.delete || op.move_to.is_some() {
            out.push(whole_op_hunk(out.len(), op));
            continue;
        }
        if op.old.len() > 2_000_000 || op.new.len() > 2_000_000 {
            // No per-hunk diff is cheap enough to render, so offer the file
            // as one entry. Skipping it entirely would silently apply a file
            // the user never saw.
            out.push(whole_op_hunk(out.len(), op));
            continue;
        }
        let plan = build_plan(
            op.path.clone(),
            op.label.clone(),
            op.old.clone(),
            op.new.clone(),
            config,
        );
        for mut info in plan.hunk_infos() {
            info.index = out.len();
            info.path = Some(op.label.clone());
            out.push(info);
        }
    }
    out
}

fn whole_op_hunk(index: usize, op: &PatchOp) -> HunkInfo {
    let header = if op.delete {
        format!("@@ delete {} @@", op.label)
    } else if op.move_to.is_some() {
        format!(
            "@@ rename {} -> {} @@",
            op.label,
            op.move_label.as_deref().unwrap_or("?")
        )
    } else {
        format!("@@ whole {} @@", op.label)
    };
    HunkInfo {
        index,
        header: header.clone(),
        lines: vec![header],
        path: Some(op.label.clone()),
    }
}

enum HunkSelection {
    /// A delete, move, or file too large to diff: one checkbox, and the whole
    /// operation is applied only when that entry is selected.
    Whole,
    Plan(WritePlan),
}

/// Rewrite `ops` so only the selected hunks are written. Fails closed on an
/// out-of-range index, because silently dropping part of a selection would
/// apply a different patch from the one the user approved.
pub fn select_patch_ops(
    ops: &[PatchOp],
    selected: &[usize],
    config: &Config,
) -> Result<Vec<PatchOp>> {
    if selected.is_empty() {
        return Ok(ops.to_vec());
    }
    let kinds: Vec<HunkSelection> = ops
        .iter()
        .map(|op| {
            if op.delete
                || op.move_to.is_some()
                || op.old.len() > 2_000_000
                || op.new.len() > 2_000_000
            {
                HunkSelection::Whole
            } else {
                HunkSelection::Plan(build_plan(
                    op.path.clone(),
                    op.label.clone(),
                    op.old.clone(),
                    op.new.clone(),
                    config,
                ))
            }
        })
        .collect();
    let total: usize = kinds
        .iter()
        .map(|kind| match kind {
            HunkSelection::Whole => 1,
            HunkSelection::Plan(plan) => plan.hunks.len(),
        })
        .sum();
    if let Some(bad) = selected.iter().copied().find(|index| *index >= total) {
        bail!("hunk index {bad} is out of range; the patch has {total} selectable hunk(s)");
    }

    let mut out = Vec::with_capacity(ops.len());
    let mut offset = 0;
    for (op, kind) in ops.iter().zip(kinds) {
        match kind {
            HunkSelection::Whole => {
                if selected.contains(&offset) {
                    out.push(op.clone());
                }
                offset += 1;
            }
            HunkSelection::Plan(plan) => {
                let count = plan.hunks.len();
                let local: Vec<usize> = (0..count)
                    .filter(|index| selected.contains(&(offset + index)))
                    .collect();
                offset += count;
                if count == 0 || local.len() == count {
                    out.push(op.clone());
                } else if local.is_empty() {
                    // Whole file unselected: leave it exactly as it is.
                } else {
                    let mut op = op.clone();
                    op.new = plan.apply(Some(&local));
                    out.push(op);
                }
            }
        }
    }
    Ok(out)
}

async fn write_patch_ops(ops: &[PatchOp]) -> Result<(usize, usize)> {
    // Validate every source before writing anything.
    for op in ops {
        if op.delete || op.move_to.is_some() || !op.old.is_empty() {
            if let Ok(current) = tokio::fs::read(&op.path).await {
                let current = String::from_utf8_lossy(&current);
                if current != op.old {
                    bail!("{} changed while the patch was being prepared", op.label);
                }
            } else if !op.delete {
                bail!(
                    "{} disappeared while the patch was being prepared",
                    op.label
                );
            }
        }
    }
    let mut written = 0;
    let mut deleted = 0;
    // Every hunk was resolved before this loop, so a failure here is the file
    // system refusing a write (permissions, a vanished directory, a full
    // disk) rather than a bad patch. Put back what was already committed so
    // the caller never sees a tree that no single patch describes.
    let mut done: Vec<&PatchOp> = Vec::with_capacity(ops.len());
    for op in ops {
        if op.delete {
            if let Err(err) = tokio::fs::remove_file(&op.path).await {
                return Err(restore(done, err).context(format!("Failed to delete {}", op.label)));
            }
            deleted += 1;
        } else {
            let target = op.move_to.as_deref().unwrap_or(&op.path);
            if let Some(parent) = target.parent() {
                if let Err(err) = tokio::fs::create_dir_all(parent).await {
                    return Err(
                        restore(done, err).context(format!("cannot create {}", parent.display()))
                    );
                }
            }
            if let Err(err) = crate::fsutil::write_atomic_async(target, op.new.as_bytes()).await {
                return Err(restore(done, err).context(format!(
                    "Failed to write file {}",
                    op.move_label.as_deref().unwrap_or(&op.label)
                )));
            }
            if op.move_to.is_some() {
                if let Err(err) = tokio::fs::remove_file(&op.path).await {
                    return Err(restore(done, err)
                        .context(format!("Failed to remove original {}", op.label)));
                }
            }
            written += 1;
        }
        done.push(op);
    }
    Ok((written, deleted))
}

/// Put every already-committed operation back the way it was.
///
/// The originals were captured during parsing and re-checked just before the
/// commit loop, so they are the exact bytes the user saw. A rollback that
/// itself fails is reported rather than hidden: the message says which files
/// could not be restored, and the daemon leaves them for the user to inspect.
fn restore(done: Vec<&PatchOp>, cause: std::io::Error) -> anyhow::Error {
    let mut unrestored = Vec::new();
    for op in done.into_iter().rev() {
        let target = op.move_to.as_deref().unwrap_or(&op.path);
        let result = crate::fsutil::write_atomic(target, op.old.as_bytes());
        if result.is_err() && op.move_to.is_some() {
            // The source was renamed away; put it back so the move is undone.
            let _ = std::fs::remove_file(target);
        }
        if result.is_err() {
            unrestored.push(op.label.clone());
        }
    }
    if unrestored.is_empty() {
        anyhow!("{cause}\nno file was changed: earlier writes were restored")
    } else {
        anyhow!(
            "{cause}\npartially restored; still changed: {}",
            unrestored.join(", ")
        )
    }
}

async fn patch(args: &Value, cwd: &Path, config: &Config) -> Result<String> {
    let patch_text = patch_text(args).context("apply_patch needs `input`")?;
    let ops = patch_ops(&patch_text, cwd, config).await?;
    let (written, deleted) = write_patch_ops(&ops).await?;
    let mut message = format!("patched {written} file(s), deleted {deleted} file(s)");
    for op in &ops {
        if op.delete {
            continue;
        }
        if let Some(note) = format_file(config, cwd, &op.path).await {
            message.push_str(&note);
        }
    }
    Ok(message)
}

/// A resolved shell invocation: sandbox wrapper, command, and working
/// directory. `exec_command` builds one for every shell line so a background
/// session and a synchronous run share the same sandbox decision.
#[derive(Debug, Clone)]
pub struct CommandPlan {
    pub program: std::ffi::OsString,
    pub args: Vec<std::ffi::OsString>,
    pub cwd: PathBuf,
    /// Extra environment for this command only. Project conventions use it to
    /// point parallel worktrees at one build directory.
    pub env: Vec<(std::ffi::OsString, std::ffi::OsString)>,
    /// Inherited variables removed before the shell starts (`tools.env_deny`).
    pub env_remove: Vec<std::ffi::OsString>,
    /// Whether the plan wraps the command in `bwrap`. The daemon uses this to
    /// tell a sandbox denial apart from an ordinary command failure.
    pub sandboxed: bool,
    /// Missing paths bubblewrap mounts over. They are created before spawn and
    /// removed only after the sandbox process exits, because unlinking a mount
    /// point earlier would let the command recreate a file under the same name.
    pub synthetic: Vec<eix_core::sandbox::SyntheticTarget>,
    /// The bwrap arguments refer to a seccomp filter on `sandbox::SECCOMP_FD`.
    pub sandbox_seccomp: bool,
}

/// Codex-compatible `exec_command` options that change how the shell line is
/// resolved. `sandbox_permissions` is enforced by the approval gate in
/// `server`; this struct only carries the mechanics.
#[derive(Debug, Clone, Default)]
pub struct CommandOptions<'a> {
    pub shell: Option<&'a str>,
    /// `None` keeps the Codex default (login shell).
    pub login: Option<bool>,
    pub tty: bool,
    pub escalated: bool,
    pub additional_read: Vec<String>,
    pub additional_write: Vec<String>,
    pub additional_network: bool,
}

impl CommandOptions<'_> {
    fn login(&self) -> bool {
        self.login.unwrap_or(true)
    }

    fn shell(&self) -> String {
        self.shell
            .map(str::trim)
            .filter(|shell| !shell.is_empty())
            .map(str::to_string)
            .or_else(|| {
                std::env::var("SHELL")
                    .ok()
                    .filter(|shell| !shell.trim().is_empty())
            })
            .unwrap_or_else(|| "sh".to_string())
    }
}

/// Read the Codex `exec_command` shell/sandbox knobs from tool arguments.
pub fn command_options(args: &Value) -> CommandOptions<'_> {
    let file_system = args
        .get("additional_permissions")
        .and_then(|permissions| permissions.get("file_system"));
    let string_array = |key: &str| -> Vec<String> {
        file_system
            .and_then(|file_system| file_system.get(key))
            .and_then(Value::as_array)
            .map(|paths| {
                paths
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    };
    CommandOptions {
        shell: args.get("shell").and_then(Value::as_str),
        login: args.get("login").and_then(Value::as_bool),
        tty: args.get("tty").and_then(Value::as_bool).unwrap_or(false),
        escalated: args
            .get("sandbox_permissions")
            .and_then(Value::as_str)
            .is_some_and(|value| value == "require_escalated"),
        additional_read: string_array("read"),
        additional_write: string_array("write"),
        additional_network: args
            .get("additional_permissions")
            .and_then(|permissions| permissions.get("network"))
            .and_then(|network| network.get("enabled"))
            .and_then(Value::as_bool)
            .unwrap_or(false),
    }
}

/// Whether a failed command output looks like the bubblewrap sandbox denied
/// it, rather than the command itself failing. Deliberately conservative:
/// only bwrap's own diagnostics and a read-only mount count. The caller must
/// also know the command actually ran sandboxed.
pub fn sandbox_denial(output: &str) -> bool {
    let exit_code = output
        .rsplit("exit code: ")
        .next()
        .and_then(|tail| tail.lines().next())
        .and_then(|code| code.trim().parse::<i32>().ok());
    // A still-running command has no exit code, and a success that merely
    // printed the phrase is not a denial.
    if !matches!(exit_code, Some(code) if code != 0) {
        return false;
    }
    let lower = output.to_ascii_lowercase();
    output.contains("bwrap:") || lower.contains("read-only file system")
}

/// Whether this call asks for permissions beyond the session defaults and
/// therefore must be shown to the user even when the command looks read-only.
pub fn escalation_reason(args: &Value) -> Option<String> {
    let permissions = args.get("sandbox_permissions").and_then(Value::as_str);
    let extra = args.get("additional_permissions").is_some();
    if !matches!(
        permissions,
        Some("require_escalated" | "with_additional_permissions")
    ) && !extra
    {
        return None;
    }
    let justification = args
        .get("justification")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|justification| !justification.is_empty());
    Some(match (permissions, justification) {
        (Some("require_escalated"), Some(reason)) => {
            format!("command asks to run outside the sandbox: {reason}")
        }
        (Some("require_escalated"), None) => "command asks to run outside the sandbox".to_string(),
        (_, Some(reason)) => format!("command asks for additional permissions: {reason}"),
        (_, None) => "command asks for additional permissions".to_string(),
    })
}

/// Tracks mount targets created for one sandbox invocation and removes only
/// the ones this launch created.
struct SyntheticGuard {
    created: Vec<eix_core::sandbox::SyntheticTarget>,
}

impl SyntheticGuard {
    fn create(targets: &[eix_core::sandbox::SyntheticTarget]) -> Self {
        let mut created = Vec::new();
        for target in targets {
            let path = target.path();
            if std::fs::symlink_metadata(path).is_ok() {
                continue;
            }
            let ok = match target {
                eix_core::sandbox::SyntheticTarget::File(_) => std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(path)
                    .is_ok(),
                eix_core::sandbox::SyntheticTarget::Directory(_) => {
                    std::fs::create_dir(path).is_ok()
                }
            };
            if ok {
                created.push(target.clone());
            }
        }
        Self { created }
    }
}

impl Drop for SyntheticGuard {
    fn drop(&mut self) {
        for target in self.created.iter().rev() {
            match target {
                eix_core::sandbox::SyntheticTarget::File(path) => {
                    let _ = std::fs::remove_file(path);
                }
                eix_core::sandbox::SyntheticTarget::Directory(path) => {
                    let _ = std::fs::remove_dir(path);
                }
            }
        }
    }
}

#[cfg(unix)]
fn cloexec_pipe() -> std::io::Result<(i32, i32)> {
    let mut fds = [0i32; 2];
    // SAFETY: `fds` points at two valid integers.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    for fd in fds {
        // SAFETY: fcntl on a descriptor just created by this process.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0 {
            let err = std::io::Error::last_os_error();
            // SAFETY: both descriptors belong to this pipe.
            unsafe {
                libc::close(fds[0]);
                libc::close(fds[1]);
            }
            return Err(err);
        }
    }
    Ok((fds[0], fds[1]))
}

#[cfg(unix)]
fn close_fd(fd: i32) {
    // SAFETY: caller hands over ownership of `fd`.
    unsafe {
        libc::close(fd);
    }
}

#[cfg(unix)]
fn open_pidfd(pid: u32) -> i32 {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: plain syscall with a valid pid; the returned descriptor is
        // owned by the caller.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0) };
        if fd >= 0 {
            return fd as i32;
        }
    }
    let _ = pid;
    -1
}

/// Wait until the sandbox process exits, then remove the temporary host
/// placeholders that bubblewrap mounted over. The placeholders must stay in
/// place while the process runs: unlinking a mount point detaches it from its
/// path, and the command could recreate a writable file under the same name.
#[cfg(unix)]
fn cleanup_after_exit(pid: u32, pidfd: i32, guard: SyntheticGuard) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        if pidfd >= 0 {
            let mut poll = libc::pollfd {
                fd: pidfd,
                events: libc::POLLIN,
                revents: 0,
            };
            loop {
                // SAFETY: `poll` points at one valid pollfd.
                let result = unsafe { libc::poll(&mut poll, 1, -1) };
                if result < 0 {
                    if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    break;
                }
                if result > 0 {
                    break;
                }
            }
            close_fd(pidfd);
        } else if pid > 0 {
            // Older kernels without pidfd: wait for the process to disappear
            // (or become a zombie, which means it has exited).
            while let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) {
                let state = stat
                    .rsplit_once(')')
                    .and_then(|(_, rest)| rest.trim().chars().next());
                if matches!(state, Some('Z' | 'X' | 'x')) {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        }
        drop(guard);
    })
}

/// A spawned child paired with the cleanup thread that removes the sandbox
/// mount placeholders once the process exits.
///
/// The guard used to be detached, so `wait_with_output` could return before
/// the placeholder was unlinked and a caller inspecting the workspace raced
/// the cleanup. Joining the cleanup thread on every exit path (normal exit,
/// timeout, cancellation, and `Drop`) makes the removal synchronous with the
/// child's lifetime.
pub struct SandboxedChild {
    child: Option<tokio::process::Child>,
    cleanup: Option<std::thread::JoinHandle<()>>,
}

impl SandboxedChild {
    fn plain(child: tokio::process::Child) -> Self {
        Self {
            child: Some(child),
            cleanup: None,
        }
    }

    fn with_cleanup(child: tokio::process::Child, cleanup: std::thread::JoinHandle<()>) -> Self {
        Self {
            child: Some(child),
            cleanup: Some(cleanup),
        }
    }

    pub fn id(&self) -> Option<u32> {
        self.child.as_ref().and_then(|child| child.id())
    }

    pub fn take_stdin(&mut self) -> Option<tokio::process::ChildStdin> {
        self.child.as_mut().and_then(|child| child.stdin.take())
    }

    pub fn take_stdout(&mut self) -> Option<tokio::process::ChildStdout> {
        self.child.as_mut().and_then(|child| child.stdout.take())
    }

    pub fn take_stderr(&mut self) -> Option<tokio::process::ChildStderr> {
        self.child.as_mut().and_then(|child| child.stderr.take())
    }

    pub fn start_kill(&mut self) -> std::io::Result<()> {
        match self.child.as_mut() {
            Some(child) => child.start_kill(),
            None => Ok(()),
        }
    }

    async fn join_cleanup(&mut self) {
        if let Some(handle) = self.cleanup.take() {
            let _ = tokio::task::spawn_blocking(move || {
                let _ = handle.join();
            })
            .await;
        }
    }

    pub async fn wait(&mut self) -> std::io::Result<std::process::ExitStatus> {
        let status = match self.child.as_mut() {
            Some(child) => child.wait().await,
            None => Err(std::io::Error::other("child already waited")),
        };
        self.join_cleanup().await;
        status
    }

    pub async fn wait_with_output(mut self) -> std::io::Result<std::process::Output> {
        let Some(child) = self.child.take() else {
            return Err(std::io::Error::other("child already waited"));
        };
        let output = child.wait_with_output().await;
        self.join_cleanup().await;
        output
    }
}

impl Drop for SandboxedChild {
    fn drop(&mut self) {
        // Kill first: `kill_on_drop` fires when the inner child is dropped,
        // and the cleanup thread waits for the process to actually exit.
        if let Some(mut child) = self.child.take() {
            let _ = child.start_kill();
            drop(child);
        }
        if let Some(handle) = self.cleanup.take() {
            let _ = handle.join();
        }
    }
}

impl CommandPlan {
    /// Build and spawn the planned command, setting up sandbox descriptors and
    /// temporary mount targets when needed. Callers configure stdio, process
    /// groups, and kill-on-drop through `configure` before the spawn.
    pub fn spawn_with<F>(&self, configure: F) -> std::io::Result<SandboxedChild>
    where
        F: FnOnce(&mut tokio::process::Command),
    {
        #[cfg(unix)]
        if self.sandbox_seccomp || !self.synthetic.is_empty() {
            static SPAWN_LOCK: OnceLock<std::sync::Mutex<()>> = OnceLock::new();
            let _guard_lock = SPAWN_LOCK
                .get_or_init(|| std::sync::Mutex::new(()))
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());

            let mut synthetic_guard = Some(SyntheticGuard::create(&self.synthetic));
            let seccomp_pipe = if self.sandbox_seccomp {
                let bytes = sandbox::seccomp_filter().ok_or_else(|| {
                    std::io::Error::new(
                        std::io::ErrorKind::Unsupported,
                        "seccomp is unavailable on this platform",
                    )
                })?;
                let (read, write) = cloexec_pipe()?;
                let mut written = 0usize;
                while written < bytes.len() {
                    // SAFETY: remaining slice is valid and `write` owns the write end.
                    let result = unsafe {
                        libc::write(
                            write,
                            bytes[written..].as_ptr().cast(),
                            bytes.len() - written,
                        )
                    };
                    if result < 0 {
                        let err = std::io::Error::last_os_error();
                        if err.kind() == std::io::ErrorKind::Interrupted {
                            continue;
                        }
                        close_fd(read);
                        close_fd(write);
                        return Err(err);
                    }
                    written += result as usize;
                }
                close_fd(write);
                Some(read)
            } else {
                None
            };

            let mut cmd = tokio::process::Command::new(&self.program);
            cmd.args(&self.args).current_dir(&self.cwd);
            for key in &self.env_remove {
                cmd.env_remove(key);
            }
            // Per-command overrides win over the inherited-environment filter.
            cmd.envs(self.env.iter().map(|(key, value)| (key, value)));
            configure(&mut cmd);

            let seccomp_source = seccomp_pipe;
            // SAFETY: the hook only calls async-signal-safe dup2/fcntl.
            unsafe {
                cmd.pre_exec(move || {
                    if let Some(fd) = seccomp_source {
                        sandbox::inherit_as(fd, sandbox::SECCOMP_FD)?;
                    }
                    Ok(())
                });
            }
            let spawned = cmd.spawn();
            if let Some(fd) = seccomp_pipe {
                close_fd(fd);
            }
            return spawned.map(|child| {
                let cleanup = match synthetic_guard.take() {
                    Some(guard) if !guard.created.is_empty() => {
                        let pid = child.id().unwrap_or(0);
                        if pid == 0 {
                            drop(guard);
                            None
                        } else {
                            let pidfd = open_pidfd(pid);
                            Some(cleanup_after_exit(pid, pidfd, guard))
                        }
                    }
                    guard => {
                        drop(guard);
                        None
                    }
                };
                match cleanup {
                    Some(handle) => SandboxedChild::with_cleanup(child, handle),
                    None => SandboxedChild::plain(child),
                }
            });
        }

        let mut cmd = tokio::process::Command::new(&self.program);
        cmd.args(&self.args).current_dir(&self.cwd);
        for key in &self.env_remove {
            cmd.env_remove(key);
        }
        // Per-command overrides win over the inherited-environment filter.
        cmd.envs(self.env.iter().map(|(key, value)| (key, value)));
        configure(&mut cmd);
        cmd.spawn().map(SandboxedChild::plain)
    }
}

/// Whether an inherited variable matches one of the `tools.env_deny` globs.
/// Matching is case-insensitive: env names are conventionally upper-case, but
/// a mixed-case `gh_token` must not slip through.
fn env_denied(patterns: &[String], key: &std::ffi::OsStr) -> bool {
    let Some(key) = key.to_str() else {
        return false;
    };
    let key = key.to_ascii_uppercase();
    patterns.iter().any(|pattern| {
        glob::Pattern::new(&pattern.to_ascii_uppercase())
            .map(|pattern| pattern.matches(&key))
            .unwrap_or(false)
    })
}

fn expand_sandbox_path(value: &str, workspace: &Path) -> PathBuf {
    let trimmed = value.trim();
    if trimmed == "~" {
        return sandbox::home_dir().unwrap_or_else(|| PathBuf::from("/tmp"));
    }
    if let Some(rest) = trimmed.strip_prefix("~/") {
        if let Some(home) = sandbox::home_dir() {
            return home.join(rest);
        }
    }
    let path = Path::new(trimmed);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        workspace.join(path)
    }
}

/// The real git metadata directory for a linked worktree. Normal repositories
/// have `.git/`, which is already covered by the workspace bind.
fn worktree_git_dir(workspace: &Path) -> Option<PathBuf> {
    let pointer = std::fs::read_to_string(workspace.join(".git")).ok()?;
    let raw = pointer.trim().strip_prefix("gitdir:")?.trim();
    let path = Path::new(raw);
    let path = if path.is_absolute() {
        path.to_path_buf()
    } else {
        workspace.join(path)
    };
    path.canonicalize().ok().filter(|path| path.is_dir())
}

/// Resolve a shell command into a concrete (possibly sandboxed) invocation.
pub fn command_plan(
    command: &str,
    cwd_arg: Option<&str>,
    session_cwd: &Path,
    sandbox_root: Option<&Path>,
    config: &Config,
) -> Result<CommandPlan> {
    command_plan_with(
        command,
        cwd_arg,
        session_cwd,
        sandbox_root,
        config,
        CommandOptions::default(),
    )
}

/// Like [`command_plan`], but honors Codex's `shell`, `login`, `tty` and
/// per-command permission overrides.
pub fn command_plan_with(
    command: &str,
    cwd_arg: Option<&str>,
    session_cwd: &Path,
    sandbox_root: Option<&Path>,
    config: &Config,
    options: CommandOptions<'_>,
) -> Result<CommandPlan> {
    let command_cwd = match cwd_arg {
        Some(raw) => resolve_path_in(session_cwd, raw, config)?,
        None => session_cwd.to_path_buf(),
    };
    let command_cwd = command_cwd.canonicalize().unwrap_or(command_cwd);
    let sandboxed = if options.escalated {
        false
    } else {
        match config.tools.sandbox {
            SandboxMode::Off => false,
            SandboxMode::Required => {
                if !sandbox::bwrap_available() {
                    bail!(
                        "tools.sandbox = \"required\" but {}",
                        sandbox::unavailable_reason()
                    );
                }
                true
            }
            SandboxMode::Auto => sandbox::bwrap_available(),
        }
    };
    let shell = options.shell();
    let login = options.login();
    let shell_flag = if login { "-lc" } else { "-c" };
    let env_remove: Vec<std::ffi::OsString> = if config.tools.env_deny.is_empty() {
        Vec::new()
    } else {
        std::env::vars_os()
            .map(|(key, _)| key)
            .filter(|key| env_denied(&config.tools.env_deny, key))
            .collect()
    };

    let mut argv: Vec<std::ffi::OsString> = Vec::new();
    let mut synthetic: Vec<eix_core::sandbox::SyntheticTarget> = Vec::new();
    let mut sandbox_seccomp = false;
    if sandboxed {
        // A worktree session may keep its cwd in a subdirectory. Mount the
        // worktree root, not just that subdirectory, so `.git` and git commit
        // operations remain usable inside the sandbox.
        let workspace = sandbox_root
            .unwrap_or(session_cwd)
            .canonicalize()
            .unwrap_or_else(|_| sandbox_root.unwrap_or(session_cwd).to_path_buf());
        let mut read_paths: Vec<PathBuf> = config
            .tools
            .sandbox_read_paths
            .iter()
            .map(|path| expand_sandbox_path(path, &workspace))
            .collect();
        read_paths.extend(
            options
                .additional_read
                .iter()
                .map(|path| expand_sandbox_path(path, &workspace)),
        );
        // Spilled tool output is intentionally outside the workspace; mount it
        // read-only so shell inspection (`grep`, `sed -n`) can reach it.
        read_paths.push(eix_core::config::spill_dir());
        let mut writable_roots: Vec<PathBuf> = config
            .tools
            .sandbox_writable_roots
            .iter()
            .map(|path| expand_sandbox_path(path, &workspace))
            .filter(|path| path != &workspace)
            .collect();
        writable_roots.extend(
            options
                .additional_write
                .iter()
                .map(|path| expand_sandbox_path(path, &workspace)),
        );
        // Linked worktrees keep `.git` outside the worktree as a `gitdir:`
        // pointer. Bind that metadata directory too; otherwise every git
        // command inside the sandbox fails with "not a valid repository".
        if let Some(git_dir) = worktree_git_dir(&workspace) {
            if git_dir != workspace && !writable_roots.contains(&git_dir) {
                writable_roots.push(git_dir);
            }
        }
        argv.push("bwrap".into());
        let protected: Vec<PathBuf> = config
            .tools
            .sandbox_protected_paths
            .iter()
            .map(|path| expand_sandbox_path(path, &workspace))
            .collect();
        let invocation = sandbox::bwrap_invocation(
            &workspace,
            &command_cwd,
            config.tools.sandbox_network || options.additional_network,
            &read_paths,
            &writable_roots,
            &protected,
            &config.tools.sandbox_deny_globs,
        );
        argv.extend(invocation.args);
        synthetic = invocation.synthetic;
        sandbox_seccomp = sandbox::seccomp_filter().is_some();
    }
    argv.push(shell.into());
    argv.push(shell_flag.into());
    argv.push(command.into());

    // `script(1)` allocates a real PTY while keeping our own pipes for stdin,
    // stdout and stderr, so TTY-oriented programs still behave interactively.
    if options.tty {
        let script = argv
            .iter()
            .map(|arg| shell_quote(&arg.to_string_lossy()))
            .collect::<Vec<_>>()
            .join(" ");
        return Ok(CommandPlan {
            program: "script".into(),
            args: vec!["-qefc".into(), script.into(), "/dev/null".into()],
            cwd: command_cwd,
            env: Vec::new(),
            env_remove,
            sandboxed,
            synthetic,
            sandbox_seccomp,
        });
    }

    let program = argv.remove(0);
    Ok(CommandPlan {
        program,
        args: argv,
        cwd: command_cwd,
        env: Vec::new(),
        env_remove,
        sandboxed,
        synthetic,
        sandbox_seccomp,
    })
}

/// Quote one argv element for `script -c` (POSIX shells, Linux only).
fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

async fn exec_command(
    args: &Value,
    cwd: &Path,
    config: &Config,
    cancel: Option<&crate::cancel::Cancel>,
    sandbox_root: Option<&Path>,
) -> Result<String> {
    let command = args
        .get("cmd")
        .or_else(|| args.get("command"))
        .and_then(Value::as_str)
        .context("cmd is required")?;
    let plan = command_plan_with(
        command,
        optional_string(args, "workdir").or_else(|| optional_string(args, "cwd")),
        cwd,
        sandbox_root,
        config,
        command_options(args),
    )?;
    let command_cwd = plan.cwd.clone();
    let child = plan
        .spawn_with(|cmd| {
            cmd.stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .kill_on_drop(true);
        })
        .with_context(|| format!("cannot run command in {}", command_cwd.display()))?;

    let timeout = args
        .get("timeout_ms")
        .and_then(Value::as_u64)
        .filter(|ms| *ms > 0)
        .map(Duration::from_millis)
        .unwrap_or_else(|| Duration::from_secs(config.tools.command_timeout_secs));
    let output = tokio::select! {
        result = tokio::time::timeout(timeout, child.wait_with_output()) => {
            match result {
                Ok(result) => result.context("command failed")?,
                Err(_) => {
                    return Ok(format!(
                        "command timed out after {}ms",
                        timeout.as_millis()
                    ));
                }
            }
        }
        // `child` has `kill_on_drop`, so dropping the wait future on cancel
        // terminates the process instead of leaving it running until timeout.
        _ = wait_for_cancel(cancel) => bail!("command cancelled"),
    };

    let mut text = String::new();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !stdout.is_empty() {
        text.push_str(&stdout);
    }
    if !stderr.is_empty() {
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str("[stderr]\n");
        text.push_str(&stderr);
    }
    if text.is_empty() {
        text.push_str("(no output)");
    }
    if !output.status.success() {
        let code = output
            .status
            .code()
            .map(|code| code.to_string())
            .unwrap_or_else(|| "signal".to_string());
        text.push_str(&format!("\nexit status: {code}"));
    }
    Ok(cap_output(text, config.tools.max_output_bytes))
}

async fn wait_for_cancel(cancel: Option<&crate::cancel::Cancel>) {
    let Some(cancel) = cancel else {
        std::future::pending::<()>().await;
        return;
    };
    cancel.cancelled().await;
}

/// Resolve `raw` inside `cwd`, rejecting traversal and symlink escapes.
pub fn resolve_path(cwd: &Path, raw: &str) -> Result<PathBuf> {
    resolve_path_inner(cwd, raw, None)
}

/// Full sessions may touch any directory. `tools.external_directory` is the
/// single allowlist every path resolution consults, so covering its root makes
/// `..`-escapes and absolute paths resolve instead of being refused. Secret-path
/// and catastrophic denials are separate and unchanged.
pub fn with_full_path_access(config: &Config) -> Config {
    let mut config = config.clone();
    config.tools.external_directory = vec![std::path::MAIN_SEPARATOR.to_string()];
    config
}

/// Like [`resolve_path`], but `tools.external_directory` patterns may allow
/// paths outside the workspace.
pub fn resolve_path_in(cwd: &Path, raw: &str, config: &Config) -> Result<PathBuf> {
    resolve_path_inner(cwd, raw, Some(config))
}

const MAX_READ_FILE_BYTES: u64 = 8 * 1024 * 1024;
const DEFAULT_READ_FILE_LINES: usize = 800;
const MAX_READ_FILE_CHARS: usize = 60_000;
const MAX_READ_LINE_CHARS: usize = 2_000;

/// Read one workspace text file.
///
/// The result is line-numbered and bounded. `offset`/`limit` follow the
/// Codex `read_file` vocabulary; `start_line` and `file_path` remain accepted
/// so older prompts and coordinator calls keep working.
pub fn read_file(args: &Value, cwd: &Path, config: &Config) -> Result<String> {
    let raw = args
        .get("path")
        .or_else(|| args.get("file_path"))
        .and_then(Value::as_str)
        .context("read_file needs a path")?;
    if eix_core::path_is_secret(raw) {
        bail!("refusing to read a secret path: {raw}");
    }
    let path = resolve_path_in(cwd, raw, config)?;
    let meta = std::fs::metadata(&path).with_context(|| {
        let mut message = format!("cannot read {}", path.display());
        if let Some(hint) = suggest_relative_path(cwd, raw) {
            message.push_str(&format!("; did you mean {hint}?"));
        }
        message
    })?;
    if !meta.is_file() {
        bail!("{} is not a regular file; use exec_command", path.display());
    }
    if meta.len() > MAX_READ_FILE_BYTES {
        bail!(
            "{} is {} bytes; the read_file limit is {MAX_READ_FILE_BYTES}",
            path.display(),
            meta.len()
        );
    }
    let bytes = std::fs::read(&path).with_context(|| format!("cannot read {}", path.display()))?;
    if bytes.iter().take(8192).any(|byte| *byte == 0) {
        bail!(
            "{} looks binary; use view_image for images or exec_command for other formats",
            path.display()
        );
    }
    let text = String::from_utf8(bytes)
        .map_err(|_| anyhow!("{} is not valid UTF-8; use exec_command", path.display()))?;
    let lines: Vec<&str> = text.lines().collect();
    let total = lines.len();
    let start = args
        .get("offset")
        .or_else(|| args.get("start_line"))
        .and_then(Value::as_u64)
        .unwrap_or(1)
        .max(1) as usize;
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_READ_FILE_LINES as u64)
        .clamp(1, 2_000) as usize;
    if total == 0 {
        return Ok(format!("{} is empty", display(&path, cwd)));
    }
    if start > total {
        return Ok(format!(
            "{} has {total} line(s); offset {start} is past the end",
            display(&path, cwd)
        ));
    }
    let end = start.saturating_add(limit).saturating_sub(1).min(total);
    let mut out = String::new();
    let mut used = 0usize;
    for (index, line) in lines.iter().enumerate().take(end).skip(start - 1) {
        let mut line = *line;
        if line.chars().count() > MAX_READ_LINE_CHARS {
            line = &line[..line
                .char_indices()
                .nth(MAX_READ_LINE_CHARS)
                .map(|(index, _)| index)
                .unwrap_or(line.len())];
        }
        let rendered = format!("{}\t{}\n", index + 1, line.trim_end());
        if used + rendered.chars().count() > MAX_READ_FILE_CHARS {
            out.push_str(&format!(
                "[output stopped after {MAX_READ_FILE_CHARS} chars; pass offset={} to continue]\n",
                index + 1
            ));
            return Ok(out);
        }
        used += rendered.chars().count();
        out.push_str(&rendered);
    }
    if end < total {
        out.push_str(&format!(
            "[showing lines {start}-{end} of {total}; pass offset={} to continue]\n",
            end + 1
        ));
    }
    Ok(out)
}

fn resolve_path_inner(cwd: &Path, raw: &str, config: Option<&Config>) -> Result<PathBuf> {
    let raw = raw.trim();
    if raw.is_empty() {
        bail!("path must not be empty");
    }
    let candidate = Path::new(raw);
    // Anchor relative paths on the canonical root. The workspace itself can be
    // reached through a symlink (macOS `/var` to `/private/var`, or a linked
    // temp dir), and joining onto the alias would make every inside path look
    // like an escape.
    let root = cwd.canonicalize().unwrap_or_else(|_| normalize(cwd));
    let joined = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        root.join(candidate)
    };
    let normalized = normalize(&joined);
    let external =
        |path: &Path| config.is_some_and(|config| config.tools.external_path_allowed(path));
    // Tool outputs the daemon spilled for truncation are model-readable even
    // though they live outside the workspace. The complete text is otherwise
    // unreachable without re-running the command that produced it.
    let internal = |path: &Path| {
        let storage = eix_core::config::spill_dir();
        if path.starts_with(&storage) {
            return true;
        }
        storage
            .canonicalize()
            .is_ok_and(|real| path.starts_with(real))
    };
    // A path that does not exist yet is judged by its nearest existing
    // ancestor, which resolves symlinks even when the leaf does not.
    let ancestor_inside = |path: &Path| {
        let mut ancestor = path.parent();
        while let Some(dir) = ancestor {
            if let Ok(real) = dir.canonicalize() {
                return real.starts_with(&root) || external(&real) || internal(&real);
            }
            ancestor = dir.parent();
        }
        false
    };
    let external_allowed = external(&normalized);
    let internal_allowed = internal(&normalized);
    if !normalized.starts_with(&root) && !external_allowed && !internal_allowed {
        match normalized.canonicalize() {
            Ok(real) if real.starts_with(&root) || external(&real) || internal(&real) => {
                return Ok(real);
            }
            Ok(_) => bail!("path escapes the session workspace: {raw}"),
            Err(_) if ancestor_inside(&normalized) => {}
            Err(_) => bail!("path escapes the session workspace: {raw}"),
        }
    }
    if let Ok(real) = normalized.canonicalize() {
        if !real.starts_with(&root) && !external(&real) && !internal(&real) {
            bail!("path escapes the session workspace: {raw}");
        }
        return Ok(real);
    }
    if external_allowed || internal_allowed {
        return Ok(normalized);
    }
    if !ancestor_inside(&normalized) {
        bail!("path escapes the session workspace: {raw}");
    }
    Ok(normalized)
}

fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// `apply_patch` is a JSON function in eix (Chat Completions has no custom
/// freeform tools), but Codex names the field `input`. Accept the old aliases
/// so existing skills and prompts keep working.
pub fn patch_text(args: &Value) -> Option<String> {
    ["input", "patchText", "patch", "text"]
        .iter()
        .find_map(|key| args.get(*key).and_then(Value::as_str))
        .map(str::to_string)
}

fn required_string<'a>(args: &'a Value, key: &str) -> Result<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .with_context(|| format!("missing string argument {key:?}"))
}

fn string_arg(args: &Value, key: &str) -> String {
    args.get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn optional_string<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn display(path: &Path, cwd: &Path) -> String {
    // A canonical path on Windows carries a `\\?\` prefix that a plain cwd
    // does not, so try the real form before falling back to the whole path.
    let relative = path
        .strip_prefix(cwd)
        .or_else(|_| {
            let real = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
            path.strip_prefix(&real)
        })
        .unwrap_or(path);
    relative.to_string_lossy().replace('\\', "/")
}

/// Nearest existing sibling for a path that does not exist. Reads and shell
/// errors are the usual place a model guesses a filename, and a one-line hint
/// is cheaper than another failed round trip. Scans only the immediate parent
/// so a miss on a huge tree stays cheap.
fn suggest_relative_path(cwd: &Path, raw: &str) -> Option<String> {
    let target = Path::new(raw);
    let name = target.file_name()?.to_string_lossy().to_string();
    let parent = target
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty());
    let dir = match parent {
        Some(parent) => cwd.join(parent),
        None => cwd.to_path_buf(),
    };
    let mut best: Option<(usize, String)> = None;
    for entry in std::fs::read_dir(&dir).ok()?.flatten() {
        let candidate = entry.file_name().to_string_lossy().to_string();
        let distance = edit_distance(&name, &candidate);
        // One keystroke of slop per eight characters keeps "main.rs" from
        // matching every sibling while still catching transpositions.
        if distance > (name.chars().count() / 8).max(1) {
            continue;
        }
        if best.as_ref().is_none_or(|(best, _)| distance < *best) {
            let display_path = match parent {
                Some(parent) => parent.join(&candidate).display().to_string(),
                None => candidate,
            };
            best = Some((distance, display_path));
        }
    }
    best.map(|(_, path)| path)
}

fn edit_distance(left: &str, right: &str) -> usize {
    let right: Vec<char> = right.to_lowercase().chars().collect();
    let mut previous: Vec<usize> = (0..=right.len()).collect();
    let mut current = vec![0usize; right.len() + 1];
    for (i, left_char) in left.to_lowercase().chars().enumerate() {
        current[0] = i + 1;
        for (j, right_char) in right.iter().enumerate() {
            let cost = usize::from(left_char != *right_char);
            current[j + 1] = (previous[j + 1] + 1)
                .min(current[j] + 1)
                .min(previous[j] + cost);
        }
        std::mem::swap(&mut previous, &mut current);
    }
    previous[right.len()]
}

fn elapsed_ms(started: Instant) -> u64 {
    started.elapsed().as_millis() as u64
}

/// True when a tool result reports that part of its content was elided. The
/// read ledger uses this to allow a retry for the missing middle.
pub(crate) fn output_is_truncated(text: &str) -> bool {
    text.contains("truncated in the middle")
        || text.contains("[output truncated:")
        || text.contains("output stopped after")
        // `read_file` closes a bounded window with a continuation hint; the
        // rest of the file is not in the result.
        || text.contains("[showing lines ")
}

pub(crate) fn cap_output(text: String, max: usize) -> String {
    if text.len() <= max {
        return text;
    }
    // Keep both ends. A test failure is often at the top of the output and the
    // summary at the bottom; a head-only cut hides the reason and a tail-only
    // cut hides what ran.
    let mut head_end = max / 2;
    while head_end > 0 && !text.is_char_boundary(head_end) {
        head_end -= 1;
    }
    let head_end = text[..head_end]
        .rfind('\n')
        .map_or(head_end, |index| index + 1);
    let mut tail_start = text.len() - (max - max / 2);
    while tail_start < text.len() && !text.is_char_boundary(tail_start) {
        tail_start += 1;
    }
    let tail_start = text[tail_start..]
        .find('\n')
        .map_or(tail_start, |index| tail_start + index + 1);
    let tail_start = tail_start.max(head_end);
    let elided = tail_start.saturating_sub(head_end);
    let mut out = String::with_capacity(max + 160);
    out.push_str(&text[..head_end]);
    out.push_str(&format!(
        "\n… [{elided} bytes truncated in the middle; showing the start and end. Read only the missing range instead of repeating the whole call] …\n"
    ));
    out.push_str(&text[tail_start..]);
    out
}

/// True when decoded process output is really a binary file. `cat` on an ELF
/// or archive would otherwise flood the context with replacement glyphs.
pub(crate) fn looks_binary(text: &str) -> bool {
    let sample: Vec<char> = text.chars().take(8192).collect();
    if sample.is_empty() {
        return false;
    }
    if sample.contains(&'\0') {
        return true;
    }
    let replacement = sample.iter().filter(|ch| **ch == '\u{FFFD}').count();
    // Isolated damage from a truncated multi-byte character is normal; a
    // stream that is mostly replacement glyphs is not text.
    replacement * 5 > sample.len()
}

fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Longest a single `sleep` call may wait, in milliseconds (12 hours).
pub const MAX_SLEEP_MS: i64 = 43_200_000;

/// How long `wait_for_environment` waits before reporting `timed_out`.
pub const ENVIRONMENT_WAIT_TIMEOUT_MS: u64 = 30_000;

/// Wall-clock wording for `curr_time`, built from an injectable instant and
/// timezone offset so a test can pin the exact RFC 3339 strings.
pub fn curr_time_payload(now_ms: i64, offset_secs: i32) -> Value {
    let epoch_seconds = now_ms.div_euclid(1000);
    let utc = chrono::DateTime::from_timestamp(epoch_seconds, 0)
        .map(|dt| dt.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
        .unwrap_or_default();
    let local = chrono::DateTime::from_timestamp(epoch_seconds, 0)
        .and_then(|dt| {
            chrono::FixedOffset::east_opt(offset_secs)
                .map(|offset| dt.with_timezone(&offset).to_rfc3339())
        })
        .unwrap_or_default();
    json!({
        "local": local,
        "utc": utc,
        "timezone_offset_secs": offset_secs,
        "epoch_secs": epoch_seconds,
    })
}

/// Parse `duration_ms` for `sleep`: an integer in `1..=MAX_SLEEP_MS`.
/// Values outside the range are refused instead of silently clamped.
pub fn parse_sleep_ms(args: &Value) -> Result<u64> {
    let value = args
        .get("duration_ms")
        .and_then(Value::as_i64)
        .ok_or_else(|| anyhow::anyhow!("sleep needs an integer `duration_ms`"))?;
    if value <= 0 {
        bail!("sleep duration_ms must be greater than 0, got {value}");
    }
    if value > MAX_SLEEP_MS {
        bail!("sleep duration_ms must not exceed {MAX_SLEEP_MS} ms (12 hours), got {value}");
    }
    Ok(value as u64)
}

/// Whether an execution environment is ready. eixd has no deferred executor;
/// `local` is the only known environment and is always ready.
pub fn environment_ready(id: &str) -> bool {
    id == "local"
}

/// Wait for a duration, waking early when the turn is cancelled.
/// Returns `(elapsed_ms, interrupted)`.
pub async fn run_sleep(duration_ms: u64, cancel: &crate::cancel::Cancel) -> (u64, bool) {
    let started = Instant::now();
    if cancel.is_cancelled() {
        return (0, true);
    }
    let interrupted = tokio::select! {
        _ = tokio::time::sleep(Duration::from_millis(duration_ms)) => false,
        _ = cancel.cancelled() => true,
    };
    (started.elapsed().as_millis() as u64, interrupted)
}

/// Wait until an environment is ready, bounded by a timeout and the turn's
/// cancellation. `ready` is injected so the wait path can be exercised
/// without a real non-ready environment.
pub async fn await_environment(
    environment_id: &str,
    ready: impl Fn() -> bool,
    timeout: Duration,
    cancel: &crate::cancel::Cancel,
) -> Result<Value> {
    let id = environment_id.trim();
    if id.is_empty() {
        bail!("wait_for_environment needs a non-empty `environment_id`");
    }
    if id != "local" {
        bail!("unknown environment: {id}");
    }
    let deadline = Instant::now() + timeout;
    loop {
        if ready() {
            return Ok(json!({
                "environment_id": id,
                "ready": true,
                "interrupted": false,
                "timed_out": false,
            }));
        }
        if cancel.is_cancelled() {
            return Ok(json!({
                "environment_id": id,
                "ready": false,
                "interrupted": true,
                "timed_out": false,
            }));
        }
        let now = Instant::now();
        if now >= deadline {
            return Ok(json!({
                "environment_id": id,
                "ready": false,
                "interrupted": false,
                "timed_out": true,
            }));
        }
        let wait = (deadline - now).min(Duration::from_millis(25));
        tokio::select! {
            _ = tokio::time::sleep(wait) => {}
            _ = cancel.cancelled() => {}
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn navigation_tools_are_deferred_and_available_to_subagents() {
        // Navigation is read-only and a child can use it, unlike MCP: those
        // calls reach outside the workspace, so only the parent may make them.
        assert!(super::is_optional("lsp"));
        assert!(super::subagent_allowed("lsp"));
        assert!(super::optional_definitions()
            .iter()
            .any(|tool| tool.function.name == "lsp"));
        assert!(!super::subagent_definitions(true)
            .iter()
            .any(|tool| tool.function.name == "lsp"));
        for name in ["mcp__server__write", "mcp_read_resource", "mcp_prompt"] {
            assert!(
                !super::subagent_allowed(name),
                "{name} must stay parent-only"
            );
        }
    }
    use super::*;
    use eix_core::FormatterConfig;
    use std::sync::Arc;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_cwd(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("eix-tools-{label}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn builtin_tool_schemas_are_compact() {
        let tokens = crate::context::estimate_tool_schema_tokens(&definitions());
        // Every request pays for these schemas. Keep room for a few additions,
        // but fail before descriptions drift back into paragraphs. Adding
        // first-class read_file moved this from 2,500;
        // list_agents/followup_task/new_context moved it from 3,100; the three
        // goals tools and curr_time/sleep/wait_for_environment reach 3,670.
        assert!(tokens < 3_800, "built-in tool schemas are {tokens} tokens");
    }

    #[test]
    fn a_coordinator_sees_every_normal_tool_plus_routing() {
        let normal: Vec<String> = turn_definitions_for(true, true)
            .iter()
            .map(|tool| tool.function.name.clone())
            .collect();
        let coordinator_tools = coordinator_definitions_for(true, true);
        let names: Vec<String> = coordinator_tools
            .iter()
            .map(|tool| tool.function.name.clone())
            .collect();
        // Same capabilities as any session: withholding editing or the shell
        // would keep the leader from judging, unblocking or recovering work.
        for tool in &normal {
            assert!(
                names.contains(tool),
                "{tool} must reach a coordinator: {names:?}"
            );
        }
        // Plus the routing and reporting face.
        for expected in [
            "spawn_task",
            "route_task",
            "cancel_task",
            "list_tasks",
            "task_report",
            "update_task",
            "spawn_worker",
            "report",
            "answer_approval",
            "answer_question",
        ] {
            assert!(
                names.contains(&expected.to_string()),
                "{expected}: {names:?}"
            );
            assert!(is_coordinator_only(expected), "{expected}");
        }
        for tool in [
            "apply_patch",
            "write_stdin",
            "exec_command",
            "tool_search",
            "read_file",
            "use_skill",
        ] {
            assert!(names.contains(&tool.to_string()), "{tool}: {names:?}");
            assert!(!is_coordinator_only(tool), "{tool}");
        }
        assert_eq!(names.len(), normal.len() + 10);
        // With questions off the question tool disappears too.
        assert!(!coordinator_definitions_for(true, false)
            .iter()
            .any(|tool| tool.function.name == "request_user_input"));
    }

    #[test]
    fn spawn_task_schema_offers_a_read_only_probe() {
        // Reading the repo is work the coordinator routes. If the schema only
        // forbids splitting discovery from implementation, the leader reads a
        // path itself and its context fills with file contents instead.
        let spawn = coordinator_definitions_for(true, true)
            .iter()
            .find(|tool| tool.function.name == "spawn_task")
            .cloned()
            .expect("spawn_task schema");
        let description = &spawn.function.description;
        assert!(description.contains("read-only probe"), "{description}");
        assert!(description.contains("empty write set"), "{description}");
        assert!(description.contains("one-line answer"), "{description}");
        assert!(description.contains("not to rehearse"), "{description}");
    }

    #[test]
    fn the_read_only_classifier_accepts_only_proven_reads() {
        let cwd = temp_cwd("readonly-gate");
        for command in [
            "cat Cargo.toml",
            "grep -rn TODO crates",
            "git status",
            "git diff --cached",
            "ls -la 2>/dev/null",
        ] {
            assert!(
                command_is_read_only(&json!({"cmd": command}), &cwd),
                "{command} must pass the read-only classifier"
            );
        }
        for command in [
            "touch out.txt",
            "cat Cargo.toml > out.txt",
            "rm -rf target",
            "git commit -m x",
            "cargo test",
            "echo $(rm x)",
            "curl https://example.com",
        ] {
            assert!(
                !command_is_read_only(&json!({"cmd": command}), &cwd),
                "{command} must fail the read-only classifier"
            );
        }
    }

    #[test]
    fn read_file_returns_a_bounded_line_window() {
        let cwd = temp_cwd("read-file");
        std::fs::write(cwd.join("a.txt"), "one\ntwo\nthree\nfour\n").unwrap();
        let output = read_file(
            &json!({"path": "a.txt", "offset": 2, "limit": 2}),
            &cwd,
            &Config::default(),
        )
        .unwrap();
        assert!(output.contains("2\ttwo"), "{output}");
        assert!(output.contains("3\tthree"), "{output}");
        assert!(!output.contains("4\tfour"), "{output}");
        assert!(output.contains("offset=4"), "{output}");
        // The continuation marker is structured metadata, not just prose: the
        // tool result reports it was truncated.
        assert!(output_is_truncated(&output));

        // Without an explicit limit the window defaults to 800 lines and
        // points at the next unseen line.
        let long: String = (1..=801).map(|line| format!("line {line}\n")).collect();
        std::fs::write(cwd.join("long.txt"), long).unwrap();
        let output = read_file(&json!({"path": "long.txt"}), &cwd, &Config::default()).unwrap();
        assert!(output.contains("800\tline 800"), "{output}");
        assert!(!output.contains("801\tline 801"), "{output}");
        assert!(output.contains("offset=801"), "{output}");

        // A secret path is refused before any bytes are read.
        std::fs::write(cwd.join(".env"), "TOKEN=1\n").unwrap();
        assert!(read_file(&json!({"path": ".env"}), &cwd, &Config::default()).is_err());
    }

    #[test]
    fn read_file_suggests_a_nearby_name_when_the_path_is_missing() {
        let cwd = temp_cwd("read-file-suggest");
        std::fs::create_dir_all(cwd.join("src")).unwrap();
        std::fs::write(cwd.join("src/main.rs"), "fn main() {}\n").unwrap();
        let err = read_file(
            &json!({"path": "src/main.rs.bak"}),
            &cwd,
            &Config::default(),
        )
        .unwrap_err()
        .to_string();
        // A missing file still gets the nearest sibling, not the whole tree.
        assert!(err.contains("cannot read"), "{err}");
        std::fs::write(cwd.join("boot.rs"), "fn boot() {}\n").unwrap();
        let err = read_file(&json!({"path": "boo.rs"}), &cwd, &Config::default())
            .unwrap_err()
            .to_string();
        assert!(err.contains("did you mean boot.rs"), "{err}");
        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[test]
    fn patch_lock_paths_include_rename_sources_destinations_and_new_files() {
        let cwd = temp_cwd("lock-paths");
        let root = cwd.canonicalize().unwrap();
        let args = json!({"input": "*** Begin Patch\n*** Update File:a.txt\n*** Move to: b.txt\n@@\n-old\n+new\n*** Add File: c.txt\n+new\n*** Delete File:d.txt\n*** End Patch"});
        assert_eq!(
            patch_lock_paths(&args, &cwd, &Config::default()).unwrap(),
            ["a.txt", "b.txt", "c.txt", "d.txt"].map(|path| root.join(path))
        );
        assert!(patch_lock_paths(
            &json!({"input": "*** Begin Patch\n*** Add File: ../escape.txt\n+x\n*** End Patch"}),
            &cwd,
            &Config::default()
        )
        .is_err());
    }

    #[test]
    fn a_shell_line_locks_only_the_files_it_provably_writes() {
        let cwd = temp_cwd("command-lock-paths");
        let root = cwd.canonicalize().unwrap();
        let config = Config::default();

        // Redirection is the whole write set, so the lock is per file.
        assert_eq!(
            command_lock_paths(&json!({"cmd": "echo hi > out.txt"}), &cwd, &config),
            Some(vec![root.join("out.txt")])
        );
        assert_eq!(
            command_lock_paths(&json!({"cmd": "cat a | grep x >> log.txt"}), &cwd, &config),
            Some(vec![root.join("log.txt")])
        );

        // A proven read writes nothing: no lock at all, so it never blocks a
        // writer in the same directory.
        assert_eq!(
            command_lock_paths(&json!({"cmd": "grep -rn TODO src"}), &cwd, &config),
            None
        );
        assert_eq!(
            command_lock_paths(&json!({"cmd": "echo hi > /dev/null"}), &cwd, &config),
            None
        );

        // Writers that name their targets in argv, or that hide a command,
        // leave the set unprovable, so the caller takes the directory lock.
        for command in [
            "sed -i 's/a/b/' src/lib.rs",
            "tee out.txt",
            "rm -rf target",
            "echo $(cat x) > out.txt",
            "cargo test",
        ] {
            assert_eq!(
                command_lock_paths(&json!({ "cmd": command }), &cwd, &config),
                None,
                "{command} must not claim a provable write set"
            );
        }

        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[test]
    fn chat_mode_only_advertises_web_and_state_tools() {
        let definitions = chat_definitions();
        let names: Vec<&str> = definitions
            .iter()
            .map(|tool| tool.function.name.as_str())
            .collect();
        assert_eq!(
            names,
            [
                "update_plan",
                "get_context_remaining",
                "web_fetch",
                "web_search",
                "request_user_input",
                "curr_time",
                "sleep",
                "wait_for_environment",
            ]
        );
        assert!(!names.contains(&"exec_command"));
        assert!(!names.contains(&"apply_patch"));
        assert!(!names.contains(&"tool_search"));
    }

    #[test]
    fn full_mode_schemas_drop_what_cannot_fire() {
        let child_full = subagent_definitions(false);
        let child_build = subagent_definitions(true);
        assert_eq!(
            child_full
                .iter()
                .map(|tool| &tool.function.name)
                .collect::<Vec<_>>(),
            child_build
                .iter()
                .map(|tool| &tool.function.name)
                .collect::<Vec<_>>()
        );
        let child_exec = child_full
            .iter()
            .find(|tool| tool.function.name == "exec_command")
            .unwrap();
        let full_tools = turn_definitions(false);
        let full_exec = full_tools
            .iter()
            .find(|tool| tool.function.name == "exec_command")
            .unwrap();
        assert_eq!(
            child_exec.function.parameters,
            full_exec.function.parameters
        );
        let ask = crate::context::estimate_tool_schema_tokens(&turn_definitions(true));
        let full = crate::context::estimate_tool_schema_tokens(&turn_definitions(false));
        // No call is ever prompted in Full mode, so the approval fields and the
        // question tool cannot be used. The saving is what makes Full-mode
        // requests cheaper than Build-mode ones, not an arbitrary trim.
        assert!(
            full + 400 < ask,
            "Full mode should be cheaper: ask {ask}, full {full}"
        );
        // Absolute guard: without MCP or plugin tools the Full-mode request
        // carries ~1.9k tokens of schema. Growth past this is a regression.
        assert!(full < 1_950, "Full-mode schemas are {full} tokens");
        let full_tools = turn_definitions(false);
        assert!(!full_tools
            .iter()
            .any(|tool| tool.function.name == "request_user_input"));
        let exec = full_tools
            .iter()
            .find(|tool| tool.function.name == "exec_command")
            .expect("exec_command is always advertised");
        let properties = exec.function.parameters["properties"]
            .as_object()
            .expect("exec_command has properties");
        for field in [
            "sandbox_permissions",
            "additional_permissions",
            "justification",
            "prefix_rule",
        ] {
            assert!(!properties.contains_key(field), "{field} should be gone");
        }
        // The fields that every call can use must survive.
        for field in ["cmd", "workdir", "yield_time_ms", "max_output_tokens"] {
            assert!(properties.contains_key(field), "{field} should stay");
        }
    }

    #[test]
    fn optional_tools_are_deferred_not_base() {
        let base = turn_definitions(true);
        let optional = optional_definitions();
        // Optional capabilities stay one `tool_search` away instead of riding
        // in every request: web, images, LSP, sub-agents, memory, context use,
        // and the MCP meta tools.
        assert_eq!(optional.len(), 15);
        for tool in optional.iter() {
            assert!(is_optional(&tool.function.name));
            assert!(
                !base
                    .iter()
                    .any(|base_tool| base_tool.function.name == tool.function.name),
                "{} must not be advertised in the base turn",
                tool.function.name
            );
        }
        // Descriptions must carry the words a search query would use, since
        // that is the only signal `tool_search` ranks with.
        let web = optional
            .iter()
            .find(|tool| tool.function.name == "web_fetch")
            .expect("web_fetch is optional");
        let lower = web.function.description.to_lowercase();
        assert!(lower.contains("http") && lower.contains("url"), "{lower}");
        // Deferring is only safe if the tool still runs when it is asked for,
        // and the sub-agent guardrail moved into its schema with it.
        for name in [
            "spawn_agent",
            "agent_message",
            "stop_agent",
            "list_agents",
            "followup_task",
            "new_context",
            "memory",
            "get_context_remaining",
            "mcp_list_resources",
            "mcp_read_resource",
            "mcp_prompt",
        ] {
            assert!(
                optional.iter().any(|tool| tool.function.name == name),
                "{name}"
            );
        }
        let spawn = optional
            .iter()
            .find(|tool| tool.function.name == "spawn_agent")
            .expect("spawn_agent is optional");
        assert!(spawn
            .function
            .description
            .to_lowercase()
            .contains("sub-agent"));
    }

    #[test]
    fn sandbox_denial_only_matches_bwrap_failures() {
        assert!(sandbox_denial(
            "bwrap: Can't create file at /x: Read-only file system\n\nexit code: 1"
        ));
        assert!(sandbox_denial(
            "touch: cannot touch 'x': Read-only file system\n\nexit code: 1"
        ));
        // A command that succeeded but printed the phrase is not a denial.
        assert!(!sandbox_denial(
            "Read-only file system (documented)\n\nexit code: 0"
        ));
        // Ordinary failures keep their own error.
        assert!(!sandbox_denial(
            "cat: missing: No such file\n\nexit code: 1"
        ));
    }

    #[test]
    fn html_and_url_helpers_are_conservative() {
        assert_eq!(
            html_to_text("<h1>Hi &amp; bye</h1><script>x()</script> text"),
            "Hi & bye text"
        );
        assert_eq!(percent_encode("a b&c"), "a%20b%26c");
        assert_eq!(percent_decode("a%20b%26c"), "a b&c");
    }

    #[tokio::test]
    async fn web_fetch_reads_html_from_a_local_server() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            if let Ok((mut socket, _)) = listener.accept().await {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let mut buffer = [0u8; 2048];
                let _ = socket.read(&mut buffer).await;
                let body = "<html><body><h1>Hello</h1><p>world</p></body></html>";
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = socket.write_all(response.as_bytes()).await;
            }
        });
        let output = execute(
            "web_fetch",
            &json!({"url": format!("http://{addr}/")}),
            Path::new("."),
            &Config::default(),
        )
        .await;
        assert!(output.ok, "{}", output.output);
        assert!(output.output.contains("Hello world"));
        server.abort();
    }

    #[tokio::test]
    async fn formatter_runs_after_a_direct_write_and_respects_extensions() {
        let cwd = temp_cwd("formatter");
        let config = Config {
            formatter: FormatterConfig {
                command: Some("perl -pi -e 's/hello/HELLO/'".into()),
                extensions: vec!["txt".into()],
                timeout_secs: 30,
            }
            .into(),
            formatter_defaults: false,
            ..Config::default()
        };
        let outcome = execute(
            "apply_patch",
            &json!({"patchText": "*** Begin Patch\n*** Add File: note.txt\n+hello\n*** End Patch\n"}),
            &cwd,
            &config,
        )
        .await;
        assert!(outcome.ok, "{}", outcome.output);
        assert_eq!(
            std::fs::read_to_string(cwd.join("note.txt")).unwrap(),
            "HELLO\n"
        );

        let outcome = execute(
            "apply_patch",
            &json!({"patchText": "*** Begin Patch\n*** Add File: note.md\n+hello\n*** End Patch\n"}),
            &cwd,
            &config,
        )
        .await;
        assert!(outcome.ok, "{}", outcome.output);
        assert_eq!(
            std::fs::read_to_string(cwd.join("note.md")).unwrap(),
            "hello\n"
        );
        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[test]
    fn builtins_cover_common_languages() {
        for extension in [
            "rs", "go", "py", "js", "ts", "tsx", "json", "yaml", "toml", "md", "html", "css", "c",
            "cpp", "h", "sh", "lua", "sql", "tf", "nix", "kt", "swift", "dart", "ex", "hs", "ml",
            "scala", "rb", "php", "r", "zig", "nim", "v", "cr", "fs", "gleam", "elm", "clj", "sol",
            "cairo", "gd", "jsonnet", "cmake", "graphql", "proto",
        ] {
            let path = PathBuf::from(format!("file.{extension}"));
            assert!(
                builtin_formatters_for(&path).next().is_some(),
                "no built-in formatter for .{extension}"
            );
        }
    }

    #[test]
    fn explicit_entries_can_disable_builtins() {
        let config = Config {
            formatter: FormatterConfig {
                command: None,
                extensions: vec!["rs".into()],
                timeout_secs: 30,
            }
            .into(),
            ..Config::default()
        };
        let path = PathBuf::from("src/lib.rs");
        assert!(config.formatter.entry_for(&path).is_some());
        assert!(config.formatter.matching(&path).is_none());
        assert!(config.formatter_defaults);
    }

    #[tokio::test]
    async fn refreshed_plan_shows_formatted_bytes() {
        let cwd = temp_cwd("refresh-formatter");
        let config = Config {
            formatter: FormatterConfig {
                command: Some("perl -pi -e 's/hello/HELLO/'".into()),
                extensions: vec!["txt".into()],
                timeout_secs: 30,
            }
            .into(),
            ..Config::default()
        };
        let plan = build_plan(
            cwd.join("note.txt"),
            "note.txt".to_string(),
            String::new(),
            "hello".to_string(),
            &config,
        );
        assert!(apply_plan(&plan, None, &cwd, &config).await.ok);
        assert_eq!(
            std::fs::read_to_string(cwd.join("note.txt")).unwrap(),
            "HELLO"
        );

        let refreshed = refresh_plan(&plan, &config).await;
        assert!(refreshed.diff().contains("+HELLO"), "{}", refreshed.diff());
        assert!(!refreshed.diff().contains("+hello"), "{}", refreshed.diff());
        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[tokio::test]
    async fn format_plan_previews_formatted_content_without_formatting_twice() {
        let cwd = temp_cwd("format-plan-preview");
        let config = Config {
            formatter: FormatterConfig {
                // Deliberately non-idempotent: a second pass would append a
                // second X and change the bytes the user approved.
                command: Some("perl -pi -e 's/$/X/'".into()),
                extensions: vec!["txt".into()],
                timeout_secs: 30,
            }
            .into(),
            formatter_defaults: false,
            ..Config::default()
        };
        let plan = build_plan(
            cwd.join("note.txt"),
            "note.txt".to_string(),
            String::new(),
            "hello".to_string(),
            &config,
        );
        let plan = format_plan(plan, &cwd, &config).await;
        assert!(plan.formatted());
        assert!(plan.diff().contains("+helloX"), "{}", plan.diff());

        let outcome = apply_plan(&plan, None, &cwd, &config).await;
        assert!(outcome.ok, "{}", outcome.output);
        assert_eq!(
            std::fs::read_to_string(cwd.join("note.txt")).unwrap(),
            "helloX"
        );
        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[tokio::test]
    async fn formatted_patch_ops_apply_the_preview_bytes_once() {
        let cwd = temp_cwd("format-patch-preview");
        std::fs::write(cwd.join("note.txt"), "hello\n").unwrap();
        let config = Config {
            formatter: FormatterConfig {
                command: Some("perl -pi -e 's/$/X/'".into()),
                extensions: vec!["txt".into()],
                timeout_secs: 30,
            }
            .into(),
            formatter_defaults: false,
            ..Config::default()
        };
        let ops = vec![PatchOp {
            path: cwd.join("note.txt"),
            label: "note.txt".into(),
            old: "hello\n".into(),
            new: "hello\n".into(),
            delete: false,
            move_to: None,
            move_label: None,
        }];
        let ops = format_patch_ops(ops, &cwd, &config).await;
        let diff = patch_diff(&ops, &config);
        assert!(diff.contains("+helloX"), "{diff}");
        assert!(!diff.contains("+helloXX"), "{diff}");

        let outcome = apply_patch_ops(&ops).await;
        assert!(outcome.ok, "{}", outcome.output);
        assert_eq!(
            std::fs::read_to_string(cwd.join("note.txt")).unwrap(),
            "helloX\n"
        );
        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[tokio::test]
    async fn formatter_uses_the_first_matching_entry() {
        let cwd = temp_cwd("formatter-order");
        let config = Config {
            formatter: vec![
                FormatterConfig {
                    command: Some("perl -pi -e 's/hello/FIRST/'".into()),
                    extensions: vec!["txt".into()],
                    timeout_secs: 30,
                },
                FormatterConfig {
                    command: Some("perl -pi -e 's/hello/SECOND/'".into()),
                    extensions: vec!["txt".into()],
                    timeout_secs: 30,
                },
                FormatterConfig {
                    command: Some("perl -pi -e 's/world/WORLD/'".into()),
                    extensions: vec!["md".into()],
                    timeout_secs: 30,
                },
            ]
            .into(),
            ..Config::default()
        };

        let outcome = execute(
            "apply_patch",
            &json!({"patchText": "*** Begin Patch\n*** Add File: note.txt\n+hello\n*** End Patch\n"}),
            &cwd,
            &config,
        )
        .await;
        assert!(outcome.ok, "{}", outcome.output);
        assert_eq!(
            std::fs::read_to_string(cwd.join("note.txt")).unwrap(),
            "FIRST\n"
        );

        let outcome = execute(
            "apply_patch",
            &json!({"patchText": "*** Begin Patch\n*** Add File: note.md\n+world\n*** End Patch\n"}),
            &cwd,
            &config,
        )
        .await;
        assert!(outcome.ok, "{}", outcome.output);
        assert_eq!(
            std::fs::read_to_string(cwd.join("note.md")).unwrap(),
            "WORLD\n"
        );

        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[test]
    fn paths_stay_inside_the_workspace() {
        let cwd = temp_cwd("paths");
        std::fs::create_dir_all(cwd.join("src")).unwrap();
        assert_eq!(
            resolve_path(&cwd, "src/main.rs").unwrap(),
            cwd.canonicalize().unwrap().join("src/main.rs")
        );
        assert!(resolve_path(&cwd, "../escape.rs").is_err());
        assert!(resolve_path(&cwd, "/etc/passwd").is_err());
        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[test]
    fn external_directory_opt_in_allows_escapes() {
        let cwd = temp_cwd("full-cwd");
        let outside = temp_cwd("full-target");
        std::fs::write(outside.join("note.txt"), "hello").unwrap();
        let raw = outside.join("note.txt").to_string_lossy().into_owned();
        assert!(resolve_path(&cwd, &raw).is_err());
        let config = with_full_path_access(&Config::default());
        assert_eq!(
            resolve_path_in(&cwd, &raw, &config).unwrap(),
            outside.join("note.txt").canonicalize().unwrap()
        );
        let _ = std::fs::remove_dir_all(&cwd);
        let _ = std::fs::remove_dir_all(&outside);

        let cwd = temp_cwd("external-cwd");
        let outside = temp_cwd("external-target");
        std::fs::write(outside.join("note.txt"), "hello").unwrap();
        let target = outside.join("note.txt");
        let raw = target.to_string_lossy().into_owned();

        assert!(resolve_path(&cwd, &raw).is_err());

        let mut config = Config::default();
        config.tools.external_directory = vec![outside
            .canonicalize()
            .unwrap()
            .to_string_lossy()
            .into_owned()];
        assert_eq!(
            resolve_path_in(&cwd, &raw, &config).unwrap(),
            target.canonicalize().unwrap()
        );

        // A sibling outside the allow-list is still rejected.
        let sibling = outside.with_file_name(format!(
            "{}-other",
            outside.file_name().unwrap().to_string_lossy()
        ));
        std::fs::create_dir_all(&sibling).unwrap();
        assert!(resolve_path_in(&cwd, sibling.join("x").to_str().unwrap(), &config).is_err());

        let _ = std::fs::remove_dir_all(&cwd);
        let _ = std::fs::remove_dir_all(&outside);
        let _ = std::fs::remove_dir_all(&sibling);
    }

    #[tokio::test]
    async fn apply_patch_writes_and_rejects_escapes() {
        let cwd = temp_cwd("rw");
        let config = Config::default();

        let wrote = execute(
            "apply_patch",
            &json!({"patchText": "*** Begin Patch\n*** Add File: sub/b.txt\n+hi\n*** End Patch\n"}),
            &cwd,
            &config,
        )
        .await;
        assert!(wrote.ok, "{}", wrote.output);
        assert_eq!(
            std::fs::read_to_string(cwd.join("sub/b.txt")).unwrap(),
            "hi\n"
        );

        let escaped = execute(
            "apply_patch",
            &json!({"patchText": "*** Begin Patch\n*** Add File: ../nope.txt\n+x\n*** End Patch\n"}),
            &cwd,
            &config,
        )
        .await;
        assert!(!escaped.ok);
        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[tokio::test]
    async fn plan_reports_a_unified_diff_and_hunks() {
        let cwd = temp_cwd("diff");
        let config = Config::default();
        std::fs::write(cwd.join("a.txt"), "one\ntwo\nthree\n").unwrap();

        let plan = build_plan(
            cwd.join("a.txt"),
            "a.txt".to_string(),
            "one\ntwo\nthree\n".to_string(),
            "one\nTWO\nthree\n".to_string(),
            &config,
        );
        let diff = plan.diff();
        assert!(diff.contains("--- a/a.txt"), "{diff}");
        assert!(diff.contains("+++ b/a.txt"), "{diff}");
        assert!(diff.contains("-two"), "{diff}");
        assert!(diff.contains("+TWO"), "{diff}");
        let hunks = plan.hunk_infos();
        assert_eq!(hunks.len(), 1, "{hunks:?}");
        assert!(hunks[0].header.starts_with("@@ -1,3 +1,3 @@"), "{hunks:?}");

        let added = build_plan(
            cwd.join("new.txt"),
            "new.txt".to_string(),
            String::new(),
            "hello\n".to_string(),
            &config,
        );
        assert!(added.diff().contains("+hello"), "{}", added.diff());

        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[tokio::test]
    async fn plan_applies_only_selected_hunks() {
        let cwd = temp_cwd("hunks");
        let config = Config::default();
        let original = "one\ntwo\nthree\nfour\nfive\nsix\nseven\neight\nnine\nten\neleven\ntwelve\nthirteen\nfourteen\nfifteen\nsixteen\nseventeen\neighteen\nnineteen\ntwenty\n";
        std::fs::write(cwd.join("a.txt"), original).unwrap();
        // Two edits separated by enough context to stay distinct hunks.
        let edited = "one\nTWO\nthree\nfour\nfive\nsix\nseven\neight\nnine\nten\neleven\ntwelve\nthirteen\nfourteen\nfifteen\nsixteen\nseventeen\nEIGHTEEN\nnineteen\ntwenty\n";
        let plan = build_plan(
            cwd.join("a.txt"),
            "a.txt".to_string(),
            original.to_string(),
            edited.to_string(),
            &config,
        );
        assert_eq!(plan.hunk_infos().len(), 2, "{:?}", plan.hunk_infos());

        // Selecting only the first hunk keeps the second edit out.
        let partial = plan.apply(Some(&[0]));
        assert!(partial.contains("TWO"), "{partial}");
        assert!(partial.contains("\neighteen\n"), "{partial}");
        assert!(!partial.contains("EIGHTEEN"), "{partial}");
        assert!(partial.ends_with("twenty\n"), "{partial}");

        // No selection (and an empty selection) means the whole change.
        assert_eq!(plan.apply(None), edited);
        assert_eq!(plan.apply(Some(&[])), edited);
        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[test]
    fn selected_hunks_span_files_and_fail_closed_on_bad_indexes() {
        let config = Config::default();
        let op = |path: &str, old: &str, new: &str| PatchOp {
            path: PathBuf::from(path),
            label: path.to_string(),
            old: old.to_string(),
            new: new.to_string(),
            delete: false,
            move_to: None,
            move_label: None,
        };
        let original = "one\ntwo\nthree\nfour\nfive\nsix\nseven\neight\nnine\nten\neleven\ntwelve\nthirteen\nfourteen\nfifteen\nsixteen\nseventeen\neighteen\nnineteen\ntwenty\n";
        let edited = original
            .replace("two", "TWO")
            .replace("eighteen", "EIGHTEEN");
        let ops = vec![
            op("/w/a.txt", original, &edited),
            op("/w/b.txt", "x\ny\n", "X\nY\n"),
        ];
        let hunks = patch_hunks(&ops, &config);
        assert_eq!(hunks.len(), 3, "{hunks:?}");
        assert_eq!(hunks[0].path.as_deref(), Some("/w/a.txt"));

        // Keep only the first hunk of a.txt: b.txt is left untouched and the
        // second edit in a.txt reverts to the original line.
        let selected = select_patch_ops(&ops, &[0], &config).expect("selection");
        assert_eq!(selected.len(), 1);
        assert!(selected[0].new.contains("TWO"));
        assert!(!selected[0].new.contains("EIGHTEEN"));

        // Keeping every hunk is the whole patch.
        assert_eq!(
            select_patch_ops(&ops, &[0, 1, 2], &config)
                .expect("selection")
                .len(),
            2
        );
        // An index the card never offered is refused, not ignored.
        assert!(select_patch_ops(&ops, &[3], &config).is_err());
        // An empty selection means the caller asked for the whole change.
        assert_eq!(
            select_patch_ops(&ops, &[], &config)
                .expect("selection")
                .len(),
            2
        );
    }

    #[tokio::test]
    async fn plan_detects_a_changed_file() {
        let cwd = temp_cwd("guard");
        let config = Config::default();
        std::fs::write(cwd.join("a.txt"), "one").unwrap();
        let plan = build_plan(
            cwd.join("a.txt"),
            "a.txt".to_string(),
            "one".to_string(),
            "two".to_string(),
            &config,
        );
        assert!(plan.verify_unchanged().await.is_ok());

        std::fs::write(cwd.join("a.txt"), "external").unwrap();
        assert!(plan.verify_unchanged().await.is_err());

        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[tokio::test]
    async fn command_captures_output_and_exit_status() {
        let cwd = temp_cwd("cmd");
        let config = Config::default();
        let ok = execute(
            "exec_command",
            &json!({"command": "printf hi"}),
            &cwd,
            &config,
        )
        .await;
        assert!(ok.ok);
        assert_eq!(ok.output, "hi");

        let failed = execute(
            "exec_command",
            &json!({"command": "echo oops >&2; exit 3"}),
            &cwd,
            &config,
        )
        .await;
        assert!(failed.ok);
        assert!(failed.output.contains("[stderr]"));
        assert!(failed.output.contains("exit status: 3"));
        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[tokio::test]
    async fn sandbox_off_runs_directly() {
        let cwd = temp_cwd("sandbox-off");
        let mut config = Config::default();
        config.tools.sandbox = SandboxMode::Off;
        let out = execute(
            "exec_command",
            &json!({"command": "printf hi"}),
            &cwd,
            &config,
        )
        .await;
        assert!(out.ok);
        assert_eq!(out.output, "hi");
        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[test]
    fn exec_command_options_and_escalation_notices() {
        let args = json!({
            "cmd": "ls",
            "shell": "/bin/bash",
            "login": false,
            "tty": true,
            "sandbox_permissions": "with_additional_permissions",
            "additional_permissions": {
                "network": {"enabled": true},
                "file_system": {"read": ["/srv/data"], "write": ["/tmp/out"]}
            },
            "justification": "needs the dataset"
        });
        let options = command_options(&args);
        assert_eq!(options.shell, Some("/bin/bash"));
        assert_eq!(options.login, Some(false));
        assert!(options.tty);
        assert!(!options.escalated);
        assert_eq!(options.additional_read, vec!["/srv/data".to_string()]);
        assert_eq!(options.additional_write, vec!["/tmp/out".to_string()]);
        assert!(options.additional_network);
        assert_eq!(
            escalation_reason(&args).as_deref(),
            Some("command asks for additional permissions: needs the dataset")
        );

        // A plain command needs no special approval.
        assert_eq!(command_options(&json!({"cmd": "ls"})).login, None);
        assert!(escalation_reason(&json!({"cmd": "ls"})).is_none());
        assert_eq!(
            escalation_reason(&json!({"cmd": "ls", "sandbox_permissions": "require_escalated"}))
                .as_deref(),
            Some("command asks to run outside the sandbox")
        );
        assert!(
            escalation_reason(&json!({"cmd": "ls", "sandbox_permissions": "use_default"}))
                .is_none()
        );
    }

    #[test]
    fn command_plan_uses_a_login_shell_unless_told_otherwise() {
        let cwd = temp_cwd("plan-shell");
        let mut config = Config::default();
        config.tools.sandbox = SandboxMode::Off;
        let login = json!({"cmd": "printf hi", "shell": "/bin/bash"});
        let plan = command_plan_with(
            "printf hi",
            None,
            &cwd,
            None,
            &config,
            command_options(&login),
        )
        .expect("plan");
        assert_eq!(plan.program, "/bin/bash");
        assert_eq!(
            plan.args,
            vec![std::ffi::OsString::from("-lc"), "printf hi".into()]
        );

        let plain = json!({"cmd": "printf hi", "shell": "/bin/sh", "login": false});
        let plan = command_plan_with(
            "printf hi",
            None,
            &cwd,
            None,
            &config,
            command_options(&plain),
        )
        .expect("plan");
        assert_eq!(
            plan.args,
            vec![std::ffi::OsString::from("-c"), "printf hi".into()]
        );

        // require_escalated always skips bwrap, even when the sandbox is on.
        config.tools.sandbox = SandboxMode::Auto;
        let escalated = json!({"cmd": "printf hi", "sandbox_permissions": "require_escalated"});
        let plan = command_plan_with(
            "printf hi",
            None,
            &cwd,
            None,
            &config,
            command_options(&escalated),
        )
        .expect("plan");
        assert_ne!(plan.program, "bwrap");
        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[test]
    fn command_plan_removes_denied_environment_names() {
        let cwd = temp_cwd("plan-env");
        let mut config = Config::default();
        config.tools.sandbox = SandboxMode::Off;
        config.tools.env_deny = vec!["PA*".to_string(), "*_TOKEN".to_string()];
        let plan = command_plan("printf hi", None, &cwd, None, &config).expect("plan");
        assert!(
            plan.env_remove
                .iter()
                .any(|key| key.to_string_lossy().eq_ignore_ascii_case("PATH")),
            "{:?}",
            plan.env_remove
        );
        assert!(env_denied(
            &["*_TOKEN".to_string()],
            std::ffi::OsStr::new("gh_token")
        ));
        assert!(!env_denied(
            &["*_TOKEN".to_string()],
            std::ffi::OsStr::new("TOKENIZER")
        ));
        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[tokio::test]
    async fn sandbox_keeps_writes_inside_the_workspace() {
        if !sandbox::bwrap_available() {
            return;
        }
        let cwd = temp_cwd("sandbox");
        let config = Config::default();
        let marker = std::env::temp_dir().join(format!("eix-sandbox-{}.txt", std::process::id()));
        let _ = std::fs::remove_file(&marker);

        let inside = execute(
            "exec_command",
            &json!({"command": "touch inside.txt"}),
            &cwd,
            &config,
        )
        .await;
        assert!(inside.ok, "{}", inside.output);
        assert!(cwd.join("inside.txt").exists());

        // Inside the sandbox `/tmp` is a private tmpfs, so this write must not
        // reach the host even though the command appears to succeed.
        let outside = execute(
            "exec_command",
            &json!({"command": format!("touch {}", marker.display())}),
            &cwd,
            &config,
        )
        .await;
        assert!(outside.ok, "{}", outside.output);
        assert!(!marker.exists(), "sandbox leaked {}", marker.display());

        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[tokio::test]
    async fn sandbox_masks_deny_globs_protected_symlinks_and_missing_targets() {
        if !sandbox::bwrap_available() {
            return;
        }
        let cwd = temp_cwd("sandbox-hardening");
        std::fs::write(cwd.join("secret.env"), "TOKEN").unwrap();
        std::fs::write(cwd.join("missing.pem"), "KEY").unwrap();
        std::fs::create_dir_all(cwd.join("private")).unwrap();
        std::fs::write(cwd.join("private/data"), "HIDDEN").unwrap();
        let real = cwd.join("real-git");
        std::fs::create_dir_all(&real).unwrap();
        std::fs::write(real.join("config"), "PROTECTED").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&real, cwd.join(".git")).unwrap();

        let mut config = Config::default();
        config.tools.sandbox_deny_globs = vec!["*.env".into(), "private".into()];
        config.tools.sandbox_protected_paths.push(".env".into());

        // Denied file: mounted over /dev/null, so reading yields nothing.
        let env = execute(
            "exec_command",
            &json!({"command": "cat secret.env"}),
            &cwd,
            &config,
        )
        .await;
        assert!(!env.output.contains("TOKEN"), "{}", env.output);
        let private = execute(
            "exec_command",
            &json!({"command": "cat private/data"}),
            &cwd,
            &config,
        )
        .await;
        assert!(!private.output.contains("HIDDEN"), "{}", private.output);

        // A protected symlink cannot be used as a mount point; its target is
        // masked instead, hiding the protected content.
        let git = execute(
            "exec_command",
            &json!({"command": "cat .git/config"}),
            &cwd,
            &config,
        )
        .await;
        assert!(!git.output.contains("PROTECTED"), "{}", git.output);

        // Missing protected paths are masked by a temporary placeholder that
        // is removed from the host after bwrap reports setup complete. Inside
        // the sandbox the path exists but cannot be written.
        let missing_file = execute(
            "exec_command",
            &json!({"command": "(printf x > .env) 2>/dev/null && echo WROTE || echo NOWRITE; cat .env"}),
            &cwd,
            &config,
        )
        .await;
        assert!(
            missing_file.output.contains("NOWRITE"),
            "{}",
            missing_file.output
        );
        assert!(
            !missing_file.output.contains("WROTE"),
            "{}",
            missing_file.output
        );
        assert!(!cwd.join(".env").exists(), "placeholder leaked on host");
        // The default protected `.git` is not missing here (it is a symlink);
        // test a missing protected directory too.
        let missing_dir = temp_cwd("sandbox-missing-git");
        let build = execute(
            "exec_command",
            &json!({"command": "(mkdir .git) 2>/dev/null && echo MADE || echo BLOCKED"}),
            &missing_dir,
            &config,
        )
        .await;
        assert!(build.output.contains("BLOCKED"), "{}", build.output);
        assert!(
            !missing_dir.join(".git").exists(),
            "directory placeholder leaked"
        );

        let _ = std::fs::remove_dir_all(&cwd);
        let _ = std::fs::remove_dir_all(&missing_dir);
    }

    #[tokio::test]
    async fn sandbox_tty_keeps_seccomp_and_cleans_placeholders() {
        if !sandbox::bwrap_available() || sandbox::seccomp_filter().is_none() {
            return;
        }
        if std::process::Command::new("python3")
            .arg("--version")
            .output()
            .is_err()
        {
            return;
        }
        let cwd = temp_cwd("sandbox-tty");
        let mut config = Config::default();
        config.tools.sandbox_protected_paths.push(".env".into());
        let probe = "python3 -c 'import ctypes; libc=ctypes.CDLL(None,use_errno=True); ctypes.set_errno(0); libc.syscall(425,0,0,0); print(\"io_uring errno\", ctypes.get_errno())'";
        let out = execute(
            "exec_command",
            &json!({"command": probe, "tty": true}),
            &cwd,
            &config,
        )
        .await;
        assert!(out.ok, "{}", out.output);
        assert!(
            out.output.contains("io_uring errno 1"),
            "seccomp must survive the script tty wrapper: {}",
            out.output
        );
        assert!(
            !cwd.join(".env").exists(),
            "placeholder leaked through tty path"
        );
        assert!(
            !cwd.join(".git").exists(),
            "directory placeholder leaked through tty path"
        );
        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[tokio::test]
    async fn sandbox_runs_in_the_requested_subdirectory() {
        if !sandbox::bwrap_available() {
            return;
        }
        let cwd = temp_cwd("sandbox-cwd");
        std::fs::create_dir_all(cwd.join("sub")).unwrap();
        std::fs::write(cwd.join("sub/marker.txt"), "x").unwrap();
        let out = execute(
            "exec_command",
            &json!({"command": "cat marker.txt", "cwd": "sub"}),
            &cwd,
            &Config::default(),
        )
        .await;
        assert!(out.ok, "{}", out.output);
        assert_eq!(out.output, "x");
        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[test]
    fn linked_worktree_git_metadata_is_mounted() {
        if !sandbox::bwrap_available() {
            return;
        }
        let base = temp_cwd("worktree-git");
        let root = base.join("worktree");
        let sub = root.join("go");
        let git_dir = base.join("repo/.git/worktrees/example");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::create_dir_all(&git_dir).unwrap();
        std::fs::write(
            root.join(".git"),
            format!("gitdir: {}\n", git_dir.display()),
        )
        .unwrap();

        assert_eq!(
            worktree_git_dir(&root),
            Some(git_dir.canonicalize().unwrap())
        );
        let plan = command_plan(
            "git status --short",
            None,
            &sub,
            Some(&root),
            &Config::default(),
        )
        .unwrap();
        let args: Vec<String> = plan
            .args
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        let real_root = root.canonicalize().unwrap().to_string_lossy().into_owned();
        let real_git = git_dir
            .canonicalize()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let real_sub = sub.canonicalize().unwrap().to_string_lossy().into_owned();
        assert!(
            args.windows(2).any(|pair| pair == ["--bind", &real_root]),
            "{args:?}"
        );
        assert!(
            args.windows(2).any(|pair| pair == ["--bind", &real_git]),
            "{args:?}"
        );
        assert!(
            args.windows(2).any(|pair| pair == ["--chdir", &real_sub]),
            "{args:?}"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn sandbox_git_works_in_a_linked_worktree_subdirectory() {
        if !sandbox::bwrap_available()
            || std::process::Command::new("git")
                .arg("--version")
                .output()
                .is_err()
        {
            return;
        }
        let base = temp_cwd("sandbox-git-worktree");
        let repo = base.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .args(args)
                .current_dir(&repo)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        git(&["init", "-q"]);
        std::fs::write(repo.join("README"), "x").unwrap();
        git(&["add", "README"]);
        git(&[
            "-c",
            "user.name=eix",
            "-c",
            "user.email=eix@example.invalid",
            "commit",
            "-qm",
            "init",
        ]);
        let worktree = base.join("worktree");
        git(&[
            "worktree",
            "add",
            "-q",
            "-b",
            "sandbox-test",
            worktree.to_str().unwrap(),
        ]);
        let sub = worktree.join("go");
        std::fs::create_dir_all(&sub).unwrap();

        let out = execute_in(
            "exec_command",
            &json!({"command": "git status --short"}),
            &sub,
            &Config::default(),
            None,
            Some(&worktree),
            false,
        )
        .await;
        assert!(out.ok, "{}", out.output);
        assert!(
            !out.output.contains("not a valid repository"),
            "{}",
            out.output
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn tool_specs_cover_every_definition_and_keep_policy_consistent() {
        let definitions = definitions()
            .iter()
            .cloned()
            .chain(optional_definitions().iter().cloned())
            // Coordinator schemas are definitions too, just never sent to a
            // session that cannot call them. Leaving them out would let a spec
            // and its schema drift apart unnoticed.
            .chain(coordinator_only_definitions())
            .collect::<Vec<_>>();
        for tool in &definitions {
            let name = tool.function.name.as_str();
            assert!(is_known(name), "{name} has no ToolSpec");
        }
        for spec in TOOL_SPECS {
            assert!(
                definitions
                    .iter()
                    .any(|tool| tool.function.name == spec.name),
                "{} has a ToolSpec but no definition",
                spec.name
            );
            assert!(
                !(spec.parallel_safe && hard_mutating(spec.name)),
                "{} cannot be both mutating and parallel-safe",
                spec.name
            );
        }
        // The derived list agrees with the table.
        for tool in subagent_definitions(true).iter() {
            let name = tool.function.name.as_str();
            assert!(spec(name).is_some_and(|spec| spec.subagent_allowed));
        }
        // Children may write (the daemon serializes them), but nested agents,
        // interactive questions and worktree integration stay parent-only.
        for name in [
            "apply_patch",
            "write_stdin",
            "exec_command",
            "use_skill",
            "update_plan",
            "tool_search",
        ] {
            assert!(
                subagent_definitions(true)
                    .iter()
                    .any(|tool| tool.function.name == name),
                "{name} is missing from the sub-agent tool list"
            );
        }
        for name in [
            "spawn_agent",
            "request_user_input",
            "ready",
            "memory",
            "view_image",
            "web_fetch",
            "web_search",
            "get_context_remaining",
            "list_agents",
            "followup_task",
            "new_context",
            "mcp_list_resources",
        ] {
            assert!(
                subagent_definitions(true)
                    .iter()
                    .all(|tool| tool.function.name != name),
                "{name} must stay parent-only"
            );
        }
        for spec in TOOL_SPECS {
            assert_eq!(parallel_safe(spec.name), spec.parallel_safe);
        }
        for name in [
            "memory",
            "view_image",
            "web_fetch",
            "web_search",
            "lsp",
            "get_context_remaining",
        ] {
            assert!(subagent_allowed(name));
            assert!(optional_definitions()
                .iter()
                .any(|tool| tool.function.name == name));
        }
    }

    #[tokio::test]
    async fn exec_command_cancellation_kills_the_process() {
        let cwd = temp_cwd("cancel-command");
        let cancel = crate::cancel::Cancel::new();
        let task = {
            let cwd = cwd.clone();
            let cancel = Arc::clone(&cancel);
            tokio::spawn(async move {
                let config = Config {
                    tools: eix_core::ToolsConfig {
                        command_timeout_secs: 30,
                        ..eix_core::ToolsConfig::default()
                    },
                    ..Config::default()
                };
                execute_with_cancel(
                    "exec_command",
                    &json!({"command": "sleep 30"}),
                    &cwd,
                    &config,
                    Some(cancel.as_ref()),
                )
                .await
            })
        };
        tokio::time::sleep(Duration::from_millis(100)).await;
        cancel.cancel();
        let outcome = tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("cancelled command must not wait for the timeout")
            .expect("task panicked");
        assert!(!outcome.ok, "{}", outcome.output);
        assert!(outcome.output.contains("cancelled"), "{}", outcome.output);
        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[test]
    fn summaries_name_the_target() {
        assert_eq!(
            summarize("view_image", &json!({"path": "docs/a.png"})),
            "view_image docs/a.png"
        );
        assert!(summarize("exec_command", &json!({"cmd": "rg TODO"})).starts_with("exec_command:"));
        assert_eq!(
            summarize(
                "apply_patch",
                &json!({"patchText": "*** Begin Patch\n*** Update File: a.rs\n*** End Patch"})
            ),
            "apply_patch (1 file)"
        );
        assert!(
            summarize("plugin__acme__deploy", &json!({"env": "prod"})).contains("\"env\":\"prod\"")
        );
        assert!(is_known("request_user_input"));
        assert!(is_known("update_plan"));
        assert!(is_known("tool_search"));
        assert!(is_known("apply_patch"));
        assert_eq!(
            summarize(
                "followup_task",
                &json!({"agent_id": "abcdef123456", "prompt": "x"})
            ),
            "followup_task abcdef123456"
        );
        assert_eq!(summarize("list_agents", &json!({})), "list_agents");
        assert_eq!(summarize("new_context", &json!({})), "new_context");
        assert!(hard_mutating("apply_patch"));
        assert!(hard_mutating("write_stdin"));
        assert!(!hard_mutating("exec_command"));
        assert!(!hard_mutating("view_image"));
    }

    #[test]
    fn goal_tools_are_registered_with_their_required_parameters() {
        let definitions = definitions();
        let find = |name: &str| {
            definitions
                .iter()
                .find(|tool| tool.function.name == name)
                .unwrap_or_else(|| panic!("{name} is missing from the tool table"))
        };
        for name in ["goals_get_goal", "goals_create_goal", "goals_update_goal"] {
            assert!(is_known(name), "{name} has no ToolSpec");
        }
        // `goals_get_goal` takes no required argument.
        let get = find("goals_get_goal");
        assert!(get.function.parameters.get("required").is_none(), "{get:?}");
        // `goals_create_goal` requires `objective`.
        let create = find("goals_create_goal");
        assert_eq!(
            create.function.parameters["required"],
            json!(["objective"]),
            "{create:?}"
        );
        assert_eq!(
            create.function.parameters["properties"]["objective"]["type"],
            "string"
        );
        // `goals_update_goal` lists objective and status and requires one at call time.
        let update = find("goals_update_goal");
        let properties = update.function.parameters["properties"]
            .as_object()
            .expect("update goal properties");
        for field in ["objective", "status"] {
            assert!(properties.contains_key(field), "{field} missing");
        }
        assert_eq!(properties["status"]["enum"].as_array().unwrap().len(), 3);

        // Summaries name the target the approval card would show.
        assert_eq!(summarize("goals_get_goal", &json!({})), "goals_get_goal");
        assert_eq!(
            summarize("goals_create_goal", &json!({"objective": "ship it"})),
            "goals_create_goal: ship it"
        );
        assert_eq!(
            summarize("goals_update_goal", &json!({"status": "complete"})),
            "goals_update_goal status=complete"
        );
    }

    #[test]
    fn request_user_input_parses_questions_and_rejects_bad_input() {
        let questions = request_user_input_args(&json!({
            "questions": [{
                "id": "store",
                "header": "Store",
                "question": "Which store?",
                "options": [
                    {"label": "SQLite", "description": "embedded"},
                    {"label": "Postgres", "description": "server"}
                ]
            }]
        }))
        .expect("valid args");
        assert_eq!(questions.len(), 1);
        assert_eq!(questions[0].id, "store");
        assert_eq!(questions[0].header, "Store");
        assert_eq!(questions[0].options[0].label, "SQLite");
        assert_eq!(
            questions[0].options[0].description.as_deref(),
            Some("embedded")
        );

        // Missing fields, duplicate ids, too few/many options and empty
        // questions all fail.
        let question = json!({
            "id": "q",
            "header": "Q",
            "question": "Pick",
            "options": [{"label": "a", "description": "x"}, {"label": "b", "description": "y"}]
        });
        assert!(request_user_input_args(&json!({"questions": []})).is_err());
        assert!(request_user_input_args(
            &json!({"questions": [question.clone(), question.clone()]})
        )
        .is_err());
        assert!(request_user_input_args(&json!({
            "questions": [{"id": "q", "header": "Q", "question": "Pick", "options": [{"label": "a", "description": "x"}]}]
        }))
        .is_err());
        assert!(request_user_input_args(&json!({
            "questions": [{"id": "q", "header": "Q", "question": "  ", "options": [
                {"label": "a", "description": "x"}, {"label": "b", "description": "y"}
            ]}]
        }))
        .is_err());
    }

    #[tokio::test]
    async fn apply_patch_adds_and_updates_multiple_files() {
        let cwd = temp_cwd("patch");
        std::fs::write(cwd.join("a.txt"), "one\ntwo\nthree\n").unwrap();
        let config = Config::default();
        let text = "\
*** Begin Patch
*** Update File: a.txt
@@
 one
-two
+TWO
 three
*** Add File: sub/b.txt
+hello
*** End Patch
";
        let preview = patch_preview(text, &cwd, &config).await.expect("preview");
        assert!(preview.contains("-two"), "{preview}");
        assert!(preview.contains("+TWO"), "{preview}");
        assert!(preview.contains("+hello"), "{preview}");

        let applied = execute("apply_patch", &json!({"patchText": text}), &cwd, &config).await;
        assert!(applied.ok, "{}", applied.output);
        assert_eq!(
            std::fs::read_to_string(cwd.join("a.txt")).unwrap(),
            "one\nTWO\nthree\n"
        );
        assert_eq!(
            std::fs::read_to_string(cwd.join("sub/b.txt")).unwrap(),
            "hello\n"
        );

        let missing = execute(
            "apply_patch",
            &json!({"patchText": "*** Begin Patch\n*** Update File: a.txt\n@@\n-nope\n+x\n*** End Patch\n"}),
            &cwd,
            &config,
        )
        .await;
        assert!(!missing.ok);
        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[tokio::test]
    async fn apply_patch_merges_repeated_updates_for_one_file() {
        let cwd = temp_cwd("patch-merge");
        std::fs::write(cwd.join("a.txt"), "one\ntwo\nthree\n").unwrap();
        let config = Config::default();
        let text = "\
*** Begin Patch
*** Update File: a.txt
@@
 one
-two
+TWO
*** Update File: a.txt
@@
-TWO
+2
 three
*** End Patch
";
        let applied = execute("apply_patch", &json!({"patchText": text}), &cwd, &config).await;
        assert!(applied.ok, "{}", applied.output);
        assert_eq!(
            std::fs::read_to_string(cwd.join("a.txt")).unwrap(),
            "one\n2\nthree\n"
        );
        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[tokio::test]
    async fn apply_patch_accepts_headers_without_a_space() {
        let cwd = temp_cwd("patch-no-space");
        std::fs::write(cwd.join("a.txt"), "one\ntwo\n").unwrap();
        let config = Config::default();
        let text = "\
*** Begin Patch
*** Update File:a.txt
@@
-two
+TWO
*** Add File:note.txt
+hi
*** End Patch
";
        let applied = execute("apply_patch", &json!({"patchText": text}), &cwd, &config).await;
        assert!(applied.ok, "{}", applied.output);
        assert_eq!(
            std::fs::read_to_string(cwd.join("a.txt")).unwrap(),
            "one\nTWO\n"
        );
        assert_eq!(
            std::fs::read_to_string(cwd.join("note.txt")).unwrap(),
            "hi\n"
        );
        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[tokio::test]
    async fn apply_patch_miss_reports_nearest_context() {
        let cwd = temp_cwd("patch-hint");
        std::fs::write(cwd.join("a.txt"), "alpha\nbeta\ngamma\n").unwrap();
        let config = Config::default();
        let text = "\
*** Begin Patch
*** Update File: a.txt
@@
-Beta
+BETA
*** End Patch
";
        let failed = execute("apply_patch", &json!({"patchText": text}), &cwd, &config).await;
        assert!(!failed.ok, "{}", failed.output);
        assert!(failed.output.contains("nearest lines"), "{}", failed.output);
        assert!(failed.output.contains("2: beta"), "{}", failed.output);
        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[test]
    fn capped_output_says_where_to_continue() {
        let text: String = (1..=50).map(|n| format!("line {n}\n")).collect();
        let capped = cap_output(text, 100);
        assert!(capped.starts_with("line 1\n"), "{capped}");
        assert!(capped.contains("line 50"), "{capped}");
        assert!(capped.contains("truncated in the middle"), "{capped}");
        assert!(capped.contains("Read only the missing range"), "{capped}");
        assert!(!capped.contains("line 25"), "{capped}");

        // A single over-long line still keeps both ends; it just has no line
        // boundary from which to resume.
        let one_line = cap_output("x".repeat(200), 50);
        assert!(one_line.starts_with("xxxxx"), "{one_line}");
        assert!(one_line.ends_with("xxxxx"), "{one_line}");
        assert!(one_line.contains("truncated in the middle"), "{one_line}");
    }

    #[test]
    fn binary_output_is_detected() {
        assert!(!looks_binary("plain text\n"));
        assert!(!looks_binary(""));
        assert!(looks_binary("\u{7f}ELF\u{0}\u{0}\u{0}"));
        // Isolated replacement glyphs from a split UTF-8 sequence are fine.
        assert!(!looks_binary("hello \u{FFFD} world, mostly text"));
        assert!(looks_binary(&"\u{FFFD}".repeat(64)));
    }
    /// Apply a patch through the tool with a default config.
    async fn apply_text(text: &str, cwd: &std::path::Path) -> ToolOutcome {
        execute(
            "apply_patch",
            &json!({"patchText": text}),
            cwd,
            &Config::default(),
        )
        .await
    }

    #[tokio::test]
    async fn apply_patch_refuses_a_duplicated_context_block() {
        let cwd = temp_cwd("patch-ambiguous");
        std::fs::write(
            cwd.join("a.txt"),
            "start\nsame\nend\nmiddle\nsame\nend\ntail\n",
        )
        .unwrap();
        let before = std::fs::read_to_string(cwd.join("a.txt")).unwrap();
        let text = "\
*** Begin Patch
*** Update File: a.txt
@@
-same
-end
+SAME
+END
*** End Patch
";
        let refused = apply_text(text, &cwd).await;
        assert!(
            !refused.ok,
            "an ambiguous hunk must not apply: {}",
            refused.output
        );
        assert!(
            refused.output.contains("a.txt"),
            "the error names the file: {}",
            refused.output
        );
        assert!(
            refused.output.contains("matches 2 places (lines 2, 5)"),
            "the error names every candidate: {}",
            refused.output
        );
        assert!(
            refused.output.contains("add more surrounding context"),
            "the error says how to fix it: {}",
            refused.output
        );
        assert!(
            refused.output.contains("'*** End of File'"),
            "the error offers the anchor: {}",
            refused.output
        );
        assert_eq!(
            std::fs::read_to_string(cwd.join("a.txt")).unwrap(),
            before,
            "the file must be untouched"
        );
        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[tokio::test]
    async fn apply_patch_still_applies_a_unique_context_block() {
        let cwd = temp_cwd("patch-unique");
        std::fs::write(
            cwd.join("a.txt"),
            "start\nsame\nend\nmiddle\nother\nend\ntail\n",
        )
        .unwrap();
        let text = "\
*** Begin Patch
*** Update File: a.txt
@@
-same
-end
+SAME
+END
*** End Patch
";
        let applied = apply_text(text, &cwd).await;
        assert!(applied.ok, "{}", applied.output);
        assert_eq!(
            std::fs::read_to_string(cwd.join("a.txt")).unwrap(),
            "start\nSAME\nEND\nmiddle\nother\nend\ntail\n"
        );
        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[tokio::test]
    async fn a_multi_file_patch_writes_nothing_when_one_file_does_not_fit() {
        let cwd = temp_cwd("patch-atomic-fail");
        std::fs::write(cwd.join("a.txt"), "one\ntwo\n").unwrap();
        std::fs::write(cwd.join("b.txt"), "alpha\nbeta\n").unwrap();
        let first_before = std::fs::read_to_string(cwd.join("a.txt")).unwrap();
        let second_before = std::fs::read_to_string(cwd.join("b.txt")).unwrap();
        let text = "\
*** Begin Patch
*** Update File: a.txt
@@
-one
+ONE
*** Update File: b.txt
@@
-not-in-this-file
+nope
*** Add File: c.txt
+new
*** End Patch
";
        let refused = apply_text(text, &cwd).await;
        assert!(!refused.ok, "{}", refused.output);
        assert!(
            refused.output.contains("b.txt") && refused.output.contains("hunk 1"),
            "the error names the failing file and hunk: {}",
            refused.output
        );
        assert_eq!(
            std::fs::read_to_string(cwd.join("a.txt")).unwrap(),
            first_before,
            "the first file must not be written"
        );
        assert_eq!(
            std::fs::read_to_string(cwd.join("b.txt")).unwrap(),
            second_before,
            "the failing file must be untouched"
        );
        assert!(
            !cwd.join("c.txt").exists(),
            "later additions in the same patch must not be written either"
        );
        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[tokio::test]
    async fn a_multi_file_patch_where_every_hunk_fits_writes_all_of_them() {
        let cwd = temp_cwd("patch-atomic-ok");
        std::fs::write(cwd.join("a.txt"), "one\ntwo\n").unwrap();
        std::fs::write(cwd.join("b.txt"), "alpha\nbeta\n").unwrap();
        let text = "\
*** Begin Patch
*** Update File: a.txt
@@
-one
+ONE
*** Update File: b.txt
@@
-alpha
+ALPHA
*** Add File: c.txt
+new
*** End Patch
";
        let applied = apply_text(text, &cwd).await;
        assert!(applied.ok, "{}", applied.output);
        assert_eq!(
            std::fs::read_to_string(cwd.join("a.txt")).unwrap(),
            "ONE\ntwo\n"
        );
        assert_eq!(
            std::fs::read_to_string(cwd.join("b.txt")).unwrap(),
            "ALPHA\nbeta\n"
        );
        assert_eq!(std::fs::read_to_string(cwd.join("c.txt")).unwrap(), "new\n");
        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[tokio::test]
    async fn move_add_and_delete_still_work_inside_a_multi_file_patch() {
        let cwd = temp_cwd("patch-move-multi");
        std::fs::write(cwd.join("a.txt"), "old\nkeep\n").unwrap();
        std::fs::write(cwd.join("gone.txt"), "bye\n").unwrap();
        let text = "\
*** Begin Patch
*** Update File: a.txt
*** Move to: moved.txt
@@
-old
+new
*** Add File: added.txt
+hi
*** Delete File: gone.txt
*** End Patch
";
        let applied = apply_text(text, &cwd).await;
        assert!(applied.ok, "{}", applied.output);
        assert!(!cwd.join("a.txt").exists(), "the source moved away");
        assert_eq!(
            std::fs::read_to_string(cwd.join("moved.txt")).unwrap(),
            "new\nkeep\n"
        );
        assert_eq!(
            std::fs::read_to_string(cwd.join("added.txt")).unwrap(),
            "hi\n"
        );
        assert!(!cwd.join("gone.txt").exists(), "the delete applied");
        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[tokio::test]
    async fn apply_patch_accepts_a_code_fence_wrapper() {
        let cwd = temp_cwd("patch-fence");
        let text = "\
```diff
*** Begin Patch
*** Add File: fenced.txt
+ok
*** End Patch
```";
        let applied = apply_text(text, &cwd).await;
        assert!(applied.ok, "{}", applied.output);
        assert_eq!(
            std::fs::read_to_string(cwd.join("fenced.txt")).unwrap(),
            "ok\n"
        );
        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[tokio::test]
    async fn a_hunk_that_only_fits_after_trim_still_applies() {
        let cwd = temp_cwd("patch-trim-tier");
        std::fs::write(cwd.join("a.txt"), "one\n  two  \nthree\n").unwrap();
        let text = "\
*** Begin Patch
*** Update File: a.txt
@@
-two
+TWO
*** End Patch
";
        let applied = apply_text(text, &cwd).await;
        assert!(
            applied.ok,
            "the trim tier must still match: {}",
            applied.output
        );
        assert_eq!(
            std::fs::read_to_string(cwd.join("a.txt")).unwrap(),
            "one\nTWO\nthree\n"
        );
        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[tokio::test]
    async fn the_ambiguity_error_quotes_one_line_duplicates_too() {
        let cwd = temp_cwd("patch-ambiguous-single");
        std::fs::write(cwd.join("a.txt"), "x\nsame\nx\nsame\nx\n").unwrap();
        let text = "\
*** Begin Patch
*** Update File: a.txt
@@
-same
+other
*** End Patch
";
        let refused = apply_text(text, &cwd).await;
        assert!(!refused.ok, "{}", refused.output);
        assert!(
            refused.output.contains("lines 2, 4"),
            "one-line context is as ambiguous as a block: {}",
            refused.output
        );
        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[test]
    fn tool_policy_has_one_row_per_schema() {
        // Every schema a session can see must come from the one policy table;
        // a typo here silently hides a tool from one session kind only.
        let mut seen = std::collections::HashSet::new();
        for spec in TOOL_SPECS {
            assert!(!spec.name.is_empty());
            assert!(seen.insert(spec.name), "duplicate spec for {}", spec.name);
            assert!(
                !(spec.parallel_safe && spec.hard_mutating),
                "{} mutates and joined a read segment",
                spec.name
            );
        }
        for tool in definitions().iter() {
            let name = tool.function.name.as_str();
            assert!(is_known(name), "{name} has a schema but no spec");
            assert!(
                !is_coordinator_only(name),
                "{name} is coordinator-only but leaked into the base list"
            );
        }
        for tool in coordinator_only_definitions().iter() {
            let name = tool.function.name.as_str();
            assert!(
                is_known(name),
                "{name} has a coordinator schema but no spec"
            );
            assert!(is_coordinator_only(name), "{name} is not coordinator-only");
        }
        for spec in TOOL_SPECS
            .iter()
            .filter(|spec| spec.face == ToolFace::Shared)
        {
            assert!(
                definitions()
                    .iter()
                    .any(|tool| tool.function.name == spec.name),
                "shared tool {} has no base schema",
                spec.name
            );
        }
    }

    #[test]
    fn coordinator_chat_and_optional_policy_stay_consistent() {
        for spec in TOOL_SPECS {
            let tool = spec.name;
            if spec.face == ToolFace::CoordinatorOnly {
                assert!(
                    !spec.optional,
                    "{tool} cannot be deferred and coordinator-only"
                );
                assert!(!spec.chat, "{tool} cannot be chat and coordinator-only");
            }
            if spec.optional {
                assert!(
                    !spec.hard_mutating,
                    "{tool} is optional and mutating; discovery would bypass a hard gate"
                );
            }
            if spec.chat {
                assert!(!spec.hard_mutating, "{tool} is chat and mutating");
            }
        }
    }

    #[test]
    fn time_and_wait_tools_are_registered_with_required_parameters() {
        let definitions = definitions();
        let find = |name: &str| {
            definitions
                .iter()
                .find(|tool| tool.function.name == name)
                .unwrap_or_else(|| panic!("{name} is missing from the tool table"))
        };
        for name in ["curr_time", "sleep", "wait_for_environment"] {
            assert!(is_known(name), "{name} has no ToolSpec");
            assert!(chat_allowed(name), "{name} must be usable in chat");
        }
        let curr = find("curr_time");
        assert!(curr.function.parameters.get("required").is_none());
        let sleep = find("sleep");
        assert_eq!(
            sleep.function.parameters["required"],
            json!(["duration_ms"]),
            "{sleep:?}"
        );
        assert_eq!(
            sleep.function.parameters["properties"]["duration_ms"]["type"],
            "integer"
        );
        assert_eq!(
            sleep.function.parameters["properties"]["duration_ms"]["maximum"],
            json!(MAX_SLEEP_MS)
        );
        let wait = find("wait_for_environment");
        assert_eq!(
            wait.function.parameters["required"],
            json!(["environment_id"]),
            "{wait:?}"
        );
        assert_eq!(
            wait.function.parameters["properties"]["environment_id"]["type"],
            "string"
        );
        assert_eq!(summarize("curr_time", &json!({})), "curr_time");
        assert_eq!(
            summarize("sleep", &json!({"duration_ms": 250})),
            "sleep 250ms"
        );
        assert_eq!(
            summarize("wait_for_environment", &json!({"environment_id": "local"})),
            "wait_for_environment local"
        );
    }

    #[test]
    fn curr_time_formats_an_injected_clock() {
        let epoch = curr_time_payload(0, 0);
        assert_eq!(epoch["utc"], "1970-01-01T00:00:00Z");
        assert_eq!(epoch["local"], "1970-01-01T00:00:00+00:00");
        assert_eq!(epoch["epoch_secs"], 0);
        assert_eq!(epoch["timezone_offset_secs"], 0);

        // 1_700_000_000 s is 2023-11-14T22:13:20Z; in +08:00 it is 06:13:20
        // the next day. Sub-second milliseconds truncate to the epoch second.
        let pinned = curr_time_payload(1_700_000_000_123, 8 * 3600);
        assert_eq!(pinned["utc"], "2023-11-14T22:13:20Z");
        assert_eq!(pinned["local"], "2023-11-15T06:13:20+08:00");
        assert_eq!(pinned["epoch_secs"], 1_700_000_000_i64);
        assert_eq!(pinned["timezone_offset_secs"], 28_800);
    }

    #[test]
    fn sleep_duration_is_validated_instead_of_clamped() {
        assert!(parse_sleep_ms(&json!({})).is_err(), "missing duration");
        for bad in [0, -1, -5_000] {
            let err = parse_sleep_ms(&json!({"duration_ms": bad}))
                .unwrap_err()
                .to_string();
            assert!(err.contains("greater than 0"), "{bad}: {err}");
        }
        let err = parse_sleep_ms(&json!({"duration_ms": MAX_SLEEP_MS + 1}))
            .unwrap_err()
            .to_string();
        assert!(err.contains("12 hours"), "{err}");
        assert_eq!(parse_sleep_ms(&json!({"duration_ms": 20})).unwrap(), 20);
        assert_eq!(
            parse_sleep_ms(&json!({"duration_ms": MAX_SLEEP_MS})).unwrap(),
            MAX_SLEEP_MS as u64
        );
    }

    #[tokio::test]
    async fn sleep_waits_for_the_duration_and_wakes_on_cancel() {
        let cancel = crate::cancel::Cancel::new();
        let (elapsed, interrupted) = run_sleep(20, &cancel).await;
        assert!(elapsed >= 20, "slept only {elapsed} ms");
        assert!(
            !interrupted,
            "an uncancelled sleep must not report interruption"
        );

        let cancel = crate::cancel::Cancel::new();
        let task = {
            let cancel = std::sync::Arc::clone(&cancel);
            tokio::spawn(async move { run_sleep(5_000, &cancel).await })
        };
        tokio::time::sleep(Duration::from_millis(10)).await;
        cancel.cancel();
        let (elapsed, interrupted) = tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .expect("cancel must wake the sleep")
            .unwrap();
        assert!(interrupted, "a cancelled sleep reports interruption");
        assert!(
            elapsed < 1_000,
            "sleep must return promptly after cancel, took {elapsed} ms"
        );
    }

    #[tokio::test]
    async fn wait_for_environment_handles_local_unknown_timeout_and_cancel() {
        let cancel = crate::cancel::Cancel::new();
        let ready = await_environment(
            "local",
            || environment_ready("local"),
            Duration::from_millis(50),
            &cancel,
        )
        .await
        .unwrap();
        assert_eq!(ready["environment_id"], "local");
        assert_eq!(ready["ready"], true);
        assert_eq!(ready["timed_out"], false);
        assert_eq!(ready["interrupted"], false);

        let err = await_environment("ci", || true, Duration::from_millis(50), &cancel)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("unknown environment: ci"), "{err}");
        let err = await_environment("  ", || true, Duration::from_millis(50), &cancel)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("non-empty"), "{err}");

        // A never-ready environment ends at the timeout, not in a spin.
        let timed_out = await_environment("local", || false, Duration::from_millis(30), &cancel)
            .await
            .unwrap();
        assert_eq!(timed_out["ready"], false);
        assert_eq!(timed_out["timed_out"], true);
        assert_eq!(timed_out["interrupted"], false);

        // A cancelled wait reports interruption instead of timing out.
        let cancel = crate::cancel::Cancel::new();
        cancel.cancel();
        let interrupted = await_environment("local", || false, Duration::from_secs(30), &cancel)
            .await
            .unwrap();
        assert_eq!(interrupted["ready"], false);
        assert_eq!(interrupted["interrupted"], true);
        assert_eq!(interrupted["timed_out"], false);
    }

    fn test_call(name: &str, arguments: &str) -> ToolCall {
        ToolCall {
            id: "call-1".to_string(),
            kind: "function".to_string(),
            function: eix_core::FunctionCall {
                name: name.to_string(),
                arguments: arguments.to_string(),
            },
        }
    }

    #[test]
    fn repair_tool_call_canonicalizes_shared_tool_names() {
        let mut call = test_call("Bash", r#"{"cmd":"pwd"}"#);
        repair_tool_call(&mut call);
        assert_eq!(call.function.name, "exec_command");

        let mut call = test_call("read", r#"{"file_path":"a.txt"}"#);
        repair_tool_call(&mut call);
        assert_eq!(call.function.name, "read_file");
        assert_eq!(call.function.arguments, r#"{"path":"a.txt"}"#);

        let mut call = test_call("mcp__server__read", r#"{"path":"x"}"#);
        repair_tool_call(&mut call);
        assert_eq!(
            call.function.name, "mcp__server__read",
            "unknown MCP tools keep their own name and keys"
        );
    }

    #[test]
    fn repair_tool_call_fixes_json_framing_and_scalar_shapes() {
        let mut call = test_call("curr_time", "");
        repair_tool_call(&mut call);
        assert_eq!(call.function.arguments, "{}");

        let mut call = test_call("list_agents", "null");
        repair_tool_call(&mut call);
        assert_eq!(call.function.arguments, "{}");

        let mut call = test_call(
            "exec_command",
            "```json\n{\"command\":\"rg foo\",\"cwd\":\".\",\"yield_time_ms\":\"5000\",\"tty\":\"false\",}\n```",
        );
        repair_tool_call(&mut call);
        assert_eq!(
            serde_json::from_str::<Value>(&call.function.arguments).unwrap(),
            json!({"cmd":"rg foo","workdir":".","yield_time_ms":5000,"tty":false})
        );

        let mut call = test_call("sleep", r#""{\"duration_ms\": 50}""#);
        repair_tool_call(&mut call);
        assert_eq!(
            serde_json::from_str::<Value>(&call.function.arguments).unwrap(),
            json!({"duration_ms": 50})
        );

        let mut call = test_call("write_stdin", r#"{"process_id":"p1","input":"y"}"#);
        repair_tool_call(&mut call);
        assert_eq!(
            serde_json::from_str::<Value>(&call.function.arguments).unwrap(),
            json!({"session_id":"p1","chars":"y"})
        );

        let mut call = test_call("web_search", "{not json");
        repair_tool_call(&mut call);
        assert_eq!(
            call.function.arguments, "{not json",
            "unrecoverable JSON stays invalid so the handler reports it"
        );
    }

    #[test]
    fn repair_tool_call_accepts_raw_patch_text() {
        let raw = "*** Begin Patch\n*** Add File: a.txt\n+ok\n*** End Patch";
        let mut call = test_call("apply_patch", raw);
        repair_tool_call(&mut call);
        let args: Value = serde_json::from_str(&call.function.arguments).unwrap();
        assert_eq!(args, json!({"input": raw}));

        let encoded = serde_json::to_string(raw).unwrap();
        let mut call = test_call("Apply_Patch", &encoded);
        repair_tool_call(&mut call);
        let args: Value = serde_json::from_str(&call.function.arguments).unwrap();
        assert_eq!(args, json!({"input": raw}));
    }

    #[test]
    fn length_cut_rejects_truncated_tool_arguments_before_repair() {
        let complete = test_call(
            "apply_patch",
            r#"{"patchText":"*** Begin Patch\n*** End Patch"}"#,
        );
        assert!(length_cut_arguments_complete(&complete));
        let raw = test_call(
            "apply_patch",
            "*** Begin Patch\n*** Add File: a.txt\n+ok\n*** End Patch",
        );
        assert!(length_cut_arguments_complete(&raw));

        let broken_json = test_call(
            "apply_patch",
            r#"{"patchText":"*** Begin Patch\n*** Add File"#,
        );
        assert!(!length_cut_arguments_complete(&broken_json));
        let raw_cut = test_call("apply_patch", "*** Begin Patch\n*** Add File: a.txt\n+ok");
        assert!(!length_cut_arguments_complete(&raw_cut));
        let broken_exec = test_call("exec_command", r#"{"cmd":"rg foo"#);
        assert!(!length_cut_arguments_complete(&broken_exec));
    }
}
