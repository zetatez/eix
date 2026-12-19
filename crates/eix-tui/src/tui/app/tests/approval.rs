//! Approval cards, diffs and patch review.

#![allow(clippy::needless_raw_string_hashes)]

use super::*;

#[test]
fn apply_patch_cards_open_by_default() {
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
                    "patchText": "*** Begin Patch\n*** Update File: src/one.rs\n*** Update File: src/two.rs\n*** End Patch\n",
                },
            }),
        ),
        SessionEvent::new(
            "s1",
            2,
            EventKind::PatchProposed,
            serde_json::json!({
                "patch_id": "p1",
                "call_id": "c1",
                "tool": "apply_patch",
                "path": "src/one.rs",
                "summary": "apply_patch (2 files)",
                "diff": "--- a/src/one.rs\n+++ b/src/one.rs\n@@ -1 +1 @@\n-old one\n+new one\n--- a/src/two.rs\n+++ b/src/two.rs\n@@ -1 +1 @@\n-old two\n+new two\n",
            }),
        ),
        SessionEvent::new(
            "s1",
            3,
            EventKind::ToolResult,
            serde_json::json!({
                "call_id": "c1",
                "tool": "apply_patch",
                "ok": true,
                "denied": false,
                "output": "applied patch",
            }),
        ),
    ];
    let view = SessionView::new(session, events);
    let rendered = render_transcript(&view, 80);
    assert!(rendered.contains("new one"), "{rendered}");
    assert!(rendered.contains("new two"), "{rendered}");
    assert!(rendered.contains("── src/one.rs"), "{rendered}");
    assert!(rendered.contains("── src/two.rs"), "{rendered}");
    // The raw patch arguments are not dumped next to the diff.
    assert!(!rendered.contains("patchText"), "{rendered}");
}

#[test]
fn auto_applied_write_renders_its_diff() {
    let session = Session::new("s1", "tools", "/tmp");
    let events = vec![
        SessionEvent::new(
            "s1",
            1,
            EventKind::ToolCall,
            serde_json::json!({
                "call_id": "c1",
                "tool": "apply_patch",
                "arguments": {"path": "out.txt", "content": "new line\n"},
            }),
        ),
        SessionEvent::new(
            "s1",
            2,
            EventKind::PatchApplied,
            serde_json::json!({
                "patch_id": "p1",
                "call_id": "c1",
                "path": "out.txt",
                "applied": true,
                "conflict": false,
                "diff": "--- a/out.txt\n+++ b/out.txt\n@@ -1 +1 @@\n-old line\n+new line\n",
            }),
        ),
        SessionEvent::new(
            "s1",
            3,
            EventKind::ToolResult,
            serde_json::json!({
                "call_id": "c1",
                "tool": "apply_patch",
                "ok": true,
                "denied": false,
                "output": "wrote 9 bytes to out.txt",
            }),
        ),
    ];
    let view = SessionView::new(session, events);
    let rendered = render_transcript(&view, 80);
    assert!(rendered.contains("old line"), "{rendered}");
    assert!(rendered.contains("new line"), "{rendered}");
    assert!(rendered.contains("── out.txt"), "{rendered}");
    assert!(rendered.contains('│'), "{rendered}");
}

#[test]
fn applied_patch_diff_replaces_the_staged_preview() {
    let session = Session::new("s1", "tools", "/tmp");
    let events = vec![
        SessionEvent::new(
            "s1",
            1,
            EventKind::ToolCall,
            serde_json::json!({
                "call_id": "c1",
                "tool": "apply_patch",
                "arguments": {"path": "out.rs", "content": "fn raw(){}\n"},
            }),
        ),
        SessionEvent::new(
            "s1",
            2,
            EventKind::PatchProposed,
            serde_json::json!({
                "patch_id": "p1",
                "call_id": "c1",
                "tool": "apply_patch",
                "path": "out.rs",
                "summary": "write out.rs",
                "diff": "--- a/out.rs\n+++ b/out.rs\n@@ -1 +1 @@\n-fn old(){}\n+fn raw(){}\n",
            }),
        ),
        SessionEvent::new(
            "s1",
            3,
            EventKind::PatchApplied,
            serde_json::json!({
                "patch_id": "p1",
                "call_id": "c1",
                "path": "out.rs",
                "applied": true,
                "conflict": false,
                "diff": "--- a/out.rs\n+++ b/out.rs\n@@ -1 +1,3 @@\n-fn old(){}\n+fn raw() {}\n+\n+// formatted\n",
            }),
        ),
        SessionEvent::new(
            "s1",
            4,
            EventKind::ToolResult,
            serde_json::json!({
                "call_id": "c1",
                "tool": "apply_patch",
                "ok": true,
                "denied": false,
                "output": "wrote out.rs",
            }),
        ),
    ];
    let view = SessionView::new(session, events);
    let rendered = render_transcript(&view, 80);
    // The applied event carries the final, formatted bytes; the staged
    // preview must not keep showing the pre-format content.
    assert!(rendered.contains("// formatted"), "{rendered}");
    assert!(!rendered.contains("+fn raw(){}"), "{rendered}");
}

#[test]
fn running_command_with_pending_approval_stays_expanded() {
    let session = Session::new("s1", "tools", "/workspace");
    let events = vec![
        SessionEvent::new(
            "s1",
            1,
            EventKind::ToolCall,
            serde_json::json!({
                "call_id": "c1",
                "tool": "exec_command",
                "arguments": {"cmd": "rm -rf build", "cwd": "/workspace"},
            }),
        ),
        SessionEvent::new(
            "s1",
            2,
            EventKind::ApprovalRequired,
            serde_json::json!({
                "approval_id": "a1",
                "call_id": "c1",
                "tool": "exec_command",
                "summary": "exec_command: rm -rf build",
                "arguments": {"cmd": "rm -rf build", "cwd": "/workspace"},
            }),
        ),
    ];
    let view = SessionView::new(session, events);
    let rendered = render_transcript(&view, 60);
    assert!(rendered.contains("approval required"), "{rendered}");
    assert!(rendered.contains("cwd: /workspace"), "{rendered}");
}

#[test]
fn attach_replays_a_pending_approval() {
    let session = Session::new("s1", "tools", "/tmp");
    let approval = SessionEvent::new(
        "s1",
        1,
        EventKind::ApprovalRequired,
        serde_json::json!({
            "approval_id": "a1",
            "call_id": "c1",
            "tool": "apply_patch",
            "summary": "apply_patch out.txt",
            "arguments": {"path": "out.txt", "content": "x"},
            "diff": "--- a/out.txt\n+++ b/out.txt\n@@ -1 +1 @@\n-x\n+y\n",
        }),
    );
    let result = SessionEvent::new(
        "s1",
        2,
        EventKind::ToolResult,
        serde_json::json!({
            "call_id": "c1",
            "tool": "apply_patch",
            "ok": true,
            "denied": false,
            "output": "done",
        }),
    );

    let pending = SessionView::new(session.clone(), vec![approval.clone()]).pending_approval();
    let pending = pending.expect("restored approval");
    assert_eq!(pending.approval_id, "a1");
    assert!(pending
        .diff
        .as_deref()
        .is_some_and(|diff| diff.contains("+y")));

    let resolved = SessionView::new(session, vec![approval, result]).pending_approval();
    assert!(resolved.is_none());
}

#[test]
fn approval_card_shows_the_full_long_command() {
    let command = format!("echo {} ENDMARK", "x".repeat(220));
    let session = Session::new("s1", "tools", "/tmp");
    let event = SessionEvent::new(
        "s1",
        1,
        EventKind::ApprovalRequired,
        serde_json::json!({
            "approval_id": "a1",
            "call_id": "c1",
            "tool": "exec_command",
            "summary": "exec_command: echo (truncated)",
            "arguments": {"command": command, "cwd": "/tmp"},
            "scopes": ["once", "session", "user"],
        }),
    );
    let pending = SessionView::new(session.clone(), vec![event])
        .pending_approval()
        .expect("pending command approval");
    assert_eq!(
        pending.summary,
        format!("$ {command}\nscopes: once, session, user")
    );

    let mut app = App::new(None);
    app.views.push(SessionView::new(session, Vec::new()));
    app.focused = 0;
    app.focus = Focus::Transcript;
    app.approvals.insert("s1".to_string(), pending);

    let rendered = render_text(&mut app, 72, 30);
    assert!(rendered.contains("$ echo"), "{rendered}");
    assert!(rendered.contains("ENDMARK"), "{rendered}");
    assert!(rendered.contains("Approve"), "{rendered}");
}

#[test]
fn a_stale_leader_prefix_does_not_swallow_the_approval_key() {
    let (mut app, tx, mut rx) = app_with_diff(None);
    // The user tapped the leader just before the card arrived.
    app.pending_leader = true;

    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);

    assert!(!app.pending_leader);
    match rx.try_recv().expect("approval command") {
        Command::Approval { decision, .. } => assert_eq!(decision, ApprovalDecision::Approve),
        _ => panic!("expected an approval command"),
    }
}

#[test]
fn stale_approval_response_reloads_the_live_card() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut session = Session::new("s1", "tools", "/tmp");
    session.status = SessionStatus::AwaitingApproval;
    let live = SessionEvent::new(
        "s1",
        1,
        EventKind::ApprovalRequired,
        serde_json::json!({
            "approval_id": "a2",
            "call_id": "c2",
            "tool": "exec_command",
            "summary": "exec_command: ls",
            "arguments": {"cmd": "ls"},
        }),
    );
    let mut app = App::new(None);
    app.views.push(SessionView::new(session, vec![live]));
    app.focused = 0;
    app.focus = Focus::Transcript;
    // The card still points at the request that was just superseded.
    app.approvals.insert(
        "s1".to_string(),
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

    app.handle_event(
        Event::Approval {
            approval_id: "a1".to_string(),
            accepted: false,
        },
        &tx,
    );

    let pending = app.approvals.get("s1").expect("card reloaded");
    assert_eq!(pending.approval_id, "a2");
    // Enter now answers the live request instead of resending the dead id.
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    match rx.try_recv().expect("approval command") {
        Command::Approval { approval_id, .. } => assert_eq!(approval_id, "a2"),
        _ => panic!("expected an approval command"),
    }
}

#[test]
fn approval_reason_is_sent_with_a_denial() {
    let (mut app, tx, mut rx) = app_with_diff(None);

    app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE), &tx);
    assert!(app.reason_prompt.is_some());
    for ch in "scope".chars() {
        app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE), &tx);
    }
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    assert!(app.reason_prompt.is_none());

    match rx.try_recv().expect("deny command") {
        Command::Approval {
            decision, reason, ..
        } => {
            assert_eq!(decision, ApprovalDecision::Deny);
            assert_eq!(reason.as_deref(), Some("scope"));
        }
        _ => panic!("expected a denial"),
    }
}

#[test]
fn editing_a_staged_patch_requests_its_content() {
    let (mut app, tx, mut rx) = app_with_diff(Some("@@ -1 +1 @@\n-x\n+y\n"));
    if let Some(approval) = app.approvals.get_mut("s1") {
        approval.kind = PendingKind::Patch;
        approval.path = Some("out.txt".to_string());
    }

    app.handle_key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE), &tx);
    match rx.try_recv().expect("patch.get command") {
        Command::PatchGet {
            session_id,
            patch_id,
        } => {
            assert_eq!(session_id, "s1");
            assert_eq!(patch_id, "a1");
        }
        _ => panic!("expected a patch.get command"),
    }
}

#[test]
fn inbox_lists_and_answers_pending_approvals() {
    let (mut app, tx, mut rx) = app_with_diff(None);
    app.sessions.push(Session::new("s1", "tools", "/tmp"));

    app.run_action("approvals", &tx);
    let inbox = app.inbox.as_ref().expect("inbox opened");
    assert_eq!(inbox.items.len(), 1);
    assert_eq!(inbox.items[0].session_name, "tools");

    app.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE), &tx);
    match rx.try_recv().expect("approval command") {
        Command::Approval {
            session_id,
            decision,
            ..
        } => {
            assert_eq!(session_id, "s1");
            assert_eq!(decision, ApprovalDecision::Approve);
        }
        _ => panic!("expected an approval command"),
    }

    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);
    assert!(app.inbox.is_none());
}

fn project_row(session_id: &str, kind: &str, id: &str) -> eix_core::ProjectInboxItem {
    eix_core::ProjectInboxItem {
        session_id: session_id.to_string(),
        session_name: session_id.to_string(),
        kind: kind.to_string(),
        id: id.to_string(),
        tool: "exec_command".to_string(),
        summary: "python3 -c 'import matplotlib'".to_string(),
        options: Vec::new(),
        created_ms: 0,
        queued: false,
    }
}

/// A coordinator pane whose project has a worker blocked on an approval that
/// this client never attached to.
fn coordinator_with_worker_card() -> (
    App,
    UnboundedSender<Command>,
    tokio::sync::mpsc::UnboundedReceiver<Command>,
) {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    let mut coordinator = Session::new("coord", "coordinator", "/tmp");
    coordinator.role = eix_core::ProjectRole::Coordinator;
    coordinator.project_id = Some("prj_1".into());
    app.views.push(SessionView::new(coordinator, Vec::new()));
    let mut worker = Session::new("090cc8c8", "worker", "/tmp");
    worker.project_id = Some("prj_1".into());
    app.views.push(SessionView::new(worker, Vec::new()));
    app.sessions = app.views.iter().map(|view| view.session.clone()).collect();
    app.focused = 0;
    app.connected = true;
    (app, tx, rx)
}

#[test]
fn the_inbox_lists_a_worker_card_this_client_never_attached_to() {
    let (mut app, tx, _rx) = coordinator_with_worker_card();
    app.run_action("approvals", &tx);

    // Nothing is cached locally: the worker's pane was never opened.
    assert!(app.approvals.is_empty());
    // The daemon's project projection is what fills the popup.
    app.handle_event(
        Event::Inbox(eix_core::ProjectInboxResult {
            project_id: "prj_1".into(),
            items: vec![project_row("090cc8c8", "tool", "a1")],
            queued: 0,
        }),
        &tx,
    );

    let inbox = app.inbox.as_ref().expect("inbox stays open");
    assert_eq!(inbox.items.len(), 1);
    assert_eq!(inbox.items[0].session_id, "090cc8c8");
    assert_eq!(inbox.items[0].card_id, "a1");
    assert!(!inbox.loading);
    assert_eq!(
        app.status,
        "approvals · Enter opens · y/n answer · Esc closes"
    );
}

#[test]
fn inbox_opens_the_project_list_when_the_session_belongs_to_a_project() {
    let (mut app, tx, mut rx) = coordinator_with_worker_card();
    app.run_action("approvals", &tx);
    match rx.try_recv().expect("inbox request") {
        Command::InboxList { project_id } => assert_eq!(project_id, "prj_1"),
        _ => panic!("expected a project inbox request"),
    }
    assert!(app.inbox.as_ref().expect("inbox").loading);
}

#[test]
fn answering_from_the_inbox_uses_the_card_id_and_not_the_local_cache() {
    let (mut app, tx, mut rx) = coordinator_with_worker_card();
    app.run_action("approvals", &tx);
    app.handle_event(
        Event::Inbox(eix_core::ProjectInboxResult {
            project_id: "prj_1".into(),
            items: vec![project_row("090cc8c8", "tool", "a1")],
            queued: 0,
        }),
        &tx,
    );
    let _ = rx.try_recv();

    app.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE), &tx);
    match rx.try_recv().expect("approval command") {
        Command::Approval {
            session_id,
            approval_id,
            decision,
            ..
        } => {
            assert_eq!(session_id, "090cc8c8");
            assert_eq!(approval_id, "a1");
            assert_eq!(decision, ApprovalDecision::Approve);
        }
        _ => panic!("expected an approval command"),
    }
}

#[test]
fn a_resolution_event_removes_the_card_the_coordinator_is_showing() {
    let (mut app, tx, _rx) = coordinator_with_worker_card();
    app.run_action("approvals", &tx);
    app.handle_event(
        Event::Inbox(eix_core::ProjectInboxResult {
            project_id: "prj_1".into(),
            items: vec![
                project_row("090cc8c8", "tool", "a1"),
                project_row("090cc8c8", "tool", "a2"),
            ],
            queued: 0,
        }),
        &tx,
    );

    // Answered in the worker's own pane (or another client): the resolution
    // event names the card, and no refresh is needed.
    app.handle_event(
        Event::Notification(eix_core::Notification::new(
            "session.event",
            serde_json::to_value(SessionEvent::new(
                "090cc8c8",
                3,
                EventKind::ApprovalResolved,
                serde_json::json!({
                    "approval_id": "a1",
                    "call_id": "c1",
                    "decision": "approve",
                }),
            ))
            .unwrap(),
        )),
        &tx,
    );

    let inbox = app
        .inbox
        .as_ref()
        .expect("popup stays for the remaining card");
    assert_eq!(inbox.items.len(), 1);
    assert_eq!(inbox.items[0].card_id, "a2");

    // Resolving the last card closes the popup.
    app.handle_event(
        Event::Notification(eix_core::Notification::new(
            "session.event",
            serde_json::to_value(SessionEvent::new(
                "090cc8c8",
                4,
                EventKind::ApprovalResolved,
                serde_json::json!({
                    "approval_id": "a2",
                    "call_id": "c2",
                    "decision": "cancelled",
                }),
            ))
            .unwrap(),
        )),
        &tx,
    );
    assert!(app.inbox.is_none(), "the popup closes with its last card");
}

#[test]
fn escape_dismisses_the_inbox_without_answering() {
    let (mut app, tx, mut rx) = coordinator_with_worker_card();
    app.run_action("approvals", &tx);
    app.handle_event(
        Event::Inbox(eix_core::ProjectInboxResult {
            project_id: "prj_1".into(),
            items: vec![project_row("090cc8c8", "tool", "a1")],
            queued: 0,
        }),
        &tx,
    );
    let _ = rx.try_recv();

    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);
    assert!(app.inbox.is_none());
    assert!(
        rx.try_recv().is_err(),
        "Esc must not send an answer for the card"
    );
}

#[test]
fn a_question_card_is_answered_with_one_of_its_options() {
    let (mut app, tx, mut rx) = coordinator_with_worker_card();
    app.run_action("approvals", &tx);
    let mut question = project_row("090cc8c8", "input", "i1");
    question.tool = "input".into();
    question.options = vec!["SQLite".into(), "Postgres".into()];
    app.handle_event(
        Event::Inbox(eix_core::ProjectInboxResult {
            project_id: "prj_1".into(),
            items: vec![question],
            queued: 0,
        }),
        &tx,
    );
    let _ = rx.try_recv();
    assert!(matches!(
        app.inbox.as_ref().expect("inbox").items[0].kind,
        PendingKind::Question
    ));

    // `y` cannot answer a question: it needs one of the offered options.
    app.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE), &tx);
    assert!(
        rx.try_recv().is_err(),
        "a yes/no must not answer a question"
    );

    app.handle_key(KeyEvent::new(KeyCode::Char('2'), KeyModifiers::NONE), &tx);
    match rx.try_recv().expect("input command") {
        Command::Input {
            session_id,
            input_id,
            option_index,
            ..
        } => {
            assert_eq!(session_id, "090cc8c8");
            assert_eq!(input_id, "i1");
            assert_eq!(option_index, Some(1));
        }
        _ => panic!("expected an input command"),
    }
}

#[test]
fn diff_review_answers_the_approval() {
    let (mut app, tx, mut rx) = app_with_diff(Some("@@ -1 +1 @@\n-x\n+y\n"));

    app.handle_transcript_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE), &tx);
    app.handle_transcript_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE), &tx);
    assert!(app.diff_view.is_none());
    match rx.try_recv().expect("approval command") {
        Command::Approval {
            session_id,
            approval_id,
            decision,
            hunks,
            reason,
        } => {
            assert_eq!(session_id, "s1");
            assert_eq!(approval_id, "a1");
            assert_eq!(decision, ApprovalDecision::Approve);
            assert!(hunks.is_none());
            assert!(reason.is_none());
        }
        _ => panic!("expected an approval command"),
    }

    app.handle_transcript_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE), &tx);
    app.handle_transcript_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE), &tx);
    match rx.try_recv().expect("deny command") {
        Command::Approval { decision, .. } => {
            assert_eq!(decision, ApprovalDecision::Deny);
        }
        _ => panic!("expected a deny command"),
    }
}

#[test]
fn diff_review_applies_only_selected_hunks() {
    let hunks = vec![
        hunk(0, "@@ -1,2 +1,2 @@", &["@@ -1,2 +1,2 @@", "-a", "+A"]),
        hunk(1, "@@ -8,2 +8,2 @@", &["@@ -8,2 +8,2 @@", "-b", "+B"]),
    ];
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_hunks(hunks);
    app.handle_transcript_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE), &tx);
    // Move to the second hunk and deselect it.
    app.handle_transcript_key(KeyEvent::new(KeyCode::Char(']'), KeyModifiers::NONE), &tx);
    app.handle_transcript_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
    app.handle_transcript_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE), &tx);

    match rx.try_recv().expect("approval command") {
        Command::Approval {
            decision, hunks, ..
        } => {
            assert_eq!(decision, ApprovalDecision::Approve);
            assert_eq!(hunks, Some(vec![0]));
        }
        _ => panic!("expected an approval command"),
    }
}

#[test]
fn diff_review_approves_everything_when_all_hunks_are_selected() {
    let hunks = vec![
        hunk(0, "@@ -1 +1 @@", &["@@ -1 +1 @@", "-a", "+A"]),
        hunk(1, "@@ -8 +8 @@", &["@@ -8 +8 @@", "-b", "+B"]),
    ];
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_hunks(hunks);
    app.handle_transcript_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE), &tx);
    app.handle_transcript_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE), &tx);
    match rx.try_recv().expect("approval command") {
        Command::Approval { hunks, .. } => assert!(hunks.is_none()),
        _ => panic!("expected an approval command"),
    }
}

#[test]
fn diff_review_refuses_to_apply_with_no_hunks_selected() {
    let hunks = vec![
        hunk(0, "@@ -1 +1 @@", &["@@ -1 +1 @@", "-a", "+A"]),
        hunk(1, "@@ -8 +8 @@", &["@@ -8 +8 @@", "-b", "+B"]),
    ];
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_hunks(hunks);
    app.handle_transcript_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE), &tx);
    // `a` deselects everything because everything starts selected.
    app.handle_transcript_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE), &tx);
    app.handle_transcript_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE), &tx);
    assert!(rx.try_recv().is_err());
    assert!(app.status.contains("no hunks selected"));
    assert!(app.diff_view.is_some());
}

#[test]
fn diff_review_needs_a_diff() {
    let (mut app, tx, _rx) = app_with_diff(None);
    app.handle_transcript_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE), &tx);
    assert!(app.diff_view.is_none());
    assert!(app.status.contains("no diff"));
}

#[test]
fn apply_patch_card_uses_the_whole_diff_budget() {
    let mut diff = String::from("--- a/out.txt\n+++ b/out.txt\n@@ -1,15 +1,15 @@\n");
    for index in 0..15 {
        diff.push_str(&format!("-old_{index}\n+new_{index}\n"));
    }
    let (mut app, _tx, _rx) = app_with_diff(Some(&diff));
    let rendered = render_text(&mut app, 80, 40);
    // The card no longer stops at eight rows for file changes.
    assert!(rendered.contains("old_14"), "{rendered}");
    assert!(rendered.contains("new_14"), "{rendered}");
    assert!(rendered.contains('│'), "{rendered}");
}

#[test]
fn status_bar_colors_every_session_mode_differently() {
    let mut app = App::new(None);
    app.connected = true;
    app.views.push(SessionView::new(
        Session::new("s1", "one", "/tmp"),
        Vec::new(),
    ));
    app.focused = 0;

    let mut colors = Vec::new();
    for mode in [
        SessionMode::Plan,
        SessionMode::Build,
        SessionMode::Auto,
        SessionMode::Full,
    ] {
        app.views[0].session.mode = mode;
        let line = app.status_bar_left();
        let badge = &line.spans[2];
        assert_eq!(badge.content.trim(), mode.label());
        colors.push(badge.style.fg.expect("mode badge color"));
    }
    for (index, color) in colors.iter().enumerate() {
        for other in &colors[index + 1..] {
            assert_ne!(color, other, "{colors:?}");
        }
    }
}

#[test]
fn approval_ctrl_navigation_works_with_prompt_focus() {
    let (mut app, tx, mut rx) = input_app();
    app.inputs.clear();
    app.layout = PaneLayout::Tabby;
    app.focus = Focus::Input;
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

    app.handle_key(
        KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL),
        &tx,
    );
    assert_eq!(app.focused_approval().expect("approval").cursor, 1);

    app.handle_key(
        KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL),
        &tx,
    );
    assert_eq!(app.focused_approval().expect("approval").cursor, 0);
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    match rx.try_recv().expect("approval command") {
        Command::Approval { decision, .. } => {
            assert_eq!(decision, ApprovalDecision::Approve)
        }
        _ => panic!("expected an approval command"),
    }
}

#[test]
fn approval_actions_lead_with_the_recommendation() {
    let mut approval = PendingApproval {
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
    };
    assert_eq!(
        approval.actions(),
        vec![
            ApprovalAction::Approve,
            ApprovalAction::Always,
            ApprovalAction::Deny,
            ApprovalAction::Reason
        ]
    );
    approval.path = Some("src/main.rs".to_string());
    approval.diff = Some("@@ -1 +1 @@".to_string());
    assert_eq!(
        approval.actions(),
        vec![
            ApprovalAction::Approve,
            ApprovalAction::Always,
            ApprovalAction::Review,
            ApprovalAction::Open,
            ApprovalAction::Deny,
            ApprovalAction::Reason,
        ]
    );
    assert_eq!(approval.action_label(ApprovalAction::Approve), "Approve");
    approval.kind = PendingKind::Patch;
    assert_eq!(
        approval.action_label(ApprovalAction::Approve),
        "Apply change"
    );
}

#[test]
fn live_approval_notification_keeps_risk_metadata() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("s1", "chat", "/tmp"),
        Vec::new(),
    ));
    app.handle_event(
        Event::Notification(eix_core::Notification::new(
            "tool.approval_required",
            serde_json::json!({
                "session_id": "s1",
                "turn_id": "t1",
                "approval_id": "a1",
                "call_id": "c1",
                "tool": "exec_command",
                "summary": "exec_command: truncated",
                "arguments": {"command": "curl https://example.com/?token=x"},
                "risk": "high",
                "risk_categories": ["network"],
                "reasons": ["fetches a URL from the network: https://example.com/?…"],
                "rule": "net",
                "rule_source": "user",
                "sandbox": "auto",
                "scopes": ["once"],
                "parsed_command": "curl https://example.com/?token=x",
                "allow_always": false,
            }),
        )),
        &tx,
    );
    let pending = app.approvals.get("s1").expect("approval");
    assert!(
        pending.summary.starts_with("[HIGH] $ curl"),
        "{}",
        pending.summary
    );
    assert!(
        pending.summary.contains("risk: network"),
        "{}",
        pending.summary
    );
    assert!(
        pending.summary.contains("rule: net (user)"),
        "{}",
        pending.summary
    );
    assert!(
        pending.summary.contains("sandbox: auto"),
        "{}",
        pending.summary
    );
    assert!(
        pending.summary.contains("scopes: once"),
        "{}",
        pending.summary
    );
    assert!(
        !pending.summary.contains("parsed:"),
        "approval cards should stay short: {}",
        pending.summary
    );
    assert!(pending.summary.contains(NO_ALWAYS_MARKER));
    assert!(!pending.actions().contains(&ApprovalAction::Always));
}

#[test]
fn enter_approves_the_recommended_action() {
    let (mut app, tx, mut rx) = input_app();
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
    app.handle_transcript_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    match rx.try_recv().expect("approval command") {
        Command::Approval { decision, .. } => {
            assert_eq!(decision, ApprovalDecision::Approve)
        }
        _ => panic!("expected an approval command"),
    }
}

#[test]
fn slash_commands_dispatch_requests_and_clear_the_prompt() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(session_pane("s1", "one"));
    app.focused = 0;
    app.focus = Focus::Input;

    app.input.set_text("/clear");
    app.handle_input_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    assert!(app.input.is_empty());
    let mut cleared = false;
    while let Ok(command) = rx.try_recv() {
        if let Command::ClearContext { session_id } = command {
            assert_eq!(session_id, "s1");
            cleared = true;
        }
    }
    assert!(cleared);

    app.input.set_text("/cd /tmp");
    app.handle_input_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    let mut cwd = None;
    while let Ok(command) = rx.try_recv() {
        if let Command::SetCwd { path, .. } = command {
            cwd = Some(path);
        }
    }
    assert_eq!(cwd.as_deref(), Some("/tmp"));

    app.input.set_text("/compact");
    app.handle_input_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    let mut compacted = false;
    while let Ok(command) = rx.try_recv() {
        if let Command::CompactContext { .. } = command {
            compacted = true;
        }
    }
    assert!(compacted);

    // Compaction reads the session itself, so a stray argument is a usage
    // error rather than a prompt for the summary model.
    app.input.set_text("/compact tighten it");
    app.handle_input_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    let mut rejected = false;
    while let Ok(command) = rx.try_recv() {
        if let Command::CompactContext { .. } = command {
            rejected = true;
        }
    }
    assert!(!rejected);
    assert!(
        app.error
            .as_deref()
            .is_some_and(|error| error.contains("takes no arguments")),
        "{:?}",
        app.error
    );

    app.input.set_text("/btw why is the sky blue?");
    app.handle_input_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    let mut question = None;
    while let Ok(command) = rx.try_recv() {
        if let Command::Btw {
            question: value, ..
        } = command
        {
            question = Some(value);
        }
    }
    assert_eq!(question.as_deref(), Some("why is the sky blue?"));
    assert!(app.btw.is_some());
    app.btw = None;

    app.input.set_text("/help");
    app.handle_input_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    assert!(app.help);

    app.input.set_text("/init");
    app.handle_input_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    assert!(app.input.text().contains("AGENTS.md"));
    let mut submitted = false;
    while let Ok(command) = rx.try_recv() {
        if matches!(command, Command::Submit { .. }) {
            submitted = true;
        }
    }
    assert!(!submitted, "/init only stages a prompt");

    app.input.set_text("/model global openai/gpt-5");
    app.handle_input_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    let mut global = None;
    while let Ok(command) = rx.try_recv() {
        if let Command::UseModel { model } = command {
            global = Some(model);
        }
    }
    assert_eq!(global, Some(Some("openai/gpt-5".to_string())));

    app.input.set_text("/model global default");
    app.handle_input_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    let mut cleared = false;
    while let Ok(command) = rx.try_recv() {
        if let Command::UseModel { model } = command {
            cleared = model.is_none();
        }
    }
    assert!(cleared, "/model global default clears the override");
}

#[test]
fn rename_diff_doctor_goal_and_schedules_dispatch_to_the_daemon() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);

    assert!(app.handle_prompt_command("/rename auth flow", &tx));
    assert!(matches!(
        find_command(&mut rx, |command| matches!(command, Command::RenameSession { .. })),
        Some(Command::RenameSession { name, .. }) if name == "auth flow"
    ));

    assert!(app.handle_prompt_command("/diff staged", &tx));
    assert!(matches!(
        find_command(&mut rx, |command| matches!(
            command,
            Command::WorkspaceDiff { .. }
        )),
        Some(Command::WorkspaceDiff { staged: true, .. })
    ));

    assert!(app.handle_prompt_command("/doctor", &tx));
    assert!(find_command(&mut rx, |command| matches!(command, Command::Doctor)).is_some());

    assert!(app.handle_prompt_command("/goal ship the release", &tx));
    assert!(matches!(
        find_command(&mut rx, |command| matches!(command, Command::Goal { .. })),
        Some(Command::Goal {
            text: Some(text),
            status: None,
            clear: false,
            ..
        }) if text == "ship the release"
    ));

    assert!(app.handle_prompt_command("/goal pause", &tx));
    assert!(matches!(
        find_command(&mut rx, |command| matches!(command, Command::Goal { .. })),
        Some(Command::Goal {
            status: Some(eix_core::GoalStatus::Paused),
            text: None,
            clear: false,
            ..
        })
    ));

    assert!(app.handle_prompt_command("/goal resume", &tx));
    assert!(matches!(
        find_command(&mut rx, |command| matches!(command, Command::Goal { .. })),
        Some(Command::Goal {
            status: Some(eix_core::GoalStatus::Active),
            text: None,
            clear: false,
            ..
        })
    ));

    assert!(app.handle_prompt_command("/goal clear", &tx));
    assert!(matches!(
        find_command(&mut rx, |command| matches!(command, Command::Goal { .. })),
        Some(Command::Goal {
            clear: true,
            text: None,
            status: None,
            ..
        })
    ));

    assert!(app.handle_prompt_command("/side child-session", &tx));
    assert!(matches!(
        find_command(&mut rx, |command| matches!(command, Command::Peek { .. })),
        Some(Command::Peek { session_id }) if session_id == "child-session"
    ));
    assert!(app.handle_prompt_command("/side off", &tx));
    assert!(app.side.is_none());

    assert!(app.handle_prompt_command("/loop 10m check the build", &tx));
    assert!(matches!(
        find_command(&mut rx, |command| matches!(command, Command::AddSchedule { .. })),
        Some(Command::AddSchedule {
            kind,
            interval_secs: 600,
            prompt,
            ..
        }) if kind == "loop" && prompt == "check the build"
    ));

    assert!(app.handle_prompt_command("/schedule +30m run the tests", &tx));
    assert!(matches!(
        find_command(&mut rx, |command| matches!(command, Command::AddSchedule { .. })),
        Some(Command::AddSchedule {
            kind,
            at: Some(at),
            prompt,
            ..
        }) if kind == "once" && prompt == "run the tests" && at > eix_core::now_ms()
    ));

    assert!(app.handle_prompt_command("/loop stop", &tx));
    assert!(matches!(
        find_command(&mut rx, |command| matches!(command, Command::RemoveSchedules { .. })),
        Some(Command::RemoveSchedules {
            session_id: Some(_),
            kind: Some(kind),
            ..
        }) if kind == "loop"
    ));
}

#[test]
fn diff_picker_parses_deleted_binary_and_quoted_paths() {
    let diff = "\
diff --git a/old.txt b/old.txt
deleted file mode 100644
--- a/old.txt
+++ /dev/null
@@ -1 +0,0 @@
-bye
diff --git a/logo.png b/logo.png
Binary files a/logo.png and b/logo.png differ
diff --git \"a/with space.txt\" \"b/with space.txt\"
--- \"a/with space.txt\"
+++ \"b/with space.txt\"
@@ -1 +1 @@
-a
+b
";
    let items = diff_picker_items(diff, &[], false);
    let values: Vec<&str> = items.iter().map(|item| item.value.as_str()).collect();
    // The file rows come first, then the hunk rows each file offers. A header
    // with no `@@` block (the binary file) contributes no hunk row.
    let file_rows: Vec<&str> = values
        .iter()
        .copied()
        .filter(|value| !value.starts_with('<'))
        .collect();
    assert_eq!(file_rows, ["old.txt", "logo.png", "with space.txt"]);
    assert_eq!(items[0].detail.as_deref(), Some("+0 -1"));
    // The deleted file still has a hunk, so the binary row is not at a fixed
    // index any more: find it by path.
    let binary = items
        .iter()
        .find(|item| item.value == "logo.png")
        .expect("binary row");
    assert_eq!(binary.detail.as_deref(), Some("binary"));
    assert!(
        diff_hunk_row(&binary.value).is_none(),
        "a binary section has no hunk to stage"
    );

    let empty = diff_picker_items("", &[], false);
    assert_eq!(empty[0].value, "<none>");
    assert_eq!(empty[0].label, "no changes");
}

#[test]
fn diff_picker_previews_old_and_new_side_by_side_with_syntax_colors() {
    let mut app = app_with_panes(&["s1"]);
    let diff = "\
diff --git a/src/main.rs b/src/main.rs
--- a/src/main.rs
+++ b/src/main.rs
@@ -1 +1 @@
-let old = 1;
+let new = 2;
";
    app.picker = Some(Picker {
        kind: PickerKind::Diff,
        query: String::new(),
        selected: 0,
        provider: None,
        scope: None,
        items: vec![PickerItem::new("src/main.rs")
            .with_label("src/main.rs")
            .with_detail("+1 -1")
            .with_preview(diff)],
        items_rev: 0,
        filter: PickerFilterCache::default(),
        scroll: 0,
        loading: false,
        preview: PickerPreview::default(),
        preview_request: None,
        marks: Vec::new(),
    });

    let filtered = app.picker_filtered();
    let rich = app
        .picker_preview_rich(&filtered, 12, 120)
        .expect("diff preview renders side by side");
    let rows: Vec<String> = rich.lines.iter().map(|line| line_text(line)).collect();
    // `vim -d`: the deletion stays on the left of the same row as its addition.
    let changed = rows
        .iter()
        .find(|row| row.contains("let old"))
        .unwrap_or_else(|| panic!("no changed row in {rows:?}"));
    assert!(changed.contains(" │ "), "{changed:?}");
    assert!(changed.contains("let new"), "{changed:?}");
    assert!(
        changed.find("let old") < changed.find("let new"),
        "{changed:?}"
    );
    // The reset theme paints no background, so an RGB foreground is syntect.
    let syntax = rich.lines.iter().any(|line| {
        line.spans
            .iter()
            .filter_map(|span| span.style.fg)
            .any(|color| matches!(color, Color::Rgb(..)))
    });
    assert!(syntax, "the code columns should be syntax highlighted");

    // The pane shows one screen; Enter opens the rest in the overlay.
    let short = app.picker_preview_rich(&filtered, 2, 120).expect("rebuilt");
    assert_eq!(short.lines.len(), 2);
    assert!(line_text(&short.lines[1]).contains("Enter opens the full diff"));

    // Too narrow for two code columns: unified highlighting instead of a
    // squeezed pair.
    let narrow = app.picker_preview_rich(&filtered, 12, 16).expect("narrow");
    let narrow: Vec<String> = narrow.lines.iter().map(|line| line_text(line)).collect();
    assert!(narrow.iter().any(|row| row.contains("let old")));
    assert!(narrow.iter().any(|row| row.contains("let new")));
    assert!(!narrow.iter().any(|row| row.contains(" │ ")), "{narrow:?}");

    // The notes row is prose, so it keeps the wrapped plain-text path.
    app.picker.as_mut().unwrap().items = vec![PickerItem::new("<notes>")
        .with_label("diff notes")
        .with_preview("untracked: a.rs")];
    app.picker.as_mut().unwrap().preview = PickerPreview::default();
    let notes = app.picker_filtered();
    assert!(app.picker_preview_rich(&notes, 12, 120).is_none());
}

#[test]
fn diff_command_opens_a_loading_picker_and_requests_the_workspace_diff() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = command_app_with_turns();

    assert!(app.handle_command_text("/diff", &tx, true));
    let picker = app.picker.as_ref().expect("diff picker");
    assert_eq!(picker.kind, PickerKind::Diff);
    assert!(picker.loading);
    assert_eq!(app.status, "diff: loading…");
    let sent = drain_commands(&mut rx);
    assert!(sent.iter().any(|command| matches!(
        command,
        Command::WorkspaceDiff { session_id, staged } if session_id == "s1" && !staged
    )));

    assert!(app.handle_command_text("/diff staged", &tx, true));
    let sent = drain_commands(&mut rx);
    assert!(sent.iter().any(|command| matches!(
        command,
        Command::WorkspaceDiff { session_id, staged } if session_id == "s1" && *staged
    )));
    assert_eq!(app.status, "diff (staged): loading…");
}

#[test]
fn a_patch_that_would_not_compile_says_so_on_its_card() {
    let (mut app, _, _rx) = input_app();
    app.inputs.clear();
    app.approvals.insert(
        "s1".to_string(),
        PendingApproval {
            kind: PendingKind::Tool,
            approval_id: "a1".to_string(),
            call_id: "c1".to_string(),
            tool: "apply_patch".to_string(),
            summary: "apply_patch: src/main.rs".to_string(),
            diff: Some("--- a/src/main.rs\n+++ b/src/main.rs\n@@ -1 +1 @@\n-old\n+new\n".into()),
            path: Some("src/main.rs".into()),
            hunks: Vec::new(),
            selected: Vec::new(),
            cursor: 0,
            diagnostics: vec![
                eix_core::LspDiagnosticInfo {
                    path: "/tmp/src/main.rs".into(),
                    line: 4,
                    character: 2,
                    severity: "error".into(),
                    message: "cannot find value `x`".into(),
                },
                eix_core::LspDiagnosticInfo {
                    path: "/tmp/src/main.rs".into(),
                    line: 9,
                    character: 0,
                    severity: "error".into(),
                    message: "mismatched types".into(),
                },
            ],
        },
    );

    let text = render_text(&mut app, 100, 40);
    assert!(text.contains("this patch introduces 2 errors"), "{text}");
    // The line is reported one-based, the way every compiler and editor does.
    assert!(text.contains("main.rs:5: cannot find value `x`"), "{text}");
    assert!(text.contains("main.rs:10: mismatched types"), "{text}");
    // The card still offers a way forward: the error is advice, not a veto.
    assert!(text.contains("Approve"), "{text}");
}

#[test]
fn a_patch_with_no_new_error_says_nothing_about_diagnostics() {
    let (mut app, _, _rx) = input_app();
    app.inputs.clear();
    app.approvals.insert(
        "s1".to_string(),
        PendingApproval {
            kind: PendingKind::Tool,
            approval_id: "a1".to_string(),
            call_id: "c1".to_string(),
            tool: "apply_patch".to_string(),
            summary: "apply_patch: src/main.rs".to_string(),
            diff: None,
            path: Some("src/main.rs".into()),
            hunks: Vec::new(),
            selected: Vec::new(),
            cursor: 0,
            diagnostics: Vec::new(),
        },
    );

    let text = render_text(&mut app, 100, 40);
    assert!(!text.contains("this patch introduces"), "{text}");
}

#[test]
fn the_diff_picker_offers_each_hunk_on_its_own() {
    let diff = "\
diff --git a/src/main.rs b/src/main.rs
--- a/src/main.rs
+++ b/src/main.rs
@@ -1,2 +1,2 @@
 fn main() {}
-let a = 1;
+let a = 2;
@@ -20,2 +20,2 @@
 fn tail() {}
-let b = 1;
+let b = 2;
";
    let items = diff_picker_items(diff, &[], false);
    let hunks: Vec<&PickerItem> = items
        .iter()
        .filter(|item| diff_hunk_row(&item.value).is_some())
        .collect();
    assert_eq!(hunks.len(), 2, "{items:?}");
    assert_eq!(diff_hunk_row(&hunks[0].value), Some(("src/main.rs", false)));
    assert_eq!(hunks[0].detail.as_deref(), Some("+1 -1"));
    // Each hunk row carries a patch that stands on its own: the file header
    // once, then exactly one `@@` block, so `git apply` needs no neighbours.
    let patch = hunks[1].preview.as_deref().expect("hunk patch");
    assert_eq!(patch.matches("@@ ").count(), 1, "{patch}");
    assert!(
        patch.starts_with("diff --git a/src/main.rs b/src/main.rs"),
        "{patch}"
    );
    assert!(patch.contains("+let b = 2;"), "{patch}");
    assert!(!patch.contains("let a = 2;"), "{patch}");

    // `/diff staged` reads the index, so its rows unstage instead.
    let staged = diff_picker_items(diff, &[], true);
    let staged_hunk = staged
        .iter()
        .find(|item| diff_hunk_row(&item.value).is_some())
        .expect("staged hunk row");
    assert_eq!(
        diff_hunk_row(&staged_hunk.value),
        Some(("src/main.rs", true))
    );
}

#[test]
fn picked_hunks_compose_one_patch_and_never_mix_directions() {
    let diff = "\
diff --git a/src/main.rs b/src/main.rs
--- a/src/main.rs
+++ b/src/main.rs
@@ -1 +1 @@
-let a = 1;
+let a = 2;
@@ -20 +20 @@
-let b = 1;
+let b = 2;
";
    let items = diff_picker_items(diff, &[], false);
    let marks: Vec<String> = items
        .iter()
        .filter(|item| diff_hunk_row(&item.value).is_some())
        .map(|item| item.value.clone())
        .collect();
    let (unstage, patch) = picked_hunk_patch(&items, &marks).expect("two hunks apply together");
    assert!(!unstage);
    assert_eq!(patch.matches("@@ ").count(), 2, "{patch}");
    assert_eq!(patch.matches("diff --git ").count(), 2, "{patch}");

    // A staged row in the same pick cannot be expressed by one `git apply`.
    let staged_items = diff_picker_items(diff, &[], true);
    let mut mixed = marks.clone();
    mixed.push(
        staged_items
            .iter()
            .find(|item| diff_hunk_row(&item.value).is_some())
            .map(|item| item.value.clone())
            .expect("staged hunk"),
    );
    let both: Vec<PickerItem> = items.iter().chain(staged_items.iter()).cloned().collect();
    assert!(picked_hunk_patch(&both, &mixed).is_none());
    // A mark whose row vanished (the diff changed under the pick) is refused
    // rather than applying a partial selection the user did not ask for.
    assert!(picked_hunk_patch(&items, &["<hunk>gone\u{1}1".to_string()]).is_none());
}

#[test]
fn space_picks_a_hunk_and_enter_applies_the_picks() {
    let (mut app, tx, _rx) = input_app();
    app.inputs.clear();
    let diff = "\
diff --git a/src/main.rs b/src/main.rs
--- a/src/main.rs
+++ b/src/main.rs
@@ -1 +1 @@
-let a = 1;
+let a = 2;
";
    app.picker = Some(Picker {
        kind: PickerKind::Diff,
        query: String::new(),
        selected: 0,
        provider: None,
        scope: None,
        items: diff_picker_items(diff, &[], false),
        items_rev: 0,
        filter: PickerFilterCache::default(),
        scroll: 0,
        loading: false,
        preview: PickerPreview::default(),
        preview_request: None,
        marks: Vec::new(),
    });

    // Row 0 is the file; Space refuses it because it would stage everything.
    app.handle_picker_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
    assert!(app.picker.as_ref().expect("picker").marks.is_empty());
    assert!(app.status.contains("picks a hunk"), "{}", app.status);

    app.move_picker(1);
    app.handle_picker_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
    let picker = app.picker.as_ref().expect("picker");
    assert_eq!(picker.marks.len(), 1);
    assert!(picker.marks[0].starts_with(DIFF_HUNK_PREFIX));
    assert!(app.status.contains("1 hunk(s) picked"), "{}", app.status);

    app.handle_picker_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    assert!(app.picker.is_none(), "the picker closes once it acts");
    assert!(app.git_changes_busy(), "git apply started");
    assert!(app.status.contains("staging 1 hunk(s)"), "{}", app.status);
}
