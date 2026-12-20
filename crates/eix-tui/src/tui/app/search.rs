//! Transcript search.

use super::*;

impl App {
    /// Search the focused session transcript, Vim style. `/` starts forward,
    /// `?` and `#` start backward. An empty query repeats the last search.
    pub(super) fn search_transcript(&mut self, query: &str, forward: bool) {
        let query = query.trim();
        let query = if query.is_empty() {
            self.transcript_search
                .as_ref()
                .map(|search| search.query.clone())
                .unwrap_or_default()
        } else {
            query.to_string()
        };
        if query.is_empty() {
            self.status = "no previous search".into();
            return;
        }
        if let Some(view) = self.focused_view_mut() {
            view.ensure_text_lines();
        }
        let Some(view) = self.focused_view() else {
            self.status = "no session to search".into();
            return;
        };
        // Everything read from the view first, so the mutable borrow below is
        // not held across it.
        let session_id = view.session.id.clone();
        // `ensure_text_lines` above bumped `text_lines_rev` on a rebuild, so the
        // key changes exactly when the text does. A hit returns the list built
        // for this session, query and revision without touching the lines.
        let rev = view.text_lines_rev;
        let start = view.scroll;
        let needle = query.to_lowercase();
        let matches: Rc<Vec<usize>> = match self
            .focused_view_mut()
            .and_then(|view| view.search_cache.lookup(&session_id, &needle, rev))
        {
            Some(hits) => hits,
            None => {
                let Some(view) = self.focused_view_mut() else {
                    self.status = "no session to search".into();
                    return;
                };
                // One full scan for this key. `store` also refreshes the
                // lower-cased copy in place when the text revision moved.
                let hits = view
                    .search_cache
                    .store(&session_id, &needle, rev, &view.text_lines);
                view.search_scans = view.search_scans.saturating_add(1);
                hits
            }
        };
        if matches.is_empty() {
            self.transcript_search = Some(TranscriptSearch {
                session_id,
                query,
                matches: matches.as_ref().clone(),
                current: 0,
                forward,
            });
            self.status = "no matches".into();
            return;
        }
        let current = if forward {
            matches.iter().position(|line| *line >= start).unwrap_or(0)
        } else {
            matches
                .iter()
                .rposition(|line| *line < start)
                .unwrap_or(matches.len() - 1)
        };
        let line = matches[current];
        let total = matches.len();
        let query = query.clone();
        self.transcript_search = Some(TranscriptSearch {
            session_id,
            query: query.clone(),
            matches: matches.as_ref().clone(),
            current,
            forward,
        });
        if let Some(view) = self.focused_view_mut() {
            view.follow = false;
            view.scroll = line.saturating_sub(2);
        }
        self.status = format!(
            "{}{} · {}/{}",
            if forward { "/" } else { "?" },
            query,
            current + 1,
            total
        );
    }

    /// Move to the next/previous match from the current in-session search.
    pub(super) fn search_transcript_next(&mut self, reverse: bool) {
        let Some(session_id) = self.focused_view().map(|view| view.session.id.clone()) else {
            return;
        };
        let Some(search) = self.transcript_search.as_mut() else {
            return;
        };
        if search.session_id != session_id || search.matches.is_empty() {
            return;
        }
        let len = search.matches.len();
        search.current = if reverse {
            (search.current + len - 1) % len
        } else {
            (search.current + 1) % len
        };
        let line = search.matches[search.current];
        let current = search.current + 1;
        let query = search.query.clone();
        let forward = search.forward;
        if let Some(view) = self.focused_view_mut() {
            view.follow = false;
            view.scroll = line.saturating_sub(2);
        }
        self.status = format!(
            "{}{} · {}/{}",
            if forward { "/" } else { "?" },
            query,
            current,
            len
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One pane whose plain text is set directly: `ensure_text_lines` returns
    /// early while `text_lines_valid`, so the search reads exactly these lines.
    fn app_with_text(id: &str, lines: &[&str]) -> App {
        let mut app = App::new(None);
        let view = SessionView::new(Session::new(id, "session", "/tmp"), Vec::new());
        app.views.push(view);
        let view = app.views.first_mut().expect("one view");
        view.text_lines = lines.iter().map(|line| line.to_string()).collect();
        view.text_lines_valid = true;
        view.line_count = view.text_lines.len();
        app.connected = true;
        app
    }

    fn scans(app: &App) -> u64 {
        app.views[0].search_scans
    }

    #[test]
    fn a_repeated_query_scans_once() {
        let mut app = app_with_text("s1", &["alpha one", "beta", "alpha two"]);
        app.search_transcript("alpha", true);
        assert_eq!(scans(&app), 1);
        assert_eq!(
            app.transcript_search.as_ref().map(|search| &search.matches),
            Some(&vec![0usize, 2])
        );

        // The same query again: a hit, so no second scan and the same hits.
        app.search_transcript("alpha", true);
        assert_eq!(scans(&app), 1, "a repeated query must not rescan");
        assert_eq!(
            app.transcript_search.as_ref().map(|search| &search.matches),
            Some(&vec![0usize, 2])
        );
    }

    #[test]
    fn a_text_rebuild_rescans_the_same_query() {
        let mut app = app_with_text("s1", &["alpha one"]);
        app.search_transcript("alpha", true);
        assert_eq!(scans(&app), 1);

        // What a rebuild does: new lines and a new revision.
        let view = app.views.first_mut().expect("one view");
        view.text_lines = vec!["alpha two".to_string(), "alpha three".to_string()];
        view.text_lines_rev = view.text_lines_rev.wrapping_add(1);
        view.text_lines_valid = true;
        view.line_count = view.text_lines.len();

        app.search_transcript("alpha", true);
        assert_eq!(scans(&app), 2, "new text must be scanned again");
        assert_eq!(
            app.transcript_search.as_ref().map(|search| &search.matches),
            Some(&vec![0usize, 1])
        );
    }

    #[test]
    fn switching_sessions_does_not_reuse_the_old_hits() {
        let mut app = app_with_text("s1", &["alpha one", "alpha two"]);
        app.search_transcript("alpha", true);
        assert_eq!(
            app.transcript_search.as_ref().map(|search| &search.matches),
            Some(&vec![0usize, 1])
        );

        let other = SessionView::new(Session::new("s2", "other", "/tmp"), Vec::new());
        app.views.push(other);
        let view = app.views.get_mut(1).expect("second view");
        view.text_lines = vec!["nothing".to_string(), "alpha here".to_string()];
        view.text_lines_valid = true;
        view.line_count = view.text_lines.len();
        app.focused = 1;

        app.search_transcript("alpha", true);
        let search = app.transcript_search.as_ref().expect("a search");
        assert_eq!(search.session_id, "s2");
        assert_eq!(search.matches, vec![1], "hits must come from session s2");
    }

    #[test]
    fn a_new_query_does_not_reuse_the_old_hits() {
        let mut app = app_with_text("s1", &["alpha", "beta"]);
        app.search_transcript("alpha", true);
        assert_eq!(
            app.transcript_search.as_ref().map(|search| &search.matches),
            Some(&vec![0usize])
        );

        app.search_transcript("beta", true);
        assert_eq!(scans(&app), 2, "a different query scans again");
        assert_eq!(
            app.transcript_search.as_ref().map(|search| &search.matches),
            Some(&vec![1usize])
        );
    }

    #[test]
    fn the_cache_keeps_only_the_newest_queries() {
        let mut app = app_with_text("s1", &["alpha", "beta", "gamma"]);
        for _ in 0..(SEARCH_CACHE_QUERIES + 4) {
            // Distinct queries, so every call is a miss and an insert.
            let query = format!("q{}", app.views[0].search_scans);
            app.search_transcript(&query, true);
        }
        assert_eq!(scans(&app), (SEARCH_CACHE_QUERIES + 4) as u64);
        assert_eq!(
            app.views[0].search_cache.len(),
            SEARCH_CACHE_QUERIES,
            "the cache must stay bounded"
        );
    }
}
