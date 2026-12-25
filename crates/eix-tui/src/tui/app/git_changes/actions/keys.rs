use super::*;

impl App {
    pub(in crate::tui::app) fn handle_git_changes_key(
        &mut self,
        key: KeyEvent,
        tx: &UnboundedSender<Command>,
    ) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        // A destructive action asks first, and owns the keyboard while it does.
        if self.git_changes.confirm.is_some() {
            match key.code {
                // Enter confirms, the way lazygit's own prompts do; `y`/`n`
                // stay because the panel has always shown `y/n` in its line.
                KeyCode::Enter | KeyCode::Char('y') | KeyCode::Char('Y') => {
                    self.execute_git_changes_confirm(true)
                }
                KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                    self.execute_git_changes_confirm(false)
                }
                _ => {}
            }
            return;
        }
        // The commit/branch/stash editor is modal too.
        if self.git_changes.input.is_some() {
            self.handle_git_changes_input(key);
            return;
        }
        // An open menu owns the keys: its `i`, `r` or `Esc` never reach the row
        // behind the popup.
        if self.handle_git_changes_menu_key(key) {
            return;
        }
        // The rebase todo owns the keyboard while it is open.
        if self.git_changes.todo.is_some() {
            self.handle_todo_key(key);
            return;
        }
        // The filter is modal: every key edits it until Enter or Esc.
        if self.git_changes.filtering {
            match key.code {
                KeyCode::Enter => {
                    self.git_changes.filtering = false;
                }
                KeyCode::Esc => {
                    self.git_changes.filtering = false;
                    self.git_changes.query.clear();
                    self.rebuild_git_changes_rows();
                }
                KeyCode::Backspace => {
                    self.git_changes.query.pop();
                    self.rebuild_git_changes_rows();
                }
                KeyCode::Char(character) if !ctrl => {
                    self.git_changes.query.push(character);
                    self.rebuild_git_changes_rows();
                }
                _ => {}
            }
            return;
        }
        // The line cursor sits in front of the file list: `j`/`k` move its line.
        if self.git_changes.stage_view.is_some() && self.handle_stage_view_key(key) {
            return;
        }
        // The commit reader sits in front of everything else too: `j`/`k` scroll
        // the commit in the right pane rather than moving the commit list.
        if self.git_changes.commit_view.is_some() && self.handle_commit_view_key(key) {
            return;
        }
        // `Ctrl-g` is the window's own toggle: the binding that opened it has to
        // close it too, or a full-frame window traps the chord that got you in.
        // The modal blocks above own their keys while they are open, so this
        // cannot steal a key from a confirm, an input or a rebase todo.
        if self.keybinds.normal_action(key) == Some(crate::tui::keys::KeyAction::GitChanges) {
            self.toggle_git_changes();
            return;
        }
        // No leader chords in here. The window is a place to work on git, not to
        // reach the rest of the TUI: `Esc`/`i`/`q` hand the frame back and the
        // leader starts working again from the prompt. That is what frees the
        // space bar for lazygit's stage key instead of a chord prefix.
        if self.pending_leader {
            self.pending_leader = false;
        }
        // `[keys] git_<panel>_<action>` moves a key: map it back onto the one
        // this dispatch table reads, so the table itself stays the single list
        // of what each key does.
        let key = match self.keybinds.git_remap(key, self.git_changes.panel.label()) {
            crate::tui::keys::GitKey::Act(default) => default,
            // The action moved to another key, so this one no longer runs it.
            crate::tui::keys::GitKey::Blocked => return,
        };
        // `1`–`5` focus a band, the way lazygit numbers its left column.
        if let KeyCode::Char(character @ '1'..='5') = key.code {
            let section = Section::ALL[(character as u8 - b'1') as usize];
            self.select_section(section);
            return;
        }
        match key.code {
            // `i` is the vim-style way back into the draft; Esc and `q` keep
            // working so a stray keystroke never traps the cursor in the panel.
            // `i` is lazygit's interactive rebase on a commit and the way back
            // into the draft everywhere else; `q` and `Esc` still close.
            KeyCode::Char('i') if !ctrl && self.git_changes.panel == Panel::Commits => {
                self.open_todo_rebase()
            }
            // lazygit's ignore-file: append the path to `.gitignore` instead of
            // leaving the window, which `i` still does in the other panels.
            KeyCode::Char('i') if !ctrl && self.git_changes.panel == Panel::Files => {
                let Some((path, _)) = self.selected_path() else {
                    self.status = "pick a file to ignore".into();
                    return;
                };
                let Some(cwd) = self.git_changes.cwd.clone() else {
                    return;
                };
                let ignore = cwd.join(".gitignore");
                let mut text = std::fs::read_to_string(&ignore).unwrap_or_default();
                if text.lines().any(|line| line.trim() == path) {
                    self.status = format!("{path} is already in .gitignore");
                    return;
                }
                if !text.is_empty() && !text.ends_with('\n') {
                    text.push('\n');
                }
                text.push_str(&path);
                text.push('\n');
                match std::fs::write(&ignore, text) {
                    Ok(()) => {
                        self.git_changes_scanned_at = None;
                        self.status = format!("ignored {path}");
                    }
                    Err(err) => self.status = format!("cannot write .gitignore: {err}"),
                }
            }
            KeyCode::Char('i') | KeyCode::Char('q') if !ctrl => self.close_git_window(),
            KeyCode::Esc => {
                // Esc drops an open range before it drops the window, the way
                // lazygit cancels a selection first.
                if self.git_changes.range_anchor.is_some() {
                    self.clear_range_select();
                    self.status = "range off".into();
                } else {
                    self.close_git_window();
                }
            }
            KeyCode::Char('j') | KeyCode::Down if !ctrl => self.move_panel(1),
            KeyCode::Char('k') | KeyCode::Up if !ctrl => self.move_panel(-1),
            KeyCode::Char('f') if ctrl => self.page_panel(1),
            KeyCode::Char('b') if ctrl => self.page_panel(-1),
            KeyCode::PageDown => self.page_panel(1),
            KeyCode::PageUp => self.page_panel(-1),
            // Half a screen up/down, lazygit's scroll unit. `Ctrl-d` is the
            // global quit key here, so the pair sits on the neighbouring keys.
            KeyCode::Char('e') if ctrl => self.half_page_panel(1),
            KeyCode::Char('y') if ctrl => self.half_page_panel(-1),
            // lazygit's paging and first/last keys. `g`/`G` belong to lazygit's
            // commit actions, so the jumps only live on `<`/`>` and Home/End.
            KeyCode::Char(',') if !ctrl => self.page_panel(-1),
            KeyCode::Char('.') if !ctrl => self.page_panel(1),
            KeyCode::Char('<') | KeyCode::Home if !ctrl => self.jump_panel(false),
            KeyCode::Char('>') if !ctrl => self.jump_panel(true),
            KeyCode::End if !ctrl => self.jump_panel(true),
            KeyCode::Char(']') if !ctrl => {
                let panel = self.git_changes.panel.next(1);
                self.select_panel(panel);
            }
            KeyCode::Char('[') if !ctrl => {
                let panel = self.git_changes.panel.next(-1);
                self.select_panel(panel);
            }
            // `h`/`l` walk the bands themselves, wrapping around, so the
            // cursor can leave a band without going back to its tabs.
            KeyCode::Char('h') if !ctrl => self.step_section(-1),
            KeyCode::Char('l') if !ctrl => self.step_section(1),
            // lazygit scrolls a focused diff sideways when lines are wrapped
            // off; `H`/`L` are the columns the panes cannot show.
            KeyCode::Char('H') if !ctrl => self.hscroll_preview(-4),
            KeyCode::Char('L') if !ctrl => self.hscroll_preview(4),
            // lazygit's `W`: one column of diff, or old and new side by side.
            KeyCode::Char('W') if !ctrl => {
                self.git_changes.split_diff = !self.git_changes.split_diff;
                self.status = if self.git_changes.split_diff {
                    "split diff · W goes back to one column".into()
                } else {
                    "unified diff · W splits the columns".into()
                };
            }
            KeyCode::Char('/') if !ctrl && self.git_changes.panel == Panel::Files => {
                self.git_changes.filtering = true;
                self.git_changes.query.clear();
                self.rebuild_git_changes_rows();
            }
            // `?` lists the keys of the focused panel plus the shared ones, in
            // the same scrollable overlay as a diff, so it can be read without
            // leaving the panel.
            KeyCode::Char('?') if !ctrl => self.open_git_changes_help(tx),
            // The line cursor owns the keys while it is open: `j`/`k` move the
            // line, not the file list behind it.
            // `Enter` on a file hands the panes a line cursor over its diff;
            // anywhere else it opens the full text (a branch is checked out).
            KeyCode::Enter => match self.git_changes.panel {
                Panel::Branches => self.checkout_selected_branch(),
                Panel::Worktrees => self.switch_to_selected_worktree(tx),
                Panel::Files => {
                    if !self.enter_stage_view() {
                        self.open_git_changes_diff();
                    }
                }
                // A commit is read in the right pane under a read-only cursor,
                // the way a file's `Enter` hands the pane its line cursor. No
                // popup: the diff belongs beside the list, not on top of it.
                Panel::Commits => {
                    self.enter_commit_view();
                }
                _ => self.open_git_changes_diff(),
            },
            // `Tab` folds; `Space` is the stage key here, the way lazygit uses
            // it, so folding needs a key of its own.
            KeyCode::Tab => {
                if self.git_changes.panel == Panel::Files {
                    self.toggle_git_changes_fold();
                }
            }
            // lazygit's worktree `o` opens the checkout in the editor rather than
            // showing the row's text: the row already says what it is.
            KeyCode::Char('o') if !ctrl && self.git_changes.panel == Panel::Worktrees => {
                self.open_selected_worktree()
            }
            // `o` opens the file itself with the tool `[git_changes.open]`
            // names, or the `$VISUAL`/`$EDITOR`/`xdg-open` fallback. A file
            // belongs in its editor, not in a read-only overlay.
            KeyCode::Char('o') if !ctrl && self.git_changes.panel == Panel::Files => {
                self.open_selected_path()
            }
            KeyCode::Char('o') if !ctrl => self.open_git_changes_diff(),
            // The overlay the old `o` opened is still here on `O`: reading a
            // diff inside the TUI must not need an external program.
            KeyCode::Char('O') if !ctrl => self.open_git_changes_diff(),
            // lazygit's `Select` key, now that `Space` is not a chord prefix
            // here: stage a change, check out a branch/commit/tag, or apply a
            // stash, depending on the focused panel.
            KeyCode::Char(' ') if !ctrl => match self.git_changes.panel {
                // A toggle, as in lazygit: a fully staged row is unstaged,
                // anything else is staged.
                Panel::Files => self.toggle_stage_selected(),
                Panel::Worktrees => self.switch_to_selected_worktree(tx),
                Panel::Branches => self.checkout_selected_branch(),
                Panel::RemoteBranches => self.checkout_selected_remote_branch(),
                Panel::Commits => self.checkout_selected_commit(),
                Panel::Tags => self.checkout_selected_tag(),
                Panel::Stash => self.apply_selected_stash(),
                _ => {}
            },
            // lazygit's working-tree keys: `s` stashes everything, `a` toggles
            // every change into the index, `A` amends the last commit and `C`
            // opens the commit editor. Staging is `Space`, as in lazygit.
            KeyCode::Char('s') if !ctrl && self.git_changes.panel == Panel::Files => {
                self.start_stash_input(StashKind::All)
            }
            KeyCode::Char('a') if !ctrl && self.git_changes.panel == Panel::Files => {
                self.toggle_stage_all()
            }
            KeyCode::Char('A') if !ctrl && self.git_changes.panel == Panel::Files => {
                self.start_commit_input(true)
            }
            // lazygit's `w`: commit the index without running the hooks.
            KeyCode::Char('w') if !ctrl && self.git_changes.panel == Panel::Files => {
                self.git_changes.skip_hooks = true;
                self.start_commit_input(false);
            }
            KeyCode::Char('u') if !ctrl && self.git_changes.panel == Panel::Files => {
                self.unstage_selected()
            }
            // lazygit's `x` is `confirmDiscard`: it discards the selection
            // straight away, behind the confirmation dialog.
            KeyCode::Char('x') if !ctrl && self.git_changes.panel == Panel::Files => {
                self.discard_selected(false)
            }
            KeyCode::Char('d') if !ctrl => match self.git_changes.panel {
                // `d` opens the discard menu, which offers the two choices by
                // their lazygit keys: `x` everything, `u` only the worktree half.
                Panel::Files => self.open_git_changes_menu(
                    "discard changes".into(),
                    vec![
                        (
                            'x',
                            "discard every selected change".into(),
                            GitChangesMenuAction::DiscardSelection {
                                unstaged_only: false,
                            },
                        ),
                        (
                            'u',
                            "discard only the unstaged half".into(),
                            GitChangesMenuAction::DiscardSelection {
                                unstaged_only: true,
                            },
                        ),
                    ],
                ),
                Panel::Branches => self.delete_selected_branch(),
                Panel::Worktrees => self.delete_selected_worktree(),
                Panel::Stash => self.drop_selected_stash(),
                Panel::Tags => self.delete_selected_tag(),
                Panel::Commits => self.drop_selected_commit(),
                _ => {}
            },
            KeyCode::Char('c') if !ctrl => match self.git_changes.panel {
                Panel::Files => self.start_commit_input(false),
                // lazygit checks a branch out by name with `c`; the commit
                // list uses `c` for the fixup-message menu.
                Panel::Branches => self.start_dialog(GitChangesInputKind::CheckoutByName),
                Panel::Commits => self.fixup_message_choice(),
                // lazygit copies a ref name with `c`; the commit copy sits on
                // `C` there, and `c` on a commit is only a mid-rebase key.
                Panel::RemoteBranches | Panel::Tags => self.copy_selected_name(),
                _ => {}
            },
            // lazygit's pair: `C` copies the commit, `V` pastes it.
            KeyCode::Char('C')
                if !ctrl
                    && matches!(
                        self.git_changes.panel,
                        Panel::Files | Panel::Commits | Panel::Reflog
                    ) =>
            {
                if self.git_changes.panel == Panel::Files {
                    // `C` is commit-with-editor in the working tree; the dialog
                    // stands in for the editor here.
                    self.start_commit_input(false);
                } else {
                    self.copy_selected_commit();
                }
            }
            KeyCode::Char('V') if !ctrl => match self.git_changes.panel {
                Panel::Commits | Panel::Reflog => self.paste_cherry_pick(),
                // Nowhere else is there a pick to paste: abort a conflicted one.
                _ => self.git_changes_remote_op(&["cherry-pick", "--abort"]),
            },
            // `v` stays lazygit's range select in the working tree.
            KeyCode::Char('v') if !ctrl && self.git_changes.panel == Panel::Files => {
                self.toggle_range_select()
            }
            KeyCode::Char('n') if !ctrl && self.git_changes.panel == Panel::Branches => {
                self.start_branch_input()
            }
            // Worktrees: `n` adds one, `d` removes it.
            KeyCode::Char('n') if !ctrl && self.git_changes.panel == Panel::Worktrees => {
                self.start_worktree_input()
            }
            // `N` starts a second session in that checkout; `Space`/`Enter`
            // move this one, which is not what a parallel task wants.
            KeyCode::Char('N') if !ctrl && self.git_changes.panel == Panel::Worktrees => {
                self.worktree_in_new_session(tx)
            }
            // `M` merges the branch under the cursor into the checked-out one.
            KeyCode::Char('M') if !ctrl && self.git_changes.panel == Panel::Branches => {
                self.merge_selected_branch()
            }
            // lazygit's `M` in the working tree settles a conflicted file.
            KeyCode::Char('M') if !ctrl && self.git_changes.panel == Panel::Files => {
                self.conflict_menu()
            }
            KeyCode::Char('R') if !ctrl && self.git_changes.panel == Panel::Branches => {
                self.start_rename_branch()
            }
            // `T` tags the branch or commit under the cursor, the way lazygit
            // hangs a tag off the row instead of asking for a target first.
            KeyCode::Char('T')
                if !ctrl
                    && matches!(
                        self.git_changes.panel,
                        Panel::Branches | Panel::Commits | Panel::Reflog
                    ) =>
            {
                self.start_tag_input()
            }
            // `t` on a commit undoes it with a new commit instead of rewriting
            // history, so nothing already pushed has to be forced.
            KeyCode::Char('t') if !ctrl && self.git_changes.panel == Panel::Commits => {
                self.revert_selected_commit()
            }
            // lazygit's commit-history writes: `s`/`f` fold a commit into the
            // one below it, `d` drops it, `p` cherry-picks it, `A` amends.
            // `r`/`R` rewrite its message, `g` resets to it, `e` stops on it.
            KeyCode::Char('r') if !ctrl && self.git_changes.panel == Panel::Commits => {
                self.reword_selected_commit(false)
            }
            KeyCode::Char('R') if !ctrl && self.git_changes.panel == Panel::Commits => {
                self.reword_selected_commit(true)
            }
            KeyCode::Char('g') if !ctrl && self.git_changes.panel == Panel::Commits => {
                self.reset_commit_menu()
            }
            KeyCode::Char('e') if !ctrl && self.git_changes.panel == Panel::Commits => {
                self.edit_selected_commit()
            }
            // `m` on a commit: continue / skip / abort the rebase that `i` or
            // `e` left running, without leaving the window.
            KeyCode::Char('m') if !ctrl && self.git_changes.panel == Panel::Commits => {
                self.rebase_options()
            }
            KeyCode::Char('s') if !ctrl && self.git_changes.panel == Panel::Commits => {
                self.squash_selected_commit(false)
            }
            // `S` folds everything above the row into one commit, `F` parks the
            // staged fix in a fixup commit for it, `N` lifts the row and
            // everything above onto a new branch.
            KeyCode::Char('S') if !ctrl && self.git_changes.panel == Panel::Commits => {
                self.squash_above_selected()
            }
            KeyCode::Char('F') if !ctrl && self.git_changes.panel == Panel::Commits => {
                self.create_fixup_commit()
            }
            KeyCode::Char('N') if !ctrl && self.git_changes.panel == Panel::Branches => {
                self.move_commits_to_new_branch()
            }
            KeyCode::Char('f') if !ctrl && self.git_changes.panel == Panel::Commits => {
                self.squash_selected_commit(true)
            }
            KeyCode::Char('p') if !ctrl && self.git_changes.panel == Panel::Commits => {
                self.pick_selected_commit()
            }
            KeyCode::Char('A') if !ctrl && self.git_changes.panel == Panel::Commits => {
                self.amend_selected_commit()
            }
            // `-`/`=` collapse and expand the working tree, lazygit's pair for
            // long change lists; on a branch `-` goes back to the previous one.
            KeyCode::Char('-') if !ctrl && self.git_changes.panel == Panel::Files => {
                self.collapse_all_folds()
            }
            KeyCode::Char('=') if !ctrl && self.git_changes.panel == Panel::Files => {
                self.expand_all_folds()
            }
            KeyCode::Char('-') if !ctrl && self.git_changes.panel == Panel::Branches => {
                self.checkout_previous_branch()
            }
            KeyCode::Char('D') if !ctrl && self.git_changes.panel == Panel::Files => {
                self.reset_menu()
            }
            // lazygit's `` ` ``: one flat list of paths instead of a tree.
            KeyCode::Char('`') if !ctrl && self.git_changes.panel == Panel::Files => {
                self.git_changes.flat_list = !self.git_changes.flat_list;
                self.rebuild_git_changes_rows();
                self.status = if self.git_changes.flat_list {
                    "flat list · ` goes back to the tree".into()
                } else {
                    "tree · ` lists the paths flat".into()
                };
            }
            // lazygit's stash options sit on `S` in the working tree.
            KeyCode::Char('S') if !ctrl && self.git_changes.panel == Panel::Files => {
                self.stash_menu()
            }
            // `p` prunes forgotten worktree entries; everywhere else it pulls
            // (and on a commit it picks).
            KeyCode::Char('p') if !ctrl && self.git_changes.panel == Panel::Worktrees => {
                self.prune_worktrees()
            }
            // `p` pulls outside the commit list; there it picks a commit.
            KeyCode::Char('p') if !ctrl && self.git_changes.panel != Panel::Commits => {
                self.git_changes_remote_op(&["pull", "--ff-only"])
            }
            // `y` copies the path (lazygit's copy-file-info) and `f` fetches,
            // the two working-tree keys the window was still missing.
            KeyCode::Char('y') if !ctrl && self.git_changes.panel == Panel::Files => {
                self.copy_selected_path()
            }
            // `y` on a worktree copies its path: the checkout is what the key
            // is asked for there, not a file inside it.
            KeyCode::Char('y') if !ctrl && self.git_changes.panel == Panel::Worktrees => {
                match row_of(&self.git_changes, Panel::Worktrees) {
                    Some(row) => {
                        crate::tui::copy_to_clipboard(&row.key);
                        self.status = format!("copied {}", row.key);
                    }
                    None => self.status = "pick a worktree to copy".into(),
                }
            }
            // `e` hands the file to `$EDITOR`, lazygit's edit key.
            KeyCode::Char('e') if !ctrl && self.git_changes.panel == Panel::Files => {
                self.edit_selected_path()
            }
            KeyCode::Char('f') if !ctrl && self.git_changes.panel == Panel::Files => {
                self.git_changes_remote_op(&["fetch", "--all", "--prune"])
            }
            // lazygit refreshes on `R`, except in the panels where it has an
            // action of its own (rename a branch, reword a commit).
            KeyCode::Char('R') if !ctrl && self.git_changes.panel != Panel::Branches => {
                self.git_changes_scanned_at = None;
                self.status = "refreshing…".into();
            }
            KeyCode::Char('r') if !ctrl && self.git_changes.panel == Panel::Files => {
                self.git_changes_scanned_at = None;
                self.status = "refreshing…".into();
            }
            KeyCode::Char('r') if !ctrl && self.git_changes.panel == Panel::Branches => {
                self.rebase_onto_selected_branch()
            }
            // `f` fast-forwards a branch to its upstream, so the fetch moves to
            // `F` there; everywhere else `F` stays the fetch key.
            KeyCode::Char('f') if !ctrl && self.git_changes.panel == Panel::Branches => {
                self.fast_forward_selected_branch()
            }
            KeyCode::Char('u') if !ctrl && self.git_changes.panel == Panel::Branches => {
                self.upstream_menu()
            }
            KeyCode::Char('F') if !ctrl && self.git_changes.panel == Panel::Branches => {
                self.force_checkout_selected_branch()
            }
            KeyCode::Char('F') if !ctrl => {
                self.git_changes_remote_op(&["fetch", "--all", "--prune"])
            }
            // `P` pushes the tag under the cursor; outside the tag list it
            // pushes the checked-out branch.
            KeyCode::Char('P') if !ctrl && self.git_changes.panel == Panel::Tags => {
                self.push_selected_tag()
            }
            KeyCode::Char('P') if !ctrl => self.push_current_branch(),
            // lazygit pops a stash with `g`.
            KeyCode::Char('g') if !ctrl && self.git_changes.panel == Panel::Stash => {
                if let Some(row) = self
                    .git_changes
                    .stash_rows
                    .get(self.git_changes.flat[Panel::Stash.index()].selected)
                {
                    let reference = row.reference.clone();
                    self.git_changes_remote_op(&["stash", "pop", &reference]);
                }
            }
            // lazygit's undo pair: `z` steps HEAD back to where the last write
            // found it, `Ctrl-z` replays that write.
            // lazygit's `+`: the window gives half the body back to the panes.
            KeyCode::Char('+') if !ctrl => {
                self.git_changes.half = !self.git_changes.half;
                self.status = if self.git_changes.half {
                    "half screen · + goes back to the whole frame".into()
                } else {
                    "whole frame · + splits it with the panes".into()
                };
            }
            KeyCode::Char('z') if ctrl => self.redo_git_change(),
            KeyCode::Char('z') if !ctrl => self.undo_git_change(),
            _ => {}
        }
    }

    /// Return true when the mouse event landed in the window and was handled.
    pub(in crate::tui::app) fn git_changes_mouse(&mut self, mouse: MouseEvent) -> bool {
        let area = self.git_changes.area;
        if area.width == 0 || area.height == 0 {
            return false;
        }
        let inside = mouse.column >= area.x
            && mouse.column < area.x + area.width
            && mouse.row >= area.y
            && mouse.row < area.y + area.height;
        if !inside {
            return false;
        }
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                // A band tab is hit before the row beneath it: the tab row is
                // not a row of the panel, and clicking `2 branches` switches the
                // band the way `Tab` and the `2` key do.
                let tab = self
                    .git_changes
                    .tabs
                    .iter()
                    .find(|tab| {
                        mouse.column >= tab.rect.x
                            && mouse.column < tab.rect.x + tab.rect.width
                            && mouse.row == tab.rect.y
                    })
                    .copied();
                let hit = self
                    .git_changes
                    .rows
                    .iter()
                    .find(|hit| {
                        mouse.column >= hit.rect.x
                            && mouse.column < hit.rect.x + hit.rect.width
                            && mouse.row == hit.rect.y
                    })
                    .copied();
                self.focus_git_changes();
                if let Some(tab) = tab {
                    self.select_panel(tab.panel);
                    return true;
                }
                if let Some(hit) = hit {
                    self.git_changes.panel = hit.panel;
                    self.git_changes.band[hit.panel.section().index()] = hit.panel;
                    if hit.panel == Panel::Files {
                        self.git_changes.selected = hit.index;
                        // A click moves the cursor just like `j`/`k`, so the
                        // diff follows on the same debounce instead of being
                        // thrown away and rebuilt inside the click handler.
                        self.git_changes.preview_due = None;
                        // A click on a header or a directory folds it, matching
                        // what `Tab` does on the same row.
                        let foldable = matches!(
                            self.git_changes.entries.get(hit.index),
                            Some(ChangeRow::Dir { .. })
                        );
                        if foldable {
                            self.toggle_git_changes_fold();
                        }
                    } else {
                        self.git_changes.cursor_mut(hit.panel).selected = hit.index;
                        self.git_changes.preview_due = None;
                    }
                }
                true
            }
            MouseEventKind::ScrollUp => {
                self.move_panel(-1);
                true
            }
            MouseEventKind::ScrollDown => {
                self.move_panel(1);
                true
            }
            // Drags and releases stay with the pane handling so a selection can
            // cross the panel.
            _ => false,
        }
    }

    pub(in crate::tui::app) fn draw_git_changes(&mut self, frame: &mut Frame, area: Rect) {
        let theme = self.theme;
        self.git_changes.area = area;
        self.git_changes.rows.clear();
        self.git_changes.tabs.clear();
        if area.width == 0 || area.height == 0 {
            return;
        }
        let focused = self.focus == Focus::GitChanges;
        // The focused window borrows the panes' dashed focus ring: a weight and
        // rhythm change reads at a glance, where two border tones often do not.
        let (border, border_set) = if focused {
            (composer_focus(theme), Some(glyphs::focus_border_set()))
        } else {
            (composer_inactive_border(theme), None)
        };
        // The title carries only what the bands cannot say themselves: a
        // truncation mark and the live filter. The line counts used to sit here
        // too, but the file rows already carry their own +/- and the corner is
        // quieter without the grand total.
        let truncated = if self.git_changes.truncated {
            " ·"
        } else {
            ""
        };
        // A committed filter outlives the `/` editor, so the title keeps saying
        // it is on; otherwise a narrowed tree looks like the whole repository.
        let filter = if self.git_changes.query.is_empty() {
            String::new()
        } else {
            format!(" /{}", self.git_changes.query)
        };
        let mut block = Block::default()
            .borders(Borders::ALL)
            .border_set(glyphs::border_set())
            .border_style(Style::default().fg(border))
            .title(Span::styled(
                format!("{truncated}{filter} "),
                Style::default().fg(if focused {
                    composer_focus(theme)
                } else {
                    composer_muted(theme)
                }),
            ));
        if let Some(border_set) = border_set {
            block = block.border_set(border_set);
        }
        let background = git_changes_background(theme);
        if background != Color::Reset {
            block = block.style(Style::default().bg(background));
        }
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if inner.width == 0 || inner.height == 0 {
            return;
        }

        let width = inner.width as usize;
        let mut lines: Vec<Line> = Vec::with_capacity(inner.height as usize);
        // Every interaction is a dialog over the window (see
        // `draw_git_changes_confirm_popup`, `draw_git_changes_filter_popup` and
        // `draw_git_changes_input_popup`), so the bands keep their full height
        // no matter what is being answered or typed.
        let available = inner.height as usize;
        // Each band draws its own box, borders included, so the heights are the
        // boxes' full heights and the bands simply stack.
        let stash_focused =
            self.focus == Focus::GitChanges && self.git_changes.panel == Panel::Stash;
        let heights = band_heights(available, stash_focused);
        self.git_changes.section_areas = [Rect::new(0, 0, 0, 0); 5];
        let mut y = inner.y;
        for section in Section::ALL {
            let height = heights[section.index()];
            if height < 2 {
                continue;
            }
            let band = Rect::new(inner.x, y, inner.width, height as u16);
            self.git_changes.section_areas[section.index()] = band;
            self.draw_band(&mut lines, section, band, width, theme);
            y += height as u16;
        }
        frame.render_widget(
            Paragraph::new(lines),
            Rect::new(inner.x, inner.y, inner.width, available as u16),
        );
    }

    /// One row of a band's panel, cursor row already highlighted. Only the rows
    /// a band can actually show are built: a repository with thousands of
    /// changed files no longer costs a styled `Line` per file per frame.
    pub(in crate::tui::app) fn panel_row_line(
        &self,
        panel: Panel,
        index: usize,
        range: Option<(usize, usize)>,
        selected: usize,
        width: usize,
        theme: Theme,
    ) -> Line<'static> {
        let mut line = match panel {
            Panel::Files => match &self.git_changes.entries[index] {
                ChangeRow::Dir {
                    path,
                    depth,
                    files,
                    added,
                    removed,
                    staged,
                } => {
                    let folded = self.git_changes.folded.contains(path);
                    let stats = DirStats {
                        files: *files,
                        added: *added,
                        removed: *removed,
                    };
                    dir_line(path, *depth, folded, *staged, stats, width, theme)
                }
                ChangeRow::File {
                    index,
                    depth,
                    staged,
                    ..
                } => file_line(
                    &self.git_changes.changes[*index],
                    *depth,
                    *staged,
                    self.git_changes.flat_list,
                    width,
                    theme,
                ),
            },
            Panel::Branches => {
                let row = &self.git_changes.branch_rows[index];
                branch_line(row, width, theme)
            }
            Panel::Commits => {
                let row = &self.git_changes.commit_rows[index];
                let yanked = self
                    .git_changes
                    .cherry_pick
                    .as_ref()
                    .is_some_and(|picked| picked.hash == row.hash);
                commit_line(row, yanked, width, theme)
            }
            Panel::Stash => {
                let row = &self.git_changes.stash_rows[index];
                stash_line(row, width, theme)
            }
            _ => line_row_line(&self.git_changes.rows_of(panel)[index], width, theme),
        };
        if index == selected {
            tint_line(&mut line, theme, self.focus == Focus::GitChanges);
        } else if panel == Panel::Files
            && range.is_some_and(|(first, last)| index >= first && index <= last)
        {
            // The rest of a `v` range gets a lighter wash than the cursor row,
            // so the cursor stays findable inside its own selection.
            range_line(&mut line, theme);
        }
        line
    }

    /// One band: a box with the tab row set into its top border, then as many of
    /// the panel's rows as fit.
    ///
    /// Neighbouring bands share an edge: the row a band stops at is the one the
    /// next band's top border is drawn on, so the column reads as a stack of
    /// boxes instead of a list separated by loose rules.
    pub(in crate::tui::app) fn draw_band(
        &mut self,
        lines: &mut Vec<Line<'static>>,
        section: Section,
        band: Rect,
        width: usize,
        theme: Theme,
    ) {
        let panel = self.git_changes.shown(section);
        let focused =
            self.focus == Focus::GitChanges && self.git_changes.panel.section() == section;
        // The focused band's box takes the accent ring, so which band owns the
        // keys is visible from its edge as well as from the cursor row.
        let edge = Style::default().fg(if focused {
            composer_focus(theme)
        } else {
            composer_inactive_border(theme)
        });
        // The box spends a column on each side; the tabs and the rows live
        // inside it.
        let inner_width = width.saturating_sub(2);
        let (header, tabs) = band_header(section, panel, focused, inner_width, theme);
        for (column, label_width, panel) in tabs {
            self.git_changes.tabs.push(GitChangesTab {
                // The top border is the band's first line, and the corner takes
                // one column before the labels start.
                rect: Rect::new(band.x + 1 + column, band.y, label_width, 1),
                panel,
            });
        }
        let mut top = vec![Span::styled(glyphs::pick("┌", "+"), edge)];
        top.extend(header.spans);
        top.push(Span::styled(glyphs::pick("┐", "+"), edge));
        lines.push(Line::from(top));

        // The box spends its first and last row on the border, so the content
        // window is what is left between them.
        let height = band.height.saturating_sub(2) as usize;
        let mut rows: Vec<Line<'static>> = Vec::with_capacity(height);
        let total = self.git_changes.len(panel);
        if total == 0 {
            let text = if self.git_changes.loading {
                "reading git…"
            } else {
                empty_panel_text(panel)
            };
            rows.push(Line::from(Span::styled(
                text,
                Style::default().fg(composer_muted(theme)),
            )));
        } else {
            let selected = if panel == Panel::Files {
                self.git_changes.selected
            } else {
                self.git_changes.cursor(panel).selected
            };
            // Resolved once per band instead of once per row: `range_bounds`
            // walks the whole entry list to find the anchor.
            let range = (panel == Panel::Files)
                .then(|| self.range_bounds())
                .flatten();
            // Keep the cursor inside the window before drawing, so a jump to the
            // last row scrolls instead of disappearing. The window bounds are
            // settled here and the panel is borrowed immutably from then on.
            let (first, end) = {
                let scroll = if panel == Panel::Files {
                    &mut self.git_changes.scroll
                } else {
                    &mut self.git_changes.cursor_mut(panel).scroll
                };
                if selected < *scroll {
                    *scroll = selected;
                }
                if selected >= *scroll + height {
                    *scroll = selected + 1 - height;
                }
                // A rescan can shorten the list under the window.
                let first = (*scroll).min(total.saturating_sub(1));
                (first, (first + height).min(total))
            };
            for (offset, index) in (first..end).enumerate() {
                rows.push(self.panel_row_line(panel, index, range, selected, inner_width, theme));
                self.git_changes.rows.push(GitChangesHit {
                    rect: Rect::new(
                        band.x + 1,
                        band.y + 1 + offset as u16,
                        inner_width as u16,
                        1,
                    ),
                    panel,
                    index,
                });
            }
        }
        // Every inner row is framed by the box's own verticals, so a short panel
        // still draws a closed box instead of an open one.
        let drawn = rows.len();
        for line in rows {
            let mut spans = vec![Span::styled(glyphs::current().vrule, edge)];
            spans.extend(truncate_line(line, inner_width).spans);
            let used: usize = spans
                .iter()
                .map(|span| glyphs::width(span.content.as_ref()))
                .sum();
            if used < width - 1 {
                spans.push(Span::raw(" ".repeat(width - 1 - used)));
            }
            spans.push(Span::styled(glyphs::current().vrule, edge));
            lines.push(Line::from(spans));
        }
        // Pad to the band's full height: the next band's border must land on a
        // fixed row whatever this panel holds.
        for _ in drawn..height {
            let mut spans = vec![Span::styled(glyphs::current().vrule, edge)];
            spans.push(Span::raw(" ".repeat(inner_width)));
            spans.push(Span::styled(glyphs::current().vrule, edge));
            lines.push(Line::from(spans));
        }
        if band.height >= 2 {
            lines.push(Line::from(vec![
                Span::styled(glyphs::pick("└", "+"), edge),
                Span::styled(glyphs::repeat_to(glyphs::current().rule, inner_width), edge),
                Span::styled(glyphs::pick("┘", "+"), edge),
            ]));
        }
    }
}
