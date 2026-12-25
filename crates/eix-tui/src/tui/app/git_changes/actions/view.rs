use super::*;

impl App {
    /// Apply `[git_changes]` from config: which edge the panel docks to and how
    /// many columns it takes, if the config pins them.
    pub(crate) fn set_git_changes_layout(
        &mut self,
        position: GitChangesPosition,
        width: Option<u16>,
        percent: Option<u16>,
    ) {
        self.git_changes.position = position;
        self.git_changes.width = width.map(|width| {
            width.clamp(
                eix_core::GitChangesConfig::MIN_WIDTH,
                eix_core::GitChangesConfig::MAX_WIDTH,
            )
        });
        self.git_changes.percent = percent.map(|percent| {
            percent.clamp(
                eix_core::GitChangesConfig::MIN_PERCENT,
                eix_core::GitChangesConfig::MAX_PERCENT,
            )
        });
    }

    /// Columns the docked window takes from a body `area.width` wide: the
    /// configured width, else `percent` of the frame, else
    /// `DEFAULT_WIDTH_PERCENT`. The share is what makes the window feel like a
    /// sidebar instead of a second pane, and it keeps that ratio on very wide
    /// terminals instead of stopping at the fixed-width ceiling.
    pub(in crate::tui::app) fn git_changes_width(&self, area: Rect) -> u16 {
        match self.git_changes.width {
            Some(width) => width.min(area.width),
            None => {
                let percent = self
                    .git_changes
                    .percent
                    .unwrap_or(eix_core::GitChangesConfig::DEFAULT_WIDTH_PERCENT);
                let share = u32::from(area.width) * u32::from(percent) / 100;
                (share as u16)
                    .max(eix_core::GitChangesConfig::MIN_WIDTH)
                    .min(area.width)
            }
        }
    }

    pub(crate) fn set_git_changes_enabled(&mut self, enabled: bool) {
        if self.git_changes.enabled == enabled {
            return;
        }
        self.git_changes.enabled = enabled;
        if enabled {
            self.git_changes_scanned_at = None;
            // A window always opens on its first tabs; where the bands were left
            // is where the last command happened, not a setting.
            self.git_changes.reset_tabs();
        } else {
            // Closing is deliberate, so prompts left open go with the panel: the
            // next window starts clean instead of resuming a half-typed name.
            // A terminal that is merely too narrow keeps them (see
            // `clear_git_changes_geometry`), so nothing typed is lost by resizing.
            self.git_changes.input = None;
            self.git_changes.confirm = None;
            self.git_changes.menu = None;
            self.git_changes.pending_target = None;
            self.git_changes.reword_target = None;
            self.git_changes.query.clear();
            self.git_changes.range_anchor = None;
            self.git_changes.rename_base = None;
            self.git_changes.tag_target = None;
            self.git_changes.queued_ops.clear();
            self.git_changes.force_push_retry = None;
            self.git_changes.stage_view = None;
            self.git_changes.commit_view = None;
            self.clear_git_changes_geometry();
        }
    }

    pub(in crate::tui::app) fn toggle_git_changes(&mut self) {
        // One toggle owns both directions: the prompt binding opens the window,
        // and `handle_git_changes_key` routes the same chord back here to close
        // it. `Esc`/`i`/`q` stay as the vim-style way out.
        if self.git_changes.enabled
            && (self.git_changes.fullscreen || self.focus == Focus::GitChanges)
        {
            // Closing hands the frame back to the panes; the binding opens it
            // again once the prompt has the keys.
            self.git_changes.fullscreen = false;
            self.set_git_changes_enabled(false);
            self.return_from_git_changes();
            self.status = "git window closed".into();
            return;
        }
        self.set_git_changes_enabled(true);
        // This is a git window, not a strip: the three bands take the
        // whole frame and the prompt box stays out of the way.
        self.git_changes.fullscreen = true;
        // Opening a docked window as a full-frame one is still an open, so the
        // bands start over from their first tabs either way.
        self.git_changes.reset_tabs();
        // Opening from normal mode must close back into normal mode, or the
        // next keystroke would land in the draft as text.
        self.git_changes.return_normal = self.input.mode() == Mode::Normal;
        self.focus_git_changes();
        self.status = "git changes · j/k move · Esc closes · Tab folds · h/l bands".into();
    }

    /// Leave the full-frame git window (Esc/i/q). A docked panel
    /// keeps its columns; only the window gives the whole frame back.
    pub(in crate::tui::app) fn close_git_window(&mut self) {
        if self.git_changes.fullscreen {
            self.git_changes.fullscreen = false;
            self.set_git_changes_enabled(false);
        }
        self.return_from_git_changes();
    }

    /// Hand the keyboard back to the prompt, restoring the mode it was in when
    /// the window opened so a leader chord from normal mode does not drop the
    /// user into insert mode.
    pub(in crate::tui::app) fn return_from_git_changes(&mut self) {
        let back_to_normal = std::mem::take(&mut self.git_changes.return_normal);
        self.focus_input();
        if back_to_normal {
            self.input.enter_normal();
        }
    }

    /// The window only takes columns it can spare: the panes keep a readable
    /// width on narrow terminals.
    pub(in crate::tui::app) fn git_changes_visible(&self, area: Rect) -> bool {
        self.git_changes.enabled
            && (self.git_changes.half || area.height >= 3)
            // The full-frame window is asked for explicitly, so it does not have
            // to leave the panes a readable width.
            && (self.git_changes.fullscreen
                || area.width >= self.git_changes_width(area) + GIT_CHANGES_MIN_PANE_WIDTH)
    }

    /// True while the panel owns the keyboard: the panes then show the change
    /// under its cursor instead of the sessions. Losing focus (`Esc`, `i` or
    /// `q`) brings the sessions back, so nothing has to be unwound.
    pub(in crate::tui::app) fn git_changes_preview_active(&self) -> bool {
        self.git_changes.enabled && self.focus == Focus::GitChanges
    }

    /// True while a git write is in flight. Exposed so callers (and tests) can
    /// tell "the command was issued" from "it finished" without reaching into
    /// the private op channel.
    #[cfg(test)]
    pub(in crate::tui::app) fn git_changes_busy(&self) -> bool {
        self.git_changes.op.is_some()
    }

    /// Rebuild the pane preview when the cursor moved to another row, or the
    /// panel re-rooted to another checkout. Caching matters: building a file's
    /// diff shells out to `git`, which must not happen on every frame.
    pub(in crate::tui::app) fn refresh_git_changes_preview(&mut self) {
        let (key, cwd) = self.git_changes_preview_key();
        let panel = self.git_changes.panel;
        if !self.git_changes.preview_stale
            && self
                .git_changes
                .preview
                .as_ref()
                .is_some_and(|preview| preview.key == key && preview.cwd == cwd)
        {
            return;
        }
        let view = match (cwd.as_deref(), panel) {
            (Some(cwd), Panel::Files) => {
                let row = self
                    .git_changes
                    .entries
                    .get(self.git_changes.selected)
                    .cloned();
                match change_preview(Some(cwd), row.as_ref(), &self.git_changes.changes) {
                    Some((title, text, hint)) => TextView::new(title, &text).with_diff(hint),
                    // A stage header owns no diff of its own; say so instead of
                    // leaving the panes blank.
                    None => TextView::new(
                        "git changes",
                        "j/k to a file or a directory to preview its diff",
                    ),
                }
            }
            (Some(cwd), Panel::Branches) => {
                match self
                    .git_changes
                    .branch_rows
                    .get(self.git_changes.cursor(Panel::Branches).selected)
                {
                    Some(row) => {
                        let (title, text, hint) = branch_preview(cwd, row);
                        TextView::new(title, &text).with_diff(hint)
                    }
                    None => TextView::new("branches", "no local branches"),
                }
            }
            (Some(cwd), Panel::Commits) => {
                match self
                    .git_changes
                    .commit_rows
                    .get(self.git_changes.cursor(Panel::Commits).selected)
                {
                    Some(row) => {
                        let (title, text, hint) = commit_preview(cwd, row);
                        TextView::new(title, &text).with_diff(hint)
                    }
                    None => TextView::new("commits", "no commits yet"),
                }
            }
            (Some(cwd), Panel::Stash) => {
                match self
                    .git_changes
                    .stash_rows
                    .get(self.git_changes.cursor(Panel::Stash).selected)
                {
                    Some(row) => {
                        let (title, text, hint) = stash_preview(cwd, row);
                        TextView::new(title, &text).with_diff(hint)
                    }
                    None => TextView::new("stash", "nothing stashed"),
                }
            }
            (Some(cwd), _) => match row_of(&self.git_changes, panel) {
                Some(row) => {
                    let (title, text, hint) = row_preview(cwd, panel, row);
                    TextView::new(title, &text).with_diff(hint)
                }
                None => TextView::new(panel.label(), empty_panel_text(panel)),
            },
            _ => TextView::new(panel.label(), "j/k to preview an entry"),
        };
        self.git_changes.preview = Some(GitChangesPreview {
            key,
            cwd,
            view,
            split: None,
        });
        self.git_changes.preview_stale = false;
    }

    /// What the panes are about to preview: the row under the cursor and the
    /// checkout it was read from. Compared against the cached preview so a
    /// cursor that did not move costs nothing.
    pub(in crate::tui::app) fn git_changes_preview_key(
        &self,
    ) -> (Option<PreviewKey>, Option<std::path::PathBuf>) {
        let cwd = self.git_changes.cwd.clone();
        let panel = self.git_changes.panel;
        let key = match panel {
            Panel::Files => self
                .git_changes
                .entries
                .get(self.git_changes.selected)
                .and_then(|row| row_key(row, &self.git_changes.changes))
                .map(PreviewKey::Files),
            Panel::Branches => self
                .git_changes
                .branch_rows
                .get(self.git_changes.cursor(Panel::Branches).selected)
                .map(|row| PreviewKey::Branch(row.name.clone())),
            Panel::Commits => self
                .git_changes
                .commit_rows
                .get(self.git_changes.cursor(Panel::Commits).selected)
                .map(|row| PreviewKey::Commit(row.hash.clone())),
            Panel::Stash => self
                .git_changes
                .stash_rows
                .get(self.git_changes.cursor(Panel::Stash).selected)
                .map(|row| PreviewKey::Stash(row.reference.clone())),
            _ => row_of(&self.git_changes, panel)
                .map(|row| PreviewKey::Generic(panel, row.key.clone())),
        };
        (key, cwd)
    }

    /// Build the preview once the cursor settles. A held `j`/`k` moves the
    /// cursor faster than `git diff` answers, so each move only starts the
    /// timer; the diff is built after `PREVIEW_DEBOUNCE` of quiet, and the
    /// previous diff stays on screen meanwhile instead of flashing empty.
    pub(in crate::tui::app) fn poll_git_changes_preview(&mut self) {
        let (key, cwd) = self.git_changes_preview_key();
        if !self.git_changes.preview_stale
            && self
                .git_changes
                .preview
                .as_ref()
                .is_some_and(|preview| preview.key == key && preview.cwd == cwd)
        {
            self.git_changes.preview_due = None;
            return;
        }
        // Opening the window has nothing to show yet, so the first diff is
        // built at once; waiting would leave the panes blank for a frame. A
        // stale diff is rebuilt at once too: it is already the wrong text.
        if self.git_changes.preview.is_none() || self.git_changes.preview_stale {
            self.git_changes.preview_due = None;
            self.refresh_git_changes_preview();
            return;
        }
        let due = *self
            .git_changes
            .preview_due
            .get_or_insert_with(Instant::now);
        if due.elapsed() < PREVIEW_DEBOUNCE {
            return;
        }
        self.git_changes.preview_due = None;
        self.refresh_git_changes_preview();
    }

    /// The branch/worktree/commit prompt, centred over the panel. Rendering it
    /// as a dialog keeps the three bands still while a name is typed, which an
    /// inline row at the bottom of the panel could not do.
    pub(in crate::tui::app) fn draw_git_changes_input_popup(
        &mut self,
        frame: &mut Frame,
        area: Rect,
    ) {
        let Some(input) = self.git_changes.input.as_ref() else {
            return;
        };
        let theme = self.theme;
        let (title, hint) = match input.kind {
            GitChangesInputKind::Commit => ("commit", "Enter commits the index · Esc cancels"),
            GitChangesInputKind::Amend => ("amend", "Enter rewrites the last commit · Esc cancels"),
            GitChangesInputKind::NewBranch => (
                "new branch",
                "Enter creates and checks it out · Esc cancels",
            ),
            GitChangesInputKind::RenameBranch => (
                "rename branch",
                "Enter renames it · Ctrl-u clears the line · Esc cancels",
            ),
            GitChangesInputKind::NewWorktree => {
                ("new worktree", "Enter adds the worktree · Esc cancels")
            }
            GitChangesInputKind::Stash => ("stash", "Enter stashes · Esc cancels"),
            GitChangesInputKind::NewTag => ("new tag", "Enter creates the tag · Esc cancels"),
            GitChangesInputKind::Reword => ("reword", "Enter rewrites the message · Esc cancels"),
            GitChangesInputKind::CheckoutByName => (
                "checkout by name",
                "Enter switches · a missing branch is offered for creation",
            ),
            GitChangesInputKind::SetUpstream => ("set upstream", "Enter sets it · Esc cancels"),
            GitChangesInputKind::PushTag => ("push tag", "Enter pushes · Esc cancels"),
            GitChangesInputKind::MoveToNewBranch => (
                "move to a new branch",
                "Enter creates it and rewinds this one · Esc cancels",
            ),
        };
        let width = area.width.saturating_sub(8).clamp(24, 72).min(area.width);
        if width < 8 || area.height < 3 {
            return;
        }
        // A commit message gets a subject, a blank line and a description.
        let height = if input.body.is_some() { 6 } else { 3 };
        let rect = centered(area, width, height);
        let block = Block::default()
            .borders(Borders::ALL)
            .border_set(glyphs::border_set())
            .border_style(Style::default().fg(composer_focus(theme)))
            .style(Style::default().bg(dialog_background(theme)))
            .title(Span::styled(
                format!(" {title} "),
                Style::default().fg(composer_accent(theme)),
            ))
            .title_bottom(Span::styled(
                format!(" {hint} "),
                Style::default().fg(composer_muted(theme)),
            ));
        let inner = block.inner(rect);
        clear_overlay(frame, rect);
        frame.render_widget(block, rect);
        if inner.width == 0 || inner.height == 0 {
            return;
        }
        // A dialog is already a dialog: the text stands on its own, with no
        // prompt glyph in front of it.
        let subject = input.input.text.clone();
        let body = input
            .body
            .as_ref()
            .map(|line| line.text.clone())
            .unwrap_or_default();
        let style = Style::default().fg(composer_text(theme));
        frame.render_widget(
            Paragraph::new(truncate(&subject, inner.width as usize)).style(style),
            Rect::new(inner.x, inner.y, inner.width, 1),
        );
        // The description sits a blank line below the subject.
        let body_row = inner.y + 2;
        if inner.height > 2 && !body.is_empty() {
            frame.render_widget(
                Paragraph::new(truncate(&body, inner.width as usize)).style(style),
                Rect::new(inner.x, body_row, inner.width, 1),
            );
        }
        // Only the focused line shows the cursor.
        let on_body = input.focus == InputFocus::Body && inner.height > 2;
        let (text, byte, row) = if on_body {
            let byte = input.body.as_ref().map_or(0, |line| line.cursor_byte());
            (body.as_str(), byte, body_row)
        } else {
            (subject.as_str(), input.input.cursor_byte(), inner.y)
        };
        let cursor = glyphs::width(&text[..byte]) as u16;
        frame.set_cursor_position((inner.x + cursor.min(inner.width.saturating_sub(1)), row));
    }

    /// Draw the cursor's change into the pane area, with the same syntax
    /// highlighting the `Enter` overlay uses.
    /// The `y/n` question a write asks, as a dialog over the window. It used to
    /// be a line at the bottom of the panel, which read as another row of the
    /// list rather than a question waiting for an answer.
    pub(in crate::tui::app) fn draw_git_changes_confirm_popup(
        &mut self,
        frame: &mut Frame,
        area: Rect,
    ) {
        let Some(confirm) = self.git_changes.confirm.as_ref() else {
            return;
        };
        let theme = self.theme;
        let width = area.width.saturating_sub(8).clamp(24, 72).min(area.width);
        if width < 8 || area.height < 3 {
            return;
        }
        let rect = centered(area, width, 3);
        let block = Block::default()
            .borders(Borders::ALL)
            .border_set(glyphs::border_set())
            .border_style(Style::default().fg(git_changes_warn(theme)))
            .style(Style::default().bg(dialog_background(theme)))
            .title(Span::styled(
                " confirm ",
                Style::default().fg(git_changes_warn(theme)),
            ))
            .title_bottom(Span::styled(
                " Enter confirms · Esc cancels ",
                Style::default().fg(composer_muted(theme)),
            ));
        let inner = block.inner(rect);
        clear_overlay(frame, rect);
        frame.render_widget(block, rect);
        if inner.width == 0 || inner.height == 0 {
            return;
        }
        frame.render_widget(
            Paragraph::new(truncate(&confirm.summary, inner.width as usize)).style(
                Style::default()
                    .fg(composer_text(theme))
                    .bg(dialog_background(theme)),
            ),
            Rect::new(inner.x, inner.y, inner.width, 1),
        );
    }

    /// The `/` filter, typed in a dialog so the files tree keeps its height and
    /// the typed text is not mistaken for a path in the list.
    pub(in crate::tui::app) fn draw_git_changes_filter_popup(
        &mut self,
        frame: &mut Frame,
        area: Rect,
    ) {
        if !self.git_changes.filtering {
            return;
        }
        let theme = self.theme;
        let width = area.width.saturating_sub(8).clamp(24, 72).min(area.width);
        if width < 8 || area.height < 3 {
            return;
        }
        let rect = centered(area, width, 3);
        let block = Block::default()
            .borders(Borders::ALL)
            .border_set(glyphs::border_set())
            .border_style(Style::default().fg(composer_focus(theme)))
            .style(Style::default().bg(dialog_background(theme)))
            .title(Span::styled(
                " filter ",
                Style::default().fg(composer_accent(theme)),
            ))
            .title_bottom(Span::styled(
                " Enter keeps it · Esc clears it ",
                Style::default().fg(composer_muted(theme)),
            ));
        let inner = block.inner(rect);
        clear_overlay(frame, rect);
        frame.render_widget(block, rect);
        if inner.width == 0 || inner.height == 0 {
            return;
        }
        // No prompt glyph in front of the text: the dialog title says what is
        // being typed.
        let text = self.git_changes.query.clone();
        frame.render_widget(
            Paragraph::new(truncate(&text, inner.width as usize)).style(
                Style::default()
                    .fg(composer_text(theme))
                    .bg(dialog_background(theme)),
            ),
            Rect::new(inner.x, inner.y, inner.width, 1),
        );
        let cursor = glyphs::width(text.as_str()) as u16;
        frame.set_cursor_position((inner.x + cursor.min(inner.width.saturating_sub(1)), inner.y));
    }

    /// lazygit's action menus, drawn over the window the way its own pop up.
    pub(in crate::tui::app) fn draw_git_changes_menu(&mut self, frame: &mut Frame, area: Rect) {
        let theme = self.theme;
        let width = area.width.saturating_sub(8).clamp(24, 72).min(area.width);
        if width < 8 || area.height < 3 {
            return;
        }
        // The window decides how tall the popup may be. A menu taller than the
        // window scrolls instead of vanishing: the keys already belong to it, so
        // a menu that is off screen would swallow input with nothing to see.
        let room = area.height.saturating_sub(2) as usize;
        let Some(menu) = self.git_changes.menu.as_mut() else {
            return;
        };
        let rows = room.min(menu.items.len()).max(1);
        if menu.selected < menu.offset {
            menu.offset = menu.selected;
        }
        if menu.selected >= menu.offset + rows {
            menu.offset = menu.selected + 1 - rows;
        }
        let offset = menu.offset;
        let height = menu.items.len().min(rows) as u16 + 2;
        let rect = centered(area, width, height);
        let block = Block::default()
            .borders(Borders::ALL)
            .border_set(glyphs::border_set())
            .border_style(Style::default().fg(composer_focus(theme)))
            .style(Style::default().bg(dialog_background(theme)))
            .title(Span::styled(
                format!(" {} ", menu.title),
                Style::default().fg(composer_accent(theme)),
            ))
            .title_bottom(Span::styled(
                " j/k move · the item's key or Enter picks · Esc closes ",
                Style::default().fg(composer_muted(theme)),
            ));
        let inner = block.inner(rect);
        clear_overlay(frame, rect);
        frame.render_widget(block, rect);
        let drawn = inner.height as usize;
        for (row, index) in (offset..).take(drawn).enumerate() {
            let Some(item) = menu.items.get(index) else {
                break;
            };
            // lazygit greys an unavailable entry instead of hiding it: the
            // menu still tells the user the action exists.
            let mut style = if item.disabled.is_some() {
                Style::default().fg(composer_muted(theme))
            } else {
                Style::default().fg(composer_text(theme))
            };
            if index == menu.selected {
                style = style.bg(git_changes_selection(theme, true));
            }
            let text = truncate(
                &format!(" {} {}", item.key, item.label),
                inner.width as usize,
            );
            frame.render_widget(
                Paragraph::new(text).style(style),
                Rect::new(inner.x, inner.y + row as u16, inner.width, 1),
            );
        }
    }

    pub(in crate::tui::app) fn draw_git_changes_preview(&mut self, frame: &mut Frame, area: Rect) {
        // The rebase todo stands in for the diff: it is what the keys act on
        // while it is open.
        if self.git_changes.todo.is_some() {
            self.draw_todo_view(frame, area);
            return;
        }
        // The panes are not drawn in this mode, so their hit boxes would go
        // stale and keep answering clicks.
        self.pane_areas.clear();
        if area.width == 0 || area.height == 0 {
            return;
        }
        let theme = self.theme;
        // The preview stands in for the panes, so it borrows their background
        // rather than the dialog one it would get as an overlay. Under the
        // transparent `inherit` theme there is no page colour: keep the cell
        // background transparent so the terminal background shows through, the
        // same as the panes it replaces.
        let background = git_changes_background(theme);
        let muted = Style::default().fg(composer_muted(theme)).bg(background);
        let title = self
            .git_changes
            .preview
            .as_ref()
            .map(|preview| preview.view.title.clone())
            .unwrap_or_default();
        let block = Block::default()
            .borders(Borders::ALL)
            .border_set(glyphs::border_set())
            .border_style(Style::default().fg(composer_focus(theme)).bg(background))
            .style(Style::default().bg(background))
            .title(Span::styled(format!(" {title} "), muted))
            .title_bottom(Span::styled(
                if self.git_changes.stage_view.is_some() {
                    " Space/s stage · u unstage · h/l hunk · a hunk select · v range · Esc back "
                } else if self.git_changes.commit_view.is_some() {
                    " j/k scroll · PgUp/PgDn page · g/G first/last · Esc back "
                } else {
                    " Enter lines · o opens · Esc back to the session "
                },
                muted,
            ));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if inner.width == 0 || inner.height == 0 {
            return;
        }
        let height = inner.height as usize;
        // The line cursor scrolls the diff under itself; without one the body
        // starts at the top as before.
        let (offset, cursor) = match self.git_changes.stage_view.as_mut() {
            Some(view) => {
                view.scroll = view.scroll.min(view.cursor);
                if view.cursor >= view.scroll + height {
                    view.scroll = view.cursor + 1 - height;
                }
                (view.scroll, Some(view.cursor))
            }
            // The commit reader scrolls the same way, minus the staging rules:
            // its cursor only decides which lines are on screen.
            None => match self.git_changes.commit_view.as_mut() {
                Some(view) => {
                    view.scroll = view.scroll.min(view.cursor);
                    if view.cursor >= view.scroll + height {
                        view.scroll = view.cursor + 1 - height;
                    }
                    (view.scroll, Some(view.cursor))
                }
                None => (0, None),
            },
        };
        // `H`/`L` slide every line left by this many cells, so the part of a
        // long diff line the pane cannot show is still reachable.
        let hscroll = self.git_changes.hscroll;
        let split = self.git_changes.split_diff;
        let mut body: Vec<Line> = {
            let Some(preview) = self.git_changes.preview.as_mut() else {
                return;
            };
            if split {
                // `W`: old on the left, new on the right, so a rewrite reads as
                // one row instead of two distant ones.
                preview
                    .split_rows(inner.width as usize, theme)
                    .iter()
                    .skip(offset)
                    .take(height)
                    .cloned()
                    .map(|line| shift_left(line, hscroll))
                    .collect()
            } else if preview.view.diff.is_some() {
                preview
                    .view
                    .highlighted(theme, background)
                    .iter()
                    .skip(offset)
                    .take(height)
                    .cloned()
                    .map(|line| shift_left(line, hscroll))
                    .collect()
            } else {
                preview
                    .view
                    .lines
                    .iter()
                    .skip(offset)
                    .take(height)
                    .map(|line| shift_left(Line::from(line.clone()), hscroll))
                    .collect()
            }
        };
        // The cursor line is reversed rather than prefixed, so a staged line and
        // the line it lands on never look alike.
        if let Some(cursor) = cursor {
            if let Some(row) = body.get_mut(cursor.saturating_sub(offset)) {
                let styled = row
                    .clone()
                    .style(Style::default().add_modifier(Modifier::REVERSED));
                *row = styled;
            }
        }
        frame.render_widget(
            Paragraph::new(body).style(Style::default().fg(composer_text(theme)).bg(background)),
            inner,
        );
    }

    /// The rebase todo, drawn where the diff usually sits.
    pub(in crate::tui::app) fn draw_todo_view(&mut self, frame: &mut Frame, area: Rect) {
        let theme = self.theme;
        let background = git_changes_background(theme);
        let Some(todo) = self.git_changes.todo.as_ref() else {
            return;
        };
        let block = Block::default()
            .borders(Borders::ALL)
            .border_set(glyphs::border_set())
            .border_style(Style::default().fg(composer_focus(theme)).bg(background))
            .style(Style::default().bg(background))
            .title(Span::styled(
                " interactive rebase ",
                Style::default().fg(composer_accent(theme)),
            ))
            .title_bottom(Span::styled(
                " j/k move · p pick · r reword · e edit · s squash · f fixup · d drop · Ctrl-j/k (or J/K) move line · Enter runs ",
                Style::default().fg(composer_muted(theme)),
            ));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if inner.width == 0 || inner.height == 0 {
            return;
        }
        let width = inner.width as usize;
        let height = inner.height as usize;
        // Keep the cursor in view without a scroll field of its own.
        let start = todo.cursor.saturating_sub(height.saturating_sub(1));
        let mut lines = Vec::new();
        for (index, line) in todo.lines.iter().enumerate().skip(start).take(height) {
            let color = match line.action.as_str() {
                "drop" => composer_danger(theme),
                "squash" | "fixup" => git_changes_warn(theme),
                "reword" | "edit" => composer_accent(theme),
                _ => composer_text(theme),
            };
            let text = format!(
                "{:<6} {} {}",
                line.action,
                &line.hash[..line.hash.len().min(7)],
                line.subject
            );
            let mut row = Line::from(Span::styled(
                truncate(&text, width),
                Style::default().fg(color),
            ));
            if index == todo.cursor {
                row = row.style(Style::default().add_modifier(Modifier::REVERSED));
            }
            lines.push(row);
        }
        frame.render_widget(
            Paragraph::new(lines).style(Style::default().fg(composer_text(theme)).bg(background)),
            inner,
        );
    }

    /// Keys of the open todo editor. It owns the keyboard until `Enter` runs it
    /// or `Esc` drops it.
    pub(in crate::tui::app) fn handle_todo_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let mut act = None;
        {
            let Some(todo) = self.git_changes.todo.as_mut() else {
                return;
            };
            let last = todo.lines.len().saturating_sub(1);
            match key.code {
                KeyCode::Esc => act = Some(TodoAct::Cancel),
                KeyCode::Char('q') if !ctrl => act = Some(TodoAct::Cancel),
                KeyCode::Enter => act = Some(TodoAct::Run),
                KeyCode::Char('j') | KeyCode::Down if !ctrl => {
                    todo.cursor = (todo.cursor + 1).min(last)
                }
                KeyCode::Char('k') | KeyCode::Up if !ctrl => {
                    todo.cursor = todo.cursor.saturating_sub(1)
                }
                // lazygit moves a line with Ctrl-j/Ctrl-k; terminals send the
                // lowercase letter with CONTROL, and Shift-J/K is the same pair.
                KeyCode::Char('j' | 'J') if ctrl => act = Some(TodoAct::Move(1)),
                KeyCode::Char('k' | 'K') if ctrl => act = Some(TodoAct::Move(-1)),
                KeyCode::Char('J') if !ctrl => act = Some(TodoAct::Move(1)),
                KeyCode::Char('K') if !ctrl => act = Some(TodoAct::Move(-1)),
                KeyCode::Char('p') if !ctrl => act = Some(TodoAct::Set("pick")),
                KeyCode::Char('r') if !ctrl => act = Some(TodoAct::Set("reword")),
                KeyCode::Char('e') if !ctrl => act = Some(TodoAct::Set("edit")),
                KeyCode::Char('s') if !ctrl => act = Some(TodoAct::Set("squash")),
                KeyCode::Char('f') if !ctrl => act = Some(TodoAct::Set("fixup")),
                KeyCode::Char('d') if !ctrl => act = Some(TodoAct::Set("drop")),
                _ => {}
            }
        }
        match act {
            Some(TodoAct::Set(action)) => {
                if let Some(todo) = self.git_changes.todo.as_mut() {
                    if let Some(line) = todo.lines.get_mut(todo.cursor) {
                        line.action = action.to_string();
                    }
                }
                self.status = format!("{action} · Enter runs the rebase");
            }
            Some(TodoAct::Move(delta)) => {
                if let Some(todo) = self.git_changes.todo.as_mut() {
                    let Some(last) = todo.lines.len().checked_sub(1) else {
                        return;
                    };
                    let from = todo.cursor.min(last);
                    let to = (from as isize + delta).clamp(0, last as isize) as usize;
                    todo.lines.swap(from, to);
                    todo.cursor = to;
                }
            }
            Some(TodoAct::Run) => self.run_todo_rebase(),
            Some(TodoAct::Cancel) => {
                self.git_changes.todo = None;
                self.status = "rebase cancelled".into();
            }
            None => {}
        }
    }

    /// Write the edited todo and let git run it. The sequence editor is `cp`,
    /// so git takes our file verbatim, and the terminal is handed over because
    /// a reword or a conflict needs the editor and the prompt.
    pub(in crate::tui::app) fn run_todo_rebase(&mut self) {
        let Some(todo) = self.git_changes.todo.take() else {
            return;
        };
        if !todo.lines.iter().any(|line| line.action != "drop") {
            self.status = "every line is dropped: nothing to rebase".into();
            return;
        }
        let Some(cwd) = self.git_changes.cwd.clone() else {
            return;
        };
        let path = std::env::temp_dir().join(format!("eix-rebase-todo-{}", std::process::id()));
        let body = todo
            .lines
            .iter()
            .map(|line| format!("{} {} {}\n", line.action, line.hash, line.subject))
            .collect::<String>();
        if let Err(err) = std::fs::write(&path, body) {
            self.status = format!("cannot write the todo: {err}");
            return;
        }
        let editor = std::env::var("VISUAL")
            .or_else(|_| std::env::var("EDITOR"))
            .unwrap_or_else(|_| "nvim".to_string());
        let mut command = std::process::Command::new("git");
        command.current_dir(&cwd).args(["rebase", "--interactive"]);
        match &todo.base {
            Some(base) => {
                command.arg(base);
            }
            None => {
                command.arg("--root");
            }
        }
        command
            .env("GIT_SEQUENCE_EDITOR", sequence_editor_copy(&path))
            .env("GIT_EDITOR", &editor);
        let outcome = super::run_with_terminal(&mut command);
        let _ = std::fs::remove_file(&path);
        self.force_clear = true;
        self.git_changes_scanned_at = None;
        self.status = match outcome {
            Ok(()) => "rebase finished".into(),
            Err(err) => format!("rebase: {err:#}"),
        };
    }

    /// `i`'s body: collect the commits above the selected one for the todo.
    pub(in crate::tui::app) fn open_todo_rebase(&mut self) {
        if self.git_changes.op.is_some() {
            self.status = "git is still running".into();
            return;
        }
        let Some(row) = self.selected_commit() else {
            self.status = "pick a commit to rebase from".into();
            return;
        };
        let Some(cwd) = self.git_changes.cwd.clone() else {
            return;
        };
        let base = git_capture(&cwd, &["rev-parse", "--verify", &format!("{}^", row.hash)])
            .map(|hash| hash.trim().to_string());
        let mut args = vec!["rev-list".to_string(), "--reverse".to_string()];
        match &base {
            Some(base) => args.push(format!("{base}..HEAD")),
            None => args.push("HEAD".to_string()),
        }
        let Some(list) = git_capture(&cwd, &args.iter().map(String::as_str).collect::<Vec<_>>())
        else {
            self.status = "could not list the commits to rebase".into();
            return;
        };
        let lines: Vec<TodoLine> = list
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|hash| {
                let hash = hash.trim().to_string();
                let subject = git_capture(&cwd, &["log", "-1", "--format=%s", &hash])
                    .unwrap_or_default()
                    .trim()
                    .to_string();
                TodoLine {
                    action: "pick".to_string(),
                    hash,
                    subject,
                }
            })
            .collect();
        if lines.is_empty() {
            self.status = "nothing to rebase".into();
            return;
        }
        let count = lines.len();
        self.git_changes.todo = Some(TodoEdit {
            base,
            lines,
            cursor: 0,
        });
        self.status = format!("{count} commits · edit the todo, Enter runs it");
    }

    /// Split the body into `(window, panes)` according to `[git_changes]
    /// position`. `None` means the body stays whole: the window is off or the
    /// panes would be squeezed below a readable width.
    pub(in crate::tui::app) fn git_changes_body_split(&self, area: Rect) -> Option<(Rect, Rect)> {
        if !self.git_changes_visible(area) {
            return None;
        }
        // Half screen: the window takes the top half and the panes keep the
        // bottom, so the sessions stay readable while git has room to work.
        if self.git_changes.half && self.git_changes.enabled {
            let top = (area.height / 2).max(3);
            let chunks =
                Layout::vertical([Constraint::Length(top), Constraint::Min(1)]).split(area);
            return Some((chunks[0], chunks[1]));
        }
        // One width for both shapes: the window keeps the sidebar's 25% edge
        // (or the pinned `width`) instead of re-splitting the frame.
        let panel = Constraint::Length(self.git_changes_width(area));
        let panes = Constraint::Min(20);
        let chunks = match self.git_changes.position {
            GitChangesPosition::Left => Layout::horizontal([panel, panes]).split(area),
            GitChangesPosition::Right => Layout::horizontal([panes, panel]).split(area),
        };
        Some(match self.git_changes.position {
            GitChangesPosition::Left => (chunks[0], chunks[1]),
            GitChangesPosition::Right => (chunks[1], chunks[0]),
        })
    }
}
