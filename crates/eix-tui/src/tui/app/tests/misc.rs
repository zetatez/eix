//! Tests that do not belong to a single subsystem yet.

#![allow(clippy::needless_raw_string_hashes)]

use super::*;

#[test]
fn wrapping_respects_display_width() {
    assert_eq!(wrap_text("abcdef", 3), vec!["abc", "def"]);
    assert_eq!(wrap_text("a\n\nb", 10), vec!["a", "", "b"]);
    assert_eq!(wrap_text("世界", 2), vec!["世", "界"]);
}

#[test]
fn truncate_uses_cell_width() {
    assert_eq!(truncate("abcdef", 4), "abc…");
    assert_eq!(truncate("世界abc", 5), "世界…");
    assert_eq!(truncate("abc", 10), "abc");
}

/// A transcript like the one in the report: CJK prose, an emoji, a combining
/// mark and a long unbroken tail. Every rendered row must fit the pane, because
/// a row one cell too wide loses the tail of the line after it.
#[test]
fn a_cjk_transcript_fits_the_pane_in_both_glyph_sets() {
    let events = vec![
        SessionEvent::new(
            "s1",
            1,
            EventKind::UserMessage,
            serde_json::json!({
                "text": "演进顺序需要新 worktree，自动保留为互斥的最近一次尝试"
            }),
        ),
        SessionEvent::new(
            "s1",
            2,
            EventKind::AssistantMessage,
            serde_json::json!({
                "text": "会被自动保留为互斥的最近一次尝试，世界 🖼 e\u{301}cole 的图像需要新 work",
                "model": "deepseek-v4.1-flash",
                "reasoning": "先看 演进顺序 再决定 🖼 的宽度",
            }),
        ),
    ];
    for mode in [eix_core::GlyphMode::Ascii, eix_core::GlyphMode::Unicode] {
        for ambiguous in [false, true] {
            glyphs::with_set(mode, || {
                glyphs::with_ambiguous_wide(ambiguous, || {
                    for width in [24usize, 33, 40] {
                        let rendered = crate::tui::transcript::render_events(
                            &events,
                            width,
                            Theme::default(),
                            None,
                        );
                        for line in &rendered.lines {
                            let cells = glyphs::line_width(line);
                            assert!(
                                cells <= width,
                                "{mode:?} ambiguous={ambiguous} width={width}: {cells} cells in {:?}",
                                line_text(line)
                            );
                        }
                    }
                });
            });
        }
    }
}

/// The chrome of a full frame, once per glyph set. The ASCII set must not leave
/// a decorative rune behind, and neither set may paint a private-use scalar:
/// those are the `.notdef` boxes the font could not draw.
#[test]
fn the_frame_chrome_matches_the_glyph_set() {
    let events = vec![SessionEvent::new(
        "s1",
        1,
        EventKind::UserMessage,
        serde_json::json!({"text": "演进顺序 需要新 worktree"}),
    )];

    let unicode = glyphs::with_set(eix_core::GlyphMode::Unicode, || {
        let mut app = app_with_cjk_transcript(events.clone());
        render_text(&mut app, 60, 20)
    });
    // The Unicode set keeps the pointer and the separator dot.
    assert!(unicode.contains('▸') || unicode.contains('·'), "{unicode}");

    let ascii = glyphs::with_set(eix_core::GlyphMode::Ascii, || {
        let mut app = app_with_cjk_transcript(events);
        render_text(&mut app, 60, 20)
    });
    for rune in [
        '▸', '❯', '◆', '⑂', '▍', '⚠', '⏳', '◎', '─', '│', '┌', '·', '…',
    ] {
        assert!(
            !ascii.contains(rune),
            "ASCII frame still paints {rune:?}: {ascii}"
        );
    }
    // The CJK content itself survives; only chrome is transliterated. A wide
    // scalar owns two buffer cells, so the frame shows a gap between glyphs.
    let compact: String = ascii.chars().filter(|ch| *ch != ' ').collect();
    assert!(compact.contains("演进顺序"), "{ascii}");

    for rendered in [&unicode, &ascii] {
        for ch in rendered.chars() {
            assert!(
                !('\u{e000}'..='\u{f8ff}').contains(&ch),
                "private-use glyph reached the frame: {rendered}"
            );
        }
    }
}

fn app_with_cjk_transcript(events: Vec<SessionEvent>) -> App {
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("s1", "coordinator", "/tmp/eix-cjk"),
        events,
    ));
    app.connected = true;
    app
}

#[test]
fn tabs_clipped_by_the_strip_have_no_hit_box() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["a", "b", "c"]);
    app.layout = PaneLayout::Tabby;
    app.focused = 0;
    app.focus_input();
    // Two 15-cell labels plus a separator already fill 31 cells, so the
    // second tab is clipped and the third never starts.
    let _ = render_text(&mut app, 24, 20);
    assert_eq!(
        app.tab_areas
            .iter()
            .map(|(_, index)| *index)
            .collect::<Vec<_>>(),
        vec![0, 1]
    );
    let (rect, _) = app.tab_areas[1];
    assert!(rect.width < 15, "clipped hit box: {rect:?}");

    app.handle_mouse(
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: rect.x + 1,
            row: rect.y,
            modifiers: KeyModifiers::NONE,
        },
        &tx,
    );
    assert_eq!(app.focused, 1);

    // The hidden third tab must not react to a click at its old origin.
    app.handle_mouse(
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 23,
            row: rect.y,
            modifiers: KeyModifiers::NONE,
        },
        &tx,
    );
    assert_eq!(app.focused, 1);
}

#[test]
fn failed_or_cancelled_turns_do_not_mark_unread() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["a", "b"]);
    app.focused = 0;

    app.notification(turn_completed("b", Some("boom"), false), &tx);
    assert!(!app.views[1].unread, "errors use the attention marker");

    app.notification(turn_completed("b", None, true), &tx);
    assert!(!app.views[1].unread, "a cancelled turn is not unread");
}

#[test]
fn a_new_turn_clears_a_stale_finished_hint() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["a", "b"]);
    app.focused = 0;
    app.notification(turn_completed("b", None, false), &tx);
    assert!(app.views[1].unread);

    let mut running = app.views[1].session.clone();
    running.status = SessionStatus::Running;
    app.notification(
        eix_core::Notification::new("session.updated", serde_json::to_value(&running).unwrap()),
        &tx,
    );
    assert!(!app.views[1].unread);
}

#[test]
fn focusing_a_finished_tab_clears_its_unread_hint() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["a", "b"]);
    app.layout = PaneLayout::Tabby;
    app.focused = 0;
    app.notification(turn_completed("b", None, false), &tx);
    assert!(app.views[1].unread);

    app.focus_pane(1);
    // The hint clears when the pane is actually drawn, not on focus alone.
    let _ = render_text(&mut app, 80, 20);
    assert!(!app.views[1].unread);
}

#[test]
fn an_unread_tab_uses_the_success_colour_and_a_dot() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["a", "b"]);
    app.layout = PaneLayout::Tabby;
    app.focused = 0;
    app.notification(turn_completed("b", None, false), &tx);

    let backend = ratatui::backend::TestBackend::new(80, 20);
    let mut terminal = ratatui::Terminal::new(backend).unwrap();
    terminal.draw(|frame| app.draw(frame)).unwrap();
    let buffer = terminal.backend().buffer();

    let row = (0..buffer.area.height)
        .find(|y| row_text(buffer, *y).contains("session b"))
        .expect("tab strip row");
    let text = row_text(buffer, row);
    let start = text.find("session b").expect("tab label") as u16;
    assert!(text.contains("session b•"), "missing unread marker: {text}");
    assert_eq!(
        buffer[(start, row)].fg,
        composer_success(app.theme),
        "unread tab should be green: {text}"
    );
    // The active tab keeps its accent colour and no dot.
    let active = text.find("session a").expect("active tab") as u16;
    assert_eq!(buffer[(active, row)].fg, composer_accent(app.theme));
}

#[test]
fn a_superseded_summary_does_not_detach_tool_results() {
    let session = Session::new("s1", "ctx", "/tmp");
    let call = |seq: u64, id: &str, cmd: &str| {
        SessionEvent::new(
            "s1",
            seq,
            EventKind::ToolCall,
            serde_json::json!({ "call_id": id, "tool": "exec_command", "arguments": {"cmd": cmd} }),
        )
    };
    let result = |seq: u64, id: &str| {
        SessionEvent::new(
            "s1",
            seq,
            EventKind::ToolResult,
            serde_json::json!({ "call_id": id, "tool": "exec_command", "ok": true, "output": "done" }),
        )
    };
    let events = vec![
        call(1, "c1", "one"),
        SessionEvent::new(
            "s1",
            2,
            EventKind::ContextCompacted,
            serde_json::json!({
                "from_seq": 1, "to_seq": 1, "messages": 1, "tokens": 10,
                "summary": "early notes",
            }),
        ),
        call(3, "c2", "two"),
        SessionEvent::new(
            "s1",
            4,
            EventKind::ContextCompacted,
            serde_json::json!({
                "from_seq": 1, "to_seq": 3, "messages": 2, "tokens": 20,
                "summary": "later notes", "rolling": true,
            }),
        ),
        result(5, "c1"),
        result(6, "c2"),
    ];
    let view = SessionView::new(session, events);
    let rendered = render_transcript(&view, 60);
    // Dropping the absorbed block shifts later slots; a stale call-id index
    // would merge these results into the wrong card (or none at all).
    assert!(rendered.contains("$ one"), "{rendered}");
    assert!(rendered.contains("$ two"), "{rendered}");
    assert!(!rendered.contains("running"), "{rendered}");
}

#[test]
fn live_thinking_collapses_once_the_answer_starts() {
    let session = Session::new("s1", "chat", "/tmp");
    let mut view = SessionView::new(session, Vec::new());
    view.stream = Some(StreamState {
        turn_id: "t1".into(),
        text: "the answer".into(),
        reasoning: "thinking out loud".into(),
    });
    let rendered = render_transcript(&view, 40);
    assert!(
        rendered.contains(crate::tui::transcript::thinking_icon()) && rendered.contains("Thinking"),
        "{rendered}"
    );
    assert!(!rendered.contains("thinking out loud"), "{rendered}");
    assert!(rendered.contains("the answer"), "{rendered}");
}

#[test]
fn waiting_placeholder_cycles_dots_and_yields_to_streamed_text() {
    let session = Session::new("s1", "chat", "/tmp");
    let mut view = SessionView::new(session, Vec::new());
    view.stream = Some(StreamState {
        turn_id: "t1".into(),
        text: String::new(),
        reasoning: String::new(),
    });

    for (tick, dots) in [(0, "."), (1, "."), (2, ".."), (4, "..."), (6, ".")] {
        let rendered = render_transcript_at(&view, 40, tick);
        assert!(
            rendered.lines().any(|line| line.trim() == dots),
            "tick {tick}: {rendered}"
        );
    }

    view.stream.as_mut().unwrap().text = "answer".into();
    let rendered = render_transcript_at(&view, 40, 4);
    assert!(rendered.contains("answer"), "{rendered}");
    assert!(
        !rendered
            .lines()
            .any(|line| matches!(line.trim(), "." | ".." | "...")),
        "{rendered}"
    );

    let stream = view.stream.as_mut().unwrap();
    stream.text.clear();
    stream.reasoning = "thinking".into();
    let rendered = render_transcript_at(&view, 40, 4);
    assert!(rendered.contains("Thinking…"), "{rendered}");
    assert!(
        !rendered
            .lines()
            .any(|line| matches!(line.trim(), "." | ".." | "...")),
        "{rendered}"
    );
}

#[test]
fn running_turn_keeps_dots_after_a_tool_result() {
    let mut session = Session::new("s1", "chat", "/tmp");
    session.status = SessionStatus::Running;
    let events = vec![
        SessionEvent::new(
            "s1",
            1,
            EventKind::ToolCall,
            serde_json::json!({
                "call_id": "c1",
                "tool": "exec_command",
                "arguments": {"command": "cargo test"},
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
                "output": "test result: ok",
            }),
        ),
    ];
    let mut view = SessionView::new(session, events);
    // The tool result is stored and the stream was cleared, but the turn is
    // still running until the next step arrives.
    assert!(view.stream.is_none());
    for (tick, dots) in [(0, "."), (2, ".."), (4, "...")] {
        let rendered = render_transcript_at(&view, 60, tick);
        assert!(
            rendered.lines().any(|line| line.trim() == dots),
            "tick {tick}: {rendered}"
        );
    }

    view.session.status = SessionStatus::Idle;
    let rendered = render_transcript_at(&view, 60, 4);
    assert!(
        !rendered
            .lines()
            .any(|line| matches!(line.trim(), "." | ".." | "...")),
        "{rendered}"
    );
}

#[test]
fn reasoning_delta_accumulates_before_the_answer() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("s1", "chat", "/tmp"),
        Vec::new(),
    ));
    for (method, delta) in [("reasoning.delta", "think"), ("message.delta", "answer")] {
        app.handle_event(
            Event::Notification(eix_core::Notification::new(
                method,
                serde_json::json!({
                    "session_id": "s1",
                    "turn_id": "t1",
                    "delta": delta,
                }),
            )),
            &tx,
        );
    }
    let stream = app.views[0].stream.as_ref().expect("stream");
    assert_eq!(stream.reasoning, "think");
    assert_eq!(stream.text, "answer");
}

#[test]
fn recovery_retry_hides_the_attempt_denominator() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("s1", "chat", "/tmp"),
        Vec::new(),
    ));

    app.handle_event(
        Event::Notification(eix_core::Notification::new(
            "turn.retrying",
            serde_json::json!({
                "session_id": "s1",
                "turn_id": "t1",
                "attempt": 12,
                "max_attempts": 0,
                "delay_ms": 30000,
                "kind": "transient",
                "reason": "upstream stream interrupted",
            }),
        )),
        &tx,
    );

    assert!(
        app.status.contains("upstream error · retrying 12 in 30.0s"),
        "{}",
        app.status
    );
    assert!(!app.status.contains("12/0"), "{}", app.status);
}

#[test]
fn background_attention_is_marked_and_cleared() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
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

    app.handle_event(
        Event::Notification(eix_core::Notification::new(
            "session.attention",
            serde_json::json!({"session_id": "s2", "status": "awaiting_approval"}),
        )),
        &tx,
    );
    // Attention is marked in place; the pane order does not change.
    assert_eq!(app.views[0].session.id, "s1");
    assert_eq!(app.views[1].session.id, "s2");
    assert_eq!(app.views[1].session.status, SessionStatus::AwaitingApproval);
    assert_eq!(app.focused, 0);
    assert!(!app.pane_needs_attention(0));
    assert!(app.pane_needs_attention(1));
    assert_eq!(app.attention_count(), 1);

    app.focus_next_attention();
    assert_eq!(app.focused, 1);
    assert!(!app.pane_needs_attention(1));
    assert_eq!(app.attention_count(), 0);
}

#[test]
fn reason_prompt_uses_its_own_dialog_above_the_composer() {
    let (mut app, tx, _rx) = app_with_diff(None);
    app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE), &tx);
    for ch in "这个改动超出范围".chars() {
        app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE), &tx);
    }

    let rendered = render_text(&mut app, 60, 20);
    let lines: Vec<&str> = rendered.lines().collect();
    // Exactly one dialog: the old implementation reused the composer title and
    // the prompt body, which is what produced the overlap/garbling.
    assert_eq!(rendered.matches("deny reason").count(), 1, "{rendered}");
    // The approval card is still fully readable above the editor.
    assert!(rendered.contains("Deny with reason…"), "{rendered}");

    let title = lines
        .iter()
        .position(|line| line.contains("deny reason"))
        .expect("reason dialog");
    let text = lines
        .iter()
        .position(|line| line.contains('这') && line.contains('围'))
        .expect("typed reason");
    assert!(title < text, "{rendered}");
    // The dialog replaces the composer slot: its bottom border is immediately
    // followed by the status bar, with no composer row bleeding through.
    let bottom = lines
        .iter()
        .position(|line| line.contains("Enter denies"))
        .expect("reason dialog footer");
    assert!(bottom > text, "{rendered}");
    let next = lines
        .iter()
        .skip(bottom + 1)
        .find(|line| !line.trim().is_empty())
        .expect("status bar below the reason dialog");
    assert!(
        next.contains("Full"),
        "unexpected row: {next:?}\n{rendered}"
    );
}

#[test]
fn reason_prompt_edits_multibyte_text_and_enter_denies() {
    let (mut app, tx, mut rx) = app_with_diff(None);
    app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE), &tx);
    for ch in "下载太慢".chars() {
        app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE), &tx);
    }
    // Backspace must remove one whole character, not one byte.
    app.handle_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE), &tx);
    // Cursor motion is by character too, so the insert lands before 太.
    app.handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE), &tx);
    app.handle_key(KeyEvent::new(KeyCode::Char('很'), KeyModifiers::NONE), &tx);

    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);

    match rx.try_recv().expect("approval command") {
        Command::Approval {
            session_id,
            approval_id,
            decision,
            reason,
            ..
        } => {
            assert_eq!(session_id, "s1");
            assert_eq!(approval_id, "a1");
            assert_eq!(decision, ApprovalDecision::Deny);
            assert_eq!(reason.as_deref(), Some("下载很太"));
        }
        _ => panic!("expected a denial command"),
    }
    assert!(app.reason_prompt.is_none());
}

#[test]
fn process_view_only_appends_output_for_the_shown_process() {
    let mut view = ProcessView::new("s1".into());
    view.set_tail(ProcessOutput {
        process_id: "aaaaaaaa-1".into(),
        text: "one\n".into(),
        bytes: 4,
        truncated: false,
        status: ProcessStatus::Running,
        exit_code: None,
        percent: None,
        eta_secs: None,
        next_check_secs: None,
        idle_secs: None,
    });
    view.append("bbbbbbbb-2", "ignored");
    assert_eq!(view.tail, "one\n");
    view.append("aaaaaaaa-1", "two\n");
    assert_eq!(view.tail, "one\ntwo\n");

    // Exits are reflected in the list.
    view.set_list(ProcessList {
        processes: vec![process_info("aaaaaaaa-1", ProcessStatus::Running)],
    });
    view.mark_exited("aaaaaaaa-1", ProcessStatus::Killed, None);
    assert_eq!(view.selected().unwrap().status, ProcessStatus::Killed);
}

#[test]
fn process_dialog_uses_the_shared_overlay_size() {
    let mut app = app_with_panes(&["s1"]);
    app.process_view = Some(ProcessView::new("s1".into()));
    let text = render_text(&mut app, 80, 24);
    let area = Rect::new(0, 0, 80, 24);
    let rect = search_dialog_rect(area);
    let top = text
        .lines()
        .nth(rect.y as usize)
        .expect("process dialog top border");
    assert_eq!(
        top.chars().position(|ch| ch == '┌'),
        Some(rect.x as usize),
        "{text}"
    );
    assert!(top.contains("processes · s1"), "{text}");
}

#[test]
fn opening_processes_sends_a_list_request_and_closes_with_q() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("s1", "one", "/tmp"),
        Vec::new(),
    ));
    app.handle_transcript_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
    app.handle_transcript_key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::NONE), &tx);
    assert!(app.process_view.is_some());
    assert!(rx.try_recv().is_ok());

    app.handle_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE), &tx);
    assert!(app.process_view.is_none());
    assert!(!app.should_quit, "q closes the overlay, not the app");
}

#[test]
fn file_preview_highlights_by_extension() {
    let rendered = super::super::overlay_draw::file_preview_rendered(
        "src/lib.rs",
        "   1 │ fn main() { let x = \"hello\"; }",
        Theme::default(),
    );
    let colors: std::collections::HashSet<_> = rendered.lines[0]
        .spans
        .iter()
        .map(|span| span.style.fg)
        .collect();
    assert!(
        colors.len() > 2,
        "expected syntax colors beyond the gutter: {:?}",
        rendered.lines[0]
    );

    // Long source lines stay on one row; the pane clips them on the right
    // instead of wrapping into continuation rows.
    let long = format!("   1 │ {}", "x".repeat(200));
    let clipped =
        super::super::overlay_draw::file_preview_rendered("src/a.rs", &long, Theme::default());
    assert_eq!(clipped.lines.len(), 1, "{:?}", clipped.lines);
    assert!(clipped.lines[0].spans[0].content.starts_with("   1 │"));
}

#[test]
fn f1_toggles_the_help_overlay() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);

    app.handle_key(KeyEvent::new(KeyCode::F(1), KeyModifiers::NONE), &tx);
    assert!(app.help, "the first F1 opens help");
    app.handle_key(KeyEvent::new(KeyCode::F(1), KeyModifiers::NONE), &tx);
    assert!(!app.help, "the second F1 closes it again");
    assert!(app.help_scope.is_none());

    // A third press starts over with a fresh filter.
    app.open_help();
    app.help_query = "approval".into();
    app.handle_key(KeyEvent::new(KeyCode::F(1), KeyModifiers::NONE), &tx);
    assert!(!app.help);
    app.handle_key(KeyEvent::new(KeyCode::F(1), KeyModifiers::NONE), &tx);
    assert!(app.help);
    assert!(app.help_query.is_empty(), "reopening resets the filter");
}

#[test]
fn help_accepts_ctrl_j_k_and_ctrl_n_p() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.open_help();

    for (key, expected) in [('j', 1), ('k', 0), ('n', 1), ('p', 0)] {
        app.handle_key(
            KeyEvent::new(KeyCode::Char(key), KeyModifiers::CONTROL),
            &tx,
        );
        assert_eq!(app.help_selected, expected, "Ctrl-{key}");
    }
}

#[test]
fn help_overlay_renders_section_rules() {
    let mut app = App::new(None);
    app.open_help();

    let text = render_text(&mut app, 120, 40);
    assert!(text.contains("▍ common"), "{text}");
    assert!(text.contains("type to search"), "{text}");
    assert!(text.contains("help ·"), "{text}");
}

#[test]
fn detaching_an_image_leaves_the_file_for_earlier_turns() {
    let dir = std::env::temp_dir().join(format!(
        "eix-detach-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("paste-7.png");
    std::fs::write(&file, b"bytes").unwrap();
    let mut app = App::new(None);
    app.pending_images = vec![file.to_string_lossy().into_owned()];

    assert!(app.detach_image());
    assert!(app.pending_images.is_empty());
    assert!(file.is_file());
    assert!(app.status.contains("paste-7.png"), "{}", app.status);
    // Nothing left to remove, so the caller must not swallow the key.
    assert!(!app.detach_image());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn esc_keeps_focus_in_the_prompt_until_a_triple_press() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.focus = Focus::Input;
    app.input.enter_insert();

    // Leaving insert mode does not arm the gesture.
    app.handle_input_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);
    assert!(matches!(app.focus, Focus::Input));
    assert_eq!(app.input.mode(), Mode::Normal);
    assert!(app.esc_at.is_none());

    app.handle_input_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);
    assert!(matches!(app.focus, Focus::Input));
    assert!(app.esc_at.is_some());
    assert_eq!(app.esc_count, 1);

    app.handle_input_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);
    assert!(matches!(app.focus, Focus::Input));
    assert!(app.esc_at.is_some());
    assert_eq!(app.esc_count, 2);

    app.handle_input_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);
    assert!(matches!(app.focus, Focus::Transcript));
    assert!(app.esc_at.is_none());
    assert_eq!(app.esc_count, 0);
}

#[test]
fn ctrl_c_and_ctrl_d_quit_from_any_mode() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    for key in ['c', 'd'] {
        let mut app = App::new(None);
        app.focus_input();
        assert_eq!(app.input.mode(), Mode::Insert);
        app.handle_key(
            KeyEvent::new(KeyCode::Char(key), KeyModifiers::CONTROL),
            &tx,
        );
        assert!(app.should_quit, "Ctrl-{key} should quit from insert mode");
        assert!(!app.should_clear_active_workspace());

        let mut app = App::new(None);
        app.focus = Focus::Transcript;
        app.handle_key(
            KeyEvent::new(KeyCode::Char(key), KeyModifiers::CONTROL),
            &tx,
        );
        assert!(
            app.should_quit,
            "Ctrl-{key} should quit from the transcript"
        );
        assert!(!app.should_clear_active_workspace());
    }
}

#[test]
fn config_bare_letter_is_normal_only() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("s1", "one", "/tmp"),
        Vec::new(),
    ));
    app.focused = 0;
    app.focus = Focus::Transcript;
    app.keybinds = Keybinds::from_config(&std::collections::BTreeMap::from([(
        "sessions".to_string(),
        "o".to_string(),
    )]));

    app.handle_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::NONE), &tx);
    assert!(matches!(
        app.picker.as_ref().map(|picker| picker.kind),
        Some(PickerKind::Sessions)
    ));
    app.picker = None;

    // In insert mode the bare letter types instead of opening the picker.
    app.focus_input();
    app.handle_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::NONE), &tx);
    assert_eq!(app.input.text(), "o");
    assert!(app.picker.is_none());
}

#[test]
fn ctrl_b_f_page_dialog_overlays() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let control = |ch| KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL);

    // Help filter results.
    let mut app = App::new(None);
    app.open_help();
    let help_last = help_entry_count("").saturating_sub(1);
    app.handle_key(control('f'), &tx);
    assert_eq!(app.help_selected, 8.min(help_last));
    app.handle_key(control('b'), &tx);
    assert_eq!(app.help_selected, 0);
    app.help = false;

    // Picker rows.
    app.sessions = (0..15)
        .map(|i| Session::new(format!("s{i}"), format!("s{i}"), "/tmp"))
        .collect();
    app.open_picker(PickerKind::Sessions, &tx);
    assert_eq!(app.picker.as_ref().unwrap().selected, 0);
    app.handle_key(control('f'), &tx);
    assert_eq!(app.picker.as_ref().unwrap().selected, 10);
    app.handle_key(control('b'), &tx);
    assert_eq!(app.picker.as_ref().unwrap().selected, 0);
    app.picker = None;

    // Cross-session approval inbox.
    app.inbox = Some(InboxView {
        items: (0..15)
            .map(|i| InboxItem {
                session_id: format!("s{i}"),
                session_name: format!("s{i}"),
                card_id: format!("c{i}"),
                options: Vec::new(),
                tool: "exec_command".into(),
                summary: format!("item {i}"),
                kind: PendingKind::Tool,
            })
            .collect(),
        cursor: 0,
        loading: false,
    });
    app.handle_key(control('f'), &tx);
    assert_eq!(app.inbox.as_ref().unwrap().cursor, 10);
    app.handle_key(control('b'), &tx);
    assert_eq!(app.inbox.as_ref().unwrap().cursor, 0);
    app.inbox = None;

    // Background process output.
    let mut processes = ProcessView::new("s1".into());
    processes.processes = (0..15)
        .map(|i| ProcessInfo {
            id: format!("p{i}"),
            session_id: "s1".into(),
            command: format!("cmd {i}"),
            cwd: "/tmp".into(),
            pid: i as u32,
            status: ProcessStatus::Running,
            exit_code: None,
            started_ms: 0,
            ended_ms: None,
            bytes: 0,
            truncated: false,
            log: String::new(),
        })
        .collect();
    processes.scroll = 100;
    app.process_view = Some(processes);
    app.handle_key(control('f'), &tx);
    assert_eq!(app.process_view.as_ref().unwrap().scroll, 80);
    app.handle_key(control('b'), &tx);
    assert_eq!(app.process_view.as_ref().unwrap().scroll, 100);
    app.process_view = None;

    // `/btw` side-question overlay.
    app.btw = Some(BtwView {
        session_id: "s1".into(),
        btw_id: "b1".into(),
        question: "why?".into(),
        text: "answer".into(),
        error: None,
        done: true,
        scroll: 0,
    });
    app.handle_key(control('f'), &tx);
    assert_eq!(app.btw.as_ref().unwrap().scroll, 8);
    app.handle_key(control('b'), &tx);
    assert_eq!(app.btw.as_ref().unwrap().scroll, 0);
    app.btw = None;

    // Read-only side view of another session.
    app.side = Some(SideView {
        session_id: "child".into(),
        title: "scout".into(),
        events: Vec::new(),
        has_more: false,
        loading: false,
        scroll: 0,
    });
    app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE), &tx);
    assert_eq!(app.side.as_ref().unwrap().scroll, 1);
    app.handle_key(KeyEvent::new(KeyCode::Char('G'), KeyModifiers::NONE), &tx);
    assert_eq!(app.side.as_ref().unwrap().scroll, usize::MAX);
    app.handle_key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE), &tx);
    assert_eq!(app.side.as_ref().unwrap().scroll, 0);
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);
    assert!(app.side.is_none());

    // Diff review.
    let mut diff_app = app_with_hunks(
        (0..20)
            .map(|i| hunk(i, "@@ -1 +1 @@", &["@@ -1 +1 @@", "-a", "+A"]))
            .collect(),
    );
    diff_app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE), &tx);
    assert!(diff_app.diff_view.is_some());
    diff_app.handle_key(control('f'), &tx);
    assert_eq!(diff_app.diff_view.as_ref().unwrap().scroll, 10);
    diff_app.handle_key(control('b'), &tx);
    assert_eq!(diff_app.diff_view.as_ref().unwrap().scroll, 0);
}

#[test]
fn list_overlays_wrap_stepping_past_either_end() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let control = |ch| KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL);

    // Picker rows: k on the first row lands on the last, j on the last row
    // comes back to the first.
    let mut app = App::new(None);
    app.sessions = vec![
        Session::new("s1", "one", "/tmp"),
        Session::new("s2", "two", "/tmp"),
        Session::new("s3", "three", "/tmp"),
    ];
    app.open_picker(PickerKind::Sessions, &tx);
    app.handle_picker_key(control('k'), &tx);
    assert_eq!(app.picker.as_ref().unwrap().selected, 2);
    app.handle_picker_key(control('j'), &tx);
    assert_eq!(app.picker.as_ref().unwrap().selected, 0);
    // Legacy terminals report Ctrl-J as Ctrl-Enter; it also steps forward.
    app.handle_picker_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL), &tx);
    assert_eq!(app.picker.as_ref().unwrap().selected, 1);
    app.picker = None;

    // Help filter results.
    app.open_help();
    let last = help_entry_count("").saturating_sub(1);
    app.handle_key(control('k'), &tx);
    assert_eq!(app.help_selected, last);
    app.handle_key(control('n'), &tx);
    assert_eq!(app.help_selected, 0);
    app.handle_key(control('p'), &tx);
    assert_eq!(app.help_selected, last);
    app.help = false;

    // Cross-session approval inbox.
    app.inbox = Some(InboxView {
        items: (0..3)
            .map(|i| InboxItem {
                session_id: format!("s{i}"),
                session_name: format!("s{i}"),
                card_id: format!("c{i}"),
                options: Vec::new(),
                tool: "exec_command".into(),
                summary: format!("item {i}"),
                kind: PendingKind::Tool,
            })
            .collect(),
        cursor: 0,
        loading: false,
    });
    app.handle_key(control('k'), &tx);
    assert_eq!(app.inbox.as_ref().unwrap().cursor, 2);
    app.handle_key(control('j'), &tx);
    assert_eq!(app.inbox.as_ref().unwrap().cursor, 0);
    app.inbox = None;

    // Background process list.
    let mut processes = ProcessView::new("s1".into());
    processes.processes = (0..3)
        .map(|i| ProcessInfo {
            id: format!("p{i}"),
            session_id: "s1".into(),
            command: format!("cmd {i}"),
            cwd: "/tmp".into(),
            pid: i as u32,
            status: ProcessStatus::Running,
            exit_code: None,
            started_ms: 0,
            ended_ms: None,
            bytes: 0,
            truncated: false,
            log: String::new(),
        })
        .collect();
    app.process_view = Some(processes);
    app.handle_key(control('p'), &tx);
    assert_eq!(app.process_view.as_ref().unwrap().cursor, 2);
    app.handle_key(control('n'), &tx);
    assert_eq!(app.process_view.as_ref().unwrap().cursor, 0);
    app.process_view = None;
}

#[test]
fn badge_text_contrasts_with_light_and_dark_accents() {
    assert_eq!(
        badge_text_color(Color::Rgb(250, 250, 250)),
        COMPOSER_BADGE_TEXT
    );
    assert_eq!(
        badge_text_color(Color::Rgb(3, 47, 98)),
        COMPOSER_BADGE_TEXT_LIGHT
    );
    assert_eq!(badge_text_color(Color::Cyan), COMPOSER_BADGE_TEXT);
}

#[test]
fn prompt_header_uses_icon_for_idle_and_animated_running() {
    let mut app = App::new(None);
    assert_eq!(app.status_glyph(SessionStatus::Idle), "□");
    assert_eq!(app.status_glyph(SessionStatus::Running), "⠋");
    app.spinner = 1;
    assert_eq!(app.status_glyph(SessionStatus::Running), "⠙");
    app.spinner = 2;
    assert_eq!(app.status_glyph(SessionStatus::Running), "⠹");
    app.spinner = 3;
    assert_eq!(app.status_glyph(SessionStatus::Running), "⠸");
    app.spinner = 9;
    assert_eq!(app.status_glyph(SessionStatus::Running), "⠏");
    app.spinner = 10;
    assert_eq!(app.status_glyph(SessionStatus::Running), "⠋");
    assert_eq!(
        app.status_glyph(SessionStatus::AwaitingApproval),
        "⚠ awaiting_approval"
    );
}

#[test]
fn a_config_problem_is_reported_before_the_first_frame() {
    let mut app = App::new(None);
    app.report_config_problem("theme.preset \"nope\" is unknown".into(), false);
    assert_eq!(app.status, "config warning");
    assert!(
        app.config_problem().unwrap().contains("unknown"),
        "the dialog carries the detail"
    );
    assert!(!app.quit_on_dismiss, "a warning leaves the session usable");

    // A successful request must not clear the report: unlike `error`, this is
    // the only record of a setting that was ignored.
    app.hello = Some(eix_core::HelloResult {
        version: "test".into(),
        pid: 1,
        protocol: 1,
        model: "m".into(),
        base_url: "http://127.0.0.1:1/v1".into(),
        sessions: 0,
        max_parallel_subagents: 1,
        build: String::new(),
        config_path: String::new(),
        config_loaded_at_ms: 0,
        started_at_ms: 0,
        exe: String::new(),
        sha256: String::new(),
    });
    assert!(app.config_problem().is_some(), "hello must not clear it");

    app.report_config_problem("cannot parse config".into(), true);
    assert_eq!(app.status, "config error");
    assert!(!app.quit_on_dismiss);

    app.report_disconnect("daemon did not start".into());
    assert_eq!(app.status, "daemon stopped");
    assert_eq!(app.error_message(), Some("daemon did not start"));
    assert!(
        app.quit_on_dismiss,
        "with no daemon left the dialog is the only thing to close"
    );
}

#[test]
fn multi_question_tabs_submit_one_answer_map() {
    let (mut app, tx, mut rx) = multi_input_app();
    let text = render_text(&mut app, 80, 30);
    assert!(text.contains("questions 1/2"), "{text}");
    assert!(text.contains("Database"), "{text}");

    // Answering the first question jumps to the still-unanswered tab and does
    // not send anything yet.
    app.handle_transcript_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    assert!(rx.try_recv().is_err(), "must wait for every question");
    assert_eq!(app.focused_input().expect("pending").tab, 1);
    let text = render_text(&mut app, 80, 30);
    assert!(text.contains("questions 2/2"), "{text}");
    assert!(text.contains("Deploy where?"), "{text}");

    // Tab switches back and forth; the committed answer marker follows.
    app.handle_transcript_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE), &tx);
    assert_eq!(app.focused_input().expect("pending").tab, 0);
    let text = render_text(&mut app, 80, 30);
    assert!(text.contains("✓ Database"), "{text}");

    app.handle_transcript_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE), &tx);
    app.handle_transcript_key(KeyEvent::new(KeyCode::Char('2'), KeyModifiers::NONE), &tx);
    match rx.try_recv().expect("input command") {
        Command::Input {
            session_id,
            input_id,
            answers,
            option_index: _,
        } => {
            assert_eq!(session_id, "s1");
            assert_eq!(input_id, "i1");
            assert_eq!(
                answers.get("db").map(Vec::as_slice),
                Some(&["SQLite".to_string()][..])
            );
            assert_eq!(
                answers.get("deploy").map(Vec::as_slice),
                Some(&["Local".to_string()][..])
            );
        }
        _ => panic!("expected an input command"),
    }
}

#[test]
fn other_row_accepts_a_free_form_answer() {
    let (mut app, tx, mut rx) = multi_input_app();
    // The synthetic row sits after the real options.
    for _ in 0..2 {
        app.handle_transcript_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE), &tx);
    }
    app.handle_transcript_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    let pending = app.focused_input().expect("pending");
    assert!(pending.editing, "Enter on Other starts the editor");
    assert_eq!(pending.cursors[0], 2);

    for ch in "DuckDB".chars() {
        app.handle_transcript_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE), &tx);
    }
    let text = render_text(&mut app, 80, 30);
    assert!(text.contains("Other: DuckDB"), "{text}");

    app.handle_transcript_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    assert!(rx.try_recv().is_err(), "second question is still open");
    let pending = app.focused_input().expect("pending");
    assert_eq!(pending.answers[0].as_deref(), Some("DuckDB"));
    assert_eq!(pending.tab, 1);

    app.handle_transcript_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    match rx.try_recv().expect("input command") {
        Command::Input { answers, .. } => {
            assert_eq!(
                answers.get("db").map(Vec::as_slice),
                Some(&["DuckDB".to_string()][..])
            );
            assert_eq!(
                answers.get("deploy").map(Vec::as_slice),
                Some(&["Fly".to_string()][..])
            );
        }
        _ => panic!("expected an input command"),
    }
}

#[test]
fn pending_input_replays_from_events() {
    let events = vec![SessionEvent::new(
        "s1",
        1,
        EventKind::InputRequired,
        eix_core::payload(&InputRequiredPayload {
            input_id: "i1".to_string(),
            call_id: "c1".to_string(),
            questions: vec![InputQuestion {
                id: "q".to_string(),
                header: "Q".to_string(),
                question: "Which?".to_string(),
                options: vec![
                    InputOption {
                        label: "A".to_string(),
                        description: None,
                    },
                    InputOption {
                        label: "B".to_string(),
                        description: None,
                    },
                ],
            }],
        }),
    )];
    let view = SessionView::new(Session::new("s1", "ask", "/tmp"), events);
    let pending = view.pending_input().expect("pending question");
    assert_eq!(pending.questions[0].question, "Which?");
    assert_eq!(pending.questions[0].options.len(), 2);
    assert_eq!(pending.cursors[0], 0);
}

#[test]
fn high_risk_and_forced_ask_cards_hide_always() {
    let mut approval = PendingApproval {
        kind: PendingKind::Tool,
        approval_id: "a1".to_string(),
        call_id: "c1".to_string(),
        tool: "exec_command".to_string(),
        summary: "[HIGH] exec_command: rm -rf /".to_string(),
        diff: None,
        path: None,
        hunks: Vec::new(),
        selected: Vec::new(),
        cursor: 0,
        diagnostics: Vec::new(),
    };
    assert!(!approval.actions().contains(&ApprovalAction::Always));

    approval.summary = format!("[MEDIUM] apply_patch out.txt{NO_ALWAYS_MARKER}");
    assert!(!approval.actions().contains(&ApprovalAction::Always));

    approval.summary = "[MEDIUM] apply_patch out.txt".to_string();
    assert!(approval.actions().contains(&ApprovalAction::Always));
}

#[test]
fn config_rejects_arguments_instead_of_opening_the_wrong_file() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(session_pane("s1", "one"));
    app.focused = 0;
    app.config_path = Some("/tmp/eix-explicit/config.toml".into());

    // `/config` opens one file. A trailing word is a usage error rather than a
    // sub-option, so a typo never launches an editor on the wrong path.
    assert!(app.handle_command_text("/config project", &tx, true));
    assert!(
        app.error
            .as_deref()
            .is_some_and(|error| error.contains("takes no arguments")),
        "{:?}",
        app.error
    );
}

#[test]
fn cleanup_keeps_an_unused_shell_out_of_the_saved_workspace() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    app.handle_event(Event::Created(Session::new("s1", "one", "/tmp")), &tx);

    app.cleanup_empty_sessions(&tx);
    let active = app.workspace_state();
    assert!(
        active.sessions.is_empty(),
        "an unused shell must not be saved for the next run"
    );
    assert_eq!(active.focused, None);
}

#[test]
fn submitting_while_busy_steers_the_running_turn_immediately() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(session_pane("s1", "one"));
    app.focused = 0;
    app.focus = Focus::Input;
    app.views[0].session.status = SessionStatus::Running;
    app.input.set_text("next prompt");
    app.handle_input_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);

    assert_eq!(app.queue_len("s1"), 0);
    assert!(app.submitting);
    let mut text = None;
    while let Ok(command) = rx.try_recv() {
        if let Command::Submit { text: value, .. } = command {
            text = Some(value);
        }
    }
    assert_eq!(text.as_deref(), Some("next prompt"));

    app.submitted(SubmitResult {
        session: app.views[0].session.clone(),
        turn_id: String::new(),
        queued: true,
    });
    assert!(app.input.is_empty());
    assert!(app.status.starts_with("steering"), "{}", app.status);
    app.notification(
        eix_core::Notification::new(
            "prompt.steered",
            serde_json::json!({"session_id": "s1", "turn_id": "t1", "count": 1}),
        ),
        &tx,
    );
    assert_eq!(app.status, "running");
}

#[test]
fn a_prompt_accepted_while_busy_shows_as_queued_until_its_user_message_lands() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(session_pane("s1", "one"));
    app.focused = 0;
    app.focus = Focus::Input;
    app.views[0].session.status = SessionStatus::Running;
    app.input.set_text("next prompt");
    app.handle_input_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    while rx.try_recv().is_ok() {}

    app.handle_event(
        Event::Submitted(SubmitResult {
            session: app.views[0].session.clone(),
            turn_id: String::new(),
            queued: true,
        }),
        &tx,
    );

    assert_eq!(app.queue_len("s1"), 1, "accepted prompt is shown queued");
    let rendered = render_text(&mut app, 80, 24);
    assert!(rendered.contains("queued"), "{rendered}");
    assert!(rendered.contains("next prompt"), "{rendered}");

    // The display-only accepted row must not be re-submitted by the local queue.
    app.tick(&tx);
    while let Ok(command) = rx.try_recv() {
        assert!(!matches!(command, Command::Submit { .. }));
    }

    // Once the daemon folds it in, the stored user message replaces the row.
    let event = SessionEvent::new(
        "s1",
        1,
        EventKind::UserMessage,
        serde_json::json!({"text": "next prompt"}),
    );
    app.handle_event(
        Event::Notification(eix_core::Notification::new(
            "session.event",
            serde_json::to_value(event).unwrap(),
        )),
        &tx,
    );
    assert_eq!(app.queue_len("s1"), 0, "steered row leaves the queue");
    assert!(!app.queues.contains_key("s1"), "empty queue is removed");
}

#[test]
fn a_user_message_that_beats_the_queued_submit_response_leaves_no_stale_row() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(session_pane("s1", "one"));
    app.focused = 0;
    app.focus = Focus::Input;
    app.views[0].session.status = SessionStatus::Running;
    app.input.set_text("next prompt");
    app.handle_input_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    while rx.try_recv().is_ok() {}

    let event = SessionEvent::new(
        "s1",
        1,
        EventKind::UserMessage,
        serde_json::json!({"text": "next prompt"}),
    );
    app.handle_event(
        Event::Notification(eix_core::Notification::new(
            "session.event",
            serde_json::to_value(event).unwrap(),
        )),
        &tx,
    );
    app.handle_event(
        Event::Submitted(SubmitResult {
            session: app.views[0].session.clone(),
            turn_id: String::new(),
            queued: true,
        }),
        &tx,
    );

    assert!(
        app.queues.get("s1").is_none_or(Vec::is_empty),
        "the already-delivered user message owns the prompt"
    );
}

#[test]
fn daemon_accepted_prompts_keep_their_place_while_local_queue_drains() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(session_pane("s1", "one"));
    app.focused = 0;
    app.views[0].session.status = SessionStatus::Running;
    app.accept_queued_prompt("s1", "daemon one");
    app.enqueue("s1".into(), "local one", &tx);
    app.enqueue("s1".into(), "local two", &tx);
    while rx.try_recv().is_ok() {}

    // Only the locally buffered prompt is sent; the daemon already owns its
    // accepted row.
    app.flush_queues(&tx);
    let sent = rx.try_recv().expect("local prompt submitted");
    assert!(
        matches!(sent, Command::Submit { ref text, .. } if text == "local one"),
        "expected the local prompt to be sent"
    );

    app.submitted(SubmitResult {
        session: app.views[0].session.clone(),
        turn_id: String::new(),
        queued: true,
    });
    let texts = |app: &App| -> Vec<String> {
        app.queues["s1"]
            .iter()
            .map(|prompt| prompt.text.clone())
            .collect()
    };
    assert_eq!(texts(&app), vec!["daemon one", "local one", "local two"]);

    // A daemon failure drops the oldest accepted prompt, leaving the rest.
    app.handle_event(
        Event::Notification(eix_core::Notification::new(
            "prompt.failed",
            serde_json::json!({"session_id": "s1", "error": "bad image"}),
        )),
        &tx,
    );
    assert_eq!(texts(&app), vec!["local one", "local two"]);
}

#[test]
fn prompts_typed_during_an_inflight_submit_buffer_then_steer_while_busy() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(session_pane("s1", "one"));
    app.focused = 0;
    app.focus = Focus::Input;
    app.views[0].session.status = SessionStatus::Running;
    app.submitting = true;
    app.input.set_text("buffered prompt");
    app.handle_input_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);

    assert_eq!(app.queue_len("s1"), 1);
    assert!(app.input.is_empty());
    while let Ok(command) = rx.try_recv() {
        assert!(!matches!(command, Command::Submit { .. }));
    }

    // Once the earlier submit settles, the buffered prompt is sent even though
    // the session is still running, so the daemon steers the active turn.
    app.submitting = false;
    app.submitting_session = None;
    app.tick(&tx);
    let mut text = None;
    while let Ok(command) = rx.try_recv() {
        if let Command::Submit { text: value, .. } = command {
            text = Some(value);
        }
    }
    assert_eq!(text.as_deref(), Some("buffered prompt"));
    assert_eq!(app.queue_len("s1"), 0);
}

#[test]
fn a_buffered_prompt_flushes_as_soon_as_the_previous_submit_is_accepted() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(session_pane("s1", "one"));
    app.focused = 0;
    app.focus = Focus::Input;
    app.views[0].session.status = SessionStatus::Running;
    app.submitting = true;
    app.input.set_text("buffered prompt");
    app.handle_input_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    while rx.try_recv().is_ok() {}

    app.handle_event(
        Event::Submitted(SubmitResult {
            session: app.views[0].session.clone(),
            turn_id: String::new(),
            queued: true,
        }),
        &tx,
    );

    let mut text = None;
    while let Ok(command) = rx.try_recv() {
        if let Command::Submit { text: value, .. } = command {
            text = Some(value);
        }
    }
    assert_eq!(text.as_deref(), Some("buffered prompt"));
    assert!(app.submitting);
    assert_eq!(app.queue_len("s1"), 0);
}

#[test]
fn cancelling_a_turn_discards_its_queue_and_keeps_it_struck_through() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    app.focused = 0;
    app.focus = Focus::Input;
    app.views[0].session.status = SessionStatus::Running;
    app.submitting = true;
    for text in ["first queued", "second queued"] {
        app.input.set_text(text);
        app.handle_input_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    }
    assert_eq!(app.queue_len("s1"), 2);
    while rx.try_recv().is_ok() {}

    app.abort(&tx);

    assert!(matches!(rx.try_recv(), Ok(Command::Abort(id)) if id == "s1"));
    assert_eq!(app.queue_len("s1"), 0, "the queue is discarded");
    assert_eq!(app.status, "aborting · 2 queued prompt(s) dropped");
    let kept = app.queues.get("s1").expect("kept only for display");
    assert_eq!(kept.len(), 2);
    assert!(kept.iter().all(|prompt| prompt.cancelled));

    // The discarded prompts must never reach the daemon, not even when the
    // session reports idle again: that is what polluted the next turn.
    app.submitting = false;
    app.submitting_session = None;
    app.views[0].session.status = SessionStatus::Idle;
    app.tick(&tx);
    while let Ok(command) = rx.try_recv() {
        assert!(
            !matches!(command, Command::Submit { .. }),
            "a discarded prompt was sent after the cancel"
        );
    }

    // The next turn replaces them, so the struck-through rows do not linger.
    app.handle_event(
        Event::Notification(eix_core::Notification::new(
            "turn.started",
            serde_json::json!({"session_id": "s1", "turn_id": "turn-1"}),
        )),
        &tx,
    );
    assert!(
        app.queues.get("s1").is_none_or(Vec::is_empty),
        "a new turn clears the cancelled rows"
    );
}

#[test]
fn a_discarded_queue_row_renders_struck_through() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    app.focused = 0;
    app.focus = Focus::Input;
    app.views[0].session.status = SessionStatus::Running;
    app.submitting = true;
    app.input.set_text("do the thing");
    app.handle_input_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    app.abort(&tx);
    app.views[0].session.status = SessionStatus::Idle;

    let rendered = render_text(&mut app, 70, 20);
    assert!(rendered.contains("cancelled"), "{rendered}");
    assert!(!rendered.contains("⏳ queued"), "{rendered}");

    let backend = ratatui::backend::TestBackend::new(70, 20);
    let mut terminal = ratatui::Terminal::new(backend).unwrap();
    terminal.draw(|frame| app.draw(frame)).unwrap();
    assert!(
        terminal
            .backend()
            .buffer()
            .content
            .iter()
            .any(|cell| cell.modifier.contains(Modifier::CROSSED_OUT)),
        "the discarded prompt is struck through"
    );
}

#[test]
fn cancelling_also_drops_the_prompt_already_handed_to_the_daemon() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    app.focused = 0;
    app.views[0].session.status = SessionStatus::Running;
    app.queued_inflight = Some(("s1".into(), "in flight".into()));

    app.abort(&tx);

    assert!(app.queued_inflight.is_none());
    assert_eq!(app.queue_len("s1"), 0);
    // The busy race must not put the cancelled prompt back into the queue.
    app.handle_event(
        Event::Error {
            context: "submit".into(),
            message: "session s1 is already running".into(),
        },
        &tx,
    );
    assert_eq!(app.queue_len("s1"), 0);
    while let Ok(command) = rx.try_recv() {
        assert!(!matches!(command, Command::Submit { .. }));
    }
}

#[test]
fn a_cancelled_queue_row_can_be_recalled() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    app.focused = 0;
    app.focus = Focus::Input;
    app.views[0].session.status = SessionStatus::Running;
    app.submitting = true;
    app.input.set_text("dropped");
    app.handle_input_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    app.abort(&tx);

    assert_eq!(
        app.take_queued("s1", 0),
        Some(("dropped".to_string(), true))
    );
    assert_eq!(app.queue_len("s1"), 0, "the recalled row is gone");
    assert!(
        !app.queues.contains_key("s1"),
        "an emptied queue is removed"
    );
}

#[test]
fn a_busy_race_requeues_the_inflight_prompt() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(session_pane("s1", "one"));
    app.focused = 0;
    app.views[0].session.status = SessionStatus::Running;
    app.submitting = true;
    app.input.set_text("queued");
    app.handle_input_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    assert_eq!(app.queue_len("s1"), 1);
    app.submitting = false;
    app.submitting_session = None;
    app.views[0].session.status = SessionStatus::Idle;
    app.tick(&tx);
    while rx.try_recv().is_ok() {}

    app.handle_event(
        Event::Error {
            context: "submit".into(),
            message: "session s1 is already running".into(),
        },
        &tx,
    );
    assert!(!app.submitting);
    assert_eq!(app.queue_len("s1"), 1);

    app.tick(&tx);
    let mut text = None;
    while let Ok(command) = rx.try_recv() {
        if let Command::Submit { text: value, .. } = command {
            text = Some(value);
        }
    }
    assert_eq!(text.as_deref(), Some("queued"));
}

#[test]
fn a_stale_busy_error_queues_the_prompt() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(session_pane("s1", "one"));
    app.focused = 0;
    app.focus = Focus::Input;
    app.input.set_text("retry me");
    app.handle_input_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    while rx.try_recv().is_ok() {}

    // The TUI thought the session was idle, but the daemon was busy.
    app.handle_event(
        Event::Error {
            context: "submit".into(),
            message: "busy: session s1 is already running".into(),
        },
        &tx,
    );
    assert_eq!(app.queue_len("s1"), 1);
    assert!(app.input.is_empty());
    assert!(app.error.is_none());
    assert!(!app.submitting);
}

#[test]
fn mode_is_no_longer_an_alias_for_perm() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("s1", "chat", "/tmp"),
        Vec::new(),
    ));
    app.focused = 0;
    app.focus_input();

    // Without the hidden alias, `/mode` only matches the longer `/model`
    // prefix instead of resolving to `/perm`.
    app.input.set_text("/mode");
    let names: Vec<&str> = app
        .command_matches()
        .iter()
        .map(|spec| spec.name.as_str())
        .collect();
    assert_eq!(names, ["model", "model-plan"]);

    assert!(app.handle_prompt_command("/mode", &tx));
    assert!(
        app.error
            .as_deref()
            .is_some_and(|error| error.contains("unknown command /mode")),
        "expected /mode to be unknown, got {:?}",
        app.error
    );

    // The canonical command still opens the mode picker.
    app.focus_input();
    app.input.set_text("/perm");
    app.handle_input_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    assert!(matches!(
        app.picker.as_ref().map(|picker| picker.kind),
        Some(PickerKind::Modes)
    ));

    // And `/model` remains unambiguous.
    app.picker = None;
    app.focus_input();
    app.input.set_text("/model");
    let names: Vec<&str> = app
        .command_matches()
        .iter()
        .map(|spec| spec.name.as_str())
        .collect();
    assert_eq!(names, ["model", "model-plan"]);
    app.handle_input_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    assert!(matches!(
        app.picker.as_ref().map(|picker| picker.kind),
        Some(PickerKind::Models)
    ));
}

#[test]
fn ctrl_t_cycles_reasoning_strength() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    let mut session = Session::new("s1", "one", "/tmp");
    session.model = Some("deepseek/deepseek-v4.1-flash".into());
    app.views.push(SessionView::new(session, Vec::new()));
    app.focused = 0;
    app.focus = Focus::Input;
    app.input.enter_insert();
    app.connected = true;

    // No suffix means the default medium, so the first step is high.
    assert_eq!(app.model_header_parts().2.as_deref(), Some("medium"));
    app.status = "ready".into();
    for (expected, variant) in [
        ("deepseek/deepseek-v4.1-flash#high", "high"),
        ("deepseek/deepseek-v4.1-flash#low", "low"),
        ("deepseek/deepseek-v4.1-flash", "medium"),
        ("deepseek/deepseek-v4.1-flash#high", "high"),
        ("deepseek/deepseek-v4.1-flash#low", "low"),
    ] {
        app.handle_key(
            KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL),
            &tx,
        );
        assert_eq!(app.views[0].session.model.as_deref(), Some(expected));
        assert_eq!(app.model_header_parts().2.as_deref(), Some(variant));
        assert_eq!(
            app.status, "ready",
            "Ctrl-T must not duplicate the reasoning label"
        );
        assert!(app.input.text().is_empty());
        match rx.try_recv().expect("set model command") {
            Command::SetModel { model, .. } => {
                assert_eq!(model.as_deref(), Some(expected));
            }
            _ => panic!("unexpected command"),
        }
    }
}

#[test]
fn visible_error_dialog_suppresses_duplicate_warning() {
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("s1", "one", "/tmp"),
        Vec::new(),
    ));
    app.focused = 0;
    app.error = Some("provider returned 500".into());
    app.status = "config error".into();

    assert!(app.status_warning_is_redundant());
    let text = render_text(&mut app, 80, 20);
    assert!(text.contains("provider returned 500"), "{text}");
    assert!(app.toasts.is_empty());
}

#[test]
fn prompt_errors_render_in_a_dialog_not_the_input_header() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(session_pane("s1", "one"));
    app.focused = 0;
    app.focus = Focus::Input;
    app.connected = true;
    app.error = Some("provider returned 500".into());

    let text = render_text(&mut app, 80, 20);
    assert!(text.contains("Full  ·"), "{text}");
    assert!(!text.contains("error: provider returned 500"), "{text}");
    assert!(text.contains(" error "), "{text}");
    assert!(text.contains("provider returned 500"), "{text}");

    // The dialog is modal; typing does not reach the editor.
    let mode = app.input.mode();
    app.handle_key(KeyEvent::new(KeyCode::Char('i'), KeyModifiers::NONE), &tx);
    assert!(app.error.is_some());
    assert_eq!(app.input.mode(), mode);

    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);
    assert!(app.error.is_none());
    let text = render_text(&mut app, 80, 20);
    assert!(!text.contains("provider returned 500"), "{text}");
}

#[test]
fn rename_and_schedule_reject_empty_arguments() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);

    assert!(app.handle_prompt_command("/rename ", &tx));
    assert!(app
        .error
        .as_deref()
        .is_some_and(|err| err.contains("/rename")));
    assert!(find_command(&mut rx, |command| matches!(
        command,
        Command::RenameSession { .. }
    ))
    .is_none());

    assert!(app.handle_prompt_command("/loop nonsense prompt", &tx));
    assert!(app
        .error
        .as_deref()
        .is_some_and(|err| err.contains("/loop")));
    assert!(find_command(&mut rx, |command| matches!(
        command,
        Command::AddSchedule { .. }
    ))
    .is_none());
}

#[test]
fn duration_and_schedule_parsing_accepts_compound_units() {
    use super::super::command::{parse_duration, parse_schedule_at};

    assert_eq!(parse_duration("90s"), Some(90));
    assert_eq!(parse_duration("10m"), Some(600));
    assert_eq!(parse_duration("1h30m"), Some(5_400));
    assert_eq!(parse_duration("1d"), Some(86_400));
    assert_eq!(parse_duration("5"), Some(5));
    assert_eq!(parse_duration("0"), None);
    assert_eq!(parse_duration("m"), None);
    assert_eq!(parse_duration("5x"), None);

    let at = parse_schedule_at("+10m").expect("relative schedule");
    assert!(at >= eix_core::now_ms() + 9 * 60 * 1_000);
}

#[test]
fn doctor_results_open_in_the_text_overlay() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    app.handle_event(
        Event::Doctor(vec!["socket /tmp/eix.sock".into(), "snapshot on".into()]),
        &tx,
    );
    let view = app.text_view.as_ref().expect("doctor overlay");
    assert_eq!(view.title, "doctor");
    assert!(view.doctor.is_some());
    assert!(view.lines.iter().any(|line| line.contains("/tmp/eix.sock")));
    assert!(view.lines.iter().any(|line| line.contains("snapshot")));
    assert!(view.lines.iter().any(|line| line.contains("paths")));
    assert!(view.lines.iter().any(|line| line.contains("tools")));
}

#[test]
fn doctor_overlay_renders_sections_and_warns() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    app.handle_event(
        Event::Doctor(vec![
            "socket   /tmp/eix.sock".into(),
            "data     /tmp/data".into(),
            "model    provider/model".into(),
            "key      absent (set EIX_API_KEY)".into(),
            "warning  api key is stored in plain text".into(),
        ]),
        &tx,
    );
    let text = render_text(&mut app, 120, 40);
    assert!(text.contains("▍ paths"), "{text}");
    assert!(text.contains("▍ model"), "{text}");
    assert!(text.contains("▍ warnings"), "{text}");
    assert!(text.contains("1 warning needs attention"), "{text}");
    assert!(text.contains("! api key is stored"), "{text}");
    assert!(text.contains("socket"), "{text}");
}

#[test]
fn plain_editing_leaves_the_prompt_on_a_single_esc() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = command_app_with_turns();
    assert!(app.handle_command_text("/editor plain", &tx, true));
    app.focus_input();
    assert_eq!(app.focus, Focus::Input);

    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);
    // No mode to leave and no triple-tap to learn: one Esc hands the keyboard
    // back to the transcript, and the draft stays intact.
    assert_eq!(
        app.focus,
        Focus::Transcript,
        "a single Esc leaves the prompt"
    );
    assert!(app.input.is_plain(), "the editor choice is untouched");
    assert!(!app.should_quit);
}

#[test]
fn interrupt_policy_names_round_trip_and_ignore_unknown_values() {
    for policy in [
        InterruptPolicy::Always,
        InterruptPolicy::Focused,
        InterruptPolicy::Never,
    ] {
        assert_eq!(InterruptPolicy::parse(policy.as_str()), Some(policy));
        // Spelling is forgiving here too, like the other text commands.
        assert_eq!(
            InterruptPolicy::parse(&policy.as_str().to_uppercase()),
            Some(policy)
        );
    }
    assert_eq!(InterruptPolicy::parse("sometimes"), None);
    assert_eq!(InterruptPolicy::default(), InterruptPolicy::Focused);
}

#[test]
fn ctrl_r_no_longer_changes_the_interrupt_policy() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = command_app_with_turns();
    app.focus = Focus::Transcript;
    app.views[0].session.interrupt = InterruptPolicy::Focused;

    app.handle_key(
        KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL),
        &tx,
    );
    assert_eq!(app.views[0].session.interrupt, InterruptPolicy::Focused);
    assert!(
        !drain_commands(&mut rx)
            .iter()
            .any(|command| matches!(command, Command::SetInterrupt { .. })),
        "the shortcut is gone; only /interrupt sets the policy"
    );
}

#[test]
fn message_action_dialog_fits_its_rows() {
    let area = Rect::new(0, 0, 100, 40);
    let compact = search_dialog_rect_fitting(area, 4);
    assert_eq!(
        compact.height, 9,
        "borders, search line, hint and four rows"
    );
    assert!(compact.height < search_dialog_rect(area).height);
    assert_eq!(compact.width, search_dialog_rect(area).width);

    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = command_app_with_turns();
    app.pending_message_seq = Some(3);
    app.open_picker(PickerKind::MessageActions, &tx);
    render_text(&mut app, area.width, area.height);
    assert_eq!(app.picker_row_areas.len(), 4);
    let first = app.picker_row_areas[0].0;
    assert_eq!(first.y, compact.y + 3);
    assert_eq!(app.picker_row_areas.last().unwrap().0.y, compact.y + 3 + 3);
}

#[test]
fn openable_urls_reject_non_navigation_schemes() {
    assert!(is_openable_url("https://example.com"));
    assert!(is_openable_url("HTTP://example.com"));
    assert!(is_openable_url("mailto:dev@example.com"));
    assert!(is_openable_url("file:///tmp/a.txt"));
    assert!(!is_openable_url("javascript:alert(1)"));
    assert!(!is_openable_url("notes.md"));
    assert!(!is_openable_url("#section"));
}

#[test]
fn a_reverted_message_returns_to_the_prompt_verbatim_for_editing() {
    let mut app = app_with_panes(&["s1"]);
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    // A plain (non-vim) prompt is the common case: text lands in insert mode.
    app.input.enter_insert();

    app.handle_event(
        Event::Reverted {
            session_id: "s1".into(),
            note: "reverted to e3".into(),
            message: "second turn\nwith a second line".into(),
        },
        &tx,
    );

    // Verbatim, not re-wrapped or trimmed, with the cursor after the last
    // character so typing continues the text.
    assert_eq!(app.input.text(), "second turn\nwith a second line");
    assert_eq!(app.input.mode(), Mode::Insert);
    assert!(!app.input.at_start(), "the cursor sits at the end");
    assert!(app.status.contains("input restored"), "{}", app.status);

    // A vim user who was in normal mode stays there: the refill does not force
    // a mode on them, it hands the text back in the mode they type in.
    let mut app = app_with_panes(&["s1"]);
    app.input.enter_normal();
    app.handle_event(
        Event::Reverted {
            session_id: "s1".into(),
            note: "reverted to e3".into(),
            message: "verbatim text".into(),
        },
        &tx,
    );
    assert_eq!(app.input.text(), "verbatim text");
    assert_eq!(app.input.mode(), Mode::Normal);

    // An empty message (the store had no text to hand back) still reattaches
    // without wiping what the user was already typing.
    let mut app = app_with_panes(&["s1"]);
    app.input.set_text("half-typed");
    app.handle_event(
        Event::Reverted {
            session_id: "s1".into(),
            note: "reverted to e3".into(),
            message: String::new(),
        },
        &tx,
    );
    assert_eq!(app.input.text(), "half-typed");
}

fn open_image_view(app: &mut App) {
    app.image_view = Some(ImageView {
        session_id: "s1".into(),
        source: math_image::ImageSource::None,
        label: "diagram.png".into(),
        rect: Rect::default(),
        magnified: None,
        rendered: false,
    });
}

#[test]
fn an_open_image_view_closes_on_escape_and_q() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    app.focus = Focus::Input;
    app.input.enter_insert();

    // An open image viewer is an overlay: nothing may open a picker behind it.
    open_image_view(&mut app);
    assert!(!app.overlay_closed(), "an open image view is an overlay");

    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);
    assert!(app.image_view.is_none(), "Esc closes the image view");
    assert!(app.overlay_closed());

    open_image_view(&mut app);
    app.handle_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE), &tx);
    assert!(app.image_view.is_none(), "q closes the image view");
    assert!(app.overlay_closed());
    assert_eq!(app.input.text(), "", "closing keys never reach the prompt");
}

#[test]
fn an_open_image_view_swallows_every_other_key() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    app.focus = Focus::Input;
    app.input.enter_insert();
    open_image_view(&mut app);

    app.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE), &tx);
    assert!(app.image_view.is_some(), "a plain key leaves the view open");
    assert_eq!(app.input.text(), "", "the key never reached the prompt");
}

fn image_app(source: math_image::ImageSource, label: &str) -> App {
    let mut app = app_with_panes(&["s1"]);
    app.focus = Focus::Input;
    app.input.enter_insert();
    app.image_view = Some(ImageView {
        session_id: "s1".into(),
        source,
        label: label.into(),
        rect: Rect::default(),
        magnified: None,
        rendered: false,
    });
    app
}

/// The dialog is opaque, clamped inside the terminal and framed with the
/// plain border set. A missing source degrades to a readable line.
#[test]
fn the_image_dialog_is_opaque_clamped_and_says_unavailable() {
    let mut app = image_app(math_image::ImageSource::None, "diagram.png");
    let rendered = render_text(&mut app, 80, 24);
    for corner in ["┌", "┐", "└", "┘"] {
        assert!(
            rendered.contains(corner),
            "missing frame corner {corner}: {rendered}"
        );
    }
    assert!(rendered.contains("diagram.png"), "{rendered}");
    assert!(rendered.contains("image unavailable"), "{rendered}");
    let rect = app.image_view.as_ref().expect("still open").rect;
    assert_eq!(rect.width, 64, "80% of 80 columns");
    assert_eq!(rect.height, 16, "70% of 24 rows");
    assert!(rect.x > 0 && rect.y > 0, "one cell of margin: {rect:?}");
    assert!(rect.x + rect.width < 80 && rect.y + rect.height < 24);
}

/// A tiny terminal must not panic and must keep the frame inside the screen.
#[test]
fn the_image_dialog_survives_a_tiny_terminal() {
    for (width, height) in [(20, 5), (10, 3)] {
        let mut app = image_app(math_image::ImageSource::None, "diagram.png");
        let rendered = render_text(&mut app, width, height);
        assert!(!rendered.is_empty(), "{width}x{height}");
        let rect = app.image_view.as_ref().expect("still open").rect;
        assert!(rect.x + rect.width <= width, "{rect:?} in {width}");
        assert!(rect.y + rect.height <= height, "{rect:?} in {height}");
    }
}

#[test]
fn clicking_outside_the_image_dialog_closes_it_and_inside_keeps_it() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = image_app(math_image::ImageSource::None, "diagram.png");
    app.image_view.as_mut().unwrap().rect = Rect::new(10, 5, 30, 10);
    let click = |kind, column, row| MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    };
    let press = MouseEventKind::Down(MouseButton::Left);
    let release = MouseEventKind::Up(MouseButton::Left);

    app.handle_mouse(click(press, 15, 8), &tx);
    app.handle_mouse(click(release, 15, 8), &tx);
    assert!(app.image_view.is_some(), "an inside click keeps the dialog");

    app.handle_mouse(click(press, 2, 2), &tx);
    app.handle_mouse(click(release, 2, 2), &tx);
    assert!(
        app.image_view.is_none(),
        "an outside click closes the dialog"
    );
}

#[test]
fn escape_keeps_the_transcript_and_scroll_position() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    app.views[0].tail.lines = vec![Line::from("line one"), Line::from("line two")];
    app.views[0].scroll = 3;
    open_image_view(&mut app);
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);
    assert!(app.image_view.is_none());
    assert_eq!(app.views[0].scroll, 3, "scroll is untouched");
    assert_eq!(app.views[0].tail.lines.len(), 2, "the transcript stays");
}

#[cfg(not(target_os = "android"))]
fn image_protocol(cols: u16, rows: u16) -> math_image::MathImage {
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

#[cfg(not(target_os = "android"))]
fn image_pane_app() -> App {
    let mut app = app_with_panes(&["s1"]);
    app.focused = 0;
    app.pane_areas = vec![Rect::new(0, 0, 60, 20)];
    let mut cache = crate::tui::transcript::HistoryCache::default();
    cache.lines = (0..20).map(|_| Line::from("")).collect();
    cache.math.push(math_image::Placement {
        line: 2,
        column: 4,
        image: image_protocol(10, 4),
        source: math_image::ImageSource::File(std::path::PathBuf::from("/tmp/diagram.png")),
    });
    app.views[0].history_cache = Some(cache);
    app.views[0].scroll = 0;
    app
}

#[cfg(not(target_os = "android"))]
#[test]
fn clicking_a_transcript_image_opens_the_viewer() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = image_pane_app();
    let inner = app.transcript_inner(0).expect("pane inner");
    let placement = app.views[0]
        .history_cache
        .as_ref()
        .unwrap()
        .math
        .first()
        .cloned()
        .expect("placement");
    let rect = super::view::placement_rect(&placement, 2, inner, 0).expect("visible");
    let (x, y) = (rect.x + rect.width / 2, rect.y + rect.height / 2);
    let event = |kind| MouseEvent {
        kind,
        column: x,
        row: y,
        modifiers: KeyModifiers::NONE,
    };
    app.handle_mouse(event(MouseEventKind::Down(MouseButton::Left)), &tx);
    app.handle_mouse(event(MouseEventKind::Up(MouseButton::Left)), &tx);

    let opened = app.image_view.as_ref().expect("the image viewer opens");
    assert_eq!(opened.session_id, "s1");
    assert_eq!(opened.label, "diagram.png");
}

#[cfg(not(target_os = "android"))]
#[test]
fn clicking_outside_a_transcript_image_does_not_open_the_viewer() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = image_pane_app();
    let event = |kind| MouseEvent {
        kind,
        column: 40,
        row: 15,
        modifiers: KeyModifiers::NONE,
    };
    app.handle_mouse(event(MouseEventKind::Down(MouseButton::Left)), &tx);
    app.handle_mouse(event(MouseEventKind::Up(MouseButton::Left)), &tx);
    assert!(
        app.image_view.is_none(),
        "a click away from the image leaves the viewer closed"
    );
}

#[test]
fn the_status_bar_shows_waiting_for_daemon_only_while_a_request_is_slow() {
    let mut app = app_with_panes(&["s1"]);
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    assert!(app.status_bar_middle().is_none(), "idle bar has no middle");

    app.handle_event(Event::RpcSlow(true), &tx);
    let line = app
        .status_bar_middle()
        .expect("slow request shows the hint");
    let text: String = line
        .spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect();
    assert!(
        text.contains("waiting for daemon…"),
        "unexpected middle status: {text}"
    );

    app.handle_event(Event::RpcSlow(false), &tx);
    assert!(
        app.status_bar_middle().is_none(),
        "the hint clears with the slow flag"
    );
}

#[test]
fn a_slow_rpc_keeps_the_draft_and_clears_the_hint() {
    let mut app = app_with_panes(&["s1"]);
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    app.focused = 0;
    app.focus = Focus::Input;
    app.input.set_text("half-typed draft");
    app.handle_event(Event::RpcSlow(true), &tx);
    assert!(app.status_bar_middle().is_some());
    app.handle_event(Event::RpcSlow(false), &tx);
    assert!(
        app.status_bar_middle().is_none(),
        "the slow flag cleared after the RPC settled"
    );
    assert_eq!(app.input.text(), "half-typed draft", "the draft survives");
}

#[tokio::test]
async fn a_short_rpc_timeout_reports_the_bound() {
    let timeout = std::time::Duration::from_millis(50);
    let error = crate::tui::net::timeout_message("session.list", timeout);
    assert!(error.contains("within"), "{error}");
    assert!(error.contains("50ms"), "{error}");
    let secs = crate::tui::net::timeout_message("session.list", crate::tui::net::RPC_TIMEOUT);
    assert!(secs.contains("within"), "{secs}");
    assert!(secs.contains("10s"), "{secs}");
}

#[test]
fn submitting_shows_the_prompt_as_an_optimistic_bubble_immediately() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    app.focused = 0;
    app.focus = Focus::Input;
    app.input.set_text("hello optimistic");
    app.handle_input_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);

    let _ = render_text(&mut app, 80, 24);
    let tail: String = app.views[0]
        .tail
        .lines
        .iter()
        .map(line_text)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(tail.contains("hello optimistic"), "{tail}");
    assert!(tail.contains("┌"), "bubble has a rounded top: {tail}");
    assert!(tail.contains("└"), "bubble has a rounded bottom: {tail}");

    // The stored UserMessage replaces the optimistic one; never two bubbles.
    let event = SessionEvent::new(
        "s1",
        1,
        EventKind::UserMessage,
        serde_json::json!({"text": "hello optimistic"}),
    );
    app.handle_event(
        Event::Notification(eix_core::Notification::new(
            "session.event",
            serde_json::to_value(event).unwrap(),
        )),
        &tx,
    );
    app.handle_event(
        Event::Submitted(SubmitResult {
            session: app.views[0].session.clone(),
            turn_id: "t1".into(),
            queued: false,
        }),
        &tx,
    );
    let rendered = render_text(&mut app, 80, 24);
    assert_eq!(
        rendered.matches("hello optimistic").count(),
        1,
        "the prompt must be shown exactly once: {rendered}"
    );
}

#[test]
fn a_failed_submit_removes_the_optimistic_bubble_and_restores_the_draft() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    app.focused = 0;
    app.focus = Focus::Input;
    app.input.set_text("will fail");
    app.handle_input_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    let _ = render_text(&mut app, 80, 24);
    assert!(app.pending_prompt.is_some(), "optimistic bubble armed");

    app.handle_event(
        Event::Error {
            context: "submit".into(),
            message: "daemon rejected the prompt".into(),
        },
        &tx,
    );
    assert!(app.pending_prompt.is_none());
    assert_eq!(app.input.text(), "will fail", "draft comes back");
    let _ = render_text(&mut app, 80, 24);
    let tail: String = app.views[0]
        .tail
        .lines
        .iter()
        .map(line_text)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!tail.contains("┌"), "optimistic bubble is gone: {tail}");
}

#[test]
fn a_card_pins_follow_while_open_and_restores_it_after_the_answer() {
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
    let _ = render_text(&mut app, 80, 12);
    app.views[0].follow = false;
    app.views[0].scroll = 0;

    app.handle_event(approval_notification("s1", "a1"), &tx);
    assert!(app.views[0].follow, "card pins the pane to its tail");
    assert_eq!(app.views[0].follow_before_card, Some(false));

    // A scroll-up attempt while the card waits must not unpin the pane.
    app.scroll_focused(-1);
    assert!(app.views[0].follow, "still pinned while the card is open");

    app.respond_approval(ApprovalDecision::Approve, &tx);
    assert!(
        !app.views[0].follow,
        "answering restores the pre-card follow (false)"
    );
    assert_eq!(app.views[0].follow_before_card, None);
}

#[test]
fn a_dropped_connection_enters_reconnecting_without_quitting() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(session_pane("s1", "one"));
    app.sessions.push(Session::new("s1", "one", "/tmp"));
    app.focused = 0;
    app.focus = Focus::Input;
    app.input.set_text("draft survives");
    app.pending_draft = Some(("s1".into(), "draft survives".into()));
    while rx.try_recv().is_ok() {}

    app.handle_event(Event::Closed("daemon closed the connection".into()), &tx);
    assert!(!app.should_quit, "a dropped connection must not quit");
    assert!(app.is_reconnecting());
    assert!(app.status.contains("reconnecting…"), "{}", app.status);
    assert_eq!(app.views.len(), 1, "panes survive");
    assert_eq!(app.sessions.len(), 1, "session list survives");
    assert_eq!(app.input.text(), "draft survives", "draft survives");
    assert_eq!(
        app.pending_draft,
        Some(("s1".into(), "draft survives".into()))
    );
}

#[test]
fn the_reconnect_status_names_the_attempt_count_after_the_notice_delay() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    app.handle_event(
        Event::Disconnected {
            attempt: 2,
            reconnect_for_ms: 1_000,
        },
        &tx,
    );
    assert!(app.is_reconnecting());
    assert_eq!(app.status, "reconnecting…");
    app.handle_event(
        Event::Disconnected {
            attempt: 5,
            reconnect_for_ms: 45_000,
        },
        &tx,
    );
    assert_eq!(app.status, "reconnecting… (5 attempts)");
}

#[test]
fn reconnecting_replays_list_and_attach_or_resync_then_clears_the_text() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    let with_events = SessionView::new(
        Session::new("s1", "one", "/tmp"),
        vec![SessionEvent::new(
            "s1",
            7,
            EventKind::UserMessage,
            serde_json::json!({"text": "hi"}),
        )],
    );
    app.views.push(with_events);
    app.sessions.push(Session::new("s1", "one", "/tmp"));
    app.focused = 0;
    app.handle_event(Event::Closed("daemon closed the connection".into()), &tx);
    while rx.try_recv().is_ok() {}

    app.handle_event(Event::Reconnected, &tx);
    assert!(!app.is_reconnecting());
    assert!(!app.status.contains("reconnecting"), "{}", app.status);
    let commands = drain_commands(&mut rx);
    assert!(commands.iter().any(|c| matches!(c, Command::Hello)));
    assert!(commands.iter().any(|c| matches!(c, Command::List)));
    assert!(commands.iter().any(|c| matches!(
        c,
        Command::Resync { session_id, after_seq } if session_id == "s1" && *after_seq == 7
    )));
}

#[test]
fn reconnect_backoff_doubles_to_the_cap() {
    let ms = |attempt| crate::tui::controller::reconnect_backoff(attempt).as_millis() as u64;
    assert_eq!(ms(0), 250);
    assert_eq!(ms(1), 500);
    assert_eq!(ms(2), 1_000);
    assert_eq!(ms(3), 2_000);
    assert_eq!(ms(4), 4_000);
    assert_eq!(ms(5), 5_000, "capped at 5s");
    assert_eq!(ms(50), 5_000);
    // Jittered delay stays within [base, base + 25%].
    for attempt in 0..6 {
        let base = crate::tui::controller::reconnect_backoff(attempt);
        let jittered = crate::tui::controller::reconnect_delay(attempt);
        assert!(jittered >= base, "{jittered:?} < {base:?}");
        assert!(
            jittered <= base + base / 4,
            "{jittered:?} exceeds base+25% of {base:?}"
        );
    }
}
