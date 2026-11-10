//! The `/stats` sidebar: charts beside the panes, never in the way.
//!
//! Unlike the read-only overlays in [`super::overlay`], this surface is not
//! modal. It takes the right fifth of the frame, intercepts no keys, and tracks
//! the focused pane. The plots built from the transcript are rebuilt from
//! `events_rev`, so a running turn redraws them as it goes; the token ledger
//! comes from the daemon and is repolled on a slow timer.

use super::*;

impl App {
    /// Whether `/stats` is on screen. The sidebar owns no keys: panes keep
    /// focus, the prompt keeps typing, and `Esc` stays with whatever else
    /// claims it.
    pub(super) fn stats_sidebar_open(&self) -> bool {
        self.stats_sidebar.is_some()
    }

    /// `/stats` toggles the sidebar instead of opening a modal overlay.
    pub(super) fn toggle_stats(&mut self, tx: &UnboundedSender<Command>) {
        if self.stats_sidebar.take().is_some() {
            self.status = "stats: closed".into();
            return;
        }
        let Some(session_id) = self.focused_session_id() else {
            self.status = "stats: no session".into();
            return;
        };
        self.stats_sidebar = Some(StatsSidebar::new(session_id));
        self.status = "stats: reading ledger…".into();
        self.poll_stats(tx);
    }

    /// Keep the sidebar pointed at the focused pane and its latest transcript.
    pub(super) fn sync_stats(&mut self, tx: &UnboundedSender<Command>) {
        if self.stats_sidebar.is_none() {
            return;
        }
        let focused = self.focused;
        let Some(view) = self.views.get(focused) else {
            self.stats_sidebar = None;
            return;
        };
        let session_id = view.session.id.clone();
        let rev = view.events_rev;
        if let Some(sidebar) = self.stats_sidebar.as_mut() {
            // Switching panes switches the numbers: a different session means
            // a different ledger, so drop the old one rather than showing
            // another pane's tokens under this pane's title.
            if sidebar.session_id != session_id {
                *sidebar = StatsSidebar::new(session_id);
            }
            if sidebar.rev != rev {
                sidebar.rev = rev;
                if let Some(info) = sidebar.info.as_ref() {
                    sidebar.data = insights::collect(info, &view.events);
                }
            }
        }
        self.poll_stats(tx);
    }

    /// Fill the charts from a ledger reply. A reply for a pane the user already
    /// left is dropped: moving the focus back would undo their switch.
    pub(super) fn update_stats(&mut self, session_id: &str, info: eix_core::ContextLedgerResult) {
        if self.stats_sidebar.is_none() {
            return;
        }
        let focused = self.focused;
        let Some(view) = self.views.get(focused) else {
            return;
        };
        let Some(sidebar) = self.stats_sidebar.as_mut() else {
            return;
        };
        if sidebar.session_id != session_id {
            return;
        }
        // An idle poll usually returns the same ledger. Rebuilding the charts
        // walks every event, so only do it when the transcript or the numbers
        // actually changed.
        let changed = sidebar.rev != view.events_rev || sidebar.info.as_ref() != Some(&info);
        if changed {
            sidebar.data = insights::collect(&info, &view.events);
        }
        sidebar.rev = view.events_rev;
        sidebar.info = Some(info);
    }

    /// Ask the daemon for the ledger, at most once per `STATS_REFRESH`.
    fn poll_stats(&mut self, tx: &UnboundedSender<Command>) {
        let Some(sidebar) = self.stats_sidebar.as_mut() else {
            return;
        };
        let due = sidebar
            .requested
            .is_none_or(|at| at.elapsed() >= STATS_REFRESH);
        if !due {
            return;
        }
        sidebar.requested = Some(Instant::now());
        let _ = tx.send(Command::Stats {
            session_id: sidebar.session_id.clone(),
        });
    }

    pub(super) fn draw_stats_sidebar(&mut self, frame: &mut Frame, rect: Rect) {
        let Some(sidebar) = self.stats_sidebar.as_ref() else {
            return;
        };
        let theme = self.theme;
        let dialog_bg = dialog_background(theme);
        let accent = composer_accent(theme);
        let muted = composer_muted(theme);
        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(accent).bg(dialog_bg))
            .style(Style::default().bg(dialog_bg))
            .title(Span::styled(
                format!(" stats · {} ", short_id(&sidebar.session_id)),
                Style::default().fg(accent).bg(dialog_bg),
            ))
            .title_bottom(Span::styled(
                " /stats to hide ",
                Style::default().fg(muted).bg(dialog_bg),
            ));
        let inner = block.inner(rect);
        frame.render_widget(Clear, rect);
        frame.render_widget(block, rect);
        let body: Vec<Line> = if sidebar.info.is_some() {
            insights::report(&sidebar.data, theme, inner.width as usize)
        } else {
            vec![Line::from(Span::styled(
                "reading ledger…",
                Style::default().fg(muted),
            ))]
        };
        frame.render_widget(
            Paragraph::new(body).style(Style::default().fg(composer_text(theme)).bg(dialog_bg)),
            inner,
        );
        repaint_overlay(frame, rect);
    }
}
