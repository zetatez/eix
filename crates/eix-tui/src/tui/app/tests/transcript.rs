//! Transcript rendering, folds, math, search and selection.

#![allow(clippy::needless_raw_string_hashes)]

use super::*;
use crate::tui::glyphs;

#[test]
fn a_transcript_that_lands_after_capture_still_reaches_the_prompt() {
    let mut app = App::new(None);
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let key = KeyEvent::new(KeyCode::Char('m'), KeyModifiers::NONE);
    app.keybinds = Keybinds::from_config(&std::collections::BTreeMap::from([(
        "voice".to_string(),
        "leader m".to_string(),
    )]));

    app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
    app.handle_key(key, &tx);
    app.handle_event(
        Event::Voice(super::super::super::voice::VoiceEvent::Speech {
            utterance_id: "u1".into(),
        }),
        &tx,
    );
    // Release and capture shutdown both precede `asr.final`: `asr.finish` is
    // acknowledged immediately and the transcript is computed afterwards.
    app.handle_key(
        KeyEvent::new_with_kind(
            KeyCode::Char('m'),
            KeyModifiers::NONE,
            KeyEventKind::Release,
        ),
        &tx,
    );
    app.handle_event(
        Event::Voice(super::super::super::voice::VoiceEvent::Done),
        &tx,
    );

    app.handle_event(
        Event::Notification(eix_core::Notification::new(
            "asr.final",
            serde_json::json!({
                "utterance_id": "u1",
                "seq": 1,
                "text": "run the tests",
                "interim": false,
            }),
        )),
        &tx,
    );

    assert_eq!(app.input.text(), "run the tests");
    assert!(app.voice_utterances.is_empty(), "the id is released");
}

#[test]
fn timeline_picker_lists_only_user_inputs_and_jumps() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let events = vec![
        SessionEvent::new(
            "s1",
            1,
            EventKind::UserMessage,
            serde_json::json!({"text": "first request"}),
        ),
        SessionEvent::new(
            "s1",
            2,
            EventKind::AssistantMessage,
            serde_json::json!({"text": "first answer", "model": "test"}),
        ),
        SessionEvent::new(
            "s1",
            3,
            EventKind::UserMessage,
            serde_json::json!({"text": "second request"}),
        ),
    ];
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("s1", "timeline", "/tmp"),
        events,
    ));
    app.focused = 0;
    let _ = render_text(&mut app, 80, 20);
    let line = app.views[0]
        .user_lines
        .iter()
        .find(|(seq, _)| *seq == 3)
        .map(|(_, line)| *line)
        .expect("user line");

    app.open_picker(PickerKind::Timeline, &tx);
    let picker = app.picker.as_ref().expect("timeline picker");
    assert_eq!(picker.kind, PickerKind::Timeline);
    let values: Vec<&str> = picker
        .items
        .iter()
        .map(|item| item.value.as_str())
        .collect();
    assert_eq!(values, ["3", "1"]);
    assert_eq!(picker.selected, 0);
    assert!(picker.items[0].label.contains(':'));
    assert!(picker.items[0]
        .preview
        .as_deref()
        .is_some_and(|preview| preview.contains("second request")));

    app.picker_enter(PickerKind::Timeline, &tx);
    assert!(app.picker.is_none());
    assert!(!app.views[0].follow);
    assert_eq!(app.views[0].scroll, line.saturating_sub(2));
    assert!(app.status.contains("jumped to e3"));
}

#[test]
fn timeline_picker_is_isolated_per_session() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("s1", "one", "/tmp"),
        vec![SessionEvent::new(
            "s1",
            1,
            EventKind::UserMessage,
            serde_json::json!({"text": "first session"}),
        )],
    ));
    app.views.push(SessionView::new(
        Session::new("s2", "two", "/tmp"),
        vec![
            SessionEvent::new(
                "s2",
                1,
                EventKind::UserMessage,
                serde_json::json!({"text": "second session A"}),
            ),
            SessionEvent::new(
                "s2",
                2,
                EventKind::UserMessage,
                serde_json::json!({"text": "second session B"}),
            ),
        ],
    ));
    app.focused = 1;

    app.open_picker(PickerKind::Timeline, &tx);
    let picker = app.picker.as_ref().expect("timeline picker");
    let previews: Vec<&str> = picker
        .items
        .iter()
        .filter_map(|item| item.preview.as_deref())
        .collect();
    assert_eq!(previews.len(), 2);
    assert!(previews
        .iter()
        .all(|text| text.starts_with("second session")));
    assert!(previews.iter().all(|text| !text.contains("first session")));
}

#[test]
fn leader_h_opens_the_timeline_picker() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let events = vec![SessionEvent::new(
        "s1",
        1,
        EventKind::UserMessage,
        serde_json::json!({"text": "hello"}),
    )];
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("s1", "timeline", "/tmp"),
        events,
    ));
    app.focused = 0;

    app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
    app.handle_key(KeyEvent::new(KeyCode::Char('h'), KeyModifiers::NONE), &tx);
    let picker = app.picker.as_ref().expect("timeline picker");
    assert_eq!(picker.kind, PickerKind::Timeline);
    assert_eq!(picker.items.len(), 1);
}

#[test]
fn jumping_to_a_session_keeps_the_linked_order() {
    let mut app = app_with_panes(&["a", "b", "c", "d"]);
    app.focused = 0;

    assert!(app.jump_to_session("c"));
    assert_eq!(app.focused, 2);
    assert_eq!(app.focused_session_id().as_deref(), Some("c"));
    assert_eq!(view_order(&app), vec!["a", "b", "c", "d"]);

    app.cycle_pane(1);
    assert_eq!(app.focused_session_id().as_deref(), Some("d"));
    app.cycle_pane(1);
    assert_eq!(app.focused_session_id().as_deref(), Some("a"));
    app.cycle_pane(-1);
    assert_eq!(app.focused_session_id().as_deref(), Some("d"));
    assert_eq!(view_order(&app), vec!["a", "b", "c", "d"]);

    assert!(!app.jump_to_session("missing"));
}

#[test]
fn transcript_renders_tool_cards() {
    let session = Session::new("s1", "tools", "/tmp");
    let events = vec![
        SessionEvent::new(
            "s1",
            1,
            EventKind::ToolCall,
            serde_json::json!({
                "call_id": "c1",
                "tool": "apply_patch",
                "arguments": {
                    "patchText": "*** Begin Patch\n*** Update File: out.txt\n@@\n-hello\n+hello\n*** End Patch\n",
                },
            }),
        ),
        SessionEvent::new(
            "s1",
            2,
            EventKind::ToolResult,
            serde_json::json!({
                "call_id": "c1",
                "tool": "apply_patch",
                "ok": true,
                "denied": false,
                "output": "applied 1 hunk to out.txt",
            }),
        ),
    ];
    let mut view = SessionView::new(session, events);

    // File writes stay open by default so their diff/content is visible.
    // The status still sits directly below the summary, not right-aligned.
    let expanded = render_transcript(&view, 60);
    let lines: Vec<&str> = expanded.lines().collect();
    let summary_line = lines
        .iter()
        .position(|line| line.contains("apply_patch out.txt"))
        .expect("summary line");
    assert!(!lines[summary_line].contains("ok"), "{expanded}");
    assert!(lines[summary_line + 1].contains("● ok"), "{expanded}");
    assert!(lines[summary_line + 1].starts_with("     "), "{expanded}");
    assert!(
        !lines[summary_line + 1].contains(glyphs::copy()),
        "tool cards carry no copy button: {expanded}"
    );
    assert!(expanded.contains("applied 1 hunk to out.txt"));
    // The raw patch text is not dumped next to the result.
    assert!(!expanded.contains("Begin Patch"), "{expanded}");
    assert!(!expanded.contains("output"), "{expanded}");

    // The explicit fold still collapses it.
    view.folds.insert(FoldId::Event(1), false);
    let collapsed = render_transcript(&view, 60);
    assert!(!collapsed.contains("applied 1 hunk to out.txt"));
}

#[test]
fn subagent_card_has_a_fixed_live_window_and_folds() {
    let session = Session::new("parent", "parent", "/tmp");
    let mut view = SessionView::new(session, parent_spawn_events());
    view.upsert_subagent("child-1".into(), "call-1".into(), "parent/scout-1".into());
    view.push_subagent_event(
        "child-1",
        SessionEvent::new(
            "child-1",
            1,
            EventKind::UserMessage,
            serde_json::json!({"text": "inspect the parser"}),
        ),
    );
    view.push_subagent_event(
        "child-1",
        SessionEvent::new(
            "child-1",
            2,
            EventKind::ToolCall,
            serde_json::json!({
                "call_id": "c2",
                "tool": "exec_command",
                "arguments": {"cmd": "cat src/parser.rs"},
            }),
        ),
    );
    view.push_subagent_event(
        "child-1",
        SessionEvent::new(
            "child-1",
            3,
            EventKind::ToolResult,
            serde_json::json!({
                "call_id": "c2",
                "tool": "exec_command",
                "ok": true,
                "denied": false,
                "output": "fn parse() {}",
            }),
        ),
    );

    let rendered = render_transcript(&view, 60);
    assert!(
        rendered.contains("↳ parent/scout-1 · running"),
        "{rendered}"
    );
    assert!(rendered.contains("▶ inspect the parser"), "{rendered}");
    assert!(rendered.contains("▤ $ cat src/parser.rs"), "{rendered}");
    assert!(
        rendered.contains("✓ exec_command: fn parse() {}"),
        "{rendered}"
    );
    // Five fixed rows between the window borders.
    assert_eq!(rendered.matches("│ ").count(), 5, "{rendered}");
    assert!(
        rendered.contains('┌') && rendered.contains('└'),
        "{rendered}"
    );

    view.folds.insert(FoldId::Event(1), false);
    let folded = render_transcript(&view, 60);
    assert!(folded.contains("↳ parent/scout-1 · running"), "{folded}");
    assert!(!folded.contains("read src/parser.rs"), "{folded}");
    assert!(!folded.contains('┌'), "{folded}");
}

#[test]
fn transcript_renders_chat_turns_and_thinking() {
    let session = Session::new("s1", "chat", "/tmp");
    let events = vec![
        SessionEvent::new(
            "s1",
            1,
            EventKind::UserMessage,
            serde_json::json!({"text": "hi there"}),
        ),
        SessionEvent::new(
            "s1",
            2,
            EventKind::AssistantMessage,
            serde_json::json!({
                "text": "hello",
                "model": "m",
                "reasoning": "pondering",
                "cancelled": false,
            }),
        ),
    ];
    let view = SessionView::new(session, events);
    let rendered = render_transcript(&view, 40);
    // No role prefixes; user turns sit right and agent turns sit left.
    assert!(!rendered.contains("you>"));
    assert!(!rendered.contains("eix>"));
    let lines: Vec<&str> = rendered.lines().collect();
    let user = lines.iter().find(|line| line.contains("hi there")).unwrap();
    assert!(
        user.starts_with(' ') && user.contains("│ hi there │"),
        "user turn should be a right-aligned bubble: {user:?}"
    );
    assert!(lines.iter().any(
        |line| line.contains(crate::tui::transcript::thinking_icon()) && line.contains("Thinking")
    ));
    // Stored thinking is collapsed by default.
    assert!(!rendered.contains("pondering"));
    let mut view = view;
    view.folds.insert(FoldId::Event(2), true);
    assert!(render_transcript(&view, 40).contains("pondering"));
}

#[test]
fn user_messages_render_in_a_bubble() {
    let session = Session::new("s1", "chat", "/tmp");
    let events = vec![SessionEvent::new(
        "s1",
        1,
        EventKind::UserMessage,
        serde_json::json!({"text": "hi there"}),
    )];
    let view = SessionView::new(session, events);
    let rendered = render_transcript(&view, 40);
    let lines: Vec<&str> = rendered.lines().collect();
    assert_eq!(lines.len(), 3, "{rendered}");
    assert!(rendered.contains("┌"), "{rendered}");
    assert!(rendered.contains("│ hi there │"), "{rendered}");
    assert!(rendered.contains("└"), "{rendered}");
    assert!(
        lines.iter().all(|line| glyphs::width(line) == 38),
        "{rendered:?}"
    );
    assert!(!rendered.contains("you>"), "{rendered}");
    assert!(!rendered.contains("eix>"), "{rendered}");
}

#[test]
fn transcript_marks_context_events() {
    let session = Session::new("s1", "ctx", "/tmp");
    let events = vec![
        SessionEvent::new(
            "s1",
            1,
            EventKind::UserMessage,
            serde_json::json!({ "text": "old question" }),
        ),
        SessionEvent::new(
            "s1",
            2,
            EventKind::ContextCompacted,
            serde_json::json!({
                "from_seq": 1,
                "to_seq": 1,
                "messages": 1,
                "tokens": 10,
                // Stored summaries carry the instruction addressed to the next
                // model; the transcript must show only the summary itself.
                "summary": format!(
                    "{}\n\n## Objective\n- ship the checkpoint",
                    eix_core::event::COMPACTION_PREFIX
                ),
            }),
        ),
        SessionEvent::new("s1", 3, EventKind::ContextCleared, serde_json::json!({})),
    ];
    let view = SessionView::new(session, events);
    let rendered = render_transcript(&view, 60);
    assert!(rendered.contains("context compacted"));
    assert!(
        !rendered.contains("message(s)"),
        "the note no longer counts messages: {rendered}"
    );
    assert!(rendered.contains("Objective"));
    assert!(rendered.contains("ship the checkpoint"));
    assert!(
        !rendered.contains("Another model started"),
        "the instruction prefix is not part of the summary: {rendered}"
    );
    assert!(rendered.contains("context cleared"));
    // A legacy context-cleared event stays visible in the transcript.
    assert!(rendered.contains("old question"));
}

#[test]
fn a_compaction_summary_streams_into_the_transcript() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("s1", "ctx", "/tmp"),
        Vec::new(),
    ));
    app.focused = 0;

    // The daemon streams the summary while the summary model writes it, so
    // `/compact` is visible as it happens instead of after several seconds.
    for delta in ["1. Goal: ship the ", "compaction view\n"] {
        app.handle_event(
            Event::Notification(eix_core::Notification::new(
                "context.compacting",
                serde_json::json!({ "session_id": "s1", "delta": delta }),
            )),
            &tx,
        );
    }
    let rendered = render_text(&mut app, 60, 16);
    assert!(rendered.contains("context compacted"), "{rendered}");
    assert!(
        rendered.contains("Goal: ship the compaction view"),
        "{rendered}"
    );
    assert!(
        !app.views[0]
            .tail
            .lines
            .iter()
            .any(|line| line_text(line).contains("...")),
        "a compaction in flight must not show the waiting dots"
    );

    // The stored event takes over from the streamed text.
    app.handle_event(
        Event::Notification(eix_core::Notification::new(
            "session.event",
            serde_json::to_value(SessionEvent::new(
                "s1",
                1,
                EventKind::ContextCompacted,
                serde_json::json!({
                    "from_seq": 1,
                    "to_seq": 1,
                    "messages": 3,
                    "tokens": 30,
                    "summary": "1. Goal: ship the compaction view",
                }),
            ))
            .unwrap(),
        )),
        &tx,
    );
    assert!(app.views[0].compaction.is_none());
    let rendered = render_text(&mut app, 60, 16);
    assert_eq!(
        rendered.matches("context compacted").count(),
        1,
        "the streamed copy is replaced, not appended: {rendered}"
    );
}

#[test]
fn transcript_hides_mode_changes() {
    let session = Session::new("s1", "modes", "/tmp");
    let events = vec![
        SessionEvent::new(
            "s1",
            1,
            EventKind::UserMessage,
            serde_json::json!({ "text": "start in plan" }),
        ),
        SessionEvent::new(
            "s1",
            2,
            EventKind::Mode,
            serde_json::json!({
                "from": "plan",
                "to": "build",
                "temporary": false,
            }),
        ),
        SessionEvent::new(
            "s1",
            3,
            EventKind::AssistantMessage,
            serde_json::json!({
                "text": "now building",
                "model": "m",
                "cancelled": false,
            }),
        ),
    ];
    let view = SessionView::new(session, events);
    let rendered = render_transcript(&view, 60);
    assert!(rendered.contains("start in plan"), "{rendered}");
    assert!(rendered.contains("now building"), "{rendered}");
    assert!(!rendered.contains("mode plan"), "{rendered}");
    assert!(!rendered.contains('◆'), "{rendered}");
}

#[test]
fn transcript_cache_refreshes_after_new_events() {
    let session = Session::new("s1", "cache", "/tmp");
    let events = vec![SessionEvent::new(
        "s1",
        1,
        EventKind::UserMessage,
        serde_json::json!({ "text": "first turn" }),
    )];
    let mut app = App::new(None);
    app.views.push(SessionView::new(session, events));
    app.focused = 0;
    assert!(render_text(&mut app, 60, 12).contains("first turn"));

    app.views[0].events.push(SessionEvent::new(
        "s1",
        2,
        EventKind::UserMessage,
        serde_json::json!({ "text": "second turn" }),
    ));
    app.views[0].events_rev += 1;
    assert!(render_text(&mut app, 60, 12).contains("second turn"));
}

#[test]
fn transcript_aligns_user_right_and_agent_left() {
    let session = Session::new("s1", "align", "/tmp");
    let events = vec![
        SessionEvent::new(
            "s1",
            1,
            EventKind::UserMessage,
            serde_json::json!({ "text": "question" }),
        ),
        SessionEvent::new(
            "s1",
            2,
            EventKind::AssistantMessage,
            serde_json::json!({ "text": "answer", "model": "test" }),
        ),
    ];
    let mut app = App::new(None);
    app.views.push(SessionView::new(session, events));
    app.focused = 0;
    render_text(&mut app, 40, 12);

    let lines = &app.views[0].history_cache.as_ref().unwrap().lines;
    let user = lines
        .iter()
        .find(|line| text_line(line).contains("question"))
        .expect("user line");
    let agent = lines
        .iter()
        .find(|line| text_line(line).contains("answer"))
        .expect("agent line");
    let indent = |line: &Line<'static>| {
        let text = text_line(line);
        text.len().saturating_sub(text.trim_start().len())
    };
    assert!(
        indent(user) > indent(agent),
        "user line should sit right of the agent line: {:?} vs {:?}",
        text_line(user),
        text_line(agent)
    );

    let rendered = render_text(&mut app, 40, 20);
    let user_x = rendered
        .lines()
        .find(|line| line.contains("question"))
        .and_then(|line| line.find("question"))
        .expect("rendered user line");
    let agent_x = rendered
        .lines()
        .find(|line| line.contains("answer"))
        .and_then(|line| line.find("answer"))
        .expect("rendered agent line");
    assert!(
        user_x > agent_x,
        "user text should render right of agent text: {rendered}"
    );
}

#[test]
fn transcript_streams_live_thinking_in_a_fixed_window() {
    let session = Session::new("s1", "chat", "/tmp");
    let mut view = SessionView::new(session, Vec::new());
    view.stream = Some(StreamState {
        turn_id: "t1".into(),
        text: String::new(),
        reasoning: "first thought\nsecond thought".into(),
    });
    let short = render_transcript(&view, 40);
    assert!(short.contains("Thinking…"), "{short}");
    assert!(short.contains("first thought"), "{short}");
    assert!(short.contains("second thought"), "{short}");
    assert!(!short.contains('┌') && !short.contains('└'), "{short}");
    // Twelve fixed timeline rows, each with a rule or node prefix.
    let timeline_rows = short
        .lines()
        .filter(|line| {
            line.chars()
                .nth(4)
                .is_some_and(|cell| matches!(cell, '│' | '◦' | '·' | '▸' | '⋮'))
        })
        .count();
    assert_eq!(timeline_rows, 12, "{short}");
    assert!(short.contains("    ◦ "), "{short}");

    // A long chain of thought keeps the same height and only shows its tail.
    view.stream.as_mut().unwrap().reasoning = (1..=40)
        .map(|line| format!("thought {line}"))
        .collect::<Vec<_>>()
        .join("\n");
    let long = render_transcript(&view, 40);
    assert_eq!(short.lines().count(), long.lines().count(), "{long}");
    assert!(long.contains("    ⋮ "), "{long}");
    assert!(long.contains("thought 40"), "{long}");
    assert!(!long.contains("thought 1\n"), "{long}");
}

#[test]
fn thinking_timeline_nodes_follow_content() {
    let session = Session::new("s1", "chat", "/tmp");
    let mut view = SessionView::new(session, Vec::new());
    view.stream = Some(StreamState {
        turn_id: "t1".into(),
        text: String::new(),
        reasoning: "first thought\n\n## Plan\nmore detail\n\nnext paragraph".into(),
    });
    let rendered = render_transcript(&view, 40);
    assert!(rendered.contains("    ◦ "), "{rendered}");
    assert!(rendered.contains("    ▸ "), "{rendered}");
    assert!(rendered.contains("    · "), "{rendered}");
}

#[test]
fn clicking_a_fold_toggles_it() {
    let mut app = App::new(None);
    let session = Session::new("s1", "tools", "/tmp");
    let mut view = SessionView::new(session, Vec::new());
    view.slots = vec![Some(crate::tui::transcript::Fold {
        id: FoldId::Event(1),
        open: false,
    })];
    app.views.push(view);
    app.pane_areas = vec![Rect::new(0, 0, 40, 10)];
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();

    let click = |kind, row| MouseEvent {
        kind,
        column: 3,
        row,
        modifiers: KeyModifiers::NONE,
    };
    let press = MouseEventKind::Down(MouseButton::Left);
    let release = MouseEventKind::Up(MouseButton::Left);
    // The first inner row is the block header. A click toggles on release
    // so the same gesture can also start a drag selection.
    app.handle_mouse(click(press, 1), &tx);
    app.handle_mouse(click(release, 1), &tx);
    assert_eq!(app.views[0].folds.get(&FoldId::Event(1)), Some(&true));
    app.views[0].slots[0] = Some(crate::tui::transcript::Fold {
        id: FoldId::Event(1),
        open: true,
    });
    app.handle_mouse(click(press, 1), &tx);
    app.handle_mouse(click(release, 1), &tx);
    assert_eq!(app.views[0].folds.get(&FoldId::Event(1)), Some(&false));
}

#[test]
fn subagent_transcript_shows_a_parent_link() {
    let mut app = App::new(None);
    let mut child = Session::new("child-1", "parent/scout-1", "/tmp");
    child.origin = eix_core::SessionOrigin::Agent;
    child.parent_id = Some("parent".into());
    app.views.push(SessionView::new(child, Vec::new()));

    let rendered = render_text(&mut app, 80, 20);
    assert!(
        rendered.contains("← parent agent · click to return"),
        "{rendered}"
    );
}

#[test]
fn clicking_the_parent_link_returns_to_the_parent_agent() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    let parent = Session::new("parent", "parent", "/tmp");
    let mut child = Session::new("child-1", "parent/scout-1", "/tmp");
    child.origin = eix_core::SessionOrigin::Agent;
    child.parent_id = Some("parent".into());
    app.sessions = vec![parent.clone(), child.clone()];
    app.views.push(SessionView::new(parent, Vec::new()));
    let mut child_view = SessionView::new(child, Vec::new());
    child_view.text_lines = vec!["  ← parent agent · click to return".into()];
    app.views.push(child_view);
    app.focused = 1;
    app.pane_areas = vec![Rect::new(0, 0, 30, 10), Rect::new(30, 0, 30, 10)];

    let mouse = |kind, column, row| MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    };
    app.handle_mouse(mouse(MouseEventKind::Down(MouseButton::Left), 40, 1), &tx);
    app.handle_mouse(mouse(MouseEventKind::Up(MouseButton::Left), 40, 1), &tx);

    assert_eq!(app.focused, 0);
    assert_eq!(app.views.len(), 1, "the child pane should close");
    assert_eq!(app.views[0].session.id, "parent");
    assert_eq!(app.status, "parent agent focused");
}

#[test]
fn dragging_the_transcript_copies_the_selected_cells() {
    let mut app = App::new(None);
    let mut view = SessionView::new(Session::new("s1", "tools", "/tmp"), Vec::new());
    view.text_lines = vec!["hello world".into(), "second line".into()];
    app.views.push(view);
    app.pane_areas = vec![Rect::new(0, 0, 40, 10)];
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();

    let mouse = |kind, column, row| MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    };
    app.handle_mouse(mouse(MouseEventKind::Down(MouseButton::Left), 1, 1), &tx);
    app.handle_mouse(mouse(MouseEventKind::Drag(MouseButton::Left), 6, 1), &tx);
    app.handle_mouse(mouse(MouseEventKind::Up(MouseButton::Left), 6, 1), &tx);

    assert_eq!(app.take_clipboard().as_deref(), Some("hello"));
    assert_eq!(
        app.toasts.last().map(|toast| toast.text.as_str()),
        Some("Copied 5 chars")
    );
    assert!(app.views[0].selection.is_some());

    let rendered = render_text(&mut app, 40, 12);
    let top_right = rendered.lines().nth(1).unwrap_or_default();
    let column = top_right.find("Copied 5 chars").unwrap_or_default();
    assert!(column > 20, "{rendered}");

    // The copied text also seeds the prompt register, so normal-mode `p`
    // pastes it even without a native clipboard helper.
    assert!(app.input.has_register_text());
    app.focus = Focus::Input;
    app.input.enter_normal();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    app.handle_key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::NONE), &tx);
    assert_eq!(app.input.text(), "hello");
}

#[test]
fn selection_text_spans_lines_and_respects_wide_glyphs() {
    let lines = vec!["hello world".to_string(), "second line".to_string()];
    let selection = TextSelection {
        anchor: (0, 6),
        cursor: (1, 6),
        dragging: false,
        moved: true,
    };
    assert_eq!(
        selection_text(&lines, &HashMap::new(), &selection),
        "world\nsecond"
    );

    let wide = vec!["你a".to_string()];
    let selection = TextSelection {
        anchor: (0, 0),
        cursor: (0, 2),
        dragging: false,
        moved: true,
    };
    assert_eq!(selection_text(&wide, &HashMap::new(), &selection), "你");
    let selection = TextSelection {
        anchor: (0, 0),
        cursor: (0, 3),
        dragging: false,
        moved: true,
    };
    assert_eq!(selection_text(&wide, &HashMap::new(), &selection), "你a");
}

#[test]
fn selection_copies_display_math_as_latex_once() {
    let lines = vec![
        "before".to_string(),
        "  a + b".to_string(),
        "  ─────".to_string(),
        "    c".to_string(),
        "after".to_string(),
    ];
    let mut copy = HashMap::new();
    for line in 1..=3 {
        copy.insert(line, "\\frac{a+b}{c}".to_string());
    }
    let selection = TextSelection {
        anchor: (0, 0),
        cursor: (4, 5),
        dragging: false,
        moved: true,
    };
    assert_eq!(
        selection_text(&lines, &copy, &selection),
        "before\n\\frac{a+b}{c}\nafter"
    );
}

#[test]
fn selection_highlight_is_reverse_video_and_keeps_text() {
    let mut lines = vec![Line::from("hello world")];
    let selection = TextSelection {
        anchor: (0, 6),
        cursor: (0, 11),
        dragging: false,
        moved: true,
    };
    highlight_selection(&mut lines, &selection);
    assert_eq!(text_line(&lines[0]), "hello world");
    let reversed: String = lines[0]
        .spans
        .iter()
        .filter(|span| span.style.add_modifier.contains(Modifier::REVERSED))
        .map(|span| span.content.as_ref())
        .collect();
    assert_eq!(reversed, "world");
}

#[test]
fn diff_review_scrolls_and_closes() {
    let (mut app, tx, _rx) =
        app_with_diff(Some("--- a/out.txt\n+++ b/out.txt\n@@ -1 +1 @@\n-x\n+y\n"));

    app.handle_transcript_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE), &tx);
    assert!(app.diff_view.is_some());

    app.handle_transcript_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE), &tx);
    assert_eq!(app.diff_view.as_ref().map(|view| view.scroll), Some(1));

    app.handle_transcript_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);
    assert!(app.diff_view.is_none());
}

#[test]
fn process_view_keeps_the_selection_across_refreshes() {
    let mut view = ProcessView::new("s1".into());
    view.set_list(ProcessList {
        processes: vec![
            process_info("aaaaaaaa-1", ProcessStatus::Running),
            process_info("bbbbbbbb-2", ProcessStatus::Exited),
        ],
    });
    view.cursor = 1;
    // A newer process appears at the front; the cursor follows the id.
    view.set_list(ProcessList {
        processes: vec![
            process_info("cccccccc-3", ProcessStatus::Running),
            process_info("aaaaaaaa-1", ProcessStatus::Running),
            process_info("bbbbbbbb-2", ProcessStatus::Exited),
        ],
    });
    assert_eq!(
        view.selected().map(|process| process.id.as_str()),
        Some("bbbbbbbb-2")
    );
    // Shrinking the list clamps the cursor.
    view.set_list(ProcessList {
        processes: vec![process_info("aaaaaaaa-1", ProcessStatus::Running)],
    });
    assert_eq!(view.cursor, 0);
}

#[test]
fn normal_search_keys_open_the_command_line() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    for (focus, key, prompt) in [
        (
            Focus::Input,
            KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE),
            '/',
        ),
        (
            Focus::Input,
            KeyEvent::new(KeyCode::Char('?'), KeyModifiers::SHIFT),
            '?',
        ),
        (
            Focus::Transcript,
            KeyEvent::new(KeyCode::Char('#'), KeyModifiers::SHIFT),
            '#',
        ),
    ] {
        let mut app = app_with_panes(&["s1"]);
        app.focus = focus;
        if focus == Focus::Input {
            app.input.enter_normal();
        }
        app.handle_key(key, &tx);
        let cmdline = app.cmdline.as_ref().expect("command line");
        assert_eq!(cmdline.prompt, prompt);
        assert!(cmdline.text.is_empty());
    }
}

#[test]
fn image_picker_searches_and_attaches_at_path() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    assert!(app.handle_command_text("/image", &tx, true));
    let picker = app.picker.as_ref().expect("image picker");
    assert_eq!(picker.kind, PickerKind::Images);
    assert!(picker.loading);

    let mut query_command = None;
    while let Ok(command) = rx.try_recv() {
        if let Command::PickerData { .. } = command {
            query_command = Some(command);
            break;
        }
    }
    match query_command.expect("image query") {
        Command::PickerData {
            session_id,
            kind,
            query,
        } => {
            assert_eq!(session_id, "s1");
            assert_eq!(kind, eix_core::KIND_IMAGES);
            assert!(query.is_none());
        }
        _ => unreachable!("matched PickerData above"),
    }

    app.handle_event(
        Event::PickerData {
            kind: eix_core::KIND_IMAGES.into(),
            items: vec![
                PickerItem::new("shots/one.png"),
                PickerItem::new("shots/two.jpg"),
            ],
            query: None,
        },
        &tx,
    );
    assert_eq!(app.picker.as_ref().unwrap().items.len(), 2);

    // Typing filters locally; Enter attaches the row and inserts `[image 1]`.
    app.picker.as_mut().unwrap().query = "two".into();
    assert_eq!(app.filtered_items().len(), 1);
    app.handle_picker_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    assert!(app.picker.is_none());
    assert_eq!(app.input.text(), "[image 1]");
    assert_eq!(app.pending_images, vec!["shots/two.jpg".to_string()]);
}

#[test]
fn the_image_picker_submits_only_the_images_the_placeholders_name() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    app.focused = 0;
    assert!(app.handle_command_text("/image", &tx, true));
    app.handle_event(
        Event::PickerData {
            kind: eix_core::KIND_IMAGES.into(),
            items: vec![
                PickerItem::new("shots/one.png"),
                PickerItem::new("shots/two.jpg"),
            ],
            query: None,
        },
        &tx,
    );
    // Pick both images: the draft gains `[image 1] [image 2]`.
    app.picker.as_mut().unwrap().marks =
        vec!["shots/one.png".to_string(), "shots/two.jpg".to_string()];
    app.handle_picker_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    assert_eq!(app.input.text(), "[image 1] [image 2]");
    assert_eq!(app.pending_images.len(), 2);

    // Drop `[image 1]` by editing: only the second image rides along.
    app.input.set_text("keep [image 2]");
    app.submit(&tx);
    let Some(Command::Submit { text, images, .. }) =
        find_command(&mut rx, |command| matches!(command, Command::Submit { .. }))
    else {
        panic!("expected a submit");
    };
    assert_eq!(text, "keep [image 2]");
    assert_eq!(images, vec!["shots/two.jpg".to_string()]);
}

#[test]
fn grep_picker_searches_live_and_inserts_at_path_line() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    app.open_grep_picker("needle", &tx);
    let picker = app.picker.as_ref().expect("grep picker");
    assert_eq!(picker.kind, PickerKind::Grep);
    assert_eq!(picker.query, "needle");
    assert!(app.picker_query_due);

    app.flush_picker_query(&tx);
    match rx.try_recv().expect("grep query") {
        Command::PickerData {
            session_id,
            kind,
            query,
        } => {
            assert_eq!(session_id, "s1");
            assert_eq!(kind, eix_core::KIND_GREP);
            assert_eq!(query.as_deref(), Some("needle"));
        }
        _ => panic!("expected a picker command"),
    }

    app.handle_event(
        Event::PickerData {
            kind: eix_core::KIND_GREP.into(),
            items: vec![PickerItem::new("src/main.rs:3")
                .with_label("src/main.rs:3")
                .with_detail("let needle = 1;")],
            query: Some("needle".into()),
        },
        &tx,
    );
    assert_eq!(app.picker.as_ref().unwrap().items.len(), 1);

    // The next keystroke clears the old rows; a response for the old
    // query must not repopulate them.
    app.handle_picker_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE), &tx);
    assert!(app.picker.as_ref().unwrap().items.is_empty());
    app.handle_event(
        Event::PickerData {
            kind: eix_core::KIND_GREP.into(),
            items: vec![PickerItem::new("src/main.rs:3")],
            query: Some("needle".into()),
        },
        &tx,
    );
    assert!(app.picker.as_ref().unwrap().items.is_empty());

    app.flush_picker_query(&tx);
    match rx.try_recv().expect("updated grep query") {
        Command::PickerData { query, .. } => {
            assert_eq!(query.as_deref(), Some("needlex"));
        }
        _ => panic!("expected a picker command"),
    }
    app.handle_event(
        Event::PickerData {
            kind: eix_core::KIND_GREP.into(),
            items: vec![PickerItem::new("src/main.rs:3")],
            query: Some("needlex".into()),
        },
        &tx,
    );
    app.handle_picker_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    assert!(app.picker.is_none());
    assert_eq!(app.input.text(), "@src/main.rs:3");
}

#[test]
fn session_picker_preview_renders_markdown_and_display_math() {
    let mut app = App::new(None);
    app.sessions = vec![Session::new("s1", "one", "/tmp")];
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
        preview: PickerPreview {
            key: Some("s1".into()),
            text: Some("**bold**\n\n$$\\frac{a}{b}$$\n".into()),
            rendered: None,
            rendered_width: 0,
            error: None,
            loading: false,
        },
        preview_request: None,
        marks: Vec::new(),
    });

    let filtered = app.picker_filtered();
    let rich = app
        .picker_preview_rich(&filtered, 20, 60)
        .expect("rich session preview");
    let text = rich
        .lines
        .iter()
        .map(line_text)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!text.contains("**"), "{text}");
    assert!(!text.contains("$$"), "{text}");
    assert!(text.contains("bold"), "{text}");
    assert!(text.contains('─') || text.contains("a/b"), "{text}");
}

#[test]
fn help_search_renders_the_selected_match() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.open_help();
    for ch in "approvals inbox".chars() {
        app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE), &tx);
    }

    let text = render_text(&mut app, 120, 40);
    assert!(text.contains("/approvals"), "{text}");
    assert!(text.contains("pending-approval inbox"), "{text}");
    assert!(text.contains("› /approvals"), "{text}");
}

#[test]
fn colon_from_the_transcript_opens_the_command_line() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    app.focus = Focus::Transcript;
    app.handle_key(KeyEvent::new(KeyCode::Char(':'), KeyModifiers::NONE), &tx);
    assert!(app.cmdline.is_some());
}

#[test]
fn transcript_leader_matches_the_prompt_leader() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("s1", "one", "/tmp"),
        Vec::new(),
    ));
    app.views.push(SessionView::new(
        Session::new("s2", "two", "/tmp"),
        Vec::new(),
    ));
    app.focus = Focus::Transcript;

    app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
    app.handle_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE), &tx);
    assert!(app.picker.is_none());
    match rx.try_recv().expect("create command") {
        Command::Create { worktree, cwd, .. } => {
            assert_eq!(worktree, Some(false));
            assert_eq!(cwd.as_deref().and_then(|path| path.to_str()), Some("/tmp"));
        }
        _ => panic!("expected a create command"),
    }

    app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
    app.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE), &tx);
    assert!(app.picker.is_none(), "leader+a is not the command palette");
    assert_eq!(app.status, "no pending approvals");

    app.handle_key(
        KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL),
        &tx,
    );
    assert!(
        app.git_changes.enabled,
        "Ctrl-g opens the git window, not the old picker"
    );
    app.toggle_git_changes();

    app.picker = None;
    app.handle_key(
        KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL),
        &tx,
    );
    assert!(matches!(
        app.picker.as_ref().map(|picker| picker.kind),
        Some(PickerKind::Commands)
    ));

    app.picker = None;
    app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
    app.handle_key(KeyEvent::new(KeyCode::Char('?'), KeyModifiers::NONE), &tx);
    assert!(!app.help, "leader+? no longer opens help");
    app.handle_key(KeyEvent::new(KeyCode::Char('?'), KeyModifiers::NONE), &tx);
    assert!(app.cmdline.is_some(), "bare ? opens the command line");
    assert!(!app.help, "? no longer opens help");
    app.cmdline = None;
    app.handle_key(KeyEvent::new(KeyCode::F(1), KeyModifiers::NONE), &tx);
    assert!(app.help, "F1 still opens help");
}

#[test]
fn scrolling_near_the_tail_resumes_following() {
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
    let _ = render_text(&mut app, 80, 12);
    let max = app.views[0]
        .line_count
        .saturating_sub(app.pane_areas[0].height.saturating_sub(1) as usize);

    // A wheel-up from the tail pauses exactly one line above it.
    app.views[0].follow = true;
    app.views[0].scroll = 0;
    app.scroll_focused(-1);
    assert_eq!(app.views[0].scroll, max.saturating_sub(1));
    assert!(!app.views[0].follow);

    // One line down is still paused; two lines from the tail re-attaches.
    app.views[0].scroll = max.saturating_sub(4);
    app.views[0].follow = false;
    app.scroll_focused(1);
    assert_eq!(app.views[0].scroll, max.saturating_sub(3));
    assert!(!app.views[0].follow);
    app.scroll_focused(1);
    assert_eq!(app.views[0].scroll, max);
    assert!(app.views[0].follow);
}

#[test]
fn scrolling_up_an_empty_transcript_keeps_following() {
    let mut app = app_with_panes(&["s1"]);
    app.focused = 0;
    app.views[0].follow = true;
    app.scroll_focused(-3);
    assert_eq!(app.views[0].scroll, 0);
    assert!(app.views[0].follow);
}

#[test]
fn question_card_uses_markdown_checkboxes() {
    let (mut app, _, _rx) = input_app();
    let text = render_text(&mut app, 80, 30);
    assert!(text.contains("- [x] SQLite"), "{text}");
    assert!(text.contains("- [ ] Postgres"), "{text}");
    assert!(text.contains("- [ ] MySQL"), "{text}");

    app.move_input_cursor(1);
    let text = render_text(&mut app, 80, 30);
    assert!(text.contains("- [ ] SQLite"), "{text}");
    assert!(text.contains("- [x] Postgres"), "{text}");
}

#[test]
fn approval_card_uses_markdown_checkboxes() {
    let (mut app, _, _rx) = input_app();
    app.inputs.clear();
    app.approvals.insert(
        "s1".to_string(),
        PendingApproval {
            kind: PendingKind::Tool,
            approval_id: "a1".to_string(),
            call_id: "c1".to_string(),
            tool: "exec_command".to_string(),
            summary: "exec_command: ls".to_string(),
            diff: None,
            path: None,
            hunks: Vec::new(),
            selected: Vec::new(),
            cursor: 0,
            diagnostics: Vec::new(),
        },
    );

    let text = render_text(&mut app, 80, 30);
    assert!(text.contains("- [x] Approve"), "{text}");
    assert!(text.contains("- [ ] Always allow"), "{text}");

    app.move_approval_cursor(1);
    let text = render_text(&mut app, 80, 30);
    assert!(text.contains("- [ ] Approve"), "{text}");
    assert!(text.contains("- [x] Always allow"), "{text}");
}

#[test]
fn mcp_and_todos_commands_open_searchable_pickers() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(session_pane("s1", "one"));
    app.focused = 0;

    assert!(app.handle_prompt_command("/mcp", &tx));
    assert!(matches!(
        app.picker.as_ref().map(|picker| picker.kind),
        Some(PickerKind::Mcp)
    ));
    app.handle_event(
        Event::Mcp(vec![
            eix_core::McpServerInfo {
                name: "files".into(),
                enabled: true,
                command: "npx server".into(),
                tools: 2,
                resources: 0,
                prompts: 0,
                error: None,
            },
            eix_core::McpServerInfo {
                name: "notes".into(),
                enabled: false,
                command: "npx notes".into(),
                tools: 0,
                resources: 0,
                prompts: 0,
                error: None,
            },
        ]),
        &tx,
    );
    assert_eq!(app.picker.as_ref().unwrap().items.len(), 2);
    assert!(!app.picker.as_ref().unwrap().loading);

    // Typing filters the rows, and Space toggles the highlighted server.
    for ch in "fil".chars() {
        app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE), &tx);
    }
    assert_eq!(app.picker_filtered().len(), 1);
    // Drop `ListMcp` from opening the picker; only the toggle matters here.
    while rx.try_recv().is_ok() {}
    app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
    // The toggle is debounced: no command leaves before the window elapses.
    assert!(
        rx.try_recv().is_err(),
        "the toggle waits for its debounce window"
    );
    app.flush_mcp_toggles_at(
        Instant::now() + crate::tui::app::overlay::MCP_TOGGLE_DEBOUNCE,
        &tx,
    );
    assert!(matches!(
        rx.try_recv(),
        Ok(Command::SetMcpEnabled {
            name,
            enabled: false,
        }) if name == "files"
    ));

    app.picker = None;
    assert!(app.handle_prompt_command("/todos", &tx));
    assert!(matches!(
        app.picker.as_ref().map(|picker| picker.kind),
        Some(PickerKind::Todos)
    ));
    app.handle_event(
        Event::Todos(vec![eix_core::TodoItem {
            content: "write tests".into(),
            status: "in_progress".into(),
        }]),
        &tx,
    );
    assert_eq!(app.picker.as_ref().unwrap().items.len(), 1);
    assert!(!app.picker.as_ref().unwrap().loading);
}

#[test]
fn mcp_picker_searches_and_space_toggles_the_highlighted_server() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(session_pane("s1", "one"));
    app.focused = 0;

    let server = |name: &str, enabled: bool| eix_core::McpServerInfo {
        name: name.into(),
        enabled,
        command: format!("npx {name}"),
        tools: 2,
        resources: 0,
        prompts: 0,
        error: None,
    };

    assert!(app.handle_prompt_command("/mcp", &tx));
    app.handle_event(
        Event::Mcp(vec![server("files", true), server("search", false)]),
        &tx,
    );
    let labels: Vec<String> = app
        .picker
        .as_ref()
        .unwrap()
        .items
        .iter()
        .map(|item| item.label.clone())
        .collect();
    assert_eq!(labels, vec!["[x] files", "[ ] search"]);

    // Typing filters the rows; the marker keeps the state searchable too.
    app.picker.as_mut().unwrap().query = "sea".into();
    let filtered = app.filtered_items();
    assert_eq!(filtered.len(), 1);
    assert_eq!(
        app.picker.as_ref().unwrap().items[filtered[0]].value,
        "search"
    );
    // Drain `ListMcp` sent when the picker opened; only the toggle matters.
    while rx.try_recv().is_ok() {}

    // Space flips the highlighted server instead of typing a space; the
    // command leaves only after the debounce window.
    app.handle_picker_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
    assert!(
        rx.try_recv().is_err(),
        "the toggle waits for its debounce window"
    );
    assert_eq!(app.status, "mcp: search enabling…");
    app.flush_mcp_toggles_at(
        Instant::now() + crate::tui::app::overlay::MCP_TOGGLE_DEBOUNCE,
        &tx,
    );
    let sent = drain_commands(&mut rx);
    assert!(
        sent.iter().any(|command| matches!(
            command,
            Command::SetMcpEnabled { name, enabled } if name == "search" && *enabled
        )),
        "unexpected commands: {}",
        sent.len()
    );

    // The daemon re-lists after the toggle; keep the query and the row.
    app.handle_event(
        Event::Mcp(vec![server("files", true), server("search", true)]),
        &tx,
    );
    let picker = app.picker.as_ref().unwrap();
    assert_eq!(picker.query, "sea");
    let filtered = app.filtered_items();
    assert_eq!(picker.items[filtered[picker.selected]].value, "search");
    assert_eq!(picker.items[filtered[picker.selected]].label, "[x] search");
}

fn mcp_server(name: &str, enabled: bool) -> eix_core::McpServerInfo {
    eix_core::McpServerInfo {
        name: name.into(),
        enabled,
        command: format!("npx {name}"),
        tools: 2,
        resources: 0,
        prompts: 0,
        error: None,
    }
}

fn open_mcp_picker(
    app: &mut App,
    tx: &UnboundedSender<Command>,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<Command>,
    servers: Vec<eix_core::McpServerInfo>,
) {
    assert!(app.handle_prompt_command("/mcp", tx));
    app.handle_event(Event::Mcp(servers), tx);
    // Drop the `ListMcp` issued when the picker opened.
    while rx.try_recv().is_ok() {}
}

const MCP_WINDOW: Duration = crate::tui::app::overlay::MCP_TOGGLE_DEBOUNCE;

fn mcp_enabled(app: &App, name: &str) -> bool {
    app.mcp_servers
        .iter()
        .find(|server| server.name == name)
        .expect("server row")
        .enabled
}

/// The row flips optimistically on Space and the key returns immediately; the
/// receipt from a slow `mcp.set_enabled` (500 ms injected with a thread and a
/// channel) then confirms the same state the UI already showed.
#[test]
fn mcp_toggle_flips_the_row_before_a_slow_receipt_arrives() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(session_pane("s1", "one"));
    app.focused = 0;
    open_mcp_picker(
        &mut app,
        &tx,
        &mut rx,
        vec![mcp_server("files", true), mcp_server("search", false)],
    );
    app.picker.as_mut().unwrap().query = "sea".into();

    let started = Instant::now();
    app.handle_picker_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
    let key_time = started.elapsed();
    assert!(
        key_time < Duration::from_millis(50),
        "Space must not wait on the daemon: {key_time:?}"
    );
    // Optimistic row and marker flipped before any receipt exists.
    assert!(mcp_enabled(&app, "search"));
    assert_eq!(app.status, "mcp: search enabling…");
    let selected = app.picker.as_ref().unwrap().selected;
    let filtered = app.filtered_items();
    assert_eq!(
        app.picker.as_ref().unwrap().items[filtered[selected]].label,
        "[x] search"
    );
    assert!(
        drain_commands(&mut rx).is_empty(),
        "no command before debounce"
    );
    // The debounce window expires well before the slow receipt lands.
    app.flush_mcp_toggles_at(Instant::now() + MCP_WINDOW, &tx);
    let sent = drain_commands(&mut rx);
    assert_eq!(sent.len(), 1, "one request after the window");
    assert!(matches!(
        &sent[0],
        Command::SetMcpEnabled { name, enabled } if name == "search" && *enabled
    ));

    let (event_tx, event_rx) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(500));
        let _ = event_tx.send(Event::McpToggled {
            name: "search".into(),
            enabled: true,
            error: None,
        });
    });
    let receipt = event_rx.recv().expect("delayed receipt");
    worker.join().expect("receipt thread");
    assert!(
        started.elapsed() >= Duration::from_millis(500),
        "receipt arrived late"
    );
    app.handle_event(receipt, &tx);
    assert!(mcp_enabled(&app, "search"));
    assert_eq!(app.status, "mcp: search enabled");
    assert!(
        drain_commands(&mut rx).is_empty(),
        "a receipt must not send another command"
    );
}

/// A failed receipt rolls the row back to the last confirmed state and names
/// the failure precisely.
#[test]
fn mcp_failed_receipt_rolls_the_row_back() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(session_pane("s1", "one"));
    app.focused = 0;
    open_mcp_picker(
        &mut app,
        &tx,
        &mut rx,
        vec![mcp_server("files", true), mcp_server("search", false)],
    );
    app.picker.as_mut().unwrap().query = "sea".into();

    app.handle_picker_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
    assert!(mcp_enabled(&app, "search"), "optimistic flip");
    assert_eq!(app.status, "mcp: search enabling…");

    app.handle_event(
        Event::McpToggled {
            name: "search".into(),
            enabled: true,
            error: Some("daemon down".into()),
        },
        &tx,
    );
    assert!(!mcp_enabled(&app, "search"), "row rolls back to old value");
    assert_eq!(app.status, "mcp: search toggle failed: daemon down");
    let filtered = app.filtered_items();
    assert_eq!(filtered.len(), 1);
    assert_eq!(
        app.picker.as_ref().unwrap().items[filtered[0]].label,
        "[ ] search"
    );
}

/// Three presses inside the window collapse to one request carrying the last
/// target state.
#[test]
fn mcp_rapid_presses_collapse_to_one_request() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(session_pane("s1", "one"));
    app.focused = 0;
    open_mcp_picker(&mut app, &tx, &mut rx, vec![mcp_server("search", false)]);
    for _ in 0..3 {
        app.handle_picker_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
    }
    assert!(mcp_enabled(&app, "search"));
    assert_eq!(app.status, "mcp: search enabling…");
    app.flush_mcp_toggles_at(Instant::now() + MCP_WINDOW, &tx);
    let sent = drain_commands(&mut rx);
    assert_eq!(sent.len(), 1, "three presses collapse to one request");
    assert!(matches!(
        &sent[0],
        Command::SetMcpEnabled { name, enabled } if name == "search" && *enabled
    ));
}

/// Two servers pressed once each produce one request per server at expiry.
#[test]
fn mcp_two_servers_flush_independently() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(session_pane("s1", "one"));
    app.focused = 0;
    open_mcp_picker(
        &mut app,
        &tx,
        &mut rx,
        vec![mcp_server("files", true), mcp_server("search", false)],
    );
    // Space on files (row 0), move down, Space on search (row 1).
    app.handle_picker_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
    app.handle_picker_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), &tx);
    assert_eq!(app.picker.as_ref().unwrap().selected, 1);
    app.handle_picker_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
    assert!(!mcp_enabled(&app, "files"));
    assert!(mcp_enabled(&app, "search"));
    assert!(drain_commands(&mut rx).is_empty());

    app.flush_mcp_toggles_at(Instant::now() + MCP_WINDOW, &tx);
    let sent = drain_commands(&mut rx);
    assert_eq!(sent.len(), 2, "one request per server");
    assert!(sent.iter().any(|command| matches!(
        command,
        Command::SetMcpEnabled { name, enabled } if name == "files" && !*enabled
    )));
    assert!(sent.iter().any(|command| matches!(
        command,
        Command::SetMcpEnabled { name, enabled } if name == "search" && *enabled
    )));
}

/// A toggle never re-requests `mcp.list`: the daemon's answer already names
/// the new state and the row was flipped locally.
#[test]
fn mcp_toggle_does_not_reissue_the_list() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(session_pane("s1", "one"));
    app.focused = 0;
    open_mcp_picker(
        &mut app,
        &tx,
        &mut rx,
        vec![mcp_server("files", true), mcp_server("search", false)],
    );
    app.picker.as_mut().unwrap().query = "sea".into();
    app.handle_picker_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
    app.flush_mcp_toggles_at(Instant::now() + MCP_WINDOW, &tx);
    app.handle_event(
        Event::McpToggled {
            name: "search".into(),
            enabled: true,
            error: None,
        },
        &tx,
    );
    let sent = drain_commands(&mut rx);
    assert!(
        !sent
            .iter()
            .any(|command| matches!(command, Command::ListMcp)),
        "a toggle must not re-list: {} commands",
        sent.len()
    );
    assert!(sent.iter().any(|command| matches!(
        command,
        Command::SetMcpEnabled { name, enabled } if name == "search" && *enabled
    )));
}

#[test]
fn perm_command_opens_a_searchable_picker() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("s1", "chat", "/tmp"),
        Vec::new(),
    ));

    assert!(app.handle_prompt_command("/perm", &tx));
    let values = {
        let picker = app.picker.as_ref().expect("mode picker");
        assert_eq!(picker.kind, PickerKind::Modes);
        picker
            .items
            .iter()
            .map(|item| item.value.as_str())
            .collect::<Vec<_>>()
    };
    assert_eq!(values, ["chat", "plan", "build", "auto", "full"]);
    let current = app
        .picker
        .as_ref()
        .expect("picker")
        .items
        .iter()
        .find(|item| item.value == "full")
        .expect("full row");
    assert!(current.label.contains("(current)"), "{:?}", current.label);

    app.picker.as_mut().expect("picker").query = "full".into();
    app.picker.as_mut().expect("picker").selected = 0;
    app.picker_enter(PickerKind::Modes, &tx);
    assert!(app.picker.is_none());
    let mut selected = None;
    while let Ok(command) = rx.try_recv() {
        if let Command::SetMode { mode, .. } = command {
            selected = Some(mode);
        }
    }
    assert_eq!(selected, Some(SessionMode::Full));
}

#[test]
fn diff_opens_a_searchable_picker_with_per_file_previews() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    app.open_picker(PickerKind::Diff, &tx);
    let diff = "\
diff --git a/src/main.rs b/src/main.rs
--- a/src/main.rs
+++ b/src/main.rs
@@ -1 +1,2 @@
 fn main() {}
+let added = 1;
diff --git a/README.md b/README.md
--- a/README.md
+++ b/README.md
@@ -1 +1 @@
-old
+new
";
    app.handle_event(
        Event::WorkspaceDiff {
            result: eix_core::WorkspaceDiffResult {
                diff: diff.into(),
                files: 2,
                truncated: false,
                notes: vec!["untracked: new.rs".into()],
            },
            staged: false,
        },
        &tx,
    );
    let picker = app.picker.as_ref().expect("diff picker");
    assert_eq!(picker.kind, PickerKind::Diff);
    assert!(!picker.loading);
    let values: Vec<&str> = picker
        .items
        .iter()
        .map(|item| item.value.as_str())
        .collect();
    // Each file row is followed by that file's hunk rows, because a hunk can be
    // staged on its own; the notes row is appended last.
    let file_rows: Vec<&str> = values
        .iter()
        .copied()
        .filter(|value| !value.starts_with('<'))
        .collect();
    assert_eq!(file_rows, ["src/main.rs", "README.md"]);
    assert_eq!(values.last().copied(), Some("<notes>"));
    assert_eq!(
        values
            .iter()
            .filter(|value| diff_hunk_row(value).is_some())
            .count(),
        2,
        "{values:?}"
    );
    // File rows are found by path: hunk rows sit between them, so a fixed
    // index would point at whichever hunk happens to be there.
    let row = |path: &str| {
        picker
            .items
            .iter()
            .find(|item| item.value == path)
            .unwrap_or_else(|| panic!("no row for {path}"))
    };
    assert_eq!(row("src/main.rs").detail.as_deref(), Some("+1 -0"));
    assert_eq!(row("README.md").detail.as_deref(), Some("+1 -1"));
    assert!(row("src/main.rs")
        .preview
        .as_deref()
        .is_some_and(|preview| preview.contains("+let added = 1;")));
    assert!(row("src/main.rs")
        .preview
        .as_deref()
        .is_some_and(|preview| !preview.contains("README")));
    assert!(row("<notes>")
        .preview
        .as_deref()
        .is_some_and(|preview| preview.contains("untracked: new.rs")));
    assert_eq!(app.status, "diff: 2 file(s) · notes at the end");

    // Typing searches the rows that belong to the file: its own row first, then
    // the hunk rows that would stage parts of it. A hunk row carries the path in
    // its value, so searching for a file never hides its hunks.
    app.picker.as_mut().unwrap().query = "read".into();
    let filtered = app.filtered_items();
    assert_eq!(filtered.len(), 2, "{filtered:?}");
    assert_eq!(
        app.picker.as_ref().unwrap().items[filtered[0]].value,
        "README.md"
    );
    assert_eq!(
        diff_hunk_row(&app.picker.as_ref().unwrap().items[filtered[1]].value),
        Some(("README.md", false))
    );

    // Enter opens the selected file in the scrollable full-screen view.
    app.handle_picker_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    assert!(app.picker.is_none());
    let view = app.text_view.as_ref().expect("file diff overlay");
    assert!(view.title.contains("README.md"));
    assert!(view.lines.iter().any(|line| line == "+new"));
}

#[test]
fn text_overlay_scrolls_and_closes() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    let text = (1..=40)
        .map(|line| format!("+line {line}"))
        .collect::<Vec<_>>()
        .join("\n");
    app.open_text_view("diff · s1", &text);
    let view = app.text_view.as_ref().expect("text overlay");
    assert!(view.title.contains("diff"));
    assert_eq!(view.lines.len(), 40);

    app.handle_key(KeyEvent::new(KeyCode::Char('G'), KeyModifiers::NONE), &tx);
    assert_eq!(app.text_view.as_ref().unwrap().scroll, usize::MAX);
    // Drawing clamps "end" to the last page instead of an out-of-range index.
    let _ = render_text(&mut app, 80, 20);
    let scroll = app.text_view.as_ref().unwrap().scroll;
    assert!(scroll < app.text_view.as_ref().unwrap().lines.len());

    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);
    assert!(app.text_view.is_none());
}

#[test]
fn share_command_creates_and_stops_a_web_link() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = command_app_with_turns();

    assert!(app.handle_command_text("/share", &tx, true));
    let sent = drain_commands(&mut rx);
    assert!(sent.iter().any(|command| matches!(
        command,
        Command::Share { session_id } if session_id == "s1"
    )));
    assert_eq!(app.status, "share: creating link…");

    assert!(app.handle_command_text("/share stop", &tx, true));
    let sent = drain_commands(&mut rx);
    assert!(sent.iter().any(|command| matches!(
        command,
        Command::StopShare { session_id } if session_id == "s1"
    )));
    assert_eq!(app.status, "share: revoking link…");

    assert!(app.handle_command_text("/share list", &tx, true));
    assert_eq!(app.error.as_deref(), Some("usage: /share [stop]"));
}

#[test]
fn transcript_links_are_clickable_only_for_openable_schemes() {
    let events = vec![SessionEvent::new(
        "s1",
        1,
        EventKind::AssistantMessage,
        serde_json::json!({
            "text": "See [docs](https://example.com/x) and [rel](notes.md).",
            "model": "test"
        }),
    )];
    let mut view = SessionView::new(Session::new("s1", "links", "/tmp"), events);
    view.ensure_history(60, 40, Theme::default());
    view.ensure_text_lines();

    let link = view.links.first().cloned().expect("web link");
    assert_eq!(link.url, "https://example.com/x");
    assert!(view.link_at(link.line, link.start).is_some());
    assert!(view
        .link_at(link.line, link.start.saturating_sub(1))
        .is_none());
    // Relative links stay visible but never reach the desktop opener.
    let relative = view
        .links
        .iter()
        .find(|link| link.url == "notes.md")
        .expect("relative link span");
    assert!(view.link_at(relative.line, relative.start).is_none());
}

#[test]
fn clicking_a_code_block_copy_button_copies_the_fence() {
    let events = vec![SessionEvent::new(
        "s1",
        1,
        EventKind::AssistantMessage,
        serde_json::json!({
            "text": "```rust\nfn main() {\n    println!(\"hi\");\n}\n```",
            "model": "test"
        }),
    )];
    let mut view = SessionView::new(Session::new("s1", "code", "/tmp"), events);
    view.ensure_history(60, 40, Theme::default());
    view.ensure_text_lines();

    let copy = view.code_copies.first().cloned().expect("copy button");
    assert_eq!(copy.content, "fn main() {\n    println!(\"hi\");\n}");
    assert!(view.code_copy_at(copy.line, copy.start).is_some());
    assert!(view
        .code_copy_at(copy.line, copy.start.saturating_sub(1))
        .is_none());

    let mut app = App::new(None);
    app.views.push(view);
    app.pane_areas = vec![Rect::new(0, 0, 70, 20)];
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mouse = |kind, column, row| MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    };
    // The pane's borders shift the transcript origin by one cell.
    let column = 1 + copy.start as u16;
    let row = 1 + copy.line as u16;
    app.handle_mouse(
        mouse(MouseEventKind::Down(MouseButton::Left), column, row),
        &tx,
    );
    app.handle_mouse(
        mouse(MouseEventKind::Up(MouseButton::Left), column, row),
        &tx,
    );

    assert_eq!(
        app.take_clipboard().as_deref(),
        Some("fn main() {\n    println!(\"hi\");\n}")
    );
    assert_eq!(
        app.toasts.last().map(|toast| toast.text.as_str()),
        Some("Copied 3 lines")
    );
    assert!(app.input.has_register_text());
    assert!(app.views[0].selection.is_none());
}

/// Right-aligned blocks leave the same margin on the right that the agent's
/// prose leaves on the left, even on a pane wide enough to hit the prose guard.
#[test]
fn right_aligned_blocks_match_the_left_margin_on_a_wide_pane() {
    let session = Session::new("s1", "align", "/tmp");
    let events = vec![
        SessionEvent::new(
            "s1",
            1,
            EventKind::UserMessage,
            serde_json::json!({ "text": "question" }),
        ),
        SessionEvent::new(
            "s1",
            2,
            EventKind::AssistantMessage,
            serde_json::json!({ "text": "answer", "model": "test" }),
        ),
        SessionEvent::new(
            "s1",
            3,
            EventKind::ToolCall,
            serde_json::json!({
                "call_id": "c1",
                "tool": "spawn_agent",
                "arguments": {"name": "worker"},
            }),
        ),
        SessionEvent::new(
            "s1",
            4,
            EventKind::ToolResult,
            serde_json::json!({
                "call_id": "c1",
                "tool": "spawn_agent",
                "ok": true,
                "output": "finished:\nthe child answers",
            }),
        ),
    ];
    let mut app = App::new(None);
    let mut view = SessionView::new(session, events);
    let mut subagent = transcript::Subagent::new("c1", "worker");
    subagent.status = transcript::SubagentStatus::Completed;
    subagent.result = Some("the child answers".to_string());
    view.subagents.insert("c1".to_string(), subagent);
    app.views.push(view);
    app.focused = 0;
    let rendered = render_text(&mut app, 300, 24);

    let find_row = |needle: &str| -> Vec<char> {
        rendered
            .lines()
            .find(|row| row.contains(needle))
            .unwrap_or_else(|| panic!("no row with {needle:?}: {rendered}"))
            .chars()
            .collect()
    };
    let index_of = |cells: &[char], needle: &str| -> usize {
        let needle: Vec<char> = needle.chars().collect();
        cells
            .windows(needle.len())
            .position(|window| window == needle.as_slice())
            .unwrap_or_else(|| panic!("no {needle:?}"))
    };

    // The agent's body sits two blank cells in from the left border.
    let agent = find_row("answer");
    assert_eq!(agent[0], '│', "expected a bordered pane: {rendered}");
    assert_eq!(index_of(&agent, "answer"), 3);
    let left_gap = index_of(&agent, "answer") - 1;

    // A finished child's answer ends the same distance from the right border.
    let child = find_row("the child answers");
    let child_end = index_of(&child, "the child answers") + "the child answers".len();
    let right_gap = child.len() - 1 - child_end;
    assert_eq!(
        right_gap, left_gap,
        "right margin {right_gap} must match the left margin {left_gap}: {rendered}"
    );

    // The user's bubble ends on that same right margin.
    let user = find_row("question");
    let box_right = user[..user.len().saturating_sub(1)]
        .iter()
        .rposition(|cell| *cell == '│')
        .expect("bubble side border");
    assert_eq!(
        user.len() - 1 - box_right - 1,
        left_gap,
        "the bubble leaves {left_gap} cells on both sides: {rendered}"
    );
}

fn mcp_row_detail(app: &App, name: &str) -> Option<String> {
    app.picker
        .as_ref()
        .and_then(|picker| picker.items.iter().find(|item| item.value == name))
        .and_then(|item| item.detail.clone())
}

#[test]
fn timeline_picker_numbers_image_only_messages() {
    let image = |blob: &str| {
        serde_json::json!({
            "path": "",
            "mime": "image/png",
            "data": "",
            "blob": blob,
            "bytes": 3
        })
    };
    let events = vec![
        SessionEvent::new(
            "s1",
            1,
            EventKind::UserMessage,
            serde_json::json!({"text": "", "images": [image("a"), image("b")]}),
        ),
        SessionEvent::new(
            "s1",
            2,
            EventKind::UserMessage,
            serde_json::json!({"text": "   ", "images": []}),
        ),
    ];
    let items = super::super::timeline_picker_items(&events);
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].detail.as_deref(), Some("[image 1]"));
    assert_eq!(items[1].detail.as_deref(), Some("[image 1] [image 2]"));
    assert!(
        items
            .iter()
            .all(|item| item.label.contains("[image 1]") && !item.label.contains("[image]")),
        "{:?}",
        items.iter().map(|item| &item.label).collect::<Vec<_>>()
    );
}

#[test]
fn mcp_picker_shows_connect_until_the_daemon_confirms_tools() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(session_pane("s1", "one"));
    app.focused = 0;
    open_mcp_picker(
        &mut app,
        &tx,
        &mut rx,
        vec![mcp_server("files", true), mcp_server("search", false)],
    );

    // Direct construction: connecting wins over the stale tool count and the
    // other row keeps its count.
    let connecting: HashSet<String> = ["files".to_string()].into_iter().collect();
    let items = super::super::mcp_picker_items(&app.mcp_servers, &connecting);
    assert_eq!(items[0].detail.as_deref(), Some("connect"));
    assert_eq!(items[1].detail.as_deref(), Some("disabled"));
    let items = super::super::mcp_picker_items(&app.mcp_servers, &HashSet::new());
    assert_eq!(items[0].detail.as_deref(), Some("2 tool(s)"));

    // The user-visible bug: an enabled server with a stale `tools: 0` must
    // read `connect` while connecting, and only show `0 tool(s)` once the
    // daemon confirms the count; a server with tools=5 keeps its count.
    let mut stale = mcp_server("playwright", true);
    stale.tools = 0;
    let mut five = mcp_server("github", true);
    five.tools = 5;
    let confirmed = vec![stale.clone(), five.clone()];
    let connecting: HashSet<String> = ["playwright".to_string()].into_iter().collect();
    let items = super::super::mcp_picker_items(&confirmed, &connecting);
    assert_eq!(items[0].detail.as_deref(), Some("connect"));
    assert_eq!(items[1].detail.as_deref(), Some("5 tool(s)"));
    let items = super::super::mcp_picker_items(&confirmed, &HashSet::new());
    assert_eq!(items[0].detail.as_deref(), Some("0 tool(s)"));
    assert_eq!(items[1].detail.as_deref(), Some("5 tool(s)"));

    // Space enables `search`: the row says `connect`, never `0 tool(s)`.
    app.picker.as_mut().unwrap().query = "sea".into();
    app.handle_picker_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
    assert_eq!(mcp_row_detail(&app, "search").as_deref(), Some("connect"));
    assert_ne!(mcp_row_detail(&app, "search").as_deref(), Some("0 tool(s)"));

    // The debounce send plus the daemon's receipt keep the row in `connect`
    // until a full `mcp.list` carries real tool counts.
    app.flush_mcp_toggles_at(Instant::now() + MCP_WINDOW, &tx);
    app.handle_event(
        Event::McpToggled {
            name: "search".into(),
            enabled: true,
            error: None,
        },
        &tx,
    );
    assert_eq!(mcp_row_detail(&app, "search").as_deref(), Some("connect"));

    // Disabling shows `disabled`, not `connect`.
    app.handle_picker_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
    assert_eq!(mcp_row_detail(&app, "search").as_deref(), Some("disabled"));

    // A full daemon list with tools=3 replaces `connect` with the real count.
    let mut confirmed = mcp_server("search", true);
    confirmed.tools = 3;
    app.handle_event(Event::Mcp(vec![mcp_server("files", true), confirmed]), &tx);
    assert_eq!(mcp_row_detail(&app, "search").as_deref(), Some("3 tool(s)"));

    // Disable, confirm it, enable again (row shows `connect`), then fail that
    // receipt: the rollback to the confirmed disabled state drops `connect`.
    app.handle_picker_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
    assert_eq!(mcp_row_detail(&app, "search").as_deref(), Some("disabled"));
    app.handle_event(
        Event::McpToggled {
            name: "search".into(),
            enabled: false,
            error: None,
        },
        &tx,
    );
    app.handle_picker_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
    assert!(mcp_enabled(&app, "search"));
    assert_eq!(mcp_row_detail(&app, "search").as_deref(), Some("connect"));
    app.handle_event(
        Event::McpToggled {
            name: "search".into(),
            enabled: true,
            error: Some("daemon down".into()),
        },
        &tx,
    );
    assert!(
        !mcp_enabled(&app, "search"),
        "rolls back to confirmed disabled"
    );
    assert_eq!(mcp_row_detail(&app, "search").as_deref(), Some("disabled"));
    assert_ne!(mcp_row_detail(&app, "search").as_deref(), Some("connect"));
}
