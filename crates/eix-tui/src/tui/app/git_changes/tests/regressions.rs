//! Regressions for the git window keys, queued follow-ups and colour depth.

use super::*;

fn preset(name: &str) -> Theme {
    Theme::from_config(&eix_core::ThemeConfig {
        preset: Some(name.into()),
        ..Default::default()
    })
}

fn luminance(color: Color) -> f32 {
    let (red, green, blue) = theme::rgb(color).expect("a colour with RGB");
    fn channel(value: u8) -> f32 {
        let value = f32::from(value) / 255.0;
        if value <= 0.04045 {
            value / 12.92
        } else {
            ((value + 0.055) / 1.055).powf(2.4)
        }
    }
    0.2126 * channel(red) + 0.7152 * channel(green) + 0.0722 * channel(blue)
}

fn contrast(first: Color, second: Color) -> f32 {
    let (lighter, darker) = {
        let (a, b) = (luminance(first), luminance(second));
        if a > b {
            (a, b)
        } else {
            (b, a)
        }
    };
    (lighter + 0.05) / (darker + 0.05)
}

fn busy_op(app: &mut App) -> std::sync::mpsc::Sender<OpResult> {
    let (tx, rx) = std::sync::mpsc::channel();
    app.git_changes.op = Some(GitChangesOp { rx });
    tx
}

fn todo_app(lines: Vec<TodoLine>, cursor: usize) -> App {
    let mut app = app_with(Vec::new());
    app.git_changes.todo = Some(TodoEdit {
        base: None,
        lines,
        cursor,
    });
    app.focus_git_changes();
    app
}

fn todo_line(hash: &str, action: &str) -> TodoLine {
    TodoLine {
        action: action.into(),
        hash: hash.into(),
        subject: format!("subject {hash}"),
    }
}

#[test]
fn todo_keys_move_lines_with_control_and_shift_jk() {
    let mut app = todo_app(vec![todo_line("aaa", "pick"), todo_line("bbb", "pick")], 0);
    let key = |code: KeyCode, modifiers: KeyModifiers| KeyEvent::new(code, modifiers);
    let hashes = |app: &App| -> Vec<String> {
        app.git_changes
            .todo
            .as_ref()
            .expect("the todo is open")
            .lines
            .iter()
            .map(|line| line.hash.clone())
            .collect()
    };
    let cursor = |app: &App| app.git_changes.todo.as_ref().unwrap().cursor;

    // Terminals send Ctrl-j/Ctrl-k as lowercase letters with CONTROL.
    app.handle_todo_key(key(KeyCode::Char('j'), KeyModifiers::CONTROL));
    assert_eq!(hashes(&app), vec!["bbb", "aaa"]);
    assert_eq!(cursor(&app), 1);
    app.handle_todo_key(key(KeyCode::Char('k'), KeyModifiers::CONTROL));
    assert_eq!(hashes(&app), vec!["aaa", "bbb"]);
    assert_eq!(cursor(&app), 0);

    // Shift-J/Shift-K are the same pair without the terminal's Ctrl encoding.
    app.handle_todo_key(key(KeyCode::Char('J'), KeyModifiers::NONE));
    assert_eq!(hashes(&app), vec!["bbb", "aaa"]);
    assert_eq!(cursor(&app), 1);
    app.handle_todo_key(key(KeyCode::Char('K'), KeyModifiers::NONE));
    assert_eq!(hashes(&app), vec!["aaa", "bbb"]);
    assert_eq!(cursor(&app), 0);

    // Ctrl chords must not double as the action keys.
    app.handle_todo_key(key(KeyCode::Char('d'), KeyModifiers::CONTROL));
    assert_eq!(
        app.git_changes.todo.as_ref().unwrap().lines[0].action,
        "pick"
    );
    app.handle_todo_key(key(KeyCode::Char('s'), KeyModifiers::CONTROL));
    assert_eq!(
        app.git_changes.todo.as_ref().unwrap().lines[0].action,
        "pick"
    );

    // The uppercase move keys also work with a real SHIFT modifier.
    app.handle_todo_key(key(KeyCode::Char('J'), KeyModifiers::SHIFT));
    assert_eq!(hashes(&app), vec!["bbb", "aaa"]);
}

#[test]
fn todo_keys_never_panic_on_an_empty_todo() {
    let mut app = todo_app(Vec::new(), 0);
    for code in [
        KeyCode::Char('j'),
        KeyCode::Char('k'),
        KeyCode::Char('J'),
        KeyCode::Char('K'),
        KeyCode::Char('p'),
    ] {
        app.handle_todo_key(KeyEvent::new(code, KeyModifiers::CONTROL));
        app.handle_todo_key(KeyEvent::new(code, KeyModifiers::NONE));
    }
    assert_eq!(app.git_changes.todo.as_ref().unwrap().cursor, 0);
}

#[test]
fn shell_quote_path_keeps_spaces_and_quotes_as_one_word() {
    assert_eq!(shell_quote_path(Path::new("/tmp/a b")), "'/tmp/a b'");
    assert_eq!(
        shell_quote_path(Path::new("/tmp/it's here")),
        "'/tmp/it'\\''s here'"
    );
    let path = "/tmp/eix quote's path";
    let quoted = shell_quote_path(Path::new(path));
    let output = std::process::Command::new("sh")
        .arg("-c")
        .arg(format!("printf %s {quoted}"))
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(String::from_utf8_lossy(&output.stdout), path);
}

#[test]
fn reset_menu_confirmation_keeps_its_clean_follow_up() {
    let dir = scratch_repo();
    std::fs::write(dir.join("a.txt"), "changed\n").unwrap();
    std::fs::write(dir.join("untracked.txt"), "new\n").unwrap();
    let mut app = app_with(vec![
        change("a.txt", Stage::Unstaged, 'M'),
        change("untracked.txt", Stage::Untracked, '?'),
    ]);
    app.git_changes.cwd = Some(dir.clone());
    app.focus_git_changes();
    let tx = tx();

    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('D'), KeyModifiers::NONE), &tx);
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE), &tx);
    let confirm = app.git_changes.confirm.as_ref().expect("the nuke prompt");
    assert_eq!(confirm.args, vec!["reset", "--hard", "HEAD"]);
    assert_eq!(
        confirm.then,
        vec![vec!["clean".to_string(), "-fd".to_string()]]
    );
    assert!(
        app.git_changes.queued_ops.is_empty(),
        "nothing is armed before the confirmation is answered"
    );

    // Cancelling drops the follow-up instead of keeping it for a later write.
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE), &tx);
    assert!(app.git_changes.confirm.is_none());
    assert!(app.git_changes.queued_ops.is_empty());
    assert!(dir.join("untracked.txt").exists(), "nothing ran yet");

    // Confirming runs reset --hard and then clean -fd.
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('D'), KeyModifiers::NONE), &tx);
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE), &tx);
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE), &tx);
    assert!(app.git_changes.op.is_some(), "reset started");
    assert_eq!(
        app.git_changes.queued_ops,
        vec![vec!["clean".to_string(), "-fd".to_string()]]
    );
    finish_git_op(&mut app);
    assert!(
        !dir.join("untracked.txt").exists(),
        "the queued clean ran after reset"
    );
    assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "one\n");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn discard_staged_confirmation_keeps_its_stash_drop_follow_up() {
    let mut app = app_with(vec![change("a.txt", Stage::Staged, 'M')]);
    app.git_changes.cwd = Some(std::path::PathBuf::from("/tmp/eix-stash-drop"));
    app.focus_git_changes();
    let tx = tx();
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('D'), KeyModifiers::NONE), &tx);
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('S'), KeyModifiers::NONE), &tx);
    let confirm = app.git_changes.confirm.as_ref().expect("the staged prompt");
    assert_eq!(confirm.args, vec!["stash", "push", "--staged"]);
    assert_eq!(
        confirm.then,
        vec![vec!["stash".to_string(), "drop".to_string()]]
    );
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE), &tx);
    assert!(app.git_changes.queued_ops.is_empty());
}

#[test]
fn busy_fast_forward_refusal_does_not_arm_the_update() {
    let mut app = app_with(Vec::new());
    app.git_changes.cwd = Some(std::env::temp_dir());
    app.git_changes.branch_rows = vec![BranchRow {
        name: "main".into(),
        current: true,
        upstream: Some("origin/main".into()),
        ahead: 0,
        behind: 1,
    }];
    app.focus_git_changes();
    app.select_panel(Panel::Branches);
    let _tx = busy_op(&mut app);

    app.fast_forward_selected_branch();
    assert!(app.git_changes.queued_ops.is_empty());
    assert!(app.status.contains("still running"), "{}", app.status);
}

#[test]
fn busy_push_refusal_does_not_arm_the_force_lease_retry() {
    let mut app = app_with(Vec::new());
    app.git_changes.cwd = Some(std::env::temp_dir());
    app.git_changes.branch.head = Some("main".into());
    app.git_changes.branch.upstream = Some("origin/main".into());
    app.focus_git_changes();
    let _tx = busy_op(&mut app);

    app.push_current_branch();
    assert!(app.git_changes.confirm.is_none());
    assert!(app.git_changes.force_push_retry.is_none());
    assert!(app.status.contains("still running"), "{}", app.status);
}

#[test]
fn busy_move_to_new_branch_refusal_does_not_arm_the_rewind() {
    let dir = scratch_repo();
    let mut app = app_with(Vec::new());
    app.git_changes.cwd = Some(dir.clone());
    app.git_changes.pending_target = Some("HEAD~1".into());
    app.git_changes.input = Some(GitChangesInput::new(
        GitChangesInputKind::MoveToNewBranch,
        CmdLine::new('>'),
    ));
    app.git_changes
        .input
        .as_mut()
        .unwrap()
        .input
        .set_text("feature".into());
    let _tx = busy_op(&mut app);
    app.commit_input_done();
    assert!(app.git_changes.queued_ops.is_empty());
    assert!(app.status.contains("still running"), "{}", app.status);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn switching_bands_closes_the_line_cursor_and_commit_reader() {
    let mut app = app_with(vec![change("a.txt", Stage::Unstaged, 'M')]);
    app.git_changes.stage_view = Some(StageView {
        path: "a.txt".into(),
        stage: Stage::Unstaged,
        cursor: 0,
        scroll: 0,
        anchor: None,
    });
    app.git_changes.commit_view = Some(CommitView {
        hash: "abc".into(),
        cursor: 0,
        scroll: 0,
    });
    app.select_section(Section::Middle);
    assert!(app.git_changes.stage_view.is_none());
    assert!(app.git_changes.commit_view.is_none());
}

#[test]
fn control_chords_do_not_trigger_the_plain_help_fetch_or_push() {
    let mut app = app_with(Vec::new());
    app.git_changes.cwd = Some(std::env::temp_dir());
    app.git_changes.branch.head = Some("main".into());
    app.focus_git_changes();
    let tx = tx();

    app.handle_git_changes_key(
        KeyEvent::new(KeyCode::Char('P'), KeyModifiers::CONTROL),
        &tx,
    );
    assert!(app.git_changes.confirm.is_none());
    app.handle_git_changes_key(
        KeyEvent::new(KeyCode::Char('F'), KeyModifiers::CONTROL),
        &tx,
    );
    assert!(app.git_changes.op.is_none());
    app.handle_git_changes_key(
        KeyEvent::new(KeyCode::Char('?'), KeyModifiers::CONTROL),
        &tx,
    );
    assert!(app.picker.is_none());
}

#[test]
fn selected_branch_commit_and_stash_rows_take_the_one_selection_tint() {
    let theme = preset("light-eix");
    let mut app = app_with(Vec::new());
    app.git_changes.branch_rows = vec![BranchRow {
        name: "main".into(),
        current: true,
        ahead: 2,
        behind: 1,
        ..BranchRow::default()
    }];
    app.git_changes.commit_rows = vec![CommitRow {
        hash: "aaaaaaaa".into(),
        short: "aaaaaaa".into(),
        subject: "subject".into(),
        ..CommitRow::default()
    }];
    app.git_changes.stash_rows = vec![StashRow {
        reference: "stash@{0}".into(),
        message: "saved".into(),
    }];
    app.focus_git_changes();

    let expected = git_changes_selection(theme, true);
    for panel in [Panel::Branches, Panel::Commits, Panel::Stash] {
        app.select_panel(panel);
        let line = app.panel_row_line(panel, 0, None, 0, 40, theme);
        assert!(!line.spans.is_empty(), "{panel:?}");
        for span in &line.spans {
            if !span.content.is_empty() {
                assert_eq!(
                    span.style.bg,
                    Some(expected),
                    "{panel:?} row span {:?}",
                    span.content
                );
            }
        }
        assert!(
            line.spans
                .iter()
                .all(|span| span.style.add_modifier.contains(Modifier::BOLD)),
            "{panel:?} focused row stays bold"
        );
    }
}

#[test]
fn warning_ink_is_readable_on_a_light_preset_at_every_depth() {
    let light = preset("light-eix");
    let raw = composer_warn(light);

    theme::with_depth(theme::Depth::TrueColor, || {
        let warn = git_changes_warn(light);
        assert_ne!(warn, raw, "the light page needs a darker warning ink");
        for surface in [
            light.background.unwrap(),
            light.panel.unwrap(),
            composer_selection(light),
            git_changes_selection(light, true),
            git_changes_selection(light, false),
            dialog_background(light),
        ] {
            assert!(
                contrast(warn, surface) >= 4.5,
                "{warn:?} on {surface:?} is only {:.2}",
                contrast(warn, surface)
            );
        }
    });

    theme::with_depth(theme::Depth::Ansi256, || {
        let warn = git_changes_warn(light);
        assert!(matches!(warn, Color::Indexed(_)), "{warn:?}");
        for surface in [
            light.background.unwrap(),
            light.panel.unwrap(),
            composer_selection(light),
            git_changes_selection(light, true),
            git_changes_selection(light, false),
            dialog_background(light),
        ] {
            let painted_surface = theme::paint_color(surface, theme::Depth::Ansi256);
            assert!(
                contrast(warn, surface) >= 4.5 && contrast(warn, painted_surface) >= 4.5,
                "{warn:?} on {surface:?}/{painted_surface:?} is only {:.2}/{:.2}",
                contrast(warn, surface),
                contrast(warn, painted_surface)
            );
        }
    });

    theme::with_depth(theme::Depth::Ansi16, || {
        assert_eq!(git_changes_warn(light), Color::Indexed(0));
        assert!(matches!(
            git_changes_warn(preset("dark-eix")),
            Color::Indexed(_)
        ));
    });
    theme::with_depth(theme::Depth::Plain, || {
        assert_eq!(git_changes_warn(light), Color::Reset);
        assert_eq!(git_changes_warn(preset("dark-eix")), Color::Reset);
    });

    // Dark presets keep the semantic amber untouched.
    let dark = preset("dark-eix");
    theme::with_depth(theme::Depth::TrueColor, || {
        assert_eq!(git_changes_warn(dark), composer_warn(dark));
    });
}

#[test]
fn split_diff_marks_changed_cells_with_ink_only_on_a_light_preset() {
    let light = preset("light-eix");
    let lines = vec![
        "@@ -1 +1 @@".to_string(),
        "-old".to_string(),
        "+new".to_string(),
    ];
    theme::with_depth(theme::Depth::TrueColor, || {
        let rows = split_diff_rows(&lines, 40, light);
        let pair = &rows[1];
        // No coloured block: every cell keeps the page background, and the
        // delete/add columns are told apart by ink.
        for span in &pair.spans {
            assert!(
                matches!(span.style.bg, None | Some(Color::Reset)),
                "changed cell must not paint a background: {:?}",
                span.style.bg
            );
        }
        assert_eq!(pair.spans[0].style.fg, Some(composer_danger(light)));
        assert_eq!(pair.spans[3].style.fg, Some(composer_success(light)));
    });
    theme::with_depth(theme::Depth::Plain, || {
        let rows = split_diff_rows(&lines, 40, light);
        for span in rows
            .iter()
            .flat_map(|row| &row.spans)
            .filter(|span| !span.content.is_empty())
        {
            assert!(
                matches!(span.style.fg, None | Some(Color::Reset)),
                "a plain terminal must not receive a hue: {:?}",
                span.style.fg
            );
            assert!(
                matches!(span.style.bg, None | Some(Color::Reset)),
                "a plain terminal must not receive a tint: {:?}",
                span.style.bg
            );
        }
    });
}

#[test]
fn sequence_editor_copy_quotes_a_todo_path_with_spaces_and_quotes() {
    let dir = std::env::temp_dir().join(format!(
        "eix todo's copy-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .args(args)
            .current_dir(&dir)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    };
    git(&["init", "-q", "-b", "main"]);
    std::fs::write(dir.join("a.txt"), "one\n").unwrap();
    git(&["add", "a.txt"]);
    git(&["commit", "-q", "-m", "first"]);
    let first = git(&["rev-parse", "HEAD"]);
    std::fs::write(dir.join("a.txt"), "two\n").unwrap();
    git(&["commit", "-qam", "second"]);

    // A custom todo keeping only the first commit proves git ran our copy
    // instead of its own todo: the source path has spaces and a quote.
    let source = dir.join("my todo's file.txt");
    std::fs::write(&source, format!("pick {first} first\n")).unwrap();
    let rebase = std::process::Command::new("git")
        .args(["rebase", "--interactive", "--root"])
        .current_dir(&dir)
        .env("GIT_SEQUENCE_EDITOR", sequence_editor_copy(&source))
        .env("GIT_EDITOR", "true")
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.com")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.com")
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert!(
        rebase.status.success(),
        "the quoted sequence editor ran git: {}",
        String::from_utf8_lossy(&rebase.stderr)
    );
    assert_eq!(git(&["rev-list", "--count", "HEAD"]), "1");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn editing_a_commit_matches_gits_own_todo_abbreviation() {
    let dir = std::env::temp_dir().join(format!(
        "eix edit's commit-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .args(args)
            .current_dir(&dir)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    };
    git(&["init", "-q", "-b", "main"]);
    std::fs::write(dir.join("a.txt"), "one\n").unwrap();
    git(&["add", "a.txt"]);
    git(&["commit", "-q", "-m", "first"]);
    std::fs::write(dir.join("a.txt"), "two\n").unwrap();
    git(&["commit", "-qam", "second"]);
    let head = git(&["rev-parse", "HEAD"]);
    // A shorter abbreviation than git itself prints in the rebase todo still
    // selects the commit, because the script matches by full-hash prefix.
    let short = head[..4].to_string();

    let mut app = app_with(Vec::new());
    app.git_changes.cwd = Some(dir.clone());
    app.git_changes.commit_rows = vec![CommitRow {
        hash: head.clone(),
        short: short.clone(),
        subject: "second".into(),
        ..CommitRow::default()
    }];
    app.focus_git_changes();
    app.select_panel(Panel::Commits);
    app.edit_selected_commit();
    finish_git_op(&mut app);

    assert!(
        app.status.contains(&format!("stopped at {short}")),
        "status: {}",
        app.status
    );
    let status = git(&["status", "--porcelain", "--branch"]);
    assert!(status.contains("HEAD (no branch)"), "{status}");
    assert_eq!(git(&["rev-parse", "HEAD"]), head);
    let _ = std::process::Command::new("git")
        .args(["rebase", "--abort"])
        .current_dir(&dir)
        .output();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn confirming_while_busy_keeps_the_prompt_and_arms_nothing() {
    let mut app = app_with(Vec::new());
    app.git_changes.cwd = Some(std::env::temp_dir());
    app.git_changes.confirm = Some(GitChangesConfirm {
        summary: "reset?".into(),
        args: vec!["reset".into(), "--hard".into(), "HEAD".into()],
        then: vec![vec!["clean".into(), "-fd".into()]],
    });
    let _tx = busy_op(&mut app);
    app.execute_git_changes_confirm(true);
    assert!(app.git_changes.confirm.is_some(), "prompt stays for retry");
    assert!(app.git_changes.queued_ops.is_empty());
    assert!(app.status.contains("still running"), "{}", app.status);
}

/// The right-hand preview stands in for the panes: its page background must
/// follow the same rule (palette page colour, or transparent under `inherit`),
/// never the opaque overlay fallback a modal dialog uses.
#[test]
fn git_changes_preview_background_follows_the_palette_and_stays_transparent_under_inherit() {
    let (mut app, dir) = preview_app();
    app.git_changes.panel = Panel::Files;
    app.git_changes.selected = 2;
    app.refresh_git_changes_preview();
    assert!(app.git_changes.preview.is_some(), "a preview is built");

    let left = Rect::new(0, 0, 40, 20);
    let right = Rect::new(40, 0, 60, 20);
    let render = |app: &mut App| {
        let backend = ratatui::backend::TestBackend::new(100, 20);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| {
                app.draw_git_changes(frame, left);
                app.draw_git_changes_preview(frame, right);
            })
            .unwrap();
        terminal.backend().buffer().clone()
    };

    // Default `inherit`: both sides leave the cell background to the terminal.
    app.theme = Theme::default();
    let buffer = render(&mut app);
    for (x, y) in [(45, 5), (60, 10), (90, 15)] {
        assert_eq!(
            buffer[(x, y)].bg,
            Color::Reset,
            "inherit preview interior ({x},{y}) must stay transparent"
        );
    }
    for (x, y) in [(5, 5), (10, 10)] {
        assert_eq!(
            buffer[(x, y)].bg,
            Color::Reset,
            "inherit window interior ({x},{y}) must stay transparent"
        );
    }
    // The cursor row keeps its selection tint.
    let selection = git_changes_selection(app.theme, true);
    assert_ne!(selection, Color::Reset);
    assert!(
        buffer.content.iter().any(|cell| cell.bg == selection),
        "the selected row still paints its selection tint"
    );

    // A light palette fills the preview with its page colour.
    let light = preset("light-eix");
    app.theme = light;
    let buffer = render(&mut app);
    assert_eq!(
        buffer[(45, 5)].bg,
        Color::Rgb(252, 253, 253),
        "light-eix page colour"
    );
    assert_eq!(buffer[(90, 15)].bg, Color::Rgb(252, 253, 253));
    assert_eq!(buffer[(5, 5)].bg, Color::Rgb(252, 253, 253));

    // A dark palette fills it with its own page colour.
    app.theme = preset("dark-github");
    let buffer = render(&mut app);
    assert_eq!(
        buffer[(45, 5)].bg,
        Color::Rgb(13, 17, 23),
        "dark-github page colour"
    );

    // Plain: no colour, background stays reset and the body is still text.
    app.theme = Theme::default();
    let buffer = theme::with_depth(theme::Depth::Plain, || render(&mut app));
    assert_eq!(buffer[(45, 5)].bg, Color::Reset);
    assert!(
        buffer.content.iter().any(|cell| cell.symbol() != " "),
        "plain rendering still draws text"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
