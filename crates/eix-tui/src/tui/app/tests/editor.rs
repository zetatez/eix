//! The prompt editor: modes, motions, registers and history.

#![allow(clippy::needless_raw_string_hashes)]

use super::super::*;
use super::*;

#[test]
fn app_starts_in_normal_mode() {
    let mut app = App::new(None);
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    assert_eq!(app.input.mode(), Mode::Normal);

    app.handle_key(KeyEvent::new(KeyCode::Char('i'), KeyModifiers::NONE), &tx);
    assert_eq!(app.input.mode(), Mode::Insert);
}

#[test]
fn a_partial_previews_above_the_draft_without_inserting_it() {
    let mut app = App::new(None);
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    app.handle_key(KeyEvent::new(KeyCode::Char('i'), KeyModifiers::NONE), &tx);
    app.input.insert_text("hello");
    app.voice_utterances.push("u1".into());

    app.handle_event(
        Event::Notification(eix_core::Notification::new(
            "asr.partial",
            serde_json::json!({
                "utterance_id": "u1",
                "seq": 1,
                "text": "run the tests",
                "stable_len": 3,
            }),
        )),
        &tx,
    );
    // The hypothesis is revised on every event, so it must not touch the draft.
    assert_eq!(app.input.text(), "hello");
    assert_eq!(app.voice_preview, Some(("run the tests".to_string(), 3)));

    // A byte count from a helper must not split a character.
    app.handle_event(
        Event::Notification(eix_core::Notification::new(
            "asr.partial",
            serde_json::json!({
                "utterance_id": "u1",
                "seq": 2,
                "text": "你好",
                "stable_len": 2,
            }),
        )),
        &tx,
    );
    assert_eq!(app.voice_preview, Some(("你好".to_string(), 0)));

    app.handle_event(
        Event::Notification(eix_core::Notification::new(
            "asr.final",
            serde_json::json!({
                "utterance_id": "u1",
                "seq": 3,
                "text": "run the tests",
                "interim": false,
            }),
        )),
        &tx,
    );
    assert!(
        app.voice_preview.is_none(),
        "the final replaces the preview"
    );
    assert_eq!(app.input.text(), "hello run the tests");
}

#[test]
fn session_updates_do_not_replace_the_focused_draft() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["a", "b"]);
    app.focused = 0;
    app.focus = Focus::Input;
    app.input_session = Some("a".to_string());
    app.input.set_text("draft for a");

    let mut ready = app.views[1].session.clone();
    ready.status = SessionStatus::AwaitingApproval;
    app.notification(
        eix_core::Notification::new("session.updated", serde_json::to_value(ready).unwrap()),
        &tx,
    );
    assert_eq!(view_order(&app), vec!["a", "b"]);
    assert_eq!(app.focused_session_id().as_deref(), Some("a"));
    assert_eq!(app.input.text(), "draft for a");

    // The tick-driven draft sync must keep the text attached to pane 1.
    app.tick(&tx);
    assert_eq!(app.focused_session_id().as_deref(), Some("a"));
    assert_eq!(app.input.text(), "draft for a");
}

#[test]
fn live_tail_renders_over_cached_history() {
    let session = Session::new("s1", "cache", "/tmp");
    let events = vec![SessionEvent::new(
        "s1",
        1,
        EventKind::UserMessage,
        serde_json::json!({ "text": "stored history" }),
    )];
    let mut app = App::new(None);
    app.views.push(SessionView::new(session, events));
    app.focused = 0;
    app.views[0].stream = Some(StreamState {
        turn_id: "t1".into(),
        text: "half an answer".into(),
        reasoning: String::new(),
    });
    assert!(render_text(&mut app, 60, 12).contains("half an answer"));

    app.views[0].stream.as_mut().unwrap().text = "full answer".into();
    assert!(render_text(&mut app, 60, 12).contains("full answer"));
}

#[test]
fn cached_history_honors_fold_changes() {
    let session = Session::new("s1", "cache", "/tmp");
    let events = vec![SessionEvent::new(
        "s1",
        2,
        EventKind::AssistantMessage,
        serde_json::json!({
            "text": "answer",
            "model": "test",
            "reasoning": "hidden chain",
        }),
    )];
    let mut app = App::new(None);
    app.views.push(SessionView::new(session, events));
    app.focused = 0;
    let folded = render_text(&mut app, 60, 24);
    assert!(folded.contains("Thinking"));
    assert!(!folded.contains("hidden chain"), "{folded:?}");

    app.views[0].folds.insert(FoldId::Event(2), true);
    let unfolded = render_text(&mut app, 60, 24);
    assert!(unfolded.contains("hidden chain"), "{unfolded:?}");
}

#[test]
fn cached_history_renders_only_the_visible_window() {
    let session = Session::new("s1", "cache", "/tmp");
    let events: Vec<_> = (0..20)
        .map(|index| {
            SessionEvent::new(
                "s1",
                index + 1,
                EventKind::UserMessage,
                serde_json::json!({ "text": format!("turn {index}") }),
            )
        })
        .collect();
    let mut app = App::new(None);
    app.views.push(SessionView::new(session, events));
    app.focused = 0;
    app.views[0].follow = false;
    app.views[0].scroll = 0;
    let top = render_text(&mut app, 60, 12);
    assert!(top.contains("turn 0"), "{top}");
    assert!(!top.contains("turn 19"), "{top}");

    app.views[0].follow = true;
    let bottom = render_text(&mut app, 60, 12);
    assert!(bottom.contains("turn 19"), "{bottom}");
}

#[test]
fn history_page_prepends_older_events_and_keeps_scroll() {
    let session = Session::new("s1", "paged", "/tmp");
    let recent: Vec<_> = (10..20)
        .map(|index| {
            SessionEvent::new(
                "s1",
                index + 1,
                EventKind::UserMessage,
                serde_json::json!({ "text": format!("turn {index}") }),
            )
        })
        .collect();
    let older: Vec<_> = (0..10)
        .map(|index| {
            SessionEvent::new(
                "s1",
                index + 1,
                EventKind::UserMessage,
                serde_json::json!({ "text": format!("turn {index}") }),
            )
        })
        .collect();
    let mut app = App::new(None);
    app.views.push(SessionView::new(session, recent));
    app.focused = 0;
    app.views[0].history_has_more = true;
    render_text(&mut app, 60, 12);

    app.views[0].follow = false;
    app.views[0].scroll = 4;
    app.history_page("s1".into(), older, false);
    assert_eq!(app.views[0].events.len(), 20);
    assert_eq!(app.views[0].events[0].seq, 1);
    assert_eq!(app.views[0].events_rev, 1);

    render_text(&mut app, 60, 12);
    assert!(
        app.views[0].scroll > 4,
        "viewport should move by the prepended line count"
    );
    app.views[0].ensure_text_lines();
    assert!(app.views[0]
        .text_lines
        .iter()
        .any(|line| line.contains("turn 0")));
    assert!(!app.views[0].history_has_more);
    assert!(app.take_history_request().is_none());
}

#[test]
fn history_request_loads_one_page_at_a_time() {
    let session = Session::new("s1", "paged", "/tmp");
    let events: Vec<_> = (0..10)
        .map(|index| {
            SessionEvent::new(
                "s1",
                index + 101,
                EventKind::UserMessage,
                serde_json::json!({ "text": format!("turn {index}") }),
            )
        })
        .collect();
    let mut app = App::new(None);
    app.views.push(SessionView::new(session, events));
    app.focused = 0;
    app.views[0].history_has_more = true;
    app.views[0].follow = false;
    app.views[0].scroll = 0;
    render_text(&mut app, 60, 12);

    let (session_id, before_seq) = app
        .take_history_request()
        .expect("scrolling to the top requests an older page");
    assert_eq!(session_id, "s1");
    assert_eq!(before_seq, 101);
    assert!(app.views[0].history_loading);
    assert!(!app.views[0].history_armed);

    render_text(&mut app, 60, 12);
    assert!(
        app.take_history_request().is_none(),
        "an in-flight page must not be requested twice"
    );

    let older: Vec<_> = (1..=100)
        .map(|seq| {
            SessionEvent::new(
                "s1",
                seq,
                EventKind::UserMessage,
                serde_json::json!({ "text": format!("older {seq}") }),
            )
        })
        .collect();
    app.history_page(session_id, older, false);
    render_text(&mut app, 60, 12);
    assert_eq!(app.views[0].events.len(), 110);
    assert_eq!(app.views[0].events[0].seq, 1);
    assert!(!app.views[0].history_loading);
    assert!(!app.views[0].history_has_more);
    assert!(app.views[0].scroll > 0);
    assert!(app.take_history_request().is_none());
}

#[test]
fn slash_and_question_search_the_current_transcript_vim_style() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    app.views[0].text_lines = ["zero", "one", "alpha here", "three", "alpha again"]
        .into_iter()
        .map(str::to_string)
        .collect();
    app.focus_input();
    app.input.enter_normal();

    app.handle_key(KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE), &tx);
    type_text(&mut app, &tx, "alpha");
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);

    let search = app.transcript_search.as_ref().expect("transcript search");
    assert_eq!(search.query, "alpha");
    assert_eq!(search.matches, vec![2, 4]);
    assert_eq!(search.current, 0);
    assert_eq!(app.views[0].scroll, 0);
    assert!(app.status.contains("/alpha · 1/2"));

    // n / N cycle matches without leaving normal mode.
    app.handle_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE), &tx);
    assert_eq!(app.transcript_search.as_ref().unwrap().current, 1);
    assert_eq!(app.views[0].scroll, 2);
    app.handle_key(KeyEvent::new(KeyCode::Char('N'), KeyModifiers::NONE), &tx);
    assert_eq!(app.transcript_search.as_ref().unwrap().current, 0);

    // `?` searches backward from the current viewport.
    app.handle_key(KeyEvent::new(KeyCode::Char('?'), KeyModifiers::SHIFT), &tx);
    type_text(&mut app, &tx, "alpha");
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    let search = app.transcript_search.as_ref().unwrap();
    assert_eq!(search.current, 1);
    assert!(app.status.contains("?alpha · 2/2"));

    // Esc leaves search mode and removes the highlight state.
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);
    assert!(app.transcript_search.is_none());
    assert_eq!(app.status, "search cleared");
}

#[test]
fn session_picker_preview_requests_the_selected_session_history() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.sessions = vec![
        Session::new("s1", "one", "/tmp"),
        Session::new("s2", "two", "/tmp"),
    ];
    app.picker = Some(Picker {
        kind: PickerKind::Sessions,
        query: String::new(),
        selected: 0,
        provider: None,
        scope: None,
        items: Vec::new(),
        items_rev: 0,
        filter: PickerFilterCache::default(),
        scroll: 0,
        loading: false,
        preview: PickerPreview::default(),
        preview_request: None,
        marks: Vec::new(),
    });

    let filtered = app.picker_filtered();
    app.sync_picker_preview(&filtered, 0);
    let (kind, session_id, value) = app.take_picker_preview_request().unwrap();
    assert_eq!(kind, eix_core::KIND_SESSION_PREVIEW);
    assert!(session_id.is_none());
    assert_eq!(value, "s1");

    app.handle_event(
        Event::PickerPreview {
            kind: eix_core::KIND_SESSION_PREVIEW.into(),
            value: "s1".into(),
            text: Some("you:\n  hello".into()),
            error: None,
        },
        &tx,
    );
    assert_eq!(
        app.picker_preview_lines(&filtered, usize::MAX),
        vec!["you:".to_string(), "  hello".to_string()]
    );
}

#[test]
fn prompt_height_grows_for_long_drafts() {
    let mut input = Editor::new();
    // Short drafts keep the minimum 3 editor rows + 2 borders.
    assert_eq!(prompt_input_height(40, 80, &input), 5);
    assert_eq!(prompt_input_height(100, 80, &input), 5);

    // A long command grows the box so wrapped rows stay visible, but the
    // cap is 12 rows total and short terminals still win.
    input.set_text(&"x".repeat(1_000));
    assert_eq!(prompt_input_height(40, 80, &input), 12);
    assert_eq!(prompt_input_height(12, 80, &input), 7);
    assert_eq!(prompt_input_height(8, 80, &input), 4);
}

#[test]
fn backspace_at_the_start_of_the_draft_detaches_the_image_in_the_strip() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    app.focus = Focus::Input;
    app.input.enter_insert();
    app.pending_images = vec!["/spill/paste-1.png".into(), "/spill/paste-2.png".into()];

    // Inside the draft Backspace keeps deleting text; the attachment only goes
    // when the cursor is before the first character.
    app.input.set_text("hello");
    app.handle_input_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE), &tx);
    assert_eq!(app.input.text(), "hell");
    assert_eq!(app.pending_images.len(), 2);

    // Deleting the rest of the text leaves the images alone until the cursor
    // reaches the start; the attachment sits before the text, so the next
    // Backspace takes one.
    for _ in 0.."hell".len() {
        app.handle_input_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE), &tx);
    }
    assert_eq!(app.input.text(), "");
    assert_eq!(app.pending_images.len(), 2);
    app.handle_input_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE), &tx);
    assert_eq!(app.pending_images, vec!["/spill/paste-2.png".to_string()]);

    // The strip shows the first image, so removing it moves the next one up and
    // the status counts what is left.
    assert!(app.status.contains("removed image"), "{}", app.status);
    assert!(app.status.contains("1 image(s)"), "{}", app.status);
    app.handle_input_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE), &tx);
    assert!(app.pending_images.is_empty());
    assert!(app.status.contains("removed image"), "{}", app.status);

    // With nothing attached the key still reaches the editor.
    app.input.set_text("hi");
    app.handle_input_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE), &tx);
    assert_eq!(app.input.text(), "h");
    assert!(app.pending_images.is_empty());
}

#[test]
fn triple_escape_in_transcript_and_after_cmdline_aborts() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    let mut session = Session::new("s1", "one", "/tmp");
    session.status = SessionStatus::Running;
    app.views.push(SessionView::new(session, Vec::new()));
    app.focused = 0;
    app.focus = Focus::Transcript;

    app.handle_key(KeyEvent::new(KeyCode::Char(':'), KeyModifiers::NONE), &tx);
    assert!(app.cmdline.is_some());
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);
    assert!(app.cmdline.is_none());
    assert!(matches!(app.focus, Focus::Transcript));

    for _ in 0..3 {
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);
    }
    match rx.try_recv().expect("abort command") {
        Command::Abort(session_id) => assert_eq!(session_id, "s1"),
        _ => panic!("expected an abort command"),
    }
}

#[test]
fn colon_command_line_preserves_the_prompt_draft() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    app.focus_input();
    app.input.set_text("draft");
    app.input.enter_normal();

    app.handle_key(KeyEvent::new(KeyCode::Char(':'), KeyModifiers::NONE), &tx);
    assert!(app.cmdline.is_some());
    type_text(&mut app, &tx, "help");
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);

    assert!(app.help);
    assert!(app.cmdline.is_none());
    assert_eq!(app.input.text(), "draft");
}

#[test]
fn command_line_unknown_commands_keep_the_draft() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    app.focus_input();
    app.input.set_text("draft");
    app.input.enter_normal();

    app.handle_key(KeyEvent::new(KeyCode::Char(':'), KeyModifiers::NONE), &tx);
    type_text(&mut app, &tx, "nope");
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);

    assert!(app
        .error
        .as_deref()
        .is_some_and(|error| error.contains("unknown command")));
    assert!(app.cmdline.is_none());
    assert_eq!(app.input.text(), "draft");
}

#[test]
fn command_line_history_browses_previous_entries() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    app.focus_input();
    app.input.set_text("draft");
    app.input.enter_normal();

    app.handle_key(KeyEvent::new(KeyCode::Char(':'), KeyModifiers::NONE), &tx);
    type_text(&mut app, &tx, "w");
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    assert_eq!(app.status, "draft saved");
    assert_eq!(app.input.text(), "draft");

    app.handle_key(KeyEvent::new(KeyCode::Char(':'), KeyModifiers::NONE), &tx);
    assert_eq!(
        app.cmdline.as_ref().map(|cmdline| cmdline.text.as_str()),
        Some("")
    );
    app.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE), &tx);
    assert_eq!(
        app.cmdline.as_ref().map(|cmdline| cmdline.text.as_str()),
        Some("w")
    );
    app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), &tx);
    assert_eq!(
        app.cmdline.as_ref().map(|cmdline| cmdline.text.as_str()),
        Some("")
    );

    // With the command menu closed, Ctrl-P/N keep browsing history.
    app.handle_key(
        KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL),
        &tx,
    );
    assert_eq!(
        app.cmdline.as_ref().map(|cmdline| cmdline.text.as_str()),
        Some("w")
    );
    app.handle_key(
        KeyEvent::new(KeyCode::Char('n'), KeyModifiers::CONTROL),
        &tx,
    );
    assert_eq!(
        app.cmdline.as_ref().map(|cmdline| cmdline.text.as_str()),
        Some("")
    );
}

#[test]
fn command_line_w_saves_and_returns_to_normal_mode() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    app.focus_input();
    app.input.set_text("keep me");
    app.input.enter_normal();

    app.handle_key(KeyEvent::new(KeyCode::Char(':'), KeyModifiers::NONE), &tx);
    type_text(&mut app, &tx, "w");
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);

    assert_eq!(app.input.mode(), Mode::Normal);
    assert_eq!(app.input.text(), "keep me");
    let mut saved = None;
    while let Ok(command) = rx.try_recv() {
        if let Command::DraftSet { session_id, text } = command {
            if session_id == "s1" {
                saved = Some(text);
            }
        }
    }
    assert_eq!(saved.as_deref(), Some("keep me"));
}

#[test]
fn command_line_qa_quits_after_saving_the_draft() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    app.focus_input();
    app.input.set_text("keep me");
    app.input.enter_normal();

    app.handle_key(KeyEvent::new(KeyCode::Char(':'), KeyModifiers::NONE), &tx);
    type_text(&mut app, &tx, "qa");
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);

    assert!(app.should_quit);
    assert!(app.should_clear_active_workspace());
    let mut saved = None;
    while let Ok(command) = rx.try_recv() {
        if let Command::DraftSet { session_id, text } = command {
            if session_id == "s1" {
                saved = Some(text);
            }
        }
    }
    assert_eq!(saved.as_deref(), Some("keep me"));
}

#[test]
fn shift_z_quits_from_prompt_normal_mode() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("s1", "one", "/tmp"),
        Vec::new(),
    ));
    app.focused = 0;
    app.focus_input();
    app.input.enter_normal();

    app.handle_key(KeyEvent::new(KeyCode::Char('Z'), KeyModifiers::SHIFT), &tx);
    assert!(app.should_quit);
}

#[test]
fn leader_n_keeps_the_prompt_in_normal_mode_after_attaching() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("s1", "one", "/tmp"),
        Vec::new(),
    ));
    app.focused = 0;
    app.focus_input();
    app.input.enter_normal();
    app.input_session = Some("s1".to_string());

    app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
    app.handle_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE), &tx);

    let created = Session::new("s2", "two", "/tmp");
    app.handle_event(Event::Created(created.clone()), &tx);
    app.handle_event(
        Event::Attached(AttachResult {
            session: created,
            events: Vec::new(),
            has_more: false,
            queued: Vec::new(),
            goal: None,
        }),
        &tx,
    );
    app.tick(&tx);

    assert_eq!(app.focused, 1);
    assert!(matches!(app.focus, Focus::Input));
    assert_eq!(app.input.mode(), Mode::Normal);
}

#[test]
fn prompt_normal_mode_matches_transcript_for_tui_actions() {
    fn pane_app() -> App {
        let mut app = App::new(None);
        app.views.push(SessionView::new(
            Session::new("s1", "one", "/tmp"),
            Vec::new(),
        ));
        app.views.push(SessionView::new(
            Session::new("s2", "two", "/tmp"),
            Vec::new(),
        ));
        app.focused = 0;
        app.keybinds = Keybinds::from_config(&std::collections::BTreeMap::from([(
            "help".to_string(),
            "F2".to_string(),
        )]));
        app
    }

    #[derive(Debug, PartialEq, Eq)]
    struct Snapshot {
        help: bool,
        processes: bool,
        picker: Option<u8>,
        panes: usize,
        focused: usize,
        scroll: Option<(usize, bool)>,
        leader: bool,
    }

    fn snapshot(app: &App) -> Snapshot {
        Snapshot {
            help: app.help,
            processes: app.process_view.is_some(),
            picker: app.picker.as_ref().map(|picker| picker.kind as u8),
            panes: app.views.len(),
            focused: app.focused,
            scroll: app.focused_view().map(|view| (view.scroll, view.follow)),
            leader: app.pending_leader,
        }
    }

    let scenarios = vec![
        vec![KeyEvent::new(KeyCode::Char('?'), KeyModifiers::SHIFT)],
        vec![KeyEvent::new(KeyCode::Char('#'), KeyModifiers::SHIFT)],
        vec![KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE)],
        vec![KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL)],
        vec![KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL)],
        vec![
            KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL),
        ],
        vec![KeyEvent::new(KeyCode::F(2), KeyModifiers::NONE)],
        vec![
            KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE),
        ],
        vec![
            KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE),
        ],
        vec![
            KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Char('b'), KeyModifiers::NONE),
        ],
        vec![
            KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Char('?'), KeyModifiers::SHIFT),
        ],
        vec![
            KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
        ],
    ];

    for keys in scenarios {
        let (pane_tx, _pane_rx) = tokio::sync::mpsc::unbounded_channel();
        let (prompt_tx, _prompt_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut pane = pane_app();
        pane.focus = Focus::Transcript;
        let mut prompt = pane_app();
        prompt.focus_input();
        prompt.input.enter_normal();

        for key in keys.clone() {
            pane.handle_key(key, &pane_tx);
            prompt.handle_key(key, &prompt_tx);
        }

        assert_eq!(
            snapshot(&pane),
            snapshot(&prompt),
            "transcript and prompt normal mode disagreed on {keys:?}"
        );
    }
}

#[test]
fn prompt_normal_mode_ctrl_b_f_page_the_transcript() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let events: Vec<_> = (1..=30)
        .map(|seq| {
            SessionEvent::new(
                "s1",
                seq,
                EventKind::UserMessage,
                serde_json::json!({ "text": format!("turn {seq}") }),
            )
        })
        .collect();
    let mut app = App::new(None);
    app.views
        .push(SessionView::new(Session::new("s1", "one", "/tmp"), events));
    app.focused = 0;
    app.connected = true;
    app.focus_input();
    app.input.enter_normal();
    let _ = render_text(&mut app, 80, 12);
    let max = app.views[0]
        .line_count
        .saturating_sub(app.pane_areas[0].height.saturating_sub(1) as usize);
    app.views[0].follow = true;

    // Already at the tail: paging down keeps following.
    app.handle_key(
        KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL),
        &tx,
    );
    assert_eq!(app.views[0].scroll, max);
    assert!(app.views[0].follow);

    // Paging up pauses follow, and paging back down resumes it.
    app.handle_key(
        KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL),
        &tx,
    );
    assert_eq!(app.views[0].scroll, max.saturating_sub(10));
    assert!(!app.views[0].follow);
    app.handle_key(
        KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL),
        &tx,
    );
    assert_eq!(app.views[0].scroll, max);
    assert!(app.views[0].follow);
}

#[test]
fn normal_mode_enter_promotes_the_focused_session() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    for focus in [Focus::Transcript, Focus::Input] {
        let mut app = app_with_panes(&["a", "b", "c"]);
        app.focused = 2;
        if focus == Focus::Input {
            app.focus_input();
            app.input.enter_normal();
        } else {
            app.focus = Focus::Transcript;
        }

        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
        assert_eq!(view_order(&app), vec!["c", "a", "b"]);
        assert_eq!(app.focused, 0);
        assert_eq!(app.focused_session_id().as_deref(), Some("c"));
        assert!(app.focus == focus, "Enter changed the focus");
        assert_eq!(app.status, "session c promoted to first");
        if focus == Focus::Input {
            assert_eq!(app.input.mode(), Mode::Normal);
        }
    }
}

#[test]
fn ctrl_w_still_deletes_a_word_in_insert_mode() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1", "s2"]);
    app.focused = 0;
    app.focus_input();
    type_text(&mut app, &tx, "one two");

    app.handle_key(
        KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL),
        &tx,
    );
    assert_eq!(app.focused, 0);
    assert_eq!(app.input.text(), "one ");
}

#[test]
fn spinner_advances_by_elapsed_time_not_tick_count() {
    let mut app = App::new(None);
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    // A tick delayed by a streaming burst (or a slow draw) must catch up on the
    // frames it missed instead of repeating one frame or slowing down.
    app.spinner_at = Instant::now() - Duration::from_millis(350);
    app.tick(&tx);
    assert_eq!(app.spinner, 3);
    // The tick right after it has no frame due yet.
    app.tick(&tx);
    assert_eq!(app.spinner, 3);
}

#[test]
fn prompt_normal_mode_tab_cycles_modes() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("s1", "one", "/tmp"),
        Vec::new(),
    ));
    app.focused = 0;
    app.focus_input();
    app.status = "ready".into();
    app.handle_input_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);

    app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE), &tx);
    assert_eq!(app.views[0].session.mode, SessionMode::Chat);
    // The mode lives in the status bar, not in the transient app status.
    assert_eq!(app.status, "ready");
    match rx.try_recv().expect("set chat mode") {
        Command::SetMode {
            session_id,
            mode,
            temporary,
        } => {
            assert_eq!(session_id, "s1");
            assert_eq!(mode, SessionMode::Chat);
            assert!(!temporary);
        }
        _ => panic!("unexpected command"),
    }

    app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE), &tx);
    assert_eq!(app.views[0].session.mode, SessionMode::Plan);
    assert_eq!(app.status, "ready");
    match rx.try_recv().expect("set plan mode") {
        Command::SetMode {
            session_id, mode, ..
        } => {
            assert_eq!(session_id, "s1");
            assert_eq!(mode, SessionMode::Plan);
        }
        _ => panic!("unexpected command"),
    }
}

#[test]
fn prompt_normal_mode_shift_tab_cycles_backward() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("s1", "one", "/tmp"),
        Vec::new(),
    ));
    app.focused = 0;
    app.focus_input();
    app.status = "ready".into();
    app.handle_input_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);

    // Full → Auto → Build. The reverse walk stays available from the
    // prompt without a round-trip through the transcript.
    for (key, expected) in [
        (
            KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT),
            SessionMode::Auto,
        ),
        (
            KeyEvent::new(KeyCode::Tab, KeyModifiers::SHIFT),
            SessionMode::Build,
        ),
    ] {
        app.handle_input_key(key, &tx);
        assert_eq!(app.views[0].session.mode, expected);
        assert_eq!(app.status, "ready");
        match rx.try_recv().expect("set mode") {
            Command::SetMode {
                session_id, mode, ..
            } => {
                assert_eq!(session_id, "s1");
                assert_eq!(mode, expected);
            }
            _ => panic!("unexpected command"),
        }
    }
}

#[test]
fn prompt_normal_mode_ctrl_j_and_k_browse_submitted_history() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    let events = vec![
        SessionEvent::new(
            "s1",
            1,
            EventKind::UserMessage,
            serde_json::json!({ "text": "first" }),
        ),
        SessionEvent::new(
            "s1",
            2,
            EventKind::UserMessage,
            serde_json::json!({ "text": "second" }),
        ),
    ];
    app.views
        .push(SessionView::new(Session::new("s1", "one", "/tmp"), events));
    app.focused = 0;
    app.focus_input();
    app.input.set_text("draft");
    app.handle_input_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);

    // Ctrl-K recalls newest first; the live draft is restored by Ctrl-J.
    app.handle_key(
        KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL),
        &tx,
    );
    assert_eq!(app.input.text(), "second");
    app.handle_key(
        KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL),
        &tx,
    );
    assert_eq!(app.input.text(), "first");
    app.handle_key(
        KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL),
        &tx,
    );
    assert_eq!(app.input.text(), "second");
    app.handle_key(
        KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL),
        &tx,
    );
    assert_eq!(app.input.text(), "draft");
    assert!(app.history_index.is_none());
}

#[test]
fn cleanup_discards_a_shell_while_its_draft_is_still_loading() {
    // Quitting right after the pane attaches finds the draft load in flight.
    // That read says nothing about stored input; the daemon re-checks the
    // draft atomically, so the unused shell must still be discarded.
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    app.handle_event(Event::Created(Session::new("s1", "one", "/tmp")), &tx);
    while rx.try_recv().is_ok() {}
    app.input_session = Some("s1".into());
    app.draft_loading = Some("s1".into());

    app.cleanup_empty_sessions(&tx);
    match rx.try_recv().expect("delete command") {
        Command::DeleteSessionIfEmpty { session_id } => assert_eq!(session_id, "s1"),
        _ => panic!("expected a conditional delete"),
    }
    assert!(app.workspace_state().sessions.is_empty());
}

#[test]
fn cleanup_keeps_a_created_session_after_an_event_or_draft() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(session_pane("s1", "one"));
    app.handle_event(Event::Created(Session::new("s1", "one", "/tmp")), &tx);
    while rx.try_recv().is_ok() {}

    let event = SessionEvent {
        session_id: "s1".into(),
        seq: 1,
        ts: 0,
        kind: EventKind::UserMessage,
        payload: serde_json::json!({"text": "hi"}),
    };
    app.handle_event(
        Event::Notification(eix_core::Notification::new("session.event", event)),
        &tx,
    );
    app.cleanup_empty_sessions(&tx);
    assert!(rx.try_recv().is_err(), "a used session must be kept");

    // A draft in the prompt is also input.
    app.handle_event(Event::Created(Session::new("s2", "two", "/tmp")), &tx);
    while rx.try_recv().is_ok() {}
    app.input_session = Some("s2".into());
    app.input.set_text("unsent draft");
    app.cleanup_empty_sessions(&tx);
    assert!(rx.try_recv().is_err(), "a draft must keep the session");
}

#[test]
fn leader_x_keeps_the_prompt_in_normal_mode() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(session_pane("s1", "one"));
    app.focused = 0;
    app.views[0].session.status = SessionStatus::Running;
    app.focus = Focus::Input;
    app.input.enter_normal();

    app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
    app.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE), &tx);

    assert_eq!(app.input.mode(), Mode::Normal);
    assert!(matches!(rx.try_recv(), Ok(Command::Abort(id)) if id == "s1"));

    // A delayed draft load must not push the prompt back into insert mode.
    app.input_session = Some("s1".to_string());
    app.handle_event(
        Event::Draft {
            session_id: "s1".to_string(),
            text: "restored draft".to_string(),
        },
        &tx,
    );
    assert_eq!(app.input.mode(), Mode::Normal);
    assert_eq!(app.input.text(), "restored draft");
}

#[test]
fn triple_esc_in_normal_mode_aborts_a_running_turn() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(session_pane("s1", "one"));
    app.focused = 0;
    app.views[0].session.status = SessionStatus::Running;
    app.focus_input();
    let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
    app.handle_input_key(esc, &tx); // insert -> normal
    app.handle_input_key(esc, &tx); // arm 1
    app.handle_input_key(esc, &tx); // arm 2
    app.handle_input_key(esc, &tx); // abort
    let mut cancelled = None;
    while let Ok(command) = rx.try_recv() {
        if let Command::Abort(id) = command {
            cancelled = Some(id);
        }
    }
    assert_eq!(cancelled.as_deref(), Some("s1"));
    assert!(matches!(app.focus, Focus::Input));
}

#[test]
fn cd_completion_lists_matching_directories() {
    let dir = std::env::temp_dir().join(format!(
        "eix-cd-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(dir.join("src/app")).unwrap();
    std::fs::create_dir_all(dir.join("scripts")).unwrap();
    std::fs::create_dir_all(dir.join(".hidden")).unwrap();
    std::fs::write(dir.join("src/main.rs"), "fn main() {}").unwrap();

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("s1", "one", dir.clone()),
        Vec::new(),
    ));
    app.focused = 0;
    app.focus = Focus::Input;

    app.input.set_text("/cd s");
    assert_eq!(app.cd_matches(), vec!["scripts/", "src/"]);
    assert!(app.cd_menu_open());

    // Tab accepts the first row; the trailing slash lists the next level.
    app.handle_input_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE), &tx);
    assert_eq!(app.input.text(), "/cd scripts/");

    // Enter on an existing directory switches to exactly that path.
    app.handle_input_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    let mut cwd = None;
    while let Ok(command) = rx.try_recv() {
        if let Command::SetCwd { path, .. } = command {
            cwd = Some(path);
        }
    }
    assert_eq!(cwd.as_deref(), Some("scripts/"));

    // Listing children must not make Enter jump into the first child.
    app.input.set_text("/cd src/");
    assert_eq!(app.cd_matches(), vec!["src/app/"]);
    app.handle_input_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    let mut cwd = None;
    while let Ok(command) = rx.try_recv() {
        if let Command::SetCwd { path, .. } = command {
            cwd = Some(path);
        }
    }
    assert_eq!(cwd.as_deref(), Some("src/"));

    // Hidden directories only show after a leading dot.
    app.input.set_text("/cd .");
    assert_eq!(app.cd_matches(), vec![".hidden/"]);

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn undo_aliases_rewind_and_opens_the_checkpoint_picker() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = command_app_with_turns();
    assert!(app.handle_command_text("/undo", &tx, true));

    let picker = app.picker.as_ref().expect("rewind picker");
    assert_eq!(picker.kind, PickerKind::Rewind);
    assert_eq!(
        picker
            .items
            .iter()
            .map(|item| item.value.as_str())
            .collect::<Vec<_>>(),
        vec!["5", "3", "1"]
    );
}

#[test]
fn rewind_number_counts_back_from_the_newest_turn_and_takes_a_scope() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = command_app_with_turns();
    assert!(app.handle_command_text("/rewind 2 files", &tx, true));

    let sent = drain_commands(&mut rx);
    assert!(
        sent.iter().any(|command| matches!(
            command,
            Command::Rewind {
                session_id,
                at_seq: 3,
                scope: eix_core::RewindScope::Files,
            } if session_id == "s1"
        )),
        "unexpected commands: {}",
        sent.len()
    );

    // A literal event sequence is accepted too.
    assert!(app.handle_command_text("/rewind e1 chat", &tx, true));
    let sent = drain_commands(&mut rx);
    assert!(sent.iter().any(|command| matches!(
        command,
        Command::Rewind {
            at_seq: 1,
            scope: eix_core::RewindScope::Conversation,
            ..
        }
    )));
}

#[test]
fn editor_switches_between_vim_and_plain_editing() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = command_app_with_turns();
    assert!(!app.input.is_plain(), "the Vim editor is the default");

    // Plain editing: a letter that is a Vim command types verbatim, and Esc no
    // longer switches modes.
    assert!(app.handle_command_text("/editor plain", &tx, true));
    assert!(app.error.is_none(), "{:?}", app.error);
    assert!(app.input.is_plain());
    app.input
        .handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE));
    app.input
        .handle_key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::NONE));
    assert_eq!(app.input.text(), "dw");
    app.input
        .handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert_eq!(app.input.mode(), Mode::Insert, "plain mode keeps typing");

    // The badge says `T` (typing) instead of a Vim mode letter.
    let line = line_text(&app.status_bar_left());
    assert!(line.starts_with(" T "), "plain badge: {line:?}");

    // Switching back restores the modal editor. A slash command clears the
    // prompt before it dispatches, so what matters here is that the prompt is
    // immediately usable again; the draft itself is preserved by
    // `Editor::set_plain`, which the editor tests cover directly.
    assert!(app.handle_command_text("/editor vim", &tx, true));
    assert!(!app.input.is_plain());
    // Vim editing is back: Esc leaves insert mode again.
    app.input
        .handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert_eq!(
        app.input.mode(),
        Mode::Normal,
        "vim modal editing is restored"
    );
    app.input
        .handle_key(KeyEvent::new(KeyCode::Char('i'), KeyModifiers::NONE));
    app.input
        .handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE));
    assert_eq!(app.input.text(), "x", "i returns to insert mode and types");

    // A typo is a usage error, not a silent fallback.
    assert!(app.handle_command_text("/editor emacs-ultra", &tx, true));
    assert!(app.error.is_some());
    assert!(!app.input.is_plain(), "unchanged after a rejected name");
}

#[test]
fn editor_opens_a_picker_with_the_current_flavour_selected() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = command_app_with_turns();

    // No argument opens the picker instead of printing a status line.
    assert!(app.handle_command_text("/editor", &tx, true));
    let picker = app.picker.as_ref().expect("editor picker");
    assert_eq!(picker.kind, PickerKind::Editor);
    assert_eq!(
        picker
            .items
            .iter()
            .map(|item| item.value.as_str())
            .collect::<Vec<_>>(),
        vec!["vim", "plain"]
    );
    assert_eq!(picker.selected, 0, "vim is the default");
    assert!(!app.input.is_plain(), "opening changes nothing");

    // Enter on the plain row switches the prompt and closes the overlay.
    app.picker.as_mut().unwrap().selected = 1;
    app.picker_enter(PickerKind::Editor, &tx);
    assert!(app.picker.is_none());
    assert!(app.input.is_plain(), "the picker applied the choice");

    // Reopening preselects the flavour now in use.
    assert!(app.handle_command_text("/editor", &tx, true));
    let picker = app.picker.as_ref().expect("editor picker");
    assert_eq!(picker.selected, 1, "plain is current");
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);
    assert!(app.picker.is_none(), "Esc closes the picker");
    assert!(app.input.is_plain(), "closing keeps the applied flavour");
}

#[test]
fn revert_command_searches_user_history_and_reverts_one_turn() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = command_app_with_turns();
    assert!(app.handle_command_text("/revert", &tx, true));

    let picker = app.picker.as_ref().expect("revert picker");
    assert_eq!(picker.kind, PickerKind::Revert);
    assert_eq!(
        picker
            .items
            .iter()
            .map(|item| item.value.as_str())
            .collect::<Vec<_>>(),
        vec!["5", "3", "1"]
    );
    assert!(picker.items[0].label.contains("third request"));
    assert!(!drain_commands(&mut rx)
        .iter()
        .any(|command| matches!(command, Command::Revert { .. })));

    // Typing searches the prompt text, not just the sequence number.
    app.picker.as_mut().unwrap().query = "second".into();
    let filtered = app.picker_filtered();
    assert_eq!(filtered.len(), 1);
    app.picker.as_mut().unwrap().selected = 0;
    app.picker_enter(PickerKind::Revert, &tx);

    // The turn is removed, so the picker only asks for confirmation first.
    assert!(drain_commands(&mut rx).is_empty());
    assert_eq!(
        app.picker.as_ref().map(|picker| picker.kind),
        Some(PickerKind::RevertConfirm)
    );
    assert_eq!(app.pending_message_seq, Some(3));
    app.status.clear();
    app.picker.as_mut().unwrap().selected = 1;
    app.picker_enter(PickerKind::RevertConfirm, &tx);

    assert!(drain_commands(&mut rx).iter().any(|command| matches!(
        command,
        Command::Revert {
            session_id,
            at_seq: 3,
            ..
        } if session_id == "s1"
    )));
    assert!(app.picker.is_none());
    assert!(app.status.contains("e3"));
}

#[test]
fn revert_command_accepts_a_sequence_or_history_index() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = command_app_with_turns();

    // The second-newest user message is e3. Naming it still confirms first.
    assert!(app.handle_command_text("/revert 2", &tx, true));
    assert!(!drain_commands(&mut rx)
        .iter()
        .any(|command| matches!(command, Command::Revert { .. })));
    assert_eq!(
        app.picker.as_ref().map(|picker| picker.kind),
        Some(PickerKind::RevertConfirm)
    );
    assert_eq!(app.pending_message_seq, Some(3));
    app.picker.as_mut().unwrap().selected = 1;
    app.picker_enter(PickerKind::RevertConfirm, &tx);
    assert!(drain_commands(&mut rx).iter().any(|command| matches!(
        command,
        Command::Revert {
            session_id,
            at_seq: 3,
            ..
        } if session_id == "s1"
    )));

    assert!(app.handle_command_text("/revert e1", &tx, true));
    assert_eq!(app.pending_message_seq, Some(1));
    app.picker.as_mut().unwrap().selected = 1;
    app.picker_enter(PickerKind::RevertConfirm, &tx);
    assert!(drain_commands(&mut rx)
        .iter()
        .any(|command| matches!(command, Command::Revert { at_seq: 1, .. })));

    assert!(app.handle_command_text("/revert 99", &tx, true));
    assert!(!drain_commands(&mut rx)
        .iter()
        .any(|command| matches!(command, Command::Revert { .. })));
    assert!(app
        .error
        .as_deref()
        .is_some_and(|error| error.contains("99")));
}
