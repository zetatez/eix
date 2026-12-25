//! Mapping daemon notifications onto TUI state.

use super::*;

impl App {
    /// Track the live steps of every session for the worker tiles.
    ///
    /// The daemon broadcasts every session's events, so a worker with no pane
    /// open still reports its current step. Matching `call_id` keeps a late
    /// result from an older parallel call from closing the step now running.
    fn note_worker_activity(&mut self, event: &SessionEvent) {
        match event.kind {
            EventKind::ToolCall => {
                if let Ok(call) = serde_json::from_value::<ToolCallPayload>(event.payload.clone()) {
                    self.worker_activity
                        .entry(event.session_id.clone())
                        .or_default()
                        .start_call(call.call_id, tool_call_summary(&call.tool, &call.arguments));
                }
            }
            EventKind::ToolResult => {
                if let Ok(result) =
                    serde_json::from_value::<ToolResultPayload>(event.payload.clone())
                {
                    if let Some(activity) = self.worker_activity.get_mut(&event.session_id) {
                        activity.finish_call(&result.call_id, result.ok);
                    }
                }
            }
            _ => {}
        }
    }

    /// Feed a worker's streamed reasoning into its tile.
    ///
    /// Deltas for a session with no pane currently fall through to the view
    /// lookup and are dropped. Capture the tail first so the coordinator's
    /// strip can show what a worker is thinking before it calls a tool; the
    /// full text still lives in the worker's transcript.
    fn note_worker_delta(&mut self, session_id: &str, reasoning: bool, delta: &str) {
        if !reasoning {
            // Visible text means the answer started; the thinking step is over.
            if let Some(activity) = self.worker_activity.get_mut(session_id) {
                activity.thinking.clear();
            }
            return;
        }
        self.worker_activity
            .entry(session_id.to_string())
            .or_default()
            .push_thinking(delta);
    }

    pub(super) fn notification(
        &mut self,
        notification: eix_core::Notification,
        tx: &UnboundedSender<Command>,
    ) {
        match notification.method.as_str() {
            "plugin.ui.open" | "plugin.ui.update" => {
                let params = &notification.params;
                let plugin = params
                    .get("plugin")
                    .and_then(Value::as_str)
                    .unwrap_or("plugin");
                let id = params.get("id").and_then(Value::as_str).unwrap_or("panel");
                let surface = params
                    .get("surface")
                    .and_then(Value::as_str)
                    .unwrap_or("panel");
                let title = params
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let body = params
                    .get("body")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let node = params.get("node").and_then(|value| {
                    serde_json::from_value::<eix_core::UiNode>(value.clone()).ok()
                });
                let result = eix_core::PluginUiRenderResult {
                    title: title.to_string(),
                    node,
                    body: body.to_string(),
                };
                self.show_plugin_panel(plugin, id, surface, title, &result);
            }
            "plugin.ui.close" => {
                let params = &notification.params;
                let plugin = params
                    .get("plugin")
                    .and_then(Value::as_str)
                    .unwrap_or("plugin");
                let id = params.get("id").and_then(Value::as_str).unwrap_or_default();
                let matches_panel = self
                    .plugin_panel
                    .as_ref()
                    .is_some_and(|panel| panel.plugin == plugin && panel.id == id);
                if matches_panel
                    || self
                        .text_view
                        .as_ref()
                        .is_some_and(|view| view.title.starts_with(&format!("{plugin} · ")))
                {
                    self.text_view = None;
                    if matches_panel {
                        self.plugin_panel = None;
                    }
                    self.status = format!("{plugin} closed its panel");
                }
            }
            "plugin.notify" => {
                let plugin = notification
                    .params
                    .get("plugin")
                    .and_then(Value::as_str)
                    .unwrap_or("plugin");
                let level = notification
                    .params
                    .get("level")
                    .and_then(Value::as_str)
                    .unwrap_or("info");
                let message = notification
                    .params
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let tone = if level == "error" || level == "warn" || level == "warning" {
                    ToastTone::Warning
                } else {
                    ToastTone::Success
                };
                self.status = format!("{plugin}: {message}");
                self.push_toast(self.status.clone(), tone, ATTENTION_TOAST_DISPLAY);
            }
            "integration.updated" => {
                if let Ok(state) = serde_json::from_value::<IntegrationState>(notification.params) {
                    let session_id = state.session_id.clone();
                    let status = state.status;
                    self.integrations.insert(session_id.clone(), state);
                    if status != IntegrationStatus::Merged
                        && self
                            .status_session()
                            .is_some_and(|session| session.id == session_id)
                    {
                        self.status = format!("integration · {}", status.as_str());
                    }
                }
            }
            "integration.attention" => {
                let session_id = notification
                    .params
                    .get("session_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let name = notification
                    .params
                    .get("session_name")
                    .and_then(Value::as_str)
                    .unwrap_or("session")
                    .to_string();
                let error = notification
                    .params
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("integration needs attention")
                    .to_string();
                self.status = format!("integration failed · {}", truncate(&error, 100));
                self.last_seen_status.clone_from(&self.status);
                self.push_toast(
                    format!("{name} · integration failed"),
                    ToastTone::Warning,
                    ATTENTION_TOAST_DISPLAY,
                );
                if self
                    .status_session()
                    .is_none_or(|session| session.id != session_id)
                    && self.bell
                {
                    self.ring = true;
                }
            }
            "session.reset" => {
                if let Some(session_id) = notification
                    .params
                    .get("session_id")
                    .and_then(Value::as_str)
                {
                    self.session_reset(session_id);
                }
            }
            "session.updated" => {
                if let Ok(session) = serde_json::from_value::<Session>(notification.params) {
                    let id = session.id.clone();
                    let index = self.views.iter().position(|view| view.session.id == id);
                    if let Some(index) = index {
                        self.views[index].session = session.clone();
                        // A queued prompt can start the next turn immediately;
                        // the old "finished" hint no longer applies.
                        if session.status.is_busy() {
                            self.views[index].unread = false;
                        }
                        if index != self.focused && self.pane_needs_attention(index) {
                            self.status = format!("{} needs attention", session.name);
                        }
                    }
                    self.upsert_session(session, false);
                }
            }
            "goal.updated" => {
                if let Some(session_id) = notification
                    .params
                    .get("session_id")
                    .and_then(Value::as_str)
                {
                    let goal = notification
                        .params
                        .get("goal")
                        .filter(|value| !value.is_null())
                        .and_then(|value| {
                            serde_json::from_value::<eix_core::Goal>(value.clone()).ok()
                        });
                    match goal {
                        Some(goal) => {
                            self.goals.insert(session_id.to_string(), goal);
                        }
                        None => {
                            self.goals.remove(session_id);
                        }
                    }
                }
            }
            "turn.started" => {
                // The daemon queue starts the next turn without a submit RPC,
                // so adopt its id here; otherwise the stream stays keyed on
                // the previous turn and drops every delta.
                if let Ok(started) = serde_json::from_value::<TurnRef>(notification.params) {
                    // A new turn replaces the prompts an earlier cancel
                    // discarded, so their struck-through rows do not linger.
                    self.clear_cancelled(&started.session_id);
                    if let Some(view) = self
                        .views
                        .iter_mut()
                        .find(|view| view.session.id == started.session_id)
                    {
                        if view
                            .stream
                            .as_ref()
                            .is_none_or(|stream| stream.turn_id != started.turn_id)
                        {
                            view.stream = Some(StreamState::new(started.turn_id));
                            view.folds.remove(&FoldId::Live);
                        }
                        view.unread = false;
                    }
                    if self.status.starts_with("queued") || self.status.starts_with("steering") {
                        self.status = "running".into();
                    }
                    // A new attempt is running, so the wait it belonged to is
                    // over; deltas also clear it, but a silent attempt may
                    // produce no delta before finishing.
                    self.retries.remove(&started.session_id);
                }
            }
            "prompt.queued" => {
                // The submit response also sets the steering status; a later
                // position from another enqueue may arrive while it is shown.
                if let Ok(queued) = serde_json::from_value::<PromptQueued>(notification.params) {
                    let focused = self
                        .views
                        .iter()
                        .position(|view| view.session.id == queued.session_id)
                        .is_some_and(|index| index == self.focused);
                    if focused
                        && (self.status.starts_with("queued")
                            || self.status.starts_with("steering"))
                    {
                        self.status = format!(
                            "steering · position {} · joins the next step",
                            queued.position.max(1)
                        );
                    }
                }
            }
            "prompt.steered" => {
                // The running turn folded the queued prompt into its next step.
                if let Ok(steered) = serde_json::from_value::<PromptSteered>(notification.params) {
                    let focused = self
                        .views
                        .iter()
                        .position(|view| view.session.id == steered.session_id)
                        .is_some_and(|index| index == self.focused);
                    if focused
                        && (self.status.starts_with("queued")
                            || self.status.starts_with("steering"))
                    {
                        self.status = "running".into();
                    }
                }
            }
            "prompt.failed" => {
                // A queued prompt can fail to start (e.g. the session entered
                // integration). Without this the pane would keep showing the
                // queued status forever.
                if let Ok(failed) = serde_json::from_value::<PromptFailed>(notification.params) {
                    // The daemon drops the oldest queued prompt it could not
                    // start; mirror that in the rows shown under the turn.
                    self.fail_queued_prompt(&failed.session_id);
                    let message = if failed.error.is_empty() {
                        "queued prompt failed to start".to_string()
                    } else {
                        failed.error
                    };
                    match self
                        .views
                        .iter()
                        .position(|view| view.session.id == failed.session_id)
                    {
                        Some(index) if index != self.focused => {
                            self.views[index].unread = true;
                        }
                        Some(_) => {
                            self.error = Some(message);
                            self.status = "error".into();
                        }
                        None => {
                            self.push_toast(message, ToastTone::Warning, ATTENTION_TOAST_DISPLAY)
                        }
                    }
                }
            }
            "prompt.cancelled" => {
                // Cancelling a session drops its queue on the daemon side;
                // clear the status here so the pane does not wait forever.
                if let Ok(cancelled) =
                    serde_json::from_value::<PromptCancelled>(notification.params)
                {
                    self.cancel_accepted_prompts(&cancelled.session_id);
                    let focused = self
                        .views
                        .iter()
                        .position(|view| view.session.id == cancelled.session_id)
                        .is_some_and(|index| index == self.focused);
                    if focused
                        && (self.status.starts_with("queued")
                            || self.status.starts_with("steering"))
                    {
                        self.status = if cancelled.dropped > 1 {
                            format!("cancelled · {} queued prompts dropped", cancelled.dropped)
                        } else {
                            "cancelled · queued prompt dropped".into()
                        };
                    }
                }
            }
            "session.attention" => {
                if let Ok(params) = serde_json::from_value::<AttentionParams>(notification.params) {
                    let mut alert = false;
                    if let Some((index, view)) = self
                        .views
                        .iter_mut()
                        .enumerate()
                        .find(|(_, view)| view.session.id == params.session_id)
                    {
                        view.session.status = params.status;
                        if index != self.focused {
                            self.status = format!(
                                "{} · {} in pane {}",
                                view.session.name,
                                params.status.as_str(),
                                index + 1
                            );
                            alert = true;
                        }
                    }
                    if alert {
                        self.last_seen_status.clone_from(&self.status);
                        self.push_toast(
                            self.status.clone(),
                            ToastTone::Warning,
                            ATTENTION_TOAST_DISPLAY,
                        );
                        if self.bell {
                            self.ring = true;
                        }
                    }
                }
            }
            "hook.started" => {
                let Some(session_id) = notification
                    .params
                    .get("session_id")
                    .and_then(Value::as_str)
                else {
                    return;
                };
                let Some(hook_id) = notification.params.get("hook_id").and_then(Value::as_str)
                else {
                    return;
                };
                let plugin = notification
                    .params
                    .get("plugin")
                    .and_then(Value::as_str)
                    .unwrap_or("hook");
                let point = notification
                    .params
                    .get("point")
                    .and_then(Value::as_str)
                    .unwrap_or("hook");
                if let Some(view) = self
                    .views
                    .iter_mut()
                    .find(|view| view.session.id == session_id)
                {
                    view.live_hooks.push(LiveHookState {
                        hook_id: hook_id.to_string(),
                        plugin: plugin.to_string(),
                        point: point.to_string(),
                        started: Instant::now(),
                    });
                }
            }
            "hook.finished" => {
                let Some(session_id) = notification
                    .params
                    .get("session_id")
                    .and_then(Value::as_str)
                else {
                    return;
                };
                let Some(hook_id) = notification.params.get("hook_id").and_then(Value::as_str)
                else {
                    return;
                };
                if let Some(view) = self
                    .views
                    .iter_mut()
                    .find(|view| view.session.id == session_id)
                {
                    view.live_hooks.retain(|hook| hook.hook_id != hook_id);
                }
            }
            "session.event" => {
                if let Ok(event) = serde_json::from_value::<SessionEvent>(notification.params) {
                    let id = event.session_id.clone();
                    // Keep the worker strip current even when this session has
                    // no pane open.
                    self.note_worker_activity(&event);
                    // Any persisted event means the session was used, even if
                    // it is not currently open in a pane.
                    self.created_sessions.remove(&id);
                    // Child sessions are not always open as panes. Feed their
                    // events into the parent's subagent card even when the
                    // child has no view of its own.
                    if let Some(index) = self
                        .views
                        .iter()
                        .position(|view| view.subagents.contains_key(&id))
                    {
                        self.views[index].push_subagent_event(&id, event.clone());
                    }
                    let spawn_result = (event.kind == EventKind::ToolResult)
                        .then(|| {
                            serde_json::from_value::<ToolResultPayload>(event.payload.clone()).ok()
                        })
                        .flatten()
                        .filter(|payload| payload.tool == "spawn_agent");
                    let relevant = matches!(
                        event.kind,
                        EventKind::ToolResult
                            | EventKind::ApprovalRequired
                            | EventKind::ApprovalResolved
                            | EventKind::PatchProposed
                            | EventKind::PatchApplied
                            | EventKind::PatchRejected
                            | EventKind::PatchConflict
                    );
                    let relevant_input = matches!(
                        event.kind,
                        EventKind::InputRequired | EventKind::InputAnswered
                    );
                    // A card answered in another pane, session or client must
                    // leave the open inbox without a manual refresh. The event
                    // carries the id, so this works even when the owning session
                    // was never opened as a pane.
                    let resolved_card = match event.kind {
                        EventKind::ApprovalResolved => {
                            serde_json::from_value::<eix_core::ApprovalResolvedPayload>(
                                event.payload.clone(),
                            )
                            .ok()
                            .map(|payload| payload.approval_id)
                        }
                        EventKind::InputAnswered => serde_json::from_value::<
                            eix_core::InputAnsweredPayload,
                        >(event.payload.clone())
                        .ok()
                        .map(|payload| payload.input_id),
                        _ => None,
                    };
                    if let Some(card_id) = resolved_card {
                        self.dismiss_inbox_card(&card_id);
                    }
                    if event.kind == EventKind::UserMessage {
                        if let Ok(payload) =
                            serde_json::from_value::<UserMessagePayload>(event.payload.clone())
                        {
                            self.resolve_queued_prompt(&id, &payload.text);
                        }
                    }
                    let Some(view) = self.views.iter_mut().find(|view| view.session.id == id)
                    else {
                        return;
                    };
                    match event.kind {
                        EventKind::AssistantMessage => {
                            view.stream = None;
                            // The streamed reasoning is now a stored block;
                            // drop its live fold so the next step starts with
                            // an open live window again.
                            view.folds.remove(&FoldId::Live);
                            if let Ok(payload) = serde_json::from_value::<AssistantMessagePayload>(
                                event.payload.clone(),
                            ) {
                                if payload.cancelled {
                                    self.status = "cancelled".into();
                                }
                            }
                        }
                        EventKind::Error => {
                            if let Some(message) =
                                event.payload.get("message").and_then(Value::as_str)
                            {
                                self.error = Some(message.to_string());
                                self.status = "error".into();
                            }
                        }
                        EventKind::ContextCompacted => {
                            // Compaction is asynchronous now, so this is the
                            // completion signal. The transcript block is built
                            // separately from the same event.
                            view.compaction = None;
                            if let Ok(payload) = serde_json::from_value::<ContextCompactedPayload>(
                                event.payload.clone(),
                            ) {
                                let how = if payload.rolling {
                                    "automatically"
                                } else {
                                    "for this request"
                                };
                                self.status = format!(
                                    "context compacted {how} · {} messages summarized",
                                    payload.messages
                                );
                                self.error = None;
                            }
                        }
                        _ => {}
                    }
                    view.events.push(event);
                    view.events_rev = view.events_rev.wrapping_add(1);
                    if let Some(result) = spawn_result {
                        view.finish_subagent_by_call(&result.call_id, result.ok, &result.output);
                    }
                    if relevant {
                        self.reload_pending(&id);
                    }
                    if relevant_input {
                        self.reload_input(&id);
                    }
                }
            }
            "context.compacting" => {
                // The summary the model writes replaces the compacted range, so
                // it is shown while it is written instead of appearing as a
                // finished block seconds later.
                let Some(session_id) = notification.params["session_id"].as_str() else {
                    return;
                };
                let delta = notification.params["delta"].as_str().unwrap_or_default();
                if let Some(view) = self
                    .views
                    .iter_mut()
                    .find(|view| view.session.id == session_id)
                {
                    view.compaction
                        .get_or_insert_with(String::new)
                        .push_str(delta);
                }
            }
            "context.compact_failed" => {
                if let Some(session_id) = notification.params["session_id"].as_str() {
                    if let Some(view) = self
                        .views
                        .iter_mut()
                        .find(|view| view.session.id == session_id)
                    {
                        view.compaction = None;
                    }
                }
                // Automatic summaries are best-effort; the daemon logs them and
                // the turn continues. Only a user-requested compaction should
                // surface an error banner.
                if !notification.params["auto"].as_bool().unwrap_or(false) {
                    let message = notification.params["error"]
                        .as_str()
                        .unwrap_or("the summary model failed");
                    self.error = Some(format!("compaction failed: {message}"));
                    self.status = "compaction failed".into();
                }
            }
            "context.compact_skipped" => {
                // The summary was written but rejected for freeing too little,
                // so the block must not stay on screen as if it had replaced
                // anything.
                if let Some(session_id) = notification.params["session_id"].as_str() {
                    if let Some(view) = self
                        .views
                        .iter_mut()
                        .find(|view| view.session.id == session_id)
                    {
                        view.compaction = None;
                    }
                }
            }
            "agent.spawned" => {
                if let Ok(params) =
                    serde_json::from_value::<AgentSpawnedParams>(notification.params)
                {
                    if let Some(view) = self
                        .views
                        .iter_mut()
                        .find(|view| view.session.id == params.session_id)
                    {
                        view.upsert_subagent(params.agent_id, params.call_id, params.name.clone());
                        self.status = format!("sub-agent {} started", params.name);
                    }
                }
            }
            "agent.completed" => {
                if let Ok(params) =
                    serde_json::from_value::<AgentCompletedParams>(notification.params)
                {
                    if let Some(view) = self
                        .views
                        .iter_mut()
                        .find(|view| view.session.id == params.session_id)
                    {
                        view.complete_subagent(
                            &params.agent_id,
                            &params.call_id,
                            &params.name,
                            params.ok,
                            params.result,
                            params.error,
                        );
                        self.status = if params.ok {
                            format!("sub-agent {} finished", params.name)
                        } else {
                            format!("sub-agent {} failed", params.name)
                        };
                    }
                }
            }
            "agent.stopped" => {
                if let Ok(params) =
                    serde_json::from_value::<AgentStoppedParams>(notification.params)
                {
                    let label = params.reason.unwrap_or_else(|| "stopped by request".into());
                    self.status = format!("sub-agent {}: {label}", params.agent_id);
                }
            }
            "agent.lock" => {
                if let Ok(params) = serde_json::from_value::<AgentLockParams>(notification.params) {
                    // Observability only: the daemon grants the lock, this just
                    // explains why two children do not write at the same time.
                    let name = if params.name.is_empty() {
                        "sub-agent"
                    } else {
                        params.name.as_str()
                    };
                    self.status = if params.acquired {
                        format!("sub-agent {name} is writing ({})", params.tool)
                    } else {
                        format!("sub-agent {name} released the workspace")
                    };
                }
            }
            "tool.approval_queued" => {
                if let Ok(params) =
                    serde_json::from_value::<ApprovalQueuedParams>(notification.params)
                {
                    self.status = format!("approval queued: {}", params.summary);
                }
            }
            "message.delta" | "reasoning.delta" => {
                let reasoning = notification.method == "reasoning.delta";
                if let Ok(delta) = serde_json::from_value::<DeltaParams>(notification.params) {
                    // A worker with no pane still streams; keep its tile live
                    // before the view lookup below drops the delta.
                    self.note_worker_delta(&delta.session_id, reasoning, &delta.delta);
                    // Children usually have no pane of their own, but their
                    // thinking belongs in the parent's card. Fall through so
                    // an open child pane still updates its own stream.
                    if let Some(index) = self
                        .views
                        .iter()
                        .position(|view| view.subagents.contains_key(&delta.session_id))
                    {
                        self.views[index].push_subagent_delta(
                            &delta.session_id,
                            &delta.turn_id,
                            reasoning,
                            &delta.delta,
                        );
                    }
                    let Some(view) = self
                        .views
                        .iter_mut()
                        .find(|view| view.session.id == delta.session_id)
                    else {
                        return;
                    };
                    if self.status.starts_with("retrying ") {
                        self.status = "running".into();
                    }
                    // Output from a new attempt means the backoff is over.
                    self.retries.remove(&delta.session_id);
                    let mut answer_started = false;
                    match &mut view.stream {
                        Some(stream) if stream.turn_id == delta.turn_id => {
                            if !reasoning && stream.text.is_empty() {
                                answer_started = true;
                            }
                            let target = if reasoning {
                                &mut stream.reasoning
                            } else {
                                &mut stream.text
                            };
                            target.push_str(&delta.delta);
                        }
                        Some(_) => {
                            // Deltas from a superseded turn; ignore them.
                        }
                        None => {
                            let mut stream = StreamState::new(delta.turn_id);
                            if reasoning {
                                stream.reasoning.push_str(&delta.delta);
                            } else {
                                stream.text.push_str(&delta.delta);
                                answer_started = true;
                            }
                            view.stream = Some(stream);
                        }
                    }
                    if answer_started {
                        // Thinking is over once the answer starts; clear the
                        // live fold so the block collapses automatically.
                        view.folds.remove(&FoldId::Live);
                    }
                }
            }
            "message.reset" => {
                if let Ok(reset) = serde_json::from_value::<TurnRef>(notification.params) {
                    if let Some(index) = self
                        .views
                        .iter()
                        .position(|view| view.subagents.contains_key(&reset.session_id))
                    {
                        self.views[index]
                            .clear_subagent_reasoning(&reset.session_id, &reset.turn_id);
                    }
                    if let Some(view) = self
                        .views
                        .iter_mut()
                        .find(|view| view.session.id == reset.session_id)
                    {
                        if view
                            .stream
                            .as_ref()
                            .is_some_and(|stream| stream.turn_id == reset.turn_id)
                        {
                            view.stream = None;
                            view.folds.remove(&FoldId::Live);
                        }
                    }
                }
            }
            "turn.retrying" => {
                if let Ok(retry) = serde_json::from_value::<TurnRetrying>(notification.params) {
                    if let Some(index) = self
                        .views
                        .iter()
                        .position(|view| view.subagents.contains_key(&retry.session_id))
                    {
                        self.views[index]
                            .clear_subagent_reasoning(&retry.session_id, &retry.turn_id);
                    }
                    if let Some(view) = self
                        .views
                        .iter_mut()
                        .find(|view| view.session.id == retry.session_id)
                    {
                        if view
                            .stream
                            .as_ref()
                            .is_some_and(|stream| stream.turn_id == retry.turn_id)
                        {
                            view.stream = None;
                            view.folds.remove(&FoldId::Live);
                        }
                    }
                    let delay = retry.delay_ms as f64 / 1000.0;
                    let reason = truncate(&retry.reason, 80);
                    let kind = match retry.kind.as_str() {
                        "rate_limited" => "rate limited · ",
                        "empty_response" => "empty response · ",
                        "transient" => "upstream error · ",
                        _ => "",
                    };
                    self.error = None;
                    // `max_attempts == 0` marks the extended recovery phase,
                    // where there is no fixed denominator worth showing.
                    let progress = if retry.max_attempts == 0 {
                        format!("retrying {}", retry.attempt)
                    } else {
                        format!("retrying {}/{}", retry.attempt, retry.max_attempts)
                    };
                    self.status = if reason.is_empty() {
                        format!("{kind}{progress} in {delay:.1}s")
                    } else {
                        format!("{kind}{progress} in {delay:.1}s: {reason}")
                    };
                    // The status line is invisible for retries (no warning
                    // toast, no bar segment), so the wait is surfaced as a
                    // banner at the foot of the pane instead: it must be
                    // readable while nothing else is happening, it must not
                    // enter the transcript, and it needs no confirmation.
                    self.retries.insert(
                        retry.session_id.clone(),
                        RetryBanner {
                            kind: retry.kind.clone(),
                            attempt: retry.attempt,
                            max_attempts: retry.max_attempts,
                            delay: Duration::from_millis(retry.delay_ms),
                            resume_at: Instant::now() + Duration::from_millis(retry.delay_ms),
                            reason: retry.reason.clone(),
                        },
                    );
                }
            }
            "tool.approval_required" => {
                if let Ok(params) = serde_json::from_value::<ApprovalParams>(notification.params) {
                    let is_focused = self
                        .views
                        .get(self.focused)
                        .is_some_and(|view| view.session.id == params.session_id);
                    let policy = self
                        .views
                        .iter()
                        .find(|view| view.session.id == params.session_id)
                        .map(|view| view.session.interrupt)
                        .unwrap_or_default();
                    // A `never` policy must not move the cursor, scroll a pane
                    // or take the keyboard: the card still exists, it just
                    // waits for the user to come to it.
                    let interrupt = policy.may_interrupt(is_focused);
                    if interrupt {
                        self.keep_follow_for_card(&params.session_id);
                        if is_focused {
                            // The turn is blocked on the card; let j/k/Enter drive
                            // it without first leaving the prompt.
                            self.focus = Focus::Transcript;
                            if self.bell {
                                self.ring = true;
                            }
                        }
                        self.status = format!("approval needed: {}", params.summary);
                    }
                    let mut summary = if matches!(params.tool.as_str(), "exec_command") {
                        params
                            .arguments
                            .get("cmd")
                            .or_else(|| params.arguments.get("command"))
                            .and_then(serde_json::Value::as_str)
                            .map(|command| format!("$ {command}"))
                            .unwrap_or(params.summary)
                    } else {
                        params.summary
                    };
                    let risk = params.risk.to_ascii_uppercase();
                    if !risk.is_empty() {
                        summary = format!("[{risk}] {summary}");
                    }
                    for reason in &params.reasons {
                        summary.push_str(&format!("\n{reason}"));
                    }
                    if !params.risk_categories.is_empty() {
                        summary.push_str(&format!("\nrisk: {}", params.risk_categories.join(", ")));
                    }
                    if !params.sandbox.is_empty() {
                        summary.push_str(&format!("\nsandbox: {}", params.sandbox));
                    }
                    if let Some(rule) = params.rule.as_deref() {
                        summary.push_str(&format!("\nrule: {rule} ({})", params.rule_source));
                    }
                    if let Some(justification) = params.justification.as_deref() {
                        summary.push_str(&format!("\nwhy: {justification}"));
                    }
                    if !params.scopes.is_empty() {
                        summary.push_str(&format!("\nscopes: {}", params.scopes.join(", ")));
                    }
                    if !params.allow_always {
                        summary.push_str(NO_ALWAYS_MARKER);
                    }
                    self.approval_rev = self.approval_rev.wrapping_add(1);
                    self.approvals.insert(
                        params.session_id,
                        PendingApproval {
                            kind: PendingKind::Tool,
                            approval_id: params.approval_id,
                            call_id: params.call_id,
                            tool: params.tool,
                            summary,
                            selected: vec![true; params.hunks.len()],
                            path: params
                                .arguments
                                .get("path")
                                .and_then(serde_json::Value::as_str)
                                .map(str::to_string),
                            diff: params.diff,
                            hunks: params.hunks,
                            cursor: 0,
                            diagnostics: params.diagnostics,
                        },
                    );
                }
            }
            "input.required" => {
                if let Ok(params) = serde_json::from_value::<InputParams>(notification.params) {
                    let is_focused = self
                        .views
                        .get(self.focused)
                        .is_some_and(|view| view.session.id == params.session_id);
                    let policy = self
                        .views
                        .iter()
                        .find(|view| view.session.id == params.session_id)
                        .map(|view| view.session.interrupt)
                        .unwrap_or_default();
                    // A question blocks its turn the same way an approval does,
                    // so it follows the same policy instead of always jumping.
                    if policy.may_interrupt(is_focused) {
                        self.keep_follow_for_card(&params.session_id);
                        if is_focused {
                            self.focus = Focus::Transcript;
                            if self.bell {
                                self.ring = true;
                            }
                        }
                        self.status = params
                            .questions
                            .first()
                            .map(|question| format!("question: {}", truncate(&question.header, 40)))
                            .unwrap_or_else(|| "question".to_string());
                    }
                    self.inputs.insert(
                        params.session_id,
                        PendingInput::new(params.input_id, params.call_id, params.questions),
                    );
                }
            }
            "patch.proposed" => {
                if let Ok(params) =
                    serde_json::from_value::<PatchProposedParams>(notification.params)
                {
                    if let Some(view) = self
                        .views
                        .iter_mut()
                        .find(|view| view.session.id == params.session_id)
                    {
                        view.follow = true;
                    }
                    self.status = format!("patch staged: {}", params.path);
                    self.reload_pending(&params.session_id);
                }
            }
            "model.updated" => {
                if let Some(model) = notification.params["model"].as_str() {
                    if let Some(hello) = self.hello.as_mut() {
                        hello.model = model.to_string();
                    }
                    let message = format!("default model → {model}");
                    self.status = message.clone();
                    self.push_toast(message, ToastTone::Success, RELOAD_TOAST_DISPLAY);
                }
            }
            "config.reloaded" => {
                if let Some(value) = notification.params["max_parallel_subagents"]
                    .as_u64()
                    .map(|value| value as usize)
                {
                    self.subagent_concurrency = value;
                }
                self.status = "config reloaded".into();
            }
            "config.error" => {
                let error = notification.params["error"]
                    .as_str()
                    .unwrap_or("invalid config");
                self.config_problem = Some(error.to_string());
                self.status = "config error".into();
            }
            "config.warning" => {
                let message = notification.params["message"]
                    .as_str()
                    .unwrap_or("a setting was ignored");
                self.config_problem = Some(message.to_string());
                self.status = "config warning".into();
            }
            // A background crawl finished after a stale catalog was served.
            // Replace the rows without reopening the picker or resetting the
            // cursor the user is moving.
            "model.catalog" => {
                let models = notification
                    .params
                    .get("models")
                    .and_then(|value| serde_json::from_value(value.clone()).ok())
                    .unwrap_or_default();
                let warnings = notification
                    .params
                    .get("warnings")
                    .and_then(|value| serde_json::from_value(value.clone()).ok())
                    .unwrap_or_default();
                self.apply_model_catalog(models, warnings, false);
            }
            "patch.applied" | "patch.rejected" | "patch.conflict" => {
                if let Ok(params) =
                    serde_json::from_value::<PatchOutcomeParams>(notification.params)
                {
                    let message = match notification.method.as_str() {
                        "patch.applied" => format!("patch applied: {}", params.path),
                        "patch.rejected" => format!("patch rejected: {}", params.path),
                        _ => format!("patch conflict: {}", params.path),
                    };
                    self.status = message;
                    self.reload_pending(&params.session_id);
                    self.close_diff_view_for(&params.session_id);
                }
            }
            "tool.completed" => {
                if let Ok(params) = serde_json::from_value::<ToolCompleted>(notification.params) {
                    let matches_completed =
                        self.approvals
                            .get(&params.session_id)
                            .is_some_and(|pending| {
                                pending.kind == PendingKind::Tool
                                    && (params.call_id.is_empty()
                                        || pending.call_id == params.call_id)
                            });
                    if matches_completed {
                        self.reload_pending(&params.session_id);
                        self.close_diff_view_for(&params.session_id);
                    }
                    if self.inputs.get(&params.session_id).is_some_and(|pending| {
                        params.call_id.is_empty() || pending.call_id == params.call_id
                    }) {
                        self.inputs.remove(&params.session_id);
                        if !self.card_open_for(&params.session_id) {
                            self.restore_follow_after_card(&params.session_id);
                        }
                    }
                }
            }
            "turn.metrics" => {
                if let Ok(metrics) = serde_json::from_value::<TurnMetrics>(notification.params) {
                    if !metrics.turn_id.is_empty() {
                        self.turn_metrics.insert(metrics.turn_id.clone(), metrics);
                    }
                }
            }
            "turn.completed" => {
                if let Ok(done) = serde_json::from_value::<TurnCompleted>(notification.params) {
                    let metrics = self.turn_metrics.remove(&done.turn_id);
                    // A blocking approval belongs to the finished turn; a staged
                    // patch survives until the user decides.
                    if self
                        .approvals
                        .get(&done.session_id)
                        .is_some_and(|pending| pending.kind == PendingKind::Tool)
                    {
                        self.reload_pending(&done.session_id);
                        self.close_diff_view_for(&done.session_id);
                    }
                    // A question cannot outlive its turn.
                    self.inputs.remove(&done.session_id);
                    if !self.card_open_for(&done.session_id) {
                        self.restore_follow_after_card(&done.session_id);
                    }
                    // The step the tile showed ended with the turn.
                    self.worker_activity.remove(&done.session_id);
                    // Nor can a backoff: the turn is over, so no attempt is
                    // waiting any more.
                    self.retries.remove(&done.session_id);
                    let Some(index) = self
                        .views
                        .iter()
                        .position(|view| view.session.id == done.session_id)
                    else {
                        return;
                    };
                    if let Some(stream) = &self.views[index].stream {
                        if stream.turn_id != done.turn_id {
                            return;
                        }
                    }
                    // A completed turn in a background pane stays marked until
                    // the user focuses that pane; a cancelled or failed turn is
                    // covered by the attention marker instead.
                    let finished = done.error.is_none() && !done.cancelled;
                    if finished {
                        let duration_ms = done
                            .duration_ms
                            .max(metrics.as_ref().map_or(0, |item| item.duration_ms));
                        let rounds = done
                            .rounds
                            .max(metrics.as_ref().map_or(0, |item| item.rounds));
                        let tool_calls = metrics.as_ref().map_or(0, |item| item.tool_calls);
                        let tokens = metrics.as_ref().map_or(0, |item| item.tokens);
                        if duration_ms > 0
                            || rounds > 0
                            || tool_calls > 0
                            || tokens > 0
                            || done.cost.is_some()
                        {
                            let footer = transcript::TurnFooter {
                                duration_ms,
                                rounds,
                                tool_calls,
                                tokens,
                                cost: done.cost,
                            };
                            let last_assistant = self.views[index]
                                .events
                                .iter()
                                .rev()
                                .find(|event| event.kind == EventKind::AssistantMessage)
                                .map(|event| event.seq);
                            if let Some(seq) = last_assistant {
                                self.views[index].completions.insert(seq, footer);
                                self.views[index].completions_rev =
                                    self.views[index].completions_rev.wrapping_add(1);
                            }
                        }
                    }
                    let background = index != self.focused;
                    self.views[index].stream = None;
                    self.views[index].folds.remove(&FoldId::Live);
                    if let Some(error) = done.error {
                        self.error = Some(error);
                        self.status = "error".into();
                        // The prompt was cleared on submit; restore the draft so
                        // a provider failure does not lose it.
                        self.restore_pending_draft(&done.session_id);
                    } else if done.cancelled {
                        self.status = "cancelled".into();
                    } else {
                        self.status = turn_summary(&done);
                        self.clear_pending_draft(&done.session_id);
                    }
                    if finished && background {
                        self.views[index].unread = true;
                    }
                }
            }
            "process.started" => {
                if let Ok(info) = serde_json::from_value::<ProcessInfo>(notification.params) {
                    if self
                        .views
                        .iter()
                        .any(|view| view.session.id == info.session_id)
                    {
                        self.status =
                            format!("process {} started: {}", short_id(&info.id), info.command);
                    }
                    if let Some(view) = &self.process_view {
                        if view.session_id == info.session_id {
                            let session_id = view.session_id.clone();
                            let _ = tx.send(Command::ProcessList { session_id });
                        }
                    }
                }
            }
            "process.output" => {
                if let Ok(params) =
                    serde_json::from_value::<ProcessChunkParams>(notification.params)
                {
                    if let Some(view) = &mut self.process_view {
                        if view.session_id == params.session_id {
                            view.append(&params.process_id, &params.chunk);
                        }
                    }
                }
            }
            "process.exited" => {
                if let Ok(params) =
                    serde_json::from_value::<ProcessExitedParams>(notification.params)
                {
                    let status = params.status;
                    if self
                        .views
                        .iter()
                        .any(|view| view.session.id == params.session_id)
                    {
                        self.status = format!(
                            "process {} {}{}",
                            short_id(&params.process_id),
                            status.as_str(),
                            params
                                .exit_code
                                .map(|code| format!(" ({code})"))
                                .unwrap_or_default()
                        );
                    }
                    if let Some(view) = &mut self.process_view {
                        if view.session_id == params.session_id {
                            view.mark_exited(&params.process_id, status, params.exit_code);
                            if view.selected().map(|process| process.id.as_str())
                                == Some(params.process_id.as_str())
                            {
                                let _ = tx.send(Command::ProcessOutput {
                                    process_id: params.process_id,
                                });
                            }
                        }
                    }
                }
            }
            "btw.delta" => {
                if let Ok(params) = serde_json::from_value::<BtwDeltaParams>(notification.params) {
                    if let Some(btw) = self.btw.as_mut() {
                        if btw.session_id == params.session_id
                            && (btw.btw_id.is_empty() || btw.btw_id == params.btw_id)
                        {
                            btw.text.push_str(&params.delta);
                        }
                    }
                }
            }
            "btw.completed" => {
                if let Ok(params) =
                    serde_json::from_value::<BtwCompletedParams>(notification.params)
                {
                    if let Some(btw) = self.btw.as_mut() {
                        if btw.session_id == params.session_id
                            && (btw.btw_id.is_empty() || btw.btw_id == params.btw_id)
                        {
                            if !params.text.is_empty() {
                                btw.text = params.text;
                            }
                            btw.done = true;
                            self.status = match params.error.as_deref() {
                                Some(error) => {
                                    btw.error = Some(error.to_string());
                                    "side question failed".into()
                                }
                                None => "side question answered · Esc to close".into(),
                            };
                        }
                    }
                }
            }
            "memory.suggested" => {
                let Some(text) = notification.params.get("text").and_then(Value::as_str) else {
                    return;
                };
                let session_id = notification
                    .params
                    .get("session_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let source = notification
                    .params
                    .get("source")
                    .and_then(Value::as_str)
                    .unwrap_or("sub-agent");
                if text.trim().is_empty() {
                    return;
                }
                self.memory_suggestion = Some(MemorySuggestion {
                    session_id: session_id.to_string(),
                    text: text.to_string(),
                    source: source.to_string(),
                });
                self.status = format!("{source} suggested a memory note · y keep · n discard");
            }
            "stream.lagged" => {
                // The broadcast queue overflowed, so this pane may be missing
                // events. Ask for only the delta after its newest stored seq;
                // a full re-attach would discard the rendered transcript.
                for view in &self.views {
                    if view.events.is_empty() {
                        // An attach is still in flight; it carries the tail.
                        continue;
                    }
                    let after_seq = view.events.iter().map(|event| event.seq).max().unwrap_or(0);
                    let _ = tx.send(Command::Resync {
                        session_id: view.session.id.clone(),
                        after_seq,
                    });
                }
                if let Some(skipped) = notification.params.get("skipped") {
                    self.status = format!("dropped {skipped} notifications · resyncing");
                } else {
                    self.status = "dropped notifications · resyncing".into();
                }
            }
            // Dictation arrives as events rather than as a request result, so a
            // finished utterance is pasted at the cursor like any other text.
            // Hypotheses only preview: the buffer is written by `asr.final`, so
            // a revised partial never leaves duplicated words behind.
            "asr.partial" => {
                let Some(utterance_id) = notification
                    .params
                    .get("utterance_id")
                    .and_then(Value::as_str)
                else {
                    return;
                };
                if !self.voice_utterances.iter().any(|id| id == utterance_id) {
                    return;
                }
                let text = notification
                    .params
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .trim()
                    .to_string();
                if text.is_empty() {
                    return;
                }
                let stable = notification
                    .params
                    .get("stable_len")
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as usize;
                // `stable_len` may count bytes; the renderer slices by char.
                let stable = (0..=stable.min(text.len()))
                    .rev()
                    .find(|i| text.is_char_boundary(*i))
                    .unwrap_or(0);
                self.voice_preview = Some((text, stable));
            }
            "asr.final" => {
                self.voice_preview = None;
                let text = notification
                    .params
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .trim();
                let interim = notification
                    .params
                    .get("interim")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let refined = notification
                    .params
                    .get("refined")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                // The daemon broadcasts every `asr.final` to every client, so
                // only an utterance this prompt started may write into it.
                let utterance_id = notification
                    .params
                    .get("utterance_id")
                    .and_then(Value::as_str);
                // The rewrite arrives as a second final for an utterance whose
                // raw text is already at the cursor: swap that text rather
                // than appending a duplicate paragraph.
                if refined {
                    let Some(id) = utterance_id else { return };
                    let Some(inserted) = self.voice_inserted.remove(id) else {
                        return;
                    };
                    let mut buffer = self.input.text();
                    if let Some(rest) = buffer.strip_suffix(&inserted) {
                        buffer.truncate(rest.trim_end().len());
                        buffer.push_str(text);
                        self.input.set_text(&buffer);
                        self.status = "voice: transcript refined".into();
                    }
                    return;
                }
                let Some(position) = self
                    .voice_utterances
                    .iter()
                    .position(|id| utterance_id.is_some_and(|other| other == id))
                else {
                    return;
                };
                // A cancelled or failed utterance ends with an interim final
                // carrying no text. Nothing will be inserted for it, so it
                // stops being awaited here as well.
                if !interim || text.is_empty() {
                    self.voice_utterances.remove(position);
                }
                if text.is_empty() {
                    // Nothing to insert, but this may have been the last
                    // transcript of a closed dictation, and the single rewrite
                    // still owes the draft a pass.
                    self.refine_dictation(tx);
                    return;
                }
                self.focus = Focus::Input;
                let spacer = (!self.input.is_empty()).then_some(" ");
                let inserted = format!("{}{text}", spacer.unwrap_or_default());
                self.input.insert_text(&inserted);
                if !interim {
                    if !self.voice_dictation.is_empty() {
                        self.voice_dictation.push(' ');
                    }
                    self.voice_dictation.push_str(text);
                }
                if let Some(id) = utterance_id {
                    self.voice_inserted.insert(id.to_string(), inserted);
                }
                self.status = if interim {
                    "voice: partial transcript inserted".into()
                } else {
                    "voice: transcript inserted".into()
                };
                // Capture may already have stopped while this transcript was
                // in flight; that was the last one, so the dictation is whole
                // and the single rewrite pass can run.
                self.refine_dictation(tx);
            }
            "asr.error" => {
                self.voice_preview = None;
                // A failed utterance never produces a transcript, so stop
                // waiting for it; otherwise the id would block nothing but
                // linger in the status line.
                if let Some(utterance_id) = notification
                    .params
                    .get("utterance_id")
                    .and_then(Value::as_str)
                {
                    self.voice_utterances.retain(|id| id != utterance_id);
                }
                let message = notification
                    .params
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("speech recognition failed")
                    .to_string();
                self.error = Some(message);
                self.status = "voice failed".into();
                // The failed utterance is no longer awaited, so this may have
                // been the last one of a closed dictation.
                self.refine_dictation(tx);
            }
            _ => {}
        }
    }
}
