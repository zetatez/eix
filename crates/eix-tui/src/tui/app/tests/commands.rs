//! Slash commands, keymaps and pickers.

#![allow(clippy::needless_raw_string_hashes)]

use super::super::*;
use super::*;

#[test]
fn fuzzy_matches_subsequences() {
    assert!(fuzzy_score("ses", "session").is_some());
    assert!(fuzzy_score("xyz", "session").is_none());
    assert!(fuzzy_score("", "anything").is_some());
}

#[test]
fn completed_subagent_shows_only_its_result() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("parent", "parent", "/tmp"),
        parent_spawn_events(),
    ));
    app.handle_event(
        Event::Notification(eix_core::Notification::new(
            "agent.spawned",
            serde_json::json!({
                "session_id": "parent",
                "agent_id": "child-1",
                "call_id": "call-1",
                "name": "parent/scout-1",
            }),
        )),
        &tx,
    );
    app.handle_event(
        Event::Notification(eix_core::Notification::new(
            "session.event",
            serde_json::to_value(SessionEvent::new(
                "child-1",
                1,
                EventKind::ToolCall,
                serde_json::json!({
                    "call_id": "c2",
                    "tool": "exec_command",
                    "arguments": {"cmd": "cat src/parser.rs"},
                }),
            ))
            .unwrap(),
        )),
        &tx,
    );
    let running = render_transcript(&app.views[0], 60);
    assert!(running.contains("▤ $ cat src/parser.rs"), "{running}");

    app.handle_event(
        Event::Notification(eix_core::Notification::new(
            "agent.completed",
            serde_json::json!({
                "session_id": "parent",
                "agent_id": "child-1",
                "call_id": "call-1",
                "name": "parent/scout-1",
                "ok": true,
                "result": "the parser is fine",
            }),
        )),
        &tx,
    );
    let done = render_transcript(&app.views[0], 60);
    assert!(done.contains("↳ parent/scout-1 · done"), "{done}");
    assert!(done.contains("the parser is fine"), "{done}");
    assert!(!done.contains("read src/parser.rs"), "{done}");
    assert!(!done.contains('╭'), "{done}");
}

#[test]
fn failed_subagent_shows_only_the_error() {
    let session = Session::new("parent", "parent", "/tmp");
    let mut view = SessionView::new(session, parent_spawn_events());
    view.upsert_subagent("child-1".into(), "call-1".into(), "parent/scout-1".into());
    view.push_subagent_event(
        "child-1",
        SessionEvent::new(
            "child-1",
            1,
            EventKind::ToolCall,
            serde_json::json!({
                "call_id": "c2",
                "tool": "exec_command",
                "arguments": {"cmd": "cat src/parser.rs"},
            }),
        ),
    );
    view.complete_subagent(
        "child-1",
        "call-1",
        "parent/scout-1",
        false,
        None,
        Some("provider exploded".into()),
    );

    let rendered = render_transcript(&view, 60);
    assert!(rendered.contains("↳ parent/scout-1 · failed"), "{rendered}");
    assert!(rendered.contains("provider exploded"), "{rendered}");
    assert!(!rendered.contains("read src/parser.rs"), "{rendered}");
    assert!(!rendered.contains('╭'), "{rendered}");
}

#[test]
fn subagent_card_shows_streamed_thinking() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("parent", "parent", "/tmp"),
        parent_spawn_events(),
    ));
    app.handle_event(
        Event::Notification(eix_core::Notification::new(
            "agent.spawned",
            serde_json::json!({
                "session_id": "parent",
                "agent_id": "child-1",
                "call_id": "call-1",
                "name": "parent/scout-1",
            }),
        )),
        &tx,
    );
    // The child has no pane of its own; its reasoning deltas still belong in
    // the parent's card.
    for (method, delta) in [
        ("reasoning.delta", "reading the parser, "),
        ("reasoning.delta", "then the lexer"),
        ("message.delta", "partial answer"),
    ] {
        app.handle_event(
            Event::Notification(eix_core::Notification::new(
                method,
                serde_json::json!({
                    "session_id": "child-1",
                    "turn_id": "t1",
                    "delta": delta,
                }),
            )),
            &tx,
        );
    }
    let running = render_transcript(&app.views[0], 60);
    assert!(
        running.contains(&format!(
            "{} Thinking…",
            crate::tui::transcript::THINKING_ICON
        )),
        "{running}"
    );
    assert!(running.contains("reading the parser,"), "{running}");
    assert!(running.contains("then the lexer"), "{running}");
    // Answer text is not mirrored live; it arrives with the stored event.
    assert!(!running.contains("partial answer"), "{running}");
    assert_eq!(running.matches("│ ").count(), 5, "{running}");

    // The stored message carries the same reasoning, so the live copy goes
    // away instead of showing up twice.
    app.handle_event(
        Event::Notification(eix_core::Notification::new(
            "session.event",
            serde_json::to_value(SessionEvent::new(
                "child-1",
                1,
                EventKind::AssistantMessage,
                serde_json::json!({
                    "text": "done",
                    "model": "mock",
                    "reasoning": "reading the parser, then the lexer",
                }),
            ))
            .unwrap(),
        )),
        &tx,
    );
    let stored = render_transcript(&app.views[0], 60);
    assert!(
        !stored.contains(&format!(
            "{} Thinking…",
            crate::tui::transcript::THINKING_ICON
        )),
        "{stored}"
    );
    assert!(
        stored.contains(&format!(
            "{} reading the parser, then the lexer",
            crate::tui::transcript::THINKING_ICON
        )),
        "{stored}"
    );
}

#[test]
fn subagent_thinking_keeps_only_the_visible_tail() {
    let session = Session::new("parent", "parent", "/tmp");
    let mut view = SessionView::new(session, parent_spawn_events());
    view.upsert_subagent("child-1".into(), "call-1".into(), "parent/scout-1".into());

    let mut long = String::from("first thought\n");
    for _ in 0..80 {
        long.push_str("middle filler line\n");
    }
    long.push_str("newest thought");
    view.push_subagent_delta("child-1", "t1", true, &long);

    let rendered = render_transcript(&view, 60);
    assert!(rendered.contains("newest thought"), "{rendered}");
    assert!(!rendered.contains("first thought"), "{rendered}");
    assert!(rendered.contains('…'), "{rendered}");
    assert_eq!(rendered.matches("│ ").count(), 5, "{rendered}");

    // Short multi-line thinking fits whole; the first line is not mistaken for
    // a truncated head.
    let mut short = SessionView::new(
        Session::new("parent", "parent", "/tmp"),
        parent_spawn_events(),
    );
    short.upsert_subagent("child-1".into(), "call-1".into(), "parent/scout-1".into());
    short.push_subagent_delta("child-1", "t1", true, "first line\nsecond line");
    let rendered = render_transcript(&short, 60);
    assert!(rendered.contains("first line"), "{rendered}");
    assert!(rendered.contains("second line"), "{rendered}");

    // A new turn starts with a clean buffer, and a retry drops the partial
    // buffer so the re-streamed thinking does not double up.
    view.push_subagent_delta("child-1", "t2", true, "second turn");
    assert_eq!(view.subagents["child-1"].reasoning, "second turn");
    view.clear_subagent_reasoning("child-1", "t2");
    assert!(view.subagents["child-1"].reasoning.is_empty());
}

#[test]
fn subagents_command_opens_the_live_child_picker() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["parent"]);
    app.views[0].upsert_subagent("child-1".into(), "call-1".into(), "parent/review-2".into());
    app.views[0].upsert_subagent("child-2".into(), "call-2".into(), "parent/scout-1".into());

    assert!(app.handle_prompt_command("/subagents", &tx));
    assert_eq!(
        app.picker.as_ref().map(|picker| picker.kind),
        Some(PickerKind::SubagentActivity)
    );
    let filtered = app.picker_filtered();
    let names: Vec<String> = filtered
        .iter()
        .map(|&index| app.views[0].subagents_sorted()[index].1.name.clone())
        .collect();
    assert_eq!(names, ["parent/review-2", "parent/scout-1"]);

    // The query matches names, ids, status and call ids.
    app.picker.as_mut().expect("picker").query = "scout".into();
    let filtered = app.picker_filtered();
    assert_eq!(filtered.len(), 1);
    assert_eq!(
        app.views[0].subagents_sorted()[filtered[0]].1.name,
        "parent/scout-1"
    );

    app.picker.as_mut().expect("picker").query = "failed".into();
    assert!(app.picker_filtered().is_empty());
}

#[test]
fn subagents_only_open_through_the_command() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["parent"]);
    app.focus = Focus::Transcript;
    app.views[0].upsert_subagent("child-1".into(), "call-1".into(), "parent/scout-1".into());

    // Subagents is low-frequency: no leader chord, only /subagents.
    for ch in ['p', 'i'] {
        app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
        app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE), &tx);
        assert!(app.picker.is_none(), "leader+{ch} should stay free");
        assert!(!app.pending_leader, "leader+{ch} should clear the prefix");
    }
}

#[test]
fn subagents_without_children_falls_back_to_the_limit_picker() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["parent"]);

    assert!(app.handle_prompt_command("/subagents", &tx));
    assert_eq!(
        app.picker.as_ref().map(|picker| picker.kind),
        Some(PickerKind::Subagents)
    );
    app.picker = None;

    // The explicit spelling still opens the limit picker even with children.
    app.views[0].upsert_subagent("child-1".into(), "call-1".into(), "parent/scout-1".into());
    assert!(app.handle_prompt_command("/subagents limit", &tx));
    assert_eq!(
        app.picker.as_ref().map(|picker| picker.kind),
        Some(PickerKind::Subagents)
    );
}

#[test]
fn subagent_picker_previews_live_activity() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["parent"]);
    let view = &mut app.views[0];
    view.upsert_subagent("child-1".into(), "call-1".into(), "parent/scout-1".into());
    view.push_subagent_event(
        "child-1",
        SessionEvent::new(
            "child-1",
            1,
            EventKind::ToolCall,
            serde_json::json!({
                "call_id": "c1",
                "tool": "exec_command",
                "arguments": {"cmd": "cargo test"},
            }),
        ),
    );
    view.push_subagent_event(
        "child-1",
        SessionEvent::new(
            "child-1",
            2,
            EventKind::ToolResult,
            serde_json::json!({
                "call_id": "c1",
                "tool": "exec_command",
                "ok": true,
                "denied": false,
                "output": "all good",
            }),
        ),
    );
    view.push_subagent_event(
        "child-1",
        SessionEvent::new(
            "child-1",
            3,
            EventKind::Error,
            serde_json::json!({"message": "parser exploded"}),
        ),
    );
    view.push_subagent_delta("child-1", "t1", true, "checking the parser");
    view.push_subagent_delta("child-1", "t1", false, "partial answer");

    app.open_picker(PickerKind::SubagentActivity, &tx);
    let rendered = render_text(&mut app, 100, 30);
    assert!(rendered.contains("subagents — live activity"), "{rendered}");
    assert!(rendered.contains("live activity"), "{rendered}");
    assert!(rendered.contains("cargo test"), "{rendered}");
    assert!(rendered.contains("parser exploded"), "{rendered}");
    assert!(rendered.contains("checking the parser"), "{rendered}");
    assert!(rendered.contains("✎ Answer…"), "{rendered}");
    assert!(rendered.contains("partial answer"), "{rendered}");

    // The preview is keyed by the live revision, so later child activity
    // replaces the cached text instead of freezing the first frame.
    app.views[0].push_subagent_event(
        "child-1",
        SessionEvent::new(
            "child-1",
            4,
            EventKind::ToolCall,
            serde_json::json!({
                "call_id": "c2",
                "tool": "exec_command",
                "arguments": {"cmd": "rg TODO src"},
            }),
        ),
    );
    let rendered = render_text(&mut app, 100, 30);
    assert!(rendered.contains("rg TODO"), "{rendered}");
}

#[test]
fn subagent_picker_keeps_the_list_narrow_and_the_preview_wide() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["parent"]);
    app.views[0].upsert_subagent("child-1".into(), "call-1".into(), "parent/review-2".into());
    app.views[0].push_subagent_event(
        "child-1",
        SessionEvent::new(
            "child-1",
            1,
            EventKind::ToolCall,
            serde_json::json!({
                "call_id": "c1",
                "tool": "exec_command",
                "arguments": {"cmd": "rg 0123456789012345678901 src"},
            }),
        ),
    );
    app.open_picker(PickerKind::SubagentActivity, &tx);
    let rendered = render_text(&mut app, 100, 30);
    // The preview owns most of the dialog, so the command stays on one line;
    // the old 42% pane wrapped it.
    assert!(
        rendered.contains("rg 0123456789012345678901 src"),
        "{rendered}"
    );
    // The narrow list still shows the whole child name and its status.
    assert!(rendered.contains("parent/review-2"), "{rendered}");
    assert!(rendered.contains("running"), "{rendered}");
}

#[test]
fn completed_command_result_stays_open_briefly_then_collapses() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("s1", "tools", "/tmp"),
        vec![SessionEvent::new(
            "s1",
            1,
            EventKind::ToolCall,
            serde_json::json!({
                "call_id": "c1",
                "tool": "exec_command",
                "arguments": {"cmd": "echo hi"},
            }),
        )],
    ));

    app.handle_event(
        Event::Notification(eix_core::Notification::new(
            "session.event",
            serde_json::to_value(SessionEvent::new(
                "s1",
                2,
                EventKind::ToolResult,
                serde_json::json!({
                    "call_id": "c1",
                    "tool": "exec_command",
                    "ok": true,
                    "denied": false,
                    "output": "hi there",
                }),
            ))
            .expect("event json"),
        )),
        &tx,
    );

    // The result is expanded as soon as it lands, without a click.
    let open = render_transcript(&app.views[0], 60);
    assert!(open.contains("hi there"), "{open}");
    assert_eq!(
        app.views[0].folds.get(&FoldId::Event(1)),
        Some(&true),
        "the result card should be open"
    );

    // The next tick after the linger closes it again.
    app.views[0]
        .auto_collapse
        .insert(FoldId::Event(1), Instant::now());
    app.tick(&tx);
    let closed = render_transcript(&app.views[0], 60);
    assert!(!closed.contains("hi there"), "{closed}");
    assert!(closed.contains("echo hi"), "{closed}");
    assert_eq!(app.views[0].folds.get(&FoldId::Event(1)), None);
}

#[test]
fn expanded_command_omits_redundant_labels_and_gutter() {
    let session = Session::new("s1", "tools", "/tmp");
    let events = vec![
        SessionEvent::new(
            "s1",
            1,
            EventKind::ToolCall,
            serde_json::json!({
                "call_id": "c1",
                "tool": "exec_command",
                "arguments": {"command": "echo hi"},
            }),
        ),
        SessionEvent::new(
            "s1",
            2,
            EventKind::ToolResult,
            serde_json::json!({
                "call_id": "c1",
                "tool": "exec_command",
                "ok": true,
                "denied": false,
                "output": "hi",
            }),
        ),
    ];
    let mut view = SessionView::new(session, events);
    view.folds.insert(FoldId::Event(1), true);
    let expanded = render_transcript(&view, 60);

    // The header already shows `$ echo hi`; the body is only the output.
    assert!(!expanded.contains("input"), "{expanded}");
    assert!(!expanded.contains("output"), "{expanded}");
    assert!(!expanded.contains('│'), "{expanded}");
    let output = expanded
        .lines()
        .find(|line| line.trim() == "hi")
        .expect("command output line");
    assert_eq!(output, "    hi");
}

#[test]
fn long_command_wraps_in_header_without_repeating_in_body() {
    let session = Session::new("s1", "tools", "/tmp");
    let command = format!("echo {}", "x".repeat(120));
    let events = vec![
        SessionEvent::new(
            "s1",
            1,
            EventKind::ToolCall,
            serde_json::json!({
                "call_id": "c1",
                "tool": "exec_command",
                "arguments": {"command": command, "cwd": "/tmp"},
            }),
        ),
        SessionEvent::new(
            "s1",
            2,
            EventKind::ToolResult,
            serde_json::json!({
                "call_id": "c1",
                "tool": "exec_command",
                "ok": true,
                "denied": false,
                "output": "done",
            }),
        ),
    ];
    let mut view = SessionView::new(session, events);
    view.folds.insert(FoldId::Event(1), true);
    let expanded = render_transcript(&view, 60);
    let lines: Vec<&str> = expanded.lines().collect();

    // The command is no longer elided and its status sits on the line
    // below the wrapped command instead of at the right edge.
    assert!(lines[0].contains("$ echo"), "{expanded}");
    assert!(!lines[0].contains("ok"), "{expanded}");
    assert!(!expanded.contains('…'), "{expanded}");
    let status_line = lines
        .iter()
        .position(|line| line.trim() == "● ok")
        .expect("status line");
    assert!(status_line > 0, "{expanded}");
    assert!(
        lines[status_line - 1].starts_with("     ") && lines[status_line - 1].contains('x'),
        "{expanded}"
    );
    // The command wraps onto continuation lines aligned under the summary.
    assert!(
        lines
            .iter()
            .any(|line| line.starts_with("     ") && line.contains('x')),
        "{expanded}"
    );
    // No truncated header plus a full repeated command line in the body.
    assert_eq!(expanded.matches("$ echo").count(), 1, "{expanded}");
    assert!(
        !lines.iter().any(|line| line.starts_with("    $ ")),
        "{expanded}"
    );
    // Every byte of the command is shown exactly once.
    assert_eq!(expanded.matches('x').count(), 120, "{expanded}");
}

#[test]
fn expanded_tool_card_shows_the_full_long_command() {
    let session = Session::new("s1", "tools", "/tmp");
    let command = format!("echo {} ENDMARK", "x".repeat(70));
    let events = vec![SessionEvent::new(
        "s1",
        1,
        EventKind::ToolCall,
        serde_json::json!({
            "call_id": "c1",
            "tool": "exec_command",
            "arguments": {"command": command, "cwd": "/tmp"},
        }),
    )];
    let mut view = SessionView::new(session, events);

    let open = render_transcript(&view, 60);
    assert!(open.contains("ENDMARK"), "{open}");
    assert!(open.contains("cwd: /tmp"), "{open}");

    view.folds.insert(FoldId::Event(1), false);
    let collapsed = render_transcript(&view, 60);
    assert!(!collapsed.contains("ENDMARK"), "{collapsed}");
    assert!(collapsed.contains('…'), "{collapsed}");
}

#[test]
fn clicking_a_subagent_card_opens_the_child_session() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    let parent = Session::new("parent", "parent", "/tmp");
    let mut child = Session::new("child-1", "parent/scout-1", "/tmp");
    child.origin = eix_core::SessionOrigin::Agent;
    child.parent_id = Some("parent".into());
    app.sessions = vec![parent.clone(), child.clone()];
    let mut view = SessionView::new(parent, parent_spawn_events());
    view.upsert_subagent("child-1".into(), "call-1".into(), "parent/scout-1".into());
    view.slots = vec![Some(crate::tui::transcript::Fold {
        id: FoldId::Event(1),
        open: true,
    })];
    view.text_lines = vec!["  ● ↳ parent/scout-1 · running".into()];
    app.views.push(view);
    app.pane_areas = vec![Rect::new(0, 0, 60, 10)];

    let mouse = |kind, column, row| MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    };
    app.handle_mouse(mouse(MouseEventKind::Down(MouseButton::Left), 6, 1), &tx);
    app.handle_mouse(mouse(MouseEventKind::Up(MouseButton::Left), 6, 1), &tx);

    assert_eq!(
        app.pending_attach
            .as_ref()
            .map(|pending| pending.session_id.as_str()),
        Some("child-1")
    );
    match rx.try_recv() {
        Ok(Command::Attach(session_id)) => assert_eq!(session_id, "child-1"),
        Ok(_) => panic!("unexpected command"),
        Err(err) => panic!("unexpected command error: {err}"),
    }
}

#[test]
fn pasting_into_the_command_line_keeps_it_on_one_line() {
    let mut app = App::new(None);
    app.open_cmdline();

    app.handle_paste("/perm build\n/quit");

    assert_eq!(
        app.cmdline.as_ref().map(|cmdline| cmdline.text.as_str()),
        Some("/perm build /quit"),
        "newlines cannot open a second command"
    );
}

#[test]
fn command_line_shows_a_dynamic_filtered_command_menu() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    app.focus_input();
    app.input.enter_normal();

    app.handle_key(KeyEvent::new(KeyCode::Char(':'), KeyModifiers::NONE), &tx);
    assert!(!app.cmdline_menu_open(), "the menu must wait for Tab");
    assert!(!app.cmdline_matches().is_empty());

    type_text(&mut app, &tx, "mod");
    assert!(!app.cmdline_menu_open(), "typing alone must not open it");
    app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE), &tx);
    assert!(app.cmdline_menu_open(), "Tab enables the command menu");
    let names: Vec<&str> = app
        .cmdline_matches()
        .into_iter()
        .map(|spec| spec.name.as_str())
        .collect();
    assert!(names.contains(&"model"), "{names:?}");
    assert!(names.iter().all(|name| name.starts_with("mod")));

    // Arguments hide the command menu.
    type_text(&mut app, &tx, " provider/model");
    assert!(!app.cmdline_menu_open());

    // `/` and `?` command lines are transcript searches, not command menus.
    app.cmdline = None;
    app.handle_key(KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE), &tx);
    assert!(!app.cmdline_menu_open());
    assert!(app.cmdline_matches().is_empty());
}

#[test]
fn command_line_menu_navigates_with_ctrl_keys() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    app.focus_input();
    app.input.enter_normal();

    app.handle_key(KeyEvent::new(KeyCode::Char(':'), KeyModifiers::NONE), &tx);
    type_text(&mut app, &tx, "re");
    app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE), &tx);
    assert_eq!(
        app.cmdline.as_ref().map(|cmdline| cmdline.text.as_str()),
        Some("ready")
    );
    let names: Vec<&str> = app
        .cmdline_matches()
        .into_iter()
        .map(|spec| spec.name.as_str())
        .collect();
    assert_eq!(
        names,
        vec!["ready", "reload", "rewind", "revert", "redo", "rename"]
    );
    assert_eq!(app.cmdline_menu_cursor, None);

    app.handle_key(
        KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL),
        &tx,
    );
    assert_eq!(app.cmdline_menu_cursor, Some(1));
    assert_eq!(
        app.selected_cmdline_match().map(|spec| spec.name.as_str()),
        Some("reload")
    );
    assert_eq!(
        app.cmdline.as_ref().map(|cmdline| cmdline.text.as_str()),
        Some("ready"),
        "moving the menu cursor must not rewrite the typed prefix"
    );

    app.handle_key(
        KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL),
        &tx,
    );
    assert_eq!(app.cmdline_menu_cursor, Some(0));
    app.handle_key(
        KeyEvent::new(KeyCode::Char('n'), KeyModifiers::CONTROL),
        &tx,
    );
    assert_eq!(app.cmdline_menu_cursor, Some(1));
    app.handle_key(
        KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL),
        &tx,
    );
    assert_eq!(app.cmdline_menu_cursor, Some(0));

    // Terminals may report Ctrl-J as Ctrl-Enter; both move the menu.
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL), &tx);
    assert_eq!(app.cmdline_menu_cursor, Some(1));
    // Enter accepts the highlighted row, not the completed first match.
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    assert!(app.cmdline.is_none());
}

#[test]
fn picker_kinds_map_to_daemon_providers() {
    assert_eq!(PickerKind::Files.data_kind(), Some(eix_core::KIND_FILES));
    assert_eq!(PickerKind::Images.data_kind(), Some(eix_core::KIND_IMAGES));
    assert_eq!(PickerKind::Grep.data_kind(), Some(eix_core::KIND_GREP));
    assert_eq!(PickerKind::Git.data_kind(), Some(eix_core::KIND_GIT));
    assert!(PickerKind::Sessions.data_kind().is_none());
    assert!(PickerKind::Commands.data_kind().is_none());
    assert!(PickerKind::Themes.data_kind().is_none());
    assert!(!PickerKind::Files.title().is_empty());
    assert!(!PickerKind::Commands.hint().is_empty());
}

#[test]
fn file_picker_inserts_at_path_into_the_native_prompt() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.picker = Some(Picker {
        kind: PickerKind::Files,
        query: String::new(),
        selected: 0,
        provider: None,
        scope: None,
        items: vec![PickerItem::new("src/main.rs"), PickerItem::new("README.md")],
        items_rev: 0,
        filter: PickerFilterCache::default(),
        scroll: 0,
        loading: false,
        preview: PickerPreview::default(),
        preview_request: None,
        marks: Vec::new(),
    });
    app.handle_picker_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    assert!(app.picker.is_none());
    assert_eq!(app.input.text(), "@src/main.rs");
    assert!(matches!(app.focus, Focus::Input));
}

#[test]
fn skills_picker_inserts_a_mention_instead_of_the_body() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.input.set_text("please ");
    app.picker = Some(Picker {
        kind: PickerKind::Skills,
        query: String::new(),
        selected: 0,
        provider: None,
        scope: None,
        items: vec![PickerItem::new("review")],
        items_rev: 0,
        filter: PickerFilterCache::default(),
        scroll: 0,
        loading: false,
        preview: PickerPreview::default(),
        preview_request: None,
        marks: Vec::new(),
    });
    app.handle_picker_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    assert!(app.picker.is_none());
    assert_eq!(app.input.text(), "please @review");
    assert!(matches!(app.focus, Focus::Input));
    assert_eq!(app.status, "inserted @review");
}

#[test]
fn skills_command_inserts_a_mention_and_keeps_arguments() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = command_app_with_turns();

    assert!(app.handle_command_text("/skills review src/lib.rs", &tx, true));
    assert_eq!(app.input.text(), "@review src/lib.rs");
    assert!(matches!(app.focus, Focus::Input));
    assert_eq!(app.status, "inserted @review");
}

#[test]
fn grep_command_opens_with_an_initial_query() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    assert!(app.handle_command_text("/grep TODO", &tx, true));
    let picker = app.picker.as_ref().expect("grep picker");
    assert_eq!(picker.kind, PickerKind::Grep);
    assert_eq!(picker.query, "TODO");
    assert!(picker.loading);
    assert!(app.picker_query_due);
}

#[test]
fn file_picker_preview_requests_the_selected_file() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    app.picker = Some(Picker {
        kind: PickerKind::Files,
        query: String::new(),
        selected: 0,
        provider: None,
        scope: None,
        items: vec![PickerItem::new("src/a.rs"), PickerItem::new("src/b.rs")],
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
    assert_eq!(kind, eix_core::KIND_FILES);
    assert_eq!(session_id.as_deref(), Some("s1"));
    assert_eq!(value, "src/a.rs");

    app.picker.as_mut().unwrap().selected = 1;
    let filtered = app.picker_filtered();
    app.sync_picker_preview(&filtered, 1);
    let (_, _, value) = app.take_picker_preview_request().unwrap();
    assert_eq!(value, "src/b.rs");

    // A response for the previous row must not overwrite the new preview.
    app.handle_event(
        Event::PickerPreview {
            kind: eix_core::KIND_FILES.into(),
            value: "src/a.rs".into(),
            text: Some("old contents".into()),
            error: None,
        },
        &tx,
    );
    assert!(app.picker.as_ref().unwrap().preview.text.is_none());
    app.handle_event(
        Event::PickerPreview {
            kind: eix_core::KIND_FILES.into(),
            value: "src/b.rs".into(),
            text: Some("fn b() {}".into()),
            error: None,
        },
        &tx,
    );
    assert_eq!(
        app.picker_preview_lines(&filtered, usize::MAX),
        vec!["fn b() {}".to_string()]
    );
}

#[test]
fn file_picker_draws_the_lazy_preview_on_the_right() {
    let mut app = app_with_panes(&["s1"]);
    app.picker = Some(Picker {
        kind: PickerKind::Files,
        query: String::new(),
        selected: 0,
        provider: None,
        scope: None,
        items: vec![PickerItem::new("src/a.rs")],
        items_rev: 0,
        filter: PickerFilterCache::default(),
        scroll: 0,
        loading: false,
        preview: PickerPreview {
            key: Some("src/a.rs".into()),
            text: Some("   1 │ fn a() {}".into()),
            rendered: None,
            rendered_width: 0,
            error: None,
            loading: false,
        },
        preview_request: None,
        marks: Vec::new(),
    });

    let rendered = render_text(&mut app, 100, 24);
    assert!(rendered.contains("fn a() {}"), "{rendered}");
}

#[test]
fn picker_repaints_its_whole_rect_every_frame() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    app.open_picker(PickerKind::Models, &tx);

    let backend = ratatui::backend::TestBackend::new(80, 24);
    let mut terminal = ratatui::Terminal::new(backend).unwrap();
    let first = terminal
        .draw(|frame| app.draw(frame))
        .unwrap()
        .buffer
        .clone();
    let second = terminal
        .draw(|frame| app.draw(frame))
        .unwrap()
        .buffer
        .clone();
    assert_eq!(first, second, "two idle picker frames must be identical");

    // An identical frame still has to write the popup: the terminal may be
    // showing something else there (an image or a stale frame), so its border
    // is forced through the diff instead of trusting the previous buffer.
    let repainted: std::collections::HashSet<(u16, u16)> =
        first.diff_iter(&second).map(|(x, y, _)| (x, y)).collect();
    let rect = search_dialog_rect(Rect::new(0, 0, 80, 24));
    for y in rect.top()..rect.bottom() {
        for x in rect.left()..rect.right() {
            assert!(
                repainted.contains(&(x, y)),
                "cell ({x}, {y}) of the picker was not repainted"
            );
        }
    }
}

#[test]
fn file_picker_clips_long_preview_lines() {
    let mut app = app_with_panes(&["s1"]);
    app.picker = Some(Picker {
        kind: PickerKind::Files,
        query: String::new(),
        selected: 0,
        provider: None,
        scope: None,
        items: vec![PickerItem::new("src/a.rs")],
        items_rev: 0,
        filter: PickerFilterCache::default(),
        scroll: 0,
        loading: false,
        preview: PickerPreview {
            key: Some("src/a.rs".into()),
            text: Some(format!("   1 │ {}", "x".repeat(300))),
            rendered: None,
            rendered_width: 0,
            error: None,
            loading: false,
        },
        preview_request: None,
        marks: Vec::new(),
    });

    let rendered = render_text(&mut app, 100, 24);
    let clipped = rendered
        .lines()
        .filter(|line| line.contains("xxxx"))
        .count();
    assert_eq!(
        clipped, 1,
        "preview wrapped instead of clipping: {rendered}"
    );
}

#[test]
fn errors_and_agent_sessions_do_not_resume() {
    for (status, agent) in [(SessionStatus::Error, false), (SessionStatus::Paused, true)] {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(None);
        let mut session = Session::new("s1", "one", "/tmp");
        session.status = status;
        if agent {
            session.origin = eix_core::SessionOrigin::Agent;
        }
        app.sessions = vec![session.clone()];
        app.pending_attach = Some(PendingAttach {
            session_id: "s1".into(),
            slot: AttachSlot::New,
        });
        app.handle_event(
            Event::Attached(AttachResult {
                session,
                events: Vec::new(),
                has_more: false,
                queued: Vec::new(),
                goal: None,
            }),
            &tx,
        );
        app.tick(&tx);
        assert!(
            find_command(&mut rx, |command| matches!(command, Command::Submit { .. })).is_none(),
            "status={status:?} agent={agent}"
        );
    }
}

#[test]
fn projects_picker_groups_by_cwd_and_sorts_by_newest_session() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    let mut alpha_old = Session::new("a1", "alpha-old", "/tmp/eix-project-a");
    alpha_old.updated_at = 1_000;
    let mut alpha_new = Session::new("a2", "alpha-new", "/tmp/eix-project-a");
    alpha_new.updated_at = 3_000;
    let mut beta = Session::new("b1", "beta", "/tmp/eix-project-b");
    beta.updated_at = 2_000;
    let mut child = Session::new("c1", "hidden-child", "/tmp/eix-project-c");
    child.origin = eix_core::SessionOrigin::Agent;
    child.updated_at = 9_999;
    app.sessions = vec![alpha_old, alpha_new, beta, child];

    app.open_picker(PickerKind::Projects, &tx);
    let items = &app.picker.as_ref().unwrap().items;
    assert_eq!(items.len(), 2, "subagents must not form projects");
    assert_eq!(items[0].value, "/tmp/eix-project-a");
    assert_eq!(items[1].value, "/tmp/eix-project-b");
    assert!(items[0].detail.as_deref().unwrap().contains("2 sessions"));
    assert!(items[1].detail.as_deref().unwrap().contains("1 session"));

    let preview = items[0].preview.as_deref().unwrap();
    let newest = preview.find("alpha-new").expect("newest session");
    let older = preview.find("alpha-old").expect("older session");
    assert!(newest < older, "{preview}");

    // Searching by a session name finds the project that contains it.
    app.picker.as_mut().unwrap().query = "alpha-new".into();
    assert_eq!(app.picker_filtered(), vec![0]);
    app.picker.as_mut().unwrap().query = "project-b".into();
    assert_eq!(app.picker_filtered(), vec![1]);
}

#[test]
fn project_view_lists_live_sessions_active_first() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.projects = vec![eix_core::Project {
        id: "prj_p".into(),
        root: "/tmp/eix-view".into(),
        kind: "dir".into(),
        name: "eix-view".into(),
        coordinator_id: Some("coord".into()),
        created_at: 0,
        updated_at: 0,
    }];
    let now = eix_core::now_ms();
    // Idle and old enough to fall outside the one-day window.
    let mut stale = Session::new("old", "stale", "/tmp/eix-view");
    stale.project_id = Some("prj_p".into());
    stale.updated_at = now - 3 * 24 * 60 * 60 * 1_000;
    // Idle but recent: it stays, below the active work.
    let mut recent = Session::new("recent", "recent", "/tmp/eix-view");
    recent.project_id = Some("prj_p".into());
    recent.updated_at = now - 60_000;
    // Running: always first, whatever its age.
    let mut busy = Session::new("busy", "busy", "/tmp/eix-view");
    busy.project_id = Some("prj_p".into());
    busy.status = eix_core::SessionStatus::Running;
    busy.updated_at = now - 5 * 24 * 60 * 60 * 1_000;
    let mut coordinator = Session::new("coord", "lead", "/tmp/eix-view");
    coordinator.project_id = Some("prj_p".into());
    coordinator.role = eix_core::ProjectRole::Coordinator;
    coordinator.updated_at = now - 120_000;
    // Another project and a sub-agent must not appear.
    let mut other = Session::new("other", "other", "/tmp/eix-other");
    other.project_id = Some("prj_other".into());
    let mut child = Session::new("kid", "kid", "/tmp/eix-view");
    child.project_id = Some("prj_p".into());
    child.origin = eix_core::SessionOrigin::Agent;
    app.sessions = vec![stale, recent, busy, coordinator, other, child];
    app.selected = 1;

    app.open_project_view(&tx);
    assert_eq!(
        app.project_view.as_ref().unwrap().focus,
        ProjectFocus::Sessions,
        "the strip takes the keys"
    );
    // Opening is a read; the board loads in the background.
    assert!(
        matches!(rx.try_recv(), Ok(Command::ListTasks { project_id }) if project_id == "prj_p")
    );

    let strip = app.project_strip_sessions("prj_p");
    let ids: Vec<&str> = strip.iter().map(|session| session.id.as_str()).collect();
    assert_eq!(
        ids,
        vec!["busy", "recent", "coord"],
        "active first, then the last day; the stale session, other projects and sub-agents stay out"
    );
}

#[test]
fn project_view_scrolls_the_strip_and_opens_the_session_under_the_cursor() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.projects = vec![eix_core::Project {
        id: "prj_s".into(),
        root: "/tmp/eix-strip".into(),
        kind: "dir".into(),
        name: "eix-strip".into(),
        coordinator_id: Some("c1".into()),
        created_at: 0,
        updated_at: 0,
    }];
    let now = eix_core::now_ms();
    let mut sessions = Vec::new();
    for index in 0..4 {
        let mut session = Session::new(format!("s{index}"), format!("s{index}"), "/tmp/eix-strip");
        session.project_id = Some("prj_s".into());
        session.updated_at = now - (index as i64) * 1_000;
        sessions.push(session);
    }
    app.sessions = sessions;
    app.selected = 0;

    app.open_project_view(&tx);
    // Opening the page asks for the board, the inbox and the coordinator's log.
    let _ = rx.try_recv();
    let _ = rx.try_recv();
    let _ = rx.try_recv();

    // `Ctrl-l` pages forward, `Ctrl-h` back; both clamp at zero.
    let ctrl_l = KeyEvent::new(KeyCode::Char('l'), KeyModifiers::CONTROL);
    app.handle_project_view_key(ctrl_l, &tx);
    assert_eq!(app.project_view.as_ref().unwrap().strip_scroll, 1);
    let ctrl_h = KeyEvent::new(KeyCode::Char('h'), KeyModifiers::CONTROL);
    app.handle_project_view_key(ctrl_h, &tx);
    app.handle_project_view_key(ctrl_h, &tx);
    assert_eq!(
        app.project_view.as_ref().unwrap().strip_scroll,
        0,
        "the strip never scrolls past its first box"
    );

    // `j` moves the cursor, `Enter` opens that session in a pane.
    app.handle_project_view_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE), &tx);
    assert_eq!(app.project_view.as_ref().unwrap().cursor, 1);
    app.handle_project_view_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    assert!(
        app.project_view.is_none(),
        "opening a session closes the page"
    );
    assert!(
        matches!(rx.try_recv(), Ok(Command::Attach(id)) if id == "s1"),
        "Enter must open the session under the cursor"
    );
}

#[test]
fn project_view_draft_goes_to_the_coordinator() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.projects = vec![eix_core::Project {
        id: "prj_d".into(),
        root: "/tmp/eix-draft".into(),
        kind: "dir".into(),
        name: "eix-draft".into(),
        coordinator_id: Some("coord".into()),
        created_at: 0,
        updated_at: 0,
    }];
    let mut coordinator = Session::new("coord", "lead", "/tmp/eix-draft");
    coordinator.project_id = Some("prj_d".into());
    coordinator.role = eix_core::ProjectRole::Coordinator;
    coordinator.updated_at = eix_core::now_ms();
    app.sessions = vec![coordinator];
    app.selected = 0;

    app.open_project_view(&tx);
    let _ = rx.try_recv();
    let _ = rx.try_recv();
    let _ = rx.try_recv();

    // `Tab` moves to the composer, which is the session's own editor: printable
    // keys type into it and Backspace erases, with the real editor's semantics.
    app.handle_project_view_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE), &tx);
    assert_eq!(
        app.project_view.as_ref().unwrap().focus,
        ProjectFocus::Input
    );
    assert_eq!(app.focus, Focus::Input, "the composer takes the keys");
    for ch in "ship it".chars() {
        app.handle_project_view_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE), &tx);
    }
    assert_eq!(app.input.text(), "ship it");
    app.handle_project_view_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE), &tx);
    assert_eq!(app.input.text(), "ship i");

    app.handle_project_view_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    assert!(
        matches!(
            rx.try_recv(),
            Ok(Command::Submit { session_id, text, .. })
                if session_id == "coord" && text == "ship i"
        ),
        "Enter must send the draft to the coordinator"
    );
    assert_eq!(app.input.text(), "", "the draft is cleared once it is sent");

    // Esc closes the page and gives the prompt back.
    app.handle_project_view_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);
    assert!(app.project_view.is_none());
    assert!(app.overlay_closed());
}

#[test]
fn projects_picker_groups_by_project_root_not_by_cwd() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    // Two sessions in different worktrees of one repository share a project
    // root, so they form one row even though their cwds differ.
    app.projects = vec![eix_core::Project {
        id: "prj_repo".into(),
        root: "/tmp/eix-repo".into(),
        kind: "git".into(),
        name: "eix-repo".into(),
        coordinator_id: None,
        created_at: 0,
        updated_at: 0,
    }];
    let mut main = Session::new("m1", "main-tree", "/tmp/eix-repo");
    main.project_id = Some("prj_repo".into());
    main.updated_at = 2_000;
    let mut linked = Session::new("w1", "linked-tree", "/tmp/eix-repo-feature");
    linked.project_id = Some("prj_repo".into());
    linked.updated_at = 3_000;
    // The daemon assigned this one no project, so it falls back to its cwd.
    // That cwd is the project root, so it joins the same row instead of
    // producing a second row for one directory.
    let mut loose = Session::new("u1", "unassigned", "/tmp/eix-repo");
    loose.updated_at = 1_000;
    app.sessions = vec![main, linked, loose];

    app.open_picker(PickerKind::Projects, &tx);
    let items = &app.picker.as_ref().unwrap().items;
    assert_eq!(items.len(), 1, "one row per project root");
    assert_eq!(items[0].value, "/tmp/eix-repo", "newest project first");
    assert!(items[0].detail.as_deref().unwrap().contains("3 sessions"));
    // The project row previews both worktree sessions.
    let preview = items[0].preview.as_deref().unwrap();
    assert!(preview.contains("main-tree"), "{preview}");
    assert!(preview.contains("linked-tree"), "{preview}");
    assert!(preview.contains("unassigned"), "{preview}");
}

#[test]
fn projects_picker_drills_into_scoped_sessions_and_opens_one() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    let mut alpha_new = Session::new("a2", "alpha-new", "/tmp/eix-project-a");
    alpha_new.updated_at = 3_000;
    let mut alpha_old = Session::new("a1", "alpha-old", "/tmp/eix-project-a");
    alpha_old.updated_at = 1_000;
    let mut beta = Session::new("b1", "beta", "/tmp/eix-project-b");
    beta.updated_at = 9_000;
    // Deliberately not in daemon order: the scoped picker must sort by time.
    app.sessions = vec![alpha_old, alpha_new, beta];

    app.open_picker(PickerKind::Projects, &tx);
    // The newest project is selected first; move to project A explicitly.
    app.picker.as_mut().unwrap().selected = 1;
    app.picker_enter(PickerKind::Projects, &tx);

    let picker = app.picker.as_ref().expect("scoped session picker");
    assert_eq!(picker.kind, PickerKind::Sessions);
    assert_eq!(
        picker.scope.as_deref(),
        Some(std::path::Path::new("/tmp/eix-project-a"))
    );
    // Only this project's sessions remain, newest first even though the
    // session list arrived in the opposite order.
    assert_eq!(app.picker_filtered(), vec![1, 0]);

    // Search stays inside the project.
    app.picker.as_mut().unwrap().query = "alpha-old".into();
    assert_eq!(app.picker_filtered(), vec![0]);
    app.picker.as_mut().unwrap().query.clear();

    // Select the older session and confirm its global index reaches Attach.
    app.picker.as_mut().unwrap().selected = 1;
    app.picker_enter(PickerKind::Sessions, &tx);
    assert!(matches!(rx.try_recv(), Ok(Command::Attach(id)) if id == "a1"));
}

#[test]
fn projects_command_opens_the_project_picker() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.sessions = vec![Session::new("s1", "one", "/tmp/eix-project-a")];
    assert!(app.handle_command_text("/projects", &tx, true));
    assert_eq!(
        app.picker.as_ref().map(|picker| picker.kind),
        Some(PickerKind::Projects)
    );
}

#[test]
fn projects_picker_reports_when_there_is_nothing_to_show() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.open_picker(PickerKind::Projects, &tx);
    assert!(app.picker_filtered().is_empty());
    assert_eq!(app.status, "projects: no sessions yet");
}

#[test]
fn help_overlay_filters_and_selects_key_entries() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.open_help();

    for ch in "approval".chars() {
        app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE), &tx);
    }
    assert!(app.help);
    assert_eq!(app.help_query, "approval");
    let count = help_entry_count(&app.help_query);
    assert!(count >= 2, "{count}");

    app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), &tx);
    assert_eq!(app.help_selected, 1);
    app.handle_key(KeyEvent::new(KeyCode::End, KeyModifiers::NONE), &tx);
    assert_eq!(app.help_selected, count - 1);

    // Plain q/j/k are search input, not shortcuts.
    app.handle_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE), &tx);
    assert!(app.help);
    assert_eq!(app.help_query, "approvalq");

    app.handle_key(
        KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL),
        &tx,
    );
    assert!(app.help_query.is_empty());
    assert_eq!(app.help_selected, 0);

    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);
    assert!(!app.help);
}

#[test]
fn help_key_descriptions_align() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.open_help();
    for ch in "layout".chars() {
        app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE), &tx);
    }

    let text = render_text(&mut app, 120, 40);
    let long = text
        .lines()
        .find(|line| line.contains("Space v"))
        .expect("long key row");
    let short = text
        .lines()
        .find(|line| line.contains("Space l"))
        .expect("short key row");
    let column = |line: &str, needle: &str| {
        let index = line.find(needle).expect("description");
        UnicodeWidthStr::width(&line[..index])
    };
    assert_eq!(
        column(long, "horizontal"),
        column(short, "cycle the enabled"),
        "{text}"
    );
}

#[test]
fn picker_detail_columns_align_for_every_kind() {
    let kinds = [
        PickerKind::Files,
        PickerKind::Grep,
        PickerKind::Git,
        PickerKind::Commands,
        PickerKind::Models,
        PickerKind::PlanModels,
        PickerKind::Agents,
        PickerKind::Subagents,
        PickerKind::Modes,
        PickerKind::Timeline,
        PickerKind::Fork,
        PickerKind::Effort,
        PickerKind::Diff,
        PickerKind::Skills,
        PickerKind::Themes,
        PickerKind::Mcp,
        PickerKind::Todos,
        PickerKind::Projects,
    ];
    for kind in kinds {
        let mut app = App::new(None);
        app.picker = Some(Picker {
            kind,
            query: String::new(),
            selected: 0,
            provider: None,
            scope: None,
            items: vec![
                PickerItem::new("a").with_label("a").with_detail("first"),
                PickerItem::new("b")
                    .with_label("long-label")
                    .with_detail("second"),
                PickerItem::new("c")
                    .with_label("a-very-long-label-that-exceeds-the-cap")
                    .with_detail("third"),
            ],
            items_rev: 0,
            filter: PickerFilterCache::default(),
            scroll: 0,
            loading: false,
            preview: PickerPreview::default(),
            preview_request: None,
            marks: Vec::new(),
        });

        let rendered = render_text(&mut app, 60, 20);
        if kind == PickerKind::Timeline {
            assert!(rendered.contains("long-label"), "{rendered}");
            for detail in ["first", "second", "third"] {
                assert!(!rendered.contains(detail), "{rendered}");
            }
            continue;
        }
        let column = |needle: &str| {
            rendered
                .lines()
                .find_map(|line| {
                    line.find(needle)
                        .map(|index| UnicodeWidthStr::width(&line[..index]))
                })
                .unwrap_or_else(|| panic!("{kind:?}: missing {needle}\n{rendered}"))
        };
        let first = column("first");
        assert_eq!(first, column("second"), "{kind:?}\n{rendered}");
        assert_eq!(first, column("third"), "{kind:?}\n{rendered}");
    }
}

#[test]
fn session_picker_metadata_columns_align() {
    let mut app = App::new(None);
    app.sessions = vec![
        Session::new("aaaaaaaa1", "a", "/tmp/one"),
        Session::new("bbbbbbbb2", "a much longer session name", "/tmp/two"),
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

    let rendered = render_text(&mut app, 80, 20);
    let column = |needle: &str| {
        rendered
            .lines()
            .find_map(|line| {
                line.find(needle)
                    .map(|index| UnicodeWidthStr::width(&line[..index]))
            })
            .unwrap_or_else(|| panic!("missing {needle}\n{rendered}"))
    };
    assert_eq!(column("aaaaaaaa"), column("bbbbbbbb"), "{rendered}");
    assert_eq!(column("/tmp/one"), column("/tmp/two"), "{rendered}");
}

#[test]
fn plugin_commands_join_the_menu_without_shadowing_builtins() {
    isolate_config_dirs();
    let cwd = std::env::current_dir().unwrap();
    let commands = merge_commands(
        &cwd,
        &eix_core::CompatConfig::default(),
        &[
            eix_core::PluginCommandInfo {
                plugin: "acme".into(),
                name: "plugin/acme/review".into(),
                args: "<path>".into(),
                description: "review from a plugin".into(),
                prompt: "Review $ARGUMENTS".into(),
                action: false,
            },
            eix_core::PluginCommandInfo {
                plugin: "acme".into(),
                name: "help".into(),
                args: String::new(),
                description: "must not shadow the built-in".into(),
                prompt: "shadowed".into(),
                action: false,
            },
        ],
    );
    let review = commands
        .iter()
        .find(|command| command.name == "plugin/acme/review")
        .expect("plugin command");
    assert_eq!(review.template.as_deref(), Some("Review $ARGUMENTS"));
    let help = commands
        .iter()
        .find(|command| command.name == "help")
        .expect("built-in help");
    assert_ne!(help.template.as_deref(), Some("shadowed"));
}

#[test]
fn data_picker_requests_its_provider() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("s1", "one", "/tmp"),
        Vec::new(),
    ));
    app.focused = 0;
    app.open_picker(PickerKind::Git, &tx);
    assert!(app.picker.as_ref().unwrap().loading);
    match rx.try_recv().expect("picker command") {
        Command::PickerData {
            session_id,
            kind,
            query,
        } => {
            assert_eq!(session_id, "s1");
            assert_eq!(kind, eix_core::KIND_GIT);
            assert!(query.is_none());
        }
        _ => panic!("expected a picker command"),
    }
}

#[test]
fn data_picker_without_a_session_stays_closed() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.open_picker(PickerKind::Files, &tx);
    assert!(app.picker.is_none());
    assert!(rx.try_recv().is_err());
}

#[test]
fn command_line_bang_runs_a_shell_command() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    app.focus_input();
    app.input.enter_normal();

    app.handle_key(KeyEvent::new(KeyCode::Char(':'), KeyModifiers::NONE), &tx);
    type_text(&mut app, &tx, "!printf hi");
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);

    assert!(app.cmdline.is_none());
    match rx.try_recv().expect("shell command") {
        Command::RunShell {
            session_id,
            command,
            insert_output,
        } => {
            assert_eq!(session_id, "s1");
            assert_eq!(command, "printf hi");
            assert!(!insert_output);
        }
        _ => panic!("unexpected command"),
    }
}

#[test]
fn command_line_read_shell_inserts_output_into_the_prompt() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    app.focus_input();
    app.input.enter_normal();

    app.handle_key(KeyEvent::new(KeyCode::Char(':'), KeyModifiers::NONE), &tx);
    type_text(&mut app, &tx, "r!printf hi");
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);

    assert!(app.cmdline.is_none());
    app.handle_event(
        Event::ShellRan {
            ok: true,
            output: "hi\n".into(),
            insert_output: true,
        },
        &tx,
    );
    assert_eq!(app.input.text(), "hi");
    assert!(matches!(app.focus, Focus::Input));
    assert!(app.status.contains("read 1 line"));
}

#[test]
fn command_line_esc_cancels_without_running_the_command() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    app.focus_input();
    app.input.set_text("draft");
    app.input.enter_normal();

    app.handle_key(KeyEvent::new(KeyCode::Char(':'), KeyModifiers::NONE), &tx);
    type_text(&mut app, &tx, "quit");
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);

    assert!(!app.should_quit);
    assert!(app.cmdline.is_none());
    assert_eq!(app.input.text(), "draft");
}

#[test]
fn command_line_edits_at_the_cursor() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    app.focus_input();
    app.input.enter_normal();

    app.handle_key(KeyEvent::new(KeyCode::Char(':'), KeyModifiers::NONE), &tx);
    type_text(&mut app, &tx, "hep");
    app.handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE), &tx);
    type_text(&mut app, &tx, "l");
    assert_eq!(
        app.cmdline.as_ref().map(|cmdline| cmdline.text.as_str()),
        Some("help")
    );
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);

    assert!(app.help);
}

#[test]
fn command_line_tab_completes_command_names() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    app.focus_input();
    app.input.enter_normal();

    app.handle_key(KeyEvent::new(KeyCode::Char(':'), KeyModifiers::NONE), &tx);
    type_text(&mut app, &tx, "hel");
    app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE), &tx);
    assert_eq!(
        app.cmdline.as_ref().map(|cmdline| cmdline.text.as_str()),
        Some("help")
    );
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    assert!(app.help);
}

#[test]
fn command_line_esc_dismisses_menu_before_closing() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    app.focus_input();
    app.input.enter_normal();

    app.handle_key(KeyEvent::new(KeyCode::Char(':'), KeyModifiers::NONE), &tx);
    type_text(&mut app, &tx, "mod");
    assert!(!app.cmdline_menu_open());
    app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE), &tx);
    assert!(app.cmdline_menu_open());
    let text = app
        .cmdline
        .as_ref()
        .map(|cmdline| cmdline.text.clone())
        .expect("command line");

    // The first Esc closes only the popup and keeps the typed command.
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);
    assert!(!app.cmdline_menu_open());
    assert!(!app.cmdline_menu_armed);
    assert_eq!(
        app.cmdline.as_ref().map(|cmdline| cmdline.text.as_str()),
        Some(text.as_str())
    );

    // A second Esc closes the command line itself.
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);
    assert!(app.cmdline.is_none());
    assert_eq!(app.input.mode(), Mode::Normal);
}

#[test]
fn command_line_is_visible_by_default() {
    let mut app = app_with_panes(&["s1"]);
    app.focus_input();
    app.input.enter_normal();

    let text = render_text(&mut app, 80, 20);
    let lines: Vec<&str> = text.lines().collect();
    assert!(lines.last().unwrap().trim().is_empty(), "{text}");
    assert!(!lines.last().unwrap().contains(':'), "{text}");
    assert!(
        status_bar_row(&text).trim_start().starts_with("N · Build"),
        "{text}"
    );
}

#[test]
fn command_line_renders_below_the_status_bar() {
    let mut app = app_with_panes(&["s1"]);
    app.focus_input();
    app.input.enter_normal();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    app.handle_key(KeyEvent::new(KeyCode::Char(':'), KeyModifiers::NONE), &tx);
    type_text(&mut app, &tx, "model");

    let text = render_text(&mut app, 80, 20);
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.last().unwrap().trim_end(), ":model");
    assert!(
        status_bar_row(&text).trim_start().starts_with("C · Build"),
        "{text}"
    );

    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);
    let text = render_text(&mut app, 80, 20);
    let lines: Vec<&str> = text.lines().collect();
    assert!(lines.last().unwrap().trim().is_empty(), "{text}");
    assert!(
        status_bar_row(&text).trim_start().starts_with("N · Build"),
        "{text}"
    );
    assert!(!lines.last().unwrap().contains(":model"), "{text}");
}

#[test]
fn other_keys_break_the_esc_gesture() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.focus = Focus::Input;
    app.input.enter_normal();

    let esc = || KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
    app.handle_input_key(esc(), &tx);
    app.handle_input_key(esc(), &tx);
    assert_eq!(app.esc_count, 2);

    app.handle_input_key(KeyEvent::new(KeyCode::F(12), KeyModifiers::NONE), &tx);
    assert_eq!(app.esc_count, 0, "a regular key restarts the streak");

    app.handle_input_key(esc(), &tx);
    assert_eq!(app.esc_count, 1);
    assert!(matches!(app.focus, Focus::Input));
}

#[test]
fn leader_hint_disappears_on_the_next_key() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    app.focus = Focus::Transcript;
    app.status = "previous status".into();

    app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
    assert!(app.pending_leader);
    assert!(app.status.starts_with("leader:"));

    // An unknown leader key still dismisses the hint and restores the
    // status that was visible before `<Space>`.
    app.handle_key(KeyEvent::new(KeyCode::Char('z'), KeyModifiers::NONE), &tx);
    assert!(!app.pending_leader);
    assert_eq!(app.status, "previous status");
    let text = render_text(&mut app, 80, 20);
    assert!(!text.contains("leader:"), "{text}");

    // A working leader action also replaces the hint rather than leaving
    // it on screen.
    app.focus = Focus::Transcript;
    app.status = "previous status".into();
    app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
    app.handle_key(KeyEvent::new(KeyCode::Char('v'), KeyModifiers::NONE), &tx);
    assert_eq!(app.layout, PaneLayout::Horizontal);
    let text = render_text(&mut app, 80, 20);
    assert!(!text.contains("leader:"), "{text}");
}

#[test]
fn config_remaps_global_and_leader_actions() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    for id in ["s1", "s2"] {
        app.views
            .push(SessionView::new(Session::new(id, id, "/tmp"), Vec::new()));
    }
    app.focused = 0;
    app.focus = Focus::Transcript;
    app.keybinds = Keybinds::from_config(&std::collections::BTreeMap::from([
        ("sessions".to_string(), "C-t".to_string()),
        ("new_session".to_string(), "leader N".to_string()),
        ("help".to_string(), "F2".to_string()),
        ("close_pane".to_string(), "C-q".to_string()),
        ("quit".to_string(), "C-x".to_string()),
    ]));

    // The sessions override replaces the leader-o default, and Ctrl-G opens the
    // git window. Ctrl-T wins over reasoning because overrides are matched
    // first.
    app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
    app.handle_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::NONE), &tx);
    assert!(app.picker.is_none());
    app.handle_key(
        KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL),
        &tx,
    );
    assert!(app.git_changes.enabled, "Ctrl-g opens the git window");
    app.toggle_git_changes();
    app.handle_key(
        KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL),
        &tx,
    );
    assert!(matches!(
        app.picker.as_ref().map(|picker| picker.kind),
        Some(PickerKind::Sessions)
    ));
    app.picker = None;
    // Picker queries queued while the overlays opened must not mask the
    // Create command below.
    while rx.try_recv().is_ok() {}

    // Leader actions can be remapped independently of the prefix.
    app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
    app.handle_key(KeyEvent::new(KeyCode::Char('N'), KeyModifiers::SHIFT), &tx);
    assert!(matches!(rx.try_recv(), Ok(Command::Create { .. })));

    // F1 is replaced by F2.
    app.handle_key(KeyEvent::new(KeyCode::F(2), KeyModifiers::NONE), &tx);
    assert!(app.help);
    app.help = false;
    app.handle_key(KeyEvent::new(KeyCode::F(1), KeyModifiers::NONE), &tx);
    assert!(!app.help);

    // q and Z are inert after their actions move elsewhere.
    app.handle_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE), &tx);
    assert_eq!(app.views.len(), 2);
    app.handle_key(KeyEvent::new(KeyCode::Char('Z'), KeyModifiers::SHIFT), &tx);
    assert!(!app.should_quit);
    app.handle_key(
        KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
        &tx,
    );
    assert!(!app.should_quit);

    app.handle_key(
        KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL),
        &tx,
    );
    assert_eq!(app.views.len(), 1);
    app.handle_key(
        KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL),
        &tx,
    );
    assert!(app.should_quit);
}

#[test]
fn config_leader_prefix_replaces_space() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("s1", "one", "/tmp"),
        Vec::new(),
    ));
    app.focused = 0;
    app.focus = Focus::Transcript;
    app.keybinds = Keybinds::from_config(&std::collections::BTreeMap::from([
        ("leader".to_string(), "C-b".to_string()),
        ("new_session".to_string(), "leader n".to_string()),
    ]));

    // Space is no longer a leader; the old chord must stay inert.
    app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
    assert!(!app.pending_leader);
    app.handle_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE), &tx);
    assert!(rx.try_recv().is_err());

    // Ctrl-B is now the leader, even though it is also a default page-up
    // binding; the leader prefix has priority.
    app.handle_key(
        KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL),
        &tx,
    );
    assert!(app.pending_leader);
    app.handle_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE), &tx);
    assert!(matches!(rx.try_recv(), Ok(Command::Create { .. })));
}

#[test]
fn leader_o_opens_the_session_picker() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.focus_input();
    app.handle_input_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);

    app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
    app.handle_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::NONE), &tx);
    assert!(matches!(
        app.picker.as_ref().map(|picker| picker.kind),
        Some(PickerKind::Sessions)
    ));
}

#[test]
fn picker_accepts_ctrl_j_and_ctrl_k() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.sessions = vec![
        Session::new("s1", "one", "/tmp"),
        Session::new("s2", "two", "/tmp"),
        Session::new("s3", "three", "/tmp"),
    ];
    app.open_picker(PickerKind::Sessions, &tx);
    assert_eq!(app.picker.as_ref().unwrap().selected, 0);

    app.handle_picker_key(
        KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL),
        &tx,
    );
    assert_eq!(app.picker.as_ref().unwrap().selected, 1);
    app.handle_picker_key(
        KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL),
        &tx,
    );
    assert_eq!(app.picker.as_ref().unwrap().selected, 0);
}

#[test]
fn command_feedback_stays_out_of_toasts() {
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("s1", "one", "/tmp"),
        Vec::new(),
    ));
    app.focused = 0;
    for status in [
        "patch applied: go/main.go",
        "patch staged: go/main.go",
        "process abcd1234 started: go test",
        "process abcd1234 exited (0)",
        "running shell command…",
        "reading shell output…",
        "approval sent",
        "answer sent",
        "answered: Option A",
        "draft saved",
        "config reloaded",
        "no changes",
    ] {
        app.status = status.into();
        let text = render_text(&mut app, 80, 20);
        assert!(
            !text
                .lines()
                .nth(1)
                .is_some_and(|line| line.contains(status)),
            "{status}: {text}"
        );
        let bar = status_bar_row(&text);
        assert!(!bar.contains(status), "{status}: {bar}");
        assert!(app.status_bar_middle().is_none(), "{status}");
        assert!(app.toasts.is_empty(), "{status}");
    }
}

#[test]
fn config_reload_refreshes_user_commands() {
    isolate_config_dirs();
    let dir = std::env::temp_dir().join(format!(
        "eix-commands-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let commands_dir = dir.join(".eix/cmds");
    std::fs::create_dir_all(&commands_dir).unwrap();
    std::fs::write(commands_dir.join("live.md"), "first\n").unwrap();

    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("s1", "one", dir.clone()),
        Vec::new(),
    ));
    app.focused = 0;
    app.set_compat(eix_core::CompatConfig::default());

    let template = |app: &App, name: &str| {
        app.commands
            .iter()
            .find(|spec| spec.name == name)
            .and_then(|spec| spec.template.clone())
    };
    assert_eq!(template(&app, "live").as_deref(), Some("first"));

    std::fs::write(commands_dir.join("live.md"), "second\n").unwrap();
    std::fs::write(commands_dir.join("new.md"), "new\n").unwrap();
    app.handle_event(
        Event::ConfigReloaded {
            paths: Vec::new(),
            max_parallel_subagents: 4,
        },
        &tx,
    );

    assert_eq!(template(&app, "live").as_deref(), Some("second"));
    assert_eq!(template(&app, "new").as_deref(), Some("new"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn input_keys_pick_options_and_enter_answers() {
    let (mut app, tx, mut rx) = input_app();
    let key = |code, modifiers| KeyEvent::new(code, modifiers);

    app.handle_transcript_key(key(KeyCode::Char('j'), KeyModifiers::NONE), &tx);
    assert_eq!(app.focused_input().expect("pending").cursors[0], 1);
    app.handle_transcript_key(key(KeyCode::Char('p'), KeyModifiers::CONTROL), &tx);
    assert_eq!(app.focused_input().expect("pending").cursors[0], 0);
    app.handle_transcript_key(key(KeyCode::Char('n'), KeyModifiers::CONTROL), &tx);
    assert_eq!(app.focused_input().expect("pending").cursors[0], 1);

    app.handle_transcript_key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
    match rx.try_recv().expect("input command") {
        Command::Input {
            session_id,
            input_id,
            answers,
        } => {
            assert_eq!(session_id, "s1");
            assert_eq!(input_id, "i1");
            assert_eq!(
                answers.get("db").map(Vec::as_slice),
                Some(&["Postgres".to_string()][..])
            );
        }
        _ => panic!("expected an input command"),
    }
}

#[test]
fn number_keys_answer_without_moving_the_cursor() {
    let (mut app, tx, mut rx) = input_app();
    app.handle_transcript_key(KeyEvent::new(KeyCode::Char('3'), KeyModifiers::NONE), &tx);
    match rx.try_recv().expect("input command") {
        Command::Input { answers, .. } => {
            assert_eq!(
                answers.get("db").map(Vec::as_slice),
                Some(&["MySQL".to_string()][..])
            )
        }
        _ => panic!("expected an input command"),
    }
}

#[test]
fn attention_queue_and_keys_are_no_longer_prompt_commands() {
    let names: Vec<String> = builtin_commands()
        .into_iter()
        .map(|spec| spec.name)
        .collect();
    for removed in ["attention", "queue", "keys"] {
        assert!(
            !names.iter().any(|name| name == removed),
            "/{removed} is still registered"
        );
    }

    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    for removed in ["attention", "queue", "keys"] {
        app.error = None;
        assert!(app.handle_prompt_command(&format!("/{removed}"), &tx));
        assert!(
            app.error
                .as_deref()
                .is_some_and(|error| error.contains(&format!("unknown command /{removed}"))),
            "expected /{removed} to be unknown, got {:?}",
            app.error
        );
    }
}

#[test]
fn cancel_is_no_longer_a_prompt_command() {
    assert_eq!(command_alias("cancel"), None);
    let names: Vec<String> = builtin_commands()
        .into_iter()
        .map(|spec| spec.name)
        .collect();
    assert!(names.iter().any(|name| name == "abort"));
    assert!(!names.iter().any(|name| name == "cancel"));

    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    assert!(app.handle_prompt_command("/cancel", &tx));
    assert!(
        app.error
            .as_deref()
            .is_some_and(|error| error.contains("unknown command /cancel")),
        "expected /cancel to be unknown, got {:?}",
        app.error
    );
}

#[test]
fn fzf_command_opens_the_file_picker_and_files_stays_an_alias() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);

    assert!(app.handle_prompt_command("/fzf", &tx));
    assert_eq!(
        app.picker.as_ref().map(|picker| picker.kind),
        Some(PickerKind::Files)
    );
    app.picker = None;

    assert!(app.handle_prompt_command("/files", &tx));
    assert_eq!(
        app.picker.as_ref().map(|picker| picker.kind),
        Some(PickerKind::Files)
    );
}

#[test]
fn help_documents_every_builtin_command() {
    let documented: Vec<&str> = HELP_SECTIONS
        .iter()
        .filter(|section| section.scope == "commands")
        .flat_map(|section| section.entries.iter())
        .map(|entry| entry.key)
        .collect();
    for spec in builtin_commands() {
        let bare = format!("/{}", spec.name);
        assert!(
            documented
                .iter()
                .any(|key| *key == bare || key.starts_with(&format!("{bare} "))),
            "{bare} is missing from /help"
        );
    }
}

#[test]
fn help_opens_filtered_references_and_scoped_keys_help() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);

    assert!(app.handle_prompt_command("/help approval", &tx));
    assert!(app.help);
    assert_eq!(app.help_scope, None);
    assert_eq!(app.help_query, "approval");
    assert!(help_entry_count_in(&app.help_query, app.help_scope) > 0);

    app.help = false;
    app.open_keys_help("space");
    assert!(app.help);
    assert_eq!(app.help_scope, Some("keys"));
    assert_eq!(app.help_query, "space");
    let rows = help_rows_in(&app.help_query, app.help_scope);
    assert!(!rows.is_empty());
    let key_titles: Vec<&str> = HELP_SECTIONS
        .iter()
        .filter(|section| section.scope == "keys")
        .map(|section| section.title)
        .collect();
    assert!(rows.iter().all(|row| !matches!(
        row,
        HelpRow::Section(title) if !key_titles.contains(title)
    )));

    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);
    assert!(!app.help);
    assert_eq!(app.help_scope, None);
}

#[test]
fn model_command_opens_the_picker_and_preselects_the_current_model() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    let mut pane = session_pane("s1", "one");
    pane.session.model = Some("router/gpt-5".into());
    app.views.push(pane);
    app.focused = 0;

    assert!(app.handle_prompt_command("/model", &tx));
    assert!(matches!(
        app.picker.as_ref().map(|picker| picker.kind),
        Some(PickerKind::Models)
    ));
    assert!(app.picker.as_ref().unwrap().loading);

    app.handle_event(
        Event::Models {
            models: vec![
                eix_core::ModelInfo {
                    id: "openai/gpt-4o".into(),
                    api_model: Some("gpt-4o".into()),
                    name: "gpt-4o".into(),
                    provider: "openai".into(),
                    default: false,
                    variants: Vec::new(),
                    input_cost: None,
                    output_cost: None,
                    context_tokens: None,
                },
                eix_core::ModelInfo {
                    id: "router/gpt-5".into(),
                    api_model: Some("gpt-5".into()),
                    name: "GPT-5".into(),
                    provider: "Router".into(),
                    default: false,
                    variants: Vec::new(),
                    input_cost: None,
                    output_cost: None,
                    context_tokens: None,
                },
            ],
            warnings: vec!["local: HTTP 401".into()],
            default_model: "gpt-4o".into(),
            stale: false,
        },
        &tx,
    );
    let picker = app.picker.as_ref().expect("model picker");
    assert!(!picker.loading);
    assert_eq!(picker.items[picker.selected].value, "router/gpt-5");
    assert_eq!(picker.items[0].label, "@default");
    assert_eq!(picker.items[0].detail.as_deref(), Some("daemon default"));
    assert_eq!(picker.items[1].label, "gpt-4o");
    assert_eq!(picker.items[1].value, "openai/gpt-4o");
    assert_eq!(picker.items[1].detail.as_deref(), Some("openai"));
    assert_eq!(picker.items[2].label, "gpt-5");
    assert_eq!(picker.items[2].value, "router/gpt-5");
    assert_eq!(picker.items[2].detail.as_deref(), Some("Router"));
    assert!(app.status.contains("local: HTTP 401"));
}

#[test]
fn model_plan_command_opens_its_picker_and_sets_the_plan_pin() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    let mut pane = session_pane("s1", "one");
    pane.session.model = Some("openai/gpt-4o".into());
    pane.session.plan_model = Some("router/gpt-5".into());
    app.views.push(pane);
    app.focused = 0;

    assert!(app.handle_prompt_command("/model-plan", &tx));
    assert!(matches!(
        app.picker.as_ref().map(|picker| picker.kind),
        Some(PickerKind::PlanModels)
    ));
    assert!(app.picker.as_ref().unwrap().loading);

    app.handle_event(
        Event::Models {
            models: vec![
                eix_core::ModelInfo {
                    id: "openai/gpt-4o".into(),
                    api_model: Some("gpt-4o".into()),
                    name: "gpt-4o".into(),
                    provider: "openai".into(),
                    default: false,
                    variants: Vec::new(),
                    input_cost: None,
                    output_cost: None,
                    context_tokens: None,
                },
                eix_core::ModelInfo {
                    id: "router/gpt-5".into(),
                    api_model: Some("gpt-5".into()),
                    name: "GPT-5".into(),
                    provider: "Router".into(),
                    default: false,
                    variants: Vec::new(),
                    input_cost: None,
                    output_cost: None,
                    context_tokens: None,
                },
            ],
            warnings: Vec::new(),
            default_model: "gpt-4o".into(),
            stale: false,
        },
        &tx,
    );
    let picker = app.picker.as_ref().expect("plan model picker");
    assert!(!picker.loading);
    // Selection follows `plan_model`, not the normal `model` pin.
    assert_eq!(picker.items[picker.selected].value, "router/gpt-5");

    app.picker.as_mut().unwrap().selected = 1;
    app.picker_enter(PickerKind::PlanModels, &tx);
    assert!(app.picker.is_none());
    let mut plan_commands = Vec::new();
    while let Ok(command) = rx.try_recv() {
        if let Command::SetPlanModel { session_id, model } = command {
            plan_commands.push((session_id, model));
        }
    }
    assert_eq!(
        plan_commands,
        vec![("s1".to_string(), Some("openai/gpt-4o".to_string()))]
    );

    // `default` clears the pin so Plan mode falls back to the role or `/model`.
    assert!(app.handle_prompt_command("/model-plan default", &tx));
    let mut plan_commands = Vec::new();
    while let Ok(command) = rx.try_recv() {
        if let Command::SetPlanModel { session_id, model } = command {
            plan_commands.push((session_id, model));
        }
    }
    assert_eq!(plan_commands, vec![("s1".to_string(), None)]);
}

#[test]
fn ctrl_slash_opens_the_model_picker_from_both_focus_modes() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();

    let mut transcript = App::new(None);
    transcript.focus = Focus::Transcript;
    transcript.handle_key(
        KeyEvent::new(KeyCode::Char('/'), KeyModifiers::CONTROL),
        &tx,
    );
    assert!(matches!(
        transcript.picker.as_ref().map(|picker| picker.kind),
        Some(PickerKind::Models)
    ));
    assert!(transcript.picker.as_ref().unwrap().loading);

    let mut prompt = App::new(None);
    prompt.focus_input();
    prompt.handle_key(
        KeyEvent::new(KeyCode::Char('_'), KeyModifiers::CONTROL),
        &tx,
    );
    assert!(matches!(
        prompt.picker.as_ref().map(|picker| picker.kind),
        Some(PickerKind::Models)
    ));
    assert!(prompt.picker.as_ref().unwrap().loading);

    let mut legacy = App::new(None);
    legacy.focus = Focus::Transcript;
    legacy.handle_key(
        KeyEvent::new(KeyCode::Char('7'), KeyModifiers::CONTROL),
        &tx,
    );
    assert!(matches!(
        legacy.picker.as_ref().map(|picker| picker.kind),
        Some(PickerKind::Models)
    ));
}

#[test]
fn slash_quit_alias_still_quits_after_saving() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(session_pane("s1", "one"));
    app.focused = 0;
    app.focus = Focus::Input;
    app.input.set_text("/quit");
    app.handle_input_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);

    assert!(app.should_quit, "the last pane quits the app");
    assert_eq!(app.views.len(), 1);
    match rx.try_recv().expect("draft save") {
        Command::DraftSet { session_id, text } => {
            assert_eq!(session_id, "s1");
            assert!(text.is_empty());
        }
        _ => panic!("expected a draft save"),
    }
}

#[test]
fn command_menu_filters_completes_and_runs() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.focus_input();
    app.input.set_text("/cl");
    assert!(app.command_menu_open());
    let names: Vec<&str> = app
        .command_matches()
        .iter()
        .map(|spec| spec.name.as_str())
        .collect();
    assert!(names.contains(&"clear"), "{names:?}");
    assert!(names.iter().all(|name| name.starts_with("cl")), "{names:?}");
    app.complete_command();
    assert_eq!(app.input.text(), "/clear");

    app.input.set_text("/hel");
    app.handle_input_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    assert!(app.help, "Enter runs the highlighted command");
}

#[test]
fn subagents_command_and_picker_adjust_the_runtime_limit() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);

    assert!(app.handle_prompt_command("/subagents 8", &tx));
    assert!(app.error.is_none());
    assert!(app.status.contains('8'));
    match rx.try_recv().expect("set command") {
        Command::SetSubagentConcurrency { value } => assert_eq!(value, 8),
        _ => panic!("expected a subagent concurrency command"),
    }

    app.handle_event(Event::SubagentConcurrency { value: 8 }, &tx);
    assert_eq!(app.subagent_concurrency, 8);
    assert!(app.status.contains("runtime"));

    app.open_picker(PickerKind::Subagents, &tx);
    let selected_value = {
        let picker = app.picker.as_ref().expect("subagent picker");
        assert_eq!(picker.kind, PickerKind::Subagents);
        picker.items[picker.selected].value.clone()
    };
    assert_eq!(selected_value, "8");
    let values = {
        let picker = app.picker.as_ref().expect("subagent picker");
        picker
            .items
            .iter()
            .map(|item| item.value.as_str())
            .collect::<Vec<_>>()
    };
    assert_eq!(values, ["2", "4", "8", "16", "32", "64", "128", "256"]);

    let next = {
        let picker = app.picker.as_ref().expect("subagent picker");
        picker
            .items
            .iter()
            .position(|item| item.value == "16")
            .expect("16 row")
    };
    app.picker.as_mut().expect("picker").selected = next;
    app.picker_enter(PickerKind::Subagents, &tx);
    assert!(app.picker.is_none());
    match rx.try_recv().expect("picker command") {
        Command::SetSubagentConcurrency { value } => assert_eq!(value, 16),
        _ => panic!("expected a subagent concurrency command"),
    }

    for invalid in ["0", "1", "3", "6", "12", "24", "48", "100", "512"] {
        assert!(app.handle_prompt_command(&format!("/subagents {invalid}"), &tx));
        assert!(
            app.error
                .as_deref()
                .is_some_and(|err| err.contains("2, 4, 8, 16, 32, 64, 128, or 256")),
            "{invalid}"
        );
    }
    assert!(
        rx.try_recv().is_err(),
        "invalid values must not reach the daemon"
    );
}

#[test]
fn leader_m_no_longer_opens_the_mode_picker() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    app.focus = Focus::Transcript;
    let mode = app.focused_view().map(|view| view.session.mode);

    app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
    app.handle_key(KeyEvent::new(KeyCode::Char('m'), KeyModifiers::NONE), &tx);

    assert!(app.picker.is_none(), "leader+m should stay free");
    assert_eq!(
        app.focused_view().map(|view| view.session.mode),
        mode,
        "leader+m must not change the mode"
    );
}

#[test]
fn old_permission_command_is_gone() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("s1", "chat", "/tmp"),
        Vec::new(),
    ));

    assert!(app.handle_prompt_command("/permission", &tx));
    assert!(app.picker.is_none());
    assert!(app
        .error
        .as_deref()
        .is_some_and(|error| error.contains("unknown command /permission")));
}

#[test]
fn prompt_grows_to_show_a_long_command() {
    let mut app = App::new(None);
    app.focus = Focus::Input;
    app.input
        .set_text(&format!("echo {} ENDMARK", "x".repeat(300)));

    let rendered = render_text(&mut app, 80, 40);
    assert!(rendered.contains("echo"), "{rendered}");
    assert!(rendered.contains("ENDMARK"), "{rendered}");
}

#[test]
fn open_picker_suppresses_status_warnings() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("s1", "one", "/tmp"),
        Vec::new(),
    ));
    app.focused = 0;
    app.open_picker(PickerKind::Commands, &tx);
    app.status = "mcp: error — connection refused".into();

    assert!(app.status_warning_is_redundant());
    let _text = render_text(&mut app, 80, 20);
    assert!(app.toasts.is_empty());
}

#[test]
fn a_message_mentioning_slash_exit_is_still_sent() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(session_pane("s1", "one"));
    app.focused = 0;
    app.focus = Focus::Input;
    app.input.set_text("please run /exit later");
    app.handle_input_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);

    assert!(!app.should_quit);
    assert_eq!(app.views.len(), 1);
    match rx.try_recv().expect("submit") {
        Command::Submit { text, .. } => assert_eq!(text, "please run /exit later"),
        _ => panic!("expected a submit"),
    }
}

#[test]
fn builtin_review_commands_expand_into_prompts() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);

    for (command, needle) in [
        ("/code-review the parser", "Review the current changes"),
        ("/security-review", "security review"),
        ("/simplify", "Simplify the code"),
        ("/verify", "Verify the current change"),
    ] {
        assert!(app.handle_prompt_command(command, &tx), "{command}");
        let Some(Command::Submit { text, .. }) =
            find_command(&mut rx, |command| matches!(command, Command::Submit { .. }))
        else {
            panic!("{command} did not submit a prompt");
        };
        assert!(text.contains(needle), "{command}: {text}");
        assert!(
            !text.contains("$ARGUMENTS"),
            "{command} left the placeholder: {text}"
        );
        // Pretend the daemon finished the previous turn; otherwise the next
        // command is queued instead of submitted.
        app.submitting = false;
        app.submitting_session = None;
    }

    // The focus argument is appended to the template.
    assert!(app.handle_prompt_command("/code-review the parser", &tx));
    let Some(Command::Submit { text, .. }) =
        find_command(&mut rx, |command| matches!(command, Command::Submit { .. }))
    else {
        panic!("code-review did not submit a prompt");
    };
    assert!(text.contains("the parser"), "{text}");
}

#[test]
fn interrupt_opens_a_picker_with_the_current_choice_selected() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = command_app_with_turns();

    assert!(app.handle_command_text("/interrupt", &tx, true));
    let picker = app.picker.as_ref().expect("interrupt picker");
    assert_eq!(picker.kind, PickerKind::Interrupt);
    assert_eq!(
        picker
            .items
            .iter()
            .map(|item| item.value.as_str())
            .collect::<Vec<_>>(),
        vec!["always", "focused", "never"]
    );
    assert_eq!(picker.selected, 1, "focused is the default");

    app.picker.as_mut().unwrap().selected = 2;
    app.picker_enter(PickerKind::Interrupt, &tx);
    assert!(app.picker.is_none());
    // The policy lives on the session, so other clients read the same value.
    assert_eq!(app.views[0].session.interrupt, InterruptPolicy::Never);
    assert!(
        drain_commands(&mut rx).iter().any(|command| matches!(
            command,
            Command::SetInterrupt { session_id, policy }
                if session_id == "s1" && *policy == InterruptPolicy::Never
        )),
        "the choice is sent to the daemon, not only kept locally"
    );

    // The text form sets the same preference, and a typo is a usage error
    // rather than a silent fallback to some other policy.
    assert!(app.handle_command_text("/interrupt focused", &tx, true));
    assert_eq!(app.views[0].session.interrupt, InterruptPolicy::Focused);
    // The Vim command line form reaches the same command.
    assert!(app.handle_command_text(":interrupt always", &tx, true));
    assert_eq!(app.views[0].session.interrupt, InterruptPolicy::Always);
    assert!(app.handle_command_text("/interrupt focused", &tx, true));
    assert_eq!(app.views[0].session.interrupt, InterruptPolicy::Focused);
    assert!(app.handle_command_text("/interrupt sometimes", &tx, true));
    assert!(app.error.is_some(), "an unknown policy is rejected");
    assert_eq!(
        app.views[0].session.interrupt,
        InterruptPolicy::Focused,
        "unchanged"
    );
}

#[test]
fn never_lets_a_card_wait_without_taking_the_keyboard() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = command_app_with_turns();
    app.views.push(SessionView::new(
        Session::new("s2", "other", "/tmp"),
        Vec::new(),
    ));
    // Focus the other pane, so `s1` is a background pane. The status bar's
    // attention counter deliberately skips the focused pane, and this policy is
    // about cards the user is *not* looking at.
    app.focused = 1;
    app.views[0].session.interrupt = InterruptPolicy::Never;
    app.focus = Focus::Input;
    app.views[0].follow = false;

    app.handle_event(approval_notification("s1", "a1"), &tx);

    assert!(app.approvals.contains_key("s1"), "the card still exists");
    assert_eq!(app.focus, Focus::Input, "the prompt keeps the keyboard");
    assert!(!app.views[0].follow, "the pane does not scroll to the card");
    assert_eq!(
        app.attention_count(),
        1,
        "the background card is counted, so it is not silently lost"
    );

    // A question blocks its turn the same way, so it follows the same policy.
    app.handle_event(
        Event::Notification(eix_core::Notification::new(
            "input.required",
            serde_json::json!({
                "session_id": "s1",
                "input_id": "i1",
                "call_id": "c1",
                "questions": [],
            }),
        )),
        &tx,
    );
    assert!(app.inputs.contains_key("s1"));
    assert_eq!(app.focus, Focus::Input);
}

#[test]
fn fork_opens_a_picker_of_user_messages() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = command_app_with_turns();
    assert!(app.handle_command_text("/fork", &tx, true));

    let picker = app.picker.as_ref().expect("fork picker");
    assert_eq!(picker.kind, PickerKind::Fork);
    assert_eq!(
        picker
            .items
            .iter()
            .map(|item| item.value.as_str())
            .collect::<Vec<_>>(),
        vec!["5", "3", "1", "@all"]
    );
    assert!(!drain_commands(&mut rx)
        .iter()
        .any(|command| matches!(command, Command::Fork { .. })));

    // The newest message is selected first; Enter forks before it.
    app.picker_enter(PickerKind::Fork, &tx);
    let sent = drain_commands(&mut rx);
    assert!(
        sent.iter().any(|command| matches!(
            command,
            Command::Fork {
                session_id,
                at_seq: Some(5),
                name: None,
                branch: false,
            } if session_id == "s1"
        )),
        "unexpected commands: {}",
        sent.len()
    );
    assert!(app.picker.is_none());
    assert!(app.status.contains("e5"));
}

#[test]
fn fork_picker_reaches_older_messages_and_a_full_fork() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = command_app_with_turns();

    assert!(app.handle_command_text("/fork", &tx, true));
    app.picker.as_mut().unwrap().selected = 1;
    app.picker_enter(PickerKind::Fork, &tx);
    assert!(drain_commands(&mut rx).iter().any(|command| matches!(
        command,
        Command::Fork {
            at_seq: Some(3),
            name: None,
            ..
        }
    )));

    assert!(app.handle_command_text("/fork", &tx, true));
    let picker = app.picker.as_mut().unwrap();
    picker.selected = picker.items.len() - 1;
    app.picker_enter(PickerKind::Fork, &tx);
    assert!(drain_commands(&mut rx).iter().any(|command| matches!(
        command,
        Command::Fork {
            at_seq: None,
            name: None,
            ..
        }
    )));
}

#[test]
fn clicking_a_user_message_opens_the_turn_action_picker() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = command_app_with_turns();
    render_text(&mut app, 80, 30);
    app.views[0].ensure_text_lines();

    // An agent reply is not a checkpoint: clicking it must stay inert.
    let answer_line = app.views[0]
        .text_lines
        .iter()
        .position(|text| text.contains("second answer"))
        .expect("rendered answer");
    click_transcript_line(&mut app, answer_line, &tx);
    assert!(app.picker.is_none());

    let request_line = app.views[0]
        .text_lines
        .iter()
        .position(|text| text.contains("second request"))
        .expect("rendered request");
    // The right-alignment padding beside the bubble is not a click target.
    let rect = app.pane_areas[0];
    let padding = |kind| MouseEvent {
        kind,
        column: rect.x + 1,
        row: rect.y + 1 + request_line as u16,
        modifiers: KeyModifiers::NONE,
    };
    app.handle_mouse(padding(MouseEventKind::Down(MouseButton::Left)), &tx);
    app.handle_mouse(padding(MouseEventKind::Up(MouseButton::Left)), &tx);
    assert!(app.picker.is_none());

    click_transcript_line(&mut app, request_line, &tx);

    let picker = app.picker.as_ref().expect("message action picker");
    assert_eq!(picker.kind, PickerKind::MessageActions);
    assert_eq!(
        picker
            .items
            .iter()
            .map(|item| item.value.as_str())
            .collect::<Vec<_>>(),
        vec!["fork", "revert", "rewind"]
    );
    assert_eq!(
        picker
            .items
            .iter()
            .map(|item| item.label.as_str())
            .collect::<Vec<_>>(),
        vec!["fork", "revert", "rewind"]
    );
    assert!(picker.items.iter().all(|item| item.preview.is_none()));
    assert_eq!(app.pending_message_seq, Some(3));

    // `revert` undoes only that turn's files and keeps the conversation.
    app.picker.as_mut().unwrap().selected = 1;
    app.picker_enter(PickerKind::MessageActions, &tx);
    assert!(drain_commands(&mut rx).iter().any(|command| matches!(
        command,
        Command::RevertTurn {
            session_id,
            at_seq: 3,
        } if session_id == "s1"
    )));
    assert!(app.picker.is_none());
    assert_eq!(app.pending_message_seq, None);
}

#[test]
fn right_clicking_a_user_message_opens_the_same_picker() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = command_app_with_turns();
    render_text(&mut app, 80, 30);
    app.views[0].ensure_text_lines();
    let request_line = app.views[0]
        .text_lines
        .iter()
        .position(|text| text.contains("second request"))
        .expect("rendered request");
    let rect = app.pane_areas[0];
    let text = &app.views[0].text_lines[request_line];
    let leading = text.len() - text.trim_start_matches(' ').len();
    let mouse = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Right),
        column: rect.x + 2 + leading as u16,
        row: rect.y + 1 + request_line as u16,
        modifiers: KeyModifiers::NONE,
    };
    app.handle_mouse(mouse, &tx);

    let picker = app.picker.as_ref().expect("message action picker");
    assert_eq!(picker.kind, PickerKind::MessageActions);
    assert_eq!(app.pending_message_seq, Some(3));
    assert!(drain_commands(&mut rx).is_empty());
}

#[test]
fn clicking_a_picker_row_runs_it_directly() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = command_app_with_turns();
    render_text(&mut app, 80, 30);
    app.views[0].ensure_text_lines();
    let request_line = app.views[0]
        .text_lines
        .iter()
        .position(|text| text.contains("second request"))
        .expect("rendered request");
    click_transcript_line(&mut app, request_line, &tx);
    // Lay the dialog out once so the rows have hit boxes.
    render_text(&mut app, 80, 30);
    let (row, index) = *app
        .picker_row_areas
        .iter()
        .find(|(_, index)| *index == 1)
        .expect("revert row");
    assert_eq!(index, 1);
    let mouse = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: row.x + 2,
        row: row.y,
        modifiers: KeyModifiers::NONE,
    };
    app.handle_mouse(mouse, &tx);

    assert!(drain_commands(&mut rx).iter().any(|command| matches!(
        command,
        Command::RevertTurn {
            session_id,
            at_seq: 3,
        } if session_id == "s1"
    )));
    assert!(app.picker.is_none());
}

#[test]
fn fork_picker_needs_a_user_message() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("s1", "empty", "/tmp"),
        Vec::new(),
    ));
    app.focused = 0;

    assert!(app.handle_command_text("/fork", &tx, true));
    assert!(app.picker.is_none());
    assert!(app.status.contains("no user message"));
    assert!(!drain_commands(&mut rx)
        .iter()
        .any(|command| matches!(command, Command::Fork { .. })));
}

#[test]
fn a_bare_url_in_an_agent_reply_reaches_the_desktop_opener() {
    let events = vec![SessionEvent::new(
        "s1",
        1,
        EventKind::AssistantMessage,
        serde_json::json!({
            "text": "Docs live at https://example.com/guide for details.",
            "model": "test"
        }),
    )];
    let mut view = SessionView::new(Session::new("s1", "links", "/tmp"), events);
    view.ensure_history(80, 40, Theme::default());
    view.ensure_text_lines();

    let link = view
        .links
        .first()
        .cloned()
        .expect("bare URL becomes a link");
    assert_eq!(link.url, "https://example.com/guide");
    assert_eq!(view.link_at(link.line, link.start), Some(link.url.as_str()));
    assert_eq!(
        view.link_at(link.line, link.end - 1),
        Some(link.url.as_str())
    );
    // The trailing sentence period is prose, not part of the target.
    assert!(view.link_at(link.line, link.end).is_none());
    assert!(view
        .text_lines
        .get(link.line)
        .is_some_and(|text| text.contains("https://example.com/guide for details.")));
}

#[test]
fn rewind_picker_previews_the_snapshot_it_would_restore() {
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("s1", "rewind", "/tmp/eix-rewind-preview"),
        Vec::new(),
    ));
    app.focused = 0;
    app.picker = Some(Picker {
        kind: PickerKind::Rewind,
        query: String::new(),
        selected: 0,
        provider: None,
        scope: None,
        items: vec![PickerItem::new("7").with_label("12:00  change the parser")],
        items_rev: 1,
        filter: PickerFilterCache::default(),
        scroll: 0,
        loading: true,
        preview: PickerPreview::default(),
        preview_request: None,
        marks: Vec::new(),
    });

    let filtered = app.picker_filtered();
    app.sync_picker_preview(&filtered, 0);
    let (kind, session_id, value) = app.take_picker_preview_request().expect("preview request");
    assert_eq!(kind, eix_core::KIND_REWIND_PREVIEW);
    assert_eq!(session_id.as_deref(), Some("s1"));
    assert_eq!(value, "7");
    // Before the daemon answers the row's own text stands in, not a blank pane.
    assert_eq!(
        app.picker_preview_lines(&filtered, usize::MAX),
        vec!["reading snapshots…".to_string()]
    );

    app.handle_event(
        Event::PickerPreview {
            kind: eix_core::KIND_REWIND_PREVIEW.into(),
            value: "7".into(),
            text: Some("rewind to e7\n\n1 file(s) put back · 1 file(s) removed".into()),
            error: None,
        },
        &tokio::sync::mpsc::unbounded_channel().0,
    );
    let lines = app.picker_preview_lines(&filtered, usize::MAX);
    assert_eq!(lines[0], "rewind to e7");
    assert!(lines[2].contains("1 file(s) removed"), "{lines:?}");
}

#[test]
fn tasks_picker_dispatches_and_cancels_the_selected_task() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    let mut worker = Session::new("w1", "worker", "/tmp/eix-task-board");
    worker.project_id = Some("prj_t".into());
    app.views.push(SessionView::new(worker, Vec::new()));
    app.focused = 0;

    app.open_picker(PickerKind::Tasks, &tx);
    // Opening asks for the board; the daemon's answer is what fills the rows.
    assert!(
        matches!(rx.try_recv(), Ok(Command::ListTasks { project_id }) if project_id == "prj_t")
    );
    app.handle_event(
        Event::Tasks(eix_core::TaskList {
            project_id: "prj_t".into(),
            tasks: vec![eix_core::Task {
                id: "t1".into(),
                project_id: "prj_t".into(),
                title: "write docs".into(),
                body: String::new(),
                state: eix_core::TaskState::Queued,
                session_id: None,
                turn_id: None,
                write_set: Vec::new(),
                read_set: Vec::new(),
                read_only: true,
                conflict_group: None,
                priority: 0,
                attempts: 0,
                excluded_sessions: Vec::new(),
                created_at: 0,
                started_at: None,
                finished_at: None,
            }],
            leases: Vec::new(),
        }),
        &tx,
    );

    // The project page is about sessions and the coordinator, so the board keeps
    // its own dispatch keys.
    app.handle_picker_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE), &tx);
    assert!(
        matches!(
            rx.try_recv(),
            Ok(Command::RouteTask { project_id, task_id })
                if project_id == "prj_t" && task_id == "t1"
        ),
        "r must dispatch the selected task"
    );
    app.handle_picker_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE), &tx);
    assert!(
        matches!(
            rx.try_recv(),
            Ok(Command::CancelTask { project_id, task_id })
                if project_id == "prj_t" && task_id == "t1"
        ),
        "x must cancel the selected task"
    );
}

#[test]
fn project_view_lists_inbox_cards_and_answers_them_in_place() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.projects = vec![eix_core::Project {
        id: "prj_i".into(),
        root: "/tmp/eix-inbox".into(),
        kind: "dir".into(),
        name: "eix-inbox".into(),
        coordinator_id: Some("coord".into()),
        created_at: 0,
        updated_at: 0,
    }];
    let mut worker = Session::new("w1", "worker", "/tmp/eix-inbox");
    worker.project_id = Some("prj_i".into());
    worker.updated_at = eix_core::now_ms();
    app.sessions = vec![worker];
    app.selected = 0;
    // The card the daemon is showing for the worker, so answering in place can
    // resolve it through the same path the session pane uses.
    app.approvals.insert(
        "w1".into(),
        PendingApproval {
            kind: PendingKind::Tool,
            approval_id: "a1".into(),
            call_id: "c1".into(),
            tool: "exec_command".into(),
            summary: "blocked write".into(),
            diff: None,
            path: None,
            hunks: Vec::new(),
            selected: Vec::new(),
            cursor: 0,
            diagnostics: Vec::new(),
        },
    );

    app.open_project_view(&tx);
    let _ = rx.try_recv();
    let _ = rx.try_recv();
    let _ = rx.try_recv();
    app.handle_event(
        Event::ProjectInbox(eix_core::ProjectInboxResult {
            project_id: "prj_i".into(),
            items: vec![
                eix_core::ProjectInboxItem {
                    session_id: "w1".into(),
                    session_name: "worker".into(),
                    kind: "tool".into(),
                    id: "a1".into(),
                    tool: "exec_command".into(),
                    summary: "blocked write".into(),
                    created_ms: 1,
                    queued: false,
                },
                // Behind the visible card: listed, but not answerable in place.
                eix_core::ProjectInboxItem {
                    session_id: "w1".into(),
                    session_name: "worker".into(),
                    kind: "tool".into(),
                    id: "a2".into(),
                    tool: "exec_command".into(),
                    summary: "second blocked write".into(),
                    created_ms: 2,
                    queued: true,
                },
            ],
            queued: 1,
        }),
        &tx,
    );
    assert_eq!(app.project_view.as_ref().unwrap().inbox.items.len(), 2);

    // Tab reaches the inbox from the strip.
    app.handle_project_view_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE), &tx);
    assert_eq!(
        app.project_view.as_ref().unwrap().focus,
        ProjectFocus::Inbox
    );

    // A queued card cannot be answered before the one on screen.
    app.handle_project_view_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE), &tx);
    assert_eq!(app.project_view.as_ref().unwrap().inbox_cursor, 1);
    app.handle_project_view_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE), &tx);
    assert!(
        !matches!(rx.try_recv(), Ok(Command::Approval { .. })),
        "a queued card must not be approved in place"
    );

    // The visible card is approved with the owning session id.
    app.handle_project_view_key(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::NONE), &tx);
    app.handle_project_view_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE), &tx);
    assert!(
        matches!(
            rx.try_recv(),
            Ok(Command::Approval { session_id, approval_id, .. })
                if session_id == "w1" && approval_id == "a1"
        ),
        "y must answer the card through its owning session"
    );
    // ...and then refresh the projection, since the daemon promotes the next.
    assert!(
        matches!(rx.try_recv(), Ok(Command::ListProjectInbox { project_id }) if project_id == "prj_i"),
        "answering refreshes the project inbox"
    );
}

#[test]
fn the_project_slash_command_opens_the_page_instead_of_erroring() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.projects = vec![eix_core::Project {
        id: "prj_c".into(),
        root: "/tmp/eix-cmd".into(),
        kind: "dir".into(),
        name: "eix-cmd".into(),
        coordinator_id: Some("coord".into()),
        created_at: 0,
        updated_at: 0,
    }];
    let mut worker = Session::new("w1", "worker", "/tmp/eix-cmd");
    worker.project_id = Some("prj_c".into());
    worker.updated_at = eix_core::now_ms();
    app.sessions = vec![worker];
    app.selected = 0;

    // `project` is in `builtin_commands`, so typing it must reach the same
    // handler the palette uses. A registered command without a match arm here
    // falls through to the plugin branch and reports "unknown command".
    assert!(app.handle_command_text("/project", &tx, true));
    assert_eq!(
        app.error, None,
        "`/project` must not report an unknown command"
    );
    assert!(
        app.project_view.is_some(),
        "`/project` must open the project page"
    );
    assert_eq!(app.project_view.as_ref().unwrap().project_id, "prj_c");
}

#[test]
fn the_project_strip_is_drawn_inside_the_session_box() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.projects = vec![eix_core::Project {
        id: "prj_box".into(),
        root: "/tmp/eix-box".into(),
        kind: "dir".into(),
        name: "eix-box".into(),
        coordinator_id: Some("coord".into()),
        created_at: 0,
        updated_at: 0,
    }];
    let now = eix_core::now_ms();
    let mut focus = Session::new("w1", "worker", "/tmp/eix-box");
    focus.project_id = Some("prj_box".into());
    focus.updated_at = now;
    app.views.push(SessionView::new(focus, Vec::new()));
    app.focused = 0;
    let mut second = Session::new("w2", "sibling", "/tmp/eix-box");
    second.project_id = Some("prj_box".into());
    second.updated_at = now - 1_000;
    app.sessions = vec![second];
    app.connected = true;

    app.open_project_view(&tx);
    let _ = render_text(&mut app, 100, 30);

    let pane = app.pane_areas[0];
    assert!(
        !app.project_strip_areas.is_empty(),
        "the strip drew nothing"
    );
    for (rect, _) in &app.project_strip_areas {
        // One cell of border on each side is the session box itself; the page
        // must not paint over it or start outside it.
        assert!(
            rect.x > pane.x
                && rect.y > pane.y
                && rect.right() <= pane.right().saturating_sub(1)
                && rect.bottom() <= pane.bottom().saturating_sub(1),
            "strip box {rect:?} is not inside the session box {pane:?}"
        );
    }
}

#[test]
fn the_coordinator_keeps_its_own_log_without_a_pane() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.projects = vec![eix_core::Project {
        id: "prj_log".into(),
        root: "/tmp/eix-log".into(),
        kind: "dir".into(),
        name: "eix-log".into(),
        coordinator_id: Some("coord".into()),
        created_at: 0,
        updated_at: 0,
    }];
    let mut worker = Session::new("w1", "worker", "/tmp/eix-log");
    worker.project_id = Some("prj_log".into());
    worker.updated_at = eix_core::now_ms();
    app.views.push(SessionView::new(worker, Vec::new()));
    app.focused = 0;
    app.connected = true;
    // The coordinator is a normal session but is deliberately *not* open as a
    // pane: that is the ordinary case, and the page must still show its log.
    assert!(!app.views.iter().any(|view| view.session.id == "coord"));

    app.open_project_view(&tx);
    let mut asked = None;
    while let Ok(command) = rx.try_recv() {
        if let Command::ListCoordinatorEvents { session_id } = command {
            asked = Some(session_id);
        }
    }
    assert_eq!(
        asked.as_deref(),
        Some("coord"),
        "opening the page must ask for the coordinator's own log"
    );

    app.handle_event(
        Event::CoordinatorEvents {
            session: Session::new("coord", "eix-log · coordinator", "/tmp/eix-log"),
            events: vec![
                SessionEvent::new(
                    "coord",
                    1,
                    EventKind::UserMessage,
                    serde_json::json!({ "text": "plan the work" }),
                ),
                SessionEvent::new(
                    "coord",
                    2,
                    EventKind::AssistantMessage,
                    serde_json::json!({ "text": "routing two tasks", "model": "mock" }),
                ),
            ],
        },
        &tx,
    );
    let rendered = render_text(&mut app, 100, 30);
    assert!(rendered.contains("plan the work"), "{rendered}");
    assert!(rendered.contains("routing two tasks"), "{rendered}");

    // Live events keep the record current: the coordinator has no pane whose
    // transcript could otherwise carry them.
    app.handle_event(
        Event::Notification(eix_core::Notification::new(
            "session.event",
            serde_json::to_value(SessionEvent::new(
                "coord",
                3,
                EventKind::AssistantMessage,
                serde_json::json!({ "text": "third update", "model": "mock" }),
            ))
            .unwrap(),
        )),
        &tx,
    );
    assert_eq!(
        app.project_view
            .as_ref()
            .unwrap()
            .coordinator
            .as_ref()
            .unwrap()
            .events
            .len(),
        3,
        "a live event for the coordinator is appended to the page"
    );
    let rendered = render_text(&mut app, 100, 30);
    assert!(rendered.contains("third update"), "{rendered}");
}

#[test]
fn a_late_coordinator_answer_keeps_events_that_arrived_first() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.projects = vec![eix_core::Project {
        id: "prj_merge".into(),
        root: "/tmp/eix-merge".into(),
        kind: "dir".into(),
        name: "eix-merge".into(),
        coordinator_id: Some("coord".into()),
        created_at: 0,
        updated_at: 0,
    }];
    let mut worker = Session::new("w1", "worker", "/tmp/eix-merge");
    worker.project_id = Some("prj_merge".into());
    worker.updated_at = eix_core::now_ms();
    app.views.push(SessionView::new(worker, Vec::new()));
    app.focused = 0;
    app.connected = true;
    app.open_project_view(&tx);

    // The live stream delivers seq 2 before the request answers with 1 and 2.
    app.handle_event(
        Event::Notification(eix_core::Notification::new(
            "session.event",
            serde_json::to_value(SessionEvent::new(
                "coord",
                2,
                EventKind::AssistantMessage,
                serde_json::json!({ "text": "second", "model": "mock" }),
            ))
            .unwrap(),
        )),
        &tx,
    );
    app.handle_event(
        Event::CoordinatorEvents {
            session: Session::new("coord", "eix-merge · coordinator", "/tmp/eix-merge"),
            events: vec![
                SessionEvent::new(
                    "coord",
                    1,
                    EventKind::UserMessage,
                    serde_json::json!({ "text": "first" }),
                ),
                SessionEvent::new(
                    "coord",
                    2,
                    EventKind::AssistantMessage,
                    serde_json::json!({ "text": "second", "model": "mock" }),
                ),
            ],
        },
        &tx,
    );

    let events = &app
        .project_view
        .as_ref()
        .unwrap()
        .coordinator
        .as_ref()
        .unwrap()
        .events;
    let seqs: Vec<u64> = events.iter().map(|event| event.seq).collect();
    assert_eq!(
        seqs,
        vec![1, 2],
        "the answer must merge with live events, not replace or duplicate them"
    );
}

#[test]
fn the_coordinator_tool_calls_are_part_of_its_transcript() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.projects = vec![eix_core::Project {
        id: "prj_tools".into(),
        root: "/tmp/eix-tools".into(),
        kind: "dir".into(),
        name: "eix-tools".into(),
        coordinator_id: Some("coord".into()),
        created_at: 0,
        updated_at: 0,
    }];
    let mut worker = Session::new("w1", "worker", "/tmp/eix-tools");
    worker.project_id = Some("prj_tools".into());
    worker.updated_at = eix_core::now_ms();
    app.views.push(SessionView::new(worker, Vec::new()));
    app.focused = 0;
    app.connected = true;
    app.open_project_view(&tx);

    // A coordinator's turn is mostly tool calls with a sentence around them.
    // The page renders through the transcript pipeline, so the call has to be
    // visible: extracting only user and assistant text showed nothing at all.
    app.handle_event(
        Event::CoordinatorEvents {
            session: Session::new("coord", "eix-tools · coordinator", "/tmp/eix-tools"),
            events: vec![
                SessionEvent::new(
                    "coord",
                    1,
                    EventKind::UserMessage,
                    serde_json::json!({ "text": "dispatch the work" }),
                ),
                SessionEvent::new(
                    "coord",
                    2,
                    EventKind::ToolCall,
                    serde_json::json!({
                        "call_id": "c1",
                        "tool": "spawn_task",
                        "arguments": { "title": "write the docs" },
                    }),
                ),
                SessionEvent::new(
                    "coord",
                    3,
                    EventKind::ToolResult,
                    serde_json::json!({
                        "call_id": "c1",
                        "tool": "spawn_task",
                        "ok": true,
                        "output": "task t1 queued",
                    }),
                ),
            ],
        },
        &tx,
    );

    let rendered = render_text(&mut app, 100, 30);
    assert!(rendered.contains("dispatch the work"), "{rendered}");
    assert!(
        rendered.contains("write the docs"),
        "the tool call is part of the coordinator's history: {rendered}"
    );
}
