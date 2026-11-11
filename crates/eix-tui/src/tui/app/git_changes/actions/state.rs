use super::*;

impl App {
    pub(in crate::tui::app) fn clear_git_changes_geometry(&mut self) {
        self.git_changes.area = Rect::new(0, 0, 0, 0);
        self.git_changes.rows.clear();
        self.git_changes.filtering = false;
        self.git_changes.preview_due = None;
        // A hidden panel cannot own the keyboard; hand focus back to the prompt
        // so keys keep going somewhere the user can see.
        if self.focus == Focus::GitChanges {
            self.focus = Focus::Input;
        }
    }

    pub(in crate::tui::app) fn git_changes_cwd(&self) -> Option<std::path::PathBuf> {
        self.focused_view()
            .map(|view| view.session.cwd.clone())
            .or_else(|| {
                self.sessions
                    .get(self.selected)
                    .map(|session| session.cwd.clone())
            })
    }

    /// Poll the background scan and start the next one when the result goes
    /// stale. Called from `tick`.
    pub(in crate::tui::app) fn refresh_git_changes(&mut self) {
        // A finished write reports once, then forces an immediate rescan so the
        // panels show the repository as it is now.
        let finished = self
            .git_changes
            .op
            .as_ref()
            .and_then(|op| op.rx.try_recv().ok());
        if let Some(result) = finished {
            self.git_changes.op = None;
            // Record the pre-write HEAD as an undo point, now that the worker
            // has reported it. Ops serialize, so no newer op can have moved
            // HEAD in between.
            if let Some(head) = result.head_before {
                if self.git_changes.undo.last() != Some(&head) {
                    self.git_changes.undo.push(head);
                    // A fresh write drops the points `z` had walked back from.
                    self.git_changes.redo.clear();
                }
            }
            if result.force_clear {
                self.force_clear = true;
            }
            let follow_up = result.follow_up;
            // A push that git rejected because the remote moved on gets the
            // lease-checked form offered instead of only reporting the reject.
            let retry = self.git_changes.force_push_retry.take();
            let rejected = !result.ok
                && retry.is_some()
                && ["rejected", "non-fast-forward", "fetch first"]
                    .iter()
                    .any(|reason| result.detail.contains(reason));
            match follow_up {
                Some(GitChangesFollowUp::Squash {
                    combined,
                    row_hash,
                    short,
                    fixup,
                }) => {
                    self.ask_confirm(
                        format!(
                            "{} {} into the commit below? commits above it are rewritten",
                            if fixup { "fixup" } else { "squash" },
                            short
                        ),
                        vec!["rebase".into(), "--onto".into(), combined, row_hash],
                    );
                }
                None => {
                    self.status = if result.ok {
                        result.summary
                    } else {
                        format!("{}: {}", result.summary, result.detail.trim())
                    };
                }
            }
            if let (true, Some(args)) = (rejected, retry) {
                let summary = "push was rejected · force push with lease?".to_string();
                self.status = format!("{summary} · Enter confirms · Esc cancels");
                self.git_changes.confirm = Some(GitChangesConfirm {
                    summary,
                    args,
                    then: Vec::new(),
                });
            }
            // A mixed discard queues its `clean` behind its `checkout`; the
            // second half only runs once the first one succeeded.
            if result.ok && !self.git_changes.queued_ops.is_empty() {
                let next = self.git_changes.queued_ops.remove(0);
                if let Some(cwd) = self.git_changes.cwd.clone() {
                    self.run_git_changes_op(cwd, next);
                }
            } else {
                self.git_changes.queued_ops.clear();
            }
            self.git_changes_scanned_at = None;
            // A write can change a file's contents without moving its row
            // (discarding a change, for one), so the cached diff is never
            // trusted once git has written anything.
            self.git_changes.preview_stale = true;
        }
        let result = self
            .git_changes_scan
            .as_ref()
            .and_then(|scan| scan.rx.try_recv().ok());
        if let Some(result) = result {
            // Staging a change moves its row to another section, so the old
            // index points at a different file afterwards. Remember the path
            // and put the cursor back on it once the tree is rebuilt.
            let re_rooted = self.git_changes.cwd.as_ref() != Some(&result.cwd);
            let anchor = if re_rooted {
                None
            } else {
                self.files_row_path(self.git_changes.selected)
            };
            // A content-only edit keeps every path, so the cached diff is still
            // the right one: rebuilding it on each 2 s scan would fork `git`
            // forever while the user reads.
            let tree_changed = self.git_changes.changes.len() != result.changes.len()
                || self
                    .git_changes
                    .changes
                    .iter()
                    .zip(&result.changes)
                    .any(|(old, new)| {
                        old.path != new.path
                            || old.stage != new.stage
                            || old.code != new.code
                            || old.added != new.added
                            || old.removed != new.removed
                    });
            self.git_changes_scan = None;
            self.git_changes_scanned_at = Some(Instant::now());
            self.git_changes.loading = false;
            if self.git_changes.cwd.as_ref() != Some(&result.cwd) {
                self.git_changes.cwd = Some(result.cwd);
                self.git_changes.selected = 0;
                self.git_changes.scroll = 0;
                self.git_changes.flat = [FlatCursor::default(); Panel::ALL.len()];
                // A filter typed for the old checkout would hide everything in
                // the new one, which reads as an empty repository.
                self.git_changes.query.clear();
                self.git_changes.filtering = false;
            }
            self.git_changes.changes = result.changes;
            self.git_changes.truncated = result.truncated;
            self.git_changes.branch = result.branch;
            self.git_changes.worktree = result.worktree;
            self.git_changes.branch_rows = result.branches;
            self.git_changes.worktree_rows = result.worktrees;
            self.git_changes.submodule_rows = result.submodules;
            self.git_changes.remote_branch_rows = result.remote_branches;
            self.git_changes.tag_rows = result.tags;
            self.git_changes.commit_rows = result.commits;
            self.git_changes.reflog_rows = result.reflog;
            self.git_changes.stash_rows = result.stashes;
            self.rebuild_git_changes_rows();
            self.git_changes.clamp_cursors();
            if let Some(path) = anchor {
                self.select_git_changes_path(&path);
            }
            // Sticky: a write reports stale before its forced rescan lands, and
            // that rescan must not clear it just because the rows look the same.
            self.git_changes.preview_stale |= tree_changed;
        }
        if !self.git_changes.enabled || self.git_changes_scan.is_some() {
            return;
        }
        // Focusing a pane in another directory re-roots the panel right away
        // instead of waiting for the periodic refresh.
        if self
            .git_changes_cwd()
            .is_some_and(|cwd| self.git_changes.cwd.as_ref() != Some(&cwd))
        {
            self.git_changes_scanned_at = None;
        }
        // Building a preview shells out to git, so it waits for the cursor to
        // settle instead of running between every keystroke.
        if self.git_changes_preview_active() && !self.git_changes.loading {
            self.poll_git_changes_preview();
        }
        let stale = self
            .git_changes_scanned_at
            .is_none_or(|at| at.elapsed() >= SCAN_INTERVAL);
        if stale {
            self.start_git_changes_scan();
        }
    }

    pub(in crate::tui::app) fn start_git_changes_scan(&mut self) {
        let Some(cwd) = self.git_changes_cwd() else {
            self.git_changes.changes.clear();
            self.rebuild_git_changes_rows();
            return;
        };
        let (tx, rx) = std::sync::mpsc::channel();
        let scanned = cwd.clone();
        // A failed spawn leaves the panel showing the previous result; the next
        // tick retries, so the UI never blocks on git.
        if std::thread::Builder::new()
            .name("eix-git-changes".into())
            .spawn(move || {
                let scan = scan_changes(&scanned);
                let _ = tx.send(ScanResult {
                    cwd: scanned,
                    changes: scan.changes,
                    truncated: scan.truncated,
                    branch: scan.branch,
                    worktree: scan.worktree,
                    branches: scan.branches,
                    worktrees: scan.worktrees,
                    submodules: scan.submodules,
                    remote_branches: scan.remote_branches,
                    tags: scan.tags,
                    commits: scan.commits,
                    reflog: scan.reflog,
                    stashes: scan.stashes,
                });
            })
            .is_err()
        {
            return;
        }
        self.git_changes_scan = Some(Scan { rx });
        self.git_changes.loading = true;
    }

    /// Rebuild the visible rows from the changes, the folded groups and
    /// directories, and the filter, keeping the cursor on the same row when it
    /// is still listed.
    pub(in crate::tui::app) fn rebuild_git_changes_rows(&mut self) {
        let focused = self
            .git_changes
            .entries
            .get(self.git_changes.selected)
            .and_then(|row| row_key(row, &self.git_changes.changes));
        let needle = self.git_changes.query.to_lowercase();
        let mut rows = Vec::new();
        // One tree for the whole worktree: a path that is both staged and
        // unstaged is a single row, coloured by whether it sits in the index.
        let matching: Vec<usize> = self
            .git_changes
            .changes
            .iter()
            .enumerate()
            .filter(|(_, change)| needle.is_empty() || change.path.to_lowercase().contains(&needle))
            .map(|(index, _)| index)
            .collect();
        if self.git_changes.flat_list {
            // `` ` ``: the full path on one row and no directories to fold.
            let mut seen = HashSet::new();
            for index in matching {
                let change = &self.git_changes.changes[index];
                if !seen.insert(change.path.clone()) {
                    continue;
                }
                let alt = self
                    .git_changes
                    .changes
                    .iter()
                    .position(|other| other.path == change.path && other.stage != change.stage);
                let staged = change.stage == Stage::Staged;
                let primary = if staged {
                    index
                } else {
                    alt.filter(|other| self.git_changes.changes[*other].stage == Stage::Staged)
                        .unwrap_or(index)
                };
                rows.push(ChangeRow::File {
                    index: primary,
                    alt: (primary != index).then_some(index),
                    depth: 0,
                    staged: primary != index,
                });
            }
        } else if !matching.is_empty() {
            let mut tree = DirTree::default();
            for index in matching {
                let parts: Vec<&str> = self.git_changes.changes[index].path.split('/').collect();
                tree.insert(&parts, index);
            }
            push_tree_rows(
                &tree,
                "",
                0,
                &self.git_changes.folded,
                &self.git_changes.changes,
                &mut rows,
            );
        }
        self.git_changes.entries = rows;
        if let Some(key) = focused {
            if let Some(index) = self
                .git_changes
                .entries
                .iter()
                .position(|row| row_key(row, &self.git_changes.changes).as_ref() == Some(&key))
            {
                self.git_changes.selected = index;
            }
        }
        self.clamp_git_changes_selection();
    }

    pub(in crate::tui::app) fn clamp_git_changes_selection(&mut self) {
        if self.git_changes.entries.is_empty() {
            self.git_changes.selected = 0;
            self.git_changes.scroll = 0;
            return;
        }
        self.git_changes.selected = self
            .git_changes
            .selected
            .min(self.git_changes.entries.len() - 1);
    }

    /// Keep the cursor on a row `j`/`k` could have stopped on. Expanded stage
    /// headers are context, so the cursor prefers the directory or file under
    /// them; a folded stage's header is a stop in its own right.
    /// The path the files cursor is on, as a rebuild can still find it. A stage
    /// header has no path of its own, so it anchors nothing.
    pub(in crate::tui::app) fn files_row_path(&self, index: usize) -> Option<String> {
        match row_key(
            self.git_changes.entries.get(index)?,
            &self.git_changes.changes,
        )? {
            RowKey::Dir(path) | RowKey::File(path) => Some(path),
        }
    }

    /// Put the files cursor back on `path` after a rescan. Staging moves a file
    /// from one stage to another, which renumbers every row: the path, not the
    /// index, is what the user was looking at. A file that disappeared (staged
    /// and committed, discarded) falls back to the nearest directory holding it.
    pub(in crate::tui::app) fn select_git_changes_path(&mut self, path: &str) {
        let mut file = None;
        let mut dir = None;
        for (index, row) in self.git_changes.entries.iter().enumerate() {
            match row_key(row, &self.git_changes.changes) {
                Some(RowKey::File(candidate)) if candidate == path => {
                    file = Some(index);
                    break;
                }
                Some(RowKey::Dir(candidate))
                    if path
                        .strip_prefix(candidate.as_str())
                        .is_some_and(|rest| rest.starts_with('/')) =>
                {
                    // Deeper directories come later in the walk, so the last
                    // match is the closest one to the file that vanished.
                    dir = Some(index);
                }
                _ => {}
            }
        }
        if let Some(index) = file.or(dir) {
            self.git_changes.selected = index;
        }
    }

    pub(in crate::tui::app) fn focus_git_changes(&mut self) {
        self.focus = Focus::GitChanges;
        self.pending_leader = false;
        self.esc_at = None;
    }

    /// Move the cursor by `delta` rows. Every visible row is a target now that
    /// no header row sits between the stages, so a plain clamp is enough.
    pub(in crate::tui::app) fn move_git_changes(&mut self, delta: isize) {
        if delta == 0 || self.git_changes.entries.is_empty() {
            return;
        }
        let last = self.git_changes.entries.len() as isize - 1;
        self.git_changes.selected =
            (self.git_changes.selected as isize + delta).clamp(0, last) as usize;
        // Restart the preview timer: the row under the cursor changed, and the
        // old deadline must not fire a diff for a row the user already left.
        self.git_changes.preview_due = None;
    }

    /// Fold or unfold whatever the cursor is in: a directory folds itself, a
    /// file folds the directory holding it. A folded directory keeps its own
    /// row, so the cursor stays on it and `Tab` immediately unfolds it again.
    pub(in crate::tui::app) fn toggle_git_changes_fold(&mut self) {
        let target = match self.git_changes.entries.get(self.git_changes.selected) {
            Some(ChangeRow::Dir { path, .. }) => FoldTarget::Dir(path.clone()),
            Some(ChangeRow::File { index, .. }) => match self.git_changes.changes.get(*index) {
                Some(change) => match change.path.rsplit_once('/') {
                    Some((dir, _)) => FoldTarget::Dir(dir.to_string()),
                    // A file at the repository root has no directory of its
                    // own, so there is nothing to fold.
                    None => {
                        self.status = format!("{} has no directory to fold", change.path);
                        return;
                    }
                },
                None => return,
            },
            None => return,
        };
        match target {
            FoldTarget::Dir(path) => {
                if !self.git_changes.folded.remove(&path) {
                    self.git_changes.folded.insert(path.clone());
                }
                self.rebuild_git_changes_rows();
                // Folding from a file removes that file's row, so move the
                // cursor onto the directory that swallowed it.
                if let Some(index) = self.git_changes.entries.iter().position(
                    |row| matches!(row, ChangeRow::Dir { path: row_path, .. } if *row_path == path),
                ) {
                    self.git_changes.selected = index;
                }
            }
        }
    }

    /// Open the cursor's entry in the scrollable overlay: a change, a branch's
    /// log, a commit's patch or a stash's contents.
    pub(in crate::tui::app) fn open_git_changes_diff(&mut self) {
        let Some(cwd) = self.git_changes.cwd.clone() else {
            return;
        };
        let (title, text, hint) = match self.git_changes.panel {
            Panel::Files => {
                let row = self
                    .git_changes
                    .entries
                    .get(self.git_changes.selected)
                    .cloned();
                match change_preview(Some(&cwd), row.as_ref(), &self.git_changes.changes) {
                    Some(preview) => preview,
                    None => return,
                }
            }
            Panel::Branches => {
                match self
                    .git_changes
                    .branch_rows
                    .get(self.git_changes.cursor(Panel::Branches).selected)
                {
                    Some(row) => branch_preview(&cwd, row),
                    None => return,
                }
            }
            Panel::Commits => {
                match self
                    .git_changes
                    .commit_rows
                    .get(self.git_changes.cursor(Panel::Commits).selected)
                {
                    Some(row) => commit_preview(&cwd, row),
                    None => return,
                }
            }
            Panel::Stash => {
                match self
                    .git_changes
                    .stash_rows
                    .get(self.git_changes.cursor(Panel::Stash).selected)
                {
                    Some(row) => stash_preview(&cwd, row),
                    None => return,
                }
            }
            _ => match row_of(&self.git_changes, self.git_changes.panel) {
                Some(row) => row_preview(&cwd, self.git_changes.panel, row),
                None => return,
            },
        };
        self.open_highlighted_diff(title, &text, hint);
    }

    /// `Enter` on a change: turn the panes from a preview into a line cursor
    /// over its diff, so a stage can act on one line. Returns false when the
    /// cursor is not on a file, leaving `Enter` to open the full text.
    pub(in crate::tui::app) fn enter_stage_view(&mut self) -> bool {
        let Some(row) = self.git_changes.entries.get(self.git_changes.selected) else {
            return false;
        };
        let index = match row {
            ChangeRow::File { index, .. } => *index,
            _ => return false,
        };
        let Some((path, stage)) = self
            .git_changes
            .changes
            .get(index)
            .map(|change| (change.path.clone(), change.stage))
        else {
            return false;
        };
        self.git_changes.stage_view = Some(StageView {
            path,
            stage,
            cursor: 0,
            scroll: 0,
            anchor: None,
        });
        self.git_changes.preview_due = None;
        self.git_changes.preview_stale = true;
        self.refresh_git_changes_preview();
        self.status =
            "line staging · j/k move · Space/s stage · u unstage · v range · Esc back".into();
        true
    }

    /// `Enter` on a commit: read it in the right pane under a read-only cursor.
    ///
    /// The commit-row twin of [`Self::enter_stage_view`]: the pane shows the
    /// commit's diff and `j`/`k` scroll it, so the patch sits beside the commit
    /// list instead of on top of it. Returns false when the cursor is not on a
    /// commit, leaving `Enter` to the old full-text overlay.
    pub(in crate::tui::app) fn enter_commit_view(&mut self) -> bool {
        let Some(hash) = self
            .git_changes
            .commit_rows
            .get(self.git_changes.cursor(Panel::Commits).selected)
            .map(|row| row.hash.clone())
        else {
            return false;
        };
        // Re-entering the row already on screen keeps the scroll position; a
        // different commit starts at the top because the lines are new.
        let (cursor, scroll) = match self.git_changes.commit_view.as_ref() {
            Some(view) if view.hash == hash => (view.cursor, view.scroll),
            _ => (0, 0),
        };
        self.git_changes.stage_view = None;
        self.git_changes.commit_view = Some(CommitView {
            hash,
            cursor,
            scroll,
        });
        self.git_changes.preview_due = None;
        self.git_changes.preview_stale = true;
        self.refresh_git_changes_preview();
        self.status = "commit · j/k scroll · PgUp/PgDn page · g/G first/last · Esc back".into();
        true
    }

    /// Keys of the commit reader. Like the line cursor it is modal, so no key
    /// reaches the commit list behind it.
    pub(in crate::tui::app) fn handle_commit_view_key(&mut self, key: KeyEvent) -> bool {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        // Every other Ctrl chord (`Ctrl-g` included) belongs to the window:
        // reading a commit must never trap the toggle that opened it.
        const PAGE: usize = 10;
        const HALF: usize = 5;
        let (down, up) = match (ctrl, key.code) {
            (true, KeyCode::Char('e')) => (HALF, 0),
            (true, KeyCode::Char('y')) => (0, HALF),
            (true, KeyCode::Char('f')) => (PAGE, 0),
            (true, KeyCode::Char('b')) => (0, PAGE),
            (true, _) => return false,
            (false, KeyCode::PageDown) => (PAGE, 0),
            (false, KeyCode::PageUp) => (0, PAGE),
            _ => (0, 0),
        };
        let last = self
            .git_changes
            .preview
            .as_ref()
            .map(|preview| preview.view.lines.len().saturating_sub(1))
            .unwrap_or(0);
        enum Act {
            Back,
        }
        let mut act = None;
        let Some(view) = self.git_changes.commit_view.as_mut() else {
            return false;
        };
        if down > 0 {
            view.cursor = (view.cursor + down).min(last);
        }
        if up > 0 {
            view.cursor = view.cursor.saturating_sub(up);
        }
        match key.code {
            KeyCode::Char('j') | KeyCode::Down => view.cursor = (view.cursor + 1).min(last),
            KeyCode::Char('k') | KeyCode::Up => view.cursor = view.cursor.saturating_sub(1),
            KeyCode::Char('g') => view.cursor = 0,
            KeyCode::Char('G') => view.cursor = last,
            // Esc and `q` are the file pane's way back; reusing them keeps one
            // return gesture for both readers.
            KeyCode::Esc | KeyCode::Char('q') => act = Some(Act::Back),
            _ => {}
        }
        match act {
            Some(Act::Back) => {
                self.git_changes.commit_view = None;
                self.status = "back to the commit list".into();
            }
            None => {}
        }
        true
    }

    /// Keys of the line cursor. It is modal: everything that is not navigation
    /// stays here instead of reaching the file list behind it.
    pub(in crate::tui::app) fn handle_stage_view_key(&mut self, key: KeyEvent) -> bool {
        // Ctrl chords still page the file list; everything else, `Space`
        // included, stays with the line cursor.
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            return false;
        }
        // The lines the cursor moves over: the preview of the open change.
        let lines = self
            .git_changes
            .preview
            .as_ref()
            .map(|preview| preview.view.lines.clone())
            .unwrap_or_default();
        let last = lines.len().saturating_sub(1);
        // Hunk boundaries: lazygit lets `h`/`l` hop between them and `a` take
        // the whole one, so the same rows are computed once per keypress.
        let hunks: Vec<(usize, usize)> = lines
            .iter()
            .enumerate()
            .filter(|(_, line)| line.starts_with("@@"))
            .map(|(start, _)| {
                let end = lines[start + 1..]
                    .iter()
                    .position(|line| line.starts_with("@@"))
                    .map(|offset| start + offset)
                    .unwrap_or(last);
                (start, end)
            })
            .collect();
        enum Act {
            Stage,
            Unstage,
            Open,
            Back,
        }
        let mut act = None;
        let Some(view) = self.git_changes.stage_view.as_mut() else {
            return false;
        };
        match key.code {
            KeyCode::Char('j') | KeyCode::Down => view.cursor = (view.cursor + 1).min(last),
            KeyCode::Char('k') | KeyCode::Up => view.cursor = view.cursor.saturating_sub(1),
            KeyCode::Char('g') => view.cursor = 0,
            KeyCode::Char('G') => view.cursor = last,
            // lazygit's hunk keys: `h`/`l` step to the previous/next hunk.
            KeyCode::Char('h') | KeyCode::Left => {
                view.cursor = hunks
                    .iter()
                    .map(|(start, _)| *start)
                    .take_while(|start| *start < view.cursor)
                    .last()
                    .unwrap_or(0);
            }
            KeyCode::Char('l') | KeyCode::Right => {
                view.cursor = hunks
                    .iter()
                    .map(|(start, _)| *start)
                    .find(|start| *start > view.cursor)
                    .unwrap_or(last);
            }
            // `a` selects the whole hunk, or drops that selection again, so the
            // stage key acts on it as one unit.
            KeyCode::Char('a') => {
                let hunk = hunks
                    .iter()
                    .find(|(start, end)| view.cursor >= *start && view.cursor <= *end);
                match hunk {
                    Some(&(start, end)) if view.anchor == Some(start) && view.cursor == end => {
                        view.anchor = None;
                    }
                    Some(&(start, end)) => {
                        view.anchor = Some(start);
                        view.cursor = end;
                    }
                    None => {}
                }
            }
            KeyCode::Char('v') => {
                view.anchor = if view.anchor.take().is_some() {
                    None
                } else {
                    Some(view.cursor)
                }
            }
            // `Space` is the lazygit stage key, now that the leader does not
            // hold it inside this window.
            KeyCode::Char('s') | KeyCode::Char(' ') => act = Some(Act::Stage),
            KeyCode::Char('u') => act = Some(Act::Unstage),
            // `o` still opens the file: from here the line cursor names the
            // line, so the configured tool can land on it.
            KeyCode::Char('o') => act = Some(Act::Open),
            // Esc and `q` return to the file list; they never close the window
            // from here, so one keystroke cannot lose the cursor altogether.
            KeyCode::Esc | KeyCode::Char('q') => act = Some(Act::Back),
            // Everything else is swallowed: the line cursor is modal, so no key
            // reaches the file list behind it by accident.
            _ => {}
        }
        match act {
            Some(Act::Stage) => self.stage_lines(false),
            Some(Act::Unstage) => self.stage_lines(true),
            Some(Act::Open) => self.open_selected_path(),
            Some(Act::Back) => {
                self.git_changes.stage_view = None;
                self.status = "back to the file list".into();
            }
            None => {}
        }
        true
    }

    /// `s`/`u` inside the line cursor: hand `git apply` a zero-context patch
    /// for just the selected lines instead of adding the whole file.
    pub(in crate::tui::app) fn stage_lines(&mut self, unstage: bool) {
        let Some(view) = self.git_changes.stage_view.as_ref() else {
            return;
        };
        let (cursor, anchor, path, stage) =
            (view.cursor, view.anchor, view.path.clone(), view.stage);
        if self.git_changes.op.is_some() {
            self.status = "git is still running: wait for it, then retry".into();
            return;
        }
        let Some(cwd) = self.git_changes.cwd.clone() else {
            return;
        };
        let lines = match self.git_changes.preview.as_ref() {
            Some(preview) => preview.view.lines.clone(),
            None => return,
        };
        // An untracked file has no diff of its own to slice: staging it is the
        // whole file, out of the index is meaningless.
        if stage == Stage::Untracked {
            if unstage {
                self.status = "an untracked file has nothing staged".into();
                return;
            }
            self.run_git_changes_op(cwd, vec!["add".into(), "--".into(), path]);
            return;
        }
        if unstage && stage != Stage::Staged {
            self.status = "only staged lines can be unstaged".into();
            return;
        }
        if !unstage && stage == Stage::Staged {
            self.status = "already staged: u unstages the line".into();
            return;
        }
        let range = match anchor {
            Some(anchor) => anchor.min(cursor)..=anchor.max(cursor),
            None => cursor..=cursor,
        };
        let Some((count, patch)) = line_patch(&lines, range) else {
            self.status = "no changed line in the selection: context lines carry no change".into();
            return;
        };
        let mut args = vec![
            "apply".to_string(),
            "--cached".to_string(),
            "--unidiff-zero".to_string(),
        ];
        if unstage {
            args.push("--reverse".into());
        }
        args.push("-".into());
        let line_word = if count == 1 {
            "line".to_string()
        } else {
            format!("{count} lines")
        };
        self.status = if unstage {
            format!("unstaging {line_word}…")
        } else {
            format!("staging {line_word}…")
        };
        self.run_git_changes_op_with_stdin(cwd, args, Some(patch));
    }

    /// Path the cursor acts on: the file itself, or the directory row.
    pub(in crate::tui::app) fn selected_path(&self) -> Option<(String, Stage)> {
        match self.git_changes.entries.get(self.git_changes.selected) {
            Some(ChangeRow::File { index, .. }) => {
                let change = self.git_changes.changes.get(*index)?;
                Some((change.path.clone(), change.stage))
            }
            Some(ChangeRow::Dir { staged, path, .. }) => Some((
                path.clone(),
                if *staged {
                    Stage::Staged
                } else {
                    Stage::Unstaged
                },
            )),
            _ => None,
        }
    }

    /// Rows a `v` range covers, cursor included. `None` when no range is
    /// active; a one-row range is the plain cursor and behaves like it.
    pub(in crate::tui::app) fn range_bounds(&self) -> Option<(usize, usize)> {
        let anchor_key = self.git_changes.range_anchor.as_ref()?;
        // Resolve the anchor through its row key: a rescan can move the rows
        // under the range (staging rewrites the list) without the user's
        // selection following the wrong file.
        let anchor =
            self.git_changes.entries.iter().position(|row| {
                row_key(row, &self.git_changes.changes).as_ref() == Some(anchor_key)
            })?;
        let last = self.git_changes.entries.len().saturating_sub(1);
        let anchor = anchor.min(last);
        let cursor = self.git_changes.selected.min(last);
        Some((anchor.min(cursor), anchor.max(cursor)))
    }

    /// `v`: start a range on the cursor, or drop the one already open.
    pub(in crate::tui::app) fn toggle_range_select(&mut self) {
        if self.git_changes.range_anchor.take().is_some() {
            self.status = "range off".into();
            return;
        }
        if self.git_changes.entries.is_empty() {
            return;
        }
        let anchor = row_key(
            &self.git_changes.entries[self
                .git_changes
                .selected
                .min(self.git_changes.entries.len() - 1)],
            &self.git_changes.changes,
        );
        let Some(anchor) = anchor else {
            self.status = "start the range on a file or a directory".into();
            return;
        };
        self.git_changes.range_anchor = Some(anchor);
        self.status =
            "range on · j/k extends · Space/s stage · u unstage · d discard · Esc off".into();
    }

    pub(in crate::tui::app) fn clear_range_select(&mut self) {
        self.git_changes.range_anchor = None;
    }

    /// Every change one row stands for. A merged row carries both halves, so
    /// `Space` finds the worktree side to stage and `u` the index side to take
    /// back out; a directory row stands for everything below it, which is what
    /// `git add`/`checkout` accept.
    pub(in crate::tui::app) fn row_targets(&self, index: usize) -> Vec<(String, Stage)> {
        match self.git_changes.entries.get(index) {
            Some(ChangeRow::File { index, alt, .. }) => {
                let mut targets = Vec::with_capacity(2);
                for candidate in [Some(*index), *alt].into_iter().flatten() {
                    if let Some(change) = self.git_changes.changes.get(candidate) {
                        targets.push((change.path.clone(), change.stage));
                    }
                }
                targets
            }
            Some(ChangeRow::Dir { staged, path, .. }) => vec![(
                path.clone(),
                if *staged {
                    Stage::Staged
                } else {
                    Stage::Unstaged
                },
            )],
            _ => Vec::new(),
        }
    }

    /// Paths the cursor acts on: the rows under the cursor, or every file and
    /// directory a `v` range covers.
    pub(in crate::tui::app) fn target_paths(&self) -> Vec<(String, Stage)> {
        match self.range_bounds() {
            Some((first, last)) => (first..=last)
                .flat_map(|index| self.row_targets(index))
                .collect(),
            None => self.row_targets(self.git_changes.selected),
        }
    }

    /// Paths `Space` toggles, each with whether the whole path already sits in
    /// the index. A file is checked on both halves so a half-staged file stages
    /// rather than unstages; a directory covers every path beneath it, read from
    /// the changes rather than the drawn rows so a folded directory toggles all
    /// of its files.
    pub(in crate::tui::app) fn stage_toggle_targets(&self) -> Vec<(String, bool)> {
        let mut paths: Vec<String> = Vec::new();
        let rows: Vec<usize> = match self.range_bounds() {
            Some((first, last)) => (first..=last).collect(),
            None => vec![self.git_changes.selected],
        };
        for index in rows {
            for (path, _) in self.row_targets(index) {
                if !paths.contains(&path) {
                    paths.push(path);
                }
            }
        }
        paths
            .into_iter()
            .map(|path| {
                let within = |candidate: &str| {
                    candidate == path
                        || candidate
                            .strip_prefix(path.as_str())
                            .is_some_and(|rest| rest.starts_with('/'))
                };
                // Every change of every file below the path: an untracked or
                // worktree half means there is something left to stage.
                let fully_staged = self
                    .git_changes
                    .changes
                    .iter()
                    .filter(|change| within(&change.path))
                    .all(|change| change.stage == Stage::Staged);
                (path, fully_staged)
            })
            .collect()
    }

    pub(in crate::tui::app) fn range_label(count: usize) -> String {
        if count == 1 {
            "1 change".into()
        } else {
            format!("{count} changes")
        }
    }

    /// `c` on a ref: put its name on the clipboard.
    pub(in crate::tui::app) fn copy_selected_name(&mut self) {
        let name = match self.git_changes.panel {
            Panel::Branches => self
                .git_changes
                .branch_rows
                .get(self.git_changes.cursor(Panel::Branches).selected)
                .map(|row| row.name.clone()),
            panel => row_of(&self.git_changes, panel).map(|row| row.key.clone()),
        };
        let Some(name) = name else {
            return;
        };
        crate::tui::copy_to_clipboard(&name);
        self.status = format!("copied {name}");
    }

    /// `y` in the working tree: put the path on the clipboard so it can be
    /// pasted into a command or another window.
    pub(in crate::tui::app) fn copy_selected_path(&mut self) {
        let Some((path, _)) = self.selected_path() else {
            self.status = "pick a file or a directory to copy".into();
            return;
        };
        crate::tui::copy_to_clipboard(&path);
        self.status = format!("copied {path}");
    }

    /// `e` in the working tree: hand the file under the cursor to
    /// `$VISUAL`/`$EDITOR`, the way lazygit's edit key does.
    pub(in crate::tui::app) fn edit_selected_path(&mut self) {
        let Some((path, _)) = self.selected_path() else {
            self.status = "pick a file to edit".into();
            return;
        };
        let Some(cwd) = self.git_changes.cwd.clone() else {
            self.status = "no repository: nothing to edit".into();
            return;
        };
        let full = cwd.join(&path);
        if full.is_dir() {
            self.status = format!("{path} is a directory: pick a file inside it");
            return;
        }
        // A deletion or a file that only lives in the index has nothing on disk
        // to open; say so instead of handing the editor a path it will create.
        if !full.exists() {
            self.status = format!("{} does not exist yet", full.display());
            return;
        }
        // The terminal is handed to the editor and taken back afterwards; the
        // next draw repaints the frame from scratch.
        match super::run_editor(&full) {
            Ok(()) => self.status = format!("edited {path}"),
            Err(err) => self.status = format!("editor: {err:#}"),
        }
        self.force_clear = true;
        self.git_changes_scanned_at = None;
    }

    /// `?`: the keys of the focused panel and the shared ones, as searchable
    /// rows. The preview repeats the row in full, so a narrow pane never hides
    /// half a sentence behind the label.
    pub(in crate::tui::app) fn open_git_changes_help(&mut self, tx: &UnboundedSender<Command>) {
        let panel = self.git_changes.panel;
        let mut picker = Picker::new(PickerKind::GitHelp);
        picker.set_items(
            git_changes_help_rows(panel)
                .into_iter()
                .map(|(key, what)| {
                    PickerItem::new(key.clone())
                        .with_label(key.clone())
                        .with_detail(what.clone())
                        .with_preview(format!("{key}\n\n{what}"))
                })
                .collect(),
        );
        self.picker = Some(picker);
        let _ = tx;
        self.status = format!("{} keys · type to search · Esc closes", panel.label());
    }
}
