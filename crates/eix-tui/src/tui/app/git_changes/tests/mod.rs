use super::*;

mod files;
mod history;
mod open;
mod regressions;
mod toggles;
mod window;

fn change(path: &str, stage: Stage, code: char) -> FileChange {
    FileChange::new(path.to_string(), None, stage, code)
}

fn app_with(changes: Vec<FileChange>) -> App {
    let mut app = App::new(None);
    app.git_changes.changes = changes;
    app.rebuild_git_changes_rows();
    app
}

/// Wait for a background git op to report, letting the poll step consume it.
/// Operations that need a confirmation only build it once the worker is done.
fn finish_git_op(app: &mut App) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        app.refresh_git_changes();
        if app.git_changes.op.is_none() {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the git op did not finish"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

fn tx() -> UnboundedSender<Command> {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    tx
}

/// Everything a test terminal has drawn, one line per row.
fn screen_of(terminal: &ratatui::Terminal<ratatui::backend::TestBackend>) -> String {
    let buffer = terminal.backend().buffer();
    let mut screen = String::new();
    for y in 0..buffer.area.height {
        for x in 0..buffer.area.width {
            screen.push_str(buffer[(x, y)].symbol());
        }
        screen.push('\n');
    }
    screen
}

/// The row `offset` below the titled border of the dialog `title`. The git
/// window is still drawn to its left, so the row is the dialog's line plus
/// whatever the window behind it shows.
fn dialog_row<'a>(screen: &'a str, title: &str, offset: usize) -> &'a str {
    let lines: Vec<&str> = screen.lines().collect();
    let index = lines
        .iter()
        .position(|line| line.contains(title))
        .unwrap_or_else(|| panic!("a dialog titled {title}: {screen}"));
    lines[index + offset]
}

/// Assert that `text` is drawn flush against the dialog's inner border,
/// where a prompt glyph would otherwise sit in front of it.
fn assert_no_glyph_before(row: &str, text: &str) {
    let index = row
        .find(text)
        .unwrap_or_else(|| panic!("{text:?} is drawn in the dialog: {row:?}"));
    assert!(
        row[..index].ends_with('│'),
        "{text:?} starts at the dialog's edge, with no glyph before it: {row:?}"
    );
}

/// A scratch checkout with two untracked files, so the preview never has to
/// shell out to `git`.
fn preview_app() -> (App, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!(
        "eix-git-changes-preview-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(dir.join("src/a.rs"), "fn a() {}\n").unwrap();
    std::fs::write(dir.join("notes.md"), "hello\n").unwrap();

    let mut app = app_with(vec![
        change("src/a.rs", Stage::Untracked, '?'),
        change("notes.md", Stage::Untracked, '?'),
    ]);
    app.git_changes.cwd = Some(dir.clone());
    // A disabled panel is not laid out at all, so the panes would never
    // hand their columns over.
    app.set_git_changes_enabled(true);
    app.git_changes.preview = None;
    app.focus_git_changes();
    (app, dir)
}

/// Lines the panes would draw for the current cursor.
fn preview_lines(app: &mut App) -> Vec<String> {
    app.refresh_git_changes_preview();
    app.git_changes
        .preview
        .as_ref()
        .expect("preview")
        .view
        .lines
        .clone()
}

/// A scratch git checkout with one commit and one local branch.
fn scratch_repo() -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "eix-git-changes-panels-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let git = |args: &[&str]| {
        let ok = std::process::Command::new("git")
            .args(args)
            .current_dir(&dir)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .output()
            .unwrap()
            .status
            .success();
        assert!(ok, "git {args:?} failed");
    };
    git(&["init", "-q", "-b", "main"]);
    std::fs::write(dir.join("a.txt"), "one\n").unwrap();
    git(&["add", "a.txt"]);
    git(&["commit", "-q", "-m", "first commit"]);
    dir
}

/// A scan result the panel can be handed without running git.
fn scan_result(cwd: &std::path::Path, changes: Vec<FileChange>) -> Scan {
    let (tx, rx) = std::sync::mpsc::channel();
    tx.send(ScanResult {
        cwd: cwd.to_path_buf(),
        changes,
        truncated: false,
        branch: BranchInfo::default(),
        worktree: None,
        branches: Vec::new(),
        worktrees: Vec::new(),
        submodules: Vec::new(),
        remote_branches: Vec::new(),
        tags: Vec::new(),
        commits: Vec::new(),
        reflog: Vec::new(),
        stashes: Vec::new(),
    })
    .unwrap();
    Scan { rx }
}
