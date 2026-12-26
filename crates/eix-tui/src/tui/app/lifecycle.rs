//! App construction, workspace restore, draft persistence, cleanup and one-shot take_* accessors.

use super::*;

impl App {
    /// Point pasted images at the data directory the daemon serves, so the
    /// daemon accepts them even when `EIX_DATA_DIR` is not exported.
    pub fn set_data_dir(&mut self, data_dir: &std::path::Path) {
        self.pasted_dir = data_dir.join("spill").join("pasted");
    }

    /// Whether the prompt uses plain editing instead of the Vim modal editor.
    pub(crate) fn plain_editor_pref(&self) -> bool {
        self.input.is_plain()
    }

    /// Apply the saved `/editor` choice. Called once at startup, before the
    /// first frame, so the prompt never flashes the wrong key map.
    pub(crate) fn set_plain_editor(&mut self, plain: bool) {
        self.input.set_plain(plain);
    }

    pub fn new(initial_session: Option<String>) -> Self {
        let compat = eix_core::CompatConfig::default();
        // Opening the prompt is not an edit: start in normal mode and let the
        // user enter insert mode with `i`, `a`, etc.
        let mut input = Editor::new();
        input.enter_normal();
        // No saved workspace yet, so the startup default is the first layout
        // `[layout] enabled` offers. `set_layout_order` replaces both when a
        // config is present.
        let layout_order = PaneLayout::default_order();
        Self {
            should_quit: false,
            exit_message: None,
            hello: None,
            subagent_concurrency: eix_core::DEFAULT_MAX_PARALLEL_SUBAGENTS,
            models: Vec::new(),
            model_warnings: Vec::new(),
            mcp_servers: Vec::new(),
            mcp_pending: HashMap::new(),
            mcp_confirmed: HashMap::new(),
            mcp_connecting: HashSet::new(),
            sessions: Vec::new(),
            projects: Vec::new(),
            project_counts: Vec::new(),
            project_boards: HashMap::new(),
            selected: 0,
            views: Vec::new(),
            focused: 0,
            layout: layout_order[0],
            layout_order,
            layout_restored: false,
            pending_attach: None,
            initial_session,
            launch_cwd: None,
            startup_coordinator: None,
            startup_coordinator_pending: false,
            restore_sessions: Vec::new(),
            restore_queue: Vec::new(),
            attach_queue: Vec::new(),
            restore_focused: None,
            clear_active_on_quit: false,
            initialized: false,
            creating: false,
            submitting: false,
            pending_prompt: None,
            input,
            focus: Focus::Input,
            picker: None,
            picker_query_due: false,
            help: false,
            help_scope: None,
            help_query: String::new(),
            help_selected: 0,
            pending_rewind: None,
            pending_message_seq: None,
            created_sessions: HashSet::new(),
            pending_images: Vec::new(),
            pasted_dir: eix_core::config::spill_dir().join("pasted"),
            inflight_images: Vec::new(),
            pending_leader: false,
            leader_status_backup: None,
            pending_clipboard: None,
            toasts: Vec::new(),
            last_seen_status: "connecting…".into(),
            pending_history: None,
            pane_areas: Vec::new(),
            worker_tile_areas: Vec::new(),
            worker_strip_areas: Vec::new(),
            worker_strip_scroll: HashMap::new(),
            worker_tile_hover: None,
            worker_activity: HashMap::new(),
            tab_areas: Vec::new(),
            picker_row_areas: Vec::new(),
            integrations: HashMap::new(),
            approvals: HashMap::new(),
            approval_rev: 0,
            diff_rows: None,
            card_diff: None,
            diff_body: None,
            inputs: HashMap::new(),
            goals: HashMap::new(),
            diff_view: None,
            text_view: None,
            image_view: None,
            stats_sidebar: None,
            process_view: None,
            transcript_search: None,
            retries: HashMap::new(),
            turn_metrics: HashMap::new(),
            status: "connecting…".into(),
            rpc_slow: false,
            voice: None,
            voice_utterances: Vec::new(),
            voice_inserted: Default::default(),
            voice_dictation: String::new(),
            voice_refining: None,
            voice_preview: None,
            voice_hold: false,
            voice_wave: VecDeque::new(),
            error: None,
            config_problem: None,
            memory_suggestion: None,
            quit_on_dismiss: false,
            connected: false,
            reconnecting: false,
            last_reconnect_reason: None,
            tick: 0,
            spinner: 0,
            spinner_at: Instant::now(),
            git_cwd: None,
            git_branch: None,
            git_checked: None,
            git_probe: None,
            bell: false,
            default_model: None,
            default_agent: None,
            default_mode: None,
            ring: false,
            draft_loading: None,
            pending_draft: None,
            input_session: None,
            last_saved_draft: String::new(),
            reason_prompt: None,
            force_clear: false,
            inbox: None,
            theme: Theme::default(),
            theme_config: eix_core::ThemeConfig::default(),
            math_config: eix_core::MathConfig::default(),
            images_config: eix_core::ImagesConfig::default(),
            mermaid_config: eix_core::MermaidConfig::default(),
            config_path: None,
            theme_picker_backup: None,
            theme_preview: None,
            keybinds: Keybinds::default(),
            open_rules: Vec::new(),
            esc_at: None,
            esc_count: 0,
            ctrl_w_at: None,
            last_click: None,
            history_index: None,
            history_draft: String::new(),
            history_entries: None,
            queues: HashMap::new(),
            pending_resumes: VecDeque::new(),
            resumed_sessions: HashSet::new(),
            queued_inflight: None,
            submitting_session: None,
            submitting_seq: None,
            command_cursor: 0,
            cd_prefix_snapshot: None,
            // Custom commands are loaded once by `set_compat` at startup.
            commands: builtin_commands(),
            plugin_commands: Vec::new(),
            plugin_failed: Vec::new(),
            plugin_degraded: Vec::new(),
            plugin_panel: None,
            compat,
            command_dismissed: false,
            cmdline: None,
            cmdline_menu_armed: false,
            cmdline_menu_prefix: None,
            cmdline_menu_cursor: None,
            cmdline_history: Vec::new(),
            cmdline_history_index: None,
            cmdline_history_draft: String::new(),
            btw: None,
            side: None,
            git_changes: git_changes::GitChanges::default(),
            git_changes_scan: None,
            git_changes_scanned_at: None,
        }
    }

    /// Stage the pane state saved by the previous TUI run in this directory.
    /// The ids are resolved against the first session list, so stale entries
    /// are ignored instead of blocking startup. An explicit `--session`
    /// overrides the saved workspace, including its layout.
    pub fn restore_workspace(&mut self, active: ActiveWorkspace) {
        self.restore_sessions = active.sessions;
        self.restore_focused = active.focused;
        // A saved layout wins over the startup default, but only when it is
        // still enabled: a disabled layout leaves the first enabled entry in
        // place. No saved layout keeps that same first entry.
        let Some(saved) = active.layout else {
            return;
        };
        if self.initial_session.is_some() {
            return;
        }
        let layout = PaneLayout::from_workspace_layout(saved);
        if self.layout_order.contains(&layout) {
            self.layout = layout;
            self.layout_restored = true;
        }
    }

    /// Snapshot of the state to persist for this working directory.
    #[allow(dead_code)]
    pub fn workspace_state(&self) -> ActiveWorkspace {
        ActiveWorkspace {
            sessions: self.workspace_sessions(),
            focused: self.workspace_focused(),
            layout: Some(self.layout.workspace_layout()),
        }
    }

    /// Pane snapshots grouped by the workspace each open session belongs to.
    ///
    /// A session and a coordinator conversation belong to the workspace of
    /// their own `cwd` (Git root or plain directory). Grouping keeps one
    /// workspace's panes from being saved under another workspace's key, so a
    /// different launch directory never inherits this workspace's panes.
    pub fn workspace_snapshots(&self) -> Vec<(PathBuf, ActiveWorkspace)> {
        let layout = Some(self.layout.workspace_layout());
        let mut groups: BTreeMap<String, (PathBuf, ActiveWorkspace)> = BTreeMap::new();
        let focused = self.workspace_focused();
        for view in &self.views {
            let id = &view.session.id;
            if self.is_unused_new_session(id) {
                continue;
            }
            let key = crate::tui::workspace::key(&view.session.cwd);
            let (_, active) = groups.entry(key).or_insert_with(|| {
                (
                    crate::tui::workspace::root(&view.session.cwd),
                    ActiveWorkspace {
                        sessions: Vec::new(),
                        focused: None,
                        layout,
                    },
                )
            });
            active.sessions.push(id.clone());
            if focused.as_deref() == Some(id.as_str()) {
                active.focused = Some(id.clone());
            }
        }
        groups.into_values().collect()
    }

    /// Session ids currently open as panes, in pane order. Sessions this
    /// client created and never used are left out: they are discarded on quit
    /// and must not come back as restored panes.
    pub fn workspace_sessions(&self) -> Vec<String> {
        self.views
            .iter()
            .map(|view| view.session.id.as_str())
            .filter(|id| !self.is_unused_new_session(id))
            .map(str::to_string)
            .collect()
    }

    /// Session id of the focused pane, when one is open.
    pub fn workspace_focused(&self) -> Option<String> {
        let focused = self.focused_view().map(|view| view.session.id.as_str());
        // The focused pane may be a shell that will not be saved; fall back to
        // the nearest real pane so the next launch restores a sensible focus.
        let id = focused
            .filter(|id| !self.is_unused_new_session(id))
            .or_else(|| {
                self.views
                    .iter()
                    .rev()
                    .map(|view| view.session.id.as_str())
                    .find(|id| !self.is_unused_new_session(id))
            })?;
        Some(id.to_string())
    }

    /// Whether this client created the session in this run and it still has no
    /// input, making it a disposable shell rather than part of the workspace.
    fn is_unused_new_session(&self, session_id: &str) -> bool {
        self.created_sessions.contains(session_id) && !self.created_session_is_in_use(session_id)
    }

    /// Whether a `session.create` request is still waiting for its reply.
    pub fn is_creating(&self) -> bool {
        self.creating
    }

    /// True while the controller is reconnecting after a dropped connection.
    pub fn is_reconnecting(&self) -> bool {
        self.reconnecting
    }

    /// Why the connection dropped, if the app is still reconnecting.
    pub fn reconnect_reason(&self) -> Option<&str> {
        self.last_reconnect_reason.as_deref()
    }

    /// Whether the exit path explicitly closed the panes (`:q` / `:qa`).
    pub fn should_clear_active_workspace(&self) -> bool {
        self.clear_active_on_quit
    }

    /// Re-read user-defined Markdown commands from the focused workspace.
    pub(super) fn reload_commands(&mut self) {
        let cwd = self
            .focused_view()
            .map(|view| view.session.cwd.clone())
            .unwrap_or_else(|| {
                std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."))
            });
        self.commands = merge_commands(&cwd, &self.compat, &self.plugin_commands);
    }

    /// Apply the daemon config's compatibility switches and load commands from
    /// all enabled harness sources. This is called once at startup.
    pub fn set_compat(&mut self, compat: eix_core::CompatConfig) {
        self.compat = compat;
        self.reload_commands();
    }

    /// Replace the plugin command set returned by `plugin.commands`. Plugin
    /// command names are namespaced (`plugin/<package>/<name>`), so they can
    /// never shadow a built-in or user command.
    pub fn set_plugin_commands(&mut self, commands: Vec<eix_core::PluginCommandInfo>) {
        self.plugin_commands = commands;
        self.reload_commands();
    }

    /// True when no full-screen overlay owns the keyboard, so a prompt request
    /// can safely open the picker.
    pub(super) fn overlay_closed(&self) -> bool {
        self.picker.is_none()
            && self.diff_view.is_none()
            && self.process_view.is_none()
            && self.inbox.is_none()
            && self.btw.is_none()
            && self.error.is_none()
            && self.reason_prompt.is_none()
            && self.image_view.is_none()
    }

    /// Replace the prompt text without pulling a user who is in normal mode
    /// back into insert mode.
    pub(super) fn replace_prompt_text(&mut self, text: &str) {
        let mode = self.input.mode();
        self.input.set_text(text);
        if mode == Mode::Normal {
            self.input.enter_normal();
        }
    }

    /// Put the last submitted draft back after a failed turn, if it belongs to
    /// `session_id` and the prompt is still empty (the user may already be
    /// typing the next message).
    pub(super) fn restore_pending_draft(&mut self, session_id: &str) {
        let matches = self
            .pending_draft
            .as_ref()
            .is_some_and(|(id, _)| id == session_id);
        if !matches {
            return;
        }
        if self.focused_session_id().as_deref() != Some(session_id) {
            self.pending_draft = None;
            return;
        }
        if let Some((_, draft)) = self.pending_draft.take() {
            if self.input.is_empty() {
                self.replace_prompt_text(&draft);
            }
        }
    }

    /// Drop the saved draft once its turn finishes successfully.
    pub(super) fn clear_pending_draft(&mut self, session_id: &str) {
        if self
            .pending_draft
            .as_ref()
            .is_some_and(|(id, _)| id == session_id)
        {
            self.pending_draft = None;
        }
    }

    /// Take the pending bell request, if any.
    pub fn take_ring(&mut self) -> bool {
        std::mem::take(&mut self.ring)
    }

    /// True once after an external editor ran, so the frame is fully repainted.
    pub fn take_force_clear(&mut self) -> bool {
        std::mem::take(&mut self.force_clear)
    }

    /// Text selected with the mouse, for the event loop's clipboard writer.
    pub fn take_clipboard(&mut self) -> Option<String> {
        self.pending_clipboard.take()
    }

    /// An older-history page request produced by the last draw.
    pub fn take_history_request(&mut self) -> Option<(String, u64)> {
        self.pending_history.take()
    }

    /// A lazy picker preview request produced by the last draw.
    pub fn take_picker_preview_request(&mut self) -> Option<(String, Option<String>, String)> {
        self.picker.as_mut()?.preview_request.take()
    }

    /// Whether a session created by this client still has local work that must
    /// not be raced by a cleanup delete.
    pub(super) fn created_session_is_in_use(&self, session_id: &str) -> bool {
        let in_flight = self.submitting_session.as_deref() == Some(session_id)
            || self
                .queued_inflight
                .as_ref()
                .is_some_and(|(id, _)| id == session_id);
        let queued = self
            .queues
            .get(session_id)
            .is_some_and(|queue| !queue.is_empty());
        let local_draft = !self.input.text().is_empty()
            && (self.input_session.as_deref() == Some(session_id)
                || self
                    .focused_view()
                    .is_some_and(|view| view.session.id == session_id));
        // A draft that is still loading is only a read; the daemon re-checks
        // the stored draft inside `delete_if_empty`, so it must not keep a
        // shell alive. Text the user actually typed is `local_draft` above.
        in_flight || queued || local_draft
    }

    /// Drop sessions created by this client that were never used. The daemon
    /// re-checks the event log and draft, so an in-flight prompt or a saved
    /// draft can never be deleted by this cleanup.
    pub fn cleanup_empty_sessions(&mut self, tx: &UnboundedSender<Command>) {
        let session_ids = std::mem::take(&mut self.created_sessions);
        let mut discarded = HashSet::new();
        for session_id in session_ids {
            if self.created_session_is_in_use(&session_id) {
                continue;
            }
            let _ = tx.send(Command::DeleteSessionIfEmpty {
                session_id: session_id.clone(),
            });
            discarded.insert(session_id);
        }
        if discarded.is_empty() {
            return;
        }
        // The panes disappear with the sessions: the workspace snapshot taken
        // after this must not bring them back on the next launch.
        self.views
            .retain(|view| !discarded.contains(&view.session.id));
        self.focused = self.focused.min(self.views.len().saturating_sub(1));
    }

    /// Ask the daemon to discard a created session after its pane closes. It
    /// stays in `created_sessions` until `session.deleted` arrives, so a failed
    /// or deferred check can be retried when the TUI quits.
    pub(super) fn cleanup_created_session(
        &mut self,
        session_id: &str,
        tx: &UnboundedSender<Command>,
    ) {
        if self.created_sessions.contains(session_id) && !self.created_session_is_in_use(session_id)
        {
            let _ = tx.send(Command::DeleteSessionIfEmpty {
                session_id: session_id.to_string(),
            });
        }
    }

    pub fn tick(&mut self, tx: &UnboundedSender<Command>) {
        self.tick = self.tick.wrapping_add(1);
        self.advance_spinner();
        self.flush_theme_preview();
        self.refresh_git_branch();
        self.refresh_git_changes();
        self.sync_stats(tx);
        self.sync_draft(tx);
        self.flush_picker_query(tx);
        self.flush_mcp_toggles(tx);
        self.flush_queues(tx);
        self.flush_resumes(tx);
    }

    /// Move the braille rotation forward by the time that actually passed. A
    /// tick that arrives late (a burst of streaming deltas, a slow draw) then
    /// jumps the right number of frames instead of slowing the spinner down.
    fn advance_spinner(&mut self) {
        let frame = SPINNER_FRAME.as_millis().max(1) as u64;
        let elapsed = self.spinner_at.elapsed().as_millis() as u64;
        if elapsed < frame {
            return;
        }
        let steps = elapsed / frame;
        self.spinner = self.spinner.wrapping_add(steps);
        self.spinner_at += Duration::from_millis(steps * frame);
    }

    /// Update the branch shown in the prompt header. Spawning `git` on every
    /// tick would be wasteful, so a cached value is reused for a few seconds.
    pub(super) fn refresh_git_branch(&mut self) {
        let cwd = self
            .focused_view()
            .map(|view| view.session.cwd.clone())
            .or_else(|| {
                self.sessions
                    .get(self.selected)
                    .map(|session| session.cwd.clone())
            });
        let Some(cwd) = cwd else {
            self.git_cwd = None;
            self.git_branch = None;
            self.git_checked = None;
            self.git_probe = None;
            return;
        };
        if self.git_cwd.as_ref() != Some(&cwd) {
            self.git_cwd = Some(cwd.clone());
            self.git_branch = None;
            self.git_checked = None;
            self.git_probe = None;
        }
        // `git` is spawned on a scratch thread. Starting the process on the
        // event loop blocks the spinner for as long as `git` takes to warm up
        // on a large or cold repository, which reads as a periodic hitch.
        if let Some((probe_cwd, probe)) = self.git_probe.take() {
            match probe.try_recv() {
                Ok(branch) => self.git_branch = branch,
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    self.git_probe = Some((probe_cwd, probe));
                    return;
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {}
            }
        }
        if self
            .git_checked
            .is_some_and(|checked| checked.elapsed() < GIT_BRANCH_REFRESH)
        {
            return;
        }
        self.git_checked = Some(Instant::now());
        let (tx, rx) = std::sync::mpsc::channel();
        let probe_cwd = cwd.clone();
        std::thread::spawn(move || {
            let _ = tx.send(read_git_branch(&cwd));
        });
        self.git_probe = Some((probe_cwd, rx));
    }

    /// Persist the prompt as a per-session draft when the focused pane changes
    /// or the text is edited.
    pub(super) fn sync_draft(&mut self, tx: &UnboundedSender<Command>) {
        // Wait for the daemon draft to load before writing; otherwise stale
        // buffer text would overwrite the new session's draft.
        if self.draft_loading.is_some() {
            return;
        }
        let focused = self
            .views
            .get(self.focused)
            .map(|view| view.session.id.clone());
        if focused != self.input_session {
            if let Some(previous) = self.input_session.take() {
                let text = self.current_draft_text();
                if text != self.last_saved_draft {
                    let _ = tx.send(Command::DraftSet {
                        session_id: previous,
                        text,
                    });
                }
            }
            // Switching panes is not an edit: keep the prompt in normal mode
            // instead of letting `clear()` reset it to insert.
            let normal = self.input.mode() == Mode::Normal;
            self.input.clear();
            if normal {
                self.input.enter_normal();
            }
            self.last_saved_draft.clear();
            self.input_session = focused;
            if let Some(session_id) = self.input_session.clone() {
                self.draft_loading = Some(session_id.clone());
                let _ = tx.send(Command::DraftGet { session_id });
            }
            return;
        }
        let Some(session_id) = self.input_session.clone() else {
            return;
        };
        let text = self.current_draft_text();
        if text != self.last_saved_draft {
            self.last_saved_draft = text.clone();
            let _ = tx.send(Command::DraftSet { session_id, text });
        }
    }

    /// Explicit `:w`: persist the prompt draft without switching panes or
    /// clearing the buffer.
    pub(super) fn save_draft_now(&mut self, tx: &UnboundedSender<Command>) {
        if self.draft_loading.is_some() {
            self.status = "draft still loading…".into();
            return;
        }
        let Some(session_id) = self
            .input_session
            .clone()
            .or_else(|| self.focused_session_id())
        else {
            self.status = "no session".into();
            return;
        };
        let text = self.current_draft_text();
        self.last_saved_draft = text.clone();
        let _ = tx.send(Command::DraftSet { session_id, text });
        self.status = "draft saved".into();
    }

    /// Current prompt contents.
    pub(super) fn current_draft_text(&self) -> String {
        self.input.text()
    }

    pub(super) fn attached(&mut self, attached: AttachResult, tx: &UnboundedSender<Command>) {
        let Some(pending) = &self.pending_attach else {
            return;
        };
        if pending.session_id != attached.session.id {
            // A stale response from an earlier selection.
            return;
        }
        let pending = self.pending_attach.take().expect("checked above");
        self.upsert_session(attached.session.clone(), false);
        let session_id = attached.session.id.clone();
        let is_subagent = attached.session.is_agent();
        // Recovery marks a turn that was running when the daemon restarted as
        // `paused`. Its event log is intact, so an ordinary user session can
        // be continued without asking the user to retype the prompt.
        // Waiting-for-approval and waiting-for-input turns stay errored.
        let resume = !is_subagent && attached.session.status == SessionStatus::Paused;
        let has_more = attached.has_more;
        // Prompts a previous daemon accepted are replayed from its queue. They
        // are shown for information only: the daemon starts them itself, so
        // re-submitting them here would run each prompt twice.
        let queued = attached.queued.len();
        if let Some(queue) = self.queues.get_mut(&session_id) {
            queue.retain(|prompt| !prompt.accepted);
            if queue.is_empty() {
                self.queues.remove(&session_id);
            }
        }
        for text in &attached.queued {
            self.accept_queued_prompt(&session_id, text);
        }
        let mut view = SessionView::new(attached.session, attached.events);
        view.history_has_more = has_more;

        if let Some(open) = self.open_session(&session_id) {
            // One session lives in at most one pane.
            self.views[open] = view;
            self.focused = open;
        } else {
            match pending.slot {
                AttachSlot::Existing(index) if index < self.views.len() => {
                    self.views[index] = view;
                    self.focused = index;
                }
                _ => {
                    self.views.push(view);
                    self.focused = self.views.len() - 1;
                }
            }
        }
        self.focused = self.focused.min(self.views.len().saturating_sub(1));
        self.reload_pending(&session_id);
        self.reload_input(&session_id);
        // The goal is daemon state, so a reconnect has to restore it here;
        // `Event::Goal` only fires when the goal changes.
        match attached.goal {
            Some(goal) => {
                self.goals.insert(session_id.clone(), goal);
            }
            None => {
                self.goals.remove(&session_id);
            }
        }
        if !is_subagent {
            self.selected = self.find_session(&session_id).unwrap_or(self.selected);
        }
        self.error = None;
        self.status = if queued > 0 {
            format!("attached · {queued} prompt(s) queued at the daemon")
        } else {
            "attached".into()
        };
        if resume {
            self.queue_resume(&session_id);
        }
        self.attach_next_restore(tx);
    }

    /// Restored panes are attached one at a time because the app only keeps a
    /// single pending attach. The last response restores the saved focus.
    pub(super) fn attach_next_restore(&mut self, tx: &UnboundedSender<Command>) {
        // A multi-select open queues the panes after the first; the app keeps
        // one pending attach, so drain them here once the previous one landed.
        while let Some(session_id) = self.attach_queue.first().cloned() {
            self.attach_queue.remove(0);
            if self.open_session(&session_id).is_none() {
                self.pending_attach = Some(PendingAttach {
                    session_id: session_id.clone(),
                    slot: AttachSlot::New,
                });
                self.error = None;
                let _ = tx.send(Command::Attach(session_id));
                return;
            }
        }
        if !self.restore_queue.is_empty() {
            let session_id = self.restore_queue.remove(0);
            self.pending_attach = Some(PendingAttach {
                session_id: session_id.clone(),
                slot: AttachSlot::New,
            });
            self.error = None;
            let _ = tx.send(Command::Attach(session_id));
            return;
        }
        if let Some(focused) = self.restore_focused.take() {
            if let Some(index) = self.open_session(&focused) {
                self.focused = index;
                self.sync_selected_to_focus();
            }
        }
    }

    pub(super) fn submitted(&mut self, submitted: SubmitResult) {
        self.created_sessions.remove(&submitted.session.id);
        self.inflight_images.clear();
        self.submitting = false;
        self.submitting_session = None;
        let baseline = self
            .submitting_seq
            .take()
            .filter(|(id, _)| id == &submitted.session.id)
            .map(|(_, seq)| seq);
        let pending = self.pending_prompt.take();
        if let Some(prompt) = &pending {
            if self.input.text() == *prompt {
                self.input.clear();
            }
        }
        let inflight = self
            .queued_inflight
            .take()
            .filter(|(id, _)| id == &submitted.session.id)
            .map(|(_, text)| text);
        self.reset_history();
        self.upsert_session(submitted.session.clone(), false);
        if let Some(view) = self
            .views
            .iter_mut()
            .find(|view| view.session.id == submitted.session.id)
        {
            view.session = submitted.session.clone();
            // Sending a prompt must not yank a reader who scrolled up back to
            // the tail. `follow` is already true for someone at the bottom, so
            // leaving it alone keeps the old auto-scroll there and preserves
            // the viewport here; the footer still reports the position.
            if submitted.queued {
                // The daemon queued the prompt to steer the running turn at its
                // next step. Its `prompt.steered` notification marks the fold;
                // a stream keyed on an empty turn id would drop every delta.
                view.folds.remove(&FoldId::Live);
                self.status = "steering · joins the running turn at the next step".into();
            } else {
                // Older deltas may already have created the stream through
                // `turn.started`; keep them instead of resetting the text.
                if view
                    .stream
                    .as_ref()
                    .is_none_or(|stream| stream.turn_id != submitted.turn_id)
                {
                    view.stream = Some(StreamState::new(submitted.turn_id));
                }
                view.folds.remove(&FoldId::Live);
                self.status = "running".into();
            }
        }
        if submitted.queued {
            if let Some(text) = pending.or(inflight) {
                // A fast steer can append the UserMessage before this response
                // arrives; do not put a stale queued row under that message.
                let landed = baseline.is_some_and(|before| {
                    self.views
                        .iter()
                        .find(|view| view.session.id == submitted.session.id)
                        .is_some_and(|view| {
                            view.events.iter().any(|event| {
                                event.seq > before
                                    && event.kind == EventKind::UserMessage
                                    && serde_json::from_value::<UserMessagePayload>(
                                        event.payload.clone(),
                                    )
                                    .is_ok_and(|payload| payload.text.trim() == text.trim())
                            })
                        })
                });
                if !landed {
                    self.accept_queued_prompt(&submitted.session.id, &text);
                }
            }
        }
        self.error = None;
    }

    /// Hide the `<Space>` leader hint as soon as the next key arrives. The
    /// action that consumes the key can still publish its own status.
    pub(super) fn restore_leader_status(&mut self) {
        let Some(status) = self.leader_status_backup.take() else {
            return;
        };
        if self.status.starts_with("leader:") {
            self.status = status;
            // The restored text was already seen before the leader hint; do
            // not replay it as a brand-new notification.
            self.last_seen_status.clone_from(&self.status);
        }
    }

    /// Resolve the ids saved by the previous TUI run. Unknown, agent and
    /// duplicate ids are dropped so a stale workspace file can never block
    /// startup. The focused id is discarded when its pane is gone.
    pub(super) fn take_restore_sessions(&mut self) -> Vec<String> {
        let requested = std::mem::take(&mut self.restore_sessions);
        let workspace = self.launch_cwd.as_deref().map(crate::tui::workspace::key);
        let mut seen = HashSet::new();
        let restored: Vec<String> = requested
            .into_iter()
            .filter(|id| !id.is_empty() && seen.insert(id.clone()))
            .filter(|id| {
                self.sessions.iter().any(|session| {
                    session.id == *id
                        && !session.is_agent()
                        && workspace.as_deref().is_none_or(|workspace| {
                            crate::tui::workspace::key(&session.cwd) == workspace
                        })
                })
            })
            .collect();
        if self
            .restore_focused
            .as_ref()
            .is_some_and(|focused| !restored.contains(focused))
        {
            self.restore_focused = None;
        }
        restored
    }

    /// Fallback for a workspace with no saved panes: the most recently updated
    /// session bound to this directory. `list_sessions` is newest first.
    ///
    /// A coordinator is still skipped here: [`Self::workspace_coordinator`]
    /// already tried the workspace's coordinator before this fallback runs,
    /// and picking a fresh coordinator for a directory with no project
    /// would hide the ordinary sessions the user actually worked in. A launch
    /// must land on a session, so with no worker the caller creates a fresh
    /// one.
    pub(super) fn last_session_for_cwd(&self) -> Option<usize> {
        match self.startup_cwd() {
            Some(cwd) => self.sessions.iter().position(|session| {
                !session.is_agent() && !session.is_coordinator() && session.cwd_matches(&cwd)
            }),
            // Without a usable launch directory, fall back to the most recent
            // ordinary session rather than a coordinator.
            None => self
                .sessions
                .iter()
                .position(|session| !session.is_agent() && !session.is_coordinator()),
        }
    }

    /// Record the directory the client was started from. `None` keeps the
    /// process cwd as the fallback.
    pub fn set_launch_cwd(&mut self, cwd: &Path) {
        self.launch_cwd = Some(cwd.to_path_buf());
    }

    /// Directory this launch belongs to: the recorded cwd, else the process
    /// cwd. Both startup lookups use the same value so they cannot disagree.
    fn startup_cwd(&self) -> Option<PathBuf> {
        self.launch_cwd
            .clone()
            .or_else(|| std::env::current_dir().ok())
    }

    /// Directories associated with this launch: the launch directory and the
    /// focused pane's working directory, collapsed by workspace key. Each
    /// session's own workspace is handled by [`Self::workspace_snapshots`].
    #[allow(dead_code)]
    pub fn workspace_dirs(&self) -> Vec<PathBuf> {
        let mut dirs = Vec::new();
        let mut seen = HashSet::new();
        let launch = self.startup_cwd();
        let focused = self.focused_view().map(|view| view.session.cwd.clone());
        for dir in launch.into_iter().chain(focused) {
            if seen.insert(crate::tui::workspace::key(&dir)) {
                dirs.push(dir);
            }
        }
        if dirs.is_empty() {
            dirs.push(PathBuf::from("."));
        }
        dirs
    }

    /// Mark the next coordinator result as startup's own, so it is held for
    /// the first session list instead of opening before initialization.
    pub fn expect_startup_coordinator(&mut self) {
        self.startup_coordinator_pending = true;
    }

    /// Coordinator resolved for the launch directory before the first list.
    pub(super) fn startup_coordinator(&self) -> Option<usize> {
        let id = self.startup_coordinator.as_deref()?;
        self.sessions
            .iter()
            .position(|session| session.id == id && !session.is_agent())
    }

    /// Coordinator of the project rooted at the launch directory, when one
    /// exists.
    ///
    /// A workspace with no saved pane state opens its coordinator instead of
    /// a fresh ordinary session: the coordinator is the thread that routes
    /// work in this directory. Matching uses the same canonical key
    /// `workspace.rs` stores under, so a symlinked launch path and the
    /// project's recorded root compare equal. Returns `None` when there is no
    /// project, no coordinator, or the coordinator session is gone, leaving
    /// the caller's existing fallbacks in charge.
    pub(super) fn workspace_coordinator(&self) -> Option<usize> {
        let cwd = self.startup_cwd()?;
        let key = crate::tui::workspace::key(&cwd);
        let coordinator_id = self.projects.iter().find_map(|project| {
            (crate::tui::workspace::key(Path::new(&project.root)) == key)
                .then(|| project.coordinator_id.clone())
                .flatten()
        })?;
        self.sessions
            .iter()
            .position(|session| session.id == coordinator_id && !session.is_agent())
    }
}
