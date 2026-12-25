use super::*;

/// The stored `user_message` payload for a prompt.
///
/// Both store sites (a fresh turn and a steering delta) build it here so the
/// provenance that the coordinator wake set on `SubmitParams` cannot be
/// dropped on one path and kept on the other.
pub(super) fn user_message_payload(
    text: String,
    images: Vec<eix_core::ImageAttachment>,
    origin: Option<String>,
) -> Value {
    payload(&UserMessagePayload {
        text,
        images,
        origin,
    })
}

impl Daemon {
    pub(super) async fn submit(self: &Arc<Self>, params: SubmitParams) -> Result<SubmitResult> {
        self.submit_inner(params, false).await
    }

    /// Submit a prompt, or queue it when the session's turn is still running.
    ///
    /// The daemon owns this queue so that a client racing the turn boundary
    /// gets its prompt accepted instead of a `busy` error it has to retry.
    /// Queued prompts keep only their inputs: permissions, worktree and
    /// context are resolved when the turn actually starts.
    pub(super) async fn submit_or_queue(
        self: &Arc<Self>,
        params: SubmitParams,
    ) -> Result<SubmitResult> {
        let session_id = params.session_id.clone();
        if self.turns.lock().await.contains_key(&session_id) {
            return self.enqueue_prompt(params).await;
        }
        match self.submit_inner(params.clone(), false).await {
            Ok(result) => Ok(result),
            Err(err) => {
                // Only a turn that started between the check above and the
                // claim inside `submit_inner` is queued. Other errors (active
                // integration, bad images, ...) keep their failure.
                let racing = self.turns.lock().await.contains_key(&session_id);
                if racing && is_busy_error(&err) {
                    self.enqueue_prompt(params).await
                } else {
                    Err(err)
                }
            }
        }
    }

    /// Cancel a session's running turn and drop prompts queued behind it.
    /// Returns true when something was actually cancelled or dropped, so a
    /// caller can distinguish "stopped" from "was already idle".
    pub(super) async fn cancel_turn(&self, session_id: &str) -> Result<bool> {
        let flag = self.turns.lock().await.get(session_id).cloned();
        // Cancelling also discards prompts queued behind the running turn, so
        // the result reflects both.
        let dropped = self.store.clear_queued_async(session_id).await?;
        let cancelled = flag.is_some() || dropped > 0;
        if let Some(flag) = flag {
            flag.cancel();
        }
        if cancelled {
            self.pause_active_goal(session_id, "Stopped by the user");
        }
        if dropped > 0 {
            // Other clients may be showing "queued"; tell them the queue is
            // gone instead of leaving them waiting.
            self.emit_value(
                "prompt.cancelled",
                json!({
                    "session_id": session_id,
                    "dropped": dropped,
                }),
            );
        }
        // Unblock a turn waiting on approval; it will notice the flag. Both the
        // visible card and any queued sub-agent requests are dropped, so a
        // cancelled turn cannot leave a child waiting.
        self.clear_approvals(session_id, "turn cancelled").await;
        // Drop a pending question; the waiting tool sees a closed channel and
        // reports that the user did not answer.
        self.inputs.lock().await.remove(session_id);
        Ok(cancelled)
    }

    /// Send a message to a sub-agent session. The message is tagged with its
    /// sender so the child can tell it apart from a person typing, and it goes
    /// through the normal queue so a busy turn folds it in instead of racing
    /// the model.
    pub(super) async fn message_agent(
        self: &Arc<Self>,
        params: eix_core::AgentMessageParams,
    ) -> Result<eix_core::AgentMessageResult> {
        let target = self.require_session(&params.agent_id)?;
        if target.origin != SessionOrigin::Agent {
            return Err(rpc(
                "invalid_params",
                "agent.message targets a sub-agent session, not a regular session",
            ));
        }
        let message = params.message.trim();
        if message.is_empty() {
            return Err(rpc("invalid_params", "message must not be empty"));
        }
        let text = format!(
            "<agent-message from=\"{}\">\n{message}\n</agent-message>",
            params.from.as_deref().unwrap_or("client")
        );
        let result = self
            .submit_or_queue(SubmitParams {
                session_id: params.agent_id,
                text,
                images: Vec::new(),
                origin: Some("agent".into()),
            })
            .await?;
        Ok(eix_core::AgentMessageResult {
            queued: result.queued,
        })
    }

    /// Stop one sub-agent. The session must really be an agent: `agent.stop` is
    /// the explicit sibling of `prompt.cancel`, not a way to stop a person's
    /// session through an agent-shaped API.
    pub(super) async fn stop_agent(
        &self,
        params: eix_core::AgentStopParams,
    ) -> Result<eix_core::AgentStopResult> {
        let target = self.require_session(&params.agent_id)?;
        if target.origin != SessionOrigin::Agent {
            return Err(rpc(
                "invalid_params",
                "agent.stop targets a sub-agent session, not a regular session",
            ));
        }
        let stopped = self.cancel_turn(&params.agent_id).await?;
        if stopped {
            self.emit_value(
                "agent.stopped",
                json!({
                    "session_id": target.parent_id,
                    "agent_id": params.agent_id,
                    "reason": params.reason,
                }),
            );
        }
        Ok(eix_core::AgentStopResult { stopped })
    }

    pub(super) async fn enqueue_prompt(
        self: &Arc<Self>,
        params: SubmitParams,
    ) -> Result<SubmitResult> {
        let text = params.text.trim().to_string();
        if text.is_empty() && params.images.is_empty() {
            return Err(rpc("invalid_params", "prompt must not be empty"));
        }
        let session = self.require_session(&params.session_id)?;
        // The store is the queue: a daemon restart picks the prompt up again
        // instead of dropping work the user already handed over.
        let position = self
            .store
            .push_queued_with_origin_async(
                &session.id,
                &text,
                &params.images,
                false,
                params.origin.as_deref(),
            )
            .await?;
        self.emit_value(
            "prompt.queued",
            json!({
                "session_id": session.id,
                "position": position,
                // The running turn folds this in at its next step instead of
                // waiting for the turn to end.
                "steering": true,
            }),
        );
        Ok(SubmitResult {
            session,
            turn_id: String::new(),
            queued: true,
        })
    }

    /// Remove and return the next queued prompt for `session_id`.
    /// Remove and return the next queued prompt for `session_id`.
    pub(super) async fn take_queued(&self, session_id: &str) -> Option<QueuedPromptRow> {
        match self.store.take_queued_async(session_id).await {
            Ok(prompt) => prompt,
            Err(err) => {
                crate::log_error!(
                    "eixd: cannot read the queue for {session_id}: {}",
                    redact(&format!("{err:#}"))
                );
                None
            }
        }
    }

    /// Put a prompt back at the head of `session_id`'s queue after a lost race
    /// or a failed start, so the next taker sees it again.
    pub(super) async fn requeue_front(&self, session_id: &str, prompt: &QueuedPromptRow) {
        if let Err(err) = self
            .store
            .push_queued_with_origin_async(
                session_id,
                &prompt.text,
                &prompt.images,
                true,
                prompt.origin.as_deref(),
            )
            .await
        {
            crate::log_error!(
                "eixd: cannot requeue a prompt for {session_id}: {}",
                redact(&format!("{err:#}"))
            );
        }
    }

    /// Record prompts that arrived while a turn was running as user input for
    /// that turn. Returns how many were folded in, so the caller knows whether
    /// another round is needed.
    ///
    /// Queued prompts are raw (`text` + image paths) exactly like a fresh
    /// submit, so they go through the same image loading. A prompt whose
    /// images cannot be read is reported with `prompt.failed` instead of
    /// failing the turn that is already in progress.
    pub(super) async fn drain_steered_prompts(
        &self,
        session_id: &str,
        turn_id: &str,
    ) -> Result<usize> {
        let session = self.require_session(session_id)?;
        let mut drained = 0;
        let mut user_steered = false;
        while let Some(prompt) = self.take_queued(session_id).await {
            let relay = prompt.origin.as_deref() == Some("relay");
            let config = self.config.load();
            let images =
                match load_images(&session.cwd, config.as_ref(), &prompt.images, &self.blobs).await
                {
                    Ok(images) => images,
                    Err(err) => {
                        self.emit_value(
                            "prompt.failed",
                            json!({
                                "session_id": session_id,
                                "error": format!("{err:#}"),
                            }),
                        );
                        continue;
                    }
                };
            let event = self
                .store
                .append_event_async(
                    session_id,
                    EventKind::UserMessage,
                    // A steered prompt keeps its provenance so a synthetic goal
                    // continuation stays distinguishable from a person typing.
                    user_message_payload(prompt.text, images, prompt.origin),
                )
                .await?;
            self.emit_event(&event);
            // A relay prompt is still automatic reporting; anything else is a
            // user instruction (or a goal wake) that needs normal tool access.
            user_steered |= !relay;
            drained += 1;
        }
        if drained > 0 {
            // A user message that joined a report-only relay turn turns it
            // into a normal turn: the instructions must be able to route work
            // and inspect the board instead of being refused as verification.
            if user_steered {
                if let Ok(mut turns) = self.report_only_turns.lock() {
                    if turns
                        .get(session_id)
                        .is_some_and(|marked| marked == turn_id)
                    {
                        turns.remove(session_id);
                    }
                }
            }
            self.emit_value(
                "prompt.steered",
                json!({
                    "session_id": session_id,
                    "turn_id": turn_id,
                    "count": drained,
                }),
            );
        }
        Ok(drained)
    }

    /// Start queued prompts in order. Runs each turn to completion before
    /// taking the next one, so a session never has two turns at once. A
    /// prompt that fails to start is reported and skipped so one bad item
    /// cannot strand the rest; losing a race to another submit puts it back
    /// at the head of the queue instead.
    pub(super) async fn pump_queued(self: &Arc<Self>, session_id: &str) {
        // Bounded retries for the window where the turn that beat us ends
        // after we lost the claim but before it drains the queue.
        let mut busy_retries = 0u8;
        loop {
            let Some(prompt) = self.take_queued(session_id).await else {
                return;
            };
            if self.require_session(session_id).is_err() {
                // The session was deleted; drop the rest of its queue.
                if let Err(err) = self.store.clear_queued_async(session_id).await {
                    crate::log_warn!(
                        "eixd: cannot drop the queue of deleted session {session_id}: {err:#}"
                    );
                }
                return;
            }
            let params = SubmitParams {
                session_id: session_id.to_string(),
                text: prompt.text.clone(),
                images: prompt.images.clone(),
                origin: prompt.origin.clone(),
            };
            match self.start_turn(params, false).await {
                Ok((session, turn_id, cancel)) => {
                    busy_retries = 0;
                    Arc::clone(self).run_turn(session.id, turn_id, cancel).await;
                }
                Err(err) if is_busy_error(&err) => {
                    if self.turns.lock().await.contains_key(session_id) {
                        // Another submit claimed the session first. Leave the
                        // prompt for the turn that won; it drains the queue
                        // when it ends.
                        self.requeue_front(session_id, &prompt).await;
                        return;
                    }
                    if busy_retries >= 2 {
                        // Not a turn: an active integration (queued, rebasing,
                        // testing, ...) will not clear by itself, so report it
                        // instead of retrying forever.
                        busy_retries = 0;
                        self.emit_value(
                            "prompt.failed",
                            json!({
                                "session_id": session_id,
                                "error": format!("{err:#}"),
                            }),
                        );
                        continue;
                    }
                    // The winning turn finished between its claim and this
                    // check and may already have drained the queue. Put the
                    // prompt back at the head and retry at once instead of
                    // dropping it; if a new turn claimed the session in the
                    // meantime, the check above parks it for that turn.
                    busy_retries += 1;
                    self.requeue_front(session_id, &prompt).await;
                    tokio::task::yield_now().await;
                    continue;
                }
                Err(err) => {
                    busy_retries = 0;
                    self.emit_value(
                        "prompt.failed",
                        json!({
                            "session_id": session_id,
                            "error": format!("{err:#}"),
                        }),
                    );
                }
            }
        }
    }

    /// `internal` repair turns keep the integration state in `repairing`
    /// instead of resetting it to `pending` like a normal user prompt.
    ///
    /// Returns the claimed turn without running it, so both the RPC path and
    /// the daemon queue can start the same turn. Keeping the spawn out of
    /// this future lets the queue drain loop await a turn without creating a
    /// recursive `Send` bound.
    pub(super) async fn start_turn(
        self: &Arc<Self>,
        params: SubmitParams,
        internal: bool,
    ) -> Result<(Session, String, Arc<crate::cancel::Cancel>)> {
        let text = params.text.trim().to_string();
        if text.is_empty() && params.images.is_empty() {
            return Err(rpc("invalid_params", "prompt must not be empty"));
        }
        // Provenance travels with the prompt so the stored `user_message` can
        // say a coordinator wake carried a worker's report.
        let origin = params.origin.clone();
        let session = self.require_session(&params.session_id)?;
        let text = if internal || text.is_empty() {
            text
        } else {
            self.plugins.run_prompt_build(&session.id, &text).await
        };
        let images = load_images(
            &session.cwd,
            self.config.load().as_ref(),
            &params.images,
            &self.blobs,
        )
        .await?;

        // The queue takes the same lock while it claims an item. Keep the
        // critical section short: a few queries and the turn registration.
        let integration_guard = if internal {
            None
        } else {
            Some(self.integration_lock.lock().await)
        };
        if !internal {
            if let Some(state) = self.store.get_integration_async(&session.id).await? {
                // `repairing` means the queue is waiting for the agent; a
                // user prompt may take over (the in-flight repair turn is
                // still guarded by the turn lock below).
                if state.status.is_active() && state.status != IntegrationStatus::Repairing {
                    return Err(rpc(
                        "busy",
                        format!(
                            "session {} integration is {}",
                            session.id,
                            state.status.as_str()
                        ),
                    ));
                }
            }
        }

        let cancel = {
            let mut turns = self.turns.lock().await;
            if turns.contains_key(&session.id) {
                return Err(rpc(
                    "busy",
                    format!("session {} is already running", session.id),
                ));
            }
            let flag = crate::cancel::Cancel::new();
            turns.insert(session.id.clone(), Arc::clone(&flag));
            flag
        };

        if !internal {
            if let Some(mut state) = self.store.get_integration_async(&session.id).await? {
                if state.status != IntegrationStatus::Pending {
                    state.status = IntegrationStatus::Pending;
                    state.stage = None;
                    state.next_retry_at = None;
                    state.error = None;
                    state.attempts = 0;
                    state.updated_at = now_ms();
                    if let Err(err) = self.save_integration(&state) {
                        self.turns.lock().await.remove(&session.id);
                        return Err(err);
                    }
                }
            }
        }
        drop(integration_guard);

        let session_id = session.id.clone();
        let setup = self
            .submit_setup(session_id.clone(), text, images, origin)
            .await;
        let (session, turn_id) = match setup {
            Ok(setup) => setup,
            Err(err) => {
                self.turns.lock().await.remove(&session_id);
                return Err(err);
            }
        };
        // A dispatched task must follow the turn that actually runs it. The
        // session queue is FIFO, so the oldest unbound task is this one.
        if let Ok(Some(task)) = self
            .store
            .bind_next_task_turn_async(&session.id, &turn_id)
            .await
        {
            if let Ok(value) = serde_json::to_value(&task) {
                self.emit_value("task.updated", value);
            }
        }

        self.emit_value(
            "turn.started",
            json!({
                "session_id": session.id.clone(),
                "turn_id": turn_id.clone(),
                "model": self.model_for_session(&session),
            }),
        );

        Ok((session, turn_id, cancel))
    }

    pub(super) async fn submit_inner(
        self: &Arc<Self>,
        params: SubmitParams,
        internal: bool,
    ) -> Result<SubmitResult> {
        let (session, turn_id, cancel) = self.start_turn(params, internal).await?;
        self.spawn_turn(session.id.clone(), turn_id.clone(), cancel);
        Ok(SubmitResult {
            session,
            turn_id,
            queued: false,
        })
    }

    /// Run one claimed turn in the background, then drain any prompts that
    /// arrived while it was running.
    pub(super) fn spawn_turn(
        self: &Arc<Self>,
        session_id: String,
        turn_id: String,
        cancel: Arc<crate::cancel::Cancel>,
    ) {
        let daemon = Arc::clone(self);
        let pump_session = session_id.clone();
        tokio::spawn(async move {
            Arc::clone(&daemon)
                .run_turn(session_id, turn_id, cancel)
                .await;
            daemon.pump_queued(&pump_session).await;
        });
    }

    /// Modification times of every config layer, used by the reload watcher.
    /// Modification times of every config layer, used by the reload watcher.
    pub(super) fn config_mtimes(&self) -> Vec<(PathBuf, Option<SystemTime>)> {
        self.config
            .load()
            .watch_paths
            .iter()
            .map(|path| {
                let modified = fs::metadata(path).and_then(|meta| meta.modified()).ok();
                (path.clone(), modified)
            })
            .collect()
    }

    /// Merged static catalog plus provider `/models` results. Fetch failures
    /// are warnings, never hard errors: a local or offline provider must not
    /// hide the models that are configured explicitly.
    /// Summarize where each provider's credential comes from. Secrets are
    /// never included; only the source label.
    pub(super) fn provider_auth_info(&self) -> Vec<ProviderAuthInfo> {
        let config = self.config.load();
        config
            .providers
            .iter()
            .map(|(key, provider)| {
                let (authenticated, source) = if provider
                    .api_key
                    .as_deref()
                    .is_some_and(|key| !key.trim().is_empty())
                {
                    (true, "config".to_string())
                } else if !provider.api_key_env.trim().is_empty()
                    && std::env::var(provider.api_key_env.trim())
                        .ok()
                        .is_some_and(|key| !key.trim().is_empty())
                {
                    (true, format!("env:{}", provider.api_key_env.trim()))
                } else {
                    match self.auth.load(key) {
                        Ok(Some(credential)) if credential.available() => (
                            true,
                            match credential.kind {
                                crate::auth::CredentialKind::ApiKey => "store:api-key",
                                crate::auth::CredentialKind::OAuth => "store:oauth",
                            }
                            .to_string(),
                        ),
                        Ok(Some(credential)) => {
                            (false, format!("store:{} (unusable)", credential.summary()))
                        }
                        Ok(None) => (false, "missing".to_string()),
                        Err(err) => (false, format!("store error: {err}")),
                    }
                };
                ProviderAuthInfo {
                    key: key.clone(),
                    name: provider
                        .name
                        .as_deref()
                        .map(str::trim)
                        .filter(|name| !name.is_empty())
                        .unwrap_or(key)
                        .to_string(),
                    kind: provider.kind().label().to_string(),
                    authenticated,
                    source,
                }
            })
            .collect()
    }

    /// Context window used for budgeting. Explicit model/provider config wins;
    /// otherwise reuse an already-fetched catalog entry. Never fetch here: a
    /// turn must not wait on the network just to size its prompt budget.
    pub(super) async fn context_window_for(
        &self,
        model: &str,
        configured: Option<usize>,
    ) -> Option<usize> {
        if configured.is_some() {
            return configured;
        }
        let base = model
            .rsplit_once('#')
            .filter(|(_, variant)| !variant.trim().is_empty())
            .map_or(model, |(id, _)| id);
        let cache = self.model_catalog.lock().await;
        cache
            .models
            .iter()
            .find(|info| info.id == base)
            .and_then(|info| info.context_tokens)
    }

    /// Budget for one request. An explicit window or `context.budget_tokens`
    /// wins; otherwise use the budget learned from this route's real traffic,
    /// falling back to the conservative default until a task needs more.
    pub(super) fn context_budget(
        &self,
        config: &Config,
        route: &eix_core::ModelRoute,
        context_tokens: Option<usize>,
    ) -> usize {
        let key = crate::context_limits::key(&route.endpoint, &route.model);
        let budget = config.context.effective_budget_tokens_with_learned(
            self.context_limits.budget(&key),
            context_tokens,
            route.max_output_tokens as usize,
        );
        // A known window is only an upper bound: a provider can advertise more
        // than it accepts. Once a real request has failed, keep the budget at
        // or below what was proven to work instead of repeating the error.
        self.context_limits
            .failure_budget(&key)
            .map_or(budget, |failure| budget.min(failure))
    }

    /// Completion headroom withheld from a reported window. Mirrors the
    /// reserve calculation in `ContextConfig::effective_budget_tokens`.
    pub(super) fn context_reserve(config: &Config, max_output_tokens: u32) -> usize {
        let output_reserve = max_output_tokens.saturating_mul(5) / 4;
        config
            .context
            .reserve_tokens
            .max(output_reserve as usize)
            .max(1_024)
    }

    /// Merged catalog for `/model`.
    ///
    /// A warm cache answers immediately. A cache past its refresh interval is
    /// returned as-is with `stale = true` while a background crawl runs, so
    /// opening the picker never waits on a slow provider. `refresh` forces the
    /// crawl and waits for it, which is what the picker's `r` key does.
    pub(super) async fn model_catalog(
        self: &Arc<Self>,
        refresh: bool,
    ) -> (Vec<eix_core::ModelInfo>, Vec<String>, bool) {
        const CACHE_TTL: Duration = Duration::from_secs(300);
        const FAILED_CACHE_TTL: Duration = Duration::from_secs(30);
        {
            let mut cache = self.model_catalog.lock().await;
            let ttl = if cache.warnings.is_empty() {
                CACHE_TTL
            } else {
                // Retry a temporarily offline provider sooner than a healthy
                // catalog, without hammering it on every picker open.
                FAILED_CACHE_TTL
            };
            let fresh = cache
                .fetched_at
                .is_some_and(|fetched| fetched.elapsed() < ttl);
            if fresh && !refresh {
                return (cache.models.clone(), cache.warnings.clone(), false);
            }
            // Serve the previous crawl while the next one runs. A local model
            // server that is thinking or a provider that is slow would
            // otherwise freeze the picker for the whole fetch timeout.
            if !refresh && !cache.models.is_empty() {
                let stale = (cache.models.clone(), cache.warnings.clone());
                if !cache.refreshing {
                    cache.refreshing = true;
                    drop(cache);
                    let daemon = Arc::clone(self);
                    tokio::spawn(async move {
                        let (models, warnings) = daemon.crawl_catalog().await;
                        daemon.publish_catalog(models, warnings).await;
                    });
                }
                return (stale.0, stale.1, true);
            }
            cache.refreshing = true;
        }

        let (models, warnings) = self.crawl_catalog().await;
        self.publish_catalog(models, warnings).await
    }

    /// Query every provider plus the configured rows. Never touches the cache;
    /// callers publish the result so an in-flight crawl and a forced refresh
    /// cannot interleave into a half-written row set.
    pub(super) async fn crawl_catalog(&self) -> (Vec<eix_core::ModelInfo>, Vec<String>) {
        let config = self.config.load_full();
        let configured = config.models();
        let (fetched, warnings) = crate::model_catalog::fetch_all(&config, &self.auth).await;
        (crate::model_catalog::merge(configured, fetched), warnings)
    }

    pub(super) async fn publish_catalog(
        &self,
        models: Vec<eix_core::ModelInfo>,
        warnings: Vec<String>,
    ) -> (Vec<eix_core::ModelInfo>, Vec<String>, bool) {
        let mut cache = self.model_catalog.lock().await;
        cache.fetched_at = Some(Instant::now());
        cache.models = models.clone();
        cache.warnings = warnings.clone();
        cache.refreshing = false;
        drop(cache);
        // Frontends showing the stale rows can replace them without polling.
        self.emit_value(
            "model.catalog",
            json!({ "models": models, "warnings": warnings }),
        );
        (models, warnings, false)
    }

    /// Re-read the config layers and rebuild the provider. Existing sessions
    /// keep their model and mode; new tool/context/MCP settings apply to
    /// the next turn. A bad file keeps the previous config in place.
    pub(super) async fn reload_config(&self) -> Result<Vec<String>> {
        // A misspelled name falls back to its default rather than rejecting
        // the whole reload; the client shows the warning like a config error.
        let (next, warnings) = self
            .config
            .load()
            .reload_relaxed()
            .context("cannot reload config")?;
        for warning in &warnings {
            crate::log_warn!("eixd: {warning}");
            self.emit_value("config.warning", json!({ "message": warning }));
        }
        let provider =
            Provider::with_store(&next, self.auth.clone()).context("cannot rebuild provider")?;
        let paths = next
            .watch_paths
            .iter()
            .map(|path| path.display().to_string())
            .collect();
        let subagent_concurrency = next.tools.max_parallel_subagents;
        self.blobs.set_config(next.images.clone());
        self.memory.set_max_chars(next.memory.max_chars);
        self.provider.store(Arc::new(provider));
        self.subagent_concurrency
            .store(subagent_concurrency, Ordering::Relaxed);
        *self.model_catalog.lock().await = ModelCatalogCache::default();
        self.mcp.lock().await.clear();
        self.plugins.load(&next).await;
        self.lsp.lock().await.clear();
        self.config.store(Arc::new(next));
        self.config_loaded_at_ms
            .store(eix_core::now_ms() as u64, Ordering::Relaxed);
        // Invalidate rendered prompts before the next request can use them.
        self.config_rev.fetch_add(1, Ordering::Relaxed);
        Ok(paths)
    }

    /// Load the skills/agents rendered into the system prompt, reusing the
    /// previous scan for this workspace while it is still fresh.
    pub(super) async fn prompt_resources(
        &self,
        config: &Config,
        cwd: &Path,
    ) -> Arc<PromptResources> {
        let rev = self.config_rev.load(Ordering::Relaxed);
        {
            let cache = self.prompt_cache.lock().await;
            let fresh = cache.rev == rev
                && cache
                    .loaded_at
                    .is_some_and(|at| at.elapsed() < PROMPT_CACHE_TTL);
            if fresh {
                if let Some(resources) = cache.resources.get(cwd) {
                    return Arc::clone(resources);
                }
            }
        }
        // Directory scans are synchronous; keep them outside the lock so a
        // lookup for another workspace does not wait behind them.
        let resources = Arc::new(PromptResources::load(config, cwd));
        let mut cache = self.prompt_cache.lock().await;
        if cache.rev != rev {
            cache.rev = rev;
            cache.resources.clear();
        }
        cache.loaded_at = Some(Instant::now());
        if cache.resources.len() >= PROMPT_CACHE_MAX_WORKSPACES {
            cache.resources.clear();
        }
        cache
            .resources
            .insert(cwd.to_path_buf(), Arc::clone(&resources));
        resources
    }

    /// The top-level workspace listing shown in the stable system prefix. It is
    /// captured on the session's first ledger build and reused afterwards:
    /// re-reading it after the agent creates a file would change the cached
    /// prefix on the next turn. `session.cd` changes `cwd`, which refreshes it.
    pub(super) async fn session_workspace_summary(
        &self,
        session_id: &str,
        config: &Config,
        cwd: &Path,
    ) -> Option<String> {
        if !config.context.workspace_summary {
            return None;
        }
        {
            let cache = self.workspace_summaries.lock().await;
            if let Some((cached_cwd, summary)) = cache.get(session_id) {
                if cached_cwd == cwd {
                    return summary.clone();
                }
            }
        }
        let summary = crate::context::workspace_summary(cwd).await;
        let mut cache = self.workspace_summaries.lock().await;
        if cache.len() >= 256 {
            cache.clear();
        }
        cache.insert(session_id.to_string(), (cwd.to_path_buf(), summary.clone()));
        summary
    }

    /// Memory for this request. A turn uses the snapshot taken when it started
    /// (so a mid-turn `memory` write does not rewrite the cached system
    /// prefix); one-shot ledger paths read live.
    pub(super) async fn context_memory(
        &self,
        mode: SessionMode,
        session: &Session,
        static_context: &StaticContext,
    ) -> Option<String> {
        if mode.is_chat() {
            None
        } else if static_context.has_memory_snapshot() {
            static_context.memory_snapshot().map(str::to_string)
        } else {
            self.memory.read(&session.cwd).await
        }
    }

    /// The project root a session belongs to, when it has one.
    ///
    /// Project conventions are injected from this path, not from the session's
    /// cwd, so a session running in a linked worktree still reads the
    /// `.eix/PROJECT.md` the user wrote once for the whole project.
    pub(super) fn project_root_for(&self, session: &Session) -> Option<PathBuf> {
        let project_id = session.project_id.as_deref()?;
        self.store
            .get_project(project_id)
            .ok()
            .flatten()
            .map(|project| PathBuf::from(project.root))
    }

    pub(super) fn require_session(&self, id: &str) -> Result<Session> {
        let mut session = self
            .store
            .get_session(id)?
            .ok_or_else(|| rpc("not_found", format!("unknown session {id}")))?;
        // Temporary overrides live only in memory; present them as the
        // session's current mode so every RPC sees the effective value.
        if let Some(mode) = self
            .temporary_modes
            .lock()
            .ok()
            .and_then(|overrides| overrides.get(id).copied())
        {
            session.mode = mode;
        }
        Ok(session)
    }

    /// Overlay in-memory mode overrides on a batch of rows.
    /// Overlay in-memory mode overrides on a batch of rows.
    pub(super) fn effective_modes(&self, sessions: &mut [Session]) {
        let Ok(overrides) = self.temporary_modes.lock() else {
            return;
        };
        for session in sessions {
            if let Some(mode) = overrides.get(&session.id) {
                session.mode = *mode;
            }
        }
    }

    pub(super) async fn submit_setup(
        &self,
        session_id: SessionId,
        text: String,
        images: Vec<eix_core::ImageAttachment>,
        origin: Option<String>,
    ) -> Result<(Session, String)> {
        let session = self.require_session(&session_id)?;
        if session.status.is_busy() {
            return Err(rpc(
                "busy",
                format!("session {} is {}", session.id, session.status.as_str()),
            ));
        }
        // A skill's tool restrictions last for one user turn.
        self.skill_tools.lock().await.remove(&session_id);

        // `new_context` asked for a fresh window on the next turn. The
        // boundary must land before this prompt's UserMessage: the ledger
        // drops everything at or before the boundary, so appending it later
        // would discard the prompt that starts the new turn. Sub-agents never
        // request it, and their short lineage should stay intact.
        if session.origin != SessionOrigin::Agent && self.take_new_context(&session.id) {
            let event = self
                .store
                .append_event_async(
                    &session.id,
                    EventKind::ContextCleared,
                    payload(&ContextClearedPayload {}),
                )
                .await?;
            self.emit_event(&event);
        }
        let event = self
            .store
            .append_event_async(
                &session.id,
                EventKind::UserMessage,
                user_message_payload(text, images, origin),
            )
            .await?;
        self.emit_event(&event);

        let session = self.transition(&session.id, SessionStatus::Running)?;
        Ok((session, Uuid::new_v4().to_string()))
    }
}
