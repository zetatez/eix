//! Picker, inbox, processes and other transient overlays.

use super::*;

impl App {
    /// Send the latest content-search query. The 200 ms tick debounces fast
    /// typing without adding another timer to the event loop.
    pub(super) fn flush_picker_query(&mut self, tx: &UnboundedSender<Command>) {
        if !std::mem::take(&mut self.picker_query_due) {
            return;
        }
        let Some(picker) = self.picker.as_ref() else {
            return;
        };
        match picker.kind {
            PickerKind::Grep => {}
            PickerKind::Plugin => {
                let Some(provider) = picker.provider.clone() else {
                    return;
                };
                let query = picker.query.trim().to_string();
                if let Some(picker) = &mut self.picker {
                    picker.loading = true;
                }
                self.status = format!("{}: loading…", provider.title);
                let _ = tx.send(Command::PluginPick {
                    plugin: provider.plugin,
                    id: provider.id,
                    query,
                });
                return;
            }
            _ => return,
        }
        let query = picker.query.trim().to_string();
        if query.is_empty() {
            if let Some(picker) = &mut self.picker {
                picker.clear_items();
                picker.selected = 0;
                picker.loading = false;
            }
            self.status = "grep: type to search".into();
            return;
        }
        let Some(session_id) = self.focused_view().map(|view| view.session.id.clone()) else {
            self.status = "attach a session first".into();
            return;
        };
        if let Some(picker) = &mut self.picker {
            picker.loading = true;
            picker.selected = 0;
        }
        self.status = "grep: searching…".into();
        let _ = tx.send(Command::PickerData {
            session_id,
            kind: eix_core::KIND_GREP.to_string(),
            query: Some(query),
        });
    }

    /// Put the focused pane's draft back into the composer.
    ///
    /// Called whenever the page stops owning the composer: leaving the input
    /// focus, closing the page, or opening another session from the strip.
    fn restore_project_draft(&mut self) {
        let saved = self
            .project_view
            .as_mut()
            .and_then(|view| view.saved_draft.take());
        if let Some(text) = saved {
            self.input.set_text(&text);
            self.input.enter_normal();
        }
    }

    /// Space in the diff picker: add or remove the row under the cursor. Only
    /// hunk rows take marks, because only they carry a patch that `git apply`
    /// can take on its own; a file row is a whole file the user did not ask to
    /// stage wholesale.
    pub(super) fn toggle_diff_pick(&mut self) {
        let filtered = self.picker_filtered();
        let Some(selected) = self.picker.as_ref().map(|picker| picker.selected) else {
            return;
        };
        let Some(&index) = filtered.get(selected) else {
            return;
        };
        let Some(value) = self
            .picker
            .as_ref()
            .and_then(|picker| picker.items.get(index))
            .map(|item| item.value.clone())
        else {
            return;
        };
        if diff_hunk_row(&value).is_none() {
            self.status = "diff: Space picks a hunk row, not a whole file".into();
            return;
        }
        let Some(picker) = self.picker.as_mut() else {
            return;
        };
        match picker.marks.iter().position(|mark| *mark == value) {
            Some(position) => {
                picker.marks.remove(position);
            }
            None => picker.marks.push(value),
        }
        let count = picker.marks.len();
        self.status = if count == 0 {
            "diff: no hunk picked".into()
        } else {
            format!("diff: {count} hunk(s) picked · Enter applies · Esc closes")
        };
    }

    /// Apply the patch assembled from picked hunks. `unstage` reverses it, so
    /// the same rows take a change back out of the index.
    pub(super) fn apply_hunk_patch(&mut self, patch: String, unstage: bool) {
        let Some(cwd) = self.git_changes_cwd() else {
            self.status = "diff: no workspace to apply the patch in".into();
            return;
        };
        let mut args = vec!["apply".to_string(), "--cached".to_string()];
        if unstage {
            args.push("--reverse".into());
        }
        args.push("-".into());
        self.run_git_changes_op_with_stdin(cwd, args, Some(patch));
    }

    /// `/subagents` without a value: show the live child picker when the
    /// focused session has children, otherwise fall back to the parallel-limit
    /// picker so the old entry point still works.
    pub(super) fn open_subagents(&mut self, tx: &UnboundedSender<Command>) {
        let has_children = self
            .focused_view()
            .is_some_and(|view| !view.subagents.is_empty());
        if has_children {
            self.open_picker(PickerKind::SubagentActivity, tx);
        } else {
            self.open_picker(PickerKind::Subagents, tx);
        }
    }

    /// Scroll or dismiss a read-only text overlay.
    pub(super) fn handle_text_view_key(&mut self, key: KeyEvent) {
        // C-j/C-k/C-n/C-p scroll like j/k so every list-like surface uses the
        // same next/previous gestures.
        let key = next_prev_key(key);
        let mut close = false;
        if let Some(view) = self.text_view.as_mut() {
            let last = view.lines.len().saturating_sub(1);
            match key.code {
                KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('Q') => close = true,
                KeyCode::Char('j') | KeyCode::Down => {
                    view.scroll = view.scroll.saturating_add(1).min(last);
                }
                KeyCode::Char('k') | KeyCode::Up => {
                    view.scroll = view.scroll.saturating_sub(1);
                }
                KeyCode::PageDown | KeyCode::Char(' ') => {
                    view.scroll = view.scroll.saturating_add(12).min(last);
                }
                KeyCode::PageUp => {
                    view.scroll = view.scroll.saturating_sub(12);
                }
                KeyCode::Char('g') | KeyCode::Home => view.scroll = 0,
                KeyCode::Char('G') | KeyCode::End => view.scroll = usize::MAX,
                _ => {}
            }
        }
        if close {
            self.text_view = None;
            self.plugin_panel = None;
            self.status = "closed".into();
        }
    }

    pub(super) fn open_text_view(&mut self, title: impl Into<String>, text: &str) {
        // Any other overlay replaces whatever plugin surface was open, so
        // `/plugins act` must not keep targeting a hidden panel.
        self.plugin_panel = None;
        self.text_view = Some(TextView::new(title, text));
    }

    /// Diff variant of [`App::open_text_view`]: the same scrollable overlay,
    /// with each line syntax highlighted. `path_hint` names the file when the
    /// text has no `---`/`+++` headers of its own (an untracked file).
    pub(super) fn open_highlighted_diff(
        &mut self,
        title: impl Into<String>,
        text: &str,
        path_hint: Option<String>,
    ) {
        self.plugin_panel = None;
        self.text_view = Some(TextView::new(title, text).with_diff(path_hint));
    }

    /// `/doctor` uses the same scrollable overlay with section styling.
    pub(super) fn open_doctor_view(&mut self, lines: &[String]) {
        self.plugin_panel = None;
        let report = crate::tui::doctor::DoctorReport::parse(lines);
        let mut view = TextView::new("doctor", &report.plain());
        view.doctor = Some(report);
        self.text_view = Some(view);
    }

    /// Open the project view for the focused session's project.
    ///
    /// The page is the project's own: a strip of its live sessions on top, the
    /// coordinator's conversation below, and a draft for the coordinator at the
    /// bottom.
    pub(super) fn open_project_view(&mut self, tx: &UnboundedSender<Command>) {
        // The focused pane wins, because that is what the user is looking at.
        // A session selected in a picker but never opened still belongs to a
        // project, so fall back to it instead of refusing.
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
        let project = self
            .projects
            .iter()
            .find(|project| project.id == project_id)
            .cloned();
        let project_name = project
            .as_ref()
            .map(|project| project.name.clone())
            .unwrap_or_else(|| project_id.chars().take(8).collect());
        let coordinator_id = project.and_then(|project| project.coordinator_id);
        self.project_view = Some(ProjectView {
            project_id: project_id.clone(),
            project_name,
            coordinator_id: coordinator_id.clone(),
            // Loaded below, from the coordinator's own log rather than from a
            // pane: a coordinator usually has no pane open.
            coordinator_events: Vec::new(),
            board: eix_core::TaskList {
                project_id: project_id.clone(),
                tasks: Vec::new(),
                leases: Vec::new(),
            },
            inbox: eix_core::ProjectInboxResult {
                project_id: project_id.clone(),
                items: Vec::new(),
                queued: 0,
            },
            inbox_cursor: 0,
            cursor: 0,
            focus: ProjectFocus::Sessions,
            strip_scroll: 0,
            scroll: 0,
            saved_draft: None,
        });
        self.status = "project: loading board…".into();
        let _ = tx.send(Command::ListTasks {
            project_id: project_id.clone(),
        });
        let _ = tx.send(Command::ListProjectInbox {
            project_id: project_id.clone(),
        });
        if let Some(session_id) = coordinator_id {
            let _ = tx.send(Command::ListCoordinatorEvents { session_id });
        }
    }

    /// Sessions the strip shows, in display order.
    ///
    /// Active work first, then the last day's sessions, newest first inside each
    /// group. A project accumulates sessions over weeks; the strip is for what
    /// is happening now, not for the archive.
    pub(super) fn project_strip_sessions(&self, project_id: &str) -> Vec<Session> {
        let now = eix_core::now_ms();
        let recently = 24 * 60 * 60 * 1_000;
        let mut sessions: Vec<Session> = self
            .sessions
            .iter()
            .filter(|session| !session.is_agent() && !session.archived)
            .filter(|session| session.project_id.as_deref() == Some(project_id))
            .filter(|session| {
                session.status.is_busy()
                    || session.status.needs_attention()
                    || now.saturating_sub(session.updated_at) < recently
            })
            .cloned()
            .collect();
        // Active first; inside each group the newest work leads.
        sessions.sort_by(|a, b| {
            let active =
                |session: &Session| session.status.is_busy() || session.status.needs_attention();
            active(b)
                .cmp(&active(a))
                .then_with(|| b.updated_at.cmp(&a.updated_at))
                .then_with(|| a.id.cmp(&b.id))
        });
        sessions
    }

    /// Keys for the project view.
    ///
    /// `Ctrl-h` / `Ctrl-l` slide the session strip, `j`/`k` (or `Ctrl-n`/`Ctrl-p`)
    /// move inside it, `Enter` opens the session under the cursor in a pane,
    /// `Tab` moves between the strip and the draft, `Esc` closes.
    pub(super) fn handle_project_view_key(&mut self, key: KeyEvent, tx: &UnboundedSender<Command>) {
        let Some(view) = self.project_view.as_ref() else {
            return;
        };
        let focus = view.focus;
        let project_id = view.project_id.clone();
        let coordinator_id = view.coordinator_id.clone();
        let cursor = view.cursor;
        let strip = self.project_strip_sessions(&project_id);
        let len = strip.len();

        // Scrolling the strip is a page gesture, so it works from either focus
        // and never types a control character into the draft.
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            match key.code {
                KeyCode::Char('h') => {
                    if let Some(view) = self.project_view.as_mut() {
                        view.strip_scroll = view.strip_scroll.saturating_sub(1);
                    }
                    return;
                }
                KeyCode::Char('l') => {
                    if let Some(view) = self.project_view.as_mut() {
                        // Clamped at draw time against the boxes that fit.
                        view.strip_scroll = view.strip_scroll.saturating_add(1);
                    }
                    return;
                }
                _ => {}
            }
        }
        let nav = next_prev_key(key);

        match (focus, key.code) {
            // Esc closes the page from any focus. The draft is the session's
            // own, so nothing is lost when the page goes away.
            (_, KeyCode::Esc) => {
                self.project_view = None;
                self.focus = Focus::Transcript;
                self.input.enter_normal();
                self.restore_project_draft();
                self.status = "project closed".into();
            }
            (_, KeyCode::Tab) => {
                if let Some(view) = self.project_view.as_mut() {
                    // Skip the inbox when it holds nothing: landing on an empty
                    // pane would make one Tab look like a no-op.
                    let has_inbox = !view.inbox.items.is_empty();
                    view.focus = match view.focus {
                        ProjectFocus::Sessions if has_inbox => ProjectFocus::Inbox,
                        ProjectFocus::Sessions => ProjectFocus::Input,
                        ProjectFocus::Inbox => ProjectFocus::Input,
                        ProjectFocus::Input => ProjectFocus::Sessions,
                    };
                    // The composer at the bottom is the session's own editor,
                    // so the page only has to move keyboard focus to it. Typing
                    // starts in insert mode: pressing Tab to write to the
                    // coordinator should not first require `i`.
                    if view.focus == ProjectFocus::Input {
                        // Park the session's draft before the composer becomes
                        // the coordinator's mailbox.
                        if view.saved_draft.is_none() {
                            view.saved_draft = Some(self.input.text());
                            self.input.clear();
                        }
                        self.focus = Focus::Input;
                        self.input.enter_insert();
                    } else {
                        self.focus = Focus::Transcript;
                        self.input.enter_normal();
                        self.restore_project_draft();
                    }
                }
            }
            (ProjectFocus::Sessions, KeyCode::Char('j'))
            | (ProjectFocus::Sessions, KeyCode::Down) => {
                if let Some(view) = self.project_view.as_mut() {
                    view.cursor = wrap_step(cursor, len, 1);
                }
            }
            (ProjectFocus::Sessions, KeyCode::Char('k'))
            | (ProjectFocus::Sessions, KeyCode::Up) => {
                if let Some(view) = self.project_view.as_mut() {
                    view.cursor = wrap_step(cursor, len, -1);
                }
            }
            // The conversation scrolls independently of the strip cursor: the
            // strip picks what to open, the history is only read.
            (_, KeyCode::PageUp) => {
                if let Some(view) = self.project_view.as_mut() {
                    view.scroll = view.scroll.saturating_add(10);
                }
            }
            (_, KeyCode::PageDown) => {
                if let Some(view) = self.project_view.as_mut() {
                    view.scroll = view.scroll.saturating_sub(10);
                }
            }
            (ProjectFocus::Sessions, KeyCode::Enter) => {
                let Some(session) = strip.get(cursor.min(len.saturating_sub(1))) else {
                    self.status = "no session in this project yet".into();
                    return;
                };
                let id = session.id.clone();
                self.project_view = None;
                self.restore_project_draft();
                self.open_or_focus_session_id(id, tx);
            }
            // Typing goes to the session's composer, which the page reuses
            // instead of drawing a second input box. Enter sends that draft to
            // the coordinator; every other key is the editor's.
            (ProjectFocus::Input, KeyCode::Enter)
                if !key.modifiers.intersects(
                    KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SHIFT,
                ) =>
            {
                let draft = self.input.text().trim().to_string();
                if draft.is_empty() {
                    self.status = "nothing to send".into();
                    return;
                }
                let Some(coordinator) = coordinator_id else {
                    self.status = "this project has no coordinator yet".into();
                    return;
                };
                self.input.clear();
                self.last_saved_draft.clear();
                self.reset_history();
                self.send_prompt(&coordinator, &draft, tx, true, Vec::new());
            }
            // Editing keys, motion and pastes belong to the real editor, so the
            // page never grows a second, weaker one.
            (ProjectFocus::Input, _) => self.handle_input_key(key, tx),
            // Cards: `j`/`k` move, `y`/`n` answer in place, `Enter` opens the
            // session that is blocked. Answering goes through the existing
            // `approval.respond` with the owning session id, so the session's
            // own pane sees the card disappear too.
            (ProjectFocus::Inbox, KeyCode::Char('j')) | (ProjectFocus::Inbox, KeyCode::Down) => {
                if let Some(view) = self.project_view.as_mut() {
                    let len = view.inbox.items.len();
                    view.inbox_cursor = wrap_step(view.inbox_cursor, len, 1);
                }
            }
            (ProjectFocus::Inbox, KeyCode::Char('k')) | (ProjectFocus::Inbox, KeyCode::Up) => {
                if let Some(view) = self.project_view.as_mut() {
                    let len = view.inbox.items.len();
                    view.inbox_cursor = wrap_step(view.inbox_cursor, len, -1);
                }
            }
            (ProjectFocus::Inbox, KeyCode::Char('y'))
            | (ProjectFocus::Inbox, KeyCode::Char('n')) => {
                let Some(view) = self.project_view.as_ref() else {
                    return;
                };
                let Some(item) = view.inbox.items.get(view.inbox_cursor) else {
                    self.status = "no card selected".into();
                    return;
                };
                if item.queued {
                    self.status =
                        "that card is queued behind another; answer the one on screen".into();
                    return;
                }
                if item.kind == "input" {
                    self.status = "that is a question; open the session to answer it".into();
                    return;
                }
                let session_id = item.session_id.clone();
                let decision = if key.code == KeyCode::Char('y') {
                    ApprovalDecision::Approve
                } else {
                    ApprovalDecision::Deny
                };
                self.respond_approval_for(&session_id, decision, None, None, tx);
                let _ = tx.send(Command::ListProjectInbox {
                    project_id: project_id.clone(),
                });
            }
            (ProjectFocus::Inbox, KeyCode::Enter) => {
                let Some(view) = self.project_view.as_ref() else {
                    return;
                };
                let Some(item) = view.inbox.items.get(view.inbox_cursor) else {
                    self.status = "no card selected".into();
                    return;
                };
                let id = item.session_id.clone();
                self.project_view = None;
                self.open_or_focus_session_id(id, tx);
            }
            _ => {
                let _ = nav;
            }
        }
    }

    pub(super) fn open_processes(&mut self, tx: &UnboundedSender<Command>) {
        let Some(session_id) = self.focused_view().map(|view| view.session.id.clone()) else {
            self.status = "no session to inspect".into();
            return;
        };
        self.process_view = Some(ProcessView::new(session_id.clone()));
        self.status = "processes: loading…".into();
        let _ = tx.send(Command::ProcessList { session_id });
    }

    /// Open the cross-session approvals inbox from the approvals the TUI has
    /// already seen; answering updates the per-session cards as usual.
    pub(super) fn open_inbox(&mut self) {
        let mut items: Vec<InboxItem> = self
            .approvals
            .iter()
            .map(|(session_id, pending)| {
                let session_name = self
                    .sessions
                    .iter()
                    .find(|session| &session.id == session_id)
                    .map(|session| session.name.clone())
                    .unwrap_or_else(|| session_id.chars().take(8).collect());
                InboxItem {
                    session_id: session_id.clone(),
                    session_name,
                    tool: pending.tool.clone(),
                    summary: pending.summary.clone(),
                    kind: pending.kind,
                }
            })
            .collect();
        items.sort_by(|a, b| a.session_name.cmp(&b.session_name));
        if items.is_empty() {
            self.status = "no pending approvals".into();
            return;
        }
        self.inbox = Some(InboxView { items, cursor: 0 });
        self.status = "approvals · Enter opens · y/n answer · Esc closes".into();
    }

    pub(super) fn handle_inbox_key(&mut self, key: KeyEvent, tx: &UnboundedSender<Command>) {
        let key = next_prev_key(key);
        let Some(inbox) = self.inbox.as_ref() else {
            return;
        };
        let len = inbox.items.len();
        let cursor = inbox.cursor;
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('A') => {
                self.inbox = None;
                self.status = "approvals closed".into();
            }
            KeyCode::Char('j') | KeyCode::Down => {
                if let Some(inbox) = self.inbox.as_mut() {
                    inbox.cursor = wrap_step(cursor, len, 1);
                }
            }
            KeyCode::Char('k') | KeyCode::Up => {
                if let Some(inbox) = self.inbox.as_mut() {
                    inbox.cursor = wrap_step(cursor, len, -1);
                }
            }
            KeyCode::Char('b') | KeyCode::Char('B')
                if key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                if let Some(inbox) = self.inbox.as_mut() {
                    inbox.cursor = cursor.saturating_sub(10);
                }
            }
            KeyCode::Char('f') | KeyCode::Char('F')
                if key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                if let Some(inbox) = self.inbox.as_mut() {
                    inbox.cursor = (cursor + 10).min(len.saturating_sub(1));
                }
            }
            KeyCode::Char('y') | KeyCode::Char('n') => {
                let Some(item) = self
                    .inbox
                    .as_ref()
                    .and_then(|inbox| inbox.items.get(cursor))
                else {
                    return;
                };
                let session_id = item.session_id.clone();
                let decision = if key.code == KeyCode::Char('y') {
                    ApprovalDecision::Approve
                } else {
                    ApprovalDecision::Deny
                };
                self.respond_approval_for(&session_id, decision, None, None, tx);
            }
            KeyCode::Enter => {
                let session_id = self
                    .inbox
                    .as_ref()
                    .and_then(|inbox| inbox.items.get(cursor))
                    .map(|item| item.session_id.clone());
                self.inbox = None;
                let Some(session_id) = session_id else {
                    return;
                };
                if let Some(index) = self
                    .sessions
                    .iter()
                    .position(|session| session.id == session_id)
                {
                    self.select_session(index, tx);
                } else {
                    self.status = "that session is no longer listed".into();
                }
            }
            _ => {}
        }
    }

    pub(super) fn handle_process_key(&mut self, key: KeyEvent, tx: &UnboundedSender<Command>) {
        if matches!(key.code, KeyCode::Esc | KeyCode::Char('q')) {
            self.process_view = None;
            self.status = "processes closed".into();
            return;
        }
        let key = next_prev_key(key);
        let Some(view) = &mut self.process_view else {
            return;
        };
        let len = view.processes.len();
        match key.code {
            KeyCode::Char('j') | KeyCode::Down => {
                view.cursor = wrap_step(view.cursor, len, 1);
                if let Some(process) = view.selected() {
                    let process_id = process.id.clone();
                    let _ = tx.send(Command::ProcessOutput { process_id });
                }
            }
            KeyCode::Char('k') | KeyCode::Up => {
                view.cursor = wrap_step(view.cursor, len, -1);
                if let Some(process) = view.selected() {
                    let process_id = process.id.clone();
                    let _ = tx.send(Command::ProcessOutput { process_id });
                }
            }
            KeyCode::Char('g') => view.scroll = usize::MAX / 2,
            KeyCode::Char('G') => view.scroll = 0,
            KeyCode::PageUp => view.scroll = view.scroll.saturating_add(20),
            KeyCode::PageDown => view.scroll = view.scroll.saturating_sub(20),
            KeyCode::Char('b') | KeyCode::Char('B')
                if key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                view.scroll = view.scroll.saturating_add(20);
            }
            KeyCode::Char('f') | KeyCode::Char('F')
                if key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                view.scroll = view.scroll.saturating_sub(20);
            }
            KeyCode::Char('r') => {
                let session_id = view.session_id.clone();
                let _ = tx.send(Command::ProcessList { session_id });
                if let Some(process) = view.selected() {
                    let process_id = process.id.clone();
                    let _ = tx.send(Command::ProcessOutput { process_id });
                }
            }
            KeyCode::Enter => {
                if let Some(process) = view.selected() {
                    let process_id = process.id.clone();
                    let _ = tx.send(Command::ProcessOutput { process_id });
                }
            }
            KeyCode::Char('x') => {
                if let Some(process) = view.selected() {
                    if !process.status.is_running() {
                        self.status = "process is not running".into();
                        return;
                    }
                    let process_id = process.id.clone();
                    let _ = tx.send(Command::ProcessKill { process_id });
                }
            }
            _ => {}
        }
    }

    pub(super) fn handle_picker_key(&mut self, key: KeyEvent, tx: &UnboundedSender<Command>) {
        let Some(kind) = self.picker.as_ref().map(|picker| picker.kind) else {
            return;
        };
        // Ctrl-J / Ctrl-K / Ctrl-N / Ctrl-P are the vim-friendly next/previous
        // bindings; j/k still type into the query.
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            match key.code {
                KeyCode::Char('j') | KeyCode::Char('n') => {
                    self.move_picker(1);
                    return;
                }
                KeyCode::Char('k') | KeyCode::Char('p') => {
                    self.move_picker(-1);
                    return;
                }
                KeyCode::Char('b') | KeyCode::Char('B') => {
                    self.move_picker(-10);
                    return;
                }
                KeyCode::Char('f') | KeyCode::Char('F') => {
                    self.move_picker(10);
                    return;
                }
                // Ctrl-R re-crawls the provider catalogs. The daemon serves a
                // stale list immediately, so this is the only way to see a
                // provider's new models without waiting out the TTL.
                KeyCode::Char('r') | KeyCode::Char('R')
                    if matches!(kind, PickerKind::Models | PickerKind::PlanModels) =>
                {
                    if let Some(picker) = &mut self.picker {
                        picker.loading = true;
                    }
                    self.status = "model: refreshing provider catalogs…".into();
                    let _ = tx.send(Command::ListModels { refresh: true });
                    return;
                }
                // Terminals without kitty keyboard disambiguation report
                // Ctrl-J as Ctrl-Enter, so treat it as "next" too.
                KeyCode::Enter => {
                    self.move_picker(1);
                    return;
                }
                _ => {}
            }
        }
        match key.code {
            KeyCode::Esc => {
                if kind == PickerKind::Themes {
                    self.cancel_theme_picker();
                } else {
                    self.picker = None;
                }
                self.pending_rewind = None;
                self.pending_message_seq = None;
            }
            KeyCode::Up => self.move_picker(-1),
            KeyCode::Down => self.move_picker(1),
            KeyCode::Enter => self.picker_enter(kind, tx),
            KeyCode::Char(' ')
                if kind == PickerKind::Mcp
                    && !key.modifiers.contains(KeyModifiers::CONTROL)
                    && !key.modifiers.contains(KeyModifiers::ALT) =>
            {
                // Space flips the highlighted server; typing still filters.
                if let Some(server) = self.selected_mcp_server() {
                    let enabled = !server.enabled;
                    let name = server.name;
                    let _ = tx.send(Command::SetMcpEnabled {
                        name: name.clone(),
                        enabled,
                    });
                    self.status = format!(
                        "mcp: {name} {}",
                        if enabled {
                            "enabling…"
                        } else {
                            "disabling…"
                        }
                    );
                }
            }
            KeyCode::Char(' ')
                if kind == PickerKind::Diff
                    && !key.modifiers.contains(KeyModifiers::CONTROL)
                    && !key.modifiers.contains(KeyModifiers::ALT) =>
            {
                // Space picks hunks; typing still filters. Without this the
                // space would land in the query and hide every row.
                self.toggle_diff_pick();
            }
            // The board is where work is dispatched now that the project page
            // is about sessions and the coordinator's conversation.
            KeyCode::Char('r') | KeyCode::Char('x')
                if kind == PickerKind::Tasks
                    && !key.modifiers.contains(KeyModifiers::CONTROL)
                    && !key.modifiers.contains(KeyModifiers::ALT) =>
            {
                let Some(task_id) = self.selected_picker_value() else {
                    return;
                };
                let Some(project_id) = self
                    .focused_view()
                    .and_then(|view| view.session.project_id.clone())
                else {
                    self.status = "tasks: this session belongs to no project".into();
                    return;
                };
                if key.code == KeyCode::Char('r') {
                    self.status = "routing task…".into();
                    let _ = tx.send(Command::RouteTask {
                        project_id,
                        task_id,
                    });
                } else {
                    self.status = "cancelling task…".into();
                    let _ = tx.send(Command::CancelTask {
                        project_id,
                        task_id,
                    });
                }
            }
            KeyCode::Backspace => {
                if let Some(picker) = &mut self.picker {
                    picker.query.pop();
                    picker.selected = 0;
                }
                self.note_picker_query_change(kind);
            }
            KeyCode::Char(c)
                if !key.modifiers.contains(KeyModifiers::CONTROL)
                    && !key.modifiers.contains(KeyModifiers::ALT) =>
            {
                if let Some(picker) = &mut self.picker {
                    picker.query.push(c);
                    picker.selected = 0;
                }
                self.note_picker_query_change(kind);
            }
            _ => {}
        }
        self.preview_theme_selection();
    }

    /// Content search is provider-backed: clear the old rows now and let the
    /// next tick coalesce rapid keystrokes into one daemon request.
    pub(super) fn note_picker_query_change(&mut self, kind: PickerKind) {
        if kind != PickerKind::Grep && kind != PickerKind::Plugin {
            return;
        }
        self.picker_query_due = true;
        if let Some(picker) = &mut self.picker {
            picker.clear_items();
            picker.selected = 0;
            picker.loading = kind == PickerKind::Plugin || !picker.query.trim().is_empty();
        }
    }

    pub(super) fn move_picker(&mut self, delta: i32) {
        let filtered = self.picker_filtered();
        let len = filtered.len();
        // Command-palette category headers are visual separators: skip them
        // when stepping or paging.
        let selectable: Vec<bool> = match &self.picker {
            Some(picker) => filtered
                .iter()
                .map(|&index| !picker.items.get(index).is_some_and(is_command_header))
                .collect(),
            None => Vec::new(),
        };
        if let Some(picker) = &mut self.picker {
            if len == 0 {
                picker.selected = 0;
            } else {
                let current = picker.selected.min(len - 1);
                let step = if delta.unsigned_abs() == 1 {
                    // Step navigation cycles; page jumps still stop at the ends.
                    let target =
                        (current as isize + delta.signum() as isize).rem_euclid(len as isize);
                    selectable_after(&selectable, target, delta.signum() as isize)
                } else {
                    let target = (current as i32 + delta).clamp(0, len as i32 - 1) as isize;
                    selectable_after(&selectable, target, delta.signum() as isize)
                };
                picker.selected = step;
            }
        }
        self.preview_theme_selection();
    }

    /// Recolor the TUI for the theme under the picker cursor. The original
    /// palette is restored by Esc, so browsing never leaves a half-applied
    /// theme behind.
    ///
    /// The palette is only staged here. A theme change re-renders the whole
    /// transcript and re-encodes every formula image, so applying it per
    /// keystroke makes a held arrow key reflow the session once per row. The
    /// next tick applies whatever the cursor last landed on.
    pub(super) fn preview_theme_selection(&mut self) {
        if self.picker.as_ref().map(|picker| picker.kind) != Some(PickerKind::Themes) {
            return;
        }
        let Some((config, original)) = self.theme_picker_backup.clone() else {
            return;
        };
        let selected = self
            .picker
            .as_ref()
            .map(|picker| picker.selected)
            .unwrap_or(0);
        let value = self
            .picker_filtered()
            .get(selected)
            .copied()
            .and_then(|index| {
                self.picker
                    .as_ref()
                    .and_then(|picker| picker.items.get(index))
                    .map(|item| item.value.clone())
            });
        let Some(value) = value else {
            self.theme_preview = Some(original);
            return;
        };
        let mut config = config;
        config.preset = (value != THEME_INHERIT_VALUE).then_some(value);
        self.theme_preview = Some(Theme::from_config(&config));
    }

    /// Apply the colorscheme staged by the picker. Runs from the tick so a
    /// burst of arrow keys costs one reflow instead of one per row.
    pub(super) fn flush_theme_preview(&mut self) {
        let Some(theme) = self.theme_preview.take() else {
            return;
        };
        if self.picker.as_ref().map(|picker| picker.kind) != Some(PickerKind::Themes) {
            return;
        }
        self.theme = theme;
    }

    pub(super) fn cancel_theme_picker(&mut self) {
        self.theme_preview = None;
        if let Some((config, theme)) = self.theme_picker_backup.take() {
            self.theme_config = config;
            self.theme = theme;
            self.status = "colorscheme unchanged".into();
        }
        self.picker = None;
    }

    pub(super) fn apply_theme_picker(&mut self, value: &str) {
        self.theme_picker_backup = None;
        self.theme_config.preset = (value != THEME_INHERIT_VALUE).then(|| value.to_string());
        self.theme = Theme::from_config(&self.theme_config);
        self.status = if value == THEME_INHERIT_VALUE {
            format!("colorscheme → {THEME_INHERIT_VALUE}")
        } else if let Some(source) = self.theme_config.source() {
            format!("colorscheme → {} ({})", source.name(), source.description())
        } else {
            format!("colorscheme → {value}")
        };
        self.picker = None;
    }

    /// Preset to persist for the next launch: the applied colorscheme, or the
    /// `inherit` sentinel when the user cleared it.
    pub(crate) fn theme_pref(&self) -> String {
        self.theme_config
            .preset
            .clone()
            .unwrap_or_else(|| THEME_INHERIT_VALUE.to_string())
    }

    /// Apply an `/interrupt` choice. The policy is stored on the session, so
    /// every client attached to it agrees. It never changes whether the daemon
    /// asks, only whether a card may take the keyboard.
    pub(super) fn set_interrupt(&mut self, policy: InterruptPolicy, tx: &UnboundedSender<Command>) {
        let Some(session_id) = self.focused_session_id() else {
            self.status = "interrupt: no session".into();
            return;
        };
        // Update locally first so a second `/interrupt` keeps moving before the
        // round-trip lands; the session event reconciles the final state.
        if let Some(view) = self.focused_view_mut() {
            view.session.interrupt = policy;
        }
        let _ = tx.send(Command::SetInterrupt { session_id, policy });
        self.status = match policy {
            InterruptPolicy::Always => "interrupt: always".to_string(),
            InterruptPolicy::Focused => "interrupt: focused (background panes wait)".to_string(),
            InterruptPolicy::Never => {
                "interrupt: never (cards wait; /approvals answers them)".to_string()
            }
        };
    }

    /// Apply an `/ask` choice. This decides whether the agent may stop and ask
    /// at all: `never` drops the question tool, auto-approves cards the rules
    /// would have raised, and tells the agent to decide and verify on its own.
    pub(super) fn set_ask(&mut self, policy: eix_core::AskPolicy, tx: &UnboundedSender<Command>) {
        let Some(session_id) = self.focused_session_id() else {
            self.status = "ask: no session".into();
            return;
        };
        // Update locally first so a second `/ask` keeps moving before the
        // round-trip lands; the session event reconciles the final state.
        if let Some(view) = self.focused_view_mut() {
            view.session.ask = policy;
        }
        let _ = tx.send(Command::SetAsk { session_id, policy });
        self.status = format!("ask: {} ({})", policy.as_str(), policy.hint());
    }

    /// Rows for the open picker: session indices or item indices. The result is
    /// cached until the query or the source rows change, because both the draw
    /// path and key handling ask for it more than once per keystroke.
    pub(super) fn picker_filtered(&mut self) -> Vec<usize> {
        let Some(kind) = self.picker.as_ref().map(|picker| picker.kind) else {
            return Vec::new();
        };
        let sessions_rev = if kind == PickerKind::Sessions {
            self.sessions_fingerprint()
        } else {
            0
        };
        let subagents_rev = if kind == PickerKind::SubagentActivity {
            self.subagents_fingerprint()
        } else {
            0
        };
        {
            let Some(picker) = self.picker.as_ref() else {
                return Vec::new();
            };
            let filter = &picker.filter;
            if filter.valid
                && filter.kind == Some(kind)
                && filter.query == picker.query
                && filter.items_rev == picker.items_rev
                && filter.sessions_rev == sessions_rev
                && filter.subagents_rev == subagents_rev
            {
                return filter.rows.clone();
            }
        }
        let rows = match kind {
            PickerKind::Sessions => self.filtered_sessions(),
            PickerKind::SubagentActivity => self.filtered_subagents(),
            _ => self.filtered_items(),
        };
        if let Some(picker) = self.picker.as_mut() {
            picker.filter = PickerFilterCache {
                kind: Some(kind),
                query: picker.query.clone(),
                items_rev: picker.items_rev,
                sessions_rev,
                subagents_rev,
                rows: rows.clone(),
                valid: true,
            };
        }
        rows
    }

    /// Fingerprint of the focused session's child agents. `subagents_rev`
    /// covers event and delta updates; the session id separates two views that
    /// happen to share the same revision counter.
    fn subagents_fingerprint(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        if let Some(view) = self.focused_view() {
            view.session.id.hash(&mut hasher);
            view.subagents_rev.hash(&mut hasher);
        }
        hasher.finish()
    }

    /// Fuzzy-filter the focused session's child agents in stable name order.
    fn filtered_subagents(&self) -> Vec<usize> {
        let Some(view) = self.focused_view() else {
            return Vec::new();
        };
        let agents = view.subagents_sorted();
        let query = self
            .picker
            .as_ref()
            .map(|picker| picker.query.trim().to_lowercase())
            .unwrap_or_default();
        if query.is_empty() {
            return (0..agents.len()).collect();
        }
        let mut hits: Vec<(i32, usize)> = agents
            .iter()
            .enumerate()
            .filter_map(|(index, (id, agent))| {
                let status = match agent.status {
                    transcript::SubagentStatus::Running => "running",
                    transcript::SubagentStatus::Completed => "done",
                    transcript::SubagentStatus::Failed => "failed",
                };
                let haystack =
                    format!("{} {status} {} {}", agent.name, agent.call_id, id).to_lowercase();
                fuzzy_score(&query, &haystack).map(|score| (score, index))
            })
            .collect();
        hits.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        hits.into_iter().map(|(_, index)| index).collect()
    }

    /// Cheap fingerprint of the fields the session filter reads. Session rows
    /// also show live status, but that does not change the matched order.
    fn sessions_fingerprint(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        for session in self.sessions.iter().filter(|session| !session.is_agent()) {
            session.id.hash(&mut hasher);
            session.name.hash(&mut hasher);
            session.cwd.hash(&mut hasher);
            // Scoped project pickers order by `updated_at`; a live session
            // update must invalidate the cached row order.
            session.updated_at.hash(&mut hasher);
        }
        hasher.finish()
    }

    pub(super) fn filtered_items(&self) -> Vec<usize> {
        let Some(picker) = &self.picker else {
            return Vec::new();
        };
        // Grep rows are already filtered and ordered by the daemon. Running
        // the fuzzy matcher again would reorder matches and drop rows because
        // the query usually matches the content detail, not the path:line
        // label.
        if picker.kind == PickerKind::Grep {
            return (0..picker.items.len()).collect();
        }
        let query = picker.query.trim().to_lowercase();
        if query.is_empty() {
            return (0..picker.items.len()).collect();
        }
        let mut hits: Vec<(i32, usize)> = picker
            .items
            .iter()
            .enumerate()
            .filter_map(|(index, item)| {
                if picker.kind == PickerKind::Commands && is_command_header(item) {
                    return None;
                }
                let mut haystack = format!(
                    "{} {} {}",
                    item.label,
                    item.value,
                    item.detail.as_deref().unwrap_or_default()
                )
                .to_lowercase();
                // Project rows are paths; let a session name find its project
                // even when the directory is the only thing shown.
                if picker.kind == PickerKind::Projects {
                    for session in self
                        .sessions
                        .iter()
                        .filter(|session| !session.is_agent())
                        // Compare project roots, not cwds: a session in a
                        // linked worktree belongs to the same project row.
                        .filter(|session| {
                            self.session_project_root(session).to_string_lossy() == item.value
                        })
                    {
                        haystack.push(' ');
                        haystack.push_str(&session.name.to_lowercase());
                    }
                }
                fuzzy_score(&query, &haystack).map(|score| (score, index))
            })
            .collect();
        hits.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        hits.into_iter().map(|(_, index)| index).collect()
    }

    /// `value` of the row under the cursor in the current filtered order.
    pub(super) fn selected_picker_value(&self) -> Option<String> {
        let filtered = self.filtered_items();
        let selected = self.picker.as_ref()?.selected;
        let index = *filtered.get(selected)?;
        self.picker
            .as_ref()?
            .items
            .get(index)
            .filter(|item| !is_command_header(item))
            .map(|item| item.value.clone())
    }

    /// MCP server row under the picker cursor, if the MCP picker is open.
    fn selected_mcp_server(&mut self) -> Option<eix_core::McpServerInfo> {
        if self.picker.as_ref().map(|picker| picker.kind) != Some(PickerKind::Mcp) {
            return None;
        }
        let filtered = self.picker_filtered();
        let selected = self.picker.as_ref()?.selected;
        let index = *filtered.get(selected)?;
        let name = self.picker.as_ref()?.items.get(index)?.value.clone();
        self.mcp_servers
            .iter()
            .find(|server| server.name == name)
            .cloned()
    }

    /// Route a mouse event to the open picker. Every event is consumed: the
    /// dialog is modal, so a click behind it must not reach the transcript.
    pub(super) fn picker_mouse(&mut self, mouse: MouseEvent, tx: &UnboundedSender<Command>) {
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                let Some(index) = self.picker_row_areas.iter().find_map(|(rect, index)| {
                    (mouse.column >= rect.x
                        && mouse.column < rect.x.saturating_add(rect.width)
                        && mouse.row >= rect.y
                        && mouse.row < rect.y.saturating_add(rect.height))
                    .then_some(*index)
                }) else {
                    return;
                };
                let Some(kind) = self.picker.as_ref().map(|picker| picker.kind) else {
                    return;
                };
                if let Some(picker) = self.picker.as_mut() {
                    picker.selected = index;
                }
                // Run the clicked action instead of only highlighting it.
                self.picker_enter(kind, tx);
            }
            MouseEventKind::ScrollUp => self.move_picker(-1),
            MouseEventKind::ScrollDown => self.move_picker(1),
            _ => {}
        }
    }

    pub(super) fn picker_enter(&mut self, kind: PickerKind, tx: &UnboundedSender<Command>) {
        let filtered = self.picker_filtered();
        let Some(selected) = self.picker.as_ref().map(|picker| picker.selected) else {
            return;
        };
        let Some(index) = filtered.get(selected).copied() else {
            return;
        };
        let item = self
            .picker
            .as_ref()
            .and_then(|picker| picker.items.get(index));
        if item.is_some_and(is_command_header) {
            return;
        }
        let value = item.map(|item| item.value.clone());
        match kind {
            PickerKind::Plugin => {
                let provider = self
                    .picker
                    .as_ref()
                    .and_then(|picker| picker.provider.clone());
                self.picker = None;
                if let (Some(provider), Some(value)) = (provider, value) {
                    let _ = tx.send(Command::PluginUiAction {
                        plugin: provider.plugin,
                        id: provider.id,
                        action: "picked".into(),
                        values: serde_json::json!({ "item": value }),
                    });
                    self.status = "plugin picker: selection sent".into();
                }
            }
            PickerKind::Sessions => {
                self.picker = None;
                self.open_or_focus_session(index, tx);
            }
            PickerKind::Projects => {
                let Some(value) = value else {
                    return;
                };
                let Some(group) = self
                    .project_groups()
                    .into_iter()
                    .find(|group| group.cwd.to_string_lossy() == value)
                else {
                    self.picker = None;
                    return;
                };
                self.picker = None;
                let count = group.sessions.len();
                let cwd = group.cwd;
                // Drill into the project's own sessions, newest first, so the
                // user can search and pick one instead of being forced onto
                // the most recent session.
                self.open_picker(PickerKind::Sessions, tx);
                if let Some(picker) = self.picker.as_mut() {
                    picker.scope = Some(cwd.clone());
                    picker.selected = 0;
                }
                self.status = format!(
                    "project · {} · {count} session{}",
                    cwd.display(),
                    if count == 1 { "" } else { "s" }
                );
            }
            PickerKind::Files | PickerKind::Grep => {
                if let Some(value) = value {
                    self.picker = None;
                    self.insert_prompt(&format!("@{value}"));
                }
            }
            PickerKind::Images => {
                if let Some(value) = value {
                    self.picker = None;
                    self.insert_prompt(&format!("@{value}"));
                    if !self.pending_images.contains(&value) {
                        self.pending_images.push(value.clone());
                    }
                    self.status = format!(
                        "attached {value} · {} image(s) for the next prompt",
                        self.pending_images.len()
                    );
                }
            }
            PickerKind::Git => {
                if let Some(value) = value {
                    self.picker = None;
                    self.insert_prompt(&value);
                }
            }
            PickerKind::Commands => {
                if let Some(value) = value {
                    self.picker = None;
                    let line = self
                        .commands
                        .iter()
                        .find(|spec| spec.name == value)
                        .map(|spec| {
                            if spec.args.is_empty() {
                                format!("/{}", spec.name)
                            } else {
                                format!("/{} ", spec.name)
                            }
                        })
                        .unwrap_or_else(|| format!("/{value}"));
                    // The palette is an overlay over a possibly non-empty
                    // draft, so run the command without clearing the prompt.
                    self.handle_command_text(&line, tx, false);
                }
            }
            PickerKind::Models => {
                if let Some(value) = value {
                    self.picker = None;
                    if let Some(session_id) = self.focused_session_id() {
                        let model = (value != "@default").then_some(value);
                        let _ = tx.send(Command::SetModel { session_id, model });
                        self.status = "switching model…".into();
                    }
                }
            }
            PickerKind::PlanModels => {
                if let Some(value) = value {
                    self.picker = None;
                    if let Some(session_id) = self.focused_session_id() {
                        let model = (value != "@default").then_some(value);
                        let _ = tx.send(Command::SetPlanModel { session_id, model });
                        self.status = "switching Plan model…".into();
                    }
                }
            }
            PickerKind::Effort => {
                if let Some(value) = value {
                    self.picker = None;
                    if self.set_reasoning(&value, tx) {
                        self.status = format!("effort: {value}");
                    }
                }
            }
            PickerKind::Interrupt => {
                if let Some(value) = value {
                    self.picker = None;
                    if let Some(policy) = InterruptPolicy::parse(&value) {
                        self.set_interrupt(policy, tx);
                    }
                }
            }
            PickerKind::Ask => {
                if let Some(value) = value {
                    self.picker = None;
                    if let Some(policy) = AskPolicy::parse(&value) {
                        self.set_ask(policy, tx);
                    }
                }
            }
            PickerKind::Editor => {
                if let Some(value) = value {
                    self.picker = None;
                    if let Some(flavour) = crate::tui::prefs::parse_editor(&value) {
                        self.set_editor_flavour(flavour);
                    }
                }
            }
            PickerKind::Agents => {
                if let Some(value) = value {
                    self.picker = None;
                    if let Some(session_id) = self.focused_session_id() {
                        let agent = (value != "@default").then_some(value);
                        let _ = tx.send(Command::SetAgent { session_id, agent });
                        self.status = "switching agent…".into();
                    }
                }
            }
            PickerKind::Subagents => {
                self.picker = None;
                if let Some(value) = value {
                    match value.parse::<usize>() {
                        Ok(value) => self.set_subagent_concurrency(value, tx),
                        Err(_) => {
                            self.error = Some("invalid subagent concurrency value".into());
                        }
                    }
                }
            }
            PickerKind::SubagentActivity => {
                let child = self.focused_view().and_then(|view| {
                    view.subagents_sorted()
                        .get(index)
                        .map(|(id, _)| (*id).to_string())
                });
                self.picker = None;
                if let Some(child) = child {
                    self.open_or_focus_session_id(child, tx);
                }
            }
            PickerKind::Modes => {
                if let Some(value) = value {
                    self.picker = None;
                    self.command_mode(&value, tx);
                }
            }
            PickerKind::Timeline => {
                if let Some(value) = value {
                    self.picker = None;
                    if let Ok(seq) = value.parse::<u64>() {
                        if let Some(view) = self.focused_view_mut() {
                            view.history_jump = Some(seq);
                        }
                        self.jump_to_user_seq(seq);
                    }
                }
            }
            PickerKind::Skills => {
                if let Some(value) = value {
                    // Insert a mention like the file picker; the model resolves
                    // the skill through `available_skills` / `use_skill`.
                    self.picker = None;
                    self.input.insert_text(&format!("@{value}"));
                    self.focus = Focus::Input;
                    self.status = format!("inserted @{value}");
                }
            }
            PickerKind::Themes => {
                if let Some(value) = value {
                    self.apply_theme_picker(&value);
                }
            }
            PickerKind::Rewind => {
                if let Some(value) = value {
                    match value.parse::<u64>() {
                        Ok(seq) => {
                            self.picker = None;
                            self.pending_rewind = Some(seq);
                            self.open_picker(PickerKind::RewindScope, tx);
                        }
                        Err(_) => self.error = Some("invalid checkpoint".into()),
                    }
                }
            }
            PickerKind::Revert => {
                let Some(value) = value else {
                    return;
                };
                self.picker = None;
                let Some(session_id) = self.focused_session_id() else {
                    return;
                };
                match value.parse::<u64>() {
                    Ok(seq) => {
                        let _ = tx.send(Command::RevertTurn {
                            session_id,
                            at_seq: seq,
                        });
                        self.status = format!("reverting e{seq}…");
                    }
                    Err(_) => self.error = Some("invalid user message".into()),
                }
            }
            PickerKind::Fork => {
                let Some(value) = value else {
                    return;
                };
                self.picker = None;
                if value == "@all" {
                    self.fork_focused(tx, None);
                    return;
                }
                match value.parse::<u64>() {
                    Ok(seq) => self.fork_focused(tx, Some(seq)),
                    Err(_) => self.error = Some("invalid fork point".into()),
                }
            }
            PickerKind::MessageActions => {
                let at_seq = self.pending_message_seq.take();
                self.picker = None;
                let (Some(at_seq), Some(action), Some(session_id)) =
                    (at_seq, value, self.focused_session_id())
                else {
                    return;
                };
                match action.as_str() {
                    "revert" => {
                        let _ = tx.send(Command::RevertTurn { session_id, at_seq });
                        self.status = format!("reverting only e{at_seq}'s file changes…");
                    }
                    "fork" => self.fork_focused(tx, Some(at_seq)),
                    "rewind" => {
                        let scope = eix_core::RewindScope::Both;
                        let _ = tx.send(Command::Rewind {
                            session_id,
                            at_seq,
                            scope,
                        });
                        self.status = format!("rewinding to e{at_seq} · {}", scope.label());
                    }
                    other => self.error = Some(format!("unknown message action {other:?}")),
                }
            }
            PickerKind::RewindScope => {
                let at_seq = self.pending_rewind.take();
                self.picker = None;
                if let Some(at_seq) = at_seq {
                    let scope = match value.as_deref() {
                        Some("chat") => Some(eix_core::RewindScope::Conversation),
                        Some("files") => Some(eix_core::RewindScope::Files),
                        Some("both") | None => Some(eix_core::RewindScope::Both),
                        Some(other) => {
                            self.error = Some(format!("unknown rewind scope {other:?}"));
                            None
                        }
                    };
                    if let (Some(scope), Some(session_id)) = (scope, self.focused_session_id()) {
                        let _ = tx.send(Command::Rewind {
                            session_id,
                            at_seq,
                            scope,
                        });
                        self.status = format!("rewinding to e{at_seq} · {}", scope.label());
                    }
                }
            }
            PickerKind::Diff => {
                // Picked hunks are the instruction; the row under the cursor is
                // only what was marked last. Enter on a hunk row stages that
                // hunk, so the common case needs no Space at all.
                let (items, mut marks) = self
                    .picker
                    .as_ref()
                    .map(|picker| (picker.items.clone(), picker.marks.clone()))
                    .unwrap_or_default();
                if marks.is_empty() {
                    if let Some(value) = value.as_deref() {
                        if diff_hunk_row(value).is_some() {
                            marks.push(value.to_string());
                        }
                    }
                }
                if !marks.is_empty() {
                    match picked_hunk_patch(&items, &marks) {
                        Some((unstage, patch)) => {
                            let count = marks.len();
                            self.picker = None;
                            self.apply_hunk_patch(patch, unstage);
                            self.status = format!(
                                "{} {count} hunk(s)…",
                                if unstage { "unstaging" } else { "staging" }
                            );
                        }
                        // Mixing directions in one `git apply` is not possible,
                        // and a stale pick means the diff changed under it.
                        None => {
                            self.status =
                                "diff: picks must all stage or all unstage; Esc clears them".into();
                        }
                    }
                    return;
                }
                if let Some(value) = value {
                    let preview = self
                        .picker
                        .as_ref()
                        .and_then(|picker| picker.items.get(index))
                        .and_then(|item| item.preview.clone())
                        .unwrap_or_default();
                    self.picker = None;
                    self.open_text_view(format!("diff · {value}"), &preview);
                    self.status = "diff · j/k scroll · Esc close".into();
                }
            }
            // A help row is prose: there is nothing to insert or run, so
            // picking one just closes the list.
            PickerKind::Mcp | PickerKind::Todos | PickerKind::Tasks | PickerKind::GitHelp => {
                self.picker = None;
            }
        }
    }

    pub(super) fn open_picker(&mut self, kind: PickerKind, tx: &UnboundedSender<Command>) {
        // A picker opening clears any half-finished Esc gesture.
        self.reset_esc();
        self.picker_query_due = false;
        // Switching from one picker to another must not keep a previewed theme.
        self.theme_preview = None;
        if let Some((config, theme)) = self.theme_picker_backup.take() {
            self.theme_config = config;
            self.theme = theme;
        }
        let mut picker = Picker::new(kind);
        if kind == PickerKind::Grep {
            if self.focused_view().is_none() {
                self.status = "attach a session first".into();
                return;
            }
            self.status = "grep: type to search".into();
            self.picker = Some(picker);
            return;
        }
        if let Some(provider) = kind.data_kind() {
            let Some(session_id) = self.focused_view().map(|view| view.session.id.clone()) else {
                self.status = "attach a session first".into();
                return;
            };
            picker.loading = true;
            self.status = format!("{provider}: loading…");
            let _ = tx.send(Command::PickerData {
                session_id,
                kind: provider.to_string(),
                query: None,
            });
        } else if kind == PickerKind::Commands {
            picker.set_items(command_items(&self.commands));
            picker.selected = picker
                .items
                .iter()
                .position(|item| !is_command_header(item))
                .unwrap_or(0);
        } else if kind == PickerKind::Models {
            picker.loading = true;
            self.status = "model: loading provider catalogs…".into();
            let _ = tx.send(Command::ListModels { refresh: false });
        } else if kind == PickerKind::PlanModels {
            picker.loading = true;
            self.status = "plan model: loading provider catalogs…".into();
            let _ = tx.send(Command::ListModels { refresh: false });
        } else if kind == PickerKind::Agents {
            let Some(session_id) = self.focused_session_id() else {
                self.status = "attach a session first".into();
                return;
            };
            picker.loading = true;
            self.status = "agents: loading…".into();
            let _ = tx.send(Command::ListAgents { session_id });
        } else if kind == PickerKind::Subagents {
            let current = self.subagent_concurrency;
            picker.set_items(subagent_picker_items(current));
            picker.selected = picker
                .items
                .iter()
                .position(|item| item.value == current.to_string())
                .unwrap_or(0);
            self.status = format!("subagents: {current} concurrent (runtime)");
        } else if kind == PickerKind::SubagentActivity {
            let Some(view) = self.focused_view() else {
                self.status = "attach a session first".into();
                return;
            };
            let running = view
                .subagents
                .values()
                .filter(|agent| agent.status == transcript::SubagentStatus::Running)
                .count();
            self.status = format!(
                "subagents: {running} running / {} total · Enter opens a child pane",
                view.subagents.len()
            );
        } else if kind == PickerKind::Modes {
            let Some(current) = self.focused_view().map(|view| view.session.mode) else {
                self.status = "attach a session first".into();
                return;
            };
            picker.set_items(mode_picker_items(current));
            picker.selected = picker
                .items
                .iter()
                .position(|item| item.value == current.as_str())
                .unwrap_or(0);
            let suffix = if current.is_chat() {
                " (chat only)"
            } else if current.is_read_only() {
                " (read-only)"
            } else {
                ""
            };
            self.status = format!("mode: {}{suffix}", current.label());
        } else if kind == PickerKind::Effort {
            let (_, current) = split_model_variant(self.model());
            let current = current.unwrap_or("medium");
            picker.set_items(effort_picker_items());
            picker.selected = picker
                .items
                .iter()
                .position(|item| item.value == current)
                .unwrap_or(1);
            self.status = format!("effort: {current}");
        } else if kind == PickerKind::Interrupt {
            let current = self
                .focused_view()
                .map(|view| view.session.interrupt)
                .unwrap_or_default();
            picker.set_items(interrupt_picker_items(current));
            picker.selected = picker
                .items
                .iter()
                .position(|item| item.value == current.as_str())
                .unwrap_or(0);
            self.status = format!("interrupt: {}", current.as_str());
        } else if kind == PickerKind::Ask {
            let current = self
                .focused_view()
                .map(|view| view.session.ask)
                .unwrap_or_default();
            picker.set_items(ask_picker_items(current));
            picker.selected = picker
                .items
                .iter()
                .position(|item| item.value == current.as_str())
                .unwrap_or(0);
            self.status = format!("ask: {}", current.as_str());
        } else if kind == PickerKind::Editor {
            let current = self.input.is_plain();
            picker.set_items(editor_picker_items(current));
            picker.selected = picker
                .items
                .iter()
                .position(|item| {
                    item.value
                        == if current {
                            crate::tui::prefs::EDITOR_PLAIN
                        } else {
                            crate::tui::prefs::EDITOR_VIM
                        }
                })
                .unwrap_or(0);
            self.status = format!("editor: {}", if current { "plain" } else { "vim" });
        } else if kind == PickerKind::Timeline {
            let Some(view) = self.focused_view() else {
                self.status = "attach a session first".into();
                return;
            };
            let since = chrono::Utc::now().timestamp_millis() - 3 * 24 * 60 * 60 * 1000;
            let recent: Vec<_> = view
                .events
                .iter()
                .filter(|event| event.ts >= since)
                .cloned()
                .collect();
            picker.set_items(timeline_picker_items(&recent));
            let _ = tx.send(Command::InputHistory {
                session_id: view.session.id.clone(),
                since,
            });
            self.status = "timeline: loading last 3 days…".into();
        } else if kind == PickerKind::Rewind {
            let Some(view) = self.focused_view() else {
                self.status = "attach a session first".into();
                return;
            };
            picker.set_items(timeline_picker_items(&view.events));
            self.status = format!("rewind: {} checkpoint(s)", picker.items.len());
        } else if kind == PickerKind::Revert {
            let Some(view) = self.focused_view() else {
                self.status = "attach a session first".into();
                return;
            };
            let items: Vec<_> = timeline_picker_items(&view.events)
                .into_iter()
                .map(|item| {
                    let label = format!("e{}  {}", item.value, item.label);
                    item.with_label(label)
                })
                .collect();
            if items.is_empty() {
                self.status = "revert: no user message to pick from".into();
                self.picker = None;
                return;
            }
            picker.set_items(items);
            self.status = format!("revert: search {} user message(s)", picker.items.len());
        } else if kind == PickerKind::Fork {
            let Some(view) = self.focused_view() else {
                self.status = "attach a session first".into();
                return;
            };
            let mut items: Vec<_> = timeline_picker_items(&view.events)
                .into_iter()
                .map(|item| {
                    let label = format!("e{}  {}", item.value, item.label);
                    item.with_label(label)
                })
                .collect();
            if items.is_empty() {
                self.status = "fork: no user message to pick from".into();
                self.picker = None;
                return;
            }
            items.push(
                PickerItem::new("@all")
                    .with_label("entire conversation")
                    .with_detail("copy every message as it is now"),
            );
            picker.set_items(items);
            self.status = format!(
                "fork before a message · {} user message(s)",
                picker.items.len() - 1
            );
        } else if kind == PickerKind::MessageActions {
            let Some(seq) = self.pending_message_seq else {
                self.status = "no user message selected".into();
                return;
            };
            picker.set_items(message_action_picker_items());
            self.status = format!("e{seq}: fork, revert or rewind here");
        } else if kind == PickerKind::RewindScope {
            picker.set_items(rewind_scope_picker_items());
            self.status = "rewind: choose what to restore".into();
        } else if kind == PickerKind::Skills {
            let cwd = self
                .focused_view()
                .map(|view| view.session.cwd.clone())
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
            picker.set_items(skill_picker_items(&eix_core::load_skills(
                &cwd,
                &self.compat,
            )));
            self.status = format!("{} skill(s)", picker.items.len());
        } else if kind == PickerKind::Mcp {
            picker.loading = true;
            self.status = "mcp: loading…".into();
            let _ = tx.send(Command::ListMcp);
        } else if kind == PickerKind::Diff {
            picker.loading = true;
            self.status = "diff: loading…".into();
        } else if kind == PickerKind::Todos {
            let Some(session_id) = self.focused_session_id() else {
                self.status = "attach a session first".into();
                return;
            };
            picker.loading = true;
            self.status = "todos: loading…".into();
            let _ = tx.send(Command::ListTodos { session_id });
        } else if kind == PickerKind::Tasks {
            // The board is per project, so it needs the focused session only
            // to know which project to read; it does not use its task list.
            let project_id = self
                .focused_view()
                .and_then(|view| view.session.project_id.clone());
            let Some(project_id) = project_id else {
                self.status = "tasks: this session belongs to no project".into();
                return;
            };
            picker.loading = true;
            self.status = "tasks: loading…".into();
            let _ = tx.send(Command::ListTasks { project_id });
        } else if kind == PickerKind::Themes {
            picker.set_items(theme_picker_items(&self.theme_config.custom));
            let current = self.theme.preset.unwrap_or(THEME_INHERIT_VALUE);
            picker.selected = picker
                .items
                .iter()
                .position(|item| item.value == current)
                .unwrap_or(0);
            self.theme_picker_backup = Some((self.theme_config.clone(), self.theme));
            self.status = "colorscheme preview · Enter apply · Esc cancel".into();
        } else if kind == PickerKind::Projects {
            picker.set_items(self.project_picker_items());
            let count = picker.items.len();
            self.status = if count == 0 {
                "projects: no sessions yet".into()
            } else {
                format!(
                    "projects: {count} working director{} · newest session first",
                    if count == 1 { "y" } else { "ies" }
                )
            };
        } else {
            // Subagent sessions are intentionally absent from the picker.
            // Resolve the focused session against the visible rows instead of
            // reusing its index in the full session list.
            let visible = self.visible_session_indices();
            picker.selected = self
                .focused_session_id()
                .and_then(|id| {
                    visible
                        .iter()
                        .position(|&index| self.sessions[index].id == id)
                })
                .or_else(|| visible.iter().position(|&index| index >= self.selected))
                .unwrap_or(0);
        }
        self.picker = Some(picker);
    }

    /// Open a picker backed by a plugin's `ui/pick` provider.
    pub(super) fn open_plugin_picker(
        &mut self,
        plugin: &str,
        id: &str,
        title: &str,
        tx: &UnboundedSender<Command>,
    ) {
        self.esc_at = None;
        self.picker_query_due = false;
        self.theme_preview = None;
        if let Some((config, theme)) = self.theme_picker_backup.take() {
            self.theme_config = config;
            self.theme = theme;
        }
        let title = if title.trim().is_empty() {
            id.to_string()
        } else {
            title.to_string()
        };
        self.picker = Some(Picker {
            kind: PickerKind::Plugin,
            query: String::new(),
            selected: 0,
            provider: Some(PluginPickerProvider {
                plugin: plugin.to_string(),
                id: id.to_string(),
                title: title.clone(),
            }),
            scope: None,
            items: Vec::new(),
            items_rev: 0,
            filter: PickerFilterCache::default(),
            scroll: 0,
            loading: true,
            preview: PickerPreview::default(),
            preview_request: None,
            marks: Vec::new(),
        });
        self.status = format!("{title}: loading…");
        let _ = tx.send(Command::PluginPick {
            plugin: plugin.to_string(),
            id: id.to_string(),
            query: String::new(),
        });
    }

    /// Open the content picker, optionally with a prefilled query from
    /// `/grep <query>`.
    pub(super) fn open_grep_picker(&mut self, query: &str, tx: &UnboundedSender<Command>) {
        self.open_picker(PickerKind::Grep, tx);
        let query = query.trim();
        if query.is_empty() {
            return;
        }
        let Some(picker) = self
            .picker
            .as_mut()
            .filter(|picker| picker.kind == PickerKind::Grep)
        else {
            return;
        };
        picker.query = query.to_string();
        picker.selected = 0;
        picker.loading = true;
        self.picker_query_due = true;
        self.status = "grep: searching…".into();
    }

    /// Run a command-palette entry or a prompt leader action (`<Space>xx`).
    /// Unknown ids are ignored.
    pub(super) fn run_action(&mut self, id: &str, tx: &UnboundedSender<Command>) {
        match id {
            "commands" | "palette" => self.open_picker(PickerKind::Commands, tx),
            "keys" => self.open_keys_help(""),
            "sessions" => self.open_picker(PickerKind::Sessions, tx),
            "fzf" => self.open_picker(PickerKind::Files, tx),
            "image" | "images" => self.open_picker(PickerKind::Images, tx),
            "grep" => self.open_grep_picker("", tx),
            "git" | "worktrees" | "branches" => self.open_picker(PickerKind::Git, tx),
            "model" => self.open_picker(PickerKind::Models, tx),
            "agents" => self.open_picker(PickerKind::Agents, tx),
            "subagents" => self.open_subagents(tx),
            "mode" | "perm" => self.open_picker(PickerKind::Modes, tx),
            "toggle-mode" => self.toggle_mode(tx),
            "skills" => self.open_picker(PickerKind::Skills, tx),
            "colorscheme" => self.open_picker(PickerKind::Themes, tx),
            "processes" => self.open_processes(tx),
            "approvals" => self.open_inbox(),
            "mcp" => self.open_picker(PickerKind::Mcp, tx),
            "todos" => self.open_picker(PickerKind::Todos, tx),
            "tasks" => self.open_picker(PickerKind::Tasks, tx),
            "project" => self.open_project_view(tx),
            "new-session" => self.new_session(tx),
            "new-worktree" => self.new_worktree(tx, None),
            "fork" => self.fork_focused(tx, None),
            "abort" => self.abort(tx),
            "attention" => self.focus_next_attention(),
            "input" => self.focus_input(),
            "close-pane" => {
                // Persist the prompt without switching panes; closing an
                // unsaved draft would otherwise make the cleanup check think
                // the session is unused.
                self.save_draft_now(tx);
                if let Some(session_id) = self.close_focused_pane() {
                    self.cleanup_created_session(&session_id, tx);
                }
            }
            "pane-prev" => self.cycle_pane(-1),
            "pane-next" => self.cycle_pane(1),
            "layout-horizontal" => self.set_layout(PaneLayout::Horizontal),
            "layout-tabby" => self.set_layout(PaneLayout::Tabby),
            "layout-fibonacci" | "fibonacci" => self.set_layout(PaneLayout::Fibonacci),
            "layout-fibonacci-diagonal" => self.set_layout(PaneLayout::FibonacciDiagonal),
            "layout-grid" => self.set_layout(PaneLayout::Grid),
            "layout-stack-hori" => self.set_layout(PaneLayout::StackHori),
            "layout-stack-vert" => self.set_layout(PaneLayout::StackVert),
            "layout-hacker" => self.set_layout(PaneLayout::Hacker),
            "layout-cycle" => self.cycle_layout(),
            "help" => self.open_help(),
            "quit" => {
                self.sync_draft(tx);
                self.should_quit = true;
            }
            _ => {}
        }
    }
}
