//! Context ledger, budgets, compaction and `/stats`.

#![allow(clippy::needless_raw_string_hashes)]

use super::*;

#[test]
fn the_status_bar_carries_no_token_chart() {
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("s1", "meter", "/tmp"),
        Vec::new(),
    ));
    app.focused = 0;
    app.views[0].events.push(SessionEvent::new(
        "s1",
        1,
        EventKind::UserMessage,
        serde_json::json!({ "text": "hi" }),
    ));
    app.views[0].events.push(SessionEvent::new(
        "s1",
        2,
        EventKind::AssistantMessage,
        serde_json::json!({
            "text": "hello",
            "model": "test",
            "usage": {"prompt_tokens": 700, "completion_tokens": 300},
        }),
    ));

    let bar = status_bar_row(&render_text(&mut app, 100, 20)).to_string();
    // Usage is a `/stats` reading. The bar stays prose: no braille trace, no
    // token counter.
    assert!(
        !bar.chars().any(|c| ('\u{2800}'..='\u{28ff}').contains(&c)),
        "the status bar must not draw a dot chart: {bar}"
    );
    assert!(!bar.contains(" tok"), "{bar}");
}

#[test]
fn automatic_compaction_shows_the_summary_it_wrote() {
    let session = Session::new("s1", "ctx", "/tmp");
    let events = vec![SessionEvent::new(
        "s1",
        1,
        EventKind::ContextCompacted,
        serde_json::json!({
            "from_seq": 1,
            "to_seq": 1,
            "messages": 1,
            "tokens": 10,
            "summary": "internal rolling summary",
            "rolling": true,
        }),
    )];
    let mut view = SessionView::new(session, events);
    // An automatic compaction is one quiet divider: the summary it replaced
    // the history with is one click away, not a wall of text in the transcript.
    let folded = render_transcript(&view, 60);
    assert!(folded.contains("context compacted"), "{folded}");
    assert!(
        !folded.contains("internal rolling summary"),
        "an automatic summary starts folded: {folded}"
    );
    // Expanding shows the text the next model continues from.
    view.folds.insert(FoldId::Event(1), true);
    let rendered = render_transcript(&view, 60);
    assert!(rendered.contains("internal rolling summary"));
}

#[test]
fn a_rolling_compaction_replaces_the_summary_it_absorbed() {
    let session = Session::new("s1", "ctx", "/tmp");
    let events = vec![
        SessionEvent::new(
            "s1",
            1,
            EventKind::ContextCompacted,
            serde_json::json!({
                "from_seq": 1,
                "to_seq": 1,
                "messages": 1,
                "tokens": 10,
                "summary": "early notes",
            }),
        ),
        SessionEvent::new(
            "s1",
            2,
            EventKind::ContextCompacted,
            serde_json::json!({
                "from_seq": 1,
                "to_seq": 2,
                "messages": 2,
                "tokens": 20,
                "summary": "later notes, which include the early ones",
                "rolling": true,
            }),
        ),
    ];
    let view = SessionView::new(session, events);
    let mut view = view;
    // The rolling summary already contains the earlier one; newer history is
    // what the model uses, so the block replaces the older one. It starts
    // folded, and expanding reveals the surviving summary.
    view.folds.insert(FoldId::Event(2), true);
    let rendered = render_transcript(&view, 60);
    assert!(rendered.contains("later notes"));
    assert!(!rendered.contains("early notes"), "{rendered}");
    assert_eq!(rendered.matches("context compacted").count(), 1);
}

#[test]
fn a_failed_compaction_drops_the_streamed_summary() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("s1", "ctx", "/tmp"),
        Vec::new(),
    ));
    app.focused = 0;
    app.handle_event(
        Event::Notification(eix_core::Notification::new(
            "context.compacting",
            serde_json::json!({ "session_id": "s1", "delta": "half a summary" }),
        )),
        &tx,
    );
    assert!(app.views[0].compaction.is_some());

    // A summary that barely shrinks the history is thrown away, so the block
    // must not stay on screen as if it had replaced anything.
    app.handle_event(
        Event::Notification(eix_core::Notification::new(
            "context.compact_skipped",
            serde_json::json!({ "session_id": "s1", "auto": true }),
        )),
        &tx,
    );
    assert!(app.views[0].compaction.is_none());
    let rendered = render_text(&mut app, 60, 16);
    assert!(!rendered.contains("half a summary"), "{rendered}");
}

#[test]
fn banner_helpers_are_compact() {
    assert_eq!(
        short_model("deepseek/deepseek-v4.1-flash"),
        "deepseek-v4.1-flash"
    );
    assert_eq!(short_model("gpt-4o"), "gpt-4o");
    assert_eq!(compact_path("/tmp/x"), "/tmp/x");
    if let Some(home) = dirs::home_dir().filter(|home| !home.as_os_str().is_empty()) {
        // Build the path the way the session stores it, so Windows exercises
        // the backslash remainder too.
        let workspace = home.join("git").join("eix");
        assert_eq!(compact_path(&workspace.display().to_string()), "~/git/eix");
    }
}

#[test]
fn context_command_requests_the_ledger_and_renders_it() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = command_app_with_turns();
    assert!(app.handle_command_text("/context all", &tx, true));
    assert!(drain_commands(&mut rx).iter().any(|command| matches!(
        command,
        Command::ContextInfo {
            session_id,
            all: true,
        } if session_id == "s1"
    )));

    let info = eix_core::ContextLedgerResult {
        entries: vec![eix_core::ContextEntryInfo {
            id: "e1".into(),
            sector: eix_core::Sector::History,
            kind: "user".into(),
            tokens: 12,
            chars: 40,
            preview: "first request".into(),
            detail: "first request".into(),
            pinned: false,
            dropped: false,
            compacted: false,
            auto: false,
            editable: true,
        }],
        sectors: vec![eix_core::ContextSectorInfo {
            sector: eix_core::Sector::History,
            tokens: 12,
            budget_tokens: 100,
            entries: 1,
            pinned: 0,
            dropped: 0,
        }],
        total_tokens: 12,
        untrimmed_tokens: 12,
        budget_tokens: 100,
        trimmed: 0,
        cache: eix_core::ContextCacheInfo::default(),
    };
    app.handle_event(
        Event::ContextInfo {
            session_id: "s1".into(),
            all: true,
            info,
        },
        &tx,
    );
    let view = app.text_view.as_ref().expect("context overlay");
    let text = view.lines.join("\n");
    assert!(text.contains("history"), "{text}");
    assert!(text.contains("first request"), "{text}");
    assert!(text.contains("12 / 100 tokens"), "{text}");
}

#[test]
fn stats_command_requests_the_ledger_and_draws_charts() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = command_app_with_turns();
    assert!(app.handle_command_text("/stats", &tx, true));
    assert!(drain_commands(&mut rx).iter().any(|command| matches!(
        command,
        Command::Stats { session_id } if session_id == "s1"
    )));

    let info = eix_core::ContextLedgerResult {
        entries: Vec::new(),
        sectors: vec![
            eix_core::ContextSectorInfo {
                sector: eix_core::Sector::System,
                tokens: 300,
                budget_tokens: 1_000,
                entries: 1,
                pinned: 1,
                dropped: 0,
            },
            eix_core::ContextSectorInfo {
                sector: eix_core::Sector::History,
                tokens: 200,
                budget_tokens: 1_000,
                entries: 2,
                pinned: 0,
                dropped: 0,
            },
        ],
        total_tokens: 500,
        untrimmed_tokens: 500,
        budget_tokens: 1_000,
        trimmed: 0,
        cache: eix_core::ContextCacheInfo {
            prompt_tokens: 1_000,
            cache_read_tokens: 800,
            cache_creation_tokens: 100,
            steps: 2,
        },
    };
    // The pressure and cache plots need two steps that reported usage; the
    // fixture's assistant events carry none.
    for (seq, prompt, cached) in [(6, 400, 200), (7, 900, 700)] {
        app.views[0].events.push(SessionEvent::new(
            "s1",
            seq,
            EventKind::AssistantMessage,
            serde_json::json!({"text": "", "model": "test",
                "usage": {"prompt_tokens": prompt, "completion_tokens": 10,
                          "cache_read_tokens": cached}}),
        ));
    }
    app.handle_event(
        Event::Stats {
            session_id: "s1".into(),
            info,
        },
        &tx,
    );
    // The reply fills the sidebar, not a modal overlay: `/stats` must never take
    // the screen or the keyboard.
    assert!(app.stats_sidebar_open(), "the sidebar stays open");
    assert!(app.text_view.is_none(), "no modal overlay was opened");
    let data = &app.stats_sidebar.as_ref().expect("sidebar").data;
    assert_eq!(data.total_tokens, 500);
    assert_eq!(data.cache.read, 800);
    assert_eq!(data.sectors.len(), 2);

    // The braille plot renders as dot characters, in the right fifth of the
    // frame, while the transcript keeps the rest.
    let drawn = render_text(&mut app, 120, 50);
    // The label column is padded so every metric starts its value in the same
    // cell; assert the label and the value rather than their spacing.
    assert!(
        drawn
            .lines()
            .any(|line| { line.contains("ctx") && line.contains("500/1.0k") }),
        "{drawn}"
    );
    let sidebar_col = 120 - 24;
    assert!(
        drawn.lines().any(|line| {
            let cells: Vec<char> = line.chars().collect();
            cells.len() >= 120
                && cells[sidebar_col..]
                    .iter()
                    .collect::<String>()
                    .contains("stats ·")
        }),
        "expected the stats title in the right fifth:\n{drawn}"
    );
    assert!(
        drawn.contains("rewind"),
        "the transcript stays visible:\n{drawn}"
    );
    assert!(
        drawn
            .chars()
            .any(|c| ('\u{2801}'..='\u{28ff}').contains(&c)),
        "expected braille dots in:\n{drawn}"
    );

    // Running `/stats` again hides it, and the panes get the full width back.
    assert!(app.handle_command_text("/stats", &tx, true));
    assert!(!app.stats_sidebar_open(), "the second /stats closes it");
    let drawn = render_text(&mut app, 120, 50);
    assert!(!drawn.contains("stats · s1"), "{drawn}");
}

#[test]
fn stats_sidebar_intercepts_no_keys() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = command_app_with_turns();
    assert!(app.handle_command_text("/stats", &tx, true));
    assert!(app.stats_sidebar_open());

    // `Esc` is not the way out, and a modal overlay never opens: keys keep
    // reaching the editor exactly as they did before the sidebar appeared.
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);
    assert!(app.stats_sidebar_open(), "Esc leaves the sidebar alone");
    assert!(app.text_view.is_none(), "no modal overlay took the keys");

    app.handle_key(KeyEvent::new(KeyCode::Char('i'), KeyModifiers::NONE), &tx);
    assert_eq!(
        app.input.mode(),
        Mode::Insert,
        "the prompt still takes keys"
    );
    for character in "hello".chars() {
        app.handle_key(
            KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE),
            &tx,
        );
    }
    assert_eq!(app.input.text(), "hello");
    assert!(app.stats_sidebar_open(), "typing never closes it");
}

#[test]
fn status_is_an_alias_for_stats() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = command_app_with_turns();

    // `leader w` and `/stats` are the same toggle; `/status` stays accepted so
    // the sidebar can be reached by either spelling. The menu only lists the
    // canonical name, so the alias never widens the picker.
    assert_eq!(command_alias("status"), Some("stats"));
    assert!(app.handle_command_text("/status", &tx, true));
    assert!(app.error.is_none(), "{:?}", app.error);
    assert!(app.stats_sidebar_open(), "/status opens the sidebar");
    assert!(app.handle_command_text("/status", &tx, true));
    assert!(!app.stats_sidebar_open(), "the second /status closes it");
}

#[test]
fn stats_sidebar_rebuilds_the_charts_as_the_turn_grows() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = command_app_with_turns();
    assert!(app.handle_command_text("/stats", &tx, true));
    app.handle_event(
        Event::Stats {
            session_id: "s1".into(),
            info: eix_core::ContextLedgerResult {
                total_tokens: 500,
                budget_tokens: 1_000,
                ..Default::default()
            },
        },
        &tx,
    );
    let before = app.stats_sidebar.as_ref().unwrap().data.steps.len();

    // A step that reports usage mid-turn, the way streaming events arrive.
    app.views[0].events.push(SessionEvent::new(
        "s1",
        9,
        EventKind::AssistantMessage,
        serde_json::json!({"text": "", "model": "test",
            "usage": {"prompt_tokens": 400, "completion_tokens": 10,
                      "cache_read_tokens": 200}}),
    ));
    app.views[0].events_rev += 1;
    app.tick(&tx);

    let sidebar = app.stats_sidebar.as_ref().unwrap();
    assert_eq!(
        sidebar.data.steps.len(),
        before + 1,
        "the pressure plot picked up the new step without reopening /stats"
    );
}

#[test]
fn effort_sets_the_model_variant() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = command_app_with_turns();
    app.views[0].session.model = Some("mock-model".into());

    assert!(app.handle_command_text("/effort high", &tx, true));
    let sent = drain_commands(&mut rx);
    assert!(sent.iter().any(|command| matches!(
        command,
        Command::SetModel {
            session_id,
            model: Some(model),
        } if session_id == "s1" && model == "mock-model#high"
    )));
    assert_eq!(
        app.views[0].session.model.as_deref(),
        Some("mock-model#high")
    );

    assert!(app.handle_command_text("/effort medium", &tx, true));
    let sent = drain_commands(&mut rx);
    assert!(sent.iter().any(|command| matches!(
        command,
        Command::SetModel {
            model: Some(model),
            ..
        } if model == "mock-model"
    )));
}

#[test]
fn effort_opens_a_picker_with_the_current_level_selected() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = command_app_with_turns();
    app.views[0].session.model = Some("mock-model#high".into());

    assert!(app.handle_command_text("/effort", &tx, true));
    let picker = app.picker.as_ref().expect("effort picker");
    assert_eq!(picker.kind, PickerKind::Effort);
    assert_eq!(
        picker
            .items
            .iter()
            .map(|item| item.value.as_str())
            .collect::<Vec<_>>(),
        vec!["low", "medium", "high"]
    );
    // `high` is preselected, so moving up once lands on `medium`.
    let high = picker.items.len() - 1;
    assert_eq!(picker.selected, high);
    assert!(!drain_commands(&mut rx)
        .iter()
        .any(|command| matches!(command, Command::SetModel { .. })));

    app.picker.as_mut().unwrap().selected = 1;
    app.picker_enter(PickerKind::Effort, &tx);
    assert!(app.picker.is_none());
    let sent = drain_commands(&mut rx);
    assert!(sent.iter().any(|command| matches!(
        command,
        Command::SetModel {
            session_id,
            model: Some(model),
        } if session_id == "s1" && model == "mock-model"
    )));
    assert_eq!(app.status, "effort: medium");
}
