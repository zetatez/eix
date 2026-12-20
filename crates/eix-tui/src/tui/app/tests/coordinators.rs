//! `Space p`: search the project coordinators, preview one and open it.

#![allow(clippy::needless_raw_string_hashes)]

use super::*;

fn project(id: &str, name: &str, coordinator: Option<&str>) -> eix_core::Project {
    eix_core::Project {
        id: id.into(),
        root: format!("/tmp/{id}"),
        kind: "dir".into(),
        name: name.into(),
        coordinator_id: coordinator.map(str::to_string),
        created_at: 0,
        updated_at: 0,
    }
}

fn coordinator(id: &str, project_id: &str) -> Session {
    let mut session = Session::new(
        id,
        format!("coordinator · {project_id}"),
        format!("/tmp/{project_id}"),
    );
    session.project_id = Some(project_id.into());
    session.role = eix_core::ProjectRole::Coordinator;
    session
}

fn task(
    project_id: &str,
    title: &str,
    state: eix_core::TaskState,
    created_at: i64,
) -> eix_core::Task {
    eix_core::Task {
        id: format!("{project_id}-{created_at}"),
        project_id: project_id.into(),
        title: title.into(),
        body: String::new(),
        state,
        mode: eix_core::SessionMode::Build,
        mode_source: eix_core::ModeSource::Default,
        resumes: 0,
        resume_note: None,
        session_id: None,
        turn_id: None,
        write_set: Vec::new(),
        read_set: Vec::new(),
        read_only: true,
        conflict_group: None,
        priority: 0,
        auto_dispatch: false,
        attempts: 0,
        excluded_sessions: Vec::new(),
        result_summary: None,
        blocked_reason: None,
        commands: Vec::new(),
        depends_on: Vec::new(),
        created_at,
        started_at: None,
        finished_at: None,
    }
}

/// Two projects with a coordinator each, plus one that has none.
fn app_with_coordinators() -> App {
    let mut app = App::new(None);
    app.projects = vec![
        project("prj_eix", "eix", Some("coord-eix-1")),
        project("prj_notes", "notes", Some("coord-not-1")),
        project("prj_new", "fresh", None),
    ];
    app.sessions = vec![
        coordinator("coord-eix-1", "prj_eix"),
        coordinator("coord-not-1", "prj_notes"),
    ];
    // No pane is open for the coordinators: opening one must be observable.
    app.views.push(SessionView::new(
        Session::new("s1", "one", "/tmp"),
        Vec::new(),
    ));
    app.focused = 0;
    app.connected = true;
    app
}

fn open_via_leader(app: &mut App, tx: &UnboundedSender<Command>) {
    app.focus = Focus::Transcript;
    app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), tx);
    app.handle_key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::NONE), tx);
}

fn rows(app: &App) -> Vec<(String, String)> {
    app.picker
        .as_ref()
        .map(|picker| {
            picker
                .items
                .iter()
                .map(|item| (item.label.clone(), item.detail.clone().unwrap_or_default()))
                .collect()
        })
        .unwrap_or_default()
}

fn screen(app: &mut App) -> String {
    let backend = ratatui::backend::TestBackend::new(100, 30);
    let mut terminal = ratatui::Terminal::new(backend).unwrap();
    terminal.draw(|frame| app.draw(frame)).unwrap();
    let buffer = terminal.backend().buffer();
    (0..buffer.area.height)
        .map(|y| {
            (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn leader_p_opens_the_coordinator_picker() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_coordinators();

    // Closed before the chord: a bare `p` must not open anything.
    app.handle_key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::NONE), &tx);
    assert!(app.picker.is_none(), "bare p opened the picker");

    open_via_leader(&mut app, &tx);

    assert_eq!(
        app.picker.as_ref().map(|picker| picker.kind),
        Some(PickerKind::Coordinators),
        "leader p must open the coordinator picker"
    );
    // One row per project, by project name, each naming its coordinator's
    // abbreviated id and live state.
    let rows = rows(&app);
    let labels: Vec<&str> = rows.iter().map(|(label, _)| label.as_str()).collect();
    assert_eq!(labels, ["eix", "fresh", "notes"]);
    assert!(
        rows[0].1.contains("coord-ei") && rows[0].1.contains("idle"),
        "the row names the coordinator and its state: {}",
        rows[0].1
    );
    assert!(
        rows[1].1.contains("no coordinator yet"),
        "a project without one says so: {}",
        rows[1].1
    );
}

#[test]
fn a_query_filters_coordinator_rows_case_insensitively() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_coordinators();
    open_via_leader(&mut app, &tx);

    for ch in "NOT".chars() {
        app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE), &tx);
    }
    let labels: Vec<String> = app
        .picker_filtered()
        .into_iter()
        .filter_map(|index| {
            app.picker
                .as_ref()?
                .items
                .get(index)
                .map(|item| item.label.clone())
        })
        .collect();
    assert_eq!(
        labels,
        ["notes"],
        "the query filters rows, case-insensitively"
    );

    // Backspace edits the query in place instead of closing the picker.
    app.handle_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE), &tx);
    assert_eq!(
        app.picker.as_ref().map(|picker| picker.query.as_str()),
        Some("NO")
    );

    for ch in "zzz".chars() {
        app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE), &tx);
    }
    assert!(app.picker_filtered().is_empty(), "no row matches zzz");
    assert!(
        screen(&mut app).contains("no matches"),
        "a non-matching query shows the empty state"
    );
}

#[test]
fn esc_closes_the_coordinator_picker_without_touching_the_view() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_coordinators();
    app.focus = Focus::Transcript;
    app.selected = 0;
    let before: Vec<String> = view_order(&app).into_iter().map(str::to_string).collect();

    open_via_leader(&mut app, &tx);
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);

    assert!(app.picker.is_none(), "Esc closes the picker");
    let after: Vec<String> = view_order(&app).into_iter().map(str::to_string).collect();
    assert_eq!(after, before, "Esc opened or closed a pane");
    assert!(matches!(app.focus, Focus::Transcript), "Esc moved focus");
    assert_eq!(app.focused, 0);
    assert!(app.pending_attach.is_none(), "Esc attached something");
    assert_eq!(app.input.text(), "", "Esc typed into the prompt");
    assert_eq!(app.input.mode(), Mode::Normal);
}

#[test]
fn enter_opens_the_highlighted_coordinator() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_coordinators();
    open_via_leader(&mut app, &tx);

    // Rows are ordered by project name, so the first row is `eix`.
    while rx.try_recv().is_ok() {
        // Opening the picker asked for each project's board first.
    }
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    assert!(app.picker.is_none(), "Enter closes the picker");
    assert_eq!(
        app.pending_attach
            .as_ref()
            .map(|pending| pending.session_id.as_str()),
        Some("coord-eix-1"),
        "Enter opens the highlighted coordinator"
    );
    assert!(
        matches!(
            rx.try_recv(),
            Ok(Command::Attach(id)) if id == "coord-eix-1"
        ),
        "the pane attaches to the coordinator session"
    );
}

#[test]
fn enter_on_a_project_without_a_coordinator_creates_one_through_the_existing_path() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_coordinators();
    open_via_leader(&mut app, &tx);

    // The second row ("fresh") has no coordinator yet.
    app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), &tx);
    while rx.try_recv().is_ok() {
        // The picker's own `task.list` requests come first.
    }
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    assert!(
        matches!(
            rx.try_recv(),
            Ok(Command::EnsureCoordinator { project_id }) if project_id == "prj_new"
        ),
        "a missing coordinator goes through project.coordinator, not a new-session path"
    );
    assert!(
        app.status.contains("creating a coordinator"),
        "{}",
        app.status
    );

    // The daemon's answer is the coordinator: it is cached and opened.
    let created = coordinator("coord-new", "prj_new");
    app.handle_event(
        Event::Coordinator(eix_core::ProjectCoordinatorResult {
            project: project("prj_new", "fresh", Some("coord-new")),
            session: created,
        }),
        &tx,
    );
    assert_eq!(
        app.pending_attach
            .as_ref()
            .map(|pending| pending.session_id.as_str()),
        Some("coord-new")
    );
    assert!(
        app.projects.iter().any(|project| project.id == "prj_new"
            && project.coordinator_id.as_deref() == Some("coord-new")),
        "the project now points at its coordinator"
    );
}

#[test]
fn an_empty_project_list_says_so_and_opens_nothing() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("s1", "one", "/tmp"),
        Vec::new(),
    ));
    app.focused = 0;

    open_via_leader(&mut app, &tx);

    assert!(app.picker.is_none(), "nothing to pick from");
    assert!(
        app.status.contains("no projects"),
        "the empty state names the reason: {}",
        app.status
    );
}

#[test]
fn the_preview_shows_the_selected_projects_board_counts() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_coordinators();
    open_via_leader(&mut app, &tx);

    // Both boards arrive from `task.list`, the same request the tasks picker
    // uses; the preview reads them from the cached board.
    app.handle_event(
        Event::Tasks(eix_core::TaskList {
            project_id: "prj_eix".into(),
            tasks: vec![
                task("prj_eix", "queued one", eix_core::TaskState::Queued, 1),
                task("prj_eix", "running one", eix_core::TaskState::Running, 2),
                task("prj_eix", "done one", eix_core::TaskState::Done, 3),
                task("prj_eix", "failed one", eix_core::TaskState::Failed, 4),
                task(
                    "prj_eix",
                    "cancelled one",
                    eix_core::TaskState::Cancelled,
                    5,
                ),
            ],
            leases: Vec::new(),
        }),
        &tx,
    );
    app.handle_event(
        Event::Tasks(eix_core::TaskList {
            project_id: "prj_notes".into(),
            tasks: vec![task(
                "prj_notes",
                "write docs",
                eix_core::TaskState::Queued,
                9,
            )],
            leases: Vec::new(),
        }),
        &tx,
    );

    let filtered = app.picker_filtered();
    let lines = app.picker_preview_lines(&filtered, usize::MAX).join("\n");
    assert!(
        lines.contains("5 · 1 queued · 1 running · 1 done · 1 failed · 1 cancelled"),
        "the highlighted row's counts: {lines}"
    );
    assert!(
        lines.contains("latest       cancelled one [cancelled]"),
        "the newest task and its state: {lines}"
    );

    // Moving to the next project swaps the preview with it.
    app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), &tx);
    app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), &tx);
    let filtered = app.picker_filtered();
    let lines = app.picker_preview_lines(&filtered, usize::MAX).join("\n");
    assert!(
        lines.contains("1 · 1 queued · 0 running · 0 done · 0 failed · 0 cancelled"),
        "the next row's counts: {lines}"
    );
    assert!(
        lines.contains("latest       write docs [queued]"),
        "{lines}"
    );
}

#[test]
fn a_closed_picker_leaves_leader_chords_and_editor_keys_alone() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_coordinators();
    app.focus = Focus::Transcript;

    // Every other leader chord keeps its action.
    for (ch, expected) in [
        ('s', Some(PickerKind::Grep)),
        ('o', Some(PickerKind::Sessions)),
        ('c', Some(PickerKind::Themes)),
    ] {
        app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
        app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE), &tx);
        assert_eq!(
            app.picker.as_ref().map(|picker| picker.kind),
            expected,
            "leader {ch}"
        );
        app.picker = None;
    }
    // `leader w` still toggles the sidebar instead of opening a picker.
    app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
    app.handle_key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::NONE), &tx);
    assert!(app.stats_sidebar_open(), "leader w opens the stats sidebar");

    // With the picker closed the prompt still types normally.
    app.focus_input();
    app.input.enter_insert();
    for ch in "pi".chars() {
        app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE), &tx);
    }
    assert_eq!(app.input.text(), "pi", "the editor still receives keys");
    assert!(app.picker.is_none());

    // And the chord still reopens the picker afterwards.
    app.input.enter_normal();
    app.focus = Focus::Transcript;
    open_via_leader(&mut app, &tx);
    assert_eq!(
        app.picker.as_ref().map(|picker| picker.kind),
        Some(PickerKind::Coordinators)
    );
}

/// A coordinator's `spawn_task` card is a tool card like any other, so a click
/// on its header must expand it and a second click must collapse it again.
///
/// This drives the real path: the events are stored, `App::draw` renders the
/// transcript into a `TestBackend` (which fills both the fold slots and the
/// pane rects), and the click is routed through `App::handle_mouse`.
#[test]
fn clicking_a_spawn_task_card_expands_and_collapses_it() {
    const BODY: &str = "UNIQUEBODYMARKER implement exponential backoff with jitter";
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let events = vec![
        SessionEvent::new(
            "c1",
            1,
            EventKind::UserMessage,
            serde_json::json!({"text": "split the retry work"}),
        ),
        SessionEvent::new(
            "c1",
            2,
            EventKind::ToolCall,
            serde_json::json!({
                "call_id": "call-1",
                "tool": "spawn_task",
                "arguments": {
                    "title": "Add retry backoff",
                    "body": BODY,
                    "write_set": ["crates/eixd/src/http.rs"],
                },
            }),
        ),
        SessionEvent::new(
            "c1",
            3,
            EventKind::ToolResult,
            serde_json::json!({
                "call_id": "call-1",
                "tool": "spawn_task",
                "ok": true,
                "denied": false,
                "output": r#"{"task_id":"3f9a2c1b99","state":"queued","session_id":"session42abc"}"#,
            }),
        ),
    ];
    let mut app = App::new(None);
    let mut session = Session::new("c1", "coordinator · prj", "/tmp");
    session.role = eix_core::ProjectRole::Coordinator;
    app.views.push(SessionView::new(session, events));
    app.focused = 0;
    app.connected = true;

    // A finished call starts folded, so the instruction is not on screen.
    render_text(&mut app, 100, 30);
    app.views[0].ensure_text_lines();
    assert!(
        !app.views[0]
            .text_lines
            .iter()
            .any(|text| text.contains("UNIQUEBODYMARKER")),
        "a dispatched task starts collapsed"
    );
    let header = app.views[0]
        .text_lines
        .iter()
        .position(|text| text.contains("spawn_task  Add retry backoff"))
        .expect("the task header is rendered");

    click_transcript_line(&mut app, header, &tx);
    assert_eq!(
        app.views[0].folds.get(&FoldId::Event(2)).copied(),
        Some(true),
        "the click opens the fold"
    );
    render_text(&mut app, 100, 30);
    app.views[0].ensure_text_lines();
    assert!(
        app.views[0]
            .text_lines
            .iter()
            .any(|text| text.contains("UNIQUEBODYMARKER")),
        "the expanded card shows the instruction"
    );

    let header = app.views[0]
        .text_lines
        .iter()
        .position(|text| text.contains("spawn_task  Add retry backoff"))
        .expect("the header survives the expansion");
    click_transcript_line(&mut app, header, &tx);
    assert_eq!(
        app.views[0].folds.get(&FoldId::Event(2)).copied(),
        Some(false),
        "a second click collapses it"
    );
}

/// The same click, but in a coordinator pane that is actually coordinating:
/// one worker is running, so the pane reserves the worker strip above the
/// transcript. The click has to land on the row the header is really drawn on.
#[test]
fn clicking_a_spawn_task_card_below_a_worker_strip_expands_it() {
    const BODY: &str = "UNIQUESTRIPMARKER implement exponential backoff";
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let events = vec![
        SessionEvent::new(
            "c1",
            1,
            EventKind::UserMessage,
            serde_json::json!({"text": "split the retry work"}),
        ),
        SessionEvent::new(
            "c1",
            2,
            EventKind::ToolCall,
            serde_json::json!({
                "call_id": "call-1",
                "tool": "spawn_task",
                "arguments": {"title": "Add retry backoff", "body": BODY},
            }),
        ),
        SessionEvent::new(
            "c1",
            3,
            EventKind::ToolResult,
            serde_json::json!({
                "call_id": "call-1",
                "tool": "spawn_task",
                "ok": true,
                "denied": false,
                "output": r#"{"task_id":"3f9a2c1b99","state":"queued"}"#,
            }),
        ),
    ];
    let mut app = App::new(None);
    let mut session = Session::new("c1", "coordinator · prj", "/tmp");
    session.role = eix_core::ProjectRole::Coordinator;
    app.views.push(SessionView::new(session, events));
    // A busy worker is what reserves the strip.
    let mut worker = Session::new("w1", "worker one", "/tmp");
    worker.status = eix_core::SessionStatus::Running;
    app.sessions = vec![worker];
    app.focused = 0;
    app.connected = true;

    let screen = render_text(&mut app, 100, 30);
    let row = screen
        .lines()
        .position(|line| line.contains("spawn_task  Add retry backoff"))
        .expect("the task header is on screen") as u16;
    let column = screen
        .lines()
        .nth(row as usize)
        .and_then(|line| line.find("spawn_task"))
        .expect("the header column") as u16
        + 2;
    assert!(
        app.worker_strip_areas.iter().any(|(_, id)| id == "c1"),
        "the fixture must actually reserve a strip"
    );

    let mouse = |kind| MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    };
    app.handle_mouse(mouse(MouseEventKind::Down(MouseButton::Left)), &tx);
    app.handle_mouse(mouse(MouseEventKind::Up(MouseButton::Left)), &tx);

    assert_eq!(
        app.views[0].folds.get(&FoldId::Event(2)).copied(),
        Some(true),
        "clicking the header must open the task card"
    );
    render_text(&mut app, 100, 30);
    app.views[0].ensure_text_lines();
    assert!(
        app.views[0]
            .text_lines
            .iter()
            .any(|text| text.contains("UNIQUESTRIPMARKER")),
        "the expanded card shows the instruction"
    );
}
