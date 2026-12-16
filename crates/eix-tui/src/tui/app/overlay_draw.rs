//! Rendering of cmdline, menus and overlay panels.

use super::*;
use crate::tui::glyphs;
use crate::tui::syntax::CodeHighlighter;

impl App {
    /// Vim-style command line below the status bar. It is always visible when
    /// the terminal has room, but stays blank until `:` opens it.
    pub(super) fn draw_cmdline(&self, frame: &mut Frame, area: Rect) {
        if area.width == 0 || area.height == 0 {
            return;
        }
        let panel = composer_background(self.theme);
        let background = Style::default().bg(panel);
        let Some(cmdline) = self.cmdline.as_ref() else {
            frame.render_widget(Paragraph::new(Line::default()).style(background), area);
            return;
        };
        let line = Line::from(vec![
            Span::styled(
                cmdline.prompt.to_string(),
                Style::default()
                    .fg(composer_accent(self.theme))
                    .bg(panel)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                cmdline.text.clone(),
                Style::default().fg(composer_text(self.theme)).bg(panel),
            ),
        ]);
        frame.render_widget(Paragraph::new(line).style(background), area);
        let cursor = glyphs::width(&cmdline.text[..cmdline.cursor_byte()]) as u16;
        let max_x = area.x + area.width.saturating_sub(1);
        let x = (area.x + 1 + cursor).min(max_x);
        frame.set_cursor_position((x, area.y));
    }

    /// `/` suggestion menu floated just above the prompt.
    pub(super) fn draw_command_menu(&mut self, frame: &mut Frame, input_area: Rect) {
        let matches = self.command_matches();
        let rows: Vec<(String, String)> = matches
            .iter()
            .map(|spec| (command_label(spec, "/"), spec.description.clone()))
            .collect();
        draw_suggestion_panel(
            frame,
            input_area,
            " / commands ",
            &rows,
            self.command_cursor,
            COMMAND_NAME_WIDTH,
            self.theme,
        );
    }

    /// `/cd <prefix>` directory completion, floated like the command menu.
    pub(super) fn draw_cd_menu(&mut self, frame: &mut Frame, input_area: Rect) {
        let rows: Vec<(String, String)> = self
            .cd_matches()
            .into_iter()
            .map(|path| (path, "directory".to_string()))
            .collect();
        draw_suggestion_panel(
            frame,
            input_area,
            " / cd directories ",
            &rows,
            self.command_cursor,
            40,
            self.theme,
        );
    }

    /// Dynamic `:` command list floated just above the command line. Typing
    /// filters it; Tab completes a match, while Ctrl-J/K and Ctrl-N/P move the
    /// selection without rewriting the typed prefix.
    pub(super) fn draw_cmdline_menu(&mut self, frame: &mut Frame, cmdline_area: Rect) {
        // Keep the statusline visible: the menu grows upward from the row
        // immediately above the command line.
        let status_y = cmdline_area.y.saturating_sub(1);
        if status_y < 3 {
            return;
        }
        let matches = self.cmdline_matches();
        if matches.is_empty() {
            return;
        }
        let height = (matches.len() as u16 + 2).min(15).min(status_y);
        let visible = height.saturating_sub(2) as usize;
        if visible == 0 {
            return;
        }
        let cursor = self.cmdline_menu_cursor.unwrap_or(0).min(matches.len() - 1);
        let start = cursor.saturating_sub(visible.saturating_sub(1));
        let width = cmdline_area.width.min(88);
        let rect = Rect::new(cmdline_area.x, status_y - height, width, height);
        frame.render_widget(Clear, rect);

        let panel = composer_background(self.theme);
        let muted = composer_muted(self.theme);
        let text = composer_text(self.theme);
        let accent = composer_accent(self.theme);
        let inner = width.saturating_sub(2) as usize;
        let marker_width = 3usize;
        let name_width = COMMAND_NAME_WIDTH.min(inner.saturating_sub(marker_width + 2));
        let desc_width = inner
            .saturating_sub(marker_width + name_width)
            .saturating_sub(2);
        let mut lines = Vec::new();
        for (offset, spec) in matches.iter().skip(start).take(visible).enumerate() {
            let index = start + offset;
            let selected = index == cursor;
            let row_bg = if selected { COMPOSER_SELECTION } else { panel };
            let marker_style = if selected {
                Style::default()
                    .fg(accent)
                    .bg(row_bg)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(muted).bg(row_bg)
            };
            let name_style = if selected {
                Style::default()
                    .fg(accent)
                    .bg(row_bg)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(text).bg(row_bg)
            };
            let desc_style = if selected {
                Style::default().fg(text).bg(row_bg)
            } else {
                Style::default().fg(muted).bg(row_bg)
            };
            let name = command_label(spec, ":");
            let name = pad_to(&truncate(&name, name_width), name_width);
            let description = pad_to(&truncate(&spec.description, desc_width), desc_width);
            let gap = inner.saturating_sub(marker_width + name_width + desc_width);
            lines.push(Line::from(vec![
                Span::styled(
                    format!(
                        " {} ",
                        if selected {
                            glyphs::current().selected
                        } else {
                            " "
                        }
                    ),
                    marker_style,
                ),
                Span::styled(name, name_style),
                Span::styled(" ".repeat(gap), desc_style),
                Span::styled(description, desc_style),
            ]));
        }
        let title_left = Line::from(Span::styled(
            " : commands ",
            Style::default()
                .fg(accent)
                .bg(panel)
                .add_modifier(Modifier::BOLD),
        ));
        let block = Block::default()
            .borders(Borders::ALL)
            .border_set(glyphs::border_set())
            .border_style(Style::default().fg(accent).bg(panel))
            .style(Style::default().bg(panel))
            .title_style(Style::default().bg(panel))
            .title_top(title_left);
        frame.render_widget(
            Paragraph::new(lines)
                .block(block)
                .style(Style::default().fg(text).bg(panel)),
            rect,
        );
    }

    /// Floating read-only transcript of another session (normally a sub-agent).
    /// Like `/btw`, it owns the keyboard until dismissed.
    pub(super) fn draw_side(&mut self, frame: &mut Frame, area: Rect) {
        let width = (area.width as u32 * 4 / 5).max(50).min(area.width as u32) as u16;
        let height = (area.height as u32 * 4 / 5)
            .clamp(12, 30)
            .min(area.height as u32) as u16;
        let rect = centered(area, width, height);
        let inner_width = width.saturating_sub(4) as usize;
        let inner_height = height.saturating_sub(2) as usize;

        let dialog_bg = dialog_background(self.theme);
        let Some(side) = self.side.as_mut() else {
            return;
        };
        let theme = self.theme;
        let rendered = transcript::render_events(&side.events, inner_width, theme, None);
        let mut lines = rendered.lines;
        if lines.is_empty() {
            lines.push(Line::from(Span::styled(
                if side.loading {
                    "  loading transcript…"
                } else {
                    "  this agent has no transcript yet"
                },
                Style::default().fg(composer_muted(theme)),
            )));
        }
        let max_scroll = lines.len().saturating_sub(inner_height);
        if side.scroll == usize::MAX {
            side.scroll = max_scroll;
        }
        side.scroll = side.scroll.min(max_scroll);
        let border = if side.loading {
            composer_accent(theme)
        } else {
            composer_success(theme)
        };
        frame.render_widget(Clear, rect);
        frame.render_widget(Block::default().style(Style::default().bg(dialog_bg)), rect);
        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(border))
            .style(Style::default().bg(dialog_bg))
            .title(Span::styled(
                format!(" side · {} ", side.title),
                Style::default().fg(border).add_modifier(Modifier::BOLD),
            ))
            .title_bottom(Span::styled(
                " Esc close · j/k scroll · r refresh · C-c copy answer ",
                Style::default().fg(composer_muted(theme)),
            ));
        frame.render_widget(
            Paragraph::new(lines)
                .block(block)
                .style(Style::default().bg(dialog_bg))
                .scroll((side.scroll.min(u16::MAX as usize) as u16, 0)),
            rect,
        );
    }

    /// Floating `/btw` answer. It owns the keyboard until dismissed.
    pub(super) fn draw_btw(&mut self, frame: &mut Frame, area: Rect) {
        let width = (area.width as u32 * 3 / 4).max(46).min(area.width as u32) as u16;
        let height = (area.height as u32 * 3 / 5)
            .clamp(10, 20)
            .min(area.height as u32) as u16;
        let rect = centered(area, width, height);
        let inner_width = width.saturating_sub(4) as usize;
        let inner_height = height.saturating_sub(2) as usize;

        let dialog_bg = dialog_background(self.theme);
        let session_name = self
            .btw
            .as_ref()
            .and_then(|btw| {
                self.views
                    .iter()
                    .find(|view| view.session.id == btw.session_id)
                    .map(|view| view.session.name.clone())
            })
            .unwrap_or_else(|| "side question".into());
        let Some(btw) = self.btw.as_mut() else {
            return;
        };

        let mut lines = vec![Line::from(vec![
            Span::styled("  ? ", Style::default().fg(composer_accent(self.theme))),
            Span::styled(
                btw.question.clone(),
                Style::default()
                    .fg(composer_text(self.theme))
                    .add_modifier(Modifier::ITALIC),
            ),
        ])];
        if let Some(error) = &btw.error {
            for segment in wrap_text(error, inner_width.saturating_sub(2)) {
                lines.push(Line::from(Span::styled(
                    format!("  {segment}"),
                    Style::default().fg(composer_danger(self.theme)),
                )));
            }
        } else if btw.text.is_empty() {
            lines.push(Line::from(Span::styled(
                if btw.done {
                    "  (no answer)"
                } else {
                    "  thinking…"
                },
                Style::default().fg(composer_muted(self.theme)),
            )));
        } else {
            for segment in wrap_text(&btw.text, inner_width.saturating_sub(2)) {
                lines.push(Line::from(format!("  {segment}")));
            }
        }
        let max_scroll = lines.len().saturating_sub(inner_height);
        btw.scroll = btw.scroll.min(max_scroll);
        let border = if btw.error.is_some() {
            composer_danger(self.theme)
        } else if btw.done {
            composer_success(self.theme)
        } else {
            composer_accent(self.theme)
        };
        frame.render_widget(Clear, rect);
        frame.render_widget(Block::default().style(Style::default().bg(dialog_bg)), rect);
        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(border))
            .style(Style::default().bg(dialog_bg))
            .title(Span::styled(
                format!(" btw · {session_name} "),
                Style::default().fg(border).add_modifier(Modifier::BOLD),
            ))
            .title_bottom(Span::styled(
                " Esc close · j/k scroll ",
                Style::default().fg(composer_muted(self.theme)),
            ));
        frame.render_widget(
            Paragraph::new(lines)
                .block(block)
                .style(Style::default().bg(dialog_bg))
                .scroll((btw.scroll.min(u16::MAX as usize) as u16, 0)),
            rect,
        );
    }

    /// Deny-reason editor. It takes the composer's place so it can never
    /// overlap the prompt, and the approval card above stays fully visible.
    pub(super) fn draw_reason_prompt(&self, frame: &mut Frame, input_area: Rect) {
        let Some(prompt) = self.reason_prompt.as_ref() else {
            return;
        };
        let height = 3u16;
        if input_area.width < 16 || input_area.height < height {
            return;
        }
        let theme = self.theme;
        let panel = dialog_background(theme);
        let warn = composer_warn(theme);
        // Clear the composer chrome and content first; the dialog occupies the
        // bottom rows of the same slot.
        frame.render_widget(Clear, input_area);
        frame.render_widget(
            Block::default().style(Style::default().bg(panel)),
            input_area,
        );
        let width = input_area.width.min(88);
        let rect = Rect::new(
            input_area.x,
            input_area.y + input_area.height - height,
            width,
            height,
        );
        let inner = width.saturating_sub(2) as usize;

        let block = Block::default()
            .borders(Borders::ALL)
            .border_set(glyphs::border_set())
            .border_style(Style::default().fg(warn).bg(panel))
            .style(Style::default().bg(panel))
            .title(Span::styled(
                " deny reason ",
                Style::default()
                    .fg(warn)
                    .bg(panel)
                    .add_modifier(Modifier::BOLD),
            ))
            .title_bottom(Span::styled(
                " Enter denies · Esc cancels ",
                Style::default().fg(composer_muted(theme)).bg(panel),
            ));
        let (visible, caret) = reason_window(&prompt.input.text, prompt.input.cursor, inner);
        let line = Line::from(Span::styled(
            visible,
            Style::default().fg(composer_text(theme)).bg(panel),
        ));
        frame.render_widget(Paragraph::new(line).block(block), rect);

        let x = rect.x + 1 + caret.min(inner.saturating_sub(1) as u16);
        frame.set_cursor_position((x, rect.y + 1));
    }

    pub(super) fn draw_diff_view(&mut self, frame: &mut Frame, area: Rect) {
        let theme = self.theme;
        let dialog_bg = dialog_background(theme);
        let Some(session_id) = self.diff_view.as_ref().map(|view| view.session_id.clone()) else {
            return;
        };
        self.ensure_diff_rows(&session_id);
        let Some(approval) = self.approvals.get(&session_id) else {
            return;
        };
        let Some(rows) = self.diff_rows.as_ref().map(|cache| cache.rows.as_slice()) else {
            return;
        };
        let tool = approval.tool.as_str();
        let path = approval.path.as_deref().unwrap_or("");

        let rect = centered(
            area,
            area.width.saturating_sub(4),
            area.height.saturating_sub(4),
        );
        frame.render_widget(Clear, rect);
        let inner_width = rect.width.saturating_sub(2) as usize;
        let inner_height = rect.height.saturating_sub(3) as usize; // borders + hint
        frame.render_widget(Block::default().style(Style::default().bg(dialog_bg)), rect);

        let interactive = !approval.hunks.is_empty();
        let (scroll, cursor) = self
            .diff_view
            .as_ref()
            .map(|view| (view.scroll, view.cursor))
            .unwrap_or((0, 0));
        let body_hit = self.diff_body.as_ref().is_some_and(|cache| {
            cache.rev == self.approval_rev
                && cache.session == session_id
                && cache.width == inner_width
                && cache.theme == theme
                && cache.interactive == interactive
                && cache.cursor == cursor
                && cache.selected.as_slice() == approval.selected.as_slice()
        });
        if !body_hit {
            let body = if !rows.is_empty() {
                match crate::tui::diff::DiffRenderer::new(
                    rows,
                    inner_width,
                    path,
                    theme,
                    "",
                    dialog_bg,
                ) {
                    Some(mut renderer) => {
                        renderer.render(rows, interactive, &approval.selected, cursor)
                    }
                    None => unified_review_body(approval, theme, inner_width, interactive, cursor),
                }
            } else {
                unified_review_body(approval, theme, inner_width, interactive, cursor)
            };
            self.diff_body = Some(DiffBodyCache {
                rev: self.approval_rev,
                session: session_id.clone(),
                width: inner_width,
                theme,
                interactive,
                selected: approval.selected.clone(),
                cursor,
                lines: body,
            });
        }
        let body = &self.diff_body.as_ref().expect("diff body").lines;
        let total = body.len();
        let max_scroll = total.saturating_sub(inner_height);
        let scroll = scroll.min(max_scroll);
        let mut window: Vec<Line> = body
            .iter()
            .skip(scroll)
            .take(inner_height)
            .cloned()
            .collect();
        let hint = if interactive {
            " j/k scroll  [ ] hunk  Space toggle  a all  y apply  n deny  Esc close "
        } else {
            " j/k scroll  y approve  n deny  Esc close "
        };
        window.push(Line::from(Span::styled(
            hint,
            Style::default().fg(composer_muted(theme)),
        )));

        let title = if path.is_empty() {
            format!(" diff · {tool} ")
        } else {
            format!(" diff · {tool} · {path} ")
        };
        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(composer_warn(theme)))
            .title(title);
        frame.render_widget(
            Paragraph::new(window)
                .block(block)
                .style(Style::default().fg(composer_text(theme)).bg(dialog_bg)),
            rect,
        );
        if let Some(view) = &mut self.diff_view {
            view.scroll = scroll;
            view.width = inner_width;
        }
        repaint_overlay(frame, rect);
    }

    /// Parse the focused approval's diff once. The rows are immutable for a
    /// given approval revision, so the card and the review share them.
    pub(super) fn ensure_diff_rows(&mut self, session_id: &str) {
        if self
            .diff_rows
            .as_ref()
            .is_some_and(|cache| cache.rev == self.approval_rev && cache.session == session_id)
        {
            return;
        }
        let Some(approval) = self.approvals.get(session_id) else {
            self.diff_rows = None;
            return;
        };
        let rows = crate::tui::diff::rows(&approval.hunks, approval.diff.as_deref());
        self.diff_rows = Some(DiffRowsCache {
            rev: self.approval_rev,
            session: session_id.to_string(),
            rows,
        });
    }

    pub(super) fn draw_inbox(&mut self, frame: &mut Frame, area: Rect) {
        let dialog_bg = dialog_background(self.theme);
        let Some(inbox) = &self.inbox else {
            return;
        };
        let rows = (inbox.items.len() as u16 + 4).min(area.height.saturating_sub(2).max(5));
        let rect = centered(area, area.width.saturating_sub(6).max(30), rows);
        frame.render_widget(Clear, rect);
        frame.render_widget(Block::default().style(Style::default().bg(dialog_bg)), rect);
        let inner = rect.width.saturating_sub(2) as usize;

        let mut lines: Vec<Line> = Vec::new();
        for (index, item) in inbox.items.iter().enumerate() {
            let marker = if index == inbox.cursor {
                glyphs::pick("▸ ", "> ")
            } else {
                "  "
            };
            let kind = match item.kind {
                PendingKind::Tool => "tool",
                PendingKind::Patch => "patch",
                PendingKind::Question => "q&a",
            };
            let label = format!(
                "{marker}{:<20} {:<5} {:<14} {}",
                truncate(&item.session_name, 20),
                kind,
                item.tool,
                item.summary
            );
            let style = if index == inbox.cursor {
                Style::default()
                    .fg(composer_warn(self.theme))
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(composer_text(self.theme))
            };
            lines.push(Line::from(Span::styled(truncate(&label, inner), style)));
        }
        lines.push(Line::from(Span::styled(
            truncate(
                " Enter open · y approve · n deny · 1-9 answer · j/k select · Esc close ",
                inner,
            ),
            Style::default().fg(composer_muted(self.theme)),
        )));

        let title = if inbox.loading {
            format!(" approvals · loading · {} cached ", inbox.items.len())
        } else {
            format!(" approvals · {} ", inbox.items.len())
        };
        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(composer_warn(self.theme)))
            .title(title);
        frame.render_widget(
            Paragraph::new(lines)
                .block(block)
                .style(Style::default().fg(composer_text(self.theme)).bg(dialog_bg)),
            rect,
        );
        repaint_overlay(frame, rect);
    }

    pub(super) fn draw_processes(&mut self, frame: &mut Frame, area: Rect) {
        let dialog_bg = dialog_background(self.theme);
        let Some(view) = &mut self.process_view else {
            return;
        };
        // Process inspection is an overlay like the pickers, not a full-screen
        // mode; keep the same inset instead of covering the terminal.
        let rect = search_dialog_rect(area);
        frame.render_widget(Clear, rect);
        frame.render_widget(Block::default().style(Style::default().bg(dialog_bg)), rect);
        let inner_height = rect.height.saturating_sub(2) as usize;
        let inner_width = rect.width.saturating_sub(2) as usize;
        // List on top (bounded), live output below.
        let list_height = (view.processes.len() + 1)
            .clamp(2, 10)
            .min(inner_height.saturating_sub(3).max(3));

        let mut list_lines: Vec<Line> = Vec::new();
        for (index, process) in view.processes.iter().enumerate() {
            list_lines.push(process_line(
                process,
                index == view.cursor,
                inner_width,
                self.theme,
            ));
        }
        if view.processes.is_empty() {
            list_lines.push(Line::from(Span::styled(
                "  no background processes",
                Style::default().fg(composer_muted(self.theme)),
            )));
        }
        let max_scroll = view.processes.len().saturating_sub(list_height);
        let list_scroll = view
            .cursor
            .saturating_sub(list_height.saturating_sub(1))
            .min(max_scroll);

        let title = match view.selected() {
            Some(process) => format!(
                " processes · {} · {} ",
                short_id(&process.id),
                process.status.as_str()
            ),
            None => format!(" processes · {} ", short_id(&view.session_id)),
        };
        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(composer_accent(self.theme)))
            .title(title)
            .title_bottom(" j/k select · x kill · r refresh · PgUp/PgDn · Esc close ");
        let inner = block.inner(rect);
        frame.render_widget(block, rect);

        let chunks = Layout::vertical([Constraint::Length(list_height as u16), Constraint::Min(1)])
            .split(inner);
        frame.render_widget(
            Paragraph::new(
                list_lines
                    .into_iter()
                    .skip(list_scroll)
                    .take(list_height)
                    .collect::<Vec<_>>(),
            )
            .style(Style::default().fg(composer_text(self.theme)).bg(dialog_bg)),
            chunks[0],
        );

        let output_block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(composer_inactive_border(self.theme)))
            .title(" output ");
        let output_inner = output_block.inner(chunks[1]);
        frame.render_widget(output_block, chunks[1]);
        let width = output_inner.width as usize;
        let height = output_inner.height as usize;
        let lines: Vec<&str> = view.tail.lines().collect();
        let start = lines.len().saturating_sub(height + view.scroll);
        let body: Vec<Line> = if lines.is_empty() {
            vec![Line::from(Span::styled(
                "(no output yet)",
                Style::default().fg(composer_muted(self.theme)),
            ))]
        } else {
            lines
                .iter()
                .skip(start)
                .take(height)
                .map(|line| Line::from(truncate(line, width)))
                .collect()
        };
        frame.render_widget(
            Paragraph::new(body)
                .style(Style::default().fg(composer_text(self.theme)).bg(dialog_bg)),
            output_inner,
        );
        repaint_overlay(frame, rect);
    }

    pub(super) fn draw_text_view(&mut self, frame: &mut Frame, area: Rect) {
        let rect = search_dialog_rect(area);
        self.draw_text_view_in(frame, rect);
    }

    /// The same overlay inside an explicit rectangle, which is how `/stats`
    /// takes the right edge instead of the centre of the screen.
    pub(super) fn draw_text_view_in(&mut self, frame: &mut Frame, rect: Rect) {
        let theme = self.theme;
        let dialog_bg = dialog_background(theme);
        let accent = composer_accent(theme);
        let muted = composer_muted(theme);
        let Some(view) = &mut self.text_view else {
            return;
        };
        frame.render_widget(Clear, rect);
        frame.render_widget(Block::default().style(Style::default().bg(dialog_bg)), rect);
        let hint = " j/k scroll · PgUp/PgDn · g/G · Esc close ";
        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(accent).bg(dialog_bg))
            .title_style(Style::default().bg(dialog_bg).fg(accent))
            .style(Style::default().bg(dialog_bg))
            .title(format!(" {} ", view.title))
            .title_bottom(Span::styled(hint, Style::default().fg(muted).bg(dialog_bg)));
        let inner = block.inner(rect);
        frame.render_widget(block, rect);
        let height = inner.height as usize;
        let max_scroll = view.lines.len().saturating_sub(height.max(1));
        if view.scroll == usize::MAX {
            view.scroll = max_scroll;
        } else {
            view.scroll = view.scroll.min(max_scroll);
        }
        let styled = view.doctor.as_ref().map(|report| {
            report.styled(crate::tui::doctor::Palette {
                accent,
                text: composer_text(theme),
                muted,
                ok: composer_success(theme),
                warn: composer_warn(theme),
                danger: composer_danger(theme),
            })
        });
        let scroll = view.scroll;
        // A diff owns pre-highlighted rows; every other overlay is plain text
        // (or `/doctor`'s structured report, or `/stats`' charts).
        let body: Vec<Line> = if let Some(styled) = styled {
            styled.into_iter().skip(scroll).take(height).collect()
        } else if view.diff.is_some() {
            let highlighted = view.highlighted(theme, dialog_bg);
            highlighted
                .iter()
                .skip(scroll)
                .take(height)
                .cloned()
                .collect()
        } else {
            view.lines
                .iter()
                .skip(scroll)
                .take(height)
                .map(|line| Line::from(line.clone()))
                .collect()
        };
        frame.render_widget(
            Paragraph::new(body).style(Style::default().fg(composer_text(theme)).bg(dialog_bg)),
            inner,
        );
        repaint_overlay(frame, rect);
    }

    /// Magnified view of a transcript image.
    ///
    /// Modal and opaque: `Clear` then a solid [`dialog_background`] fill, the
    /// same rounded frame the other dialogs use, and the dialog box is clamped
    /// inside the terminal. `rect` is recorded so a click outside can dismiss
    /// it. The source is rasterised once into the dialog's inner box; a
    /// missing, disabled or undecodable image degrades to `image unavailable`.
    pub(super) fn draw_image_view(&mut self, frame: &mut Frame, area: Rect) {
        let theme = self.theme;
        let dialog_bg = dialog_background(theme);
        let accent = composer_accent(theme);
        let muted = composer_muted(theme);
        let rect = search_dialog_rect_for(area, None);
        if let Some(view) = self.image_view.as_mut() {
            view.rect = rect;
        }
        // Relative image paths resolve against the cwd of the session that
        // opened the viewer, which is why the view keeps its session id.
        let base = self.image_view.as_ref().and_then(|view| {
            self.views
                .iter()
                .find(|item| item.session.id == view.session_id)
                .map(|item| item.session.cwd.clone())
                .or_else(|| {
                    self.sessions
                        .iter()
                        .find(|session| session.id == view.session_id)
                        .map(|session| session.cwd.clone())
                })
        });
        let Some(view) = self.image_view.as_mut() else {
            return;
        };
        frame.render_widget(Clear, rect);
        frame.render_widget(Block::default().style(Style::default().bg(dialog_bg)), rect);
        let block = Block::default()
            .borders(Borders::ALL)
            .border_set(crate::tui::glyphs::border_set())
            .border_style(Style::default().fg(accent).bg(dialog_bg))
            .title_style(Style::default().bg(dialog_bg).fg(accent))
            .style(Style::default().bg(dialog_bg))
            .title_bottom(Span::styled(
                " Esc close ",
                Style::default().fg(muted).bg(dialog_bg),
            ));
        let inner = block.inner(rect);
        frame.render_widget(block, rect);
        if inner.width == 0 || inner.height == 0 {
            repaint_overlay(frame, rect);
            return;
        }
        // One row inside the frame names the image.
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                view.label.clone(),
                Style::default().fg(accent).bg(dialog_bg),
            ))),
            Rect { height: 1, ..inner },
        );
        let content = Rect {
            y: inner.y.saturating_add(1),
            height: inner.height.saturating_sub(1),
            ..inner
        };
        if !view.rendered {
            view.rendered = true;
            view.magnified =
                magnify_source(&view.source, base.as_deref(), content.width, content.height);
        }
        if let Some(image) = &view.magnified {
            let width = image.cols.min(content.width);
            let height = image.rows.min(content.height);
            if width > 0 && height > 0 {
                let paint_rect = Rect {
                    x: content.x + (content.width - width) / 2,
                    y: content.y + (content.height - height) / 2,
                    width,
                    height,
                };
                math_image::paint(frame, paint_rect, image);
            }
        } else if content.height > 0 {
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    "image unavailable",
                    Style::default().fg(muted).bg(dialog_bg),
                )))
                .style(Style::default().bg(dialog_bg)),
                content,
            );
        }
        repaint_overlay(frame, rect);
    }

    pub(super) fn draw_picker(&mut self, frame: &mut Frame, area: Rect) {
        // Hit boxes are rebuilt from scratch: the rows move when the filter or
        // the selection scrolls.
        self.picker_row_areas.clear();
        let filtered = self.picker_filtered();
        let Some(kind) = self.picker.as_ref().map(|picker| picker.kind) else {
            return;
        };
        // Keep the cursor on a real row (the list may have shrunk under it).
        let selected = {
            let Some(picker) = &mut self.picker else {
                return;
            };
            if filtered.is_empty() {
                picker.selected = 0;
            } else {
                picker.selected = picker.selected.min(filtered.len() - 1);
            }
            picker.selected
        };
        let query = self
            .picker
            .as_ref()
            .map(|picker| picker.query.clone())
            .unwrap_or_default();
        let loading = self.picker.as_ref().is_some_and(|picker| picker.loading);
        // Queue a lazy preview whenever the selected row changes. The event
        // loop sends it after this draw so the UI never blocks on file/history
        // reads.
        self.sync_picker_preview(&filtered, selected);
        // Every picker follows the active palette; the theme picker previews
        // its highlighted palette immediately, including its own chrome.
        let theme = self.theme;
        let accent = composer_accent(theme);
        let muted = composer_muted(theme);
        let preview_text = composer_text(theme);
        let dialog_bg = dialog_background(theme);

        let rect = if kind == PickerKind::MessageActions {
            // Three short rows: fit them instead of covering most of the
            // transcript.
            search_dialog_rect_fitting(area, filtered.len().max(1))
        } else {
            search_dialog_rect(area)
        };
        frame.render_widget(Clear, rect);
        let provider_title = self
            .picker
            .as_ref()
            .filter(|picker| picker.kind == PickerKind::Plugin)
            .and_then(|picker| picker.provider.as_ref())
            .map(|provider| provider.title.clone());
        let title = format!(
            " {} ({}) ",
            provider_title.as_deref().unwrap_or_else(|| kind.title()),
            filtered.len()
        );
        let hint = if provider_title.is_some() {
            "type to search · Enter choose · Esc close"
        } else {
            kind.hint()
        };
        let block = Block::default()
            .borders(Borders::ALL)
            .border_set(glyphs::border_set())
            .border_style(Style::default().fg(accent).bg(dialog_bg))
            .title_style(Style::default().bg(dialog_bg))
            .style(Style::default().bg(dialog_bg))
            .title(title);
        let inner = block.inner(rect);
        frame.render_widget(block, rect);
        // The hint lives on its own row inside the frame: `title_bottom` draws
        // over the bottom border and a long hint replaces its glyphs.
        let (body_inner, hint_area) = if inner.height >= 4 {
            let rows = Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).split(inner);
            (rows[0], Some(rows[1]))
        } else {
            (inner, None)
        };
        if let Some(hint_area) = hint_area {
            frame.render_widget(
                Paragraph::new(truncate(&format!(" {hint} "), hint_area.width as usize))
                    .style(Style::default().fg(muted).bg(dialog_bg)),
                hint_area,
            );
        }
        let body = draw_search_field(
            frame,
            body_inner,
            &query,
            accent,
            preview_text,
            muted,
            dialog_bg,
        );
        let (list_area, preview_area) = if body.width >= 64 && kind.shows_preview() {
            let list_width = picker_list_width(kind, body.width);
            let columns = Layout::horizontal([Constraint::Length(list_width), Constraint::Min(0)])
                .split(body);
            (columns[0], Some(columns[1]))
        } else {
            (body, None)
        };

        if filtered.is_empty() {
            let text = if loading {
                "loading…"
            } else if kind == PickerKind::Grep && query.trim().is_empty() {
                "type to search…"
            } else {
                "no matches"
            };
            frame.render_widget(
                Paragraph::new(text).style(Style::default().fg(muted).bg(dialog_bg)),
                list_area,
            );
        } else {
            // Build rows only for the visible window. A file picker can hold
            // thousands of rows, and every idle frame used to rebuild them all
            // just for ratatui to clip the overflow.
            let height = list_area.height as usize;
            let (start, end) = if height == 0 {
                (0, 0)
            } else {
                let max_start = filtered.len().saturating_sub(height);
                let mut start = self
                    .picker
                    .as_ref()
                    .map(|picker| picker.scroll.min(max_start))
                    .unwrap_or(0);
                if selected < start {
                    start = selected;
                } else if selected >= start + height {
                    start = selected + 1 - height;
                }
                if let Some(picker) = &mut self.picker {
                    picker.scroll = start;
                }
                (start, (start + height).min(filtered.len()))
            };
            // Remember where each visible row was drawn so a click can select
            // and run it directly. Rows are one line tall. This runs before the
            // rows are built, because `picker_rows` borrows `self` for as long
            // as the rendered list lives.
            self.picker_row_areas = (start..end)
                .enumerate()
                .map(|(offset, index)| {
                    (
                        Rect::new(
                            list_area.x,
                            list_area.y.saturating_add(offset as u16),
                            list_area.width,
                            1,
                        ),
                        index,
                    )
                })
                .collect();
            let rows = self.picker_rows(kind, &filtered[start..end], list_area.width as usize);
            let list = List::new(rows)
                .style(Style::default().bg(dialog_bg))
                .highlight_style(
                    Style::default()
                        .bg(composer_selection(theme))
                        .add_modifier(Modifier::BOLD),
                )
                .highlight_symbol(glyphs::pick("› ", "> "));
            let mut state = ListState::default().with_selected(Some(selected - start));
            frame.render_stateful_widget(list, list_area, &mut state);
        }

        if let Some(preview_area) = preview_area {
            let width = preview_area.width.saturating_sub(2) as usize;
            let height = preview_area.height as usize;
            self.sync_subagent_preview(&filtered, selected, width);
            if let Some(rich) = self.picker_preview_rich(&filtered, height, width) {
                let preview = Paragraph::new(rich.lines)
                    .style(Style::default().fg(preview_text).bg(dialog_bg))
                    .block(
                        Block::default()
                            .borders(Borders::LEFT)
                            .border_style(Style::default().fg(muted).bg(dialog_bg)),
                    );
                frame.render_widget(preview, preview_area);
                self.draw_preview_images(frame, preview_area, &rich.math);
            } else {
                let lines = self.picker_preview_lines(&filtered, height);
                let mut wrapped: Vec<String> = lines
                    .iter()
                    .flat_map(|line| wrap_text(line, width))
                    .collect();
                // Session previews are conversations: keep the newest lines
                // in view instead of showing the oldest part of the fetched
                // window.
                if matches!(kind, PickerKind::Sessions | PickerKind::SubagentActivity)
                    && wrapped.len() > height
                {
                    wrapped.drain(..wrapped.len() - height);
                }
                let body: Vec<Line> = wrapped.into_iter().take(height).map(Line::from).collect();
                let preview = Paragraph::new(body)
                    .style(Style::default().fg(preview_text).bg(dialog_bg))
                    .block(
                        Block::default()
                            .borders(Borders::LEFT)
                            .border_style(Style::default().fg(muted).bg(dialog_bg)),
                    );
                frame.render_widget(preview, preview_area);
            }
        }
        // The picker covers the transcript, which may have been redrawn by the
        // image pipeline; resend the whole popup so its border stays on top.
        repaint_overlay(frame, rect);
    }

    pub(super) fn picker_rows(
        &self,
        kind: PickerKind,
        filtered: &[usize],
        width: usize,
    ) -> Vec<ListItem<'_>> {
        match kind {
            PickerKind::SubagentActivity => {
                let Some(view) = self.focused_view() else {
                    return Vec::new();
                };
                let agents = view.subagents_sorted();
                // Dot, status label, padding and the highlight symbol claim 14
                // cells; the name gets what the narrow rail leaves so the
                // status stays visible.
                let name_width = width.saturating_sub(14).max(8);
                filtered
                    .iter()
                    .filter_map(|&index| agents.get(index).map(|agent| (index, agent)))
                    .map(|(index, (_, agent))| {
                        let (dot, label, color) = match agent.status {
                            transcript::SubagentStatus::Running => (
                                glyphs::current().running,
                                "running",
                                composer_accent(self.theme),
                            ),
                            transcript::SubagentStatus::Completed => {
                                (glyphs::current().ok, "done", composer_success(self.theme))
                            }
                            transcript::SubagentStatus::Failed => (
                                glyphs::current().failed,
                                "failed",
                                composer_danger(self.theme),
                            ),
                        };
                        let mut detail = transcript::last_activity(agent).unwrap_or_default();
                        if detail.is_empty() {
                            detail = if agent.status == transcript::SubagentStatus::Running {
                                if !agent.text.trim().is_empty() {
                                    "answering…".into()
                                } else if agent.reasoning.trim().is_empty() {
                                    "waiting for agent…".into()
                                } else {
                                    "thinking…".into()
                                }
                            } else {
                                "no activity".into()
                            };
                        }
                        let mut spans = vec![
                            Span::styled(format!("{dot} "), Style::default().fg(color)),
                            Span::styled(
                                pad_to(&truncate(&agent.name, name_width), name_width),
                                Style::default()
                                    .fg(composer_text(self.theme))
                                    .add_modifier(Modifier::BOLD),
                            ),
                            Span::styled(format!("  {label:<7} "), Style::default().fg(color)),
                            Span::styled(
                                truncate(&detail, 60),
                                Style::default().fg(composer_muted(self.theme)),
                            ),
                        ];
                        if let Some(score) = self
                            .picker
                            .as_ref()
                            .filter(|picker| {
                                picker_query_parts(PickerKind::SubagentActivity, &picker.query).0
                            })
                            .and_then(|picker| picker.filter.scores.get(index))
                        {
                            spans.push(Span::styled(
                                format!("  #{score}"),
                                Style::default().fg(composer_muted(self.theme)),
                            ));
                        }
                        ListItem::new(Line::from(spans))
                    })
                    .collect()
            }
            PickerKind::Sessions => {
                let open_panes: Vec<Option<usize>> = self
                    .sessions
                    .iter()
                    .map(|session| {
                        self.views
                            .iter()
                            .position(|view| view.session.id == session.id)
                    })
                    .collect();
                filtered
                    .iter()
                    .map(|&index| {
                        let session = &self.sessions[index];
                        let unread = open_panes[index].is_some_and(|pane| self.views[pane].unread);
                        // A coordinator's own status is idle while its workers
                        // run; show the solid dot so the project does not look
                        // asleep in the picker.
                        let status = session_dot_status(session, &self.sessions);
                        let pane = match open_panes[index] {
                            Some(pane) => Span::styled(
                                format!("{} ", pane + 1),
                                Style::default().fg(composer_accent(self.theme)),
                            ),
                            None => Span::styled(
                                glyphs::pick("· ", "- "),
                                Style::default().fg(composer_muted(self.theme)),
                            ),
                        };
                        // A background pane that finished its turn is green
                        // here too, so the picker matches the tab strip.
                        let name_color = if unread {
                            composer_success(self.theme)
                        } else {
                            composer_text(self.theme)
                        };
                        let marked = self
                            .picker
                            .as_ref()
                            .is_some_and(|picker| picker.marks.contains(&session.id));
                        let mut spans = Vec::new();
                        if marked {
                            spans.push(Span::styled(
                                glyphs::pick("✓ ", "+ "),
                                Style::default()
                                    .fg(composer_success(self.theme))
                                    .add_modifier(Modifier::BOLD),
                            ));
                        }
                        spans.extend([
                            pane,
                            Span::styled(
                                format!("{} ", status.symbol()),
                                Style::default().fg(status_icon_color(status, unread, self.theme)),
                            ),
                            Span::styled(
                                pad_to(&truncate(&session.name, 28), 28),
                                Style::default().fg(name_color).add_modifier(Modifier::BOLD),
                            ),
                            Span::styled(
                                pad_to(origin_marker(session), 1),
                                Style::default().fg(composer_muted(self.theme)),
                            ),
                            Span::styled(
                                format!("  {}  ", short_id(&session.id)),
                                Style::default().fg(composer_muted(self.theme)),
                            ),
                            Span::styled(
                                session.cwd.display().to_string(),
                                Style::default().fg(composer_muted(self.theme)),
                            ),
                        ]);
                        if let Some(score) = self
                            .picker
                            .as_ref()
                            .filter(|picker| {
                                picker_query_parts(PickerKind::Sessions, &picker.query).0
                            })
                            .and_then(|picker| picker.filter.scores.get(index))
                        {
                            spans.push(Span::styled(
                                format!("  #{score}"),
                                Style::default().fg(composer_muted(self.theme)),
                            ));
                        }
                        ListItem::new(Line::from(spans))
                    })
                    .collect()
            }
            _ => {
                let Some(picker) = &self.picker else {
                    return Vec::new();
                };
                let label_style = Style::default()
                    .fg(composer_text(self.theme))
                    .add_modifier(Modifier::BOLD);
                let detail_color = composer_muted(self.theme);
                // `#query` shows the client matcher's score beside each row.
                let show_scores = picker_query_parts(kind, &picker.query).0;
                // Keep the second column aligned under the longest label in
                // the whole picker, not just the currently filtered rows.
                // Models use a wider separator; commands keep the `/` menu's
                // fixed command-name width.
                let model_width = if matches!(kind, PickerKind::Models | PickerKind::PlanModels) {
                    picker
                        .items
                        .iter()
                        .map(|item| glyphs::width(item.label.as_str()))
                        .max()
                        .unwrap_or(0)
                        .min(PICKER_LABEL_MAX)
                } else {
                    0
                };
                let detail_width = if matches!(
                    kind,
                    PickerKind::Models | PickerKind::PlanModels | PickerKind::Commands
                ) {
                    0
                } else {
                    picker
                        .items
                        .iter()
                        .filter(|item| {
                            item.detail
                                .as_deref()
                                .is_some_and(|detail| !detail.is_empty())
                        })
                        .map(|item| glyphs::width(item.label.as_str()))
                        .max()
                        .unwrap_or(0)
                        .min(PICKER_LABEL_MAX)
                };
                let separator = if matches!(kind, PickerKind::Models | PickerKind::PlanModels) {
                    "    "
                } else {
                    "  "
                };
                filtered
                    .iter()
                    .filter_map(|&index| picker.items.get(index).map(|item| (index, item)))
                    .map(|(index, item)| {
                        if kind == PickerKind::Commands && is_command_header(item) {
                            return ListItem::new(Line::from(Span::styled(
                                format!("{} {}", glyphs::current().caret, item.label),
                                Style::default()
                                    .fg(composer_accent(self.theme))
                                    .add_modifier(Modifier::BOLD),
                            )));
                        }
                        let label = match kind {
                            PickerKind::Timeline => item.label.clone(),
                            PickerKind::Models | PickerKind::PlanModels => {
                                pad_to(&truncate(&item.label, model_width), model_width)
                            }
                            PickerKind::Commands => pad_to(
                                &truncate(&item.label, COMMAND_NAME_WIDTH),
                                COMMAND_NAME_WIDTH,
                            ),
                            _ if item
                                .detail
                                .as_deref()
                                .is_some_and(|detail| !detail.is_empty()) =>
                            {
                                pad_to(&truncate(&item.label, detail_width), detail_width)
                            }
                            _ => item.label.clone(),
                        };
                        let mut spans = Vec::new();
                        // A picked row is what Enter will act on, so the mark has to
                        // survive scrolling and filtering: it belongs to the
                        // row, not the cursor.
                        if (kind == PickerKind::Diff || kind.takes_marks())
                            && picker.marks.contains(&item.value)
                        {
                            spans.push(Span::styled(
                                glyphs::pick("✓ ", "+ "),
                                Style::default()
                                    .fg(composer_success(self.theme))
                                    .add_modifier(Modifier::BOLD),
                            ));
                        }
                        spans.push(Span::styled(label, label_style));
                        if let Some(detail) = &item.detail {
                            if kind != PickerKind::Timeline && !detail.is_empty() {
                                spans.push(Span::styled(
                                    format!("{separator}{detail}"),
                                    Style::default().fg(detail_color),
                                ));
                            }
                        }
                        if show_scores {
                            if let Some(score) = picker.filter.scores.get(index) {
                                spans.push(Span::styled(
                                    format!("  #{score}"),
                                    Style::default().fg(detail_color),
                                ));
                            }
                        }
                        ListItem::new(Line::from(spans))
                    })
                    .collect()
            }
        }
    }

    /// Queue a preview request for the selected file or session row.
    pub(super) fn sync_picker_preview(&mut self, filtered: &[usize], selected: usize) {
        let Some(picker) = self.picker.as_ref() else {
            return;
        };
        let Some(provider) = picker.kind.preview_kind() else {
            return;
        };
        let Some(&index) = filtered.get(selected) else {
            return;
        };
        let value = match picker.kind {
            PickerKind::Sessions => self.sessions.get(index).map(|session| session.id.clone()),
            PickerKind::Files => picker.items.get(index).map(|item| item.value.clone()),
            // The row value is the checkpoint's user-message sequence, which is
            // exactly what the daemon needs to replay the snapshots after it.
            PickerKind::Rewind => picker.items.get(index).map(|item| item.value.clone()),
            _ => None,
        };
        let Some(value) = value else {
            return;
        };
        if picker.preview.key.as_deref() == Some(value.as_str()) {
            return;
        }
        let session_id = if matches!(picker.kind, PickerKind::Files | PickerKind::Rewind) {
            let Some(session_id) = self.focused_session_id() else {
                return;
            };
            Some(session_id)
        } else {
            None
        };
        if let Some(picker) = self.picker.as_mut() {
            picker.preview = PickerPreview {
                key: Some(value.clone()),
                text: None,
                rendered: None,
                rendered_width: 0,
                error: None,
                loading: true,
            };
            picker.preview_request = Some((provider.to_string(), session_id, value));
        }
    }

    /// Rebuild the local preview for the selected child agent when its live
    /// revision or the preview width changes. Unlike file/session previews
    /// this never hits the daemon: child events and thinking are already in
    /// the parent view.
    pub(super) fn sync_subagent_preview(
        &mut self,
        filtered: &[usize],
        selected: usize,
        width: usize,
    ) {
        if self.picker.as_ref().map(|picker| picker.kind) != Some(PickerKind::SubagentActivity) {
            return;
        }
        let Some(&index) = filtered.get(selected) else {
            return;
        };
        // The focused session is part of the key: two views can hold children
        // with the same id and revision, and the picker can survive a focus
        // change between frames.
        let Some(key) = self.focused_view().and_then(|view| {
            view.subagents_sorted()
                .get(index)
                .map(|(id, _)| format!("{}:{id}:{}:{width}", view.session.id, view.subagents_rev))
        }) else {
            return;
        };
        if self
            .picker
            .as_ref()
            .is_some_and(|picker| picker.preview.key.as_deref() == Some(key.as_str()))
        {
            return;
        }
        let rendered = {
            let Some(view) = self.focused_view() else {
                return;
            };
            let Some((_, agent)) = view.subagents_sorted().get(index).copied() else {
                return;
            };
            subagent_preview(agent, width, self.theme, Some(view.session.cwd.as_path()))
        };
        if let Some(picker) = &mut self.picker {
            picker.preview = PickerPreview {
                key: Some(key),
                text: None,
                rendered: Some(rendered),
                rendered_width: width,
                error: None,
                loading: false,
            };
        }
    }

    /// Rich preview for the session, file and child-agent panes. Returns
    /// `None` for other kinds (and while a session/file preview is still
    /// loading or failed), so the caller keeps using the plain-text path.
    pub(super) fn picker_preview_rich(
        &mut self,
        filtered: &[usize],
        height: usize,
        width: usize,
    ) -> Option<PreviewRendered> {
        let (kind, index) = {
            let picker = self.picker.as_ref()?;
            (picker.kind, *filtered.get(picker.selected)?)
        };
        match kind {
            PickerKind::SubagentActivity => self
                .picker
                .as_ref()?
                .preview
                .rendered
                .clone()
                .map(|preview| preview.tail(height)),
            PickerKind::Files => {
                let (path, text) = {
                    let picker = self.picker.as_ref()?;
                    let path = picker
                        .preview
                        .key
                        .clone()
                        .or_else(|| picker.items.get(index).map(|item| item.value.clone()))?;
                    (path, picker.preview.text.clone()?)
                };
                // The highlight pass is stateful and not free; keep the
                // wrapped result until the pane width or the selected row
                // changes (both reset `rendered`).
                if let Some(picker) = self.picker.as_ref() {
                    if picker.preview.rendered_width == width {
                        if let Some(preview) = &picker.preview.rendered {
                            return Some(preview.clone());
                        }
                    }
                }
                let preview = file_preview_rendered(&path, &text, self.theme);
                if let Some(picker) = &mut self.picker {
                    picker.preview.rendered = Some(preview.clone());
                    picker.preview.rendered_width = width;
                }
                Some(preview)
            }
            PickerKind::Sessions => {
                let text = {
                    let picker = self.picker.as_ref()?;
                    if picker.preview.rendered_width == width {
                        if let Some(preview) = &picker.preview.rendered {
                            return Some(preview.clone().tail(height));
                        }
                    }
                    picker.preview.text.clone()?
                };
                let base = self.sessions.get(index).map(|session| session.cwd.clone());
                let rendered = crate::tui::markdown::render_preview(
                    &text,
                    width,
                    self.theme,
                    "",
                    true,
                    base.as_deref(),
                );
                let preview = PreviewRendered {
                    lines: rendered.lines,
                    math: rendered.images,
                    bytes: text.len(),
                };
                if let Some(picker) = &mut self.picker {
                    picker.preview.rendered = Some(preview.clone());
                    picker.preview.rendered_width = width;
                }
                Some(preview.tail(height))
            }
            PickerKind::Diff => {
                let (value, text) = {
                    let picker = self.picker.as_ref()?;
                    let item = picker.items.get(index)?;
                    (item.value.clone(), item.preview.clone()?)
                };
                // The notes row and the "no changes" row are prose, not a
                // patch: leave them to the wrapped plain-text path.
                if value.starts_with('<') {
                    return None;
                }
                let theme = self.theme;
                // The pane height is part of the key: the preview is cut to
                // one screen, so a resize must rebuild it.
                let key = format!("{value}\u{1}{height}");
                if let Some(picker) = self.picker.as_ref() {
                    if picker.preview.rendered_width == width
                        && picker.preview.key.as_deref() == Some(key.as_str())
                    {
                        if let Some(preview) = &picker.preview.rendered {
                            return Some(preview.clone());
                        }
                    }
                }
                let base = dialog_background(theme);
                let rows = crate::tui::diff::rows(&[], Some(&text));
                // `vim -d`: the old file on the left, the new file on the
                // right, one stateful highlighter per side.
                let mut lines = match crate::tui::diff::DiffRenderer::new(
                    &rows, width, &value, theme, "", base,
                ) {
                    Some(mut renderer) => renderer.render(&rows, false, &[], 0),
                    // Too narrow for two code columns: fall back to the
                    // unified highlighted form instead of a squeezed one.
                    None => crate::tui::diff::highlight_diff(
                        &text.lines().map(str::to_string).collect::<Vec<_>>(),
                        Some(&value),
                        theme,
                        base,
                    ),
                };
                // The pane does not scroll; the overlay opened by Enter holds
                // the rest of the patch.
                let keep = height.max(1);
                if lines.len() > keep {
                    let hidden = lines.len().saturating_sub(keep.saturating_sub(1));
                    lines.truncate(keep.saturating_sub(1));
                    lines.push(Line::from(Span::styled(
                        format!("… {hidden} more line(s) · Enter opens the full diff"),
                        Style::default().fg(composer_muted(theme)),
                    )));
                }
                let preview = PreviewRendered {
                    lines,
                    math: Vec::new(),
                    bytes: text.len(),
                };
                if let Some(picker) = &mut self.picker {
                    picker.preview.key = Some(key);
                    picker.preview.rendered = Some(preview.clone());
                    picker.preview.rendered_width = width;
                }
                Some(preview)
            }
            _ => None,
        }
    }

    /// Paint display-math and Markdown-image thumbnails inside the picker
    /// preview pane. `math` anchors are relative to the first visible line.
    fn draw_preview_images(
        &self,
        frame: &mut Frame,
        area: Rect,
        math: &[crate::tui::math_image::Placement],
    ) {
        if !crate::tui::math_image::enabled() {
            return;
        }
        // The preview block draws a one-cell left border.
        let inner = Rect {
            x: area.x.saturating_add(1),
            width: area.width.saturating_sub(1),
            ..area
        };
        for placement in math {
            if placement.line >= inner.height as usize {
                continue;
            }
            let rect = Rect {
                x: inner.x.saturating_add(placement.column),
                y: inner.y.saturating_add(placement.line as u16),
                width: placement.image.cols,
                height: placement.image.rows,
            }
            .intersection(inner);
            if rect.width == 0 || rect.height == 0 {
                continue;
            }
            crate::tui::math_image::paint(frame, rect, &placement.image);
        }
    }

    /// Right-pane preview lines for the selected picker row. `height` bounds how
    /// much of a fetched file is copied; the draw path only needs one screen.
    pub(super) fn picker_preview_lines(&self, filtered: &[usize], height: usize) -> Vec<String> {
        let Some(picker) = &self.picker else {
            return Vec::new();
        };
        let Some(&index) = filtered.get(picker.selected) else {
            return Vec::new();
        };
        match picker.kind {
            PickerKind::SubagentActivity => {
                if let Some(text) = &picker.preview.text {
                    return preview_tail(text, height);
                }
                vec!["select a sub-agent".into()]
            }
            PickerKind::Sessions => {
                if let Some(text) = &picker.preview.text {
                    return preview_tail(text, height);
                }
                let Some(session) = self.sessions.get(index) else {
                    return Vec::new();
                };
                let mut lines = vec![
                    session.name.clone(),
                    String::new(),
                    format!("id          {}", session.id),
                    format!("status      {}", session.status.as_str()),
                    format!("cwd         {}", session.cwd.display()),
                    format!("mode        {}", session.mode.as_str()),
                ];
                if let Some(worktree) = &session.worktree {
                    lines.push(format!("worktree    {}", worktree.display()));
                }
                lines.push(format!(
                    "model       {}",
                    session.model.as_deref().unwrap_or("(daemon default)")
                ));
                if let Some(error) = &picker.preview.error {
                    lines.push(String::new());
                    lines.push(format!("conversation preview: {error}"));
                } else if picker.preview.loading {
                    lines.push(String::new());
                    lines.push("loading conversation…".into());
                }
                lines
            }
            PickerKind::Files => {
                if let Some(text) = &picker.preview.text {
                    return preview_head(text, height);
                }
                if let Some(error) = &picker.preview.error {
                    return vec![format!("preview: {error}")];
                }
                if picker.preview.loading {
                    return vec!["loading file…".into()];
                }
                let Some(item) = picker.items.get(index) else {
                    return Vec::new();
                };
                item.preview
                    .as_ref()
                    .map(|preview| preview_head(preview, height))
                    .unwrap_or_else(|| vec![item.label.clone()])
            }
            // What a rewind would put back, from the daemon's snapshots. Until
            // that reply lands the row's own preview (the message being
            // rewound to) stands in, so the pane is never blank.
            PickerKind::Rewind => {
                if let Some(text) = &picker.preview.text {
                    return preview_head(text, height);
                }
                if let Some(error) = &picker.preview.error {
                    return vec![format!("snapshot preview: {error}")];
                }
                if picker.preview.loading {
                    return vec!["reading snapshots…".into()];
                }
                let Some(item) = picker.items.get(index) else {
                    return Vec::new();
                };
                item.preview
                    .as_ref()
                    .map(|preview| preview_head(preview, height))
                    .unwrap_or_else(|| vec![item.label.clone()])
            }
            _ => {
                let Some(item) = picker.items.get(index) else {
                    return Vec::new();
                };
                if let Some(preview) = &item.preview {
                    preview_head(preview, height)
                } else if let Some(detail) = &item.detail {
                    vec![item.label.clone(), String::new(), detail.clone()]
                } else {
                    vec![item.label.clone()]
                }
            }
        }
    }
}

/// Columns the preview keeps for itself so a code line does not wrap.
const PICKER_PREVIEW_MIN: u16 = 56;

/// Rasterise the opened image's source at the dialog's inner box size.
///
/// One decode per open: the caller stores the result so a redraw only copies
/// the encoded protocol. Every failure mode — images disabled, no source, a
/// missing file, an undecodable payload, a remote still downloading — returns
/// `None`, which the dialog shows as `image unavailable`.
fn magnify_source(
    source: &math_image::ImageSource,
    base: Option<&Path>,
    cols: u16,
    rows: u16,
) -> Option<math_image::MathImage> {
    if cols == 0 || rows == 0 || !math_image::enabled() {
        return None;
    }
    match source {
        math_image::ImageSource::File(path) => {
            math_image::render_file(path, base, Some(cols), Some(rows))
        }
        math_image::ImageSource::DataUri(uri) => {
            math_image::render_data_uri(uri, Some(cols), Some(rows))
        }
        math_image::ImageSource::Base64(data) => {
            math_image::render_base64(data, Some(cols), Some(rows))
        }
        math_image::ImageSource::Remote(url) => {
            math_image::render_remote(url, Some(cols), Some(rows))
        }
        math_image::ImageSource::None => None,
    }
}

/// Width of a picker's list column. It is a fixed share of the dialog rather
/// than a measurement of the rows or the preview, so the split does not jump
/// when the cursor moves between short and long entries and a lazy preview is
/// still loading. Two constraints decide it: the list never takes more than
/// 45% of the dialog, and the preview always keeps [`PICKER_PREVIEW_MIN`].
fn picker_list_width(kind: PickerKind, width: u16) -> u16 {
    // The live sub-agent rail is a status strip, not a file list: a third of
    // the dialog keeps the child name and its status readable while the
    // preview keeps the rest.
    if kind == PickerKind::SubagentActivity {
        return (width / 3).clamp(30, 34);
    }
    // A session row carries a pane number, a status icon, a padded name, the
    // origin marker, an id and a cwd, so it needs half the dialog to stay
    // readable. The preview beside it is a conversation, not code.
    if kind == PickerKind::Sessions {
        return (width / 2).clamp(30, width.saturating_sub(20));
    }
    let share = (u32::from(width) * 45 / 100) as u16;
    share.min(width.saturating_sub(PICKER_PREVIEW_MIN)).max(26)
}

/// Shared suggestion panel above the prompt. Used by the `/` command menu and
/// the `/cd` directory completion, so both keep the same marker/selection
/// styling and column alignment.
fn draw_suggestion_panel(
    frame: &mut Frame,
    input_area: Rect,
    title: &str,
    rows: &[(String, String)],
    cursor: usize,
    name_width: usize,
    theme: Theme,
) {
    if input_area.y < 3 || rows.is_empty() {
        return;
    }
    let height = (rows.len() as u16 + 2)
        .min(15)
        .min(input_area.y.saturating_sub(1));
    let visible = height.saturating_sub(2) as usize;
    if visible == 0 {
        return;
    }
    let cursor = cursor.min(rows.len() - 1);
    let start = cursor.saturating_sub(visible.saturating_sub(1));
    let width = input_area.width.min(88);
    let rect = Rect::new(input_area.x, input_area.y - height, width, height);
    frame.render_widget(Clear, rect);

    let panel = composer_background(theme);
    let muted = composer_muted(theme);
    let text = composer_text(theme);
    let accent = composer_accent(theme);
    let inner = width.saturating_sub(2) as usize;
    let marker_width = 3usize;
    let name_width = name_width.min(inner.saturating_sub(marker_width + 2));
    let desc_width = inner
        .saturating_sub(marker_width + name_width)
        .saturating_sub(2);
    let mut lines = Vec::new();
    for (offset, (name, description)) in rows.iter().skip(start).take(visible).enumerate() {
        let index = start + offset;
        let selected = index == cursor;
        let row_bg = if selected { COMPOSER_SELECTION } else { panel };
        let marker_style = if selected {
            Style::default()
                .fg(accent)
                .bg(row_bg)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(muted).bg(row_bg)
        };
        let name_style = if selected {
            Style::default()
                .fg(accent)
                .bg(row_bg)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(text).bg(row_bg)
        };
        let desc_style = if selected {
            Style::default().fg(text).bg(row_bg)
        } else {
            Style::default().fg(muted).bg(row_bg)
        };
        let name = pad_to(&truncate(name, name_width), name_width);
        let description = pad_to(&truncate(description, desc_width), desc_width);
        let gap = inner.saturating_sub(marker_width + name_width + desc_width);
        lines.push(Line::from(vec![
            Span::styled(
                format!(
                    " {} ",
                    if selected {
                        glyphs::current().selected
                    } else {
                        " "
                    }
                ),
                marker_style,
            ),
            Span::styled(name, name_style),
            Span::styled(" ".repeat(gap), desc_style),
            Span::styled(description, desc_style),
        ]));
    }
    let title_left = Line::from(Span::styled(
        title.to_string(),
        Style::default()
            .fg(accent)
            .bg(panel)
            .add_modifier(Modifier::BOLD),
    ));
    let block = Block::default()
        .borders(Borders::ALL)
        .border_set(glyphs::border_set())
        .border_style(Style::default().fg(accent).bg(panel))
        .style(Style::default().bg(panel))
        .title_style(Style::default().bg(panel))
        .title_top(title_left);
    frame.render_widget(
        Paragraph::new(lines)
            .block(block)
            .style(Style::default().fg(text).bg(panel)),
        rect,
    );
}

/// Rendered view of the selected child agent: identity/status plus its recent
/// event log and still-streaming thinking. Unlike the old plain-string
/// preview, Markdown image anchors and display-math placements survive so the
/// picker pane can paint them. Older events are dropped first so a long-running
/// child does not make every picker frame re-render its entire history.
fn subagent_preview(
    agent: &Subagent,
    width: usize,
    theme: Theme,
    base: Option<&std::path::Path>,
) -> PreviewRendered {
    const MAX_EVENTS: usize = 300;
    const MAX_BYTES: usize = 64 * 1024;

    let status = match agent.status {
        transcript::SubagentStatus::Running => "running",
        transcript::SubagentStatus::Completed => "done",
        transcript::SubagentStatus::Failed => "failed",
    };
    let mut preview = PreviewRendered::default();
    for line in [
        agent.name.clone(),
        String::new(),
        format!("status      {status}"),
        format!("call        {}", agent.call_id),
        format!("events      {}", agent.events.len()),
        String::new(),
        format!(
            "{rule} live activity {rule}",
            rule = glyphs::repeat_to(glyphs::current().rule, 2)
        ),
    ] {
        preview.lines.push(Line::from(line));
    }
    let start = agent.events.len().saturating_sub(MAX_EVENTS);
    if start > 0 {
        preview
            .lines
            .push(Line::from(format!("… {start} older event(s)")));
    }
    let rendered = transcript::render_events(&agent.events[start..], width, theme, base);
    append_preview(&mut preview, rendered.lines, rendered.math);
    if !agent.reasoning.trim().is_empty() {
        preview.lines.push(Line::from(""));
        preview.lines.push(Line::from(format!(
            "{} Thinking…",
            crate::tui::transcript::thinking_icon()
        )));
        append_markdown_preview(&mut preview, &agent.reasoning, width, theme, base);
    }
    if !agent.text.trim().is_empty() {
        preview.lines.push(Line::from(""));
        preview.lines.push(Line::from(format!(
            "{} Answer{}",
            glyphs::pick("✎", "e"),
            glyphs::current().ellipsis
        )));
        append_markdown_preview(&mut preview, &agent.text, width, theme, base);
    }
    if let Some(error) = agent
        .error
        .as_deref()
        .filter(|text| !text.trim().is_empty())
    {
        preview.lines.push(Line::from(""));
        preview.lines.push(Line::from(format!("! {error}")));
    }
    if agent.events.is_empty() {
        if let Some(result) = agent
            .result
            .as_deref()
            .filter(|text| !text.trim().is_empty())
        {
            preview.lines.push(Line::from(""));
            preview.lines.push(Line::from(result.to_string()));
        }
    }
    preview.bytes = preview
        .lines
        .iter()
        .map(|line| line_text(line).len() + 1)
        .sum();
    trim_preview(preview, MAX_BYTES)
}

fn append_preview(
    preview: &mut PreviewRendered,
    lines: Vec<Line<'static>>,
    math: Vec<crate::tui::math_image::Placement>,
) {
    let offset = preview.lines.len();
    preview.lines.extend(lines);
    for mut placement in math {
        placement.line += offset;
        preview.math.push(placement);
    }
}

fn append_markdown_preview(
    preview: &mut PreviewRendered,
    text: &str,
    width: usize,
    theme: Theme,
    base: Option<&std::path::Path>,
) {
    let rendered = crate::tui::markdown::render_preview(text, width, theme, "  ", true, base);
    append_preview(preview, rendered.lines, rendered.images);
}

/// Drop the oldest lines until the preview fits the byte budget, keeping the
/// image anchors aligned with the lines that remain.
fn trim_preview(mut preview: PreviewRendered, max_bytes: usize) -> PreviewRendered {
    if preview.bytes <= max_bytes {
        return preview;
    }
    let mut total = preview.bytes;
    let mut cut = 0;
    while total > max_bytes && cut < preview.lines.len() {
        total = total.saturating_sub(line_text(&preview.lines[cut]).len() + 1);
        cut += 1;
    }
    if cut > 0 {
        preview.lines.drain(..cut);
        preview.math.retain(|placement| placement.line >= cut);
        for placement in &mut preview.math {
            placement.line -= cut;
        }
    }
    preview.bytes = total;
    preview
}

fn line_text(line: &Line<'_>) -> String {
    line.spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect()
}

/// First `height` source lines. Each source line wraps to at least one display
/// line, so this is enough to fill a preview pane.
fn preview_head(text: &str, height: usize) -> Vec<String> {
    text.lines()
        .take(height.max(1))
        .map(str::to_string)
        .collect()
}

/// Render a daemon file preview as syntax-highlighted rows.
///
/// The daemon sends `{line:>4} │ {text}`. The gutter is split off so only the
/// source text reaches the highlighter. Each source line stays on one row: the
/// pane clips long lines on the right instead of wrapping them, so `/fzf`
/// previews keep the file's real line numbers aligned.
pub(super) fn file_preview_rendered(path: &str, text: &str, theme: Theme) -> PreviewRendered {
    let mut highlighter = CodeHighlighter::new(path, theme);
    let gutter_style = Style::default().fg(composer_muted(theme));
    let mut rows: Vec<Line<'static>> = Vec::new();
    for raw in text.lines() {
        let (prefix, content) = split_file_preview_line(raw);
        let content = content.replace('\t', "    ");
        let spans = highlighter.spans(&content);
        let mut line = Vec::with_capacity(spans.len() + 1);
        line.push(Span::styled(prefix.to_string(), gutter_style));
        line.extend(spans);
        rows.push(Line::from(line));
    }
    if rows.is_empty() {
        rows.push(Line::from(Span::styled(String::new(), gutter_style)));
    }
    PreviewRendered {
        lines: rows,
        math: Vec::new(),
        bytes: text.len(),
    }
}

/// Separate the `   12 │ ` gutter from a preview line. A line without a
/// numeric gutter (binary notice, empty file) comes back whole.
fn split_file_preview_line(line: &str) -> (&str, &str) {
    if let Some(index) = line.find(" │ ") {
        let prefix = &line[..index];
        if !prefix.trim().is_empty() && prefix.chars().all(|ch| ch.is_ascii_digit() || ch == ' ') {
            return line.split_at(index + " │ ".len());
        }
    }
    ("", line)
}

/// Last `height` source lines, used for conversations where the newest output
/// matters more than the oldest.
fn preview_tail(text: &str, height: usize) -> Vec<String> {
    let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
    let keep = height.max(1);
    if lines.len() > keep {
        lines.drain(..lines.len() - keep);
    }
    lines
}

/// Unified fallback used when the pane is too narrow for two code columns.
fn unified_review_body(
    approval: &PendingApproval,
    theme: Theme,
    width: usize,
    interactive: bool,
    cursor: usize,
) -> Vec<Line<'static>> {
    let mut body = Vec::new();
    if interactive {
        for (index, hunk) in approval.hunks.iter().enumerate() {
            let selected = approval.selected.get(index).copied().unwrap_or(true);
            let focused = index == cursor;
            for (line_index, line) in hunk.lines.iter().enumerate() {
                if line_index == 0 {
                    let marker = if focused {
                        glyphs::pick("▸ ", "> ")
                    } else {
                        "  "
                    };
                    let check = if selected { "[x] " } else { "[ ] " };
                    let style = if focused {
                        Style::default()
                            .fg(composer_focus(theme))
                            .add_modifier(Modifier::BOLD)
                    } else if selected {
                        Style::default().fg(composer_accent(theme))
                    } else {
                        Style::default().fg(composer_muted(theme))
                    };
                    body.push(Line::from(Span::styled(
                        truncate(&format!("{marker}{check}{line}"), width),
                        style,
                    )));
                } else {
                    body.push(Line::from(Span::styled(
                        truncate(&format!("    {line}"), width),
                        diff_line_style(line, theme),
                    )));
                }
            }
        }
    } else {
        for line in approval.diff.as_deref().unwrap_or("").lines() {
            body.push(Line::from(Span::styled(
                truncate(line, width),
                diff_line_style(line, theme),
            )));
        }
    }
    body
}

/// Visible slice of the deny-reason buffer and the caret column inside it.
/// Keeps the caret on screen: long reasons scroll horizontally instead of
/// being clipped at the right edge. A leading `…` marks hidden text.
fn reason_window(text: &str, cursor: usize, width: usize) -> (String, u16) {
    let chars: Vec<char> = text.chars().collect();
    let cursor = cursor.min(chars.len());
    let width = width.max(1);
    let char_width = |ch: char| glyphs::char_width(ch);
    let tail_width =
        |start: usize| -> usize { chars[start..].iter().map(|ch| char_width(*ch)).sum() };

    // Prefer showing the tail; stop scrolling once the caret would fall behind
    // the window's left edge.
    let mut start = 0usize;
    while start < cursor && tail_width(start) + usize::from(start > 0) > width {
        start += 1;
    }

    let prefix = start > 0;
    let mut used = usize::from(prefix);
    let mut end = start;
    while end < chars.len() {
        let next = used + char_width(chars[end]);
        if next > width {
            break;
        }
        used = next;
        end += 1;
    }

    let mut visible = String::new();
    if prefix {
        visible.push('…');
    }
    visible.extend(chars[start..end].iter());
    let hidden_caret = chars[start..cursor.min(end)]
        .iter()
        .map(|ch| char_width(*ch))
        .sum::<usize>();
    let caret = usize::from(prefix) + hidden_caret;
    (visible, caret as u16)
}

/// A coordinator's own session stays `Idle` while its workers run, because the
/// coordinator is not executing a turn itself. The picker still shows the solid
/// running dot so a project with live workers does not look asleep.
fn session_dot_status(session: &Session, sessions: &[Session]) -> SessionStatus {
    if session.status != SessionStatus::Idle || !session.is_coordinator() {
        return session.status;
    }
    let busy_worker = sessions.iter().any(|worker| {
        !worker.is_coordinator()
            && !worker.is_agent()
            && !worker.archived
            && worker.project_id == session.project_id
            && worker.status.is_busy()
    });
    if busy_worker {
        SessionStatus::Running
    } else {
        session.status
    }
}

#[cfg(test)]
mod tests {
    use super::super::*;
    use super::{picker_list_width, session_dot_status, PickerKind};

    fn session(id: &str, role: eix_core::ProjectRole, project: Option<&str>) -> Session {
        let mut session = Session::new(id, id.to_string(), "/tmp");
        session.role = role;
        session.project_id = project.map(str::to_string);
        session
    }

    #[test]
    fn a_coordinator_with_busy_workers_shows_the_solid_dot() {
        let mut lead = session("coord", eix_core::ProjectRole::Coordinator, Some("prj"));
        lead.status = SessionStatus::Idle;
        let mut worker = session("worker", eix_core::ProjectRole::Worker, Some("prj"));
        worker.status = SessionStatus::Running;
        let sessions = vec![lead.clone(), worker];
        assert_eq!(session_dot_status(&lead, &sessions), SessionStatus::Running);

        // No worker running: the coordinator keeps its hollow idle dot.
        assert_eq!(
            session_dot_status(&lead, &[lead.clone()]),
            SessionStatus::Idle
        );
        // A worker with its own approval or question still counts as live.
        let mut waiting = session("waiting", eix_core::ProjectRole::Worker, Some("prj"));
        waiting.status = SessionStatus::AwaitingApproval;
        assert_eq!(
            session_dot_status(&lead, &[lead.clone(), waiting]),
            SessionStatus::Running
        );
        // Workers from another project do not wake this coordinator.
        let mut other = session("other", eix_core::ProjectRole::Worker, Some("else"));
        other.status = SessionStatus::Running;
        assert_eq!(
            session_dot_status(&lead, &[lead.clone(), other]),
            SessionStatus::Idle
        );
        // The override is only for an idle coordinator: its own attention wins.
        let mut attention = lead.clone();
        attention.status = SessionStatus::AwaitingApproval;
        let mut live = session("live", eix_core::ProjectRole::Worker, Some("prj"));
        live.status = SessionStatus::Running;
        assert_eq!(
            session_dot_status(&attention, &[attention.clone(), live]),
            SessionStatus::AwaitingApproval
        );
    }

    #[test]
    fn picker_list_width_is_a_fixed_share_of_the_dialog() {
        // 45% of the dialog until the preview hits its floor, so every picker
        // splits the same way no matter which row is selected or whether its
        // preview has loaded.
        assert_eq!(picker_list_width(PickerKind::Files, 240), 108);
        assert_eq!(picker_list_width(PickerKind::Files, 128), 57);
        // Below 125 columns the preview floor wins over the share.
        assert_eq!(picker_list_width(PickerKind::Files, 120), 54);
        assert_eq!(picker_list_width(PickerKind::Files, 94), 38);
        // A narrow dialog keeps the list readable instead of collapsing it.
        assert_eq!(picker_list_width(PickerKind::Files, 64), 26);
        // Session rows carry a cwd, so that picker keeps half the dialog.
        assert_eq!(picker_list_width(PickerKind::Sessions, 120), 60);
        assert_eq!(picker_list_width(PickerKind::Sessions, 94), 47);
        // The sub-agent strip keeps its own fixed, narrow rail.
        assert_eq!(picker_list_width(PickerKind::SubagentActivity, 240), 34);
        assert_eq!(picker_list_width(PickerKind::SubagentActivity, 78), 30);
    }
}
