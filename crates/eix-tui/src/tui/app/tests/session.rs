//! Sessions, attachments, status line and notifications.

#![allow(clippy::needless_raw_string_hashes)]

use super::*;
use crate::tui::glyphs;

#[test]
fn startup_attaches_the_session_for_the_launch_directory() {
    let cwd = std::env::current_dir().expect("cwd");
    let mut app = App::new(None);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let other = Session::new("other", "other", "/tmp/eix-other-workspace");
    let here = Session::new("here", "here", cwd);
    app.handle_event(
        Event::Sessions(vec![other, here], Vec::new(), Vec::new()),
        &tx,
    );

    assert_eq!(app.selected, 1);
    assert!(matches!(rx.try_recv(), Ok(Command::Attach(id)) if id == "here"));
}

#[test]
fn workspace_dirs_keep_the_launch_directory_and_the_focused_pane_directory() {
    let mut app = App::new(None);
    let launch = Path::new("/tmp/eix-workspace-launch");
    app.set_launch_cwd(launch);
    assert_eq!(app.workspace_dirs(), vec![launch.to_path_buf()]);

    for (id, cwd) in [("a", "/tmp/eix-workspace-a"), ("b", "/tmp/eix-workspace-b")] {
        app.views
            .push(SessionView::new(Session::new(id, id, cwd), Vec::new()));
    }
    app.focused = 0;
    assert_eq!(
        app.workspace_dirs(),
        vec![launch.to_path_buf(), PathBuf::from("/tmp/eix-workspace-a")]
    );
    app.focused = 1;
    assert_eq!(
        app.workspace_dirs(),
        vec![launch.to_path_buf(), PathBuf::from("/tmp/eix-workspace-b")]
    );
}

#[test]
fn workspace_snapshots_group_sessions_by_their_own_workspace() {
    let first = Path::new("/tmp/eix-snapshot-workspace-a");
    let second = Path::new("/tmp/eix-snapshot-workspace-b");
    let mut app = App::new(None);
    app.set_launch_cwd(first);
    app.layout = PaneLayout::Tabby;
    for (id, cwd) in [("a1", first), ("b1", second), ("a2", first)] {
        app.views
            .push(SessionView::new(Session::new(id, id, cwd), Vec::new()));
    }
    app.focused = 1;
    app.created_sessions.insert("unused".into());
    app.views.push(SessionView::new(
        Session::new("unused", "unused", second),
        Vec::new(),
    ));

    let snapshots = app.workspace_snapshots();
    let a = snapshots
        .iter()
        .find(|(dir, _)| crate::tui::workspace::key(dir) == crate::tui::workspace::key(first))
        .map(|(_, active)| active)
        .expect("launch workspace snapshot");
    assert_eq!(a.sessions, vec!["a1", "a2"]);
    assert_eq!(a.focused, None);
    assert_eq!(a.layout, Some(WorkspaceLayout::Tabby));

    let b = snapshots
        .iter()
        .find(|(dir, _)| crate::tui::workspace::key(dir) == crate::tui::workspace::key(second))
        .map(|(_, active)| active)
        .expect("second workspace snapshot");
    assert_eq!(b.sessions, vec!["b1"]);
    assert_eq!(b.focused.as_deref(), Some("b1"));
    assert_eq!(b.layout, Some(WorkspaceLayout::Tabby));
}

#[test]
fn restoring_a_workspace_drops_sessions_from_other_workspaces() {
    let base = std::env::temp_dir().join(format!(
        "eix-restore-workspace-{}-{}",
        std::process::id(),
        eix_core::now_ms()
    ));
    let first = base.join("first");
    let second = base.join("second");
    std::fs::create_dir_all(&first).unwrap();
    std::fs::create_dir_all(&second).unwrap();

    let mut app = App::new(None);
    app.set_launch_cwd(&first);
    app.restore_workspace(ActiveWorkspace {
        sessions: vec!["a1".into(), "b1".into()],
        focused: Some("b1".into()),
        layout: Some(WorkspaceLayout::Tabby),
    });
    assert_eq!(app.layout, PaneLayout::Tabby);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let a = Session::new("a1", "a", &first);
    let b = Session::new("b1", "b", &second);
    app.handle_event(
        Event::Sessions(vec![a.clone(), b], Vec::new(), Vec::new()),
        &tx,
    );

    // Only the session belonging to the launch workspace is restored.
    assert!(matches!(rx.try_recv(), Ok(Command::Attach(id)) if id == "a1"));
    assert!(app.restore_queue.is_empty());
    assert_eq!(app.restore_focused, None);
    app.handle_event(
        Event::Attached(AttachResult {
            session: a,
            events: Vec::new(),
            has_more: false,
            queued: Vec::new(),
            goal: None,
        }),
        &tx,
    );
    assert_eq!(view_order(&app), vec!["a1"]);
    std::fs::remove_dir_all(&base).ok();
}

#[test]
fn startup_opens_the_workspace_coordinator_when_no_layout_is_saved() {
    let cwd = std::env::current_dir().expect("cwd");
    let root = cwd.to_string_lossy().into_owned();
    let mut app = App::new(None);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut coordinator = Session::new("coord", "coordinator · eix", cwd);
    coordinator.role = eix_core::ProjectRole::Coordinator;
    app.handle_event(
        Event::Sessions(
            vec![coordinator],
            vec![eix_core::Project {
                id: "prj_1".into(),
                root,
                kind: "dir".into(),
                name: "eix".into(),
                coordinator_id: Some("coord".into()),
                created_at: 0,
                updated_at: 0,
            }],
            Vec::new(),
        ),
        &tx,
    );

    // The coordinator is the only session here, and a bare launch opens it.
    assert!(matches!(rx.try_recv(), Ok(Command::Attach(id)) if id == "coord"));
}

#[test]
fn an_open_goal_shows_in_the_statusline_and_survives_reattach() {
    let mut app = App::new(None);
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let session = Session::new("s1", "one", "/tmp/eix-workspace");
    app.sessions = vec![session.clone()];
    let goal = eix_core::Goal {
        text: "ship the release".into(),
        done: false,
        status: eix_core::GoalStatus::Active,
        reason: None,
        rounds: 0,
        boot: "boot".into(),
        created_at: 1,
        updated_at: 2,
    };
    app.handle_event(
        Event::Goal {
            session_id: "s1".into(),
            goal: Some(goal.clone()),
        },
        &tx,
    );
    let text: String = app
        .status_bar_workspace()
        .expect("status line")
        .spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect();
    assert!(text.contains("◎ ship the release"), "{text}");

    // A completed goal keeps no marker: it is no longer why the turn runs.
    app.handle_event(
        Event::Goal {
            session_id: "s1".into(),
            goal: Some(eix_core::Goal {
                done: true,
                status: eix_core::GoalStatus::Complete,
                ..goal.clone()
            }),
        },
        &tx,
    );
    let text: String = app
        .status_bar_workspace()
        .expect("status line")
        .spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect();
    assert!(!text.contains("◎"), "{text}");

    // Reattaching restores the daemon's goal: `Event::Goal` only fires on a
    // change, so a reconnect would otherwise lose the marker.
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
            goal: Some(goal),
        }),
        &tx,
    );
    let text: String = app
        .status_bar_workspace()
        .expect("status line")
        .spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect();
    assert!(text.contains("◎ ship the release"), "{text}");

    // A bare `/goal` reports the current goal, so an empty answer means "none
    // set" the first time and "just cleared" only after one was shown.
    app.handle_event(
        Event::Goal {
            session_id: "s1".into(),
            goal: None,
        },
        &tx,
    );
    assert_eq!(app.status, "goal cleared");
    app.handle_event(
        Event::Goal {
            session_id: "s1".into(),
            goal: None,
        },
        &tx,
    );
    assert_eq!(app.status, "no goal set");
}

#[test]
fn startup_falls_back_to_the_latest_workspace_session_for_stale_restore_ids() {
    let cwd = std::env::current_dir().expect("cwd");
    let mut app = App::new(None);
    app.restore_workspace(ActiveWorkspace {
        sessions: vec!["deleted".into()],
        focused: Some("deleted".into()),
        layout: Some(WorkspaceLayout::Tabby),
    });
    assert_eq!(app.layout, PaneLayout::Tabby);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let sessions = vec![
        Session::new("newest", "newest", cwd.clone()),
        Session::new("older", "older", cwd),
    ];
    app.handle_event(Event::Sessions(sessions, Vec::new(), Vec::new()), &tx);

    assert!(matches!(rx.try_recv(), Ok(Command::Attach(id)) if id == "newest"));
    assert!(!matches!(rx.try_recv(), Ok(Command::Create { .. })));
}

#[test]
fn explicit_session_ignores_saved_restore_state() {
    let cwd = std::env::current_dir().expect("cwd");
    let mut app = App::new(Some("explicit".into()));
    app.restore_workspace(ActiveWorkspace {
        sessions: vec!["saved".into()],
        focused: Some("saved".into()),
        layout: Some(WorkspaceLayout::Horizontal),
    });
    // An explicit session skips the restore, so the startup default stands.
    assert_eq!(app.layout, PaneLayout::default_order()[0]);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let sessions = vec![
        Session::new("explicit", "explicit", cwd.clone()),
        Session::new("saved", "saved", cwd),
    ];
    app.handle_event(Event::Sessions(sessions, Vec::new(), Vec::new()), &tx);

    assert!(matches!(rx.try_recv(), Ok(Command::Attach(id)) if id == "explicit"));
    assert!(app.restore_queue.is_empty());
    assert!(app.restore_focused.is_none());
}

#[test]
fn startup_creates_a_session_when_the_launch_directory_has_none() {
    let mut app = App::new(None);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    app.handle_event(
        Event::Sessions(
            vec![Session::new("other", "other", "/tmp/eix-other-workspace")],
            Vec::new(),
            Vec::new(),
        ),
        &tx,
    );

    assert!(matches!(
        rx.try_recv(),
        Ok(Command::Create {
            worktree: None,
            cwd: None,
            ..
        })
    ));
}

#[test]
fn startup_opens_the_workspace_coordinator_by_launch_cwd() {
    let dir = std::env::temp_dir().join(format!(
        "eix-workspace-coord-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let root = dir.to_string_lossy().into_owned();
    let mut app = App::new(None);
    app.set_launch_cwd(&dir);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut coordinator = Session::new("coord", "coordinator · ws", dir.clone());
    coordinator.role = eix_core::ProjectRole::Coordinator;
    let worker = Session::new("worker", "worker", dir.clone());
    app.handle_event(
        Event::Sessions(
            vec![worker, coordinator],
            vec![eix_core::Project {
                id: "prj_ws".into(),
                root,
                kind: "dir".into(),
                name: "ws".into(),
                coordinator_id: Some("coord".into()),
                created_at: 0,
                updated_at: 0,
            }],
            Vec::new(),
        ),
        &tx,
    );

    // No saved layout, so the workspace coordinator opens, not the worker.
    assert!(matches!(rx.try_recv(), Ok(Command::Attach(id)) if id == "coord"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn startup_opens_the_project_open_coordinator_from_a_repository_subdir() {
    let mut app = App::new(None);
    app.set_launch_cwd(Path::new("/tmp/eix-repo/sub"));
    app.expect_startup_coordinator();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut coordinator = Session::new("coord", "coordinator · repo", "/tmp/eix-repo");
    coordinator.role = eix_core::ProjectRole::Coordinator;
    let worker = Session::new("worker", "worker", "/tmp/eix-repo");
    let project = eix_core::Project {
        id: "prj_repo".into(),
        root: "/tmp/eix-repo".into(),
        kind: "git".into(),
        name: "repo".into(),
        coordinator_id: Some("coord".into()),
        created_at: 0,
        updated_at: 0,
    };
    app.handle_event(
        Event::Coordinator(eix_core::ProjectCoordinatorResult {
            project: project.clone(),
            session: coordinator.clone(),
        }),
        &tx,
    );
    assert!(
        rx.try_recv().is_err(),
        "startup's coordinator answer waits for the session list"
    );

    app.handle_event(
        Event::Sessions(vec![worker, coordinator], vec![project], Vec::new()),
        &tx,
    );
    assert!(matches!(rx.try_recv(), Ok(Command::Attach(id)) if id == "coord"));
}

#[test]
fn saved_layout_still_wins_over_the_startup_coordinator() {
    let cwd = std::env::current_dir().expect("cwd");
    let mut app = App::new(None);
    app.set_launch_cwd(&cwd);
    app.expect_startup_coordinator();
    app.restore_workspace(ActiveWorkspace {
        sessions: vec!["worker".into()],
        focused: Some("worker".into()),
        layout: Some(WorkspaceLayout::Tabby),
    });
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut coordinator = Session::new("coord", "coordinator · eix", cwd.clone());
    coordinator.role = eix_core::ProjectRole::Coordinator;
    let worker = Session::new("worker", "worker", cwd);
    let project = eix_core::Project {
        id: "prj_1".into(),
        root: app.workspace_dirs()[0].to_string_lossy().into_owned(),
        kind: "git".into(),
        name: "eix".into(),
        coordinator_id: Some("coord".into()),
        created_at: 0,
        updated_at: 0,
    };
    app.handle_event(
        Event::Coordinator(eix_core::ProjectCoordinatorResult {
            project: project.clone(),
            session: coordinator.clone(),
        }),
        &tx,
    );
    app.handle_event(
        Event::Sessions(vec![worker, coordinator], vec![project], Vec::new()),
        &tx,
    );
    assert!(matches!(rx.try_recv(), Ok(Command::Attach(id)) if id == "worker"));
}

#[test]
fn startup_keeps_the_saved_layout_when_one_exists() {
    let dir = std::env::temp_dir().join(format!(
        "eix-workspace-saved-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let root = dir.to_string_lossy().into_owned();
    let mut app = App::new(None);
    app.set_launch_cwd(&dir);
    app.restore_workspace(ActiveWorkspace {
        sessions: vec!["worker".into()],
        focused: Some("worker".into()),
        layout: Some(WorkspaceLayout::Tabby),
    });
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut coordinator = Session::new("coord", "coordinator · ws", dir.clone());
    coordinator.role = eix_core::ProjectRole::Coordinator;
    let worker = Session::new("worker", "worker", dir.clone());
    app.handle_event(
        Event::Sessions(
            vec![worker, coordinator],
            vec![eix_core::Project {
                id: "prj_ws".into(),
                root,
                kind: "dir".into(),
                name: "ws".into(),
                coordinator_id: Some("coord".into()),
                created_at: 0,
                updated_at: 0,
            }],
            Vec::new(),
        ),
        &tx,
    );

    assert!(matches!(rx.try_recv(), Ok(Command::Attach(id)) if id == "worker"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn startup_falls_back_when_the_coordinator_is_missing() {
    let dir = std::env::temp_dir().join(format!(
        "eix-workspace-noc-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let root = dir.to_string_lossy().into_owned();
    let mut app = App::new(None);
    app.set_launch_cwd(&dir);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    app.handle_event(
        Event::Sessions(
            vec![Session::new("other", "other", "/tmp/eix-other-workspace")],
            vec![eix_core::Project {
                id: "prj_ws".into(),
                root,
                kind: "dir".into(),
                name: "ws".into(),
                coordinator_id: Some("gone".into()),
                created_at: 0,
                updated_at: 0,
            }],
            Vec::new(),
        ),
        &tx,
    );

    assert!(matches!(
        rx.try_recv(),
        Ok(Command::Create {
            worktree: None,
            cwd: None,
            ..
        })
    ));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn sending_and_status_changes_keep_the_session_order() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["a", "b", "c"]);
    app.focused = 0;

    let submitted = SubmitResult {
        session: app.views[2].session.clone(),
        turn_id: "turn-c".into(),
        queued: false,
    };
    app.submitted(submitted);
    assert_eq!(view_order(&app), vec!["a", "b", "c"]);
    assert_eq!(app.focused, 0);
    assert_eq!(app.focused_session_id().as_deref(), Some("a"));

    let mut idle = app.views[2].session.clone();
    idle.status = SessionStatus::Idle;
    app.notification(
        eix_core::Notification::new("session.updated", serde_json::to_value(idle).unwrap()),
        &tx,
    );
    assert_eq!(view_order(&app), vec!["a", "b", "c"]);
    assert_eq!(app.focused, 0);
}

#[test]
fn sending_a_prompt_keeps_a_scrolled_up_reader_in_place() {
    let mut app = app_with_panes(&["a", "b"]);
    app.focused = 0;
    app.views[0].follow = false;
    app.views[0].scroll = 7;

    let submitted = SubmitResult {
        session: app.views[0].session.clone(),
        turn_id: "turn-a".into(),
        queued: false,
    };
    app.submitted(submitted);
    assert!(
        !app.views[0].follow,
        "sending must not resume following behind the reader"
    );
    assert_eq!(app.views[0].scroll, 7, "the viewport must not jump");

    // Someone already at the tail still follows the new answer.
    app.views[0].follow = true;
    let submitted = SubmitResult {
        session: app.views[0].session.clone(),
        turn_id: "turn-b".into(),
        queued: false,
    };
    app.submitted(submitted);
    assert!(app.views[0].follow, "the tail keeps following");
}

#[test]
fn every_tab_shows_its_session_status_icon() {
    let mut app = app_with_panes(&["a", "b", "c"]);
    app.layout = PaneLayout::Tabby;
    app.focused = 0;
    app.views[1].session.status = SessionStatus::Running;
    app.views[2].session.status = SessionStatus::Error;

    let rendered = render_text(&mut app, 80, 20);
    let tab_row = rendered
        .lines()
        .find(|line| line.contains("session c"))
        .expect("tab strip");
    assert!(tab_row.contains("□ 1 session a"), "{rendered}");
    // A background session's spinner keeps turning in its tab even though
    // another pane owns the transcript.
    let spinner = app.status_icon(SessionStatus::Running);
    assert!(
        tab_row.contains(&format!("{spinner} 2 session b")),
        "{rendered}"
    );
    assert!(tab_row.contains("✗ 3 session c"), "{rendered}");
}

#[test]
fn a_finished_background_turn_marks_its_session_unread() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["a", "b"]);
    app.focused = 0;

    app.notification(turn_completed("b", None, false), &tx);

    assert!(app.views[1].unread, "background pane should stay marked");
    assert!(!app.views[0].unread, "the focused pane was already seen");
}

#[test]
fn clear_resets_the_session_in_place() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let session = Session::new("s1", "ctx", "/tmp");
    let events = vec![SessionEvent::new(
        "s1",
        1,
        EventKind::UserMessage,
        serde_json::json!({ "text": "old question" }),
    )];
    let mut app = App::new(None);
    app.views.push(SessionView::new(session, events));
    app.focused = 0;
    app.views[0].history_has_more = true;
    app.views[0].scroll = 4;
    app.views[0].follow = false;
    render_text(&mut app, 60, 12);
    assert!(app.views[0].history_cache.is_some());

    app.handle_event(
        Event::Reset {
            session_id: "s1".into(),
        },
        &tx,
    );

    let view = &app.views[0];
    assert!(view.events.is_empty());
    assert!(view.history_cache.is_none());
    assert!(!view.history_has_more);
    assert!(view.tail.lines.is_empty());
    assert_eq!(view.scroll, 0);
    assert!(view.follow);
    assert!(view.text_lines.is_empty());
    assert_eq!(app.status, "session cleared · history and memory removed");
}

#[test]
fn retry_notification_clears_the_partial_stream() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("s1", "chat", "/tmp"),
        Vec::new(),
    ));
    app.views[0].stream = Some(StreamState {
        turn_id: "t1".into(),
        text: "partial".into(),
        reasoning: "part".into(),
    });

    app.handle_event(
        Event::Notification(eix_core::Notification::new(
            "turn.retrying",
            serde_json::json!({
                "session_id": "s1",
                "turn_id": "t1",
                "attempt": 2,
                "max_attempts": 6,
                "delay_ms": 500,
                "kind": "rate_limited",
                "reason": "provider returned HTTP 429: rate limited",
            }),
        )),
        &tx,
    );

    assert!(app.views[0].stream.is_none());
    assert!(
        app.status.contains("rate limited · retrying 2/6"),
        "{}",
        app.status
    );
    assert!(app.status.contains("0.5s"), "{}", app.status);
}

#[test]
fn a_retry_shows_its_reason_and_backoff_at_the_foot_of_the_pane() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("s1", "chat", "/tmp"),
        Vec::new(),
    ));
    app.focused = 0;
    let events_before = app.views[0].events.len();

    app.handle_event(
        Event::Notification(eix_core::Notification::new(
            "turn.retrying",
            serde_json::json!({
                "session_id": "s1",
                "turn_id": "t1",
                "attempt": 2,
                "max_attempts": 6,
                "delay_ms": 4000,
                "kind": "rate_limited",
                "reason": "provider returned HTTP 429: slow down",
            }),
        )),
        &tx,
    );

    let retry = app.retries.get("s1").expect("banner state");
    assert_eq!(retry.attempt, 2);
    assert_eq!(retry.max_attempts, 6);
    assert_eq!(retry.delay, std::time::Duration::from_millis(4000));
    assert_eq!(retry.reason, "provider returned HTTP 429: slow down");

    // The banner is drawn on the pane's last inner row, above the border, so it
    // is the last thing read after the stalled transcript.
    let drawn = render_text(&mut app, 100, 24);
    let bar = status_bar_row(&drawn);
    assert!(!bar.contains("retrying in"), "not in the status bar: {bar}");
    assert!(drawn.contains("rate limited"), "{drawn}");
    assert!(drawn.contains("attempt 2/6"), "{drawn}");
    assert!(drawn.contains("retrying in"), "{drawn}");
    assert!(drawn.contains("slow down"), "{drawn}");
    // The countdown is live, not the delay the daemon reported.
    assert!(drawn.contains("3.") || drawn.contains("4.0s"), "{drawn}");

    // Nothing about the retry reaches the conversation: no event, no error
    // dialog, nothing to confirm.
    assert_eq!(
        app.views[0].events.len(),
        events_before,
        "no event recorded"
    );
    assert!(app.error.is_none(), "no card to dismiss");
    assert!(app.approvals.is_empty() && app.inputs.is_empty());
    let transcript = render_transcript(&app.views[0], 80);
    assert!(!transcript.contains("rate limited"), "{transcript}");
}

#[test]
fn a_running_attempt_clears_the_retry_banner() {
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
                "attempt": 2,
                "max_attempts": 6,
                "delay_ms": 5000,
                "kind": "transient",
                "reason": "connection reset",
            }),
        )),
        &tx,
    );
    assert!(app.retries.contains_key("s1"));

    // The new attempt is talking again, so the wait it belonged to is over.
    app.handle_event(
        Event::Notification(eix_core::Notification::new(
            "message.delta",
            serde_json::json!({
                "session_id": "s1",
                "turn_id": "t1",
                "delta": "hello",
            }),
        )),
        &tx,
    );
    assert!(app.retries.is_empty(), "delta cleared the banner");

    // A finished turn clears it too: no attempt is waiting any more.
    app.retries.insert(
        "s1".into(),
        RetryBanner {
            kind: "transient".into(),
            attempt: 3,
            max_attempts: 0,
            delay: std::time::Duration::from_secs(2),
            resume_at: std::time::Instant::now() + std::time::Duration::from_secs(2),
            reason: "connection reset".into(),
        },
    );
    app.handle_event(
        Event::Notification(eix_core::Notification::new(
            "turn.completed",
            serde_json::json!({
                "session_id": "s1",
                "turn_id": "t1",
                "cancelled": true,
                "error": null,
            }),
        )),
        &tx,
    );
    assert!(app.retries.is_empty(), "the turn ended");
}

#[test]
fn an_interrupted_turn_resumes_after_attach() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    let mut session = Session::new("s1", "one", "/tmp");
    session.status = SessionStatus::Paused;
    app.sessions = vec![session.clone()];
    app.pending_attach = Some(PendingAttach {
        session_id: "s1".into(),
        slot: AttachSlot::New,
    });
    let events = vec![
        SessionEvent::new(
            "s1",
            1,
            EventKind::UserMessage,
            serde_json::json!({"text": "do the thing"}),
        ),
        SessionEvent::new(
            "s1",
            2,
            EventKind::Error,
            serde_json::json!({
                "message": "daemon restarted while this turn was running",
                "interrupted": true,
            }),
        ),
    ];
    app.handle_event(
        Event::Attached(AttachResult {
            session,
            events,
            has_more: false,
            queued: Vec::new(),
            goal: None,
        }),
        &tx,
    );
    // The resume prompt is sent on the next tick, not while attaching.
    assert!(find_command(&mut rx, |command| matches!(command, Command::Submit { .. })).is_none());

    app.tick(&tx);
    let Some(Command::Submit {
        session_id, text, ..
    }) = find_command(&mut rx, |command| matches!(command, Command::Submit { .. }))
    else {
        panic!("interrupted turn did not resume");
    };
    assert_eq!(session_id, "s1");
    assert!(text.contains("Continue from where you left off"), "{text}");

    // One resume per run: a second tick must not submit again.
    app.tick(&tx);
    assert!(find_command(&mut rx, |command| matches!(command, Command::Submit { .. })).is_none());
}

#[test]
fn attached_daemon_queued_prompts_render_but_are_not_resubmitted() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    let mut session = Session::new("s1", "one", "/tmp");
    session.status = SessionStatus::Running;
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
            queued: vec!["later".into(), "then".into()],
            goal: None,
        }),
        &tx,
    );
    while rx.try_recv().is_ok() {}

    assert_eq!(app.queue_len("s1"), 2);
    let rendered = render_text(&mut app, 80, 24);
    assert!(rendered.contains("queued"), "{rendered}");
    assert!(rendered.contains("later"), "{rendered}");
    assert!(rendered.contains("then"), "{rendered}");

    // Reconnecting must not send prompts the daemon already owns.
    app.tick(&tx);
    while let Ok(command) = rx.try_recv() {
        assert!(!matches!(command, Command::Submit { .. }));
    }

    let event = SessionEvent::new(
        "s1",
        1,
        EventKind::UserMessage,
        serde_json::json!({"text": "later"}),
    );
    app.notification(
        eix_core::Notification::new("session.event", serde_json::to_value(event).unwrap()),
        &tx,
    );
    assert_eq!(app.queue_len("s1"), 1);
    assert_eq!(
        app.queues["s1"].first().map(|prompt| prompt.text.as_str()),
        Some("then")
    );
}

#[test]
fn startup_resumes_every_paused_session() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    let mut paused = Session::new("paused", "paused", "/tmp/eix-paused-workspace");
    paused.status = SessionStatus::Paused;
    let mut child = Session::new("child", "child", "/tmp/eix-paused-workspace");
    child.status = SessionStatus::Paused;
    child.origin = eix_core::SessionOrigin::Agent;
    let idle = Session::new("idle", "idle", "/tmp/eix-paused-workspace");

    app.handle_event(
        Event::Sessions(vec![paused, child, idle], Vec::new(), Vec::new()),
        &tx,
    );
    app.tick(&tx);
    let Some(Command::Submit {
        session_id, text, ..
    }) = find_command(&mut rx, |command| matches!(command, Command::Submit { .. }))
    else {
        panic!("paused session was not resumed");
    };
    assert_eq!(session_id, "paused");
    assert!(text.contains("Continue from where you left off"), "{text}");
    // Only the one paused user session is resumed.
    app.tick(&tx);
    assert!(find_command(&mut rx, |command| matches!(command, Command::Submit { .. })).is_none());
}

#[test]
fn attachments_take_rows_from_the_prompt_instead_of_growing_it() {
    assert_eq!(attachment_rows(&[]), 0);
    assert_eq!(attachment_rows(&["/tmp/paste-1.png".to_string()]), 1);

    // A full draft plus a strip still stops at the same twelve-row cap, so the
    // attachment never eats the transcript.
    assert_eq!(prompt_input_height_for_rows(40, 1_000, 0), 12);
    assert_eq!(prompt_input_height_for_rows(40, 1_000, 1), 12);
    assert_eq!(prompt_input_height_for_rows(40, 1_000, 3), 12);
    // The draft keeps its three rows even when the strip is tall.
    assert_eq!(prompt_input_height_for_rows(40, 1_000, 7), 12);
}

#[test]
fn attachment_label_lists_placeholders_without_file_names() {
    let dir = std::env::temp_dir().join(format!(
        "eix-strip-label-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("paste-1790.png");
    std::fs::write(&file, vec![0u8; 2_048]).unwrap();
    let path = file.to_string_lossy().into_owned();

    assert_eq!(attachment_label(&[], "", 40), "");
    // A draft with no placeholder lists the attachments as 1..N.
    let label = attachment_label(std::slice::from_ref(&path), "", 40);
    assert_eq!(label, "[image 1]");
    // No thumbnail, no file name, no size: the strip is a text placeholder.
    assert!(!label.contains("paste-1790.png"), "{label}");
    assert!(!label.contains("KiB"), "{label}");
    // With a placeholder in the draft the tag is that `[image N]`.
    let numbered = attachment_label(std::slice::from_ref(&path), "[image 1]", 40);
    assert_eq!(numbered, "[image 1]");
    // Several images are listed in order, one tag each.
    let many = attachment_label(&[path.clone(), path.clone()], "[image 1] [image 2]", 40);
    assert_eq!(many, "[image 1] [image 2]");
    // Tags are cut instead of running into the border.
    let narrow = attachment_label(std::slice::from_ref(&path), "", 12);
    assert!(narrow.chars().count() <= 12, "{narrow}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn attachment_label_follows_the_placeholders_left_in_the_draft() {
    let dir = std::env::temp_dir().join(format!(
        "eix-strip-number-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let first = dir.join("a.png").to_string_lossy().into_owned();
    let second = dir.join("b.png").to_string_lossy().into_owned();
    let two = vec![first.clone(), second.clone()];

    // `[image 1]` and `[image 2]` in the draft: both tags are listed.
    let label = attachment_label(&two, "[image 1] [image 2]", 60);
    assert_eq!(label, "[image 1] [image 2]");

    // Deleting `[image 1]` leaves only `[image 2]`: the strip must not claim
    // `[image 1]` any more.
    let label = attachment_label(&two, "keep [image 2]", 60);
    assert_eq!(label, "[image 2]");
    assert!(!label.contains("[image 1"), "{label}");

    // Deleting `[image 2]` instead leaves `[image 1]` and drops the count.
    let label = attachment_label(&two, "keep [image 1]", 60);
    assert_eq!(label, "[image 1]");
    assert!(!label.contains("/2]"), "{label}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn triple_escape_after_insert_aborts_a_busy_session() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    let mut session = Session::new("s1", "one", "/tmp");
    session.status = SessionStatus::Running;
    app.views.push(SessionView::new(session, Vec::new()));
    app.focused = 0;
    app.focus = Focus::Input;
    app.input.enter_insert();

    // One Esc leaves insert mode; the next three within the window abort.
    app.handle_input_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);
    assert_eq!(app.input.mode(), Mode::Normal);
    for _ in 0..3 {
        app.handle_input_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);
    }
    match rx.try_recv().expect("abort command") {
        Command::Abort(session_id) => assert_eq!(session_id, "s1"),
        _ => panic!("expected an abort command"),
    }
}

#[test]
fn status_bar_keeps_every_session_mode_aligned() {
    fn left(app: &App) -> String {
        app.status_bar_left()
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    let mut app = App::new(None);
    app.connected = true;
    app.views.push(SessionView::new(
        Session::new("s1", "one", "/tmp"),
        Vec::new(),
    ));
    app.focused = 0;
    app.views[0].session.model = Some("llmgate/deepseek/deepseek-v4.1-flash#high".into());
    app.models.push(ModelInfo {
        id: "llmgate/deepseek/deepseek-v4.1-flash".into(),
        api_model: Some("deepseek/deepseek-v4.1-flash".into()),
        name: "deepseek/deepseek-v4.1-flash".into(),
        provider: "llmgate".into(),
        default: false,
        variants: vec!["high".into()],
        input_cost: None,
        output_cost: None,
        context_tokens: None,
    });

    app.views[0].session.mode = SessionMode::Build;
    let reference = left(&app);
    assert_eq!(
        reference,
        " N · Build · □ · deepseek-v4.1-flash · llmgate · high"
    );
    let first_dot = reference.find('·').expect("separator");

    // Every label is padded to Build's width, so neither the total line
    // length nor the first separator moves when the mode changes.
    for mode in [SessionMode::Plan, SessionMode::Auto, SessionMode::Full] {
        app.views[0].session.mode = mode;
        let line = left(&app);
        assert_eq!(line.len(), reference.len(), "{mode:?}: {line}");
        assert_eq!(line.find('·'), Some(first_dot), "{mode:?}: {line}");
        assert_eq!(
            app.status_bar_left().spans[2].content.chars().count(),
            SESSION_MODE_WIDTH,
            "{mode:?}"
        );
    }
}

#[test]
fn status_bar_keeps_the_interrupt_policy_out_of_the_badge_row() {
    let mut app = App::new(None);
    app.connected = true;
    let mut session = Session::new("s1", "one", "/tmp");
    session.model = Some("llmgate/deepseek/deepseek-v4.1-flash#high".into());
    app.views.push(SessionView::new(session, Vec::new()));
    app.focused = 0;

    // `/interrupt` is opt-in: the status bar ends at the reasoning effort and
    // never gains a policy badge, whatever the session is set to.
    for policy in [
        InterruptPolicy::Focused,
        InterruptPolicy::Never,
        InterruptPolicy::Always,
    ] {
        app.views[0].session.interrupt = policy;
        let line = line_text(&app.status_bar_left());
        assert!(line.ends_with("high"), "{policy:?}: {line}");
        assert!(!line.contains("focused"), "{policy:?}: {line}");
        assert!(!line.contains("always"), "{policy:?}: {line}");
        assert!(!line.contains("never"), "{policy:?}: {line}");
    }
}

#[test]
fn a_finished_background_session_shows_an_orange_icon_until_viewed() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["a", "b"]);
    app.layout = PaneLayout::Tabby;
    app.focused = 0;
    app.notification(turn_completed("b", None, false), &tx);
    assert!(app.views[1].unread);

    let backend = ratatui::backend::TestBackend::new(80, 20);
    let mut terminal = ratatui::Terminal::new(backend).unwrap();
    terminal.draw(|frame| app.draw(frame)).unwrap();
    let icons: Vec<_> = terminal
        .backend()
        .buffer()
        .content
        .iter()
        .filter(|cell| cell.symbol() == "□")
        .map(|cell| cell.fg)
        .collect();
    let unseen = status_icon_color(SessionStatus::Idle, true, app.theme);
    let seen = status_icon_color(SessionStatus::Idle, false, app.theme);
    assert_ne!(unseen, seen, "the two states need distinct colours");
    assert!(
        icons.contains(&unseen),
        "the unseen finished session keeps the orange icon"
    );
    assert!(icons.contains(&seen), "the focused session's icon is green");

    // Looking at the pane marks the turn as seen, so the orange goes away.
    app.focus_pane(1);
    terminal.draw(|frame| app.draw(frame)).unwrap();
    assert!(
        terminal
            .backend()
            .buffer()
            .content
            .iter()
            .filter(|cell| cell.symbol() == "□")
            .all(|cell| cell.fg == composer_success(app.theme)),
        "viewing the finished session turns its icon green"
    );
}

#[test]
fn mode_feedback_stays_out_of_toasts() {
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("s1", "one", "/tmp"),
        Vec::new(),
    ));
    app.focused = 0;

    app.status = "mode: full".into();
    let text = render_text(&mut app, 80, 20);
    let bar = status_bar_row(&text);
    assert!(!bar.contains("mode: full"), "{bar}");
    assert!(
        !text
            .lines()
            .nth(1)
            .is_some_and(|line| line.contains("mode: full")),
        "{text}"
    );
    assert!(app.status_bar_middle().is_none());
    assert!(app.toasts.is_empty());

    app.integrations.insert(
        "s1".into(),
        IntegrationState {
            session_id: "s1".into(),
            status: IntegrationStatus::Merged,
            ..IntegrationState::default()
        },
    );
    app.status = "integration · merged".into();
    let text = render_text(&mut app, 80, 20);
    assert!(!text.contains("integration · merged"), "{text}");
    assert!(app.status_bar_middle().is_none());
    assert!(app.toasts.is_empty());
}

#[test]
fn config_reload_finishes_with_a_top_right_toast() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);

    app.handle_event(
        Event::ConfigReloaded {
            paths: vec!["/tmp/global.yaml".into(), "/tmp/project.yaml".into()],
            max_parallel_subagents: 8,
        },
        &tx,
    );

    assert_eq!(app.status, "config reloaded (2 layer(s))");
    assert_eq!(app.subagent_concurrency, 8);
    let toast = app.toasts.last().expect("reload toast");
    assert_eq!(toast.text, "config reloaded (2 layer(s))");
    assert_eq!(toast.tone, ToastTone::Success);

    let text = render_text(&mut app, 80, 20);
    assert!(
        text.lines()
            .nth(1)
            .is_some_and(|line| line.contains("config reloaded (2 layer(s))")),
        "{text}"
    );
}

#[test]
fn switching_a_manual_mode_to_build_restores_write_access() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    let mut session = Session::new("s1", "one", "/tmp");
    session.mode = SessionMode::Plan;
    session.agent = Some("reviewer".into());
    app.views.push(SessionView::new(session, Vec::new()));
    app.focused = 0;

    app.toggle_mode(&tx);

    assert_eq!(app.views[0].session.mode, SessionMode::Build);
    // The custom agent stays selected; mode is independent of the agent.
    assert_eq!(app.views[0].session.agent.as_deref(), Some("reviewer"));
    match rx.try_recv().expect("set build mode") {
        Command::SetMode { mode, .. } => assert_eq!(mode, SessionMode::Build),
        _ => panic!("unexpected command"),
    }
}

#[test]
fn tab_and_shift_tab_cycle_modes_but_never_switch_sessions() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1", "s2"]);
    app.focus = Focus::Transcript;

    app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE), &tx);
    assert_eq!(app.views[0].session.mode, SessionMode::Chat);
    match rx.try_recv().expect("set chat mode") {
        Command::SetMode {
            session_id, mode, ..
        } => {
            assert_eq!(session_id, "s1");
            assert_eq!(mode, SessionMode::Chat);
        }
        _ => panic!("unexpected command"),
    }

    app.handle_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT), &tx);
    assert_eq!(app.focused, 0, "Shift-Tab never switches sessions");
    assert_eq!(app.views[0].session.mode, SessionMode::Full);
    match rx.try_recv().expect("set full mode") {
        Command::SetMode {
            session_id, mode, ..
        } => {
            assert_eq!(session_id, "s1");
            assert_eq!(mode, SessionMode::Full);
        }
        _ => panic!("unexpected command"),
    }
}

#[test]
fn cleanup_deletes_a_created_session_that_was_never_used() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(session_pane("s1", "one"));
    app.handle_event(Event::Created(Session::new("s1", "one", "/tmp")), &tx);
    while rx.try_recv().is_ok() {}

    app.cleanup_empty_sessions(&tx);
    match rx.try_recv().expect("delete command") {
        Command::DeleteSessionIfEmpty { session_id } => assert_eq!(session_id, "s1"),
        _ => panic!("expected a conditional delete"),
    }
}

#[test]
fn a_new_session_with_typed_text_stays_in_the_workspace() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    app.handle_event(Event::Created(Session::new("s1", "one", "/tmp")), &tx);
    app.input_session = Some("s1".into());
    app.input.set_text("unsent draft");

    app.cleanup_empty_sessions(&tx);
    let active = app.workspace_state();
    assert_eq!(active.sessions, vec!["s1".to_string()]);
    assert_eq!(active.focused.as_deref(), Some("s1"));
}

#[test]
fn double_clicking_a_cancelled_prompt_restores_it_to_the_input() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    app.focused = 0;
    app.focus = Focus::Input;
    app.views[0].session.status = SessionStatus::Running;
    app.submitting = true;
    app.input.set_text("dropped");
    app.handle_input_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    app.abort(&tx);
    while rx.try_recv().is_ok() {}

    let _ = render_text(&mut app, 80, 24);
    app.views[0].ensure_text_lines();
    let line = app.views[0]
        .text_lines
        .iter()
        .position(|line| line.contains("cancelled"))
        .expect("cancelled prompt row");
    assert_eq!(app.views[0].queued_at(line), Some(0));
    let rect = app.pane_areas[0];
    let borders = pane_borders(&app.pane_areas, 0);
    let row =
        rect.y + u16::from(borders.contains(Borders::TOP)) + (line - app.views[0].scroll) as u16;
    let column = rect.x + u16::from(borders.contains(Borders::LEFT)) + 2;
    let click = |kind| MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    };

    app.handle_mouse(click(MouseEventKind::Down(MouseButton::Left)), &tx);
    app.handle_mouse(click(MouseEventKind::Up(MouseButton::Left)), &tx);
    app.handle_mouse(click(MouseEventKind::Down(MouseButton::Left)), &tx);
    app.handle_mouse(click(MouseEventKind::Up(MouseButton::Left)), &tx);

    assert_eq!(app.input.text(), "dropped");
    assert!(
        !app.queues.contains_key("s1"),
        "the cancelled row is removed after recall"
    );
    assert!(matches!(app.focus, Focus::Input));
    let mut saved = None;
    while let Ok(command) = rx.try_recv() {
        if let Command::DraftSet { session_id, text } = command {
            assert_eq!(session_id, "s1");
            saved = Some(text);
        }
    }
    assert_eq!(saved.as_deref(), Some("dropped"));
}

#[test]
fn double_clicking_a_queued_prompt_restores_it_to_the_input() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    app.focused = 0;
    app.focus = Focus::Input;
    app.views[0].session.status = SessionStatus::Running;
    app.submitting = true;
    app.input.set_text("draft to queue");
    app.handle_input_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    assert_eq!(app.queue_len("s1"), 1);
    while rx.try_recv().is_ok() {}

    let _ = render_text(&mut app, 80, 24);
    app.views[0].ensure_text_lines();
    let line = app.views[0]
        .text_lines
        .iter()
        .position(|line| line.contains("queued"))
        .expect("queued prompt row");
    assert_eq!(app.views[0].queued_at(line), Some(0));
    let rect = app.pane_areas[0];
    let borders = pane_borders(&app.pane_areas, 0);
    let row =
        rect.y + u16::from(borders.contains(Borders::TOP)) + (line - app.views[0].scroll) as u16;
    let column = rect.x + u16::from(borders.contains(Borders::LEFT)) + 2;
    let click = |kind| MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    };

    app.handle_mouse(click(MouseEventKind::Down(MouseButton::Left)), &tx);
    app.handle_mouse(click(MouseEventKind::Up(MouseButton::Left)), &tx);
    assert_eq!(app.queue_len("s1"), 1, "one click keeps the prompt queued");
    app.handle_mouse(click(MouseEventKind::Down(MouseButton::Left)), &tx);
    app.handle_mouse(click(MouseEventKind::Up(MouseButton::Left)), &tx);

    assert_eq!(
        app.queue_len("s1"),
        0,
        "the double click cancels the prompt"
    );
    assert_eq!(app.input.text(), "draft to queue");
    assert!(matches!(app.focus, Focus::Input));
    let mut saved = None;
    while let Ok(command) = rx.try_recv() {
        if let Command::DraftSet { session_id, text } = command {
            assert_eq!(session_id, "s1");
            saved = Some(text);
        }
    }
    assert_eq!(saved.as_deref(), Some("draft to queue"));
}

#[test]
fn tab_and_shift_tab_cycle_every_session_mode() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    app.focus = Focus::Transcript;

    // The default is Full; Tab walks forward through the full ring.
    assert_eq!(app.views[0].session.mode, SessionMode::Full);
    for expected in [
        SessionMode::Chat,
        SessionMode::Plan,
        SessionMode::Build,
        SessionMode::Auto,
        SessionMode::Full,
    ] {
        app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE), &tx);
        assert_eq!(app.views[0].session.mode, expected);
        match rx.try_recv().expect("set mode") {
            Command::SetMode { mode, .. } => assert_eq!(mode, expected),
            _ => panic!("unexpected command"),
        }
    }

    // Shift-Tab mirrors the ring: Full → Auto → Build → Plan → Chat → Full.
    // Terminals encode it as either BackTab or Shift+Tab; both must work.
    for (step, expected) in [
        SessionMode::Auto,
        SessionMode::Build,
        SessionMode::Plan,
        SessionMode::Chat,
        SessionMode::Full,
    ]
    .into_iter()
    .enumerate()
    {
        let key = if step % 2 == 0 {
            KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT)
        } else {
            KeyEvent::new(KeyCode::Tab, KeyModifiers::SHIFT)
        };
        app.handle_key(key, &tx);
        assert_eq!(app.views[0].session.mode, expected);
        match rx.try_recv().expect("set mode") {
            Command::SetMode { mode, .. } => assert_eq!(mode, expected),
            _ => panic!("unexpected command"),
        }
    }
}

#[test]
fn status_bar_keeps_workspace_metadata_when_narrow() {
    let mut app = App::new(None);
    let mut session = Session::new("s1", "one", "/tmp");
    session.model = Some("provider/a-very-long-model-name#high".into());
    app.views.push(SessionView::new(session, Vec::new()));
    app.focused = 0;
    app.connected = true;
    app.git_cwd = Some(std::path::PathBuf::from("/tmp"));
    app.git_branch = Some("main".into());

    let rendered = render_text(&mut app, 40, 20);
    let bar = status_bar_row(&rendered);
    assert!(bar.contains("/tmp · main"), "{bar}");
    assert!(bar.contains("Full  ·"), "{bar}");
    assert!(
        glyphs::width(bar) <= 40,
        "width={} {bar}",
        glyphs::width(bar)
    );
}

#[test]
fn status_feedback_uses_top_right_toasts() {
    let mut app = App::new(None);
    let mut session = Session::new("s1", "status test", "/tmp");
    session.model = Some("openai/gpt-5".into());
    app.views.push(SessionView::new(session, Vec::new()));
    app.focused = 0;
    app.focus = Focus::Input;
    app.connected = true;

    // Lifecycle chatter, progress, popup contents and successful command
    // feedback are already visible elsewhere; none of them become toasts.
    for hidden in [
        "attached",
        "connected to eixd 0.1.0",
        "idle",
        "running",
        "sending…",
        "sending queued prompt…",
        "retrying 2/5",
        "model: loading provider catalogs…",
        "approvals · Enter opens · y/n answer · Esc closes",
        "mode: full",
        "pane closed",
        "no tasks",
        "no MCP servers configured (see [mcp.servers])",
        "no branch matched",
        "3 model(s)",
        "inserted skill foo",
        "colorscheme preview · Enter apply · Esc cancel",
        "no images attached",
    ] {
        app.status = hidden.into();
        let text = render_text(&mut app, 80, 20);
        let bar = status_bar_row(&text);
        assert!(!bar.contains(hidden), "{hidden}: {bar}");
        assert!(
            !text
                .lines()
                .nth(1)
                .is_some_and(|line| line.contains(hidden)),
            "{hidden}: {text}"
        );
        assert!(app.toasts.is_empty(), "{hidden}");
    }
    assert!(!status_bar_row(&render_text(&mut app, 80, 20)).contains("status test"));

    app.status = "retrying 2/5".into();
    let text = render_text(&mut app, 80, 20);
    let bar = status_bar_row(&text);
    assert!(bar.contains("Full  ·"), "{bar}");
    assert!(!bar.contains("retrying 2/5"), "{bar}");
    assert!(bar.contains("gpt-5"), "{bar}");

    // The primary group is ordered Vim mode → agent mode → model →
    // provider → reasoning, and cwd stays pinned to the right edge.
    assert!(bar.trim_start().starts_with("N · Full  ·"), "{bar}");
    let vim_mode = bar.find('N').unwrap();
    let full = bar.find("Full").unwrap();
    let model = bar.find("gpt-5").unwrap();
    let provider = bar.find("openai").unwrap();
    let reasoning = bar.find("medium").unwrap();
    assert!(
        vim_mode < full && full < model && model < provider && provider < reasoning,
        "{bar}"
    );
    assert!(bar.trim_end().ends_with("/tmp"), "{bar}");
    assert!(app.status_bar_middle().is_none());

    // A failure with no other visible surface is worth one warning toast.
    app.status = "cannot close the last pane".into();
    let text = render_text(&mut app, 80, 20);
    assert!(
        text.lines()
            .nth(1)
            .is_some_and(|line| line.contains("cannot close the last pane")),
        "{text}"
    );
    assert!(
        !status_bar_row(&text).contains("cannot close the last pane"),
        "{text}"
    );
    assert_eq!(
        app.toasts.last().map(|toast| toast.tone),
        Some(ToastTone::Warning)
    );

    // The mode badge follows the active context, not the editor buffer.
    app.focus = Focus::Transcript;
    let text = render_text(&mut app, 80, 20);
    let bar = status_bar_row(&text);
    assert!(bar.trim_start().starts_with("N · Full  ·"), "{text}");
}

#[test]
fn warning_status_filter_is_narrow() {
    for status in [
        "cannot close the last pane",
        "no session",
        "no session to search",
        "no previous search",
        "no matches",
        "no earlier prompts in this session",
        "no pending approvals",
        "no queued prompts",
        "no queued prompt at that index",
        "no diff to review",
        "no hunks selected; press a to select all",
        "this approval has no file to open",
        "no integration state yet",
        "reasoning: no model",
        "that session is no longer listed",
        "session 3 is not open",
        "process is not running",
        "approval was stale; the daemon is still waiting",
        "editor: permission denied",
        "usage: :r!<shell command>",
        "dropped 3 notifications",
        "wait for the running turn before sending images",
        "patch conflict: go/main.go",
        "queue index out of range",
    ] {
        assert!(status_needs_warning(status), "{status}");
    }

    for status in [
        "sending…",
        "upstream error · retrying 2/5 in 1.5s: 500",
        "rate limited · retrying 1/5 in 4.0s",
        "model: loading provider catalogs…",
        "approvals · Enter opens · y/n answer · Esc closes",
        "mode → Build",
        "pane closed",
        "session created",
        "draft saved",
        "no tasks",
        "no MCP servers configured (see [mcp.servers])",
        "no branch matched",
        "no images attached",
        "no changes",
        "3 model(s)",
        "inserted skill foo",
        "colorscheme preview · Enter apply · Esc cancel",
        "patch applied: go/main.go",
        "process abcd1234 exited (0)",
        "sub-agent finished",
        "session is already open",
    ] {
        assert!(!status_needs_warning(status), "{status}");
    }
}

#[test]
fn attention_alerts_render_top_right_without_moving_the_statusline() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    let mut session = Session::new("s1", "status test", "/tmp");
    session.model = Some("openai/gpt-5".into());
    app.views.push(SessionView::new(session, Vec::new()));
    app.views.push(SessionView::new(
        Session::new("s2", "worker", "/tmp"),
        Vec::new(),
    ));
    app.focused = 0;
    app.focus = Focus::Input;
    app.connected = true;
    app.status = "retrying 2/5".into();

    app.handle_event(
        Event::Notification(eix_core::Notification::new(
            "session.attention",
            serde_json::json!({"session_id": "s2", "status": "awaiting_approval"}),
        )),
        &tx,
    );

    let text = render_text(&mut app, 80, 20);
    assert!(
        text.lines()
            .nth(1)
            .is_some_and(|line| line.contains("worker · awaiting_approval in pane 2")),
        "{text}"
    );
    let bar = status_bar_row(&text);
    assert!(!bar.contains("worker · awaiting_approval"), "{bar}");
    assert!(!bar.contains("retrying 2/5"), "{bar}");
    assert!(bar.contains("gpt-5"), "{bar}");
    assert_eq!(
        app.toasts.last().map(|toast| toast.tone),
        Some(ToastTone::Warning)
    );

    // Expiry removes the notice without replaying the alert or moving the
    // persistent statusline metadata.
    app.toasts.last_mut().expect("attention toast").expires_at =
        Instant::now() - Duration::from_millis(1);
    let text = render_text(&mut app, 80, 20);
    assert!(!text.contains("worker · awaiting_approval"), "{text}");
    let bar = status_bar_row(&text);
    assert!(bar.contains("gpt-5"), "{bar}");
}

#[test]
fn rewind_rejects_unknown_checkpoints_and_scopes() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = command_app_with_turns();
    assert!(app.handle_command_text("/rewind 99", &tx, true));
    assert!(app.error.is_some());
    assert!(!drain_commands(&mut rx)
        .iter()
        .any(|command| matches!(command, Command::Rewind { .. })));

    app.error = None;
    assert!(app.handle_command_text("/rewind 1 sideways", &tx, true));
    assert!(app.error.is_some());
    assert!(!drain_commands(&mut rx)
        .iter()
        .any(|command| matches!(command, Command::Rewind { .. })));
}

#[test]
fn delete_removes_the_session_without_a_second_confirmation() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = command_app_with_turns();
    assert!(app.handle_command_text("/delete", &tx, true));

    let sent = drain_commands(&mut rx);
    assert!(sent.iter().any(|command| matches!(
        command,
        Command::DeleteSession { session_id } if session_id == "s1"
    )));
    assert_eq!(app.status, "deleting…");
}

#[test]
fn user_message_actions_fork_and_rewind_at_the_clicked_turn() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = command_app_with_turns();
    render_text(&mut app, 80, 30);
    app.views[0].ensure_text_lines();
    let request_line = app.views[0]
        .text_lines
        .iter()
        .position(|text| text.contains("third request"))
        .expect("rendered request");

    // Fork opens the new pane without touching the original conversation.
    click_transcript_line(&mut app, request_line, &tx);
    app.picker.as_mut().unwrap().selected = 2;
    app.picker_enter(PickerKind::MessageActions, &tx);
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

    // `revert` runs immediately for the clicked turn: the message action
    // already identified the target, so no confirmation picker is shown.
    click_transcript_line(&mut app, request_line, &tx);
    app.picker.as_mut().unwrap().selected = 0;
    app.picker_enter(PickerKind::MessageActions, &tx);
    assert!(drain_commands(&mut rx).iter().any(|command| matches!(
        command,
        Command::Revert {
            session_id,
            at_seq: 5,
            allow_commit_window: false,
        } if session_id == "s1"
    )));
    assert!(app.picker.is_none());

    // Rewind hides the message and everything after it, and restores files.
    click_transcript_line(&mut app, request_line, &tx);
    app.picker.as_mut().unwrap().selected = 1;
    app.picker_enter(PickerKind::MessageActions, &tx);
    assert!(drain_commands(&mut rx).iter().any(|command| matches!(
        command,
        Command::Rewind {
            session_id,
            at_seq: 5,
            scope: eix_core::RewindScope::Both,
        } if session_id == "s1"
    )));
}

#[test]
fn fork_with_a_name_still_forks_everything() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = command_app_with_turns();
    assert!(app.handle_command_text("/fork feature", &tx, true));
    assert!(app.picker.is_none());
    assert!(drain_commands(&mut rx).iter().any(|command| matches!(
        command,
        Command::Fork {
            at_seq: None,
            name: Some(name),
            ..
        } if name == "feature"
    )));
}

#[test]
fn the_queued_fingerprint_tracks_only_real_changes() {
    let prompt = |text: &str, cancelled: bool| crate::tui::transcript::QueuedPrompt {
        text: text.to_string(),
        cancelled,
        accepted: false,
    };

    // Same content, separately built: the tail key must not churn.
    let first = vec![prompt("a", false), prompt("bb", false)];
    let second = vec![prompt("a", false), prompt("bb", false)];
    assert_eq!(
        queued_fingerprint(&first),
        queued_fingerprint(&second),
        "identical queues must compare equal"
    );

    // Appending changes the fingerprint, so the tail re-renders.
    let mut grown = first.clone();
    grown.push(prompt("ccc", false));
    assert_ne!(queued_fingerprint(&first), queued_fingerprint(&grown));

    // A cancel strikes a prompt through in place; the count catches it even
    // though the queue is the same length.
    let mut cancelled = first.clone();
    cancelled[0].cancelled = true;
    assert_ne!(queued_fingerprint(&first), queued_fingerprint(&cancelled));

    // An empty queue has its own identity and never equals a non-empty one.
    assert_eq!(queued_fingerprint(&[]), (0, 0, 0));
    assert_ne!(queued_fingerprint(&[]), queued_fingerprint(&first));
}

#[test]
fn an_unchanged_queue_does_not_rebuild_the_tail() {
    let mut app = app_with_panes(&["s1"]);
    app.views[0].session.status = SessionStatus::Running;
    let queued = vec![crate::tui::transcript::QueuedPrompt {
        text: "later".into(),
        cancelled: false,
        accepted: false,
    }];

    app.views[0].ensure_tail(40, 10, app.theme, 0, &queued, None);
    let first = app.views[0].tail.lines.len();

    // Same inputs, borrowed slice rebuilt from the same source: the cache key
    // matches, so `ensure_tail` returns before re-rendering.
    let again = vec![crate::tui::transcript::QueuedPrompt {
        text: "later".into(),
        cancelled: false,
        accepted: false,
    }];
    app.views[0].ensure_tail(40, 10, app.theme, 0, &again, None);
    assert_eq!(
        app.views[0].tail.lines.len(),
        first,
        "an unchanged queue must not grow the tail"
    );
}

#[test]
fn a_lagged_stream_requests_only_the_missing_events() {
    let mut app = app_with_panes(&["s1"]);
    app.views[0].events.push(eix_core::Event::new(
        "s1",
        7,
        EventKind::UserMessage,
        serde_json::json!({ "text": "hi" }),
    ));
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    app.notification(
        eix_core::Notification::new("stream.lagged", serde_json::json!({ "skipped": 3 })),
        &tx,
    );
    assert!(matches!(
        rx.try_recv(),
        Ok(Command::Resync {
            session_id,
            after_seq,
        }) if session_id == "s1" && after_seq == 7
    ));
    assert!(app.status.contains("resyncing"), "{}", app.status);
}

#[test]
fn a_resync_appends_only_new_events() {
    let mut app = app_with_panes(&["s1"]);
    app.views[0].events.push(eix_core::Event::new(
        "s1",
        2,
        EventKind::UserMessage,
        serde_json::json!({ "text": "old" }),
    ));
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    app.handle_event(
        Event::Resynced {
            session_id: "s1".into(),
            events: vec![
                eix_core::Event::new(
                    "s1",
                    2,
                    EventKind::UserMessage,
                    serde_json::json!({ "text": "old" }),
                ),
                eix_core::Event::new(
                    "s1",
                    3,
                    EventKind::UserMessage,
                    serde_json::json!({ "text": "new" }),
                ),
            ],
        },
        &tx,
    );
    let seqs: Vec<u64> = app.views[0].events.iter().map(|event| event.seq).collect();
    assert_eq!(seqs, vec![2, 3]);
}

#[test]
fn a_staged_memory_note_can_be_kept_or_discarded() {
    let mut app = app_with_panes(&["s1"]);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    app.notification(
        eix_core::Notification::new(
            "memory.suggested",
            serde_json::json!({
                "session_id": "s1",
                "text": "build needs a warm cache",
                "source": "reviewer",
            }),
        ),
        &tx,
    );
    assert!(app.memory_suggestion.is_some());

    app.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE), &tx);
    assert!(app.memory_suggestion.is_none());
    assert!(matches!(
        rx.try_recv(),
        Ok(Command::MemoryAccept { session_id, text })
            if session_id == "s1" && text == "build needs a warm cache"
    ));

    app.notification(
        eix_core::Notification::new(
            "memory.suggested",
            serde_json::json!({ "session_id": "s1", "text": "flaky test" }),
        ),
        &tx,
    );
    app.handle_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE), &tx);
    assert!(app.memory_suggestion.is_none());
    assert!(rx.try_recv().is_err());
}

#[test]
fn a_slow_hook_is_revealed_after_a_delay_and_removed_when_silent() {
    use std::time::{Duration, Instant};

    let mut app = app_with_panes(&["s1"]);
    app.views[0].session.status = eix_core::SessionStatus::Running;
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    app.notification(
        eix_core::Notification::new(
            "hook.started",
            serde_json::json!({
                "session_id": "s1",
                "hook_id": "hook-1",
                "plugin": "config-hook:0",
                "point": "turn.start",
            }),
        ),
        &tx,
    );
    app.views[0].ensure_tail(80, 20, app.theme, 0, &[], None);
    let fresh: String = app.views[0]
        .tail
        .lines
        .iter()
        .map(line_text)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !fresh.contains("hook running"),
        "a just-started hook must stay hidden: {fresh}"
    );

    app.views[0].live_hooks[0].started = Instant::now() - Duration::from_secs(1);
    app.views[0].ensure_tail(80, 20, app.theme, 0, &[], None);
    let slow: String = app.views[0]
        .tail
        .lines
        .iter()
        .map(line_text)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        slow.contains("config-hook:0")
            && slow.contains("turn.start")
            && slow.contains("hook running"),
        "a slow hook should be revealed: {slow}"
    );

    app.notification(
        eix_core::Notification::new(
            "hook.finished",
            serde_json::json!({
                "session_id": "s1",
                "hook_id": "hook-1",
                "plugin": "config-hook:0",
                "point": "turn.start",
                "ok": true,
            }),
        ),
        &tx,
    );
    app.views[0].ensure_tail(80, 20, app.theme, 0, &[], None);
    let done: String = app.views[0]
        .tail
        .lines
        .iter()
        .map(line_text)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !done.contains("hook running"),
        "silent success clears live row: {done}"
    );
    assert!(
        app.views[0].events.is_empty(),
        "silent success is not persisted"
    );
}

#[test]
fn hook_output_and_failure_events_render_in_the_transcript() {
    let mut app = app_with_panes(&["s1"]);
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    app.notification(
        eix_core::Notification::new(
            "session.event",
            SessionEvent::new(
                "s1",
                1,
                EventKind::HookRun,
                serde_json::json!({
                    "hook_id": "hook-1",
                    "plugin": "config-hook:0",
                    "point": "turn.start",
                    "ok": true,
                    "output": "looked at repo",
                    "duration_ms": 12,
                }),
            ),
        ),
        &tx,
    );
    app.notification(
        eix_core::Notification::new(
            "session.event",
            SessionEvent::new(
                "s1",
                2,
                EventKind::HookRun,
                serde_json::json!({
                    "hook_id": "hook-2",
                    "plugin": "config-hook:1",
                    "point": "tool.before",
                    "ok": false,
                    "error": "boom",
                    "duration_ms": 5,
                }),
            ),
        ),
        &tx,
    );
    let rendered = render_text(&mut app, 100, 24);
    assert!(rendered.contains("looked at repo"), "{rendered}");
    assert!(rendered.contains("boom"), "{rendered}");
}

#[test]
fn turn_metrics_attach_a_completion_summary_to_the_final_answer() {
    let mut app = app_with_panes(&["s1"]);
    app.focused = 0;
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();

    app.notification(
        eix_core::Notification::new(
            "session.event",
            SessionEvent::new(
                "s1",
                1,
                EventKind::AssistantMessage,
                serde_json::json!({
                    "text": "finished the answer",
                    "model": "m",
                    "cancelled": false,
                    "phase": "final_answer",
                }),
            ),
        ),
        &tx,
    );
    let before = render_text(&mut app, 80, 20);
    assert!(before.contains("finished the answer"), "{before}");
    assert!(!before.contains("Worked for"), "{before}");

    app.notification(
        eix_core::Notification::new(
            "turn.metrics",
            serde_json::json!({
                "session_id": "s1",
                "turn_id": "t1",
                "rounds": 2,
                "tool_calls": 3,
                "tokens": 1500,
                "duration_ms": 1500,
            }),
        ),
        &tx,
    );
    app.notification(
        eix_core::Notification::new(
            "turn.completed",
            serde_json::json!({
                "session_id": "s1",
                "turn_id": "t1",
                "cancelled": false,
                "error": null,
                "cost": 0.012,
                "duration_ms": 1500,
                "rounds": 2,
            }),
        ),
        &tx,
    );
    let after = render_text(&mut app, 80, 20);
    assert!(after.contains("Worked for 1.5s"), "{after}");
    assert!(after.contains("2 rounds"), "{after}");
    assert!(after.contains("3 tool calls"), "{after}");
    assert!(after.contains("1.5k tokens"), "{after}");
    assert!(after.contains("$0.0120"), "{after}");
}

#[test]
fn composer_strip_shows_text_placeholders_only() {
    let dir = std::env::temp_dir().join(format!(
        "eix-composer-strip-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let first = dir.join("first.png");
    let second = dir.join("second.png");
    std::fs::write(&first, vec![0u8; 2048]).unwrap();
    std::fs::write(&second, vec![0u8; 4096]).unwrap();
    let one = first.to_string_lossy().into_owned();
    let two = second.to_string_lossy().into_owned();

    let mut app = App::new(None);
    app.views.push(session_pane("s1", "one"));
    app.focused = 0;
    app.focus = Focus::Input;
    app.input.enter_insert();

    // No attachments: the composer has no strip at all.
    let plain = render_text(&mut app, 80, 24);
    assert!(!plain.contains("[image 1]"), "{plain}");

    // One image: exactly one text placeholder and no file name / size.
    app.pending_images = vec![one.clone()];
    app.input.set_text("[image 1]");
    let single = render_text(&mut app, 80, 24);
    assert!(single.contains("[image 1]"), "{single}");
    assert!(!single.contains("first.png"), "{single}");
    assert!(!single.contains("2.0 KiB"), "{single}");

    // Two images: both tags, in order.
    app.pending_images = vec![one.clone(), two.clone()];
    app.input.set_text("[image 1] [image 2]");
    let double = render_text(&mut app, 80, 24);
    assert!(double.contains("[image 1] [image 2]"), "{double}");
    assert!(!double.contains("first.png"), "{double}");
    assert!(!double.contains("second.png"), "{double}");

    // Deleting the first placeholder drops only its tag from the strip.
    app.input.set_text("keep [image 2]");
    let after_delete = render_text(&mut app, 80, 24);
    assert!(after_delete.contains("keep [image 2]"), "{after_delete}");
    assert!(!after_delete.contains("[image 1]"), "{after_delete}");

    // No attachments and no placeholders: no strip.
    app.pending_images.clear();
    app.input.set_text("plain text");
    let cleared = render_text(&mut app, 80, 24);
    assert!(!cleared.contains("[image 1]"), "{cleared}");
    let _ = std::fs::remove_dir_all(&dir);
}
