use super::*;

/// Consecutive automatic continuations allowed for one goal before the daemon
/// pauses it. A user prompt resets the counter, so long-lived goals keep
/// working without letting a confused model loop forever.
const MAX_GOAL_CONTINUATIONS: i64 = 8;

enum TurnOutcome {
    Completed(String),
    Cancelled,
}

fn goal_continuation_prompt(goal: &eix_core::Goal) -> String {
    let remaining = goal
        .token_budget
        .map(|budget| {
            format!(
                "\nToken budget remaining: {}",
                (budget - goal.tokens_used).max(0)
            )
        })
        .unwrap_or_default();
    format!(
        "<goal-continuation>\nThe session goal is still active. Take the next concrete step \
         toward it, verify the result, and stop when it is complete, blocked, or needs a user \
         decision. Do not invent unrelated work.\n\nObjective:\n{}{}\n</goal-continuation>",
        goal.text, remaining
    )
}

impl Daemon {
    pub(super) fn transition(&self, id: &str, to: SessionStatus) -> Result<Session> {
        let before = self.require_session(id)?;
        if before.status == to {
            return Ok(before);
        }
        // The status row and its event are one fact: writing them in one
        // transaction commits once instead of twice, and a reader never sees a
        // status whose event is missing.
        let events = self.store.set_status_with_events(
            id,
            to,
            &[(
                EventKind::StatusChanged,
                payload(&StatusChangedPayload {
                    from: before.status,
                    to,
                }),
            )],
        )?;
        let event = events
            .into_iter()
            .next()
            .ok_or_else(|| rpc("internal", "status change produced no event"))?;
        self.emit_event(&event);
        let session = self.require_session(id)?;
        self.emit_session(&session);
        if to.needs_attention() {
            self.emit_value(
                "session.attention",
                json!({
                    "session_id": id,
                    "status": to.as_str(),
                }),
            );
            self.notify_attention(&session, to);
        }
        Ok(session)
    }

    /// Run the configured notification command for a session that just started
    /// needing attention. Spawned on its own thread so a slow or hanging
    /// command never blocks the event loop. Failures are logged, not fatal.
    pub(super) fn notify_attention(&self, session: &Session, status: SessionStatus) {
        let config = self.config.load();
        let Some(command) = config
            .notifications
            .command
            .as_deref()
            .map(str::trim)
            .filter(|command| !command.is_empty())
            .map(str::to_string)
        else {
            return;
        };
        let cooldown = Duration::from_secs(self.config.load().notifications.cooldown_secs);
        let now = Instant::now();
        {
            let mut notified = self
                .notified
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if notified
                .get(&session.id)
                .is_some_and(|last| now.duration_since(*last) < cooldown)
            {
                return;
            }
            notified.insert(session.id.clone(), now);
        }

        let id = session.id.clone();
        let name = session.name.clone();
        let cwd = session.cwd.clone();
        let status = status.as_str().to_string();
        std::thread::spawn(move || {
            let result = std::process::Command::new("sh")
                .arg("-c")
                .arg(&command)
                .env("EIX_SESSION_ID", &id)
                .env("EIX_SESSION_NAME", &name)
                .env("EIX_SESSION_CWD", &cwd)
                .env("EIX_STATUS", &status)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .and_then(|mut child| child.wait());
            if let Err(err) = result {
                crate::log_error!(
                    "eixd: notification command failed: {}",
                    redact(&err.to_string())
                );
            }
        });
    }

    pub(super) async fn run_turn(
        self: Arc<Self>,
        session_id: SessionId,
        turn_id: String,
        cancel: Arc<crate::cancel::Cancel>,
    ) {
        let session = self.require_session(&session_id).ok();
        let mode = session
            .as_ref()
            .map(|session| self.session_mode(session))
            .unwrap_or_default();
        let sub_agent = session
            .as_ref()
            .is_none_or(|session| session.origin == SessionOrigin::Agent);
        let coordinator = session.as_ref().is_some_and(Session::is_coordinator);
        let approvals = mode != SessionMode::Full;
        let asks = session
            .as_ref()
            .is_none_or(|session| session.interrupt.allows_questions());
        let mut definitions = if coordinator {
            // A coordinator sees the same tools as any session plus the routing
            // and reporting schemas. The role is enforced by its prompt: it
            // routes work instead of doing it, but full capabilities are what
            // let it judge, unblock and recover a task.
            tools::coordinator_definitions_for(approvals, asks).to_vec()
        } else if mode.is_chat() {
            tools::chat_definitions_for(asks).to_vec()
        } else if sub_agent {
            tools::subagent_definitions_for(approvals, asks).to_vec()
        } else {
            // Full mode never prompts, so the approval fields and
            // `request_user_input` are not advertised there. Optional
            // capabilities (web, images, LSP) wait for `tool_search` instead of
            // costing tokens on every request. Both depend only on the session,
            // not on the turn, so the prefix stays stable while work continues.
            tools::turn_definitions_for(approvals, asks).to_vec()
        };
        // MCP meta tools are optional now: they enter the request only through
        // `tool_search`, and only when a server is configured. Starting the
        // servers lazily keeps startup cheap.
        // `ready` follows the integration feature, not this session's worktree
        // state: adding the schema after a mid-session worktree creation would
        // rewrite the cached tool prefix.
        if !self.config.load().integration.enabled {
            definitions.retain(|tool| tool.function.name != "ready");
        }
        // Routing tools belong to the coordinator. They live in the base schema
        // list so the coordinator can have them, so every other turn has to
        // drop them explicitly.
        if !coordinator {
            definitions.retain(|tool| !tools::is_coordinator_only(&tool.function.name));
        }
        // MCP and plugin tools are deferred: `tool_search` pulls the ones the
        // model actually needs into a later request instead of paying for every
        // schema on every round. Sub-agents search only the optional built-ins;
        // MCP and plugin schemas stay out of their catalog.
        self.plugins
            .run_notice(
                "turn.start",
                json!({
                    "session_id": &session_id,
                    "turn_id": &turn_id,
                    "workspace": session.as_ref().map(|session| session.cwd.clone()),
                    "mode": mode.as_str(),
                    "agent": sub_agent,
                }),
            )
            .await;
        match self
            .run_turn_inner(&session_id, &turn_id, &cancel, &definitions, None)
            .await
        {
            Ok(TurnOutcome::Completed(_)) => {
                self.plugins.run_turn_end(&session_id, &turn_id, true, None);
            }
            // A cancelled turn did not do the work a plugin may expect; report
            // it as unsuccessful so a hook cannot mistake a partial turn for a
            // finished one. `turn.completed` already carries `cancelled: true`.
            Ok(TurnOutcome::Cancelled) => self.plugins.run_turn_end(
                &session_id,
                &turn_id,
                false,
                Some("turn was cancelled".to_string()),
            ),
            Err(err) => {
                crate::log_error!(
                    "eixd: turn {turn_id} failed: {}",
                    redact(&format!("{err:#}"))
                );
                let message = format!("{err:#}");
                self.fail_turn(&session_id, &turn_id, &message);
                self.plugins
                    .run_turn_end(&session_id, &turn_id, false, Some(message));
            }
        }
        self.clear_approvals(&session_id, "turn finished").await;
        self.turns.lock().await.remove(&session_id);
        // Naming is deliberately off the critical path: the turn has already
        // completed, and a provider hiccup falls back to a local title. Spawn
        // it so a slow or hanging provider call cannot delay this turn's
        // cleanup or a queued turn.
        let daemon = Arc::clone(&self);
        let name_session = session_id.clone();
        tokio::spawn(async move {
            daemon.maybe_auto_name_session(&name_session).await;
        });
    }

    /// Account a finished turn against its goal and, when persistent mode is
    /// on, queue one bounded continuation. The continuation is skipped when
    /// the turn did no tool work: a text-only final answer is the model's way
    /// of saying it is done, and looping it would only burn budget.
    /// Re-arm active goals after a daemon restart. A goal that was mid-run when
    /// the daemon died keeps its objective and usage; the next continuation
    /// starts from the persisted state instead of silently disappearing.
    pub(super) fn resume_goals(self: &Arc<Self>) {
        if !self.config.load().provider_runtime.persistent_mode {
            return;
        }
        let goals = match self.store.continuable_goals() {
            Ok(goals) => goals,
            Err(err) => {
                crate::log_error!(
                    "eixd: cannot read goals to resume: {}",
                    redact(&format!("{err:#}"))
                );
                return;
            }
        };
        for (session_id, goal) in goals {
            let Ok(session) = self.require_session(&session_id) else {
                continue;
            };
            if session.archived || !goal.may_continue() {
                continue;
            }
            if self
                .store
                .list_queued(&session_id)
                .map(|queued| !queued.is_empty())
                .unwrap_or(true)
            {
                continue;
            }
            let count = match self.store.bump_goal_continuation(&session_id) {
                Ok(count) => count,
                Err(_) => continue,
            };
            if count > MAX_GOAL_CONTINUATIONS {
                let _ = self
                    .store
                    .set_goal_status(&session_id, eix_core::GoalStatus::Paused);
                continue;
            }
            if self
                .store
                .push_queued(&session_id, &goal_continuation_prompt(&goal), &[], false)
                .is_ok()
            {
                let daemon = Arc::clone(self);
                let id = session_id.clone();
                tokio::spawn(async move {
                    daemon.pump_queued(&id).await;
                });
            }
        }
    }

    /// Publish the current goal so attached clients do not have to poll.
    fn emit_goal(&self, session_id: &str) {
        if let Ok(Some(goal)) = self.store.goal(session_id) {
            self.emit_value(
                "goal.updated",
                json!({ "session_id": session_id, "goal": goal }),
            );
        }
    }

    async fn account_goal_turn(
        &self,
        session: &Session,
        tokens: u64,
        duration_ms: u64,
        tool_calls: usize,
    ) {
        let Ok(Some(goal)) = self.store.goal(&session.id) else {
            return;
        };
        if !goal.is_open() {
            return;
        }
        let seconds = (duration_ms / 1_000) as i64;
        if let Err(err) = self
            .store
            .add_goal_usage(&session.id, tokens as i64, seconds)
        {
            crate::log_warn!(
                "eixd: cannot account goal usage for {}: {err:#}",
                session.id
            );
            return;
        }
        self.emit_goal(&session.id);
        let config = self.config.load();
        if session.origin == SessionOrigin::Agent
            || session.archived
            || !config.provider_runtime.persistent_mode
            || tool_calls == 0
        {
            return;
        }
        let Ok(Some(goal)) = self.store.goal(&session.id) else {
            return;
        };
        if !goal.may_continue() {
            return;
        }
        // A user prompt already waiting means the next turn is theirs; do not
        // append an automatic continuation behind it.
        if self
            .store
            .list_queued(&session.id)
            .map(|queued| !queued.is_empty())
            .unwrap_or(false)
        {
            return;
        }
        let count = match self.store.bump_goal_continuation(&session.id) {
            Ok(count) => count,
            Err(err) => {
                crate::log_warn!(
                    "eixd: cannot count a goal continuation for {}: {err:#}",
                    session.id
                );
                return;
            }
        };
        if count > MAX_GOAL_CONTINUATIONS {
            let _ = self
                .store
                .set_goal_status(&session.id, eix_core::GoalStatus::Paused);
            self.emit_goal(&session.id);
            return;
        }
        let prompt = goal_continuation_prompt(&goal);
        if let Err(err) = self.store.push_queued(&session.id, &prompt, &[], false) {
            crate::log_warn!(
                "eixd: cannot queue a goal continuation for {}: {err:#}",
                session.id
            );
        }
    }

    /// The model for an automatic planning pass, when one is configured.
    ///
    /// Reuses the `/model-plan` pin and the `plan` role so there is no extra
    /// configuration surface. Agents and chat sessions never plan: the former
    /// inherit their parent's budget, the latter have no file tools.
    pub(super) fn planning_model(&self, session: &Session, execute_model: &str) -> Option<String> {
        if session.origin == SessionOrigin::Agent {
            return None;
        }
        let config = self.config.load();
        escalation_model(
            session.plan_model.as_deref(),
            config.role_model(ModelRole::Plan),
            execute_model,
        )
    }

    /// Run a bounded, read-only planning pass and return the resulting plan.
    ///
    /// Any failure returns `None`; the normal executor still runs, so planning
    /// can only add context, never fail a turn. Tool calls are checked through
    /// the same permission pipeline in Plan mode and are not written to the
    /// session event log: the switch stays invisible and the trace does not
    /// become executor history.
    pub(super) async fn plan_turn(
        self: &Arc<Self>,
        session: &Session,
        planner_model: &str,
        messages: &[ChatMessage],
        cancel: &Arc<crate::cancel::Cancel>,
    ) -> Option<String> {
        let config = self.config.load_full();
        let route = config.route(planner_model);
        let plan_tools = tools::planning_definitions();
        let provider = self.provider.load_full();
        let mut planner_messages = messages.to_vec();
        planner_messages.push(ChatMessage::user(
            "You are doing a read-only planning pass before another model executes the user's \
             latest request. Inspect the workspace with read-only commands if that helps. Do not \
             edit files, run mutating commands, or ask the user questions. Finish with a concrete, \
             concise execution plan: the key files and symbols involved, the intended changes, \
             the verification steps, and any risks or open questions. The executor will follow \
             this plan.",
        ));
        self.emit_value(
            "turn.planning",
            json!({
                "session_id": session.id,
                "model": planner_model,
            }),
        );

        for _ in 0..MAX_PLANNER_TOOL_ROUNDS {
            if cancel.load(Ordering::SeqCst) {
                return None;
            }
            let completion = match provider
                .stream_chat(
                    &planner_messages,
                    &route,
                    &plan_tools,
                    cancel.as_ref(),
                    |_| {},
                    |_| {},
                )
                .await
            {
                Ok(completion) => completion,
                Err(err) => {
                    crate::log_error!("eixd: planning pass failed on {planner_model}: {err}");
                    return None;
                }
            };
            if completion.tool_calls.is_empty() {
                return planned_note(&completion.text);
            }
            planner_messages.push(ChatMessage::assistant_with_reasoning(
                completion.text,
                Some(completion.tool_calls.clone()),
                (!completion.reasoning.is_empty()).then_some(completion.reasoning),
                completion.reasoning_signature,
            ));
            for call in completion.tool_calls {
                let output = self
                    .run_planning_call(&config, session, &call, cancel)
                    .await;
                planner_messages.push(ChatMessage::tool(call.id, output));
            }
        }

        // A planner that keeps exploring still has to hand the executor a
        // plan, so make one final request with no tools available.
        if cancel.load(Ordering::SeqCst) {
            return None;
        }
        let no_tools: &[ToolDefinition] = &[];
        let completion = provider
            .stream_chat(
                &planner_messages,
                &route,
                no_tools,
                cancel.as_ref(),
                |_| {},
                |_| {},
            )
            .await
            .ok()?;
        planned_note(&completion.text)
    }

    /// Execute one planner tool call, or explain why it was refused. The
    /// planner only gets read-only tools, and Plan mode plus the session's
    /// explicit rules are the final gate.
    pub(super) async fn run_planning_call(
        &self,
        config: &Config,
        session: &Session,
        call: &ToolCall,
        cancel: &Arc<crate::cancel::Cancel>,
    ) -> String {
        let args: Value = match serde_json::from_str(&call.function.arguments) {
            Ok(args) => args,
            Err(err) => return format!("invalid JSON arguments: {err}"),
        };
        let rules = self.session_rules(session).await;
        let decision = permission_decide(
            &call.function.name,
            &args,
            &session.cwd,
            config,
            SessionMode::Plan,
            &rules,
            false,
        );
        if decision.action != PermissionAction::Allow || decision.force_ask {
            return format!(
                "The read-only planning pass did not run this call: {}. Use read-only commands \
                 instead.",
                decision.reason
            );
        }
        let outcome = tools::execute_in(
            &call.function.name,
            &args,
            &session.cwd,
            config,
            Some(cancel.as_ref()),
            session.worktree.as_deref(),
            false,
        )
        .await;
        outcome.output
    }

    async fn run_turn_inner(
        self: &Arc<Self>,
        session_id: &str,
        turn_id: &str,
        cancel: &Arc<crate::cancel::Cancel>,
        allowed_tools: &[ToolDefinition],
        static_context: Option<Arc<StaticContext>>,
    ) -> Result<TurnOutcome> {
        let session = self.require_session(session_id)?;
        let config = self.config.load_full();
        let mode = self.session_mode(&session);
        let model = self.model_for_session(&session);
        let turn_started = Instant::now();
        // A sub-agent reuses the parent turn's snapshot. The parent itself
        // keeps this snapshot for every round, so parent and child agree on
        // instructions and the workspace summary; file tools still read live
        // bytes. Reloading it per child would repeat the same repo walk and
        // git call during fan-out.
        let static_context = match static_context {
            Some(context) => context,
            None if mode.is_chat() => Arc::new(StaticContext::empty(&config)),
            None => {
                // Capture the parts that must stay byte-identical for every
                // round of this turn. Reloading memory or the top-level
                // workspace listing after a tool changed them would rewrite
                // the provider's cached system prefix.
                let workspace = self
                    .session_workspace_summary(session_id, &config, &session.cwd)
                    .await;
                let memory = self.memory.read(&session.cwd).await;
                let project_root = self.project_root_for(&session);
                Arc::new(
                    StaticContext::load_in_project(&config, &session.cwd, project_root.as_deref())
                        .await
                        .with_workspace(workspace)
                        .with_memory(memory),
                )
            }
        };
        let mut events = self.store.events_async(session_id).await?;
        let mut last_seq = events.last().map(|event| event.seq).unwrap_or(0);
        let ledger = self
            .build_ledger_from_events(session_id, allowed_tools, &events, &static_context)
            .await?;
        let (mut ledger, _) =
            if config.context.auto_compact && session.origin != SessionOrigin::Agent {
                self.auto_compact_if_needed(
                    session_id,
                    turn_id,
                    ledger,
                    false,
                    false,
                    allowed_tools,
                    &mut events,
                    &mut last_seq,
                    &static_context,
                )
                .await
            } else {
                (ledger, false)
            };
        let mut messages = ledger.messages();
        // One planning decision per turn, before the executor's first request.
        // The pass only runs for prompts that clear the local complexity bar
        // and only when `/model-plan` (or the `plan` role) names a different
        // model, so simple turns pay nothing.
        let planning_note = if events
            .iter()
            .rev()
            .find(|event| event.kind == EventKind::UserMessage)
            .and_then(|event| {
                serde_json::from_value::<UserMessagePayload>(event.payload.clone()).ok()
            })
            .map(|payload| payload.text)
            .is_some_and(|text| !session.is_coordinator() && needs_planning_pass(mode, &text))
        {
            match self.planning_model(&session, &model) {
                Some(planner) => {
                    let note = self.plan_turn(&session, &planner, &messages, cancel).await;
                    if let Some(note) = &note {
                        self.emit_value(
                            "turn.planned",
                            json!({
                                "session_id": session_id,
                                "model": planner,
                                "chars": note.len(),
                            }),
                        );
                    }
                    note
                }
                None => None,
            }
        } else {
            None
        };
        append_planning_note(&mut messages, planning_note.as_deref());
        self.emit_context(session_id, &ledger);
        // The head prompt only changes with the config, model or session
        // identity during a turn. Rebuilding it every round only reallocates
        // the same bytes; reuse it and refresh after a mid-turn config reload.
        let mut prompt_rev = self.config_rev.load(Ordering::Relaxed);
        let mut stable_prompt = self
            .stable_prompt_for(&config, &model, &session, mode)
            .await;
        // Deferred tools discovered by `tool_search` join this list for the
        // rest of the turn, so later rounds see their schemas.
        let mut tools = allowed_tools.to_vec();
        // Serializing every schema is the expensive part of the per-round
        // estimate. `tools` only grows when `tool_search` adds a schema (or a
        // sub-agent remaps one), so recompute then instead of every round.
        let mut tool_schema_tokens = estimate_tool_schema_tokens(&tools);
        let mut tool_schema_count = tools.len();
        let route = config.route(&model);
        // Learned from this route's real traffic; probes by growing only when
        // an actual task needs more context.
        let limit_key = crate::context_limits::key(&route.endpoint, &route.model);
        let (max_retries, retry_base, retry_max) = (
            config.provider_runtime.retry_attempts,
            Duration::from_millis(config.provider_runtime.retry_base_ms.max(1)),
            Duration::from_secs(config.provider_runtime.retry_max_secs.max(1)),
        );
        // After the normal attempt budget, transient and rate-limited errors
        // keep retrying inside this window so a short upstream outage recovers
        // without the user resubmitting the prompt.
        let retry_window = Duration::from_secs(config.provider_runtime.retry_window_secs);
        // Bound expensive summaries and context-window recoveries so a broken
        // provider/model pair cannot loop forever inside one user turn. The
        // summary cap is generous on purpose: hitting it used to leave a long
        // task with only the pressure note, which reads as "the window is full,
        // wrap up". Compacting and continuing is the better trade.
        let mut auto_compactions = 0u32;
        let mut context_recoveries = 0u32;
        // Only sessions that can edit get the action contract. Plan turns keep
        // the proposal workflow; a sub-agent that was given `apply_patch` gets
        // the same contract as its parent.
        let can_edit = self.session_mode(&session).can_write()
            && allowed_tools
                .iter()
                .any(|tool| tool.function.name == "apply_patch");
        // Read-only pressure. It never stops the turn: the model finishes when
        // it returns no tool calls, and the user can cancel at any time.
        let mut inspections = InspectionGuard::default();
        // Refuse shell reads whose line range an earlier read in this turn
        // already covered, until a write changes the file. Read-only sessions
        // keep the ledger disabled: they cannot act on the hint anyway.
        let read_ledger = Arc::new(Mutex::new(ReadLedger::new(can_edit)));
        // Notices for the next request. Each is pushed once for the condition
        // it reports and drained before that request, so they do not pile up.
        let mut notices: Vec<String> = Vec::new();
        // A session that never asks has to be told so in words as well as in
        // the tool list: the model may remember the schema from an earlier
        // session, and it needs the fallback policy (pick, state, verify).
        // Pushed once here, drained before the first request.
        if let Some(notice) = session.interrupt.self_directed_notice() {
            notices.push(notice.to_string());
        }
        // A coordinator starts each turn knowing the board, so it does not have
        // to ask. Transient: the next round replaces it instead of growing the
        // history, and it never enters the cached system prefix.
        if let Some(notice) = self.coordinator_turn_notice(&session).await {
            notices.push(notice);
        }
        // Cumulative provider tokens for this turn, used in failure
        // diagnostics.
        let mut turn_tokens = 0u64;
        // A cold prefix cache is worth one log line per turn, not one per
        // round. Silent regressions here are expensive: a compaction or prompt
        // rewrite can drop reuse from ~99% to near zero.
        let mut cache_cold_reported = false;
        let mut tool_calls_run = 0usize;
        // A `turn.stop` hook may block completion; cap how many times it can
        // do so to keep a misbehaving plugin from pinning the turn open.
        let mut stop_blocks = 0u32;
        // Text already written by an answer the provider cut at the output
        // limit. It is fed back as the model's own message so it continues
        // instead of regenerating, and prepended to the message that is
        // finally stored.
        let mut truncated_answer = String::new();
        let mut answer_continuations = 0u32;
        let mut empty_answer_continuations = 0u32;
        // Whether the cut response spent output tokens on reasoning. Such a
        // model re-derives the whole plan every continuation round, and the
        // fresh budget is gone before the visible answer grows. The next
        // request lowers its effort so it transcribes instead of re-thinking.
        let mut cut_answer_reasoned = false;
        // Worktree state at turn start. `git stash create` writes a dangling
        // commit without touching the index or working tree, so the diff at
        // the end describes this turn rather than every local edit.
        let turn_baseline = if config.tools.turn_diff && session.origin != SessionOrigin::Agent {
            capture_turn_baseline(&session.cwd).await
        } else {
            None
        };

        for round in 0usize.. {
            if cancel.load(Ordering::SeqCst) {
                self.finish_cancelled(session_id, turn_id, "", "", &model)?;
                return Ok(TurnOutcome::Cancelled);
            }

            // Refresh the ledger after every tool batch. Appending entries for
            // the new events avoids re-decoding the whole history on each
            // round; the fixed sectors, budget trimming and todo/memory
            // updates are still refreshed, and auto-compaction can run
            // mid-turn instead of only before the first request.
            if round > 0 {
                // A prompt submitted while this turn runs joins the turn: it
                // is recorded as user input here, so the refreshed ledger
                // carries it into the next request instead of making the user
                // wait for the turn to end.
                self.drain_steered_prompts(session_id, turn_id).await?;
                let before = events.len();
                self.refresh_turn_events(session_id, &mut events, &mut last_seq)
                    .await?;
                if self.config_rev.load(Ordering::Relaxed) != prompt_rev {
                    let current = self.config.load_full();
                    stable_prompt = self
                        .stable_prompt_for(&current, &model, &session, mode)
                        .await;
                    prompt_rev = self.config_rev.load(Ordering::Relaxed);
                }
                let extended = self
                    .extend_ledger(
                        session_id,
                        &tools,
                        &events,
                        &events[before..],
                        &static_context,
                        &stable_prompt,
                        &mut ledger,
                    )
                    .await?;
                if !extended {
                    ledger = self
                        .build_ledger_from_events(session_id, &tools, &events, &static_context)
                        .await?;
                }
                let auto_compact = self.config.load().context.auto_compact
                    && session.origin != SessionOrigin::Agent;
                let (refreshed, compacted) =
                    if auto_compact && auto_compactions < MAX_AUTO_COMPACTIONS_PER_TURN {
                        self.auto_compact_if_needed(
                            session_id,
                            turn_id,
                            ledger,
                            false,
                            false,
                            &tools,
                            &mut events,
                            &mut last_seq,
                            &static_context,
                        )
                        .await
                    } else {
                        (ledger, false)
                    };
                ledger = refreshed;
                if compacted {
                    auto_compactions += 1;
                }
                messages = ledger.messages();
                append_planning_note(&mut messages, planning_note.as_deref());
                self.emit_context(session_id, &ledger);
            }

            // The model stops by returning an answer without tool calls, and
            // the user can interrupt at any time. There is no fixed round cap
            // and no inspection budget that ends the turn. A pressure notice is
            // emitted once per escalation, so it does not pile up every round.
            // A cut answer is continued, not regenerated: hand the partial text
            // back as the model's own message so it resumes at that exact
            // point; the instruction below tells it not to repeat.
            if !truncated_answer.trim().is_empty() {
                let mut message = ChatMessage::assistant(truncated_answer.clone());
                message.transient = true;
                messages.push(message);
            }
            for notice in notices.drain(..) {
                // Notices are transient: they are re-created every round and
                // must not enter the head system message. Providers such as
                // Anthropic hoist system messages to the top, which would
                // rewrite the cached prefix whenever a notice appears.
                let mut message = ChatMessage::user(notice);
                message.transient = true;
                messages.push(message);
            }
            if session.origin == SessionOrigin::Agent {
                let schemas = tools::turn_definitions_for(
                    self.session_mode(&session) != SessionMode::Full,
                    session.interrupt.allows_questions(),
                );
                for tool in &mut tools {
                    if let Some(schema) = schemas
                        .iter()
                        .find(|schema| schema.function.name == tool.function.name)
                    {
                        *tool = schema.clone();
                    }
                }
                tool_schema_tokens = estimate_tool_schema_tokens(&tools);
                tool_schema_count = tools.len();
            }
            // Keep the tool list stable: changing it mid-conversation breaks
            // the cached prompt prefix (Codex avoids this).
            if tools.len() != tool_schema_count {
                tool_schema_tokens = estimate_tool_schema_tokens(&tools);
                tool_schema_count = tools.len();
            }
            let request_tools = tools.as_slice();

            let provider = self.provider.load_full();
            // A continuation only has to transcribe the rest of an answer the
            // model already planned. When the cut response spent output tokens
            // on reasoning, keeping the default effort spends the next budget
            // the same way and the answer crawls or stalls at the cap. Lower it
            // for continuation rounds when the route runs on its default effort;
            // a level the user picked explicitly is respected.
            let uses_default_effort = route.reasoning_effort.is_none()
                || (route.reasoning_effort.as_deref() == Some("medium")
                    && route.kind != eix_core::ProviderKind::OpenAi);
            let continued_route;
            let request_route = if cut_answer_reasoned && uses_default_effort {
                continued_route = {
                    let mut lowered = route.clone();
                    // A cut round that produced no visible text already spent
                    // a whole budget planning. Ask OpenAI-compatible servers
                    // to turn reasoning off for the rescue round so the next
                    // budget goes to the answer; other protocols keep the
                    // milder `low` step.
                    lowered.reasoning_effort = Some(
                        if empty_answer_continuations > 0
                            && route.kind == eix_core::ProviderKind::OpenAi
                        {
                            "none".to_string()
                        } else {
                            "low".to_string()
                        },
                    );
                    lowered
                };
                &continued_route
            } else {
                &route
            };
            // The flag describes the response that asked for *this* request.
            // A later tool round must not inherit the lowered effort.
            cut_answer_reasoned = false;
            let mut attempt = 0u32;
            // Every failure class draws on its own budget, so a flaky network
            // cannot spend the retries that a rate limit or a depleted quota
            // needs a minute later. `RetryClass::budget` owns the per-class
            // policy: how many attempts, how fast, and whether a long outage is
            // worth outlasting.
            let mut retries = [0u32; RetryClass::COUNT];
            let mut recover_until: [Option<Instant>; RetryClass::COUNT] = [None; RetryClass::COUNT];
            // Prefetched read-only results for the attempt that succeeds. A
            // retried attempt throws its own map away, so stale results never
            // reach the batch.
            let batch_prefetched: PrefetchBatch;
            let completion = loop {
                let bus = self.bus.clone();
                let sid = session_id.to_string();
                let tid = turn_id.to_string();
                let mut streamed = String::new();
                let mut streamed_reasoning = String::new();
                let mut batcher = DeltaBatcher::new(&bus, &sid, &tid);
                let estimated_prompt =
                    estimate_messages_tokens_with_images(&messages, config.context.image_tokens)
                        + tool_schema_tokens;
                // Only a leading run of single-path read-only calls is
                // prefetched. A write, interactive call or malformed argument
                // ends the prefix, because later reads may depend on it.
                let mut prefetched = PrefetchBatch::default();
                let mut allow_prefetch = true;
                let prefetch_daemon = Arc::clone(self);
                let prefetch_session = session.clone();
                let prefetch_cancel = Arc::clone(cancel);
                let outcome = provider
                    .stream_chat(
                        &messages,
                        request_route,
                        request_tools,
                        cancel.as_ref(),
                        |delta| {
                            match delta {
                                crate::provider::StreamDelta::Content(text) => {
                                    streamed.push_str(text)
                                }
                                crate::provider::StreamDelta::Reasoning(text) => {
                                    streamed_reasoning.push_str(text);
                                }
                            }
                            batcher.push(delta);
                        },
                        |call| {
                            if !allow_prefetch {
                                return;
                            }
                            // Malformed arguments end the prefix, and later
                            // calls may depend on an earlier one, so nothing
                            // after a barrier may start early.
                            if serde_json::from_str::<Value>(&call.function.arguments).is_err() {
                                allow_prefetch = false;
                                return;
                            }
                            if !prefetch_safe(&call.function.name) {
                                allow_prefetch = false;
                                return;
                            }
                            let daemon = Arc::clone(&prefetch_daemon);
                            let session_id = prefetch_session.id.clone();
                            // The prefetched command must observe a cancelled
                            // turn, just like the normal read-only path.
                            let cancel = Arc::clone(&prefetch_cancel);
                            prefetched.insert(
                                call.id.clone(),
                                tokio::spawn(async move {
                                    daemon.prefetch_tool(&session_id, call, cancel).await
                                }),
                            );
                        },
                    )
                    .await;
                batcher.flush();

                if cancel.load(Ordering::SeqCst) {
                    self.finish_cancelled(
                        session_id,
                        turn_id,
                        &streamed,
                        &streamed_reasoning,
                        &model,
                    )?;
                    return Ok(TurnOutcome::Cancelled);
                }

                if let Ok(completion) = &outcome {
                    self.observe_prompt_usage(&model, estimated_prompt, completion.usage.as_ref());
                    // Grow from the prompt that actually fit the window, not
                    // from the untrimmed backlog: trimming can leave a huge
                    // amount of history out of one request, and using that
                    // backlog as the target once jumped a 4.19M budget past a
                    // 1.05M model window.
                    let sent = completion
                        .usage
                        .as_ref()
                        .map(|usage| usage.prompt_tokens)
                        .filter(|tokens| *tokens > 0)
                        .unwrap_or(ledger.total_tokens() as u64);
                    if let Some(budget) = self.context_limits.observe_success(
                        &limit_key,
                        sent,
                        ledger.budget_tokens(),
                    ) {
                        crate::log_info!(
                            "eixd: turn {turn_id} context budget raised to {budget} tokens after a {sent}-token request"
                        );
                    }
                }

                let (reason, delay, kind, recovering, total_attempts) = match outcome {
                    Ok(completion)
                        if completion.tool_calls.is_empty()
                            && completion.text.trim().is_empty()
                            && completion.reasoning.trim().is_empty()
                            && completion.images.is_empty()
                            && retries[RetryClass::Transient.index()]
                                < RetryClass::Transient
                                    .budget(max_retries, retry_base, retry_max, retry_window)
                                    .attempts =>
                    {
                        let budget = RetryClass::Transient.budget(
                            max_retries,
                            retry_base,
                            retry_max,
                            retry_window,
                        );
                        retries[RetryClass::Transient.index()] += 1;
                        (
                            "model returned an empty response".to_string(),
                            retry_delay_for_class(
                                budget.base,
                                budget.max,
                                retries[RetryClass::Transient.index()],
                                None,
                                RetryClass::Transient,
                            ),
                            "empty_response",
                            false,
                            budget.attempts.saturating_add(1),
                        )
                    }
                    Ok(completion) => {
                        batch_prefetched = prefetched;
                        break completion;
                    }
                    Err(ProviderError::Cancelled) => {
                        self.finish_cancelled(
                            session_id,
                            turn_id,
                            &streamed,
                            &streamed_reasoning,
                            &model,
                        )?;
                        return Ok(TurnOutcome::Cancelled);
                    }
                    Err(err)
                        if err.retry_class() == RetryClass::ContextLength
                            && context_recoveries < 2 =>
                    {
                        context_recoveries += 1;
                        let reserve = Self::context_reserve(&config, route.max_output_tokens);
                        if let Some(budget) = self.context_limits.observe_failure(
                            &limit_key,
                            estimated_prompt as u64,
                            err.context_limit_hint(),
                            reserve,
                        ) {
                            crate::log_error!(
                                "eixd: turn {turn_id} context-length error; learned budget {budget} tokens"
                            );
                        }
                        self.refresh_turn_events(session_id, &mut events, &mut last_seq)
                            .await?;
                        let ledger = self
                            .build_ledger_from_events(
                                session_id,
                                allowed_tools,
                                &events,
                                &static_context,
                            )
                            .await?;
                        // Recovery is deliberately aggressive: keep only the
                        // newest turn so the request can be retried.
                        let (ledger, compacted) = self
                            .auto_compact_if_needed(
                                session_id,
                                turn_id,
                                ledger,
                                true,
                                true,
                                allowed_tools,
                                &mut events,
                                &mut last_seq,
                                &static_context,
                            )
                            .await;
                        messages = ledger.messages();
                        append_planning_note(&mut messages, planning_note.as_deref());
                        self.emit_context(session_id, &ledger);
                        if !streamed.is_empty() || !streamed_reasoning.is_empty() {
                            self.emit_value(
                                "message.reset",
                                json!({
                                    "session_id": session_id,
                                    "turn_id": turn_id,
                                }),
                            );
                        }
                        // Even when no summary was produced, the rebuilt
                        // ledger is already trimmed to the learned budget. A
                        // context-length error must never end the turn before
                        // that trimmed request gets one retry.
                        crate::log_warn!(
                            "eixd: turn {turn_id} context window exceeded; {} and retrying",
                            if compacted { "compacted" } else { "trimmed" }
                        );
                        continue;
                    }
                    Err(err) => {
                        let class = err.retry_class();
                        let budget = class.budget(max_retries, retry_base, retry_max, retry_window);
                        let slot = class.index();
                        let now = Instant::now();
                        // Past its own attempt budget a class may still draw on
                        // the turn-wide recovery window, but only if waiting can
                        // plausibly help (`RetryClass::recovers`): an empty
                        // quota or a rejected key would only burn wall clock.
                        let recovery = class.recovers()
                            && budget.window > Duration::ZERO
                            && attempt.saturating_add(1) < RECOVERY_MAX_ATTEMPTS
                            && recover_until[slot].is_none_or(|deadline| now < deadline);
                        let normal_budget = retries[slot] < budget.attempts;
                        let retry = normal_budget || recovery;
                        if !retry {
                            if attempt > 0 {
                                return Err(anyhow::anyhow!(
                                    "{err} (after {} attempts)",
                                    attempt + 1
                                ));
                            }
                            return Err(anyhow::anyhow!("{err}"));
                        }
                        if normal_budget {
                            retries[slot] += 1;
                        } else {
                            recover_until[slot].get_or_insert(now + budget.window);
                        }
                        let delay = retry_delay_for_class(
                            budget.base,
                            budget.max,
                            attempt + 1,
                            err.retry_after(),
                            class,
                        );
                        (
                            err.to_string(),
                            delay,
                            class.label(),
                            !normal_budget,
                            budget.attempts.saturating_add(1),
                        )
                    }
                };

                attempt += 1;
                if !streamed.is_empty() || !streamed_reasoning.is_empty() {
                    // Deltas from the failed attempt are already in the TUI;
                    // clear them before the new attempt streams its own text.
                    self.emit_value(
                        "message.reset",
                        json!({
                            "session_id": session_id,
                            "turn_id": turn_id,
                        }),
                    );
                }
                let reason = eix_core::truncate_ellipsis(&redact(&reason), 240);
                if recovering {
                    crate::log_warn!(
                        "eixd: turn {turn_id} retry {attempt} (recovering, {kind}) in {}ms: {reason}",
                        delay.as_millis()
                    );
                } else {
                    crate::log_warn!(
                        "eixd: turn {turn_id} retry {attempt}/{max_retries} ({kind}) in {}ms: {reason}",
                        delay.as_millis()
                    );
                }
                self.emit_value(
                    "turn.retrying",
                    json!({
                        "session_id": session_id,
                        "turn_id": turn_id,
                        "attempt": attempt + 1,
                        // 0 tells the UI this is the extended recovery phase;
                        // there is no useful fixed denominator to display.
                        "max_attempts": if recovering {
                            0
                        } else {
                            total_attempts
                        },
                        "delay_ms": delay.as_millis() as u64,
                        "kind": kind,
                        "reason": reason,
                    }),
                );
                if sleep_cancellable(delay, cancel).await {
                    self.finish_cancelled(session_id, turn_id, "", "", &model)?;
                    return Ok(TurnOutcome::Cancelled);
                }
            };

            let mut completion = completion;
            let mut batch_prefetched = batch_prefetched;
            // A length-truncated response may end in a syntactically partial tool
            // call. Drop only the calls whose arguments do not parse: complete
            // calls are safe to execute, and discarding the whole batch turns
            // one truncated step into a lost edit.
            if completion.finish_reason.as_deref() == Some("length")
                && !completion.tool_calls.is_empty()
            {
                let before = completion.tool_calls.len();
                completion
                    .tool_calls
                    .retain(|call| serde_json::from_str::<Value>(&call.function.arguments).is_ok());
                let dropped = before - completion.tool_calls.len();
                if dropped > 0 {
                    notices.push(format!(
                        "The previous response hit the output token limit and {dropped} incomplete \
                         tool call(s) were discarded; the complete calls were kept. Continue with \
                         a smaller step."
                    ));
                } else {
                    notices.push(
                        "The previous response hit the output token limit. Continue with a \
                         smaller step."
                            .to_string(),
                    );
                }
                if completion.tool_calls.is_empty() && completion.text.trim().is_empty() {
                    completion.text = "The previous response was truncated by the output token \
                                        limit before any complete tool call. Continue with a \
                                        smaller step."
                        .to_string();
                }
            }

            if let Some(usage) = completion.usage.as_ref() {
                turn_tokens += usage
                    .total_tokens
                    .max(usage.prompt_tokens.saturating_add(usage.completion_tokens));
                // Later rounds reuse a prefix that was just written, so a low
                // hit rate there means the head or the tool list changed
                // between requests. Report it once: the number is actionable,
                // repeated lines are not.
                let cold = usage.prompt_tokens >= 20_000
                    && usage.cache_read_tokens * 2 < usage.prompt_tokens;
                if cold && round > 0 && !cache_cold_reported {
                    cache_cold_reported = true;
                    let rate = usage.cache_read_tokens as f64 / usage.prompt_tokens as f64 * 100.0;
                    crate::log_info!(
                        "eixd: prefix cache hit rate is {rate:.1}% on a {} token prompt \
                         (session {session_id}, round {round}); the cached prefix changed — \
                         check mode/permission changes, the tool list, or a compaction",
                        usage.prompt_tokens
                    );
                }
            }

            if completion.tool_calls.is_empty() {
                // A provider that stops at the output token limit leaves text
                // that is not a smaller answer: it can end mid-sentence or
                // inside an unclosed math/TikZ block, and the transcript then
                // paints a broken turn as if it were complete. Continue the
                // answer (do not regenerate it): the partial text is fed back
                // as the model's own message and the stream keeps appending, so
                // a long figure closes across rounds. After the cap, mark the
                // cut instead of passing the fragment off as done.
                if completion.finish_reason.as_deref() == Some("length") {
                    let had_text = !completion.text.trim().is_empty();
                    truncated_answer.push_str(&completion.text);
                    // A reasoning model can burn the whole fresh budget without
                    // emitting a character. Remember it so the next request
                    // lowers its effort, and stop if even that makes no progress.
                    cut_answer_reasoned = completion
                        .usage
                        .as_ref()
                        .is_some_and(|usage| usage.reasoning_tokens > 0);
                    if had_text {
                        empty_answer_continuations = 0;
                    } else {
                        empty_answer_continuations += 1;
                    }
                    if answer_continuations < MAX_ANSWER_CONTINUATIONS
                        && empty_answer_continuations < MAX_EMPTY_ANSWER_CONTINUATIONS
                    {
                        answer_continuations += 1;
                        notices.push(if had_text {
                            "Your previous reply was cut off by the output token limit. Continue \
                             from the exact point where it stopped: do not repeat or re-introduce \
                             what you already wrote, do not re-derive the plan, and keep any figure \
                             short enough to close."
                                .to_string()
                        } else {
                            "Your previous attempts hit the output token limit before producing \
                             an answer. Stop reasoning and write the final answer now: no further \
                             analysis, no plan, lead with the result, and keep any figure short \
                             enough to close."
                                .to_string()
                        });
                        continue;
                    }
                    // The fragment is already in `truncated_answer`; replace the
                    // current round's text with the marker so the prepend below
                    // does not duplicate it.
                    completion.text.clear();
                    completion.text.push_str(
                        "\n\n…[reply truncated at the output token limit; ask again for the rest]",
                    );
                }
                if !truncated_answer.is_empty() {
                    completion.text = format!("{truncated_answer}{}", completion.text);
                    truncated_answer.clear();
                }
                if completion.text.trim().is_empty()
                    && completion.reasoning.trim().is_empty()
                    && completion.images.is_empty()
                {
                    return Err(anyhow::anyhow!(
                        "model returned an empty response after {} attempt(s) (finish_reason: {:?})",
                        attempt + 1,
                        completion.finish_reason
                    ));
                }
                let final_text = completion.text.clone();
                let final_images = std::mem::take(&mut completion.images);
                let event = self
                    .store
                    .append_event_async(
                        session_id,
                        EventKind::AssistantMessage,
                        payload(&eix_core::AssistantMessagePayload {
                            text: completion.text,
                            model: completion.model,
                            reasoning: (!completion.reasoning.is_empty())
                                .then_some(completion.reasoning),
                            reasoning_signature: completion.reasoning_signature,
                            cancelled: false,
                            usage: completion.usage.clone(),
                            images: final_images,
                            tool_calls: Vec::new(),
                        }),
                    )
                    .await?;
                self.emit_event(&event);
                // A stop hook can hand the turn back with a reason; the model
                // then gets another round instead of finishing prematurely.
                if stop_blocks < 2 && session.origin != SessionOrigin::Agent {
                    if let Some(reason) = self
                        .plugins
                        .run_turn_stop(session_id, turn_id, &final_text, &session.cwd)
                        .await
                    {
                        stop_blocks += 1;
                        notices.push(format!(
                            "A turn.stop hook blocked this turn: {reason}\nAddress this before \
                             finishing; if it cannot be resolved, explain what is still missing."
                        ));
                        continue;
                    }
                }
                // A prompt that arrived while the final response streamed
                // belongs to this turn. Record it and answer it now rather
                // than ending the turn with the question unanswered.
                if session.origin != SessionOrigin::Agent
                    && self.drain_steered_prompts(session_id, turn_id).await? > 0
                {
                    continue;
                }
                self.transition(session_id, SessionStatus::Idle)?;
                let duration_ms = turn_started.elapsed().as_millis() as u64;
                let cost = completion.usage.as_ref().and_then(|usage| {
                    route.cost_with_cache(
                        usage.prompt_tokens,
                        usage.completion_tokens,
                        usage.cache_read_tokens,
                    )
                });
                if let Some(baseline) = turn_baseline.as_deref() {
                    self.emit_turn_diff(session_id, turn_id, &session.cwd, baseline)
                        .await;
                }
                self.emit_value(
                    "turn.metrics",
                    json!({
                        "session_id": session_id,
                        "turn_id": turn_id,
                        "rounds": round + 1,
                        "tool_calls": tool_calls_run,
                        "tokens": turn_tokens,
                        "auto_compactions": auto_compactions,
                        "context_recoveries": context_recoveries,
                        "context_tokens": ledger.total_tokens(),
                        "context_budget": ledger.budget_tokens(),
                        "duration_ms": duration_ms,
                    }),
                );
                self.emit_turn_completed(json!({
                    "session_id": session_id,
                    "turn_id": turn_id,
                    "cancelled": false,
                    "error": Value::Null,
                    "usage": completion.usage,
                    "cost": cost,
                    "duration_ms": duration_ms,
                    "rounds": round + 1,
                }));
                self.account_goal_turn(&session, turn_tokens, duration_ms, tool_calls_run)
                    .await;
                return Ok(TurnOutcome::Completed(final_text));
            }

            // The assistant asked for tools; record the message so the context
            // stays honest, then run each call and feed the results back.
            // Checked before anything is recorded, so an aborted turn leaves no
            // assistant message whose tool calls never got results.
            //
            // Pressure the model when it keeps inspecting without editing. The
            // tool list stays stable and the turn keeps running: only the model
            // (by returning no tool calls) or the user (by cancelling) can end
            // it.
            if can_edit {
                if let Some(notice) = inspections.observe(&completion.tool_calls, &session.cwd) {
                    notices.push(notice);
                }
            }
            if !truncated_answer.is_empty() {
                completion.text = format!("{truncated_answer}{}", completion.text);
                truncated_answer.clear();
            }
            let assistant_images = std::mem::take(&mut completion.images);
            let event = self
                .store
                .append_event_async(
                    session_id,
                    EventKind::AssistantMessage,
                    payload(&eix_core::AssistantMessagePayload {
                        text: completion.text.clone(),
                        model: completion.model.clone(),
                        reasoning: (!completion.reasoning.is_empty())
                            .then_some(completion.reasoning.clone()),
                        reasoning_signature: completion.reasoning_signature.clone(),
                        cancelled: false,
                        usage: completion.usage.clone(),
                        images: assistant_images,
                        tool_calls: completion.tool_calls.clone(),
                    }),
                )
                .await?;
            self.emit_event(&event);
            messages.push(ChatMessage::assistant_with_reasoning(
                completion.text,
                Some(completion.tool_calls.clone()),
                (!completion.reasoning.is_empty()).then_some(completion.reasoning.clone()),
                completion.reasoning_signature.clone(),
            ));

            // Only `get_context_remaining` reads this, and most batches never
            // call it. Scanning the whole prompt and re-serializing every tool
            // schema on each round was pure waste; the handler now computes the
            // used tokens itself from the messages it already has.
            let context_budget = ledger.budget_tokens();
            self.run_tool_batch(
                session_id,
                turn_id,
                &completion.tool_calls,
                &static_context,
                &mut messages,
                &mut tools,
                cancel,
                &mut batch_prefetched,
                context_budget,
                &read_ledger,
            )
            .await?;
            tool_calls_run += completion.tool_calls.len();
            if cancel.load(Ordering::SeqCst) {
                self.finish_cancelled(session_id, turn_id, "", "", &model)?;
                return Ok(TurnOutcome::Cancelled);
            }
        }
        unreachable!("turn rounds are unbounded")
    }

    /// Emit the tracked-file diff produced since `baseline` (a commit or the
    /// tree created by `git stash create` at turn start). Untracked files are
    /// not included; the model is told to `git add -N` when it needs them.
    pub(super) async fn emit_turn_diff(
        &self,
        session_id: &str,
        turn_id: &str,
        cwd: &Path,
        baseline: &str,
    ) {
        let Some((mut diff, files)) = turn_diff(cwd, baseline).await else {
            return;
        };
        let truncated = diff.len() > MAX_DIFF_BYTES;
        if truncated {
            diff.truncate(MAX_DIFF_BYTES);
            // Keep the cut on a line boundary so the unified diff stays
            // parseable by the viewer.
            if let Some(cut) = diff.rfind('\n') {
                diff.truncate(cut + 1);
            }
        }
        self.emit_value(
            "turn.diff",
            json!({
                "session_id": session_id,
                "turn_id": turn_id,
                "diff": diff,
                "files": files,
                "truncated": truncated,
            }),
        );
    }

    /// Run one assistant tool batch in two kinds of concurrent segments:
    ///
    /// - consecutive read-only calls (including proven read-only commands)
    /// - consecutive direct writes whose target files do
    ///   not overlap
    ///
    /// Reads, non-read-only commands, approval-gated calls, interactive calls,
    /// overlapping writes, and `patch` act as segment barriers, so call order
    /// is preserved and a read after a write always sees the new bytes. Results
    /// are appended in call order even when the calls finish out of order.
    ///
    /// Every `spawn_agent` also runs concurrently and its result is appended
    /// in call order. Children may write, but they start as soon as the last
    /// mutating call has finished and overlap with any trailing reads; the
    /// per-workspace write lock keeps their writes from interleaving with each
    /// other. Approval-gated calls and calls the risk analyzer cannot prove
    /// read-only remain barriers, so a child never observes a half-applied
    /// change made by this session's own batch.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn run_tool_batch(
        self: &Arc<Self>,
        session_id: &str,
        turn_id: &str,
        calls: &[ToolCall],
        static_context: &Arc<StaticContext>,
        messages: &mut Vec<ChatMessage>,
        tools: &mut Vec<ToolDefinition>,
        cancel: &Arc<crate::cancel::Cancel>,
        prefetched: &mut PrefetchBatch,
        context_budget: usize,
        read_ledger: &Arc<Mutex<ReadLedger>>,
    ) -> Result<()> {
        let session = self.require_session(session_id)?;
        let agent_calls: Vec<ToolCall> = calls
            .iter()
            .filter(|call| call.function.name == "spawn_agent")
            .cloned()
            .collect();
        let agent_start_after = if agent_calls.is_empty() {
            None
        } else {
            last_agent_barrier(calls, &session.cwd)
        };
        let mut agents_started = agent_calls.is_empty();
        let mut agents = Vec::new();
        // With no mutating call in the batch, every read can overlap the child.
        if !agents_started && agent_start_after.is_none() {
            agents = self.start_batch_agents(
                session_id,
                turn_id,
                agent_calls.clone(),
                Arc::clone(static_context),
                Arc::clone(cancel),
            );
            agents_started = true;
        }

        let mut index = 0;
        let mut tool_error = None;
        // Permission rules changed by a mid-batch approval apply to the next
        // batch; one snapshot keeps the segment decisions consistent and saves
        // a lock and clone per call.
        let session_rules = self.session_rules(&session).await;
        while index < calls.len() && tool_error.is_none() {
            if cancel.load(Ordering::SeqCst) {
                break;
            }
            // The loop has advanced past the last mutating call, so trailing
            // reads may now run alongside the child.
            if !agents_started && agent_start_after.is_some_and(|barrier| index > barrier) {
                agents = self.start_batch_agents(
                    session_id,
                    turn_id,
                    agent_calls.clone(),
                    Arc::clone(static_context),
                    Arc::clone(cancel),
                );
                agents_started = true;
            }
            let call = &calls[index];
            if call.function.name == "spawn_agent" {
                index += 1;
                continue;
            }
            // A write makes earlier reads stale, so the next read of the same
            // range must run again.
            if call_produces_change(call, &session.cwd) {
                read_ledger.lock().await.reset();
            }

            let Some(kind) = self
                .parallel_call_kind(&session, call, &session_rules)
                .await
            else {
                let prefetched = prefetched.take(&call.id);
                if let Err(err) = self
                    .run_tool_call(
                        session_id,
                        turn_id,
                        call,
                        messages,
                        tools,
                        cancel.as_ref(),
                        prefetched,
                        context_budget,
                        read_ledger,
                    )
                    .await
                {
                    tool_error = Some(err);
                }
                index += 1;
                continue;
            };

            match kind {
                ParallelCall::Read(decision) => {
                    // Grow the read segment until the next write, non-read-only
                    // command, interactive call, agent, or call needing
                    // approval. A read after a write therefore never joins the
                    // earlier read segment.
                    let first_prefetched = prefetched.take(&call.id);
                    let mut segment = vec![(call.clone(), decision, first_prefetched)];
                    index += 1;
                    while index < calls.len() {
                        let next = &calls[index];
                        if next.function.name == "spawn_agent" {
                            break;
                        }
                        match self
                            .parallel_call_kind(&session, next, &session_rules)
                            .await
                        {
                            Some(ParallelCall::Read(decision)) => {
                                let ready = prefetched.take(&next.id);
                                segment.push((next.clone(), decision, ready));
                                index += 1;
                            }
                            _ => break,
                        }
                    }

                    if segment.len() == 1 {
                        // `len() == 1` makes the pop infallible, but a
                        // cancelled turn can empty the segment between the
                        // check and the pop; skipping beats panicking.
                        let Some((call, _, prefetched)) = segment.pop() else {
                            break;
                        };
                        if let Err(err) = self
                            .run_tool_call(
                                session_id,
                                turn_id,
                                &call,
                                messages,
                                tools,
                                cancel.as_ref(),
                                prefetched,
                                context_budget,
                                read_ledger,
                            )
                            .await
                        {
                            tool_error = Some(err);
                        }
                        continue;
                    }

                    let limit = Arc::new(Semaphore::new(PARALLEL_TOOL_CONCURRENCY));
                    let results = futures_util::future::join_all(segment.into_iter().map(
                        |(call, decision, prefetched)| {
                            let daemon = Arc::clone(self);
                            let limit = Arc::clone(&limit);
                            let cancel = Arc::clone(cancel);
                            let read_ledger = Arc::clone(read_ledger);
                            async move {
                                // A closed semaphore means the turn is being
                                // torn down; report it instead of aborting a
                                // worker mid-batch.
                                let _permit = limit.acquire_owned().await.map_err(|err| {
                                    anyhow::anyhow!("read-only tool semaphore closed: {err}")
                                })?;
                                daemon
                                    .run_readonly_call(
                                        session_id,
                                        turn_id,
                                        &call,
                                        &decision,
                                        cancel.as_ref(),
                                        prefetched,
                                        &read_ledger,
                                    )
                                    .await
                            }
                        },
                    ));
                    for result in results.await {
                        match result {
                            Ok(message) => messages.push(message),
                            Err(err) => {
                                tool_error = Some(err);
                                break;
                            }
                        }
                    }
                }
            }
        }

        // If the last mutating call was the final call, start the child now.
        if !agents_started && tool_error.is_none() {
            agents = self.start_batch_agents(
                session_id,
                turn_id,
                agent_calls,
                Arc::clone(static_context),
                Arc::clone(cancel),
            );
        }
        Self::finish_agent_tasks(messages, agents).await;
        if let Some(err) = tool_error {
            return Err(err);
        }
        Ok(())
    }

    /// Decide whether a call can join a concurrent segment and return the
    /// permission decision that the parallel path must record.
    ///
    /// Read-only calls and `exec_command` lines are checked through the normal
    /// permission pipeline: a secret read, an explicit ask/deny rule, or a
    /// command the risk analyzer cannot prove read-only stays sequential.
    pub(super) async fn parallel_call_kind(
        &self,
        session: &Session,
        call: &ToolCall,
        session_rules: &[PermissionRule],
    ) -> Option<ParallelCall> {
        let tool = call.function.name.as_str();
        let args: Value = serde_json::from_str(&call.function.arguments).ok()?;
        let config = self.config.load();

        if tools::parallel_safe(tool) || tool == "exec_command" {
            // `view_image` returns image parts that must be appended as a user
            // message, so it cannot run in the message-free parallel segment.
            if tool == "view_image" {
                return None;
            }
            if tool == "exec_command" && !command_is_parallel_readonly(&args, &session.cwd) {
                return None;
            }
            let decision = permission_decide(
                tool,
                &args,
                &session.cwd,
                &config,
                self.session_mode(session),
                session_rules,
                false,
            );
            return (decision.action == PermissionAction::Allow
                && !decision.force_ask
                && !decision.risk.mutates_workspace())
            .then_some(ParallelCall::Read(decision));
        }

        // A registered MCP tool whose name identifies a lookup can run in the
        // segment: the catalog lock is released before the request and each
        // server has its own client lock. Writes and unknown tools stay
        // sequential for approval.
        if tool.starts_with(crate::mcp::PREFIX) {
            let known = self.mcp.lock().await.knows(tool);
            if !known || !crate::permissions::mcp_read_only_tool(tool) {
                return None;
            }
            let decision = permission_decide(
                tool,
                &args,
                &session.cwd,
                &config,
                self.session_mode(session),
                session_rules,
                true,
            );
            return (decision.action == PermissionAction::Allow && !decision.force_ask)
                .then_some(ParallelCall::Read(decision));
        }

        None
    }

    /// Start `spawn_agent` calls concurrently under the configured fan-out.
    /// Each handle returns the child's final answer; tool events are recorded
    /// by `spawn_agent` itself.
    pub(super) fn start_batch_agents(
        self: &Arc<Self>,
        session_id: &str,
        turn_id: &str,
        calls: Vec<ToolCall>,
        static_context: Arc<StaticContext>,
        cancel: Arc<crate::cancel::Cancel>,
    ) -> Vec<(String, tokio::task::JoinHandle<Result<String>>)> {
        let concurrency = self.subagent_concurrency.load(Ordering::Relaxed).max(2);
        let limit = Arc::new(Semaphore::new(concurrency));
        self.start_agent_tasks(session_id, turn_id, calls, static_context, limit, cancel)
    }

    pub(super) fn start_agent_tasks(
        self: &Arc<Self>,
        session_id: &str,
        turn_id: &str,
        calls: Vec<ToolCall>,
        static_context: Arc<StaticContext>,
        limit: Arc<Semaphore>,
        cancel: Arc<crate::cancel::Cancel>,
    ) -> Vec<(String, tokio::task::JoinHandle<Result<String>>)> {
        let mut agents = Vec::with_capacity(calls.len());
        if cancel.load(Ordering::SeqCst) {
            return agents;
        }
        for call in calls {
            let daemon = Arc::clone(self);
            let call_id = call.id.clone();
            let sid = session_id.to_string();
            let tid = turn_id.to_string();
            let static_context = Arc::clone(&static_context);
            let limit = Arc::clone(&limit);
            let parent_cancel = Arc::clone(&cancel);
            let handle = tokio::spawn(async move {
                // Same rule as the read-only batch: a closed semaphore ends the
                // launch, it does not panic the spawned task.
                let _permit = limit
                    .acquire_owned()
                    .await
                    .map_err(|err| anyhow::anyhow!("sub-agent semaphore closed: {err}"))?;
                daemon
                    .spawn_agent(&sid, &tid, &call, static_context, parent_cancel)
                    .await
            });
            agents.push((call_id, handle));
        }
        agents
    }

    /// Append sub-agent answers to the provider transcript in launch order.
    /// Append sub-agent answers to the provider transcript in launch order.
    pub(super) async fn finish_agent_tasks(
        messages: &mut Vec<ChatMessage>,
        agents: Vec<(String, tokio::task::JoinHandle<Result<String>>)>,
    ) {
        for (call_id, handle) in agents {
            let output = match handle.await {
                Ok(Ok(output)) => output,
                Ok(Err(err)) => format!("spawn_agent failed: {err:#}"),
                Err(err) => format!("spawn_agent task failed: {err}"),
            };
            // `spawn_agent` records its own tool events; only the message fed
            // back to the provider is added here.
            messages.push(ChatMessage::tool(call_id, output));
        }
    }

    /// Refuse a repeated shell read of a range already returned in this turn.
    /// Only `exec_command` can be a tracked read; everything else passes.
    pub(super) async fn duplicate_read(
        &self,
        session_id: &str,
        call: &ToolCall,
        read_ledger: &Arc<Mutex<ReadLedger>>,
    ) -> Result<Option<String>> {
        if call.function.name != "exec_command" {
            return Ok(None);
        }
        let session = self.require_session(session_id)?;
        Ok(read_ledger.lock().await.observe(call, &session.cwd))
    }

    /// Execute one read-only call without borrowing `messages`, so a whole
    /// segment can be joined concurrently. Event recording and notifications
    /// are the same as the sequential path. The permission decision was made
    /// before the call joined the segment and is recorded here, so the
    /// parallel path cannot bypass the approval pipeline.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn run_readonly_call(
        &self,
        session_id: &str,
        turn_id: &str,
        call: &ToolCall,
        decision: &PermissionDecision,
        cancel: &crate::cancel::Cancel,
        prefetched: Option<tokio::task::JoinHandle<Option<tools::ToolOutcome>>>,
        read_ledger: &Arc<Mutex<ReadLedger>>,
    ) -> Result<ChatMessage> {
        let tool = call.function.name.as_str();
        let started = Instant::now();
        // A read-only call may be rejected by policy or cancelled before it
        // reaches execution; abort its prefetched task in that case.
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
                return Ok(ChatMessage::tool(call.id.clone(), output));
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

        if cancel.load(Ordering::SeqCst) {
            let output = "cancelled".to_string();
            self.record_tool_result(
                session_id,
                call,
                false,
                false,
                &output,
                tool_call_elapsed_ms(started),
            )?;
            return Ok(ChatMessage::tool(call.id.clone(), output));
        }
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
                    "tool": call.function.name,
                    "ok": false,
                    "denied": true,
                    "duration_ms": tool_call_elapsed_ms(started),
                }),
            );
            return Ok(ChatMessage::tool(call.id.clone(), output));
        }
        if !tools::is_known(tool) && !tool.starts_with(crate::mcp::PREFIX) {
            let output = format!("unknown tool {tool:?}");
            self.record_tool_result(
                session_id,
                call,
                false,
                false,
                &output,
                tool_call_elapsed_ms(started),
            )?;
            return Ok(ChatMessage::tool(call.id.clone(), output));
        }
        if !self.skill_allows(session_id, tool).await {
            let output = format!("the active skill does not allow the {tool} tool");
            self.record_tool_result(
                session_id,
                call,
                false,
                true,
                &output,
                tool_call_elapsed_ms(started),
            )?;
            return Ok(ChatMessage::tool(call.id.clone(), output));
        }

        let session = self.require_session(session_id)?;
        self.record_permission(
            session_id,
            &call.id,
            tool,
            decision,
            self.session_mode(&session),
            None,
        )?;
        if decision.action != PermissionAction::Allow {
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
            return Ok(ChatMessage::tool(call.id.clone(), output));
        }
        self.emit_value(
            "tool.started",
            json!({
                "session_id": session_id,
                "turn_id": turn_id,
                "call_id": call.id,
                "tool": tool,
            }),
        );
        let outcome = match prefetched.take() {
            // Started while the response was still streaming. Awaiting it
            // here keeps `tool.started` and policy checks in call order.
            Some(handle) => handle.await.ok().flatten(),
            None => None,
        };
        let outcome = match outcome {
            Some(outcome) => outcome,
            None => match self.builtin_outcome(session_id, tool, &args, cancel).await {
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
            },
        };
        let (ok, output, duration_ms) = (outcome.ok, outcome.output, outcome.duration_ms);
        if tools::output_is_truncated(&output) {
            read_ledger.lock().await.mark_truncated(call, &session.cwd);
        }
        self.record_tool_result(session_id, call, ok, false, &output, duration_ms)?;
        self.emit_value(
            "tool.completed",
            json!({
                "session_id": session_id,
                "turn_id": turn_id,
                "call_id": call.id,
                "tool": tool,
                "ok": ok,
                "denied": false,
                "duration_ms": duration_ms,
            }),
        );
        Ok(ChatMessage::tool(call.id.clone(), output))
    }

    /// Run a read-only tool while the response is still streaming. Returns
    /// `None` unless the normal permission pipeline would auto-allow it, so
    /// the batch still records the decision and no approval card opens early.
    pub(super) async fn prefetch_tool(
        &self,
        session_id: &str,
        call: ToolCall,
        cancel: Arc<crate::cancel::Cancel>,
    ) -> Option<tools::ToolOutcome> {
        let session = self.require_session(session_id).ok()?;
        let rules = self.session_rules(&session).await;
        match self.parallel_call_kind(&session, &call, &rules).await? {
            ParallelCall::Read(_) => {}
        }
        let args: Value = serde_json::from_str(&call.function.arguments).ok()?;
        let outcome = match self
            .builtin_outcome(session_id, &call.function.name, &args, cancel.as_ref())
            .await
        {
            Some(outcome) => outcome,
            None => {
                tools::execute_in(
                    &call.function.name,
                    &args,
                    &session.cwd,
                    &self.config.load(),
                    Some(cancel.as_ref()),
                    session.worktree.as_deref(),
                    self.session_mode(&session).allows_unsandboxed_exec(),
                )
                .await
            }
        };
        Some(outcome)
    }

    /// Start one sub-agent and return its final answer as tool output.
    ///
    /// The return type is boxed on purpose: the child turn eventually calls
    /// back into the tool loop, and an explicit `dyn Future + Send` boundary
    /// lets the compiler resolve the recursive auto-trait instead of giving up
    /// with "future is not Send".
    pub(super) fn spawn_agent<'a>(
        self: &'a Arc<Self>,
        parent_id: &'a str,
        parent_turn: &'a str,
        call: &'a ToolCall,
        static_context: Arc<StaticContext>,
        parent_cancel: Arc<crate::cancel::Cancel>,
    ) -> futures_util::future::BoxFuture<'a, Result<String>> {
        Box::pin(async move {
            self.spawn_agent_outer(parent_id, parent_turn, call, static_context, parent_cancel)
                .await
        })
    }

    pub(super) async fn spawn_agent_outer(
        self: &Arc<Self>,
        parent_id: &str,
        parent_turn: &str,
        call: &ToolCall,
        static_context: Arc<StaticContext>,
        parent_cancel: Arc<crate::cancel::Cancel>,
    ) -> Result<String> {
        let args: Value = serde_json::from_str(&call.function.arguments).unwrap_or(Value::Null);
        let event = self
            .store
            .append_event_async(
                parent_id,
                EventKind::ToolCall,
                payload(&ToolCallPayload {
                    call_id: call.id.clone(),
                    tool: "spawn_agent".to_string(),
                    arguments: args.clone(),
                }),
            )
            .await?;
        self.emit_event(&event);

        let parent = self.require_session(parent_id)?;
        let started = Instant::now();
        let result = self
            .spawn_agent_inner(
                &parent,
                parent_turn,
                &call.id,
                &args,
                static_context,
                parent_cancel,
            )
            .await;
        let (ok, output) = match result {
            Ok(output) => (true, output),
            Err(err) => (false, format!("{err:#}")),
        };
        let duration_ms = started.elapsed().as_millis() as u64;
        self.record_tool_result(parent_id, call, ok, false, &output, duration_ms)?;
        self.emit_value(
            "tool.completed",
            json!({
                "session_id": parent_id,
                "turn_id": parent_turn,
                "call_id": call.id,
                "tool": "spawn_agent",
                "ok": ok,
                "denied": false,
                "duration_ms": duration_ms,
            }),
        );
        // A failed sub-agent is reported to the model, not turned into a
        // session error: the parent can retry or answer without it.
        Ok(output)
    }

    pub(super) async fn spawn_agent_inner(
        self: &Arc<Self>,
        parent: &Session,
        parent_turn: &str,
        parent_call_id: &str,
        args: &Value,
        static_context: Arc<StaticContext>,
        parent_cancel: Arc<crate::cancel::Cancel>,
    ) -> Result<String> {
        if parent.origin == SessionOrigin::Agent {
            bail!("sub-agents cannot spawn further sub-agents (depth limit is 1)");
        }
        let prompt = args
            .get("prompt")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|prompt| !prompt.is_empty())
            .ok_or_else(|| anyhow::anyhow!("spawn_agent needs a non-empty `prompt`"))?;
        let label = args
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|label| !label.is_empty());
        let requested_agent = args
            .get("agent")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|agent| !agent.is_empty());
        let config = self.config.load();
        let agent = match requested_agent {
            Some(name) => {
                // Reuse the turn's cached prompt bundle instead of walking every
                // agent directory once per child. The cache expires with the
                // config revision and the TTL, so edits still apply.
                let resources = self.prompt_resources(&config, &parent.cwd).await;
                let Some(spec) = resources
                    .agents
                    .iter()
                    .find(|agent| agent.name == name)
                    .cloned()
                else {
                    bail!("unknown sub-agent {name:?}");
                };
                if !spec.role.can_subagent() {
                    bail!("agent {name:?} cannot be used as a sub-agent");
                }
                Some(spec)
            }
            None => None,
        };

        let label = label
            .or_else(|| agent.as_ref().map(|agent| agent.name.as_str()))
            .unwrap_or("agent")
            .to_string();
        let mut child = Session::new(
            Uuid::new_v4().to_string(),
            String::new(),
            parent.cwd.clone(),
        );
        // Sub-agents share the parent's normal (explore/execute) model, never
        // the Plan-mode model. The agent's own `model:` still wins.
        let role = if agent
            .as_ref()
            .is_some_and(|agent| super::util::is_review_agent(&agent.name))
        {
            ModelRole::Review
        } else {
            ModelRole::Execute
        };
        child.model = agent
            .as_ref()
            .and_then(|agent| agent.model.clone())
            .or_else(|| parent.model.clone())
            .or_else(|| config.role_model(role).map(str::to_string))
            // A review agent without its own `review` model still falls back
            // to the shared executor model, not the daemon default.
            .or_else(|| config.role_model(ModelRole::Execute).map(str::to_string));
        drop(config);
        child.agent = agent.as_ref().map(|agent| agent.name.clone());
        child.parent_id = Some(parent.id.clone());
        child.origin = SessionOrigin::Agent;
        // Persist the parent's stored mode, not its effective one: a temporary
        // Full override applies to the parent's running turn and must not leak
        // into the child's row. The child still follows the parent's effective
        // mode at call time (see `session_mode`), so behavior stays in step
        // without persisting a widening that was meant to be temporary.
        child.mode = self
            .store
            .get_session(&parent.id)
            .ok()
            .flatten()
            .map(|stored| stored.mode)
            .unwrap_or(parent.mode);
        child = self
            .store
            .create_agent_session(child, &parent.name, &label)?;
        self.emit_session(&child);

        let child_cancel = crate::cancel::Cancel::new();
        self.turns
            .lock()
            .await
            .insert(child.id.clone(), Arc::clone(&child_cancel));
        let spawned = json!({
            "session_id": parent.id,
            "agent_id": child.id,
            "call_id": parent_call_id,
            "name": child.name,
            "parent_turn_id": parent_turn,
        });
        self.emit_value("agent.spawned", spawned.clone());
        self.plugins.run_notice("agent.spawn", spawned).await;

        // Cancelling the parent must also stop the child. The watcher keeps the
        // child's own `turns` entry authoritative, so `prompt.cancel` on the
        // child and parent cancellation both land on the same flag.
        let watcher = {
            let child_cancel = Arc::clone(&child_cancel);
            let parent_cancel = Arc::clone(&parent_cancel);
            tokio::spawn(async move {
                wait_for_cancel(&parent_cancel).await;
                child_cancel.cancel();
            })
        };
        let run = self
            .run_child_turn(
                &child,
                prompt,
                Some(static_context),
                Arc::clone(&child_cancel),
            )
            .await;
        watcher.abort();
        self.turns.lock().await.remove(&child.id);
        // Staged notes live until the parent reads them, and the child's own
        // result is the natural handover point: show them once, then remove the
        // file so a later turn does not resurrect a decision already made. A
        // cancelled child's observations describe work the user stopped, so
        // they are discarded instead of offered to the parent as candidates.
        // `run_child_turn` turns a cancelled child into an error, so the flag
        // is the only remaining record of why it stopped.
        let cancelled = child_cancel.is_cancelled();
        self.finish_child_agent(&parent.id, parent_call_id, &child, run, cancelled)
            .await
    }

    /// Turn a finished child turn into the parent's tool output: drain staged
    /// memory, emit `agent.completed`, and wrap the answer. Shared by
    /// `spawn_agent` and `followup_task`, so both report the same shape.
    async fn finish_child_agent(
        self: &Arc<Self>,
        parent_id: &str,
        parent_call_id: &str,
        child: &Session,
        run: Result<String>,
        cancelled: bool,
    ) -> Result<String> {
        let staged = if cancelled {
            self.memory.discard_staging(&child.cwd, &child.id).await;
            None
        } else {
            self.memory.take_staging(&child.cwd, &child.id).await
        };
        // Surface the candidates as an approval-style card too: the note still
        // feeds the model, but the user now gets a one-key way to make it
        // durable instead of relying on the parent model to re-add it.
        if let Some(text) = staged.as_deref() {
            self.emit_value(
                "memory.suggested",
                json!({
                    "session_id": parent_id,
                    "text": text,
                    "source": child.name,
                }),
            );
        }
        let staged = staged.map(|text| {
            format!(
                "\n\n<staged_memory>\n{text}\n\nNotes staged by sub-agents (author in each tag) and \
                 kept out of the shared memory until you decide. Re-add what is durable with \
                 `memory action=add`, address a correction with `memory action=replace old=...`, \
                 and ignore the rest.\n</staged_memory>"
            )
        });

        match run {
            Ok(text) => {
                let trimmed = text.trim();
                let body = if trimmed.is_empty() {
                    "(sub-agent returned no text)".to_string()
                } else {
                    cap_text(trimmed, self.config.load().tools.max_output_bytes)
                };
                let completed = json!({
                    "session_id": parent_id,
                    "agent_id": child.id,
                    "call_id": parent_call_id,
                    "name": child.name,
                    "ok": true,
                    "result": body.clone(),
                });
                self.emit_value("agent.completed", completed.clone());
                self.plugins.run_notice("agent.complete", completed).await;
                let mut output = format!(
                    "<subagent_result agent=\"{}\" status=\"{}\">\n{}\n</subagent_result>",
                    child.name,
                    subagent_status(&body),
                    body
                );
                if let Some(staged) = staged {
                    output.push_str(&staged);
                }
                Ok(output)
            }
            Err(err) => {
                let message = format!("{err:#}");
                let failed = json!({
                    "session_id": parent_id,
                    "agent_id": child.id,
                    "call_id": parent_call_id,
                    "name": child.name,
                    "ok": false,
                    "error": message.clone(),
                });
                self.emit_value("agent.completed", failed.clone());
                self.plugins.run_notice("agent.complete", failed).await;
                match staged {
                    // The note is still worth reporting: the child may have
                    // staged it before failing, and the parent can keep it.
                    Some(staged) => Err(anyhow::anyhow!("{message}{staged}")),
                    None => Err(err),
                }
            }
        }
    }

    /// Request a fresh context window for the next turn. The current turn keeps
    /// its history; the boundary is written when the next turn starts, before
    /// that turn's user message.
    pub(super) fn request_new_context(&self, session_id: &str) {
        if let Ok(mut pending) = self.new_context_requests.lock() {
            pending.insert(session_id.to_string());
        }
    }

    pub(super) fn take_new_context(&self, session_id: &str) -> bool {
        self.new_context_requests
            .lock()
            .map(|mut pending| pending.remove(session_id))
            .unwrap_or(false)
    }

    /// `list_agents`: the parent's sub-agent sessions with ids and state.
    pub(super) fn list_agents(&self, session_id: &str) -> Result<String> {
        self.require_session(session_id)?;
        let children = self.store.child_sessions(session_id)?;
        let agents: Vec<Value> = children
            .iter()
            .map(|child| {
                json!({
                    "agent_id": child.id,
                    "name": child.name,
                    "status": child.status.as_str(),
                    "agent": child.agent,
                    "model": self.model_for_session(child),
                })
            })
            .collect();
        Ok(json!({ "agents": agents }).to_string())
    }

    /// `followup_task`: run another turn on a child this parent spawned and
    /// wait for the answer, so the parent does not pay for a fresh spawn.
    pub(super) async fn followup_agent_outer(
        self: &Arc<Self>,
        parent_id: &str,
        parent_turn: &str,
        call: &ToolCall,
        args: &Value,
    ) -> Result<String> {
        // `spawn_agent` records its own call event because the batch runner
        // starts it outside the normal tool path; this branch is synchronous
        // but still bypasses the generic recorder, so do the same here.
        let event = self
            .store
            .append_event_async(
                parent_id,
                EventKind::ToolCall,
                payload(&ToolCallPayload {
                    call_id: call.id.clone(),
                    tool: "followup_task".to_string(),
                    arguments: args.clone(),
                }),
            )
            .await?;
        self.emit_event(&event);

        let started = Instant::now();
        let result = Box::pin(self.followup_agent_inner(parent_id, &call.id, args)).await;
        let (ok, output) = match result {
            Ok(output) => (true, output),
            Err(err) => (false, format!("{err:#}")),
        };
        let duration_ms = started.elapsed().as_millis() as u64;
        self.record_tool_result(parent_id, call, ok, false, &output, duration_ms)?;
        self.emit_value(
            "tool.completed",
            json!({
                "session_id": parent_id,
                "turn_id": parent_turn,
                "call_id": call.id,
                "tool": "followup_task",
                "ok": ok,
                "denied": false,
                "duration_ms": duration_ms,
            }),
        );
        Ok(output)
    }

    async fn followup_agent_inner(
        self: &Arc<Self>,
        parent_id: &str,
        parent_call_id: &str,
        args: &Value,
    ) -> Result<String> {
        let prompt = args
            .get("prompt")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|prompt| !prompt.is_empty())
            .ok_or_else(|| anyhow::anyhow!("followup_task needs a non-empty `prompt`"))?;
        let agent_id = args
            .get("agent_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .ok_or_else(|| {
                anyhow::anyhow!("followup_task needs `agent_id` from spawn_agent or list_agents")
            })?;
        let parent = self.require_session(parent_id)?;
        if parent.origin == SessionOrigin::Agent {
            bail!("sub-agents cannot task another agent (depth limit is 1)");
        }
        let child = self.require_session(agent_id)?;
        if child.origin != SessionOrigin::Agent || child.parent_id.as_deref() != Some(parent_id) {
            bail!("{agent_id} is not a sub-agent you spawned");
        }
        // One turn per child at a time. `agent_message` already queues into a
        // running child; running a second turn here would interleave history.
        if child.status.is_busy() {
            bail!(
                "sub-agent {} is still running; wait for it or use agent_message",
                child.name
            );
        }

        let child_cancel = crate::cancel::Cancel::new();
        let parent_cancel = {
            let mut turns = self.turns.lock().await;
            if turns.contains_key(&child.id) {
                bail!(
                    "sub-agent {} is still running; wait for it or use agent_message",
                    child.name
                );
            }
            let parent_cancel = turns.get(parent_id).cloned();
            turns.insert(child.id.clone(), Arc::clone(&child_cancel));
            parent_cancel
        };
        // Cancelling the parent also stops this turn, exactly like a spawn.
        let watcher = parent_cancel.map(|parent_cancel| {
            let child_cancel = Arc::clone(&child_cancel);
            tokio::spawn(async move {
                wait_for_cancel(&parent_cancel).await;
                child_cancel.cancel();
            })
        });
        let run = self
            .run_child_turn(&child, prompt, None, Arc::clone(&child_cancel))
            .await;
        if let Some(watcher) = watcher {
            watcher.abort();
        }
        self.turns.lock().await.remove(&child.id);
        let cancelled = child_cancel.is_cancelled();
        self.finish_child_agent(parent_id, parent_call_id, &child, run, cancelled)
            .await
    }

    /// Run one bounded turn for a sub-agent and return its answer.
    pub(super) async fn run_child_turn(
        self: &Arc<Self>,
        child: &Session,
        prompt: &str,
        static_context: Option<Arc<StaticContext>>,
        cancel: Arc<crate::cancel::Cancel>,
    ) -> Result<String> {
        // The prompt and the running status are one fact for this child. One
        // transaction commits both, so `attach` never replays a prompt under a
        // still-`idle` row.
        let events = self.store.set_status_with_events(
            &child.id,
            SessionStatus::Running,
            &[(
                EventKind::UserMessage,
                payload(&UserMessagePayload {
                    text: prompt.to_string(),
                    images: Vec::new(),
                    // A child agent's prompt is the parent's instructions, not
                    // a person typing into this session.
                    origin: None,
                }),
            )],
        )?;
        for event in &events {
            self.emit_event(event);
        }
        self.emit_session(&self.require_session(&child.id)?);

        let turn_id = Uuid::new_v4().to_string();
        let child_tools = tools::subagent_definitions_for(
            self.session_mode(child) != SessionMode::Full,
            child.interrupt.allows_questions(),
        );
        self.emit_value(
            "turn.started",
            json!({
                "session_id": child.id,
                "turn_id": turn_id,
                "model": self.model_for_session(child),
            }),
        );
        match self
            .run_turn_inner(&child.id, &turn_id, &cancel, &child_tools, static_context)
            .await
        {
            Ok(TurnOutcome::Completed(text)) => Ok(text),
            Ok(TurnOutcome::Cancelled) => bail!("sub-agent cancelled"),
            Err(err) => {
                self.fail_turn(&child.id, &turn_id, &format!("{err:#}"));
                Err(err)
            }
        }
    }
}
