use super::*;

#[test]
fn a_new_branch_name_is_typed_in_a_dialog_over_the_bands() {
    let mut app = app_with(vec![change("a.txt", Stage::Unstaged, 'M')]);
    // The dialog is part of the whole frame, so it only shows up through
    // `draw`; the window also keeps the panel on a terminal this narrow.
    app.git_changes.enabled = true;
    app.git_changes.fullscreen = true;
    app.focus_git_changes();
    app.select_panel(Panel::Branches);
    let backend = ratatui::backend::TestBackend::new(80, 20);
    let mut terminal = ratatui::Terminal::new(backend).unwrap();
    terminal.draw(|frame| app.draw(frame)).unwrap();
    let plain = app.git_changes.section_areas;
    let tx = tx();

    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE), &tx);
    assert!(matches!(
        app.git_changes.input.as_ref().map(|input| input.kind),
        Some(GitChangesInputKind::NewBranch)
    ));
    for ch in "feature".chars() {
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE), &tx);
    }
    assert_eq!(
        app.git_changes
            .input
            .as_ref()
            .map(|input| input.input.text.clone()),
        Some("feature".into())
    );

    // Typing never reflows the panel, and the typed name is not inlined at
    // the bottom of it: the dialog owns the text instead.
    terminal.draw(|frame| app.draw(frame)).unwrap();
    assert_eq!(
        app.git_changes.section_areas, plain,
        "the dialog keeps the bands"
    );
    let buffer = terminal.backend().buffer();
    let mut screen = String::new();
    for y in 0..buffer.area.height {
        for x in 0..buffer.area.width {
            screen.push_str(buffer[(x, y)].symbol());
        }
        screen.push('\n');
    }
    // The typed name lives in the dialog, under its own title and hint,
    // instead of on the panel's last row.
    assert!(screen.contains("new branch"), "dialog title: {screen}");
    assert!(screen.contains("Enter creates"), "dialog hint: {screen}");
    assert!(
        screen.contains("╭ new branch"),
        "the dialog is a bordered popup: {screen}"
    );
}

#[test]
fn m_merges_a_branch_only_after_confirming() {
    let mut app = app_with(vec![change("a.txt", Stage::Unstaged, 'M')]);
    app.git_changes.branch_rows = vec![
        BranchRow {
            name: "main".into(),
            current: true,
            ..BranchRow::default()
        },
        BranchRow {
            name: "feature".into(),
            ..BranchRow::default()
        },
    ];
    app.focus_git_changes();
    app.select_panel(Panel::Branches);
    let tx = tx();
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('M'), KeyModifiers::NONE), &tx);
    assert!(
        app.git_changes.confirm.is_none(),
        "the current branch is no target"
    );
    assert!(app.status.contains("pick another"));

    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE), &tx);
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('M'), KeyModifiers::NONE), &tx);
    let confirm = app.git_changes.confirm.as_ref().expect("a prompt");
    assert_eq!(confirm.args, vec!["merge", "feature"]);
}

#[test]
fn enter_checks_out_the_branch_and_space_still_closes_the_window() {
    let dir = scratch_repo();
    let git = |args: &[&str]| {
        let ok = std::process::Command::new("git")
            .args(args)
            .current_dir(&dir)
            .output()
            .unwrap()
            .status
            .success();
        assert!(ok, "git {args:?} failed");
    };
    git(&["branch", "feature"]);

    let mut app = App::new(None);
    app.git_changes.cwd = Some(dir.clone());
    app.git_changes.branch_rows = vec![
        BranchRow {
            name: "main".into(),
            current: true,
            ..BranchRow::default()
        },
        BranchRow {
            name: "feature".into(),
            ..BranchRow::default()
        },
    ];
    app.git_changes.enabled = true;
    app.focus_git_changes();
    app.select_panel(Panel::Branches);
    let tx = tx();

    // `Space` is not a leader in here, so it cannot close the window from
    // the branch band either; it is lazygit's select key instead, which
    // only reports that the checked-out branch is already current.
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
    assert!(!app.pending_leader, "no chord starts inside the window");
    assert!(
        app.git_changes.op.is_none(),
        "Space on the current branch runs nothing"
    );
    assert!(app.status.contains("already on main"));
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE), &tx);
    assert!(app.git_changes.enabled, "no chord closed the window");

    // Enter on the checked-out branch only says so.
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    assert!(
        app.git_changes.op.is_none(),
        "no checkout of the current branch"
    );
    assert!(app.status.contains("already on main"));

    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE), &tx);
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    assert!(app.git_changes.op.is_some(), "the switch is running");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while app.git_changes.op.is_some() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(20));
        app.refresh_git_changes();
    }
    assert!(app.git_changes.op.is_none(), "the switch finished");
    assert_eq!(
        scan_changes(&dir).branch.head.as_deref(),
        Some("feature"),
        "feature is checked out"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn space_selects_a_commit_a_tag_a_stash_and_a_remote_branch() {
    let dir = scratch_repo();
    let head = git_capture(&dir, &["rev-parse", "HEAD"])
        .expect("HEAD")
        .trim()
        .to_string();
    let mut app = App::new(None);
    app.git_changes.cwd = Some(dir.clone());
    app.git_changes.commit_rows = vec![CommitRow {
        hash: head,
        short: "abc1234".into(),
        ..CommitRow::default()
    }];
    app.git_changes.tag_rows = vec![LineRow {
        key: "v1".into(),
        text: "v1".into(),
        ..LineRow::default()
    }];
    app.git_changes.stash_rows = vec![StashRow {
        reference: "stash@{0}".into(),
        ..StashRow::default()
    }];
    app.git_changes.remote_branch_rows = vec![LineRow {
        key: "origin/feature".into(),
        text: "origin/feature".into(),
        ..LineRow::default()
    }];
    app.git_changes.enabled = true;
    app.focus_git_changes();
    let tx = tx();
    let select = |app: &mut App| {
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
        let started = app.git_changes.op.is_some();
        // Detach the running write so the next panel gets a clean slate.
        app.git_changes.op = None;
        started
    };

    for panel in [
        Panel::Commits,
        Panel::Tags,
        Panel::Stash,
        Panel::RemoteBranches,
    ] {
        app.select_panel(panel);
        assert!(select(&mut app), "Space runs select in {panel:?}");
    }

    // Select applies a stash; it does not pop it.
    app.select_panel(Panel::Stash);
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
    assert!(app.status.contains("stash apply"), "{}", app.status);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn push_asks_first_and_offers_force_with_lease_when_rejected() {
    let mut app = app_with(Vec::new());
    app.git_changes.cwd = Some(std::env::temp_dir());
    app.git_changes.branch.head = Some("main".into());
    app.git_changes.branch.upstream = Some("origin/main".into());
    app.focus_git_changes();
    let tx = tx();

    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('P'), KeyModifiers::NONE), &tx);
    let confirm = app.git_changes.confirm.as_ref().expect("a prompt");
    assert_eq!(confirm.args, vec!["push"], "the plain push waits for y");
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE), &tx);
    assert!(app.git_changes.op.is_none(), "n cancels the push");

    // A branch without an upstream is pushed with `-u` instead.
    app.git_changes.branch.upstream = None;
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('P'), KeyModifiers::NONE), &tx);
    let confirm = app.git_changes.confirm.as_ref().expect("a prompt");
    assert_eq!(confirm.args, vec!["push", "-u", "origin", "main"]);
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE), &tx);

    // The word git uses for "the remote moved on" brings the lease form up
    // instead of only reporting the rejection.
    let (op_tx, rx) = std::sync::mpsc::channel();
    op_tx
        .send(OpResult {
            ok: false,
            summary: "git push failed".into(),
            detail: "! [rejected] main -> main (non-fast-forward)".into(),
            head_before: None,
            follow_up: None,
            force_clear: false,
        })
        .unwrap();
    app.git_changes.force_push_retry = Some(vec!["push".into(), "--force-with-lease".into()]);
    app.git_changes.op = Some(GitChangesOp { rx });
    app.refresh_git_changes();

    let confirm = app.git_changes.confirm.as_ref().expect("the retry prompt");
    assert_eq!(confirm.args, vec!["push", "--force-with-lease"]);
    assert!(app.status.contains("force push"), "{}", app.status);
}

#[test]
fn n_adds_a_worktree_from_the_typed_path() {
    let dir = scratch_repo();
    let target = dir.join("linked");
    let mut app = App::new(None);
    app.git_changes.cwd = Some(dir.clone());
    // The prefill reads the branch the scan reported; without a scan it
    // falls back to `task`, so set it here to cover the real path.
    app.git_changes.branch.head = Some("main".into());
    app.git_changes.enabled = true;
    app.focus_git_changes();
    app.select_panel(Panel::Worktrees);
    let tx = tx();

    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE), &tx);
    assert!(matches!(
        app.git_changes.input.as_ref().map(|input| input.kind),
        Some(GitChangesInputKind::NewWorktree)
    ));
    // `n` prefills eix's own layout; a typed path replaces it.
    assert_eq!(
        app.git_changes
            .input
            .as_ref()
            .map(|input| input.input.text.clone()),
        Some(".worktrees/main".into())
    );
    app.handle_git_changes_key(
        KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL),
        &tx,
    );
    for ch in target.to_string_lossy().chars() {
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE), &tx);
    }
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    assert!(app.git_changes.input.is_none());

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while app.git_changes.op.is_some() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(20));
        app.refresh_git_changes();
    }
    assert!(app.git_changes.op.is_none(), "the worktree add finished");
    assert!(target.join("a.txt").exists(), "the linked checkout landed");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A worktree row says whether the checkout is dirty, so a row can be judged
/// safe to remove without entering it first.
#[test]
fn a_worktree_row_reports_whether_its_checkout_is_dirty() {
    let dir = scratch_repo();
    // Outside the repository: a checkout created inside it would leave the
    // main worktree dirty with the untracked directory, which is exactly why
    // eix's own layout uses the ignored `.worktrees/`.
    let linked = dir.with_file_name(format!(
        "{}-linked",
        dir.file_name().unwrap().to_string_lossy()
    ));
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
    git(&[
        "worktree",
        "add",
        "-q",
        linked.to_str().unwrap(),
        "-b",
        "topic",
    ]);

    // Both checkouts start clean.
    let rows = scan_worktrees(&dir);
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert!(
        rows.iter().all(|row| row.text.contains("· clean")),
        "fresh checkouts read clean: {rows:?}"
    );

    // Only the linked one is dirtied, so the two rows must differ.
    std::fs::write(linked.join("a.txt"), "changed\n").unwrap();
    let rows = scan_worktrees(&dir);
    let dirty = rows
        .iter()
        .find(|row| row.key.ends_with("linked"))
        .expect("the linked worktree");
    assert!(dirty.text.contains("· dirty"), "{}", dirty.text);
    let main = rows
        .iter()
        .find(|row| !row.key.ends_with("linked"))
        .expect("the main worktree");
    assert!(main.text.contains("· clean"), "{}", main.text);

    let _ = std::fs::remove_dir_all(&dir);
}

/// `p` prunes only when a listed checkout is actually gone, and the git call
/// is `worktree prune` rather than a `remove` that would fail.
#[test]
fn p_prunes_worktrees_whose_directory_is_gone() {
    let dir = scratch_repo();
    let mut app = app_with(Vec::new());
    app.git_changes.cwd = Some(dir.clone());
    app.git_changes.worktree_rows = vec![LineRow {
        key: dir.join("still-here").to_string_lossy().into_owned(),
        ..LineRow::default()
    }];
    std::fs::create_dir_all(dir.join("still-here")).unwrap();
    app.focus_git_changes();
    app.select_panel(Panel::Worktrees);
    let tx = tx();

    // Nothing missing: no command runs.
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::NONE), &tx);
    assert!(app.git_changes.op.is_none(), "no prune without a gap");
    assert!(app.status.contains("no missing"), "{}", app.status);

    // A row whose directory was deleted by hand is what `d` cannot clear.
    app.git_changes.worktree_rows.push(LineRow {
        key: dir.join("vanished").to_string_lossy().into_owned(),
        ..LineRow::default()
    });
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::NONE), &tx);
    assert!(app.git_changes.op.is_some(), "the prune started");
    assert!(app.status.contains("pruning 1"), "{}", app.status);

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while app.git_changes.op.is_some() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(20));
        app.refresh_git_changes();
    }
    assert!(
        app.status.contains("worktree prune"),
        "git worktree prune ran: {}",
        app.status
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// `N` opens a second session in the checkout; `Space`/`Enter` move this one.
/// The command carries the path, which is what a parallel task needs.
#[test]
fn capital_n_starts_a_session_in_the_worktree() {
    let dir = scratch_repo();
    let linked = dir.join("linked");
    std::fs::create_dir_all(&linked).unwrap();
    let mut app = app_with(Vec::new());
    app.git_changes.cwd = Some(dir.clone());
    app.git_changes.worktree_rows = vec![LineRow {
        key: linked.to_string_lossy().into_owned(),
        ..LineRow::default()
    }];
    app.git_changes.flat[Panel::Worktrees.index()].selected = 0;
    app.focus_git_changes();
    app.select_panel(Panel::Worktrees);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();

    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('N'), KeyModifiers::NONE), &tx);
    match rx.try_recv() {
        Ok(Command::Create { cwd, name, .. }) => {
            assert_eq!(cwd.as_deref(), Some(linked.as_path()));
            assert_eq!(name.as_deref(), Some("linked"));
        }
        Ok(_) => panic!("expected a session create, got another command"),
        Err(err) => panic!("expected a session create, got {err}"),
    }

    // A checkout that no longer exists is refused, pointing at `p`.
    app.git_changes.worktree_rows[0].key = dir.join("gone").to_string_lossy().into_owned();
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('N'), KeyModifiers::NONE), &tx);
    assert!(rx.try_recv().is_err(), "no session for a missing checkout");
    assert!(app.status.contains("p prunes it"), "{}", app.status);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn only_the_rows_that_fit_are_built() {
    // A big working tree: building a styled line per file per frame is what
    // made browsing stall. One band must only pay for what it shows.
    let changes = (0..500)
        .map(|index| change(&format!("src/f{index}.rs"), Stage::Unstaged, 'M'))
        .collect();
    let mut app = app_with(changes);
    app.git_changes.enabled = true;
    app.focus_git_changes();
    let backend = ratatui::backend::TestBackend::new(40, 20);
    let mut terminal = ratatui::Terminal::new(backend).unwrap();
    terminal
        .draw(|frame| app.draw_git_changes(frame, Rect::new(0, 0, 40, 20)))
        .unwrap();
    let visible = app.git_changes.section_areas[0].height.saturating_sub(1) as usize;
    let hits = app
        .git_changes
        .rows
        .iter()
        .filter(|hit| hit.panel == Panel::Files)
        .count();
    assert!(visible > 0);
    assert!(
        hits <= visible,
        "{hits} rows built for a {visible}-row band"
    );
    assert!(hits > 0, "the visible rows are still drawn");
}

#[test]
fn a_click_on_a_band_tab_switches_that_band() {
    let mut app = app_with(vec![change("a.txt", Stage::Unstaged, 'M')]);
    app.git_changes.branch_rows = vec![BranchRow {
        name: "main".into(),
        current: true,
        ..BranchRow::default()
    }];
    app.set_git_changes_enabled(true);
    app.focus_git_changes();
    let backend = ratatui::backend::TestBackend::new(60, 24);
    let mut terminal = ratatui::Terminal::new(backend).unwrap();
    terminal
        .draw(|frame| app.draw_git_changes(frame, Rect::new(0, 0, 40, 24)))
        .unwrap();

    let tab = app
        .git_changes
        .tabs
        .iter()
        .find(|tab| tab.panel == Panel::Branches)
        .copied()
        .expect("the branches tab is drawn");
    assert!(tab.rect.width > 0, "the tab has a hit box");
    assert!(
        app.git_changes_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: tab.rect.x,
            row: tab.rect.y,
            modifiers: KeyModifiers::NONE,
        }),
        "the click landed in the panel"
    );
    assert_eq!(app.git_changes.panel, Panel::Branches);
    assert_eq!(
        app.git_changes.band[Section::Middle.index()],
        Panel::Branches,
        "the band remembers the panel the tab switched it to"
    );
}

#[test]
fn the_focused_window_looks_different_from_the_background_one() {
    // The window hands the keys to the panel; that has to be visible on the
    // frame itself, not only in what `Tab` does next.
    let mut app = app_with(vec![change("a.txt", Stage::Unstaged, 'M')]);
    app.set_git_changes_enabled(true);
    let area = Rect::new(0, 0, 40, 20);
    let render = |app: &mut App| {
        let backend = ratatui::backend::TestBackend::new(60, 24);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| app.draw_git_changes(frame, area))
            .unwrap();
        let buffer = terminal.backend().buffer();
        let tab = app
            .git_changes
            .tabs
            .iter()
            .find(|tab| tab.panel == app.git_changes.panel)
            .expect("the shown panel has a tab");
        // Every painted background is collected, since a band's cursor row
        // is only as wide as its spans.
        let backgrounds = (0..buffer.area.height)
            .flat_map(|y| (0..buffer.area.width).map(move |x| (x, y)))
            .map(|(x, y)| buffer[(x, y)].bg)
            .collect::<Vec<_>>();
        (
            // The left border runs past the title row.
            buffer[(0, 1)].fg,
            buffer[(0, 1)].symbol().to_string(),
            buffer[(tab.rect.x, tab.rect.y)].modifier,
            backgrounds,
        )
    };

    app.focus = Focus::Transcript;
    let (quiet_border, quiet_edge, quiet_tab, quiet_backgrounds) = render(&mut app);
    app.focus_git_changes();
    let (live_border, live_edge, live_tab, live_backgrounds) = render(&mut app);

    assert_eq!(live_edge, "┊", "the focused window wears the dashed ring");
    assert_eq!(
        quiet_edge,
        glyphs::current().vrule,
        "the unfocused window keeps its quiet edge"
    );
    assert_ne!(
        live_border, quiet_border,
        "the border says which window is live"
    );
    assert!(
        live_tab.contains(Modifier::BOLD) && !quiet_tab.contains(Modifier::BOLD),
        "the active band's tab is emphasised only while the window is live"
    );
    assert!(
        !live_tab.contains(Modifier::REVERSED),
        "the tab is a label, not the cursor: the selected row below carries that"
    );
    assert!(
        live_backgrounds
            .iter()
            .any(|background| !quiet_backgrounds.contains(background)),
        "the cursor row says which window is live"
    );

    // Every band draws its own box now, and the focused band's box takes the
    // accent edge: which band owns the keys is readable from its outline, not
    // only from the cursor row inside it.
    let edge_of = |app: &mut App, section: Section| {
        let backend = ratatui::backend::TestBackend::new(60, 24);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| app.draw_git_changes(frame, area))
            .unwrap();
        let band = app.git_changes.section_areas[section.index()];
        let buffer = terminal.backend().buffer();
        (
            buffer[(band.x, band.y)].fg,
            buffer[(band.x, band.y)].symbol().to_string(),
        )
    };
    app.focus_git_changes();
    app.select_panel(Panel::Files);
    let (live_files_edge, corner) = edge_of(&mut app, Section::Top);
    assert_eq!(corner, "╭", "the band is a box with a rounded corner");
    let (quiet_branches_edge, _) = edge_of(&mut app, Section::Middle);
    assert_ne!(
        live_files_edge, quiet_branches_edge,
        "the focused band's box is highlighted, the others stay quiet"
    );

    // Moving the keys to another band moves the highlight with them.
    app.select_panel(Panel::Branches);
    let (moved_files_edge, _) = edge_of(&mut app, Section::Top);
    let (moved_branches_edge, _) = edge_of(&mut app, Section::Middle);
    assert_eq!(
        moved_files_edge, quiet_branches_edge,
        "the band that lost the keys goes quiet"
    );
    assert_eq!(
        moved_branches_edge, live_files_edge,
        "the band that took the keys lights up"
    );
}

#[test]
fn a_rescan_keeps_the_cursor_on_the_same_path() {
    let cwd = std::path::PathBuf::from("/tmp/eix-rescan-anchor");
    let mut app = app_with(vec![
        change("src/a.rs", Stage::Unstaged, 'M'),
        change("src/b.rs", Stage::Unstaged, 'M'),
    ]);
    app.git_changes.cwd = Some(cwd.clone());
    // Onto `src/b.rs`; staging it renumbers every row below `src/a.rs`.
    let index = app
        .git_changes
        .entries
        .iter()
        .position(|row| {
            row_key(row, &app.git_changes.changes) == Some(RowKey::File("src/b.rs".into()))
        })
        .expect("the file row");
    app.git_changes.selected = index;

    app.git_changes_scan = Some(scan_result(
        &cwd,
        vec![
            change("src/a.rs", Stage::Unstaged, 'M'),
            change("src/b.rs", Stage::Staged, 'M'),
        ],
    ));
    app.refresh_git_changes();

    assert_eq!(
        app.files_row_path(app.git_changes.selected).as_deref(),
        Some("src/b.rs"),
        "the cursor followed the path into its new stage"
    );
    assert!(
        app.git_changes.preview_stale,
        "a moved row invalidates the diff"
    );
}

#[test]
fn a_rescan_with_unchanged_rows_keeps_the_cached_diff() {
    let cwd = std::path::PathBuf::from("/tmp/eix-rescan-cache");
    let mut app = app_with(vec![change("src/a.rs", Stage::Unstaged, 'M')]);
    app.git_changes.cwd = Some(cwd.clone());
    app.git_changes_scan = Some(scan_result(
        &cwd,
        vec![change("src/a.rs", Stage::Unstaged, 'M')],
    ));
    app.refresh_git_changes();
    assert!(
        !app.git_changes.preview_stale,
        "an unchanged tree keeps the diff already on screen"
    );

    // The same path with a new status code is a different row.
    app.git_changes_scan = Some(scan_result(
        &cwd,
        vec![change("src/a.rs", Stage::Staged, 'M')],
    ));
    app.refresh_git_changes();
    assert!(app.git_changes.preview_stale);
}

#[test]
fn a_running_write_blocks_another_one_and_keeps_the_confirmation() {
    let mut app = app_with(vec![change("a.txt", Stage::Unstaged, 'M')]);
    app.git_changes.cwd = Some(std::path::PathBuf::from("/tmp/eix-op-in-flight"));
    app.git_changes.confirm = Some(GitChangesConfirm {
        summary: "discard a.txt".into(),
        args: vec!["checkout".into(), "a.txt".into()],
        then: Vec::new(),
    });
    // A write that has not answered yet: `refresh_git_changes` would report it
    // on the next tick, so the panel must not start a second one.
    let (_tx, rx) = std::sync::mpsc::channel();
    app.git_changes.op = Some(GitChangesOp { rx });
    app.focus_git_changes();

    let tx = tx();
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE), &tx);
    assert!(
        app.git_changes.confirm.is_some(),
        "the confirmation survives so `y` can be pressed again"
    );
    assert!(app.status.contains("still running"));

    app.git_changes.confirm = None;
    app.start_branch_input();
    assert!(app.git_changes.input.is_none(), "no dialog during a write");
    app.start_stash_input(StashKind::All);
    assert!(app.git_changes.input.is_none());
}

#[test]
fn v_opens_a_range_and_escape_drops_it_before_the_window() {
    let mut app = app_with(vec![
        change("a.txt", Stage::Unstaged, 'M'),
        change("b.txt", Stage::Unstaged, 'M'),
    ]);
    app.focus_git_changes();
    let tx = tx();
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('v'), KeyModifiers::NONE), &tx);
    assert!(app.git_changes.range_anchor.is_some(), "v opens a range");
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE), &tx);
    assert!(app.git_changes.range_anchor.is_some(), "moving extends it");
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);
    assert!(
        app.git_changes.range_anchor.is_none(),
        "Esc cancels the range"
    );
    assert!(app.status.contains("range off"));
    assert!(
        matches!(app.focus, Focus::GitChanges),
        "the range closed, the window did not"
    );
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);
    assert!(
        matches!(app.focus, Focus::Input),
        "a second Esc closes the window"
    );
}

#[test]
fn a_range_covers_every_row_between_the_anchor_and_the_cursor() {
    let mut app = app_with(vec![
        change("a.txt", Stage::Unstaged, 'M'),
        change("b.txt", Stage::Unstaged, 'M'),
        change("c.txt", Stage::Untracked, '?'),
    ]);
    app.focus_git_changes();
    let tx = tx();
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('v'), KeyModifiers::NONE), &tx);
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('>'), KeyModifiers::NONE), &tx);
    let mut paths: Vec<String> = app
        .target_paths()
        .into_iter()
        .map(|(path, _)| path)
        .collect();
    paths.sort();
    assert_eq!(paths, vec!["a.txt", "b.txt", "c.txt"]);
    // The range only spans rows between anchor and cursor, so a `k` back
    // to the middle narrows it again.
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::NONE), &tx);
    assert_eq!(app.target_paths().len(), 2);
}

#[test]
fn staging_a_range_runs_one_add_with_every_path() {
    let mut app = app_with(vec![
        change("a.txt", Stage::Unstaged, 'M'),
        change("b.txt", Stage::Unstaged, 'M'),
    ]);
    app.git_changes.cwd = Some(std::path::PathBuf::from("/tmp/eix-range-stage"));
    app.focus_git_changes();
    let tx = tx();
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('v'), KeyModifiers::NONE), &tx);
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('>'), KeyModifiers::NONE), &tx);
    // `s` is lazygit's stash-all now; `Space` is the stage key.
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
    assert!(app.git_changes.op.is_some(), "one write was started");
    assert_eq!(app.status, "git add -- a.txt b.txt…");
    assert!(
        app.git_changes.range_anchor.is_none(),
        "the range is consumed"
    );
}

#[test]
fn capital_a_stages_everything_and_capital_d_opens_the_reset_menu() {
    let mut app = app_with(vec![change("a.txt", Stage::Unstaged, 'M')]);
    app.git_changes.cwd = Some(std::path::PathBuf::from("/tmp/eix-stage-all"));
    app.focus_git_changes();
    let tx = tx();
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE), &tx);
    assert_eq!(app.status, "git add -A…");

    app.git_changes.op = None;
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('D'), KeyModifiers::NONE), &tx);
    // lazygit's `D` is the reset menu, not a single discard: the working
    // tree reset, the two halves on their own, and the three reset levels.
    let menu = app.git_changes.menu.as_ref().expect("D opens a menu");
    assert_eq!(menu.title, "reset");
    let keys: Vec<char> = menu.items.iter().map(|item| item.key).collect();
    assert_eq!(keys, vec!['x', 'u', 'c', 'S', 's', 'm', 'h']);

    // `u` is the plain "discard unstaged" the old `D` performed.
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::NONE), &tx);
    assert!(app.git_changes.op.is_some(), "checkout -- . started");
}

#[test]
fn capital_r_prefills_the_branch_name_for_a_rename() {
    let mut app = app_with(Vec::new());
    app.git_changes.branch_rows = vec![BranchRow {
        name: "feature".into(),
        ..BranchRow::default()
    }];
    app.focus_git_changes();
    app.select_panel(Panel::Branches);
    let tx = tx();
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('R'), KeyModifiers::NONE), &tx);
    let input = app.git_changes.input.as_ref().expect("a dialog opens");
    assert_eq!(input.kind, GitChangesInputKind::RenameBranch);
    assert_eq!(input.input.text, "feature");
    assert_eq!(app.git_changes.rename_base.as_deref(), Some("feature"));

    // The rename runs as `git branch -m old new`.
    app.git_changes
        .input
        .as_mut()
        .unwrap()
        .input
        .set_text("renamed".into());
    app.git_changes.cwd = Some(std::path::PathBuf::from("/tmp/eix-rename"));
    app.commit_input_done();
    assert_eq!(app.status, "git branch -m feature renamed…");
}

#[test]
fn question_mark_opens_a_searchable_key_list() {
    let mut app = app_with(Vec::new());
    app.focus_git_changes();
    let tx = tx();
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('?'), KeyModifiers::SHIFT), &tx);
    let picker = app.picker.as_ref().expect("the help opens in a picker");
    assert_eq!(picker.kind, PickerKind::GitHelp);
    // One row per key, each carrying its own explanation as detail.
    let rows: Vec<(String, String)> = picker
        .items
        .iter()
        .map(|item| (item.label.clone(), item.detail.clone().unwrap_or_default()))
        .collect();
    assert!(
        rows.iter()
            .any(|(key, what)| key == "v" && what.contains("range select")),
        "{rows:?}"
    );
    assert!(rows.iter().any(|(key, _)| key == "Ctrl-g"), "{rows:?}");
    // Every row has a preview, so a narrow pane can still read it whole.
    assert!(picker.items.iter().all(|item| item.preview.is_some()));

    // The query narrows the list like any other picker.
    if let Some(picker) = app.picker.as_mut() {
        picker.query = "rebase".into();
    }
    let hits = app.filtered_items();
    assert!(!hits.is_empty(), "a query still matches rows");
    let matched: Vec<String> = hits
        .iter()
        .filter_map(|index| app.picker.as_ref()?.items.get(*index))
        .map(|item| item.label.clone())
        .collect();
    assert!(
        matched
            .iter()
            .any(|label| label.contains('i') || label.contains('r')),
        "rebase keys survive the filter: {matched:?}"
    );
}
