//! Core layout and pane rendering.

use super::*;
use crate::tui::glyphs;

/// Prefix on a worker tile whose session is currently open in a pane.
///
/// One ASCII cell under both width modes, so a popped tile stays aligned in a
/// CJK-width terminal, and it survives `NO_COLOR` because it is text, not hue.
pub(super) const WORKER_POPPED_MARK: &str = "*";

impl App {
    pub fn draw(&mut self, frame: &mut Frame) {
        // Apply a staged theme before any widget reads `self.theme`, so the
        // picker highlight and the previewed palette agree on the same frame.
        self.flush_theme_preview();
        let area = frame.area();
        if area.height < 4 || area.width < 20 {
            let notice = Paragraph::new("terminal too small for eix")
                .alignment(Alignment::Center)
                .style(Style::default().fg(composer_danger(self.theme)));
            frame.render_widget(notice, area);
            return;
        }

        // Overlays mark their own cells below; start from a clean slate so a
        // closed popup stops re-sending its old rectangle.
        clear_repaint_hints(frame);

        // `/stats` is a sidebar rather than a dialog: the charts take the right
        // edge and the panes keep the rest, so the transcript stays readable
        // while the numbers are on screen. Everything below is laid out against
        // the main column; the sidebar is drawn last, into its own strip.
        let fullscreen_git = self.git_changes.enabled && self.git_changes.fullscreen;
        let sidebar = if !fullscreen_git && self.stats_sidebar_open() {
            let width = insights::sidebar_width(area.width);
            let chunks =
                Layout::horizontal([Constraint::Min(10), Constraint::Length(width)]).split(area);
            Some((chunks[0], chunks[1]))
        } else {
            None
        };
        let area = sidebar.map_or(area, |(main, _)| main);

        // Grow with the draft up to a small cap so long command lines are
        // readable; beyond that the editor scrolls instead of taking the pane.
        // The status bar and the `:` line own the bottom two rows when the
        // terminal has room for them; very short terminals only show the
        // command line while it is open.
        let show_cmdline = !fullscreen_git && (self.cmdline.is_some() || area.height >= 7);
        let status_height = u16::from(area.height >= 7);
        let cmdline_height = u16::from(show_cmdline);
        let inner_width = area.width.saturating_sub(4).max(1) as usize;
        let input_layout = self.input.wrap(inner_width);
        // The deny-reason dialog reuses the prompt slot; it needs exactly one
        // input row plus its borders, so the draft's row count must not shrink
        // it off screen.
        // Attachments take a strip under the draft, out of the same height cap.
        let strip = if self.reason_prompt.is_some() {
            0
        } else {
            attachment_rows(&self.pending_images)
        };
        let input_height = if fullscreen_git {
            0
        } else if self.reason_prompt.is_some() {
            3
        } else {
            prompt_input_height_for_rows(area.height, input_layout.segments.len(), strip)
        };
        let chunks = Layout::vertical([
            Constraint::Min(3),
            Constraint::Length(input_height),
            Constraint::Length(status_height),
            Constraint::Length(cmdline_height),
        ])
        .split(area);

        self.draw_body(frame, chunks[0]);
        // A ruled-paper palette tints alternate rows of the page. The git window
        // keeps its own flat surface, since its rows are not prose.
        if !fullscreen_git && !self.git_changes_visible(chunks[0]) {
            self.paint_page_stripes(frame, chunks[0]);
        }
        // The frame that touches the terminal edge competes with the prompt for
        // attention; keep unfocused pane boxes muted while titles and internal
        // dividers stay at full contrast. The focused pane keeps its accent
        // frame even when its top or right edge sits on the terminal boundary.
        let focused_pane = self.pane_areas.get(self.focused).copied();
        soften_outer_border(frame, chunks[0], self.theme, focused_pane);
        if fullscreen_git {
            // The git window owns the frame; the prompt box stays hidden until
            // the window is closed again.
        } else if self.reason_prompt.is_some() {
            self.draw_reason_prompt(frame, chunks[1]);
        } else {
            self.draw_input(frame, chunks[1], input_layout);
        }
        self.draw_status_bar(frame, chunks[2]);
        self.draw_cmdline(frame, chunks[3]);
        if self.cmdline_menu_open() {
            self.draw_cmdline_menu(frame, chunks[3]);
        }
        if self.command_menu_open() {
            self.draw_command_menu(frame, chunks[1]);
        } else if self.cd_menu_open() {
            self.draw_cd_menu(frame, chunks[1]);
        }
        if self.side.is_some() {
            self.draw_side(frame, chunks[0]);
        }
        if self.btw.is_some() {
            self.draw_btw(frame, chunks[0]);
        }
        if self.picker.is_some() {
            self.draw_picker(frame, area);
        }
        if self.help {
            draw_help(
                frame,
                area,
                &self.help_query,
                self.help_selected,
                self.help_scope,
                self.theme,
            );
        }
        if self.diff_view.is_some() {
            self.draw_diff_view(frame, area);
        }
        if self.process_view.is_some() {
            self.draw_processes(frame, area);
        }
        if let Some((_, rect)) = sidebar {
            self.draw_stats_sidebar(frame, rect);
        } else if self.text_view.is_some() {
            self.draw_text_view(frame, area);
        }
        if self.image_view.is_some() {
            self.draw_image_view(frame, area);
        }
        if self.inbox.is_some() {
            self.draw_inbox(frame, area);
        }
        if self.config_problem.is_some() {
            self.draw_config_dialog(frame, area);
        }
        if self.memory_suggestion.is_some() {
            self.draw_memory_dialog(frame, area);
        }
        // Above the panes but below the dialogs: a dictation in progress must
        // not hide an error the user has to answer.
        self.draw_voice_wave(frame, area, chunks[1]);
        if self.error.is_some() {
            self.draw_error_dialog(frame, area);
        }
        // Typing a branch or worktree name happens in a dialog over the panel,
        // so the three bands never reflow while the answer is typed.
        self.draw_git_changes_input_popup(frame, area);
        // Answers and filters are dialogs too, for the same reason: the bands
        // keep their rows instead of giving one up to a prompt line.
        self.draw_git_changes_confirm_popup(frame, area);
        self.draw_git_changes_filter_popup(frame, area);
        self.draw_git_changes_menu(frame, area);

        let now = Instant::now();
        self.expire_toasts(now);
        self.sync_status_toast();
        self.draw_toasts(frame, area);
        // One last pass so a private-use or emoji cell can never reach the
        // terminal, and the ASCII set stays 7-bit even on chrome this module
        // does not own yet.
        glyphs::sanitize(frame.buffer_mut());
    }

    /// Compact status icon shared by the pane title and the prompt header.
    /// Running sessions animate; idle sessions show the hollow square that
    /// marks the end of a proof.
    pub(super) fn status_icon(&self, status: SessionStatus) -> String {
        match status {
            SessionStatus::Idle => glyphs::current().idle.to_string(),
            SessionStatus::Running => glyphs::spinner(self.spinner).to_string(),
            _ => status.symbol().to_string(),
        }
    }

    /// Whether an open pane is showing the running spinner. The event loop
    /// ticks faster while this is true so the animation advances smoothly.
    pub fn animating(&self) -> bool {
        // An open microphone animates the dictation waveform, so it needs the
        // fast tick even while every session is idle.
        self.voice.is_some()
            // A waiting retry counts down, so it needs the same repaint rate as
            // the spinner; otherwise the seconds would jump in 200 ms steps.
            || !self.retries.is_empty()
            || self
                .views
                .iter()
                .any(|view| view.session.status == SessionStatus::Running)
    }

    /// Show a config problem on the first frame instead of letting the app
    /// fail to start silently. A warning keeps the app usable; `fatal` means
    /// the config could not be read at all.
    pub fn report_config_problem(&mut self, message: String, fatal: bool) {
        self.config_problem = Some(message);
        self.status = if fatal {
            "config error".into()
        } else {
            "config warning".into()
        };
    }

    /// The daemon connection ended. Keep the reason on screen and make the
    /// dialog dismiss-to-quit: there is nothing left to talk to.
    pub fn report_disconnect(&mut self, message: String) {
        self.error = Some(message);
        self.status = "daemon stopped".into();
        self.quit_on_dismiss = true;
    }

    /// Current error dialog text, if any.
    pub fn error_message(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// Config report still waiting to be dismissed, if any.
    #[cfg(test)]
    pub fn config_problem(&self) -> Option<&str> {
        self.config_problem.as_deref()
    }

    /// Glyph for the prompt header. Idle and running are icon-only so the
    /// header stays compact; other states keep their symbol and label.
    pub(super) fn status_glyph(&self, status: SessionStatus) -> String {
        match status {
            SessionStatus::Idle | SessionStatus::Running => self.status_icon(status),
            _ => format!("{} {}", status.symbol(), status.as_str()),
        }
    }

    pub(super) fn draw_body(&mut self, frame: &mut Frame, area: Rect) {
        self.tab_areas.clear();
        // The optional git window takes its columns from the body, so every pane
        // rect below is measured against `area` without it.
        let area = if let Some((window_area, pane_area)) = self.git_changes_body_split(area) {
            self.draw_git_changes(frame, window_area);
            // While the panel has focus the panes hand their columns to the
            // diff preview, so `j/k` can be read against the change itself.
            // Losing focus (`Esc`, `i` or `q`) brings the sessions straight
            // back, so no extra state has to be unwound.
            if self.git_changes_preview_active() {
                // The preview is built after the cursor settles (see
                // `PREVIEW_DEBOUNCE`); drawing only reads what is cached, so a
                // held `j` never queues a `git diff` per frame.
                self.poll_git_changes_preview();
                self.draw_git_changes_preview(frame, pane_area);
                return;
            }
            pane_area
        } else {
            self.clear_git_changes_geometry();
            area
        };
        if self.views.is_empty()
            || self.effective_layout(area) != PaneLayout::Tabby
            || area.height <= 1
        {
            self.draw_panes(frame, area);
            return;
        }
        // Keep the tab strip against the prompt box instead of the top of the
        // transcript. Fibonacci shows every pane, so it needs no tab strip at
        // all.
        let chunks = Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).split(area);
        self.draw_panes(frame, chunks[0]);
        self.draw_tab_bar(frame, chunks[1]);
    }

    pub(super) fn draw_tab_bar(&mut self, frame: &mut Frame, area: Rect) {
        if area.width == 0 || area.height == 0 {
            return;
        }
        let theme = self.theme;
        let focused = self.focused.min(self.views.len().saturating_sub(1));
        let mut spans = Vec::with_capacity(self.views.len() * 2);
        // Track each label's cells so a click can focus that tab. The
        // Paragraph clips labels that run past the strip, so clip the hit
        // rectangles too: hidden cells must not be clickable.
        let right = area.x.saturating_add(area.width);
        let mut column = area.x;
        for (index, view) in self.views.iter().enumerate() {
            let active = index == focused;
            let status = view.session.status;
            let attention = !active
                && (status.needs_attention()
                    || self.approvals.contains_key(&view.session.id)
                    || self.inputs.contains_key(&view.session.id));
            let unread = !active && view.unread;
            let marker = if attention {
                "!"
            } else if unread {
                glyphs::current().bullet
            } else {
                ""
            };
            // Every tab carries its session's status icon, not only the
            // visible pane's title: the running spinner is what makes a
            // background session's progress visible without focusing it.
            let icon = self.status_icon(status);
            // Reserve enough room for the icon, index and marker; the
            // Paragraph clips the rest when more tabs are open than fit.
            // The active tab is told apart by colour alone, so every tab keeps
            // the same shape and the strip stays quiet.
            let name = truncate(&view.session.name, 24);
            let rest = format!(" {} {name}{marker} ", index + 1);
            let width = (glyphs::width(icon.as_str()) + glyphs::width(rest.as_str())) as u16;
            if column < right {
                let visible = width.min(right - column);
                self.tab_areas
                    .push((Rect::new(column, area.y, visible, 1), index));
            }
            column = column.saturating_add(width);
            let style = if active {
                Style::default()
                    .fg(composer_accent(theme))
                    .add_modifier(Modifier::BOLD)
            } else if attention {
                Style::default().fg(composer_warn(theme))
            } else if unread {
                // Green is reserved for "finished, waiting for you": it reads
                // as progress rather than as a warning.
                Style::default().fg(composer_success(theme))
            } else {
                Style::default().fg(composer_muted(theme))
            };
            let mut icon_style = Style::default().fg(status_icon_color(status, unread, theme));
            if active {
                icon_style = icon_style.add_modifier(Modifier::BOLD);
            }
            spans.push(Span::styled(" ", style));
            spans.push(Span::styled(icon, icon_style));
            spans.push(Span::styled(rest, style));
            if index + 1 < self.views.len() {
                spans.push(Span::styled(
                    glyphs::current().vrule,
                    Style::default().fg(composer_border(theme)),
                ));
                column = column.saturating_add(1);
            }
        }
        frame.render_widget(
            Paragraph::new(Line::from(spans))
                .style(Style::default().bg(composer_background(theme))),
            area,
        );
    }

    /// Resolve the layout for this frame. Horizontal layout always stays
    /// horizontal: panes get compact title/content rows instead of silently
    /// collapsing into tabby when the terminal is short.
    pub(super) fn effective_layout(&self, _area: Rect) -> PaneLayout {
        self.layout
    }

    /// Horizontal layout shows the first pane plus the next four panes after
    /// it. If focus moved into a hidden pane, slide the tail window so the
    /// focused pane stays visible.
    pub(super) fn horizontal_visible_indices(&self) -> Vec<usize> {
        let len = self.views.len();
        if len <= HORIZONTAL_TAIL_PANES + 1 {
            return (0..len).collect();
        }
        let start = if self.focused > HORIZONTAL_TAIL_PANES {
            self.focused + 1 - HORIZONTAL_TAIL_PANES
        } else {
            1
        };
        let mut indices = Vec::with_capacity(HORIZONTAL_TAIL_PANES + 1);
        indices.push(0);
        indices.extend(start..(start + HORIZONTAL_TAIL_PANES).min(len));
        indices
    }

    pub(super) fn draw_panes(&mut self, frame: &mut Frame, area: Rect) {
        self.worker_tile_areas.clear();
        self.worker_strip_areas.clear();
        if self.views.is_empty() {
            self.pane_areas.clear();
            self.draw_empty_pane(frame, area);
            return;
        }
        self.focused = self.focused.min(self.views.len() - 1);
        // A focused pane counts as viewed, so its finished-unread hint is
        // dropped as soon as it is drawn.
        self.views[self.focused].unread = false;
        let layout = self.effective_layout(area);
        if layout == PaneLayout::Tabby {
            // Only the active tab is visible; leave zero-sized hit boxes for
            // the hidden panes so clicks cannot reach them.
            self.pane_areas.clear();
            self.pane_areas
                .resize(self.views.len(), Rect::new(0, 0, 0, 0));
            self.pane_areas[self.focused] = area;
            self.draw_pane(frame, area, self.focused);
            return;
        }
        let indices: Vec<usize> = if layout == PaneLayout::Horizontal {
            self.horizontal_visible_indices()
        } else {
            (0..self.views.len()).collect()
        };
        let rects = layout_pane_rects(layout, area, indices.len());
        self.pane_areas.clear();
        self.pane_areas
            .resize(self.views.len(), Rect::new(0, 0, 0, 0));
        for (rect, index) in rects.iter().zip(indices.iter()) {
            self.pane_areas[*index] = *rect;
        }
        for index in pane_draw_order(layout, indices, self.focused) {
            let rect = self.pane_areas[index];
            self.draw_pane(frame, rect, index);
        }
    }

    /// Pane under the cursor. Cascading cards overlap, so the focused pane
    /// wins (it is drawn last); otherwise the highest index is on top.
    pub(super) fn pane_at(&self, x: u16, y: u16) -> Option<usize> {
        let contains = |rect: &Rect| {
            x >= rect.x
                && x < rect.x.saturating_add(rect.width)
                && y >= rect.y
                && y < rect.y.saturating_add(rect.height)
        };
        if self.layout != PaneLayout::Hacker {
            return self.pane_areas.iter().position(contains);
        }
        if self.pane_areas.get(self.focused).is_some_and(contains) {
            return Some(self.focused);
        }
        (0..self.pane_areas.len())
            .rev()
            .find(|index| *index != self.focused && contains(&self.pane_areas[*index]))
    }

    pub(super) fn draw_pane(&mut self, frame: &mut Frame, area: Rect, index: usize) {
        // Horizontal layout may squeeze a pane down to a title row. Draw it
        // rather than leaving a blank gap; only an empty slot is skipped.
        if area.width < 4 || area.height == 0 {
            return;
        }
        let focused = index == self.focused;
        let attention = !focused
            && (self.views[index].session.status.needs_attention()
                || self.approvals.contains_key(&self.views[index].session.id)
                || self.inputs.contains_key(&self.views[index].session.id));
        let unread = !focused && self.views[index].unread;
        let theme = self.theme;
        let borders = match self.effective_layout(area) {
            PaneLayout::Tabby => {
                let mut borders = Borders::ALL;
                borders.remove(Borders::BOTTOM);
                borders
            }
            // Cascading cards float over each other, so each one owns a full
            // box instead of sharing edges with a neighbour.
            PaneLayout::Hacker => Borders::ALL,
            _ => pane_borders(&self.pane_areas, index),
        };
        let border_cols = u16::from(borders.contains(Borders::LEFT))
            + u16::from(borders.contains(Borders::RIGHT));
        let border_rows = u16::from(borders.contains(Borders::TOP))
            + u16::from(borders.contains(Borders::BOTTOM));
        let inner_width = area.width.saturating_sub(border_cols) as usize;
        let inner_height = area.height.saturating_sub(border_rows) as usize;
        // A coordinator pane shows its active workers in a tile strip above the
        // transcript. The strip reserves its own rows here, so the header and
        // the input line keep their geometry and only the conversation moves.
        let worker_tiles = if self.views[index].session.is_coordinator() {
            self.active_worker_tiles(self.views[index].session.project_id.as_deref())
        } else {
            Vec::new()
        };
        let strip_rows = crate::tui::widgets::blocks::strip_height(
            worker_tiles.len(),
            inner_width as u16,
            crate::tui::widgets::blocks::max_rows(inner_height),
        );
        let inner_height = inner_height.saturating_sub(strip_rows as usize);
        // A formula that finished compiling since the last frame becomes an
        // image only after a re-layout. Use the previous viewport, since the
        // caches below are about to be refreshed.
        let prev_scroll = self.views[index].scroll;
        let prev_history_len = self.views[index]
            .history_cache
            .as_ref()
            .map(|cache| cache.lines.len())
            .unwrap_or(0);
        let prev_total = prev_history_len + self.views[index].tail.lines.len();
        let prev_end = (prev_scroll + inner_height).min(prev_total);
        let remote_rev = math_image::remote_revision();
        if self.views[index].remote_rev != remote_rev {
            self.views[index].remote_rev = remote_rev;
            self.views[index].math_rev = self.views[index].math_rev.wrapping_add(1);
            self.views[index].tail_math_rev = self.views[index].tail_math_rev.wrapping_add(1);
        }
        self.views[index].bump_math_if_ready(prev_scroll, prev_end, prev_history_len);
        // Stored history is rendered once and cached; only the live tail is
        // rebuilt on each frame. This keeps streaming cheap for long sessions.
        // Thumbnails scale to the row budget of the pane the user is looking
        // at, so a tall image fits the viewport instead of a fixed guess. The
        // budget is quantized because the prompt box grows with the draft, and
        // an exact height would rebuild the transcript on every gained row.
        let image_rows = math_image::viewport_rows(inner_height);
        // Each pane draws immediately after this, so publishing its own budget
        // is safe even though the budget is process-global.
        math_image::set_viewport_rows(image_rows);
        self.views[index].ensure_history(inner_width.max(1), image_rows, theme);
        // Borrow the queue instead of copying it: `queues` and `views` are
        // separate fields, so the tail can read one while the view is drawn.
        let queued = self
            .queues
            .get(&self.views[index].session.id)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let tick = self.tick;
        let session_id = self.views[index].session.id.clone();
        // Hide the optimistic bubble the moment the daemon's stored
        // `UserMessage` lands, so the prompt is never shown twice while the
        // submit response is still in flight.
        let pending_bubble = if self.submitting_session.as_deref() == Some(session_id.as_str()) {
            self.pending_prompt.clone().filter(|prompt| {
                let baseline = self
                    .submitting_seq
                    .as_ref()
                    .filter(|(id, _)| id == &session_id)
                    .map(|(_, seq)| *seq);
                !self.views[index].events.iter().any(|event| {
                    event.kind == EventKind::UserMessage
                        && baseline.is_none_or(|before| event.seq > before)
                        && serde_json::from_value::<UserMessagePayload>(event.payload.clone())
                            .is_ok_and(|payload| payload.text.trim() == prompt.trim())
                })
            })
        } else {
            None
        };
        self.views[index].ensure_tail(
            inner_width.max(1),
            image_rows,
            theme,
            tick,
            queued,
            pending_bubble.as_deref(),
        );
        let history_len = self.views[index]
            .history_cache
            .as_ref()
            .map(|cache| cache.lines.len())
            .unwrap_or(0);
        let tail_len = self.views[index].tail.lines.len();
        {
            let view = &mut self.views[index];
            if let Some((old_len, old_scroll)) = view.history_anchor.take() {
                if !view.follow {
                    // Prepending a page shifts every existing line down. Move
                    // the scroll and any selection by the same amount so the
                    // viewport content does not jump under the user.
                    let delta = history_len.saturating_sub(old_len);
                    view.scroll = old_scroll.saturating_add(delta);
                    if let Some(selection) = &mut view.selection {
                        selection.anchor.0 = selection.anchor.0.saturating_add(delta);
                        selection.cursor.0 = selection.cursor.0.saturating_add(delta);
                    }
                }
            }
            view.line_count = history_len + tail_len;
            // Remembered for the status bar's scroll indicator: the transcript
            // is virtualised, so only this frame knows how many rows are visible.
            view.viewport_rows = inner_height;
            view.slots.truncate(history_len);
            view.slots.extend_from_slice(&view.tail.slots);
        }
        let total = history_len + tail_len;
        let max_scroll = total.saturating_sub(inner_height);
        {
            let view = &mut self.views[index];
            if view.follow {
                view.scroll = max_scroll;
            } else {
                view.scroll = view.scroll.min(max_scroll);
                if view.scroll > HISTORY_REARM_LINES {
                    view.history_armed = true;
                }
            }
        }
        if let Some(seq) = self.views[index].history_jump {
            if focused {
                if self.views[index]
                    .user_lines
                    .iter()
                    .any(|(input_seq, _)| *input_seq == seq)
                {
                    self.jump_to_user_seq(seq);
                } else if !self.views[index].history_loading {
                    let view = &mut self.views[index];
                    if view.history_has_more
                        && view.events.first().is_some_and(|event| event.seq > seq)
                    {
                        view.history_loading = true;
                        self.pending_history = view
                            .events
                            .first()
                            .map(|event| (view.session.id.clone(), event.seq));
                    } else {
                        view.history_jump = None;
                        self.status = format!("e{seq} is no longer available");
                    }
                }
            }
        }
        // Ask the event loop for the previous page when the viewport reaches
        // the top. Only the focused pane loads history; background panes stay
        // idle.
        let request = {
            let view = &self.views[index];
            if focused
                && !view.follow
                && view.history_armed
                && !view.history_loading
                && view.history_has_more
                && view.scroll <= HISTORY_PRELOAD_LINES
            {
                view.events
                    .first()
                    .map(|event| (view.session.id.clone(), event.seq))
            } else {
                None
            }
        };
        if let Some((id, before_seq)) = request {
            let view = &mut self.views[index];
            view.history_loading = true;
            view.history_armed = false;
            self.pending_history = Some((id, before_seq));
        }
        // Only hand the visible window to ratatui. Besides reducing layout
        // work, this keeps the paragraph independent of the full line vector.
        let scroll = self.views[index].scroll;
        let end = (scroll + inner_height).min(total);
        // Queue only formulas in or near the viewport; the rest waits for the
        // prewarm pass or for the user to scroll to them.
        self.views[index].request_visible_math(scroll, end, history_len);
        let mut lines: Vec<Line<'static>> = Vec::with_capacity(end.saturating_sub(scroll));
        {
            let view = &self.views[index];
            if let Some(cache) = view.history_cache.as_ref() {
                if scroll < history_len {
                    let history_end = end.min(history_len);
                    lines.extend_from_slice(&cache.lines[scroll..history_end]);
                }
            }
        }
        if end > history_len {
            let tail_start = scroll.saturating_sub(history_len);
            lines.extend_from_slice(&self.views[index].tail.lines[tail_start..end - history_len]);
        }
        if let Some(selection) = self.views[index].selection {
            highlight_selection_window(&mut lines, &selection, scroll);
        }
        if let Some(search) = self.transcript_search.as_ref() {
            if search.session_id == self.views[index].session.id {
                for (offset, line) in lines.iter_mut().enumerate() {
                    let absolute = scroll + offset;
                    // Hits are collected in ascending line order; a binary
                    // search keeps a many-match search from scanning the whole
                    // list for every visible row.
                    if search.matches.binary_search(&absolute).is_err() {
                        continue;
                    }
                    let style = if search.matches.get(search.current) == Some(&absolute) {
                        let background = composer_warn(theme);
                        Style::default()
                            .fg(badge_text_color(background))
                            .bg(background)
                            .add_modifier(Modifier::BOLD)
                    } else {
                        Style::default().bg(composer_selection(theme))
                    };
                    for span in &mut line.spans {
                        span.style = span.style.patch(style);
                    }
                }
            }
        }
        let view = &self.views[index];
        let status = view.session.status;
        let icon = self.status_icon(status);
        let marker = if attention {
            "!"
        } else if unread {
            glyphs::current().bullet
        } else {
            ""
        };
        // Every decorative glyph is followed by exactly one separator cell, so
        // no two of them are ever adjacent. `◆`, `□` and `•` are
        // east-asian-ambiguous - one buffer cell but two in a CJK font - so a
        // glyph that follows another with no gap paints over it. That is what
        // put the running spinner and the coordinator badge in one cell.
        let icon_span = title_glyph(&icon);
        let badge_span = if view.session.is_coordinator() {
            title_glyph(coordinator_mark())
        } else {
            String::new()
        };
        let marker_span = if marker.is_empty() {
            String::new()
        } else {
            title_glyph(marker)
        };
        let index_span = format!(" {} ", index + 1);
        // The name gets the cells the measured chrome leaves over; no element
        // is placed at a fixed column.
        let chrome = glyphs::width(&index_span)
            + glyphs::width(&icon_span)
            + glyphs::width(&badge_span)
            + glyphs::width(&marker_span);
        let name = truncate(
            &view.session.name,
            inner_width.saturating_sub(chrome + 1).clamp(1, 18),
        );
        let border_color = if focused {
            // Only the focused pane gets a colored frame; every other pane
            // melts into the page. Attention and unread state still ride on
            // the status glyph and marker in the title.
            composer_frame(theme)
        } else {
            composer_pane_border(theme)
        };
        let title_color = if focused {
            composer_frame(theme)
        } else {
            // Keep the session name readable even though its frame is almost
            // invisible; DIM would sink the muted tone into the background.
            composer_muted(theme)
        };
        let mut border_style = Style::default().fg(border_color);
        let mut title_style = Style::default().fg(title_color);
        if focused || unread {
            title_style = title_style.add_modifier(Modifier::BOLD);
        }
        let mut block = Block::default().borders(borders);
        if strip_rows > 0 {
            // Reserve the strip's rows inside the frame instead of shrinking it,
            // so the border and title stay where they were.
            block = block.padding(Padding::new(0, 0, strip_rows, 0));
        }
        if focused {
            block = block.border_set(glyphs::focus_border_set());
        }
        if let Some(background) = theme.background {
            border_style = border_style.bg(background);
            title_style = title_style.bg(background);
            block = block.style(Style::default().bg(background));
        }
        // Keep the session name in the border color; the status glyph carries
        // the state colour instead (blue while running, orange for a finished
        // turn that has not been seen yet, green once it has).
        let icon_style = title_style.fg(status_icon_color(status, unread, theme));
        // Only the focused session name is underscored, so the title stays
        // quiet while the active window is easy to find.
        let name_style = if focused {
            title_style.add_modifier(Modifier::UNDERLINED)
        } else {
            title_style
        };
        // The coordinator badge rides on the title, so a coordinator pane is
        // recognisable at a glance without being a different kind of pane.
        let mut spans = vec![Span::styled(index_span, title_style)];
        spans.push(Span::styled(icon_span, icon_style));
        if !badge_span.is_empty() {
            spans.push(Span::styled(
                badge_span,
                Style::default().fg(composer_accent(theme)),
            ));
        }
        // An empty name adds no span: the badge already carries its separator,
        // and a bare space would read as a blank session.
        if !name.is_empty() {
            spans.push(Span::styled(format!("{marker_span}{name} "), name_style));
        }
        let title = Line::from(spans);
        block = block
            .title(title)
            .border_style(border_style)
            .title_style(title_style);
        let pane_inner = block.inner(area);
        // Suppress an unfocused pane's body one step. Each span is blended in
        // place, not just the line, because a span's own `fg` wins over the
        // line style and used to stay at full contrast beside grey runs. The
        // work stays per line: a paragraph-wide style would paint DIM over
        // the border and title as well, and the title has to stay readable.
        if !focused {
            for line in lines.iter_mut() {
                crate::tui::widgets::blocks::suppress_line(line, theme);
            }
        }
        let mut paragraph = Paragraph::new(lines).block(block);
        if let Some(background) = theme.background {
            paragraph = paragraph.style(Style::default().bg(background));
        }
        // Cascading cards overlap, and ratatui leaves cells a widget does not
        // write untouched. Erase the whole card first so the transcript behind
        // it cannot show through blank rows.
        if self.effective_layout(area) == PaneLayout::Hacker {
            clear_overlay(frame, area);
        }
        frame.render_widget(paragraph, area);

        if strip_rows > 0 {
            let band = Rect {
                x: pane_inner.x,
                y: pane_inner.y.saturating_sub(strip_rows),
                width: pane_inner.width,
                height: strip_rows,
            };
            // A row that cannot hold every worker slides horizontally. Clamp
            // the remembered offset here, since a worker leaving shrinks the
            // scrollable range without sending an event of its own.
            let coordinator = self.views[index].session.id.clone();
            let max = crate::tui::widgets::blocks::max_scroll(worker_tiles.len(), band.width);
            let scroll = self
                .worker_strip_scroll
                .get(&coordinator)
                .copied()
                .unwrap_or(0)
                .min(max);
            if scroll > 0 {
                self.worker_strip_scroll.insert(coordinator.clone(), scroll);
            } else {
                self.worker_strip_scroll.remove(&coordinator);
            }
            let hits = self.draw_worker_strip(frame, &worker_tiles, band, scroll, theme);
            self.worker_tile_areas.extend(hits);
            self.worker_strip_areas.push((band, coordinator));
        }

        // Graphics protocols paint over cells, so draw them after the text
        // paragraph that reserved their placeholder rows.
        self.draw_math_images(frame, pane_inner, index, scroll, end);

        // A retry needs to be visible while nothing else happens: the pane is
        // otherwise frozen on the last attempt's tail. It sits inside the
        // transcript, above the border, so it reads as part of the turn
        // without becoming one of its lines.
        if let Some(retry) = self.retries.get(self.views[index].session.id.as_str()) {
            draw_retry_banner(frame, pane_inner, retry, theme);
        }

        if focused {
            // Keyed by pane index, not by a copied id: the card lookup borrows
            // `views` and the cache update borrows `card_diff`, which are
            // disjoint fields, so nothing has to own the id per frame.
            if self
                .approvals
                .contains_key(self.views[index].session.id.as_str())
            {
                self.draw_approval_card(frame, area, index);
            }
            if let Some(pending) = self.inputs.get(self.views[index].session.id.as_str()) {
                draw_input_card(frame, area, pending, theme);
            }
        }
    }

    /// Slide the focused coordinator's worker strip by `delta` tiles.
    ///
    /// Called by the bracket keys. The wheel writes the offset directly, but
    /// both paths clamp against the same `max_scroll`, so a strip that fits
    /// never moves.
    pub(super) fn slide_worker_strip(&mut self, delta: isize) {
        let Some(view) = self.views.get(self.focused) else {
            return;
        };
        if !view.session.is_coordinator() {
            return;
        }
        let coordinator = view.session.id.clone();
        let count = self
            .active_worker_tiles(view.session.project_id.as_deref())
            .len();
        let Some(width) = self
            .worker_strip_areas
            .iter()
            .find(|(_, id)| *id == coordinator)
            .map(|(rect, _)| rect.width)
        else {
            return;
        };
        let max = crate::tui::widgets::blocks::max_scroll(count, width);
        let current = self
            .worker_strip_scroll
            .get(&coordinator)
            .copied()
            .unwrap_or(0);
        let next = if delta < 0 {
            current.saturating_sub(delta.unsigned_abs())
        } else {
            current.saturating_add(delta as usize)
        }
        .min(max);
        if next == 0 {
            self.worker_strip_scroll.remove(&coordinator);
        } else {
            self.worker_strip_scroll.insert(coordinator, next);
        }
    }

    /// Rows the worker strip reserves above this pane's transcript.
    ///
    /// `draw_pane` pads the transcript down by the strip height so the tiles sit
    /// above it. A click coordinate has to subtract the same rows, or every line
    /// in a coordinating pane is off by the strip and the click lands on a
    /// different block than the one under the cursor.
    pub(super) fn pane_strip_rows(&self, index: usize) -> u16 {
        let Some(view) = self.views.get(index) else {
            return 0;
        };
        self.worker_strip_areas
            .iter()
            .find(|(_, coordinator)| coordinator == &view.session.id)
            .map_or(0, |(band, _)| band.height)
    }

    /// Draw the active-worker tiles inside `area`, above the conversation.
    ///
    /// Worker sessions with queued or running work, deduplicated by session id
    /// because `sessions` holds one row per session. Counts come from state this
    /// view already has — the session's status and its queued prompts — so the
    /// strip needs no request of its own and cannot disagree with the pane.
    fn active_worker_tiles(
        &self,
        project_id: Option<&str>,
    ) -> Vec<crate::tui::widgets::blocks::WorkerTile> {
        self.sessions
            .iter()
            .filter(|session| !session.is_coordinator() && !session.is_agent() && !session.archived)
            .filter(|session| match project_id {
                Some(id) => session.project_id.as_deref() == Some(id),
                None => true,
            })
            .filter_map(|session| {
                let queued = self.queues.get(&session.id).map_or(0, |queue| queue.len());
                let running = usize::from(session.status.is_busy());
                if running + queued == 0 {
                    return None;
                }
                let approval = self.approvals.get(&session.id);
                let asked = self.inputs.contains_key(&session.id);
                let attention = approval.is_some() || asked;
                let detail = if let Some(approval) = approval {
                    vec![format!("awaiting approval: {}", approval.summary)]
                } else if asked {
                    vec!["awaiting input".to_string()]
                } else if let Some(activity) = self.worker_activity.get(&session.id) {
                    activity.lines()
                } else if running > 0 {
                    vec!["thinking…".to_string()]
                } else {
                    vec!["queued".to_string()]
                };
                Some(crate::tui::widgets::blocks::WorkerTile {
                    session_id: session.id.clone(),
                    id: short_id(&session.id).to_string(),
                    name: session.name.clone(),
                    running,
                    queued,
                    busy: running > 0,
                    attention,
                    detail,
                })
            })
            .collect()
    }

    /// Draw the active-worker tiles inside `area`, above the conversation.
    ///
    /// The row fills `area` width: up to five workers split it into equal
    /// columns, and any beyond that stay at one fifth while only the window
    /// starting at `scroll` is drawn. Returns the visible tiles' hit boxes so a
    /// click can open the session they stand for.
    fn draw_worker_strip(
        &self,
        frame: &mut Frame,
        tiles: &[crate::tui::widgets::blocks::WorkerTile],
        area: Rect,
        scroll: usize,
        theme: Theme,
    ) -> Vec<(Rect, String)> {
        let mut hits = Vec::new();
        if area.height == 0 || area.width == 0 || tiles.is_empty() {
            return hits;
        }
        for (slot, rect) in crate::tui::widgets::blocks::tile_areas(tiles.len(), area, scroll)
            .into_iter()
            .enumerate()
        {
            let Some(tile) = tiles.get(scroll + slot) else {
                continue;
            };
            let hovered = self.worker_tile_hover.as_deref() == Some(tile.session_id.as_str());
            // A session already open in a pane wins over the state colours, so
            // "popped" is distinguishable no matter what state the tile is in.
            let popped = self.open_session(&tile.session_id).is_some();
            let border_color = if popped {
                composer_success(theme)
            } else if hovered {
                composer_focus(theme)
            } else if tile.attention {
                composer_warn(theme)
            } else if tile.busy {
                composer_accent(theme)
            } else {
                composer_pane_border(theme)
            };
            let block = Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(border_color))
                .style(Style::default().bg(composer_background(theme)));
            let inner = block.inner(rect);
            frame.render_widget(block, rect);
            let inner_width = crate::tui::widgets::blocks::tile_inner(rect.width);
            let mut content = tile.lines(inner_width);
            if popped {
                if let Some(first) = content.first_mut() {
                    *first =
                        glyphs::truncate(&format!("{WORKER_POPPED_MARK} {first}"), inner_width);
                }
            }
            let title_style = Style::default().fg(composer_text(theme));
            let detail_style = if tile.attention {
                Style::default().fg(composer_warn(theme))
            } else if tile.busy {
                Style::default().fg(composer_text(theme))
            } else {
                Style::default().fg(composer_muted(theme))
            };
            let lines: Vec<Line> = content
                .into_iter()
                .enumerate()
                .map(|(row, text)| {
                    let style = if row == 0 { title_style } else { detail_style };
                    Line::from(Span::styled(text, style))
                })
                .collect();
            frame.render_widget(Paragraph::new(lines), inner);
            hits.push((rect, tile.session_id.clone()));
        }
        hits
    }

    /// Paint display-math images that intersect the visible transcript window.
    /// The paragraph already reserved their cells, so this only overlays the
    /// graphics; clipping keeps scrolled images inside the pane.
    fn draw_math_images(
        &self,
        frame: &mut Frame,
        area: Rect,
        index: usize,
        scroll: usize,
        end: usize,
    ) {
        if !crate::tui::math_image::enabled() {
            return;
        }
        let view = &self.views[index];
        let history_len = view
            .history_cache
            .as_ref()
            .map(|cache| cache.lines.len())
            .unwrap_or(0);
        let visible = |line: usize| line >= scroll && line < end;
        // Clip before cloning: a long session can hold hundreds of placements
        // and only the viewport's few are drawn each frame.
        let placements = view
            .history_cache
            .as_ref()
            .into_iter()
            .flat_map(|cache| {
                cache
                    .math
                    .iter()
                    .map(|placement| (placement.line, placement))
            })
            .chain(
                view.tail
                    .math
                    .iter()
                    .map(|placement| (history_len + placement.line, placement)),
            );
        for (line, placement) in placements {
            if !visible(line) {
                continue;
            }
            let Some(rect) = placement_rect(placement, line, area, scroll) else {
                continue;
            };
            crate::tui::math_image::paint(frame, rect, &placement.image);
        }
    }

    pub(super) fn draw_empty_pane(&self, frame: &mut Frame, area: Rect) {
        use crate::tui::widgets::blocks::EmptyPane;
        let mut lines = Vec::new();
        // The failure line is error semantics, so it reads the `Danger` slot
        // (configured `error`, else the slot's fallback) instead of the raw
        // theme field: the slot is where that colour is defined for every
        // consumer.
        let danger = Some(self.theme.color(crate::tui::theme::Slot::Danger));
        if !self.initialized {
            lines.push(Line::from("starting…"));
        } else if self.sessions.is_empty() && self.error.is_none() {
            push_empty_state(&mut lines, EmptyPane::NewSession, danger);
        } else if self.pending_attach.is_some() {
            push_empty_state(&mut lines, EmptyPane::Loading, danger);
        } else if self.error.is_some() {
            push_empty_state(&mut lines, EmptyPane::Failed, danger);
        } else {
            lines.push(Line::from("no pane open"));
            lines.push(Line::from(""));
            lines.push(Line::from(
                "press p to pick a session, o to open a new pane",
            ));
        }
        let background = self.theme.background;
        let mut borders = Borders::ALL;
        borders.remove(Borders::BOTTOM);
        let block = Block::default().borders(borders).title(" transcript ");
        let block = if let Some(background) = background {
            block.style(Style::default().bg(background))
        } else {
            block
        };
        let mut paragraph = Paragraph::new(lines).block(block);
        if let Some(background) = background {
            paragraph = paragraph.style(Style::default().bg(background));
        }
        frame.render_widget(paragraph, area);
    }

    pub(super) fn status_session(&self) -> Option<&Session> {
        self.focused_view()
            .map(|view| &view.session)
            .or_else(|| self.sessions.get(self.selected))
    }

    /// Floating error report. It sits above every other overlay and is
    /// dismissed with Esc / Enter / q.
    pub(super) fn draw_error_dialog(&self, frame: &mut Frame, area: Rect) {
        let Some(error) = self.error.as_deref() else {
            return;
        };
        let hint = if self.quit_on_dismiss {
            " press any key to quit "
        } else {
            " Esc / Enter close "
        };
        self.draw_notice_dialog(
            frame,
            area,
            "error",
            error,
            hint,
            composer_danger(self.theme),
        );
    }

    /// Config problems that outlived the events which reported them. Unlike
    /// `error`, a successful request does not clear this one: it is the only
    /// record that a setting was ignored.
    pub(super) fn draw_config_dialog(&self, frame: &mut Frame, area: Rect) {
        let Some(problem) = self.config_problem.as_deref() else {
            return;
        };
        self.draw_notice_dialog(
            frame,
            area,
            "config",
            problem,
            " Esc / Enter close ",
            composer_warn(self.theme),
        );
    }

    /// Approval-style card for a staged memory note. `y` writes it to the
    /// shared memory; `n` / Esc drops it.
    pub(super) fn draw_memory_dialog(&self, frame: &mut Frame, area: Rect) {
        let Some(suggestion) = self.memory_suggestion.as_ref() else {
            return;
        };
        let text = format!("{}\n\n— {}", suggestion.text.trim(), suggestion.source);
        self.draw_notice_dialog(
            frame,
            area,
            "memory",
            &text,
            " y keep · n / Esc discard ",
            composer_warn(self.theme),
        );
    }

    /// Shared frame for the two floating reports: a centered, wrapped message
    /// with a title and a dismissal hint.
    fn draw_notice_dialog(
        &self,
        frame: &mut Frame,
        area: Rect,
        title: &str,
        message: &str,
        hint: &str,
        accent: Color,
    ) {
        if area.width < 20 || area.height < 5 {
            return;
        }
        let width = ((area.width as u32 * 3 / 5).max(36).min(area.width as u32)) as u16;
        let text_width = width.saturating_sub(4) as usize;
        let lines: Vec<Line> = wrap_text(message, text_width)
            .into_iter()
            .map(|line| Line::from(format!("  {line}")))
            .collect();
        let height = (lines.len() as u16 + 2).clamp(3, area.height.saturating_sub(2));
        let rect = centered(area, width, height);
        let background = dialog_background(self.theme);
        clear_overlay(frame, rect);
        frame.render_widget(
            Block::default().style(Style::default().bg(background)),
            rect,
        );
        let block = Block::default()
            .borders(Borders::ALL)
            .border_set(glyphs::border_set())
            .border_style(Style::default().fg(accent).bg(background))
            .style(Style::default().bg(background))
            .title(Span::styled(
                format!(" {title} "),
                Style::default()
                    .fg(accent)
                    .bg(background)
                    .add_modifier(Modifier::BOLD),
            ))
            .title_bottom(Span::styled(
                hint,
                Style::default()
                    .fg(composer_muted(self.theme))
                    .bg(background),
            ));
        frame.render_widget(
            Paragraph::new(lines).block(block).style(
                Style::default()
                    .fg(composer_text(self.theme))
                    .bg(background),
            ),
            rect,
        );
        repaint_overlay(frame, rect);
    }

    /// One prompt row, with the visual selection reversed.
    pub(super) fn input_line(&self, segment: &crate::tui::editor::Segment) -> Line<'static> {
        if self.input.selection().is_none() {
            return Line::from(segment.text.clone());
        }
        let mut spans: Vec<Span<'static>> = Vec::new();
        let mut run = String::new();
        let mut run_selected = false;
        for (offset, ch) in segment.text.chars().enumerate() {
            let selected = self
                .input
                .is_selected(segment.row, segment.start_col + offset);
            if selected != run_selected && !run.is_empty() {
                spans.push(selection_span(
                    std::mem::take(&mut run),
                    run_selected,
                    self.theme,
                ));
            }
            run_selected = selected;
            run.push(ch);
        }
        if !run.is_empty() {
            spans.push(selection_span(run, run_selected, self.theme));
        }
        Line::from(spans)
    }

    /// Tint alternate rows of the page for palettes that stand for ruled paper.
    /// Only `bg` changes, so glyphs, borders and their colors stay as drawn.
    /// Cells that already carry another fill - a selection, an approval card, a
    /// dialog - are left alone, and the prompt and status bar sit outside
    /// `area` entirely.
    fn paint_page_stripes(&self, frame: &mut Frame, area: Rect) {
        let (Some(stripe), Some(page)) = (self.theme.stripe, self.theme.background) else {
            return;
        };
        if area.is_empty() {
            return;
        }
        let view = frame.area().intersection(area);
        let buffer = frame.buffer_mut();
        for y in view.top()..view.bottom() {
            // Absolute row parity keeps the rules from sliding when the prompt
            // grows or a pane is closed.
            if y % 2 == 0 {
                continue;
            }
            for x in view.left()..view.right() {
                if buffer[(x, y)].bg == page {
                    buffer[(x, y)].bg = stripe;
                }
            }
        }
    }
}

/// Screen rectangle for one image placement inside a pane, or `None` when the
/// image is entirely outside the visible area.
///
/// `line` is the placement's absolute transcript line and `scroll` the first
/// visible line. Draw code and click hit-testing both call this, so a click
/// lands on exactly the cells the graphics protocol painted over: the same
/// column offset, the same scroll subtraction, and the same clip to `area`.
pub(super) fn placement_rect(
    placement: &math_image::Placement,
    line: usize,
    area: Rect,
    scroll: usize,
) -> Option<Rect> {
    // An image anchored above the viewport is not drawn at all, matching the
    // caller's `line >= scroll` visibility check.
    let row = line.checked_sub(scroll)?;
    let rect = Rect {
        x: area.x.saturating_add(placement.column),
        y: area.y.saturating_add(row.min(u16::MAX as usize) as u16),
        width: placement.image.cols,
        height: placement.image.rows,
    }
    .intersection(area);
    (rect.width > 0 && rect.height > 0).then_some(rect)
}

impl App {
    /// The transcript drawing area inside one pane: border cells removed and
    /// the coordinator worker strip subtracted from the top, matching exactly
    /// what [`Self::draw_pane`] hands to `draw_math_images`.
    pub(super) fn transcript_inner(&self, index: usize) -> Option<Rect> {
        let rect = *self.pane_areas.get(index)?;
        if rect.width < 4 || rect.height == 0 {
            return None;
        }
        let borders = match self.effective_layout(rect) {
            PaneLayout::Tabby => {
                let mut borders = Borders::ALL;
                borders.remove(Borders::BOTTOM);
                borders
            }
            PaneLayout::Hacker => Borders::ALL,
            _ => pane_borders(&self.pane_areas, index),
        };
        let strip_rows = self.pane_strip_rows(index);
        let left = rect.x + u16::from(borders.contains(Borders::LEFT));
        let right = rect
            .x
            .saturating_add(rect.width)
            .saturating_sub(u16::from(borders.contains(Borders::RIGHT)));
        let top = rect
            .y
            .saturating_add(u16::from(borders.contains(Borders::TOP)))
            .saturating_add(strip_rows);
        let bottom = rect
            .y
            .saturating_add(rect.height)
            .saturating_sub(u16::from(borders.contains(Borders::BOTTOM)));
        if right <= left || bottom <= top {
            return None;
        }
        Some(Rect {
            x: left,
            y: top,
            width: right - left,
            height: bottom - top,
        })
    }

    /// The visible placement under the cursor, if any, opening the magnified
    /// viewer for it.
    pub(super) fn image_at(&self, index: usize, x: u16, y: u16) -> Option<ImageView> {
        let view = self.views.get(index)?;
        let area = self.transcript_inner(index)?;
        let scroll = view.scroll;
        let history_len = view
            .history_cache
            .as_ref()
            .map(|cache| cache.lines.len())
            .unwrap_or(0);
        let placements = view
            .history_cache
            .as_ref()
            .into_iter()
            .flat_map(|cache| {
                cache
                    .math
                    .iter()
                    .map(|placement| (placement.line, placement))
            })
            .chain(
                view.tail
                    .math
                    .iter()
                    .map(|placement| (history_len + placement.line, placement)),
            );
        for (line, placement) in placements {
            let Some(rect) = placement_rect(placement, line, area, scroll) else {
                continue;
            };
            if x < rect.x
                || x >= rect.x.saturating_add(rect.width)
                || y < rect.y
                || y >= rect.y.saturating_add(rect.height)
            {
                continue;
            }
            let label = match &placement.source {
                math_image::ImageSource::File(path) => path
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .filter(|name| !name.is_empty())
                    .unwrap_or_else(|| "image".to_string()),
                math_image::ImageSource::Remote(url) => url
                    .rsplit('/')
                    .next()
                    .filter(|name| !name.is_empty())
                    .unwrap_or("image")
                    .to_string(),
                _ => "image".to_string(),
            };
            return Some(ImageView {
                session_id: view.session.id.clone(),
                source: placement.source.clone(),
                label,
                rect: Rect::default(),
                magnified: None,
                rendered: false,
            });
        }
        None
    }
}

/// A decorative title glyph plus the one separator cell that follows it.
///
/// The buffer advances a rune by `unicode-width`'s Western reading, but the
/// terminal paints it at the font's width: `◆`, `□`, `•` and `⠋` are
/// east-asian-ambiguous, one cell by that table and two in a CJK font. The
/// separator is what keeps the next element out of the cell the glyph may
/// paint into, whatever width the terminal resolved.
/// One empty-state block: the marker and the wording share the state's style,
/// so a terminal without colour still tells the three states apart.
fn push_empty_state(
    lines: &mut Vec<Line<'static>>,
    state: crate::tui::widgets::blocks::EmptyPane,
    error: Option<Color>,
) {
    let style = state.style(error);
    // Borrowed, not formatted: an empty pane redraws every frame.
    lines.push(Line::from(Span::styled(state.line(), style)));
    let hint = state.hint();
    if !hint.is_empty() {
        lines.push(Line::from(""));
        lines.push(Line::from(hint));
    }
}

fn title_glyph(glyph: &str) -> String {
    format!("{glyph} ")
}

/// Lower the contrast of the box glyphs on the body's outer edges. Unfocused
/// panes need their internal dividers, but the rectangle against the terminal
/// edge is mostly chrome: muting only its box characters keeps session titles,
/// status glyphs and transcript text untouched.
///
/// The focused pane is the exception: its title, top border and right border
/// carry the focus colour even when those edges lie on the terminal boundary.
fn soften_outer_border(frame: &mut Frame, area: Rect, theme: Theme, focused: Option<Rect>) {
    if area.width < 2 || area.height < 2 {
        return;
    }
    let muted = composer_outer_border(theme);
    let top = area.top();
    let bottom = area.bottom().saturating_sub(1);
    let left = area.left();
    let right = area.right().saturating_sub(1);
    let buffer = frame.buffer_mut();

    for x in left..=right {
        soften_border_cell(&mut buffer[(x, top)], muted);
    }
    for y in top..=bottom {
        soften_border_cell(&mut buffer[(left, y)], muted);
        soften_border_cell(&mut buffer[(right, y)], muted);
    }

    let Some(rect) = focused else {
        return;
    };
    let clip = rect.intersection(area);
    if clip.is_empty() {
        return;
    }
    let focus = composer_frame(theme);
    if rect.top() >= clip.top() && rect.top() < clip.bottom() {
        for x in clip.left()..clip.right() {
            soften_border_cell(&mut buffer[(x, rect.top())], focus);
        }
    }
    let right = rect.right().saturating_sub(1);
    if right >= clip.left() && right < clip.right() {
        for y in clip.top()..clip.bottom() {
            soften_border_cell(&mut buffer[(right, y)], focus);
        }
    }
}

fn soften_border_cell(cell: &mut ratatui::buffer::Cell, muted: Color) {
    let is_border = matches!(
        cell.symbol().chars().next(),
        Some(
            '─' | '│'
                | '┌'
                | '┐'
                | '└'
                | '┘'
                | '├'
                | '┤'
                | '┬'
                | '┴'
                | '┼'
                | '━'
                | '┃'
                | '┏'
                | '┓'
                | '┗'
                | '┛'
                | '┣'
                | '┫'
                | '┳'
                | '┻'
                | '╋'
                | '═'
                | '║'
                | '╔'
                | '╗'
                | '╚'
                | '╝'
                | '╠'
                | '╣'
                | '╦'
                | '╩'
                | '╬'
        )
    );
    if is_border {
        cell.fg = muted;
    }
}

/// Retry notice pinned to the foot of a pane.
///
/// It is drawn over the transcript rather than into it: the attempt that failed
/// left nothing worth keeping, and a backoff is transport noise, so the log
/// stays clean. Nothing here is interactive — there is nothing to confirm — but
/// the notice names the failure class, which attempt is next and how long the
/// remaining wait is, then puts the daemon's reason on a row of its own so a
/// long provider message is never squeezed off the end of a shared line.
fn draw_retry_banner(frame: &mut Frame, area: Rect, retry: &RetryBanner, theme: Theme) {
    if area.width < 20 || area.height == 0 {
        return;
    }
    let background = theme.background.or(theme.panel);
    let warn = composer_warn(theme);
    let muted = composer_muted(theme);
    let text = composer_text(theme);

    let wait_glyph = glyphs::pick("⏳", "~");
    let (label, glyph) = match retry.kind.as_str() {
        "rate_limited" => ("rate limited", wait_glyph),
        "quota" => ("quota / credits", wait_glyph),
        "auth" => ("authentication", glyphs::current().failed),
        "context_length" => ("context too long", glyphs::current().failed),
        "empty_response" => ("empty response", glyphs::current().ellipsis),
        "transient" => ("upstream error", glyphs::current().warning),
        _ => ("retrying", glyphs::current().warning),
    };
    // Recovery has no fixed denominator, so show the attempt alone rather than
    // a fraction that would imply a limit the daemon is not enforcing.
    let counter = if retry.max_attempts == 0 {
        format!("attempt {}", retry.attempt)
    } else {
        format!("attempt {}/{}", retry.attempt, retry.max_attempts)
    };
    let wait = retry.remaining();
    // A short bar reads faster than a number alone: the wait has a known start
    // and end, so the filled share says "nearly there" at a glance. Two cells
    // per second, capped so a long outage does not push the reason off screen.
    let cells = (retry.delay.as_secs_f32().ceil() as usize * 2).clamp(4, 16);
    let filled = (retry.progress() * cells as f32).round() as usize;
    let bar = format!(
        "{}{}",
        glyphs::repeat_to(glyphs::current().block_full, filled.min(cells)),
        glyphs::repeat_to(glyphs::current().block_empty, cells.saturating_sub(filled),)
    );
    // The reason takes its own row, so it gets the full width instead of the
    // handful of cells the status line leaves. The row is dropped rather than
    // clipped when the pane is too short to hold both.
    let show_reason = !retry.reason.is_empty() && area.height >= 2;
    let rows = 1 + u16::from(show_reason);
    let rect = Rect {
        x: area.x,
        y: area.y + area.height.saturating_sub(rows),
        width: area.width,
        height: rows,
    };
    let mut lines = vec![Line::from(vec![
        Span::styled(format!(" {glyph} "), Style::default().fg(warn)),
        Span::styled(
            label.to_string(),
            Style::default().fg(warn).add_modifier(Modifier::BOLD),
        ),
        Span::styled(format!(" · {counter}"), Style::default().fg(muted)),
        Span::styled(format!(" {bar}"), Style::default().fg(warn)),
        Span::styled(
            format!(
                " · retrying in {wait:.1}s ({:.1}s)",
                retry.delay.as_secs_f32()
            ),
            Style::default().fg(text),
        ),
    ])];
    if show_reason {
        lines.push(Line::from(Span::styled(
            format!(
                "   {}",
                truncate(&retry.reason.replace('\n', " "), area.width as usize - 3)
            ),
            Style::default().fg(muted),
        )));
    }
    let mut style = Style::default().fg(text);
    if let Some(background) = background {
        style = style.bg(background);
    }
    clear_overlay(frame, rect);
    frame.render_widget(Paragraph::new(lines).style(style), rect);
}

#[cfg(test)]
mod worker_strip_tests {
    use super::*;

    fn worker(id: &str, name: &str, status: SessionStatus, project: Option<&str>) -> Session {
        let mut session = Session::new(id, name.to_string(), "/tmp");
        session.status = status;
        session.project_id = project.map(str::to_string);
        session
    }

    /// Render the app and return the buffer plus the row the strip starts on.
    fn render(app: &mut App, width: u16, height: u16) -> ratatui::buffer::Buffer {
        let backend = ratatui::backend::TestBackend::new(width, height);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        terminal.backend().buffer().clone()
    }

    fn row_text(buffer: &ratatui::buffer::Buffer, y: u16) -> String {
        (0..buffer.area.width)
            .map(|x| buffer[(x, y)].symbol())
            .collect()
    }

    fn coordinator_app(workers: &[Session]) -> App {
        let mut app = App::new(None);
        let mut lead = Session::new("coord0001", "lead", "/tmp");
        lead.role = eix_core::ProjectRole::Coordinator;
        lead.status = SessionStatus::Idle;
        lead.project_id = Some("prj".into());
        app.views.push(SessionView::new(lead, Vec::new()));
        app.focused = 0;
        app.connected = true;
        // The strip reads `sessions`, the daemon's project-wide list.
        app.sessions = workers.to_vec();
        app
    }

    #[test]
    fn two_active_workers_render_two_tiles_in_one_row() {
        let workers = vec![
            worker("aaaaaaaa1111", "alpha", SessionStatus::Running, Some("prj")),
            worker("bbbbbbbb2222", "beta", SessionStatus::Running, Some("prj")),
        ];
        let mut app = coordinator_app(&workers);
        let buffer = render(&mut app, 90, 24);
        // The tile's content sits between its top and bottom border, so find the
        // row carrying the id rather than assuming a fixed offset.
        let content = (0..6)
            .map(|y| row_text(&buffer, y))
            .find(|row| row.contains("aaaaaaaa"))
            .unwrap_or_else(|| {
                let rows: Vec<String> = (0..6).map(|y| row_text(&buffer, y)).collect();
                panic!("no tile content row: {rows:#?}")
            });
        assert!(
            content.contains("bbbbbbbb"),
            "both workers belong on one row: {content:?}"
        );
    }

    #[test]
    fn clicking_a_worker_tile_opens_that_session_in_a_new_pane() {
        let workers = vec![
            worker("aaaaaaaa1111", "alpha", SessionStatus::Running, Some("prj")),
            worker("bbbbbbbb2222", "beta", SessionStatus::Running, Some("prj")),
        ];
        let mut app = coordinator_app(&workers);
        // One draw publishes the tile hit boxes a click resolves against.
        let _ = render(&mut app, 90, 24);
        let (rect, id) = app
            .worker_tile_areas
            .first()
            .cloned()
            .expect("a tile for the running worker");
        assert_eq!(id, "aaaaaaaa1111");

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let click = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: rect.x + 2,
            row: rect.y + 1,
            modifiers: KeyModifiers::NONE,
        };
        app.handle_mouse(click, &tx);

        assert!(matches!(
            app.pending_attach,
            Some(PendingAttach {
                slot: AttachSlot::New,
                ..
            })
        ));
        assert!(matches!(
            rx.try_recv(),
            Ok(Command::Attach(attached)) if attached == "aaaaaaaa1111"
        ));
    }

    #[test]
    fn a_coordinator_with_no_active_workers_keeps_the_old_geometry() {
        let mut app = coordinator_app(&[]);
        let buffer = render(&mut app, 90, 24);
        let text: String = (0..24).map(|y| row_text(&buffer, y)).collect();
        assert!(!text.contains("more"), "no strip expected: {text:?}");
        assert!(
            !text.contains("aaaaaaaa"),
            "nothing to show, nothing drawn: {text:?}"
        );
    }

    #[test]
    fn cjk_worker_names_stay_inside_their_tile() {
        let workers = vec![worker(
            "cccccccc3333",
            "协调者工作",
            SessionStatus::Running,
            Some("prj"),
        )];
        let mut app = coordinator_app(&workers);
        let buffer = render(&mut app, 90, 24);
        let tile_width = app
            .worker_tile_areas
            .first()
            .expect("a tile for the running worker")
            .0
            .width as usize;
        // Find the content row and assert the name never pushes past the
        // closing border: the cell at the tile's last column must be a border,
        // not a name glyph.
        let row = (0..6)
            .map(|y| row_text(&buffer, y))
            .find(|row| row.contains("cccccccc"))
            .unwrap_or_else(|| {
                let rows: Vec<String> = (0..6).map(|y| row_text(&buffer, y)).collect();
                panic!("no CJK tile row: {rows:#?}")
            });
        // `find` returns a byte offset and the border glyphs are multi-byte, so
        // convert to a cell index before comparing columns.
        let cells: Vec<char> = row.chars().collect();
        let id_cell = cells.iter().position(|cell| *cell == 'c').expect("id cell");
        // The opening border is one cell left of the id; the closing border is
        // the last cell of the tile.
        let close = id_cell - 1 + tile_width - 1;
        assert!(
            cells.get(close).is_some_and(|cell| *cell == '│'),
            "the CJK name crossed the tile's right border: {row:?}"
        );
    }

    #[test]
    fn narrow_widths_render_without_panicking() {
        for width in [20u16, 40] {
            let workers = vec![
                worker("aaaaaaaa1111", "alpha", SessionStatus::Running, Some("prj")),
                worker("bbbbbbbb2222", "beta", SessionStatus::Running, Some("prj")),
            ];
            let mut app = coordinator_app(&workers);
            let _ = render(&mut app, width, 24);
        }
    }

    #[test]
    fn overflow_slides_the_strip_instead_of_dropping_workers() {
        let workers: Vec<Session> = (0..9)
            .map(|index| {
                let id = format!("{index:08}xyz");
                worker(&id, "w", SessionStatus::Running, Some("prj"))
            })
            .collect();
        let mut app = coordinator_app(&workers);
        let first = render(&mut app, 90, 24);
        let first_strip: String = (1..6).map(|y| row_text(&first, y)).collect();
        assert!(first_strip.contains("00000000"), "{first_strip:?}");
        assert!(
            !first_strip.contains("00000008"),
            "overflow should hide the tail"
        );

        // The wheel over the strip slides the row one worker at a time.
        let (band, _) = app
            .worker_strip_areas
            .first()
            .cloned()
            .expect("an overflowing strip");
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        app.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: band.x + 1,
                row: band.y + 1,
                modifiers: KeyModifiers::NONE,
            },
            &tx,
        );
        assert_eq!(app.worker_strip_scroll.get("coord0001"), Some(&1));
        let next = render(&mut app, 90, 24);
        let next_strip: String = (1..6).map(|y| row_text(&next, y)).collect();
        assert!(
            !next_strip.contains("00000000"),
            "the row moved: {next_strip:?}"
        );
        assert!(
            next_strip.contains("00000003"),
            "the next worker came into view: {next_strip:?}"
        );
    }

    #[test]
    fn bracket_keys_slide_the_strip_only_when_it_overflows() {
        let many: Vec<Session> = (0..9)
            .map(|index| {
                let id = format!("{index:08}xyz");
                worker(&id, "w", SessionStatus::Running, Some("prj"))
            })
            .collect();
        let mut app = coordinator_app(&many);
        let _ = render(&mut app, 90, 24);
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        app.run_key_action(KeyAction::WorkersNext, &tx);
        assert_eq!(app.worker_strip_scroll.get("coord0001"), Some(&1));
        app.run_key_action(KeyAction::WorkersPrev, &tx);
        assert_eq!(app.worker_strip_scroll.get("coord0001"), None);

        // Two workers fit, so the key is a no-op rather than a blank row.
        let few = vec![
            worker("aaaaaaaa1111", "alpha", SessionStatus::Running, Some("prj")),
            worker("bbbbbbbb2222", "beta", SessionStatus::Running, Some("prj")),
        ];
        let mut app = coordinator_app(&few);
        let _ = render(&mut app, 90, 24);
        app.run_key_action(KeyAction::WorkersNext, &tx);
        assert_eq!(app.worker_strip_scroll.get("coord0001"), None);
    }

    #[test]
    fn a_worker_tile_shows_its_current_step_and_keeps_the_pane_title() {
        let workers = vec![worker(
            "aaaaaaaa1111",
            "alpha",
            SessionStatus::Running,
            Some("prj"),
        )];
        let mut app = coordinator_app(&workers);
        let mut activity = WorkerActivity::default();
        activity.start_call("call-1".into(), "apply_patch src/lib.rs".into());
        app.worker_activity.insert("aaaaaaaa1111".into(), activity);
        let buffer = render(&mut app, 90, 24);
        let (tile, _) = app.worker_tile_areas.first().cloned().expect("a tile");
        assert_eq!(
            tile.height,
            crate::tui::widgets::blocks::TILE_HEIGHT,
            "the tile carries four content rows plus its borders"
        );
        assert_eq!(tile.height, 6);
        let strip: String = (1..7).map(|y| row_text(&buffer, y)).collect();
        assert!(
            strip.contains("apply_patch src/lib.rs"),
            "the tile hides the running step: {strip:?}"
        );
        // The strip is reserved inside the frame, so the coordinator title is
        // still on the border above it.
        assert!(
            row_text(&buffer, 0).contains("lead"),
            "{:?}",
            row_text(&buffer, 0)
        );
    }

    #[test]
    fn moving_over_a_tile_marks_it_for_the_hover_border() {
        let workers = vec![worker(
            "aaaaaaaa1111",
            "alpha",
            SessionStatus::Running,
            Some("prj"),
        )];
        let mut app = coordinator_app(&workers);
        let _ = render(&mut app, 90, 24);
        let (rect, id) = app.worker_tile_areas.first().cloned().expect("a tile");
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        app.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Moved,
                column: rect.x + 2,
                row: rect.y + 1,
                modifiers: KeyModifiers::NONE,
            },
            &tx,
        );
        assert_eq!(app.worker_tile_hover.as_deref(), Some(id.as_str()));
    }

    #[test]
    fn a_worker_tile_shows_recent_steps_and_the_thinking_tail() {
        let workers = vec![worker(
            "aaaaaaaa1111",
            "alpha",
            SessionStatus::Running,
            Some("prj"),
        )];
        let mut app = coordinator_app(&workers);
        let mut activity = WorkerActivity::default();
        activity.start_call("call-1".into(), "rg parse_ crates".into());
        activity.finish_call("call-1", true);
        activity.push_thinking(&"I should read the parser next, then patch it. ".repeat(20));
        app.worker_activity.insert("aaaaaaaa1111".into(), activity);
        let buffer = render(&mut app, 90, 24);
        let strip: String = (1..7).map(|y| row_text(&buffer, y)).collect();
        // The tile keeps the finished call and the reasoning that follows it,
        // instead of collapsing to one activity line.
        assert!(strip.contains("rg parse_ crates"), "{strip:?}");
        assert!(strip.contains("done"), "{strip:?}");
        assert!(strip.contains("thinking:"), "{strip:?}");
        assert!(strip.contains("read the parser"), "{strip:?}");
    }

    #[test]
    fn clicking_a_worker_tile_toggles_its_pane() {
        let workers = vec![worker(
            "aaaaaaaa1111",
            "alpha",
            SessionStatus::Running,
            Some("prj"),
        )];
        let mut app = coordinator_app(&workers);
        app.views
            .push(SessionView::new(workers[0].clone(), Vec::new()));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let _ = render(&mut app, 90, 24);
        let (rect, id) = app.worker_tile_areas.first().cloned().expect("a tile");
        assert_eq!(app.views.len(), 2, "the worker starts open");
        app.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: rect.x + 1,
                row: rect.y + 1,
                modifiers: KeyModifiers::NONE,
            },
            &tx,
        );
        assert_eq!(
            app.views.len(),
            1,
            "the second click closes the worker pane"
        );
        assert_eq!(app.views[0].session.id, "coord0001");
        assert!(rx.try_recv().is_err(), "closing must not attach anything");

        // The next click opens it again as a new pane.
        let _ = render(&mut app, 90, 24);
        let (rect, _) = app.worker_tile_areas.first().cloned().expect("a tile");
        app.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: rect.x + 1,
                row: rect.y + 1,
                modifiers: KeyModifiers::NONE,
            },
            &tx,
        );
        assert_eq!(
            app.pending_attach
                .as_ref()
                .map(|pending| pending.session_id.as_str()),
            Some(id.as_str())
        );
        assert!(matches!(rx.try_recv(), Ok(Command::Attach(session)) if session == id));
    }

    #[test]
    fn a_non_coordinator_pane_has_no_strip() {
        let workers = vec![worker(
            "aaaaaaaa1111",
            "alpha",
            SessionStatus::Running,
            Some("prj"),
        )];
        let mut app = App::new(None);
        app.views.push(SessionView::new(
            worker("plain0001", "plain", SessionStatus::Running, Some("prj")),
            Vec::new(),
        ));
        app.focused = 0;
        app.connected = true;
        app.sessions = workers;
        let buffer = render(&mut app, 90, 24);
        let text: String = (0..24).map(|y| row_text(&buffer, y)).collect();
        assert!(!text.contains("aaaaaaaa"), "only coordinators show workers");
    }

    #[test]
    fn the_strip_only_counts_sessions_with_live_work() {
        let workers = vec![
            worker("busy0000111", "busy", SessionStatus::Running, Some("prj")),
            worker("idle0000222", "idle", SessionStatus::Idle, Some("prj")),
            worker(
                "other000333",
                "other",
                SessionStatus::Running,
                Some("other-prj"),
            ),
        ];
        let app = coordinator_app(&workers);
        let tiles = app.active_worker_tiles(Some("prj"));
        assert_eq!(
            tiles.len(),
            1,
            "only the live worker of this project: {tiles:?}"
        );
        assert_eq!(tiles[0].id, "busy0000");
        assert_eq!(tiles[0].running, 1);
    }

    fn tile_border_color(buffer: &ratatui::buffer::Buffer, rect: Rect) -> Color {
        buffer[(rect.x, rect.y)].fg
    }

    fn tile_title(buffer: &ratatui::buffer::Buffer, rect: Rect) -> String {
        (rect.x + 1..rect.x + rect.width - 1)
            .map(|x| buffer[(x, rect.y + 1)].symbol())
            .collect()
    }

    fn two_running_workers() -> Vec<Session> {
        vec![
            worker("aaaaaaaa1111", "alpha", SessionStatus::Running, Some("prj")),
            worker("bbbbbbbb2222", "beta", SessionStatus::Running, Some("prj")),
        ]
    }

    #[test]
    fn a_popped_worker_tile_has_the_success_border_and_marker() {
        let workers = two_running_workers();
        let mut app = coordinator_app(&workers);
        let buffer = render(&mut app, 90, 24);
        let areas = app.worker_tile_areas.clone();
        assert_eq!(areas.len(), 2);
        // Both running and unpopped: the accent border, no marker.
        assert_eq!(
            tile_border_color(&buffer, areas[0].0),
            composer_accent(app.theme)
        );
        assert!(!tile_title(&buffer, areas[0].0).contains(WORKER_POPPED_MARK));

        // Pop the first worker: a pane for its session exists.
        app.views
            .push(SessionView::new(workers[0].clone(), Vec::new()));
        let buffer = render(&mut app, 90, 24);
        let areas = app.worker_tile_areas.clone();
        let popped = tile_border_color(&buffer, areas[0].0);
        let unpopped = tile_border_color(&buffer, areas[1].0);
        assert_eq!(popped, composer_success(app.theme));
        assert_eq!(popped, Color::Rgb(126, 199, 149));
        assert_ne!(popped, unpopped, "popped and unpopped borders must differ");
        assert_eq!(unpopped, Color::Reset);
        assert!(
            tile_title(&buffer, areas[0].0).starts_with(&format!("{WORKER_POPPED_MARK} ")),
            "popped tile lacks the marker: {:?}",
            tile_title(&buffer, areas[0].0)
        );
        assert!(
            !tile_title(&buffer, areas[1].0).contains(WORKER_POPPED_MARK),
            "unpopped tile gained the marker: {:?}",
            tile_title(&buffer, areas[1].0)
        );
    }

    #[test]
    fn collapsing_a_popped_tile_restores_its_border_and_drops_the_marker() {
        let workers = two_running_workers();
        let mut app = coordinator_app(&workers);
        app.views
            .push(SessionView::new(workers[0].clone(), Vec::new()));
        let buffer = render(&mut app, 90, 24);
        let (rect, id) = app.worker_tile_areas[0].clone();
        assert_eq!(id, "aaaaaaaa1111");
        assert_eq!(
            tile_border_color(&buffer, rect),
            composer_success(app.theme)
        );

        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        app.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: rect.x + 1,
                row: rect.y + 1,
                modifiers: KeyModifiers::NONE,
            },
            &tx,
        );
        assert!(app.open_session("aaaaaaaa1111").is_none());
        let buffer = render(&mut app, 90, 24);
        let (rect, _) = app.worker_tile_areas[0].clone();
        assert_eq!(
            tile_border_color(&buffer, rect),
            composer_accent(app.theme),
            "collapsing must restore the unpopped border"
        );
        assert!(!tile_title(&buffer, rect).contains(WORKER_POPPED_MARK));
    }

    #[test]
    fn both_popped_workers_are_highlighted_and_one_popped_leaves_the_other_plain() {
        let workers = two_running_workers();
        let mut app = coordinator_app(&workers);
        app.views
            .push(SessionView::new(workers[0].clone(), Vec::new()));
        let buffer = render(&mut app, 90, 24);
        let areas = app.worker_tile_areas.clone();
        assert_eq!(
            tile_border_color(&buffer, areas[0].0),
            composer_success(app.theme)
        );
        assert_ne!(
            tile_border_color(&buffer, areas[1].0),
            composer_success(app.theme)
        );

        app.views
            .push(SessionView::new(workers[1].clone(), Vec::new()));
        let buffer = render(&mut app, 90, 24);
        let areas = app.worker_tile_areas.clone();
        assert_eq!(
            tile_border_color(&buffer, areas[0].0),
            composer_success(app.theme)
        );
        assert_eq!(
            tile_border_color(&buffer, areas[1].0),
            composer_success(app.theme)
        );
        assert!(tile_title(&buffer, areas[0].0).contains(WORKER_POPPED_MARK));
        assert!(tile_title(&buffer, areas[1].0).contains(WORKER_POPPED_MARK));
    }

    #[test]
    fn the_popped_marker_is_one_cell_and_survives_plain_colour() {
        assert_eq!(WORKER_POPPED_MARK, "*");
        assert_eq!(glyphs::width(WORKER_POPPED_MARK), 1);
        assert_eq!(
            glyphs::with_ambiguous_wide(true, || glyphs::width(WORKER_POPPED_MARK)),
            1,
            "the marker must stay one cell on a CJK-width terminal"
        );

        let workers = two_running_workers();
        let mut app = coordinator_app(&workers);
        app.views
            .push(SessionView::new(workers[0].clone(), Vec::new()));
        let buffer = crate::tui::theme::with_depth(crate::tui::theme::Depth::Plain, || {
            render(&mut app, 90, 24)
        });
        let areas = app.worker_tile_areas.clone();
        assert!(
            tile_title(&buffer, areas[0].0).starts_with(&format!("{WORKER_POPPED_MARK} ")),
            "Plain depth dropped the marker: {:?}",
            tile_title(&buffer, areas[0].0)
        );
        assert!(!tile_title(&buffer, areas[1].0).contains(WORKER_POPPED_MARK));
    }

    #[test]
    fn a_popped_tile_stays_distinct_while_hovered_or_waiting_on_attention() {
        let workers = two_running_workers();
        let mut app = coordinator_app(&workers);
        // Both tiles carry attention: a pending approval for each session.
        for id in ["aaaaaaaa1111", "bbbbbbbb2222"] {
            app.approvals.insert(
                id.to_string(),
                PendingApproval {
                    kind: PendingKind::Tool,
                    approval_id: "a1".to_string(),
                    call_id: "c1".to_string(),
                    tool: "exec_command".to_string(),
                    summary: "$ ls".to_string(),
                    diff: None,
                    path: None,
                    hunks: Vec::new(),
                    selected: Vec::new(),
                    cursor: 0,
                    diagnostics: Vec::new(),
                },
            );
        }
        app.views
            .push(SessionView::new(workers[0].clone(), Vec::new()));
        // Hover the unpopped tile: its border stays the focus colour.
        app.worker_tile_hover = Some("bbbbbbbb2222".to_string());
        let buffer = render(&mut app, 90, 24);
        let areas = app.worker_tile_areas.clone();
        let popped = tile_border_color(&buffer, areas[0].0);
        let hovered_unpopped = tile_border_color(&buffer, areas[1].0);
        assert_eq!(popped, composer_success(app.theme));
        assert_eq!(hovered_unpopped, composer_focus(app.theme));
        assert_ne!(popped, hovered_unpopped);

        // Attention alone: the unpopped warning colour differs from popped.
        app.worker_tile_hover = None;
        let buffer = render(&mut app, 90, 24);
        let areas = app.worker_tile_areas.clone();
        assert_eq!(
            tile_border_color(&buffer, areas[0].0),
            composer_success(app.theme)
        );
        assert_eq!(
            tile_border_color(&buffer, areas[1].0),
            composer_warn(app.theme)
        );
        assert_ne!(
            tile_border_color(&buffer, areas[0].0),
            tile_border_color(&buffer, areas[1].0)
        );
    }
}

#[cfg(test)]
mod empty_state_tests {
    use super::*;
    use crate::tui::widgets::blocks::EmptyPane;

    fn render(app: &mut App, width: u16, height: u16) -> String {
        let backend = ratatui::backend::TestBackend::new(width, height);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let buffer = terminal.backend().buffer();
        let mut out = String::new();
        for y in 0..buffer.area.height {
            for x in 0..buffer.area.width {
                out.push_str(buffer[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    fn buffer(app: &mut App, width: u16, height: u16) -> ratatui::buffer::Buffer {
        let backend = ratatui::backend::TestBackend::new(width, height);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        terminal.backend().buffer().clone()
    }

    #[test]
    fn an_empty_session_pane_shows_its_marker_and_wording() {
        let mut app = App::new(None);
        app.initialized = true;
        let text = render(&mut app, 80, 20);
        assert!(text.contains(EmptyPane::NewSession.line()), "{text}");
        assert!(text.contains("○"), "the marker reaches the buffer: {text}");
        assert!(text.contains("no sessions yet"), "{text}");
        assert!(text.contains("press n to create one"), "{text}");
    }

    #[test]
    fn loading_and_failed_states_read_differently() {
        let mut loading = App::new(None);
        loading.initialized = true;
        // A pending attach implies the list is already known; without one the
        // "no sessions yet" branch answers first, which is what the daemon
        // list would have settled before the attach went out.
        loading.sessions = vec![Session::new("s1", "one", "/tmp")];
        loading.pending_attach = Some(PendingAttach {
            session_id: "s1".into(),
            slot: AttachSlot::New,
        });
        let loading_text = render(&mut loading, 80, 20);

        let mut failed = App::new(None);
        failed.initialized = true;
        failed.error = Some("boom".into());
        let failed_text = render(&mut failed, 80, 20);

        assert_ne!(
            EmptyPane::Loading.line(),
            EmptyPane::Failed.line(),
            "the two states must not share a sentence"
        );
        assert!(loading_text.contains("loading session…"), "{loading_text}");
        assert!(
            failed_text.contains("could not load the session"),
            "{failed_text}"
        );
        assert!(failed_text.contains('!'), "failure keeps a non-colour cue");
        assert!(
            failed_text.contains("press p to pick another one"),
            "{failed_text}"
        );
        assert_ne!(loading_text, failed_text);
    }

    /// Two panes, focus on the first: the second body is dimmed, the first is
    /// not, and the unfocused pane keeps the body's measure indent.
    #[test]
    fn an_unfocused_pane_body_is_dimmed_and_keeps_its_layout() {
        let mut app = App::new(None);
        for id in ["s1", "s2"] {
            let events = vec![SessionEvent::new(
                id,
                1,
                EventKind::AssistantMessage,
                serde_json::json!({"text": "answer from the agent", "model": "test"}),
            )];
            app.views.push(SessionView::new(
                Session::new(id, format!("session {id}"), "/tmp"),
                events,
            ));
        }
        app.focused = 0;
        app.connected = true;
        let buffer = buffer(&mut app, 100, 30);
        assert_eq!(app.pane_areas.len(), 2, "both panes were laid out");

        let sample = |rect: Rect| -> ratatui::buffer::Cell {
            // One row in from the top border, one column in from the left.
            buffer[(rect.x + 1, rect.y + 1)].clone()
        };
        let focused_cell = sample(app.pane_areas[0]);
        let idle_cell = sample(app.pane_areas[1]);

        assert!(
            idle_cell.modifier.contains(Modifier::DIM),
            "an unfocused body must be suppressed: {:?}",
            idle_cell.modifier
        );
        assert!(
            !focused_cell.modifier.contains(Modifier::DIM),
            "the focused body keeps full contrast: {:?}",
            focused_cell.modifier
        );

        let text: String = (0..buffer.area.height)
            .flat_map(|y| (0..buffer.area.width).map(move |x| (x, y)))
            .map(|(x, y)| buffer[(x, y)].symbol().to_string())
            .collect();
        assert_eq!(
            text.matches("answer from the agent").count(),
            2,
            "both panes keep the dimmed body visible: {text}"
        );
    }
}

#[cfg(test)]
mod placement_rect_tests {
    use super::*;

    #[cfg(not(target_os = "android"))]
    fn test_image(cols: u16, rows: u16) -> math_image::MathImage {
        let picker = ratatui_image::picker::Picker::halfblocks();
        let decoded = image::DynamicImage::new_rgba8(u32::from(cols) * 10, u32::from(rows) * 20);
        let protocol = picker
            .new_protocol(
                decoded,
                ratatui::layout::Size::new(cols, rows),
                ratatui_image::Resize::Fit(None),
            )
            .expect("protocol");
        math_image::MathImage {
            protocol: std::sync::Arc::new(protocol),
            cols,
            rows,
        }
    }

    #[cfg(target_os = "android")]
    fn test_image(cols: u16, rows: u16) -> math_image::MathImage {
        math_image::MathImage { cols, rows }
    }

    fn placement(line: usize, column: u16, cols: u16, rows: u16) -> math_image::Placement {
        math_image::Placement {
            line,
            column,
            image: test_image(cols, rows),
            source: math_image::ImageSource::None,
        }
    }

    /// A placement on the first line lands at the pane origin plus its column.
    #[test]
    fn placement_rect_maps_the_anchor_without_scroll() {
        let area = Rect::new(5, 10, 80, 24);
        let rect = placement_rect(&placement(0, 3, 20, 6), 0, area, 0).expect("visible");
        assert_eq!(rect, Rect::new(8, 10, 20, 6));
    }

    /// Scrolling subtracts the first visible line from the anchor row.
    #[test]
    fn placement_rect_subtracts_the_scroll_offset() {
        let area = Rect::new(5, 10, 80, 24);
        let rect = placement_rect(&placement(30, 3, 20, 6), 30, area, 28).expect("visible");
        assert_eq!(rect, Rect::new(8, 12, 20, 6));
        let top = placement_rect(&placement(30, 3, 20, 6), 30, area, 30).expect("visible");
        assert_eq!(top, Rect::new(8, 10, 20, 6));
    }

    /// An image hanging off the bottom or right edge is clipped to the pane.
    #[test]
    fn placement_rect_clips_to_the_pane() {
        let area = Rect::new(5, 10, 80, 24);
        // Row 22 of a 24-row pane: six rows only leave two visible.
        let bottom =
            placement_rect(&placement(42, 3, 20, 6), 42, area, 20).expect("partly visible");
        assert_eq!(bottom, Rect::new(8, 32, 20, 2));
        // Column 70 is inside, but 20 columns run past the right edge.
        let right = placement_rect(&placement(0, 70, 20, 6), 0, area, 0).expect("partly visible");
        assert_eq!(right, Rect::new(75, 10, 10, 6));
    }

    /// Anything wholly above, below or right of the pane is dropped.
    #[test]
    fn placement_rect_returns_none_outside_the_pane() {
        let area = Rect::new(5, 10, 80, 24);
        assert_eq!(
            placement_rect(&placement(10, 3, 20, 6), 10, area, 30),
            None,
            "anchored above the scroll window"
        );
        assert_eq!(
            placement_rect(&placement(100, 3, 20, 6), 100, area, 0),
            None,
            "below the pane bottom"
        );
        assert_eq!(
            placement_rect(&placement(0, 200, 20, 6), 0, area, 0),
            None,
            "right of the pane"
        );
    }

    /// The popup opens a placement through the public `math_image` path.
    #[test]
    fn image_source_is_reachable_through_the_math_image_module() {
        let source: math_image::ImageSource = math_image::ImageSource::from_dest("diagram.png");
        assert_eq!(
            source,
            math_image::ImageSource::File(std::path::PathBuf::from("diagram.png"))
        );
        assert_eq!(
            math_image::ImageSource::from_dest("data:image/png;base64,AA=="),
            math_image::ImageSource::DataUri("data:image/png;base64,AA==".into())
        );
    }
}
