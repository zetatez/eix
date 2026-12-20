use super::*;

/// The display name a project coordinator is created with. Forks relabel it
/// to `worker · <project>` because a fork never inherits the coordinator role.
const COORDINATOR_NAME_PREFIX: &str = "coordinator · ";

/// What reverting one turn's files changed. Shared by the internal rollback so
/// the public result can add the conversation bookkeeping.
pub(super) struct TurnFileRevert {
    pub(super) files_reverted: usize,
    pub(super) files_skipped: usize,
    pub(super) warnings: Vec<String>,
}

/// The snapshots covering one user turn, split by which side of the turn they
/// belong to. Selection is separated from rollback so each half is testable.
struct TurnRevertSources {
    pre_files: std::collections::BTreeMap<PathBuf, (String, bool)>,
    post_files: std::collections::BTreeMap<PathBuf, (String, bool)>,
    skipped_files: usize,
}

impl Daemon {
    /// True while a turn is registered or the persisted status says so. The
    /// two disagree briefly around a turn boundary: `turn.completed` is emitted
    /// before the entry leaves `turns`.
    pub(super) async fn session_busy(&self, session: &Session) -> bool {
        session.status.is_busy() || self.turns.lock().await.contains_key(&session.id)
    }

    /// The last `turn.completed` for a session, optionally for one turn id.
    /// The last `turn.completed` for a session, optionally for one turn id.
    pub(super) fn finished_turn(&self, session_id: &str, turn_id: Option<&str>) -> Option<Value> {
        let finished = self.finished_turns.lock().ok()?;
        let turn = finished.get(session_id)?;
        match turn_id {
            Some(want) if turn.get("turn_id").and_then(Value::as_str) != Some(want) => None,
            _ => Some(turn.clone()),
        }
    }

    pub(super) fn forget_finished_turn(&self, session_id: &str) {
        if let Ok(mut finished) = self.finished_turns.lock() {
            finished.remove(session_id);
        }
        // The session row is gone, so the context caches keyed by its id can
        // never be read again. Leaving them behind leaks memory for the life
        // of the daemon and, after id reuse, could emit a stale ledger.
        if let Ok(mut cache) = self.ledger_info_cache.lock() {
            cache.remove(session_id);
        }
        if let Ok(mut emitted) = self.last_context_emit.lock() {
            emitted.remove(session_id);
        }
    }

    pub(super) async fn list_approvals(
        &self,
        params: ApprovalListParams,
    ) -> Result<ApprovalListResult> {
        let want = params.session_id.as_deref();
        let mut approvals = Vec::new();
        // Blocking tool calls, one per session.
        let pending = {
            let mut out = Vec::new();
            for (session_id, item) in self.approvals.lock().await.iter() {
                out.push((
                    session_id.clone(),
                    item.approval_id.clone(),
                    item.tool.clone(),
                    item.summary.clone(),
                    item.agent_name.clone(),
                    item.created_ms,
                ));
            }
            out
        };
        for (session_id, approval_id, tool, summary, agent_name, created_ms) in pending {
            if want.is_some_and(|want| want != session_id.as_str()) {
                continue;
            }
            let Some(session) = self.store.get_session(&session_id)? else {
                continue;
            };
            approvals.push(ApprovalInfo {
                session_id,
                session_name: session.name,
                approval_id,
                kind: "tool".to_string(),
                tool,
                summary,
                agent_name,
                created_ms,
            });
        }
        // Staged writes survive across turns, so list them too.
        for patch in self.staging.all() {
            if want.is_some_and(|want| want != patch.session_id.as_str()) {
                continue;
            }
            let Some(session) = self.store.get_session(&patch.session_id)? else {
                continue;
            };
            approvals.push(ApprovalInfo {
                session_id: patch.session_id,
                session_name: session.name,
                approval_id: patch.patch_id,
                kind: "patch".to_string(),
                tool: patch.tool,
                summary: patch.label,
                agent_name: None,
                created_ms: patch.created_ms,
            });
        }
        approvals.sort_by_key(|item| item.created_ms);
        Ok(ApprovalListResult { approvals })
    }

    pub(super) async fn respond_approval(
        &self,
        params: ApprovalRespondParams,
    ) -> Result<ApprovalResult> {
        let ApprovalRespondParams {
            session_id,
            approval_id,
            decision,
            reason,
            hunks,
            scope,
        } = params;
        // Look the entry up but leave it in place: `resolve_approval` removes it
        // and promotes the next queued request, so the card slot never stays
        // occupied after a response.
        let pending = {
            let approvals = self.approvals.lock().await;
            // Check the id while the entry is still in place so a second Enter
            // looks stale instead of resolving a newer card.
            let stale = approvals.get(&session_id).is_some_and(|pending| {
                !approval_id.is_empty() && pending.approval_id != approval_id
            });
            if stale {
                // Stale card: keep waiting for the current approval.
                return Ok(ApprovalResult { accepted: false });
            }
            approvals
                .get(&session_id)
                .map(|pending| (pending.approval_id.clone(), pending.allow_always))
        };
        if let Some((pending_id, allow_always)) = pending {
            let decision = if decision == ApprovalDecision::Always && !allow_always {
                ApprovalDecision::Approve
            } else {
                decision
            };
            let outcome = match decision {
                ApprovalDecision::Approve | ApprovalDecision::Always => "approve",
                ApprovalDecision::Deny => "deny",
            };
            // The removal inside `resolve_approval` is the arbitration point:
            // two clients answering at once both read the card above, but only
            // the one whose removal succeeds may report `accepted`.
            let accepted = self
                .resolve_approval(
                    &session_id,
                    &pending_id,
                    ApprovalReply {
                        decision,
                        reason,
                        patch_ops: None,
                        hunks: hunks.clone(),
                        scope,
                    },
                    outcome,
                )
                .await;
            return Ok(ApprovalResult { accepted });
        }
        // No blocking tool call: the id must belong to a staged patch.
        let result = self
            .decide_patch(&session_id, &approval_id, decision, hunks, reason, scope)
            .await?;
        Ok(ApprovalResult {
            accepted: result.accepted,
        })
    }

    pub(super) async fn respond_input(&self, params: InputRespondParams) -> Result<InputResult> {
        let mut inputs = self.inputs.lock().await;
        let Some(pending) = inputs.remove(&params.session_id) else {
            return Ok(InputResult { accepted: false });
        };
        if !params.input_id.is_empty() && pending.input_id != params.input_id {
            // Stale card: keep waiting for the current question.
            inputs.insert(params.session_id, pending);
            return Ok(InputResult { accepted: false });
        }
        // Legacy single-question clients send an option index. Map it onto the
        // first question's label before validating the answer map.
        let mut requested = params.answers.clone();
        if requested.is_empty() {
            if let Some(index) = params.option_index {
                let Some(question) = pending.questions.first() else {
                    inputs.insert(params.session_id, pending);
                    return Ok(InputResult { accepted: false });
                };
                let Some(option) = question.options.get(index) else {
                    inputs.insert(params.session_id, pending);
                    return Ok(InputResult { accepted: false });
                };
                requested.insert(question.id.clone(), vec![option.label.clone()]);
            }
        }
        // Every question must have a non-empty answer, and no unknown ids.
        let mut answers = std::collections::BTreeMap::new();
        for question in &pending.questions {
            let Some(values) = requested
                .get(&question.id)
                .filter(|values| values.iter().any(|value| !value.trim().is_empty()))
            else {
                inputs.insert(params.session_id, pending);
                return Ok(InputResult { accepted: false });
            };
            answers.insert(question.id.clone(), values.clone());
        }
        if requested
            .keys()
            .any(|id| !pending.questions.iter().any(|question| &question.id == id))
        {
            inputs.insert(params.session_id, pending);
            return Ok(InputResult { accepted: false });
        }
        let _ = pending.responder.send(answers);
        Ok(InputResult { accepted: true })
    }

    pub(super) async fn create_session(
        &self,
        params: CreateSessionParams,
        origin: Origin,
    ) -> Result<Session> {
        // A shared token may only start sessions inside the daemon's workspace.
        // `full` is the owner's blanket opt-in, so a remote caller may ask for
        // it only when the owner opted in once in the trusted config.
        if origin == Origin::Remote
            && params.mode == Some(SessionMode::Full)
            && !self.remote_full_allowed()
        {
            return Err(rpc("forbidden", "remote clients cannot enable full mode"));
        }
        let cwd = match params.cwd {
            Some(cwd) if origin == Origin::Remote => self.validate_remote_cwd(&cwd)?,
            Some(cwd) => cwd,
            None if origin == Origin::Remote => self.remote_workspace_root()?,
            None => std::env::current_dir().context("cannot determine current directory")?,
        };
        let requested_name = params
            .name
            .map(|name| name.trim().to_string())
            .filter(|name| !name.is_empty());
        let name_is_default = requested_name.is_none();
        let name = requested_name.unwrap_or_else(|| default_name(&cwd));
        let mut session = Session::new(Uuid::new_v4().to_string(), name, cwd);
        session.model = params
            .model
            .map(|m| m.trim().to_string())
            .filter(|m| !m.is_empty());
        if let Some(mode) = params.mode {
            session.mode = mode;
        }
        if let Some(agent) = params
            .agent
            .map(|agent| agent.trim().to_string())
            .filter(|agent| !agent.is_empty())
        {
            session.agent = Some(agent);
        }
        // Only an explicit `worktree: true` creates a branch and checkout.
        // Everything else shares the directory, so the integration queue stays
        // out of the way (`worktree_disabled`).
        let worktree_mode = params.worktree;
        let disabled = worktree_mode != Some(true);
        let mut base_branch = None;
        if worktree_mode == Some(true) {
            let repo = crate::worktree::main_repo(&session.cwd)
                .await
                .or_else(|| Some(session.cwd.clone()))
                .unwrap_or_else(|| session.cwd.clone());
            // A worktree is created at the repository root, which may sit
            // outside the workspace a shared token is fenced to.
            if origin == Origin::Remote {
                self.validate_remote_cwd(&repo)?;
            }
            let base = self.base_for_session(&session.cwd, &repo).await?;
            let created =
                crate::worktree::create_from_base(&session.cwd, &session.name, Some(&base)).await?;
            session.cwd = created.path.clone();
            session.worktree = Some(created.path);
            // A generated name follows the workspace directory. The worktree
            // slug may differ from the original basename, which would hide the
            // session from first-turn auto-naming.
            if name_is_default {
                session.name = default_name(&session.cwd);
            }
            base_branch = Some(base);
        }
        // Projects are default-on: every new session joins the project of the
        // directory it was created in, resolved at creation time so listing
        // never has to run `git`. Failure to resolve is not fatal: the session
        // simply belongs to no project, exactly like a pre-project row.
        if let Some(root) = crate::worktree::resolve_root(&session.cwd).await {
            let root_path = root.path.to_string_lossy().to_string();
            if let Ok(project) =
                self.store
                    .upsert_project(&root_path, root.kind, &project_name(&root.path))
            {
                session.project_id = Some(project.id);
            }
        }
        self.store.create_session(&session)?;
        let integration =
            self.store
                .ensure_integration(&session.id, base_branch.as_deref(), disabled)?;
        self.save_integration(&integration)?;
        self.emit_session(&session);
        self.plugins.run_session_start(&session).await;
        // Every project gets a coordinator as soon as it has a session, so the
        // user never has to create one by hand. A failure here must not fail
        // the session the user just asked for.
        if let Some(project_id) = session.project_id.clone() {
            // A coordinator bootstrap failure must not fail the session the
            // user just asked for, but it should not vanish either.
            if let Err(err) = self.ensure_coordinator(&project_id).await {
                crate::log_warn!(
                    "eixd: cannot start coordinator for project {project_id}: {err:#}"
                );
            }
        }
        Ok(session)
    }

    /// Resolve the project a directory belongs to, creating the project row
    /// and its coordinator when needed. This is the TUI startup path: launching
    /// from a directory opens the coordinator for that directory even when no
    /// worker session exists there yet.
    pub(super) async fn ensure_coordinator_for_cwd(
        &self,
        cwd: &Path,
    ) -> Result<Option<eix_core::ProjectCoordinatorResult>> {
        let Some(root) = crate::worktree::resolve_root(cwd).await else {
            return Ok(None);
        };
        let root_path = root.path.to_string_lossy().to_string();
        let project =
            self.store
                .upsert_project(&root_path, root.kind, &project_name(&root.path))?;
        let Some(session) = self.ensure_coordinator(&project.id).await? else {
            return Ok(None);
        };
        let project = self.store.get_project(&project.id)?.unwrap_or(project);
        Ok(Some(eix_core::ProjectCoordinatorResult {
            project,
            session,
        }))
    }

    /// Return the project's coordinator, creating it on first use.
    ///
    /// The coordinator is an ordinary session with `role = coordinator`. The
    /// role decides the tool face; Plan mode is kept only as the read-only
    /// sandbox ceiling, and the coordinator prompt replaces the generic Plan
    /// instructions. Its cwd is the project root, which is also where
    /// `.eix/PROJECT.md` is injected from.
    pub(super) async fn ensure_coordinator(&self, project_id: &str) -> Result<Option<Session>> {
        // Creation is check-then-insert. Serialize it, or two sessions created
        // at once can each install a coordinator for the same project.
        let _creating = self.coordinator_lock.lock().await;
        let Some(project) = self.store.get_project(project_id)? else {
            return Ok(None);
        };
        // A pointer to a deleted session is stale: clear it and make a new one.
        if let Some(id) = project.coordinator_id.as_deref() {
            if let Some(existing) = self.store.get_session(id)? {
                return Ok(Some(existing));
            }
            self.store.set_project_coordinator(project_id, None)?;
        }
        let root = PathBuf::from(&project.root);
        if !root.is_dir() {
            return Ok(None);
        }
        let mut session = Session::new(
            Uuid::new_v4().to_string(),
            format!("{COORDINATOR_NAME_PREFIX}{}", project.name),
            &root,
        );
        session.project_id = Some(project.id.clone());
        session.role = eix_core::ProjectRole::Coordinator;
        session.mode = SessionMode::Plan;
        self.store.create_session(&session)?;
        let integration = self.store.ensure_integration(&session.id, None, true)?;
        self.save_integration(&integration)?;
        self.store
            .set_project_coordinator(&project.id, Some(&session.id))?;
        self.emit_session(&session);
        Ok(Some(session))
    }

    /// Workload per project, for `/projects` row details.
    /// Workload per project, for `/projects` row details.
    pub(super) async fn project_counts(&self) -> Result<Vec<eix_core::ProjectCounts>> {
        self.store.project_workload_async().await
    }

    /// Read-only projection of every pending card in a project.
    ///
    /// Nothing is copied: answering an item goes through the existing
    /// `approval.respond` / `input.respond` with the owning session id, so the
    /// coordinator view and the session view always agree and a resolved card
    /// disappears from both.
    pub(super) async fn project_inbox(
        &self,
        project_id: &str,
    ) -> Result<eix_core::ProjectInboxResult> {
        if self.store.get_project(project_id)?.is_none() {
            return Err(rpc("not_found", "unknown project"));
        }
        let sessions = self.store.sessions_for_project_async(project_id).await?;
        let mut items = Vec::new();
        for session in &sessions {
            // The card holds the responder channel, so copy only what the
            // projection needs instead of cloning the pending entry.
            let Some((approval_id, tool, summary, created_ms)) = ({
                let approvals = self.approvals.lock().await;
                approvals.get(&session.id).map(|pending| {
                    (
                        pending.approval_id.clone(),
                        pending.tool.clone(),
                        pending.summary.clone(),
                        pending.created_ms,
                    )
                })
            }) else {
                continue;
            };
            items.push(eix_core::ProjectInboxItem {
                session_id: session.id.clone(),
                session_name: session.name.clone(),
                kind: "tool".to_string(),
                id: approval_id,
                tool,
                summary,
                options: Vec::new(),
                created_ms,
                queued: false,
            });
        }
        // Staged writes survive across turns, so a project view must show them
        // even when nothing is blocking right now.
        for patch in self.staging.all() {
            let Some(session) = sessions.iter().find(|row| row.id == patch.session_id) else {
                continue;
            };
            items.push(eix_core::ProjectInboxItem {
                session_id: patch.session_id,
                session_name: session.name.clone(),
                kind: "patch".to_string(),
                id: patch.patch_id,
                tool: patch.tool,
                summary: patch.label,
                options: Vec::new(),
                created_ms: patch.created_ms,
                queued: false,
            });
        }
        for session in &sessions {
            let Some((input_id, first_question, question_count, created_ms)) = ({
                let inputs = self.inputs.lock().await;
                inputs.get(&session.id).map(|pending| {
                    (
                        pending.input_id.clone(),
                        pending.questions.first().cloned(),
                        pending.questions.len(),
                        pending.created_ms,
                    )
                })
            }) else {
                continue;
            };
            let summary = first_question
                .as_ref()
                .map(|question| {
                    let header = question.header.trim();
                    if header.is_empty() {
                        question.question.clone()
                    } else {
                        format!("{header}: {}", question.question)
                    }
                })
                .unwrap_or_else(|| "question".to_string());
            // The popup shows the same choices the session view offers, so a
            // coordinator can answer without opening the worker's pane. Only a
            // single question can be answered that way: `option_index` answers
            // one question, while the daemon requires an answer for every one,
            // so a multi-question card must be opened and answered in full.
            let options: Vec<String> = if question_count == 1 {
                first_question
                    .map(|question| {
                        question
                            .options
                            .into_iter()
                            .map(|option| option.label)
                            .collect()
                    })
                    .unwrap_or_default()
            } else {
                Vec::new()
            };
            items.push(eix_core::ProjectInboxItem {
                session_id: session.id.clone(),
                session_name: session.name.clone(),
                kind: "input".to_string(),
                id: input_id,
                tool: "input".to_string(),
                summary,
                options,
                created_ms,
                queued: false,
            });
        }
        // One session shows one card at a time, so a backlog behind it is
        // invisible unless it is listed. List it, marked `queued`: answering
        // the head card promotes the next, and an item behind the head cannot
        // be answered in place.
        let mut queued = 0usize;
        {
            let queues = self.approval_queue.lock().await;
            for session in &sessions {
                let Some(entries) = queues.get(&session.id) else {
                    continue;
                };
                for request in entries {
                    queued += 1;
                    items.push(eix_core::ProjectInboxItem {
                        session_id: session.id.clone(),
                        session_name: session.name.clone(),
                        kind: "tool".to_string(),
                        id: request.payload.approval_id.clone(),
                        tool: request.payload.tool.clone(),
                        summary: request.payload.summary.clone(),
                        options: Vec::new(),
                        created_ms: request.payload.created_ms,
                        queued: true,
                    });
                }
            }
        }
        items.sort_by(|a, b| {
            a.created_ms
                .cmp(&b.created_ms)
                .then_with(|| a.session_id.cmp(&b.session_id))
        });
        Ok(eix_core::ProjectInboxResult {
            project_id: project_id.to_string(),
            items,
            queued,
        })
    }

    /// Refuse to answer a card that belongs to another project or to the
    /// coordinator itself. The session id comes from the model, so it is
    /// checked rather than trusted.
    pub(super) fn require_project_worker(&self, project_id: &str, session_id: &str) -> Result<()> {
        let session = self.require_session(session_id)?;
        if session.is_coordinator() {
            return Err(rpc(
                "forbidden",
                "the coordinator cannot answer its own card; ask the user instead",
            ));
        }
        if session.project_id.as_deref() != Some(project_id) {
            return Err(rpc(
                "forbidden",
                "that session does not belong to this project",
            ));
        }
        Ok(())
    }

    /// Worker candidates a coordinator may dispatch to.
    ///
    /// Mirrors the filter in [`Self::assign_task`]: a coordinator routes but is
    /// never a target, and an archived or sub-agent session takes no work.
    pub(super) async fn project_worker_sessions(&self, project_id: &str) -> Result<Vec<Session>> {
        let mut sessions = self.store.sessions_for_project_async(project_id).await?;
        sessions.retain(|session| {
            !session.is_coordinator() && !session.is_agent() && !session.archived
        });
        Ok(sessions)
    }

    /// Refuse a patch that writes outside the task's declared write set.
    ///
    /// Routing trusts the declaration, so a write outside it can collide with
    /// another task that was allowed to run beside this one. The check is at
    /// the only place source files change (`apply_patch`), before the bytes are
    /// written; shell commands are not restricted because builds and
    /// formatters legitimately write outside the set.
    pub(super) fn enforce_task_scope(
        &self,
        session_id: &str,
        turn_id: &str,
        cwd: &Path,
        paths: &[PathBuf],
    ) -> Result<()> {
        let tasks = self.store.running_tasks_for_turn(session_id, turn_id)?;
        let Some(task) = tasks.first() else {
            return Ok(());
        };
        if task.write_set.is_empty() {
            // A task that declared nothing already conflicts with every other
            // writer, so there is no narrower promise to enforce.
            return Ok(());
        }
        let declared: HashSet<PathBuf> = task
            .write_set
            .iter()
            .map(|intent| intent.path.clone())
            .collect();
        // Resolve against the session's own checkout: a worker in a linked
        // worktree still names `src/a.rs`, exactly like the declaration.
        let outside: Vec<String> = paths
            .iter()
            .map(|path| repo_relative(cwd, path))
            .filter(|path| !write_set_covers(&declared, path))
            .map(|path| path.to_string_lossy().to_string())
            .collect();
        if outside.is_empty() {
            return Ok(());
        }
        Err(rpc(
            "out_of_scope",
            write_scope_violation(&task.id, &outside, &task.write_set),
        ))
    }

    pub(super) fn task_scope_violations(&self, task: &eix_core::Task) -> Vec<String> {
        if task.write_set.is_empty() && !task.read_only {
            // A writer with no declared paths is already treated as conflicting
            // with everything, so it has no scope to violate.
            return Vec::new();
        }
        let Some(session_id) = task.session_id.as_deref() else {
            return Vec::new();
        };
        let Ok(Some(session)) = self.store.get_session(session_id) else {
            return Vec::new();
        };
        let cwd = session.cwd;
        let since = task.started_at.unwrap_or(task.created_at);
        // Bound the scan at this task's own finish: several tasks run back to
        // back in one worker session, and an open upper bound would charge the
        // next task's writes to this one.
        let Ok(actual) =
            self.store
                .written_paths_since(session_id, since, task.finished_at.unwrap_or(i64::MAX))
        else {
            return Vec::new();
        };
        let declared: HashSet<PathBuf> = task
            .write_set
            .iter()
            .map(|intent| intent.path.clone())
            .collect();
        scope_violations(&declared, &cwd, &actual)
    }

    /// The unfinished task this submission repeats, if any.
    ///
    /// `conflict_group` only serializes; it does not make a submission
    /// idempotent on its own, so a group is matched together with its write
    /// set. The title match also requires the same write set: "fix the tests"
    /// in two different areas is two units of work.
    pub(super) fn find_duplicate_task(
        &self,
        project_id: &str,
        title: &str,
        write_set: &[PathBuf],
        conflict_group: Option<&str>,
        depends_on: &[String],
    ) -> Result<Option<eix_core::Task>> {
        let title = normalize_task_title(title);
        let mut paths: Vec<&PathBuf> = write_set.iter().collect();
        paths.sort();
        paths.dedup();
        for task in self.store.list_tasks(project_id)? {
            if task_is_duplicate(&task, &title, &paths, conflict_group, depends_on) {
                return Ok(Some(task));
            }
        }
        Ok(None)
    }

    /// Dispatch a queued task to a worker session.
    /// Create a queued task for a project.
    ///
    /// Paths are stored repository-relative so a session in a linked worktree
    /// and one in the main tree name the same file the same way; otherwise a
    /// lease or an affinity lookup would silently miss. `read_only` is proven
    /// from the declared commands rather than taken from a flag.
    pub(super) async fn create_task(
        &self,
        params: eix_core::TaskCreateParams,
    ) -> Result<eix_core::Task> {
        let project = self
            .store
            .get_project(&params.project_id)?
            .ok_or_else(|| rpc("not_found", "unknown project"))?;
        let title = params.title.trim().to_string();
        if title.is_empty() {
            return Err(rpc("invalid_params", "title must not be empty"));
        }
        for dependency in &params.depends_on {
            let known = self
                .store
                .get_task(dependency)?
                .is_some_and(|task| task.project_id == params.project_id);
            if !known {
                return Err(rpc(
                    "invalid_params",
                    format!("dependency {dependency} is not a task of this project"),
                ));
            }
        }
        let root = PathBuf::from(&project.root);
        let mut write_set = params.write_set;
        for intent in &mut write_set {
            intent.path = repo_relative(&root, &intent.path);
        }
        let read_set = params
            .read_set
            .into_iter()
            .map(|path| repo_relative(&root, &path))
            .collect();
        let read_only = eix_core::Task::is_read_only_task(&write_set, &params.commands, &root);
        // A project that maps paths to functional areas can name the group
        // itself: two edits under one area then serialize without the
        // coordinator having to invent a group name for every task.
        let conventions = eix_core::ProjectConventions::load(&root);
        let conflict_group = params
            .conflict_group
            .map(|group| group.trim().to_string())
            .filter(|group| !group.is_empty())
            .or_else(|| conventions.shared_area(&write_set));
        // Resolve the mode once, here, and persist it with its source: a later
        // change to the coordinator cannot alter a task that is already queued
        // or running. Dispatching is a coordinator-only capability, so the
        // coordinator's mode is the ceiling a nested request may narrow.
        let coordinator = project
            .coordinator_id
            .as_deref()
            .and_then(|id| self.store.get_session(id).ok().flatten());
        // A project coordinator always runs in Plan: that mode fences in its
        // own read-only tool face, not the work it routes. Using it as the task
        // ceiling would make every dispatched task read-only. Only a
        // non-coordinator dispatcher (a worker routing follow-up work) narrows
        // its children, so nested dispatch still cannot escalate.
        let ceiling = coordinator.as_ref().and_then(|session| {
            (session.role != eix_core::ProjectRole::Coordinator).then(|| self.session_mode(session))
        });
        let (mode, mode_source) = eix_core::resolve_task_mode(ceiling, params.mode)
            .map_err(|reason| rpc("forbidden", reason))?;
        if mode_source == eix_core::ModeSource::Inherited {
            self.append_project_note(
                &params.project_id,
                &format!(
                    "task \"{title}\" inherits mode {} from the coordinator",
                    mode.as_str()
                ),
            );
        }
        let task = eix_core::Task {
            id: Uuid::new_v4().to_string(),
            project_id: params.project_id,
            title,
            body: params.body,
            state: eix_core::TaskState::Queued,
            mode,
            mode_source,
            resumes: 0,
            resume_note: None,
            session_id: None,
            turn_id: None,
            write_set,
            read_set,
            commands: params.commands,
            depends_on: params.depends_on,
            read_only,
            conflict_group,
            priority: params.priority,
            auto_dispatch: params.auto_dispatch,
            attempts: 0,
            excluded_sessions: Vec::new(),
            result_summary: None,
            blocked_reason: None,
            created_at: now_ms(),
            started_at: None,
            finished_at: None,
        };
        self.store.create_task(&task)?;
        self.emit_value("task.created", serde_json::to_value(&task)?);
        self.wake_task_dispatch();
        Ok(task)
    }

    /// Dispatch a queued task to a worker session.
    ///
    /// The selection is a total order so a test can predict it: candidates are
    /// worker sessions of the project, filtered by conflict with every running
    /// task of that project, then sorted by affinity (who edited these paths
    /// before), load, and finally session id. Paths are then leased; if another
    /// dispatch took one in the meantime the pick is rejected and the next
    /// candidate is tried, never a wait.
    pub(super) async fn assign_task(
        self: &Arc<Self>,
        params: eix_core::TaskAssignParams,
    ) -> Result<eix_core::Task> {
        let _dispatch = self.task_dispatch.lock().await;
        let mut task = self
            .store
            .get_task(&params.task_id)?
            .ok_or_else(|| rpc("not_found", "unknown task"))?;
        if task.state != eix_core::TaskState::Queued {
            return Err(rpc(
                "invalid_state",
                format!("task is {}, only queued tasks can be assigned", task.state),
            ));
        }

        // Dependencies are a hard gate: work that must come after other work
        // waits, even when a worker and the paths are free. A dependency that
        // ends Cancelled or Failed never opens the gate, which is deliberate —
        // the coordinator decides whether to respawn or drop the dependent.
        if !task.depends_on.is_empty() {
            let all = self.store.list_tasks(&task.project_id)?;
            let states: HashMap<&str, eix_core::TaskState> = all
                .iter()
                .map(|other| (other.id.as_str(), other.state))
                .collect();
            let unmet: Vec<String> = task
                .depends_on
                .iter()
                .filter(|id| states.get(id.as_str()).copied() != Some(eix_core::TaskState::Done))
                .cloned()
                .collect();
            if !unmet.is_empty() {
                let reason = format!("waiting on {}", unmet.join(", "));
                if task.blocked_reason.as_deref() != Some(reason.as_str()) {
                    self.store.set_task_blocked(&task.id, Some(&reason))?;
                    task.blocked_reason = Some(reason);
                    self.emit_value("task.updated", serde_json::to_value(&task)?);
                }
                return Ok(task);
            }
            // The gate is open; an earlier "waiting on" note is stale.
            if task
                .blocked_reason
                .as_deref()
                .is_some_and(|reason| reason.starts_with("waiting on "))
            {
                self.store.set_task_blocked(&task.id, None)?;
                task.blocked_reason = None;
            }
        }

        let mut sessions = self
            .store
            .sessions_for_project_async(&task.project_id)
            .await?;
        sessions.retain(|session| {
            !session.is_coordinator() && !session.is_agent() && !session.archived
        });
        if sessions.is_empty() {
            return Err(rpc(
                "no_worker",
                "the project has no worker session to assign the task to",
            ));
        }

        // A task that conflicts with a running task must wait for it. A task
        // whose write set is disjoint stays a candidate: it can go to an idle
        // session, or be forked off a busy one.
        let running: Vec<eix_core::Task> = self
            .store
            .list_tasks(&task.project_id)?
            .into_iter()
            .filter(|other| other.id != task.id && other.state == eix_core::TaskState::Running)
            .collect();
        if let Some(explicit) = params.session_id.as_deref() {
            sessions.retain(|session| session.id == explicit);
            if sessions.is_empty() {
                return Err(rpc("not_found", "session does not belong to this project"));
            }
        } else {
            // Routing, not an explicit pick: prefer a session this task has not
            // failed in, so a requeue does not walk into the same wall with the
            // same context. When every worker has already failed it, retrying
            // the least-recently-used one is still better than dead-ending a
            // one-worker project; `attempts` caps the loop. An explicit
            // `session_id` overrides this entirely.
            let fresh: Vec<Session> = sessions
                .iter()
                .filter(|session| !task.excluded_sessions.contains(&session.id))
                .cloned()
                .collect();
            if !fresh.is_empty() {
                sessions = fresh;
            }
        }
        // Affinity and locality are properties of the task, not of a
        // candidate: compute both once instead of one query per session.
        let affinity = self.project_affinity(&task).await.unwrap_or_default();
        let locality = self.project_locality(&task)?;
        let mut candidates = Vec::new();
        for session in &sessions {
            let busy = session.status.is_busy()
                || running
                    .iter()
                    .any(|other| other.session_id.as_deref() == Some(session.id.as_str()));
            let affinity_score = affinity
                .iter()
                .position(|owner| owner == &session.id)
                .map(|rank| (affinity.len() - rank) as i64)
                .unwrap_or(0);
            let load = running
                .iter()
                .filter(|other| other.session_id.as_deref() == Some(session.id.as_str()))
                .count() as i64;
            candidates.push(eix_core::RouteCandidate {
                session_id: session.id.clone(),
                busy,
                affinity: affinity_score,
                locality: locality.get(&session.id).copied().unwrap_or(0),
                load,
            });
        }
        if candidates.is_empty() {
            // Every worker is busy with something this task would interfere
            // with. That is the queue, not an error: the task keeps its place
            // and the scheduler dispatches it when a conflicting task ends.
            return Ok(task);
        }
        // Idle first, then affinity desc, locality desc, load asc, id asc.
        let ranked = eix_core::rank_candidates(candidates);

        // Placement only steers; it does not reserve files. The rule, in order:
        //
        // 1. A worker already running a task this one overlaps is the queue
        //    target. The prompt lands behind that turn, so the pair runs one
        //    after the other on the same session, and the file is never written
        //    by two workers at once. This is why an overlap no longer blocks the
        //    project: only this task waits, and only for the work it touches.
        // 2. Otherwise an idle worker takes it, so disjoint tasks run in
        //    parallel on different sessions.
        // 3. Otherwise a busy worker running disjoint work gets a companion
        //    session, which is the same parallelism with one more worker.
        // 4. Otherwise the task stays queued. Placement never errors.
        //
        // Overlap is `placement_conflict`, which compares write-set entries as
        // paths with the same whole-component rules the permission check uses.
        let mut queue_behind = None;
        let mut chosen = None;
        let mut busy_fallback = None;
        for candidate in &ranked {
            let overlapping = running.iter().any(|other| {
                other.session_id.as_deref() == Some(candidate.session_id.as_str())
                    && placement_conflict(other, &task)
            });
            if overlapping {
                queue_behind.get_or_insert(candidate.session_id.clone());
                continue;
            }
            if candidate.busy {
                busy_fallback.get_or_insert(candidate.session_id.clone());
                continue;
            }
            chosen = Some(candidate.session_id.clone());
            break;
        }
        // Every worker is busy and the write sets do not overlap: give the
        // best one a companion session so the task runs beside the unrelated
        // turn instead of queueing. The companion shares the directory; eix
        // never creates a worktree implicitly. When no companion can be
        // created, the task queues on the busy session, which is still safe
        // because the candidate filter already excluded every conflicting
        // worker.
        if chosen.is_none() && queue_behind.is_none() {
            if let Some(source_id) = busy_fallback {
                let source = self.require_session(&source_id)?;
                match self.sibling_worker_for_task(&source, &task)? {
                    Some(companion) => chosen = Some(companion.id),
                    None => chosen = Some(source_id),
                }
            }
        }
        let Some(session_id) = chosen else {
            // Nothing idle and nothing disjoint. If a worker is running work
            // this task overlaps, record that worker as the queue target so the
            // dispatcher hands the task to it when its turn ends. The row stays
            // `queued`: a `running` task with no turn would never finish, and
            // the prompt would sit in the session queue behind a turn that has
            // already reported its own task done.
            if let Some(target) = queue_behind {
                let queued = self
                    .store
                    .set_task_state(&task.id, eix_core::TaskState::Queued, Some(&target))?
                    .unwrap_or(task);
                self.emit_value("task.updated", serde_json::to_value(&queued)?);
                drop(_dispatch);
                self.wake_task_dispatch();
                return Ok(queued);
            }
            // Nothing free and nothing conflicting: keep the place in line.
            return Ok(task);
        };
        task = self
            .store
            .set_task_state(&task.id, eix_core::TaskState::Running, Some(&session_id))?
            .ok_or_else(|| rpc("not_found", "unknown task"))?;
        // The worker runs under the mode resolved at task creation, not its own
        // idle default: a coordinator in `plan` must not hand work to a worker
        // sitting in `full`. Narrowing is logged; widening never happens.
        if let Some(worker) = self.store.get_session(&session_id)? {
            if self.session_mode(&worker) != task.mode {
                let narrowed = task.mode.covers(self.session_mode(&worker));
                if let Ok(Some(updated)) = self.store.set_session_mode(&session_id, task.mode) {
                    self.emit_session(&updated);
                    self.append_project_note(
                        &task.project_id,
                        &format!(
                            "worker {} runs task \"{}\" in {} ({})",
                            updated.name,
                            task.title,
                            task.mode.as_str(),
                            if narrowed { "narrowed" } else { "inherited" }
                        ),
                    );
                }
            }
        }
        self.emit_value("task.updated", serde_json::to_value(&task)?);
        // The row is now `running`, so a second `assign_task` sees a non-queued
        // task and refuses. Release the dispatch lock before submitting the
        // prompt: provider/session startup can be slow and must not block other
        // routing decisions.
        drop(_dispatch);
        // A dispatch that only changed rows would leave the task "running"
        // forever with nothing running. Hand the work to the session now; the
        // turn's completion moves the task to a terminal state.
        let prompt = task_prompt(&task);
        let submitted = self
            .submit_or_queue(SubmitParams {
                session_id: session_id.clone(),
                text: prompt,
                images: Vec::new(),
                // A dispatched task's prompt is machine-authored work
                // instructions for a worker session, not a report from one.
                origin: None,
            })
            .await;
        if let Err(err) = submitted {
            // A prompt that never reached the worker is a failed attempt, not a
            // finished task: requeue it so the dispatcher can try another
            // session, and keep the failure side effect visible on the board.
            let updated = self.store.retry_task(&task.id, MAX_TASK_ATTEMPTS)?;
            if let Some(updated) = &updated {
                if let Ok(value) = serde_json::to_value(updated) {
                    self.emit_value("task.updated", value);
                }
                // A requeue is retried automatically; only an exhausted task
                // needs the coordinator to decide.
                if updated.state != eix_core::TaskState::Queued {
                    self.note_project_task(
                        &task.project_id,
                        &format!(
                            "task dispatch failed after retries: {} ({})",
                            task.title,
                            redact(&format!("{err:#}"))
                        ),
                    );
                }
            }
            return Ok(updated.unwrap_or(task));
        }
        Ok(task)
    }

    /// Cancel one task and release its leases.
    ///
    /// When the task is the one the session is running right now, its turn is
    /// stopped too: leaving it running would keep writing the files the user
    /// just cancelled. A task that is only queued leaves the turn alone.
    pub(super) async fn cancel_task_by_id(
        self: &Arc<Self>,
        id: &str,
        reason: Option<&str>,
    ) -> Result<eix_core::Task> {
        let before = self
            .store
            .get_task(id)?
            .ok_or_else(|| rpc("not_found", "unknown task"))?;
        if before.state.is_terminal() {
            return Err(rpc(
                "invalid_state",
                format!("task is already {}", before.state),
            ));
        }
        let task = self
            .store
            .set_task_state(id, eix_core::TaskState::Cancelled, None)?
            .ok_or_else(|| rpc("not_found", "unknown task"))?;
        // Cancelling mid-write must free the file now, not when the cancelled
        // tool call happens to unwind.
        self.write_locks.release_owner(&task.id, "");
        self.emit_value("task.updated", serde_json::to_value(&task)?);
        self.wake_task_dispatch();
        let note = match reason {
            Some(reason) => format!("task cancelled: {} ({reason})", task.title),
            None => format!("task cancelled: {}", task.title),
        };
        self.note_project_task(&before.project_id, &note);
        let running = before.state == eix_core::TaskState::Running;
        if let (true, Some(session_id), Some(turn_id)) = (
            running,
            before.session_id.as_deref(),
            before.turn_id.as_deref(),
        ) {
            if self.turn_is_live(session_id, turn_id).await {
                let flag = self.turns.lock().await.get(session_id).cloned();
                if let Some(flag) = flag {
                    flag.cancel();
                }
            }
        }
        Ok(task)
    }

    /// Whether the task's own turn is still the one running.
    ///
    /// A running task is moved to a terminal state by the same code that emits
    /// its turn's completion, so the session's live turn is this task's turn.
    /// The last-completed record is consulted only to refuse a cancel when that
    /// exact turn already finished and the task row failed to follow.
    pub(super) async fn turn_is_live(&self, session_id: &str, turn_id: &str) -> bool {
        if !self.turns.lock().await.contains_key(session_id) {
            return false;
        }
        let finished = self
            .finished_turns
            .lock()
            .ok()
            .and_then(|finished| finished.get(session_id).cloned());
        finished.is_none_or(|params| params.get("turn_id").and_then(Value::as_str) != Some(turn_id))
    }

    /// Cancel every unfinished task of a session that is going away.
    ///
    /// Without this the rows would stay `running` forever, holding write leases
    /// for a session that no longer exists, and every later task on those paths
    /// would be refused.
    pub(super) fn cancel_tasks_for_session(&self, session_id: &str, reason: &str) -> Result<()> {
        let tasks = self.store.active_tasks_for_session(session_id)?;
        // The session is going away: whatever it holds must not outlive it.
        self.write_locks.release_owner("", session_id);
        for task in tasks {
            if let Ok(Some(updated)) =
                self.store
                    .set_task_state(&task.id, eix_core::TaskState::Cancelled, None)
            {
                if let Ok(value) = serde_json::to_value(&updated) {
                    self.emit_value("task.updated", value);
                }
                self.note_project_task(
                    &task.project_id,
                    &format!("task cancelled: {} ({reason})", task.title),
                );
            }
        }
        self.wake_task_dispatch();
        Ok(())
    }

    /// Append a task note to the project's coordinator, when it has one.
    ///
    /// This is the only channel that survives a deleted session: the worker's
    /// own log may be gone, but the coordinator still needs to know that work
    /// was cancelled or has given up.
    pub(super) fn note_project_task(&self, project_id: &str, text: &str) {
        self.append_project_note(project_id, text);
        // The note alone is passive. Wake an idle coordinator when a task has
        // given up, so a failure that needs a decision does not wait.
        let _ = self
            .project_wake
            .send((project_id.to_string(), WakeReason::Act));
    }

    /// Record a finished task and wake the coordinator for it now.
    ///
    /// Each task is reported as it settles, not when the board drains: a batch
    /// of five tasks should not stay silent until the fifth finishes. The wake
    /// carries every report finished since the last relay, so a wake that
    /// arrives while several tasks have just settled summarizes each of them in
    /// one turn. `notify_project_coordinator` re-parks the wake when the
    /// coordinator is mid-turn, and the reported-through marker keeps a later
    /// wake from repeating work it already relayed.
    pub(super) fn note_project_task_settled(&self, project_id: &str, text: &str) {
        self.append_project_note(project_id, text);
        // The same project merges into one queued wake, so a burst of finishes
        // costs one coordinator turn with several reports, not one each.
        let _ = self
            .project_wake
            .send((project_id.to_string(), WakeReason::Report));
    }

    /// Tell a project's coordinator that a worker is blocked on a card.
    ///
    /// This only raises visibility. The card itself stays owned by the worker,
    /// so answering it there or through `answer_approval` / `answer_question`
    /// resolves the same pending request.
    pub(super) fn note_project_card(&self, session_id: &str, text: &str) {
        let Ok(Some(session)) = self.store.get_session(session_id) else {
            return;
        };
        if session.is_coordinator() || session.origin == SessionOrigin::Agent {
            return;
        }
        let Some(project_id) = session.project_id.as_deref() else {
            return;
        };
        if self
            .store
            .get_project(project_id)
            .ok()
            .flatten()
            .and_then(|project| project.coordinator_id)
            .is_none()
        {
            return;
        }
        self.append_project_note(project_id, text);
        let _ = self
            .project_wake
            .send((project_id.to_string(), WakeReason::Act));
    }

    /// Whether this turn is an automatic report of already-finished work.
    /// Whether this turn is an automatic report of already-finished work.
    pub(super) fn is_report_only_turn(&self, session_id: &str, turn_id: &str) -> bool {
        self.report_only_turns
            .lock()
            .ok()
            .and_then(|turns| turns.get(session_id).cloned())
            .is_some_and(|marked| marked == turn_id)
    }

    pub(super) fn append_project_note(&self, project_id: &str, text: &str) {
        let Some(coordinator) = self
            .store
            .get_project(project_id)
            .ok()
            .flatten()
            .and_then(|project| project.coordinator_id)
        else {
            return;
        };
        if let Ok(event) = self.store.append_event(
            &coordinator,
            EventKind::Integration,
            json!({ "status": "tasks", "text": text }),
        ) {
            self.emit_event(&event);
        }
    }

    /// Sessions that edited any path of the task before, best first. Routing
    /// affinity only: the conflict rule never consults it.
    pub(super) async fn project_affinity(&self, task: &eix_core::Task) -> Result<Vec<String>> {
        let mut scores: HashMap<String, i64> = HashMap::new();
        for intent in &task.write_set {
            let path = intent.path.to_string_lossy();
            for owner in self.store.path_owners(&task.project_id, &path)? {
                *scores.entry(owner).or_default() += 1;
            }
        }
        let mut ranked: Vec<(String, i64)> = scores.into_iter().collect();
        ranked.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        Ok(ranked.into_iter().map(|(id, _)| id).collect())
    }

    /// How warm each session's context is for this task: sessions that already
    /// touched a path in the task's read set do not have to rediscover it.
    /// Only an ordering hint, so an unreadable row scores zero.
    pub(super) fn project_locality(&self, task: &eix_core::Task) -> Result<HashMap<String, i64>> {
        let mut scores: HashMap<String, i64> = HashMap::new();
        for path in &task.read_set {
            let path = path.to_string_lossy();
            for owner in self.store.path_owners(&task.project_id, &path)? {
                *scores.entry(owner).or_default() += 1;
            }
        }
        Ok(scores)
    }

    /// Run a disjoint task in a second session on the same directory.
    ///
    /// This is the only task-isolation mode: eix never creates a worktree for
    /// a task. A worktree hides the result from the coordinator and needs a
    /// separate merge, so tasks share the directory. Two sessions writing
    /// disjoint files in one directory are safe, because every mutating tool
    /// takes a per-file lock (`WriteLocks::acquire`). The directory-level gate
    /// is taken shared whenever paths are known, so these two sessions overlap
    /// instead of serializing on the whole workspace. Git index operations
    /// stay serialized by the per-worktree `index_lock`.
    pub(super) fn sibling_worker_for_task(
        &self,
        source: &Session,
        task: &eix_core::Task,
    ) -> Result<Option<Session>> {
        if !source.cwd.is_dir() {
            return Ok(None);
        }
        let mut sibling = Session::new(
            Uuid::new_v4().to_string(),
            self.fork_name(source),
            source.cwd.clone(),
        );
        sibling.project_id = Some(task.project_id.clone());
        // Same mode and model as the session it works beside: a coordinator's
        // read-only ceiling must not be bypassed by routing, and the worker
        // needs the same capabilities the user gave the original.
        sibling.mode = source.mode;
        sibling.model = source.model.clone();
        sibling.plan_model = source.plan_model.clone();
        sibling.agent = source.agent.clone();
        sibling.interrupt = source.interrupt;
        self.store.create_session(&sibling)?;
        // Nothing to integrate: there is no branch, so the queue entry is
        // marked worktree-disabled and stays out of the merge loop.
        let integration = self.store.ensure_integration(&sibling.id, None, true)?;
        self.save_integration(&integration)?;
        self.emit_session(&sibling);
        Ok(Some(sibling))
    }

    /// The mode that actually applies right now: a temporary in-memory
    /// override wins over the persisted session row.
    pub(super) fn session_mode(&self, session: &Session) -> SessionMode {
        if session.origin == SessionOrigin::Agent {
            return session
                .parent_id
                .as_deref()
                .and_then(|id| self.store.get_session(id).ok().flatten())
                .map(|parent| self.session_mode(&parent))
                .unwrap_or_default();
        }
        self.temporary_modes
            .lock()
            .ok()
            .and_then(|overrides| overrides.get(&session.id).copied())
            .unwrap_or(session.mode)
    }

    /// The config the tool layer resolves paths against. `execute_in` already
    /// widens full sessions to the whole filesystem, so every daemon-side parse
    /// that runs before or after it must widen the same way: otherwise the
    /// permission gate allows an external write and the path parser rejects it
    /// first.
    pub(super) fn tool_config(&self, session: &Session) -> Config {
        let config = self.config.load_full();
        if self.session_mode(session).allows_unsandboxed_exec() {
            tools::with_full_path_access(&config)
        } else {
            (*config).clone()
        }
    }

    /// In-memory "Always allow" rules that apply to this session. A sub-agent
    /// also sees its parent's rules, so a rule granted while a child asked
    /// covers the rest of the session family instead of re-prompting once per
    /// agent.
    pub(super) async fn session_rules(&self, session: &Session) -> Vec<PermissionRule> {
        let rules = self.always.lock().await;
        let mut out = rules.get(&session.id).cloned().unwrap_or_default();
        if session.origin == SessionOrigin::Agent {
            if let Some(parent) = session.parent_id.as_deref() {
                if let Some(parent_rules) = rules.get(parent) {
                    out.extend(parent_rules.iter().cloned());
                }
            }
        }
        out
    }

    /// Apply `session.model`. Pinning `None` falls back to the configured
    /// `execute` role, then the daemon default.
    pub(super) fn set_model(&self, params: SessionModelParams) -> Result<Session> {
        let session = self.require_session(&params.session_id)?;
        let model = params
            .model
            .map(|model| model.trim().to_string())
            .filter(|model| !model.is_empty());
        let updated = self
            .store
            .set_session_model(&session.id, model.as_deref())?
            .ok_or_else(|| rpc("not_found", "no such session"))?;
        self.emit_session(&updated);
        Ok(updated)
    }

    /// Apply `session.interrupt`. The policy lives on the session so every
    /// client reads the same answer to "may a card pull me away" and the turn
    /// loop reads the same answer to "may this agent ask at all".
    pub(super) fn set_interrupt(&self, params: InterruptParams) -> Result<Session> {
        let session = self.require_session(&params.session_id)?;
        let updated = self
            .store
            .set_session_interrupt(&session.id, params.policy)?
            .ok_or_else(|| rpc("not_found", "no such session"))?;
        self.emit_session(&updated);
        Ok(updated)
    }

    /// Apply `session.plan_model`. Pinning `None` falls back to the configured
    /// `plan` role, then the session's normal model.
    pub(super) fn set_plan_model(&self, params: SessionModelParams) -> Result<Session> {
        let session = self.require_session(&params.session_id)?;
        let model = params
            .model
            .map(|model| model.trim().to_string())
            .filter(|model| !model.is_empty());
        let updated = self
            .store
            .set_session_plan_model(&session.id, model.as_deref())?
            .ok_or_else(|| rpc("not_found", "no such session"))?;
        self.emit_session(&updated);
        Ok(updated)
    }

    /// Apply `session.agent`. Only primary-capable agents may be selected.
    /// Apply `session.agent`. Only primary-capable agents may be selected.
    pub(super) fn set_agent(&self, params: SessionAgentParams) -> Result<Session> {
        let session = self.require_session(&params.session_id)?;
        let agent = params
            .agent
            .map(|agent| agent.trim().to_string())
            .filter(|agent| !agent.is_empty());
        if let Some(name) = &agent {
            let config = self.config.load();
            let Some(spec) = eix_core::find_agent(&session.cwd, name, &config.compations) else {
                return Err(rpc("invalid_params", format!("unknown agent {name:?}")));
            };
            if !spec.role.can_primary() {
                return Err(rpc(
                    "invalid_params",
                    format!("agent {name:?} is a sub-agent and cannot be primary"),
                ));
            }
        }
        let updated = self
            .store
            .set_session_agent(&session.id, agent.as_deref())?
            .ok_or_else(|| rpc("not_found", "no such session"))?;
        self.emit_session(&updated);
        Ok(updated)
    }

    /// Apply `session.cd`. The new directory becomes the workspace for later
    /// turns; tools and the ledger read it from the session row.
    pub(super) fn set_cwd(&self, params: SessionCdParams, origin: Origin) -> Result<Session> {
        let session = self.require_session(&params.session_id)?;
        if session.status.is_busy() {
            return Err(rpc(
                "busy",
                "wait for the turn to finish before changing cwd",
            ));
        }
        let raw = params.path.trim();
        if raw.is_empty() {
            return Err(rpc("invalid_params", "path must not be empty"));
        }
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let expanded = if raw == "~" {
            home.clone().unwrap_or_else(|| PathBuf::from(raw))
        } else if let Some(rest) = raw.strip_prefix("~/") {
            home.map(|home| home.join(rest))
                .unwrap_or_else(|| PathBuf::from(raw))
        } else {
            PathBuf::from(raw)
        };
        let candidate = if expanded.is_absolute() {
            expanded
        } else {
            session.cwd.join(expanded)
        };
        let cwd = candidate.canonicalize().map_err(|err| {
            rpc(
                "invalid_params",
                format!("cannot open {}: {err}", candidate.display()),
            )
        })?;
        if !cwd.is_dir() {
            return Err(rpc(
                "invalid_params",
                format!("{} is not a directory", cwd.display()),
            ));
        }
        // A shared token may move a session around, but not out of the
        // daemon's workspace.
        if origin == Origin::Remote {
            let root = self.remote_workspace_root()?;
            if !cwd.starts_with(&root) {
                return Err(rpc(
                    "forbidden",
                    format!(
                        "remote sessions must stay under the daemon workspace {}",
                        root.display()
                    ),
                ));
            }
        }
        // Keep the worktree marker only while the session stays inside it.
        let worktree = session
            .worktree
            .as_ref()
            .filter(|worktree| cwd.starts_with(worktree))
            .map(PathBuf::as_path);
        // A session still carrying its cwd-derived default keeps following the
        // directory, so an early `cd` does not make auto-naming think the user
        // chose the title by hand. A manual rename never matches this.
        let follows_default = session.name == default_name(&session.cwd);
        let updated = self
            .store
            .set_session_cwd(&session.id, &cwd, worktree)?
            .ok_or_else(|| rpc("not_found", format!("unknown session {}", session.id)))?;
        let updated = if follows_default && updated.name != default_name(&updated.cwd) {
            self.store
                .rename_session_from(
                    &updated.id,
                    &default_name(&updated.cwd),
                    eix_core::NameSource::Initial,
                )?
                .unwrap_or(updated)
        } else {
            updated
        };
        self.emit_session(&updated);
        Ok(updated)
    }

    /// Start a `/btw` side question. The answer streams as `btw.*`
    /// notifications and never touches the session's event log or ledger.
    pub(super) async fn btw(self: &Arc<Self>, params: BtwParams) -> Result<BtwResult> {
        let question = params.question.trim().to_string();
        if question.is_empty() {
            return Err(rpc("invalid_params", "question must not be empty"));
        }
        let session = self.require_session(&params.session_id)?;
        let btw_id = Uuid::new_v4().to_string();
        {
            let mut btws = self.btws.lock().await;
            if btws.contains_key(&session.id) {
                return Err(rpc("busy", "a side question is already running"));
            }
            btws.insert(session.id.clone(), crate::cancel::Cancel::new());
        }
        let daemon = Arc::clone(self);
        let session_id = session.id.clone();
        let id = btw_id.clone();
        let model = self.model_for_session(&session);
        tokio::spawn(async move {
            daemon.run_btw(session_id, id, question, model).await;
        });
        Ok(BtwResult { btw_id })
    }

    pub(super) async fn run_btw(
        self: Arc<Self>,
        session_id: String,
        btw_id: String,
        question: String,
        model: String,
    ) {
        let cancel = self
            .btws
            .lock()
            .await
            .get(&session_id)
            .cloned()
            .unwrap_or_else(crate::cancel::Cancel::new);
        let result = self
            .run_btw_inner(&session_id, &btw_id, &question, &model, &cancel)
            .await;
        match result {
            Ok(text) => self.emit_value(
                "btw.completed",
                json!({
                    "session_id": session_id,
                    "btw_id": btw_id,
                    "text": text,
                    "error": Value::Null,
                }),
            ),
            Err(err) => self.emit_value(
                "btw.completed",
                json!({
                    "session_id": session_id,
                    "btw_id": btw_id,
                    "text": "",
                    "error": format!("{err:#}"),
                }),
            ),
        }
        self.btws.lock().await.remove(&session_id);
    }

    pub(super) async fn run_btw_inner(
        &self,
        session_id: &str,
        btw_id: &str,
        question: &str,
        model: &str,
        cancel: &crate::cancel::Cancel,
    ) -> Result<String> {
        let session = self.require_session(session_id)?;
        let mode = self.session_mode(&session);
        let config = self.config.load();
        let resources = if mode.is_chat() {
            Arc::new(PromptResources::empty())
        } else {
            self.prompt_resources(&config, &session.cwd).await
        };
        let session_rules = self.session_rules(&session).await;
        let system = format!(
            "{}\n\nThis is a one-off side question from the user. Answer it directly and \
             concisely. It is not part of the main conversation, so do not call tools and do \
             not refer to it as a new task.",
            system_prompt(
                &config,
                model,
                &session,
                mode,
                Some(&resources),
                &[],
                &session_rules
            )
        );
        let messages = vec![
            ChatMessage::system(system),
            ChatMessage::user(question.to_string()),
        ];
        let bus = self.bus.clone();
        let sid = session_id.to_string();
        let id = btw_id.to_string();
        let mut text = String::new();
        let route = self.config.load().route(model);
        let provider = self.provider.load_full();
        let completion = provider
            .stream_chat(
                &messages,
                &route,
                &[],
                cancel,
                |delta| {
                    if let crate::provider::StreamDelta::Content(chunk) = delta {
                        text.push_str(chunk);
                        let _ = bus.send(Notification::from_value(
                            "btw.delta",
                            json!({
                                "session_id": sid,
                                "btw_id": id,
                                "delta": chunk,
                            }),
                        ));
                    }
                },
                |_| {},
            )
            .await
            .map_err(|err| anyhow::anyhow!("{err}"))?;
        if cancel.load(Ordering::SeqCst) {
            bail!("cancelled");
        }
        Ok(if completion.text.trim().is_empty() {
            text
        } else {
            completion.text
        })
    }

    /// Apply `session.mode`. Persisted changes update the row; temporary ones
    /// stay in memory. Both append a `mode` event so the change is visible in
    /// the transcript and audit trail.
    pub(super) fn set_mode(&self, params: ModeParams) -> Result<Session> {
        let mut session = self.require_session(&params.session_id)?;
        let from = self.session_mode(&session);
        let to = params.mode;
        if params.temporary {
            if let Ok(mut overrides) = self.temporary_modes.lock() {
                overrides.insert(session.id.clone(), to);
            }
            // Report/broadcast the effective mode; the row keeps the persisted
            // one so a restart reverts the override.
            session.mode = to;
        } else {
            if let Ok(mut overrides) = self.temporary_modes.lock() {
                overrides.remove(&session.id);
            }
            session = self
                .store
                .set_session_mode(&session.id, to)?
                .ok_or_else(|| {
                    rpc(
                        "not_found",
                        format!("unknown session {}", params.session_id),
                    )
                })?;
        }
        if from != to {
            let event = self.store.append_event(
                &session.id,
                EventKind::Mode,
                payload(&eix_core::ModePayload {
                    from,
                    to,
                    temporary: params.temporary,
                }),
            )?;
            self.emit_event(&event);
        }
        self.emit_session(&session);
        Ok(session)
    }

    /// `name~2`, `name~3`, ... The root drops an existing numeric `~N`, so
    /// forking a fork keeps one family instead of nesting suffixes.
    ///
    /// A fork is always a worker, never a second coordinator. Keeping the
    /// coordinator's display name would claim a role the session does not
    /// have, so its family is relabelled as a worker one.
    pub(super) fn fork_name(&self, source: &Session) -> String {
        let root = match source.name.rsplit_once('~') {
            Some((head, tail))
                if !head.is_empty()
                    && !tail.is_empty()
                    && tail.chars().all(|c| c.is_ascii_digit()) =>
            {
                head
            }
            _ => source.name.as_str(),
        }
        .to_string();
        let root = if source.role == eix_core::ProjectRole::Coordinator
            || root.starts_with(COORDINATOR_NAME_PREFIX)
        {
            format!(
                "worker · {}",
                root.strip_prefix(COORDINATOR_NAME_PREFIX).unwrap_or(&root)
            )
        } else {
            root
        };
        let taken: HashSet<String> = self
            .store
            .list_sessions()
            .map(|sessions| sessions.into_iter().map(|session| session.name).collect())
            .unwrap_or_default();
        let mut n = 2;
        loop {
            let candidate = format!("{root}~{n}");
            if !taken.contains(&candidate) {
                return candidate;
            }
            n += 1;
        }
    }

    /// Fork the session, then roll the shared workspace back to how it looked
    /// just before the cut. Snapshots are captured before every mutating tool
    /// call, so applying the ones at or after the cut in reverse order leaves
    /// the files as they were before the discarded branch ran.
    ///
    /// Rollback is best-effort: files that were never captured, changes made
    /// outside eix, and failed restores are reported instead of hidden.
    /// `/rewind`: hide the conversation at or after `at_seq` and/or put the
    /// workspace back to the state that turn started from. Snapshots are
    /// captured before each write, so replaying the ones in the discarded
    /// range in reverse yields the pre-turn tree.
    pub(super) async fn rewind_to(&self, params: RewindToParams) -> Result<RewindToResult> {
        let session = self.require_session(&params.session_id)?;
        if session.status.is_busy() {
            return Err(rpc(
                "busy",
                format!("session {} is {}", session.id, session.status.as_str()),
            ));
        }
        if !self
            .store
            .is_visible_user_turn(&session.id, params.at_seq)?
        {
            return Err(rpc(
                "invalid_params",
                format!(
                    "e{} is not a visible user turn in session {}",
                    params.at_seq, session.id
                ),
            ));
        }

        let mut snapshots: Vec<(u64, String, usize)> = Vec::new();
        if params.scope.restores_files() {
            for event in self
                .store
                .events_after_kind_async(
                    &session.id,
                    params.at_seq.saturating_sub(1),
                    EventKind::Snapshot,
                )
                .await?
            {
                let Ok(snapshot) = serde_json::from_value::<SnapshotPayload>(event.payload) else {
                    continue;
                };
                if snapshot.ok && !snapshot.snapshot_id.is_empty() {
                    snapshots.push((event.seq, snapshot.snapshot_id, snapshot.skipped));
                }
            }
            snapshots.sort_by_key(|(seq, _, _)| *seq);
        }

        let snapshots_enabled = self.config.load().tools.snapshots;
        let mut result = RewindToResult {
            at_seq: params.at_seq,
            scope: params.scope,
            changed: 0,
            files_restored: 0,
            files_removed: 0,
            files_missing: 0,
            warnings: Vec::new(),
        };
        if params.scope.restores_files() && !snapshots.is_empty() && !snapshots_enabled {
            result
                .warnings
                .push("tools.snapshots is disabled, so the workspace was not rolled back".into());
        }

        // Only one rewind may allocate a round and capture its redo snapshot at
        // a time, otherwise two clients could reuse the same round.
        let _rewind_guard = self.rewind_lock.lock().await;

        // Capture the current workspace before rolling it back. Redo restores
        // this snapshot, so the bytes the rewind discards are not lost.
        let mut redo_snapshot = None;
        if params.scope.restores_files() && snapshots_enabled && !snapshots.is_empty() {
            let _guard = self.snapshot_lock.lock().await;
            let call_id = format!("rewind-{}", Uuid::new_v4());
            let capture = self
                .snapshots
                .capture_tree(&session.id, "rewind", &call_id, &session.cwd)
                .await;
            let (snapshot_id, _) = self
                .record_snapshot(&session.id, "rewind", &call_id, Scope::Tree, capture)
                .await?;
            redo_snapshot = snapshot_id;
        }

        let round = self.store.next_rewind_round(&session.id)?;
        if params.scope.restores_conversation() {
            result.changed = self.store.rewind_to(&session.id, params.at_seq, round)?;
        }
        // A files-only rewind hides no events, so reserve its round explicitly.
        // The empty id means "nothing to restore" for `/redo`, but the slot
        // still keeps the rewind stack in order.
        let redo_snapshot = match redo_snapshot {
            Some(snapshot_id) => Some(snapshot_id),
            None if !params.scope.restores_conversation() => Some(String::new()),
            None => None,
        };
        if let Some(snapshot_id) = redo_snapshot {
            self.store
                .record_undo_snapshot(&session.id, round, &snapshot_id)?;
        }

        if !params.scope.restores_files() {
            return Ok(result);
        }
        if snapshots.is_empty() {
            result.warnings.push(
                "no snapshots in this range; files changed outside tool calls were left as they are"
                    .into(),
            );
            return Ok(result);
        }
        if !snapshots_enabled {
            return Ok(result);
        }

        let cwd = session.cwd.clone();
        let mut failed = 0usize;
        let mut skipped = 0usize;
        for (_, snapshot_id, skipped_files) in snapshots.iter().rev() {
            skipped += skipped_files;
            match self.snapshots.restore(&session.id, snapshot_id, &cwd).await {
                Ok(report) => {
                    result.files_restored += report.restored;
                    result.files_removed += report.removed;
                    result.files_missing += report.missing;
                }
                Err(err) => {
                    failed += 1;
                    result.warnings.push(format!(
                        "snapshot {snapshot_id} could not be restored: {err:#}"
                    ));
                }
            }
        }
        if skipped > 0 {
            result.warnings.push(format!(
                "{skipped} file(s) were too large or excluded and were never captured"
            ));
        }
        if result.files_missing > 0 {
            result.warnings.push(format!(
                "{} pre-existing file(s) could not be put back",
                result.files_missing
            ));
        }
        if failed > 0 {
            result
                .warnings
                .push("the workspace may be partially rolled back".into());
        }
        Ok(result)
    }

    /// Remove one user turn and roll back only the file changes it made.
    ///
    /// The turn does not have to be the newest: later turns stay visible and
    /// keep their own changes. Files are rolled back before the history changes,
    /// so a failure leaves the turn visible and the user can retry. The removed
    /// range is hidden in the store, so a reload shows the shorter history.
    pub(super) async fn revert(&self, params: RevertParams) -> Result<RevertResult> {
        let session = self.require_session(&params.session_id)?;

        // Busy guard: a queued or running task would keep writing the files the
        // user just asked to roll back.
        let active = self.store.active_tasks_for_session(&session.id)?;
        if !active.is_empty() {
            let titles: Vec<&str> = active.iter().map(|task| task.title.as_str()).collect();
            return Err(rpc(
                "busy",
                format!(
                    "{} task(s) still run in this session ({}); cancel them first, then revert",
                    active.len(),
                    titles.join(", ")
                ),
            ));
        }
        if self.session_busy(&session).await {
            return Err(rpc(
                "busy",
                format!(
                    "session {} is {}; wait for the turn to end or cancel it, then revert",
                    session.id,
                    session.status.as_str()
                ),
            ));
        }

        // A turn already gone is a clear no-op, not an error: it was reverted
        // (or undone) before.
        let Some(event) = self.store.event_at(&session.id, params.at_seq)? else {
            return Ok(RevertResult {
                at_seq: params.at_seq,
                message: String::new(),
                already_gone: true,
                events_removed: 0,
                files_reverted: 0,
                files_skipped: 0,
                commits: Vec::new(),
                warnings: vec![format!(
                    "e{} is no longer in this session; nothing was reverted",
                    params.at_seq
                )],
            });
        };
        if event.kind != EventKind::UserMessage {
            return Err(rpc(
                "invalid_params",
                format!(
                    "e{} is not a user turn in session {}",
                    params.at_seq, session.id
                ),
            ));
        }
        let message = serde_json::from_value::<UserMessagePayload>(event.payload)
            .map(|payload| payload.text)
            .unwrap_or_default();

        // The turn ends just before the next visible user message.
        let next = self
            .store
            .next_visible_user_turn(&session.id, params.at_seq)?;

        // Commits inside this turn are never rewritten. Check only this turn's
        // window: later turns are not being removed.
        let mut commits = Vec::new();
        for event in self.store.events_after_kind(
            &session.id,
            params.at_seq.saturating_sub(1),
            EventKind::ToolCall,
        )? {
            if next.is_some_and(|next| event.seq >= next) {
                break;
            }
            let Ok(call) = serde_json::from_value::<ToolCallPayload>(event.payload) else {
                continue;
            };
            if call.tool != "exec_command" {
                continue;
            }
            let command = call
                .arguments
                .get("cmd")
                .or_else(|| call.arguments.get("command"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            if let Some(sha) = commit_in_command(command) {
                commits.push(sha);
            }
        }
        if !commits.is_empty() && !params.allow_commit_window {
            return Err(rpc(
                "commit_in_window",
                format!(
                    "this turn contains commit {}; eix never rewrites history. \
                     Retry with allow_commit_window to remove the turn and leave \
                     those files as they are",
                    commits.join(", ")
                ),
            ));
        }

        // Serialize with rewind/undo, and use one round for the file snapshot
        // and the hidden events so a single `/redo` restores both.
        let _rewind_guard = self.rewind_lock.lock().await;
        let round = self.store.next_rewind_round(&session.id)?;

        // A turn holding a commit is removed from the conversation but its
        // files are left alone: rolling them back would rewrite the tree
        // underneath a commit, which eix never does.
        let mut files_reverted = 0usize;
        let mut files_skipped = 0usize;
        let mut warnings = Vec::new();
        if commits.is_empty() {
            let files = self
                .revert_turn_files(&session.id, params.at_seq, round)
                .await?;
            files_reverted = files.files_reverted;
            files_skipped = files.files_skipped;
            warnings = files.warnings;
        } else {
            warnings.push(format!(
                "commit {} was not rewritten; the turn was removed but its files were left as they are",
                commits.join(", ")
            ));
        }

        // Hide only this turn, leaving later turns visible. Done after the files
        // are settled so a failure above leaves the conversation intact.
        let events_removed = self
            .store
            .hide_range(&session.id, params.at_seq, next, round)?;
        self.emit_session(&self.require_session(&session.id)?);

        Ok(RevertResult {
            at_seq: params.at_seq,
            message,
            already_gone: false,
            events_removed,
            files_reverted,
            files_skipped,
            commits,
            warnings,
        })
    }

    /// Undo only the file changes made by the turn that starts at `at_seq`.
    ///
    /// Later turns are left alone: the turn's diff is rebuilt from its
    /// snapshots and reverse-applied hunk by hunk, and any hunk that no longer
    /// matches the current file is skipped with a warning.
    async fn revert_turn_files(
        &self,
        session_id: &str,
        at_seq: u64,
        round: i64,
    ) -> Result<TurnFileRevert> {
        let session = self.require_session(session_id)?;
        if session.status.is_busy() {
            return Err(rpc(
                "busy",
                format!("session {} is {}", session.id, session.status.as_str()),
            ));
        }
        if !self.store.is_visible_user_turn(&session.id, at_seq)? {
            return Err(rpc(
                "invalid_params",
                format!(
                    "e{at_seq} is not a visible user turn in session {}",
                    session.id
                ),
            ));
        }
        let mut result = TurnFileRevert {
            files_reverted: 0,
            files_skipped: 0,
            warnings: Vec::new(),
        };
        if !self.config.load().tools.snapshots {
            result
                .warnings
                .push("tools.snapshots is disabled, so the files were not changed".into());
            return Ok(result);
        }

        let Some(sources) = self
            .turn_revert_sources(&session, at_seq, &mut result)
            .await?
        else {
            return Ok(result);
        };
        if !self
            .apply_turn_revert(&session, round, &sources, &mut result)
            .await?
        {
            return Ok(result);
        }
        finish_turn_revert(&mut result, sources.skipped_files);
        Ok(result)
    }

    /// Where a turn's pre- and post-images come from: the snapshots taken
    /// inside `[at_seq, next user turn)`.
    ///
    /// Returns `None` when no snapshot covers the turn, after recording why —
    /// the caller then returns the accumulated result unchanged.
    async fn turn_revert_sources(
        &self,
        session: &Session,
        at_seq: u64,
        result: &mut TurnFileRevert,
    ) -> Result<Option<TurnRevertSources>> {
        let next = self.store.next_visible_user_turn(&session.id, at_seq)?;
        let end = next.unwrap_or(u64::MAX);

        // Snapshots taken before this turn's writes, oldest first. The first
        // snapshot that names a file holds that turn's pre-image.
        let mut pre_files: BTreeMap<PathBuf, (String, bool)> = BTreeMap::new();
        let mut skipped_files = 0usize;
        for event in self
            .store
            .events_after_kind_async(&session.id, at_seq.saturating_sub(1), EventKind::Snapshot)
            .await?
        {
            if !snapshot_in_turn_window(event.seq, end) {
                break;
            }
            let Ok(snapshot) = serde_json::from_value::<SnapshotPayload>(event.payload) else {
                continue;
            };
            if !snapshot.ok || snapshot.snapshot_id.is_empty() {
                continue;
            }
            skipped_files += snapshot.skipped;
            let files = match self
                .snapshots
                .files(&session.id, &snapshot.snapshot_id)
                .await
            {
                Ok(files) => files,
                Err(err) => {
                    result.warnings.push(format!(
                        "snapshot {} is no longer readable ({err:#}); its files were left alone",
                        snapshot.snapshot_id
                    ));
                    continue;
                }
            };
            for file in files {
                pre_files
                    .entry(file.path)
                    .or_insert((snapshot.snapshot_id.clone(), file.existed));
            }
        }
        if pre_files.is_empty() {
            result.warnings.push(format!(
                "no snapshots cover e{at_seq}; its files changed outside tool calls and were left as they are",

            ));
            return Ok(None);
        }

        // A later snapshot's pre-image is the file's content just before that
        // later write. The first one that mentions a file therefore holds this
        // turn's post-image. When this is the newest turn there is no later
        // turn; only the snapshots taken by an earlier revert/rewind (before
        // they changed anything) can still say what it produced.
        let mut post_files: BTreeMap<PathBuf, (String, bool)> = BTreeMap::new();
        let after = match next {
            Some(seq) => seq.saturating_sub(1),
            None => at_seq,
        };
        for event in self
            .store
            .events_after_kind_async(&session.id, after, EventKind::Snapshot)
            .await?
        {
            let Ok(snapshot) = serde_json::from_value::<SnapshotPayload>(event.payload) else {
                continue;
            };
            if !snapshot.ok || snapshot.snapshot_id.is_empty() {
                continue;
            }
            if next.is_none() && !matches!(snapshot.tool.as_str(), "revert" | "rewind") {
                continue;
            }
            let files = match self
                .snapshots
                .files(&session.id, &snapshot.snapshot_id)
                .await
            {
                Ok(files) => files,
                Err(err) => {
                    result.warnings.push(format!(
                        "snapshot {} is no longer readable ({err:#}); its files were left alone",
                        snapshot.snapshot_id
                    ));
                    continue;
                }
            };
            for file in files {
                post_files
                    .entry(file.path)
                    .or_insert((snapshot.snapshot_id.clone(), file.existed));
            }
        }

        Ok(Some(TurnRevertSources {
            pre_files,
            post_files,
            skipped_files,
        }))
    }

    /// Apply one turn's reverse diff to the workspace.
    ///
    /// Returns `false` when there is nothing to do, after recording why.
    async fn apply_turn_revert(
        &self,
        session: &Session,
        round: i64,
        sources: &TurnRevertSources,
        result: &mut TurnFileRevert,
    ) -> Result<bool> {
        let TurnRevertSources {
            pre_files,
            post_files,
            skipped_files,
        } = sources;
        // Plan every write before touching the workspace, so a conflict in one
        // file cannot leave the others half-reverted.
        let mut plan: Vec<(PathBuf, TurnFilePlan)> = Vec::new();
        for (path, (snapshot_id, existed)) in pre_files {
            if escapes_workspace(path) {
                result.files_skipped += 1;
                result
                    .warnings
                    .push(format!("{} is outside the workspace", path.display()));
                continue;
            }
            let pre = if *existed {
                match self
                    .snapshots
                    .file_bytes(&session.id, snapshot_id, path)
                    .await
                {
                    Ok(Some(bytes)) => Some(bytes),
                    Ok(None) => {
                        result.files_skipped += 1;
                        result.warnings.push(format!(
                            "{} was too large or excluded when the turn started",
                            path.display()
                        ));
                        continue;
                    }
                    Err(err) => {
                        result.files_skipped += 1;
                        result.warnings.push(format!(
                            "{} cannot be read from snapshot {snapshot_id}: {err:#}",
                            path.display()
                        ));
                        continue;
                    }
                }
            } else {
                None
            };
            let current = tokio::fs::read(session.cwd.join(path)).await.ok();
            let post = match post_files.get(path) {
                Some((snapshot_id, true)) => {
                    match self
                        .snapshots
                        .file_bytes(&session.id, snapshot_id, path)
                        .await
                    {
                        Ok(Some(bytes)) => Some(bytes),
                        Ok(None) => {
                            result.files_skipped += 1;
                            result.warnings.push(format!(
                                "{} was not captured after the turn",
                                path.display()
                            ));
                            continue;
                        }
                        Err(err) => {
                            result.files_skipped += 1;
                            result.warnings.push(format!(
                                "{} cannot be read from snapshot {snapshot_id}: {err:#}",
                                path.display()
                            ));
                            continue;
                        }
                    }
                }
                Some((_, false)) => None,
                // No later snapshot saw this file, so the current content is
                // the turn's post-image.
                None => current.clone(),
            };
            match plan_turn_file(pre.as_deref(), post.as_deref(), current.as_deref()) {
                TurnFilePlan::Unchanged => {}
                TurnFilePlan::Skip(reason) => {
                    result.files_skipped += 1;
                    result
                        .warnings
                        .push(format!("{}: {reason}", path.display()));
                }
                action => plan.push((path.clone(), action)),
            }
        }
        if plan.is_empty() {
            if *skipped_files > 0 {
                result.warnings.push(format!(
                    "{skipped_files} file(s) were too large or excluded and were never captured"
                ));
            }
            return Ok(false);
        }

        // The caller holds the rewind lock and chose the round, so the redo
        // snapshot lines up with the hidden events. Capture the current tree
        // before changing it.
        let (redo_snapshot, capture_warning) = {
            let _guard = self.snapshot_lock.lock().await;
            let call_id = format!("revert-{}", Uuid::new_v4());
            let capture = self
                .snapshots
                .capture_tree(&session.id, "revert", &call_id, &session.cwd)
                .await;
            self.record_snapshot(&session.id, "revert", &call_id, Scope::Tree, capture)
                .await?
        };
        if let Some(warning) = capture_warning {
            result.warnings.push(format!(
                "the pre-revert snapshot failed, so /redo cannot restore these files: {warning}"
            ));
        }
        if let Some(snapshot_id) = redo_snapshot {
            self.store
                .record_undo_snapshot(&session.id, round, &snapshot_id)?;
        }

        for (path, action) in plan {
            let target = session.cwd.join(&path);
            match action {
                TurnFilePlan::Write(bytes) => {
                    if let Some(parent) = target.parent() {
                        if let Err(err) = tokio::fs::create_dir_all(parent).await {
                            result.files_skipped += 1;
                            result.warnings.push(format!(
                                "{}: cannot create {}: {err}",
                                path.display(),
                                parent.display()
                            ));
                            continue;
                        }
                    }
                    match crate::fsutil::write_atomic_async(&target, &bytes).await {
                        Ok(()) => result.files_reverted += 1,
                        Err(err) => {
                            result.files_skipped += 1;
                            result.warnings.push(format!("{}: {err}", path.display()));
                        }
                    }
                }
                TurnFilePlan::Remove => match tokio::fs::remove_file(&target).await {
                    Ok(()) => result.files_reverted += 1,
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                    Err(err) => {
                        result.files_skipped += 1;
                        result.warnings.push(format!("{}: {err}", path.display()));
                    }
                },
                TurnFilePlan::Unchanged | TurnFilePlan::Skip(_) => {}
            }
        }
        Ok(true)
    }

    /// `/undo`: hide the newest visible user turn and roll back its files.
    /// `/undo`: hide the newest visible user turn and roll back its files.
    pub(super) async fn undo_with_files(&self, session_id: &str) -> Result<UndoResult> {
        let Some(at_seq) = self.store.last_visible_user_turn(session_id)? else {
            return Err(rpc("nothing_to_undo", "no user turn to undo"));
        };
        let result = self
            .rewind_to(RewindToParams {
                session_id: session_id.to_string(),
                at_seq,
                scope: RewindScope::Both,
            })
            .await?;
        Ok(UndoResult {
            changed: result.changed,
            files_restored: result.files_restored,
            files_removed: result.files_removed,
            files_missing: result.files_missing,
            warnings: result.warnings,
        })
    }

    /// `/redo`: restore the conversation hidden by the newest rewind and, when
    /// that rewind captured one, the workspace snapshot taken just before it.
    pub(super) async fn redo_with_files(&self, session_id: &str) -> Result<UndoResult> {
        let round = self
            .store
            .last_rewind_round(session_id)?
            .ok_or_else(|| rpc("nothing_to_redo", "nothing to redo"))?;
        let snapshot = self.store.take_undo_snapshot(session_id, round)?;
        let cwd = self.require_session(session_id)?.cwd;
        let changed = self.store.redo_round(session_id, round)?;
        let mut result = UndoResult {
            changed,
            files_restored: 0,
            files_removed: 0,
            files_missing: 0,
            warnings: Vec::new(),
        };
        let Some(snapshot_id) = snapshot else {
            return Ok(result);
        };
        if snapshot_id.is_empty() {
            return Ok(result);
        }
        if !self.config.load().tools.snapshots {
            result
                .warnings
                .push("tools.snapshots is disabled, so the workspace was not restored".into());
            return Ok(result);
        }
        match self.snapshots.restore(session_id, &snapshot_id, &cwd).await {
            Ok(report) => {
                result.files_restored = report.restored;
                result.files_removed = report.removed;
                result.files_missing = report.missing;
                if result.files_missing > 0 {
                    result.warnings.push(format!(
                        "{} file(s) could not be put back",
                        result.files_missing
                    ));
                }
            }
            Err(err) => result.warnings.push(format!(
                "snapshot {snapshot_id} could not be restored: {err:#}"
            )),
        }
        Ok(result)
    }

    pub(super) async fn rewind_session(&self, params: RewindParams) -> Result<RewindResult> {
        let source = self.require_session(&params.session_id)?;
        if source.status.is_busy() {
            return Err(rpc(
                "busy",
                format!("session {} is {}", source.id, source.status.as_str()),
            ));
        }
        let max = self.store.max_seq(&source.id)?;
        let upto = match params.at_seq {
            Some(at) if at >= 1 && at <= max + 1 => at,
            Some(_) => {
                return Err(rpc(
                    "invalid_params",
                    format!("at_seq must be between 1 and {}", max + 1),
                ))
            }
            None => max + 1,
        };
        let name = match params.name {
            Some(name) => name.trim().to_string(),
            None => self.fork_name(&source),
        };
        if name.is_empty() {
            return Err(rpc("invalid_params", "name must not be empty"));
        }

        // Collect the snapshots taken at or after the cut before forking: they
        // are exactly the mutations the new branch discards.
        let mut snapshots: Vec<(u64, String, usize)> = Vec::new();
        for event in self
            .store
            .events_after_kind_async(&source.id, upto.saturating_sub(1), EventKind::Snapshot)
            .await?
        {
            let Ok(snapshot) = serde_json::from_value::<SnapshotPayload>(event.payload) else {
                continue;
            };
            if snapshot.ok && !snapshot.snapshot_id.is_empty() {
                snapshots.push((event.seq, snapshot.snapshot_id, snapshot.skipped));
            }
        }
        // Oldest first so the reverse walk applies the earliest snapshot last.
        snapshots.sort_by_key(|(seq, _, _)| *seq);

        let session = self
            .store
            .fork_session(&source.id, Some(upto), &name, None, None)?
            .ok_or_else(|| rpc("not_found", format!("unknown session {}", source.id)))?;
        self.emit_session(&session);

        let mut result = RewindResult {
            session,
            restored: true,
            snapshots: snapshots.len(),
            files_restored: 0,
            files_removed: 0,
            files_missing: 0,
            warnings: Vec::new(),
        };

        if !self.config.load().tools.snapshots {
            result.restored = false;
            result
                .warnings
                .push("tools.snapshots is disabled, so the workspace was not rolled back".into());
            return Ok(result);
        }
        if snapshots.is_empty() {
            result.warnings.push(
                "no snapshots after the cut; files changed outside tool calls were left as they are"
                    .into(),
            );
            return Ok(result);
        }

        let cwd = result.session.cwd.clone();
        let mut failed = 0usize;
        let mut skipped = 0usize;
        for (_, snapshot_id, skipped_files) in snapshots.iter().rev() {
            skipped += skipped_files;
            match self.snapshots.restore(&source.id, snapshot_id, &cwd).await {
                Ok(report) => {
                    result.files_restored += report.restored;
                    result.files_removed += report.removed;
                    result.files_missing += report.missing;
                }
                Err(err) => {
                    failed += 1;
                    result.warnings.push(format!(
                        "snapshot {snapshot_id} could not be restored: {err:#}"
                    ));
                }
            }
        }
        if skipped > 0 {
            result.warnings.push(format!(
                "{skipped} file(s) were too large or excluded and were never captured, so they were not rolled back"
            ));
        }
        if result.files_missing > 0 {
            result.warnings.push(format!(
                "{} pre-existing file(s) could not be put back and may be missing",
                result.files_missing
            ));
        }
        result.warnings.push(
            "only tool-call mutations are snapshotted; changes made outside eix are not detected"
                .into(),
        );
        result.restored = failed == 0 && result.files_missing == 0;
        Ok(result)
    }

    /// Remove the git worktree bound to a session. Without `force` git refuses
    /// a dirty worktree; that refusal is returned as `removed: false` so the
    /// caller can surface it and ask for confirmation.
    pub(super) async fn remove_worktree(
        &self,
        params: WorktreeRemoveParams,
    ) -> Result<WorktreeRemoveResult> {
        // Keep the queue from claiming this session between the busy check and
        // the actual `git worktree remove`.
        let _claim = self.integration_lock.lock().await;
        let session = self.require_session(&params.session_id)?;
        if session.status.is_busy() {
            return Err(rpc(
                "busy",
                format!("session {} is {}", session.id, session.status.as_str()),
            ));
        }
        if self
            .store
            .get_integration(&session.id)?
            .is_some_and(|state| state.status.is_active())
        {
            return Err(rpc(
                "busy",
                format!(
                    "session {} integration is active; finish or `eix integrate continue` first",
                    session.id
                ),
            ));
        }
        let Some(path) = session.worktree.clone() else {
            return Err(rpc(
                "invalid_params",
                format!("session {} has no worktree", session.id),
            ));
        };
        // Resolve the main repo before removal: once the directory is gone,
        // `git -C <path>` cannot answer.
        let repo = crate::worktree::main_repo(&path).await;
        match crate::worktree::remove(&path, params.force).await {
            Ok(()) => {
                let fallback = path.parent().map(Path::to_path_buf);
                let cwd = repo.or(fallback).unwrap_or_else(|| path.clone());
                if let Some(updated) = self.store.set_session_cwd(&session.id, &cwd, None)? {
                    self.emit_session(&updated);
                }
                if let Some(mut state) = self.store.get_integration(&session.id)? {
                    state.status = IntegrationStatus::Pending;
                    state.stage = None;
                    state.error = None;
                    state.next_retry_at = None;
                    state.worktree_disabled = true;
                    state.updated_at = now_ms();
                    self.save_integration(&state)?;
                }
                Ok(WorktreeRemoveResult {
                    removed: true,
                    message: format!("removed {}", path.display()),
                })
            }
            Err(err) => Ok(WorktreeRemoveResult {
                removed: false,
                message: format!("{err:#}; re-run with --force to discard uncommitted changes"),
            }),
        }
    }
}

/// A `git commit` inside a shell command, labelled for the revert report.
///
/// Only the command text survives in the log, not the object that command
/// created, so the value names the command rather than a commit id. That is
/// enough to refuse a revert: what matters is that history would have to be
/// rewritten, not which sha it produced.
pub(super) fn commit_in_command(command: &str) -> Option<String> {
    // Only a segment that actually *is* a `git` invocation counts. Scanning
    // the whole line would read `echo "git commit"` as a commit and refuse a
    // legitimate revert, so each simple command is judged on its first word.
    for segment in command.split(['\n', ';', '|', '&']) {
        let words: Vec<&str> = segment
            .split_whitespace()
            .map(|word| word.trim_matches(|c: char| matches!(c, '"' | '\'' | '(' | ')')))
            .filter(|word| !word.is_empty())
            .collect();
        let Some(first) = words.first() else {
            continue;
        };
        if *first != "git" && !first.ends_with("/git") {
            continue;
        }
        // `git -C dir commit` and `git --no-pager commit` name the subcommand
        // after any leading flags, and some of those flags take a value that
        // must not be mistaken for it.
        let mut index = 1;
        while let Some(word) = words.get(index) {
            if !word.starts_with('-') {
                break;
            }
            let takes_value = matches!(
                *word,
                "-C" | "-c"
                    | "--git-dir"
                    | "--work-tree"
                    | "--namespace"
                    | "--exec-path"
                    | "--super-prefix"
            );
            index += if takes_value { 2 } else { 1 };
        }
        if words.get(index) != Some(&"commit") {
            continue;
        }
        let text: String = segment.trim().chars().take(80).collect();
        return Some(format!("`{text}`"));
    }
    None
}

/// Close a turn revert: note files that were never captured, then cap the
/// warning list so one bad turn cannot flood the transcript.
pub(super) fn finish_turn_revert(result: &mut TurnFileRevert, skipped_files: usize) {
    if skipped_files > 0 {
        result.warnings.push(format!(
            "{skipped_files} file(s) were too large or excluded and were never captured"
        ));
    }
    if result.warnings.len() > 20 {
        let extra = result.warnings.len() - 20;
        result.warnings.truncate(20);
        result
            .warnings
            .push(format!("… and {extra} more warning(s)"));
    }
}

/// Whether a snapshot at `seq` was taken inside the turn window that ends at
/// `end` (the next visible user turn, or `u64::MAX` for the newest turn).
///
/// Selection is a separate step from rollback so "which snapshots belong to
/// this turn" can be asserted without a workspace.
pub(super) fn snapshot_in_turn_window(seq: u64, end: u64) -> bool {
    seq < end
}

/// Whether a rollback target would land outside the session's workspace.
///
/// An absolute path or any `..` component is refused: the snapshot store keys
/// files relative to the checkout, so such a path is either malicious or a
/// stale entry from another tree.
pub(super) fn escapes_workspace(path: &Path) -> bool {
    // `has_root` also catches a rooted path such as `/etc/passwd` on Windows,
    // where it is not technically absolute because it names no drive.
    path.is_absolute()
        || path.has_root()
        || path
            .components()
            .any(|part| matches!(part, std::path::Component::ParentDir))
}
