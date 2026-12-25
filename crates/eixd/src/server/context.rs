use super::*;

/// How long a cached `context.info` answer stays valid when its fingerprint
/// has not changed. Covers edits to files the ledger reads directly (memory,
/// instruction files, the workspace listing) that produce no event. Every
/// daemon- or user-driven change is caught by the fingerprint immediately.
const LEDGER_INFO_MAX_AGE: Duration = Duration::from_secs(10);
/// Worktree-heavy setups can have many sessions; keep the cache bounded. The
/// stale-entry sweep before inserting normally keeps this far below the cap.
const LEDGER_INFO_CACHE_MAX: usize = 64;

/// How much history one automatic summary may fold. Early pressure produces
/// several smaller rolling summaries instead of one giant provider call, and
/// the newest turns stay verbatim. The floor keeps very small windows from
/// needing many summaries; the ceiling bounds the cost on very large windows.
fn auto_compact_chunk_tokens(budget_tokens: usize, keep_tokens: usize) -> usize {
    (budget_tokens / 4)
        .clamp(32_000, 128_000)
        .max(keep_tokens.saturating_mul(2))
        .min(budget_tokens)
        .max(1)
}

/// Deterministic replacement for a segment when the provider cannot produce a
/// usable summary. This is the "roll over" fallback: the segment leaves the
/// provider context, but the event log keeps the full text and the newest
/// turns remain verbatim, so the task can continue without another failing
/// summary call on every round.
fn fallback_compaction_summary(
    previous: Option<&str>,
    messages: usize,
    tokens: usize,
    reason: &str,
) -> String {
    let note = format!(
        "Automatic summarization {reason}. To keep the request inside the model window, the \
         {messages} earlier messages (~{tokens} tokens) were removed from the provider context. \
         Their full text remains in the event log, and spilled tool output is still readable. \
         Continue from the retained recent turns and the current task list; verify any \
         assumption that depended on the removed messages."
    );
    match previous.map(str::trim).filter(|text| !text.is_empty()) {
        Some(previous) => format!("{previous}\n\n---\n\n{note}"),
        None => format!("{COMPACTION_PREFIX}\n\n{note}"),
    }
}

/// Inputs that decide what [`Daemon::build_ledger`] would produce.
#[derive(Clone, PartialEq, Eq)]
struct LedgerFingerprint {
    seq: u64,
    config_rev: usize,
    mode: SessionMode,
    token_scale: u64,
    tool_output_cap: usize,
    budget: usize,
    model: String,
    goal: Option<(String, eix_core::GoalStatus, Option<String>, i64)>,
    contributors: Vec<String>,
}

/// Turn-start ledger cache: the event snapshot the previous turn built from
/// and the ledger built from it. The next turn appends only events written
/// after `last_seq` through `extend_ledger` instead of reading and replaying
/// the whole log again.
pub(super) struct TurnLedgerCache {
    session_id: String,
    boot_id: String,
    config_rev: usize,
    rewind_round: Option<i64>,
    static_context: StaticContext,
    events: Vec<Event>,
    last_seq: u64,
    ledger: Ledger,
}

/// How many times a turn ledger had to read the whole event log. Now a
/// per-daemon counter on `Daemon::turn_ledger_full_reads`.

impl Daemon {
    #[cfg(test)]
    pub(super) fn turn_ledger_full_reads(&self) -> usize {
        self.turn_ledger_full_reads.load(Ordering::Relaxed)
    }
}

pub(super) struct CachedLedgerInfo {
    fingerprint: LedgerFingerprint,
    built_at: Instant,
    info: eix_core::ContextLedgerResult,
}

/// The cached answer for `session_id`, when its inputs still match and it is
/// younger than `max_age`.
fn cached_ledger_info<'a>(
    cache: &'a HashMap<String, CachedLedgerInfo>,
    session_id: &str,
    fingerprint: &LedgerFingerprint,
    max_age: Duration,
) -> Option<&'a eix_core::ContextLedgerResult> {
    let entry = cache.get(session_id)?;
    (entry.fingerprint == *fingerprint && entry.built_at.elapsed() < max_age).then_some(&entry.info)
}

/// Record the ledger about to be broadcast and say whether it differs from the
/// previous one for this session. Callers skip the notification when it does
/// not, so a turn that rebuilt an unchanged ledger does not resend it.
fn record_context_emit(
    last: &mut HashMap<SessionId, Arc<eix_core::ContextLedgerResult>>,
    session_id: &str,
    info: &Arc<eix_core::ContextLedgerResult>,
) -> bool {
    if last
        .get(session_id)
        .is_some_and(|previous| previous == info)
    {
        return false;
    }
    last.insert(session_id.to_string(), Arc::clone(info));
    true
}

impl Daemon {
    /// Delete image blobs no event references. Referenced images are always
    /// retained so history stays replayable.
    pub(super) async fn gc_blobs(&self) -> Result<crate::blob::BlobGc> {
        let used = self.store.referenced_blob_ids_async().await?;
        self.blobs.gc(&used, SystemTime::now()).await
    }

    /// Sweep orphaned image blobs without making the caller wait for a full
    /// event-table scan and directory walk. Session deletion used to run this
    /// inline, adding that cost to the RPC.
    pub(super) fn gc_blobs_in_background(self: &Arc<Self>) {
        if self.blob_gc_running.swap(true, Ordering::AcqRel) {
            // A sweep is already in flight and will see this deletion; the
            // six-hourly pass catches anything it raced with.
            return;
        }
        let daemon = Arc::clone(self);
        tokio::spawn(async move {
            match daemon.gc_blobs().await {
                Ok(report) if report.removed > 0 => crate::log_info!(
                    "eixd: removed {} orphaned image blob(s), {} bytes",
                    report.removed,
                    report.removed_bytes
                ),
                Ok(_) => {}
                Err(err) => crate::log_error!("eixd: image blob gc failed: {err:#}"),
            }
            daemon.blob_gc_running.store(false, Ordering::Release);
        });
    }

    /// Delete what the configured retention windows no longer cover.
    ///
    /// Each pass is a handful of directory stats plus one delete per expired
    /// session, so an hourly timer is cheap. A category with a window of 0 is
    /// skipped entirely, which is how a user opts out without a rebuild.
    pub(super) async fn sweep_retention(&self) -> Result<crate::retention::Report> {
        use crate::retention::{self, DAY_MS};

        let config = self.config.load().retention.clone();
        let now = now_ms();
        let mut report = retention::Report::default();

        if config.session_days > 0 {
            let cutoff = now.saturating_sub((config.session_days as i64).saturating_mul(DAY_MS));
            for session in self.store.sessions_idle_since_async(cutoff).await? {
                // A session with its own worktree keeps a directory outside the
                // data dir; deleting the row alone would orphan it, so that
                // case stays manual.
                if session.worktree.is_some() {
                    continue;
                }
                let running = self.turns.lock().await.contains_key(&session.id);
                if running {
                    continue;
                }
                if !self.store.delete_session_async(&session.id).await? {
                    continue;
                }
                report.snapshots += self.snapshots.remove_session(&session.id);
                self.remove_spill(&session.id);
                self.forget_finished_turn(&session.id);
                self.todos.lock().await.remove(&session.id);
                self.staging.clear_session(&session.id);
                report.sessions += 1;
            }
        }

        if config.credential_days > 0 {
            let cutoff = now.saturating_sub((config.credential_days as i64).saturating_mul(DAY_MS));
            report.credentials += self.store.delete_expired_credentials_async(cutoff).await?;
        }

        if config.process_log_days > 0 {
            report.process_logs += retention::sweep_process_logs(
                &self.data_dir.join("processes"),
                config.process_log_days,
            );
        }

        if config.daemon_log_days > 0 {
            let log = self.data_dir.join("eixd.log");
            let today = retention::day_stamp(SystemTime::now()).unwrap_or_default();
            if retention::rotate_log(&log, &today).is_some() {
                // The daemon writes through the descriptor it inherited at
                // spawn; without this it keeps appending to the renamed file.
                retention::reopen_std_log(&log);
            }
            report.rotated_logs += retention::sweep_rotated_logs(&log, config.daemon_log_days);
        }

        // Capture prunes the session it just wrote to, so a lowered cap would
        // otherwise wait for every idle session's next mutating tool. Take the
        // snapshot lock so this cannot delete a directory a capture is writing.
        {
            let _guard = self.snapshot_lock.lock().await;
            report.trimmed += self
                .snapshots
                .prune_all(crate::snapshot::KEEP_PER_SESSION)
                .await;
        }

        // Only pay for a checkpoint when a delete actually freed pages.
        if report.sessions > 0 || report.credentials > 0 {
            self.store.reclaim_space_async().await?;
        }

        Ok(report)
    }

    /// Inline blob-backed image bytes before exporting a session.
    /// Inline blob-backed image bytes before exporting a session.
    pub(super) async fn hydrate_event_images(&self, event: &mut Event) -> Result<()> {
        if event.kind != EventKind::UserMessage {
            return Ok(());
        }
        let Ok(mut message) = serde_json::from_value::<UserMessagePayload>(event.payload.clone())
        else {
            return Ok(());
        };
        let mut changed = false;
        for image in &mut message.images {
            if !image.data.is_empty() {
                continue;
            }
            let Some(blob) = image.blob.clone() else {
                continue;
            };
            match self.blobs.get(&blob).await {
                Ok(bytes) => {
                    image.data = base64::engine::general_purpose::STANDARD.encode(&bytes);
                    image.bytes.get_or_insert(bytes.len() as u64);
                    changed = true;
                }
                Err(err) => {
                    // Portability matters more than a hard failure here: keep
                    // the reference and let the importer report a missing blob.
                    crate::log_info!("eixd: export: {err:#}");
                }
            }
        }
        if changed {
            event.payload = payload(&message);
        }
        Ok(())
    }

    /// Replace inline image bytes on import with local content-addressed blobs.
    /// Replace inline image bytes on import with local content-addressed blobs.
    pub(super) async fn store_event_images(&self, event: &mut Event) -> Result<()> {
        if event.kind != EventKind::UserMessage {
            return Ok(());
        }
        let Ok(mut message) = serde_json::from_value::<UserMessagePayload>(event.payload.clone())
        else {
            return Ok(());
        };
        let mut changed = false;
        for image in &mut message.images {
            if image.data.is_empty() {
                continue;
            }
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(&image.data)
                .context("imported image is not valid base64")?;
            image.blob = Some(self.blobs.put(&bytes).await?);
            image.bytes = Some(bytes.len() as u64);
            image.data.clear();
            changed = true;
        }
        if changed {
            event.payload = payload(&message);
        }
        Ok(())
    }

    /// Retry transient failures of idempotent, read-only tools with a short
    /// exponential backoff. Without this the model sees the raw error and often
    /// calls the tool again immediately, repeating the same outage several
    /// times and spending tokens on every round. Mutating and interactive
    /// tools are never retried: a retry could duplicate a side effect.
    pub(super) async fn retry_safe_tool(
        &self,
        session_id: &str,
        tool: &str,
        args: &Value,
        mut outcome: tools::ToolOutcome,
        cancel: &crate::cancel::Cancel,
    ) -> tools::ToolOutcome {
        if outcome.ok || !tool_retry_safe(tool) || !tool_error_is_transient(&outcome.output) {
            return outcome;
        }
        let Ok(session) = self.require_session(session_id) else {
            return outcome;
        };
        for attempt in 1..=TOOL_RETRY_ATTEMPTS {
            let delay = retry_delay_for_class(
                TOOL_RETRY_BASE,
                TOOL_RETRY_MAX,
                attempt,
                None,
                RetryClass::Transient,
            );
            crate::log_error!(
                "eixd: tool {tool} transient failure; retry {attempt}/{TOOL_RETRY_ATTEMPTS} in {}ms: {}",
                delay.as_millis(),
                eix_core::truncate_ellipsis(&redact(&outcome.output), 160)
            );
            if sleep_cancellable(delay, cancel).await {
                break;
            }
            outcome = match tool {
                "mcp_read_resource" | "mcp_list_resources" | "mcp_prompt" => {
                    self.call_mcp_meta(tool, args).await
                }
                _ => {
                    tools::execute_in(
                        tool,
                        args,
                        &session.cwd,
                        &self.config.load(),
                        Some(cancel),
                        session.worktree.as_deref(),
                        self.session_mode(&session).allows_unsandboxed_exec(),
                    )
                    .await
                }
            };
            if outcome.ok || !tool_error_is_transient(&outcome.output) {
                break;
            }
        }
        outcome
    }

    /// Rebuild the context ledger for a session. Used by reads and the
    /// `context.*` requests, where the exact turn tool list is not available.
    pub(super) async fn build_ledger(&self, session_id: &str) -> Result<Ledger> {
        let session = self.require_session(session_id)?;
        let tools = self.standard_tool_definitions(&session).await;
        self.build_ledger_with_tools(session_id, &tools, None).await
    }

    /// `context.info` answer, reusing the previous build while its inputs are
    /// unchanged. The stats sidebar polls this once a second; rebuilding the
    /// whole ledger (and spawning two `git` processes for the environment
    /// section) on every idle poll is pure waste.
    pub(super) async fn context_info_cached(
        &self,
        session_id: &str,
    ) -> Result<eix_core::ContextLedgerResult> {
        let session = self.require_session(session_id)?;
        let fingerprint = self.ledger_fingerprint(&session).await;
        {
            let cache = self
                .ledger_info_cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(info) =
                cached_ledger_info(&cache, session_id, &fingerprint, LEDGER_INFO_MAX_AGE)
            {
                return Ok(info.clone());
            }
        }
        let info = self.build_ledger(session_id).await?.info();
        let mut cache = self
            .ledger_info_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // Only panes someone is actually watching stay cached: an entry past
        // the fallback age would be rebuilt on the next poll anyway.
        cache.retain(|_, entry| entry.built_at.elapsed() < LEDGER_INFO_MAX_AGE);
        if cache.len() >= LEDGER_INFO_CACHE_MAX {
            cache.clear();
        }
        cache.insert(
            session_id.to_string(),
            CachedLedgerInfo {
                fingerprint,
                built_at: Instant::now(),
                info: info.clone(),
            },
        );
        Ok(info)
    }

    /// Inputs the cached `context.info` answer depends on. Comparing these is
    /// far cheaper than assembling the ledger, and covers everything the user
    /// or the daemon can change between polls: new events, a config reload, a
    /// model/mode switch, provider calibration, the tool-output cap and the
    /// session goal. (Plans and memory writes append an event, so `seq`
    /// catches them too.)
    async fn ledger_fingerprint(&self, session: &Session) -> LedgerFingerprint {
        let config = self.config.load_full();
        let model = self.model_for_session(session);
        let route = config.route(&model);
        let context_tokens = self.context_window_for(&model, route.context_tokens).await;
        let budget = self.context_budget(&config, &route, context_tokens);
        LedgerFingerprint {
            seq: self.store.max_seq_async(&session.id).await.unwrap_or(0),
            config_rev: self.config_rev.load(Ordering::Relaxed),
            mode: self.session_mode(session),
            token_scale: self.token_scale(&model).to_bits(),
            tool_output_cap: self.tool_output_cap(&session.id),
            budget,
            model,
            goal: self
                .store
                .goal_async(&session.id)
                .await
                .ok()
                .flatten()
                .map(|goal| (goal.text, goal.status, goal.reason, goal.rounds)),
            contributors: self
                .contributor_sections(session, self.session_mode(session))
                .await,
        }
    }

    /// Collect `context.section` contributions for one request. Each section is
    /// capped so one plugin cannot crowd out the budget, and the combined
    /// result is capped again for the same reason.
    async fn contributor_sections(&self, session: &Session, mode: SessionMode) -> Vec<String> {
        const MAX_SECTION_CHARS: usize = 4_000;
        const MAX_TOTAL_CHARS: usize = 12_000;
        let sections = self
            .plugins
            .run_context_sections(&session.id, mode.as_str(), &session.cwd)
            .await;
        let mut total = 0usize;
        let mut out = Vec::new();
        for section in sections {
            let section = eix_core::truncate_ellipsis(&section, MAX_SECTION_CHARS);
            if total + section.chars().count() > MAX_TOTAL_CHARS {
                break;
            }
            total += section.chars().count();
            out.push(section);
        }
        out
    }

    /// The tools a normal turn would see, without starting MCP servers.
    /// Dynamic MCP tool schemas are only known after a turn starts, so ledger
    /// reads outside the turn use the built-in set and MCP meta-tools. Plugin
    /// tools are already initialized, so they can be included exactly.
    pub(super) async fn standard_tool_definitions(&self, session: &Session) -> Vec<ToolDefinition> {
        let mode = self.session_mode(session);
        let asks = session.interrupt.allows_questions();
        if mode.is_chat() {
            return tools::chat_definitions_for(asks).to_vec();
        }
        let sub_agent = session.origin == SessionOrigin::Agent;
        let mut definitions = if session.is_coordinator() {
            // Same list the coordinator's turn gets, so the ledger charges the
            // request for exactly what will be sent.
            tools::coordinator_definitions_for(mode != SessionMode::Full, asks).to_vec()
        } else if sub_agent {
            tools::subagent_definitions_for(mode != SessionMode::Full, asks).to_vec()
        } else {
            // Mirrors the turn's own list: Full mode drops the approval-only
            // schemas, and optional capabilities are only reachable through
            // `tool_search`. Keeping both in sync matters because this list is
            // what the context ledger charges the request for.
            tools::turn_definitions_for(mode != SessionMode::Full, asks).to_vec()
        };
        let plugin_tools = if sub_agent || session.is_coordinator() {
            // A plugin can contribute a writing tool. The coordinator's promise
            // is "never edits", so it gets built-ins only.
            Vec::new()
        } else {
            self.plugins.tool_definitions().await
        };
        let plugin_names: HashSet<String> = plugin_tools
            .iter()
            .map(|tool| tool.function.name.clone())
            .collect();
        definitions.extend(plugin_tools);
        // `ready` depends only on the integration feature, not on whether this
        // session already has a worktree. Creating a worktree mid-session used
        // to add the schema and rewrite the cached tool prefix; the tool itself
        // reports "cannot queue" when there is no worktree.
        if !self.config.load().integration.enabled {
            definitions.retain(|tool| tool.function.name != "ready");
        }
        // Tool schemas are fixed request overhead. When they exceed the
        // configured share, drop plugin tools from the base request: they stay
        // discoverable through `tool_search`, which is cheaper than paying for
        // every schema on every round.
        let limit = self.config.load().context.max_tool_schema_tokens.max(1);
        if crate::context::estimate_tool_schema_tokens(&definitions) > limit {
            let before = definitions.len();
            definitions.retain(|tool| !plugin_names.contains(&tool.function.name));
            if definitions.len() != before {
                crate::log_info!(
                    "eixd: tool schemas exceeded {limit} tokens; deferred {} plugin tool(s) to `tool_search`",
                    before - definitions.len()
                );
            }
        }
        definitions
    }

    /// MCP and plugin tool schemas that stay out of the base request and are
    /// exposed on demand by `tool_search`. Sub-agents see only the optional
    /// built-ins: MCP and plugin tools stay hidden because the parent's UI is
    /// the only approval surface and their side effects are not bounded by the
    /// workspace write lock. Plan mode keeps the same deferred catalog and
    /// relies on the permission pipeline to reject mutations.
    pub(super) async fn deferred_tool_definitions(&self, session: &Session) -> Vec<ToolDefinition> {
        if self.session_mode(session).is_chat() || session.is_coordinator() {
            // A coordinator has no `tool_search`, and plugins/MCP can carry
            // writing tools; nothing to defer into an empty catalog.
            return Vec::new();
        }
        let config = self.config.load_full();
        // Optional built-ins first: they need no setup, so `tool_search` can
        // always recover web, image and LSP access within the same turn.
        let mut tools = tools::optional_definitions().to_vec();
        let mcp_configured = config.mcp.servers.values().any(|server| server.enabled);
        if !mcp_configured {
            // The meta-tool schemas are optional like the other deferred
            // capabilities, but a session without a server has nothing to
            // browse or read.
            tools.retain(|tool| !is_mcp_meta(&tool.function.name));
        }
        if session.origin == SessionOrigin::Agent {
            // Children search only the optional built-ins they may actually
            // call; `spawn_agent` and MCP/plugin schemas stay out.
            tools.retain(|tool| tools::subagent_allowed(&tool.function.name));
            return tools;
        }
        if mcp_configured {
            let mut mcp = self.mcp.lock().await;
            mcp.ensure_loaded(&config).await;
            mcp.refresh(&config).await;
            tools.extend(mcp.tool_definitions());
        }
        tools.extend(self.plugins.tool_definitions().await);
        tools
    }

    /// Rebuild the ledger with the exact tool schemas the request will carry.
    /// When `static_context` is supplied, instructions and the workspace
    /// summary are reused instead of walking the repository again.
    pub(super) async fn build_ledger_with_tools(
        &self,
        session_id: &str,
        tools: &[ToolDefinition],
        static_context: Option<&StaticContext>,
    ) -> Result<Ledger> {
        let session = self.require_session(session_id)?;
        let mode = self.session_mode(&session);
        let events = self.store.events_async(session_id).await?;
        let loaded;
        let static_context = match static_context {
            Some(context) => context,
            None => {
                let config = self.config.load_full();
                loaded = if mode.is_chat() {
                    StaticContext::empty(&config)
                } else {
                    StaticContext::load_in_project_with_cache(
                        &self.static_context,
                        &config,
                        &session.cwd,
                        self.project_root_for(&session).as_deref(),
                    )
                    .await
                };
                &loaded
            }
        };
        self.build_ledger_from_events(session_id, tools, &events, static_context)
            .await
    }

    /// Assemble the ledger from an event snapshot. The turn loop keeps this
    /// snapshot and appends only new events after each tool batch.
    pub(super) async fn build_ledger_from_events(
        &self,
        session_id: &str,
        tools: &[ToolDefinition],
        events: &[Event],
        static_context: &StaticContext,
    ) -> Result<Ledger> {
        let cap = self.tool_output_cap(session_id);
        self.build_ledger_capped(session_id, tools, events, static_context, cap)
            .await
    }

    /// Load the event snapshot and ledger a turn starts from. A cached entry
    /// for the same session, boot, config revision, rewind round and static
    /// context is reused by appending only the events written after its
    /// `last_seq`; anything else rebuilds from the full log.
    pub(super) async fn load_turn_ledger(
        &self,
        session_id: &str,
        tools: &[ToolDefinition],
        static_context: &StaticContext,
    ) -> Result<(Vec<Event>, u64, Ledger)> {
        let boot_id = self.store.boot_id().to_string();
        let config_rev = self.config_rev.load(Ordering::Relaxed);
        let rewind_round = self.store.last_rewind_round(session_id).unwrap_or(None);
        let cached = {
            let cache = self
                .turn_ledger_cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            cache
                .iter()
                .find(|entry| {
                    entry.session_id == session_id
                        && entry.boot_id == boot_id
                        && entry.config_rev == config_rev
                        && entry.rewind_round == rewind_round
                        && entry.static_context == *static_context
                })
                .map(|entry| (entry.events.clone(), entry.last_seq, entry.ledger.clone()))
        };
        if let Some((mut events, mut last_seq, mut ledger)) = cached {
            let new_events = self.store.events_after_async(session_id, last_seq).await?;
            if let Some(last) = new_events.last() {
                last_seq = last.seq;
            }
            let before = events.len();
            events.extend(new_events);
            let extended = self
                .extend_ledger(
                    session_id,
                    tools,
                    &events,
                    &events[before..],
                    static_context,
                    "",
                    &mut ledger,
                )
                .await?;
            if extended {
                self.cache_turn_ledger(
                    session_id,
                    &boot_id,
                    config_rev,
                    rewind_round,
                    static_context,
                    &events,
                    last_seq,
                    &ledger,
                );
                return Ok((events, last_seq, ledger));
            }
        }
        self.turn_ledger_full_reads.fetch_add(1, Ordering::Relaxed);
        let events = self.store.events_async(session_id).await?;
        let last_seq = events.last().map(|event| event.seq).unwrap_or(0);
        let ledger = self
            .build_ledger_from_events(session_id, tools, &events, static_context)
            .await?;
        self.cache_turn_ledger(
            session_id,
            &boot_id,
            config_rev,
            rewind_round,
            static_context,
            &events,
            last_seq,
            &ledger,
        );
        Ok((events, last_seq, ledger))
    }

    #[allow(clippy::too_many_arguments)]
    fn cache_turn_ledger(
        &self,
        session_id: &str,
        boot_id: &str,
        config_rev: usize,
        rewind_round: Option<i64>,
        static_context: &StaticContext,
        events: &[Event],
        last_seq: u64,
        ledger: &Ledger,
    ) {
        let mut cache = self
            .turn_ledger_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        cache.retain(|entry| entry.session_id != session_id);
        if cache.len() >= 64 {
            cache.clear();
        }
        cache.push(TurnLedgerCache {
            session_id: session_id.to_string(),
            boot_id: boot_id.to_string(),
            config_rev,
            rewind_round,
            static_context: static_context.clone(),
            events: events.to_vec(),
            last_seq,
            ledger: ledger.clone(),
        });
    }

    /// Same as [`build_ledger_from_events`](Self::build_ledger_from_events), but
    /// with an explicit per-result tool-output cap. Pressure handling uses a
    /// smaller cap to prune free of charge before paying for a summary.
    pub(super) async fn build_ledger_capped(
        &self,
        session_id: &str,
        tools: &[ToolDefinition],
        events: &[Event],
        static_context: &StaticContext,
        tool_output_tokens: usize,
    ) -> Result<Ledger> {
        let session = self.require_session(session_id)?;
        let config = self.config.load_full();
        let mode = self.session_mode(&session);
        let todos = self
            .todos
            .lock()
            .await
            .get(session_id)
            .cloned()
            .unwrap_or_default();
        let tasks = (!todos.is_empty()).then(|| todo_context(&todos));
        let goal = self
            .store
            .goal_async(&session.id)
            .await?
            .filter(|goal| goal.is_open())
            .map(|goal| goal_context(&goal));
        let memory = self.context_memory(mode, &session, static_context).await;
        let model = self.model_for_session(&session);
        let route = config.route(&model);
        let context_tokens = self.context_window_for(&model, route.context_tokens).await;
        let budget = self.context_budget(&config, &route, context_tokens);
        let resources = if mode.is_chat() {
            Arc::new(PromptResources::empty())
        } else {
            self.prompt_resources(&config, &session.cwd).await
        };
        let session_rules = self.session_rules(&session).await;
        let directives = session_directives(&config, &session, mode, tools, &session_rules);
        let contributors = self.contributor_sections(&session, mode).await;
        let sections = Sections {
            skills: (!mode.is_chat() && !session.is_coordinator() && !resources.skills.is_empty())
                .then(|| resources.skills.clone()),
            memory,
            tasks,
            goal,
            directives: (!directives.is_empty()).then_some(directives),
            environment: Some(
                self.environment_section(
                    &session.cwd,
                    mode.as_str(),
                    config.tools.sandbox.as_str(),
                    network_allowed(&config),
                )
                .await,
            ),
            contributors,
            workspace: None,
        };
        let mut ledger = Ledger::build_with_state_and_static(
            stable_system_prompt_with(
                &config,
                &model,
                &session,
                mode,
                Some(&resources),
                tools,
                &session_rules,
            ),
            static_context,
            sections,
            events,
            Some(&self.blobs),
            tools,
            self.token_scale(&model),
            tool_output_tokens,
            budget,
        )
        .await;
        if config.context.auto_compact {
            ledger.set_context_pressure(
                pressure_threshold(&config),
                context_tokens.is_some_and(|tokens| tokens > 0),
            );
        }
        Ok(ledger)
    }

    /// Extend an existing ledger with events written since the last round.
    /// Returns `false` when the batch needs the slower full rebuild (a
    /// compaction or a tool result that belongs to an earlier assistant
    /// message). The fixed sectors, calibration and trim are always refreshed,
    /// so todo updates take effect even when no event was appended. Memory is
    /// the exception: the turn keeps the snapshot taken at its start so a
    /// mid-turn `memory` write cannot rewrite the cached system prefix.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn extend_ledger(
        &self,
        session_id: &str,
        tools: &[ToolDefinition],
        all_events: &[Event],
        new_events: &[Event],
        static_context: &StaticContext,
        system: &str,
        ledger: &mut Ledger,
    ) -> Result<bool> {
        let session = self.require_session(session_id)?;
        let config = self.config.load_full();
        let mode = self.session_mode(&session);
        let todos = self
            .todos
            .lock()
            .await
            .get(session_id)
            .cloned()
            .unwrap_or_default();
        let tasks = (!todos.is_empty()).then(|| todo_context(&todos));
        let goal = self
            .store
            .goal_async(&session.id)
            .await?
            .filter(|goal| goal.is_open())
            .map(|goal| goal_context(&goal));
        let memory = self.context_memory(mode, &session, static_context).await;
        let model = self.model_for_session(&session);
        let route = config.route(&model);
        let context_tokens = self.context_window_for(&model, route.context_tokens).await;
        let budget = self.context_budget(&config, &route, context_tokens);
        let resources = if mode.is_chat() {
            Arc::new(PromptResources::empty())
        } else {
            self.prompt_resources(&config, &session.cwd).await
        };
        let session_rules = self.session_rules(&session).await;
        let directives = session_directives(&config, &session, mode, tools, &session_rules);
        let contributors = self.contributor_sections(&session, mode).await;
        let sections = Sections {
            skills: (!mode.is_chat() && !session.is_coordinator() && !resources.skills.is_empty())
                .then(|| resources.skills.clone()),
            memory,
            tasks,
            goal,
            directives: (!directives.is_empty()).then_some(directives),
            environment: Some(
                self.environment_section(
                    &session.cwd,
                    mode.as_str(),
                    config.tools.sandbox.as_str(),
                    network_allowed(&config),
                )
                .await,
            ),
            contributors,
            workspace: None,
        };
        // Only the new events can contribute images to appended entries.
        let images = load_event_images(new_events, Some(&self.blobs)).await;
        // The instruction block (approval contract / coordinator note and tool
        // notes) lives in the cached system head; recompute it here from the
        // same inputs the full build used so an incremental extension keeps the
        // stable prefix byte-identical.
        let _ = system;
        let system = stable_system_prompt_with(
            &config,
            &model,
            &session,
            mode,
            Some(&resources),
            tools,
            &session_rules,
        );
        let extended = ledger.try_extend(
            new_events,
            all_events,
            &images,
            self.tool_output_cap(session_id),
            system,
            static_context,
            sections,
            tools,
            self.token_scale(&model),
            budget,
        );
        if extended && config.context.auto_compact {
            ledger.set_context_pressure(
                pressure_threshold(&config),
                context_tokens.is_some_and(|tokens| tokens > 0),
            );
        }
        Ok(extended)
    }

    /// Append events written since the last snapshot. Compaction events and
    /// tool results are picked up here without re-reading the whole log.
    pub(super) async fn refresh_turn_events(
        &self,
        session_id: &str,
        events: &mut Vec<Event>,
        last_seq: &mut u64,
    ) -> Result<()> {
        let new_events = self.store.events_after_async(session_id, *last_seq).await?;
        if let Some(last) = new_events.last() {
            *last_seq = last.seq;
        }
        events.extend(new_events);
        Ok(())
    }

    pub(super) fn token_scale(&self, model: &str) -> f64 {
        let scales = match self.token_scales.lock() {
            Ok(scales) => scales,
            Err(poisoned) => poisoned.into_inner(),
        };
        scales.get(model).copied().unwrap_or(1.0)
    }

    /// Per-result tool-output cap for this session. The value follows the
    /// model window; pressure is handled by compaction, never by shrinking all
    /// later tool results.
    pub(super) fn tool_output_cap(&self, session_id: &str) -> usize {
        let config = self.config.load();
        let budget = self.session_budget_hint(session_id).unwrap_or_else(|| {
            config
                .context
                .effective_budget_tokens(None, config.provider_runtime.max_output_tokens as usize)
        });
        config.context.tool_output_limit(budget).max(1)
    }

    /// Budget the session's model would get right now, without awaiting the
    /// model catalog. Sync callers (tool-output caps, spill files) use this so
    /// a 1M session is not capped like a 128k one.
    pub(super) fn session_budget_hint(&self, session_id: &str) -> Option<usize> {
        let session = self.require_session(session_id).ok()?;
        let config = self.config.load();
        let model = self.model_for_session(&session);
        let route = config.route(&model);
        let key = crate::context_limits::key(&route.endpoint, &route.model);
        let budget = config.context.effective_budget_tokens_with_learned(
            self.context_limits.budget(&key),
            route.context_tokens,
            config.provider_runtime.max_output_tokens as usize,
        );
        Some(
            self.context_limits
                .failure_budget(&key)
                .map_or(budget, |failure| budget.min(failure)),
        )
    }

    /// Feed provider-reported prompt usage back into the estimate. The observed
    /// ratio is clamped and smoothed so one odd provider response cannot make
    /// the next request wildly over- or under-trim.
    pub(super) fn observe_prompt_usage(
        &self,
        model: &str,
        estimated: usize,
        usage: Option<&eix_core::Usage>,
    ) {
        let Some(actual) = usage
            .map(|usage| usage.prompt_tokens as usize)
            .filter(|tokens| *tokens > 0)
        else {
            return;
        };
        if estimated == 0 {
            return;
        }
        let mut scales = match self.token_scales.lock() {
            Ok(scales) => scales,
            Err(poisoned) => poisoned.into_inner(),
        };
        let scale = scales.entry(model.to_string()).or_insert(1.0);
        *scale = calibrated_scale(*scale, estimated, actual);
    }

    pub(super) fn emit_context(&self, session_id: &str, ledger: &Ledger) {
        let info = ledger.shared_info();
        let mut last = self
            .last_context_emit
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !record_context_emit(&mut last, session_id, &info) {
            return;
        }
        drop(last);
        self.emit_value(
            "context.updated",
            json!({
                "session_id": session_id,
                "ledger": &*info,
            }),
        );
    }

    /// Environment section for a ledger build, reusing the previous text while
    /// the inputs and the write epoch are unchanged. Without this every tool
    /// round spawns two `git` processes, even when the round only appended an
    /// assistant message. A workspace write bumps the epoch, so a cached
    /// branch/status line cannot survive an edit.
    pub(super) async fn environment_section(
        &self,
        cwd: &std::path::Path,
        mode: &str,
        sandbox: &str,
        network: bool,
    ) -> String {
        let key = format!("{}|{mode}|{sandbox}|{network}", cwd.display());
        let now = Instant::now();
        if let Some(text) = self.read_cache.lock().await.environment(&key, now) {
            return text;
        }
        let text = crate::context::environment_summary(cwd, mode, sandbox, network).await;
        self.read_cache
            .lock()
            .await
            .put_environment(key, text.clone(), now);
        text
    }

    /// Accept a `/compact` request and return before the summary model runs.
    /// The worker appends `ContextCompacted`, so the next ledger rebuild (the
    /// next turn or the next tool round) picks up the summary automatically.
    pub(super) async fn context_compact(
        self: &Arc<Self>,
        params: ContextCompactParams,
    ) -> Result<ContextCompactResult> {
        // A busy session is fine: the event is appended when the summary is
        // ready and the running turn reloads its ledger at the next round.
        let _ = self.require_session(&params.session_id)?;
        let ledger = self.build_ledger(&params.session_id).await?;
        let (from_seq, to_seq) = match (params.from_seq, params.to_seq) {
            (Some(from), Some(to)) => (from, to),
            _ => ledger
                .message_range()
                .ok_or_else(|| rpc("invalid_params", "there is nothing to compact yet"))?,
        };
        if from_seq == 0 || to_seq < from_seq {
            return Err(rpc(
                "invalid_params",
                "context.compact needs 0 < from_seq <= to_seq",
            ));
        }
        if ledger.overlaps_compaction(from_seq, to_seq) {
            return Err(rpc(
                "invalid_params",
                "compaction range overlaps an existing summary",
            ));
        }
        let (messages, tokens) = ledger.range_stats(from_seq, to_seq);
        if messages == 0 {
            return Err(rpc("invalid_params", "no messages in the requested range"));
        }
        let request = CompactionRequest {
            manual: true,
            force: false,
            from_seq: Some(from_seq),
            to_seq: Some(to_seq),
            summary: params
                .summary
                .map(|text| text.trim().to_string())
                .filter(|text| !text.is_empty()),
            generate: params.generate,
            turn_id: None,
            tools: Vec::new(),
        };
        let merged = self.request_compaction(&params.session_id, request);
        Ok(ContextCompactResult {
            session_id: params.session_id,
            accepted: true,
            merged,
            from_seq,
            to_seq,
            messages,
            tokens,
        })
    }

    /// Start a compaction at most once per session. When one is already
    /// running, remember the newest request and run it afterwards. Returns
    /// `true` when the request was merged into the pending slot.
    pub(super) fn request_compaction(
        self: &Arc<Self>,
        session_id: &str,
        request: CompactionRequest,
    ) -> bool {
        let (start, merged) = {
            let mut jobs = self
                .compactions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let slot = jobs.entry(session_id.to_string()).or_default();
            if slot.running {
                slot.pending = Some(match slot.pending.take() {
                    Some(pending) => pending.merge(request),
                    None => request,
                });
                (None, true)
            } else {
                slot.running = true;
                (Some(request), false)
            }
        };
        if let Some(request) = start {
            self.spawn_compaction_job(session_id.to_string(), request);
        }
        merged
    }

    pub(super) fn spawn_compaction_job(
        self: &Arc<Self>,
        session_id: String,
        request: CompactionRequest,
    ) {
        let daemon = Arc::clone(self);
        tokio::spawn(async move {
            let manual = request.manual;
            if let Err(err) = daemon.run_compaction(&session_id, request).await {
                crate::log_error!("eixd: compaction failed: {err:#}");
                daemon.emit_value(
                    "context.compact_failed",
                    json!({
                        "session_id": session_id,
                        "error": format!("{err:#}"),
                        "auto": !manual,
                    }),
                );
            }
            daemon.finish_compaction(&session_id);
        });
    }

    /// Run the pending request, if any, after the current job finishes.
    /// Run the pending request, if any, after the current job finishes.
    pub(super) fn finish_compaction(self: &Arc<Self>, session_id: &str) {
        let next = {
            let mut jobs = self
                .compactions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match jobs.get_mut(session_id) {
                Some(slot) => match slot.pending.take() {
                    Some(next) => Some(next),
                    None => {
                        jobs.remove(session_id);
                        None
                    }
                },
                None => None,
            }
        };
        if let Some(next) = next {
            self.spawn_compaction_job(session_id.to_string(), next);
        }
    }

    pub(super) fn auto_compaction_allowed(&self, session_id: &str, newest_seq: u64) -> bool {
        let guards = self
            .compaction_guards
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guards
            .get(session_id)
            .is_none_or(|guard| compaction_guard_allows(guard, newest_seq))
    }

    /// Record the newest sequence an automatic attempt covered, so a provider
    /// failure or a summary that does not shrink the context retries only
    /// after new messages or tool results arrive.
    pub(super) fn note_auto_compaction_attempt(&self, session_id: &str, newest_seq: u64) {
        self.compaction_guards
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(
                session_id.to_string(),
                CompactionGuard {
                    through_seq: newest_seq,
                },
            );
    }

    pub(super) fn clear_compaction_guard(&self, session_id: &str) {
        self.compaction_guards
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(session_id);
    }

    /// Summarize one range and append `ContextCompacted`. Returns whether an
    /// event was written. The caller may await this (context-length recovery)
    /// or run it in the background (normal automatic and manual compaction).
    pub(super) async fn run_compaction(
        &self,
        session_id: &str,
        request: CompactionRequest,
    ) -> Result<bool> {
        let config = self.config.load_full();
        let ledger = self.build_ledger(session_id).await?;
        let info = ledger.info();
        let threshold = config.context.auto_compact_threshold;
        let over_threshold = info.budget_tokens > 0
            && (info.untrimmed_tokens as f64) > threshold * info.budget_tokens as f64;

        // Automatic attempts share one marker whichever caller selected the
        // range. Record before choosing it so an attempt that finds nothing to
        // summarize, fails, or produces a non-shrinking summary is not repeated
        // until the conversation actually moves on.
        let newest_seq = ledger.message_range().map(|(_, to)| to).unwrap_or(0);
        if !request.manual && !request.force {
            if !self.auto_compaction_allowed(session_id, newest_seq) {
                return Ok(false);
            }
            self.note_auto_compaction_attempt(session_id, newest_seq);
        }

        let (from_seq, to_seq) = match (request.from_seq, request.to_seq) {
            (Some(from), Some(to)) => (from, to),
            _ if request.manual => match ledger.message_range() {
                Some(range) => range,
                None => bail!("there is nothing to compact yet"),
            },
            _ => {
                // The conversation may have changed since the request was
                // queued. Re-check pressure before paying for a summary.
                if !request.force && !over_threshold {
                    return Ok(false);
                }
                // Recovery keeps only the newest turn; normal pressure keeps
                // the configured minimum or a share of the budget, whichever
                // is larger.
                let keep_tokens = if request.force {
                    0
                } else {
                    config.context.keep_tokens(info.budget_tokens)
                };
                let chunk_tokens = auto_compact_chunk_tokens(info.budget_tokens, keep_tokens);
                let range = ledger
                    .auto_compact_range_tokens_segmented(keep_tokens, chunk_tokens)
                    .or_else(|| ledger.auto_compact_range_tokens_segmented(0, chunk_tokens));
                match range {
                    Some(range) => range,
                    None => {
                        // Nothing older than the retention window is left to
                        // fold. Say so: the pressure notice keeps firing and a
                        // silent return makes compaction indistinguishable from
                        // a no-op.
                        crate::log_warn!(
                            "eixd: auto-compaction skipped: no summarizable range ({} of {} used)",
                            info.untrimmed_tokens,
                            info.budget_tokens
                        );
                        self.emit_value(
                            "context.compact_skipped",
                            json!({
                                "session_id": session_id,
                                "reason": "no summarizable range",
                                "untrimmed_tokens": info.untrimmed_tokens,
                                "budget_tokens": info.budget_tokens,
                                "auto": !request.manual,
                            }),
                        );
                        return Ok(false);
                    }
                }
            }
        };
        if from_seq == 0 || to_seq < from_seq {
            bail!("compaction needs 0 < from_seq <= to_seq");
        }
        if ledger.overlaps_compaction(from_seq, to_seq) {
            // Another compaction (or an explicit RPC) got there first.
            return Ok(false);
        }
        let (messages, tokens) = ledger.range_stats(from_seq, to_seq);
        if messages == 0 {
            return Ok(false);
        }

        let explicit = request
            .summary
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty());
        // A rolling auto-compaction already has a summary. It is passed once
        // in the instruction instead of replaying the whole live conversation,
        // which would pay for the same tokens again on every compaction.
        let previous = if request.manual || request.force {
            None
        } else {
            ledger.latest_summary()
        };
        let generated = match explicit {
            Some(text) => Ok(text.to_string()),
            None if request.generate || !request.manual => {
                let incremental = previous.is_some();
                let input = if request.force {
                    let mut input = ledger.prefix_before(from_seq);
                    input.extend(ledger.messages_in_range(from_seq, to_seq));
                    input
                } else {
                    // Summarize only the selected segment. Sending the whole
                    // conversation here made a segmented compaction pay for
                    // the retained tail on every call and pulled the newest
                    // turns back into the summary.
                    ledger.messages_in_range(from_seq, to_seq)
                };
                // An incremental request already carries the prior context in
                // the summary, so tool schemas are dead weight.
                let tools = if incremental {
                    Vec::new()
                } else if request.tools.is_empty() {
                    let session = self.require_session(session_id)?;
                    self.standard_tool_definitions(&session).await
                } else {
                    request.tools.clone()
                };
                // The summary instruction is appended as the last user turn
                // by `summarize_messages`.
                self.summarize_messages(session_id, input, previous.as_deref(), &tools, incremental)
                    .await
            }
            None => Ok(
                "(the user compacted these messages; their text remains in the event log, \
                        not in this request)"
                    .to_string(),
            ),
        };
        let mut summary = match generated {
            Ok(summary) => summary,
            // Summarization is best-effort. A provider error or an empty
            // answer must not leave the request over budget while every later
            // round pays for another failing call. Replace the segment with an
            // explicit rollover summary instead; the original events remain in
            // the log and the newest turns stay verbatim.
            Err(err) if !request.manual => {
                crate::log_warn!(
                    "eixd: auto-compaction summary failed; using a rollover summary: {err:#}"
                );
                fallback_compaction_summary(
                    previous.as_deref(),
                    messages,
                    tokens,
                    "was unavailable",
                )
            }
            Err(err) => return Err(err),
        };

        // A summary that barely shrinks the history would cost a provider call
        // every round while freeing almost nothing. Use the small deterministic
        // rollover summary instead when it does shrink; otherwise keep the
        // history and let the guard wait for new conversation. Tiny ranges are
        // exempt: there the summary is dominated by fixed prose.
        if !request.manual {
            const MIN_SHRINK_TOKENS: usize = 256;
            let summary_tokens = crate::context::estimate_tokens(&summary);
            if tokens >= MIN_SHRINK_TOKENS && summary_tokens * 10 >= tokens * 9 {
                let fallback = fallback_compaction_summary(
                    previous.as_deref(),
                    messages,
                    tokens,
                    "could not shrink the history enough",
                );
                let fallback_tokens = crate::context::estimate_tokens(&fallback);
                if fallback_tokens * 10 < tokens * 9 {
                    crate::log_warn!(
                        "eixd: auto-compaction summary ({summary_tokens} tokens) did not shrink \
                         {tokens} tokens; using a rollover summary"
                    );
                    summary = fallback;
                } else {
                    crate::log_warn!(
                        "eixd: auto-compaction skipped: summary ({summary_tokens} tokens) does \
                         not shrink {tokens} tokens of history"
                    );
                    return Ok(false);
                }
            }
        }
        let summary = if request.manual {
            summary
        } else {
            let turn_id = request.turn_id.as_deref().unwrap_or_default();
            self.plugins
                .run_compact_after(session_id, turn_id, &summary)
                .await
        };
        let event = self
            .store
            .append_event_async(
                session_id,
                EventKind::ContextCompacted,
                payload(&ContextCompactedPayload {
                    from_seq,
                    to_seq,
                    messages,
                    tokens,
                    summary,
                    rolling: !request.manual,
                }),
            )
            .await?;
        self.emit_event(&event);
        if request.manual || request.force {
            // A deliberate compaction resets the automatic back-off; the next
            // attempt should be judged against the new, smaller context.
            self.clear_compaction_guard(session_id);
        }
        self.emit_value(
            "context.compacted",
            json!({
                "session_id": session_id,
                "from_seq": from_seq,
                "to_seq": to_seq,
                "messages": messages,
                "tokens": tokens,
                "auto": !request.manual,
            }),
        );
        let mut ledger = self.build_ledger(session_id).await?;
        match self.inject_goal_reminder(session_id, &ledger).await {
            Ok(true) => ledger = self.build_ledger(session_id).await?,
            Ok(false) => {}
            Err(err) => {
                crate::log_warn!("eixd: cannot inject the goal reminder for {session_id}: {err:#}")
            }
        }
        self.emit_context(session_id, &ledger);
        Ok(true)
    }

    /// A completed compaction can hide the kickoff/continuation marker and the
    /// objective from the active context. Drop in one durable reminder for an
    /// active goal that already has a round in history, unless the active
    /// context still carries one.
    async fn inject_goal_reminder(&self, session_id: &str, ledger: &Ledger) -> Result<bool> {
        let session = self.require_session(session_id)?;
        if session.origin == SessionOrigin::Agent || session.archived {
            return Ok(false);
        }
        let Some(goal) = self.store.goal_async(session_id).await? else {
            return Ok(false);
        };
        if goal.status != eix_core::GoalStatus::Active || goal.boot != self.boot_id() {
            return Ok(false);
        }
        let queued = self.store.list_queued_async(session_id).await?;
        if queued
            .iter()
            .any(|prompt| prompt.origin.as_deref() == Some("goal"))
        {
            return Ok(false);
        }
        let objective_block = format!(
            "<untrusted_objective>\n{}\n</untrusted_objective>",
            escape_goal_objective(&goal.text)
        );
        if ledger.messages().iter().any(|message| {
            message.role == eix_core::Role::User && message.content.contains(&objective_block)
        }) {
            return Ok(false);
        }
        let events = self.store.events_async(session_id).await?;
        let has_marker = events.iter().any(|event| {
            event.kind == EventKind::UserMessage
                && serde_json::from_value::<UserMessagePayload>(event.payload.clone())
                    .is_ok_and(|payload| payload.origin.as_deref() == Some("goal"))
        });
        if !has_marker {
            return Ok(false);
        }
        let event = self
            .store
            .append_event_async(
                session_id,
                EventKind::UserMessage,
                payload(&UserMessagePayload {
                    text: goal_reminder_prompt(&goal),
                    images: Vec::new(),
                    origin: Some("goal_reminder".into()),
                }),
            )
            .await?;
        self.emit_event(&event);
        Ok(true)
    }

    /// Summarize the provided prefix + range. The conversation prefix is
    /// replayed byte-for-byte and the instruction is appended as the final
    /// user message, so the auxiliary call reuses the provider's warm prefix
    /// cache instead of rewriting the system prompt at the head. An incremental
    /// rolling summary sends only the messages added since the previous
    /// compaction and passes that summary in the instruction.
    pub(super) async fn summarize_messages(
        &self,
        session_id: &str,
        mut messages: Vec<ChatMessage>,
        previous: Option<&str>,
        tools: &[ToolDefinition],
        incremental: bool,
    ) -> Result<String> {
        let todos = self
            .todos
            .lock()
            .await
            .get(session_id)
            .cloned()
            .unwrap_or_default();
        let mut instruction = String::from(if incremental {
            "You are updating the rolling summary of a coding-agent conversation. The messages \
             above are only the new turns since the previous summary below. Merge them into one \
             consolidated summary so another agent can continue the work without re-reading the \
             log.\n\n"
        } else {
            "You are compacting a coding-agent conversation. Summarize the conversation above: \
             the earlier messages are the exact conversation prefix. Write a structured summary \
             that replaces the older messages, so another agent can resume the work without \
             re-reading the log.\n\n"
        });
        instruction.push_str(
            "Summarize only what the user and the assistant said and did. Leave out instructions \
             and setup the assistant was given rather than told by the user: repository \
             conventions, instruction files such as AGENTS.md, and environment details like the \
             session id. The next agent receives current versions of all of these separately.\n\n\
             Use this format for your response; omit sections that do not apply. Do not include \
             the <template> tags in your response.\n",
        );
        instruction.push_str(COMPACTION_TEMPLATE);
        instruction.push_str("\n\n");
        instruction.push_str(COMPACTION_RULES);
        if !todos.is_empty() {
            instruction.push_str("\n\nCurrent task list (preserve it):\n");
            instruction.push_str(&todo_context(&todos));
        }
        if let Some(previous) = previous.map(str::trim).filter(|text| !text.is_empty()) {
            instruction.push_str(
                "\n\nPrevious rolling summary. Update it with the new conversation. Newer history \
                 takes precedence over it, but preserve anything the new turns do not contradict, \
                 supersede, resolve, or make stale: still-valid goals, decisions, file paths, and \
                 next steps. Move completed work out of Active, remove resolved blockers and \
                 answered questions, and keep unresolved work. Rewrite it in the format above if \
                 it uses a different structure:\n\n",
            );
            instruction.push_str(&cap_text(previous, 12_000));
        }
        instruction.push_str(if incremental {
            "\n\nUpdate the summary now, covering both the previous summary and the new turns, so \
             one fresh context window can continue the work. Do not continue the task or call \
             tools. Return only the updated Markdown sections, without the <template> tags or any \
             preamble."
        } else {
            "\n\nWrite the summary now. Do not continue the task or call tools. Return only the \
             structured summary in the requested format, without the <template> tags or any \
             preamble."
        });
        // Keep the conversation as the exact prefix and append the instruction
        // as a user turn. This is deliberately not a new system message.
        messages.push(ChatMessage::user(instruction));
        let config = self.config.load();
        let session = self.require_session(session_id)?;
        // Summaries use the session's own model, not the background helper
        // model. The conversation prefix is replayed above, so the same model
        // and tool set let the provider reuse the warm prompt cache. A
        // `model_for_background` pin would miss that cache in plan mode and
        // whenever `/model` selected a different executor.
        let model = self.model_for_session(&session);
        let cancel = crate::cancel::Cancel::default();
        let route = config.route(&model);
        let provider = self.provider.load_full();
        let mut streamed = CompactionStream::new(&self.bus, session_id);
        let completion = provider
            .stream_chat(
                &messages,
                &route,
                tools,
                &cancel,
                |delta| {
                    if let crate::provider::StreamDelta::Content(text) = delta {
                        streamed.push(text);
                    }
                },
                |_| {},
            )
            .await
            .map_err(|err| rpc("provider", format!("summary failed: {err}")))?;
        // Send the last batch before the `ContextCompacted` event, which is
        // what replaces the live block with the stored one.
        streamed.flush();
        let summary = strip_template_tags(&completion.text).to_string();
        if summary.is_empty() {
            return Err(rpc("provider", "the model returned an empty summary"));
        }
        Ok(format!("{COMPACTION_PREFIX}\n\n{summary}"))
    }

    /// Bring the request back under `context.auto_compact_threshold` of the
    /// budget by summarizing history. Normal calls queue a background summary
    /// and return immediately; the next ledger rebuild (the next tool round or
    /// the next turn) loads the `ContextCompacted` event.
    ///
    /// `wait` is reserved for provider context-length recovery: the request
    /// has already failed, so it must be smaller before the retry and there is
    /// no next loop to defer to. Every other auto-compaction is asynchronous.
    ///
    /// The returned flag means "a reduction was queued or applied".
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn auto_compact_if_needed(
        self: &Arc<Self>,
        session_id: &str,
        turn_id: &str,
        ledger: Ledger,
        force: bool,
        wait: bool,
        tools: &[ToolDefinition],
        events: &mut Vec<Event>,
        last_seq: &mut u64,
        static_context: &StaticContext,
    ) -> (Ledger, bool) {
        let config = self.config.load();
        let info = ledger.info();
        let threshold = config.context.auto_compact_threshold;
        if info.budget_tokens == 0 {
            return (ledger, false);
        }
        let over_threshold = (info.untrimmed_tokens as f64) > threshold * info.budget_tokens as f64;
        if !force && !over_threshold {
            return (ledger, false);
        }
        // A summary that did not free enough room, or a provider failure,
        // leaves the context over the threshold. Don't repeat it until new
        // conversation arrives. Manual compaction and forced recovery bypass
        // this.
        let newest_seq = ledger.message_range().map(|(_, to)| to).unwrap_or(0);
        if !force && !self.auto_compaction_allowed(session_id, newest_seq) {
            return (ledger, false);
        }
        // Recovery keeps only the newest turn; normal pressure keeps the
        // configured minimum or a share of the budget, whichever is larger.
        let keep_tokens = if force {
            0
        } else {
            config.context.keep_tokens(info.budget_tokens)
        };
        let chunk_tokens = auto_compact_chunk_tokens(info.budget_tokens, keep_tokens);
        // Fold at most one segment per attempt so an early compaction stays a
        // small, cache-friendly summary. If the retention window covers the
        // whole conversation (a single very long turn), reclaim the oldest
        // steps instead of falling back to request trimming.
        let range = ledger
            .auto_compact_range_tokens_segmented(keep_tokens, chunk_tokens)
            .or_else(|| ledger.auto_compact_range_tokens_segmented(0, chunk_tokens));
        let Some((from_seq, to_seq)) = range else {
            crate::log_warn!(
                "eixd: auto-compaction skipped: no summarizable range ({} of {})",
                info.untrimmed_tokens,
                info.budget_tokens
            );
            return (ledger, false);
        };
        if ledger.overlaps_compaction(from_seq, to_seq) {
            return (ledger, false);
        }
        let (messages, tokens) = ledger.range_stats(from_seq, to_seq);
        if messages == 0 {
            return (ledger, false);
        }
        // A `compact.before` hook can keep this history verbatim, for example
        // to archive it first. A denial leaves the ledger untouched; budget
        // trimming still applies, so the request can proceed.
        if let Some(reason) = self
            .plugins
            .run_compact_before(session_id, turn_id, from_seq, to_seq, messages, tokens)
            .await
        {
            crate::log_warn!(
                "eixd: auto-compaction skipped by plugin: {}",
                redact(&reason)
            );
            return (ledger, false);
        }
        let request = CompactionRequest {
            manual: false,
            force,
            from_seq: Some(from_seq),
            to_seq: Some(to_seq),
            summary: None,
            generate: true,
            turn_id: Some(turn_id.to_string()),
            tools: tools.to_vec(),
        };
        if !wait {
            // Fire and forget: the summary runs beside the turn, and the next
            // round refreshes events and reloads a smaller ledger. This is the
            // normal path, so a provider summary never stalls the model.
            self.request_compaction(session_id, request);
            return (ledger, true);
        }
        // Context-length recovery has no next loop: apply it before retrying.
        match self.run_compaction(session_id, request).await {
            Ok(true) => {}
            Ok(false) => {
                // A background summary may have landed while this request was
                // waiting, in which case the range now overlaps. Reload before
                // declaring failure so its smaller ledger can be retried.
                if let Err(err) = self.refresh_turn_events(session_id, events, last_seq).await {
                    crate::log_error!("eixd: auto-compaction event refresh failed: {err:#}");
                    return (ledger, false);
                }
                match self
                    .build_ledger_from_events(session_id, tools, events, static_context)
                    .await
                {
                    Ok(rebuilt) if rebuilt.info().total_tokens < ledger.info().total_tokens => {
                        self.emit_context(session_id, &rebuilt);
                        return (rebuilt, true);
                    }
                    _ => return (ledger, false),
                }
            }
            Err(err) => {
                crate::log_warn!("eixd: auto-compaction skipped: {err:#}");
                return (ledger, false);
            }
        }
        if let Err(err) = self.refresh_turn_events(session_id, events, last_seq).await {
            crate::log_error!("eixd: auto-compaction event refresh failed: {err:#}");
            return (ledger, true);
        }
        match self
            .build_ledger_from_events(session_id, tools, events, static_context)
            .await
        {
            Ok(ledger) => {
                self.emit_context(session_id, &ledger);
                (ledger, true)
            }
            Err(err) => {
                crate::log_error!("eixd: auto-compaction reload failed: {err:#}");
                (ledger, true)
            }
        }
    }

    /// `/clear`: turn the session into an empty one. The stored transcript,
    /// drafts, goals, schedules, undo snapshots and pending patches are
    /// deleted, and so is the workspace memory. The row itself (name, cwd,
    /// model, worktree) stays so the pane keeps its identity.
    pub(super) async fn context_clear(
        &self,
        params: ContextClearParams,
    ) -> Result<eix_core::ContextLedgerResult> {
        let session = self.require_session(&params.session_id)?;
        if session.status.is_busy() {
            return Err(rpc(
                "busy",
                "cancel the running turn before clearing the session",
            ));
        }
        // Clear the workspace memory first: if the file cannot be removed,
        // abort before touching the event log so `/clear` is not half-applied.
        self.memory.clear(&session.cwd).await?;
        // Drop approvals before resetting the log: their resolution events
        // belong to the session being cleared, not to the fresh one.
        self.clear_approvals(&params.session_id, "context cleared")
            .await;
        self.store.reset_session_async(&params.session_id).await?;
        self.todos.lock().await.remove(&params.session_id);
        // `reset_session` cleared the queue together with the event log.
        self.inputs.lock().await.remove(&params.session_id);
        self.always.lock().await.remove(&params.session_id);
        self.skill_tools.lock().await.remove(&params.session_id);
        self.temporary_modes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&params.session_id);
        self.worktree_creating
            .lock()
            .await
            .remove(&params.session_id);
        if let Some(cancel) = self.btws.lock().await.remove(&params.session_id) {
            cancel.cancel();
        }
        self.staging.clear_session(&params.session_id);
        let _ = self
            .new_context_requests
            .lock()
            .map(|mut pending| pending.remove(&params.session_id));
        self.remove_spill(&params.session_id);
        self.clear_compaction_guard(&params.session_id);
        let ledger = self.build_ledger(&params.session_id).await?;
        self.emit_context(&params.session_id, &ledger);
        self.emit_value("session.reset", json!({ "session_id": params.session_id }));
        Ok(ledger.info())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fingerprint(seq: u64) -> LedgerFingerprint {
        LedgerFingerprint {
            seq,
            config_rev: 0,
            mode: SessionMode::Chat,
            token_scale: 1.0f64.to_bits(),
            tool_output_cap: 1_000,
            budget: 100_000,
            model: "mock-model".into(),
            goal: None,
            contributors: Vec::new(),
        }
    }

    fn cache_with(seq: u64, tokens: usize) -> HashMap<String, CachedLedgerInfo> {
        let mut cache = HashMap::new();
        cache.insert(
            "s".to_string(),
            CachedLedgerInfo {
                fingerprint: fingerprint(seq),
                built_at: Instant::now(),
                info: eix_core::ContextLedgerResult {
                    total_tokens: tokens,
                    ..Default::default()
                },
            },
        );
        cache
    }

    #[test]
    fn auto_compaction_segments_stay_bounded() {
        // A small window still folds a useful segment but never more than the
        // whole budget.
        assert_eq!(auto_compact_chunk_tokens(64_000, 8_000), 32_000);
        // Very large windows stop at the ceiling instead of summarizing
        // hundreds of thousands of tokens in one call.
        assert_eq!(auto_compact_chunk_tokens(2_000_000, 24_000), 128_000);
        assert_eq!(auto_compact_chunk_tokens(4_000, 1_000), 4_000);
        // Retention larger than the chunk still leaves the segment room for
        // something new, but the budget is the hard limit.
        assert_eq!(auto_compact_chunk_tokens(80_000, 100_000), 80_000);
        assert_eq!(auto_compact_chunk_tokens(0, 0), 1);
    }

    #[test]
    fn a_failed_summary_falls_back_to_a_rollover_note() {
        let first = fallback_compaction_summary(None, 12, 40_000, "was unavailable");
        assert!(first.starts_with(COMPACTION_PREFIX));
        assert!(first.contains("12 earlier messages"));
        assert!(first.contains("was unavailable"));
        // A rolling compaction keeps the previous summary and appends the note
        // instead of dropping the earlier context.
        let rolling = fallback_compaction_summary(Some(&first), 3, 900, "did not shrink");
        assert!(rolling.contains(&first));
        assert!(rolling.contains("did not shrink"));
    }

    #[test]
    fn identical_ledgers_are_not_rebroadcast() {
        let mut last = HashMap::new();
        let first = Arc::new(eix_core::ContextLedgerResult {
            total_tokens: 42,
            ..Default::default()
        });
        assert!(record_context_emit(&mut last, "s", &first));
        // The same numbers after a rebuild are a no-op.
        assert!(!record_context_emit(&mut last, "s", &first));
        // A real change, or a different session, emits again.
        let changed = Arc::new(eix_core::ContextLedgerResult {
            total_tokens: 43,
            ..Default::default()
        });
        assert!(record_context_emit(&mut last, "s", &changed));
        assert!(record_context_emit(&mut last, "t", &changed));
    }

    #[test]
    fn cached_info_reuses_only_matching_young_entries() {
        let cache = cache_with(1, 7);
        let hit = cached_ledger_info(&cache, "s", &fingerprint(1), Duration::from_secs(10));
        assert_eq!(hit.map(|info| info.total_tokens), Some(7));
        // A different event sequence means the transcript moved.
        assert!(
            cached_ledger_info(&cache, "s", &fingerprint(2), Duration::from_secs(10)).is_none()
        );
        // A different session never reuses another one's ledger.
        assert!(
            cached_ledger_info(&cache, "other", &fingerprint(1), Duration::from_secs(10)).is_none()
        );
        // Past the fallback age the entry is rebuilt even without a change.
        assert!(cached_ledger_info(&cache, "s", &fingerprint(1), Duration::ZERO).is_none());
    }
}
