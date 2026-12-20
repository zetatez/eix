use super::*;

impl Daemon {
    /// Whether the owner let authenticated remote clients use `full` mode.
    ///
    /// Read from the trusted config on every call, so turning the option off
    /// takes effect for the next request instead of at the next restart. It is
    /// deliberately not a session field: a client cannot set it, and it never
    /// widens what any session may do — it only stops the remote fence from
    /// hiding a `full` capability the owner already granted locally.
    pub(super) fn remote_full_allowed(&self) -> bool {
        self.config.load().server.remote_full
    }

    pub(super) async fn handle_from(
        self: &Arc<Self>,
        request: &Request,
        origin: Origin,
    ) -> Response {
        match self.dispatch(request, origin).await {
            Ok(result) => Response::ok(request.id, result),
            Err(err) => match err.downcast_ref::<RpcError>() {
                Some(rpc) => Response::err(request.id, rpc.code.clone(), rpc.message.clone()),
                None => Response::err(request.id, "internal", format!("{err:#}")),
            },
        }
    }

    pub(super) async fn dispatch(
        self: &Arc<Self>,
        request: &Request,
        origin: Origin,
    ) -> Result<Value> {
        if origin == Origin::Remote {
            let full_allowed = self.remote_full_allowed();
            match request.method.as_str() {
                // A formatted shell command runs with the daemon user's own
                // environment; a shared token must not reach it.
                "shell.run" => {
                    return Err(rpc(
                        "forbidden",
                        "shell.run is only available over the local Unix socket",
                    ))
                }
                // Both mint or revoke credentials, or publish the session to
                // the open web: owner-only by design (see docs/http-api.md).
                "pair.create" | "pair.list" | "pair.revoke" => {
                    return Err(rpc(
                        "forbidden",
                        "pairing is only available over the local Unix socket",
                    ))
                }
                "share.create" | "share.list" | "share.stop" => {
                    return Err(rpc(
                        "forbidden",
                        "sharing is only available over the local Unix socket",
                    ))
                }
                // `full` mode is the owner's blanket opt-in: it permits
                // external writes and unsandboxed commands. `create_session`
                // and `set_cwd` also fence the workspace for remote callers.
                "session.mode" => {
                    let params: ModeParams = parse_params(request.params.clone())?;
                    if params.mode == SessionMode::Full && !full_allowed {
                        return Err(rpc("forbidden", "remote clients cannot enable full mode"));
                    }
                }
                "prompt.submit" => {
                    let params: SubmitParams = parse_params(request.params.clone())?;
                    let session = self.require_session(&params.session_id)?;
                    self.validate_remote_cwd(&session.cwd)?;
                    if self.session_mode(&session) == SessionMode::Full && !full_allowed {
                        return Err(rpc(
                            "forbidden",
                            "remote clients cannot run turns in full-mode sessions",
                        ));
                    }
                }
                // Integration can run tests and start an internal agent turn,
                // so it follows the same workspace and mode restrictions.
                "session.ready" | "integration.continue" => {
                    let params: SessionRef = parse_params(request.params.clone())?;
                    let session = self.require_session(&params.session_id)?;
                    self.validate_remote_cwd(&session.cwd)?;
                    if !full_allowed
                        && (session.mode == SessionMode::Full
                            || self.session_mode(&session) == SessionMode::Full)
                    {
                        return Err(rpc(
                            "forbidden",
                            "remote clients cannot prepare full-mode sessions",
                        ));
                    }
                }
                "session.worktree.remove" => {
                    let params: WorktreeRemoveParams = parse_params(request.params.clone())?;
                    let session = self.require_session(&params.session_id)?;
                    self.validate_remote_cwd(&session.cwd)?;
                }
                "session.fork" => {
                    let params: ForkParams = parse_params(request.params.clone())?;
                    let source = self.require_session(&params.session_id)?;
                    self.validate_remote_cwd(&source.cwd)?;
                    // A fork copies the persisted mode, so a temporary
                    // override must not make a full-mode session look safe.
                    if !full_allowed
                        && (source.mode == SessionMode::Full
                            || self.session_mode(&source) == SessionMode::Full)
                    {
                        return Err(rpc(
                            "forbidden",
                            "remote clients cannot fork full-mode sessions",
                        ));
                    }
                }
                "session.rewind" => {
                    let params: RewindParams = parse_params(request.params.clone())?;
                    let session = self.require_session(&params.session_id)?;
                    self.validate_remote_cwd(&session.cwd)?;
                    // Rewind forks the persisted mode as well.
                    if !full_allowed
                        && (session.mode == SessionMode::Full
                            || self.session_mode(&session) == SessionMode::Full)
                    {
                        return Err(rpc(
                            "forbidden",
                            "remote clients cannot rewind full-mode sessions",
                        ));
                    }
                }
                "project.open" => {
                    let params: ProjectOpenParams = parse_params(request.params.clone())?;
                    self.validate_remote_cwd(&params.cwd)?;
                }
                "session.import" => {
                    // The document carries its own mode and working directory;
                    // a remote caller must not smuggle in either.
                    let params: SessionImportParams = parse_params(request.params.clone())?;
                    if let Some(cwd) = params.cwd.as_deref() {
                        self.validate_remote_cwd(cwd)?;
                    }
                    let document: SessionExport = serde_json::from_str(&params.json)
                        .map_err(|err| rpc("invalid_export", format!("invalid export: {err}")))?;
                    if document.session.mode == SessionMode::Full && !full_allowed {
                        return Err(rpc(
                            "forbidden",
                            "remote clients cannot import full-mode sessions",
                        ));
                    }
                }
                _ => {}
            }
        }
        match request.method.as_str() {
            "hello" => Ok(serde_json::to_value(HelloResult {
                protocol: PROTOCOL_VERSION,
                version: eix_core::build_version!().to_string(),
                pid: std::process::id(),
                model: self.default_model(),
                base_url: self.config.load().default_provider().base_url.clone(),
                sessions: self.store.session_count()?,
                max_parallel_subagents: self.subagent_concurrency.load(Ordering::Relaxed),
                build: self.build.clone(),
                config_path: self.config_path.display().to_string(),
                config_loaded_at_ms: self
                    .config_loaded_at_ms
                    .load(std::sync::atomic::Ordering::Relaxed),
                started_at_ms: self.started_at_ms,
                exe: self.exe.display().to_string(),
                sha256: self.exe_sha256.clone(),
            })?),
            "ping" => Ok(json!({ "pong": true, "ts": now_ms() })),
            "session.list" => {
                let include_archived = request
                    .params
                    .get("include_archived")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let mut sessions = self
                    .store
                    .list_sessions_including_async(include_archived)
                    .await?;
                self.effective_modes(&mut sessions);
                Ok(serde_json::to_value(SessionList {
                    sessions,
                    projects: self.store.list_projects()?,
                    counts: self.project_counts().await?,
                })?)
            }
            // Projects are derived from session workspaces, so listing them is
            // a pure read: no project row is created until a session exists in
            // it. Backfilling here would spawn `git` calls per cwd on every
            // list, which is why assignment happens at session creation.
            "project.list" => Ok(serde_json::to_value(eix_core::ProjectList {
                projects: self.store.list_projects()?,
                counts: self.project_counts().await?,
            })?),
            // Remove the grouping row only. Threads, event logs and files are
            // untouched; sessions are detached so they fall back to cwd groups.
            "project.delete" => {
                let params: eix_core::ProjectRef = parse_params(request.params.clone())?;
                let deleted = self.store.delete_project(&params.project_id)?;
                if !deleted {
                    return Err(rpc("not_found", "unknown project"));
                }
                self.emit_value(
                    "project.deleted",
                    json!({ "project_id": params.project_id }),
                );
                Ok(json!({ "deleted": true }))
            }
            // Explicit fallback for a project whose coordinator was deleted or
            // never created. Idempotent: an existing coordinator is reused.
            "project.coordinator" => {
                let params: eix_core::ProjectRef = parse_params(request.params.clone())?;
                if self.store.get_project(&params.project_id)?.is_none() {
                    return Err(rpc("not_found", "unknown project"));
                }
                let session = self
                    .ensure_coordinator(&params.project_id)
                    .await?
                    .ok_or_else(|| rpc("not_found", "project root is gone"))?;
                let project = self
                    .store
                    .get_project(&params.project_id)?
                    .ok_or_else(|| rpc("not_found", "unknown project"))?;
                Ok(serde_json::to_value(eix_core::ProjectCoordinatorResult {
                    project,
                    session,
                })?)
            }
            "project.open" => {
                let params: eix_core::ProjectOpenParams = parse_params(request.params.clone())?;
                let result = self
                    .ensure_coordinator_for_cwd(&params.cwd)
                    .await?
                    .ok_or_else(|| rpc("not_found", "project root is gone"))?;
                Ok(serde_json::to_value(result)?)
            }
            "project.inbox" => {
                let params: eix_core::ProjectRef = parse_params(request.params.clone())?;
                Ok(serde_json::to_value(
                    self.project_inbox(&params.project_id).await?,
                )?)
            }
            "task.create" => {
                let params: eix_core::TaskCreateParams = parse_params(request.params.clone())?;
                let task = self.create_task(params).await?;
                Ok(serde_json::to_value(eix_core::TaskResult { task })?)
            }
            "task.list" => {
                let params: eix_core::TaskListParams = parse_params(request.params.clone())?;
                let tasks = self.store.list_tasks(&params.project_id)?;
                // A lease belongs to a task in this project. Match against the
                // rows just loaded instead of issuing one `get_task` per held
                // path.
                let project_tasks: std::collections::HashSet<&str> =
                    tasks.iter().map(|task| task.id.as_str()).collect();
                let locks = self.write_locks.held_paths();
                let leases = locks
                    .into_iter()
                    .filter(|(_, owner)| project_tasks.contains(owner.task_id.as_str()))
                    .map(|(path, owner)| eix_core::TaskLease {
                        path: path.to_string_lossy().to_string(),
                        task_id: owner.task_id,
                        session_id: owner.session_id,
                    })
                    .collect();
                Ok(serde_json::to_value(eix_core::TaskList {
                    project_id: params.project_id,
                    tasks,
                    leases,
                })?)
            }
            "task.assign" => {
                let params: eix_core::TaskAssignParams = parse_params(request.params.clone())?;
                let task = self.assign_task(params).await?;
                Ok(serde_json::to_value(eix_core::TaskResult { task })?)
            }
            "task.cancel" => {
                let id = request
                    .params
                    .get("task_id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| rpc("invalid_params", "task_id is required"))?;
                let task = self.cancel_task_by_id(id, None).await?;
                Ok(serde_json::to_value(eix_core::TaskResult { task })?)
            }
            "session.archive" => {
                let params: SessionArchiveParams = parse_params(request.params.clone())?;
                let session = self
                    .store
                    .set_session_archived(&params.session_id, params.archived)?
                    .ok_or_else(|| rpc("not_found", "unknown session"))?;
                // A prompt queued behind the session's turn has nowhere to go
                // once it is archived; drop it instead of retaining it.
                self.store.clear_queued(&params.session_id)?;
                self.emit_value("session.updated", serde_json::to_value(&session)?);
                Ok(serde_json::to_value(SessionResult { session })?)
            }
            "session.delete" => {
                let params: SessionRef = parse_params(request.params.clone())?;
                if self.turns.lock().await.contains_key(&params.session_id) {
                    return Err(rpc("busy", "cannot delete a running session"));
                }
                let deleted = self.store.delete_session(&params.session_id)?;
                if !deleted {
                    return Err(rpc("not_found", "unknown session"));
                }
                // A task dispatched here would keep its leases forever once the
                // session row is gone: nothing is left to finish it.
                self.cancel_tasks_for_session(&params.session_id, "its session was deleted")?;
                // The project survives a deleted coordinator; the pointer must
                // not dangle until the next session creation replaces it.
                self.store.clear_coordinator(&params.session_id)?;
                self.todos.lock().await.remove(&params.session_id);
                // `ON DELETE CASCADE` already removed the session's queue.
                self.forget_finished_turn(&params.session_id);
                self.remove_spill(&params.session_id);
                // Nothing can rewind to these bytes once the rows are gone.
                self.snapshots.remove_session(&params.session_id);
                self.emit_value(
                    "session.deleted",
                    json!({ "session_id": params.session_id }),
                );
                self.gc_blobs_in_background();
                Ok(json!({ "deleted": true }))
            }
            // Frontends open a session before the first prompt so they can
            // render the composer and bind a daemon-side draft. If the pane is
            // closed without any input, discard that unused row instead of
            // leaving it in the session picker forever.
            "session.delete_if_empty" => {
                let params: SessionRef = parse_params(request.params.clone())?;
                // A running turn may not have persisted its first event yet;
                // never race it with a cleanup delete.
                if self.turns.lock().await.contains_key(&params.session_id) {
                    return Ok(json!({ "deleted": false }));
                }
                let deleted = self.store.delete_session_if_unused(&params.session_id)?;
                if deleted {
                    self.cancel_tasks_for_session(&params.session_id, "its session was discarded")?;
                    self.store.clear_coordinator(&params.session_id)?;
                    self.todos.lock().await.remove(&params.session_id);
                    self.forget_finished_turn(&params.session_id);
                    self.remove_spill(&params.session_id);
                    self.snapshots.remove_session(&params.session_id);
                    self.emit_value(
                        "session.deleted",
                        json!({ "session_id": params.session_id }),
                    );
                    self.gc_blobs_in_background();
                }
                Ok(json!({ "deleted": deleted }))
            }
            "session.rewind_to" => {
                let params: RewindToParams = parse_params(request.params.clone())?;
                let result = self.rewind_to(params).await?;
                Ok(serde_json::to_value(result)?)
            }
            // Remove one user turn, roll back only its file changes, and return
            // the message for re-editing. Later turns stay untouched.
            "session.revert" => {
                let params: RevertParams = parse_params(request.params.clone())?;
                let result = self.revert(params).await?;
                Ok(serde_json::to_value(result)?)
            }
            "session.undo" | "session.redo" => {
                let params: SessionRef = parse_params(request.params.clone())?;
                if self.turns.lock().await.contains_key(&params.session_id) {
                    return Err(rpc("busy", "cannot undo while a turn is running"));
                }
                let result = if request.method == "session.undo" {
                    self.undo_with_files(&params.session_id).await?
                } else {
                    self.redo_with_files(&params.session_id).await?
                };
                Ok(serde_json::to_value(result)?)
            }
            "shell.run" => {
                let params: ShellRunParams = parse_params(request.params.clone())?;
                let command = params.command.trim();
                if command.is_empty() {
                    return Err(rpc("invalid", "shell command is empty"));
                }
                let session = self.require_session(&params.session_id)?;
                let cwd = session.cwd.clone();
                let mode = self.session_mode(&session);
                let decision = {
                    let config = self.config.load();
                    permission_decide(
                        "exec_command",
                        &json!({ "cmd": command }),
                        &cwd,
                        &config,
                        mode,
                        &[],
                        false,
                    )
                };
                let call_id = format!("shell-{}", Uuid::new_v4());
                self.record_permission(
                    &params.session_id,
                    &call_id,
                    "exec_command",
                    &decision,
                    mode,
                    None,
                )?;
                if decision.action == PermissionAction::Deny {
                    return Err(rpc("permission_denied", decision.reason));
                }
                let mutating = decision.risk.mutates_workspace();
                if mutating {
                    // A user shell command can change the workspace too.
                    self.read_cache.lock().await.invalidate();
                }
                let arguments = json!({ "command": command });
                let call = ToolCall {
                    id: call_id.clone(),
                    kind: "function".to_string(),
                    function: FunctionCall {
                        name: "exec_command".to_string(),
                        arguments: arguments.to_string(),
                    },
                };
                let event = self.store.append_event(
                    &params.session_id,
                    EventKind::ToolCall,
                    payload(&ToolCallPayload {
                        call_id: call_id.clone(),
                        tool: "exec_command".to_string(),
                        arguments: arguments.clone(),
                    }),
                )?;
                self.emit_event(&event);
                if self.config.load().tools.snapshots && mutating {
                    let result = self
                        .snapshots
                        .capture_tree(&params.session_id, "exec_command", &call_id, &cwd)
                        .await;
                    let _ = self
                        .record_snapshot(
                            &params.session_id,
                            "exec_command",
                            &call_id,
                            Scope::Tree,
                            result,
                        )
                        .await?;
                }
                let outcome = tools::execute(
                    "exec_command",
                    &arguments,
                    &cwd,
                    self.config.load().as_ref(),
                )
                .await;
                self.record_tool_result(
                    &params.session_id,
                    &call,
                    outcome.ok,
                    false,
                    &outcome.output,
                    outcome.duration_ms,
                )?;
                Ok(serde_json::to_value(ShellRunResult {
                    ok: outcome.ok,
                    output: outcome.output,
                })?)
            }
            "session.todos" => {
                let params: SessionRef = parse_params(request.params.clone())?;
                let items = self
                    .todos
                    .lock()
                    .await
                    .get(&params.session_id)
                    .cloned()
                    .unwrap_or_default();
                Ok(serde_json::to_value(eix_core::TodoList { items })?)
            }
            "session.export" => {
                let params: SessionRef = parse_params(request.params.clone())?;
                let session = self.require_session(&params.session_id)?;
                let mut events = self.store.events_async(&params.session_id).await?;
                // Exports must remain portable: inline image bytes even when
                // this daemon stores them as blobs.
                for event in &mut events {
                    self.hydrate_event_images(event).await?;
                }
                let document = SessionExport {
                    version: SESSION_EXPORT_VERSION,
                    session,
                    events,
                };
                Ok(serde_json::to_value(SessionExportResult {
                    json: serde_json::to_string_pretty(&document)?,
                })?)
            }
            "session.import" => {
                let params: SessionImportParams = parse_params(request.params.clone())?;
                let document: SessionExport = serde_json::from_str(&params.json)
                    .map_err(|err| rpc("invalid_export", format!("invalid export: {err}")))?;
                if document.version != SESSION_EXPORT_VERSION {
                    return Err(rpc(
                        "invalid_export",
                        format!(
                            "unsupported export version {} (expected {})",
                            document.version, SESSION_EXPORT_VERSION
                        ),
                    ));
                }
                let mut session = document.session;
                session.id = Uuid::new_v4().to_string();
                session.status = SessionStatus::Idle;
                session.parent_id = None;
                session.forked_from_seq = None;
                session.worktree = None;
                session.origin = SessionOrigin::User;
                session.archived = false;
                if let Some(name) = params.name {
                    session.name = name;
                }
                if let Some(cwd) = params.cwd {
                    session.cwd = cwd;
                }
                let now = eix_core::now_ms();
                session.created_at = now;
                session.updated_at = now;
                self.store.create_session(&session)?;
                for mut event in document.events {
                    event.session_id = session.id.clone();
                    // Make imported inline images local blobs. Exports carry
                    // inline bytes precisely so this does not depend on the
                    // exporting machine's blob directory.
                    self.store_event_images(&mut event).await?;
                    self.store.insert_event(&event)?;
                }
                Ok(serde_json::to_value(SessionResult { session })?)
            }
            "session.input_history" => {
                let params: SessionRef = parse_params(request.params.clone())?;
                self.require_session(&params.session_id)?;
                let since = request
                    .params
                    .get("since")
                    .and_then(Value::as_i64)
                    .ok_or_else(|| anyhow::anyhow!("input history requires since"))?;
                let before_seq = request
                    .params
                    .get("before_seq")
                    .and_then(Value::as_u64)
                    .unwrap_or(u64::MAX);
                let limit = request
                    .params
                    .get("limit")
                    .and_then(Value::as_u64)
                    .unwrap_or(500)
                    .clamp(1, 1000) as usize;
                let mut events = self
                    .store
                    .user_messages_window_async(&params.session_id, since, before_seq, limit + 1)
                    .await?;
                let has_more = events.len() > limit;
                events.truncate(limit);
                for event in &mut events {
                    event.payload = json!({"text": event.payload.get("text").and_then(Value::as_str).unwrap_or("")});
                }
                Ok(json!({"events": events, "has_more": has_more}))
            }
            "session.timeline" => {
                let params: SessionRef = parse_params(request.params.clone())?;
                let limit = request
                    .params
                    .get("limit")
                    .and_then(Value::as_u64)
                    .unwrap_or(100)
                    .clamp(1, 1_000) as usize;
                let events = self
                    .store
                    .recent_user_messages_async(&params.session_id, limit)
                    .await?;
                let items: Vec<TimelineItem> = events
                    .into_iter()
                    .filter_map(|event| {
                        let preview = timeline_preview(event.kind, &event.payload)?;
                        Some(TimelineItem {
                            seq: event.seq,
                            ts: event.ts,
                            kind: event.kind.as_str().to_string(),
                            preview,
                        })
                    })
                    .collect();
                Ok(serde_json::to_value(TimelineResult { items })?)
            }
            "session.create" => {
                let params: CreateSessionParams = parse_params(request.params.clone())?;
                Ok(serde_json::to_value(SessionResult {
                    session: self.create_session(params, origin).await?,
                })?)
            }
            "model.list" => {
                // `model.list` had no parameters before `refresh` existed, so
                // older SDKs and scripts still send JSON null. Treat that as
                // "no refresh" instead of rejecting them, while a malformed
                // object keeps surfacing as `invalid_params`.
                let params: ModelListParams = if request.params.is_null() {
                    ModelListParams::default()
                } else {
                    parse_params(request.params.clone())?
                };
                let (models, warnings, stale) = self.model_catalog(params.refresh).await;
                Ok(serde_json::to_value(ModelListResult {
                    models,
                    stale,
                    warnings,
                    default_model: self.default_model(),
                    providers: self.provider_auth_info(),
                })?)
            }
            "model.use" => {
                let params: ModelUseParams = parse_params(request.params.clone())?;
                let model = self.use_model(params.model)?;
                self.emit_value("model.updated", json!({ "model": model, "default": true }));
                Ok(serde_json::to_value(ModelUseResult { model })?)
            }
            "config.reload" => {
                let paths = self.reload_config().await?;
                Ok(json!({
                    "reloaded": true,
                    "paths": paths,
                    "max_parallel_subagents": self.subagent_concurrency.load(Ordering::Relaxed),
                }))
            }
            "config.subagents" => {
                let params: SubagentConcurrencyParams = parse_params(request.params.clone())?;
                if !eix_core::subagent_concurrency_supported(params.max_parallel_subagents) {
                    return Err(rpc(
                        "invalid_params",
                        "max_parallel_subagents must be one of 2, 4, 8, 16, 32, 64, 128, 256",
                    ));
                }
                self.subagent_concurrency
                    .store(params.max_parallel_subagents, Ordering::Relaxed);
                Ok(json!({
                    "max_parallel_subagents": params.max_parallel_subagents,
                }))
            }
            "agent.list" => {
                let params: SessionRef = parse_params(request.params.clone())?;
                let cwd = self
                    .require_session(&params.session_id)
                    .map(|session| session.cwd.clone())
                    .unwrap_or_else(|_| {
                        std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
                    });
                let config = self.config.load();
                Ok(serde_json::to_value(AgentListResult {
                    agents: eix_core::load_agents(&cwd, &config.compations),
                })?)
            }
            "mcp.list" => {
                let mut mcp = self.mcp.lock().await;
                mcp.ensure_loaded(self.config.load().as_ref()).await;
                mcp.refresh(self.config.load().as_ref()).await;
                let statuses = mcp.status();
                let servers = self
                    .config
                    .load()
                    .mcp
                    .servers
                    .iter()
                    .map(|(name, server)| {
                        let status = statuses.iter().find(|status| &status.name == name);
                        McpServerInfo {
                            name: name.clone(),
                            enabled: server.enabled,
                            command: server.endpoint().to_string(),
                            tools: status.map(|status| status.tools).unwrap_or(0),
                            resources: status.map(|status| status.resources).unwrap_or(0),
                            prompts: status.map(|status| status.prompts).unwrap_or(0),
                            error: status.and_then(|status| status.error.clone()),
                        }
                    })
                    .collect();
                Ok(serde_json::to_value(McpListResult { servers })?)
            }
            "mcp.reload" => {
                // Drop cached connections so a new token (or a config edit)
                // takes effect without restarting the daemon.
                self.mcp.lock().await.clear();
                Ok(json!({ "ok": true }))
            }
            "mcp.set_enabled" => {
                let name = request
                    .params
                    .get("name")
                    .and_then(Value::as_str)
                    .ok_or_else(|| rpc("invalid_params", "mcp.set_enabled needs `name`"))?;
                let enabled = request
                    .params
                    .get("enabled")
                    .and_then(Value::as_bool)
                    .ok_or_else(|| rpc("invalid_params", "mcp.set_enabled needs `enabled`"))?;
                let config = self.config.load_full();
                if !config.mcp.servers.contains_key(name) {
                    return Err(rpc(
                        "invalid_params",
                        format!("unknown mcp server {name:?}"),
                    ));
                }
                // Flagged before the write: the watcher polls from another
                // task, so setting it afterwards could race with a tick and
                // trigger a full reload (which restarts plugins). The
                // in-memory config is updated below.
                self.self_config_write.store(true, Ordering::SeqCst);
                config.write_mcp_server_enabled(name, enabled)?;
                let mut next = (*config).clone();
                if let Some(server) = next.mcp.servers.get_mut(name) {
                    server.enabled = enabled;
                }
                self.config.store(Arc::new(next));
                // Drop cached clients: a disabled server must not answer
                // another tool call, and a re-enabled one is respawned on the
                // next turn or `mcp.list`.
                self.mcp.lock().await.clear();
                Ok(json!({ "name": name, "enabled": enabled }))
            }
            "pair.create" => {
                let name = request
                    .params
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let scope = request
                    .params
                    .get("scope")
                    .and_then(Value::as_str)
                    .map(|value| {
                        TokenScope::parse(value).ok_or_else(|| {
                            rpc(
                                "invalid_params",
                                "scope must be one of read, submit, approve, full",
                            )
                        })
                    })
                    .transpose()?
                    .unwrap_or(TokenScope::Full);
                let (code, expires_at) = self.create_pairing_code(name, scope);
                let http = self
                    .config
                    .load()
                    .server
                    .http
                    .as_deref()
                    .map(str::trim)
                    .filter(|addr| !addr.is_empty())
                    .map(|addr| format!("http://{addr}/pair"));
                Ok(json!({
                    "code": code,
                    "expires_at": expires_at,
                    "http": http,
                    "scope": scope,
                }))
            }
            "pair.list" => Ok(json!({
                "clients": self.store.list_client_tokens()?,
            })),
            "pair.revoke" => {
                let id = request
                    .params
                    .get("id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| rpc("invalid_params", "pair.revoke needs `id`"))?;
                Ok(json!({ "revoked": self.store.revoke_client_token(id)? }))
            }
            "share.create" => {
                let params: ShareCreateParams = parse_params(request.params.clone())?;
                Ok(serde_json::to_value(self.share_create(params)?)?)
            }
            "share.stop" => {
                let params: ShareStopParams = parse_params(request.params.clone())?;
                Ok(serde_json::to_value(self.share_stop(params)?)?)
            }
            "share.list" => Ok(serde_json::to_value(self.share_list()?)?),
            "plugin.list" => {
                let list: PluginListResult = self.plugins.list().await;
                Ok(serde_json::to_value(list)?)
            }
            "plugin.commands" => {
                let list: PluginCommandList = self.plugins.commands().await;
                Ok(serde_json::to_value(list)?)
            }
            "plugin.ui.list" => Ok(serde_json::to_value(self.plugins.ui_surfaces().await)?),
            "plugin.ui.render" => {
                let params: PluginUiRenderParams = parse_params(request.params.clone())?;
                Ok(serde_json::to_value(
                    self.plugins.render_ui(&params).await?,
                )?)
            }
            "plugin.ui.action" => {
                let params: PluginUiActionParams = parse_params(request.params.clone())?;
                Ok(serde_json::to_value(
                    self.plugins.ui_action(&params).await?,
                )?)
            }
            "plugin.ui.pick" => {
                let params: PluginUiPickParams = parse_params(request.params.clone())?;
                Ok(serde_json::to_value(self.plugins.ui_pick(&params).await?)?)
            }
            "plugin.command.run" => {
                let params: PluginCommandRunParams = parse_params(request.params.clone())?;
                let session = self.require_session(&params.session_id)?;
                let result = self
                    .plugins
                    .run_command(
                        &params.name,
                        &params.arguments,
                        &params.session_id,
                        &session.cwd,
                    )
                    .await?;
                Ok(serde_json::to_value(result)?)
            }
            "plugin.settings" => {
                let name = request
                    .params
                    .get("name")
                    .and_then(Value::as_str)
                    .ok_or_else(|| rpc("invalid_params", "plugin.settings needs `name`"))?;
                let config = self.config.load_full();
                let result: PluginSettingsResult = self.plugins.settings(name, &config).await?;
                Ok(serde_json::to_value(result)?)
            }
            "plugin.settings.set" => {
                let name = request
                    .params
                    .get("name")
                    .and_then(Value::as_str)
                    .ok_or_else(|| rpc("invalid_params", "plugin.settings.set needs `name`"))?;
                let values = request
                    .params
                    .get("values")
                    .or_else(|| request.params.get("settings"))
                    .cloned()
                    .ok_or_else(|| rpc("invalid_params", "plugin.settings.set needs `values`"))?;
                let config = self.config.load_full();
                // Flagged before the write: the watcher polls from another
                // task, so setting it afterwards could race with a tick and
                // trigger a full reload of every plugin.
                self.self_config_write.store(true, Ordering::SeqCst);
                let result = match self.plugins.set_settings(name, &values, &config).await {
                    Ok(result) => result,
                    Err(err) => {
                        // Validation happens before the write; a failed write
                        // may or may not have touched the file, so let the
                        // watcher observe it normally.
                        self.self_config_write.store(false, Ordering::SeqCst);
                        return Err(err);
                    }
                };
                // Mirror the write in memory so `plugin.settings` and the next
                // turn see it without waiting for the file watcher.
                let merged: BTreeMap<String, Value> = serde_json::from_value(result.values.clone())
                    .context("plugin settings are not an object")?;
                let mut next = (*config).clone();
                if let Some(plugin) = next.plugins.get_mut(name) {
                    plugin.settings = merged;
                }
                self.config.store(Arc::new(next));
                self.config_rev.fetch_add(1, Ordering::Relaxed);
                self.emit_value(
                    "plugin.settings.changed",
                    json!({"plugin": name, "values": result.values}),
                );
                Ok(serde_json::to_value(result)?)
            }
            "plugin.restart" => {
                let name = request
                    .params
                    .get("name")
                    .and_then(Value::as_str)
                    .ok_or_else(|| rpc("invalid_params", "plugin.restart needs `name`"))?;
                let config = self.config.load_full();
                self.plugins.restart(name, &config).await?;
                Ok(json!({"restarted": name}))
            }
            "plugin.start" => {
                let name = request
                    .params
                    .get("name")
                    .and_then(Value::as_str)
                    .ok_or_else(|| rpc("invalid_params", "plugin.start needs `name`"))?;
                let config = self.config.load_full();
                self.plugins.start(name, &config).await?;
                Ok(json!({"started": name}))
            }
            "plugin.stop" => {
                let name = request
                    .params
                    .get("name")
                    .and_then(Value::as_str)
                    .ok_or_else(|| rpc("invalid_params", "plugin.stop needs `name`"))?;
                self.plugins.stop(name).await?;
                Ok(json!({"stopped": name}))
            }
            "plugin.enable" => {
                let name = request
                    .params
                    .get("name")
                    .and_then(Value::as_str)
                    .ok_or_else(|| rpc("invalid_params", "plugin.enable needs `name`"))?;
                let config = self.config.load_full();
                let Some(entry) = config.plugins.get(name) else {
                    return Err(rpc("invalid_params", format!("unknown plugin {name:?}")));
                };
                let is_group = entry.is_group();
                config.write_plugin_enabled(name, true)?;
                self.self_config_write.store(true, Ordering::SeqCst);
                let mut next = (*config).clone();
                if let Some(entry) = next.plugins.get_mut(name) {
                    entry.enabled = true;
                }
                self.config.store(Arc::new(next));
                let next = self.config.load_full();
                if is_group {
                    // A group is a child list, so enabling it re-scopes a
                    // subtree: that is a reconciliation, not a single start.
                    self.plugins.load(&next).await;
                } else {
                    self.plugins.start(name, &next).await?;
                }
                Ok(json!({"enabled": name}))
            }
            "plugin.disable" => {
                let name = request
                    .params
                    .get("name")
                    .and_then(Value::as_str)
                    .ok_or_else(|| rpc("invalid_params", "plugin.disable needs `name`"))?;
                let config = self.config.load_full();
                let plugin = config
                    .plugins
                    .get(name)
                    .cloned()
                    .ok_or_else(|| rpc("invalid_params", format!("unknown plugin {name:?}")))?;
                let is_group = plugin.is_group();
                config.write_plugin_enabled(name, false)?;
                self.self_config_write.store(true, Ordering::SeqCst);
                let mut next = (*config).clone();
                if let Some(entry) = next.plugins.get_mut(name) {
                    entry.enabled = false;
                }
                self.config.store(Arc::new(next));
                let next = self.config.load_full();
                if is_group {
                    // Otherwise the children keep running while the group that
                    // scopes them is marked disabled, which is the one state the
                    // tree is not allowed to be in.
                    self.plugins.load(&next).await;
                } else {
                    self.plugins.disable(name, &plugin).await;
                }
                Ok(json!({"disabled": name}))
            }
            "plugin.uninstall" => {
                let name = request
                    .params
                    .get("name")
                    .and_then(Value::as_str)
                    .ok_or_else(|| rpc("invalid_params", "plugin.uninstall needs `name`"))?;
                if name.contains(['/', '\\']) || name == "." || name == ".." {
                    return Err(rpc(
                        "invalid_params",
                        "plugin name is not a safe path component",
                    ));
                }
                let config = self.config.load_full();
                config.remove_plugin_config(name)?;
                self.self_config_write.store(true, Ordering::SeqCst);
                let mut next = (*config).clone();
                next.plugins.remove(name);
                self.config.store(Arc::new(next));
                self.plugins.forget(name).await;
                // Only the managed install directory is deleted. A plugin
                // loaded from an arbitrary path in config is left alone.
                let root = eix_core::config::config_dir().join("plugins");
                let directory = root.join(name);
                let mut removed_files = false;
                if let Ok(root) = root.canonicalize() {
                    if let Ok(dir) = directory.canonicalize() {
                        if dir.starts_with(&root) && dir.is_dir() {
                            std::fs::remove_dir_all(&dir)
                                .with_context(|| format!("cannot remove {}", dir.display()))?;
                            removed_files = true;
                        }
                    }
                }
                Ok(json!({"uninstalled": name, "removed_files": removed_files}))
            }
            "plugin.logs" => {
                let params: PluginLogsParams = parse_params(request.params.clone())?;
                Ok(serde_json::to_value(self.plugins.logs(&params))?)
            }
            "plugin.logs.clear" => {
                let name = request.params.get("name").and_then(Value::as_str);
                self.plugins.clear_logs(name);
                Ok(json!({"ok": true}))
            }
            "plugin.doctor" => Ok(serde_json::to_value(self.plugins.doctor().await)?),
            "stats" => Ok(serde_json::to_value(self.stats().await?)?),
            "asr.start" => {
                let config = self.config.load();
                let voice = &config.voice;
                let session_id = request
                    .params
                    .get("session_id")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
                    .map(str::to_string);
                let slot = voice
                    .cloud
                    .credential
                    .clone()
                    .unwrap_or_else(|| voice.cloud.provider.credential_key().to_string());
                let api_key = self
                    .auth
                    .load(&slot)
                    .ok()
                    .flatten()
                    .and_then(|credential| credential.api_key);
                // The rewrite pass is opt-in and separate from the ASR backend:
                // a local engine plus a cloud model is the usual combination.
                // A client that refines once per dictation opts out here; the
                // default keeps the per-utterance pass for everyone else.
                let per_utterance = request
                    .params
                    .get("refine")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                let refiner = (per_utterance && voice.refine.enabled).then(|| {
                    let route = config.route(voice.refine.model.trim());
                    crate::asr::Refiner::new(
                        self.provider.load_full(),
                        route,
                        &voice.refine,
                        &voice.vocabulary,
                    )
                });
                let started = self
                    .asr
                    .start(voice, session_id, api_key, refiner)
                    .await
                    .map_err(asr_error)?;
                Ok(json!({
                    "utterance_id": started.utterance_id,
                    "format": started.format,
                    "caps": started.caps,
                    "backend": started.backend,
                    // Chunked upload endpoint, for clients that would rather
                    // stream audio than base64 it through JSON.
                    "upload": format!("/asr/{}/pcm", started.utterance_id),
                }))
            }
            "asr.pcm" => {
                let utterance_id = request
                    .params
                    .get("utterance_id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| rpc("invalid_params", "asr.pcm needs `utterance_id`"))?;
                let encoded = request
                    .params
                    .get("pcm")
                    .and_then(Value::as_str)
                    .ok_or_else(|| rpc("invalid_params", "asr.pcm needs base64 `pcm`"))?;
                let pcm = base64::engine::general_purpose::STANDARD
                    .decode(encoded)
                    .map_err(|_| rpc("invalid_params", "`pcm` is not valid base64"))?;
                let bytes = self.asr.push(utterance_id, pcm).await.map_err(asr_error)?;
                Ok(json!({ "bytes": bytes }))
            }
            "asr.finish" => {
                let utterance_id = request
                    .params
                    .get("utterance_id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| rpc("invalid_params", "asr.finish needs `utterance_id`"))?;
                self.asr.finish(utterance_id).await.map_err(asr_error)?;
                Ok(json!({ "ok": true }))
            }
            "asr.cancel" => {
                let utterance_id = request
                    .params
                    .get("utterance_id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| rpc("invalid_params", "asr.cancel needs `utterance_id`"))?;
                self.asr.cancel(utterance_id).await.map_err(asr_error)?;
                Ok(json!({ "ok": true }))
            }
            "asr.status" => {
                let utterance_id = request
                    .params
                    .get("utterance_id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| rpc("invalid_params", "asr.status needs `utterance_id`"))?;
                Ok(self.asr.status(utterance_id).await.unwrap_or(Value::Null))
            }
            // One rewrite for a whole dictation, for clients that split the
            // audio into several utterances: refining each of them would send
            // the same instructions once per pause.
            "voice.refine" => {
                let text = request
                    .params
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .trim()
                    .to_string();
                let config = self.config.load();
                let voice = &config.voice;
                if !voice.refine.enabled || text.is_empty() {
                    return Ok(json!({ "text": text, "refined": false }));
                }
                let route = config.route(voice.refine.model.trim());
                let refiner = crate::asr::Refiner::new(
                    self.provider.load_full(),
                    route,
                    &voice.refine,
                    &voice.vocabulary,
                );
                Ok(match refiner.rewrite(&text).await {
                    crate::asr::Rewrite::Edited(edited) => {
                        json!({ "text": edited, "refined": true })
                    }
                    // A failed pass keeps the raw text, exactly as the
                    // per-utterance path does.
                    crate::asr::Rewrite::Unchanged | crate::asr::Rewrite::Failed => {
                        json!({ "text": text, "refined": false, "degraded": true })
                    }
                })
            }
            "lsp.workspace" => {
                let params: LspWorkspaceParams = parse_params(request.params.clone())?;
                let session = self.require_session(&params.session_id)?;
                let config = self.config.load();
                let mut lsp = self.lsp.lock().await;
                let result = lsp
                    .workspace(
                        &config,
                        &session.cwd,
                        params.max_files.unwrap_or(200).clamp(1, 2000),
                    )
                    .await?;
                Ok(serde_json::to_value(result)?)
            }
            "session.model" => {
                let params: SessionModelParams = parse_params(request.params.clone())?;
                Ok(serde_json::to_value(SessionResult {
                    session: self.set_model(params)?,
                })?)
            }
            "session.plan_model" => {
                let params: SessionModelParams = parse_params(request.params.clone())?;
                Ok(serde_json::to_value(SessionResult {
                    session: self.set_plan_model(params)?,
                })?)
            }
            "session.agent" => {
                let params: SessionAgentParams = parse_params(request.params.clone())?;
                Ok(serde_json::to_value(SessionResult {
                    session: self.set_agent(params)?,
                })?)
            }
            "session.fork" => {
                let params: ForkParams = parse_params(request.params.clone())?;
                let source = self.require_session(&params.session_id)?;
                if let Some(at) = params.at_seq {
                    let max = self.store.max_seq(&source.id)?;
                    if at < 1 || at > max + 1 {
                        return Err(rpc(
                            "invalid_params",
                            format!("at_seq must be between 1 and {}", max + 1),
                        ));
                    }
                }
                let name = match params.name {
                    Some(name) => name.trim().to_string(),
                    None => self.fork_name(&source),
                };
                if name.is_empty() {
                    return Err(rpc("invalid_params", "name must not be empty"));
                }
                // A fork shares the source workspace by default. Only an
                // explicit `worktree: true` creates a branch and checkout;
                // eix never turns a fork into a worktree on its own.
                let want_worktree = params.worktree.unwrap_or(false);
                let mut base_branch = None;
                let created = if want_worktree {
                    let repo = crate::worktree::main_repo(&source.cwd)
                        .await
                        .or_else(|| Some(source.cwd.clone()))
                        .unwrap_or_else(|| source.cwd.clone());
                    // A fork of a worktree session should branch from that
                    // session's base branch, not from its temporary `eix/...`
                    // branch. A shared source has no temporary branch, so use
                    // the branch the user is on.
                    let stored_base = self
                        .store
                        .get_integration(&source.id)?
                        .and_then(|state| state.base_branch);
                    let base = match stored_base {
                        Some(base) => base,
                        None if source.has_worktree() => self.base_for_repo(&repo).await?,
                        None => self.base_for_session(&source.cwd, &repo).await?,
                    };
                    let created =
                        crate::worktree::create_from_base(&source.cwd, &name, Some(&base)).await?;
                    base_branch = Some(base);
                    Some(created)
                } else {
                    None
                };
                let forked = self.store.fork_session(
                    &source.id,
                    params.at_seq,
                    &name,
                    created.as_ref().map(|created| created.path.as_path()),
                    created.as_ref().map(|created| created.path.as_path()),
                );
                let session = match forked {
                    Ok(Some(session)) => session,
                    Ok(None) => {
                        if let Some(created) = &created {
                            let _ = crate::worktree::remove(&created.path, true).await;
                        }
                        return Err(rpc("not_found", format!("unknown session {}", source.id)));
                    }
                    Err(err) => {
                        if let Some(created) = &created {
                            let _ = crate::worktree::remove(&created.path, true).await;
                        }
                        return Err(err);
                    }
                };
                let integration = self.store.ensure_integration(
                    &session.id,
                    base_branch.as_deref(),
                    !want_worktree,
                )?;
                self.save_integration(&integration)?;
                self.emit_session(&session);
                Ok(serde_json::to_value(SessionResult { session })?)
            }
            "session.rewind" => {
                let params: RewindParams = parse_params(request.params.clone())?;
                Ok(serde_json::to_value(self.rewind_session(params).await?)?)
            }
            "session.worktree.create" => {
                let params: WorktreeCreateParams = parse_params(request.params.clone())?;
                Ok(serde_json::to_value(SessionResult {
                    session: self.create_worktree(params, origin).await?,
                })?)
            }
            "session.worktree.remove" => {
                let params: WorktreeRemoveParams = parse_params(request.params.clone())?;
                if origin == Origin::Remote {
                    let session = self.require_session(&params.session_id)?;
                    self.validate_remote_cwd(&session.cwd)?;
                }
                Ok(serde_json::to_value(self.remove_worktree(params).await?)?)
            }
            "session.ready" => {
                let params: SessionReadyParams = parse_params(request.params.clone())?;
                let state = self
                    .request_ready(&params.session_id, params.auto_commit)
                    .await?;
                Ok(serde_json::to_value(state)?)
            }
            "integration.list" => {
                let params: IntegrationListParams = parse_params(request.params.clone())?;
                let mut integrations = self.store.list_integrations()?;
                if let Some(session_id) = params.session_id.as_deref() {
                    self.require_session(session_id)?;
                    integrations.retain(|state| state.session_id == session_id);
                }
                Ok(serde_json::to_value(IntegrationListResult {
                    integrations,
                })?)
            }
            "integration.continue" => {
                let params: IntegrationContinueParams = parse_params(request.params.clone())?;
                self.require_session(&params.session_id)?;
                let state = self.integration_continue(&params.session_id)?;
                Ok(serde_json::to_value(state)?)
            }
            "session.get" => {
                let params: SessionRef = parse_params(request.params.clone())?;
                Ok(serde_json::to_value(SessionResult {
                    session: self.require_session(&params.session_id)?,
                })?)
            }
            "session.wait" => {
                let params: SessionWaitParams = parse_params(request.params.clone())?;
                Ok(serde_json::to_value(self.wait_session(params).await?)?)
            }
            "session.attach" => {
                let params: AttachParams = parse_params(request.params.clone())?;
                let session = self.require_session(&params.session_id)?;
                // Opening a session is the signal retention treats as "still
                // wanted". `updated_at` cannot stand in for it because a
                // scheduled prompt bumps that while nobody is watching.
                self.store.touch_session_access(&params.session_id)?;
                let (events, has_more) = match params.since_seq {
                    Some(since_seq) => (
                        self.store
                            .events_after_async(&params.session_id, since_seq)
                            .await?,
                        false,
                    ),
                    None => match params.tail {
                        Some(tail) => {
                            self.store
                                .events_before_async(&params.session_id, u64::MAX, tail)
                                .await?
                        }
                        // Without `tail` the newest slice is returned instead of
                        // the whole log: a long session would otherwise arrive
                        // as one JSON document past every client's read cap.
                        // `has_more` says the window is partial, and older
                        // events stay reachable through `session.events`.
                        None => {
                            self.store
                                .events_before_async(
                                    &params.session_id,
                                    u64::MAX,
                                    DEFAULT_ATTACH_EVENTS,
                                )
                                .await?
                        }
                    },
                };
                let queued = self
                    .store
                    .list_queued(&params.session_id)?
                    .into_iter()
                    .map(|prompt| prompt.text)
                    .collect();
                Ok(serde_json::to_value(AttachResult {
                    session,
                    events,
                    has_more,
                    queued,
                    // Carried on attach so a reconnecting client can show the
                    // goal marker without a second round trip.
                    goal: self.store.goal(&params.session_id)?,
                })?)
            }
            "session.events" => {
                let params: EventsParams = parse_params(request.params.clone())?;
                self.require_session(&params.session_id)?;
                let limit = params
                    .limit
                    .unwrap_or(MAX_EVENTS_PAGE)
                    .clamp(1, MAX_EVENTS_PAGE);
                let (events, has_more) = match params.before_seq {
                    Some(before_seq) => {
                        self.store
                            .events_before_async(&params.session_id, before_seq, limit)
                            .await?
                    }
                    None => {
                        self.store
                            .events_after_page_async(&params.session_id, params.after_seq, limit)
                            .await?
                    }
                };
                Ok(serde_json::to_value(EventsResult { events, has_more })?)
            }
            "context.compact" => {
                let params: ContextCompactParams = parse_params(request.params.clone())?;
                Ok(serde_json::to_value(self.context_compact(params).await?)?)
            }
            "context.clear" => {
                let params: ContextClearParams = parse_params(request.params.clone())?;
                Ok(serde_json::to_value(self.context_clear(params).await?)?)
            }
            "context.info" => {
                let params: ContextInfoParams = parse_params(request.params.clone())?;
                let info = self.context_info_cached(&params.session_id).await?;
                Ok(serde_json::to_value(info)?)
            }
            "memory.accept" => {
                let session_id = request
                    .params
                    .get("session_id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| rpc("invalid_params", "memory.accept needs `session_id`"))?;
                let text = request
                    .params
                    .get("text")
                    .and_then(Value::as_str)
                    .ok_or_else(|| rpc("invalid_params", "memory.accept needs `text`"))?;
                let session = self.require_session(session_id)?;
                let stored = self.memory.append(&session.cwd, text).await?;
                Ok(json!({ "ok": true, "chars": stored.chars().count() }))
            }
            "picker.record" => {
                let params: eix_core::picker::PickerRecordParams =
                    parse_params(request.params.clone())?;
                if matches!(
                    params.kind.as_str(),
                    eix_core::KIND_FILES | eix_core::KIND_GREP
                ) {
                    let session = self.require_session(&params.session_id)?;
                    crate::picker::record_use(&self.data_dir, &session.cwd, &params.value).await;
                }
                Ok(json!({ "ok": true }))
            }
            "picker.query" => {
                let params: PickerParams = parse_params(request.params.clone())?;
                if !eix_core::is_data_kind(&params.kind) {
                    return Err(rpc(
                        "invalid_params",
                        format!("unknown picker kind {:?}", params.kind),
                    ));
                }
                let session_id = params.session_id.as_deref().ok_or_else(|| {
                    rpc(
                        "invalid_params",
                        format!("session_id is required for {}", params.kind),
                    )
                })?;
                let session = self.require_session(session_id)?;
                let result = match params.kind.as_str() {
                    eix_core::KIND_FILES => {
                        crate::picker::files(
                            &session.cwd,
                            params.query.as_deref(),
                            params.limit,
                            Some(&self.data_dir),
                        )
                        .await
                    }
                    eix_core::KIND_GREP => {
                        crate::picker::grep(&session.cwd, params.query.as_deref(), params.limit)
                            .await
                    }
                    eix_core::KIND_IMAGES => {
                        crate::picker::images(&session.cwd, params.query.as_deref(), params.limit)
                            .await
                    }
                    eix_core::KIND_WORKTREES => {
                        crate::picker::worktrees(
                            &session.cwd,
                            params.query.as_deref(),
                            params.limit,
                        )
                        .await
                    }
                    eix_core::KIND_BRANCHES => {
                        crate::picker::branches(&session.cwd, params.query.as_deref(), params.limit)
                            .await
                    }
                    eix_core::KIND_GIT => {
                        crate::picker::git(&session.cwd, params.query.as_deref(), params.limit)
                            .await
                    }
                    _ => unreachable!("validated data kind"),
                };
                Ok(serde_json::to_value(result)?)
            }
            "picker.preview" => {
                let params: PickerPreviewParams = parse_params(request.params.clone())?;
                let preview = match params.kind.as_str() {
                    eix_core::KIND_FILES => {
                        let session_id = params.session_id.as_deref().ok_or_else(|| {
                            rpc("invalid_params", "session_id is required for files")
                        })?;
                        let session = self.require_session(session_id)?;
                        crate::picker::file_preview(
                            &session.cwd,
                            &params.value,
                            self.config.load().as_ref(),
                            params.limit,
                        )
                        .await?
                    }
                    eix_core::KIND_SESSION_PREVIEW => {
                        self.require_session(&params.value)?;
                        // A long turn may end with many tool events. Fetch a
                        // wider window than the rendered message count so the
                        // preview still finds recent user/assistant turns.
                        let wanted = params.limit.unwrap_or(120).clamp(1, 500);
                        let fetch = wanted.saturating_mul(4).min(2_000);
                        let (events, _) = self
                            .store
                            .events_before_async(&params.value, u64::MAX, fetch)
                            .await?;
                        crate::picker::session_preview(&params.value, &events, Some(wanted))
                    }
                    eix_core::KIND_REWIND_PREVIEW => {
                        // `value` is the checkpoint's user-message sequence, so
                        // the preview can replay exactly what a rewind there
                        // would put back: the snapshots captured at or after it.
                        let session_id = params.session_id.as_deref().ok_or_else(|| {
                            rpc("invalid_params", "session_id is required for rewind")
                        })?;
                        let session = self.require_session(session_id)?;
                        let at_seq = params.value.parse::<u64>().map_err(|_| {
                            rpc(
                                "invalid_params",
                                format!("checkpoint {:?} is not a sequence", params.value),
                            )
                        })?;
                        let mut files: Vec<(std::path::PathBuf, bool)> = Vec::new();
                        for event in self
                            .store
                            .events_after_kind_async(
                                &session.id,
                                at_seq.saturating_sub(1),
                                EventKind::Snapshot,
                            )
                            .await?
                        {
                            let Ok(snapshot) =
                                serde_json::from_value::<SnapshotPayload>(event.payload)
                            else {
                                continue;
                            };
                            if !snapshot.ok || snapshot.snapshot_id.is_empty() {
                                continue;
                            }
                            for file in self
                                .snapshots
                                .files(&session.id, &snapshot.snapshot_id)
                                .await
                                .unwrap_or_default()
                            {
                                files.push((file.path, file.existed));
                            }
                        }
                        crate::picker::rewind_preview(&params.value, &files)
                    }
                    other => {
                        return Err(rpc(
                            "invalid_params",
                            format!("unknown preview kind {other:?}"),
                        ))
                    }
                };
                Ok(serde_json::to_value(PickerPreviewResult {
                    kind: preview.kind,
                    value: preview.value,
                    text: preview.text,
                })?)
            }
            "process.list" => {
                let params: ProcessListParams = parse_params(request.params.clone())?;
                if let Some(session_id) = params.session_id.as_deref() {
                    self.require_session(session_id)?;
                }
                Ok(serde_json::to_value(ProcessList {
                    processes: self.processes.list(params.session_id.as_deref()),
                })?)
            }
            "process.output" => {
                let params: ProcessOutputParams = parse_params(request.params.clone())?;
                let max_bytes = params.max_bytes.unwrap_or(16 * 1024).clamp(1, 512 * 1024);
                Ok(serde_json::to_value(
                    self.processes.output(&params.process_id, max_bytes)?,
                )?)
            }
            "process.kill" => {
                let params: ProcessKillParams = parse_params(request.params.clone())?;
                Ok(serde_json::to_value(ProcessKillResult {
                    killed: self.processes.kill(&params.process_id)?,
                })?)
            }
            "session.rename" => {
                let params: RenameParams = parse_params(request.params.clone())?;
                let name = params.name.trim();
                if name.is_empty() {
                    return Err(rpc("invalid_params", "name must not be empty"));
                }
                // `source = "auto"` is the documented opt-back-in: it hands the
                // name to the periodic renamer again. Anything else pins it.
                let source = match params.source.as_deref() {
                    Some("auto") => eix_core::NameSource::Auto,
                    Some("initial") | Some("manual") | None => eix_core::NameSource::Manual,
                    Some(other) => {
                        return Err(rpc(
                            "invalid_params",
                            format!("unknown name source {other:?}; use auto or manual"),
                        ))
                    }
                };
                let session = self
                    .store
                    .rename_session_from(&params.session_id, name, source)?
                    .ok_or_else(|| {
                        rpc(
                            "not_found",
                            format!("unknown session {}", params.session_id),
                        )
                    })?;
                self.emit_session(&session);
                Ok(serde_json::to_value(SessionResult { session })?)
            }
            "session.diff" => {
                let params: WorkspaceDiffParams = parse_params(request.params.clone())?;
                let session = self.require_session(&params.session_id)?;
                let result = workspace_diff(&session.cwd, params.staged)
                    .await
                    .map_err(|err| rpc("invalid_params", format!("{err:#}")))?;
                Ok(serde_json::to_value(result)?)
            }
            "doctor.report" => Ok(serde_json::to_value(DoctorReport {
                lines: self.doctor_lines().await?,
            })?),
            "session.goal" => {
                let params: GoalParams = parse_params(request.params.clone())?;
                self.require_session(&params.session_id)?;
                let session_id = params.session_id.clone();
                if params.clear {
                    self.store.clear_goal(&session_id)?;
                    self.clear_goal_queue(&session_id);
                    self.emit_value(
                        "goal.updated",
                        serde_json::json!({
                            "session_id": &session_id,
                            "goal": null,
                        }),
                    );
                    return Ok(serde_json::to_value(GoalResult { goal: None })?);
                }
                let mut goal_prompt: Option<String> = None;
                if let Some(text) = params.text.as_deref() {
                    let text = text.trim();
                    if text.is_empty() {
                        return Err(rpc("invalid_params", "goal text must not be empty"));
                    }
                    let max = crate::store::MAX_GOAL_OBJECTIVE_CHARS;
                    if text.chars().count() > max {
                        return Err(rpc(
                            "invalid_params",
                            format!(
                                "A goal objective is limited to {max} characters (got {}).",
                                text.chars().count()
                            ),
                        ));
                    }
                    self.clear_goal_queue(&session_id);
                    if self.store.set_goal(&session_id, text)?.is_none() {
                        return Err(rpc("not_found", format!("unknown session {session_id}")));
                    }
                    let status = params.status.or_else(|| {
                        params.done.map(|done| {
                            if done {
                                eix_core::GoalStatus::Complete
                            } else {
                                eix_core::GoalStatus::Active
                            }
                        })
                    });
                    match status {
                        None | Some(eix_core::GoalStatus::Active) => {}
                        Some(eix_core::GoalStatus::Paused) => {
                            self.store.pause_goal(&session_id, "Paused by the user")?;
                        }
                        Some(eix_core::GoalStatus::Complete) => {
                            self.store
                                .complete_goal(&session_id, "Completed by the user")?;
                        }
                    }
                    let goal = self.store.goal(&session_id)?;
                    if goal
                        .as_ref()
                        .is_some_and(|goal| goal.status == eix_core::GoalStatus::Active)
                    {
                        goal_prompt = goal.map(|goal| goal_kickoff_prompt(&goal));
                    }
                } else {
                    let target_status = params.status.or_else(|| {
                        params.done.map(|done| {
                            if done {
                                eix_core::GoalStatus::Complete
                            } else {
                                eix_core::GoalStatus::Active
                            }
                        })
                    });
                    match target_status {
                        Some(eix_core::GoalStatus::Paused) => {
                            if !self.pause_active_goal(&session_id, "Paused by the user") {
                                return Err(rpc("invalid_params", "No active goal to pause."));
                            }
                        }
                        Some(eix_core::GoalStatus::Active) => {
                            let existing = self.store.goal(&session_id)?;
                            if existing
                                .as_ref()
                                .is_none_or(|goal| goal.status != eix_core::GoalStatus::Paused)
                            {
                                return Err(rpc("invalid_params", "No paused goal to resume."));
                            }
                            self.clear_goal_queue(&session_id);
                            let goal = self.store.resume_goal(&session_id)?.ok_or_else(|| {
                                rpc("invalid_params", "No paused goal to resume.")
                            })?;
                            goal_prompt = Some(goal_continuation_prompt(
                                &goal,
                                &["The user resumed the goal."],
                            ));
                        }
                        Some(eix_core::GoalStatus::Complete) => {
                            if self.store.goal(&session_id)?.is_none() {
                                return Err(rpc("invalid_params", "No goal is set."));
                            }
                            self.store
                                .complete_goal(&session_id, "Completed by the user")?;
                            self.clear_goal_queue(&session_id);
                        }
                        None => {}
                    }
                }
                let goal = self.store.goal(&session_id)?;
                let mut queued = false;
                if let Some(prompt) = goal_prompt {
                    if goal
                        .as_ref()
                        .is_some_and(|goal| goal.status == eix_core::GoalStatus::Active)
                    {
                        match self.store.push_queued_with_origin(
                            &session_id,
                            &prompt,
                            &[],
                            false,
                            Some("goal"),
                        ) {
                            Ok(_) => queued = true,
                            Err(err) => crate::log_warn!(
                                "eixd: cannot queue a goal prompt for {}: {err:#}",
                                session_id
                            ),
                        }
                    }
                }
                let completed = goal
                    .as_ref()
                    .is_some_and(|goal| goal.status == eix_core::GoalStatus::Complete);
                let payload = serde_json::json!({
                    "session_id": &session_id,
                    "goal": goal.clone(),
                });
                self.emit_value("goal.updated", payload.clone());
                if completed {
                    self.plugins.run_notice("goal.complete", payload).await;
                }
                if queued {
                    let daemon = Arc::clone(self);
                    let id = session_id.clone();
                    tokio::spawn(async move {
                        daemon.pump_queued(&id).await;
                    });
                }
                Ok(serde_json::to_value(GoalResult { goal })?)
            }
            "schedule.list" => {
                let params: ScheduleListParams = parse_params(request.params.clone())?;
                if let Some(session_id) = params.session_id.as_deref() {
                    self.require_session(session_id)?;
                }
                Ok(serde_json::to_value(ScheduleListResult {
                    schedules: self.store.list_schedules(params.session_id.as_deref())?,
                })?)
            }
            "schedule.add" => {
                let params: ScheduleAddParams = parse_params(request.params.clone())?;
                self.require_session(&params.session_id)?;
                let prompt = params.prompt.trim();
                if prompt.is_empty() {
                    return Err(rpc("invalid_params", "prompt must not be empty"));
                }
                let kind = match params.kind.as_str() {
                    "loop" | "once" => params.kind.as_str(),
                    other => {
                        return Err(rpc(
                            "invalid_params",
                            format!("unknown schedule kind {other:?}"),
                        ))
                    }
                };
                let interval = params.interval_secs;
                let next_at = if kind == "loop" {
                    if interval == 0 {
                        return Err(rpc("invalid_params", "interval must be positive"));
                    }
                    now_ms() + interval as i64 * 1_000
                } else {
                    params
                        .at
                        .filter(|at| *at > now_ms())
                        .ok_or_else(|| rpc("invalid_params", "a future fire time is required"))?
                };
                let schedule = self
                    .store
                    .add_schedule(
                        &Uuid::new_v4().to_string(),
                        &params.session_id,
                        kind,
                        prompt,
                        interval,
                        next_at,
                    )?
                    .ok_or_else(|| rpc("internal", "cannot store schedule"))?;
                Ok(serde_json::to_value(schedule)?)
            }
            "schedule.remove" => {
                let params: ScheduleRemoveParams = parse_params(request.params.clone())?;
                let removed = if let Some(id) = params.id.as_deref() {
                    usize::from(self.store.remove_schedule(id)?)
                } else if let Some(session_id) = params.session_id.as_deref() {
                    self.require_session(session_id)?;
                    self.store
                        .remove_schedules(session_id, params.kind.as_deref())?
                } else {
                    return Err(rpc(
                        "invalid_params",
                        "schedule id or session_id is required",
                    ));
                };
                Ok(serde_json::to_value(ScheduleRemoveResult { removed })?)
            }
            "session.mode" => {
                let params: ModeParams = parse_params(request.params.clone())?;
                let session = self.set_mode(params)?;
                Ok(serde_json::to_value(SessionResult { session })?)
            }
            "session.interrupt" => {
                let params: InterruptParams = parse_params(request.params.clone())?;
                let session = self.set_interrupt(params)?;
                Ok(serde_json::to_value(SessionResult { session })?)
            }
            "session.cd" => {
                let params: SessionCdParams = parse_params(request.params.clone())?;
                Ok(serde_json::to_value(SessionResult {
                    session: self.set_cwd(params, origin)?,
                })?)
            }
            "session.btw" => {
                let params: BtwParams = parse_params(request.params.clone())?;
                Ok(serde_json::to_value(self.btw(params).await?)?)
            }
            "btw.cancel" => {
                let params: SessionRef = parse_params(request.params.clone())?;
                let flag = self.btws.lock().await.get(&params.session_id).cloned();
                if let Some(flag) = &flag {
                    flag.cancel();
                }
                Ok(json!({ "cancelled": flag.is_some() }))
            }
            "draft.get" => {
                let params: DraftParams = parse_params(request.params.clone())?;
                self.require_session(&params.session_id)?;
                let (text, updated_at) = self.store.get_draft(&params.session_id)?;
                Ok(serde_json::to_value(DraftResult {
                    session_id: params.session_id,
                    text,
                    updated_at,
                })?)
            }
            "draft.set" => {
                let params: DraftParams = parse_params(request.params.clone())?;
                self.require_session(&params.session_id)?;
                let text = params.text.unwrap_or_default();
                let updated_at = self.store.set_draft(&params.session_id, &text)?;
                Ok(serde_json::to_value(DraftResult {
                    session_id: params.session_id,
                    text,
                    updated_at,
                })?)
            }
            "prompt.submit" => {
                let params: SubmitParams = parse_params(request.params.clone())?;
                Ok(serde_json::to_value(self.submit_or_queue(params).await?)?)
            }
            "prompt.cancel" => {
                let params: SessionRef = parse_params(request.params.clone())?;
                let cancelled = self.cancel_turn(&params.session_id).await?;
                Ok(serde_json::to_value(CancelResult { cancelled })?)
            }
            "agent.message" => {
                let params: AgentMessageParams = parse_params(request.params.clone())?;
                let result = self.message_agent(params).await?;
                Ok(serde_json::to_value(result)?)
            }
            "agent.stop" => {
                let params: AgentStopParams = parse_params(request.params.clone())?;
                let result = self.stop_agent(params).await?;
                Ok(serde_json::to_value(result)?)
            }
            "approval.list" => {
                let params: ApprovalListParams = parse_params(request.params.clone())?;
                Ok(serde_json::to_value(self.list_approvals(params).await?)?)
            }
            "approval.respond" => {
                let params: ApprovalRespondParams = parse_params(request.params.clone())?;
                let result = self.respond_approval(params).await?;
                Ok(serde_json::to_value(result)?)
            }
            "input.respond" => {
                let params: InputRespondParams = parse_params(request.params.clone())?;
                let result = self.respond_input(params).await?;
                Ok(serde_json::to_value(result)?)
            }
            "patch.apply" => {
                let params: PatchApplyParams = parse_params(request.params.clone())?;
                let result = self
                    .decide_patch(
                        &params.session_id,
                        &params.patch_id,
                        ApprovalDecision::Approve,
                        params.hunks,
                        None,
                        ApprovalScope::Once,
                    )
                    .await?;
                Ok(serde_json::to_value(result)?)
            }
            "patch.get" => {
                let params: PatchGetParams = parse_params(request.params.clone())?;
                let patch = self
                    .staging
                    .get(&params.session_id, &params.patch_id)
                    .ok_or_else(|| {
                        rpc("not_found", format!("unknown patch {}", params.patch_id))
                    })?;
                Ok(serde_json::to_value(PatchGetResult {
                    session_id: params.session_id,
                    patch_id: params.patch_id,
                    path: patch.label,
                    text: patch.new,
                })?)
            }
            "patch.revise" => {
                let params: PatchReviseParams = parse_params(request.params.clone())?;
                let session = self.require_session(&params.session_id)?;
                let Some(patch) = self.staging.get(&params.session_id, &params.patch_id) else {
                    return Err(rpc(
                        "not_found",
                        format!("unknown patch {}", params.patch_id),
                    ));
                };
                let plan = tools::build_plan(
                    patch.path.clone(),
                    patch.label.clone(),
                    patch.old.clone(),
                    params.text,
                    &self.config.load(),
                );
                let plan = tools::format_plan(plan, &session.cwd, &self.config.load()).await;
                let Some(updated) = self.staging.update_content(
                    &params.session_id,
                    &params.patch_id,
                    plan.new_content().to_string(),
                    plan.formatted(),
                )?
                else {
                    return Err(rpc(
                        "not_found",
                        format!("unknown patch {}", params.patch_id),
                    ));
                };
                let event = self.store.append_event(
                    &params.session_id,
                    EventKind::PatchProposed,
                    payload(&PatchProposedPayload {
                        patch_id: updated.patch_id.clone(),
                        call_id: updated.call_id.clone(),
                        tool: updated.tool.clone(),
                        path: updated.label.clone(),
                        summary: format!("{} (edited)", updated.label),
                        diff: Some(plan.diff().to_string()),
                        hunks: plan.hunk_infos(),
                    }),
                )?;
                self.emit_event(&event);
                self.emit_value(
                    "patch.proposed",
                    json!({
                        "session_id": params.session_id,
                        "patch_id": updated.patch_id,
                        "call_id": updated.call_id,
                        "tool": updated.tool,
                        "path": updated.label,
                        "summary": format!("{} (edited)", updated.label),
                        "diff": plan.diff(),
                        "hunks": plan.hunk_infos(),
                    }),
                );
                self.announce_patch(&session);
                Ok(serde_json::to_value(PatchResult {
                    accepted: true,
                    applied: false,
                    conflict: false,
                    message: Some("patch updated".to_string()),
                })?)
            }
            "patch.reject" => {
                let params: PatchRejectParams = parse_params(request.params.clone())?;
                let result = self
                    .decide_patch(
                        &params.session_id,
                        &params.patch_id,
                        ApprovalDecision::Deny,
                        None,
                        params.reason,
                        ApprovalScope::Once,
                    )
                    .await?;
                Ok(serde_json::to_value(result)?)
            }
            other => Err(rpc("method_not_found", format!("unknown method {other:?}"))),
        }
    }

    /// `session.wait`: block until the session's work settles, a deadline
    /// passes, or (with `stop_on_attention`) it needs a human. Replaces the
    /// poll loop an orchestrator would otherwise run between
    /// `prompt.submit` and `session.events`.
    pub(super) async fn wait_session(
        &self,
        params: SessionWaitParams,
    ) -> Result<SessionWaitResult> {
        let session_id = params.session_id;
        let timeout_secs = params.timeout_secs.map(|secs| secs.min(MAX_WAIT_SECS));
        let deadline = timeout_secs.map(|secs| Instant::now() + Duration::from_secs(secs));
        // Subscribe before the first state check: a turn that completes between
        // the check and the subscription would otherwise be missed entirely.
        let mut rx = self.bus.subscribe();
        // A completed turn is recorded, so a waiter that starts just after the
        // turn ended returns at once instead of blocking until the next one.
        if params.turn_id.is_some() {
            if let Some(turn) = self.finished_turn(&session_id, params.turn_id.as_deref()) {
                return Ok(SessionWaitResult {
                    session: self.require_session(&session_id)?,
                    timed_out: false,
                    turn: Some(turn),
                });
            }
        }
        let mut session = self.require_session(&session_id)?;
        if !self.session_busy(&session).await {
            return Ok(SessionWaitResult {
                timed_out: false,
                // Nothing was awaited, so there is no observed completion to
                // report. Callers that need the outcome pass the `turn_id`
                // from `prompt.submit`.
                turn: None,
                session,
            });
        }
        loop {
            let received = match deadline {
                Some(deadline) => {
                    let wait = deadline.saturating_duration_since(Instant::now());
                    match tokio::time::timeout(wait, rx.recv()).await {
                        Ok(received) => received,
                        Err(_) => {
                            return Ok(SessionWaitResult {
                                session: self.require_session(&session_id)?,
                                timed_out: true,
                                turn: None,
                            })
                        }
                    }
                }
                None => rx.recv().await,
            };
            match received {
                Err(broadcast::error::RecvError::Closed) => {
                    return Err(rpc("unavailable", "daemon event bus closed"))
                }
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    BUS_LAG.lagged(skipped as usize);
                    // Streaming deltas can outrun a slow subscriber and drop the
                    // completion this call is waiting for. Fall back to the
                    // recorded state instead of blocking until the next turn.
                    if let Some(turn) = self.finished_turn(&session_id, params.turn_id.as_deref()) {
                        return Ok(SessionWaitResult {
                            session: self.require_session(&session_id)?,
                            timed_out: false,
                            turn: Some(turn),
                        });
                    }
                    session = self.require_session(&session_id)?;
                    if !self.session_busy(&session).await {
                        return Ok(SessionWaitResult {
                            session,
                            timed_out: false,
                            turn: None,
                        });
                    }
                }
                Ok(notification) => {
                    if notification
                        .params
                        .get("session_id")
                        .and_then(Value::as_str)
                        != Some(session_id.as_str())
                    {
                        continue;
                    }
                    match notification.method.as_str() {
                        "turn.completed" => {
                            let finished =
                                notification.params.get("turn_id").and_then(Value::as_str);
                            if params
                                .turn_id
                                .as_deref()
                                .is_some_and(|want| Some(want) != finished)
                            {
                                // Another (queued) turn finished first.
                                continue;
                            }
                            return Ok(SessionWaitResult {
                                session: self.require_session(&session_id)?,
                                timed_out: false,
                                turn: Some(notification.params),
                            });
                        }
                        "session.attention" if params.stop_on_attention => {
                            return Ok(SessionWaitResult {
                                session: self.require_session(&session_id)?,
                                timed_out: false,
                                turn: None,
                            });
                        }
                        "session.deleted" => {
                            return Err(rpc("not_found", format!("unknown session {session_id}")))
                        }
                        _ => continue,
                    }
                }
            }
        }
    }
}
