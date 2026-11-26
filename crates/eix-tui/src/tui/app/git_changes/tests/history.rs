use super::*;

#[test]
fn s_in_the_line_cursor_stages_only_that_line() {
    let dir = scratch_repo();
    let base: String = (1..=40).map(|index| format!("line{index}\n")).collect();
    std::fs::write(dir.join("a.txt"), &base).unwrap();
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
    git(&["commit", "-qam", "base"]);
    // Two changes far enough apart to land in two hunks.
    std::fs::write(
        dir.join("a.txt"),
        base.replace("line3\n", "line3 changed\n")
            .replace("line30\n", "line30 changed\n"),
    )
    .unwrap();

    let mut app = App::new(None);
    app.git_changes.cwd = Some(dir.clone());
    app.git_changes.changes = scan_changes(&dir).changes;
    app.rebuild_git_changes_rows();
    app.git_changes.enabled = true;
    app.focus_git_changes();
    let tx = tx();
    app.git_changes.selected = app
        .git_changes
        .entries
        .iter()
        .position(|row| matches!(row, ChangeRow::File { .. }))
        .expect("the changed file");

    app.handle_git_changes_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    let mut view = app.git_changes.stage_view.take().expect("line cursor");
    view.cursor = app
        .git_changes
        .preview
        .as_ref()
        .expect("preview")
        .view
        .lines
        .iter()
        .position(|line| line == "+line3 changed")
        .expect("the first hunk's addition");
    app.git_changes.stage_view = Some(view);
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE), &tx);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while app.git_changes.op.is_some() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(20));
        app.refresh_git_changes();
    }
    assert!(app.git_changes.op.is_none(), "the apply finished");

    let staged = git_capture(&dir, &["diff", "--cached", "--", "a.txt"]).expect("staged diff");
    assert!(staged.contains("+line3 changed"), "{staged}");
    assert!(
        !staged.contains("line30 changed"),
        "the other hunk stays unstaged: {staged}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn branches_and_commits_are_scanned_from_the_checkout() {
    let dir = scratch_repo();
    let scan = scan_changes(&dir);
    assert!(scan.changes.is_empty(), "a fresh commit leaves no changes");
    assert_eq!(scan.branches.len(), 1);
    assert!(scan.branches[0].current, "the checked-out branch leads");
    assert_eq!(scan.branches[0].name, "main");
    assert_eq!(scan.commits.len(), 1);
    assert_eq!(scan.commits[0].subject, "first commit");
    assert!(scan.commits[0].short.len() >= 7);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn track_reports_the_ahead_and_behind_counts() {
    assert_eq!(parse_track("[ahead 2, behind 1]"), (2, 1));
    assert_eq!(parse_track("[ahead 3]"), (3, 0));
    assert_eq!(parse_track("[gone]"), (0, 0));
    assert_eq!(parse_track(""), (0, 0));
}

#[test]
fn number_keys_and_brackets_switch_panels() {
    let mut app = app_with(vec![change("a.txt", Stage::Unstaged, 'M')]);
    app.focus_git_changes();
    let tx = tx();
    let press = |app: &mut App, code: KeyCode| {
        app.handle_git_changes_key(KeyEvent::new(code, KeyModifiers::NONE), &tx);
    };
    // `2` is the worktrees band now that it stands on its own.
    press(&mut app, KeyCode::Char('2'));
    assert_eq!(app.git_changes.panel, Panel::Worktrees);
    press(&mut app, KeyCode::Char('3'));
    assert_eq!(app.git_changes.panel, Panel::Branches);
    // `]`/`[` stay inside the band they were pressed in.
    press(&mut app, KeyCode::Char(']'));
    assert_eq!(app.git_changes.panel, Panel::RemoteBranches);
    press(&mut app, KeyCode::Char(']'));
    assert_eq!(app.git_changes.panel, Panel::Tags);
    press(&mut app, KeyCode::Char('['));
    assert_eq!(app.git_changes.panel, Panel::RemoteBranches);
    press(&mut app, KeyCode::Char('['));
    assert_eq!(app.git_changes.panel, Panel::Branches);
    // `h`/`l` step between the bands themselves and wrap around, with the
    // stash band last now that it has one of its own.
    press(&mut app, KeyCode::Char('l'));
    assert_eq!(app.git_changes.panel, Panel::Commits);
    press(&mut app, KeyCode::Char('l'));
    assert_eq!(app.git_changes.panel, Panel::Stash);
    press(&mut app, KeyCode::Char('l'));
    assert_eq!(app.git_changes.panel, Panel::Files);
    press(&mut app, KeyCode::Char('h'));
    assert_eq!(app.git_changes.panel, Panel::Stash);
    press(&mut app, KeyCode::Char('h'));
    assert_eq!(app.git_changes.panel, Panel::Commits);
    press(&mut app, KeyCode::Char('h'));
    assert_eq!(app.git_changes.panel, Panel::Branches);
    // `4` returns to the bottom band with the panel it last showed.
    press(&mut app, KeyCode::Char('4'));
    assert_eq!(app.git_changes.panel, Panel::Commits);
    assert_eq!(
        app.git_changes.band[Section::Bottom.index()],
        Panel::Commits
    );
    press(&mut app, KeyCode::Char('1'));
    assert_eq!(app.git_changes.panel, Panel::Files);
}

#[test]
fn bands_keep_the_panel_each_one_last_showed() {
    let mut app = app_with(Vec::new());
    app.focus_git_changes();
    app.select_panel(Panel::Reflog);
    assert_eq!(app.git_changes.band[Section::Bottom.index()], Panel::Reflog);
    app.select_section(Section::Top);
    assert_eq!(app.git_changes.panel, Panel::Files);
    // The bottom band still shows reflog while the top band has focus.
    assert_eq!(app.git_changes.shown(Section::Bottom), Panel::Reflog);
    app.select_section(Section::Bottom);
    assert_eq!(app.git_changes.panel, Panel::Reflog);
}

/// Each panel keeps its own cursor: leaving and coming back lands where the
/// panel was left. A saved row can fall off the end of a list that shrank in
/// the meantime, so it is clamped rather than trusted.
#[test]
fn switching_panels_remembers_where_each_one_was_left() {
    // Two files, so the files cursor has somewhere to move to.
    let mut app = app_with(vec![
        change("a.txt", Stage::Unstaged, 'M'),
        change("b.txt", Stage::Unstaged, 'M'),
    ]);
    app.git_changes.branch_rows = (0..5)
        .map(|index| BranchRow {
            name: format!("b{index}"),
            ..BranchRow::default()
        })
        .collect();
    app.git_changes.commit_rows = (0..9)
        .map(|index| CommitRow {
            hash: format!("h{index}"),
            short: format!("h{index}"),
            ..CommitRow::default()
        })
        .collect();
    app.focus_git_changes();

    // Walk two rows into the branches list, then away and back.
    app.select_panel(Panel::Branches);
    app.move_panel(2);
    let left_at = app.git_changes.cursor(Panel::Branches).selected;
    assert_eq!(left_at, 2);
    app.select_panel(Panel::Commits);
    app.jump_panel(true);
    assert!(app.git_changes.cursor(Panel::Commits).selected > 0);
    app.select_panel(Panel::Branches);
    assert_eq!(
        app.git_changes.cursor(Panel::Branches).selected,
        left_at,
        "the panel resumes where it was left"
    );

    // The commit list kept its own end-of-list cursor in the meantime.
    let commits_at = 8;
    app.select_panel(Panel::Commits);
    assert_eq!(app.git_changes.cursor(Panel::Commits).selected, commits_at);

    // `1`–`5` go through the same restore, so the files cursor survives a
    // trip to another band.
    app.select_panel(Panel::Files);
    app.move_panel(1);
    assert_eq!(app.git_changes.selected, 1);
    app.select_panel(Panel::Commits);
    app.select_section(Section::Top);
    assert_eq!(app.git_changes.panel, Panel::Files);
    assert_eq!(app.git_changes.selected, 1, "files resumed its own row");

    // A list that shrank under a saved cursor is clamped on the way back.
    app.select_panel(Panel::Branches);
    assert_eq!(app.git_changes.cursor(Panel::Branches).selected, 2);
    app.git_changes.branch_rows.truncate(1);
    app.select_panel(Panel::Commits);
    app.select_panel(Panel::Branches);
    assert_eq!(
        app.git_changes.cursor(Panel::Branches).selected,
        0,
        "a shortened list pulls the cursor back to its last row"
    );
}

#[test]
fn reopening_the_window_puts_every_band_back_on_its_first_tab() {
    let mut app = app_with(vec![change("a.txt", Stage::Unstaged, 'M')]);
    app.toggle_git_changes();

    // Leave the bands on other tabs, the way a session of `]`, `h`/`l` and
    // `1`–`5` would.
    app.select_panel(Panel::Submodules);
    app.select_panel(Panel::Worktrees);
    app.select_panel(Panel::Tags);
    // Selecting the stash moves the focus there, so the bottom band keeps
    // `commits` and the stash band is the one that changes.
    app.select_panel(Panel::Stash);
    assert_eq!(
        app.git_changes.band,
        [
            Panel::Submodules,
            Panel::Worktrees,
            Panel::Tags,
            Panel::Commits,
            Panel::Stash
        ]
    );

    app.toggle_git_changes();
    assert!(!app.git_changes.enabled, "the window closed");
    app.toggle_git_changes();
    assert!(app.git_changes.enabled && app.git_changes.fullscreen);

    // A fresh window forgets where the last one was left: every band starts
    // on its first tab and the keys land on `files`.
    assert_eq!(
        app.git_changes.band,
        [
            Panel::Files,
            Panel::Worktrees,
            Panel::Branches,
            Panel::Commits,
            Panel::Stash
        ]
    );
    assert_eq!(app.git_changes.panel, Panel::Files);
    assert_eq!(app.git_changes.shown(Section::Middle), Panel::Branches);
    assert_eq!(app.git_changes.shown(Section::Bottom), Panel::Commits);
}

#[test]
fn the_bands_keep_fixed_shares() {
    // 40 / 15 / 10 / 30 / 5, fixed: the shares never follow the cursor.
    // Worktrees own a band, so they hold a share instead of a tab slot.
    // Every band is a box now, so the floor is three rows and the tallest
    // band lends the stash one to clear it.
    assert_eq!(band_heights(40, false), [15, 6, 4, 12, 3]);
    assert_eq!(band_heights(100, false), [40, 15, 10, 30, 5]);
    // Too short for five usable bands: the taller ones give rows up, and a
    // body this small leaves the last band nothing.
    assert_eq!(band_heights(4, false), [2, 1, 0, 1, 0]);
    // Focusing the stash hands it the largest share, so its entries get
    // room while the other bands stay as a glance.
    let focused = band_heights(100, true);
    assert_eq!(focused, [20, 10, 10, 20, 40]);
    for available in 0..200 {
        assert_eq!(
            band_heights(available, false).iter().sum::<usize>(),
            available,
            "every row is used at {available}"
        );
    }
}

#[test]
fn every_band_is_drawn_as_its_own_box() {
    let mut app = app_with(vec![change("a.txt", Stage::Unstaged, 'M')]);
    app.focus_git_changes();
    let backend = ratatui::backend::TestBackend::new(80, 30);
    let mut terminal = ratatui::Terminal::new(backend).unwrap();
    let area = Rect::new(0, 0, 80, 30);
    terminal
        .draw(|frame| app.draw_git_changes(frame, area))
        .unwrap();
    let areas = app.git_changes.section_areas;

    // Each band owns its border rows, so neighbouring boxes touch: the last
    // row of one is the first row of the next, and no gap is reserved.
    for pair in areas.windows(2) {
        let (above, below) = (pair[0], pair[1]);
        assert!(above.height > 0 && below.height > 0, "{areas:?}");
        assert_eq!(
            below.y,
            above.y + above.height,
            "the boxes stack without a gap in {areas:?}"
        );
        assert!(below.height >= 3, "a box needs both borders: {areas:?}");
    }

    // The frame is really drawn: the band's own top and bottom rows carry a
    // corner and the side borders carry a vertical.
    let buffer = terminal.backend().buffer();
    for band in areas.iter().filter(|band| band.height > 0) {
        let top: String = (band.x..band.x + band.width)
            .map(|x| buffer[(x, band.y)].symbol())
            .collect();
        assert!(top.starts_with('╭'), "top-left corner drawn: {top:?}");
        assert!(top.ends_with('╮'), "top-right corner drawn: {top:?}");
        assert_eq!(
            buffer[(band.x, band.y + 1)].symbol(),
            glyphs::current().vrule
        );
        assert_eq!(
            buffer[(band.x + band.width - 1, band.y + 1)].symbol(),
            glyphs::current().vrule
        );
    }
}

#[test]
fn confirm_and_filter_are_dialogs_that_never_move_the_bands() {
    let mut app = app_with(vec![change("a.txt", Stage::Unstaged, 'M')]);
    // `draw` only lays the window out when it is on screen, so the test has
    // to turn it on: otherwise the bands are never drawn and the assertion
    // below would hold no matter what the prompt did.
    app.git_changes.enabled = true;
    app.git_changes.fullscreen = true;
    app.focus_git_changes();
    let backend = ratatui::backend::TestBackend::new(60, 20);
    let mut terminal = ratatui::Terminal::new(backend).unwrap();
    terminal.draw(|frame| app.draw(frame)).unwrap();
    let plain = app.git_changes.section_areas;
    assert!(plain[0].height > plain[1].height, "files get the most room");

    // The question is a dialog over the window, not a row of the panel, so
    // the bands keep every row they had.
    app.git_changes.confirm = Some(GitChangesConfirm {
        summary: "discard a.txt".into(),
        args: Vec::new(),
        then: Vec::new(),
    });
    terminal.draw(|frame| app.draw(frame)).unwrap();
    assert_eq!(
        app.git_changes.section_areas, plain,
        "confirm keeps the bands"
    );
    let screen = screen_of(&terminal);
    let lines: Vec<&str> = screen.lines().collect();
    let title = lines
        .iter()
        .position(|line| line.contains("╭ confirm"))
        .unwrap_or_else(|| panic!("a titled dialog: {screen}"));
    assert!(
        screen.contains("Enter confirms"),
        "the dialog carries its own hint: {screen}"
    );
    assert!(
        lines[title + 1].contains("discard a.txt"),
        "the question sits in the dialog body: {screen}"
    );

    app.git_changes.confirm = None;
    app.git_changes.filtering = true;
    app.git_changes.query = "src".into();
    terminal.draw(|frame| app.draw(frame)).unwrap();
    assert_eq!(
        app.git_changes.section_areas, plain,
        "filter keeps the bands"
    );
    let screen = screen_of(&terminal);
    let lines: Vec<&str> = screen.lines().collect();
    let title = lines
        .iter()
        .position(|line| line.contains("╭ filter"))
        .unwrap_or_else(|| panic!("a titled dialog: {screen}"));
    // The dialog's title says what is being typed, so the input row itself
    // carries the text alone: no prompt glyph in front of it.
    let body = lines[title + 1];
    let index = body
        .find("src")
        .unwrap_or_else(|| panic!("the typed text is in the dialog: {body:?}"));
    assert!(!body[..index].ends_with('/'), "no prompt glyph: {body:?}");
}

/// Every dialog collects its text in the body, with the title and the hint
/// saying what is being typed: no prompt glyph in front of the answer.
#[test]
fn git_input_dialogs_type_without_a_prompt_glyph() {
    let cases: [(GitChangesInputKind, &str, &str); 12] = [
        (GitChangesInputKind::Commit, "╭ commit", "a subject"),
        (GitChangesInputKind::Amend, "╭ amend", "a subject"),
        (GitChangesInputKind::NewBranch, "╭ new branch", "feat/x"),
        (
            GitChangesInputKind::RenameBranch,
            "╭ rename branch",
            "feat/y",
        ),
        (GitChangesInputKind::NewWorktree, "╭ new worktree", "../wt"),
        (GitChangesInputKind::Stash, "╭ stash", "a message"),
        (GitChangesInputKind::NewTag, "╭ new tag", "v1.0.0"),
        (GitChangesInputKind::Reword, "╭ reword", "a subject"),
        (
            GitChangesInputKind::CheckoutByName,
            "╭ checkout by name",
            "main",
        ),
        (
            GitChangesInputKind::SetUpstream,
            "╭ set upstream",
            "origin/main",
        ),
        (GitChangesInputKind::PushTag, "╭ push tag", "origin"),
        (
            GitChangesInputKind::MoveToNewBranch,
            "╭ move to a new branch",
            "feat/z",
        ),
    ];
    let mut app = app_with(vec![change("a.txt", Stage::Staged, 'A')]);
    app.git_changes.enabled = true;
    app.git_changes.fullscreen = true;
    app.focus_git_changes();
    let backend = ratatui::backend::TestBackend::new(80, 24);
    let mut terminal = ratatui::Terminal::new(backend).unwrap();
    for (kind, title, text) in cases {
        // The dialogs are built with the prompt glyph the panel used to
        // draw; rendering is what drops it, so the test sets the same state.
        let mut input = CmdLine::new('>');
        input.insert_str(text);
        app.git_changes.input = Some(GitChangesInput::new(kind, input));
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let screen = screen_of(&terminal);
        assert_no_glyph_before(dialog_row(&screen, title, 1), text);
    }
    // A commit message has a second line; it drops the glyph too.
    let mut commit = GitChangesInput::new(GitChangesInputKind::Commit, {
        let mut line = CmdLine::new('>');
        line.insert_str("subject");
        line
    });
    commit
        .body
        .as_mut()
        .expect("a commit message has a body line")
        .insert_str("a description");
    app.git_changes.input = Some(commit);
    terminal.draw(|frame| app.draw(frame)).unwrap();
    let screen = screen_of(&terminal);
    assert_no_glyph_before(dialog_row(&screen, "╭ commit", 3), "a description");
}

#[test]
fn a_short_panel_never_pulls_the_bands_below_it_up() {
    let mut app = app_with(vec![change("a.txt", Stage::Unstaged, 'M')]);
    app.focus_git_changes();
    let backend = ratatui::backend::TestBackend::new(60, 20);
    let mut terminal = ratatui::Terminal::new(backend).unwrap();
    let area = Rect::new(0, 0, 40, 20);
    terminal
        .draw(|frame| app.draw_git_changes(frame, area))
        .unwrap();
    let plain = app.git_changes.section_areas;

    // Every panel owns the same band rectangle whether it has rows or not:
    // a one-row worktrees list must not lift branches/commits. The stash is
    // the one exception, because focusing it deliberately grows its band.
    for panel in Panel::ALL
        .into_iter()
        .filter(|panel| *panel != Panel::Stash)
    {
        app.select_panel(panel);
        terminal
            .draw(|frame| app.draw_git_changes(frame, area))
            .unwrap();
        assert_eq!(
            app.git_changes.section_areas, plain,
            "{panel:?} moved the bands"
        );
    }

    // Focusing the stash is the intended exception: its band grows and the
    // bands above it give rows up.
    app.select_panel(Panel::Stash);
    terminal
        .draw(|frame| app.draw_git_changes(frame, area))
        .unwrap();
    let grown = app.git_changes.section_areas[Section::Stash.index()].height;
    assert!(
        grown > plain[Section::Stash.index()].height,
        "the focused stash band grows: {grown} vs {}",
        plain[Section::Stash.index()].height
    );
}

#[test]
fn j_and_k_move_within_the_visible_panel_only() {
    let mut app = app_with(vec![
        change("a.txt", Stage::Unstaged, 'M'),
        change("b.txt", Stage::Unstaged, 'M'),
    ]);
    app.git_changes.branch_rows = (0..3)
        .map(|index| BranchRow {
            name: format!("b{index}"),
            ..BranchRow::default()
        })
        .collect();
    app.focus_git_changes();
    app.select_panel(Panel::Branches);
    let tx = tx();
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE), &tx);
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE), &tx);
    let branch_cursor = |app: &App| app.git_changes.cursor(Panel::Branches).selected;
    assert_eq!(branch_cursor(&app), 2, "clamped at the last branch");
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('>'), KeyModifiers::NONE), &tx);
    assert_eq!(branch_cursor(&app), 2);
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('<'), KeyModifiers::NONE), &tx);
    assert_eq!(branch_cursor(&app), 0);
    assert_eq!(app.git_changes.selected, 0, "files kept their own cursor");
}

#[test]
fn discard_asks_before_touching_the_worktree() {
    let mut app = app_with(vec![change("a.txt", Stage::Unstaged, 'M')]);
    app.focus_git_changes();
    let tx = tx();
    // `x` is lazygit's confirmDiscard: it asks, then acts on the selection.
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE), &tx);
    let confirm = app.git_changes.confirm.as_ref().expect("a prompt");
    assert_eq!(confirm.args, vec!["checkout", "--", "a.txt"]);
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE), &tx);
    assert!(app.git_changes.confirm.is_none(), "n cancels");
    assert!(app.git_changes.op.is_none(), "nothing ran");
}

/// `d` is the menu, and its `x` entry is the same discard `x` performs.
#[test]
fn d_opens_the_discard_menu_that_x_selects_from() {
    let mut app = app_with(vec![change("a.txt", Stage::Unstaged, 'M')]);
    app.focus_git_changes();
    let tx = tx();
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE), &tx);
    let menu = app.git_changes.menu.as_ref().expect("d opens a menu");
    assert_eq!(menu.title, "discard changes");
    let keys: Vec<char> = menu.items.iter().map(|item| item.key).collect();
    assert_eq!(keys, vec!['x', 'u'], "lazygit's two entries");
    assert!(
        app.git_changes.confirm.is_none(),
        "the menu asks before the dialog does"
    );

    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE), &tx);
    let confirm = app.git_changes.confirm.as_ref().expect("a prompt");
    assert_eq!(confirm.args, vec!["checkout", "--", "a.txt"]);
}

/// `S` is lazygit's stash menu: five forms, and `s` stays the plain
/// stash-all shortcut. The staged form only appears when something is
/// staged, since git refuses to stash an empty index.
#[test]
fn s_opens_the_stash_menu_and_each_entry_asks_for_a_message() {
    let mut app = app_with(vec![
        change("a.txt", Stage::Unstaged, 'M'),
        change("b.txt", Stage::Staged, 'M'),
    ]);
    app.focus_git_changes();
    let tx = tx();
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('S'), KeyModifiers::NONE), &tx);
    let menu = app.git_changes.menu.as_ref().expect("S opens a menu");
    assert_eq!(menu.title, "stash options");
    let keys: Vec<char> = menu.items.iter().map(|item| item.key).collect();
    assert_eq!(keys, vec!['a', 'i', 'U', 's', 'u'], "lazygit's five forms");

    // Picking one opens the message dialog, remembering the form so the
    // dialog's Enter runs that form and not a fixed one.
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('i'), KeyModifiers::NONE), &tx);
    let input = app.git_changes.input.as_ref().expect("a message dialog");
    assert_eq!(input.kind, GitChangesInputKind::Stash);
    assert_eq!(app.git_changes.stash_kind, Some(StashKind::KeepIndex));
    assert!(app.status.contains("keep the index"), "{}", app.status);
}

/// Without a staged change git would refuse the staged form, so that entry
/// is greyed with a reason rather than hidden: the menu still lists every
/// form, the way lazygit disables instead of dropping entries.
#[test]
fn the_stash_menu_greys_the_staged_form_when_nothing_is_staged() {
    let mut app = app_with(vec![change("a.txt", Stage::Unstaged, 'M')]);
    app.focus_git_changes();
    let tx = tx();
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('S'), KeyModifiers::NONE), &tx);
    let menu = app.git_changes.menu.as_ref().expect("S opens a menu");
    let keys: Vec<char> = menu.items.iter().map(|item| item.key).collect();
    assert_eq!(
        keys,
        vec!['a', 'i', 'U', 's', 'u'],
        "all five forms present"
    );
    assert!(menu.items[0].disabled.is_none(), "stash-all still works");
    assert!(
        menu.items[3].disabled.is_some(),
        "the staged form is greyed: git will not stash an empty index"
    );
    assert!(
        menu.items[4].disabled.is_none(),
        "the unstaged form degrades to a plain stash, so it stays usable"
    );

    // Picking a greyed one reports the reason and keeps the menu open.
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE), &tx);
    assert!(app.status.contains("nothing staged"), "{}", app.status);
    assert!(
        app.git_changes.menu.is_some(),
        "a disabled pick leaves the menu up"
    );
    assert!(
        app.git_changes.input.is_none(),
        "no dialog opened for a disabled entry"
    );
}

/// `M` in the working tree is lazygit's merge-conflict menu; a file git
/// does not report as conflicted has nothing to settle.
#[test]
fn capital_m_offers_the_merge_menu_only_for_a_conflicted_file() {
    let mut app = app_with(vec![change("f.txt", Stage::Unstaged, 'U')]);
    app.focus_git_changes();
    let tx = tx();
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('M'), KeyModifiers::NONE), &tx);
    let menu = app.git_changes.menu.as_ref().expect("M opens the menu");
    assert_eq!(menu.title, "resolve f.txt");
    let keys: Vec<char> = menu.items.iter().map(|item| item.key).collect();
    assert_eq!(keys, vec!['c', 'i', 'b', 'm'], "lazygit's four entries");

    let mut app = app_with(vec![change("a.txt", Stage::Unstaged, 'M')]);
    app.focus_git_changes();
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('M'), KeyModifiers::NONE), &tx);
    assert!(app.git_changes.menu.is_none(), "no conflict, no menu");
    assert!(app.status.contains("no conflict"), "{}", app.status);
}

/// `--union` drops the conflict markers, keeps both sides in file order, and
/// stages the result so git counts the file settled.
#[test]
fn resolving_a_conflict_keeps_both_sides_and_stages_the_file() {
    let dir = scratch_repo();
    let run = |args: &[&str]| {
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
    // Two branches that rewrite the same line, then a merge that conflicts.
    run(&["switch", "-q", "-c", "other"]);
    std::fs::write(dir.join("a.txt"), "other\n").unwrap();
    run(&["commit", "-qam", "other"]);
    run(&["switch", "-q", "main"]);
    std::fs::write(dir.join("a.txt"), "main\n").unwrap();
    run(&["commit", "-qam", "main"]);
    // The merge commits too, so it needs the identity the fixture's other
    // commands get; a runner without a global git identity would otherwise
    // fail the merge and leave no conflict behind.
    let _ = std::process::Command::new("git")
        .args(["merge", "other"])
        .current_dir(&dir)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.com")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.com")
        .output();
    assert!(
        git_capture(&dir, &["diff", "--name-only", "--diff-filter=U"])
            .is_some_and(|text| text.contains("a.txt")),
        "the fixture must be conflicted"
    );

    let mut app = app_with(vec![change("a.txt", Stage::Unstaged, 'U')]);
    app.git_changes.cwd = Some(dir.clone());
    app.focus_git_changes();
    let tx = tx();
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('M'), KeyModifiers::NONE), &tx);
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::NONE), &tx);
    // The add runs off-thread; wait for it the way `tick` would.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while app.git_changes.op.is_some() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(20));
        app.refresh_git_changes();
    }

    let merged = std::fs::read_to_string(dir.join("a.txt")).unwrap();
    assert!(
        merged.contains("main") && merged.contains("other"),
        "both sides survive: {merged}"
    );
    assert!(!merged.contains("<<<<<<<"), "no markers: {merged}");
    assert!(
        git_capture(&dir, &["diff", "--name-only", "--diff-filter=U"])
            .is_some_and(|text| text.trim().is_empty()),
        "the file is staged, so nothing is left conflicted"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// The dialog says `Enter confirms`, so `Enter` has to start the write the
/// same way `y` does. Asserting the op started proves the key reached the
/// confirmation instead of being swallowed earlier in `handle_key`.
#[test]
fn enter_confirms_the_dialog_like_y() {
    let mut app = app_with(vec![change("a.txt", Stage::Unstaged, 'M')]);
    app.git_changes.cwd = Some(std::path::PathBuf::from("/tmp/eix-enter-confirm"));
    app.focus_git_changes();
    let tx = tx();
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE), &tx);
    assert!(app.git_changes.confirm.is_some(), "x asks first");

    // Routed the way the event loop routes it, not straight into the git
    // window's handler: that is where a key can go missing.
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    assert!(
        app.git_changes.op.is_some(),
        "Enter confirmed and started the write: {}",
        app.status
    );
}

/// A menu taller than the window scrolls instead of disappearing. It owns
/// the keys either way, so a popup that drew nothing would swallow input
/// with nothing on screen to explain it.
#[test]
fn a_menu_taller_than_the_window_scrolls_instead_of_vanishing() {
    let mut app = app_with(vec![change("a.txt", Stage::Unstaged, 'M')]);
    app.git_changes.enabled = true;
    app.git_changes.fullscreen = true;
    app.focus_git_changes();
    // `D` opens the seven-entry reset menu; eight rows cannot hold it.
    let tx = tx();
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('D'), KeyModifiers::NONE), &tx);
    assert_eq!(
        app.git_changes.menu.as_ref().map(|menu| menu.items.len()),
        Some(7)
    );

    let backend = ratatui::backend::TestBackend::new(80, 8);
    let mut terminal = ratatui::Terminal::new(backend).unwrap();
    terminal.draw(|frame| app.draw(frame)).unwrap();
    let screen = screen_of(&terminal);
    assert!(screen.contains("nuke working tree"), "first row: {screen}");
    assert!(
        !screen.contains("hard reset"),
        "later rows wait below the fold: {screen}"
    );

    // Walking down scrolls the window rather than moving the cursor off it.
    for _ in 0..6 {
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE), &tx);
        terminal.draw(|frame| app.draw(frame)).unwrap();
    }
    let screen = screen_of(&terminal);
    assert!(
        screen.contains("hard reset"),
        "scrolled to the end: {screen}"
    );
    assert!(
        !screen.contains("nuke working tree"),
        "the first row has scrolled away: {screen}"
    );
}

#[test]
fn commit_history_keys_rewrite_squash_drop_pick_and_amend() {
    let dir = scratch_repo();
    std::fs::write(dir.join("b.txt"), "two\n").unwrap();
    let git = |args: &[&str]| {
        assert!(
            std::process::Command::new("git")
                .args(args)
                .current_dir(&dir)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@example.com")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@example.com")
                .output()
                .unwrap()
                .status
                .success(),
            "git {args:?} failed"
        );
    };
    git(&["add", "b.txt"]);
    git(&["commit", "-q", "-m", "second commit"]);
    let top = git_capture(&dir, &["rev-parse", "HEAD"])
        .unwrap()
        .trim()
        .to_string();
    let below = git_capture(&dir, &["rev-parse", "HEAD~1"])
        .unwrap()
        .trim()
        .to_string();

    let mut app = app_with(Vec::new());
    app.git_changes.cwd = Some(dir.clone());
    app.git_changes.commit_rows = vec![
        CommitRow {
            hash: top.clone(),
            short: top[..7].to_string(),
            ..CommitRow::default()
        },
        CommitRow {
            hash: below.clone(),
            short: below[..7].to_string(),
            ..CommitRow::default()
        },
    ];
    app.focus_git_changes();
    app.select_panel(Panel::Commits);
    let tx = tx();

    // `s` builds the folded commit and asks before replaying the rest.
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE), &tx);
    finish_git_op(&mut app);
    let confirm = app
        .git_changes
        .confirm
        .as_ref()
        .unwrap_or_else(|| panic!("a squash prompt: {}", app.status));
    assert_eq!(
        confirm.args[0..2],
        ["rebase", "--onto"],
        "{:?}",
        confirm.args
    );
    assert_eq!(
        confirm.args[3], top,
        "everything above the folded commit is replayed"
    );
    assert!(confirm.summary.contains("squash"), "{}", confirm.summary);
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE), &tx);
    assert!(app.git_changes.op.is_none(), "n cancels the squash");

    // `f` folds the same way but keeps only the message below it.
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::NONE), &tx);
    finish_git_op(&mut app);
    let confirm = app.git_changes.confirm.as_ref().expect("a fixup prompt");
    assert!(confirm.summary.contains("fixup"), "{}", confirm.summary);
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE), &tx);

    // `d` replays the commits after it onto its parent.
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE), &tx);
    let confirm = app.git_changes.confirm.as_ref().expect("a drop prompt");
    assert_eq!(
        confirm.args,
        vec!["rebase", "--onto", &format!("{top}~"), &top],
        "the dropped commit is excluded by replaying onto its parent"
    );
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE), &tx);
    assert!(app.git_changes.op.is_none(), "n cancels the drop");

    // `A` needs staged changes, and says so instead of amending nothing.
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('A'), KeyModifiers::NONE), &tx);
    assert!(app.git_changes.confirm.is_none());
    assert!(app.status.contains("nothing staged"), "{}", app.status);

    // `p` cherry-picks without a prompt: it only adds a commit.
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::NONE), &tx);
    assert!(app.git_changes.op.is_some(), "the cherry-pick started");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn minus_and_equals_fold_and_unfold_the_whole_tree() {
    let mut app = app_with(vec![
        change("src/deep/a.rs", Stage::Unstaged, 'M'),
        change("notes.md", Stage::Untracked, '?'),
    ]);
    let expanded = app.git_changes.entries.len();
    app.focus_git_changes();
    let tx = tx();

    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('-'), KeyModifiers::NONE), &tx);
    // Only the two top directories remain; the files are hidden under them.
    assert_eq!(app.git_changes.entries.len(), 2, "src/ and notes.md");

    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('='), KeyModifiers::NONE), &tx);
    assert_eq!(app.git_changes.entries.len(), expanded);
    assert!(app.git_changes.folded.is_empty());
}

#[test]
fn capital_t_tags_the_row_under_the_cursor() {
    let mut app = app_with(Vec::new());
    app.git_changes.branch_rows = vec![BranchRow {
        name: "feature".into(),
        ..BranchRow::default()
    }];
    app.focus_git_changes();
    app.select_panel(Panel::Branches);
    let tx = tx();

    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('T'), KeyModifiers::NONE), &tx);
    let input = app.git_changes.input.as_ref().expect("a tag dialog");
    assert_eq!(input.kind, GitChangesInputKind::NewTag);
    assert_eq!(app.git_changes.tag_target.as_deref(), Some("feature"));

    // An empty name must not spend a tag or reach git.
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    assert!(app.git_changes.input.is_none());
    assert!(app.git_changes.op.is_none(), "nothing ran");
    assert!(app.status.contains("empty tag name"), "{}", app.status);
}

#[test]
fn a_typed_tag_name_runs_git_tag_on_the_selected_commit() {
    let dir = scratch_repo();
    let head = git_capture(&dir, &["rev-parse", "HEAD"]).expect("HEAD");
    let head = head.trim().to_string();
    let mut app = app_with(Vec::new());
    app.git_changes.cwd = Some(dir.clone());
    app.git_changes.commit_rows = vec![CommitRow {
        hash: head.clone(),
        short: head[..7].to_string(),
        ..CommitRow::default()
    }];
    app.focus_git_changes();
    app.select_panel(Panel::Commits);
    let tx = tx();

    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('T'), KeyModifiers::NONE), &tx);
    assert_eq!(app.git_changes.tag_target.as_deref(), Some(head.as_str()));
    for character in "v1".chars() {
        app.handle_git_changes_key(
            KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE),
            &tx,
        );
    }
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    assert!(app.git_changes.op.is_some(), "the tag command started");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn t_on_a_commit_asks_before_reverting_it() {
    let mut app = app_with(Vec::new());
    app.git_changes.commit_rows = vec![CommitRow {
        hash: "abcdef1234".into(),
        short: "abcdef1".into(),
        subject: "break it".into(),
        ..CommitRow::default()
    }];
    app.focus_git_changes();
    app.select_panel(Panel::Commits);
    let tx = tx();

    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::NONE), &tx);
    let confirm = app.git_changes.confirm.as_ref().expect("a prompt");
    assert_eq!(confirm.args, vec!["revert", "--no-edit", "abcdef1234"]);
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE), &tx);
    assert!(app.git_changes.op.is_none(), "nothing ran");
}

#[test]
fn minus_on_a_branch_goes_back_to_the_previous_one() {
    let dir = scratch_repo();
    let mut app = app_with(Vec::new());
    app.git_changes.cwd = Some(dir.clone());
    app.focus_git_changes();
    app.select_panel(Panel::Branches);
    let tx = tx();

    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('-'), KeyModifiers::NONE), &tx);
    assert!(app.git_changes.op.is_some(), "git switch - started");
    assert!(
        app.git_changes.folded.is_empty(),
        "the branch panel does not fold"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn lazygits_paging_and_first_last_aliases_move_the_cursor() {
    let mut app = app_with(Vec::new());
    app.git_changes.branch_rows = (0..3)
        .map(|index| BranchRow {
            name: format!("b{index}"),
            ..BranchRow::default()
        })
        .collect();
    app.focus_git_changes();
    app.select_panel(Panel::Branches);
    let tx = tx();
    let cursor = |app: &App| app.git_changes.cursor(Panel::Branches).selected;

    // The bands have no drawn height in a headless test, so a page is one
    // step; the keys still have to be wired to paging and not to `j`.
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('.'), KeyModifiers::NONE), &tx);
    assert_eq!(cursor(&app), 1);
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char(','), KeyModifiers::NONE), &tx);
    assert_eq!(cursor(&app), 0);
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('>'), KeyModifiers::NONE), &tx);
    assert_eq!(cursor(&app), 2);
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('<'), KeyModifiers::NONE), &tx);
    assert_eq!(cursor(&app), 0);
    app.handle_git_changes_key(KeyEvent::new(KeyCode::End, KeyModifiers::NONE), &tx);
    assert_eq!(cursor(&app), 2);
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Home, KeyModifiers::NONE), &tx);
    assert_eq!(cursor(&app), 0);
}

#[test]
fn capital_m_merges_the_branch_under_the_cursor() {
    let mut app = app_with(Vec::new());
    app.git_changes.branch_rows = vec![BranchRow {
        name: "feature".into(),
        ..BranchRow::default()
    }];
    app.focus_git_changes();
    app.select_panel(Panel::Branches);
    let tx = tx();

    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('M'), KeyModifiers::NONE), &tx);
    let confirm = app.git_changes.confirm.as_ref().expect("a prompt");
    assert_eq!(confirm.args, vec!["merge", "feature"]);
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE), &tx);
    assert!(app.git_changes.op.is_none(), "nothing ran");
}

#[test]
fn y_copies_the_path_and_f_fetches_from_the_working_tree() {
    let dir = scratch_repo();
    let mut app = app_with(vec![change("a.txt", Stage::Unstaged, 'M')]);
    app.git_changes.cwd = Some(dir.clone());
    app.focus_git_changes();
    // Row 0 is the stage header, row 1 the file.
    app.move_git_changes(1);
    let tx = tx();

    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE), &tx);
    assert!(app.status.contains("copied a.txt"), "{}", app.status);
    assert!(app.git_changes.op.is_none(), "copying runs no git command");

    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::NONE), &tx);
    assert!(app.git_changes.op.is_some(), "git fetch started");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn commit_input_refuses_an_empty_index() {
    let mut app = app_with(vec![change("a.txt", Stage::Unstaged, 'M')]);
    app.focus_git_changes();
    let tx = tx();
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE), &tx);
    assert!(app.git_changes.input.is_none(), "nothing is staged");
    assert!(app.status.contains("nothing staged"));
}

#[test]
fn e_refuses_a_path_that_is_not_on_disk() {
    let dir = scratch_repo();
    let mut app = app_with(vec![change("missing.txt", Stage::Unstaged, 'M')]);
    app.git_changes.cwd = Some(dir.clone());
    app.focus_git_changes();
    // Row 0 is the stage header, row 1 the file.
    app.move_git_changes(1);
    let tx = tx();
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE), &tx);
    assert!(app.status.contains("does not exist yet"), "{}", app.status);
    assert!(!app.force_clear, "no editor was launched");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn v_without_a_copied_commit_only_explains_itself() {
    let mut app = app_with(Vec::new());
    app.focus_git_changes();
    app.select_panel(Panel::Commits);
    let tx = tx();
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('V'), KeyModifiers::NONE), &tx);
    assert!(app.git_changes.op.is_none(), "nothing ran");
    assert!(app.status.contains("nothing copied"));
}

#[test]
fn copied_commit_is_cherry_picked_onto_the_checkout() {
    let dir = scratch_repo();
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
        assert!(output.status.success(), "git {args:?} failed");
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    };
    // A commit that lives on another branch, so picking it changes `main`.
    git(&["switch", "-q", "-c", "feature"]);
    std::fs::write(dir.join("c.txt"), "picked\n").unwrap();
    git(&["add", "c.txt"]);
    git(&["commit", "-q", "-m", "feature commit"]);
    let hash = git(&["rev-parse", "HEAD"]);
    git(&["switch", "-q", "main"]);
    // The replays run as a child of this process, which carries no author
    // identity of its own.
    git(&["config", "user.name", "t"]);
    git(&["config", "user.email", "t@example.com"]);

    let mut app = App::new(None);
    app.git_changes.cwd = Some(dir.clone());
    app.git_changes.commit_rows = vec![CommitRow {
        hash: hash.clone(),
        short: hash[..7].to_string(),
        subject: "feature commit".into(),
        author: "t".into(),
        date: "now".into(),
        pushed: false,
        refs: String::new(),
        graph: String::new(),
    }];
    app.focus_git_changes();
    app.select_panel(Panel::Commits);
    let tx = tx();
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('C'), KeyModifiers::NONE), &tx);
    assert_eq!(
        app.git_changes
            .cherry_pick
            .as_ref()
            .map(|row| row.hash.clone()),
        Some(hash.clone())
    );
    assert!(app.status.contains("copied"));

    let line = commit_line(
        &app.git_changes.commit_rows[0],
        false,
        true,
        60,
        Theme::default(),
    );
    assert!(
        line.spans[0].content.starts_with('●'),
        "the copied commit is marked in the list"
    );

    // A pushed commit dims; the same row unpushed keeps the bright accent.
    let theme = Theme::default();
    let row = &app.git_changes.commit_rows[0];
    let pushed = commit_line(
        &CommitRow {
            pushed: true,
            ..row.clone()
        },
        false,
        false,
        60,
        theme,
    );
    let unpushed = commit_line(
        &CommitRow {
            pushed: false,
            ..row.clone()
        },
        false,
        false,
        60,
        theme,
    );
    assert_eq!(
        pushed.spans[1].style.fg,
        Some(composer_muted(theme)),
        "a pushed commit dims"
    );
    assert_eq!(
        unpushed.spans[1].style.fg,
        Some(composer_accent(theme)),
        "a commit still to push keeps the accent"
    );

    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('V'), KeyModifiers::NONE), &tx);
    assert!(app.status.contains("cherry-pick"));
    // The write runs off-thread; wait for it the way `tick` would.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while app.git_changes.op.is_some() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(20));
        app.refresh_git_changes();
    }
    assert!(app.git_changes.op.is_none(), "the pick finished");
    assert!(dir.join("c.txt").exists(), "the picked file landed");
    let picked = git(&["log", "-1", "--format=%s"]);
    assert_eq!(picked, "feature commit");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_git_window_opens_a_full_frame_with_no_prompt_box() {
    let mut app = app_with(vec![change("a.txt", Stage::Unstaged, 'M')]);
    let tx = tx();

    app.toggle_git_changes();
    assert!(app.git_changes.enabled);
    assert!(app.git_changes.fullscreen, "the window, not a strip");
    assert!(matches!(app.focus, Focus::GitChanges));
    // Narrow terminals still show it: the panes are not sharing the frame.
    assert!(app.git_changes_visible(Rect::new(0, 0, 40, 20)));
    assert!(app
        .git_changes_body_split(Rect::new(0, 0, 40, 20))
        .is_some());

    // The frame the prompt box used to own now belongs to the bands.
    let backend = ratatui::backend::TestBackend::new(80, 20);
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
    // The bands own the frame. The title itself no longer says `git` or
    // names the branch, so claim the tab row instead.
    assert!(
        screen.contains("files"),
        "the bands own the frame: {screen}"
    );
    assert!(
        !screen.contains("╭─ prompt"),
        "no prompt box in the git window: {screen}"
    );

    // The corner says what the bands cannot: nothing about the branch, which
    // the status bar already names.
    assert!(
        !screen.contains("git · master") && !screen.contains("git · "),
        "the title carries no branch header: {screen}"
    );

    // `Esc` hands the frame back; the leader starts working again from the
    // prompt.
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);
    assert!(!app.git_changes.enabled);
    assert!(!app.git_changes.fullscreen);
    assert!(matches!(app.focus, Focus::Input));
    app.toggle_git_changes();
    assert!(app.git_changes.enabled, "the window opens again outside");
}

/// A checkout whose HEAD holds `lines` numbered lines, plus its sha.
fn repo_with_a_long_commit(lines: usize) -> (std::path::PathBuf, String) {
    let dir = scratch_repo();
    let body: String = (1..=lines).map(|line| format!("line{line}\n")).collect();
    std::fs::write(dir.join("long.txt"), body).unwrap();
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
    git(&["add", "long.txt"]);
    git(&["commit", "-qm", "a long change"]);
    let head = git_capture(&dir, &["rev-parse", "HEAD"])
        .expect("HEAD")
        .trim()
        .to_string();
    (dir, head)
}

/// Put `app` on the commits band with `rows`, the way opening the window does.
fn commits_app(dir: &std::path::Path, rows: Vec<CommitRow>) -> App {
    let mut app = app_with(Vec::new());
    app.git_changes.cwd = Some(dir.to_path_buf());
    app.git_changes.commit_rows = rows;
    app.set_git_changes_enabled(true);
    app.focus_git_changes();
    app.select_panel(Panel::Commits);
    app
}

fn commit_row(hash: &str, subject: &str) -> CommitRow {
    CommitRow {
        hash: hash.to_string(),
        short: hash[..7.min(hash.len())].to_string(),
        subject: subject.to_string(),
        ..CommitRow::default()
    }
}

#[test]
fn enter_on_a_commit_reads_it_in_the_right_pane_instead_of_a_popup() {
    let (dir, head) = repo_with_a_long_commit(3);
    let mut app = commits_app(&dir, vec![commit_row(&head, "a long change")]);
    let tx = tx();

    app.handle_git_changes_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);

    // No modal: the commit belongs in the pane beside the list.
    assert!(app.text_view.is_none(), "Enter opened a popup");
    let view = app
        .git_changes
        .commit_view
        .as_ref()
        .expect("the pane reads the commit");
    assert_eq!(view.hash, head);
    // The pane holds the commit's metadata and its patch.
    let lines = preview_lines(&mut app);
    assert!(
        lines.iter().any(|line| line.contains("a long change")),
        "the subject is in the pane: {lines:?}"
    );
    assert!(
        lines.iter().any(|line| line.contains("+line1")),
        "the patch is in the pane: {lines:?}"
    );
}

#[test]
fn the_commit_reader_scrolls_the_pane_and_leaves_the_list_selection() {
    let (dir, head) = repo_with_a_long_commit(60);
    let mut app = commits_app(
        &dir,
        vec![
            commit_row(&head, "a long change"),
            commit_row("0123456789abcdef", "older"),
        ],
    );
    let tx = tx();
    let selected_before = app.git_changes.cursor(Panel::Commits).selected;
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);

    let backend = ratatui::backend::TestBackend::new(80, 14);
    let mut terminal = ratatui::Terminal::new(backend).unwrap();
    terminal.draw(|frame| app.draw(frame)).unwrap();
    assert_eq!(
        app.git_changes.commit_view.as_ref().map(|view| view.scroll),
        Some(0),
        "a freshly opened commit starts at the top"
    );

    // `G` jumps to the last line; drawing then scrolls the pane to reach it.
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('G'), KeyModifiers::NONE), &tx);
    terminal.draw(|frame| app.draw(frame)).unwrap();
    let (cursor, scroll) = app
        .git_changes
        .commit_view
        .as_ref()
        .map(|view| (view.cursor, view.scroll))
        .expect("still reading");
    assert!(cursor > 0);
    assert!(scroll > 0, "the pane offset followed the cursor");

    // `k` walks back up without touching the list behind it.
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::NONE), &tx);
    assert_eq!(
        app.git_changes.commit_view.as_ref().map(|view| view.cursor),
        Some(cursor - 1)
    );
    assert_eq!(
        app.git_changes.cursor(Panel::Commits).selected,
        selected_before,
        "scrolling must not move the commit list"
    );
}

#[test]
fn esc_returns_to_the_commit_list_with_the_same_commit_selected() {
    let (dir, head) = repo_with_a_long_commit(3);
    let mut app = commits_app(
        &dir,
        vec![
            commit_row(&head, "a long change"),
            commit_row("0123456789abcdef", "older"),
        ],
    );
    let tx = tx();
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE), &tx);
    let selected = app.git_changes.cursor(Panel::Commits).selected;
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    assert!(app.git_changes.commit_view.is_some());

    app.handle_git_changes_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);

    assert!(
        app.git_changes.commit_view.is_none(),
        "Esc leaves the commit"
    );
    assert!(app.git_changes.enabled, "Esc does not close the window");
    assert_eq!(
        app.git_changes.cursor(Panel::Commits).selected,
        selected,
        "the same commit stays under the cursor"
    );
}

#[test]
fn entering_a_second_commit_replaces_the_pane_and_keeps_reading() {
    let (dir, head) = repo_with_a_long_commit(3);
    let older = "0123456789abcdef0123456789abcdef01234567".to_string();
    let mut app = commits_app(
        &dir,
        vec![
            commit_row(&head, "a long change"),
            commit_row(&older, "older"),
        ],
    );
    let tx = tx();
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    assert_eq!(
        app.git_changes
            .commit_view
            .as_ref()
            .map(|view| view.hash.clone()),
        Some(head.clone())
    );

    // Move down the list and read the other commit: the pane follows, and it is
    // still the pane that owns the keys.
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE), &tx);
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    let view = app.git_changes.commit_view.as_ref().expect("reading again");
    assert_eq!(view.hash, older);
    assert_eq!(view.cursor, 0, "a different commit starts at the top");
    assert!(app.text_view.is_none(), "no popup for the second commit");
}

#[test]
fn an_empty_commit_says_so_instead_of_showing_a_blank_pane() {
    let dir = scratch_repo();
    let ok = std::process::Command::new("git")
        .args(["commit", "--allow-empty", "-qm", "nothing at all"])
        .current_dir(&dir)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.com")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.com")
        .output()
        .unwrap()
        .status
        .success();
    assert!(ok, "the empty commit failed");
    let head = git_capture(&dir, &["rev-parse", "HEAD"])
        .expect("HEAD")
        .trim()
        .to_string();
    let (_, text, _) = commit_preview(&dir, &commit_row(&head, "nothing at all"));
    assert!(
        text.contains("changes no files"),
        "an empty commit says so: {text}"
    );
}

#[test]
fn a_cjk_line_in_a_commit_keeps_its_width_in_the_pane() {
    let dir = scratch_repo();
    std::fs::write(dir.join("cjk.txt"), "日本語のテキストです\n").unwrap();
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
    git(&["add", "cjk.txt"]);
    git(&["commit", "-qm", "add cjk"]);
    let head = git_capture(&dir, &["rev-parse", "HEAD"])
        .expect("HEAD")
        .trim()
        .to_string();
    let mut app = commits_app(&dir, vec![commit_row(&head, "add cjk")]);
    let tx = tx();
    app.handle_git_changes_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    // The whole line survives: nothing is cut at a byte boundary.
    let lines = preview_lines(&mut app);
    assert!(
        lines
            .iter()
            .any(|line| line.contains("日本語のテキストです")),
        "the CJK line is intact: {lines:?}"
    );

    // And it is drawn inside the pane rather than spilling past its border.
    // The patch body sits below the stat, so scroll the pane onto that line
    // first: the assertion is about drawing, not about what happens to fit.
    let target = lines
        .iter()
        .position(|line| line.contains("日本語のテキストです"))
        .expect("the CJK line");
    let mut view = app.git_changes.commit_view.take().expect("reading");
    view.cursor = target;
    // Scroll onto it as well: the pane only follows a cursor that is off screen.
    view.scroll = target;
    app.git_changes.commit_view = Some(view);
    let backend = ratatui::backend::TestBackend::new(80, 16);
    let mut terminal = ratatui::Terminal::new(backend).unwrap();
    terminal.draw(|frame| app.draw(frame)).unwrap();
    let screen = screen_of(&terminal);
    // A wide glyph occupies its cell plus a blank one, so compare the row with
    // that padding ignored: what matters is that every character is there, in
    // order, and that no byte was dropped on a boundary.
    let row = screen
        .lines()
        .find(|line| line.contains('+'))
        .unwrap_or_default();
    let compact: String = row.chars().filter(|ch| !ch.is_whitespace()).collect();
    assert!(
        compact.contains("日本語のテキストです"),
        "the pane drew the whole line: {row:?}"
    );
    // Every row fills exactly the terminal's cells. A wide glyph is drawn as
    // itself plus one placeholder cell, so counting characters counts cells:
    // the CJK line was fitted inside the pane instead of spilling past it.
    for line in screen.lines().filter(|line| !line.is_empty()) {
        assert_eq!(
            line.chars().count(),
            80,
            "a row stays within the terminal: {line:?}"
        );
    }
}
