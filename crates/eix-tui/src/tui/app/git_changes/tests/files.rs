use super::*;

#[test]
fn ctrl_g_closes_the_window_it_opened() {
    let mut app = app_with(Vec::new());
    let tx = tx();
    app.input.enter_normal();

    app.handle_key(
        KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL),
        &tx,
    );
    assert!(
        app.git_changes.enabled,
        "the prompt binding opens the window"
    );
    assert_eq!(app.focus, Focus::GitChanges);

    // The window owns the keyboard, so the same chord has to reach it
    // there too: otherwise a full-frame window traps the key that opened
    // it and only Esc/i/q get out.
    app.handle_key(
        KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL),
        &tx,
    );
    assert!(!app.git_changes.enabled, "Ctrl-g closes the window");
    assert_ne!(app.focus, Focus::GitChanges);
}

#[test]
fn status_v2_splits_the_index_and_worktree_halves() {
    let text = concat!(
        "# branch.head master\0",
        "1 .M N... 100644 100644 100644 a b crates/a.rs\0",
        "1 M. N... 100644 100644 100644 a b crates/b.rs\0",
        "1 MM N... 100644 100644 100644 a b crates/c.rs\0",
        "? notes.md\0",
    );
    let changes = parse_status_v2(text);
    let find = |path: &str, stage: Stage| {
        changes
            .iter()
            .find(|change| change.path == path && change.stage == stage)
            .map(|change| change.code)
    };
    assert_eq!(find("crates/a.rs", Stage::Unstaged), Some('M'));
    assert_eq!(find("crates/a.rs", Stage::Staged), None);
    assert_eq!(find("crates/b.rs", Stage::Staged), Some('M'));
    assert_eq!(find("crates/b.rs", Stage::Unstaged), None);
    // `MM` changed on both sides, so both groups list it.
    assert_eq!(find("crates/c.rs", Stage::Staged), Some('M'));
    assert_eq!(find("crates/c.rs", Stage::Unstaged), Some('M'));
    assert_eq!(find("notes.md", Stage::Untracked), Some('?'));
}

#[test]
fn status_v2_reads_a_rename_source_from_its_own_record() {
    let text = concat!(
        "2 R. N... 100644 100644 100644 a b R100 new name.rs\0",
        "old name.rs\0",
    );
    let changes = parse_status_v2(text);
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].path, "new name.rs");
    assert_eq!(changes[0].orig_path.as_deref(), Some("old name.rs"));
    assert_eq!(changes[0].stage, Stage::Staged);
}

#[test]
fn branch_header_reports_head_upstream_and_position() {
    let text = concat!(
        "# branch.oid 9cee80a3\0",
        "# branch.head feat/git_changes\0",
        "# branch.upstream origin/feat/git_changes\0",
        "# branch.ab +3 -2\0",
        "1 .M N... 100644 100644 100644 a b crates/a.rs\0",
    );
    let info = parse_branch_header(text);
    assert_eq!(info.head.as_deref(), Some("feat/git_changes"));
    assert_eq!(info.upstream.as_deref(), Some("origin/feat/git_changes"));
    assert_eq!((info.ahead, info.behind), (3, 2));
}

#[test]
fn branch_header_handles_a_detached_head_without_an_upstream() {
    let text = concat!(
        "# branch.oid 9cee80a3\0",
        "# branch.head (detached)\0",
        "? notes.md\0",
    );
    let info = parse_branch_header(text);
    assert_eq!(info.head.as_deref(), Some("(detached)"));
    assert_eq!(info.upstream, None);
    assert_eq!((info.ahead, info.behind), (0, 0));
}

#[test]
fn a_checkout_scans_its_own_branch_and_worktree() {
    // Runs against this repository, which is a real git checkout.
    let cwd = Path::new(env!("CARGO_MANIFEST_DIR"));
    let scan = scan_changes(cwd);
    assert!(
        scan.branch.head.is_some(),
        "a git checkout always reports a head"
    );
    // The main checkout has no linked worktree; the label is per-checkout.
    if let Some(worktree) = &scan.worktree {
        assert!(!worktree.is_empty());
    }
}

#[test]
fn status_v2_keeps_paths_with_spaces_intact() {
    let text = "1 .M N... 100644 100644 100644 a b dir/a file.rs\0";
    let changes = parse_status_v2(text);
    assert_eq!(changes[0].path, "dir/a file.rs");
}

#[test]
fn numstat_reports_counts_and_skips_binary_files() {
    let text = "12\t3\tsrc/a.rs\0-\t-\timg.png\0";
    let counts = parse_numstat(text);
    assert_eq!(counts.get("src/a.rs"), Some(&(12, 3)));
    assert!(!counts.contains_key("img.png"));
}

#[test]
fn rows_group_by_stage_and_nest_files_under_directories() {
    let app = app_with(vec![
        change("src/b.rs", Stage::Unstaged, 'M'),
        change("src/a.rs", Stage::Staged, 'A'),
    ]);
    let rows = &app.git_changes.entries;
    // One tree for the whole worktree: `src/` holds both halves, so the
    // path lists once with its name sorted files below it.
    assert_eq!(rows.len(), 3, "src/, src/a.rs, src/b.rs");
    assert!(matches!(
        &rows[0],
        ChangeRow::Dir { path, depth: 0, files: 2, staged: true, .. } if path == "src"
    ));
    assert!(matches!(
        &rows[1],
        ChangeRow::File {
            depth: 1,
            staged: true,
            ..
        }
    ));
    assert!(matches!(
        &rows[2],
        ChangeRow::File {
            depth: 1,
            staged: false,
            ..
        }
    ));
    assert_eq!(app.git_changes.selected, 0);

    let mut app = app;
    app.move_git_changes(1);
    assert_eq!(app.git_changes.selected, 1);
    app.move_git_changes(1);
    assert_eq!(app.git_changes.selected, 2, "the unstaged file");
    app.move_git_changes(1);
    assert_eq!(app.git_changes.selected, 2, "clamped at the last row");
}

#[test]
fn a_path_changed_on_both_sides_lists_once() {
    let mut app = app_with(vec![
        change("src/a.rs", Stage::Unstaged, 'M'),
        change("src/a.rs", Stage::Staged, 'M'),
    ]);
    let rows = &app.git_changes.entries;
    // One tree: the path lists once even though git reports both halves.
    assert_eq!(rows.len(), 2, "src/, src/a.rs");
    assert!(matches!(
        &rows[1],
        ChangeRow::File {
            index,
            alt: Some(_),
            staged: true,
            ..
        } if app.git_changes.changes[*index].stage == Stage::Staged
    ));

    // Both halves stay reachable from that one row: `Space` stages the
    // worktree side and `u` takes the index side back out.
    app.git_changes.selected = 1;
    let targets = app.target_paths();
    assert_eq!(targets.len(), 2, "{targets:?}");
    assert!(targets.iter().any(|(_, stage)| *stage == Stage::Staged));
    assert!(targets.iter().any(|(_, stage)| *stage == Stage::Unstaged));
}

#[test]
fn tab_on_a_root_file_has_no_directory_to_fold() {
    let mut app = app_with(vec![
        change("src/a.rs", Stage::Unstaged, 'M'),
        change("notes.md", Stage::Untracked, '?'),
    ]);
    // One tree sorted by name: `notes.md`, `src/`, `src/a.rs`.
    assert_eq!(app.git_changes.entries.len(), 3);
    assert_eq!(app.git_changes.selected, 0, "the root file leads");
    app.toggle_git_changes_fold();
    assert_eq!(app.git_changes.entries.len(), 3, "nothing to fold");
    assert!(
        app.status.contains("no directory to fold"),
        "{}",
        app.status
    );
    app.move_git_changes(1);
    assert_eq!(app.git_changes.selected, 1, "the directory");
    app.move_git_changes(1);
    assert_eq!(app.git_changes.selected, 2, "the file under it");
}

#[test]
fn tab_moves_the_cursor_between_the_subject_and_the_body() {
    let mut app = app_with(vec![change("a.txt", Stage::Staged, 'A')]);
    app.focus_git_changes();
    let tx = tx();
    let press = |app: &mut App, code: KeyCode| {
        app.handle_git_changes_key(KeyEvent::new(code, KeyModifiers::NONE), &tx);
    };
    press(&mut app, KeyCode::Char('c'));
    for ch in "subject".chars() {
        press(&mut app, KeyCode::Char(ch));
    }
    press(&mut app, KeyCode::Tab);
    assert_eq!(
        app.git_changes.input.as_ref().expect("dialog").focus,
        InputFocus::Body
    );
    for ch in "body".chars() {
        press(&mut app, KeyCode::Char(ch));
    }
    press(&mut app, KeyCode::Tab);
    press(&mut app, KeyCode::Char('!'));
    let input = app.git_changes.input.as_ref().expect("dialog");
    assert_eq!(input.input.text, "subject!");
    assert_eq!(input.body.as_ref().expect("body").text, "body");
}

#[test]
fn a_commit_message_joins_the_subject_with_an_optional_body() {
    assert_eq!(
        join_commit_message("subject", "body").as_deref(),
        Some("subject\n\nbody")
    );
    assert_eq!(
        join_commit_message(" subject ", "  ").as_deref(),
        Some("subject"),
        "an empty body adds no blank paragraph"
    );
    assert_eq!(
        join_commit_message("   ", "body"),
        None,
        "no subject, nothing to commit"
    );
}

#[test]
fn j_walks_the_merged_tree_in_path_order() {
    // One tree over every change: the rows follow their paths, not the
    // stage each file sits in.
    let mut app = app_with(vec![
        change("src/a.rs", Stage::Unstaged, 'M'),
        change("src/b.rs", Stage::Unstaged, 'M'),
        change("notes.md", Stage::Untracked, '?'),
    ]);
    app.focus_git_changes();
    let tx = tx();
    let press = |app: &mut App, code: char| {
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char(code), KeyModifiers::NONE), &tx);
    };

    // [0] `notes.md`, [1] `src/`, [2] `src/a.rs`, [3] `src/b.rs`.
    assert_eq!(app.git_changes.selected, 0, "the untracked file leads");
    press(&mut app, 'j');
    assert_eq!(app.git_changes.selected, 1, "the directory");
    press(&mut app, 'j');
    assert_eq!(app.git_changes.selected, 2, "the first unstaged file");
    press(&mut app, 'j');
    assert_eq!(app.git_changes.selected, 3, "the second unstaged file");
    let Some(ChangeRow::File { index, .. }) = app.git_changes.entries.get(app.git_changes.selected)
    else {
        panic!("j should land on a file");
    };
    assert_eq!(app.git_changes.changes[*index].stage, Stage::Unstaged);
    press(&mut app, 'j');
    assert_eq!(app.git_changes.selected, 3, "clamped at the last row");

    press(&mut app, 'k');
    assert_eq!(app.git_changes.selected, 2, "k walks back up the tree");
}

#[test]
fn folding_a_directory_hides_its_files_and_keeps_the_cursor() {
    let mut app = app_with(vec![
        change("src/app/a.rs", Stage::Staged, 'A'),
        change("src/lib.rs", Stage::Staged, 'M'),
    ]);
    // `src/`, `app/`, `a.rs`, `lib.rs`
    assert_eq!(app.git_changes.entries.len(), 4);
    assert!(matches!(
        &app.git_changes.entries[0],
        ChangeRow::Dir { path, files: 2, .. } if path == "src"
    ));

    // Folding the nested `src/app` hides only its own file: `src/lib.rs`
    // sits beside it and stays visible.
    app.git_changes.selected = 1;
    app.toggle_git_changes_fold();
    // The folded directory keeps its own row: src/, app/, lib.rs.
    assert_eq!(app.git_changes.entries.len(), 3, "src/, app/, lib.rs");
    assert!(app.git_changes.folded.contains("src/app"));
    assert_eq!(
        app.git_changes.selected, 1,
        "the folded directory keeps the cursor"
    );

    app.toggle_git_changes_fold();
    assert_eq!(app.git_changes.entries.len(), 4, "unfolded again");
}

#[test]
fn folding_a_top_directory_hides_everything_below_it() {
    let mut app = app_with(vec![
        change("src/app/a.rs", Stage::Staged, 'A'),
        change("src/lib.rs", Stage::Staged, 'M'),
    ]);
    app.git_changes.selected = 0;
    app.toggle_git_changes_fold();
    assert_eq!(app.git_changes.entries.len(), 1, "the folded src/ only");
    assert!(matches!(
        &app.git_changes.entries[0],
        ChangeRow::Dir { path, files: 2, .. } if path == "src"
    ));
}

#[test]
fn folding_from_a_file_folds_the_directory_holding_it() {
    let mut app = app_with(vec![change("src/app/a.rs", Stage::Staged, 'A')]);
    app.git_changes.selected = 2;
    app.toggle_git_changes_fold();
    // `app/` folded, so `a.rs` is gone and the cursor sits on `app/`.
    assert_eq!(app.git_changes.entries.len(), 2);
    assert!(matches!(
        &app.git_changes.entries[1],
        ChangeRow::Dir { path, .. } if path == "src/app"
    ));
    assert_eq!(app.git_changes.selected, 1);
}

#[test]
fn filter_keeps_only_matching_paths() {
    let mut app = app_with(vec![
        change("src/a.rs", Stage::Staged, 'A'),
        change("docs/b.md", Stage::Unstaged, 'M'),
    ]);
    app.git_changes.query = "b.md".into();
    app.rebuild_git_changes_rows();
    let paths: Vec<&str> = app
        .git_changes
        .entries
        .iter()
        .filter_map(|row| match row {
            ChangeRow::File { index, .. } => Some(app.git_changes.changes[*index].path.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(paths, vec!["docs/b.md"]);
    // The empty staged group is gone, not drawn as an empty header.
    assert_eq!(app.git_changes.entries.len(), 2, "docs/, b.md");
}

#[test]
fn enter_opens_the_diff_and_i_returns_to_the_prompt() {
    let dir = std::env::temp_dir().join(format!(
        "eix-git-changes-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("notes.md"), "hello\nworld\n").unwrap();

    let mut app = app_with(vec![change("notes.md", Stage::Untracked, '?')]);
    app.git_changes.cwd = Some(dir.clone());
    app.focus_git_changes();
    let tx = tx();

    app.handle_git_changes_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    // `Enter` on a file hands the panes a line cursor, lazygit's staging
    // view; `O` is what still opens the full text in this window.
    assert!(app.git_changes.stage_view.is_some(), "line cursor opened");
    assert!(app.text_view.is_none(), "no overlay for a file");
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);
    assert!(app.git_changes.stage_view.is_none(), "Esc leaves the lines");
    assert!(app.focus == Focus::GitChanges, "Esc stays in the window");

    // `o` now hands the file to an external tool; the overlay moved to `O`.
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('O'), KeyModifiers::NONE), &tx);
    let view = app.text_view.as_ref().expect("diff overlay");
    assert_eq!(view.lines, vec!["+hello", "+world"]);

    // `i` in the working tree is lazygit's ignore-file, not the way out:
    // it writes the path into `.gitignore` and stays in the window.
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('i'), KeyModifiers::NONE), &tx);
    assert!(app.focus == Focus::GitChanges, "i no longer closes files");
    assert_eq!(
        std::fs::read_to_string(dir.join(".gitignore")).unwrap_or_default(),
        "notes.md\n"
    );
    assert!(app.status.contains("ignored notes.md"), "{}", app.status);

    // `q` is still the way back to the prompt.
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE), &tx);
    assert!(matches!(app.focus, Focus::Input));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn tab_folds_inside_the_panel_and_space_never_starts_a_chord() {
    let mut app = app_with(vec![change("src/a.rs", Stage::Staged, 'A')]);
    app.git_changes.enabled = true;
    app.focus_git_changes();
    app.git_changes.selected = 1;
    let tx = tx();

    app.handle_git_changes_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE), &tx);
    assert!(!app.pending_leader, "Tab never starts a chord");
    assert!(app.git_changes.folded.contains("src"));

    app.handle_git_changes_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE), &tx);
    assert!(!app.git_changes.folded.contains("src"));

    // The window has no leader: `Space` does not arm a chord here, so it is
    // free to be the stage key instead of a prefix.
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
    assert!(
        !app.pending_leader,
        "the git window resolves every key itself"
    );
    assert!(!app.git_changes.folded.contains("src"));
}

#[test]
fn esc_closes_the_panel_because_space_is_no_longer_a_chord() {
    let mut app = app_with(vec![change("src/a.rs", Stage::Staged, 'A')]);
    app.git_changes.enabled = true;
    app.focus_git_changes();
    let tx = tx();
    // A leftover leader chord must not close the window: the
    // leader belongs to the prompt, and Esc is the way out of here.
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE), &tx);
    assert!(app.git_changes.enabled, "no chord fires in here");
    assert!(!app.pending_leader);
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);
    assert!(
        matches!(app.focus, Focus::Input),
        "Esc hands the keys back, closing the window when it is full-frame"
    );
}

#[test]
fn a_window_opened_from_normal_mode_closes_back_into_normal_mode() {
    let mut app = app_with(vec![change("src/a.rs", Stage::Staged, 'A')]);
    let tx = tx();
    app.input.enter_normal();

    app.toggle_git_changes();
    assert!(app.git_changes.enabled && app.git_changes.fullscreen);
    assert!(matches!(app.focus, Focus::GitChanges));

    // `Esc` closes the window; normal mode has to survive it, or the next
    // `j`/`dd` would be typed into the draft.
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);
    assert!(!app.git_changes.enabled, "the window closed");
    assert!(
        matches!(app.focus, Focus::Input),
        "the prompt takes the keys"
    );
    assert_eq!(app.input.mode(), Mode::Normal, "back in normal mode");

    // Opening from insert mode still lands in insert on the way back.
    app.input.enter_insert();
    app.toggle_git_changes();
    app.toggle_git_changes();
    assert_eq!(app.input.mode(), Mode::Insert);
}

#[test]
fn a_pending_leader_is_dropped_inside_the_panel() {
    // A prefix armed outside must not fire a TUI action from in here.
    let mut app = App::new(None);
    app.git_changes.enabled = true;
    app.focus_git_changes();
    app.begin_leader();
    let tx = tx();
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE), &tx);
    assert!(app.git_changes.enabled, "the chord did not close the panel");
    assert!(!app.pending_leader);
}

#[test]
fn tab_reaches_the_panel_through_the_global_key_dispatch() {
    // The panel is not exempt from global bindings: `Tab` has to survive
    // them and land on the fold, the way a real keypress does.
    let mut app = app_with(vec![change("src/a.rs", Stage::Staged, 'A')]);
    app.git_changes.enabled = true;
    app.focus_git_changes();
    app.git_changes.selected = 1;
    let tx = tx();

    app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE), &tx);
    assert!(app.git_changes.folded.contains("src"));
    assert!(matches!(app.focus, Focus::GitChanges), "focus stays put");
}

#[test]
fn the_configured_position_decides_which_side_the_panel_takes() {
    let mut app = App::new(None);
    let area = Rect::new(0, 0, 120, 30);

    app.set_git_changes_layout(GitChangesPosition::Left, Some(40), None);
    app.set_git_changes_enabled(true);
    let (panel, panes) = app.git_changes_body_split(area).expect("left split");
    assert_eq!(panel.x, 0);
    assert_eq!(panel.width, 40);
    assert_eq!(panes.x, 40);

    app.set_git_changes_layout(GitChangesPosition::Right, Some(40), None);
    let (panel, panes) = app.git_changes_body_split(area).expect("right split");
    assert_eq!(panes.x, 0);
    assert_eq!(panel.x, 80);
    assert_eq!(panel.width, 40);
}

#[test]
fn the_panel_hides_when_its_width_would_squeeze_the_panes() {
    let mut app = App::new(None);
    app.set_git_changes_layout(GitChangesPosition::Left, Some(40), None);
    app.set_git_changes_enabled(true);
    assert!(app
        .git_changes_body_split(Rect::new(0, 0, 76, 30))
        .is_some());
    assert!(app
        .git_changes_body_split(Rect::new(0, 0, 75, 30))
        .is_none());
    assert!(app
        .git_changes_body_split(Rect::new(0, 0, 120, 2))
        .is_none());
}

#[test]
fn the_panes_preview_the_change_under_the_cursor() {
    let (mut app, dir) = preview_app();
    // The tree sorts by name: `notes.md`, `src/`, `src/a.rs`.
    assert_eq!(app.git_changes.entries.len(), 3);
    let tx = tx();

    // The cursor opens on `notes.md`, whose diff the panes show.
    app.refresh_git_changes_preview();
    assert_eq!(preview_lines(&mut app), vec!["+hello"]);

    // `j` onto `src/` splices every file under it into one diff.
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE), &tx);
    let lines = preview_lines(&mut app);
    assert_eq!(lines, vec!["── ? src/a.rs", "+fn a() {}"]);

    // And on into the file itself: the preview follows.
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE), &tx);
    assert_eq!(preview_lines(&mut app), vec!["+fn a() {}"]);

    // Coming back up restores the directory view.
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::NONE), &tx);
    let lines = preview_lines(&mut app);
    assert_eq!(lines, vec!["── ? src/a.rs", "+fn a() {}"]);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_preview_is_only_drawn_while_the_panel_has_focus() {
    let mut app = App::new(None);
    app.set_git_changes_layout(GitChangesPosition::Left, Some(40), None);
    app.set_git_changes_enabled(true);
    assert!(
        !app.git_changes_preview_active(),
        "sessions while unfocused"
    );

    app.focus_git_changes();
    assert!(app.git_changes_preview_active(), "the panes preview git");

    let tx = tx();
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);
    assert!(matches!(app.focus, Focus::Input));
    assert!(
        !app.git_changes_preview_active(),
        "Esc brings sessions back"
    );
}

#[test]
fn focusing_the_panel_replaces_the_panes_with_the_preview() {
    let (mut app, dir) = preview_app();
    app.views.push(SessionView::new(
        Session::new("s1", "session s1", "/tmp"),
        Vec::new(),
    ));
    app.connected = true;
    // Onto `src/a.rs`, the last row of the tree.
    app.git_changes.selected = 2;

    let backend = ratatui::backend::TestBackend::new(100, 20);
    let mut terminal = ratatui::Terminal::new(backend).unwrap();
    terminal.draw(|frame| app.draw(frame)).unwrap();
    let buffer = terminal.backend().buffer();
    let mut screen = String::new();
    for y in 0..buffer.area.height {
        for x in 0..buffer.area.width {
            screen.push_str(buffer[(x, y)].symbol());
        }
        screen.push('\n');
    }
    assert!(screen.contains("+fn a() {}"), "preview body: {screen}");
    assert!(
        !screen.contains("session s1"),
        "the panes hand their columns to the preview: {screen}"
    );

    // `Esc` brings the session straight back, with no state to unwind.
    let tx = tx();
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);
    terminal.draw(|frame| app.draw(frame)).unwrap();
    let buffer = terminal.backend().buffer();
    let mut screen = String::new();
    for y in 0..buffer.area.height {
        for x in 0..buffer.area.width {
            screen.push_str(buffer[(x, y)].symbol());
        }
        screen.push('\n');
    }
    assert!(screen.contains("session s1"), "session restored: {screen}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_preview_is_built_once_per_cursor_move() {
    let (mut app, dir) = preview_app();
    // Onto `src/a.rs`.
    app.git_changes.selected = 2;
    assert_eq!(preview_lines(&mut app), vec!["+fn a() {}"]);

    // Editing the file between frames must not show up until the cursor
    // moves: a rebuild per frame would shell out to `git`/the filesystem
    // on every keystroke.
    std::fs::write(dir.join("src/a.rs"), "fn a() { changed }\n").unwrap();
    assert_eq!(
        preview_lines(&mut app),
        vec!["+fn a() {}"],
        "cached body is reused"
    );

    // Moving away and back rebuilds it.
    app.move_git_changes(-1);
    preview_lines(&mut app);
    app.move_git_changes(1);
    assert_eq!(
        preview_lines(&mut app),
        vec!["+fn a() { changed }"],
        "the cache is keyed by row"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn set_git_changes_layout_clamps_the_width() {
    let mut app = App::new(None);
    app.set_git_changes_layout(GitChangesPosition::Left, Some(4), None);
    assert_eq!(
        app.git_changes.width,
        Some(eix_core::GitChangesConfig::MIN_WIDTH)
    );
    app.set_git_changes_layout(GitChangesPosition::Left, Some(400), None);
    assert_eq!(
        app.git_changes.width,
        Some(eix_core::GitChangesConfig::MAX_WIDTH)
    );

    // The share is clamped to its own bounds, so a stale or hand-edited
    // value cannot squeeze the preview or starve the window.
    app.set_git_changes_layout(GitChangesPosition::Left, None, Some(1));
    assert_eq!(
        app.git_changes.percent,
        Some(eix_core::GitChangesConfig::MIN_PERCENT)
    );
    app.set_git_changes_layout(GitChangesPosition::Left, None, Some(99));
    assert_eq!(
        app.git_changes.percent,
        Some(eix_core::GitChangesConfig::MAX_PERCENT)
    );
}

#[test]
fn the_configured_percent_replaces_the_default_share() {
    let mut app = App::new(None);
    app.set_git_changes_layout(GitChangesPosition::Left, None, Some(40));
    app.set_git_changes_enabled(true);

    let (panel, panes) = app
        .git_changes_body_split(Rect::new(0, 0, 200, 40))
        .expect("wide split");
    assert_eq!(panel.width, 80);
    assert_eq!(panes.width, 120);

    // The share follows the frame, and the full-frame window keeps it.
    app.git_changes.fullscreen = true;
    let (panel, panes) = app
        .git_changes_body_split(Rect::new(0, 0, 120, 40))
        .expect("full-frame split");
    assert_eq!(panel.width, 48);
    assert_eq!(panes.width, 72);

    // A pinned width still wins over the share.
    app.set_git_changes_layout(GitChangesPosition::Left, Some(30), Some(40));
    let (panel, _) = app
        .git_changes_body_split(Rect::new(0, 0, 200, 40))
        .expect("pinned split");
    assert_eq!(panel.width, 30);
}

#[test]
fn the_unset_width_takes_25_percent_of_the_frame() {
    let mut app = App::new(None);
    app.set_git_changes_layout(GitChangesPosition::Left, None, None);
    app.set_git_changes_enabled(true);

    // 25% of the body, so the window reads as a sidebar on a wide terminal
    // instead of a second pane.
    let (panel, panes) = app
        .git_changes_body_split(Rect::new(0, 0, 200, 40))
        .expect("wide split");
    assert_eq!(panel.width, 50);
    assert_eq!(panes.width, 150);

    // The share scales with the frame instead of pinning one column count,
    // but never drops below the floor two segments need.
    let (panel, _) = app
        .git_changes_body_split(Rect::new(0, 0, 60, 40))
        .expect("narrow split");
    assert_eq!(panel.width, eix_core::GitChangesConfig::MIN_WIDTH);

    // The window opens the same split over the whole frame, so the edge
    // between the bands and the preview stays where the sidebar put it.
    app.git_changes.fullscreen = true;
    let (panel, panes) = app
        .git_changes_body_split(Rect::new(0, 0, 120, 40))
        .expect("full-frame split");
    assert_eq!(panel.width, 30);
    assert_eq!(panes.width, 90);
}

#[test]
fn a_selected_diff_line_becomes_a_zero_context_patch() {
    let diff: Vec<String> = [
        "diff --git a/a.txt b/a.txt",
        "--- a/a.txt",
        "+++ b/a.txt",
        "@@ -1,3 +1,3 @@",
        " one",
        "-two",
        "+TWO",
        " three",
    ]
    .iter()
    .map(|line| line.to_string())
    .collect();

    // The `+TWO` line, picked on its own: the headers are kept and the hunk
    // starts where the remaining context starts, so the insertion lands in
    // front of ` three` without dragging the `-two` the cursor skipped.
    let (count, patch) = line_patch(&diff, 6..=6).expect("a patch");
    assert_eq!(count, 1);
    assert_eq!(
        patch,
        concat!(
            "diff --git a/a.txt b/a.txt\n",
            "--- a/a.txt\n",
            "+++ b/a.txt\n",
            "@@ -3,1 +2,2 @@\n",
            "+TWO\n",
            " three\n"
        )
    );

    // Both halves picked together stay one replacement; the context the
    // cursor did not need is kept because it still has to match.
    let (count, patch) = line_patch(&diff, 5..=6).expect("a patch");
    assert_eq!(count, 2);
    assert_eq!(
        patch,
        concat!(
            "diff --git a/a.txt b/a.txt\n",
            "--- a/a.txt\n",
            "+++ b/a.txt\n",
            "@@ -1,3 +1,3 @@\n",
            " one\n",
            "-two\n",
            "+TWO\n",
            " three\n"
        )
    );

    // A context line carries no change, so there is nothing to stage.
    assert!(line_patch(&diff, 4..=4).is_none());
    // Neither does a selection that never touches the hunk.
    assert!(line_patch(&diff, 0..=0).is_none());
}
