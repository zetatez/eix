//! Git window and worktree actions.

#![allow(clippy::needless_raw_string_hashes)]

use super::super::*;
use super::*;

#[test]
fn ctrl_g_opens_the_git_window_while_leader_o_opens_sessions() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("s1", "one", "/tmp"),
        Vec::new(),
    ));
    app.focused = 0;

    app.handle_key(
        KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL),
        &tx,
    );
    assert!(
        app.git_changes.enabled,
        "Ctrl-g opens the git window, not the old picker"
    );
    assert!(app.picker.is_none());
    app.toggle_git_changes();

    app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
    app.handle_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::NONE), &tx);
    let picker = app.picker.as_ref().expect("session picker");
    assert_eq!(picker.kind, PickerKind::Sessions);
}

#[test]
fn session_picker_hides_subagents_and_marks_worktrees_before_ids() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    let mut worktree = Session::new("s2", "worktree", "/tmp/wt");
    worktree.worktree = Some(std::path::PathBuf::from("/tmp/wt"));
    let mut child = Session::new("s3", "child", "/tmp");
    child.origin = eix_core::SessionOrigin::Agent;
    child.parent_id = Some("s1".into());
    app.sessions = vec![Session::new("s1", "normal", "/tmp"), worktree, child];

    app.open_picker(PickerKind::Sessions, &tx);
    let filtered = app.picker_filtered();
    assert_eq!(filtered, vec![0, 1]);
    assert_eq!(app.picker.as_ref().unwrap().selected, 0);

    // Searching goes through the same agent filter.
    app.picker.as_mut().unwrap().query = "child".into();
    assert!(app.filtered_sessions().is_empty());
    app.picker.as_mut().unwrap().query = "worktree".into();
    assert_eq!(app.filtered_sessions(), vec![1]);
    app.picker.as_mut().unwrap().query.clear();

    let rendered = render_text(&mut app, 120, 30);
    assert!(!rendered.contains("child"), "{rendered}");
    assert!(!rendered.contains('↳'), "{rendered}");
    let row = rendered
        .lines()
        .find(|line| line.contains("worktree"))
        .unwrap_or_else(|| panic!("worktree row missing: {rendered}"));
    let name = row.find("worktree").expect("name");
    let marker = row.find('⑂').expect("worktree marker");
    let id = row.find("s2").expect("session id");
    assert!(name < marker && marker < id, "{row:?}");
}

#[test]
fn new_worktree_moves_the_focused_session_and_warns_when_it_already_has_one() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("s1", "one", "/tmp"),
        Vec::new(),
    ));
    app.focused = 0;

    app.run_action("new-worktree", &tx);
    match rx.try_recv().expect("worktree command") {
        Command::CreateWorktree { session_id, name } => {
            assert_eq!(session_id, "s1");
            assert!(name.is_none());
        }
        _ => panic!("expected a worktree command"),
    }

    let mut moved = app.views[0].session.clone();
    moved.worktree = Some("/tmp/.worktrees/one".into());
    app.handle_event(Event::Updated(moved), &tx);

    app.run_action("new-worktree", &tx);
    assert!(
        rx.try_recv().is_err(),
        "an existing worktree must not create another one"
    );
    assert_eq!(app.status, "this session already has a worktree");
}

#[test]
fn new_session_reuses_the_focused_worktree_without_creating_one() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    let mut session = Session::new("s1", "one", "/tmp/repo/.worktrees/feat/src");
    session.worktree = Some("/tmp/repo/.worktrees/feat".into());
    app.views.push(SessionView::new(session, Vec::new()));
    app.focused = 0;

    app.new_session(&tx);
    match rx.try_recv().expect("create command") {
        Command::Create {
            worktree,
            cwd,
            name,
            ..
        } => {
            assert_eq!(worktree, Some(false), "must never create a second worktree");
            assert_eq!(
                cwd,
                Some(std::path::PathBuf::from("/tmp/repo/.worktrees/feat/src"))
            );
            assert_eq!(name, None);
        }
        _ => panic!("expected a create command"),
    }
    assert!(!app.commands.iter().any(|spec| spec.name == "new-shared"));
    assert!(app.handle_command_text("/new-shared", &tx, false));
    assert!(app
        .error
        .as_deref()
        .is_some_and(|error| error.contains("unknown command /new-shared")));
}

#[test]
fn status_bar_shows_git_branch_without_worktree_badge() {
    let mut app = App::new(None);
    let cwd = std::path::PathBuf::from("/tmp/eix-repo");
    let mut session = Session::new("s1", "one", cwd.clone());
    session.worktree = Some(cwd.join(".worktrees/feat"));
    app.views.push(SessionView::new(session, Vec::new()));
    app.focused = 0;
    app.git_cwd = Some(cwd);
    app.git_branch = Some("eix/feat".into());
    app.git_checked = Some(Instant::now());

    let workspace = app.status_bar_workspace().expect("workspace");
    let workspace = line_text(&workspace);
    assert!(workspace.contains("eix-repo"), "{workspace}");
    assert!(workspace.contains("eix/feat"), "{workspace}");
    assert!(
        app.status_bar_middle().is_none(),
        "a worktree badge should not occupy the status line"
    );

    // A cached branch for another cwd must not leak into this session.
    app.git_cwd = Some(std::path::PathBuf::from("/tmp/other"));
    let workspace = app.status_bar_workspace().expect("workspace");
    let workspace = line_text(&workspace);
    assert!(!workspace.contains("eix/feat"), "{workspace}");
}
