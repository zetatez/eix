//! Session and pane management, submit/queue plumbing, model selection.

use super::*;

/// Follow-up sent when a daemon restart interrupted a running turn. The
/// transcript already holds the original request and every tool result, so
/// this only asks the model to pick up where it stopped.
const RESUME_PROMPT: &str = "The previous turn was interrupted by a daemon restart. \
Continue from where you left off. Do not repeat work that is already complete; \
verify the outcome of any tool call whose result is unknown before retrying it.";

impl App {
    /// `/clear`: the daemon deleted this session's stored history, so drop
    /// every cached transcript and streaming artifact for its pane.
    pub(super) fn session_reset(&mut self, session_id: &str) {
        if let Some(view) = self
            .views
            .iter_mut()
            .find(|view| view.session.id == session_id)
        {
            view.reset();
        }
        self.queues.remove(session_id);
        self.status = "session cleared · history and memory removed".into();
        self.error = None;
    }

    /// True while the focused turn can still be interrupted.
    pub(super) fn focused_session_busy(&self) -> bool {
        self.submitting_session.is_some()
            || self
                .focused_view()
                .is_some_and(|view| view.session.status.is_busy())
    }

    /// Fork the focused session. `at_seq` copies history strictly before that
    /// sequence (used by the ledger's rewind); `None` copies everything.
    pub(super) fn fork_focused(&mut self, tx: &UnboundedSender<Command>, at_seq: Option<u64>) {
        let Some(session_id) = self.focused_view().map(|view| view.session.id.clone()) else {
            self.status = "no session to fork".into();
            return;
        };
        let _ = tx.send(Command::Fork {
            session_id,
            at_seq,
            name: None,
            branch: false,
        });
        self.status = match at_seq {
            Some(seq) => format!("forking before e{seq}…"),
            None => "forking…".into(),
        };
    }

    pub(super) fn jump_to_user_seq(&mut self, seq: u64) {
        let Some(view) = self.focused_view_mut() else {
            self.status = "attach a session first".into();
            return;
        };
        let Some(line) = view
            .user_lines
            .iter()
            .find(|(message_seq, _)| *message_seq == seq)
            .map(|(_, line)| *line)
        else {
            self.status = format!("e{seq} is not loaded in this pane");
            return;
        };
        view.follow = false;
        view.history_jump = None;
        view.scroll = line.saturating_sub(2);
        self.status = format!("jumped to e{seq}");
    }

    /// `/editor` switches the prompt between the Vim modal editor and plain
    /// editing. The choice is remembered in `prefs.json`, so a user who does not
    /// want modes never has to revisit it.
    pub(super) fn command_editor(&mut self, args: &str, tx: &UnboundedSender<Command>) {
        let args = args.trim();
        if args.is_empty() {
            self.open_picker(PickerKind::Editor, tx);
            return;
        }
        let Some(flavour) = crate::tui::prefs::parse_editor(args) else {
            self.error = Some(format!("usage: /editor [vim|plain] (got {args:?})"));
            return;
        };
        self.set_editor_flavour(flavour);
    }

    /// Apply an editor flavour chosen from `/editor`, the picker, or a direct
    /// command. The prompt keeps its draft and cursor across the switch.
    pub(super) fn set_editor_flavour(&mut self, flavour: &'static str) {
        let plain = flavour == crate::tui::prefs::EDITOR_PLAIN;
        self.input.set_plain(plain);
        self.focus = Focus::Input;
        self.status = if plain {
            "editor: plain — Enter sends, Shift/Alt-Enter adds a line".into()
        } else {
            "editor: vim — Esc leaves insert mode".into()
        };
    }

    /// Advance the focused session through
    /// `Chat → Plan → Build → Auto → Full`. `delta` is +1 for Tab and -1 for
    /// Shift-Tab, so the reverse walk is
    /// `Build → Plan → Chat → Full → Auto`. Update locally first so rapid presses
    /// keep moving before the daemon round-trip lands; the session event
    /// reconciles the final state.
    pub(super) fn cycle_mode(&mut self, delta: isize, tx: &UnboundedSender<Command>) {
        const MODES: [SessionMode; 5] = [
            SessionMode::Chat,
            SessionMode::Plan,
            SessionMode::Build,
            SessionMode::Auto,
            SessionMode::Full,
        ];
        let Some(view) = self.focused_view_mut() else {
            self.status = "attach a session first".into();
            return;
        };
        let session_id = view.session.id.clone();
        let current = MODES
            .iter()
            .position(|mode| *mode == view.session.mode)
            .unwrap_or(1);
        let next = MODES[(current as isize + delta).rem_euclid(MODES.len() as isize) as usize];
        view.session.mode = next;
        let _ = tx.send(Command::SetMode {
            session_id,
            mode: next,
            temporary: false,
        });
    }

    /// Tab cycles forward; Shift-Tab reverses in the host.
    pub(super) fn toggle_mode(&mut self, tx: &UnboundedSender<Command>) {
        self.cycle_mode(1, tx);
    }

    /// Session indices shown in the session list and the global picker.
    ///
    /// Subagents live inside their parent's transcript, so they stay out. A
    /// coordinator is an ordinary session: it belongs in the list, it can be
    /// found by name, and it opens in a pane like any other. Only its badge
    /// differs.
    pub(super) fn visible_session_indices(&self) -> Vec<usize> {
        self.sessions
            .iter()
            .enumerate()
            .filter(|(_, session)| !session.is_agent())
            .map(|(index, _)| index)
            .collect()
    }

    #[cfg(test)]
    pub(super) fn filtered_sessions(&self) -> Vec<usize> {
        self.filtered_sessions_scored().0
    }

    pub(super) fn filtered_sessions_scored(&self) -> (Vec<usize>, Vec<i32>) {
        let Some(picker) = &self.picker else {
            return (Vec::new(), Vec::new());
        };
        let (_, query) = picker_query_parts(PickerKind::Sessions, &picker.query);
        let scope = picker.scope.as_deref();
        let in_scope = |session: &Session| {
            scope.is_none_or(|root| self.session_project_root(session).as_path() == root)
        };
        let candidates = self.visible_session_indices();
        if query.is_empty() {
            let mut visible: Vec<usize> = candidates
                .into_iter()
                .filter(|&index| in_scope(&self.sessions[index]))
                .collect();
            // A project drill-down leads with its coordinator, then orders the
            // rest newest first like `/projects`.
            if scope.is_some() {
                visible.sort_by(|a, b| {
                    self.sessions[*b]
                        .is_coordinator()
                        .cmp(&self.sessions[*a].is_coordinator())
                        .then_with(|| {
                            self.sessions[*b]
                                .updated_at
                                .cmp(&self.sessions[*a].updated_at)
                        })
                        .then_with(|| self.sessions[*a].name.cmp(&self.sessions[*b].name))
                        .then_with(|| self.sessions[*a].id.cmp(&self.sessions[*b].id))
                });
            }
            let scores = vec![0; self.sessions.len()];
            return (visible, scores);
        }
        let mut hits: Vec<(i32, usize)> = candidates
            .into_iter()
            .filter_map(|index| {
                let session = &self.sessions[index];
                if !in_scope(session) {
                    return None;
                }
                let haystack = format!("{} {} {}", session.name, session.id, session.cwd.display())
                    .to_lowercase();
                fuzzy_score(&query, &haystack).map(|score| (score, index))
            })
            .collect();
        hits.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        let mut scores = vec![0; self.sessions.len()];
        let rows = hits
            .iter()
            .map(|(score, index)| {
                scores[*index] = *score;
                *index
            })
            .collect();
        (rows, scores)
    }

    /// Visible sessions grouped by working directory. Groups follow the newest
    /// session in each directory (desc); rows inside a group also follow
    /// `updated_at` desc, so `/projects` opens on the most recently used work.
    pub(super) fn project_groups(&self) -> Vec<ProjectGroup> {
        let mut grouped: std::collections::BTreeMap<std::path::PathBuf, Vec<usize>> =
            std::collections::BTreeMap::new();
        for index in self.visible_session_indices() {
            grouped
                .entry(self.session_project_root(&self.sessions[index]))
                .or_default()
                .push(index);
        }
        let mut groups: Vec<ProjectGroup> = grouped
            .into_iter()
            .map(|(cwd, mut sessions)| {
                sessions.sort_by(|a, b| {
                    self.sessions[*b]
                        .updated_at
                        .cmp(&self.sessions[*a].updated_at)
                        .then_with(|| self.sessions[*a].name.cmp(&self.sessions[*b].name))
                        .then_with(|| self.sessions[*a].id.cmp(&self.sessions[*b].id))
                });
                let latest = sessions
                    .first()
                    .map(|&index| self.sessions[index].updated_at)
                    .unwrap_or_default();
                ProjectGroup {
                    cwd,
                    sessions,
                    latest,
                }
            })
            .collect();
        groups.sort_by(|a, b| b.latest.cmp(&a.latest).then_with(|| a.cwd.cmp(&b.cwd)));
        groups
    }

    /// The project root a session belongs to. Sessions the daemon has not
    /// assigned to a project (including every session on a daemon that
    /// predates projects) fall back to their working directory, so `/projects`
    /// keeps working without project rows.
    pub(super) fn session_project_root(&self, session: &Session) -> std::path::PathBuf {
        session
            .project_id
            .as_deref()
            .and_then(|id| self.projects.iter().find(|project| project.id == id))
            .map(|project| std::path::PathBuf::from(&project.root))
            .unwrap_or_else(|| session.cwd.clone())
    }

    /// One row per project, newest project first. The row value is the cwd;
    /// the preview lists that project's sessions so the right pane explains
    /// what Enter will drill into.
    pub(super) fn project_picker_items(&self) -> Vec<PickerItem> {
        self.project_groups()
            .iter()
            .map(|group| {
                let count = group.sessions.len();
                // The daemon's counts describe the project, including sessions
                // and tasks this client has not opened. A row that only counted
                // local sessions would under-report a project worked on from
                // another terminal.
                let counts = self
                    .projects
                    .iter()
                    .find(|project| project.root == group.cwd.to_string_lossy())
                    .and_then(|project| {
                        self.project_counts
                            .iter()
                            .find(|counts| counts.project_id == project.id)
                    });
                let mut detail = format!(
                    "{count} session{} · {}",
                    if count == 1 { "" } else { "s" },
                    relative_age(group.latest)
                );
                if let Some(counts) = counts {
                    if counts.running > 0 {
                        detail.push_str(&format!(" · {} running", counts.running));
                    }
                    if counts.queued > 0 {
                        detail.push_str(&format!(" · {} queued", counts.queued));
                    }
                    if counts.attention > 0 {
                        detail.push_str(&format!(
                            " · {}{}",
                            glyphs::current().warning,
                            counts.attention
                        ));
                    }
                }
                let mut preview = vec![
                    group.cwd.display().to_string(),
                    String::new(),
                    format!("{count} session{}", if count == 1 { "" } else { "s" }),
                ];
                if let Some(counts) = counts {
                    preview.push(format!(
                        "{} task{} · {} running · {} queued · {} waiting on you",
                        counts.running + counts.queued,
                        if counts.running + counts.queued == 1 {
                            ""
                        } else {
                            "s"
                        },
                        counts.running,
                        counts.queued,
                        counts.attention,
                    ));
                }
                preview.push(String::new());
                for &index in &group.sessions {
                    let session = &self.sessions[index];
                    let role = if session.is_coordinator() {
                        "coordinator"
                    } else {
                        "session"
                    };
                    preview.push(format!(
                        "{}  {}  {}  {}  {}",
                        session.status.symbol(),
                        session.name,
                        short_id(&session.id),
                        relative_age(session.updated_at),
                        role,
                    ));
                }
                PickerItem::new(group.cwd.to_string_lossy())
                    .with_label(group.cwd.display().to_string())
                    .with_detail(detail)
                    .with_preview(preview.join("\n"))
            })
            .collect()
    }

    /// One row per project coordinator, ordered by project name. The row value
    /// is the project id; the preview is built from the cached `task.list`
    /// board, so the picker never keeps a second version of the task state.
    pub(super) fn coordinator_picker_items(&self) -> Vec<PickerItem> {
        let mut projects: Vec<&eix_core::Project> = self.projects.iter().collect();
        projects.sort_by(|a, b| {
            a.name
                .to_lowercase()
                .cmp(&b.name.to_lowercase())
                .then_with(|| a.id.cmp(&b.id))
        });
        projects
            .into_iter()
            .map(|project| {
                let state = match project.coordinator_id.as_deref() {
                    Some(id) => match self.sessions.iter().find(|session| session.id == id) {
                        Some(session) => {
                            format!("{} · {}", short_id(id), session.status.as_str())
                        }
                        None => format!("{} · not listed", short_id(id)),
                    },
                    None => "no coordinator yet · Enter creates one".to_string(),
                };
                let detail = match self.project_boards.get(&project.id) {
                    Some(board) if !board.tasks.is_empty() => {
                        format!("{state} · {} task(s)", board.tasks.len())
                    }
                    _ => state,
                };
                PickerItem::new(project.id.clone())
                    .with_label(project.name.clone())
                    .with_detail(detail)
                    .with_preview(self.coordinator_preview(project))
            })
            .collect()
    }

    /// Right-pane text for one coordinator row: its identity, its board counts
    /// and the newest task, all from data the client already holds.
    fn coordinator_preview(&self, project: &eix_core::Project) -> String {
        let mut lines = vec![project.name.clone(), project.root.clone(), String::new()];
        match project.coordinator_id.as_deref() {
            Some(id) => {
                let state = self
                    .sessions
                    .iter()
                    .find(|session| session.id == id)
                    .map(|session| session.status.as_str())
                    .unwrap_or("not listed");
                lines.push(format!("coordinator  {} ({state})", short_id(id)));
            }
            None => {
                lines.push("coordinator  none yet".into());
                lines.push("Enter        create one and open it".into());
            }
        }
        match self.project_boards.get(&project.id) {
            Some(board) => {
                let count = |state: eix_core::TaskState| {
                    board
                        .tasks
                        .iter()
                        .filter(|task| task.state == state)
                        .count()
                };
                lines.push(format!(
                    "tasks        {} · {} queued · {} running · {} done · {} failed · {} cancelled",
                    board.tasks.len(),
                    count(eix_core::TaskState::Queued),
                    count(eix_core::TaskState::Running),
                    count(eix_core::TaskState::Done),
                    count(eix_core::TaskState::Failed),
                    count(eix_core::TaskState::Cancelled),
                ));
                match board.tasks.iter().max_by_key(|task| task.created_at) {
                    Some(task) => lines.push(format!(
                        "latest       {} [{}]",
                        task.title,
                        task.state.as_str()
                    )),
                    None => lines.push("latest       (no tasks yet)".into()),
                }
            }
            None => lines.push("tasks        (loading…)".into()),
        }
        lines.join("\n")
    }

    pub(super) fn create_session(&mut self, tx: &UnboundedSender<Command>, worktree: Option<bool>) {
        self.create_session_in(tx, worktree, None, None);
    }

    /// Create a session on the focused session's workspace. If it already runs
    /// in a worktree the new session shares that worktree; otherwise it shares
    /// the plain workspace. `<Space>n` never creates a new worktree — that is
    /// what `/new-worktree` is for.
    pub(super) fn new_session(&mut self, tx: &UnboundedSender<Command>) {
        let cwd = self.focused_view().map(|view| view.session.cwd.clone());
        self.create_session_in(tx, Some(false), cwd, None);
    }

    /// Move the focused session into a new worktree. A session can only own
    /// one worktree; when it already has one, leave everything untouched and
    /// surface the reason in the top-right toast.
    pub(super) fn new_worktree(&mut self, tx: &UnboundedSender<Command>, name: Option<String>) {
        let Some(session) = self.focused_view().map(|view| view.session.clone()) else {
            let message = "attach a session first";
            self.status = message.into();
            self.push_toast(message.into(), ToastTone::Warning, WARNING_TOAST_DISPLAY);
            return;
        };
        if session.has_worktree() {
            let message = "this session already has a worktree";
            self.error = None;
            self.status = message.into();
            self.push_toast(message.into(), ToastTone::Warning, WARNING_TOAST_DISPLAY);
            return;
        }
        if session.status.is_busy() {
            let message = "wait for the turn to finish before creating a worktree";
            self.error = None;
            self.status = message.into();
            self.push_toast(message.into(), ToastTone::Warning, WARNING_TOAST_DISPLAY);
            return;
        }
        self.error = None;
        self.status = "creating worktree…".into();
        let _ = tx.send(Command::CreateWorktree {
            session_id: session.id,
            name,
        });
    }

    /// Create a session and open it in a new pane. `cwd`/`name` default to the
    /// TUI's launch directory / a generated name.
    pub(super) fn create_session_in(
        &mut self,
        tx: &UnboundedSender<Command>,
        worktree: Option<bool>,
        cwd: Option<std::path::PathBuf>,
        name: Option<String>,
    ) {
        if self.creating {
            return;
        }
        self.creating = true;
        self.error = None;
        self.status = if worktree == Some(true) {
            "creating session in a new worktree…".into()
        } else {
            "creating session…".into()
        };
        let _ = tx.send(Command::Create {
            worktree,
            cwd,
            name,
            model: self.default_model.clone(),
            agent: self.default_agent.clone(),
            mode: self.default_mode.clone(),
        });
    }

    pub(super) fn submit(&mut self, tx: &UnboundedSender<Command>) {
        let text = self.input.text();
        if text.trim_start().starts_with('/') && self.handle_prompt_command(&text, tx) {
            return;
        }
        if text.trim().is_empty() && self.pending_images.is_empty() {
            return;
        }
        let images = std::mem::take(&mut self.pending_images);
        // A draft can delete an `[image N]` placeholder with normal editing;
        // only the attachments its text still names travel with the prompt.
        // Without any placeholder every attachment is sent, as before.
        let images = event::referenced_images(&text, images);
        let Some(session_id) = self.focused_session_id() else {
            self.pending_images = images;
            self.status = "no session yet".into();
            return;
        };
        if let Some(command) = text.trim_start().strip_prefix('!') {
            self.pending_images = images;
            let command = command.trim();
            if command.is_empty() {
                self.status = "usage: !<shell command>".into();
                return;
            }
            self.input.clear();
            self.input.enter_insert();
            self.last_saved_draft.clear();
            self.reset_history();
            self.error = None;
            let _ = tx.send(Command::RunShell {
                session_id: session_id.clone(),
                command: command.to_string(),
                insert_output: false,
            });
            let _ = tx.send(Command::DraftSet {
                session_id,
                text: String::new(),
            });
            self.status = "running shell command…".into();
            return;
        }
        // A prompt typed while another submit is still in flight waits in the
        // local buffer so the single pending-submit state is not clobbered;
        // `tick` sends it as soon as that request finishes. Otherwise submit
        // right away: if the session is running, the daemon queues the prompt
        // to steer the active turn at its next step instead of holding it
        // until the turn goes idle.
        if self.submitting {
            if !images.is_empty() {
                self.pending_images = images;
                self.status = "wait for the running turn before sending images".into();
                return;
            }
            self.enqueue(session_id, &text, tx);
            return;
        }
        self.reset_history();
        self.send_prompt(&session_id, &text, tx, true, images);
    }

    /// Send a prompt to a specific session. `from_prompt` means it came from
    /// the focused prompt (restore the draft if it fails); queued prompts are
    /// put back at the head of their queue instead.
    pub(super) fn send_prompt(
        &mut self,
        session_id: &str,
        text: &str,
        tx: &UnboundedSender<Command>,
        from_prompt: bool,
        images: Vec<String>,
    ) {
        // A fresh submit starts a new turn, so prompts an earlier cancel
        // discarded no longer need their struck-through rows.
        self.clear_cancelled(session_id);
        self.submitting = true;
        self.submitting_session = Some(session_id.to_string());
        let baseline = self
            .views
            .iter()
            .find(|view| view.session.id == session_id)
            .and_then(|view| view.events.iter().map(|event| event.seq).max())
            .unwrap_or(0);
        self.submitting_seq = Some((session_id.to_string(), baseline));
        self.error = None;
        if from_prompt {
            self.pending_prompt = Some(text.to_string());
            self.pending_draft = Some((session_id.to_string(), text.to_string()));
            self.inflight_images = images.clone();
            self.status = "sending…".into();
        } else {
            self.queued_inflight = Some((session_id.to_string(), text.to_string()));
            self.status = "sending queued prompt…".into();
        }
        let _ = tx.send(Command::Submit {
            session_id: session_id.to_string(),
            text: text.to_string(),
            images,
        });
    }

    /// Buffer a prompt locally while another submit is in flight. The prompt
    /// box is cleared so the user can keep typing the next one.
    pub(super) fn enqueue(
        &mut self,
        session_id: String,
        text: &str,
        tx: &UnboundedSender<Command>,
    ) {
        let queue = self.queues.entry(session_id.clone()).or_default();
        queue.push(transcript::QueuedPrompt {
            text: text.to_string(),
            cancelled: false,
            accepted: false,
        });
        let pending = queue.iter().filter(|prompt| !prompt.cancelled).count();
        let insert = self.input.mode() == Mode::Insert;
        self.input.clear();
        if insert {
            self.input.enter_insert();
        }
        self.last_saved_draft.clear();
        self.reset_history();
        self.error = None;
        let _ = tx.send(Command::DraftSet {
            session_id,
            text: String::new(),
        });
        self.status = format!("queued · {pending} prompt(s) waiting");
    }

    /// Show a prompt the daemon accepted into its steering queue. Rows already
    /// accepted stay ahead of local prompts still waiting for their submit.
    pub(super) fn accept_queued_prompt(&mut self, session_id: &str, text: &str) {
        let queue = self.queues.entry(session_id.to_string()).or_default();
        let index = queue
            .iter()
            .position(|prompt| !prompt.accepted)
            .unwrap_or(queue.len());
        queue.insert(
            index,
            transcript::QueuedPrompt {
                text: text.to_string(),
                cancelled: false,
                accepted: true,
            },
        );
    }

    /// A user message landed in the transcript, so its daemon-accepted queued
    /// row has been delivered and should no longer sit under the live turn.
    /// Locally buffered rows stay put until their own submit settles.
    pub(super) fn resolve_queued_prompt(&mut self, session_id: &str, text: &str) {
        let text = text.trim();
        let Some(queue) = self.queues.get_mut(session_id) else {
            return;
        };
        if let Some(index) = queue
            .iter()
            .position(|prompt| prompt.accepted && prompt.text.trim() == text)
        {
            queue.remove(index);
        }
        if queue.is_empty() {
            self.queues.remove(session_id);
        }
    }

    /// The daemon reported a queued prompt failed to start. Drop the oldest
    /// accepted row so it does not linger as if it were still pending.
    pub(super) fn fail_queued_prompt(&mut self, session_id: &str) {
        let Some(queue) = self.queues.get_mut(session_id) else {
            return;
        };
        if let Some(index) = queue.iter().position(|prompt| prompt.accepted) {
            queue.remove(index);
        }
        if queue.is_empty() {
            self.queues.remove(session_id);
        }
    }

    /// Cancelling a session drops the daemon queue; strike its accepted rows
    /// through until the next turn replaces them.
    pub(super) fn cancel_accepted_prompts(&mut self, session_id: &str) {
        if let Some(queue) = self.queues.get_mut(session_id) {
            for prompt in queue.iter_mut().filter(|prompt| prompt.accepted) {
                prompt.cancelled = true;
            }
        }
    }

    /// Drain at most one buffered prompt once no other submit is in flight. It
    /// is sent even while its session is running, where the daemon steers the
    /// active turn with it; entries a cancel discarded are skipped for good.
    pub(super) fn flush_queues(&mut self, tx: &UnboundedSender<Command>) {
        if self.submitting {
            return;
        }
        let Some(session_id) = self
            .queues
            .iter()
            .find(|(_, queue)| {
                queue
                    .iter()
                    .any(|prompt| !prompt.cancelled && !prompt.accepted)
            })
            .map(|(id, _)| id.clone())
        else {
            return;
        };
        let Some(index) = self.queues.get(&session_id).and_then(|queue| {
            queue
                .iter()
                .position(|prompt| !prompt.cancelled && !prompt.accepted)
        }) else {
            return;
        };
        let Some(queue) = self.queues.get_mut(&session_id) else {
            return;
        };
        let text = queue.remove(index).text;
        self.send_prompt(&session_id, &text, tx, false, Vec::new());
    }

    pub(super) fn queue_len(&self, session_id: &str) -> usize {
        self.queues
            .get(session_id)
            .map(|queue| queue.iter().filter(|prompt| !prompt.cancelled).count())
            .unwrap_or(0)
    }

    /// Remove one queued prompt and return its text plus whether a cancel had
    /// discarded it. The caller puts it back into the prompt so the user can
    /// edit or resend it, including rows a cancel struck through.
    pub(super) fn take_queued(&mut self, session_id: &str, index: usize) -> Option<(String, bool)> {
        let queue = self.queues.get_mut(session_id)?;
        let prompt = queue.get(index)?;
        // A prompt already accepted by the daemon cannot be recalled by
        // deleting a local row: the daemon would still run it.
        if prompt.accepted {
            return None;
        }
        let prompt = (prompt.text.clone(), prompt.cancelled);
        queue.remove(index);
        if queue.is_empty() {
            self.queues.remove(session_id);
        }
        Some(prompt)
    }

    /// Cancel discards everything parked behind `session_id`. The texts stay in
    /// the queue (struck through) so the pane can show what was dropped, but
    /// `flush_queues` never sends them. Returns how many were discarded.
    pub(super) fn discard_queue(&mut self, session_id: &str) -> usize {
        let mut dropped = 0;
        if let Some(queue) = self.queues.get_mut(session_id) {
            for prompt in queue.iter_mut() {
                if !prompt.cancelled {
                    prompt.cancelled = true;
                    dropped += 1;
                }
            }
        }
        // A prompt already handed to the daemon (the busy race) is in the
        // daemon queue; the cancel request drops it there. Mirror it here so
        // the "already running" error cannot put it back after the cancel.
        let inflight = match self.queued_inflight.take() {
            Some((id, text)) if id == session_id => Some(text),
            other => {
                self.queued_inflight = other;
                None
            }
        };
        if let Some(text) = inflight {
            self.queues
                .entry(session_id.to_string())
                .or_default()
                .insert(
                    0,
                    transcript::QueuedPrompt {
                        text,
                        cancelled: true,
                        accepted: false,
                    },
                );
            dropped += 1;
        }
        dropped
    }

    /// Forget the prompts a cancel discarded. A new turn replaces them, so the
    /// struck-through rows do not linger under it.
    pub(super) fn clear_cancelled(&mut self, session_id: &str) {
        let Some(queue) = self.queues.get_mut(session_id) else {
            return;
        };
        queue.retain(|prompt| !prompt.cancelled);
        if queue.is_empty() {
            self.queues.remove(session_id);
        }
    }

    /// Schedule an interrupted turn for automatic continuation. The session
    /// is only queued once per TUI run so a failed submit cannot retry forever.
    pub(super) fn queue_resume(&mut self, session_id: &str) {
        if self.resumed_sessions.insert(session_id.to_string()) {
            self.pending_resumes.push_back(session_id.to_string());
        }
    }

    /// Continue one interrupted turn per tick, once no other submit is in
    /// flight. A live session is left alone: the daemon survived and the
    /// attach stream already resumes it.
    pub(super) fn flush_resumes(&mut self, tx: &UnboundedSender<Command>) {
        if self.submitting || self.pending_resumes.is_empty() {
            return;
        }
        let Some(session_id) = self.pending_resumes.pop_front() else {
            return;
        };
        if self.session_busy(&session_id) {
            return;
        }
        self.submitting = true;
        self.submitting_session = Some(session_id.clone());
        self.status = "resuming interrupted turn…".into();
        let _ = tx.send(Command::Submit {
            session_id,
            text: RESUME_PROMPT.to_string(),
            images: Vec::new(),
        });
    }

    pub(super) fn session_busy(&self, session_id: &str) -> bool {
        self.submitting_session.as_deref() == Some(session_id)
            || self
                .views
                .iter()
                .find(|view| view.session.id == session_id)
                .is_some_and(|view| view.session.status.is_busy())
    }

    pub(super) fn focused_session_id(&self) -> Option<String> {
        self.focused_view().map(|view| view.session.id.clone())
    }

    /// Persist the (cleared) draft and quit the whole TUI. Open sessions stay
    /// alive in the daemon; `/close` is the command that closes a session pane.
    pub(super) fn exit_session(&mut self, tx: &UnboundedSender<Command>) {
        if let Some(view) = self.focused_view() {
            let session_id = view.session.id.clone();
            let name = view.session.name.clone();
            // Do not persist the command line itself as the next draft.
            self.input.clear();
            self.last_saved_draft.clear();
            let _ = tx.send(Command::DraftSet {
                session_id,
                text: String::new(),
            });
            self.status = format!("saved {name} · quitting");
        }
        self.should_quit = true;
    }

    /// Close the focused session pane. Closing the last pane leaves the client
    /// with nothing to render, so it also quits the TUI.
    pub(super) fn close_session(&mut self, tx: &UnboundedSender<Command>) {
        let Some(view) = self.focused_view() else {
            return;
        };
        let session_id = view.session.id.clone();
        let name = view.session.name.clone();
        // Do not persist the command line itself as the next draft.
        self.input.clear();
        self.last_saved_draft.clear();
        let _ = tx.send(Command::DraftSet {
            session_id,
            text: String::new(),
        });
        if self.views.len() <= 1 {
            self.status = format!("saved {name} · quitting");
            self.clear_active_on_quit = true;
            self.should_quit = true;
            return;
        }
        if let Some(session_id) = self.close_focused_pane() {
            self.cleanup_created_session(&session_id, tx);
        }
        self.status = format!("{name} saved · pane closed");
    }

    /// Quit from the `:` command line. Unlike `/q`, the prompt holds a real
    /// draft rather than the command text, so persist it first.
    pub(super) fn quit_preserving_draft(&mut self, tx: &UnboundedSender<Command>) {
        let name = self.focused_view().map(|view| view.session.name.clone());
        self.save_draft_now(tx);
        self.status = match name {
            Some(name) => format!("saved {name} · quitting"),
            None => "quitting".into(),
        };
        self.should_quit = true;
    }

    /// Close the focused pane from the `:` command line without treating the
    /// prompt as command text. The next pane loads its own draft normally.
    pub(super) fn close_preserving_draft(&mut self, tx: &UnboundedSender<Command>) {
        let Some(view) = self.focused_view() else {
            return;
        };
        let name = view.session.name.clone();
        if self.draft_loading.is_some() {
            self.status = "draft still loading…".into();
            return;
        }
        self.save_draft_now(tx);
        if self.views.len() <= 1 {
            self.status = format!("saved {name} · quitting");
            self.clear_active_on_quit = true;
            self.should_quit = true;
            return;
        }
        self.input.clear();
        self.last_saved_draft.clear();
        self.input_session = None;
        if let Some(session_id) = self.close_focused_pane() {
            self.cleanup_created_session(&session_id, tx);
        }
        self.sync_draft(tx);
        self.status = format!("{name} saved · pane closed");
    }

    pub(super) fn focused_view(&self) -> Option<&SessionView> {
        self.views.get(self.focused)
    }

    pub(super) fn focused_view_mut(&mut self) -> Option<&mut SessionView> {
        let index = self.focused;
        self.views.get_mut(index)
    }

    /// A pane needs attention when its session is blocked and the pane is not
    /// focused. This is derived from the session status and any pending
    /// approval/patch instead of a one-shot flag, so switching away from a
    /// pending card still marks it.
    pub(super) fn pane_needs_attention(&self, index: usize) -> bool {
        index != self.focused
            && self.views.get(index).is_some_and(|view| {
                view.session.status.needs_attention()
                    || self.approvals.contains_key(&view.session.id)
            })
    }

    pub(super) fn attention_count(&self) -> usize {
        (0..self.views.len())
            .filter(|index| self.pane_needs_attention(*index))
            .count()
    }

    pub(super) fn focus_next_attention(&mut self) {
        let len = self.views.len();
        for offset in 1..len {
            let index = (self.focused + offset) % len;
            if self.views[index].session.status.needs_attention()
                || self.approvals.contains_key(&self.views[index].session.id)
            {
                self.focus_pane(index);
                let name = self.views[index].session.name.clone();
                self.status = format!("attention: {name}");
                return;
            }
        }
        self.status = if self.focused_view().is_some_and(|view| {
            view.session.status.needs_attention() || self.approvals.contains_key(&view.session.id)
        }) {
            "the focused pane needs attention".into()
        } else {
            "nothing needs attention".into()
        };
    }

    pub(super) fn open_session(&self, session_id: &str) -> Option<usize> {
        self.views
            .iter()
            .position(|view| view.session.id == session_id)
    }

    pub(super) fn focus_pane(&mut self, index: usize) {
        if index >= self.views.len() {
            return;
        }
        self.focused = index;
        self.sync_selected_to_focus();
        let unit = if self.layout == PaneLayout::Tabby {
            "tab"
        } else {
            "pane"
        };
        self.status = format!("{unit} {}/{} focused", index + 1, self.views.len());
    }

    pub(super) fn sync_selected_to_focus(&mut self) {
        if let Some(view) = self.focused_view() {
            if view.session.is_agent() {
                return;
            }
            if let Some(index) = self.find_session(&view.session.id) {
                self.selected = index;
            }
        }
    }

    pub(super) fn set_layout(&mut self, layout: PaneLayout) {
        if !self.layout_order.contains(&layout) {
            self.status = format!("layout {} is disabled", layout.label());
            return;
        }
        self.layout = layout;
        let status = format!("layout: {}", layout.label());
        self.status.clone_from(&status);
        self.push_toast(status, ToastTone::Success, LAYOUT_TOAST_DISPLAY);
    }

    /// Apply `[layout] enabled`: the list is both the enabled set and the
    /// order `Space l` walks. Unknown names are ignored with a config warning;
    /// an empty (or all-unknown) list keeps every layout in the default order.
    pub(crate) fn set_layout_order(&mut self, names: &[String]) {
        let mut order = Vec::new();
        let mut unknown = Vec::new();
        for name in names {
            match PaneLayout::from_name(name) {
                Some(layout) => {
                    if !order.contains(&layout) {
                        order.push(layout);
                    }
                }
                None => unknown.push(name.trim().to_string()),
            }
        }
        if !unknown.is_empty() {
            let message = format!(
                "[layout] enabled: ignoring unknown layout(s): {}",
                unknown.join(", ")
            );
            if let Some(existing) = self.config_problem.as_mut() {
                existing.push_str("\n\n");
                existing.push_str(&message);
                self.status = "config warning".into();
            } else {
                self.report_config_problem(message, false);
            }
        }
        if order.is_empty() {
            order = PaneLayout::default_order();
        }
        self.layout_order = order;
        // No saved workspace has been applied yet on a fresh start, so the
        // first enabled layout is the startup default. Once a saved layout is
        // restored, `layout_restored` is set and this stops overriding it.
        if !self.layout_restored || !self.layout_order.contains(&self.layout) {
            self.layout = self.layout_order[0];
        }
    }

    /// `Space l`: walk the configured layout order.
    pub(super) fn cycle_layout(&mut self) {
        let next = match self
            .layout_order
            .iter()
            .position(|layout| *layout == self.layout)
        {
            Some(index) => self.layout_order[(index + 1) % self.layout_order.len()],
            None => self.layout_order[0],
        };
        self.set_layout(next);
    }

    /// Focus the Nth open session (`Ctrl-1` is the first pane). In tabby
    /// layout the focused session is also the active tab.
    pub(super) fn focus_tab(&mut self, index: usize) {
        if index >= self.views.len() {
            self.status = format!("session {} is not open", index + 1);
            return;
        }
        self.focus_pane(index);
    }

    /// Jump focus to an open session without changing the pane order.
    pub(super) fn jump_to_session(&mut self, session_id: &str) -> bool {
        let Some(index) = self.open_session(session_id) else {
            return false;
        };
        self.focus_pane(index);
        true
    }

    pub(super) fn cycle_pane(&mut self, delta: isize) {
        if self.views.len() < 2 {
            return;
        }
        let len = self.views.len() as isize;
        let next = (self.focused as isize + delta).rem_euclid(len) as usize;
        self.focus_pane(next);
    }

    /// Move the focused pane's session to the first slot while keeping the
    /// same session focused. Bound to Enter in normal/transcript mode.
    pub(super) fn promote_focused_session(&mut self) {
        if self.focused == 0 || self.views.len() < 2 {
            return;
        }
        let view = self.views.remove(self.focused);
        let name = view.session.name.clone();
        self.views.insert(0, view);
        self.focused = 0;
        self.sync_selected_to_focus();
        self.status = format!("{name} promoted to first");
    }

    pub(super) fn close_focused_pane(&mut self) -> Option<String> {
        if self.views.len() <= 1 {
            self.status = "cannot close the last pane".into();
            return None;
        }
        let removed = self.close_pane(self.focused);
        if removed.is_some() {
            self.status = "pane closed".into();
        }
        removed
    }

    /// Close the pane at `index` without moving focus to a different session
    /// unless that pane was the focused one. The coordinator's worker tiles use
    /// this to toggle a worker pane without disturbing the pane being read.
    pub(super) fn close_pane(&mut self, index: usize) -> Option<String> {
        if self.views.len() <= 1 || index >= self.views.len() {
            return None;
        }
        let removed = self.views.remove(index);
        if self.focused > index {
            self.focused -= 1;
        } else if self.focused == index {
            self.focused = self.focused.min(self.views.len().saturating_sub(1));
        }
        self.sync_selected_to_focus();
        Some(removed.session.id)
    }

    pub(super) fn cycle_session(&mut self, delta: isize, tx: &UnboundedSender<Command>) {
        let visible = self.visible_session_indices();
        if visible.is_empty() {
            return;
        }
        let current = visible
            .iter()
            .position(|&index| index == self.selected)
            .unwrap_or_else(|| {
                visible
                    .iter()
                    .position(|&index| index > self.selected)
                    .unwrap_or(0)
            });
        let len = visible.len() as isize;
        let next = visible[(current as isize + delta).rem_euclid(len) as usize];
        self.select_session(next, tx);
    }

    pub(super) fn select_session(&mut self, index: usize, tx: &UnboundedSender<Command>) {
        if self.sessions.is_empty() {
            return;
        }
        let index = index.min(self.sessions.len() - 1);
        if !self.sessions[index].is_agent() {
            self.selected = index;
        }
        let id = self.sessions[index].id.clone();
        if self.jump_to_session(&id) {
            self.focus = Focus::Input;
            self.status = "focused open pane".into();
            return;
        }
        let slot = if self.views.is_empty() {
            AttachSlot::New
        } else {
            AttachSlot::Existing(self.focused)
        };
        self.pending_attach = Some(PendingAttach {
            session_id: id.clone(),
            slot,
        });
        self.error = None;
        self.status = "loading session…".into();
        self.focus = Focus::Input;
        let _ = tx.send(Command::Attach(id));
    }

    /// Focus the session's pane when it is already open, otherwise open it in
    /// a new pane. This is the single `Space o` / `/sessions` entry.
    pub(super) fn open_or_focus_session(&mut self, index: usize, tx: &UnboundedSender<Command>) {
        if self.sessions.is_empty() {
            return;
        }
        self.selected = index.min(self.sessions.len() - 1);
        let id = self.sessions[self.selected].id.clone();
        self.open_or_focus_session_id(id, tx);
    }

    /// `/project`: open the current project's coordinator as an ordinary pane.
    ///
    /// A coordinator *is* an ordinary session, so there is nothing special to
    /// draw for it: the command only has to find which session coordinates the
    /// project the user is looking at and open that one like any other.
    pub(super) fn open_project_coordinator(&mut self, tx: &UnboundedSender<Command>) {
        let session = self
            .focused_view()
            .map(|view| view.session.clone())
            .or_else(|| self.sessions.get(self.selected).cloned());
        let Some(session) = session else {
            self.status = "attach a session first".into();
            return;
        };
        let Some(project_id) = session.project_id.clone() else {
            self.status = "this session belongs to no project".into();
            return;
        };
        let coordinator = self
            .projects
            .iter()
            .find(|project| project.id == project_id)
            .and_then(|project| project.coordinator_id.clone());
        let Some(coordinator) = coordinator else {
            self.status = "this project has no coordinator yet".into();
            return;
        };
        self.open_or_focus_session_id(coordinator, tx);
    }

    /// Open or focus one session in a new pane. The subagent card uses the
    /// child session id directly because it is not listed in the picker.
    pub(super) fn open_or_focus_session_id(&mut self, id: String, tx: &UnboundedSender<Command>) {
        if let Some(open) = self.open_session(&id) {
            self.focused = open;
            self.status = "session is already open".into();
            return;
        }
        self.pending_attach = Some(PendingAttach {
            session_id: id.clone(),
            slot: AttachSlot::New,
        });
        self.error = None;
        self.status = "opening new pane…".into();
        let _ = tx.send(Command::Attach(id));
    }

    /// Open several picked sessions as new panes. The app only keeps one
    /// pending attach, so the first goes now and the rest drain from
    /// `attach_queue` as each response lands. Sessions already open are left
    /// alone instead of being duplicated.
    pub(super) fn open_sessions_in_panes(
        &mut self,
        ids: Vec<String>,
        tx: &UnboundedSender<Command>,
    ) {
        let mut queue: Vec<String> = Vec::new();
        for id in ids {
            if queue.contains(&id) {
                continue;
            }
            if self.open_session(&id).is_none() {
                queue.push(id);
            }
        }
        let Some(first) = queue.first().cloned() else {
            self.status = "picked sessions are already open".into();
            return;
        };
        self.attach_queue = queue[1..].to_vec();
        self.pending_attach = Some(PendingAttach {
            session_id: first.clone(),
            slot: AttachSlot::New,
        });
        self.error = None;
        self.status = format!("opening {} pane(s)…", queue.len());
        let _ = tx.send(Command::Attach(first));
    }

    /// Return from a subagent session to the main agent that spawned it.
    pub(super) fn back_to_parent(&mut self, tx: &UnboundedSender<Command>) {
        let Some(view) = self.focused_view() else {
            self.status = "attach a session first".into();
            return;
        };
        if !view.session.is_agent() {
            self.status = "current session has no parent agent".into();
            return;
        }
        let Some(parent_id) = view.session.parent_id.clone() else {
            self.status = "subagent has no parent session".into();
            return;
        };
        if self.open_session(&parent_id).is_some() {
            // The child pane is transient: returning to the parent closes it
            // instead of leaving a finished subagent beside the main session.
            if self.views.len() > 1 {
                self.close_focused_pane();
            }
            if let Some(index) = self.open_session(&parent_id) {
                self.focus_pane(index);
            }
            self.status = "parent agent focused".into();
            return;
        }
        self.pending_attach = Some(PendingAttach {
            session_id: parent_id.clone(),
            slot: AttachSlot::Existing(self.focused),
        });
        self.error = None;
        self.status = "opening parent agent…".into();
        self.focus = Focus::Input;
        let _ = tx.send(Command::Attach(parent_id));
    }

    pub(super) fn reselect_current(&mut self) {
        if let Some(view) = self.focused_view() {
            if !view.session.is_agent() {
                if let Some(index) = self.find_session(&view.session.id) {
                    self.selected = index;
                    return;
                }
            }
        }
        if let Some(pending) = &self.pending_attach {
            if let Some(index) = self.find_session(&pending.session_id) {
                if !self.sessions[index].is_agent() {
                    self.selected = index;
                }
                return;
            }
        }
        self.selected = self.selected.min(self.sessions.len().saturating_sub(1));
    }

    pub(super) fn find_session(&self, needle: &str) -> Option<usize> {
        if let Some(index) = self.sessions.iter().position(|s| s.id == needle) {
            return Some(index);
        }
        let matches: Vec<usize> = self
            .sessions
            .iter()
            .enumerate()
            .filter(|(_, s)| s.id.starts_with(needle))
            .map(|(index, _)| index)
            .collect();
        if matches.len() == 1 {
            Some(matches[0])
        } else {
            None
        }
    }

    pub(super) fn upsert_session(&mut self, session: Session, front: bool) {
        if let Some(existing) = self
            .sessions
            .iter_mut()
            .find(|existing| existing.id == session.id)
        {
            *existing = session;
        } else if front {
            self.sessions.insert(0, session);
        } else {
            self.sessions.push(session);
        }
    }

    pub(super) fn scroll_focused(&mut self, amount: isize) {
        let index = self.focused;
        // A pane pinned by an open approval or question card must stay on its
        // tail: scrolling up while the card waits would hide the decision the
        // turn is blocked on.
        let card_open = self
            .views
            .get(index)
            .is_some_and(|view| self.card_open_for(&view.session.id));
        // Pane borders omit the bottom row, so the transcript viewport is the
        // pane height minus its top border. This is only needed to detect the
        // tail; rendering still clamps the actual window.
        let inner_height = self
            .pane_areas
            .get(index)
            .map(|rect| rect.height.saturating_sub(1) as usize)
            .unwrap_or(0);
        let Some(view) = self.focused_view_mut() else {
            return;
        };
        let max_scroll = view.line_count.saturating_sub(inner_height);
        if amount < 0 {
            // Nothing above the tail to pause on: keep following so the next
            // streamed line still scrolls into view.
            if max_scroll == 0 {
                view.follow = true;
                view.scroll = 0;
                return;
            }
            // Start from the current tail even if new output arrived since the
            // last frame, so one wheel-up pauses one line above it.
            if view.follow {
                view.scroll = max_scroll;
            }
            if !card_open {
                view.follow = false;
            }
            // Scrolling up is an explicit request for older content, so allow
            // another page even if the previous page added very few lines.
            view.history_armed = true;
            view.scroll = view.scroll.saturating_sub(amount.unsigned_abs());
            return;
        }
        view.scroll = view.scroll.saturating_add(amount as usize).min(max_scroll);
        // Resume auto-follow once the viewport is back at (or just above) the
        // tail. A deliberate pause further up stays paused as output streams.
        if !card_open {
            view.follow = max_scroll.saturating_sub(view.scroll) <= FOLLOW_SNAP_LINES;
        }
        if view.follow {
            view.scroll = max_scroll;
        }
    }

    pub(super) fn model(&self) -> &str {
        self.focused_view()
            .and_then(|view| view.session.model.as_deref())
            .or_else(|| self.hello.as_ref().map(|hello| hello.model.as_str()))
            .unwrap_or("-")
    }

    /// Model id, provider and variant shown in the prompt header. The catalog
    /// supplies the raw API id so named providers do not repeat their routing
    /// prefix in front of the model name.
    pub(super) fn model_header_parts(&self) -> (String, String, Option<String>) {
        let selection = self.model();
        let (base, variant) = split_model_variant(selection);
        let variant = match variant {
            // `#none` is the reserved "no reasoning_effort" step in the
            // Ctrl-T cycle, so the footer omits the field entirely.
            Some("none") => None,
            Some(variant) => Some(variant.to_string()),
            // With no explicit variant the effective default is medium.
            None if !selection.is_empty() && selection != "-" => Some("medium".to_string()),
            None => None,
        };
        if let Some(info) = self.models.iter().find(|info| info.id == base) {
            return (
                info.display_id().to_string(),
                info.provider.clone(),
                variant,
            );
        }
        if let Some(rest) = base.strip_prefix("default/") {
            return (rest.to_string(), "default".to_string(), variant);
        }
        let provider = base
            .split_once('/')
            .map(|(provider, _)| provider.to_string())
            .unwrap_or_else(|| "default".to_string());
        (base.to_string(), provider, variant)
    }

    /// Cycle the focused session's reasoning strength:
    /// low → medium → high → low. A model without an explicit variant starts
    /// at the default medium, so the first step is high.
    pub(super) fn cycle_reasoning(&mut self, tx: &UnboundedSender<Command>) {
        let selection = self.model().to_string();
        let (_, current) = split_model_variant(&selection);
        let next = match current.unwrap_or("medium") {
            "low" => "medium",
            "medium" => "high",
            "high" => "low",
            // Older sessions may still carry the retired `#none` step.
            "none" => "low",
            _ => "low",
        };
        self.set_reasoning(next, tx);
    }

    /// Pin the focused session's reasoning strength. `medium` is the model's
    /// default, so it clears the `#variant` suffix instead of storing one.
    pub(super) fn set_reasoning(&mut self, effort: &str, tx: &UnboundedSender<Command>) -> bool {
        let Some(session_id) = self.focused_session_id() else {
            self.status = "effort: no session".into();
            return false;
        };
        let selection = self.model().to_string();
        if selection.is_empty() || selection == "-" {
            self.status = "effort: no model".into();
            return false;
        }
        let (base, _) = split_model_variant(&selection);
        let base = base.to_string();
        let effort = match effort {
            "low" | "medium" | "high" => effort,
            _ => {
                self.error = Some(format!(
                    "unknown effort {effort:?} · use low, medium or high"
                ));
                return false;
            }
        };
        let model = if effort == "medium" {
            base
        } else {
            format!("{base}#{effort}")
        };
        if let Some(view) = self
            .views
            .iter_mut()
            .find(|view| view.session.id == session_id)
        {
            view.session.model = Some(model.clone());
        }
        self.pending_leader = false;
        let _ = tx.send(Command::SetModel {
            session_id,
            model: Some(model),
        });
        true
    }
}

/// One working directory and its visible sessions, newest session first.
pub(super) struct ProjectGroup {
    pub(super) cwd: std::path::PathBuf,
    pub(super) sessions: Vec<usize>,
    pub(super) latest: i64,
}

/// Short "2m ago" style age for picker details. Old entries fall back to a
/// date instead of an unwieldy day count.
fn relative_age(ts: i64) -> String {
    if ts <= 0 {
        return "unknown".into();
    }
    let seconds = (chrono::Utc::now().timestamp_millis() - ts).max(0) / 1000;
    match seconds {
        0..=59 => "just now".into(),
        60..=3599 => format!("{}m ago", seconds / 60),
        3600..=86_399 => format!("{}h ago", seconds / 3600),
        86_400..=2_592_000 => format!("{}d ago", seconds / 86_400),
        _ => chrono::DateTime::from_timestamp_millis(ts)
            .map(|dt| {
                dt.with_timezone(&chrono::Local)
                    .format("%Y-%m-%d")
                    .to_string()
            })
            .unwrap_or_else(|| "unknown".into()),
    }
}
