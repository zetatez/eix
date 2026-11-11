//! `Space` in the files panel is lazygit's stage toggle, against real git.

use super::*;

fn git(dir: &std::path::Path, args: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.com")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.com")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn lines(text: String) -> Vec<String> {
    text.lines().map(str::to_string).collect()
}

/// Paths whose index half differs from `HEAD`.
fn staged_paths(dir: &std::path::Path) -> Vec<String> {
    lines(git(dir, &["diff", "--cached", "--name-only"]))
}

/// Paths whose worktree half differs from the index.
fn unstaged_paths(dir: &std::path::Path) -> Vec<String> {
    lines(git(dir, &["diff", "--name-only"]))
}

fn app_in(dir: &std::path::Path) -> App {
    let mut app = App::new(None);
    app.sessions = vec![Session::new("s1", "one", dir)];
    app.selected = 0;
    app.set_git_changes_enabled(true);
    app.focus_git_changes();
    app
}

/// Let every background write and rescan report, so the model matches git.
fn settle(app: &mut App) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        app.refresh_git_changes();
        let busy = app.git_changes.op.is_some()
            || app.git_changes_scan.is_some()
            || app.git_changes.loading;
        if !busy {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "git did not settle: {}",
            app.status
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

fn rescan(app: &mut App) {
    app.git_changes_scanned_at = None;
    settle(app);
}

fn press_space(app: &mut App) {
    let tx = tx();
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
}

fn row_stage(app: &App, path: &str) -> Option<Stage> {
    app.git_changes
        .changes
        .iter()
        .find(|change| change.path == path)
        .map(|change| change.stage)
}

fn cursor_path(app: &App) -> Option<String> {
    app.files_row_path(app.git_changes.selected)
}

fn select_path(app: &mut App, path: &str) {
    let index = (0..app.git_changes.entries.len())
        .find(|&index| app.files_row_path(index).as_deref() == Some(path))
        .unwrap_or_else(|| panic!("a row for {path}: {}", app.status));
    app.git_changes.selected = index;
}

/// The reported bug: a second `Space` used to only say "already staged".
#[test]
fn space_stages_an_unstaged_file_and_the_next_space_unstages_it() {
    let dir = scratch_repo();
    std::fs::write(dir.join("a.txt"), "two\n").unwrap();
    let mut app = app_in(&dir);
    settle(&mut app);
    assert_eq!(row_stage(&app, "a.txt"), Some(Stage::Unstaged));

    press_space(&mut app);
    settle(&mut app);
    assert_eq!(staged_paths(&dir), ["a.txt"], "the index takes the change");
    assert_eq!(row_stage(&app, "a.txt"), Some(Stage::Staged));
    assert!(
        app.git_changes
            .entries
            .iter()
            .any(|row| matches!(row, ChangeRow::File { staged: true, .. })),
        "the row reports the staged half"
    );

    // The exact reported bug: pressing again must take it back out.
    press_space(&mut app);
    settle(&mut app);
    assert!(
        staged_paths(&dir).is_empty(),
        "the second Space empties the index"
    );
    assert_eq!(unstaged_paths(&dir), ["a.txt"], "the change is still here");
    assert_eq!(row_stage(&app, "a.txt"), Some(Stage::Unstaged));
    assert!(
        !app.status.contains("already staged"),
        "the toggle never refuses: {}",
        app.status
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A half-staged file stages the remainder first, then leaves the index.
#[test]
fn a_partially_staged_file_stages_the_rest_then_unstages_whole() {
    let dir = scratch_repo();
    std::fs::write(dir.join("a.txt"), "two\n").unwrap();
    git(&dir, &["add", "a.txt"]);
    // A second edit after the add leaves the worktree half outside the index.
    std::fs::write(dir.join("a.txt"), "three\n").unwrap();
    let mut app = app_in(&dir);
    settle(&mut app);
    assert_eq!(staged_paths(&dir), ["a.txt"]);
    assert_eq!(unstaged_paths(&dir), ["a.txt"]);

    press_space(&mut app);
    settle(&mut app);
    assert_eq!(staged_paths(&dir), ["a.txt"], "the remainder is staged");
    assert!(unstaged_paths(&dir).is_empty(), "nothing is left outside");

    press_space(&mut app);
    settle(&mut app);
    assert!(staged_paths(&dir).is_empty(), "the file leaves the index");
    assert_eq!(unstaged_paths(&dir), ["a.txt"]);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A directory row toggles every file beneath it, both ways.
#[test]
fn a_directory_row_toggles_every_file_beneath_it() {
    let dir = scratch_repo();
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(dir.join("src/a.txt"), "one\n").unwrap();
    std::fs::write(dir.join("src/b.txt"), "one\n").unwrap();
    git(&dir, &["add", "src"]);
    git(&dir, &["commit", "-q", "-m", "src"]);
    std::fs::write(dir.join("src/a.txt"), "two\n").unwrap();
    std::fs::write(dir.join("src/b.txt"), "two\n").unwrap();

    let mut app = app_in(&dir);
    settle(&mut app);
    select_path(&mut app, "src");

    press_space(&mut app);
    settle(&mut app);
    assert_eq!(staged_paths(&dir), ["src/a.txt", "src/b.txt"]);
    assert_eq!(cursor_path(&app).as_deref(), Some("src"));

    press_space(&mut app);
    settle(&mut app);
    assert!(staged_paths(&dir).is_empty(), "the whole subtree leaves");
    assert_eq!(cursor_path(&app).as_deref(), Some("src"));
    let _ = std::fs::remove_dir_all(&dir);
}

/// A failure is reported and leaves the model where a fresh reload puts it.
#[test]
fn a_failed_stage_is_reported_and_does_not_flip_the_row() {
    let dir = scratch_repo();
    std::fs::write(dir.join("a.txt"), "two\n").unwrap();
    let mut app = app_in(&dir);
    settle(&mut app);

    // Git refuses to write the index while its lock is held.
    let lock = dir.join(".git/index.lock");
    std::fs::write(&lock, "").unwrap();
    press_space(&mut app);
    finish_git_op(&mut app);
    assert!(
        app.status.contains("failed") && app.status.contains("index.lock"),
        "the git error reaches the status line: {}",
        app.status
    );
    assert!(staged_paths(&dir).is_empty(), "git refused, nothing staged");
    std::fs::remove_file(&lock).unwrap();

    // The reload agrees: the row is still unstaged.
    rescan(&mut app);
    assert_eq!(row_stage(&app, "a.txt"), Some(Stage::Unstaged));
    assert_eq!(cursor_path(&app).as_deref(), Some("a.txt"));
    let _ = std::fs::remove_dir_all(&dir);
}

/// The cursor follows the file across the rebuild that staging triggers.
#[test]
fn the_cursor_stays_on_the_file_it_toggled() {
    let dir = scratch_repo();
    for name in ["a.txt", "b.txt", "c.txt"] {
        std::fs::write(dir.join(name), "one\n").unwrap();
    }
    git(&dir, &["add", "b.txt", "c.txt"]);
    git(&dir, &["commit", "-q", "-m", "others"]);
    std::fs::write(dir.join("a.txt"), "two\n").unwrap();
    std::fs::write(dir.join("b.txt"), "two\n").unwrap();
    std::fs::write(dir.join("c.txt"), "two\n").unwrap();

    let mut app = app_in(&dir);
    settle(&mut app);
    select_path(&mut app, "b.txt");

    press_space(&mut app);
    settle(&mut app);
    assert_eq!(cursor_path(&app).as_deref(), Some("b.txt"));
    let _ = std::fs::remove_dir_all(&dir);
}

/// A row that disappears falls back to the nearest directory that held it.
#[test]
fn a_vanished_row_falls_back_to_its_directory() {
    let dir = scratch_repo();
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(dir.join("src/a.txt"), "one\n").unwrap();
    std::fs::write(dir.join("src/b.txt"), "one\n").unwrap();
    git(&dir, &["add", "src"]);
    git(&dir, &["commit", "-q", "-m", "src"]);
    std::fs::write(dir.join("src/a.txt"), "two\n").unwrap();
    std::fs::write(dir.join("src/b.txt"), "two\n").unwrap();

    let mut app = app_in(&dir);
    settle(&mut app);
    select_path(&mut app, "src/a.txt");

    // The change goes away behind the panel's back, so its row vanishes.
    git(&dir, &["checkout", "--", "src/a.txt"]);
    rescan(&mut app);
    assert_eq!(
        cursor_path(&app).as_deref(),
        Some("src"),
        "the cursor lands on the directory that held it"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Other file keys keep their meaning next to the toggle.
#[test]
fn unstage_and_stage_all_keys_are_unchanged() {
    let dir = scratch_repo();
    std::fs::write(dir.join("a.txt"), "two\n").unwrap();
    let mut app = app_in(&dir);
    settle(&mut app);
    let tx = tx();

    // `u` still unstages a file that Space staged.
    press_space(&mut app);
    settle(&mut app);
    assert_eq!(staged_paths(&dir), ["a.txt"]);
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::NONE), &tx);
    settle(&mut app);
    assert!(staged_paths(&dir).is_empty(), "`u` still unstages");

    // `a` still stages the whole working tree.
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE), &tx);
    settle(&mut app);
    assert_eq!(staged_paths(&dir), ["a.txt"], "`a` still stages everything");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Nothing selected is a quiet no-op, not an instruction to go pick something.
#[test]
fn space_with_no_selection_does_nothing() {
    let dir = scratch_repo();
    let mut app = app_in(&dir);
    settle(&mut app);
    assert!(app.git_changes.entries.is_empty(), "a clean repository");

    let before = app.status.clone();
    press_space(&mut app);
    assert!(app.git_changes.op.is_none(), "no git write starts");
    assert_eq!(app.status, before, "no error is reported");
    let _ = std::fs::remove_dir_all(&dir);
}
