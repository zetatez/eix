use super::*;

impl Daemon {
    pub(super) fn announce_patch(&self, session: &Session) {
        self.emit_value(
            "session.attention",
            json!({
                "session_id": session.id,
                "status": SessionStatus::AwaitingApproval.as_str(),
            }),
        );
        self.notify_attention(session, SessionStatus::AwaitingApproval);
    }

    /// Record a write that was committed to disk without a review prompt
    /// (`approval = "auto"` or an explicit `allow` rule).
    pub(super) fn record_auto_patch(
        &self,
        session_id: &str,
        call: &ToolCall,
        path: &str,
        reason: &str,
        diff: Option<&str>,
        hunks: &[usize],
    ) -> Result<()> {
        let patch_id = Uuid::new_v4().to_string();
        let event = self.store.append_event(
            session_id,
            EventKind::PatchApplied,
            payload(&PatchResultPayload {
                patch_id: patch_id.clone(),
                call_id: call.id.clone(),
                path: path.to_string(),
                applied: true,
                conflict: false,
                hunks: hunks.to_vec(),
                snapshot_id: None,
                diff: diff.map(str::to_string),
                message: Some(reason.to_string()),
            }),
        )?;
        self.emit_event(&event);
        self.emit_value(
            "patch.applied",
            json!({
                "session_id": session_id,
                "patch_id": patch_id,
                "call_id": call.id,
                "path": path,
                "applied": true,
                "auto": true,
                "hunks": hunks,
            }),
        );
        Ok(())
    }

    /// Apply or reject a staged patch. An empty `patch_id` targets the oldest
    /// pending patch in the session (used by `eix approve` / `eix deny`).
    pub(super) async fn decide_patch(
        &self,
        session_id: &str,
        patch_id: &str,
        decision: ApprovalDecision,
        hunks: Option<Vec<usize>>,
        reason: Option<String>,
        scope: ApprovalScope,
    ) -> Result<PatchResult> {
        let patch = if patch_id.is_empty() {
            self.staging.oldest(session_id)
        } else {
            self.staging.get(session_id, patch_id)
        };
        let Some(patch) = patch else {
            return Ok(PatchResult {
                accepted: false,
                applied: false,
                conflict: false,
                message: Some("no pending patch".to_string()),
            });
        };
        let Some(patch) = self.staging.take(session_id, &patch.patch_id) else {
            return Ok(PatchResult {
                accepted: false,
                applied: false,
                conflict: false,
                message: Some("no pending patch".to_string()),
            });
        };

        if decision == ApprovalDecision::Always {
            self.remember_always(
                session_id,
                &patch.tool,
                &json!({"path": patch.label.clone()}),
                scope,
            )
            .await;
        }

        if decision == ApprovalDecision::Deny {
            self.emit_patch_result(
                session_id,
                EventKind::PatchRejected,
                &patch,
                false,
                false,
                Vec::new(),
                None,
                reason.clone(),
                None,
            )?;
            self.emit_value(
                "patch.rejected",
                json!({
                    "session_id": session_id,
                    "patch_id": patch.patch_id,
                    "call_id": patch.call_id,
                    "path": patch.label,
                    "reason": reason,
                }),
            );
            self.refresh_session(session_id);
            return Ok(PatchResult {
                accepted: true,
                applied: false,
                conflict: false,
                message: reason,
            });
        }

        let cwd = self.require_session(session_id)?.cwd;
        let mut plan = tools::build_plan(
            patch.path.clone(),
            patch.label.clone(),
            patch.old.clone(),
            patch.new.clone(),
            &self.config.load(),
        );
        if patch.formatted {
            plan = plan.mark_formatted();
        }
        if let Err(err) = plan.verify_unchanged().await {
            let message = format!("{err:#}");
            self.emit_patch_result(
                session_id,
                EventKind::PatchConflict,
                &patch,
                false,
                true,
                Vec::new(),
                None,
                Some(message.clone()),
                None,
            )?;
            self.emit_value(
                "patch.conflict",
                json!({
                    "session_id": session_id,
                    "patch_id": patch.patch_id,
                    "call_id": patch.call_id,
                    "path": patch.label,
                    "message": message,
                }),
            );
            self.refresh_session(session_id);
            return Ok(PatchResult {
                accepted: true,
                applied: false,
                conflict: true,
                message: Some(message),
            });
        }

        // The snapshot now happens as close to the write as possible.
        let (snapshot_id, snapshot_warning) = if self.config.load().tools.snapshots {
            let result = self
                .snapshots
                .capture_file(session_id, &patch.tool, &patch.call_id, &cwd, &patch.path)
                .await;
            self.record_snapshot(session_id, &patch.tool, &patch.call_id, Scope::File, result)
                .await?
        } else {
            (None, None)
        };

        let config = self.config.load();
        let outcome = tools::apply_plan(&plan, hunks.as_deref(), &cwd, &config).await;
        if !outcome.ok {
            // Keep the proposal so the user can retry after fixing the problem.
            self.staging.restore(patch.clone())?;
            return Ok(PatchResult {
                accepted: true,
                applied: false,
                conflict: false,
                message: Some(outcome.output),
            });
        }
        let mut message = match snapshot_warning {
            Some(warning) => format!("{}\n[snapshot failed: {warning}]", outcome.output),
            None => outcome.output.clone(),
        };
        message.push_str(
            &self
                .lsp_notes(&config, &cwd, std::slice::from_ref(&patch.path))
                .await,
        );
        let applied_hunks = hunks.unwrap_or_default();
        let applied_diff = tools::refresh_plan(&plan, &config).await.diff().to_string();
        self.emit_patch_result(
            session_id,
            EventKind::PatchApplied,
            &patch,
            true,
            false,
            applied_hunks.clone(),
            snapshot_id,
            Some(message.clone()),
            Some(applied_diff),
        )?;
        self.emit_value(
            "patch.applied",
            json!({
                "session_id": session_id,
                "patch_id": patch.patch_id,
                "call_id": patch.call_id,
                "path": patch.label,
                "applied": true,
                "hunks": applied_hunks,
            }),
        );
        self.refresh_session(session_id);
        Ok(PatchResult {
            accepted: true,
            applied: true,
            conflict: false,
            message: Some(message),
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn emit_patch_result(
        &self,
        session_id: &str,
        kind: EventKind,
        patch: &StagedPatch,
        applied: bool,
        conflict: bool,
        hunks: Vec<usize>,
        snapshot_id: Option<String>,
        message: Option<String>,
        diff: Option<String>,
    ) -> Result<()> {
        let event = self.store.append_event(
            session_id,
            kind,
            payload(&PatchResultPayload {
                patch_id: patch.patch_id.clone(),
                call_id: patch.call_id.clone(),
                path: patch.label.clone(),
                applied,
                conflict,
                hunks,
                snapshot_id,
                diff,
                message,
            }),
        )?;
        self.emit_event(&event);
        Ok(())
    }

    /// Re-broadcast a session after a patch decision so frontends that
    /// optimistically showed an attention badge catch up with the store.
    pub(super) fn refresh_session(&self, session_id: &str) {
        if let Ok(session) = self.require_session(session_id) {
            self.emit_session(&session);
        }
    }

    /// Load one raster image from the workspace and base64-encode it for the
    /// provider. SVG and files over 10 MiB are rejected so a tool call cannot
    /// balloon the transcript.
    pub(super) async fn view_image(
        &self,
        session: &Session,
        args: &Value,
    ) -> (bool, String, Vec<ImagePart>) {
        const MAX_IMAGE_BYTES: u64 = 10 * 1024 * 1024;
        let config = self.tool_config(session);
        let raw = args.get("path").and_then(Value::as_str).unwrap_or_default();
        let path = match tools::resolve_path_in(&session.cwd, raw, &config) {
            Ok(path) => path,
            Err(err) => return (false, format!("{err:#}"), Vec::new()),
        };
        let mime = match path
            .extension()
            .and_then(|ext| ext.to_str())
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            Some("png") => "image/png",
            Some("jpg" | "jpeg") => "image/jpeg",
            Some("gif") => "image/gif",
            Some("webp") => "image/webp",
            Some("bmp") => "image/bmp",
            Some(other) => {
                return (
                    false,
                    format!(
                        "unsupported image extension {other:?}; use png, jpg, gif, webp or bmp"
                    ),
                    Vec::new(),
                )
            }
            None => {
                return (
                    false,
                    format!("{} has no image extension", path.display()),
                    Vec::new(),
                )
            }
        };
        let size = match tokio::fs::metadata(&path).await {
            Ok(meta) => meta.len(),
            Err(err) => {
                return (
                    false,
                    format!("cannot read {}: {err}", path.display()),
                    Vec::new(),
                )
            }
        };
        if size > MAX_IMAGE_BYTES {
            return (
                false,
                format!(
                    "{} is {size} bytes; the image limit is {MAX_IMAGE_BYTES}",
                    path.display()
                ),
                Vec::new(),
            );
        }
        let bytes = match tokio::fs::read(&path).await {
            Ok(bytes) => bytes,
            Err(err) => {
                return (
                    false,
                    format!("cannot read {}: {err}", path.display()),
                    Vec::new(),
                )
            }
        };
        let data = base64::engine::general_purpose::STANDARD.encode(bytes);
        let detail = args.get("detail").and_then(Value::as_str).unwrap_or("high");
        (
            true,
            format!(
                "loaded {} ({} bytes, {detail} detail)",
                path.strip_prefix(&session.cwd).unwrap_or(&path).display(),
                size
            ),
            vec![ImagePart {
                mime: mime.to_string(),
                data,
            }],
        )
    }

    /// Execute a built-in that needs daemon state. The concurrent read-only
    /// path and the sequential fallback both go through this, so a batched
    /// `read_file`/`exec_command` behaves exactly like a single call (process
    /// registry, sandboxing, output formatting, limits).
    /// Returning `None` means the caller should use `tools::execute_in`.
    pub(super) async fn builtin_outcome(
        &self,
        session_id: &str,
        tool: &str,
        args: &Value,
        cancel: &crate::cancel::Cancel,
    ) -> Option<tools::ToolOutcome> {
        match tool {
            "read_file" => {
                let started = std::time::Instant::now();
                let session = match self.require_session(session_id) {
                    Ok(session) => session,
                    Err(err) => {
                        return Some(tools::ToolOutcome {
                            ok: false,
                            output: format!("{err:#}"),
                            duration_ms: started.elapsed().as_millis() as u64,
                        })
                    }
                };
                let config = self.tool_config(&session);
                let cwd = session.cwd.clone();
                let args = args.clone();
                // Reading is synchronous. Running it on a runtime worker
                // stalls unrelated sessions' streams, so keep the blocking
                // pass off the async scheduler.
                let result =
                    tokio::task::spawn_blocking(move || tools::read_file(&args, &cwd, &config))
                        .await
                        .unwrap_or_else(|err| Err(anyhow::anyhow!("file tool task failed: {err}")));
                Some(match result {
                    Ok(output) => tools::ToolOutcome {
                        ok: true,
                        output,
                        duration_ms: started.elapsed().as_millis() as u64,
                    },
                    Err(err) => tools::ToolOutcome {
                        ok: false,
                        output: format!("{err:#}"),
                        duration_ms: started.elapsed().as_millis() as u64,
                    },
                })
            }
            // `tools::execute_in` starts a bare child process; the daemon
            // registry owns sessions, sandboxing, output truncation and the
            // read cache. Use it on both paths.
            "exec_command" if !cancel.load(Ordering::Relaxed) => {
                Some(self.exec_command_outcome(session_id, args, None).await)
            }
            // Read-only MCP tools join parallel segments, so resolve the
            // server and run the network call outside the catalog lock.
            tool if tool.starts_with(crate::mcp::PREFIX) => Some(self.call_mcp(tool, args).await),
            _ => None,
        }
    }

    /// `exec_command`: start a command, wait up to `yield_time_ms`, and return
    /// its output or a session id for `write_stdin`. The flag is true when the
    /// command was wrapped in `bwrap`, so the caller can offer an escalation
    /// retry after a sandbox denial.
    ///
    /// When `locks` is given, the permit is taken inside, immediately before
    /// the spawn, and released the moment the command exits or yields: the
    /// lock window is the subprocess lifetime and nothing around it — plan
    /// resolution, cache invalidation, output formatting and the cache put all
    /// run unlocked.
    pub(super) async fn exec_command_locked(
        &self,
        session_id: &str,
        args: &Value,
        locks: Option<(&Path, &LockOwner, &[PathBuf])>,
    ) -> (tools::ToolOutcome, bool) {
        let sandboxed = self.command_runs_sandboxed(session_id, args);
        (
            self.exec_command_outcome(session_id, args, locks).await,
            sandboxed,
        )
    }

    /// Recompute only the sandbox decision for a command. `command_plan_with`
    /// is cheap and pure apart from path canonicalization, so this avoids
    /// threading a flag through every early return in the executor.
    pub(super) fn command_runs_sandboxed(&self, session_id: &str, args: &Value) -> bool {
        let Ok(session) = self.require_session(session_id) else {
            return false;
        };
        self.command_plan(&session, args)
            .is_ok_and(|plan| plan.sandboxed)
    }

    /// Resolve an `exec_command` line for the session. Full runs shell
    /// commands unsandboxed, matching the mode's declared behavior; other modes
    /// keep the configured sandbox unless the call asks to escalate.
    pub(super) fn command_plan(
        &self,
        session: &Session,
        args: &Value,
    ) -> Result<tools::CommandPlan> {
        let command = args
            .get("cmd")
            .or_else(|| args.get("command"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let cwd = args
            .get("workdir")
            .or_else(|| args.get("cwd"))
            .and_then(Value::as_str);
        let mut options = tools::command_options(args);
        if self.session_mode(session).allows_unsandboxed_exec() {
            options.escalated = true;
        }
        let mut plan = tools::command_plan_with(
            command,
            cwd,
            &session.cwd,
            session.worktree.as_deref(),
            &self.config.load(),
            options,
        )?;
        // Parallel worktrees otherwise each build into their own `target/`,
        // which multiplies both time and disk. A project that opts in shares one
        // directory; the variable is scoped to this command, not exported.
        if let Some(root) = self.project_root_for(session) {
            if eix_core::ProjectConventions::load(&root).shared_target {
                plan.env.push((
                    std::ffi::OsString::from("CARGO_TARGET_DIR"),
                    root.join("target").into_os_string(),
                ));
            }
        }
        Ok(plan)
    }

    pub(super) async fn exec_command_outcome(
        &self,
        session_id: &str,
        args: &Value,
        locks: Option<(&Path, &LockOwner, &[PathBuf])>,
    ) -> tools::ToolOutcome {
        let started = Instant::now();
        let command = args
            .get("cmd")
            .or_else(|| args.get("command"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if command.trim().is_empty() {
            return tools::ToolOutcome {
                ok: false,
                output: "cmd must not be empty".to_string(),
                duration_ms: started.elapsed().as_millis() as u64,
            };
        }
        let session = match self.require_session(session_id) {
            Ok(session) => session,
            Err(err) => {
                return tools::ToolOutcome {
                    ok: false,
                    output: format!("{err:#}"),
                    duration_ms: started.elapsed().as_millis() as u64,
                }
            }
        };
        let plan = match self.command_plan(&session, args) {
            Ok(plan) => plan,
            Err(err) => {
                return tools::ToolOutcome {
                    ok: false,
                    output: format!("{err:#}"),
                    duration_ms: started.elapsed().as_millis() as u64,
                }
            }
        };
        let max_bytes = output_cap(args, self.config.load().tools.max_output_bytes);
        let cwd = plan.cwd.display().to_string();
        let timeout = args
            .get("timeout_ms")
            .and_then(Value::as_u64)
            .filter(|ms| *ms > 0)
            .map(Duration::from_millis);
        let wait = timeout.map_or_else(
            || yield_time(args, 10_000),
            |timeout| yield_time(args, 10_000).min(timeout),
        );
        // The model often reruns an identical command after receiving its
        // session id. Reuse that process and point at `write_stdin`; starting a
        // second copy wastes work and splits the output across sessions. Honor
        // the same yield so a duplicate call still acts as a useful poll.
        if let Some(process) =
            duplicate_running(&self.processes.list(Some(session_id)), command, &cwd)
        {
            let _ = self
                .processes
                .wait_for_exit(session_id, &process.id, wait)
                .await;
            if let Ok(output) = self
                .processes
                .snapshot(session_id, Some(&process.id), max_bytes)
            {
                let started_secs = now_ms().saturating_sub(process.started_ms).max(0) as u64 / 1000;
                let text = if output.status.is_running() {
                    format!(
                        "This exact command is already running as session {} (started {started_secs}s ago); not started again. Use write_stdin with session_id {:?} (empty chars) instead of rerunning it.\n\n{}",
                        process.id,
                        process.id,
                        format_process_output(&output)
                    )
                } else {
                    format!(
                        "[this exact command had already finished; reused its result instead of running it again]\n{}",
                        format_process_output(&output)
                    )
                };
                return tools::ToolOutcome {
                    ok: true,
                    output: tools::cap_output(text, self.config.load().tools.max_output_bytes),
                    duration_ms: started.elapsed().as_millis() as u64,
                };
            }
        }
        let cacheable = command_is_parallel_readonly(args, &plan.cwd);
        let cache_key = cacheable.then(|| read_cache_key(session_id, &plan.cwd, command, args));
        if let Some(key) = cache_key.as_deref() {
            if let Some(outcome) = self.read_cache.lock().await.get(key, Instant::now()) {
                return tools::ToolOutcome {
                    duration_ms: started.elapsed().as_millis() as u64,
                    ..outcome
                };
            }
        }
        if !cacheable {
            // This command may change the workspace even if it later fails.
            // Drop cached reads before running it, not after.
            self.read_cache.lock().await.invalidate();
        }
        // The permit opens here and closes the moment the command stops or
        // yields. Everything above — resolving the plan, the duplicate check,
        // dropping cached reads — ran without it, and everything below reads
        // and formats the output without it. The irreducible window for a
        // command is the subprocess lifetime, and nothing else is inside it.
        let mut permit = match locks {
            Some((cwd, owner, paths)) => match self
                .write_locks
                .try_acquire(cwd, paths, owner, WRITE_LOCK_WAIT)
                .await
            {
                Ok(permit) => Some(permit),
                Err(err) => {
                    return tools::ToolOutcome {
                        ok: false,
                        output: format!("{err:#}"),
                        duration_ms: started.elapsed().as_millis() as u64,
                    }
                }
            },
            None => None,
        };
        let info = match self.processes.start(session_id, command, plan).await {
            Ok(info) => info,
            Err(err) => {
                return tools::ToolOutcome {
                    ok: false,
                    output: format!("{err:#}"),
                    duration_ms: started.elapsed().as_millis() as u64,
                }
            }
        };
        let exited = self
            .processes
            .wait_for_exit(session_id, &info.id, wait)
            .await;
        // The command has finished or yielded; release before its output is
        // read, so a backgrounded server does not pin the path either.
        drop(permit.take());
        if let Err(err) = exited {
            return tools::ToolOutcome {
                ok: false,
                output: format!("{err:#}"),
                duration_ms: started.elapsed().as_millis() as u64,
            };
        }
        let output = match self
            .processes
            .write_stdin(session_id, &info.id, "", Duration::ZERO, max_bytes)
            .await
        {
            Ok(output) => output,
            Err(err) => {
                return tools::ToolOutcome {
                    ok: false,
                    output: format!("{err:#}"),
                    duration_ms: started.elapsed().as_millis() as u64,
                }
            }
        };
        let text = format_process_output(&output);
        let still_running = self
            .processes
            .list(Some(session_id))
            .iter()
            .any(|process| process.id == info.id && process.status.is_running());
        // `timeout_ms` is a hard runtime limit, not just an early yield: kill
        // the process group when it is still running and report why.
        if let Some(timeout) = timeout {
            if still_running {
                let _ = self.processes.kill(&info.id);
                let _ = self
                    .processes
                    .wait_for_exit(session_id, &info.id, Duration::from_millis(500))
                    .await;
                return tools::ToolOutcome {
                    ok: false,
                    output: tools::cap_output(
                        format!("command timed out after {}ms\n{text}", timeout.as_millis()),
                        self.config.load().tools.max_output_bytes,
                    ),
                    duration_ms: started.elapsed().as_millis() as u64,
                };
            }
        }
        let outcome = tools::ToolOutcome {
            ok: true,
            output: tools::cap_output(text, self.config.load().tools.max_output_bytes),
            duration_ms: started.elapsed().as_millis() as u64,
        };
        if cacheable && !still_running {
            if let Some(key) = cache_key {
                self.read_cache
                    .lock()
                    .await
                    .put(key, outcome.clone(), Instant::now());
            }
        }
        outcome
    }

    /// `write_stdin`: write to a running session and return new output.
    /// `write_stdin`: write to a running session and return new output.
    pub(super) async fn write_stdin(&self, session_id: &str, args: &Value) -> tools::ToolOutcome {
        let started = Instant::now();
        let Some(id) = args.get("session_id").and_then(|value| {
            value
                .as_str()
                .map(str::to_string)
                .or_else(|| value.as_u64().map(|id| id.to_string()))
        }) else {
            return tools::ToolOutcome {
                ok: false,
                output: "write_stdin needs session_id".to_string(),
                duration_ms: started.elapsed().as_millis() as u64,
            };
        };
        let chars = args.get("chars").and_then(Value::as_str).unwrap_or("");
        // An empty poll is a wait. The registry waits until the process exits
        // or the progress-derived next-check time, and uses this value only as
        // a ceiling; 5s made the model spin on long downloads.
        let wait = yield_time(args, if chars.is_empty() { 30_000 } else { 1_000 });
        let max_bytes = output_cap(args, self.config.load().tools.max_output_bytes);
        match self
            .processes
            .write_stdin(session_id, &id, chars, wait, max_bytes)
            .await
        {
            Ok(output) => {
                if !chars.is_empty() {
                    // Input can change files or remote state; cached reads must
                    // not survive it.
                    self.read_cache.lock().await.invalidate();
                }
                let text = format_process_output(&output);
                tools::ToolOutcome {
                    ok: true,
                    output: tools::cap_output(text, self.config.load().tools.max_output_bytes),
                    duration_ms: started.elapsed().as_millis() as u64,
                }
            }
            Err(err) => tools::ToolOutcome {
                ok: false,
                output: format!("{err:#}"),
                duration_ms: started.elapsed().as_millis() as u64,
            },
        }
    }

    /// Approval-card / notification summary. MCP tools get a JSON argument
    /// preview; built-ins keep their tailored one-liners.
    pub(super) fn tool_summary(&self, tool: &str, args: &Value) -> String {
        if tool.starts_with(crate::mcp::PREFIX) {
            crate::mcp::summarize(tool, args)
        } else {
            tools::summarize(tool, args)
        }
    }

    pub(super) fn sandbox_status(
        &self,
        decision: &PermissionDecision,
        mode: SessionMode,
    ) -> &'static str {
        // Full runs shell commands unsandboxed regardless of the configured
        // sandbox, so reporting the configured mode here would mislead the
        // audit log and the approval card.
        if mode.allows_unsandboxed_exec() {
            return "off";
        }
        if decision.action == PermissionAction::Sandbox {
            return "sandbox";
        }
        match self.config.load().tools.sandbox {
            eix_core::SandboxMode::Off => "off",
            eix_core::SandboxMode::Auto | eix_core::SandboxMode::Required
                if !eix_core::sandbox::bwrap_available() =>
            {
                "unavailable"
            }
            eix_core::SandboxMode::Auto => "auto",
            eix_core::SandboxMode::Required => "required",
        }
    }

    /// Consult the model classifier for an unruled default `ask` in `auto`
    /// mode. Static screening runs first: statically low-risk asks go to the
    /// user unchanged, and only analyzer-flagged risk pays for a model call.
    /// Only a sufficiently confident `allow` changes the decision.
    pub(super) async fn classify_auto(
        &self,
        session: &Session,
        messages: &[ChatMessage],
        tool: &str,
        args: &Value,
        decision: &mut PermissionDecision,
        cancel: &crate::cancel::Cancel,
    ) -> Option<ClassifierAuditPayload> {
        if session.origin == SessionOrigin::Agent
            || !self.session_mode(session).uses_classifier()
            || decision.action != PermissionAction::Ask
            || decision.force_ask
            || decision.rule.is_some()
        {
            return None;
        }

        let config = self.config.load_full();
        let review = config.tools.review;
        if review == ReviewMode::Off {
            return None;
        }
        let max_context = config.tools.review_max_context_chars.max(1_000);
        let min_confidence = config.tools.review_min_confidence.clamp(0.0, 1.0);
        let timeout = std::time::Duration::from_secs(config.tools.review_timeout_secs.max(1));

        if crate::classifier::screen(tool, &decision.risk, crate::classifier::MAX_RISK)
            != crate::classifier::Screening::Risky
            || !crate::classifier::arguments_fit(args, max_context)
        {
            return None;
        }

        let intent = crate::classifier::intent_from_messages(messages, max_context);
        if intent.trim().is_empty() {
            return None;
        }
        let evidence = crate::classifier::evidence_from_messages(messages, max_context / 2);
        let model = config
            .tools
            .review_model
            .clone()
            .unwrap_or_else(|| self.model_for_background(session));
        let route = config.route(&model);
        let key = classifier_cache_key(session, tool, args, decision, &intent, &model);
        let now = Instant::now();

        // Shadow reviews never read or write the allow cache: a cached allow
        // must not hide a verdict the shadow run would have reached.
        if review == ReviewMode::Enforce {
            let mut cache = self.classifier_cache.lock().await;
            cache.retain(|_, item| item.expires > now);
            if let Some(item) = cache.get(&key) {
                let verdict = item.verdict.clone();
                if verdict.allow && verdict.confidence + f64::EPSILON >= min_confidence {
                    apply_classifier_verdict(decision, &verdict);
                    return Some(ClassifierAuditPayload {
                        decision: "allow".to_string(),
                        confidence: verdict.confidence,
                        reason: verdict.reason,
                        model,
                        cached: true,
                        latency_ms: 0,
                        mode: review.as_str().to_string(),
                        applied: true,
                        shadow: false,
                        evidence_chars: evidence.chars().count(),
                    });
                }
            }
        } else {
            self.classifier_cache.lock().await.clear();
        }

        let prompt = crate::classifier::prompt(
            &crate::classifier::ClassifierInput {
                workspace: &session.cwd,
                mode: SessionMode::Auto,
                tool,
                args,
                risk: &decision.risk,
                intent: &intent,
                evidence: &evidence,
            },
            max_context,
        );
        let started = Instant::now();
        let provider = self.provider.load_full();
        let verdict = match tokio::time::timeout(
            timeout,
            provider.stream_chat(&prompt, &route, &[], cancel, |_| {}, |_| {}),
        )
        .await
        {
            Ok(Ok(completion)) => {
                crate::classifier::parse_response(&completion.text, min_confidence)
            }
            Ok(Err(err)) => {
                crate::classifier::ClassifierVerdict::ask(format!("reviewer unavailable: {err}"))
            }
            Err(_) => crate::classifier::ClassifierVerdict::ask(format!(
                "reviewer timed out after {}s",
                timeout.as_secs()
            )),
        };
        let latency_ms = started.elapsed().as_millis().min(u64::MAX as u128) as u64;
        let applied = review == ReviewMode::Enforce;
        if applied {
            apply_classifier_verdict(decision, &verdict);
        }

        if applied && verdict.allow {
            let mut cache = self.classifier_cache.lock().await;
            cache.retain(|_, item| item.expires > Instant::now());
            cache.insert(
                key,
                CachedClassifier {
                    verdict: verdict.clone(),
                    expires: Instant::now()
                        .checked_add(crate::classifier::CACHE_TTL)
                        .unwrap_or_else(Instant::now),
                },
            );
        }

        Some(ClassifierAuditPayload {
            decision: if verdict.allow { "allow" } else { "ask" }.to_string(),
            confidence: verdict.confidence,
            reason: verdict.reason,
            model,
            cached: false,
            latency_ms,
            mode: review.as_str().to_string(),
            applied,
            shadow: review == ReviewMode::Shadow,
            evidence_chars: evidence.chars().count(),
        })
    }

    pub(super) fn record_permission(
        &self,
        session_id: &str,
        call_id: &str,
        tool: &str,
        decision: &PermissionDecision,
        mode: SessionMode,
        classifier: Option<&ClassifierAuditPayload>,
    ) -> Result<()> {
        let sandbox = self.sandbox_status(decision, mode);
        let event = self.store.append_event(
            session_id,
            EventKind::PermissionEvaluated,
            payload(&eix_core::PermissionEvaluatedPayload {
                call_id: call_id.to_string(),
                tool: tool.to_string(),
                action: decision.action.as_str().to_string(),
                risk: decision.risk.level.as_str().to_string(),
                risk_categories: decision
                    .risk
                    .categories
                    .iter()
                    .map(|category| category.as_str().to_string())
                    .collect(),
                reasons: decision.risk.reasons.clone(),
                rule: decision.rule_id().map(str::to_string),
                justification: decision.justification.clone(),
                rule_source: decision.rule_source().as_str().to_string(),
                sandbox: sandbox.to_string(),
                parsed_command: decision.risk.parsed_command(),
                classifier: classifier.cloned(),
            }),
        )?;
        self.emit_event(&event);
        Ok(())
    }

    /// Turn an approved "Always" into a narrow rule. Session scope is kept in
    /// memory; user scope also persists it, while project scope cannot widen
    /// permissions and therefore stays session-local.
    /// Tell the parent UI which child holds the workspace write lock. This is
    /// observability only: the lock itself is granted by the daemon, not the
    /// parent model.
    pub(super) fn report_agent_lock(&self, session: &Session, tool: &str, acquired: bool) {
        let Some(parent) = session.parent_id.as_deref() else {
            return;
        };
        self.emit_value(
            "agent.lock",
            json!({
                "session_id": parent,
                "agent_id": session.id,
                "name": session.name,
                "tool": tool,
                "acquired": acquired,
            }),
        );
    }

    pub(super) async fn remember_always(
        &self,
        session_id: &str,
        tool: &str,
        args: &Value,
        scope: ApprovalScope,
    ) {
        if scope == ApprovalScope::Once {
            return;
        }
        let rule = build_always_rule(tool, args, RuleSource::Session);
        // The current session always gets the narrow in-memory rule so the
        // next call is not delayed by a config reload. User scope additionally
        // persists it; project scope cannot grant `allow` (project config may
        // only tighten), so it stays session-local.
        if scope == ApprovalScope::User {
            let cwd = match self.require_session(session_id) {
                Ok(session) => session.cwd,
                Err(_) => {
                    self.always
                        .lock()
                        .await
                        .entry(session_id.to_string())
                        .or_default()
                        .push(rule);
                    return;
                }
            };
            if let Err(err) = self.append_rule(scope, &rule, &cwd) {
                crate::log_info!(
                    "eixd: could not persist permission rule: {}",
                    redact(&format!("{err:#}"))
                );
            }
        } else if scope == ApprovalScope::Project {
            crate::log_error!(
                "eixd: project scope cannot grant allow; keeping rule for this session"
            );
        }
        self.always
            .lock()
            .await
            .entry(session_id.to_string())
            .or_default()
            .push(rule);
    }

    pub(super) fn append_rule(
        &self,
        scope: ApprovalScope,
        rule: &PermissionRule,
        cwd: &Path,
    ) -> Result<()> {
        let path = match scope {
            ApprovalScope::User => eix_core::config::default_config_path(),
            ApprovalScope::Once | ApprovalScope::Session | ApprovalScope::Project => {
                let _ = cwd;
                return Ok(());
            }
        };
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("cannot create {}", parent.display()))?;
        }
        let mut text = String::new();
        if path.exists() {
            text = fs::read_to_string(&path)
                .with_context(|| format!("cannot read {}", path.display()))?;
            if !text.ends_with('\n') {
                text.push('\n');
            }
        }
        text.push_str("\n[[tools.rules]]\n");
        text.push_str(&format!("id = {}\n", toml_string(&rule.id)));
        text.push_str(&format!("tool = {}\n", toml_string(&rule.tool)));
        if let Some(path) = rule.path.as_deref() {
            text.push_str(&format!("path = {}\n", toml_string(path)));
        }
        if let Some(command) = rule.command.as_ref() {
            text.push_str("command = [");
            text.push_str(
                &command
                    .iter()
                    .map(|token| toml_string(token))
                    .collect::<Vec<_>>()
                    .join(", "),
            );
            text.push_str("]\n");
        }
        if let Some(signature) = rule.signature.as_deref() {
            text.push_str(&format!("signature = {}\n", toml_string(signature)));
        }
        text.push_str(&format!("action = {}\n", toml_string(rule.action.as_str())));
        let mut options = fs::OpenOptions::new();
        options.create(true).append(true);
        use std::io::Write as _;
        let mut file = options
            .open(&path)
            .with_context(|| format!("cannot open {}", path.display()))?;
        file.write_all(text.as_bytes())
            .with_context(|| format!("cannot append {}", path.display()))?;
        Ok(())
    }

    /// Run an MCP tool and cap its output like any other tool result.
    /// Run an MCP tool and cap its output like any other tool result.
    pub(super) async fn call_mcp(&self, tool: &str, args: &Value) -> tools::ToolOutcome {
        let started = Instant::now();
        // Hold the catalog lock only long enough to resolve the server. The
        // call itself takes the per-server client lock, so reads on different
        // servers (or unrelated sessions) overlap instead of queueing behind
        // one network round trip.
        let target = {
            let mcp = self.mcp.lock().await;
            mcp.tool_client(tool)
        };
        let result = match target {
            Ok((client, name)) => client.call_tool(&name, args).await,
            Err(err) => Err(err),
        }
        .map_err(|err| anyhow::anyhow!("{err:#}\nMCP outcome may be unknown. Do not repeat non-idempotent writes until remote state is verified; this call was not automatically retried."));
        self.mcp_outcome(result, started)
    }

    /// Read-only helpers for MCP resources and prompts.
    pub(super) async fn call_mcp_meta(&self, tool: &str, args: &Value) -> tools::ToolOutcome {
        enum Call {
            Done(Result<String>),
            ReadResource(crate::mcp::McpTarget, String),
            GetPrompt(crate::mcp::McpTarget, String, Value),
        }

        let started = Instant::now();
        let server = args.get("server").and_then(Value::as_str);
        let call = {
            let config = self.config.load();
            let mut mcp = self.mcp.lock().await;
            mcp.ensure_loaded(&config).await;
            mcp.refresh(&config).await;
            match tool {
                crate::mcp::LIST_RESOURCES => {
                    if args
                        .get("templates")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                    {
                        Call::Done(mcp.list_resource_templates(server))
                    } else {
                        Call::Done(mcp.list_resources(server))
                    }
                }
                crate::mcp::PROMPT => match args.get("action").and_then(Value::as_str) {
                    Some("list") => Call::Done(mcp.list_prompts(server)),
                    Some("get") => match (server, args.get("name").and_then(Value::as_str)) {
                        (Some(server), Some(name)) => match mcp.server_client(server) {
                            Ok(target) => Call::GetPrompt(
                                target,
                                name.to_string(),
                                args.get("arguments").cloned().unwrap_or_else(|| json!({})),
                            ),
                            Err(err) => Call::Done(Err(err)),
                        },
                        _ => Call::Done(Err(anyhow::anyhow!(
                            "mcp_prompt action=get needs `server` and `name`"
                        ))),
                    },
                    Some(other) => Call::Done(Err(anyhow::anyhow!(
                        "mcp_prompt action must be `list` or `get`, not {other:?}"
                    ))),
                    None => Call::Done(Err(anyhow::anyhow!(
                        "mcp_prompt needs `action = list` or `get`"
                    ))),
                },
                crate::mcp::READ_RESOURCE => {
                    match (server, args.get("uri").and_then(Value::as_str)) {
                        (Some(server), Some(uri)) => match mcp.server_client(server) {
                            Ok(target) => Call::ReadResource(target, uri.to_string()),
                            Err(err) => Call::Done(Err(err)),
                        },
                        _ => Call::Done(Err(anyhow::anyhow!(
                            "mcp_read_resource needs `server` and `uri`"
                        ))),
                    }
                }
                _ => Call::Done(Err(anyhow::anyhow!("unknown MCP helper {tool}"))),
            }
        };
        // The catalog lock is released before the request so one slow server
        // does not block catalog reads or calls to other servers.
        let result = match call {
            Call::Done(result) => result,
            Call::ReadResource(target, uri) => target.read_resource(&uri).await,
            Call::GetPrompt(target, name, arguments) => target.get_prompt(&name, &arguments).await,
        };
        self.mcp_outcome(result, started)
    }

    pub(super) fn mcp_outcome(
        &self,
        result: Result<String>,
        started: Instant,
    ) -> tools::ToolOutcome {
        match result {
            Ok(output) => tools::ToolOutcome {
                ok: true,
                output: tools::cap_output(output, self.config.load().tools.max_output_bytes),
                duration_ms: started.elapsed().as_millis() as u64,
            },
            Err(err) => tools::ToolOutcome {
                ok: false,
                output: format!("{err:#}"),
                duration_ms: started.elapsed().as_millis() as u64,
            },
        }
    }

    pub(super) async fn skill_allows(&self, session_id: &str, tool: &str) -> bool {
        let allowed = self.skill_tools.lock().await;
        let Some(patterns) = allowed.get(session_id) else {
            return true;
        };
        patterns
            .iter()
            .any(|pattern| wildcard_matches(pattern, tool))
    }

    pub(super) async fn remember_skill(&self, session_id: &str, args: &Value) {
        let Some(name) = args.get("name").and_then(Value::as_str) else {
            return;
        };
        let Ok(session) = self.require_session(session_id) else {
            return;
        };
        let config = self.config.load();
        let Some(skill) = eix_core::find_skill(&session.cwd, name, &config.compations) else {
            return;
        };
        if skill.allowed_tools.is_empty() {
            return;
        }
        let mut active = self.skill_tools.lock().await;
        let entry = active.entry(session_id.to_string()).or_default();
        for pattern in skill.allowed_tools {
            if !entry.contains(&pattern) {
                entry.push(pattern);
            }
        }
    }

    /// Copy what a mutating tool is about to change and record the result.
    /// A failed snapshot never blocks the call; the tool output gets a short
    /// note so the lost rollback safety is visible.
    pub(super) async fn capture_snapshot(
        &self,
        session_id: &str,
        tool: &str,
        call: &ToolCall,
        risk: &eix_core::RiskAssessment,
        targets: SnapshotTargets<'_>,
    ) -> Result<Option<String>> {
        let is_mcp = tool.starts_with(crate::mcp::PREFIX);
        let mcp_mutating = is_mcp && risk.categories.contains(&eix_core::RiskCategory::McpWrite);
        if !(risk.mutates_workspace() || mcp_mutating) || !self.config.load().tools.snapshots {
            return Ok(None);
        }
        // Snapshot directories are pruned after each capture. Serializing just
        // this part keeps concurrent writes to different files from deleting
        // each other's fresh snapshot while still letting the writes overlap.
        let _snapshot_guard = self.snapshot_lock.lock().await;
        let cwd = self.require_session(session_id)?.cwd;
        // `apply_patch` names its targets, so capture only those files instead
        // of the whole tree; a shell command can touch anything and still needs
        // the tree.
        let patch_targets: Option<Vec<PathBuf>> = match targets {
            SnapshotTargets::Patch(ops) => {
                let paths: Vec<PathBuf> = ops.iter().map(|op| op.path.clone()).collect();
                (!paths.is_empty()).then_some(paths)
            }
            _ => None,
        };
        let scope = if patch_targets.is_some() {
            Scope::File
        } else {
            Scope::Tree
        };
        if is_mcp {
            let result = self
                .snapshots
                .capture_tree(session_id, tool, &call.id, &cwd)
                .await;
            let (_snapshot_id, warning) = self
                .record_snapshot(session_id, tool, &call.id, scope, result)
                .await?;
            return Ok(warning);
        }
        let result = match tool {
            "apply_patch" => match patch_targets {
                Some(paths) => {
                    self.snapshots
                        .capture_files(session_id, tool, &call.id, &cwd, &paths)
                        .await
                }
                None => {
                    self.snapshots
                        .capture_tree(session_id, tool, &call.id, &cwd)
                        .await
                }
            },
            "exec_command" => {
                self.snapshots
                    .capture_tree(session_id, tool, &call.id, &cwd)
                    .await
            }
            _ if tool.starts_with(eix_core::PLUGIN_TOOL_PREFIX) => {
                // The host cannot know which paths a plugin will touch, so
                // plugin calls always capture the whole workspace tree.
                self.snapshots
                    .capture_tree(session_id, tool, &call.id, &cwd)
                    .await
            }
            _ => return Ok(None),
        };

        let (_snapshot_id, warning) = self
            .record_snapshot(session_id, tool, &call.id, scope, result)
            .await?;
        Ok(warning)
    }

    /// Record a snapshot outcome (success or failure) as an event.
    /// Record a snapshot outcome (success or failure) as an event.
    pub(super) async fn record_snapshot(
        &self,
        session_id: &str,
        tool: &str,
        call_id: &str,
        scope: Scope,
        result: Result<crate::snapshot::Snapshot>,
    ) -> Result<(Option<String>, Option<String>)> {
        let (event_payload, warning) = match result {
            Ok(snapshot) => (
                SnapshotPayload {
                    snapshot_id: snapshot.id.clone(),
                    call_id: call_id.to_string(),
                    tool: tool.to_string(),
                    scope: snapshot.scope.as_str().to_string(),
                    ok: true,
                    files: snapshot.files,
                    bytes: snapshot.bytes,
                    skipped: snapshot.skipped,
                    error: None,
                },
                None,
            ),
            Err(err) => {
                let message = format!("{err:#}");
                (
                    SnapshotPayload {
                        snapshot_id: String::new(),
                        call_id: call_id.to_string(),
                        tool: tool.to_string(),
                        scope: scope.as_str().to_string(),
                        ok: false,
                        files: 0,
                        bytes: 0,
                        skipped: 0,
                        error: Some(message.clone()),
                    },
                    Some(message),
                )
            }
        };
        let snapshot_id =
            (!event_payload.snapshot_id.is_empty()).then(|| event_payload.snapshot_id.clone());
        let event =
            self.store
                .append_event(session_id, EventKind::Snapshot, payload(&event_payload))?;
        self.emit_event(&event);
        Ok((snapshot_id, warning))
    }

    /// Diagnostics appended to a successful write. Never fails the tool: a
    /// broken language server is a note, not a lost edit.
    pub(super) async fn lsp_notes(&self, config: &Config, cwd: &Path, paths: &[PathBuf]) -> String {
        let mut notes = String::new();
        let mut seen = HashSet::new();
        let mut lsp = self.lsp.lock().await;
        for path in paths {
            if !LspSet::handles(config, path) {
                continue;
            }
            match lsp.diagnostics(config, cwd, path).await {
                Ok(diagnostics) if !diagnostics.is_empty() => {
                    notes.push_str("\n\nLSP diagnostics:\n");
                    for diagnostic in diagnostics.iter().take(50) {
                        notes.push_str(&diagnostic.label(path));
                        notes.push('\n');
                    }
                }
                Ok(_) => {}
                // A one-off install notice is useful; quiet states are not.
                Err(err) if crate::lsp::is_install_note(&err) => {
                    let note = format!("\n[lsp: {err:#}]");
                    if seen.insert(note.clone()) {
                        notes.push_str(&note);
                    }
                }
                // An optional server that is not installed is not a write
                // problem; repeating it for every file it claims only buries
                // the actual result.
                Err(err) if crate::lsp::is_not_installed(&err) => {}
                Err(err) => {
                    let note = format!("\n[lsp: {err:#}]");
                    if seen.insert(note.clone()) {
                        notes.push_str(&note);
                    }
                }
            }
        }
        notes
    }

    pub(super) fn record_tool_result(
        &self,
        session_id: &str,
        call: &ToolCall,
        ok: bool,
        denied: bool,
        output: &str,
        duration_ms: u64,
    ) -> Result<()> {
        let spill = self.spill_tool_output(session_id, output);
        let event = self.store.append_event(
            session_id,
            EventKind::ToolResult,
            payload(&ToolResultPayload {
                call_id: call.id.clone(),
                tool: call.function.name.clone(),
                ok,
                denied,
                output: output.to_string(),
                truncated: tools::output_is_truncated(output),
                duration_ms: (duration_ms > 0).then_some(duration_ms),
                spill,
            }),
        )?;
        self.emit_event(&event);
        Ok(())
    }

    /// Persist the complete text of a tool result that will be truncated in the
    /// provider view. The provider message then names this file, so the model
    /// can re-read the elided middle instead of paying to run the command
    /// again. Best effort: a storage failure leaves truncation unchanged.
    pub(super) fn spill_tool_output(&self, session_id: &str, output: &str) -> Option<String> {
        let cap = self.tool_output_cap(session_id);
        if crate::context::estimate_tokens(output) <= cap {
            return None;
        }
        let dir = eix_core::config::spill_dir().join(session_id);
        if let Err(err) = fs::create_dir_all(&dir) {
            crate::log_error!("eixd: cannot create spill dir {}: {err}", dir.display());
            return None;
        }
        let _ = Store::set_permissions(&dir);
        let path = dir.join(format!("{}.txt", Uuid::new_v4()));
        if let Err(err) = fs::write(&path, output) {
            crate::log_error!("eixd: cannot write spill {}: {err}", path.display());
            return None;
        }
        let _ = Store::set_permissions(&path);
        Some(path.display().to_string())
    }

    /// Drop spilled tool output for a session that is being deleted or cleared.
    /// Nothing in the event log points at these files afterwards.
    pub(super) fn remove_spill(&self, session_id: &str) {
        let dir = eix_core::config::spill_dir().join(session_id);
        if let Err(err) = fs::remove_dir_all(&dir) {
            if err.kind() != std::io::ErrorKind::NotFound {
                crate::log_error!("eixd: cannot remove spill dir {}: {err}", dir.display());
            }
        }
    }

    /// Handle `agent_message` / `stop_agent` from a tool call. The relationship
    /// check is the authorization: an agent may talk to its parent, its children
    /// and its siblings, and may stop only its own children.
    pub(super) async fn agent_control(
        self: &Arc<Self>,
        session_id: &str,
        tool: &str,
        args: &Value,
    ) -> Result<String> {
        let target_id = args
            .get("agent_id")
            .and_then(Value::as_str)
            .context("agent_id is required")?;
        if target_id == session_id {
            bail!("an agent cannot message or stop itself");
        }
        let sender = self.require_session(session_id)?;
        let target = self.require_session(target_id)?;
        if target.origin != SessionOrigin::Agent {
            bail!("{target_id} is not a sub-agent session");
        }
        let sender_parent = sender.parent_id.as_deref();
        let target_parent = target.parent_id.as_deref();
        let is_child = target_parent == Some(sender.id.as_str());
        let is_parent = Some(target.id.as_str()) == sender_parent;
        let is_sibling = sender_parent.is_some() && sender_parent == target_parent;
        match tool {
            "stop_agent" if !is_child => {
                bail!("only the agent that spawned {target_id} can stop it");
            }
            "agent_message" if !(is_child || is_parent || is_sibling) => {
                bail!("{target_id} is not your parent, child or sibling agent");
            }
            _ => {}
        }
        if tool == "stop_agent" {
            let stopped = self
                .stop_agent(eix_core::AgentStopParams {
                    agent_id: target_id.to_string(),
                    reason: args
                        .get("reason")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                })
                .await?;
            return Ok(json!({ "stopped": stopped.stopped }).to_string());
        }
        let message = args
            .get("message")
            .and_then(Value::as_str)
            .context("message is required")?;
        let result = self
            .message_agent(eix_core::AgentMessageParams {
                agent_id: target_id.to_string(),
                message: message.to_string(),
                from: Some(sender.id.clone()),
            })
            .await?;
        Ok(json!({ "queued": result.queued }).to_string())
    }

    /// Ask the user one to three questions and block until they answer or the
    /// turn is cancelled. Answers are keyed by question id in the tool output.
    pub(super) async fn request_user_input(
        &self,
        session_id: &str,
        turn_id: &str,
        call: &ToolCall,
        args: &Value,
        messages: &mut Vec<ChatMessage>,
        cancel: &crate::cancel::Cancel,
    ) -> Result<()> {
        let started = Instant::now();
        let questions = match tools::request_user_input_args(args) {
            Ok(parsed) => parsed,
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
        };

        let input_id = Uuid::new_v4().to_string();
        let (responder, receiver) = oneshot::channel();
        self.inputs.lock().await.insert(
            session_id.to_string(),
            PendingInput {
                input_id: input_id.clone(),
                questions: questions.clone(),
                created_ms: now_ms(),
                responder,
            },
        );

        let event = self
            .store
            .append_event_async(
                session_id,
                EventKind::InputRequired,
                payload(&InputRequiredPayload {
                    input_id: input_id.clone(),
                    call_id: call.id.clone(),
                    questions: questions.clone(),
                }),
            )
            .await?;
        self.emit_event(&event);
        self.emit_value(
            "input.required",
            json!({
                "session_id": session_id,
                "turn_id": turn_id,
                "input_id": input_id,
                "call_id": call.id,
                "questions": questions,
            }),
        );
        self.transition(session_id, SessionStatus::AwaitingInput)?;
        self.note_project_card(
            session_id,
            &format!(
                "worker asks a question: {} · input_id {} · session {}",
                questions
                    .first()
                    .map(|question| question.question.as_str())
                    .unwrap_or("question"),
                input_id,
                session_id
            ),
        );

        let answers = tokio::select! {
            answer = receiver => answer.ok(),
            _ = wait_for_cancel(cancel) => None,
        };
        self.inputs.lock().await.remove(session_id);
        if !cancel.load(Ordering::SeqCst) {
            self.transition(session_id, SessionStatus::Running)?;
        }

        let Some(answers) = answers else {
            let output = "the user did not answer (turn cancelled)".to_string();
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
                    "tool": "request_user_input",
                    "ok": false,
                    "denied": true,
                    "duration_ms": tool_call_elapsed_ms(started),
                }),
            );
            messages.push(ChatMessage::tool(call.id.clone(), output));
            return Ok(());
        };

        let event = self
            .store
            .append_event_async(
                session_id,
                EventKind::InputAnswered,
                payload(&InputAnsweredPayload {
                    input_id: input_id.clone(),
                    call_id: call.id.clone(),
                    answers: answers.clone(),
                }),
            )
            .await?;
        self.emit_event(&event);

        let mut output = String::from("User answered:");
        for question in &questions {
            let values = answers.get(&question.id).cloned().unwrap_or_default();
            output.push_str(&format!(
                "\n- {} ({}): {}",
                question.header,
                question.id,
                values.join(", ")
            ));
        }
        self.record_tool_result(
            session_id,
            call,
            true,
            false,
            &output,
            tool_call_elapsed_ms(started),
        )?;
        self.emit_value(
            "tool.completed",
            json!({
                "session_id": session_id,
                "turn_id": turn_id,
                "call_id": call.id,
                "tool": "request_user_input",
                "ok": true,
                "denied": false,
                "duration_ms": tool_call_elapsed_ms(started),
            }),
        );
        messages.push(ChatMessage::tool(call.id.clone(), output));
        Ok(())
    }

    /// Publish an approval request and block until the user answers or the
    /// turn is cancelled.
    ///
    /// A sub-agent has no UI of its own, so its request is filed under the
    /// parent session and names the child on the card. Cards are shown one at
    /// a time per session; concurrent children (or a child racing the parent's
    /// own gated call) queue in arrival order.
    pub(super) async fn wait_for_approval(
        &self,
        session_id: &str,
        turn_id: &str,
        call: &ToolCall,
        args: &Value,
        decision: &PermissionDecision,
        cancel: &crate::cancel::Cancel,
    ) -> Result<ApprovalReply> {
        let deny = |reason: &str| denial(reason);
        let tool = call.function.name.as_str();
        if cancel.load(Ordering::SeqCst) {
            return Ok(deny("turn cancelled"));
        }

        let approval_id = Uuid::new_v4().to_string();
        let summary = self.tool_summary(tool, args);
        let session = self.require_session(session_id)?;
        let cwd = session.cwd.clone();
        let mode = self.session_mode(&session);
        let config = self.config.load();
        let mut patch_ops = None;
        let diff = match tool {
            "apply_patch" => {
                let patch_text = args
                    .get("input")
                    .or_else(|| args.get("patchText"))
                    .or_else(|| args.get("patch"))
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                match tools::patch_ops(patch_text, &cwd, &self.tool_config(&session)).await {
                    Ok(ops) => {
                        let ops = tools::format_patch_ops(ops, &cwd, &config).await;
                        let diff = tools::patch_diff(&ops, &config);
                        patch_ops = Some(ops);
                        Some(diff)
                    }
                    Err(_) => None,
                }
            }
            _ => None,
        };
        // A patch that would introduce a compile error is worth seeing before
        // it is approved, not after. The language server is handed the
        // post-patch buffer, so the check costs round trips and no write; the
        // document is put back on the real bytes afterwards. The whole check is
        // time-boxed, and it never installs a missing server: a slow download
        // must not turn "may I apply this patch?" into a wait.
        let mut diagnostics: Vec<eix_core::LspDiagnosticInfo> = Vec::new();
        if let Some(ops) = patch_ops.as_ref() {
            let candidates: Vec<&tools::PatchOp> = ops
                .iter()
                .filter(|op| !op.delete && crate::lsp::LspSet::handles(&config, &op.path))
                .take(3)
                .collect();
            if !candidates.is_empty() {
                let mut lsp = self.lsp.lock().await;
                let check = async {
                    let mut found = Vec::new();
                    for op in candidates {
                        let Ok(before) = lsp.diagnostics_with(&config, &cwd, &op.path, false).await
                        else {
                            continue;
                        };
                        let Ok(after) = lsp
                            .diagnostics_for_text_with(
                                &config,
                                &cwd,
                                &op.path,
                                op.new.clone(),
                                false,
                            )
                            .await
                        else {
                            continue;
                        };
                        // Leave the server reading what is actually on disk.
                        let _ = lsp.diagnostics_with(&config, &cwd, &op.path, false).await;
                        for diagnostic in crate::lsp::new_errors(&before, &after) {
                            found.push(eix_core::LspDiagnosticInfo {
                                path: op.path.clone(),
                                line: diagnostic.line,
                                character: diagnostic.character,
                                severity: diagnostic.severity.to_string(),
                                message: diagnostic.message,
                            });
                        }
                    }
                    found
                };
                diagnostics = tokio::time::timeout(std::time::Duration::from_secs(4), check)
                    .await
                    .unwrap_or_default();
                diagnostics.truncate(3);
            }
        }
        let hunks = patch_ops
            .as_deref()
            .map(|ops| tools::patch_hunks(ops, &config))
            .unwrap_or_default();
        let (responder, receiver) = oneshot::channel();
        // Full is the user's blanket opt-in: escalating a command (or matching
        // an explicit ask rule) there may still be remembered for the session
        // so the same request does not come back every turn. Other modes keep
        // the one-shot gate for anything that had to force an ask.
        // A card raised by `approval = "ask"` is answered once: the policy said
        // every unruled request needs a human, so offering "always" here would
        // quietly turn the policy off for the rest of the session.
        let allow_always = config.tools.approval != eix_core::ApprovalPolicy::Ask
            && decision.risk.level <= eix_core::RiskLevel::Medium
            && (!decision.force_ask || mode.allows_unruled_asks());
        let risk_categories: Vec<String> = decision
            .risk
            .categories
            .iter()
            .map(|category| category.as_str().to_string())
            .collect();
        // The card must say why a request the mode would allow is still asking.
        // The policy reason is the only one that is not a risk finding, so it
        // goes last and only when the policy is what raised the card.
        let mut reasons = decision.risk.reasons.clone();
        if config.tools.approval == eix_core::ApprovalPolicy::Ask {
            reasons.push(decision.reason.clone());
        }
        let scopes = if allow_always {
            vec![
                "once".to_string(),
                "session".to_string(),
                "user".to_string(),
            ]
        } else {
            vec!["once".to_string()]
        };
        let sandbox = self.sandbox_status(decision, mode).to_string();

        // Route the card to the session that owns a UI: the parent for a
        // sub-agent, the session itself otherwise.
        let (host_id, agent) = if session.origin == SessionOrigin::Agent {
            let parent = session.parent_id.clone().ok_or_else(|| {
                anyhow::anyhow!("sub-agent {} has no parent session", session.name)
            })?;
            (
                parent,
                Some(AgentApproval {
                    session_id: session.id.clone(),
                    name: session.name.clone(),
                }),
            )
        } else {
            (session.id.clone(), None)
        };
        let summary = match &agent {
            Some(agent) => format!("sub-agent {}: {summary}", agent.name),
            None => summary,
        };
        self.show_or_queue_approval(
            &host_id,
            turn_id,
            ApprovalRequest {
                payload: ApprovalCard {
                    approval_id: approval_id.clone(),
                    call_id: call.id.clone(),
                    tool: tool.to_string(),
                    summary: summary.clone(),
                    arguments: args.clone(),
                    diff: diff.clone(),
                    hunks: hunks.clone(),
                    risk: decision.risk.level.as_str().to_string(),
                    risk_categories: risk_categories.clone(),
                    reasons,
                    rule: decision.rule_id().map(str::to_string),
                    justification: decision.justification.clone(),
                    rule_source: decision.rule_source().as_str().to_string(),
                    sandbox,
                    parsed_command: decision.risk.parsed_command(),
                    scopes,
                    allow_always,
                    created_ms: now_ms(),
                    diagnostics,
                },
                agent,
                responder,
            },
        )
        .await?;

        let mut reply = await_answer(receiver, cancel).await;
        reply.patch_ops = patch_ops;
        if reply.decision == ApprovalDecision::Always {
            // "Session" scope covers the session family: a rule granted while
            // a child was asking also applies to the parent and its other
            // children, so the same command is not re-prompted once per agent.
            self.remember_always(&host_id, tool, args, reply.scope)
                .await;
        }
        // The responder removes a card it answered. Cancellation happens here:
        // drop the card (or queued request) so the next one can be shown.
        if reply.decision == ApprovalDecision::Deny && cancel.load(Ordering::SeqCst) {
            self.resolve_approval(&host_id, &approval_id, deny("turn cancelled"), "cancelled")
                .await;
        }
        Ok(reply)
    }

    /// Show a card for `host_id`, or queue it behind the visible one.
    /// Show a card for `host_id`, or queue it behind the visible one.
    pub(super) async fn show_or_queue_approval(
        &self,
        host_id: &str,
        turn_id: &str,
        request: ApprovalRequest,
    ) -> Result<()> {
        let ApprovalRequest {
            payload,
            agent,
            responder,
        } = request;
        let mut responder = Some(responder);
        let slot_free = {
            let mut approvals = self.approvals.lock().await;
            if approvals.contains_key(host_id) {
                false
            } else {
                approvals.insert(
                    host_id.to_string(),
                    PendingApproval {
                        approval_id: payload.approval_id.clone(),
                        call_id: payload.call_id.clone(),
                        tool: payload.tool.clone(),
                        summary: payload.summary.clone(),
                        created_ms: payload.created_ms,
                        allow_always: payload.allow_always,
                        agent_session: agent.as_ref().map(|agent| agent.session_id.clone()),
                        agent_name: agent.as_ref().map(|agent| agent.name.clone()),
                        responder: responder
                            .take()
                            .expect("approval responder is only taken once"),
                    },
                );
                true
            }
        };
        if !slot_free {
            let approval_id = payload.approval_id.clone();
            let tool = payload.tool.clone();
            let summary = payload.summary.clone();
            self.approval_queue
                .lock()
                .await
                .entry(host_id.to_string())
                .or_default()
                .push_back(ApprovalRequest {
                    payload,
                    agent,
                    responder: responder
                        .take()
                        .expect("approval responder is only taken once"),
                });
            // No second card is opened; still tell the user something is
            // waiting behind the current one.
            self.emit_value(
                "tool.approval_queued",
                json!({
                    "session_id": host_id,
                    "approval_id": approval_id,
                    "tool": tool,
                    "summary": summary,
                }),
            );
            return Ok(());
        }
        if let Err(err) = self.publish_approval(host_id, turn_id, &payload, agent.as_ref()) {
            self.approvals.lock().await.remove(host_id);
            return Err(err);
        }
        Ok(())
    }

    /// Persist and broadcast one card. The caller already reserved the slot.
    /// Persist and broadcast one card. The caller already reserved the slot.
    pub(super) fn publish_approval(
        &self,
        host_id: &str,
        turn_id: &str,
        payload: &ApprovalCard,
        agent: Option<&AgentApproval>,
    ) -> Result<()> {
        let event = self.store.append_event(
            host_id,
            EventKind::ApprovalRequired,
            eix_core::payload(&ApprovalRequiredPayload {
                approval_id: payload.approval_id.clone(),
                call_id: payload.call_id.clone(),
                tool: payload.tool.clone(),
                summary: payload.summary.clone(),
                arguments: payload.arguments.clone(),
                diff: payload.diff.clone(),
                hunks: payload.hunks.clone(),
                risk: payload.risk.clone(),
                risk_categories: payload.risk_categories.clone(),
                reasons: payload.reasons.clone(),
                rule: payload.rule.clone(),
                justification: payload.justification.clone(),
                rule_source: payload.rule_source.clone(),
                sandbox: payload.sandbox.clone(),
                parsed_command: payload.parsed_command.clone(),
                scopes: payload.scopes.clone(),
                agent_id: agent.map(|agent| agent.session_id.clone()),
                agent_name: agent.map(|agent| agent.name.clone()),
                diagnostics: payload.diagnostics.clone(),
            }),
        )?;
        self.emit_event(&event);
        self.emit_value(
            "tool.approval_required",
            json!({
                "session_id": host_id,
                "turn_id": turn_id,
                "approval_id": payload.approval_id,
                "call_id": payload.call_id,
                "tool": payload.tool,
                "summary": payload.summary,
                "arguments": payload.arguments,
                "diff": payload.diff,
                "hunks": payload.hunks,
                "risk": payload.risk,
                "risk_categories": payload.risk_categories,
                "reasons": payload.reasons,
                "rule": payload.rule,
                "justification": payload.justification,
                "rule_source": payload.rule_source,
                "sandbox": payload.sandbox,
                "parsed_command": payload.parsed_command,
                "allow_always": payload.allow_always,
                "agent_id": agent.map(|agent| agent.session_id.clone()),
                "agent_name": agent.map(|agent| agent.name.clone()),
            }),
        );
        self.transition(host_id, SessionStatus::AwaitingApproval)?;
        self.note_project_card(
            host_id,
            &format!(
                "worker needs approval: {} · tool {} · approval_id {} · session {}",
                payload.summary, payload.tool, payload.approval_id, host_id
            ),
        );
        Ok(())
    }

    /// Answer or drop one request, then show the next queued card for the
    /// host session. Returns true when the id was still live.
    pub(super) async fn resolve_approval(
        &self,
        host_id: &str,
        approval_id: &str,
        reply: ApprovalReply,
        outcome: &str,
    ) -> bool {
        let pending = {
            let mut approvals = self.approvals.lock().await;
            if approvals
                .get(host_id)
                .is_some_and(|pending| pending.approval_id == approval_id)
            {
                approvals.remove(host_id)
            } else {
                None
            }
        };
        if let Some(pending) = pending {
            self.record_approval_resolved(
                host_id,
                approval_id,
                &pending.call_id,
                outcome,
                pending.agent_session.as_deref(),
            );
            let _ = pending.responder.send(reply);
            self.pump_approvals(host_id).await;
            return true;
        }
        let mut queue = self.approval_queue.lock().await;
        let Some(entries) = queue.get_mut(host_id) else {
            return false;
        };
        let Some(index) = entries
            .iter()
            .position(|request| request.payload.approval_id == approval_id)
        else {
            return false;
        };
        let Some(request) = entries.remove(index) else {
            return false;
        };
        if entries.is_empty() {
            queue.remove(host_id);
        }
        drop(queue);
        // No card was ever shown for a queued request, so there is nothing to
        // resolve in the transcript. Just unblock whoever was waiting.
        let _ = request.responder.send(reply);
        true
    }

    /// Show the oldest queued request, or return the host to `Running`.
    /// Show the oldest queued request, or return the host to `Running`.
    pub(super) async fn pump_approvals(&self, host_id: &str) {
        let next = {
            let mut queue = self.approval_queue.lock().await;
            match queue.get_mut(host_id) {
                Some(entries) => {
                    let next = entries.pop_front();
                    if entries.is_empty() {
                        queue.remove(host_id);
                    }
                    next
                }
                None => None,
            }
        };
        match next {
            Some(request) => {
                if let Err(err) = self.show_or_queue_approval(host_id, "", request).await {
                    crate::log_info!("eixd: could not show queued approval: {err:#}");
                }
            }
            None => {
                if let Ok(session) = self.require_session(host_id) {
                    if session.status == SessionStatus::AwaitingApproval {
                        let _ = self.transition(host_id, SessionStatus::Running);
                    }
                }
            }
        }
    }

    /// Deny every approval attached to a session, visible or queued. Used by
    /// cancellation, turn teardown and `/clear`.
    pub(super) async fn clear_approvals(&self, host_id: &str, reason: &str) {
        let displayed = self.approvals.lock().await.remove(host_id);
        let queued = self.approval_queue.lock().await.remove(host_id);
        // A question blocks the turn exactly like an approval, so it must not
        // outlive the turn that raised it. Dropping the responder releases the
        // waiter, which then reports the `reason` as its unanswered outcome.
        self.inputs.lock().await.remove(host_id);
        let deny = || ApprovalReply {
            decision: ApprovalDecision::Deny,
            reason: Some(reason.to_string()),
            patch_ops: None,
            hunks: None,
            scope: ApprovalScope::Once,
        };
        if let Some(pending) = displayed {
            self.record_approval_resolved(
                host_id,
                &pending.approval_id,
                &pending.call_id,
                "cancelled",
                pending.agent_session.as_deref(),
            );
            let _ = pending.responder.send(deny());
        }
        if let Some(entries) = queued {
            for request in entries {
                self.record_approval_resolved(
                    host_id,
                    &request.payload.approval_id,
                    &request.payload.call_id,
                    "cancelled",
                    request
                        .agent
                        .as_ref()
                        .map(|agent| agent.session_id.as_str()),
                );
                let _ = request.responder.send(deny());
            }
        }
    }

    pub(super) fn record_approval_resolved(
        &self,
        host_id: &str,
        approval_id: &str,
        call_id: &str,
        decision: &str,
        agent_id: Option<&str>,
    ) {
        let event = self.store.append_event(
            host_id,
            EventKind::ApprovalResolved,
            eix_core::payload(&eix_core::ApprovalResolvedPayload {
                approval_id: approval_id.to_string(),
                call_id: call_id.to_string(),
                decision: decision.to_string(),
                agent_id: agent_id.map(str::to_string),
            }),
        );
        match event {
            Ok(event) => self.emit_event(&event),
            Err(err) => crate::log_info!("eixd: could not record approval resolution: {err:#}"),
        }
    }

    /// Offer to re-run a sandboxed `exec_command` outside the sandbox after its
    /// first attempt was denied by `bwrap`. The approval card is the same one
    /// used for a normal gated call, so the user sees the command that failed.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn escalate_exec(
        &self,
        session_id: &str,
        turn_id: &str,
        call: &ToolCall,
        args: &Value,
        decision: &PermissionDecision,
        cancel: &crate::cancel::Cancel,
        locks: Option<(&std::path::Path, &LockOwner, &[PathBuf])>,
    ) -> Result<Escalated> {
        let reply = self
            .wait_for_approval(session_id, turn_id, call, args, decision, cancel)
            .await?;
        if reply.decision == ApprovalDecision::Deny {
            return Ok(Escalated::Declined);
        }
        let mut escalated = args.clone();
        escalated["sandbox_permissions"] = json!("require_escalated");
        escalated["justification"] = json!("the bubblewrap sandbox blocked the command");
        // The card is answered, so the re-run is a fresh command: its permit is
        // taken inside the executor for the subprocess lifetime only, never
        // while the user was deciding.
        let mut outcome = self
            .exec_command_outcome(session_id, &escalated, locks)
            .await;
        outcome.output = format!(
            "[sandbox blocked this command; re-ran outside the sandbox after approval]\n{}",
            outcome.output
        );
        Ok(Escalated::Retried(outcome))
    }

    pub(super) fn finish_cancelled(
        &self,
        session_id: &str,
        turn_id: &str,
        streamed: &str,
        reasoning: &str,
        model: &str,
    ) -> Result<()> {
        if !streamed.trim().is_empty() || !reasoning.trim().is_empty() {
            let event = self.store.append_event(
                session_id,
                EventKind::AssistantMessage,
                payload(&eix_core::AssistantMessagePayload {
                    text: streamed.to_string(),
                    model: model.to_string(),
                    reasoning: (!reasoning.is_empty()).then(|| reasoning.to_string()),
                    reasoning_signature: None,
                    cancelled: true,
                    usage: None,
                    images: Vec::new(),
                    tool_calls: Vec::new(),
                    phase: Some(eix_core::MessagePhase::PartialAnswer),
                }),
            )?;
            self.emit_event(&event);
        }
        self.transition(session_id, SessionStatus::Idle)?;
        self.emit_turn_completed(json!({
            "session_id": session_id,
            "turn_id": turn_id,
            "cancelled": true,
            "error": Value::Null,
        }));
        Ok(())
    }

    pub(super) fn fail_turn(&self, session_id: &str, turn_id: &str, message: &str) {
        if let Ok(event) = self.store.append_event(
            session_id,
            EventKind::Error,
            payload(&ErrorPayload {
                message: message.to_string(),
                interrupted: false,
            }),
        ) {
            self.emit_event(&event);
        }
        if let Err(err) = self.transition(session_id, SessionStatus::Error) {
            crate::log_error!(
                "eixd: cannot mark {session_id} as errored: {}",
                redact(&format!("{err:#}"))
            );
        }
        self.emit_turn_completed(json!({
            "session_id": session_id,
            "turn_id": turn_id,
            "cancelled": false,
            "error": message,
        }));
    }
}

/// The one denial shape the approval path produces: a one-shot `Deny` carrying
/// the reason shown on the card. Extracted so the wait and the cancellation
/// cleanup produce byte-identical replies.
pub(super) fn denial(reason: &str) -> ApprovalReply {
    ApprovalReply {
        decision: ApprovalDecision::Deny,
        reason: Some(reason.to_string()),
        patch_ops: None,
        hunks: None,
        scope: ApprovalScope::Once,
    }
}

/// Block until the card is answered or the turn is cancelled.
///
/// The two exits are the whole contract: a closed channel counts as a denial
/// (the daemon dropped the card), and cancellation wins the race the moment it
/// is set, so a cancelled turn never waits on a human. `oneshot::Receiver` is
/// single-use, so an already-answered card resolves on the first poll and never
/// hangs.
pub(super) async fn await_answer(
    receiver: oneshot::Receiver<ApprovalReply>,
    cancel: &crate::cancel::Cancel,
) -> ApprovalReply {
    tokio::select! {
        reply = receiver => reply.unwrap_or_else(|_| denial("approval channel closed")),
        _ = wait_for_cancel(cancel) => denial("turn cancelled"),
    }
}
