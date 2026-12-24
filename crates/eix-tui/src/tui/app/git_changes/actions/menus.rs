use super::*;

impl App {
    /// Cursor movement, paging and jumps, routed to the visible panel.
    pub(in crate::tui::app) fn move_panel(&mut self, delta: isize) {
        let panel = self.git_changes.panel;
        if panel == Panel::Files {
            self.move_git_changes(delta);
            return;
        }
        let len = self.git_changes.len(panel);
        let cursor = self.git_changes.cursor_mut(panel);
        cursor.selected = step_index(cursor.selected, delta, len);
        // The old diff stays on screen until the cursor settles: blanking it
        // here would blank the panes on every step of a held `j`.
        self.git_changes.preview_due = None;
    }

    pub(in crate::tui::app) fn jump_panel(&mut self, last: bool) {
        let panel = self.git_changes.panel;
        if panel == Panel::Files {
            self.git_changes.selected = if last {
                self.git_changes.entries.len().saturating_sub(1)
            } else {
                0
            };
        } else {
            let len = self.git_changes.len(panel);
            self.git_changes.cursor_mut(panel).selected =
                if last { len.saturating_sub(1) } else { 0 };
        }
        self.git_changes.preview_due = None;
    }

    /// Bring the panel's own cursor back inside its list.
    ///
    /// Every panel keeps its cursor in `flat`, so a band remembers where it was
    /// left and switching back lands there. A rescan can shorten a list under a
    /// saved position, though, and a cursor past the end highlights nothing, so
    /// the row is clamped and the scroll follows it.
    pub(in crate::tui::app) fn restore_git_changes_row(&mut self) {
        let panel = self.git_changes.panel;
        if panel == Panel::Files {
            let last = self.git_changes.entries.len().saturating_sub(1);
            self.git_changes.selected = self.git_changes.selected.min(last);
            self.git_changes.scroll = self.git_changes.scroll.min(self.git_changes.selected);
            return;
        }
        let last = self.git_changes.len(panel).saturating_sub(1);
        let cursor = self.git_changes.cursor_mut(panel);
        cursor.selected = cursor.selected.min(last);
        cursor.scroll = cursor.scroll.min(cursor.selected);
    }

    pub(in crate::tui::app) fn select_panel(&mut self, panel: Panel) {
        if self.git_changes.panel == panel {
            return;
        }
        self.git_changes.panel = panel;
        self.git_changes.range_anchor = None;
        // A line cursor belongs to one file's diff; another panel has none.
        self.git_changes.stage_view = None;
        // Same for a commit reader: the diff on screen belongs to another panel.
        self.git_changes.commit_view = None;
        self.git_changes.band[panel.section().index()] = panel;
        self.git_changes.preview_due = None;
        self.restore_git_changes_row();
        self.status = format!(
            "{} · j/k move · Enter opens · {}",
            panel.label(),
            panel.hint()
        );
    }

    /// `1`–`5`: focus a band, showing whichever panel it last had.
    pub(in crate::tui::app) fn select_section(&mut self, section: Section) {
        let panel = self.git_changes.band[section.index()];
        self.git_changes.panel = panel;
        self.git_changes.range_anchor = None;
        // A line cursor or commit reader belongs to the panel that opened it.
        self.git_changes.stage_view = None;
        self.git_changes.commit_view = None;
        self.git_changes.preview_due = None;
        self.restore_git_changes_row();
        self.status = format!(
            "{} · j/k move · Enter opens · {}",
            panel.label(),
            panel.hint()
        );
    }

    /// `h`/`l`: move the focus to the band above/below, wrapping around, and
    /// restore the panel that band was showing.
    /// `H`/`L`: scroll the diff sideways by `delta` columns, lazygit's pair for
    /// the part of a long line the pane cannot show.
    pub(in crate::tui::app) fn hscroll_preview(&mut self, delta: isize) {
        let next = self.git_changes.hscroll as isize + delta;
        self.git_changes.hscroll = next.max(0) as usize;
        if self.git_changes.hscroll == 0 {
            self.status = "diff columns · left edge".into();
        } else {
            self.status = format!("diff columns · from {}", self.git_changes.hscroll);
        }
    }

    pub(in crate::tui::app) fn step_section(&mut self, delta: isize) {
        let len = Section::ALL.len() as isize;
        let index = self.git_changes.panel.section().index() as isize;
        let section = Section::ALL[(index + delta).rem_euclid(len) as usize];
        self.select_section(section);
    }

    pub(in crate::tui::app) fn page_panel(&mut self, direction: isize) {
        let area = self.git_changes.section_areas[self.git_changes.panel.section().index()];
        let page = (area.height.saturating_sub(2) as isize).max(1);
        self.move_panel(page * direction);
    }

    /// `Ctrl-e`/`Ctrl-y`: half a screen, the page size lazygit scrolls by.
    pub(in crate::tui::app) fn half_page_panel(&mut self, direction: isize) {
        let area = self.git_changes.section_areas[self.git_changes.panel.section().index()];
        let page = (area.height.saturating_sub(2) as isize).max(1);
        self.move_panel((page / 2).max(1) * direction);
    }

    /// Take every staged path the range covers back out of the index.
    pub(in crate::tui::app) fn unstage_selected(&mut self) {
        let Some(cwd) = self.git_changes.cwd.clone() else {
            return;
        };
        let targets = self.target_paths();
        if targets.is_empty() {
            self.status = "pick a file or a directory to unstage".into();
            return;
        }
        let paths: Vec<String> = targets
            .into_iter()
            .filter(|(_, stage)| *stage == Stage::Staged)
            .map(|(path, _)| path)
            .collect();
        if paths.is_empty() {
            self.status = "only staged changes can be unstaged".into();
            return;
        }
        let label = Self::range_label(paths.len());
        // A repository without commits has no HEAD to reset against.
        let mut args = if git_capture(&cwd, &["rev-parse", "--verify", "HEAD"]).is_some() {
            vec!["reset".into(), "HEAD".into(), "--".into()]
        } else {
            vec!["rm".into(), "--cached".into(), "--".into()]
        };
        args.extend(paths);
        self.status = format!("unstaging {label}…");
        self.clear_range_select();
        self.run_git_changes_op(cwd, args);
    }

    /// `Space`: stage or unstage whatever the row stands for, the way lazygit's
    /// stage key toggles. Anything still outside the index means "stage it";
    /// only when everything the row covers already sits in the index does the
    /// same key take it back out. A partially staged file therefore stages its
    /// remaining worktree half first, and the next press empties the index.
    ///
    /// A directory row covers every path beneath it and follows the same rule
    /// over that subtree: one file with an unstaged half stages the rest, and
    /// only a fully staged subtree is unstaged.
    pub(in crate::tui::app) fn toggle_stage_selected(&mut self) {
        let Some(cwd) = self.git_changes.cwd.clone() else {
            return;
        };
        let targets = self.stage_toggle_targets();
        // An empty selection is not an error: there is simply nothing to act on.
        if targets.is_empty() {
            return;
        }
        let mut stage = Vec::new();
        let mut unstage = Vec::new();
        for (path, fully_staged) in targets {
            if fully_staged {
                unstage.push(path);
            } else {
                stage.push(path);
            }
        }
        self.clear_range_select();
        if !stage.is_empty() {
            let label = Self::range_label(stage.len());
            let mut args = vec!["add".into(), "--".into()];
            args.extend(stage);
            self.status = format!("staging {label}…");
            self.run_git_changes_op(cwd, args);
            return;
        }
        let label = Self::range_label(unstage.len());
        // A repository without commits has no HEAD to reset against.
        let mut args = if git_capture(&cwd, &["rev-parse", "--verify", "HEAD"]).is_some() {
            vec!["reset".into(), "HEAD".into(), "--".into()]
        } else {
            vec!["rm".into(), "--cached".into(), "--".into()]
        };
        args.extend(unstage);
        self.status = format!("unstaging {label}…");
        self.run_git_changes_op(cwd, args);
    }

    /// Ask before throwing away worktree changes. A range can mix tracked and
    /// untracked rows, which need two different commands, so the confirmation
    /// queues the second one behind the first.
    pub(in crate::tui::app) fn discard_selected(&mut self, unstaged_only: bool) {
        let targets = self.target_paths();
        if targets.is_empty() {
            self.status = "pick a file or a directory to discard".into();
            return;
        }
        let mut tracked = Vec::new();
        let mut untracked = Vec::new();
        for (path, stage) in targets {
            match stage {
                Stage::Untracked => untracked.push(path),
                // One row stands for both halves now. Discarding the worktree
                // half leaves the index alone; discarding everything still
                // starts by asking for the change to be unstaged first, which
                // is what this key has always said.
                Stage::Staged if unstaged_only => {}
                Stage::Staged => {
                    self.status = "unstage that change first (u), then discard it".into();
                    return;
                }
                _ => tracked.push(path),
            }
        }
        if tracked.is_empty() && untracked.is_empty() {
            self.status = "that change is staged: u unstages it first".into();
            return;
        }
        let count = tracked.len() + untracked.len();
        let summary = if count == 1 {
            let path = tracked
                .first()
                .or_else(|| untracked.first())
                .cloned()
                .unwrap_or_default();
            format!("discard changes in {path}? this cannot be undone")
        } else {
            format!(
                "discard {}? this cannot be undone",
                Self::range_label(count)
            )
        };
        let mut then = Vec::new();
        let args = if tracked.is_empty() {
            let mut args = vec!["clean".into(), "-fd".into(), "--".into()];
            args.extend(untracked);
            args
        } else {
            // `checkout --` restores from the index, so a staged half survives
            // the discard, which is what "unstaged half only" promises.
            let mut args = vec!["checkout".into(), "--".into()];
            args.extend(tracked);
            if !untracked.is_empty() {
                let mut clean = vec!["clean".into(), "-fd".into(), "--".into()];
                clean.extend(untracked);
                then.push(clean);
            }
            args
        };
        self.clear_range_select();
        self.git_changes.confirm = Some(GitChangesConfirm {
            summary,
            args,
            then,
        });
    }

    /// `a`: stage everything, like lazygit's stage-all. One `git add -A` is
    /// both faster and atomic compared to adding each row in turn.
    pub(in crate::tui::app) fn stage_all(&mut self) {
        let Some(cwd) = self.git_changes.cwd.clone() else {
            return;
        };
        self.clear_range_select();
        self.run_git_changes_op(cwd, vec!["add".into(), "-A".into()]);
    }

    /// `a`: lazygit's toggle-staged-all. Anything left unstaged means "stage
    /// everything"; a fully staged index means "take it all back out".
    pub(in crate::tui::app) fn toggle_stage_all(&mut self) {
        let anything_unstaged = self
            .git_changes
            .changes
            .iter()
            .any(|change| change.stage != Stage::Staged);
        if anything_unstaged {
            self.stage_all();
        } else {
            self.unstage_all();
        }
    }

    /// The inverse of [`App::stage_all`]: empty the index, or fall back to
    /// `rm --cached` in a repository that has no commit to reset against.
    pub(in crate::tui::app) fn unstage_all(&mut self) {
        let Some(cwd) = self.git_changes.cwd.clone() else {
            return;
        };
        if !self
            .git_changes
            .changes
            .iter()
            .any(|change| change.stage == Stage::Staged)
        {
            self.status = "nothing staged".into();
            return;
        }
        self.clear_range_select();
        let args = if git_capture(&cwd, &["rev-parse", "--verify", "HEAD"]).is_some() {
            vec!["reset".into(), "HEAD".into()]
        } else {
            vec!["rm".into(), "--cached".into(), "-r".into(), ".".into()]
        };
        self.run_git_changes_op(cwd, args);
    }

    /// `D`: lazygit's reset menu. Every entry acts on the whole working tree
    /// rather than the row under the cursor, so the panel never has to guess
    /// which change a reset meant.
    pub(in crate::tui::app) fn reset_menu(&mut self) {
        if self.git_changes.changes.is_empty() {
            self.status = "nothing to reset".into();
            return;
        }
        let run = |args: &[&str], then: Vec<Vec<String>>| GitChangesMenuAction::Run {
            summary: None,
            args: args.iter().map(|arg| arg.to_string()).collect(),
            then,
        };
        let asked =
            |summary: &str, args: &[&str], then: Vec<Vec<String>>| GitChangesMenuAction::Run {
                summary: Some(summary.to_string()),
                args: args.iter().map(|arg| arg.to_string()).collect(),
                then,
            };
        self.open_git_changes_menu(
            "reset".into(),
            vec![
                (
                    'x',
                    "nuke working tree · reset --hard HEAD && clean -fd".into(),
                    asked(
                        "nuke the working tree? staged, unstaged and untracked changes are lost",
                        &["reset", "--hard", "HEAD"],
                        vec![vec!["clean".into(), "-fd".into()]],
                    ),
                ),
                (
                    'u',
                    "discard unstaged changes · checkout -- .".into(),
                    run(&["checkout", "--", "."], Vec::new()),
                ),
                (
                    'c',
                    "discard untracked files · clean -fd".into(),
                    run(&["clean", "-fd"], Vec::new()),
                ),
                (
                    'S',
                    "discard staged changes · stash the index, then drop it".into(),
                    asked(
                        "discard the staged changes? they are stashed and the stash is dropped",
                        &["stash", "push", "--staged"],
                        vec![vec!["stash".into(), "drop".into()]],
                    ),
                ),
                (
                    's',
                    "soft reset · reset --soft HEAD".into(),
                    run(&["reset", "--soft", "HEAD"], Vec::new()),
                ),
                (
                    'm',
                    "mixed reset · reset --mixed HEAD".into(),
                    run(&["reset", "--mixed", "HEAD"], Vec::new()),
                ),
                (
                    'h',
                    "hard reset · reset --hard HEAD".into(),
                    asked(
                        "hard reset? unstaged changes are lost",
                        &["reset", "--hard", "HEAD"],
                        Vec::new(),
                    ),
                ),
            ],
        );
    }

    pub(in crate::tui::app) fn start_commit_input(&mut self, amend: bool) {
        if self.git_changes.op.is_some() {
            self.status = "git is still running".into();
            return;
        }
        let staged = self
            .git_changes
            .changes
            .iter()
            .any(|change| change.stage == Stage::Staged);
        if !staged && !amend {
            self.status = "nothing staged: press s on a change first".into();
            return;
        }
        // A commit message collects a description too, so it goes through
        // `new`, which gives Commit/Amend a second line.
        self.git_changes.input = Some(GitChangesInput::new(
            if amend {
                GitChangesInputKind::Amend
            } else {
                GitChangesInputKind::Commit
            },
            CmdLine::new('>'),
        ));
        self.status = if amend {
            "amend the last commit · Enter confirms · Esc cancels".into()
        } else {
            "commit message · Enter commits · Esc cancels".into()
        };
    }

    pub(in crate::tui::app) fn start_branch_input(&mut self) {
        if self.git_changes.op.is_some() {
            self.status = "git is still running".into();
            return;
        }
        self.git_changes.input = Some(GitChangesInput {
            body: None,
            focus: InputFocus::Summary,
            kind: GitChangesInputKind::NewBranch,
            input: CmdLine::new('>'),
        });
        self.status = "new branch from HEAD · Enter creates and checks it out".into();
    }

    /// `R` on a branch: type a new name, pre-filled with the old one so a typo
    /// can be fixed instead of retyped.
    pub(in crate::tui::app) fn start_rename_branch(&mut self) {
        if self.git_changes.op.is_some() {
            self.status = "git is still running".into();
            return;
        }
        let Some(row) = self
            .git_changes
            .branch_rows
            .get(self.git_changes.flat[Panel::Branches.index()].selected)
            .cloned()
        else {
            self.status = "pick a branch to rename".into();
            return;
        };
        let mut input = CmdLine::new('>');
        input.insert_str(&row.name);
        self.git_changes.rename_base = Some(row.name.clone());
        self.git_changes.input = Some(GitChangesInput {
            body: None,
            focus: InputFocus::Summary,
            kind: GitChangesInputKind::RenameBranch,
            input,
        });
        self.status = format!("rename {} · Enter renames it · Esc cancels", row.name);
    }

    /// Ask for the stash message, remembering which form `S` picked.
    pub(in crate::tui::app) fn start_stash_input(&mut self, kind: StashKind) {
        if self.git_changes.op.is_some() {
            self.status = "git is still running".into();
            return;
        }
        self.git_changes.stash_kind = Some(kind);
        self.git_changes.input = Some(GitChangesInput {
            body: None,
            focus: InputFocus::Summary,
            kind: GitChangesInputKind::Stash,
            input: CmdLine::new('>'),
        });
        self.status = format!("{} · message optional · Enter stashes", kind.label());
    }

    /// `S`: lazygit's stash menu. `s` is the plain "stash everything" shortcut,
    /// so `S` is where the four other forms live.
    pub(in crate::tui::app) fn stash_menu(&mut self) {
        let staged = self
            .git_changes
            .changes
            .iter()
            .any(|change| change.stage == Stage::Staged);
        if self.git_changes.changes.is_empty() {
            self.status = "nothing to stash".into();
            return;
        }
        let item = |key: char, kind: StashKind, disabled: Option<&str>| GitChangesMenuItem {
            key,
            label: kind.label().to_string(),
            action: GitChangesMenuAction::Stash(kind),
            disabled: disabled.map(str::to_string),
        };
        // lazygit greys the staged form out when the index is empty, because git
        // refuses to stash nothing. The unstaged form stays enabled: with nothing
        // staged it is just an ordinary stash.
        let staged_reason = (!staged).then_some("nothing staged: stage a change first");
        self.open_git_changes_menu_with(
            "stash options".into(),
            vec![
                item('a', StashKind::All, None),
                item('i', StashKind::KeepIndex, None),
                item('U', StashKind::IncludeUntracked, None),
                item('s', StashKind::Staged, staged_reason),
                item('u', StashKind::Unstaged, None),
            ],
        );
    }

    /// `M` in the working tree: lazygit's merge-conflict menu. Only a path git
    /// reports as conflicted has anything to settle.
    pub(in crate::tui::app) fn conflict_menu(&mut self) {
        let Some((path, _)) = self.selected_path() else {
            self.status = "pick a conflicted file".into();
            return;
        };
        let conflicted = self
            .git_changes
            .changes
            .iter()
            .any(|change| change.path == path && change.code == 'U');
        if !conflicted {
            self.status = format!("{path} has no conflict to resolve");
            return;
        }
        let item = |key: char, label: &str, resolution: MergeResolution| GitChangesMenuItem {
            key,
            label: label.to_string(),
            action: GitChangesMenuAction::MergeConflict(resolution),
            disabled: None,
        };
        self.open_git_changes_menu_with(
            format!("resolve {path}"),
            vec![
                item(
                    'c',
                    "keep this branch · checkout --ours",
                    MergeResolution::Ours,
                ),
                item(
                    'i',
                    "take the incoming side · checkout --theirs",
                    MergeResolution::Theirs,
                ),
                item(
                    'b',
                    "keep both, in file order · merge-file --union",
                    MergeResolution::Union,
                ),
                item(
                    'm',
                    "open git mergetool in the terminal",
                    MergeResolution::Tool,
                ),
            ],
        );
    }

    /// Settle the conflicted file under the cursor, then stage it: git counts a
    /// conflict as resolved only once the repaired file is in the index.
    pub(in crate::tui::app) fn resolve_selected_conflict(&mut self, resolution: MergeResolution) {
        if self.git_changes.op.is_some() {
            self.status = "git is still running".into();
            return;
        }
        let Some((path, _)) = self.selected_path() else {
            self.status = "pick a conflicted file".into();
            return;
        };
        let Some(cwd) = self.git_changes.cwd.clone() else {
            return;
        };
        match resolution {
            MergeResolution::Ours | MergeResolution::Theirs => {
                let side = if resolution == MergeResolution::Ours {
                    "--ours"
                } else {
                    "--theirs"
                };
                // The checkout picks the side; the queued add marks it resolved.
                self.run_git_changes_op_queued(
                    cwd,
                    vec!["checkout".into(), side.into(), "--".into(), path.clone()],
                    vec![vec!["add".into(), "--".into(), path]],
                );
            }
            MergeResolution::Union => match union_merge(&cwd, &path) {
                Ok(bytes) => {
                    if let Err(err) = std::fs::write(cwd.join(&path), bytes) {
                        self.status = format!("cannot write {path}: {err}");
                        return;
                    }
                    self.run_git_changes_op_queued(
                        cwd,
                        vec!["add".into(), "--".into(), path],
                        Vec::new(),
                    );
                }
                Err(err) => self.status = format!("cannot merge {path}: {err}"),
            },
            MergeResolution::Tool => {
                let mut command = std::process::Command::new("git");
                command
                    .args(["mergetool", "--"])
                    .arg(&path)
                    .current_dir(&cwd);
                let outcome = super::run_with_terminal(&mut command);
                self.force_clear = true;
                self.git_changes_scanned_at = None;
                self.status = match outcome {
                    Ok(()) => format!("mergetool closed · stage {path} once it reads right"),
                    Err(err) => format!("mergetool: {err:#}"),
                };
            }
        }
    }

    /// `T`: tag the branch or commit under the cursor. The target is resolved
    /// when the dialog opens, so only the name has to be typed.
    pub(in crate::tui::app) fn start_tag_input(&mut self) {
        if self.git_changes.op.is_some() {
            self.status = "git is still running".into();
            return;
        }
        let target = match self.git_changes.panel {
            Panel::Branches => self
                .git_changes
                .branch_rows
                .get(self.git_changes.cursor(Panel::Branches).selected)
                .map(|row| row.name.clone()),
            // Commits carry their hash in a typed row, so `row_of` (which only
            // reads the flat panels) would report an empty list here.
            Panel::Commits => self
                .git_changes
                .commit_rows
                .get(self.git_changes.cursor(Panel::Commits).selected)
                .map(|row| row.hash.clone()),
            Panel::Reflog => row_of(&self.git_changes, Panel::Reflog).map(|row| row.key.clone()),
            _ => None,
        };
        let Some(target) = target else {
            self.status = "pick a branch or a commit to tag".into();
            return;
        };
        self.git_changes.tag_target = Some(target.clone());
        self.git_changes.input = Some(GitChangesInput {
            body: None,
            focus: InputFocus::Summary,
            kind: GitChangesInputKind::NewTag,
            input: CmdLine::new('>'),
        });
        self.status = format!("tag {target} · type a name · Enter creates it");
    }

    /// `-` in the working tree: fold every stage and every directory, lazygit's
    /// collapse-all, so a long change list fits on one screen.
    pub(in crate::tui::app) fn collapse_all_folds(&mut self) {
        // Ancestors of every changed path, derived before the borrow ends so the
        // new set can be assigned in one go.
        let dirs: HashSet<String> = self
            .git_changes
            .changes
            .iter()
            .flat_map(|change| {
                change
                    .path
                    .match_indices('/')
                    .map(move |(index, _)| change.path[..index].to_string())
            })
            .collect();
        self.git_changes.folded = dirs;
        self.rebuild_git_changes_rows();
        self.status = "folded everything".into();
    }

    /// `=`: the inverse of collapse-all.
    pub(in crate::tui::app) fn expand_all_folds(&mut self) {
        self.git_changes.folded.clear();
        self.rebuild_git_changes_rows();
        self.status = "unfolded everything".into();
    }

    /// `-` on a branch: jump back to the branch checked out before this one,
    /// lazygit's checkout-previous.
    pub(in crate::tui::app) fn checkout_previous_branch(&mut self) {
        let Some(cwd) = self.git_changes.cwd.clone() else {
            return;
        };
        self.run_git_changes_op(cwd, vec!["switch".into(), "-".into()]);
    }

    /// `t` on a commit: undo it with a new commit, leaving history append-only.
    pub(in crate::tui::app) fn revert_selected_commit(&mut self) {
        let row = match self.git_changes.panel {
            Panel::Commits => self
                .git_changes
                .commit_rows
                .get(self.git_changes.cursor(Panel::Commits).selected)
                .map(|row| (row.hash.clone(), row.short.clone())),
            Panel::Reflog => row_of(&self.git_changes, Panel::Reflog)
                .map(|row| (row.key.clone(), row.text.clone())),
            _ => None,
        };
        let Some((hash, label)) = row else {
            self.status = "pick a commit to revert".into();
            return;
        };
        self.ask_confirm(
            format!("revert {label}? this adds a commit that undoes it"),
            vec!["revert".into(), "--no-edit".into(), hash],
        );
    }

    /// The commit under the cursor plus how many commits sit above it, which is
    /// also the number of `pick` lines `git rebase -i` will list before it.
    pub(in crate::tui::app) fn selected_commit_for_rebase(&self) -> Option<(CommitRow, usize)> {
        let row = self
            .git_changes
            .commit_rows
            .get(self.git_changes.cursor(Panel::Commits).selected)?
            .clone();
        let cwd = self.git_changes.cwd.clone()?;
        let above = git_capture(
            &cwd,
            &["rev-list", "--count", &format!("{}..HEAD", row.hash)],
        )
        .and_then(|count| count.trim().parse::<usize>().ok())?;
        Some((row, above))
    }

    /// `s`/`f`: fold the selected commit into the one below it. The combined
    /// commit is built with `commit-tree` and the commits above it are replayed
    /// onto it, so no interactive todo editor is needed.
    pub(in crate::tui::app) fn squash_selected_commit(&mut self, fixup: bool) {
        if self.git_changes.op.is_some() {
            self.status = "git is still running".into();
            return;
        }
        let Some((row, _above)) = self.selected_commit_for_rebase() else {
            self.status = "pick a commit to squash".into();
            return;
        };
        let Some(cwd) = self.git_changes.cwd.clone() else {
            return;
        };
        let (tx, rx) = std::sync::mpsc::channel();
        let row_hash = row.hash.clone();
        let short = row.short.clone();
        if std::thread::Builder::new()
            .name("eix-git-squash".into())
            .spawn(move || {
                // Every read and the `commit-tree` call stay on this thread: a
                // deep history or a slow disk would otherwise stall a frame.
                let result = match squash_commit_in(&cwd, &row_hash, fixup) {
                    Ok(combined) => OpResult {
                        ok: true,
                        summary: String::new(),
                        detail: String::new(),
                        head_before: None,
                        follow_up: Some(GitChangesFollowUp::Squash {
                            combined,
                            row_hash,
                            short,
                            fixup,
                        }),
                        force_clear: false,
                    },
                    Err(SquashError::FirstCommit) => OpResult {
                        ok: false,
                        summary: format!("{short} is the first commit"),
                        detail: "nothing below it".into(),
                        head_before: None,
                        follow_up: None,
                        force_clear: false,
                    },
                    Err(SquashError::Failed(detail)) => OpResult {
                        ok: false,
                        summary: "could not combine the commits".into(),
                        detail,
                        head_before: None,
                        follow_up: None,
                        force_clear: false,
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

    /// `d`: remove the commit from the branch by replaying everything after it
    /// onto its parent. Nothing is pushed, but the hashes after it change.
    pub(in crate::tui::app) fn drop_selected_commit(&mut self) {
        if self.git_changes.op.is_some() {
            self.status = "git is still running".into();
            return;
        }
        let Some(row) = self
            .git_changes
            .commit_rows
            .get(self.git_changes.cursor(Panel::Commits).selected)
            .map(|row| (row.hash.clone(), row.short.clone()))
        else {
            self.status = "pick a commit to drop".into();
            return;
        };
        self.ask_confirm(
            format!("drop {}? commits after it are rewritten", row.1),
            vec![
                "rebase".into(),
                "--onto".into(),
                format!("{}~", row.0),
                row.0.clone(),
            ],
        );
    }

    /// `p`: replay the commit under the cursor onto the checked-out branch.
    pub(in crate::tui::app) fn pick_selected_commit(&mut self) {
        if self.git_changes.op.is_some() {
            self.status = "git is still running".into();
            return;
        }
        let Some(row) = self
            .git_changes
            .commit_rows
            .get(self.git_changes.cursor(Panel::Commits).selected)
            .map(|row| row.hash.clone())
        else {
            self.status = "pick a commit to cherry-pick".into();
            return;
        };
        let Some(cwd) = self.git_changes.cwd.clone() else {
            return;
        };
        self.run_git_changes_op(cwd, vec!["cherry-pick".into(), row]);
    }

    /// `A`: fold the staged changes into the selected commit. Only the top
    /// commit can be amended without driving a multi-step rebase, so anything
    /// deeper says so instead of guessing.
    pub(in crate::tui::app) fn amend_selected_commit(&mut self) {
        if self.git_changes.op.is_some() {
            self.status = "git is still running".into();
            return;
        }
        let Some((row, above)) = self.selected_commit_for_rebase() else {
            self.status = "pick a commit to amend".into();
            return;
        };
        if above != 0 {
            self.status = format!(
                "{} is not the top commit: amend it by squashing the fix into it",
                row.short
            );
            return;
        }
        let staged = self
            .git_changes
            .changes
            .iter()
            .any(|change| change.stage == Stage::Staged);
        if !staged {
            self.status = "nothing staged: press s on a change first".into();
            return;
        }
        self.ask_confirm(
            format!("amend {} with the staged changes?", row.short),
            vec!["commit".into(), "--amend".into(), "--no-edit".into()],
        );
    }

    pub(in crate::tui::app) fn start_worktree_input(&mut self) {
        if self.git_changes.op.is_some() {
            self.status = "git is still running".into();
            return;
        }
        // eix's own layout is `<repo>/.worktrees/<slug>`, the same shape
        // `--worktree` creates, so the path is prefilled down to the slug.
        let slug = self
            .git_changes
            .branch
            .head
            .as_deref()
            .filter(|head| !head.starts_with('('))
            .unwrap_or("task");
        let mut input = CmdLine::new('>');
        input.insert_str(&format!(".worktrees/{slug}"));
        self.git_changes.input = Some(GitChangesInput {
            body: None,
            focus: InputFocus::Summary,
            kind: GitChangesInputKind::NewWorktree,
            input,
        });
        self.status = format!(".worktrees/{slug} · branch eix/{slug} · Enter adds it");
    }

    pub(in crate::tui::app) fn commit_input_done(&mut self) {
        let Some(input) = self.git_changes.input.take() else {
            return;
        };
        let body = input
            .body
            .as_ref()
            .map(|line| line.text.clone())
            .unwrap_or_default();
        let message = join_commit_message(&input.input.text, &body).unwrap_or_default();
        let args = match input.kind {
            GitChangesInputKind::Commit => {
                if message.is_empty() {
                    self.status = "empty message: commit cancelled".into();
                    return;
                }
                let mut args = vec!["commit".into()];
                if std::mem::take(&mut self.git_changes.skip_hooks) {
                    args.push("--no-verify".into());
                }
                args.push("-m".into());
                args.push(message);
                args
            }
            GitChangesInputKind::Amend => {
                let mut args = vec!["commit".into(), "--amend".into()];
                if !message.is_empty() {
                    args.push("-m".into());
                    args.push(message);
                } else {
                    args.push("--no-edit".into());
                }
                args
            }
            GitChangesInputKind::NewBranch => {
                if message.is_empty() {
                    self.status = "empty branch name: cancelled".into();
                    return;
                }
                vec!["switch".into(), "-c".into(), message]
            }
            GitChangesInputKind::RenameBranch => {
                let old = self.git_changes.rename_base.take().unwrap_or_default();
                if message.is_empty() {
                    self.status = "empty branch name: cancelled".into();
                    return;
                }
                if message == old {
                    self.status = "name unchanged: nothing to rename".into();
                    return;
                }
                vec!["branch".into(), "-m".into(), old, message]
            }
            GitChangesInputKind::NewWorktree => {
                if message.is_empty() {
                    self.status = "empty worktree path: cancelled".into();
                    return;
                }
                // `git worktree add <path>` names the new branch after the path's
                // basename, which collides as soon as the prefilled slug matches
                // a branch that exists. Name it `eix/<slug>` explicitly, the same
                // pairing `--worktree` creates.
                let slug = std::path::Path::new(&message)
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .filter(|name| !name.is_empty())
                    .unwrap_or_else(|| "task".to_string());
                vec![
                    "worktree".into(),
                    "add".into(),
                    "-b".into(),
                    format!("eix/{slug}"),
                    message,
                ]
            }
            GitChangesInputKind::Stash => {
                let kind = self.git_changes.stash_kind.take().unwrap_or(StashKind::All);
                let anything_staged = self
                    .git_changes
                    .changes
                    .iter()
                    .any(|change| change.stage == Stage::Staged);
                kind.args(&message, anything_staged)
            }
            GitChangesInputKind::NewTag => {
                let target = self.git_changes.tag_target.take().unwrap_or_default();
                if message.is_empty() {
                    self.status = "empty tag name: cancelled".into();
                    return;
                }
                if target.is_empty() {
                    self.status = "no target for the tag: cancelled".into();
                    return;
                }
                vec!["tag".into(), message, target]
            }
            // The four dialogs below act on a target captured when they opened,
            // so they resolve themselves instead of going through `args`.
            GitChangesInputKind::Reword => {
                let Some(hash) = self.git_changes.reword_target.take() else {
                    self.status = "no commit to reword".into();
                    return;
                };
                if message.is_empty() {
                    self.status = "empty message: reword cancelled".into();
                    return;
                }
                self.apply_reword(&hash, message);
                return;
            }
            GitChangesInputKind::CheckoutByName => {
                if message.is_empty() {
                    self.status = "empty branch name: cancelled".into();
                    return;
                }
                let Some(cwd) = self.git_changes.cwd.clone() else {
                    self.status = "no repository: nothing ran".into();
                    return;
                };
                if git_capture(
                    &cwd,
                    &["rev-parse", "--verify", &format!("refs/heads/{message}")],
                )
                .is_some()
                {
                    self.run_git_changes_op(cwd, vec!["switch".into(), message]);
                } else {
                    // lazygit asks before creating the missing branch; the
                    // confirmation carries the command, so `y` is the answer.
                    self.ask_confirm(
                        format!("{message} does not exist: create it and switch?"),
                        vec!["switch".into(), "-c".into(), message],
                    );
                }
                return;
            }
            GitChangesInputKind::SetUpstream => {
                let branch = self
                    .selected_branch()
                    .map(|row| row.name)
                    .unwrap_or_default();
                if message.is_empty() || branch.is_empty() {
                    self.status = "empty upstream: cancelled".into();
                    return;
                }
                vec![
                    "branch".into(),
                    format!("--set-upstream-to={message}"),
                    branch,
                ]
            }
            GitChangesInputKind::MoveToNewBranch => {
                if message.is_empty() {
                    self.status = "empty branch name: cancelled".into();
                    return;
                }
                let Some(parent) = self.git_changes.pending_target.take() else {
                    self.status = "nothing to move".into();
                    return;
                };
                let Some(cwd) = self.git_changes.cwd.clone() else {
                    return;
                };
                // The rewind is `reset --hard`, so uncommitted work would go
                // with it. Refusing beats destroying it.
                if !git_capture(&cwd, &["status", "--porcelain"])
                    .unwrap_or_default()
                    .trim()
                    .is_empty()
                {
                    self.git_changes.pending_target = Some(parent);
                    self.status =
                        "move would discard uncommitted changes: commit or stash first".into();
                    return;
                }
                // The branch keeps the commits, the current one steps back to
                // where they started, so a move is a branch plus a rewind.
                self.run_git_changes_op_queued(
                    cwd,
                    vec!["branch".into(), message],
                    vec![vec!["reset".into(), "--hard".into(), parent]],
                );
                return;
            }
            GitChangesInputKind::PushTag => {
                let Some(tag) = row_of(&self.git_changes, Panel::Tags).map(|row| row.key.clone())
                else {
                    self.status = "no tag selected: cancelled".into();
                    return;
                };
                let remote = if message.is_empty() {
                    "origin".to_string()
                } else {
                    message
                };
                self.ask_confirm(
                    format!("push {tag} to {remote}?"),
                    vec!["push".into(), remote, tag],
                );
                return;
            }
        };
        // Resolved after the match so a refused name reports itself even when
        // no scan has found a repository yet.
        let Some(cwd) = self.git_changes.cwd.clone() else {
            self.status = "no repository: nothing ran".into();
            return;
        };
        self.run_git_changes_op(cwd, args);
    }

    pub(in crate::tui::app) fn handle_git_changes_input(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            // `Tab` walks to the description and back.
            KeyCode::Tab => {
                if let Some(input) = self.git_changes.input.as_mut() {
                    if input.body.is_some() {
                        input.focus = match input.focus {
                            InputFocus::Summary => InputFocus::Body,
                            InputFocus::Body => InputFocus::Summary,
                        };
                    }
                }
            }
            KeyCode::Enter => self.commit_input_done(),
            KeyCode::Esc => {
                self.git_changes.input = None;
                self.git_changes.rename_base = None;
                self.git_changes.tag_target = None;
                // A cancelled `w` must not make the next plain `c` skip the
                // hooks: the flag belongs to the dialog that asked for it.
                self.git_changes.skip_hooks = false;
                self.status = "cancelled".into();
            }
            KeyCode::Backspace => {
                if let Some(input) = self.git_changes.input.as_mut() {
                    input.active().backspace();
                }
            }
            KeyCode::Delete => {
                if let Some(input) = self.git_changes.input.as_mut() {
                    input.active().delete();
                }
            }
            KeyCode::Left => {
                if let Some(input) = self.git_changes.input.as_mut() {
                    input.active().left();
                }
            }
            KeyCode::Right => {
                if let Some(input) = self.git_changes.input.as_mut() {
                    input.active().right();
                }
            }
            KeyCode::Home => {
                if let Some(input) = self.git_changes.input.as_mut() {
                    input.active().home();
                }
            }
            KeyCode::End => {
                if let Some(input) = self.git_changes.input.as_mut() {
                    input.active().end();
                }
            }
            KeyCode::Char('u') if ctrl => {
                if let Some(input) = self.git_changes.input.as_mut() {
                    input.active().kill_to_start();
                }
            }
            KeyCode::Char('k') if ctrl => {
                if let Some(input) = self.git_changes.input.as_mut() {
                    input.active().kill_to_end();
                }
            }
            KeyCode::Char('w') if ctrl => {
                if let Some(input) = self.git_changes.input.as_mut() {
                    input.active().kill_word();
                }
            }
            KeyCode::Char(ch) if !ctrl => {
                if let Some(input) = self.git_changes.input.as_mut() {
                    input.active().insert_char(ch);
                }
            }
            _ => {}
        }
    }

    pub(in crate::tui::app) fn execute_git_changes_confirm(&mut self, yes: bool) {
        // Answering while another write runs used to drop the confirmation on
        // the floor. Keep it up so `y` can be pressed again once git is done.
        if yes && self.git_changes.op.is_some() {
            self.status = "git is still running: answer again once it finishes".into();
            return;
        }
        let Some(confirm) = self.git_changes.confirm.take() else {
            return;
        };
        if !yes {
            // A cancelled push must not leave its lease retry armed: a later,
            // unrelated rejection would otherwise offer to overwrite the remote.
            self.git_changes.force_push_retry = None;
            self.status = "cancelled".into();
            return;
        }
        let Some(cwd) = self.git_changes.cwd.clone() else {
            return;
        };
        self.run_git_changes_op_queued(cwd, confirm.args, confirm.then);
    }

    /// Run a git command on a scratch thread and report the result on the next
    /// tick, so the panel never blocks on the network or a big checkout.
    pub(in crate::tui::app) fn run_git_changes_op(
        &mut self,
        cwd: std::path::PathBuf,
        args: Vec<String>,
    ) {
        self.run_git_changes_op_with_stdin(cwd, args, None);
    }
}

enum SquashError {
    FirstCommit,
    Failed(String),
}

/// Build the combined commit for a squash/fixup. Runs on the scratch thread so
/// the reads and `commit-tree` never block the UI.
fn squash_commit_in(cwd: &Path, hash: &str, fixup: bool) -> Result<String, SquashError> {
    // The first commit of the branch has nothing below it to fold into.
    if git_capture(cwd, &["rev-parse", "--verify", &format!("{hash}^")]).is_none() {
        return Err(SquashError::FirstCommit);
    }
    // The commit below keeps its identity; only its tree and message grow.
    let parent = format!("{hash}^");
    let grandparent = format!("{parent}^");
    let tree = format!("{hash}^{{tree}}");
    let below = git_capture(cwd, &["log", "-1", "--format=%B", &parent])
        .unwrap_or_default()
        .trim_end()
        .to_string();
    let message = if fixup {
        below
    } else {
        let own = git_capture(cwd, &["log", "-1", "--format=%B", hash]).unwrap_or_default();
        format!("{below}\n\n{}", own.trim_end())
    };
    let author_field = |field: &str| {
        git_capture(cwd, &["log", "-1", &format!("--format=%{field}"), &parent])
            .unwrap_or_default()
            .trim_end()
            .to_string()
    };
    // Folding into the branch's first commit drops the parent line: the
    // combined commit becomes a root, the way `rebase --root` treats it.
    let base = git_capture(cwd, &["rev-parse", "--verify", &grandparent])
        .map(|hash| hash.trim().to_string());
    let mut args = vec!["commit-tree".to_string(), tree];
    if let Some(base) = base {
        args.push("-p".into());
        args.push(base);
    }
    args.push("-F".into());
    args.push("-".into());
    let combined = std::process::Command::new("git")
        .args(&args)
        .current_dir(cwd)
        .env("GIT_AUTHOR_NAME", author_field("an"))
        .env("GIT_AUTHOR_EMAIL", author_field("ae"))
        .env("GIT_AUTHOR_DATE", author_field("aI"))
        // A repository without a configured identity would otherwise reject
        // the new commit; reuse the author for the committer.
        .env("GIT_COMMITTER_NAME", author_field("an"))
        .env("GIT_COMMITTER_EMAIL", author_field("ae"))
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
                .write_all(message.as_bytes())?;
            child.wait_with_output()
        });
    match combined {
        Ok(output) if output.status.success() => {
            Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
        }
        Ok(output) => Err(SquashError::Failed(
            String::from_utf8_lossy(&output.stderr).trim().to_string(),
        )),
        Err(err) => Err(SquashError::Failed(err.to_string())),
    }
}
