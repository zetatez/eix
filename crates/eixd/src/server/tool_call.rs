use super::*;

impl Daemon {
    /// Aggregate daemon counters for `GET /stats` and the `stats` RPC.
    pub(crate) async fn stats(&self) -> Result<StatsResult> {
        let store = self.store.stats_async().await?;
        let (blob_count, blob_bytes) = self.blobs.stats().await.unwrap_or((0, 0));
        let config = self.config.load();
        let resources = self.prompt_resources(&config, &config.load_cwd).await;
        Ok(StatsResult {
            version: env!("CARGO_PKG_VERSION").to_string(),
            uptime_secs: self.started.elapsed().as_secs(),
            sessions: store.sessions,
            archived_sessions: store.archived_sessions,
            running_sessions: store.running_sessions,
            events: store.events,
            db_bytes: store.db_bytes,
            blob_count,
            blob_bytes,
            skills: resources.skill_count,
            mcp_servers: config.mcp.servers.len(),
            default_model: self.default_model(),
        })
    }

    /// Record, gate, execute and feed back a single tool call.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn run_tool_call(
        self: &Arc<Self>,
        session_id: &str,
        turn_id: &str,
        call: &ToolCall,
        messages: &mut Vec<ChatMessage>,
        tools: &mut Vec<ToolDefinition>,
        cancel: &crate::cancel::Cancel,
        prefetched: Option<tokio::task::JoinHandle<Option<tools::ToolOutcome>>>,
        context_budget: usize,
        read_ledger: &Arc<Mutex<ReadLedger>>,
    ) -> Result<()> {
        let started = Instant::now();
        let tool = call.function.name.as_str();
        // Keep ownership of any prefetched task for the whole call: every
        // early return (bad arguments, unknown tool, policy denial, approval
        // error) aborts it instead of letting it run detached.
        let mut prefetched = PrefetchedCall(prefetched);
        let args: Value = match serde_json::from_str(&call.function.arguments) {
            Ok(args) => args,
            Err(err) => {
                let output = format!("invalid JSON arguments: {err}");
                self.record_tool_result(
                    session_id,
                    call,
                    false,
                    false,
                    &output,
                    tool_call_elapsed_ms(started),
                )?;
                messages.push(ChatMessage::tool(call.id.clone(), output));
                return Ok(());
            }
        };

        let event = self
            .store
            .append_event_async(
                session_id,
                EventKind::ToolCall,
                payload(&ToolCallPayload {
                    call_id: call.id.clone(),
                    tool: tool.to_string(),
                    arguments: args.clone(),
                }),
            )
            .await?;
        self.emit_event(&event);

        if let Some(output) = self.duplicate_read(session_id, call, read_ledger).await? {
            self.record_tool_result(
                session_id,
                call,
                false,
                true,
                &output,
                tool_call_elapsed_ms(started),
            )?;
            self.emit_value(
                "tool.completed",
                json!({
                    "session_id": session_id,
                    "turn_id": turn_id,
                    "call_id": call.id,
                    "tool": tool,
                    "ok": false,
                    "denied": true,
                    "duration_ms": tool_call_elapsed_ms(started),
                }),
            );
            messages.push(ChatMessage::tool(call.id.clone(), output));
            return Ok(());
        }

        let mcp_known = tool.starts_with(crate::mcp::PREFIX) && self.mcp.lock().await.knows(tool);
        let plugin_known =
            tool.starts_with(eix_core::PLUGIN_TOOL_PREFIX) && self.plugins.knows(tool).await;
        if !tools::is_known(tool) && !mcp_known && !plugin_known {
            let output = format!("unknown tool {tool:?}");
            self.record_tool_result(
                session_id,
                call,
                false,
                false,
                &output,
                tool_call_elapsed_ms(started),
            )?;
            messages.push(ChatMessage::tool(call.id.clone(), output));
            return Ok(());
        }
        // A loaded skill may restrict the tools available for the rest of the
        // turn. `use_skill` itself is always allowed so another skill can be
        // loaded (their allow-lists are unioned).
        if tool != "use_skill" && !self.skill_allows(session_id, tool).await {
            let output = format!("the active skill does not allow the {tool} tool");
            self.record_tool_result(
                session_id,
                call,
                false,
                true,
                &output,
                tool_call_elapsed_ms(started),
            )?;
            messages.push(ChatMessage::tool(call.id.clone(), output));
            return Ok(());
        }

        // Sub-agents inherit the parent's context and write access. Their
        // mutating calls are serialized by the workspace write lock, and an
        // `ask` is forwarded to the parent's approval card below.
        let session = self.require_session(session_id)?;
        // An automatic wake for verified `Done` work is a reporting turn, not a
        // planning turn. Refuse routing and board reads so the model cannot turn
        // a finished batch into another verification round; it must relay the
        // report that the wake prompt already contains.
        if session.is_coordinator()
            && self.is_report_only_turn(session_id, turn_id)
            && report_only_denies(tool, &args)
        {
            let output = if tool == "spawn_task" {
                "This turn was started automatically to report work that is already finished. A \
                 task that declares no write set is another verification pass; summarize the \
                 report above and stop."
                    .to_string()
            } else {
                "This turn was started automatically to report work that is already finished. Do \
                 not inspect the board, read files, or run commands; summarize the report above \
                 and stop."
                    .to_string()
            };
            self.record_tool_result(
                session_id,
                call,
                false,
                true,
                &output,
                tool_call_elapsed_ms(started),
            )?;
            self.emit_value(
                "tool.completed",
                json!({
                    "session_id": session_id,
                    "turn_id": turn_id,
                    "call_id": call.id,
                    "tool": tool,
                    "ok": false,
                    "denied": true,
                    "duration_ms": tool_call_elapsed_ms(started),
                }),
            );
            messages.push(ChatMessage::tool(call.id.clone(), output));
            return Ok(());
        }
        // A coordinator already received the board at the start of this turn.
        // A second read in the same turn is polling, not new information; refuse
        // it so the model ends the turn and waits for a terminal-state wake.
        if tool == "list_tasks" && session.is_coordinator() {
            let repeated = {
                let mut reads = self
                    .board_reads
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                match reads.get_mut(session_id) {
                    Some((seen_turn, count)) if seen_turn == turn_id => {
                        *count += 1;
                        *count > 1
                    }
                    _ => {
                        reads.insert(session_id.to_string(), (turn_id.to_string(), 1));
                        false
                    }
                }
            };
            if repeated {
                let output = "list_tasks was already called in this turn. The task board is \
                              injected at the start of every turn, so do not poll: end the turn \
                              and wait for a terminal-state notification, or answer the user from \
                              the board already shown."
                    .to_string();
                self.record_tool_result(
                    session_id,
                    call,
                    false,
                    true,
                    &output,
                    tool_call_elapsed_ms(started),
                )?;
                self.emit_value(
                    "tool.completed",
                    json!({
                        "session_id": session_id,
                        "turn_id": turn_id,
                        "call_id": call.id,
                        "tool": tool,
                        "ok": false,
                        "denied": true,
                        "duration_ms": tool_call_elapsed_ms(started),
                    }),
                );
                messages.push(ChatMessage::tool(call.id.clone(), output));
                return Ok(());
            }
        }
        let mode = self.session_mode(&session);
        let session_rules = self.session_rules(&session).await;
        let mut decision = {
            let config = self.config.load();
            permission_decide(
                tool,
                &args,
                &session.cwd,
                &config,
                mode,
                &session_rules,
                mcp_known,
            )
        };
        // Codex's `sandbox_permissions=require_escalated` and
        // `additional_permissions` need a human decision, even when the
        // command would otherwise match an allow rule. Full already runs shell
        // commands unsandboxed, so escalating there asks for nothing extra and
        // must not turn every command into an approval.
        if tool == "exec_command" && mode != SessionMode::Full {
            if let Some(reason) = tools::escalation_reason(&args) {
                decision.action = PermissionAction::Ask;
                decision.force_ask = true;
                decision.reason = reason;
            }
        }
        let classifier_audit = self
            .classify_auto(&session, messages, tool, &args, &mut decision, cancel)
            .await;
        // The session's interrupt policy decides whether the remaining card is
        // raised at all. It runs after classification so an `auto` allow is
        // not downgraded, and after the deny check above, so explicit denies
        // and hard denies are never softened. Escalation requests (running
        // unsandboxed on the model's word) stay cards: auto-approving them
        // would silently widen the sandbox without a human.
        if decision.action == PermissionAction::Ask
            && !decision.force_ask
            && !session
                .interrupt
                .needs_approval(decision.risk.level >= eix_core::RiskLevel::High)
        {
            decision.action = PermissionAction::Allow;
        }
        self.record_permission(
            session_id,
            &call.id,
            tool,
            &decision,
            mode,
            classifier_audit.as_ref(),
        )?;
        // A deny is global and absolute: it must run before the special-case
        // handlers below (plan/memory/questions/lsp), which otherwise bypass
        // the approval gate.
        if decision.action == PermissionAction::Deny {
            let output = decision.reason.clone();
            self.record_tool_result(
                session_id,
                call,
                false,
                true,
                &output,
                tool_call_elapsed_ms(started),
            )?;
            self.emit_value(
                "tool.completed",
                json!({
                    "session_id": session_id,
                    "turn_id": turn_id,
                    "call_id": call.id,
                    "tool": tool,
                    "ok": false,
                    "denied": true,
                    "duration_ms": tool_call_elapsed_ms(started),
                }),
            );
            messages.push(ChatMessage::tool(call.id.clone(), output));
            return Ok(());
        }
        // Sub-agents inherit the parent's context and share its write access,
        // but they have no UI of their own. Plugin tools, nested agents,
        // worktree integration and interactive questions stay parent-only;
        // every other call goes through the normal permission pipeline and an
        // `ask` is forwarded to the parent session's approval card.
        if session.origin == SessionOrigin::Agent {
            let refusal = if tool.starts_with(crate::mcp::PREFIX) || is_mcp_meta(tool) {
                Some("sub-agents cannot call MCP tools")
            } else if plugin_known {
                Some("sub-agents cannot call plugin tools")
            } else if tool == "spawn_agent" {
                Some("sub-agents cannot spawn further sub-agents (depth limit is 1)")
            } else if tool == "request_user_input" {
                Some("sub-agents cannot ask the user questions")
            } else if tool == "ready" {
                Some("sub-agents cannot mark a worktree ready")
            } else if !tools::subagent_allowed(tool) {
                Some("this tool is not available to sub-agents")
            } else {
                None
            };
            if let Some(reason) = refusal {
                let output = reason.to_string();
                self.record_tool_result(
                    session_id,
                    call,
                    false,
                    true,
                    &output,
                    tool_call_elapsed_ms(started),
                )?;
                messages.push(ChatMessage::tool(call.id.clone(), output));
                return Ok(());
            }
        }

        // Plugin `tool.before` hooks run after normal policy. They may veto a
        // call, but can never turn an approval into an automatic allow.
        if let Some(reason) = self
            .plugins
            .run_tool_before(session_id, turn_id, tool, &args, &session.cwd)
            .await
        {
            let output = format!("plugin hook denied {tool}: {reason}");
            self.record_tool_result(
                session_id,
                call,
                false,
                true,
                &output,
                tool_call_elapsed_ms(started),
            )?;
            self.emit_value(
                "tool.completed",
                json!({
                    "session_id": session_id,
                    "turn_id": turn_id,
                    "call_id": call.id,
                    "tool": tool,
                    "ok": false,
                    "denied": true,
                    "duration_ms": tool_call_elapsed_ms(started),
                }),
            );
            messages.push(ChatMessage::tool(call.id.clone(), output));
            return Ok(());
        }

        // Sub-agents have no UI; a question they asked would block the parent
        // turn with nobody to answer it.
        if session.origin == SessionOrigin::Agent && tool == "request_user_input" {
            let output = "sub-agents cannot ask the user questions".to_string();
            self.record_tool_result(
                session_id,
                call,
                false,
                true,
                &output,
                tool_call_elapsed_ms(started),
            )?;
            messages.push(ChatMessage::tool(call.id.clone(), output));
            return Ok(());
        }

        // `update_plan` only changes daemon state (the session task list). It
        // never touches the workspace, so it bypasses the approval card.
        if tool == "update_plan" {
            let output = match parse_plan(&args) {
                Ok(items) => {
                    let rendered = render_todos(&items);
                    self.todos
                        .lock()
                        .await
                        .insert(session_id.to_string(), items);
                    rendered
                }
                Err(err) => {
                    let output = format!("{err:#}");
                    self.record_tool_result(
                        session_id,
                        call,
                        false,
                        true,
                        &output,
                        tool_call_elapsed_ms(started),
                    )?;
                    messages.push(ChatMessage::tool(call.id.clone(), output));
                    return Ok(());
                }
            };
            self.record_tool_result(
                session_id,
                call,
                true,
                false,
                &output,
                tool_call_elapsed_ms(started),
            )?;
            messages.push(ChatMessage::tool(call.id.clone(), output));
            return Ok(());
        }

        // The coordinator routes work and reports; it never edits. These tools
        // are its whole tool face. A session that is not a coordinator can
        // still name them from an older prompt, so refuse here as well as in the
        // schema list.
        if tools::is_coordinator_only(tool) {
            let result: Result<String> = async {
                if !session.is_coordinator() {
                    bail!("only a project coordinator can route work");
                }
                let project_id = session
                    .project_id
                    .clone()
                    .context("this session does not belong to a project")?;
                let paths = |key: &str| -> Vec<PathBuf> {
                    args.get(key)
                        .and_then(Value::as_array)
                        .map(|paths| {
                            paths
                                .iter()
                                .filter_map(Value::as_str)
                                .map(PathBuf::from)
                                .collect()
                        })
                        .unwrap_or_default()
                };
                Ok(match tool {
                    "spawn_task" => {
                        let title = args
                            .get("title")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        let body = args.get("body").and_then(Value::as_str).unwrap_or_default();
                        let commands: Vec<String> = args
                            .get("commands")
                            .and_then(Value::as_array)
                            .map(|commands| {
                                commands
                                    .iter()
                                    .filter_map(Value::as_str)
                                    .map(str::to_string)
                                    .collect()
                            })
                            .unwrap_or_default();
                        let params = eix_core::TaskCreateParams {
                            project_id: project_id.clone(),
                            title: title.to_string(),
                            body: body.to_string(),
                            // Declared paths are whole files: the coordinator
                            // cannot promise a line range it has not read.
                            write_set: paths("write_set")
                                .into_iter()
                                .map(eix_core::WriteIntent::whole)
                                .collect(),
                            read_set: paths("read_set"),
                            commands,
                            conflict_group: args
                                .get("conflict_group")
                                .and_then(Value::as_str)
                                .map(str::to_string),
                            priority: args.get("priority").and_then(Value::as_i64).unwrap_or(0),
                            auto_dispatch: true,
                            // The coordinator's own Plan mode is a fence around its read-only
                            // tool face, not a ceiling on the work it routes, so
                            // omitting `mode` gives the task the daemon default.
                            // An explicit mode (rare; not in the schema) is
                            // still accepted for a deliberately read-only task.
                            mode: match args.get("mode").and_then(Value::as_str) {
                                Some(raw) => Some(raw.parse().map_err(|_| {
                                    rpc(
                                        "invalid_params",
                                        format!(
                                            "unknown mode {raw:?}; use chat, plan, build, auto or full"
                                        ),
                                    )
                                })?),
                                None => None,
                            },
                            depends_on: args
                                .get("depends_on")
                                .and_then(Value::as_array)
                                .map(|ids| {
                                    ids.iter()
                                        .filter_map(Value::as_str)
                                        .map(str::to_string)
                                        .collect()
                                })
                                .unwrap_or_default(),
                        };
                        // Repeating a submission must not grow the board. The
                        // same write set plus the same title (or group) is
                        // the same unit of work while it is unfinished.
                        let root = self
                            .store
                            .get_project(&project_id)?
                            .map(|project| PathBuf::from(project.root))
                            .ok_or_else(|| rpc("not_found", "unknown project"))?;
                        let dedupe_paths: Vec<PathBuf> = params
                            .write_set
                            .iter()
                            .map(|intent| repo_relative(&root, &intent.path))
                            .collect();
                        if let Some(existing) = self.find_duplicate_task(
                            &project_id,
                            &params.title,
                            &dedupe_paths,
                            params.conflict_group.as_deref(),
                            &params.depends_on,
                        )? {
                            serde_json::to_string(&json!({
                                "task_id": existing.id,
                                "state": existing.state.as_str(),
                                "deduplicated": true,
                            }))?
                        } else if self.project_worker_sessions(&project_id).await?.is_empty() {
                            // Check capacity before inserting. A failure that
                            // still left a row behind made "did it queue?" and
                            // "did it fail?" indistinguishable, so the only
                            // safe-looking reaction was a retry that added
                            // another task every time.
                            return Err(rpc(
                                "no_worker",
                                "the project has no worker session to assign the task to; \
                                 create a worker session first",
                            ));
                        } else {
                            let task = self.create_task(params).await?;
                            let dispatched = match self
                                .assign_task(eix_core::TaskAssignParams {
                                    task_id: task.id.clone(),
                                    session_id: None,
                                })
                                .await
                            {
                                Ok(task) => task,
                                Err(err) => {
                                    // Keep the failure side-effect free: a task
                                    // the caller was told failed must not stay
                                    // queued, or the retry duplicates it.
                                    if let Ok(Some(cancelled)) = self.store.set_task_state(
                                        &task.id,
                                        eix_core::TaskState::Cancelled,
                                        None,
                                    ) {
                                        self.emit_value(
                                            "task.updated",
                                            serde_json::to_value(&cancelled)?,
                                        );
                                    }
                                    return Err(err);
                                }
                            };
                            serde_json::to_string(&json!({
                                "task_id": dispatched.id,
                                "state": dispatched.state.as_str(),
                                "session_id": dispatched.session_id,
                            }))?
                        }
                    }
                    "route_task" => {
                        let task_id = args
                            .get("task_id")
                            .and_then(Value::as_str)
                            .context("route_task needs a task_id")?;
                        let dispatched = self
                            .assign_task(eix_core::TaskAssignParams {
                                task_id: task_id.to_string(),
                                session_id: None,
                            })
                            .await?;
                        serde_json::to_string(&json!({
                            "task_id": dispatched.id,
                            "state": dispatched.state.as_str(),
                            "session_id": dispatched.session_id,
                        }))?
                    }
                    "cancel_task" => {
                        let task_id = args
                            .get("task_id")
                            .and_then(Value::as_str)
                            .context("cancel_task needs a task_id")?;
                        let task = self.cancel_task_by_id(task_id, None).await?;
                        serde_json::to_string(&json!({
                            "task_id": task.id,
                            "state": task.state.as_str(),
                        }))?
                    }
                    "list_tasks" => {
                        let tasks = self.store.list_tasks(&project_id)?;
                        let rows: Vec<Value> = tasks
                            .iter()
                            .take(100)
                            .map(|task| {
                                json!({
                                    "task_id": task.id,
                                    "title": task.title,
                                    "state": task.state.as_str(),
                                    "attempts": task.attempts,
                                    "session_id": task.session_id,
                                    "conflict_group": task.conflict_group,
                                    "blocked_reason": task.blocked_reason,
                                    "result": task
                                        .result_summary
                                        .as_deref()
                                        .map(super::task_report_text),
                                    "commands": task.commands,
                                    "depends_on": task.depends_on,
                                    "write_set": task
                                        .write_set
                                        .iter()
                                        .map(|intent| intent.path.to_string_lossy().to_string())
                                        .collect::<Vec<_>>(),
                                })
                            })
                            .collect();
                        serde_json::to_string(&json!({"tasks": rows}))?
                    }
                    "task_report" => {
                        let task_id = args
                            .get("task_id")
                            .and_then(Value::as_str)
                            .context("task_report needs a task_id")?;
                        let task = self
                            .store
                            .get_task(task_id)?
                            .filter(|task| task.project_id == project_id)
                            .ok_or_else(|| rpc("not_found", "unknown task"))?;
                        serde_json::to_string(&json!({
                            "task_id": task.id,
                            "title": task.title,
                            "state": task.state.as_str(),
                            "attempts": task.attempts,
                            "session_id": task.session_id,
                            "blocked_reason": task.blocked_reason,
                            "commands": task.commands,
                            "write_set": task
                                .write_set
                                .iter()
                                .map(|intent| intent.path.to_string_lossy().to_string())
                                .collect::<Vec<_>>(),
                            "report": task.result_summary,
                        }))?
                    }
                    "update_task" => {
                        let task_id = args
                            .get("task_id")
                            .and_then(Value::as_str)
                            .context("update_task needs a task_id")?;
                        let mut task = self
                            .store
                            .get_task(task_id)?
                            .ok_or_else(|| rpc("not_found", "unknown task"))?;
                        if task.state != eix_core::TaskState::Queued {
                            return Err(rpc(
                                "invalid_state",
                                format!("task is {}; only queued tasks can be edited", task.state),
                            ));
                        }
                        let root = self
                            .store
                            .get_project(&project_id)?
                            .map(|project| PathBuf::from(project.root))
                            .ok_or_else(|| rpc("not_found", "unknown project"))?;
                        if let Some(title) = args.get("title").and_then(Value::as_str) {
                            let title = title.trim();
                            if title.is_empty() {
                                return Err(rpc("invalid_params", "title must not be empty"));
                            }
                            task.title = title.to_string();
                        }
                        if let Some(body) = args.get("body").and_then(Value::as_str) {
                            task.body = body.to_string();
                        }
                        if let Some(set) = args.get("write_set").and_then(Value::as_array) {
                            task.write_set = set
                                .iter()
                                .filter_map(Value::as_str)
                                .map(|path| {
                                    eix_core::WriteIntent::whole(repo_relative(
                                        &root,
                                        std::path::Path::new(path),
                                    ))
                                })
                                .collect();
                        }
                        if let Some(set) = args.get("read_set").and_then(Value::as_array) {
                            task.read_set = set
                                .iter()
                                .filter_map(Value::as_str)
                                .map(|path| repo_relative(&root, std::path::Path::new(path)))
                                .collect();
                        }
                        if let Some(commands) = args.get("commands").and_then(Value::as_array) {
                            let commands: Vec<String> = commands
                                .iter()
                                .filter_map(Value::as_str)
                                .map(str::to_string)
                                .collect();
                            task.read_only = eix_core::Task::is_read_only_task(
                                &task.write_set,
                                &commands,
                                &root,
                            );
                            task.commands = commands;
                        }
                        if let Some(ids) = args.get("depends_on").and_then(Value::as_array) {
                            task.depends_on = ids
                                .iter()
                                .filter_map(Value::as_str)
                                .map(str::to_string)
                                .collect();
                        }
                        if args.get("conflict_group").is_some() {
                            task.conflict_group = args
                                .get("conflict_group")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|group| !group.is_empty())
                                .map(str::to_string);
                        }
                        if let Some(priority) = args.get("priority").and_then(Value::as_i64) {
                            task.priority = priority;
                        }
                        // Re-derive from the final fields so a write-set edit
                        // cannot leave a stale "pure read" proof behind.
                        task.read_only = eix_core::Task::is_read_only_task(
                            &task.write_set,
                            &task.commands,
                            &root,
                        );
                        if !self.store.update_queued_task(&task)? {
                            return Err(rpc(
                                "invalid_state",
                                "task was dispatched while it was being edited",
                            ));
                        }
                        let updated = self
                            .store
                            .get_task(&task.id)?
                            .ok_or_else(|| rpc("not_found", "unknown task"))?;
                        self.emit_value("task.updated", serde_json::to_value(&updated)?);
                        serde_json::to_string(&json!({
                            "task_id": updated.id,
                            "state": updated.state.as_str(),
                        }))?
                    }
                    "spawn_worker" => {
                        let name = args
                            .get("name")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|name| !name.is_empty())
                            .unwrap_or("worker")
                            .to_string();
                        let root = self
                            .store
                            .get_project(&project_id)?
                            .map(|project| PathBuf::from(project.root))
                            .ok_or_else(|| rpc("not_found", "unknown project"))?;
                        let session = self
                            .create_session(
                                eix_core::CreateSessionParams {
                                    name: Some(name),
                                    cwd: Some(root),
                                    model: None,
                                    worktree: Some(false),
                                    mode: Some(eix_core::SessionMode::Build),
                                    agent: None,
                                },
                                Origin::Local,
                            )
                            .await?;
                        serde_json::to_string(&json!({
                            "session_id": session.id,
                            "name": session.name,
                        }))?
                    }
                    "answer_approval" => {
                        let target = args
                            .get("session_id")
                            .and_then(Value::as_str)
                            .context("answer_approval needs a session_id")?;
                        self.require_project_worker(&project_id, target)?;
                        let approval_id = args
                            .get("approval_id")
                            .and_then(Value::as_str)
                            .context("answer_approval needs an approval_id")?;
                        let decision = match args
                            .get("decision")
                            .and_then(Value::as_str)
                            .unwrap_or("approve")
                        {
                            "approve" => eix_core::ApprovalDecision::Approve,
                            "deny" => eix_core::ApprovalDecision::Deny,
                            "always" => eix_core::ApprovalDecision::Always,
                            other => {
                                return Err(rpc(
                                    "invalid_params",
                                    format!("unknown decision {other:?}"),
                                ))
                            }
                        };
                        let hunks = args.get("hunks").and_then(Value::as_array).map(|hunks| {
                            hunks
                                .iter()
                                .filter_map(Value::as_u64)
                                .map(|index| index as usize)
                                .collect::<Vec<_>>()
                        });
                        let result = self
                            .respond_approval(eix_core::ApprovalRespondParams {
                                session_id: target.to_string(),
                                approval_id: approval_id.to_string(),
                                decision,
                                reason: args
                                    .get("reason")
                                    .and_then(Value::as_str)
                                    .map(str::to_string),
                                hunks,
                                scope: eix_core::ApprovalScope::Once,
                            })
                            .await?;
                        serde_json::to_string(&json!({ "accepted": result.accepted }))?
                    }
                    "answer_question" => {
                        let target = args
                            .get("session_id")
                            .and_then(Value::as_str)
                            .context("answer_question needs a session_id")?;
                        self.require_project_worker(&project_id, target)?;
                        let input_id = args
                            .get("input_id")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        let answers = args
                            .get("answers")
                            .and_then(Value::as_object)
                            .map(|answers| {
                                answers
                                    .iter()
                                    .map(|(id, values)| {
                                        let values = values
                                            .as_array()
                                            .map(|values| {
                                                values
                                                    .iter()
                                                    .filter_map(Value::as_str)
                                                    .map(str::to_string)
                                                    .collect::<Vec<_>>()
                                            })
                                            .unwrap_or_default();
                                        (id.clone(), values)
                                    })
                                    .collect::<std::collections::BTreeMap<_, _>>()
                            })
                            .unwrap_or_default();
                        let result = self
                            .respond_input(eix_core::InputRespondParams {
                                session_id: target.to_string(),
                                input_id: input_id.to_string(),
                                answers,
                                option_index: None,
                            })
                            .await?;
                        serde_json::to_string(&json!({ "accepted": result.accepted }))?
                    }
                    _ => {
                        let text = args
                            .get("text")
                            .and_then(Value::as_str)
                            .context("report needs text")?;
                        self.store.set_project_status(&project_id, text)?;
                        format!("reported to project {project_id}")
                    }
                })
            }
            .await;
            let (ok, output) = match result {
                Ok(output) => (true, output),
                Err(err) => {
                    // A bare prose error cannot tell the caller whether the
                    // task was persisted, so the code travels in the result
                    // and the model can branch on it instead of retrying.
                    let output = match err.downcast_ref::<RpcError>() {
                        Some(err) => json!({
                            "error": {"code": err.code, "message": err.message}
                        })
                        .to_string(),
                        None => json!({
                            "error": {"code": "internal", "message": format!("{err:#}")}
                        })
                        .to_string(),
                    };
                    (false, output)
                }
            };
            self.record_tool_result(
                session_id,
                call,
                ok,
                false,
                &output,
                tool_call_elapsed_ms(started),
            )?;
            messages.push(ChatMessage::tool(call.id.clone(), output));
            return Ok(());
        }

        // `get_context_remaining` reports the same budget the ledger trims to,
        // so the model can decide to narrow its work before output is dropped.
        if tool == "get_context_remaining" {
            // Estimate against the batch's current messages (it includes the
            // assistant step and any earlier results) instead of paying for the
            // whole-prompt scan on every tool round.
            let config = self.config.load();
            let used_tokens =
                estimate_messages_tokens_with_images(messages, config.context.image_tokens)
                    + estimate_tool_schema_tokens(tools);
            let remaining = context_budget.saturating_sub(used_tokens);
            let output = json!({
                "tokens_left": remaining,
                "tokens_used": used_tokens,
                "budget_tokens": context_budget,
            })
            .to_string();
            self.record_tool_result(
                session_id,
                call,
                true,
                false,
                &output,
                tool_call_elapsed_ms(started),
            )?;
            messages.push(ChatMessage::tool(call.id.clone(), output));
            return Ok(());
        }

        // `tool_search` only reads deferred tool metadata. Matching schemas
        // join the turn's tool list so the next model call can use them.
        if tool == "tool_search" {
            let query = args
                .get("query")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim();
            let limit = args
                .get("limit")
                .and_then(Value::as_u64)
                .map(|limit| limit as usize)
                .unwrap_or(8)
                .clamp(1, 20);
            let deferred = self.deferred_tool_definitions(&session).await;
            let hits = search_deferred_tools(&deferred, query, limit);
            let mut output = if hits.is_empty() {
                format!("no deferred tools matched {query:?}")
            } else {
                let mut output = format!("matched {} deferred tool(s):", hits.len());
                for hit in &hits {
                    output.push_str(&format!(
                        "\n- {}: {}",
                        hit.function.name,
                        eix_core::truncate_ellipsis(hit.function.description.trim(), 200)
                    ));
                    if !tools
                        .iter()
                        .any(|tool| tool.function.name == hit.function.name)
                    {
                        tools.push(hit.clone());
                    }
                }
                output
            };
            if deferred.is_empty() {
                output = "no deferred tools are configured for this session".to_string();
            }
            self.record_tool_result(
                session_id,
                call,
                true,
                false,
                &output,
                tool_call_elapsed_ms(started),
            )?;
            messages.push(ChatMessage::tool(call.id.clone(), output));
            return Ok(());
        }

        // `memory` persists a small note outside the workspace. Like the plan it
        // changes daemon state rather than files, so it bypasses approval.
        if tool == "memory" {
            let action = args.get("action").and_then(Value::as_str).unwrap_or("add");
            let text = args.get("text").and_then(Value::as_str).unwrap_or("");
            let old = args.get("old").and_then(Value::as_str);
            // A sub-agent sees one task, not the session history, so its note is
            // a candidate: it goes to staging and the parent decides what to
            // keep. Writing the shared file directly would let a throwaway
            // observation outlive the turn that produced it.
            let child = session.origin == SessionOrigin::Agent;
            let result = match action {
                "add" if text.trim().is_empty() => {
                    Err(anyhow::anyhow!("memory add needs non-empty `text`"))
                }
                "add" if child => self
                    .memory
                    .stage(&session.cwd, session_id, text, &session.name)
                    .await
                    .map(|_| {
                        "staged for the parent session; it decides whether to keep it".to_string()
                    }),
                "add" => self.memory.append(&session.cwd, text).await,
                "replace" if text.trim().is_empty() => Err(anyhow::anyhow!(
                    "memory replace needs non-empty `text`; use action=clear to delete"
                )),
                "replace" if child => Err(anyhow::anyhow!(
                    "sub-agents cannot rewrite the shared memory; use action=add to stage a note"
                )),
                "replace" => match old.map(str::trim).filter(|old| !old.is_empty()) {
                    // Addressed edit: the model names the fragment instead of
                    // retyping the whole note.
                    Some(old) => self.memory.replace(&session.cwd, old, text).await,
                    None => self.memory.write(&session.cwd, text).await,
                },
                "clear" if child => Err(anyhow::anyhow!(
                    "sub-agents cannot clear the shared memory; report what is stale in your reply"
                )),
                "clear" => self
                    .memory
                    .clear(&session.cwd)
                    .await
                    .map(|_| "memory cleared".to_string()),
                other => Err(anyhow::anyhow!(
                    "unknown memory action {other:?}; use add, replace or clear"
                )),
            };
            let (ok, output) = match result {
                Ok(text) => (true, text),
                Err(err) => (false, format!("{err:#}")),
            };
            self.record_tool_result(
                session_id,
                call,
                ok,
                false,
                &output,
                tool_call_elapsed_ms(started),
            )?;
            messages.push(ChatMessage::tool(call.id.clone(), output));
            return Ok(());
        }

        // Goals persist across turns and are injected into the prompt. They
        // change daemon state, not files, so they bypass approval like
        // `update_plan` and `memory`. The session is always the one running the
        // turn: a model-supplied session id is ignored.
        if matches!(
            tool,
            "goals_get_goal" | "goals_create_goal" | "goals_update_goal"
        ) {
            let result = goal_tool_output(&self.store, session_id, tool, &args);
            let (ok, output, completed) = match result {
                Ok((value, completed)) => (true, value.to_string(), completed),
                Err(err) => (false, format!("{err:#}"), false),
            };
            if ok && tool != "goals_get_goal" {
                if let Ok(Some(goal)) = self.store.goal(session_id) {
                    let payload = json!({ "session_id": session_id, "goal": goal });
                    self.emit_value("goal.updated", payload.clone());
                    if completed {
                        self.plugins.run_notice("goal.complete", payload).await;
                    }
                    // The reviewer finds its round by scanning back to the last
                    // goal marker. A goal created or retargeted by a tool has
                    // no kickoff turn, so record that marker here.
                    let armed_again =
                        matches!(args.get("status").and_then(Value::as_str), Some("active"));
                    if goal.status == eix_core::GoalStatus::Active
                        && (tool == "goals_create_goal"
                            || args.get("objective").is_some()
                            || armed_again)
                    {
                        if let Ok(event) = self.store.append_event(
                            session_id,
                            EventKind::UserMessage,
                            super::payload(&UserMessagePayload {
                                text: goal_kickoff_prompt(&goal),
                                images: Vec::new(),
                                origin: Some("goal".into()),
                            }),
                        ) {
                            self.emit_event(&event);
                        }
                    }
                }
            }
            self.record_tool_result(
                session_id,
                call,
                ok,
                false,
                &output,
                tool_call_elapsed_ms(started),
            )?;
            messages.push(ChatMessage::tool(call.id.clone(), output));
            return Ok(());
        }

        // Time and waiting only read the clock or observe cancellation: they
        // change no workspace state, so they bypass approval like `update_plan`.
        if matches!(tool, "curr_time" | "sleep" | "wait_for_environment") {
            let result: Result<(String, bool)> = match tool {
                "curr_time" => {
                    let now = eix_core::now_ms();
                    let local = chrono::Local::now().offset().local_minus_utc();
                    Ok((tools::curr_time_payload(now, local).to_string(), true))
                }
                "sleep" => match tools::parse_sleep_ms(&args) {
                    Err(err) => Err(err),
                    Ok(ms) => {
                        let (elapsed, interrupted) = tools::run_sleep(ms, cancel).await;
                        Ok((
                            json!({
                                "duration_ms": ms,
                                "elapsed_ms": elapsed,
                                "interrupted": interrupted,
                            })
                            .to_string(),
                            !interrupted,
                        ))
                    }
                },
                _ => {
                    let id = args
                        .get("environment_id")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    match tools::await_environment(
                        id,
                        || tools::environment_ready(id),
                        std::time::Duration::from_millis(tools::ENVIRONMENT_WAIT_TIMEOUT_MS),
                        cancel,
                    )
                    .await
                    {
                        Err(err) => Err(err),
                        Ok(value) => {
                            let interrupted = value["interrupted"].as_bool().unwrap_or(false);
                            Ok((value.to_string(), !interrupted))
                        }
                    }
                }
            };
            match result {
                Err(err) => {
                    let output = format!("{err:#}");
                    self.record_tool_result(
                        session_id,
                        call,
                        false,
                        false,
                        &output,
                        tool_call_elapsed_ms(started),
                    )?;
                    messages.push(ChatMessage::tool(call.id.clone(), output));
                    return Ok(());
                }
                Ok((output, ok)) => {
                    self.record_tool_result(
                        session_id,
                        call,
                        ok,
                        false,
                        &output,
                        tool_call_elapsed_ms(started),
                    )?;
                    messages.push(ChatMessage::tool(call.id.clone(), output));
                    return Ok(());
                }
            }
        }

        // The model can mark its worktree ready without a shell approval. The
        // queue still defers while this turn is running, then rebases/tests.
        if tool == "ready" {
            if session.origin == SessionOrigin::Agent {
                let output = "sub-agents cannot mark a worktree ready".to_string();
                self.record_tool_result(
                    session_id,
                    call,
                    false,
                    true,
                    &output,
                    tool_call_elapsed_ms(started),
                )?;
                messages.push(ChatMessage::tool(call.id.clone(), output));
                return Ok(());
            }
            let output = match self.request_ready_inner(session_id, None, true).await {
                Ok(state) => format!("queued for integration ({})", state.status.as_str()),
                Err(err) => format!("cannot queue for integration: {err:#}"),
            };
            let ok = output.starts_with("queued for integration");
            self.record_tool_result(
                session_id,
                call,
                ok,
                false,
                &output,
                tool_call_elapsed_ms(started),
            )?;
            messages.push(ChatMessage::tool(call.id.clone(), output));
            return Ok(());
        }

        // Agent messaging and stopping only change daemon state, so they bypass the
        // approval card like `update_plan`. The relationship check keeps one
        // agent from messaging or stopping an unrelated session.
        if tool == "agent_message" || tool == "stop_agent" {
            let output = self.agent_control(session_id, tool, &args).await;
            let ok = output.is_ok();
            let text = match output {
                Ok(text) => text,
                Err(err) => format!("{err:#}"),
            };
            self.record_tool_result(
                session_id,
                call,
                ok,
                false,
                &text,
                tool_call_elapsed_ms(started),
            )?;
            messages.push(ChatMessage::tool(call.id.clone(), text));
            return Ok(());
        }

        // A fresh context window is a daemon state change, not a file write.
        // It takes effect on the next turn so this turn keeps the history it
        // is already using.
        if tool == "new_context" {
            self.request_new_context(session_id);
            let output = "A new context window will start at your next turn: earlier messages \
                          stay in the transcript but are no longer sent. Finish this turn \
                          normally; no summary is needed."
                .to_string();
            self.record_tool_result(
                session_id,
                call,
                true,
                false,
                &output,
                tool_call_elapsed_ms(started),
            )?;
            messages.push(ChatMessage::tool(call.id.clone(), output));
            return Ok(());
        }

        // Sub-agent listing and follow-ups read or extend daemon state, so they
        // bypass approval like `agent_message`. `followup_task` runs the child's
        // turn here and returns its answer in the tool result.
        if tool == "list_agents" || tool == "followup_task" {
            let output = if tool == "list_agents" {
                self.list_agents(session_id)
            } else {
                self.followup_agent_outer(session_id, turn_id, call, &args)
                    .await
            };
            let ok = output.is_ok();
            let text = match output {
                Ok(text) => text,
                Err(err) => format!("{err:#}"),
            };
            if tool == "list_agents" {
                self.record_tool_result(
                    session_id,
                    call,
                    ok,
                    false,
                    &text,
                    tool_call_elapsed_ms(started),
                )?;
            }
            messages.push(ChatMessage::tool(call.id.clone(), text));
            return Ok(());
        }

        // `request_user_input` is interactive rather than mutating: it blocks
        // the turn until the user answers (or the turn is cancelled).
        if tool == "request_user_input" {
            // The tool list already hides this tool when questions are off,
            // but a model can still call it from an older prompt or from
            // memory. Reject it here so `never` cannot strand the turn on a
            // card nobody will answer.
            if !session.interrupt.allows_questions() {
                let output = format!(
                    "error: questions are disabled for this session ({}); no user is \
                     available to answer. Pick the most defensible option, state the \
                     assumption, verify the result yourself, and continue.",
                    session.interrupt.as_str()
                );
                self.record_tool_result(
                    session_id,
                    call,
                    false,
                    false,
                    &output,
                    tool_call_elapsed_ms(started),
                )?;
                messages.push(ChatMessage::tool(call.id.clone(), output));
                return Ok(());
            }
            return self
                .request_user_input(session_id, turn_id, call, &args, messages, cancel)
                .await;
        }

        // Language-server queries and diagnostics are read-only and bypass
        // approvals. `action` selects the LSP method; `diagnostics` uses the
        // publishDiagnostics cache instead of a request.
        if tool == "lsp" {
            let action = args
                .get("action")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if action != "diagnostics" {
                let result = async {
                    let config = self.tool_config(&session);
                    let raw = args
                        .get("path")
                        .and_then(Value::as_str)
                        .context("LSP query needs path")?;
                    let path = tools::resolve_path_in(&session.cwd, raw, &config)?;
                    self.lsp
                        .lock()
                        .await
                        .query(&config, &session.cwd, &path, action, &args)
                        .await
                }
                .await;
                let (ok, output) = match result {
                    Ok(value) => (
                        true,
                        tools::cap_output(
                            serde_json::to_string_pretty(&value)?,
                            self.config.load().tools.max_output_bytes,
                        ),
                    ),
                    Err(err) => (false, format!("LSP query failed: {err:#}")),
                };
                self.record_tool_result(
                    session_id,
                    call,
                    ok,
                    false,
                    &output,
                    tool_call_elapsed_ms(started),
                )?;
                messages.push(ChatMessage::tool(call.id.clone(), output));
                return Ok(());
            }
            let config = self.tool_config(&session);
            let raw = args.get("path").and_then(Value::as_str).unwrap_or_default();
            let output = match tools::resolve_path_in(&session.cwd, raw, &config) {
                Ok(path) if LspSet::handles(&config, &path) => {
                    let mut lsp = self.lsp.lock().await;
                    match lsp.diagnostics(&config, &session.cwd, &path).await {
                        Ok(diagnostics) if diagnostics.is_empty() => {
                            format!("no diagnostics for {}", path.display())
                        }
                        Ok(diagnostics) => diagnostics
                            .iter()
                            .take(50)
                            .map(|diagnostic| diagnostic.label(&path))
                            .collect::<Vec<_>>()
                            .join("\n"),
                        Err(err) => format!("lsp diagnostics failed: {err:#}"),
                    }
                }
                Ok(path) => format!("no language server configured for {}", path.display()),
                Err(err) => format!("{err:#}"),
            };
            self.record_tool_result(
                session_id,
                call,
                true,
                false,
                &output,
                tool_call_elapsed_ms(started),
            )?;
            messages.push(ChatMessage::tool(call.id.clone(), output));
            return Ok(());
        }

        // Images are read-only, but a tool result cannot carry an image on every
        // provider. Send the tool result, then a user message with the image.
        if tool == "view_image" {
            let (ok, output, images) = self.view_image(&session, &args).await;
            self.record_tool_result(
                session_id,
                call,
                ok,
                false,
                &output,
                tool_call_elapsed_ms(started),
            )?;
            messages.push(ChatMessage::tool(call.id.clone(), output));
            if !images.is_empty() {
                let path = args.get("path").and_then(Value::as_str).unwrap_or("image");
                messages.push(ChatMessage::user_with_images(
                    format!("Image loaded by view_image: {path}"),
                    images,
                ));
            }
            return Ok(());
        }

        // Lock before preview parsing: reading old bytes is part of a write.
        // Parent calls participate too, so parent/child patches cannot race.
        //
        // The lock is per file whenever the write set can be proven: a patch
        // names its targets, and so does a shell line whose only writes are
        // redirections. Everything else takes the whole-directory lock, because
        // a missed path would let two sessions write one file at once.
        let known_paths = if tool == "apply_patch" {
            let config = self.tool_config(&session);
            let paths = tools::patch_lock_paths(&args, &session.cwd, &config)?;
            self.enforce_task_scope(session_id, turn_id, &session.cwd, &paths)?;
            Some(paths)
        } else if tool == "exec_command" {
            tools::command_lock_paths(&args, &session.cwd, &self.tool_config(&session))
        } else {
            None
        };
        let mut denial: Option<String> = None;
        if self.session_mode(&session) != mode {
            denial = Some(
                "permission mode changed while waiting; retry under the current mode".to_string(),
            );
        }
        let mut patch_ops: Option<Vec<tools::PatchOp>> = None;
        let mut selected_hunks: Option<Vec<usize>> = None;
        if denial.is_none() && decision.action == PermissionAction::Ask {
            let reply = self
                .wait_for_approval(session_id, turn_id, call, &args, &decision, cancel)
                .await?;
            patch_ops = reply.patch_ops;
            selected_hunks = reply.hunks.filter(|hunks| !hunks.is_empty());
            if reply.decision == ApprovalDecision::Deny {
                denial = Some(reply.reason.unwrap_or_else(|| "denied by user".to_string()));
            }
        }

        if self.session_mode(&session) != mode {
            denial = Some(
                "permission mode changed while waiting; retry under the current mode".to_string(),
            );
        }
        let denied = denial.is_some();
        let direct_write = !denied && decision.action != PermissionAction::Ask;
        let auto_patch_ops = if direct_write && tool == "apply_patch" {
            let session = self.require_session(session_id)?;
            let patch_text = args
                .get("input")
                .or_else(|| args.get("patchText"))
                .or_else(|| args.get("patch"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            tools::patch_ops(patch_text, &session.cwd, &self.tool_config(&session))
                .await
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let snapshot_ops = patch_ops
            .as_deref()
            .filter(|ops| !ops.is_empty())
            .or_else(|| (!auto_patch_ops.is_empty()).then_some(auto_patch_ops.as_slice()));
        let snapshot_targets = match snapshot_ops {
            Some(ops) => SnapshotTargets::Patch(ops),
            None => SnapshotTargets::None,
        };
        let snapshot_warning = if denied {
            None
        } else {
            self.capture_snapshot(session_id, tool, call, &decision.risk, snapshot_targets)
                .await?
        };
        // What the write needs, resolved here but taken later: the permit is
        // acquired immediately before the write and released immediately after
        // it, so nothing else — the approval wait, the snapshot, the model's
        // thinking, `tool.started`, the retry backoff — runs while files are
        // held.
        let mut lock_spec: Option<(LockOwner, Vec<PathBuf>)> = None;
        if denial.is_none() && decision.risk.mutates_workspace() && tool != "write_stdin" {
            let task_id = self
                .store
                .running_tasks_for_turn(session_id, turn_id)
                .ok()
                .and_then(|tasks| tasks.first().map(|task| task.id.clone()));
            let owner = LockOwner {
                label: task_id.clone().unwrap_or_else(|| session.name.clone()),
                task_id: task_id.unwrap_or_default(),
                session_id: session.id.clone(),
            };
            let paths = known_paths.clone().unwrap_or_default();
            lock_spec = Some((owner, paths));
        }
        let mut sandboxed = false;
        let (mut ok, mut output, mut duration_ms) = match denial {
            Some(reason) => (false, reason, 0),
            None => {
                self.emit_value(
                    "tool.started",
                    json!({
                        "session_id": session_id,
                        "turn_id": turn_id,
                        "call_id": call.id,
                        "tool": tool,
                    }),
                );
                let prefetched = match prefetched.take() {
                    // Started while the response was still streaming. Await
                    // it here so `tool.started` and policy checks stay in
                    // call order.
                    Some(handle) => handle.await.ok().flatten(),
                    None => None,
                };
                // The permit now covers the write alone. One `admit` per write
                // (all N paths, sorted, all-or-nothing) — never one per file.
                //
                // A command is special: its permit is taken inside the executor
                // around the subprocess lifetime only, so this outer permit is
                // skipped for it. Everything else (patches, MCP/plugin tools) is
                // wrapped here, since the call itself is the write.
                let command_locks = (tool == "exec_command" && patch_ops.is_none())
                    .then(|| {
                        lock_spec
                            .as_ref()
                            .map(|(owner, paths)| (session.cwd.as_path(), owner, paths.as_slice()))
                    })
                    .flatten();
                let write_permit = if command_locks.is_some() {
                    None
                } else {
                    match lock_spec.as_ref() {
                        Some((owner, paths)) => {
                            let permit = self
                                .write_locks
                                .try_acquire(&session.cwd, paths, owner, Duration::from_secs(2))
                                .await?;
                            self.report_agent_lock(&session, tool, true);
                            Some(permit)
                        }
                        None => None,
                    }
                };
                let outcome = match prefetched {
                    Some(outcome) => outcome,
                    None => match patch_ops.as_deref() {
                        Some(ops) => match selected_hunks.as_deref() {
                            Some(selected) => {
                                tools::apply_patch_ops_selected(ops, selected, &self.config.load())
                                    .await
                            }
                            None => tools::apply_patch_ops(ops).await,
                        },
                        None if tool == "exec_command" => {
                            if command_locks.is_some() {
                                self.report_agent_lock(&session, tool, true);
                            }
                            let (outcome, ran_sandboxed) = self
                                .exec_command_locked(session_id, &args, command_locks)
                                .await;
                            if command_locks.is_some() {
                                self.report_agent_lock(&session, tool, false);
                            }
                            sandboxed = ran_sandboxed;
                            outcome
                        }
                        None if tool == "write_stdin" => self.write_stdin(session_id, &args).await,
                        None if is_mcp_meta(tool) => self.call_mcp_meta(tool, &args).await,
                        None if mcp_known => self.call_mcp(tool, &args).await,
                        None if plugin_known => {
                            let session = self.require_session(session_id)?;
                            self.plugins
                                .call(
                                    tool,
                                    &args,
                                    session_id,
                                    &session.cwd,
                                    self.config.load().tools.max_output_bytes,
                                )
                                .await
                        }
                        None => {
                            let session = self.require_session(session_id)?;
                            match self.builtin_outcome(session_id, tool, &args, cancel).await {
                                Some(outcome) => outcome,
                                None => {
                                    tools::execute_in(
                                        tool,
                                        &args,
                                        &session.cwd,
                                        &self.config.load(),
                                        Some(cancel),
                                        session.worktree.as_deref(),
                                        self.session_mode(&session).allows_unsandboxed_exec(),
                                    )
                                    .await
                                }
                            }
                        }
                    },
                };
                // The write is over. Release before the retry loop, which
                // sleeps between attempts, and before any bookkeeping.
                if write_permit.is_some() {
                    drop(write_permit);
                    self.report_agent_lock(&session, tool, false);
                }
                let outcome = self
                    .retry_safe_tool(session_id, tool, &args, outcome, cancel)
                    .await;
                (outcome.ok, outcome.output, outcome.duration_ms)
            }
        };
        // A sandboxed command that choked on the sandbox (not on its own
        // logic) may be retried once with explicit approval to run outside it.
        // `SandboxMode::Required` is enforced on purpose and never escalates.
        if tool == "exec_command"
            && sandboxed
            && args
                .get("sandbox_permissions")
                .and_then(Value::as_str)
                .is_none_or(|value| value != "require_escalated")
            && self.config.load().tools.sandbox == eix_core::SandboxMode::Auto
            && tools::sandbox_denial(&output)
        {
            // Escalation waits on the user reading a card, so the permit is not
            // held here at all: `escalate_exec` takes it again for the retried
            // command alone, after the card is answered.
            let escalated = self
                .escalate_exec(
                    session_id,
                    turn_id,
                    call,
                    &args,
                    &decision,
                    cancel,
                    lock_spec
                        .as_ref()
                        .map(|(owner, paths)| (session.cwd.as_path(), owner, paths.as_slice())),
                )
                .await?;
            match escalated {
                Escalated::Retried(retried) => {
                    ok = retried.ok;
                    output = retried.output;
                    duration_ms = retried.duration_ms;
                }
                Escalated::Declined => output.push_str(
                    "\n[sandbox denied this command; escalation was declined, so it did not run \
                     outside the sandbox]",
                ),
            }
        }
        if ok && tool == "use_skill" {
            self.remember_skill(session_id, &args).await;
        }
        // Patches, MCP/plugin tools, and unknown mutating tools can change the
        // workspace in ways `exec_command` cannot see, so drop cached reads.
        if ok && (decision.risk.mutates_workspace() || mcp_known || plugin_known) {
            self.read_cache.lock().await.invalidate();
        }
        if let Some(warning) = snapshot_warning {
            output.push_str(&format!("\n[snapshot failed: {warning}]"));
        }
        if ok && tool == "apply_patch" {
            let session = self.require_session(session_id)?;
            let config = self.tool_config(&session);
            let paths = written_paths(tool, &args, &session.cwd, &config);
            // Observation only: which session last changed which path. Routing
            // reads it as a tie-breaker; the conflict rule never consults it.
            if let Some(project_id) = session.project_id.as_deref() {
                for path in &paths {
                    let _ = self.store.record_path_owner(
                        project_id,
                        // Relative to the session's checkout, which is the
                        // repository root for both the main tree and a linked
                        // worktree, so owners match a task's write set.
                        &repo_relative(&session.cwd, path).to_string_lossy(),
                        &session.id,
                    );
                }
            }
            output.push_str(&self.lsp_notes(&config, &session.cwd, &paths).await);
        }
        // Read the final bytes after the formatter ran, so approved and
        // auto-applied cards both show the code that actually landed on disk.
        let auto_diff = if ok {
            let config = self.config.load();
            if let Some(ops) = patch_ops.as_ref().filter(|ops| !ops.is_empty()) {
                Some(tools::refresh_patch_diff(ops, &config).await)
            } else if !auto_patch_ops.is_empty() {
                Some(tools::refresh_patch_diff(&auto_patch_ops, &config).await)
            } else {
                None
            }
        } else {
            None
        };
        let record_change = tool == "apply_patch" && auto_diff.is_some();
        if ok && record_change {
            let path = args
                .get("path")
                .and_then(Value::as_str)
                .map(str::to_string)
                .or_else(|| auto_diff.as_deref().and_then(first_diff_path))
                .unwrap_or_default();
            // A patch that names no file (an empty diff) is not a write.
            // Recording it as `path: ""` made the finished-task audit report an
            // out-of-scope path no worker ever touched. Skip the record only:
            // the tool call itself still finishes normally.
            if !path.trim().is_empty() {
                let reason = decision.reason.clone();
                self.record_auto_patch(
                    session_id,
                    call,
                    &path,
                    &reason,
                    auto_diff.as_deref(),
                    selected_hunks.as_deref().unwrap_or_default(),
                )?;
            }
        }

        if let Some(hooked) = self
            .plugins
            .run_tool_after(session_id, turn_id, tool, ok, denied, &output, &session.cwd)
            .await
        {
            output = hooked;
        }

        if tools::output_is_truncated(&output) {
            read_ledger.lock().await.mark_truncated(call, &session.cwd);
        }
        self.record_tool_result(session_id, call, ok, denied, &output, duration_ms)?;
        self.emit_value(
            "tool.completed",
            json!({
                "session_id": session_id,
                "turn_id": turn_id,
                "call_id": call.id,
                "tool": tool,
                "ok": ok,
                "denied": denied,
                "duration_ms": duration_ms,
            }),
        );
        messages.push(ChatMessage::tool(call.id.clone(), output));
        Ok(())
    }
}

/// Whether a report-only turn must refuse a call.
///
/// The wake that starts such a turn already carries every finished report, so
/// the turn exists to relay it: it must not re-read the board, inspect files or
/// run commands. `spawn_task` is the one routing tool a report can still need:
/// the result may reveal real follow-up work. A task that declares a write set
/// is that work; a task without one is another verification pass over the
/// report the wake already delivered, which is what this guard exists to stop.
fn report_only_denies(tool: &str, args: &Value) -> bool {
    match tool {
        "spawn_task" => args
            .get("write_set")
            .and_then(Value::as_array)
            .is_none_or(|paths| paths.is_empty()),
        "list_tasks" | "route_task" | "update_task" | "cancel_task" | "spawn_worker"
        | "read_file" | "exec_command" => true,
        _ => false,
    }
}

/// The JSON shape a `goals_*` call returns to the model.
///
/// Mirrors the stored [`eix_core::Goal`] (`objective` is the stored `text`)
/// so a model reading a result sees the same fields the prompt injects.
fn goal_json(goal: Option<eix_core::Goal>) -> Value {
    match goal {
        Some(goal) => json!({
            "objective": goal.text,
            "done": goal.done,
            "status": goal.status,
            "reason": goal.reason,
            "rounds": goal.rounds,
            "created_at": goal.created_at,
            "updated_at": goal.updated_at,
        }),
        None => json!({ "goal": null, "message": "no goal set" }),
    }
}

/// Run one `goals_*` tool against the turn's own session.
///
/// The session id comes from the dispatcher, never from the model: a call
/// carrying `session_id` in its arguments is ignored. Returns the tool result
/// JSON and whether the goal is now complete, so the caller can emit
/// `goal.updated` and the completion notice the same way `session.goal` does.
fn goal_tool_output(
    store: &Store,
    session_id: &str,
    tool: &str,
    args: &Value,
) -> Result<(Value, bool)> {
    match tool {
        "goals_get_goal" => Ok((goal_json(store.goal(session_id)?), false)),
        "goals_create_goal" => {
            let objective = args
                .get("objective")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    anyhow::anyhow!("goals_create_goal requires an `objective` string")
                })?;
            let goal = store.create_goal(session_id, objective)?;
            let completed = goal.status.is_complete();
            Ok((goal_json(Some(goal)), completed))
        }
        "goals_update_goal" => {
            let objective = match args.get("objective") {
                None | Some(Value::Null) => None,
                Some(value) => Some(value.as_str().ok_or_else(|| {
                    anyhow::anyhow!("goals_update_goal `objective` must be a string")
                })?),
            };
            let status = match args.get("status") {
                None | Some(Value::Null) => None,
                Some(value) => {
                    let text = value.as_str().ok_or_else(|| {
                        anyhow::anyhow!("goals_update_goal `status` must be a string")
                    })?;
                    Some(text.parse::<eix_core::GoalStatus>().map_err(|_| {
                        anyhow::anyhow!(
                            "unknown goal status {text:?}; use active, paused or complete"
                        )
                    })?)
                }
            };
            if objective.is_none() && status.is_none() {
                bail!("goals_update_goal needs at least one of objective or status");
            }
            match store.update_goal(session_id, objective, status)? {
                Some(goal) => {
                    let completed = goal.status.is_complete();
                    Ok((goal_json(Some(goal)), completed))
                }
                None => bail!("session has no goal; use goals_create_goal to add one"),
            }
        }
        other => bail!("unknown goals tool {other:?}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_report_turn_blocks_board_reads_and_empty_spawns() {
        for tool in [
            "list_tasks",
            "route_task",
            "update_task",
            "cancel_task",
            "spawn_worker",
            "read_file",
            "exec_command",
        ] {
            assert!(report_only_denies(tool, &json!({})), "{tool}");
        }
        // A verification task declares no files to change.
        assert!(report_only_denies(
            "spawn_task",
            &json!({"title": "verify the work", "body": "check it again"})
        ));
        assert!(report_only_denies(
            "spawn_task",
            &json!({"title": "verify", "write_set": []})
        ));
    }

    #[test]
    fn a_report_turn_allows_a_spawn_with_a_write_set() {
        assert!(!report_only_denies(
            "spawn_task",
            &json!({
                "title": "remove the column cap",
                "body": "the report shows the cap is still there",
                "write_set": ["crates/eix-tui/src/tui/transcript.rs"],
            })
        ));
    }

    #[test]
    fn goal_tools_round_trip_and_stay_in_their_session() {
        let store = crate::store::Store::in_memory().unwrap();
        let s1 = eix_core::Session::new("s1", "one", "/tmp");
        let s2 = eix_core::Session::new("s2", "two", "/tmp");
        store.create_session(&s1).unwrap();
        store.create_session(&s2).unwrap();

        // No goal yet.
        let (value, completed) =
            goal_tool_output(&store, "s1", "goals_get_goal", &json!({})).unwrap();
        assert_eq!(value["goal"], Value::Null);
        assert!(!completed);

        // Create returns the stored fields, trimmed.
        let (value, completed) = goal_tool_output(
            &store,
            "s1",
            "goals_create_goal",
            &json!({"objective": "  ship the goal tools  "}),
        )
        .unwrap();
        assert_eq!(value["objective"], "ship the goal tools");
        assert_eq!(value["status"], "active");
        assert_eq!(value["done"], false);
        assert_eq!(value["rounds"], 0);
        assert!(value["created_at"].as_i64().unwrap() > 0);
        assert!(!completed);

        // Get reads it back identically.
        let (got, _) = goal_tool_output(&store, "s1", "goals_get_goal", &json!({})).unwrap();
        assert_eq!(got["objective"], value["objective"]);
        assert_eq!(got["status"], value["status"]);
        assert_eq!(got["created_at"], value["created_at"]);

        // A second create fails; create never silently overwrites.
        let err = goal_tool_output(
            &store,
            "s1",
            "goals_create_goal",
            &json!({"objective": "overwrite"}),
        )
        .unwrap_err();
        assert!(err.to_string().contains("already has a goal"), "{err:#}");

        // Update only the status; other fields keep their value.
        let (updated, completed) = goal_tool_output(
            &store,
            "s1",
            "goals_update_goal",
            &json!({"status": "complete"}),
        )
        .unwrap();
        assert_eq!(updated["status"], "complete");
        assert_eq!(updated["done"], true);
        assert_eq!(updated["objective"], "ship the goal tools");
        assert!(completed);

        // Update needs at least one field, and wants an existing goal.
        let err = goal_tool_output(&store, "s1", "goals_update_goal", &json!({})).unwrap_err();
        assert!(err.to_string().contains("at least one of"), "{err:#}");
        let err = goal_tool_output(
            &store,
            "s2",
            "goals_update_goal",
            &json!({"status": "complete"}),
        )
        .unwrap_err();
        assert!(err.to_string().contains("has no goal"), "{err:#}");
        // An unknown status is named in the error.
        let err = goal_tool_output(
            &store,
            "s1",
            "goals_update_goal",
            &json!({"status": "bogus"}),
        )
        .unwrap_err();
        assert!(err.to_string().contains("unknown goal status"), "{err:#}");

        // Isolation: s2 has no goal, and s1 keeps its own.
        let (other, _) = goal_tool_output(&store, "s2", "goals_get_goal", &json!({})).unwrap();
        assert_eq!(other["goal"], Value::Null);
        assert_eq!(
            store.goal("s1").unwrap().unwrap().text,
            "ship the goal tools"
        );
        assert!(store.goal("s2").unwrap().is_none());

        // A model-supplied session_id is ignored: the call uses the turn's own.
        let (value, _) = goal_tool_output(
            &store,
            "s2",
            "goals_create_goal",
            &json!({"objective": "for s2", "session_id": "s1"}),
        )
        .unwrap();
        assert_eq!(value["objective"], "for s2");
        assert_eq!(store.goal("s2").unwrap().unwrap().text, "for s2");
        assert_eq!(
            store.goal("s1").unwrap().unwrap().text,
            "ship the goal tools",
            "s1 must not change through s2's call"
        );
    }
}
