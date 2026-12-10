use super::*;

/// The footer reports a position only when the transcript can move: 0% at the
/// top, 100% at the bottom, nothing when it fits the pane.
#[test]
fn the_footer_reports_scroll_position_only_when_there_is_room_to_move() {
    use super::status::scroll_percent;

    // 100 lines in a 20-row pane: 80 rows of travel.
    assert_eq!(scroll_percent(0, 100, 20), Some(0), "the top reads 0%");
    assert_eq!(
        scroll_percent(80, 100, 20),
        Some(100),
        "the bottom reads 100%"
    );
    assert_eq!(
        scroll_percent(40, 100, 20),
        Some(50),
        "halfway down reads 50%"
    );
    // A first scroll that rounds to zero still shows movement.
    assert_eq!(scroll_percent(1, 100, 20), Some(1));
    // Past the end clamps instead of overflowing.
    assert_eq!(scroll_percent(9_999, 100, 20), Some(100));
    // Nothing to scroll, or no frame yet: no indicator.
    assert_eq!(
        scroll_percent(0, 20, 20),
        None,
        "a fitted transcript has no position"
    );
    assert_eq!(scroll_percent(0, 5, 20), None);
    assert_eq!(scroll_percent(3, 100, 0), None, "no viewport measured yet");
}
use eix_core::InputOption;

/// Point the global skill/command/agent directories at a scratch directory.
///
/// `load_commands`, `load_skills` and `load_agents` read `EIX_CONFIG_DIR` and
/// `XDG_CONFIG_HOME`, so without this a developer's own `~/.config/eix/commands`
/// leaks into a test and changes what the picker contains. The directory is
/// created once per test binary: tests run in parallel and all observe the same
/// empty global layer.
fn isolate_config_dirs() {
    use std::sync::OnceLock;
    static DIR: OnceLock<std::path::PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "eix-tui-test-config-{}-{nanos}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        std::env::remove_var("EIX_CONFIG");
        std::env::set_var("XDG_CONFIG_HOME", &dir);
        std::env::set_var("EIX_CONFIG_DIR", dir.join("eix"));
        dir
    });
}
fn app_with_panes(ids: &[&str]) -> App {
    let mut app = App::new(None);
    for id in ids {
        app.views.push(SessionView::new(
            Session::new(*id, format!("session {id}"), "/tmp"),
            Vec::new(),
        ));
    }
    app.connected = true;
    app
}
fn view_order(app: &App) -> Vec<&str> {
    app.views
        .iter()
        .map(|view| view.session.id.as_str())
        .collect()
}
fn type_text(app: &mut App, tx: &UnboundedSender<Command>, text: &str) {
    for ch in text.chars() {
        app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE), tx);
    }
}
fn line_text(line: &Line<'_>) -> String {
    line.spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect()
}
fn turn_completed(
    session_id: &str,
    error: Option<&str>,
    cancelled: bool,
) -> eix_core::Notification {
    eix_core::Notification::new(
        "turn.completed",
        serde_json::json!({
            "session_id": session_id,
            "turn_id": format!("turn-{session_id}"),
            "cancelled": cancelled,
            "error": error,
        }),
    )
}
fn row_text(buffer: &ratatui::buffer::Buffer, y: u16) -> String {
    (0..buffer.area.width)
        .map(|x| buffer[(x, y)].symbol())
        .collect()
}
fn render_transcript_at(view: &SessionView, width: usize, tick: u64) -> String {
    let live = view.live();
    crate::tui::transcript::render_with_subagents(
        &view.events,
        live,
        &[],
        &view.folds,
        width,
        Theme::default(),
        tick,
        &view.subagents,
        None,
    )
    .lines
    .iter()
    .map(line_text)
    .collect::<Vec<_>>()
    .join("\n")
}
fn render_transcript(view: &SessionView, width: usize) -> String {
    render_transcript_at(view, width, 0)
}
fn parent_spawn_events() -> Vec<SessionEvent> {
    vec![SessionEvent::new(
        "parent",
        1,
        EventKind::ToolCall,
        serde_json::json!({
            "call_id": "call-1",
            "tool": "spawn_agent",
            "arguments": {"name": "scout", "prompt": "inspect the parser"},
        }),
    )]
}
fn app_with_diff(
    diff: Option<&str>,
) -> (
    App,
    tokio::sync::mpsc::UnboundedSender<Command>,
    tokio::sync::mpsc::UnboundedReceiver<Command>,
) {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("s1", "tools", "/tmp"),
        Vec::new(),
    ));
    app.focused = 0;
    app.focus = Focus::Transcript;
    app.approvals.insert(
        "s1".to_string(),
        PendingApproval {
            kind: PendingKind::Tool,
            approval_id: "a1".to_string(),
            call_id: "c1".to_string(),
            tool: "apply_patch".to_string(),
            summary: "apply_patch out.txt".to_string(),
            diff: diff.map(str::to_string),
            path: None,
            hunks: Vec::new(),
            selected: Vec::new(),
            cursor: 0,
            diagnostics: Vec::new(),
        },
    );
    (app, tx, rx)
}
fn hunk(index: usize, header: &str, lines: &[&str]) -> HunkInfo {
    HunkInfo {
        index,
        header: header.to_string(),
        lines: lines.iter().map(|line| line.to_string()).collect(),
        path: None,
    }
}
fn app_with_hunks(hunks: Vec<HunkInfo>) -> App {
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("s1", "tools", "/tmp"),
        Vec::new(),
    ));
    app.focused = 0;
    app.focus = Focus::Transcript;
    app.approvals.insert(
        "s1".to_string(),
        PendingApproval {
            kind: PendingKind::Tool,
            approval_id: "a1".to_string(),
            call_id: "c1".to_string(),
            tool: "apply_patch".to_string(),
            summary: "apply_patch out.txt".to_string(),
            diff: Some("unused".to_string()),
            path: None,
            selected: vec![true; hunks.len()],
            hunks,
            cursor: 0,
            diagnostics: Vec::new(),
        },
    );
    app
}
fn process_info(id: &str, status: ProcessStatus) -> ProcessInfo {
    ProcessInfo {
        id: id.into(),
        session_id: "s1".into(),
        command: "npm run dev".into(),
        cwd: "/tmp".into(),
        pid: 42,
        status,
        exit_code: None,
        started_ms: 0,
        ended_ms: None,
        bytes: 0,
        truncated: false,
        log: "/tmp/x.log".into(),
    }
}
fn input_app() -> (
    App,
    UnboundedSender<Command>,
    tokio::sync::mpsc::UnboundedReceiver<Command>,
) {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("s1", "ask", "/tmp"),
        Vec::new(),
    ));
    app.focused = 0;
    app.focus = Focus::Transcript;
    app.inputs.insert(
        "s1".to_string(),
        PendingInput::new(
            "i1".to_string(),
            "c1".to_string(),
            vec![InputQuestion {
                id: "db".to_string(),
                header: "Database".to_string(),
                question: "Which database?".to_string(),
                options: vec![
                    InputOption {
                        label: "SQLite".to_string(),
                        description: Some("embedded".to_string()),
                    },
                    InputOption {
                        label: "Postgres".to_string(),
                        description: None,
                    },
                    InputOption {
                        label: "MySQL".to_string(),
                        description: None,
                    },
                ],
            }],
        ),
    );
    (app, tx, rx)
}
fn multi_input_app() -> (
    App,
    UnboundedSender<Command>,
    tokio::sync::mpsc::UnboundedReceiver<Command>,
) {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("s1", "ask", "/tmp"),
        Vec::new(),
    ));
    app.focused = 0;
    app.focus = Focus::Transcript;
    let options = |labels: &[&str]| {
        labels
            .iter()
            .map(|label| InputOption {
                label: label.to_string(),
                description: None,
            })
            .collect::<Vec<_>>()
    };
    app.inputs.insert(
        "s1".to_string(),
        PendingInput::new(
            "i1".to_string(),
            "c1".to_string(),
            vec![
                InputQuestion {
                    id: "db".to_string(),
                    header: "Database".to_string(),
                    question: "Which database?".to_string(),
                    options: options(&["SQLite", "Postgres"]),
                },
                InputQuestion {
                    id: "deploy".to_string(),
                    header: "Deploy".to_string(),
                    question: "Deploy where?".to_string(),
                    options: options(&["Fly", "Local"]),
                },
            ],
        ),
    );
    (app, tx, rx)
}
fn session_pane(id: &str, name: &str) -> SessionView {
    SessionView::new(Session::new(id, name, "/tmp"), Vec::new())
}
fn render_text(app: &mut App, width: u16, height: u16) -> String {
    let backend = ratatui::backend::TestBackend::new(width, height);
    let mut terminal = ratatui::Terminal::new(backend).unwrap();
    terminal.draw(|frame| app.draw(frame)).unwrap();
    let buffer = terminal.backend().buffer();
    let mut out = String::new();
    for y in 0..buffer.area.height {
        for x in 0..buffer.area.width {
            out.push_str(buffer[(x, y)].symbol());
        }
        out.push('\n');
    }
    out
}
fn status_bar_row(rendered: &str) -> &str {
    let mut lines = rendered.lines().rev();
    lines.next().expect("command line row");
    lines.next().expect("status bar row")
}
fn color_distance(a: Color, b: Color) -> i32 {
    match (a, b) {
        (Color::Rgb(ar, ag, ab), Color::Rgb(br, bg, bb)) => {
            (i32::from(ar) - i32::from(br)).abs()
                + (i32::from(ag) - i32::from(bg)).abs()
                + (i32::from(ab) - i32::from(bb)).abs()
        }
        _ => 0,
    }
}
fn find_command(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<Command>,
    matches: impl Fn(&Command) -> bool,
) -> Option<Command> {
    while let Ok(command) = rx.try_recv() {
        if matches(&command) {
            return Some(command);
        }
    }
    None
}
fn command_app_with_turns() -> App {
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
        SessionEvent::new(
            "s1",
            4,
            EventKind::AssistantMessage,
            serde_json::json!({"text": "second answer", "model": "test"}),
        ),
        SessionEvent::new(
            "s1",
            5,
            EventKind::UserMessage,
            serde_json::json!({"text": "third request"}),
        ),
    ];
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("s1", "rewind", "/tmp"),
        events,
    ));
    app.focused = 0;
    app
}
fn drain_commands(rx: &mut tokio::sync::mpsc::UnboundedReceiver<Command>) -> Vec<Command> {
    let mut commands = Vec::new();
    while let Ok(command) = rx.try_recv() {
        commands.push(command);
    }
    commands
}
fn approval_notification(session_id: &str, approval_id: &str) -> Event {
    Event::Notification(eix_core::Notification::new(
        "tool.approval_required",
        serde_json::json!({
            "session_id": session_id,
            "turn_id": "t1",
            "approval_id": approval_id,
            "call_id": format!("call-{approval_id}"),
            "tool": "exec_command",
            "summary": "exec_command: ls",
            "arguments": {"command": "ls"},
            "risk": "medium",
            "allow_always": true,
        }),
    ))
}
fn click_transcript_line(app: &mut App, line: usize, tx: &UnboundedSender<Command>) {
    let rect = app.pane_areas[0];
    let text = app.views[0]
        .text_lines
        .get(line)
        .map(String::as_str)
        .unwrap_or_default();
    let leading = text.len() - text.trim_start_matches(' ').len();
    let mouse = |kind| MouseEvent {
        kind,
        column: rect.x + 2 + leading as u16,
        row: rect.y + 1 + line as u16,
        modifiers: KeyModifiers::NONE,
    };
    app.handle_mouse(mouse(MouseEventKind::Down(MouseButton::Left)), tx);
    app.handle_mouse(mouse(MouseEventKind::Up(MouseButton::Left)), tx);
}

mod approval;
mod clipboard;
mod commands;
mod context;
mod coordinators;
mod editor;
mod git;
mod layout;
mod misc;
mod session;
mod theme;
mod transcript;
mod voice;
