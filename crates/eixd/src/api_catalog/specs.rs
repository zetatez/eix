//! The hand-written RPC method table.
//!
//! Kept apart from the catalog machinery in the parent module: this file is
//! almost entirely data (one `d(...)`/`u(...)` call per method), so it churns
//! with the protocol rather than with the code that renders it. The parity
//! tests in the parent still guard it against the dispatch arms.

use serde_json::{json, Value};

use super::{d, obj, u, MethodSpec};

const P: &str = "crates/eix-core/src/protocol.rs";
const S: &str = "crates/eix-core/src/session.rs";
const PL: &str = "crates/eix-core/src/plugin.rs";
const PK: &str = "crates/eix-core/src/picker.rs";
const PR: &str = "crates/eix-core/src/process.rs";

fn session() -> Value {
    obj(
        &["id", "name", "cwd", "status"],
        json!({
            "id": { "type": "string" },
            "name": { "type": "string" },
            "cwd": { "type": "string", "description": "Absolute working directory" },
            "status": {
                "type": "string",
                "description": "idle, running, awaiting_approval, awaiting_input, error or paused"
            },
            "model": { "type": ["string", "null"] },
            "plan_model": { "type": ["string", "null"] },
            "parent_id": { "type": ["string", "null"] },
            "forked_from_seq": { "type": ["integer", "null"] },
            "worktree": { "type": ["string", "null"] },
            "origin": { "type": "string", "description": "user, fork or agent" },
            "mode": { "type": "string", "description": "chat, plan, build, auto or full" },
            "interrupt": {
                "type": "string",
                "description": "always, focused or never: when approval and question cards may interrupt the user"
            },
            "agent": { "type": ["string", "null"] },
            "archived": { "type": "boolean" },
            "project_id": {
                "type": ["string", "null"],
                "description": "Owning project; null means the session belongs to no project"
            },
            "role": { "type": "string", "description": "worker or coordinator" },
            "created_at": { "type": "integer" },
            "updated_at": { "type": "integer" }
        }),
    )
}

fn task() -> Value {
    obj(
        &["id", "project_id", "title", "state"],
        json!({
            "id": { "type": "string" },
            "project_id": { "type": "string" },
            "title": { "type": "string" },
            "body": { "type": "string" },
            "state": {
                "type": "string",
                "description": "queued, running, done, failed or cancelled"
            },
            "session_id": { "type": ["string", "null"] },
            "write_set": { "type": "array", "items": { "type": "object" } },
            "read_set": { "type": "array", "items": { "type": "string" } },
            "conflict_group": { "type": ["string", "null"] },
            "priority": { "type": "integer" },
            "attempts": { "type": "integer" },
            "created_at": { "type": "integer" },
            "started_at": { "type": ["integer", "null"] },
            "finished_at": { "type": ["integer", "null"] }
        }),
    )
}

fn project() -> Value {
    obj(
        &["id", "root", "kind", "name"],
        json!({
            "id": { "type": "string" },
            "root": {
                "type": "string",
                "description": "Main work tree of a repository, or the directory itself when it is not in one"
            },
            "kind": { "type": "string", "description": "git or dir" },
            "name": { "type": "string" },
            "coordinator_id": { "type": ["string", "null"] },
            "created_at": { "type": "integer" },
            "updated_at": { "type": "integer" }
        }),
    )
}

fn session_result() -> Value {
    obj(&["session"], json!({ "session": session() }))
}

fn session_ref() -> Value {
    obj(
        &["session_id"],
        json!({ "session_id": { "type": "string" } }),
    )
}

fn flag(name: &str) -> Value {
    let mut properties = serde_json::Map::new();
    properties.insert(name.to_string(), json!({ "type": "boolean" }));
    obj(&[name], Value::Object(properties))
}

/// Every method `Daemon::dispatch` answers, plus the REST mapping each one has.
pub fn specs() -> Vec<MethodSpec> {
    vec![
        d(
            "hello",
            "Handshake: protocol version, daemon version, pid, model and session count.",
            obj(&[], json!({})),
            obj(
                &["protocol", "version"],
                json!({
                    "protocol": { "type": "integer" },
                    "version": { "type": "string" },
                    "pid": { "type": "integer" },
                    "model": { "type": "string" },
                    "base_url": { "type": "string" },
                    "sessions": { "type": "integer" },
                    "max_parallel_subagents": { "type": "integer" }
                }),
            ),
            P,
        )
        .rest("GET", "/api/v1/projects/{project_id}/inbox", 200),
        d(
            "ping",
            "Liveness of one connection; answers `{pong, ts}`.",
            obj(&[], json!({})),
            obj(
                &["pong"],
                json!({ "pong": { "type": "boolean" }, "ts": { "type": "integer" } }),
            ),
            P,
        ),
        d(
            "stats",
            "Aggregate daemon statistics.",
            obj(&[], json!({})),
            obj(
                &["version"],
                json!({
                    "version": { "type": "string" },
                    "uptime_secs": { "type": "integer" },
                    "sessions": { "type": "integer" },
                    "archived_sessions": { "type": "integer" },
                    "running_sessions": { "type": "integer" },
                    "events": { "type": "integer" },
                    "db_bytes": { "type": "integer" },
                    "blob_count": { "type": "integer" },
                    "blob_bytes": { "type": "integer" },
                    "skills": { "type": "integer" },
                    "mcp_servers": { "type": "integer" },
                    "default_model": { "type": "string" }
                }),
            ),
            P,
        )
        .rest("GET", "/api/v1/stats", 200),
        d(
            "session.list",
            "Sessions, archived ones only when asked.",
            obj(&[], json!({ "include_archived": { "type": "boolean" } })),
            obj(
                &["sessions", "projects"],
                json!({
                    "sessions": { "type": "array", "items": session() },
                    "projects": { "type": "array", "items": project() }
                }),
            ),
            P,
        )
        .rest("GET", "/api/v1/sessions", 200),
        d(
            "project.list",
            "Projects, newest activity first.",
            obj(&[], json!({})),
            obj(
                &["projects"],
                json!({ "projects": { "type": "array", "items": project() } }),
            ),
            P,
        )
        .rest("GET", "/api/v1/projects", 200),
        d(
            "project.delete",
            "Delete a project's grouping row only; its threads and files stay.",
            obj(
                &["project_id"],
                json!({ "project_id": { "type": "string" } }),
            ),
            flag("deleted"),
            P,
        )
        .rest("DELETE", "/api/v1/projects/{project_id}", 200),
        d(
            "project.coordinator",
            "Return the project's coordinator session, creating it when missing.",
            obj(
                &["project_id"],
                json!({ "project_id": { "type": "string" } }),
            ),
            obj(
                &["project", "session"],
                json!({ "project": project(), "session": session() }),
            ),
            P,
        )
        .rest("POST", "/api/v1/projects/{project_id}/coordinator", 200),
        d(
            "project.open",
            "Resolve the project for a working directory and return its coordinator, creating both when missing.",
            obj(
                &["cwd"],
                json!({ "cwd": { "type": "string", "description": "Any directory inside the workspace" } }),
            ),
            obj(
                &["project", "session"],
                json!({ "project": project(), "session": session() }),
            ),
            P,
        ),
        d(
            "project.inbox",
            "Pending approvals, staged writes and questions across a project.",
            obj(
                &["project_id"],
                json!({ "project_id": { "type": "string" } }),
            ),
            obj(
                &["project_id", "items"],
                json!({
                    "project_id": { "type": "string" },
                    "items": {
                        "type": "array",
                        "items": obj(
                            &["session_id", "kind", "id"],
                            json!({
                                "session_id": { "type": "string" },
                                "session_name": { "type": "string" },
                                "kind": { "type": "string", "description": "tool, patch or input" },
                                "id": { "type": "string" },
                                "tool": { "type": "string" },
                                "summary": { "type": "string" },
                                "created_ms": { "type": "integer" }
                            }),
                        )
                    },
                    "queued": { "type": "integer" }
                }),
            ),
            P,
        )
        .rest("GET", "/api/v1/projects/{project_id}/tasks", 200),
        d(
            "task.create",
            "Queue a unit of work in a project.",
            obj(
                &["project_id", "title"],
                json!({
                    "project_id": { "type": "string" },
                    "title": { "type": "string" },
                    "body": { "type": "string" },
                    "write_set": {
                        "type": "array",
                        "description": "Paths this task expects to write; empty means read-only",
                        "items": obj(
                            &["path"],
                            json!({
                                "path": { "type": "string" },
                                "ranges": {
                                    "type": ["array", "null"],
                                    "description": "Inclusive line ranges; null means the whole file"
                                }
                            }),
                        )
                    },
                    "read_set": { "type": "array", "items": { "type": "string" } },
                    "conflict_group": {
                        "type": ["string", "null"],
                        "description": "Tasks sharing this name are one functional change and never run concurrently"
                    },
                    "priority": { "type": "integer" }
                }),
            ),
            obj(&["task"], json!({ "task": task() })),
            P,
        )
        .rest("POST", "/api/v1/projects/{project_id}/tasks", 201),
        d(
            "task.list",
            "Tasks and held write leases of a project.",
            obj(
                &["project_id"],
                json!({ "project_id": { "type": "string" } }),
            ),
            obj(
                &["tasks"],
                json!({
                    "tasks": { "type": "array", "items": task() },
                    "leases": {
                        "type": "array",
                        "items": obj(
                            &["path", "task_id", "session_id"],
                            json!({
                                "path": { "type": "string" },
                                "task_id": { "type": "string" },
                                "session_id": { "type": "string" }
                            }),
                        )
                    }
                }),
            ),
            P,
        ),
        d(
            "task.assign",
            "Dispatch a queued task to a worker, taking write leases for its paths.",
            obj(
                &["task_id"],
                json!({
                    "task_id": { "type": "string" },
                    "session_id": { "type": ["string", "null"] }
                }),
            ),
            obj(&["task"], json!({ "task": task() })),
            P,
        )
        .rest("POST", "/api/v1/tasks/{task_id}/assign", 200),
        d(
            "task.cancel",
            "Cancel a task and release its leases.",
            obj(&["task_id"], json!({ "task_id": { "type": "string" } })),
            obj(&["task"], json!({ "task": task() })),
            P,
        )
        .rest("DELETE", "/api/v1/tasks/{task_id}", 200),
        d(
            "session.get",
            "One session by id.",
            session_ref(),
            session_result(),
            P,
        )
        .rest("GET", "/api/v1/sessions/{session_id}", 200),
        d(
            "session.create",
            "Create a session, optionally in a fresh git worktree.",
            obj(
                &[],
                json!({
                    "name": { "type": "string" },
                    "cwd": { "type": "string" },
                    "model": { "type": "string" },
                    "worktree": { "type": "boolean" },
                    "mode": { "type": "string", "description": "Defaults to full" },
                    "agent": { "type": "string" }
                }),
            ),
            session_result(),
            P,
        )
        .rest("POST", "/api/v1/sessions", 201),
        d(
            "session.delete",
            "Delete a session and its events; fails with `busy` while a turn runs.",
            session_ref(),
            flag("deleted"),
            P,
        )
        .rest("DELETE", "/api/v1/sessions/{session_id}", 204),
        d(
            "session.delete_if_empty",
            "Delete a session only when it has no messages.",
            session_ref(),
            flag("deleted"),
            P,
        ),
        d(
            "session.rename",
            "Rename a session.",
            obj(
                &["session_id", "name"],
                json!({ "session_id": { "type": "string" }, "name": { "type": "string" } }),
            ),
            session_result(),
            P,
        )
        .rest("PATCH", "/api/v1/sessions/{session_id}", 200),
        d(
            "session.mode",
            "Change the execution mode (capability ceiling) of a session.",
            obj(
                &["session_id", "mode"],
                json!({
                    "session_id": { "type": "string" },
                    "mode": { "type": "string" },
                    "temporary": { "type": "boolean" }
                }),
            ),
            session_result(),
            P,
        )
        .rest("PATCH", "/api/v1/sessions/{session_id}", 200),
        d(
            "session.interrupt",
            "Choose how eagerly the agent may ask or interrupt the user; never disables both.",
            obj(
                &["session_id", "policy"],
                json!({
                    "session_id": { "type": "string" },
                    "policy": {
                        "type": "string",
                        "description": "always, focused or never; never disables questions and approvals"
                    }
                }),
            ),
            session_result(),
            P,
        )
        .rest("PATCH", "/api/v1/sessions/{session_id}", 200),
        d(
            "session.model",
            "Pin the model for normal turns; omit to fall back to config.",
            obj(
                &["session_id"],
                json!({ "session_id": { "type": "string" }, "model": { "type": ["string", "null"] } }),
            ),
            session_result(),
            P,
        ),
        d(
            "session.plan_model",
            "Pin the model used for Plan-mode turns.",
            obj(
                &["session_id"],
                json!({ "session_id": { "type": "string" }, "model": { "type": ["string", "null"] } }),
            ),
            session_result(),
            P,
        ),
        d(
            "session.agent",
            "Choose the session's primary agent; omit for the default prompt.",
            obj(
                &["session_id"],
                json!({ "session_id": { "type": "string" }, "agent": { "type": ["string", "null"] } }),
            ),
            session_result(),
            P,
        ),
        d(
            "session.cd",
            "Move a session to another working directory.",
            obj(
                &["session_id", "path"],
                json!({ "session_id": { "type": "string" }, "path": { "type": "string" } }),
            ),
            session_result(),
            P,
        ),
        d(
            "session.archive",
            "Hide a session from the default list, keeping its events.",
            obj(
                &["session_id", "archived"],
                json!({ "session_id": { "type": "string" }, "archived": { "type": "boolean" } }),
            ),
            session_result(),
            P,
        ),
        d(
            "session.fork",
            "Copy a session's history into a new session.",
            obj(
                &["session_id"],
                json!({
                    "session_id": { "type": "string" },
                    "at_seq": { "type": ["integer", "null"], "description": "Copy events with seq < at_seq" },
                    "name": { "type": ["string", "null"] },
                    "worktree": { "type": ["boolean", "null"] }
                }),
            ),
            session_result(),
            P,
        ),
        d(
            "session.rewind",
            "Fork the session and restore the workspace to a point in its history.",
            obj(
                &["session_id"],
                json!({
                    "session_id": { "type": "string" },
                    "at_seq": { "type": ["integer", "null"] },
                    "name": { "type": ["string", "null"] }
                }),
            ),
            obj(
                &["session"],
                json!({
                    "session": session(),
                    "restored": { "type": "boolean" },
                    "snapshots": { "type": "integer" },
                    "files_restored": { "type": "integer" },
                    "files_removed": { "type": "integer" },
                    "files_missing": { "type": "integer" },
                    "warnings": { "type": "array", "items": { "type": "string" } }
                }),
            ),
            P,
        ),
        u(
            "session.rewind_to",
            "Roll back to just before a visible user turn.",
            P,
        ),
        u(
            "session.revert",
            "Remove one user turn, roll back only its file changes, and return the message for editing; later turns stay untouched.",
            P,
        ),
        u(
            "session.undo",
            "Undo the last turn, restoring snapshot files.",
            P,
        ),
        u(
            "session.redo",
            "Re-apply a turn undone by `session.undo`.",
            P,
        ),
        d(
            "session.todos",
            "The model-managed todo list.",
            session_ref(),
            obj(
                &["items"],
                json!({
                    "items": {
                        "type": "array",
                        "items": obj(
                            &["content"],
                            json!({
                                "content": { "type": "string" },
                                "status": { "type": "string", "description": "pending, in_progress, completed or cancelled" }
                            }),
                        )
                    }
                }),
            ),
            P,
        ),
        d(
            "session.timeline",
            "Compact seq/kind/preview timeline for the session.",
            session_ref(),
            obj(
                &["items"],
                json!({
                    "items": {
                        "type": "array",
                        "items": obj(
                            &["seq", "kind"],
                            json!({
                                "seq": { "type": "integer" },
                                "ts": { "type": "integer" },
                                "kind": { "type": "string" },
                                "preview": { "type": "string" }
                            }),
                        )
                    }
                }),
            ),
            P,
        ),
        d(
            "session.diff",
            "The workspace diff, optionally index against HEAD.",
            obj(
                &["session_id"],
                json!({ "session_id": { "type": "string" }, "staged": { "type": "boolean" } }),
            ),
            obj(
                &["diff"],
                json!({
                    "diff": { "type": "string" },
                    "files": { "type": "integer" },
                    "truncated": { "type": "boolean" },
                    "notes": { "type": "array", "items": { "type": "string" } }
                }),
            ),
            P,
        ),
        d(
            "session.export",
            "A self-contained JSON document accepted by `session.import`.",
            session_ref(),
            obj(&["json"], json!({ "json": { "type": "string" } })),
            P,
        ),
        d(
            "session.import",
            "Create a session from an exported document.",
            obj(
                &["json"],
                json!({
                    "json": { "type": "string" },
                    "name": { "type": ["string", "null"] },
                    "cwd": { "type": ["string", "null"] }
                }),
            ),
            session_result(),
            P,
        ),
        d(
            "session.events",
            "Persisted events, newest page first.",
            obj(
                &["session_id"],
                json!({
                    "session_id": { "type": "string" },
                    "after_seq": { "type": "integer" },
                    "before_seq": { "type": ["integer", "null"] },
                    "limit": { "type": ["integer", "null"] }
                }),
            ),
            obj(
                &["events"],
                json!({
                    "events": { "type": "array", "items": { "type": "object" } },
                    "has_more": { "type": "boolean" }
                }),
            ),
            P,
        )
        .rest("GET", "/api/v1/sessions/{session_id}/events", 200),
        d(
            "session.wait",
            "Block until the session settles, times out, or needs a human.",
            obj(
                &["session_id"],
                json!({
                    "session_id": { "type": "string" },
                    "turn_id": { "type": ["string", "null"] },
                    "timeout_secs": { "type": ["integer", "null"] },
                    "stop_on_attention": { "type": "boolean" }
                }),
            ),
            obj(
                &["session"],
                json!({
                    "session": session(),
                    "timed_out": { "type": "boolean" },
                    "turn": { "type": ["object", "null"], "description": "turn.completed payload" }
                }),
            ),
            P,
        )
        .rest("POST", "/api/v1/sessions/{session_id}/wait", 200),
        d(
            "session.attach",
            "Replay a session: the session, newest events and queued prompts.",
            obj(
                &["session_id"],
                json!({
                    "session_id": { "type": "string" },
                    // The default window is `DEFAULT_ATTACH_EVENTS` in
                    // `server/mod.rs`; the generator takes literal strings, so
                    // the number is repeated here and `has_more` says the rest
                    // stays reachable through `session.events` with `before_seq`.
                    "tail": {
                        "type": ["integer", "null"],
                        "description": "Newest events to return; omit for the default 2000-event window (DEFAULT_ATTACH_EVENTS), where has_more reports that older events remain"
                    }
                }),
            ),
            obj(
                // `has_more` and `queued` carry `#[serde(default)]`, so every
                // reply contains them and they belong in `required`. `goal` is
                // `Option<Goal>` with `skip_serializing_if`, so it is genuinely
                // absent when unset; it is optional here and kept in the example
                // through a standard `examples` entry so readers see the shape.
                &["session", "events", "has_more", "queued"],
                json!({
                    "session": session(),
                    "events": { "type": "array", "items": { "type": "object" } },
                    "has_more": { "type": "boolean" },
                    "queued": { "type": "array", "items": { "type": "string" } },
                    "goal": {
                        "type": ["object", "null"],
                        "examples": [null],
                        "description": "Session goal marker, or null when none is set; omitted by daemons that predate the field"
                    }
                }),
            ),
            P,
        ),
        d(
            "session.input_history",
            "Earlier user messages in this session, newest first.",
            obj(
                &["session_id", "since"],
                json!({
                    "session_id": { "type": "string" },
                    "since": { "type": "integer", "description": "Epoch ms window start" },
                    "before_seq": { "type": "integer" },
                    "limit": { "type": "integer" }
                }),
            ),
            obj(
                &["events"],
                json!({
                    "events": { "type": "array", "items": { "type": "object" } },
                    "has_more": { "type": "boolean" }
                }),
            ),
            P,
        ),
        d(
            "session.goal",
            "Read or update the session goal: set an objective, pause/resume it, or clear it.",
            obj(
                &["session_id"],
                json!({
                    "session_id": { "type": "string" },
                    "text": { "type": ["string", "null"] },
                    "done": { "type": ["boolean", "null"] },
                    "status": { "type": ["string", "null"], "enum": ["active", "paused", "complete", null] },
                    "clear": { "type": "boolean" }
                }),
            ),
            obj(
                &[],
                json!({
                    "goal": {
                        "type": ["object", "null"],
                        "properties": {
                            "text": { "type": "string" },
                            "done": { "type": "boolean" },
                            "status": { "type": "string", "enum": ["active", "paused", "complete"] },
                            "reason": { "type": ["string", "null"] },
                            "rounds": { "type": "integer" },
                            "boot": { "type": "string" },
                            "created_at": { "type": "integer" },
                            "updated_at": { "type": "integer" }
                        }
                    }
                }),
            ),
            P,
        ),
        d(
            "session.btw",
            "A one-off side question answered in a throwaway context.",
            obj(
                &["session_id", "question"],
                json!({ "session_id": { "type": "string" }, "question": { "type": "string" } }),
            ),
            obj(&["btw_id"], json!({ "btw_id": { "type": "string" } })),
            P,
        ),
        d(
            "btw.cancel",
            "Cancel the side question running in a session.",
            session_ref(),
            flag("cancelled"),
            P,
        ),
        d(
            "prompt.submit",
            "Submit a user message; starts a turn or queues behind the running one.",
            obj(
                &["session_id", "text"],
                json!({
                    "session_id": { "type": "string" },
                    "text": { "type": "string" },
                    "images": { "type": "array", "items": { "type": "string" } },
                    "origin": {
                        "type": "string",
                        "description": "`relay` marks machine-generated content delivered by the coordinator; omit for a person typing."
                    }
                }),
            ),
            obj(
                &["session", "turn_id"],
                json!({
                    "session": session(),
                    "turn_id": { "type": "string", "description": "Empty when queued" },
                    "queued": { "type": "boolean" }
                }),
            ),
            P,
        )
        .rest("POST", "/api/v1/sessions/{session_id}/prompts", 202),
        d(
            "prompt.cancel",
            "Cancel the running turn and drop queued prompts.",
            session_ref(),
            flag("cancelled"),
            P,
        )
        .rest("DELETE", "/api/v1/sessions/{session_id}/prompts", 200),
        d(
            "approval.list",
            "Pending approvals, for one session or all of them.",
            obj(&[], json!({ "session_id": { "type": ["string", "null"] } })),
            obj(
                &["approvals"],
                json!({
                    "approvals": {
                        "type": "array",
                        "items": obj(
                            &["session_id", "approval_id", "kind", "tool"],
                            json!({
                                "session_id": { "type": "string" },
                                "session_name": { "type": "string" },
                                "approval_id": { "type": "string" },
                                "kind": { "type": "string", "description": "tool or patch" },
                                "tool": { "type": "string" },
                                "summary": { "type": "string" },
                                "agent_name": { "type": ["string", "null"] },
                                "created_ms": { "type": "integer" }
                            }),
                        )
                    }
                }),
            ),
            P,
        )
        .rest("GET", "/api/v1/sessions/{session_id}/approvals", 200),
        d(
            "approval.respond",
            "Answer a pending approval card.",
            obj(
                &["session_id", "approval_id", "decision"],
                json!({
                    "session_id": { "type": "string" },
                    "approval_id": { "type": "string" },
                    "decision": { "type": "string", "description": "approve, deny or always" },
                    "reason": { "type": ["string", "null"] },
                    "hunks": { "type": ["array", "null"], "items": { "type": "integer" } },
                    "scope": { "type": "string", "description": "once, session, project or user" }
                }),
            ),
            obj(&["accepted"], json!({ "accepted": { "type": "boolean" } })),
            P,
        )
        .rest(
            "POST",
            "/api/v1/sessions/{session_id}/approvals/{approval_id}",
            200,
        ),
        d(
            "input.respond",
            "Answer the model's `request_user_input` questions.",
            obj(
                &["session_id"],
                json!({
                    "session_id": { "type": "string" },
                    "input_id": { "type": "string", "description": "Empty targets the current request" },
                    "answers": {
                        "type": "object",
                        "additionalProperties": { "type": "array", "items": { "type": "string" } }
                    },
                    "option_index": { "type": ["integer", "null"] }
                }),
            ),
            obj(&["accepted"], json!({ "accepted": { "type": "boolean" } })),
            P,
        ),
        d(
            "patch.get",
            "Read a staged write so it can be edited before approval.",
            obj(
                &["session_id", "patch_id"],
                json!({ "session_id": { "type": "string" }, "patch_id": { "type": "string" } }),
            ),
            obj(
                &["session_id", "patch_id", "path", "text"],
                json!({
                    "session_id": { "type": "string" },
                    "patch_id": { "type": "string" },
                    "path": { "type": "string" },
                    "text": { "type": "string" }
                }),
            ),
            P,
        ),
        d(
            "patch.apply",
            "Apply a staged write, optionally only some hunks.",
            obj(
                &["session_id", "patch_id"],
                json!({
                    "session_id": { "type": "string" },
                    "patch_id": { "type": "string" },
                    "hunks": { "type": ["array", "null"], "items": { "type": "integer" } }
                }),
            ),
            patch_result(),
            P,
        ),
        d(
            "patch.reject",
            "Discard a staged write.",
            obj(
                &["session_id", "patch_id"],
                json!({
                    "session_id": { "type": "string" },
                    "patch_id": { "type": "string" },
                    "reason": { "type": ["string", "null"] }
                }),
            ),
            patch_result(),
            P,
        ),
        d(
            "patch.revise",
            "Replace the text of a staged write before it is applied.",
            obj(
                &["session_id", "patch_id", "text"],
                json!({
                    "session_id": { "type": "string" },
                    "patch_id": { "type": "string" },
                    "text": { "type": "string" }
                }),
            ),
            patch_result(),
            P,
        ),
        d(
            "draft.get",
            "Read the stored prompt draft.",
            obj(
                &["session_id"],
                json!({ "session_id": { "type": "string" }, "text": { "type": ["string", "null"] } }),
            ),
            draft_result(),
            P,
        ),
        d(
            "draft.set",
            "Write the prompt draft; null or empty clears it.",
            obj(
                &["session_id"],
                json!({ "session_id": { "type": "string" }, "text": { "type": ["string", "null"] } }),
            ),
            draft_result(),
            P,
        ),
        d(
            "context.info",
            "Read-only snapshot of the token ledger for a session.",
            session_ref(),
            context_ledger(),
            P,
        ),
        d(
            "context.compact",
            "Replace a range of context with a summary.",
            obj(
                &["session_id"],
                json!({
                    "session_id": { "type": "string" },
                    "from_seq": { "type": ["integer", "null"] },
                    "to_seq": { "type": ["integer", "null"] },
                    "summary": { "type": ["string", "null"] },
                    "generate": { "type": "boolean" },
                }),
            ),
            obj(
                &["session_id", "accepted"],
                json!({
                    "session_id": { "type": "string" },
                    "accepted": { "type": "boolean" },
                    "merged": { "type": "boolean" },
                    "from_seq": { "type": "integer" },
                    "to_seq": { "type": "integer" },
                    "messages": { "type": "integer" },
                    "tokens": { "type": "integer" }
                }),
            ),
            P,
        ),
        d(
            "context.clear",
            "Reset a session to an empty conversation, keeping the session row.",
            session_ref(),
            context_ledger(),
            P,
        ),
        d(
            "process.list",
            "Background processes, for one session or all of them.",
            obj(&[], json!({ "session_id": { "type": ["string", "null"] } })),
            obj(
                &["processes"],
                json!({
                    "processes": {
                        "type": "array",
                        "items": obj(
                            &["id", "session_id", "status"],
                            json!({
                                "id": { "type": "string" },
                                "session_id": { "type": "string" },
                                "command": { "type": "string" },
                                "cwd": { "type": "string" },
                                "pid": { "type": "integer" },
                                "status": { "type": "string", "description": "running, exited, killed or failed" },
                                "exit_code": { "type": ["integer", "null"] },
                                "started_ms": { "type": "integer" },
                                "ended_ms": { "type": ["integer", "null"] },
                                "bytes": { "type": "integer" },
                                "truncated": { "type": "boolean" }
                            }),
                        )
                    }
                }),
            ),
            PR,
        ),
        d(
            "process.output",
            "Tail of a background process's output.",
            obj(
                &["process_id"],
                json!({
                    "process_id": { "type": "string" },
                    "max_bytes": { "type": ["integer", "null"] }
                }),
            ),
            obj(
                &["process_id", "text"],
                json!({
                    "process_id": { "type": "string" },
                    "text": { "type": "string" },
                    "bytes": { "type": "integer" },
                    "truncated": { "type": "boolean" }
                }),
            ),
            PR,
        ),
        d(
            "process.kill",
            "Kill a background process.",
            obj(
                &["process_id"],
                json!({ "process_id": { "type": "string" } }),
            ),
            flag("killed"),
            PR,
        ),
        d(
            "shell.run",
            "Run a shell command inside the session workspace.",
            obj(
                &["session_id", "command"],
                json!({ "session_id": { "type": "string" }, "command": { "type": "string" } }),
            ),
            obj(
                &["ok", "output"],
                json!({ "ok": { "type": "boolean" }, "output": { "type": "string" } }),
            ),
            P,
        ),
        d(
            "schedule.list",
            "Scheduled and looping prompts.",
            obj(&[], json!({ "session_id": { "type": ["string", "null"] } })),
            obj(
                &["schedules"],
                json!({ "schedules": { "type": "array", "items": schedule() } }),
            ),
            P,
        ),
        d(
            "schedule.add",
            "Add a `loop` or `once` prompt.",
            obj(
                &["session_id", "prompt", "kind"],
                json!({
                    "session_id": { "type": "string" },
                    "prompt": { "type": "string" },
                    "kind": { "type": "string", "description": "loop or once" },
                    "interval_secs": { "type": "integer", "description": "Required for loop" },
                    "at": { "type": ["integer", "null"], "description": "Epoch ms for once" }
                }),
            ),
            obj(&["schedule"], json!({ "schedule": schedule() })),
            P,
        ),
        d(
            "schedule.remove",
            "Remove one schedule by id, or every schedule for a session.",
            obj(
                &[],
                json!({
                    "id": { "type": ["string", "null"] },
                    "session_id": { "type": ["string", "null"] },
                    "kind": { "type": ["string", "null"] }
                }),
            ),
            obj(&["removed"], json!({ "removed": { "type": "integer" } })),
            P,
        ),
        d(
            "model.list",
            "Configured models plus provider auth status.",
            obj(
                &[],
                json!({
                    "refresh": {
                        "type": "boolean",
                        "description": "Ignore the cached catalog and crawl every provider now"
                    }
                }),
            ),
            obj(
                &["models"],
                json!({
                    "models": {
                        "type": "array",
                        "items": obj(
                            &["id", "name"],
                            json!({
                                "id": { "type": "string" },
                                "api_model": { "type": ["string", "null"] },
                                "name": { "type": "string" },
                                "provider": { "type": "string" },
                                "default": { "type": "boolean" },
                                "variants": { "type": "array", "items": { "type": "string" } },
                                "input_cost": { "type": ["number", "null"] },
                                "output_cost": { "type": ["number", "null"] },
                                "context_tokens": { "type": ["integer", "null"] }
                            }),
                        )
                    },
                    "stale": { "type": "boolean" },
                    "warnings": { "type": "array", "items": { "type": "string" } },
                    "default_model": { "type": "string" },
                    "providers": {
                        "type": "array",
                        "items": obj(
                            &["key", "name", "kind", "authenticated"],
                            json!({
                                "key": { "type": "string" },
                                "name": { "type": "string" },
                                "kind": { "type": "string" },
                                "authenticated": { "type": "boolean" },
                                "source": { "type": "string" }
                            }),
                        )
                    }
                }),
            ),
            P,
        )
        .rest("GET", "/api/v1/models", 200),
        d(
            "model.use",
            "Set the daemon-wide default model; omit to keep the configured one.",
            obj(&[], json!({ "model": { "type": ["string", "null"] } })),
            obj(&["model"], json!({ "model": { "type": "string" } })),
            P,
        ),
        d(
            "config.reload",
            "Re-read the config files and report what was loaded.",
            obj(&[], json!({})),
            obj(
                &["reloaded"],
                json!({
                    "reloaded": { "type": "boolean" },
                    "paths": { "type": "array", "items": { "type": "string" } },
                    "max_parallel_subagents": { "type": "integer" }
                }),
            ),
            P,
        ),
        d(
            "config.subagents",
            "Set the runtime subagent concurrency cap.",
            obj(
                &["max_parallel_subagents"],
                json!({ "max_parallel_subagents": { "type": "integer", "enum": [2, 4, 8, 16, 32, 64, 128, 256] } }),
            ),
            obj(
                &["max_parallel_subagents"],
                json!({ "max_parallel_subagents": { "type": "integer" } }),
            ),
            P,
        ),
        d(
            "agent.list",
            "Markdown-defined agents available to sessions.",
            session_ref(),
            obj(
                &["agents"],
                json!({ "agents": { "type": "array", "items": { "type": "object" } } }),
            ),
            P,
        ),
        d(
            "agent.message",
            "Send a message to a sub-agent session; a busy turn folds it in.",
            obj(
                &["agent_id", "message"],
                json!({
                    "agent_id": { "type": "string" },
                    "message": { "type": "string" },
                    "from": { "type": ["string", "null"] }
                }),
            ),
            obj(&["queued"], json!({ "queued": { "type": "boolean" } })),
            P,
        ),
        d(
            "agent.stop",
            "Cancel a sub-agent's turn and drop its queued work.",
            obj(
                &["agent_id"],
                json!({
                    "agent_id": { "type": "string" },
                    "reason": { "type": ["string", "null"] }
                }),
            ),
            obj(&["stopped"], json!({ "stopped": { "type": "boolean" } })),
            P,
        ),
        d(
            "mcp.list",
            "Configured MCP servers and their tool counts.",
            obj(&[], json!({})),
            obj(
                &["servers"],
                json!({
                    "servers": {
                        "type": "array",
                        "items": obj(
                            &["name", "enabled"],
                            json!({
                                "name": { "type": "string" },
                                "enabled": { "type": "boolean" },
                                "command": { "type": "string" },
                                "tools": { "type": "integer" },
                                "resources": { "type": "integer" },
                                "prompts": { "type": "integer" },
                                "error": { "type": ["string", "null"] }
                            }),
                        )
                    }
                }),
            ),
            P,
        ),
        d(
            "mcp.reload",
            "Drop cached MCP connections so config and tokens take effect.",
            obj(&[], json!({})),
            flag("ok"),
            P,
        ),
        d(
            "mcp.set_enabled",
            "Enable or disable one MCP server.",
            obj(
                &["name", "enabled"],
                json!({ "name": { "type": "string" }, "enabled": { "type": "boolean" } }),
            ),
            obj(
                &["name", "enabled"],
                json!({ "name": { "type": "string" }, "enabled": { "type": "boolean" } }),
            ),
            P,
        ),
        d(
            "pair.create",
            "Mint a one-time pairing code, optionally narrowing its scope.",
            obj(
                &[],
                json!({
                    "name": { "type": "string" },
                    "scope": { "type": "string", "description": "read, submit, approve or full (default full)" }
                }),
            ),
            obj(
                &["code", "expires_at"],
                json!({
                    "code": { "type": "string" },
                    "expires_at": { "type": "integer" },
                    "http": { "type": ["string", "null"] },
                    "scope": { "type": "string" }
                }),
            ),
            P,
        ),
        d(
            "pair.list",
            "Paired client tokens.",
            obj(&[], json!({})),
            obj(
                &["clients"],
                json!({
                    "clients": {
                        "type": "array",
                        "items": obj(
                            &["id", "name", "scope"],
                            json!({
                                "id": { "type": "string" },
                                "name": { "type": "string" },
                                "scope": { "type": "string" },
                                "created_at": { "type": "integer" },
                                "last_used_at": { "type": ["integer", "null"] },
                                "revoked": { "type": "boolean" }
                            }),
                        )
                    }
                }),
            ),
            P,
        ),
        d(
            "pair.revoke",
            "Revoke a paired client token.",
            obj(&["id"], json!({ "id": { "type": "string" } })),
            flag("revoked"),
            P,
        ),
        d(
            "share.create",
            "Mint a browser share link for one session.",
            session_ref(),
            obj(
                &["id", "url", "password"],
                json!({
                    "id": { "type": "string" },
                    "session_id": { "type": "string" },
                    "url": { "type": "string" },
                    "password": { "type": "string" },
                    "created_at": { "type": "integer" },
                    "warning": { "type": ["string", "null"] }
                }),
            ),
            P,
        ),
        d(
            "share.stop",
            "Revoke one share by id, or every share for a session.",
            obj(
                &[],
                json!({ "share_id": { "type": ["string", "null"] }, "session_id": { "type": ["string", "null"] } }),
            ),
            obj(&["revoked"], json!({ "revoked": { "type": "integer" } })),
            P,
        ),
        d(
            "share.list",
            "Active and revoked share links.",
            obj(&[], json!({})),
            obj(
                &["shares"],
                json!({ "shares": { "type": "array", "items": { "type": "object" } } }),
            ),
            P,
        ),
        d(
            "integration.list",
            "Merge queue state, optionally for one session.",
            obj(&[], json!({ "session_id": { "type": ["string", "null"] } })),
            obj(
                &["integrations"],
                json!({ "integrations": { "type": "array", "items": integration_state() } }),
            ),
            S,
        ),
        d(
            "integration.continue",
            "Clear failure counters and requeue a session.",
            session_ref(),
            integration_state(),
            S,
        ),
        d(
            "session.ready",
            "Request integration for a session worktree.",
            obj(
                &["session_id"],
                json!({ "session_id": { "type": "string" }, "auto_commit": { "type": ["boolean", "null"] } }),
            ),
            integration_state(),
            P,
        ),
        d(
            "session.worktree.create",
            "Move an existing session into a new git worktree.",
            obj(
                &["session_id"],
                json!({ "session_id": { "type": "string" }, "name": { "type": ["string", "null"] } }),
            ),
            session_result(),
            P,
        ),
        d(
            "session.worktree.remove",
            "Remove the worktree bound to a session.",
            obj(
                &["session_id"],
                json!({ "session_id": { "type": "string" }, "force": { "type": "boolean" } }),
            ),
            obj(
                &["removed"],
                json!({ "removed": { "type": "boolean" }, "message": { "type": "string" } }),
            ),
            P,
        ),
        d(
            "doctor.report",
            "Human-readable daemon diagnostics.",
            obj(&[], json!({})),
            obj(
                &["lines"],
                json!({ "lines": { "type": "array", "items": { "type": "string" } } }),
            ),
            P,
        ),
        d(
            "picker.query",
            "Run a file/grep/git/session picker provider.",
            obj(
                &["kind"],
                json!({
                    "kind": { "type": "string" },
                    "session_id": { "type": ["string", "null"] },
                    "query": { "type": "string" }
                }),
            ),
            obj(
                &["kind", "items"],
                json!({
                    "kind": { "type": "string" },
                    "items": {
                        "type": "array",
                        "items": obj(
                            &["value", "label"],
                            json!({
                                "value": { "type": "string" },
                                "label": { "type": "string" },
                                "detail": { "type": ["string", "null"] },
                                "preview": { "type": ["string", "null"] }
                            }),
                        )
                    }
                }),
            ),
            PK,
        ),
        d(
            "picker.preview",
            "Render the preview pane for one picker row.",
            obj(
                &["kind", "value"],
                json!({
                    "kind": { "type": "string" },
                    "session_id": { "type": ["string", "null"] },
                    "value": { "type": "string" },
                    "limit": { "type": ["integer", "null"] }
                }),
            ),
            obj(
                &["kind", "value", "text"],
                json!({
                    "kind": { "type": "string" },
                    "value": { "type": "string" },
                    "text": { "type": "string" }
                }),
            ),
            PK,
        ),
        d(
            "picker.record",
            "Remember an accepted picker row (file frecency).",
            obj(
                &["session_id", "kind", "value"],
                json!({
                    "session_id": { "type": "string" },
                    "kind": { "type": "string" },
                    "value": { "type": "string" }
                }),
            ),
            obj(&[], json!({ "ok": { "type": "boolean" } })),
            PK,
        ),
        d(
            "memory.accept",
            "Write a staged sub-agent memory note into the shared memory.",
            obj(
                &["session_id", "text"],
                json!({ "session_id": { "type": "string" }, "text": { "type": "string" } }),
            ),
            obj(
                &[],
                json!({ "ok": { "type": "boolean" }, "chars": { "type": "integer" } }),
            ),
            "crates/eixd/src/server/dispatch.rs",
        ),
        d(
            "lsp.workspace",
            "LSP diagnostics for the session workspace.",
            obj(
                &["session_id"],
                json!({ "session_id": { "type": "string" }, "max_files": { "type": ["integer", "null"] } }),
            ),
            obj(
                &[],
                json!({ "files": { "type": "array", "items": { "type": "object" } } }),
            ),
            P,
        ),
        d(
            "plugin.logs",
            "Plugin log entries after a cursor.",
            obj(
                &[],
                json!({
                    "name": { "type": ["string", "null"] },
                    "since": { "type": ["integer", "null"] },
                    "limit": { "type": ["integer", "null"] }
                }),
            ),
            obj(
                &["entries", "next"],
                json!({
                    "entries": {
                        "type": "array",
                        "items": obj(
                            &["seq", "plugin", "level", "message"],
                            json!({
                                "seq": { "type": "integer" },
                                "plugin": { "type": "string" },
                                "timestamp_ms": { "type": "integer" },
                                "level": { "type": "string" },
                                "message": { "type": "string" }
                            }),
                        )
                    },
                    "next": { "type": "integer" }
                }),
            ),
            PL,
        ),
        d(
            "plugin.logs.clear",
            "Drop the buffered plugin logs, or one plugin's.",
            obj(&[], json!({ "name": { "type": ["string", "null"] } })),
            flag("ok"),
            PL,
        ),
        d(
            "plugin.command.run",
            "Run a plugin-exposed slash command against a session.",
            obj(
                &["name", "session_id"],
                json!({
                    "name": { "type": "string", "description": "e.g. plugin/acme/review" },
                    "arguments": { "type": "string" },
                    "session_id": { "type": "string" }
                }),
            ),
            obj(
                &["ok"],
                json!({
                    "ok": { "type": "boolean" },
                    "prompt": { "type": ["string", "null"] },
                    "output": { "type": ["string", "null"] }
                }),
            ),
            PL,
        ),
        d(
            "plugin.settings",
            "Read the settings a plugin declared.",
            obj(&["name"], json!({ "name": { "type": "string" } })),
            plugin_settings_result(),
            PL,
        ),
        d(
            "plugin.settings.set",
            "Write settings for one plugin.",
            obj(
                &["name", "values"],
                json!({
                    "name": { "type": "string" },
                    "values": { "type": "object", "description": "`settings` is accepted as an alias" }
                }),
            ),
            plugin_settings_result(),
            PL,
        ),
        d(
            "plugin.list",
            "Installed plugins and their state.",
            obj(&[], json!({})),
            obj(
                &[],
                json!({ "plugins": { "type": "array", "items": { "type": "object" } } }),
            ),
            PL,
        ),
        d(
            "plugin.commands",
            "Slash commands exposed by plugins.",
            obj(&[], json!({})),
            obj(
                &[],
                json!({ "commands": { "type": "array", "items": { "type": "object" } } }),
            ),
            PL,
        ),
        d(
            "plugin.doctor",
            "Plugin health checks.",
            obj(&[], json!({})),
            obj(
                &["plugins"],
                json!({ "plugins": { "type": "array", "items": { "type": "object" } } }),
            ),
            PL,
        ),
        d(
            "plugin.ui.list",
            "Panels the installed plugins contribute.",
            obj(&[], json!({})),
            obj(
                &[],
                json!({ "surfaces": { "type": "array", "items": { "type": "object" } } }),
            ),
            PL,
        ),
        d(
            "plugin.ui.render",
            "Render one plugin panel.",
            obj(
                &["plugin", "surface", "id"],
                json!({
                    "plugin": { "type": "string" },
                    "surface": { "type": "string" },
                    "id": { "type": "string" }
                }),
            ),
            obj(
                &[],
                json!({
                    "title": { "type": "string" },
                    "node": { "type": ["object", "null"] },
                    "body": { "type": "string" }
                }),
            ),
            PL,
        ),
        d(
            "plugin.ui.action",
            "Report a UI action to the plugin that owns the panel.",
            obj(
                &["plugin", "id", "action"],
                json!({
                    "plugin": { "type": "string" },
                    "id": { "type": "string" },
                    "action": { "type": "string" },
                    "values": { "type": "object" }
                }),
            ),
            obj(&[], json!({ "ok": { "type": "boolean" } })),
            PL,
        ),
        d(
            "plugin.ui.pick",
            "Query a picker owned by a plugin panel.",
            obj(
                &["plugin", "id", "query"],
                json!({
                    "plugin": { "type": "string" },
                    "id": { "type": "string" },
                    "query": { "type": "string" }
                }),
            ),
            obj(
                &[],
                json!({ "items": { "type": "array", "items": { "type": "object" } } }),
            ),
            PL,
        ),
        u("plugin.start", "Start a stopped plugin.", PL),
        u("plugin.stop", "Stop a running plugin.", PL),
        u("plugin.restart", "Restart a plugin.", PL),
        u(
            "plugin.enable",
            "Enable a plugin so it loads on next start.",
            PL,
        ),
        u("plugin.disable", "Disable a plugin.", PL),
        u("plugin.uninstall", "Uninstall a plugin from the store.", PL),
        u(
            "asr.start",
            "Begin a speech-to-text utterance.",
            "crates/eixd/src/asr.rs",
        ),
        u(
            "asr.pcm",
            "Upload one PCM chunk of an utterance.",
            "crates/eixd/src/asr.rs",
        ),
        u(
            "asr.finish",
            "Finish an utterance and transcribe it.",
            "crates/eixd/src/asr.rs",
        ),
        u(
            "asr.cancel",
            "Cancel an in-flight utterance.",
            "crates/eixd/src/asr.rs",
        ),
        u(
            "asr.status",
            "Status of an utterance (null when unknown).",
            "crates/eixd/src/asr.rs",
        ),
        u(
            "voice.refine",
            "Rewrite a dictated prompt with the configured model.",
            "crates/eixd/src/asr.rs",
        ),
    ]
}

fn patch_result() -> Value {
    obj(
        &["accepted"],
        json!({
            "accepted": { "type": "boolean" },
            "applied": { "type": "boolean" },
            "conflict": { "type": "boolean" },
            "message": { "type": ["string", "null"] }
        }),
    )
}

/// `context.info` and `context.clear` both answer with the ledger.
fn context_ledger() -> Value {
    obj(
        &["entries", "sectors", "total_tokens", "budget_tokens"],
        json!({
            "entries": { "type": "array", "items": { "type": "object" } },
            "sectors": { "type": "array", "items": { "type": "object" } },
            "total_tokens": { "type": "integer" },
            "untrimmed_tokens": { "type": "integer" },
            "budget_tokens": { "type": "integer" },
            "trimmed": { "type": "integer" },
            "cache": { "type": "object" }
        }),
    )
}

fn plugin_settings_result() -> Value {
    obj(
        &["plugin", "values"],
        json!({
            "plugin": { "type": "string" },
            "schema": { "type": ["object", "null"] },
            "values": { "type": "object" }
        }),
    )
}

fn draft_result() -> Value {
    obj(
        &["session_id", "text"],
        json!({
            "session_id": { "type": "string" },
            "text": { "type": "string" },
            "updated_at": { "type": "integer" }
        }),
    )
}

fn schedule() -> Value {
    obj(
        &["id", "session_id", "kind", "prompt"],
        json!({
            "id": { "type": "string" },
            "session_id": { "type": "string" },
            "kind": { "type": "string", "description": "loop or once" },
            "prompt": { "type": "string" },
            "interval_secs": { "type": "integer" },
            "next_at": { "type": "integer" },
            "created_at": { "type": "integer" }
        }),
    )
}

fn integration_state() -> Value {
    obj(
        &["session_id", "status"],
        json!({
            "session_id": { "type": "string" },
            "status": { "type": "string" },
            "stage": { "type": ["string", "null"] },
            "base_branch": { "type": ["string", "null"] },
            "error": { "type": ["string", "null"] },
            "log_path": { "type": ["string", "null"] },
            "ready_at": { "type": ["integer", "null"] },
            "next_retry_at": { "type": ["integer", "null"] },
            "attempts": { "type": "integer" },
            "merged_commit": { "type": ["string", "null"] },
            "worktree_disabled": { "type": "boolean" },
            "updated_at": { "type": "integer" }
        }),
    )
}
