//! `o` in the files panel opens the file with a configured tool.

use super::*;

/// A scratch directory holding one changed file, so a row exists without git.
fn scratch() -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "eix-open-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(dir.join("src/a.rs"), "fn a() {}\n").unwrap();
    dir
}

fn app_in(dir: &std::path::Path, rules: Vec<eix_core::opener::OpenRule>) -> App {
    let mut app = app_with(vec![change("src/a.rs", Stage::Unstaged, 'M')]);
    app.git_changes.cwd = Some(dir.to_path_buf());
    app.open_rules = rules;
    app.focus_git_changes();
    app
}

fn rule(pattern: Option<&str>, command: &str) -> eix_core::opener::OpenRule {
    eix_core::opener::OpenRule {
        name: Some("stub".into()),
        pattern: pattern.map(str::to_string),
        command: command.into(),
    }
}

/// The cursor starts on the first row, which is the `src/` directory.
fn select_file(app: &mut App) {
    let index = app
        .git_changes
        .entries
        .iter()
        .position(|row| matches!(row, ChangeRow::File { .. }))
        .expect("a file row");
    app.git_changes.selected = index;
}

fn press(app: &mut App, code: KeyCode) {
    let tx = tx();
    app.handle_git_changes_key(KeyEvent::new(code, KeyModifiers::NONE), &tx);
}

// The stub is a `#!/bin/sh` script, so this case is Unix-only.
#[cfg(unix)]
#[test]
fn o_opens_the_selected_file_with_the_configured_tool() {
    let dir = scratch();
    // The stub records its own argv, so the test can see what the child got.
    let log = dir.join("argv.log");
    let stub = dir.join("stub.sh");
    std::fs::write(
        &stub,
        format!("#!/bin/sh\nprintf '%s\\n' \"$@\" > {}\n", log.display()),
    )
    .unwrap();
    let mut perms = std::fs::metadata(&stub).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
    std::fs::set_permissions(&stub, perms).unwrap();

    let mut app = app_in(
        &dir,
        vec![rule(
            Some("*.rs"),
            &format!("{} --goto {{file}}:{{line}}", stub.display()),
        )],
    );
    select_file(&mut app);
    let selected = app.git_changes.selected;
    press(&mut app, KeyCode::Char('o'));

    assert!(
        app.status.starts_with("opened src/a.rs with stub"),
        "the resolved rule is named: {}",
        app.status
    );
    // No popup, and the window keeps its cursor.
    assert!(app.text_view.is_none(), "no overlay opened");
    assert_eq!(app.git_changes.selected, selected);

    // The child is detached, so wait for it to write the log.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        if log.exists() && !std::fs::read_to_string(&log).unwrap_or_default().is_empty() {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the stub never ran: {}",
            app.status
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let argv: Vec<String> = std::fs::read_to_string(&log)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(argv, ["--goto", "src/a.rs:1"], "argc from the rule");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_opener_command_carries_the_path_as_one_argument() {
    let dir = scratch();
    let hostile = "src/a b'c\";x.rs";
    let argv = vec![
        "code".to_string(),
        "--goto".to_string(),
        format!("{hostile}:7"),
    ];
    // The built command keeps the hostile path as a single argument.
    let command = super::super::actions::open::opener_command(&argv, &dir).expect("a command");
    let args: Vec<String> = command
        .get_args()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    assert_eq!(args, ["--goto", &format!("{hostile}:7")]);
    assert_eq!(command.get_program().to_string_lossy(), "code");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_missing_program_is_reported_without_touching_the_view() {
    let dir = scratch();
    let mut app = app_in(
        &dir,
        vec![rule(Some("*.rs"), "eix-no-such-opener-xyz {file}")],
    );
    select_file(&mut app);
    let selected = app.git_changes.selected;
    let before = app.git_changes.entries.len();
    press(&mut app, KeyCode::Char('o'));

    assert!(
        app.status.contains("eix-no-such-opener-xyz") && app.status.contains("open src/a.rs"),
        "the spawn error is named in the status line: {}",
        app.status
    );
    // Unix says "No such file or directory"; the Windows spawn reports
    // "program not found". Both name the missing opener.
    let status = app.status.to_lowercase();
    assert!(
        status.contains("no such file") || status.contains("not found"),
        "{}",
        app.status
    );
    assert!(app.text_view.is_none(), "no overlay on failure");
    assert_eq!(
        app.git_changes.selected, selected,
        "the cursor did not move"
    );
    assert_eq!(
        app.git_changes.entries.len(),
        before,
        "the list is unchanged"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn o_never_opens_the_preview_and_capital_o_still_does() {
    // A real repository: `O` reads the diff through git.
    let dir = scratch_repo();
    std::fs::write(dir.join("a.txt"), "changed\n").unwrap();
    let mut app = app_with(vec![change("a.txt", Stage::Unstaged, 'M')]);
    app.git_changes.cwd = Some(dir.clone());
    app.open_rules = vec![rule(Some("*.txt"), "true {file}")];
    app.focus_git_changes();
    select_file(&mut app);
    press(&mut app, KeyCode::Char('o'));
    assert!(app.text_view.is_none(), "o opens, it does not preview");

    // The overlay the old `o` opened is still reachable, on `O`.
    app.refresh_git_changes_preview();
    press(&mut app, KeyCode::Char('O'));
    let view = app.text_view.as_ref().expect("the overlay is on O");
    assert!(
        view.lines.iter().any(|line| line.contains("+changed")),
        "{:?}",
        view.lines
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_directory_row_is_not_handed_to_a_file_opener() {
    let dir = scratch();
    std::fs::create_dir_all(dir.join("docs")).unwrap();
    std::fs::write(dir.join("docs/b.md"), "b\n").unwrap();
    let mut app = app_with(vec![
        change("docs/b.md", Stage::Unstaged, 'M'),
        change("src/a.rs", Stage::Unstaged, 'M'),
    ]);
    app.git_changes.cwd = Some(dir.clone());
    app.open_rules = vec![rule(Some("*.rs"), "true {file}")];
    app.focus_git_changes();
    app.git_changes.selected = 0;
    assert!(matches!(
        app.git_changes.entries.first(),
        Some(ChangeRow::Dir { .. })
    ));
    press(&mut app, KeyCode::Char('o'));
    assert!(
        app.status.contains("is a directory"),
        "a fold row is not a file: {}",
        app.status
    );
    assert!(app.text_view.is_none());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn other_file_keys_keep_their_meaning_next_to_o() {
    let dir = scratch_repo();
    std::fs::write(dir.join("a.txt"), "changed\n").unwrap();
    let mut app = app_with(vec![change("a.txt", Stage::Unstaged, 'M')]);
    app.git_changes.cwd = Some(dir.clone());
    app.open_rules = vec![rule(Some("*.txt"), "true {file}")];
    app.focus_git_changes();
    select_file(&mut app);
    // `y` still copies the path and `Tab` still folds.
    press(&mut app, KeyCode::Char('y'));
    assert!(app.status.contains("copied"), "{}", app.status);
    // `O` opens the overlay, and Esc closes it without touching the list.
    app.refresh_git_changes_preview();
    press(&mut app, KeyCode::Char('O'));
    assert!(app.text_view.is_some());
    // The overlay owns its own keys once open.
    app.handle_text_view_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(app.text_view.is_none());
    assert!(matches!(app.focus, Focus::GitChanges));
    let _ = std::fs::remove_dir_all(&dir);
}
