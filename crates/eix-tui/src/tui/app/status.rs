//! Toast queue and status bar rendering.

use super::*;

impl App {
    /// Turn a changed app status into a notification only when it reports a
    /// failure that is not already visible in a dialog or overlay. Most call
    /// sites assign `status` directly, so observing it at draw time keeps the
    /// rule in one place.
    pub(super) fn sync_status_toast(&mut self) {
        if self.status == self.last_seen_status {
            return;
        }
        self.last_seen_status.clone_from(&self.status);
        if !status_needs_warning(&self.status) || self.status_warning_is_redundant() {
            return;
        }
        self.push_toast(
            self.status.clone(),
            ToastTone::Warning,
            WARNING_TOAST_DISPLAY,
        );
    }

    /// Live dictation waveform. The microphone can be open on a silent room, and
    /// a level meter in the status bar is easy to miss, so the popup shows the
    /// last two seconds: a flat line means nothing reaches the speech gate, and
    /// a moving trace confirms the words are being heard.
    pub(super) fn draw_voice_wave(&self, frame: &mut Frame, area: Rect, prompt: Rect) {
        let Some(level) = self.voice else {
            return;
        };
        if area.width < 28 || area.height < 9 {
            return;
        }
        let width = ((area.width as u32 * 2 / 5) as u16).clamp(28, 56);
        let height = 7;
        // Sit directly above the prompt box so neither the draft nor its border
        // is covered while the user watches the trace; on a short terminal it
        // slides up instead of being clipped at the bottom.
        let y = prompt.y.saturating_sub(height).max(area.y);
        let rect = Rect {
            x: area.x + area.width.saturating_sub(width) / 2,
            y,
            width,
            height: height.min(area.bottom().saturating_sub(y)),
        };
        let background = dialog_background(self.theme);
        let accent = composer_accent(self.theme);
        let muted = composer_muted(self.theme);

        let rows = height.saturating_sub(2) as usize;
        let middle = rows / 2;
        let columns = width.saturating_sub(2) as usize;
        // Oldest sample first, newest at the right edge. Empty history draws
        // flat, which is the truthful reading for a microphone that just opened.
        let samples: Vec<f32> = self
            .voice_wave
            .iter()
            .rev()
            .take(columns)
            .copied()
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        let pad = columns.saturating_sub(samples.len());
        let mut lines: Vec<Line<'static>> = Vec::with_capacity(rows);
        for row in 0..rows {
            let mut spans: Vec<Span<'static>> = Vec::with_capacity(columns);
            for column in 0..columns {
                let sample = column.checked_sub(pad).and_then(|index| samples.get(index));
                let filled = sample.is_some_and(|sample| {
                    let bars = (sample * middle as f32).round() as usize;
                    let distance = row.abs_diff(middle);
                    distance <= bars
                });
                let text = if filled { "█" } else { " " };
                let color = match sample {
                    // Louder samples brighten, so a hot input is obvious at a
                    // glance without a legend.
                    Some(sample) if filled && *sample > 0.6 => accent,
                    Some(_) if filled => muted,
                    _ => muted,
                };
                spans.push(Span::styled(
                    text,
                    Style::default().fg(color).bg(background),
                ));
            }
            lines.push(Line::from(spans));
        }

        // The current level is summarised in the title: the waveform scrolls, so
        // the rightmost column alone is hard to read at a glance.
        let percent = (level * 100.0).round().clamp(0.0, 100.0) as u32;
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(accent).bg(background))
            .style(Style::default().bg(background))
            .title(Span::styled(
                format!(" dictating · mic {percent}% "),
                Style::default()
                    .fg(accent)
                    .bg(background)
                    .add_modifier(Modifier::BOLD),
            ))
            .title_bottom(Span::styled(
                // Only a key-started dictation ends on release; `/voice` opened
                // the microphone with nothing to let go, so pointing at the key
                // would leave the user holding a key that does not exist.
                if self.voice_hold {
                    " release to stop "
                } else {
                    " /voice off to stop "
                },
                Style::default().fg(muted).bg(background),
            ));
        frame.render_widget(Clear, rect);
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

    /// Some failures are already explained by the surface that caused them.
    /// Do not repeat them as a toast while that surface is still open.
    pub(super) fn status_warning_is_redundant(&self) -> bool {
        self.error.is_some()
            || self.picker.is_some()
            || self.help
            || self.diff_view.is_some()
            || self.process_view.is_some()
            || self.btw.is_some()
            || self.reason_prompt.is_some()
    }

    pub(super) fn push_toast(&mut self, text: String, tone: ToastTone, duration: Duration) {
        let text = text
            .trim()
            .replace(['\n', '\r', '\t'], " ")
            .trim()
            .to_string();
        if text.is_empty() {
            return;
        }
        let now = Instant::now();
        // Repeating a message refreshes it and moves it back to the top instead
        // of stacking identical rows.
        self.toasts.retain(|toast| toast.text != text);
        self.toasts.push(Toast {
            text,
            tone,
            expires_at: now + duration.min(MAX_TOAST_DISPLAY),
        });
        if self.toasts.len() > MAX_TOASTS {
            self.toasts.remove(0);
        }
    }

    /// Drop records independently; there is no minimum display time and no
    /// waiting queue, so new messages are visible immediately.
    pub(super) fn expire_toasts(&mut self, now: Instant) {
        self.toasts.retain(|toast| now < toast.expires_at);
    }

    /// Notifications stack in the top-right corner, newest first, floating
    /// above panes and dialogs. Each row can have a different width.
    pub(super) fn draw_toasts(&self, frame: &mut Frame, area: Rect) {
        if area.width < 2 || area.height < 2 {
            return;
        }
        let available = area.width.saturating_sub(2);
        let rows = area.height.saturating_sub(1) as usize;
        for (row, toast) in self.toasts.iter().rev().take(rows).enumerate() {
            let text = truncate(&format!(" {} ", toast.text), available as usize);
            let width = text.width() as u16;
            if width == 0 {
                continue;
            }
            let rect = Rect {
                x: area.x + area.width - width - 1,
                y: area.y + 1 + row as u16,
                width,
                height: 1,
            };
            let color = match toast.tone {
                ToastTone::Success => composer_success(self.theme),
                ToastTone::Warning => composer_warn(self.theme),
            };
            frame.render_widget(Clear, rect);
            frame.render_widget(
                Paragraph::new(text).alignment(Alignment::Right).style(
                    Style::default()
                        .fg(badge_text_color(color))
                        .bg(color)
                        .add_modifier(Modifier::BOLD),
                ),
                rect,
            );
        }
    }

    pub(super) fn draw_input(
        &mut self,
        frame: &mut Frame,
        area: Rect,
        mut layout: crate::tui::editor::Layout,
    ) {
        let focused = self.focus == Focus::Input;
        let panel = composer_background(self.theme);
        let text = composer_text(self.theme);
        let muted = composer_muted(self.theme);
        let warn = composer_warn(self.theme);
        let border_color = composer_input_border(self.theme, focused);

        // Deny reasons render in their own dialog that takes over this slot;
        // the caller skips this prompt entirely while that editor is open, so
        // the two can never overlap.
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(border_color).bg(panel))
            .style(Style::default().bg(panel))
            .padding(Padding::new(1, 1, 0, 0));

        // One cell of left padding keeps the text close to the border; one
        // cell on the right mirrors it.
        let inner_width = area.width.saturating_sub(4).max(1) as usize;
        let inner_height = area.height.saturating_sub(2).max(1) as usize;
        // The hypothesis needs one row of its own, so the draft gives one up
        // while it is showing instead of scrolling the preview out of sight.
        let preview = self.voice_preview.clone();
        let preview_rows = usize::from(preview.is_some());
        // Attachments keep a strip of their own under the draft: a placeholder
        // line always, plus rows for a thumbnail when the terminal can paint
        // one. The caller sized the box with the same numbers.
        let strip = attachment_rows(&self.pending_images).min(inner_height.saturating_sub(1));
        let text_rows = inner_height.saturating_sub(strip).max(1);
        let draft_rows = text_rows.saturating_sub(preview_rows).max(1);
        self.input.fit(&mut layout, draft_rows);
        let mut lines: Vec<Line> = layout
            .segments
            .iter()
            .skip(layout.offset)
            .take(draft_rows)
            .map(|segment| self.input_line(segment))
            .collect();
        // A live hypothesis is shown, not inserted: it may still be revised, so
        // writing it into the draft would leave duplicates behind. The agreed
        // prefix is painted as normal text and the tail dimmer.
        if let Some((preview, stable)) = &preview {
            lines.push(Line::from(vec![
                Span::styled(preview[..*stable].to_string(), Style::default().fg(text)),
                Span::styled(preview[*stable..].to_string(), Style::default().fg(muted)),
            ]));
        }
        frame.render_widget(block, area);
        let inner = Rect {
            x: area.x.saturating_add(2),
            y: area.y.saturating_add(1),
            width: area.width.saturating_sub(4),
            height: area.height.saturating_sub(2),
        };
        // The preview is appended to the draft lines, so the paragraph must
        // keep a row for it instead of clipping it inside the draft area.
        let draft_area = Rect {
            height: (draft_rows + preview_rows)
                .min(text_rows)
                .min(inner.height as usize) as u16,
            ..inner
        };
        frame.render_widget(
            Paragraph::new(lines).style(Style::default().fg(text).bg(panel)),
            draft_area,
        );
        if strip > 0 {
            let strip_area = Rect {
                y: inner.y.saturating_add(draft_area.height),
                height: (strip as u16).min(inner.height.saturating_sub(draft_area.height)),
                ..inner
            };
            let label = attachment_label(&self.pending_images, strip_area.width as usize);
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    label,
                    Style::default().fg(warn).bg(panel),
                ))),
                Rect {
                    height: 1,
                    ..strip_area
                },
            );
            // The placeholder above already names the file, so a terminal
            // without a graphics protocol loses nothing.
            if strip_area.height > 1 && crate::tui::math_image::enabled() {
                if let Some(path) = self.pending_images.first() {
                    let slot = Rect {
                        y: strip_area.y.saturating_add(1),
                        height: strip_area.height.saturating_sub(1),
                        ..strip_area
                    };
                    if let Some(image) = crate::tui::math_image::render_file(
                        std::path::Path::new(path),
                        None,
                        Some(slot.width),
                        Some(slot.height),
                    ) {
                        let rect = Rect {
                            width: image.cols.min(slot.width),
                            height: image.rows.min(slot.height),
                            ..slot
                        };
                        if !rect.is_empty() {
                            frame.render_widget(
                                ratatui_image::Image::new(&image.protocol).allow_clipping(true),
                                rect,
                            );
                            // The protocol paints escape sequences over the
                            // cells; keep them in the diff so a redraw does not
                            // leave a blank hole where the thumbnail was.
                            repaint_overlay(frame, rect);
                        }
                    }
                }
            }
        }

        // The error dialog covers the prompt; don't leave a blinking input
        // cursor on top of it. The reason dialog owns the cursor while open.
        if focused
            && preview.is_none()
            && self.error.is_none()
            && self.cmdline.is_none()
            && self.reason_prompt.is_none()
        {
            let x = area.x + 2 + layout.cursor_col.min(inner_width.saturating_sub(1)) as u16;
            let row = layout
                .cursor_line
                .saturating_sub(layout.offset)
                .min(draft_rows.saturating_sub(1));
            let y = area.y + 1 + row as u16;
            frame.set_cursor_position((x, y));
        }
    }

    /// Primary statusline: Vim mode, agent mode, execution status,
    /// model/provider and reasoning variant. The workspace (cwd + branch) is
    /// right-aligned.
    pub(super) fn status_bar_left(&self) -> Line<'static> {
        let theme = self.theme;
        let panel = composer_background(theme);
        let muted = composer_muted(theme);
        let warn = composer_warn(theme);
        let active = self.focus == Focus::Input;
        let input_mode = if active {
            self.input.mode()
        } else {
            Mode::Normal
        };
        let cmdline = self.cmdline.is_some();
        let mode_label = if cmdline {
            "C"
        } else {
            input_mode.short_label()
        };
        let mode_style = if cmdline {
            composer_mode_style(Mode::Normal, true, theme)
        } else {
            composer_mode_style(input_mode, active, theme)
        };
        let session = self.status_session();
        let session_mode = session.map(|session| session.mode).unwrap_or_default();
        let session_mode_label = session_mode.label();
        let mode_color = session_mode_color(session_mode, theme);
        let mut spans = vec![
            Span::styled(format!(" {mode_label} "), mode_style),
            Span::styled("· ", Style::default().fg(muted).bg(panel)),
            Span::styled(
                format!("{session_mode_label:<width$}", width = SESSION_MODE_WIDTH),
                Style::default()
                    .fg(mode_color)
                    .bg(panel)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" · ", Style::default().fg(muted).bg(panel)),
        ];
        if let Some(session) = session {
            let (status, status_color) = if self.connected {
                (
                    self.status_glyph(session.status),
                    // The statusline only shows the focused session, so a
                    // finished turn there has been seen: green, not orange.
                    status_icon_color(session.status, false, theme),
                )
            } else {
                ("offline".to_string(), composer_danger(theme))
            };
            spans.push(Span::styled(
                status,
                Style::default().fg(status_color).bg(panel),
            ));

            if !self.plugin_failed.is_empty() || !self.plugin_degraded.is_empty() {
                let (text, color) = if !self.plugin_failed.is_empty() {
                    (
                        format!("{} plugin failed", self.plugin_failed.len()),
                        composer_danger(theme),
                    )
                } else {
                    (
                        format!("{} plugin degraded", self.plugin_degraded.len()),
                        warn,
                    )
                };
                spans.push(Span::styled(" · ", Style::default().fg(muted).bg(panel)));
                spans.push(Span::styled(
                    format!("⚠ {text}"),
                    Style::default()
                        .fg(color)
                        .bg(panel)
                        .add_modifier(Modifier::BOLD),
                ));
            }

            let (model, provider, variant) = self.model_header_parts();
            let model = short_model(&model);
            if model != "-" && !model.is_empty() {
                spans.push(Span::styled(" · ", Style::default().fg(muted).bg(panel)));
                spans.push(Span::styled(
                    model.to_string(),
                    Style::default().fg(muted).bg(panel),
                ));
                if !provider.is_empty() {
                    spans.push(Span::styled(" · ", Style::default().fg(muted).bg(panel)));
                    spans.push(Span::styled(
                        provider,
                        Style::default()
                            .fg(muted)
                            .bg(panel)
                            .add_modifier(Modifier::DIM),
                    ));
                }
                if let Some(variant) = variant {
                    spans.push(Span::styled(" · ", Style::default().fg(muted).bg(panel)));
                    spans.push(Span::styled(variant, Style::default().fg(warn).bg(panel)));
                }
            }
        } else if self.connected {
            spans.push(Span::styled(
                "no session",
                Style::default().fg(muted).bg(panel),
            ));
        } else {
            spans.push(Span::styled(
                "connecting…",
                Style::default().fg(muted).bg(panel),
            ));
        }
        Line::from(spans)
    }

    /// Secondary statusline context: the pending leader hint plus persistent
    /// integration and image state. Transient messages live in top-right
    /// toasts instead, so this area stays stable while commands run. It is
    /// dropped first when the bar gets narrow.
    pub(super) fn status_bar_middle(&self) -> Option<Line<'static>> {
        let theme = self.theme;
        let panel = composer_background(theme);
        let muted = composer_muted(theme);
        let warn = composer_warn(theme);
        let mut spans = Vec::new();
        // The leader hint is a key guide rather than command feedback, so it
        // stays in the statusline until the next key restores the old status.
        if self.pending_leader && self.status.starts_with("leader:") {
            spans.push(Span::styled(
                self.status.clone(),
                Style::default().fg(muted).bg(panel),
            ));
        }
        if let Some(turn) = self.turn_status_line() {
            if !spans.is_empty() {
                spans.push(Span::styled(" · ", Style::default().fg(muted).bg(panel)));
            }
            spans.extend(turn.spans);
        }
        if let Some(session) = self.status_session() {
            if let Some(state) = self.integrations.get(&session.id) {
                if !matches!(
                    state.status,
                    IntegrationStatus::Pending | IntegrationStatus::Merged
                ) {
                    if !spans.is_empty() {
                        spans.push(Span::styled(" · ", Style::default().fg(muted).bg(panel)));
                    }
                    spans.push(Span::styled(
                        format!("{} {}", state.status.symbol(), state.status.as_str()),
                        Style::default()
                            .fg(
                                if matches!(
                                    state.status,
                                    IntegrationStatus::Retrying | IntegrationStatus::Repairing
                                ) {
                                    warn
                                } else {
                                    muted
                                },
                            )
                            .bg(panel),
                    ));
                }
            }
        }
        // Graphics support is a startup probe; the status bar stays quiet and
        // `/math status` reports the protocol or why images were not used.
        if !self.pending_images.is_empty() {
            if !spans.is_empty() {
                spans.push(Span::styled(" · ", Style::default().fg(muted).bg(panel)));
            }
            spans.push(Span::styled(
                format!("{} img", self.pending_images.len()),
                Style::default().fg(warn).bg(panel),
            ));
        }
        // Dictation is live input, so it shows as a level meter rather than a
        // one-shot message: silence while the key is on is worth noticing.
        if let Some(level) = self.voice {
            if !spans.is_empty() {
                spans.push(Span::styled(" · ", Style::default().fg(muted).bg(panel)));
            }
            let bars = ((level * 8.0).round() as usize).clamp(1, 8);
            spans.push(Span::styled(
                format!("mic {}", "▮".repeat(bars)),
                Style::default().fg(warn).bg(panel),
            ));
        }
        if spans.is_empty() {
            None
        } else {
            spans.insert(0, Span::styled(" · ", Style::default().fg(muted).bg(panel)));
            Some(Line::from(spans))
        }
    }

    /// What the current turn is doing, in the model's own words: its
    /// `update_plan` steps when it declared a plan, otherwise the tool call
    /// still running. There is no fixed set of turn phases, because a docs
    /// edit, an investigation, and a refactor share no common steps.
    pub(super) fn turn_status_line(&self) -> Option<Line<'static>> {
        let view = self.focused_view()?;
        let status = turn_status::status(&view.events)?;
        let theme = self.theme;
        let panel = composer_background(theme);
        let muted = composer_muted(theme);
        let done = composer_success(theme);
        let running = composer_accent(theme);
        let style = |color: Color| Style::default().fg(color).bg(panel);
        let accent = style(running).add_modifier(Modifier::BOLD);

        match status {
            // No plan: single-step work is meant to skip planning, so name the
            // call instead of inventing steps for it.
            turn_status::TurnStatus::Activity(label) => Some(Line::from(vec![
                Span::styled(
                    format!("{} ", turn_status::StepStatus::Active.glyph()),
                    accent,
                ),
                Span::styled(truncate(&label, TURN_ACTIVITY_WIDTH), style(done)),
            ])),
            turn_status::TurnStatus::Plan(steps) => {
                let mut spans = Vec::new();
                for (index, step) in steps.iter().enumerate() {
                    if index > 0 {
                        spans.push(Span::styled(" › ", style(muted)));
                    }
                    let color = match step.status {
                        turn_status::StepStatus::Completed => done,
                        turn_status::StepStatus::Active => running,
                        turn_status::StepStatus::Pending => muted,
                    };
                    let mut text = style(color);
                    if step.status == turn_status::StepStatus::Active {
                        text = text.add_modifier(Modifier::BOLD);
                    }
                    spans.push(Span::styled(
                        format!(
                            "{} {}",
                            step.status.glyph(),
                            truncate(&step.content, TURN_STEP_WIDTH)
                        ),
                        text,
                    ));
                }
                // A long plan keeps only the step being worked on plus its
                // progress: the trail matters less than what is happening now.
                let full = Line::from(spans);
                if UnicodeWidthStr::width(text_line(&full).as_str()) <= TURN_STATUS_WIDTH {
                    return Some(full);
                }
                Some(compact_turn_status(
                    &steps,
                    style(done),
                    accent,
                    style(muted),
                ))
            }
        }
    }

    /// Workspace context kept against the right edge: cwd and git branch.
    pub(super) fn status_bar_workspace(&self) -> Option<Line<'static>> {
        let panel = composer_background(self.theme);
        let muted = composer_muted(self.theme);
        let accent = composer_accent(self.theme);
        let session = self.status_session()?;
        let mut spans = vec![Span::styled(
            compact_path(&session.cwd.display().to_string()),
            Style::default().fg(muted).bg(panel),
        )];
        if self.git_cwd.as_ref() == Some(&session.cwd) {
            if let Some(branch) = &self.git_branch {
                spans.push(Span::styled(" · ", Style::default().fg(muted).bg(panel)));
                spans.push(Span::styled(
                    branch.clone(),
                    Style::default().fg(accent).bg(panel),
                ));
            }
        }
        Some(Line::from(spans))
    }

    pub(super) fn status_bar_right(&self) -> Line<'static> {
        let theme = self.theme;
        let panel = composer_background(theme);
        let muted = composer_muted(theme);
        let warn = composer_warn(theme);
        let mut spans = Vec::new();
        let push = |spans: &mut Vec<Span<'static>>, text: String, color: Color| {
            if !spans.is_empty() {
                spans.push(Span::styled(" · ", Style::default().fg(muted).bg(panel)));
            }
            spans.push(Span::styled(text, Style::default().fg(color).bg(panel)));
        };
        if self.views.len() > 1 {
            push(
                &mut spans,
                format!("{}/{}", self.focused + 1, self.views.len()),
                muted,
            );
        }
        if let Some(view) = self.focused_view() {
            let queued = self.queue_len(&view.session.id);
            if queued > 0 {
                push(&mut spans, format!("⏳{queued}"), warn);
            }
        }
        let attention = self.attention_count();
        if attention > 0 {
            push(&mut spans, format!("⚠{attention}"), warn);
        }
        if !spans.is_empty() {
            spans.insert(0, Span::styled(" ", Style::default().bg(panel)));
        }
        Line::from(spans)
    }

    pub(super) fn draw_status_bar(&self, frame: &mut Frame, area: Rect) {
        if area.width == 0 || area.height == 0 {
            return;
        }
        let panel = composer_background(self.theme);
        let background = Style::default().bg(panel);
        // Paint the whole row first: the middle section is often empty now
        // that transient messages live in toasts, and unpainted cells would
        // keep the terminal's default background instead of the theme's.
        frame.render_widget(Paragraph::new(Line::default()).style(background), area);
        let left = self.status_bar_left();
        let middle = self.status_bar_middle();
        let counters = self.status_bar_right();
        let workspace = self.status_bar_workspace();

        let counters_width = counters.width();
        let workspace_width = workspace.as_ref().map_or(0, |line| line.width());
        let workspace_with_padding = if workspace_width > 0 {
            workspace_width + 1
        } else {
            0
        };
        let combined_right_width = if counters_width > 0 && workspace_width > 0 {
            counters_width + workspace_width + 3
        } else if workspace_width > 0 {
            workspace_with_padding
        } else {
            counters_width
        };

        // Keep cwd/branch visible when the left side grows; the counters are
        // dropped before the workspace on narrow terminals.
        let left_width = left
            .width()
            .min((area.width as usize).saturating_sub(workspace_with_padding))
            as u16;
        let right_available = area.width as usize - left_width as usize;
        let combined_fits = combined_right_width <= right_available;
        let right_width = if combined_fits {
            combined_right_width
        } else {
            workspace_with_padding.min(right_available)
        } as u16;
        let middle_width = area
            .width
            .saturating_sub(left_width)
            .saturating_sub(right_width);

        let mut right_spans = Vec::new();
        if combined_fits {
            right_spans.extend(counters.spans);
            if let Some(workspace) = workspace {
                if right_spans.is_empty() {
                    right_spans.push(Span::styled(" ", background));
                } else {
                    right_spans.push(Span::styled(
                        " · ",
                        Style::default().fg(composer_muted(self.theme)).bg(panel),
                    ));
                }
                right_spans.extend(workspace.spans);
            }
        } else if let Some(workspace) = workspace {
            right_spans.push(Span::styled(" ", background));
            right_spans.extend(workspace.spans);
        }
        let right = truncate_line(Line::from(right_spans), right_width as usize);

        let chunks = Layout::horizontal([
            Constraint::Length(left_width),
            Constraint::Min(0),
            Constraint::Length(right_width),
        ])
        .split(area);
        if left_width > 0 {
            let left = truncate_line(left, left_width as usize);
            frame.render_widget(Paragraph::new(left).style(background), chunks[0]);
        }
        if middle_width > 0 {
            if let Some(middle) = middle {
                let middle = truncate_line(middle, middle_width as usize);
                frame.render_widget(Paragraph::new(middle).style(background), chunks[1]);
            }
        }
        if right_width > 0 {
            frame.render_widget(
                Paragraph::new(right)
                    .alignment(Alignment::Right)
                    .style(background),
                chunks[2],
            );
        }
    }
}

/// `▶ explain the bug · 1/3` for a plan too wide to spell out. The step being
/// worked on matters more than the full trail, so the collapsed form keeps it
/// plus how far the plan has got.
fn compact_turn_status(
    steps: &[turn_status::Step],
    done: Style,
    accent: Style,
    muted: Style,
) -> Line<'static> {
    let completed = steps
        .iter()
        .filter(|step| step.status == turn_status::StepStatus::Completed)
        .count();
    let progress = format!("{completed}/{}", steps.len());
    let active = steps
        .iter()
        .find(|step| step.status == turn_status::StepStatus::Active);
    match active {
        Some(step) => Line::from(vec![
            Span::styled(
                format!("{} ", turn_status::StepStatus::Active.glyph()),
                accent,
            ),
            Span::styled(
                truncate(&step.content, TURN_ACTIVITY_WIDTH),
                accent.add_modifier(Modifier::BOLD),
            ),
            Span::styled(format!(" · {progress}"), muted),
        ]),
        // Nothing is marked in progress, so the count is all there is to
        // report honestly.
        None => {
            let (glyph, style) = if completed == steps.len() {
                (turn_status::StepStatus::Completed.glyph(), done)
            } else {
                (turn_status::StepStatus::Pending.glyph(), muted)
            };
            Line::from(vec![
                Span::styled(format!("{glyph} "), style),
                Span::styled(format!("{progress} steps"), style),
            ])
        }
    }
}
