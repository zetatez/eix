use super::*;

impl App {
    /// Start a write with follow-up commands that run only when it succeeds.
    /// Nothing is armed when git is already busy: the running op owns the live
    /// queue, and a refused second op must not leave commands behind it.
    pub(in crate::tui::app) fn run_git_changes_op_queued(
        &mut self,
        cwd: std::path::PathBuf,
        args: Vec<String>,
        then: Vec<Vec<String>>,
    ) {
        if self.git_changes.op.is_some() {
            self.status = "git is still running: wait for it, then retry".into();
            return;
        }
        self.git_changes.queued_ops = then;
        self.run_git_changes_op(cwd, args);
    }

    /// Same as [`App::run_git_changes_op`], with a patch on stdin: `git apply`
    /// reads the hunk to stage from there instead of a file on disk.
    pub(in crate::tui::app) fn run_git_changes_op_with_stdin(
        &mut self,
        cwd: std::path::PathBuf,
        args: Vec<String>,
        input: Option<String>,
    ) {
        // One write at a time. Replacing `op` would drop the running receiver,
        // silently losing its result and any error it was about to report.
        if self.git_changes.op.is_some() {
            self.status = "git is still running: wait for it, then retry".into();
            return;
        }
        // Remember where HEAD sat before a write that may move it, so `z` can
        // put the branch back. The read happens inside the worker: a big
        // repository can make `rev-parse` slow enough to stall a frame.
        let record_undo = !self.git_changes.restoring;
        let head_cwd = cwd.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let shown = args.join(" ");
        let label = shown.clone();
        if std::thread::Builder::new()
            .name("eix-git-changes-op".into())
            .spawn(move || {
                let head_before = if record_undo {
                    git_capture(&head_cwd, &["rev-parse", "HEAD"])
                        .map(|head| head.trim().to_string())
                } else {
                    None
                };
                let mut command = std::process::Command::new("git");
                command.args(&args).current_dir(&cwd);
                let output = match input {
                    Some(patch) => command
                        .stdin(std::process::Stdio::piped())
                        .stdout(std::process::Stdio::piped())
                        .stderr(std::process::Stdio::piped())
                        .spawn()
                        .and_then(|mut child| {
                            use std::io::Write;
                            child
                                .stdin
                                .take()
                                .ok_or_else(|| std::io::Error::other("no stdin"))?
                                .write_all(patch.as_bytes())?;
                            child.wait_with_output()
                        }),
                    None => command.stdin(std::process::Stdio::null()).output(),
                };
                let result = match output {
                    Ok(output) if output.status.success() => OpResult {
                        ok: true,
                        summary: format!("git {shown}"),
                        detail: String::new(),
                        head_before,
                        follow_up: None,
                        force_clear: false,
                    },
                    Ok(output) => OpResult {
                        ok: false,
                        summary: format!("git {shown} failed"),
                        detail: String::from_utf8_lossy(&output.stderr).into_owned(),
                        head_before,
                        follow_up: None,
                        force_clear: false,
                    },
                    Err(err) => OpResult {
                        ok: false,
                        summary: format!("git {shown} failed"),
                        detail: err.to_string(),
                        head_before,
                        follow_up: None,
                        force_clear: false,
                    },
                };
                let _ = tx.send(result);
            })
            .is_err()
        {
            // Nothing will report back for this op, so a chained `clean` behind
            // it would otherwise run after some later, unrelated success.
            self.git_changes.queued_ops.clear();
            self.status = "could not start git".into();
            return;
        }
        self.git_changes.op = Some(GitChangesOp { rx });
        self.status = format!("git {label}…");
    }

    /// Network and history operations, available from every panel.
    pub(in crate::tui::app) fn git_changes_remote_op(&mut self, args: &[&str]) {
        let Some(cwd) = self.git_changes.cwd.clone() else {
            return;
        };
        self.run_git_changes_op(cwd, args.iter().map(|arg| arg.to_string()).collect());
    }

    pub(in crate::tui::app) fn checkout_selected_branch(&mut self) {
        let Some(cwd) = self.git_changes.cwd.clone() else {
            return;
        };
        let Some(row) = self
            .git_changes
            .branch_rows
            .get(self.git_changes.flat[Panel::Branches.index()].selected)
            .cloned()
        else {
            return;
        };
        if row.current {
            self.status = format!("already on {}", row.name);
            return;
        }
        self.run_git_changes_op(cwd, vec!["switch".into(), row.name]);
    }

    /// `Space` on a remote branch: check it out, tracking it. A local branch of
    /// the same name wins, so the key never fails just because the branch was
    /// already checked out once.
    pub(in crate::tui::app) fn checkout_selected_remote_branch(&mut self) {
        let Some(cwd) = self.git_changes.cwd.clone() else {
            return;
        };
        let Some(row) = row_of(&self.git_changes, Panel::RemoteBranches).cloned() else {
            return;
        };
        let remote = row.key.clone();
        let short = remote
            .split_once('/')
            .map(|(_, branch)| branch)
            .unwrap_or(remote.as_str())
            .to_string();
        let local = git_capture(
            &cwd,
            &["show-ref", "--verify", &format!("refs/heads/{short}")],
        )
        .is_some();
        let args = if local {
            vec!["switch".into(), short]
        } else {
            vec!["switch".into(), "--track".into(), remote]
        };
        self.run_git_changes_op(cwd, args);
    }

    /// `Space` on a commit: check it out detached, the way lazygit leaves HEAD
    /// on the row under the cursor.
    pub(in crate::tui::app) fn checkout_selected_commit(&mut self) {
        let Some(cwd) = self.git_changes.cwd.clone() else {
            return;
        };
        let Some(row) = self
            .git_changes
            .commit_rows
            .get(self.git_changes.cursor(Panel::Commits).selected)
            .cloned()
        else {
            return;
        };
        self.run_git_changes_op(cwd, vec!["switch".into(), "--detach".into(), row.hash]);
    }

    /// `Space` on a tag: check it out detached, like a commit.
    pub(in crate::tui::app) fn checkout_selected_tag(&mut self) {
        let Some(cwd) = self.git_changes.cwd.clone() else {
            return;
        };
        let Some(row) = row_of(&self.git_changes, Panel::Tags).cloned() else {
            return;
        };
        self.run_git_changes_op(cwd, vec!["switch".into(), "--detach".into(), row.key]);
    }

    /// `Space`/`a` on a stash: apply it and keep the entry, lazygit's select.
    pub(in crate::tui::app) fn apply_selected_stash(&mut self) {
        let Some(row) = self
            .git_changes
            .stash_rows
            .get(self.git_changes.flat[Panel::Stash.index()].selected)
            .cloned()
        else {
            return;
        };
        self.git_changes_remote_op(&["stash", "apply", &row.reference]);
    }

    pub(in crate::tui::app) fn delete_selected_branch(&mut self) {
        let Some(row) = self
            .git_changes
            .branch_rows
            .get(self.git_changes.flat[Panel::Branches.index()].selected)
            .cloned()
        else {
            return;
        };
        if row.current {
            self.status = "cannot delete the checked-out branch".into();
            return;
        }
        self.ask_confirm(
            format!("delete {}? only works once it is merged", row.name),
            vec!["branch".into(), "-d".into(), row.name],
        );
    }

    pub(in crate::tui::app) fn delete_selected_tag(&mut self) {
        let Some(row) = row_of(&self.git_changes, Panel::Tags).cloned() else {
            return;
        };
        self.ask_confirm(
            format!("delete tag {}?", row.key),
            vec!["tag".into(), "-d".into(), row.key],
        );
    }

    /// `m`: merge the branch under the cursor into the checked-out one. The
    /// checked-out branch itself is not a merge target, and a conflict is left
    /// for the user to resolve rather than guessed at.
    pub(in crate::tui::app) fn merge_selected_branch(&mut self) {
        // The checkout is resolved when the confirmed merge runs, so this works
        // even before the scan has reported a cwd.
        let Some(row) = self
            .git_changes
            .branch_rows
            .get(self.git_changes.flat[Panel::Branches.index()].selected)
            .cloned()
        else {
            return;
        };
        if row.current {
            self.status = "already on this branch: pick another one to merge".into();
            return;
        }
        self.ask_confirm(
            format!("merge {} into the checked-out branch?", row.name),
            vec!["merge".into(), row.name],
        );
    }

    /// `Space`/`Enter` in the worktrees panel: point this session at that
    /// `o` in the worktrees panel: hand the checkout under the cursor to
    /// `$EDITOR`, lazygit's open-in-editor. A directory opens as a file tree.
    pub(in crate::tui::app) fn open_selected_worktree(&mut self) {
        let Some(row) = row_of(&self.git_changes, Panel::Worktrees).cloned() else {
            self.status = "pick a worktree to open".into();
            return;
        };
        let path = std::path::PathBuf::from(&row.key);
        if !path.is_dir() {
            self.status = format!("{} is gone: prune it with d, then n", row.key);
            return;
        }
        match super::run_editor(&path) {
            Ok(()) => self.status = format!("opened {}", row.key),
            Err(err) => self.status = format!("editor: {err:#}"),
        }
        // The editor took the screen, so the next draw repaints from scratch.
        self.force_clear = true;
    }

    /// `Space`/`Enter` in the worktrees panel: point this session at that
    /// checkout. It takes the same `SetCwd` path `/cd` does, so the daemon moves
    /// the session the way it would for a typed path.
    pub(in crate::tui::app) fn switch_to_selected_worktree(
        &mut self,
        tx: &UnboundedSender<Command>,
    ) {
        let Some(row) = row_of(&self.git_changes, Panel::Worktrees).cloned() else {
            self.status = "pick a worktree".into();
            return;
        };
        if row.text.starts_with('*') {
            self.status = "already in this worktree".into();
            return;
        }
        let Some(session_id) = self.focused_session_id() else {
            self.status = "no session to move".into();
            return;
        };
        // `key` is the checkout's path, which is exactly what `SetCwd` wants.
        self.status = format!("switching to {}…", row.key);
        let _ = tx.send(Command::SetCwd {
            session_id,
            path: row.key,
        });
    }

    /// `d` in the worktrees panel. `git worktree remove` refuses a dirty
    /// worktree, so the confirmation here is about the checkout, not its
    /// contents.
    pub(in crate::tui::app) fn delete_selected_worktree(&mut self) {
        let Some(row) = row_of(&self.git_changes, Panel::Worktrees).cloned() else {
            return;
        };
        if row.text.starts_with('*') {
            self.status = "cannot remove the worktree this session is in".into();
            return;
        }
        self.ask_confirm(
            format!("remove worktree {}?", row.key),
            vec!["worktree".into(), "remove".into(), row.key],
        );
    }

    /// `p` in the worktrees panel: forget the entries whose directory is gone.
    ///
    /// `d` runs `git worktree remove`, which fails when the checkout was deleted
    /// by hand, so those rows would otherwise stay listed for ever. `prune` is
    /// the git command that exists for exactly this, and it touches no checkout
    /// that is still on disk.
    pub(in crate::tui::app) fn prune_worktrees(&mut self) {
        let Some(cwd) = self.git_changes.cwd.clone() else {
            return;
        };
        let missing = self
            .git_changes
            .worktree_rows
            .iter()
            .filter(|row| !std::path::Path::new(&row.key).is_dir())
            .count();
        if missing == 0 {
            self.status = "no missing worktrees to prune".into();
            return;
        }
        self.run_git_changes_op(cwd, vec!["worktree".into(), "prune".into(), "-v".into()]);
        self.status = format!("pruning {missing} missing worktree(s)…");
    }

    /// `N` in the worktrees panel: start a new session in that checkout instead
    /// of moving this one. A parallel task usually wants a second pane, not to
    /// leave the conversation it is already having.
    pub(in crate::tui::app) fn worktree_in_new_session(&mut self, tx: &UnboundedSender<Command>) {
        let Some(row) = row_of(&self.git_changes, Panel::Worktrees).cloned() else {
            self.status = "pick a worktree".into();
            return;
        };
        let path = std::path::PathBuf::from(&row.key);
        if !path.is_dir() {
            self.status = format!("{} is gone: p prunes it", row.key);
            return;
        }
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned());
        self.create_session_in(tx, Some(false), Some(path), name);
    }

    pub(in crate::tui::app) fn drop_selected_stash(&mut self) {
        let Some(row) = self
            .git_changes
            .stash_rows
            .get(self.git_changes.flat[Panel::Stash.index()].selected)
            .cloned()
        else {
            return;
        };
        self.ask_confirm(
            format!("drop {}? this cannot be undone", row.reference),
            vec!["stash".into(), "drop".into(), row.reference],
        );
    }

    /// `c` in the Commits panel: remember the commit so `v` can replay it,
    /// the same two-step lazygit uses.
    pub(in crate::tui::app) fn copy_selected_commit(&mut self) {
        let row = if self.git_changes.panel == Panel::Reflog {
            row_of(&self.git_changes, Panel::Reflog).map(|row| CommitRow {
                hash: row.key.clone(),
                short: row.text.split_whitespace().next().unwrap_or("").to_string(),
                subject: row.detail.clone(),
                ..CommitRow::default()
            })
        } else {
            self.git_changes
                .commit_rows
                .get(self.git_changes.cursor(Panel::Commits).selected)
                .cloned()
        };
        let Some(row) = row else {
            return;
        };
        let onto = self
            .git_changes
            .branch
            .head
            .clone()
            .unwrap_or_else(|| "HEAD".into());
        self.status = format!(
            "copied {} · v cherry-picks it onto {onto} · V aborts a conflicted pick",
            row.short
        );
        self.git_changes.cherry_pick = Some(row);
    }

    /// `v`: replay the copied commit onto the checked-out branch.
    pub(in crate::tui::app) fn paste_cherry_pick(&mut self) {
        if self.git_changes.op.is_some() {
            self.status = "git is still running".into();
            return;
        }
        let Some(row) = self.git_changes.cherry_pick.clone() else {
            self.status = "nothing copied: press c on a commit first".into();
            return;
        };
        let Some(cwd) = self.git_changes.cwd.clone() else {
            return;
        };
        self.run_git_changes_op(cwd, vec!["cherry-pick".into(), row.hash]);
    }

    pub(in crate::tui::app) fn push_current_branch(&mut self) {
        if self.git_changes.op.is_some() {
            self.status = "git is still running".into();
            return;
        }
        let Some(head) = self.git_changes.branch.head.clone() else {
            self.status = "detached HEAD: nothing to push".into();
            return;
        };
        // Pushing publishes commits, so it is asked about like a discard. The
        // lease-checked form rides along: if git rejects the push because the
        // remote moved on, the answer is offered instead of making the user
        // guess the flag.
        let (summary, args, retry) = if self.git_changes.branch.upstream.is_some() {
            (
                format!("push {head} to its upstream?"),
                vec!["push".into()],
                vec!["push".into(), "--force-with-lease".into()],
            )
        } else {
            (
                format!("push {head} to origin and track it?"),
                vec!["push".into(), "-u".into(), "origin".into(), head.clone()],
                vec![
                    "push".into(),
                    "--force-with-lease".into(),
                    "-u".into(),
                    "origin".into(),
                    head,
                ],
            )
        };
        self.git_changes.force_push_retry = Some(retry);
        self.ask_confirm(summary, args);
    }

    pub(in crate::tui::app) fn ask_confirm(&mut self, summary: String, args: Vec<String>) {
        self.ask_confirm_with_then(summary, args, Vec::new());
    }

    pub(in crate::tui::app) fn ask_confirm_with_then(
        &mut self,
        summary: String,
        args: Vec<String>,
        then: Vec<Vec<String>>,
    ) {
        self.status = format!("{summary} · Enter confirms · Esc cancels");
        self.git_changes.confirm = Some(GitChangesConfirm {
            summary,
            args,
            then,
        });
    }

    /// `z`: put HEAD back where it sat before the last write that moved it.
    /// Nothing is lost: the commit left behind stays reachable through the
    /// reflog, and `Ctrl-z` walks forward again.
    /// True when the worktree has anything uncommitted, untracked files
    /// included: `reset --hard` would take it along.
    pub(in crate::tui::app) fn has_uncommitted_changes(&self) -> bool {
        let Some(cwd) = self.git_changes.cwd.as_ref() else {
            return false;
        };
        git_capture(cwd, &["status", "--porcelain"]).is_some_and(|text| !text.trim().is_empty())
    }

    pub(in crate::tui::app) fn undo_git_change(&mut self) {
        if self.git_changes.op.is_some() {
            self.status = "git is still running: wait for it, then undo".into();
            return;
        }
        let Some(cwd) = self.git_changes.cwd.clone() else {
            return;
        };
        // A write that did not move HEAD (`git add`, a fetch) still recorded a
        // point. Resetting to the commit already checked out would wipe the
        // index instead of undoing anything, so skip those.
        let current = git_capture(&cwd, &["rev-parse", "HEAD"])
            .map(|head| head.trim().to_string())
            .unwrap_or_default();
        let previous = loop {
            match self.git_changes.undo.pop() {
                Some(point) if point != current => break point,
                Some(_) => continue,
                None => {
                    self.status = "nothing to undo".into();
                    return;
                }
            }
        };
        // `reset --hard` would take uncommitted work with it, and that work is
        // not on the undo stack. Refusing beats destroying it.
        if self.has_uncommitted_changes() {
            self.git_changes.undo.push(previous);
            self.status =
                "undo would discard uncommitted changes: commit or stash them first".into();
            return;
        }
        self.git_changes.redo.push(current);
        self.git_changes.restoring = true;
        self.status = format!("undo · back to {}", &previous[..previous.len().min(7)]);
        self.run_git_changes_op(cwd, vec!["reset".into(), "--hard".into(), previous]);
        self.git_changes.restoring = false;
    }

    /// `Ctrl-z`: replay the write the last `z` stepped out of.
    pub(in crate::tui::app) fn redo_git_change(&mut self) {
        if self.git_changes.op.is_some() {
            self.status = "git is still running: wait for it, then redo".into();
            return;
        }
        let Some(cwd) = self.git_changes.cwd.clone() else {
            return;
        };
        let current = git_capture(&cwd, &["rev-parse", "HEAD"])
            .map(|head| head.trim().to_string())
            .unwrap_or_default();
        let next = loop {
            match self.git_changes.redo.pop() {
                Some(point) if point != current => break point,
                Some(_) => continue,
                None => {
                    self.status = "nothing to redo".into();
                    return;
                }
            }
        };
        if self.has_uncommitted_changes() {
            self.git_changes.redo.push(next);
            self.status =
                "redo would discard uncommitted changes: commit or stash them first".into();
            return;
        }
        self.git_changes.undo.push(current);
        self.git_changes.restoring = true;
        self.status = format!("redo · back to {}", &next[..next.len().min(7)]);
        self.run_git_changes_op(cwd, vec!["reset".into(), "--hard".into(), next]);
        self.git_changes.restoring = false;
    }

    /// Open one of lazygit's menus: `j`/`k` move, `Enter` or the item's own key
    /// picks, `Esc` closes. Every label carries the command it runs, so the
    /// menu also says what is about to happen.
    pub(in crate::tui::app) fn open_git_changes_menu(
        &mut self,
        title: String,
        items: Vec<(char, String, GitChangesMenuAction)>,
    ) {
        // The tuple form is the common case: no entry of it is disabled.
        let items = items
            .into_iter()
            .map(|(key, label, action)| GitChangesMenuItem {
                key,
                label,
                action,
                disabled: None,
            })
            .collect();
        self.open_git_changes_menu_with(title, items);
    }

    /// Same as [`App::open_git_changes_menu`] for a menu that greys entries out.
    pub(in crate::tui::app) fn open_git_changes_menu_with(
        &mut self,
        title: String,
        items: Vec<GitChangesMenuItem>,
    ) {
        self.git_changes.menu = Some(GitChangesMenu {
            title,
            items,
            selected: 0,
            offset: 0,
        });
        self.status = "j/k move · Enter picks · Esc closes".into();
    }

    /// Keys for the open menu. True when the menu owned the key, so nothing
    /// falls through to the row behind the popup.
    pub(in crate::tui::app) fn handle_git_changes_menu_key(&mut self, key: KeyEvent) -> bool {
        if self.git_changes.menu.is_none() {
            return false;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let Some(menu) = self.git_changes.menu.as_mut() else {
            return true;
        };
        let last = menu.items.len().saturating_sub(1);
        let mut pick = None;
        let mut close = false;
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => close = true,
            KeyCode::Char('j') | KeyCode::Down if !ctrl => {
                menu.selected = (menu.selected + 1).min(last)
            }
            KeyCode::Char('k') | KeyCode::Up if !ctrl => {
                menu.selected = menu.selected.saturating_sub(1)
            }
            KeyCode::Enter => pick = Some(menu.selected),
            KeyCode::Char(character) if !ctrl => {
                if let Some(index) = menu.items.iter().position(|item| item.key == character) {
                    pick = Some(index);
                }
            }
            _ => {}
        }
        if let Some(index) = pick {
            // A greyed entry reports why it cannot run and leaves the menu up,
            // the way lazygit toasts the disabled reason.
            if let Some(reason) = self
                .git_changes
                .menu
                .as_ref()
                .and_then(|menu| menu.items.get(index))
                .and_then(|item| item.disabled.clone())
            {
                self.status = reason;
                return true;
            }
            let Some(mut menu) = self.git_changes.menu.take() else {
                return true;
            };
            if index < menu.items.len() {
                let item = menu.items.swap_remove(index);
                self.run_git_changes_menu_action(item.action);
            }
        } else if close {
            self.git_changes.menu = None;
        }
        true
    }

    pub(in crate::tui::app) fn run_git_changes_menu_action(
        &mut self,
        action: GitChangesMenuAction,
    ) {
        match action {
            GitChangesMenuAction::Run {
                summary,
                args,
                then,
            } => {
                let Some(cwd) = self.git_changes.cwd.clone() else {
                    self.status = "no repository: nothing ran".into();
                    return;
                };
                match summary {
                    // The follow-ups ride in the confirmation, not in the live
                    // queue: cancelling must not leave them armed for a later op.
                    Some(summary) => self.ask_confirm_with_then(summary, args, then),
                    None => self.run_git_changes_op_queued(cwd, args, then),
                }
            }
            GitChangesMenuAction::DiscardSelection { unstaged_only } => {
                self.discard_selection(unstaged_only)
            }
            GitChangesMenuAction::FixupMessage { keep } => self.set_fixup_message(keep),
            GitChangesMenuAction::Input(kind) => self.start_dialog(kind),
            GitChangesMenuAction::Stash(kind) => self.start_stash_input(kind),
            GitChangesMenuAction::MergeConflict(resolution) => {
                self.resolve_selected_conflict(resolution)
            }
        }
    }

    /// Open the dialog `kind` collects a name or a message for, pre-filled with
    /// what Enter alone can accept.
    pub(in crate::tui::app) fn start_dialog(&mut self, kind: GitChangesInputKind) {
        if self.git_changes.op.is_some() {
            self.status = "git is still running".into();
            return;
        }
        let mut input = CmdLine::new('>');
        let hint = match kind {
            GitChangesInputKind::SetUpstream => {
                let branch = self
                    .selected_branch()
                    .map(|row| row.name)
                    .unwrap_or_default();
                input.insert_str(&format!("origin/{branch}"));
                format!("upstream for {branch} · Enter sets it · Esc cancels")
            }
            GitChangesInputKind::PushTag => {
                input.insert_str("origin");
                "remote to push the tag to · Enter pushes · Esc cancels".to_string()
            }
            GitChangesInputKind::CheckoutByName => {
                let name = self
                    .selected_branch()
                    .map(|row| row.name)
                    .unwrap_or_default();
                input.insert_str(&name);
                "checkout by name · Enter switches · Esc cancels".to_string()
            }
            _ => String::new(),
        };
        self.git_changes.input = Some(GitChangesInput::new(kind, input));
        if !hint.is_empty() {
            self.status = hint;
        }
    }

    pub(in crate::tui::app) fn selected_branch(&self) -> Option<BranchRow> {
        self.git_changes
            .branch_rows
            .get(self.git_changes.cursor(Panel::Branches).selected)
            .cloned()
    }

    pub(in crate::tui::app) fn selected_commit(&self) -> Option<CommitRow> {
        self.git_changes
            .commit_rows
            .get(self.git_changes.cursor(Panel::Commits).selected)
            .cloned()
    }

    /// `S`: fold the selected commit and every commit above it into one. The
    /// soft reset keeps their combined tree in the index, so one commit files
    /// it under the selected commit's message.
    pub(in crate::tui::app) fn squash_above_selected(&mut self) {
        if self.git_changes.op.is_some() {
            self.status = "git is still running".into();
            return;
        }
        let Some(row) = self.selected_commit() else {
            self.status = "pick the oldest commit to squash".into();
            return;
        };
        let Some(cwd) = self.git_changes.cwd.clone() else {
            return;
        };
        let Some(parent) = git_capture(&cwd, &["rev-parse", "--verify", &format!("{}^", row.hash)])
            .map(|hash| hash.trim().to_string())
        else {
            self.status = format!("{} is the first commit: nothing below it", row.short);
            return;
        };
        // Nothing above HEAD: a soft reset would empty the commit and the
        // follow-up would put it straight back, rewriting the hash for nothing.
        if git_capture(&cwd, &["rev-parse", "HEAD"]).is_some_and(|head| head.trim() == row.hash) {
            self.status = format!("{} is the top commit: nothing above it", row.short);
            return;
        }
        // The follow-up rides in `then`: answering the prompt installs it as
        // `queued_ops`, so the commit runs only once the reset succeeded.
        self.git_changes.confirm = Some(GitChangesConfirm {
            summary: format!("squash {} and every commit above it into one?", row.short),
            args: vec!["reset".into(), "--soft".into(), parent],
            then: vec![vec!["commit".into(), "-C".into(), row.hash]],
        });
        self.status = "squash above · Enter confirms · Esc cancels".into();
    }

    /// `F`: park the staged changes in a fixup commit for the selected one.
    pub(in crate::tui::app) fn create_fixup_commit(&mut self) {
        if self.git_changes.op.is_some() {
            self.status = "git is still running".into();
            return;
        }
        if !self
            .git_changes
            .changes
            .iter()
            .any(|change| change.stage == Stage::Staged)
        {
            self.status = "nothing staged: stage the fix first".into();
            return;
        }
        let Some(row) = self.selected_commit() else {
            self.status = "pick the commit this fixes".into();
            return;
        };
        let Some(cwd) = self.git_changes.cwd.clone() else {
            return;
        };
        self.run_git_changes_op(cwd, vec!["commit".into(), format!("--fixup={}", row.hash)]);
    }

    /// `N`: lift the selected commit and everything above it onto a new branch,
    /// rewinding the current one to where they started.
    pub(in crate::tui::app) fn move_commits_to_new_branch(&mut self) {
        let Some(row) = self.selected_commit() else {
            self.status = "pick the oldest commit to move".into();
            return;
        };
        let Some(cwd) = self.git_changes.cwd.clone() else {
            return;
        };
        let Some(parent) = git_capture(&cwd, &["rev-parse", "--verify", &format!("{}^", row.hash)])
            .map(|hash| hash.trim().to_string())
        else {
            self.status = "the first commit has nowhere to rewind to".into();
            return;
        };
        // The new branch is cut at HEAD, so the rewind point is all the dialog
        // has to remember.
        self.git_changes.pending_target = Some(parent);
        self.start_dialog(GitChangesInputKind::MoveToNewBranch);
    }

    /// `x`: lazygit's discard menu. Both entries act on the rows `v` selected;
    /// a merged row carries both halves, so the "unstaged only" entry drops the
    /// index half from its targets instead of refusing the row.
    pub(in crate::tui::app) fn discard_selection(&mut self, unstaged_only: bool) {
        self.discard_selected(unstaged_only);
    }

    /// `m` on a commit: lazygit's merge/rebase options. Mid-rebase this is the
    /// way out without leaving the TUI.
    pub(in crate::tui::app) fn rebase_options(&mut self) {
        let Some(cwd) = self.git_changes.cwd.clone() else {
            return;
        };
        if rebase_todo_path(&cwd).is_none() {
            self.status = "not mid-rebase: nothing to continue".into();
            return;
        }
        // A conflicted `pick` waits on the index; a stopped `edit` does not.
        let conflicts = !git_capture(&cwd, &["diff", "--name-only", "--diff-filter=U"])
            .unwrap_or_default()
            .trim()
            .is_empty();
        let run = |args: &[&str]| GitChangesMenuAction::Run {
            summary: None,
            args: args.iter().map(|arg| arg.to_string()).collect(),
            then: Vec::new(),
        };
        let mut items = vec![(
            'c',
            if conflicts {
                "continue · resolve the conflicts and stage them first".to_string()
            } else {
                "continue · replay the rest onto the stopped commit".to_string()
            },
            run(&["rebase", "--continue"]),
        )];
        items.push((
            's',
            "skip · drop this commit".to_string(),
            run(&["rebase", "--skip"]),
        ));
        items.push((
            'a',
            "abort · put the branch back".to_string(),
            GitChangesMenuAction::Run {
                summary: Some("abort the rebase? the branch goes back".into()),
                args: vec!["rebase".into(), "--abort".into()],
                then: Vec::new(),
            },
        ));
        self.open_git_changes_menu("rebase".into(), items);
    }

    /// `c` on a commit: pick whether the fixup keeps its message.
    pub(in crate::tui::app) fn fixup_message_choice(&mut self) {
        self.open_git_changes_menu(
            "fixup message".into(),
            vec![
                (
                    'f',
                    "discard the fixup's message".into(),
                    GitChangesMenuAction::FixupMessage { keep: false },
                ),
                (
                    'c',
                    "keep the fixup's message".into(),
                    GitChangesMenuAction::FixupMessage { keep: true },
                ),
            ],
        );
    }

    /// Relabel the fixup line in the running rebase's todo, so
    /// the commit either keeps its message (`fixup -C`) or drops it (`fixup`).
    pub(in crate::tui::app) fn set_fixup_message(&mut self, keep: bool) {
        let Some(row) = self.selected_commit() else {
            self.status = "pick a fixup commit".into();
            return;
        };
        let Some(cwd) = self.git_changes.cwd.clone() else {
            return;
        };
        let Some(todo) = rebase_todo_path(&cwd) else {
            self.status = "not mid-rebase: c only relabels a fixup commit".into();
            return;
        };
        let text = match std::fs::read_to_string(&todo) {
            Ok(text) => text,
            Err(err) => {
                self.status = format!("cannot read the rebase todo: {err}");
                return;
            }
        };
        let mut found = false;
        let mut rewritten = String::new();
        for line in text.lines() {
            let mut fields = line.split_whitespace();
            let action = fields.next().unwrap_or_default();
            let hash = fields.next().unwrap_or_default();
            if action == "fixup" && hash.starts_with(&row.short) {
                found = true;
                // `-C` keeps the fixup's message, `-c` opens it in the editor;
                // plain `fixup` drops it.
                rewritten.push_str(&format!(
                    "fixup {}{}\n",
                    if keep { "-C " } else { "" },
                    hash
                ));
            } else {
                rewritten.push_str(line);
                rewritten.push('\n');
            }
        }
        if !found {
            self.status = format!("{} is not a fixup line in this rebase", row.short);
            return;
        }
        match std::fs::write(&todo, rewritten) {
            Ok(()) => {
                self.status = format!(
                    "{} {} keep its message",
                    row.short,
                    if keep { "will" } else { "will not" }
                )
            }
            Err(err) => self.status = format!("cannot write the rebase todo: {err}"),
        }
    }

    /// `r` on a branch: replay the checked-out branch onto it.
    pub(in crate::tui::app) fn rebase_onto_selected_branch(&mut self) {
        let Some(row) = self.selected_branch() else {
            self.status = "pick a branch to rebase onto".into();
            return;
        };
        let current = self.git_changes.branch.head.clone().unwrap_or_default();
        if row.current || current == row.name {
            self.status = format!("already on {}", row.name);
            return;
        }
        self.ask_confirm(
            format!(
                "rebase {current} onto {}? its commits are rewritten",
                row.name
            ),
            vec!["rebase".into(), row.name],
        );
    }

    /// `F` on a branch: check it out even if local changes have to go.
    pub(in crate::tui::app) fn force_checkout_selected_branch(&mut self) {
        let Some(row) = self.selected_branch() else {
            self.status = "pick a branch to check out".into();
            return;
        };
        self.ask_confirm(
            format!("force checkout {}? local changes are thrown away", row.name),
            vec!["checkout".into(), "--force".into(), row.name],
        );
    }

    /// `f` on a branch: fetch, then update the branch to its upstream without a
    /// merge commit. A branch that is only ahead has nothing to fast-forward to.
    pub(in crate::tui::app) fn fast_forward_selected_branch(&mut self) {
        let Some(row) = self.selected_branch() else {
            self.status = "pick a branch to fast-forward".into();
            return;
        };
        let Some(upstream) = row.upstream.clone().filter(|up| !up.is_empty()) else {
            self.status = format!("{} has no upstream: set one with u", row.name);
            return;
        };
        if row.ahead > 0 && row.behind == 0 {
            self.status = format!(
                "{} is {} ahead of {upstream}: nothing to fast-forward",
                row.name, row.ahead
            );
            return;
        }
        let Some(cwd) = self.git_changes.cwd.clone() else {
            self.status = "no repository: nothing ran".into();
            return;
        };
        let update = if row.current {
            vec!["merge".into(), "--ff-only".into(), upstream]
        } else {
            vec!["branch".into(), "-f".into(), row.name.clone(), upstream]
        };
        self.run_git_changes_op_queued(
            cwd,
            vec!["fetch".into(), "--all".into(), "--prune".into()],
            vec![update],
        );
    }

    /// `u` on a branch: lazygit's upstream menu.
    pub(in crate::tui::app) fn upstream_menu(&mut self) {
        let Some(row) = self.selected_branch() else {
            self.status = "pick a branch to set an upstream for".into();
            return;
        };
        let mut items = vec![
            (
                's',
                format!("set the upstream of {}", row.name),
                GitChangesMenuAction::Input(GitChangesInputKind::SetUpstream),
            ),
            (
                'u',
                format!("unset the upstream of {}", row.name),
                GitChangesMenuAction::Run {
                    summary: None,
                    args: vec!["branch".into(), "--unset-upstream".into(), row.name.clone()],
                    then: Vec::new(),
                },
            ),
        ];
        if let Some(upstream) = row.upstream.clone().filter(|up| !up.is_empty()) {
            items.push((
                'r',
                format!("rebase {} onto {upstream}", row.name),
                GitChangesMenuAction::Run {
                    summary: Some(format!(
                        "rebase {} onto {upstream}? its commits are rewritten",
                        row.name
                    )),
                    args: vec!["rebase".into(), upstream],
                    then: Vec::new(),
                },
            ));
        }
        self.open_git_changes_menu(format!("upstream · {}", row.name), items);
    }

    /// `P` on a tag: ask for the remote, defaulting to origin.
    pub(in crate::tui::app) fn push_selected_tag(&mut self) {
        let Some(row) = row_of(&self.git_changes, Panel::Tags) else {
            self.status = "pick a tag to push".into();
            return;
        };
        self.git_changes.pending_target = Some(row.key.clone());
        self.start_dialog(GitChangesInputKind::PushTag);
    }

    /// `g` on a commit: lazygit's reset menu.
    pub(in crate::tui::app) fn reset_commit_menu(&mut self) {
        let Some(row) = self.selected_commit() else {
            self.status = "pick a commit to reset to".into();
            return;
        };
        let hash = row.hash.clone();
        let short = row.short.clone();
        let reset = |strength: &str, summary: Option<String>| GitChangesMenuAction::Run {
            summary,
            args: vec!["reset".into(), format!("--{strength}"), hash.clone()],
            then: Vec::new(),
        };
        self.open_git_changes_menu(
            format!("reset to {short}"),
            vec![
                (
                    'm',
                    format!("mixed reset · reset --mixed {short}"),
                    reset("mixed", None),
                ),
                (
                    's',
                    format!("soft reset · reset --soft {short}"),
                    reset("soft", None),
                ),
                (
                    'h',
                    format!("hard reset · reset --hard {short}"),
                    reset(
                        "hard",
                        Some(format!(
                            "hard reset to {short}? working tree changes are thrown away"
                        )),
                    ),
                ),
            ],
        );
    }

    /// `r`/`R` on a commit: rewrite its message. `r` edits the subject in the
    /// dialog, `R` hands the whole message to `$EDITOR`.
    pub(in crate::tui::app) fn reword_selected_commit(&mut self, editor: bool) {
        if self.git_changes.op.is_some() {
            self.status = "git is still running".into();
            return;
        }
        let Some(row) = self.selected_commit() else {
            self.status = "pick a commit to reword".into();
            return;
        };
        let Some(cwd) = self.git_changes.cwd.clone() else {
            return;
        };
        let message = git_capture(&cwd, &["log", "-1", "--format=%B", &row.hash])
            .unwrap_or_default()
            .trim_end()
            .to_string();
        if !editor {
            let mut input = CmdLine::new('>');
            input.insert_str(message.lines().next().unwrap_or_default());
            self.git_changes.reword_target = Some(row.hash.clone());
            self.git_changes.input = Some(GitChangesInput {
                body: None,
                focus: InputFocus::Summary,
                kind: GitChangesInputKind::Reword,
                input,
            });
            self.status = format!("new subject for {} · Enter rewrites it", row.short);
            return;
        }
        let path = std::env::temp_dir().join(format!(
            "eix-reword-{}-{}.txt",
            std::process::id(),
            row.short
        ));
        if let Err(err) = std::fs::write(&path, format!("{message}\n")) {
            self.status = format!("could not write the message file: {err}");
            return;
        }
        let outcome = super::run_editor(&path);
        self.force_clear = true;
        let edited = std::fs::read_to_string(&path).unwrap_or_default();
        let _ = std::fs::remove_file(&path);
        if let Err(err) = outcome {
            self.status = format!("editor: {err:#}");
            return;
        }
        let edited = edited
            .lines()
            .map(str::trim_end)
            .filter(|line| !line.starts_with('#'))
            .collect::<Vec<_>>()
            .join("\n")
            .trim()
            .to_string();
        if edited.is_empty() {
            self.status = "empty message: reword cancelled".into();
            return;
        }
        if edited == message.trim() {
            self.status = "message unchanged: nothing to reword".into();
            return;
        }
        self.apply_reword(&row.hash, edited);
    }

    /// Rewrite `hash` with `message`: the top commit is amended in place, a
    /// deeper one is rebuilt and the commits above are replayed onto it.
    pub(in crate::tui::app) fn apply_reword(&mut self, hash: &str, message: String) {
        let Some(cwd) = self.git_changes.cwd.clone() else {
            return;
        };
        let head = git_capture(&cwd, &["rev-parse", "HEAD"]).unwrap_or_default();
        if head.trim() == hash {
            self.run_git_changes_op(
                cwd,
                vec!["commit".into(), "--amend".into(), "-m".into(), message],
            );
            return;
        }
        let Some(new) = rewrite_commit_message(&cwd, hash, &message) else {
            self.status = "could not rewrite the commit message".into();
            return;
        };
        self.ask_confirm(
            "reword the commit? commits after it are rewritten".into(),
            vec!["rebase".into(), "--onto".into(), new, hash.to_string()],
        );
    }

    /// `e` on a commit: stop at it so it can be amended. The todo is rewritten
    /// in place instead of opened, so the rebase halts exactly on that commit.
    pub(in crate::tui::app) fn edit_selected_commit(&mut self) {
        if self.git_changes.op.is_some() {
            self.status = "git is still running".into();
            return;
        }
        let Some(row) = self.selected_commit() else {
            self.status = "pick a commit to edit".into();
            return;
        };
        let Some(cwd) = self.git_changes.cwd.clone() else {
            return;
        };
        let (tx, rx) = std::sync::mpsc::channel();
        let short = row.short.clone();
        if std::thread::Builder::new()
            .name("eix-git-edit-commit".into())
            .spawn(move || {
                // Match the todo line by full-hash prefix rather than by the
                // scan's abbreviation: git may print a different length in
                // the todo, and the rest of the line must survive the edit.
                let script = std::env::temp_dir().join(format!(
                    "eix-edit-commit-{}-{}.sh",
                    std::process::id(),
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|time| time.as_nanos())
                        .unwrap_or(0)
                ));
                let script_body = format!(
                    "awk -v full='{}' '\n$1 == \"pick\" && $2 != \"\" && index(full, $2) == 1 {{ sub(/^pick/, \"edit\") }}\n{{ print }}\n' \"$1\" > \"$1.eix-edit\" && mv \"$1.eix-edit\" \"$1\"\n",
                    row.hash
                );
                let setup = std::fs::write(&script, script_body);
                // A rebase rewrites the branch, so it can take a moment on a
                // long history; keep the wait off the UI thread.
                let output = setup.and_then(|()| {
                    let mut command = std::process::Command::new("git");
                    command.current_dir(&cwd).args(["rebase", "--interactive"]);
                    match git_capture(&cwd, &["rev-parse", "--verify", &format!("{}^", row.hash)])
                    {
                        Some(base) => command.arg(base.trim()),
                        None => command.arg("--root"),
                    };
                    command.env("GIT_SEQUENCE_EDITOR", format!("sh {}", shell_quote_path(&script)));
                    command.env("GIT_EDITOR", "true").stdin(std::process::Stdio::null());
                    command.output()
                });
                let _ = std::fs::remove_file(&script);
                let result = match output {
                    Ok(output) if output.status.success() => OpResult {
                        ok: true,
                        summary: format!("stopped at {short}: amend it, then rebase --continue"),
                        detail: String::new(),
                        head_before: None,
                        follow_up: None,
                        force_clear: true,
                    },
                    Ok(output) => OpResult {
                        ok: false,
                        summary: "rebase".into(),
                        detail: String::from_utf8_lossy(&output.stderr).trim().to_string(),
                        head_before: None,
                        follow_up: None,
                        force_clear: true,
                    },
                    Err(err) => OpResult {
                        ok: false,
                        summary: "rebase".into(),
                        detail: err.to_string(),
                        head_before: None,
                        follow_up: None,
                        force_clear: true,
                    },
                };
                let _ = tx.send(result);
            })
            .is_err()
        {
            self.status = "could not start git".into();
            return;
        }
        self.git_changes.op = Some(GitChangesOp { rx });
    }

    // The window resolves its own keys: dropping `tx` here records that no
    // leader chord is routed out of the panel from this dispatch.
}
