//! Pane layout, focus and border geometry.

#![allow(clippy::needless_raw_string_hashes)]

use super::*;

#[test]
fn startup_restores_saved_panes_layout_and_focus() {
    let mut app = App::new(None);
    app.restore_workspace(ActiveWorkspace {
        sessions: vec!["a".into(), "b".into()],
        focused: Some("a".into()),
        layout: Some(WorkspaceLayout::Fibonacci),
    });
    assert_eq!(app.layout, PaneLayout::Fibonacci);
    assert_eq!(
        app.workspace_state().layout,
        Some(WorkspaceLayout::Fibonacci)
    );
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let sessions = vec![
        Session::new("a", "a", "/tmp/eix-workspace"),
        Session::new("b", "b", "/tmp/eix-workspace"),
    ];
    app.handle_event(
        Event::Sessions(sessions.clone(), Vec::new(), Vec::new()),
        &tx,
    );
    assert!(matches!(rx.try_recv(), Ok(Command::Attach(id)) if id == "a"));

    app.handle_event(
        Event::Attached(AttachResult {
            session: sessions[0].clone(),
            events: Vec::new(),
            has_more: false,
            queued: Vec::new(),
            goal: None,
        }),
        &tx,
    );
    assert!(matches!(rx.try_recv(), Ok(Command::Attach(id)) if id == "b"));

    app.handle_event(
        Event::Attached(AttachResult {
            session: sessions[1].clone(),
            events: Vec::new(),
            has_more: false,
            queued: Vec::new(),
            goal: None,
        }),
        &tx,
    );

    assert_eq!(view_order(&app), vec!["a", "b"]);
    assert_eq!(app.focused, 0);
    assert_eq!(app.selected, 0);
}

#[test]
fn adjacent_panes_share_one_border() {
    let area = Rect::new(0, 0, 100, 40);
    let two = layout_pane_rects(PaneLayout::Fibonacci, area, 2);
    assert!(pane_borders(&two, 0).contains(Borders::RIGHT));
    assert!(!pane_borders(&two, 1).contains(Borders::LEFT));

    let stacked = vec![Rect::new(0, 0, 20, 10), Rect::new(0, 10, 20, 10)];
    assert!(!pane_borders(&stacked, 0).contains(Borders::BOTTOM));
    assert!(!pane_borders(&stacked, 1).contains(Borders::BOTTOM));
    assert!(pane_borders(&stacked, 1).contains(Borders::TOP));
}

#[test]
fn split_panes_render_both_titles() {
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("s1", "left pane", "/tmp/left"),
        Vec::new(),
    ));
    app.views.push(SessionView::new(
        Session::new("s2", "right pane", "/tmp/right"),
        Vec::new(),
    ));
    app.connected = true;

    let rendered = render_text(&mut app, 80, 20);
    assert!(rendered.contains("left pane"), "{rendered}");
    assert!(rendered.contains("right pane"), "{rendered}");
}

#[test]
fn focused_outermost_pane_colours_its_top_and_right_borders() {
    let mut app = app_with_panes(&["a", "b"]);
    app.layout = PaneLayout::Fibonacci;

    // Focus the left pane: its shared right edge and outer top edge are accent;
    // the unfocused right pane's outer right edge stays muted.
    app.focused = 0;
    let buffer = frame_buffer(&mut app, 80, 20);
    let left = app.pane_areas[0];
    let right = app.pane_areas[1];
    let accent = composer_frame(app.theme);
    let left_top = left.x + left.width - 3;
    assert_eq!(buffer[(left_top, left.y)].symbol(), "─");
    assert_eq!(buffer[(left_top, left.y)].fg, accent);
    assert_eq!(buffer[(left.x + left.width - 1, left.y + 2)].fg, accent);
    assert_eq!(
        buffer[(right.x + right.width - 1, right.y + 2)].fg,
        composer_outer_border(app.theme)
    );

    // Focus the right pane instead: its top and right borders sit on the
    // terminal boundary and must still take the accent colour, while the left
    // pane's top edge fades back to the muted outer frame.
    app.focused = 1;
    let buffer = frame_buffer(&mut app, 80, 20);
    let right_top = right.x + right.width - 3;
    assert_eq!(buffer[(right_top, right.y)].symbol(), "─");
    assert_eq!(buffer[(right_top, right.y)].fg, accent);
    assert_eq!(buffer[(right.x + right.width - 1, right.y + 2)].fg, accent);
    assert_eq!(
        buffer[(left_top, left.y)].fg,
        composer_outer_border(app.theme)
    );
}

#[test]
fn focused_pane_border_uses_the_accent_color() {
    let mut app = app_with_panes(&["a", "b"]);
    // Two panes side by side: this test is about the shared border's colour,
    // so it pins the tiling that gives the left pane a vertical shared edge
    // instead of following the startup default.
    app.layout = PaneLayout::Fibonacci;
    app.focused = 0;
    let backend = ratatui::backend::TestBackend::new(80, 20);
    let mut terminal = ratatui::Terminal::new(backend).unwrap();
    terminal.draw(|frame| app.draw(frame)).unwrap();
    let buffer = terminal.backend().buffer();
    let left = app.pane_areas[0];
    let right = app.pane_areas[1];
    // The shared right edge belongs to the focused left pane; its outer left
    // edge stays muted by `soften_outer_border`, while its top edge on the
    // terminal boundary keeps the focus colour.
    let focused = &buffer[(left.x + left.width - 1, left.y + 2)];
    let outer = &buffer[(left.x, left.y + 2)];
    let inactive = &buffer[(right.x + right.width - 1, right.y + 2)];

    assert_eq!(
        focused.fg,
        composer_frame(app.theme),
        "shared focused pane border should fall back to the semantic accent"
    );
    assert_eq!(
        focused.fg,
        Color::Rgb(122, 162, 247),
        "inherit has no preset accent, so the frame takes Slot::Accent"
    );
    assert_ne!(
        focused.fg,
        Color::Reset,
        "the focused frame must be visible"
    );
    assert_ne!(
        focused.fg,
        composer_pane_border(app.theme),
        "focused and unfocused borders must differ"
    );
    assert_eq!(
        focused.symbol(),
        "│",
        "focused pane border should use the fine dashed line"
    );
    assert_eq!(
        outer.fg,
        composer_outer_border(app.theme),
        "the outer frame should fade into the page"
    );
    assert_eq!(outer.symbol(), "│");
    let corner = &buffer[(left.x, left.y)];
    assert_eq!(
        corner.fg,
        composer_frame(app.theme),
        "the focused pane's outermost top edge keeps the accent colour"
    );
    assert_eq!(corner.symbol(), "┌");
    assert_eq!(
        inactive.fg,
        composer_pane_border(app.theme),
        "inactive pane border should stay muted"
    );
    assert_eq!(inactive.fg, Color::DarkGray);
    assert_eq!(composer_frame(app.theme), Color::Rgb(122, 162, 247));
    assert_ne!(
        focused.fg, inactive.fg,
        "focused and inactive frames differ"
    );
    assert_ne!(focused.fg, Color::Reset);
    assert_eq!(inactive.symbol(), "│");

    let focused_name = (left.x..left.x + left.width)
        .map(|x| &buffer[(x, left.y)])
        .find(|cell| cell.symbol() == "a")
        .expect("focused pane name");
    assert!(
        focused_name.modifier.contains(Modifier::UNDERLINED),
        "focused session name should be underscored"
    );
    assert_eq!(
        focused_name.fg,
        composer_frame(app.theme),
        "the title should keep its accent color"
    );

    let inactive_name = (right.x..right.x + right.width)
        .map(|x| &buffer[(x, right.y)])
        .find(|cell| cell.symbol() == "b")
        .expect("inactive pane name");
    assert_eq!(
        inactive_name.fg,
        composer_muted(app.theme),
        "an inactive title stays readable even though its frame fades"
    );
    assert!(
        !inactive_name.modifier.contains(Modifier::DIM),
        "the muted title should not also be dimmed"
    );
}

#[test]
fn horizontal_layout_gives_the_first_pane_most_height() {
    let area = Rect::new(0, 0, 100, 40);
    let rects = layout_pane_rects(PaneLayout::Horizontal, area, 5);
    assert_eq!(rects.len(), 5);
    assert!(rects[0].height > rects[1].height);
    for rect in &rects {
        assert_eq!(rect.x, area.x);
        assert_eq!(rect.width, area.width);
        assert!(rect.y + rect.height <= area.y + area.height);
    }
    for pair in rects.windows(2) {
        assert_eq!(pair[0].y + pair[0].height, pair[1].y);
    }
}

#[test]
fn horizontal_layout_never_falls_back_to_tabs() {
    let mut app = app_with_panes(&["a", "b", "c", "d", "e"]);
    app.layout = PaneLayout::Horizontal;
    assert_eq!(
        app.effective_layout(Rect::new(0, 0, 80, 16)),
        PaneLayout::Horizontal
    );
    assert_eq!(
        app.effective_layout(Rect::new(0, 0, 80, 40)),
        PaneLayout::Horizontal
    );
}

#[test]
fn horizontal_layout_keeps_every_pane_visible_when_short() {
    for height in [12, 16, 20, 24] {
        let mut app = app_with_panes(&["a", "b", "c", "d", "e"]);
        app.layout = PaneLayout::Horizontal;
        app.focused = 0;
        let rendered = render_text(&mut app, 80, height);
        assert!(
            !rendered.contains("□ 1 session a"),
            "horizontal layout fell back to tabs at height {height}:\n{rendered}"
        );
        for id in ["a", "b", "c", "d", "e"] {
            assert!(
                rendered.contains(&format!("session {id}")),
                "pane {id} missing at height {height}:\n{rendered}"
            );
        }
    }
}

#[test]
fn horizontal_layout_shows_head_plus_four_following_panes() {
    let mut app = app_with_panes(&["a", "b", "c", "d", "e", "f", "g", "h"]);
    app.layout = PaneLayout::Horizontal;
    let rendered = render_text(&mut app, 80, 30);
    assert!(!rendered.contains("□ 1 session a"), "{rendered}");
    for id in ["a", "b", "c", "d", "e"] {
        assert!(
            rendered.contains(&format!("session {id}")),
            "pane {id} should be visible:\n{rendered}"
        );
    }
    for id in ["f", "g", "h"] {
        assert!(
            !rendered.contains(&format!("session {id}")),
            "pane {id} should be hidden:\n{rendered}"
        );
    }
    assert_eq!(
        app.pane_areas.iter().filter(|rect| rect.height > 0).count(),
        5
    );

    // The first pane keeps the same height as with only five panes.
    let mut five = app_with_panes(&["a", "b", "c", "d", "e"]);
    five.layout = PaneLayout::Horizontal;
    render_text(&mut five, 80, 30);
    assert_eq!(app.pane_areas[0], five.pane_areas[0]);
}

#[test]
fn horizontal_layout_slides_to_a_focused_hidden_pane() {
    let mut app = app_with_panes(&["a", "b", "c", "d", "e", "f", "g", "h"]);
    app.layout = PaneLayout::Horizontal;
    app.focused = 7;
    let rendered = render_text(&mut app, 80, 30);

    // Head plus the four following panes ending at the focused one.
    for id in ["a", "e", "f", "g", "h"] {
        assert!(
            rendered.contains(&format!("session {id}")),
            "pane {id} should be visible:\n{rendered}"
        );
    }
    for id in ["b", "c", "d"] {
        assert!(
            !rendered.contains(&format!("session {id}")),
            "pane {id} should be hidden:\n{rendered}"
        );
    }
    assert!(app.pane_areas[7].height > 0);
    assert_eq!(app.pane_areas[1].height, 0);
}

#[test]
fn fibonacci_layout_spirals_from_the_first_pane() {
    let area = Rect::new(0, 0, 100, 40);
    for count in 1..=7 {
        let rects = layout_pane_rects(PaneLayout::Fibonacci, area, count);
        assert_eq!(rects.len(), count);
        for rect in &rects {
            assert!(rect.x >= area.x);
            assert!(rect.y >= area.y);
            assert!(rect.x + rect.width <= area.x + area.width);
            assert!(rect.y + rect.height <= area.y + area.height);
        }
        if count > 1 {
            assert_eq!(rects[0].height, area.height);
            // Every cut halves the remaining rectangle, including the first.
            assert_eq!(rects[0].width, area.width / 2);
            assert_eq!(rects[1].width, area.width / 2);
            assert_eq!(rects[1].x, rects[0].x + rects[0].width);
            assert_eq!(rects[1].y, area.y);
        }
        if count >= 4 {
            // The spiral turns around the right edge after the top pane.
            assert!(rects[2].x > rects[3].x);
        }
    }
}

#[test]
fn fibonacci_diagonal_layout_takes_the_top_left_half_each_cut() {
    let area = Rect::new(0, 0, 100, 40);
    for count in 1..=7 {
        let rects = layout_pane_rects(PaneLayout::FibonacciDiagonal, area, count);
        assert_eq!(rects.len(), count);
        for rect in &rects {
            assert!(rect.x >= area.x);
            assert!(rect.y >= area.y);
            assert!(rect.x + rect.width <= area.x + area.width);
            assert!(rect.y + rect.height <= area.y + area.height);
        }
        if count > 1 {
            // First cut is vertical; the pane keeps the left half, and with
            // only two panes the second fills what is left.
            assert_eq!(rects[0], Rect::new(0, 0, 50, area.height));
        }
        if count > 2 {
            // Second cut is horizontal; the pane keeps the top of what is
            // left, not the top of the whole body.
            assert_eq!(rects[1], Rect::new(50, 0, 50, 20));
        }
    }
    // Unlike the spiral, the third pane stays on the left of the remaining
    // rectangle instead of wrapping to its right edge.
    let rects = layout_pane_rects(PaneLayout::FibonacciDiagonal, area, 4);
    assert_eq!(rects[2], Rect::new(50, 20, 25, 20));
}

#[test]
fn stack_hori_layout_puts_a_master_above_rows() {
    let area = Rect::new(0, 0, 100, 40);
    assert_eq!(
        layout_pane_rects(PaneLayout::StackHori, area, 1),
        vec![area]
    );
    let rects = layout_pane_rects(PaneLayout::StackHori, area, 4);
    assert_eq!(rects.len(), 4);
    // One master owns the top half of the body.
    assert_eq!(rects[0], Rect::new(0, 0, 100, 20));
    // The remaining three split the lower half into full-width rows; the last
    // row takes the rounding remainder.
    assert_eq!(rects[1], Rect::new(0, 20, 100, 6));
    assert_eq!(rects[2], Rect::new(0, 26, 100, 7));
    assert_eq!(rects[3], Rect::new(0, 33, 100, 7));
}

#[test]
fn stack_vert_layout_puts_a_master_above_columns() {
    let area = Rect::new(0, 0, 100, 40);
    assert_eq!(
        layout_pane_rects(PaneLayout::StackVert, area, 1),
        vec![area]
    );
    let rects = layout_pane_rects(PaneLayout::StackVert, area, 4);
    assert_eq!(rects.len(), 4);
    assert_eq!(rects[0], Rect::new(0, 0, 100, 20));
    // The remaining three share the lower half as columns.
    assert_eq!(rects[1], Rect::new(0, 20, 33, 20));
    assert_eq!(rects[2], Rect::new(33, 20, 33, 20));
    assert_eq!(rects[3], Rect::new(66, 20, 34, 20));
}

#[test]
fn buttom_layout_keeps_the_master_first_above_the_row() {
    let area = Rect::new(0, 0, 100, 40);
    assert_eq!(layout_pane_rects(PaneLayout::Buttom, area, 1), vec![area]);
    let rects = layout_pane_rects(PaneLayout::Buttom, area, 4);
    assert_eq!(rects.len(), 4);
    // The master hugs the bottom edge but is still pane 1.
    assert_eq!(rects[0], Rect::new(0, 20, 100, 20));
    // The remaining sessions share one full-height row above it.
    assert_eq!(rects[1], Rect::new(0, 0, 33, 20));
    assert_eq!(rects[2], Rect::new(33, 0, 33, 20));
    assert_eq!(rects[3], Rect::new(66, 0, 34, 20));
}

#[test]
fn grid_layout_centres_rows_of_cells() {
    let area = Rect::new(0, 0, 100, 40);
    assert_eq!(layout_pane_rects(PaneLayout::Grid, area, 1), vec![area]);
    assert_eq!(
        layout_pane_rects(PaneLayout::Grid, area, 4),
        vec![
            Rect::new(0, 0, 50, 20),
            Rect::new(50, 0, 50, 20),
            Rect::new(0, 20, 50, 20),
            Rect::new(50, 20, 50, 20),
        ]
    );
    // Three panes use two columns; the lone third pane is centred under them.
    let three = layout_pane_rects(PaneLayout::Grid, area, 3);
    assert_eq!(three[2], Rect::new(25, 20, 50, 20));
    // Five panes use a 3x2 grid; the two-pane last row shifts right.
    let five = layout_pane_rects(PaneLayout::Grid, area, 5);
    assert_eq!(five[0], Rect::new(0, 0, 33, 20));
    assert_eq!(five[3], Rect::new(16, 20, 33, 20));
    assert_eq!(five[4], Rect::new(49, 20, 33, 20));
    // An empty body must not divide by zero.
    assert_eq!(
        layout_pane_rects(PaneLayout::Grid, Rect::new(0, 0, 0, 0), 3).len(),
        3
    );
}

#[test]
fn stack_layout_survives_a_zero_height_body() {
    let area = Rect::new(0, 0, 100, 0);
    for layout in [
        PaneLayout::StackHori,
        PaneLayout::StackVert,
        PaneLayout::Buttom,
    ] {
        let rects = layout_pane_rects(layout, area, 4);
        assert_eq!(rects.len(), 4);
        for rect in &rects {
            assert_eq!(rect.height, 0);
        }
        // Fewer rows than panes must not divide by zero either.
        let tall = Rect::new(0, 0, 100, 2);
        let rects = layout_pane_rects(layout, tall, 5);
        assert_eq!(rects.len(), 5);
        for rect in &rects {
            assert!(rect.y + rect.height <= tall.y + tall.height);
        }
    }
}

#[test]
fn layout_names_accept_void_spellings() {
    assert_eq!(
        PaneLayout::from_name("stack_hori"),
        Some(PaneLayout::StackHori)
    );
    assert_eq!(
        PaneLayout::from_name("stack-vertical"),
        Some(PaneLayout::StackVert)
    );
    assert_eq!(
        PaneLayout::from_name("fibonacci_diagonal"),
        Some(PaneLayout::FibonacciDiagonal)
    );
    // The earlier spelling keeps working for configs written before the rename.
    assert_eq!(
        PaneLayout::from_name("dwindle"),
        Some(PaneLayout::FibonacciDiagonal)
    );
    assert_eq!(PaneLayout::from_name("grid"), Some(PaneLayout::Grid));
    assert_eq!(PaneLayout::from_name("buttom"), Some(PaneLayout::Buttom));
    // The earlier spelling keeps working for configs written before the rename.
    assert_eq!(
        PaneLayout::from_name("main-bottom"),
        Some(PaneLayout::Buttom)
    );
    assert_eq!(PaneLayout::from_name("columns"), Some(PaneLayout::Columns));
    assert_eq!(PaneLayout::from_name("column"), Some(PaneLayout::Columns));
    assert_eq!(
        PaneLayout::from_name("columns_only"),
        Some(PaneLayout::Columns)
    );
    assert_eq!(PaneLayout::Columns.label(), "columns");
}

#[test]
fn columns_layout_puts_every_pane_in_one_row_with_shrinking_widths() {
    let area = Rect::new(0, 0, 80, 20);
    for (count, expected) in [
        (1usize, vec![80u16]),
        (2, vec![53, 27]),
        (3, vec![46, 23, 11]),
        (4, vec![43, 21, 11, 5]),
        (5, vec![41, 21, 10, 5, 3]),
    ] {
        let rects = layout_pane_rects(PaneLayout::Columns, area, count);
        assert_eq!(rects.len(), count, "count {count}");
        assert_eq!(
            rects.iter().map(|r| r.width).collect::<Vec<_>>(),
            expected,
            "count {count}"
        );
        assert_eq!(rects[0].x, 0);
        for rect in &rects {
            assert_eq!(rect.y, 0);
            assert_eq!(rect.height, 20);
        }
        for pair in rects.windows(2) {
            assert_eq!(pair[1].x, pair[0].x + pair[0].width, "count {count}");
            assert!(
                pair[1].width < pair[0].width,
                "count {count}: widths must strictly shrink"
            );
        }
        let last = rects.last().unwrap();
        assert_eq!(last.x + last.width, 80, "count {count}");
    }
    assert!(layout_pane_rects(PaneLayout::Columns, area, 0).is_empty());
}

#[test]
fn columns_layout_clamps_tiny_widths_and_drops_overflow_panes() {
    // Narrow bodies keep every visible column >= 1 cell and sum to the width.
    for (width, count, expected) in [
        (8u16, 2usize, vec![5u16, 3]),
        (8, 3, vec![5, 2, 1]),
        (8, 4, vec![4, 2, 1, 1]),
    ] {
        let rects = layout_pane_rects(PaneLayout::Columns, Rect::new(0, 0, width, 6), count);
        assert_eq!(rects.len(), count, "width {width} count {count}");
        assert_eq!(rects.iter().map(|r| r.width).collect::<Vec<_>>(), expected);
        assert!(rects.iter().all(|r| r.width >= 1 && r.height == 6));
        assert_eq!(rects.iter().map(|r| r.width).sum::<u16>(), width);
        for pair in rects.windows(2) {
            assert_eq!(pair[1].x, pair[0].x + pair[0].width);
        }
    }
    // More panes than cells: only the panes that fit one cell each remain.
    let rects = layout_pane_rects(PaneLayout::Columns, Rect::new(0, 0, 3, 5), 5);
    assert_eq!(rects.len(), 3, "overflow panes are dropped");
    assert_eq!(
        rects.iter().map(|r| r.width).collect::<Vec<_>>(),
        vec![1, 1, 1]
    );
    assert_eq!(rects.iter().map(|r| r.width).sum::<u16>(), 3);
    // Zero width never panics.
    let rects = layout_pane_rects(PaneLayout::Columns, Rect::new(0, 0, 0, 5), 3);
    assert_eq!(rects.len(), 3);
    assert!(rects.iter().all(|r| r.width == 0));
}

#[test]
fn columns_layout_renders_three_side_by_side_panes_with_borders() {
    let mut app = app_with_panes(&["a", "b", "c"]);
    app.layout = PaneLayout::Columns;
    app.focused = 0;
    let rendered = render_text(&mut app, 80, 20);
    let areas = app.pane_areas.clone();
    assert_eq!(areas.len(), 3);
    assert_eq!(areas[0].width, 46);
    assert_eq!(areas[1].width, 23);
    assert_eq!(areas[2].width, 11);
    assert_eq!(areas[0].x, 0);
    assert_eq!(areas[1].x, 46);
    assert_eq!(areas[2].x, 69);
    // Same row and full pane height: the body sits below the status line and
    // above the composer, so compare the panes against each other.
    let row = areas[0].y;
    let height = areas[0].height;
    assert!(height > 0);
    assert!(areas.iter().all(|a| a.y == row && a.height == height));
    assert!(rendered.contains("session a"), "{rendered}");
    assert!(rendered.contains("session b"), "{rendered}");
    // The third pane is only 11 cells wide, so its title is truncated.
    assert!(rendered.contains("3 □ ses…"), "{rendered}");
    // All three panes share the top row. Adjacent panes share borders, so
    // there is one outer top-left corner and one top-right corner per pane.
    let top_row = rendered.lines().next().expect("first row");
    assert_eq!(top_row.matches('┌').count(), 1, "{top_row}");
    assert_eq!(top_row.matches('┐').count(), 3, "{top_row}");
    // The first two titles fit on the shared top row; the narrow third pane
    // shows its index badge and truncated name.
    assert!(top_row.contains("session a"), "{top_row}");
    assert!(top_row.contains("session b"), "{top_row}");
    assert!(top_row.contains("3 □"), "third pane header: {top_row}");
    let a_end = areas[0].x + areas[0].width;
    let b_end = areas[1].x + areas[1].width;
    assert!(areas[1].width < areas[0].width, "{areas:?}");
    assert!(a_end <= b_end, "{areas:?}");
}

#[test]
fn layout_columns_command_switches_layout() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["a", "b", "c"]);
    app.run_action("layout-columns", &tx);
    assert_eq!(app.layout, PaneLayout::Columns);
    assert_eq!(app.status, "layout: columns");
    // The alternate spelling works too.
    app.run_action("layout-horizontal", &tx);
    app.run_action("layout-column", &tx);
    assert_eq!(app.layout, PaneLayout::Columns);
}

#[test]
fn columns_is_last_in_default_order_and_buttom_stays_startup_default() {
    let order = PaneLayout::default_order();
    assert_eq!(order.len(), 10);
    assert_eq!(order[0], PaneLayout::Buttom);
    assert_eq!(order.last(), Some(&PaneLayout::Columns));
    assert_eq!(App::new(None).layout, PaneLayout::Buttom);
}

#[test]
fn hacker_layout_cascades_four_fifths_cards() {
    let area = Rect::new(0, 0, 100, 40);
    let rects = layout_pane_rects(PaneLayout::Hacker, area, 3);
    assert_eq!(rects.len(), 3);
    let percent = HACKER_CARD_PERCENT as u16;
    let (card_width, card_height) = (area.width * percent / 100, area.height * percent / 100);
    for rect in &rects {
        assert_eq!((rect.width, rect.height), (card_width, card_height));
        assert!(rect.x >= area.x && rect.y >= area.y);
        assert!(rect.x + rect.width <= area.x + area.width);
        assert!(rect.y + rect.height <= area.y + area.height);
    }
    let start_x = area.x + (area.width / 100).max(1);
    let start_y = area.y + (area.height / 100).max(1);
    let step_x = area.width / 32;
    let step_y = area.height / 32;
    // The oldest card is furthest down the cascade; the newest sits at the
    // initial offset.
    assert_eq!(
        (rects[0].x, rects[0].y),
        (start_x + 2 * step_x, start_y + 2 * step_y)
    );
    assert_eq!(
        (rects[1].x, rects[1].y),
        (start_x + step_x, start_y + step_y)
    );
    assert_eq!((rects[2].x, rects[2].y), (start_x, start_y));
}

#[test]
fn hacker_layout_centers_cards_that_would_leave_the_body() {
    let area = Rect::new(0, 0, 100, 40);
    let count = 20;
    let rects = layout_pane_rects(PaneLayout::Hacker, area, count);
    let percent = HACKER_CARD_PERCENT as u16;
    let (card_width, card_height) = (area.width * percent / 100, area.height * percent / 100);
    let centered = Rect::new(
        area.x + (area.width - card_width) / 2,
        area.y + (area.height - card_height) / 2,
        card_width,
        card_height,
    );
    assert_eq!(rects[0], centered);
    // The newest card still sits at the initial offset.
    assert_eq!(rects[count - 1].x, area.x + (area.width / 100).max(1));
}

#[test]
fn hacker_layout_keeps_the_focused_pane_on_top() {
    let indices = vec![0, 1, 2];
    assert_eq!(
        pane_draw_order(PaneLayout::Hacker, indices.clone(), 1),
        vec![0, 2, 1]
    );
    // Disjoint layouts keep their stable order.
    assert_eq!(
        pane_draw_order(PaneLayout::Fibonacci, indices, 1),
        vec![0, 1, 2]
    );
}

#[test]
fn clicking_overlapping_hacker_cards_prefers_the_topmost_pane() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["a", "b", "c"]);
    app.layout = PaneLayout::Hacker;
    app.focused = 0;
    // The focused pane is painted last, then the highest index of the rest.
    app.pane_areas = vec![
        Rect::new(10, 5, 40, 20),
        Rect::new(6, 3, 40, 20),
        Rect::new(2, 1, 40, 20),
    ];
    let click = |column, row| MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column,
        row,
        modifiers: KeyModifiers::NONE,
    };

    app.handle_mouse(click(12, 6), &tx);
    assert_eq!(app.focused, 0, "the focused card covers the others");
    app.handle_mouse(click(7, 4), &tx);
    assert_eq!(app.focused, 2, "later cards sit above earlier ones");
    app.handle_mouse(click(44, 4), &tx);
    assert_eq!(app.focused, 1, "a card outside the top ones is reachable");
    app.handle_mouse(click(3, 2), &tx);
    assert_eq!(app.focused, 2, "clicks outside the focused card reach it");
}

#[test]
fn hacker_layout_draws_opaque_cards() {
    let mut app = app_with_panes(&["a", "b"]);
    app.layout = PaneLayout::Hacker;
    // The front card is the focused one; the card behind it starts one row
    // lower, so its top border and title land on the front card's first inner
    // row. Without an explicit fill the title would show through the blank
    // transcript row.
    app.focused = 1;
    let rendered = render_text(&mut app, 80, 24);
    let front = app.pane_areas[1];
    let inner_row = rendered
        .lines()
        .nth(front.y as usize + 1)
        .expect("the front card's first inner row");
    assert!(
        !inner_row.contains("session a"),
        "the back card showed through the front one:\n{rendered}"
    );
}

#[test]
fn ctrl_digits_switch_tabby_tabs_in_insert_mode() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["a", "b", "c"]);
    app.layout = PaneLayout::Tabby;
    app.focus_input();
    app.focused = 0;

    app.handle_key(
        KeyEvent::new(KeyCode::Char('3'), KeyModifiers::CONTROL),
        &tx,
    );

    assert_eq!(app.focused, 2);
    assert_eq!(app.views[app.focused].session.id, "c");
    assert_eq!(app.input.mode(), Mode::Insert);
    assert_eq!(app.status, "tab 3/3 focused");

    // The global shortcut also works while the prompt is in normal mode.
    app.input.enter_normal();
    app.handle_key(
        KeyEvent::new(KeyCode::Char('1'), KeyModifiers::CONTROL),
        &tx,
    );
    assert_eq!(app.focused, 0);
    assert_eq!(app.views[app.focused].session.id, "a");
    assert_eq!(app.input.mode(), Mode::Normal);
    assert_eq!(app.status, "tab 1/3 focused");
}

#[test]
fn layout_cycle_walks_the_configured_order() {
    let mut app = App::new(None);
    app.set_layout_order(&["tabby".into(), "horizontal".into()]);

    // Fibonacci is not enabled, so applying the list starts at its first entry.
    assert_eq!(app.layout, PaneLayout::Tabby);
    let mut seen = Vec::new();
    for _ in 0..2 {
        app.cycle_layout();
        seen.push(app.layout);
    }
    assert_eq!(seen, vec![PaneLayout::Horizontal, PaneLayout::Tabby]);
}

#[test]
fn layout_cycle_defaults_to_every_layout() {
    let mut app = App::new(None);
    let mut seen = Vec::new();
    for _ in PaneLayout::default_order() {
        app.cycle_layout();
        seen.push(app.layout);
    }
    let order = PaneLayout::default_order();
    let mut expected: Vec<PaneLayout> = order.iter().copied().skip(1).collect();
    expected.push(order[0]);
    assert_eq!(seen, expected);
}

#[test]
fn disabled_layouts_are_not_selected_by_leader_keys() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["a", "b", "c"]);
    app.focus = Focus::Transcript;
    app.set_layout_order(&["tabby".into()]);
    app.set_layout(PaneLayout::Tabby);
    let toasts = app.toasts.len();

    app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
    app.handle_key(KeyEvent::new(KeyCode::Char('v'), KeyModifiers::NONE), &tx);

    assert_eq!(app.layout, PaneLayout::Tabby);
    assert_eq!(app.status, "layout horizontal is disabled");
    assert_eq!(app.toasts.len(), toasts);
}

#[test]
fn layout_order_ignores_unknown_names_and_empty_lists() {
    let mut app = App::new(None);
    app.set_layout_order(&[
        "grid".into(),
        "TABBY".into(),
        "bogus".into(),
        "tabby".into(),
    ]);
    assert_eq!(app.layout_order, vec![PaneLayout::Grid, PaneLayout::Tabby]);
    let warning = app
        .config_problem
        .as_deref()
        .expect("unknown layout warning");
    assert!(warning.contains("bogus"), "{warning}");

    let mut app = App::new(None);
    app.set_layout_order(&[]);
    assert_eq!(app.layout_order, PaneLayout::default_order());

    let mut app = App::new(None);
    app.set_layout_order(&["bogus".into()]);
    assert_eq!(app.layout_order, PaneLayout::default_order());
}

#[test]
fn restoring_a_disabled_layout_keeps_the_first_enabled_one() {
    let mut app = App::new(None);
    app.set_layout_order(&["tabby".into(), "horizontal".into()]);
    app.restore_workspace(ActiveWorkspace {
        sessions: Vec::new(),
        focused: None,
        layout: Some(WorkspaceLayout::Hacker),
    });
    assert_eq!(app.layout, PaneLayout::Tabby);

    app.restore_workspace(ActiveWorkspace {
        sessions: Vec::new(),
        focused: None,
        layout: Some(WorkspaceLayout::Horizontal),
    });
    assert_eq!(app.layout, PaneLayout::Horizontal);
}

#[test]
fn new_apps_start_in_the_first_enabled_layout() {
    // No saved workspace, so the startup layout is `[layout] enabled[0]`.
    // The shipped default starts with `buttom`.
    assert_eq!(App::new(None).layout, PaneLayout::Buttom);
}

#[test]
fn a_configured_order_decides_the_startup_layout() {
    // Not the default first entry: proves the order, not a coincidence.
    let mut app = App::new(None);
    app.set_layout_order(&["grid".into(), "tabby".into()]);
    assert_eq!(app.layout, PaneLayout::Grid);
}

#[test]
fn an_empty_order_falls_back_to_the_first_default_layout() {
    let mut app = App::new(None);
    app.set_layout_order(&[]);
    assert_eq!(app.layout, PaneLayout::default_order()[0]);
    assert_eq!(app.layout, PaneLayout::Buttom);
}

#[test]
fn a_saved_layout_wins_over_the_first_enabled_one() {
    let mut app = App::new(None);
    // Enabled first entry is `buttom`; the saved layout must still win.
    app.set_layout_order(&["buttom".into(), "tabby".into()]);
    app.restore_workspace(ActiveWorkspace {
        sessions: Vec::new(),
        focused: None,
        layout: Some(WorkspaceLayout::Tabby),
    });
    assert_eq!(app.layout, PaneLayout::Tabby);

    // A later config change keeps a still-enabled saved layout, and falls back
    // to the new first entry when that layout is no longer enabled.
    app.set_layout_order(&["tabby".into(), "grid".into()]);
    assert_eq!(app.layout, PaneLayout::Tabby);
    app.set_layout_order(&["grid".into(), "buttom".into()]);
    assert_eq!(app.layout, PaneLayout::Grid);
}

#[test]
fn ctrl_digits_and_leader_letters_switch_panes_and_layouts() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["a", "b", "c"]);
    app.focus = Focus::Transcript;
    app.focused = 0;

    app.handle_key(
        KeyEvent::new(KeyCode::Char('2'), KeyModifiers::CONTROL),
        &tx,
    );
    assert_eq!(app.focused, 1);

    for (leader, expected) in [
        ('v', PaneLayout::Horizontal),
        ('t', PaneLayout::Tabby),
        ('r', PaneLayout::Fibonacci),
        ('d', PaneLayout::Hacker),
        ('l', PaneLayout::Tabby),
    ] {
        app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
        app.handle_key(
            KeyEvent::new(KeyCode::Char(leader), KeyModifiers::NONE),
            &tx,
        );
        assert_eq!(app.layout, expected, "leader {leader}");
        let toast = app.toasts.last().expect("layout toast");
        assert_eq!(toast.text, format!("layout: {}", expected.label()));
        assert_eq!(toast.tone, ToastTone::Success);
    }
    assert_eq!(app.status, "layout: tabby");
    let rendered = render_text(&mut app, 80, 20);
    assert!(
        rendered
            .lines()
            .nth(1)
            .is_some_and(|line| line.contains("layout: tabby")),
        "{rendered}"
    );
}

#[test]
fn every_layout_renders_a_three_pane_session_set() {
    for layout in [
        PaneLayout::Horizontal,
        PaneLayout::Tabby,
        PaneLayout::Fibonacci,
        PaneLayout::FibonacciDiagonal,
        PaneLayout::Grid,
        PaneLayout::StackHori,
        PaneLayout::StackVert,
        PaneLayout::Buttom,
        PaneLayout::Hacker,
        PaneLayout::Columns,
    ] {
        let mut app = app_with_panes(&["a", "b", "c"]);
        app.layout = layout;
        app.focused = 0;
        let rendered = render_text(&mut app, 80, 30);
        assert!(
            rendered.contains("session a"),
            "{layout:?} lost the first pane:\n{rendered}"
        );
    }
}

#[test]
fn tab_layout_renders_all_tabs_but_only_the_active_pane() {
    let mut app = app_with_panes(&["a", "b", "c"]);
    app.layout = PaneLayout::Tabby;
    app.focused = 1;

    let rendered = render_text(&mut app, 80, 20);
    assert!(rendered.contains("session a"), "{rendered}");
    assert!(rendered.contains("session b"), "{rendered}");
    assert!(rendered.contains("session c"), "{rendered}");
    // The active tab is told apart by colour; inactive tabs are not separate
    // panes.
    assert!(rendered.contains("□ 2 session b"), "{rendered}");

    // Tabs sit directly above the prompt box; the session banner lives in
    // the statusline on the final row.
    let lines: Vec<&str> = rendered.lines().collect();
    let tab_row = lines
        .iter()
        .position(|line| line.contains("□ 2 session b"))
        .expect("tab strip");
    let prompt_top = tab_row + 1;
    assert!(lines[prompt_top].contains('┌'), "{rendered}");
    assert!(status_bar_row(&rendered).contains("Full  ·"), "{rendered}");
}

#[test]
fn clicking_a_tabby_tab_focuses_that_pane() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["a", "b", "c"]);
    app.layout = PaneLayout::Tabby;
    app.focused = 0;
    app.focus_input();
    // Render once so the tab strip records its hit boxes.
    let _ = render_text(&mut app, 80, 20);
    assert_eq!(
        app.tab_areas
            .iter()
            .map(|(_, index)| *index)
            .collect::<Vec<_>>(),
        vec![0, 1, 2]
    );

    let (rect, index) = app.tab_areas[2];
    assert_eq!(index, 2);
    app.handle_mouse(
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: rect.x + 1,
            row: rect.y,
            modifiers: KeyModifiers::NONE,
        },
        &tx,
    );

    assert_eq!(app.focused, 2);
    assert_eq!(app.focused_session_id().as_deref(), Some("c"));
    assert_eq!(app.status, "tab 3/3 focused");
    // Switching tabs leaves the prompt cursor alone, like `Ctrl-3`.
    assert!(matches!(app.focus, Focus::Input));
    assert_eq!(app.input.mode(), Mode::Insert);
}

#[test]
fn leaving_tabby_layout_clears_tab_hit_boxes() {
    let mut app = app_with_panes(&["a", "b", "c"]);
    app.layout = PaneLayout::Tabby;
    let _ = render_text(&mut app, 80, 20);
    assert!(!app.tab_areas.is_empty());

    app.layout = PaneLayout::Fibonacci;
    let _ = render_text(&mut app, 80, 20);
    assert!(app.tab_areas.is_empty());
}

#[test]
fn fibonacci_layout_shows_every_pane_without_a_tab_strip() {
    let mut app = app_with_panes(&["a", "b", "c"]);
    app.layout = PaneLayout::Fibonacci;
    app.focused = 1;

    let rendered = render_text(&mut app, 80, 24);
    assert!(rendered.contains("session a"), "{rendered}");
    assert!(rendered.contains("session b"), "{rendered}");
    assert!(rendered.contains("session c"), "{rendered}");
    assert!(!rendered.contains("□ 2 session b"), "{rendered}");
}

#[test]
fn an_unread_pane_title_uses_the_success_colour_and_a_dot() {
    let mut app = app_with_panes(&["a", "b"]);
    app.layout = PaneLayout::Fibonacci;
    app.focused = 0;
    app.views[1].unread = true;

    let rendered = render_text(&mut app, 80, 24);
    assert!(rendered.contains("• session b"), "{rendered}");
}

#[test]
fn subagent_picker_enter_opens_the_child_pane() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["parent"]);
    app.views[0].upsert_subagent("child-1".into(), "call-1".into(), "parent/review-2".into());
    app.views[0].upsert_subagent("child-2".into(), "call-2".into(), "parent/scout-1".into());

    app.open_picker(PickerKind::SubagentActivity, &tx);
    // Sorted rows: review-2 first, scout-1 second.
    app.picker.as_mut().expect("picker").selected = 1;
    app.picker_enter(PickerKind::SubagentActivity, &tx);

    assert!(app.picker.is_none());
    assert_eq!(
        app.pending_attach
            .as_ref()
            .map(|pending| pending.session_id.as_str()),
        Some("child-2")
    );
    match rx.try_recv() {
        Ok(Command::Attach(session_id)) => assert_eq!(session_id, "child-2"),
        Ok(_) => panic!("unexpected command"),
        Err(err) => panic!("unexpected command error: {err}"),
    }
}

#[test]
fn returning_to_parent_closes_a_child_pane_before_the_parent() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    let parent = Session::new("parent", "parent", "/tmp");
    let mut child = Session::new("child-1", "parent/scout-1", "/tmp");
    child.origin = eix_core::SessionOrigin::Agent;
    child.parent_id = Some("parent".into());
    app.sessions = vec![parent.clone(), child.clone()];
    let mut child_view = SessionView::new(child, Vec::new());
    child_view.text_lines = vec!["  ← parent agent · click to return".into()];
    app.views.push(child_view);
    app.views.push(SessionView::new(parent, Vec::new()));
    app.focused = 0;
    app.pane_areas = vec![Rect::new(0, 0, 30, 10), Rect::new(30, 0, 30, 10)];

    let mouse = |kind, column, row| MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    };
    app.handle_mouse(mouse(MouseEventKind::Down(MouseButton::Left), 10, 1), &tx);
    app.handle_mouse(mouse(MouseEventKind::Up(MouseButton::Left), 10, 1), &tx);

    assert_eq!(app.focused, 0);
    assert_eq!(app.views.len(), 1);
    assert_eq!(app.views[0].session.id, "parent");
    assert_eq!(app.status, "parent agent focused");
}

#[test]
fn toasts_stack_and_expire_independently() {
    let mut app = App::new(None);
    app.push_toast("first".into(), ToastTone::Success, Duration::from_secs(10));
    app.push_toast("second".into(), ToastTone::Success, Duration::from_secs(10));
    app.push_toast("third".into(), ToastTone::Success, Duration::from_secs(10));

    // New messages are visible immediately; they do not wait behind a
    // minimum display time. Newest renders on the top row.
    assert_eq!(
        app.toasts
            .iter()
            .map(|toast| toast.text.as_str())
            .collect::<Vec<_>>(),
        vec!["first", "second", "third"]
    );
    let text = render_text(&mut app, 80, 20);
    assert!(
        text.lines()
            .nth(1)
            .is_some_and(|line| line.contains("third")),
        "{text}"
    );
    assert!(
        text.lines()
            .nth(2)
            .is_some_and(|line| line.contains("second")),
        "{text}"
    );
    assert!(
        text.lines()
            .nth(3)
            .is_some_and(|line| line.contains("first")),
        "{text}"
    );

    // Repeating a message refreshes it and moves it back to the top.
    app.push_toast("second".into(), ToastTone::Warning, Duration::from_secs(10));
    assert_eq!(
        app.toasts
            .iter()
            .map(|toast| toast.text.as_str())
            .collect::<Vec<_>>(),
        vec!["first", "third", "second"]
    );
    assert_eq!(
        app.toasts.last().map(|toast| toast.tone),
        Some(ToastTone::Warning)
    );

    // Expiry removes each row on its own schedule.
    let now = Instant::now();
    app.toasts[0].expires_at = now - Duration::from_millis(1);
    app.toasts[1].expires_at = now - Duration::from_millis(1);
    app.expire_toasts(now);
    assert_eq!(
        app.toasts
            .iter()
            .map(|toast| toast.text.as_str())
            .collect::<Vec<_>>(),
        vec!["second"]
    );

    app.toasts[0].expires_at = now - Duration::from_millis(1);
    let text = render_text(&mut app, 80, 20);
    assert!(!text.contains("second"), "{text}");
    assert!(app.toasts.is_empty());
}

#[test]
fn background_attention_rings_only_for_background_panes_when_enabled() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("s1", "one", "/tmp"),
        Vec::new(),
    ));
    app.views.push(SessionView::new(
        Session::new("s2", "two", "/tmp"),
        Vec::new(),
    ));
    app.focused = 0;

    let attention = |session: &str| {
        Event::Notification(eix_core::Notification::new(
            "session.attention",
            serde_json::json!({"session_id": session, "status": "awaiting_approval"}),
        ))
    };

    // Off by default.
    app.handle_event(attention("s2"), &tx);
    assert!(!app.take_ring());

    app.bell = true;
    // The ready session is in pane 2, so it is background work and rings
    // exactly once.
    app.handle_event(attention("s2"), &tx);
    assert!(app.take_ring());
    assert!(!app.take_ring());

    // The focused working pane does not ring.
    app.handle_event(attention("s1"), &tx);
    assert!(!app.take_ring());

    // A focused approval card or question rings too: the user is sitting on
    // the pane that just blocked, so the bell says "act here now".
    app.bell = true;
    app.handle_event(approval_notification("s1", "a-focused"), &tx);
    assert!(app.take_ring(), "a focused approval rings");
    app.focus = Focus::Input;
    app.handle_event(
        Event::Notification(eix_core::Notification::new(
            "input.required",
            serde_json::json!({
                "session_id": "s1",
                "input_id": "i1",
                "call_id": "c1",
                "questions": [{
                    "id": "q1",
                    "header": "Pick",
                    "question": "Which?",
                    "options": [{"label": "A"}, {"label": "B"}],
                }],
            }),
        )),
        &tx,
    );
    assert!(app.take_ring(), "a focused question rings");

    // `bell = false` keeps both silent.
    app.bell = false;
    app.handle_event(approval_notification("s1", "a-silent"), &tx);
    assert!(!app.take_ring());
    app.handle_event(
        Event::Notification(eix_core::Notification::new(
            "input.required",
            serde_json::json!({
                "session_id": "s1",
                "input_id": "i2",
                "call_id": "c2",
                "questions": [{
                    "id": "q2",
                    "header": "Pick",
                    "question": "Which?",
                    "options": [{"label": "A"}, {"label": "B"}],
                }],
            }),
        )),
        &tx,
    );
    assert!(
        !app.take_ring(),
        "bell=false keeps the focused question quiet"
    );
}

#[test]
fn approval_keys_answer_the_focused_pane() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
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
            diff: None,
            path: None,
            hunks: Vec::new(),
            selected: Vec::new(),
            cursor: 0,
            diagnostics: Vec::new(),
        },
    );

    app.handle_transcript_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE), &tx);
    match rx.try_recv().expect("approval command") {
        Command::Approval {
            session_id,
            approval_id,
            decision,
            hunks,
            reason,
        } => {
            assert_eq!(session_id, "s1");
            assert_eq!(approval_id, "a1");
            assert_eq!(decision, ApprovalDecision::Approve);
            assert!(hunks.is_none());
            assert!(reason.is_none());
        }
        _ => panic!("expected an approval command"),
    }
    // The card stays until the daemon confirms the decision.
    assert!(app.approvals.contains_key("s1"));
}

#[test]
fn forked_session_opens_a_new_pane() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    let mut fork = Session::new("fork-1", "one~2", "/tmp");
    fork.parent_id = Some("s1".into());
    fork.forked_from_seq = Some(12);
    app.handle_event(Event::Forked(fork), &tx);
    assert_eq!(
        app.pending_attach
            .as_ref()
            .map(|pending| pending.session_id.as_str()),
        Some("fork-1")
    );
    assert!(app.sessions.iter().any(|session| session.id == "fork-1"));
    match rx.try_recv().expect("attach command") {
        Command::Attach(id) => assert_eq!(id, "fork-1"),
        _ => panic!("expected an attach command"),
    }
    assert!(app.status.contains("workspace") || app.status.contains("files"));
}

#[test]
fn picker_layout_gives_long_previews_more_space() {
    for kind in [
        PickerKind::Files,
        PickerKind::Grep,
        PickerKind::Diff,
        PickerKind::Skills,
        PickerKind::Timeline,
        PickerKind::Plugin,
    ] {
        let mut app = app_with_panes(&["s1"]);
        let mut picker = Picker::new(kind);
        let text = "preview_0123456789012345678901234567890123456789";
        picker.set_items(vec![PickerItem::new("src/a.rs").with_preview(text)]);
        if kind == PickerKind::Files {
            picker.preview.key = Some("src/a.rs".into());
            picker.preview.text = Some(format!("   1 │ {text}"));
        }
        app.picker = Some(picker);
        let rendered = render_text(&mut app, 120, 24);
        assert!(rendered.contains(text), "{kind:?}: {rendered}");
        assert!(rendered.contains("src/a.rs"), "{kind:?}: {rendered}");
        let narrow = render_text(&mut app, 60, 24);
        assert!(narrow.contains("src/a.rs"), "{kind:?}: {narrow}");
        assert!(!narrow.contains("preview_"), "{kind:?}: {narrow}");
    }
}

#[test]
fn picker_layout_gives_long_lists_more_space_without_losing_preview() {
    for kind in [PickerKind::Files, PickerKind::Timeline, PickerKind::Plugin] {
        let mut app = app_with_panes(&["s1"]);
        let mut picker = Picker::new(kind);
        let path = "src/very_long_directory_name/nested/module_name.rs";
        picker.set_items(vec![PickerItem::new(path).with_preview("short preview")]);
        if kind == PickerKind::Files {
            picker.preview.key = Some(path.into());
            picker.preview.text = Some("short preview".into());
        }
        app.picker = Some(picker);
        let rendered = render_text(&mut app, 160, 24);
        assert!(rendered.contains(path), "{kind:?}: {rendered}");
        assert!(rendered.contains("short preview"), "{kind:?}: {rendered}");
    }
}

#[test]
fn theme_background_paints_panes_and_dialogs() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.theme_config.preset = Some("dark-dracula".into());
    app.theme = Theme::from_config(&app.theme_config);
    let session = Session::new("s1", "theme background", "/home/shiyi/git/eix");
    app.views.push(SessionView::new(session, Vec::new()));
    app.focused = 0;

    let backend = ratatui::backend::TestBackend::new(80, 24);
    let mut terminal = ratatui::Terminal::new(backend).unwrap();
    terminal.draw(|frame| app.draw(frame)).unwrap();
    let preset_bg = Color::Rgb(40, 42, 54);
    assert_eq!(terminal.backend().buffer()[(2, 2)].bg, preset_bg);
    // The status bar's empty middle must use the theme background too, not
    // whatever the terminal painted there previously.
    for x in 30..50 {
        assert_eq!(
            terminal.backend().buffer()[(x, 22)].bg,
            preset_bg,
            "status bar background at x={x}"
        );
    }

    // Previewing the first built-in preset must repaint the pane and the
    // picker dialog, not leave either on the terminal's default background.
    app.theme_config = eix_core::ThemeConfig::default();
    app.theme = Theme::default();
    app.open_picker(PickerKind::Themes, &tx);
    app.handle_picker_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), &tx);
    app.tick(&tx);
    let first = eix_core::THEME_PRESETS[0].name;
    assert_eq!(app.theme.preset, Some(first));
    terminal.draw(|frame| app.draw(frame)).unwrap();
    let preview_bg = app.theme.background.expect("preset background");
    assert_eq!(terminal.backend().buffer()[(2, 2)].bg, preview_bg);
    // The centered picker's border and body should use the previewed
    // palette, not the terminal's default background.
    assert_eq!(terminal.backend().buffer()[(8, 4)].bg, preview_bg);
    assert_eq!(terminal.backend().buffer()[(10, 7)].bg, preview_bg);
    assert_eq!(terminal.backend().buffer()[(40, 22)].bg, preview_bg);
}

#[test]
fn command_line_q_closes_the_pane_and_saves_the_draft() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1", "s2"]);
    app.focus_input();
    app.input.set_text("keep me");
    app.input.enter_normal();

    app.handle_key(KeyEvent::new(KeyCode::Char(':'), KeyModifiers::NONE), &tx);
    type_text(&mut app, &tx, "q");
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);

    assert_eq!(view_order(&app), vec!["s2"]);
    assert!(!app.should_clear_active_workspace());
    assert_eq!(app.input.mode(), Mode::Normal);
    let mut saved = None;
    while let Ok(command) = rx.try_recv() {
        if let Command::DraftSet { session_id, text } = command {
            if session_id == "s1" {
                saved = Some(text);
            }
        }
    }
    assert_eq!(saved.as_deref(), Some("keep me"));
}

#[test]
fn transcript_pane_requires_leader_for_pane_actions_except_q() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("s1", "one", "/tmp"),
        Vec::new(),
    ));
    app.focused = 0;
    app.focus = Focus::Transcript;

    // Bare letters are inert: no pane action, no accidental quit. `q` is
    // the one exception and is checked below.
    for ch in ['o', 'p', 'n', 'N', 'c', 'w', 'b', 'x', 'a'] {
        app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE), &tx);
        assert!(app.picker.is_none(), "bare {ch} opened a picker");
        assert!(app.process_view.is_none(), "bare {ch} opened processes");
        assert!(!app.should_quit, "bare {ch} quit the app");
    }
    assert!(!app.creating, "bare n created a session");
    assert!(rx.try_recv().is_err(), "bare keys sent a command");

    // `q` closes the focused pane, except when it is the last one.
    app.handle_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE), &tx);
    assert_eq!(app.views.len(), 1, "bare q closed the last pane");
    assert!(!app.should_quit, "bare q quit the app");
    assert_eq!(app.status, "cannot close the last pane");
    let _ = rx.try_recv();

    // `i` is the vim-style exception: it focuses the prompt in insert mode.
    app.handle_key(KeyEvent::new(KeyCode::Char('i'), KeyModifiers::NONE), &tx);
    assert!(matches!(app.focus, Focus::Input));
    assert_eq!(app.input.mode(), Mode::Insert);
    app.focus = Focus::Transcript;

    // leader+s opens the content picker instead of switching sessions.
    app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
    app.handle_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE), &tx);
    assert!(matches!(
        app.picker.as_ref().map(|picker| picker.kind),
        Some(PickerKind::Grep)
    ));
    app.picker = None;

    // leader+w opens the stats sidebar, without taking the keyboard.
    app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
    app.handle_key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::NONE), &tx);
    assert!(
        app.stats_sidebar_open(),
        "leader w opens the stats sidebar: {}",
        app.status
    );
    assert!(
        matches!(app.focus, Focus::Transcript),
        "the sidebar is passive"
    );

    // A second leader+w hides it again.
    app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
    app.handle_key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::NONE), &tx);
    assert!(
        !app.stats_sidebar_open(),
        "leader w toggles the stats sidebar: {}",
        app.status
    );

    // The leader retains the action.
    app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
    app.handle_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::NONE), &tx);
    assert!(matches!(
        app.picker.as_ref().map(|picker| picker.kind),
        Some(PickerKind::Sessions)
    ));

    app.picker = None;
    app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
    app.handle_key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::NONE), &tx);
    assert!(app.process_view.is_some());

    // Ctrl-P opens the command palette from the transcript.
    app.process_view = None;
    app.handle_key(
        KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL),
        &tx,
    );
    assert!(matches!(
        app.picker.as_ref().map(|picker| picker.kind),
        Some(PickerKind::Commands)
    ));

    // Focus still lives behind the leader.
    app.picker = None;
    app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
    app.handle_key(KeyEvent::new(KeyCode::Char('v'), KeyModifiers::NONE), &tx);
    assert_eq!(app.layout, PaneLayout::Horizontal);
    assert!(matches!(app.focus, Focus::Transcript));

    // Shift+Z quits from normal mode; leader+Q no longer does.
    app.focus = Focus::Transcript;
    app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
    app.handle_key(KeyEvent::new(KeyCode::Char('Q'), KeyModifiers::NONE), &tx);
    assert!(!app.should_quit);
    app.handle_key(KeyEvent::new(KeyCode::Char('Z'), KeyModifiers::SHIFT), &tx);
    assert!(app.should_quit);
}

#[test]
fn leader_n_creates_a_session_and_leader_q_does_not_close_a_pane() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("s1", "one", "/tmp"),
        Vec::new(),
    ));
    app.views.push(SessionView::new(
        Session::new("s2", "two", "/tmp"),
        Vec::new(),
    ));
    app.focused = 0;
    app.focus_input();
    app.handle_input_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);

    app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
    app.handle_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE), &tx);
    assert!(app.picker.is_none());
    match rx.try_recv().expect("create command") {
        Command::Create { worktree, cwd, .. } => {
            assert_eq!(worktree, Some(false));
            assert_eq!(cwd.as_deref().and_then(|path| path.to_str()), Some("/tmp"));
        }
        _ => panic!("expected a create command"),
    }

    app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
    app.handle_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE), &tx);
    assert_eq!(app.views.len(), 2, "leader+q no longer closes a pane");
}

#[test]
fn q_closes_the_focused_pane_and_never_quits_on_the_last() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("s1", "one", "/tmp"),
        Vec::new(),
    ));
    app.views.push(SessionView::new(
        Session::new("s2", "two", "/tmp"),
        Vec::new(),
    ));
    app.focused = 0;
    app.focus = Focus::Input;
    app.input.enter_normal();

    app.handle_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE), &tx);
    assert_eq!(app.views.len(), 1);
    assert_eq!(app.views[0].session.id, "s2");
    assert!(!app.should_quit);

    // The transcript accepts the same key, but the last pane stays open.
    app.focus = Focus::Transcript;
    app.handle_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE), &tx);
    assert_eq!(app.views.len(), 1);
    assert!(!app.should_quit);
    assert_eq!(app.status, "cannot close the last pane");
}

#[test]
fn shifted_angle_brackets_cycle_panes() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    for (id, name) in [("s1", "one"), ("s2", "two"), ("s3", "three")] {
        app.views
            .push(SessionView::new(Session::new(id, name, "/tmp"), Vec::new()));
    }
    app.focused = 0;
    app.focus = Focus::Transcript;

    for expected in [1, 2, 0] {
        app.handle_key(KeyEvent::new(KeyCode::Char('>'), KeyModifiers::SHIFT), &tx);
        assert_eq!(app.focused, expected);
    }
    app.handle_key(KeyEvent::new(KeyCode::Char('<'), KeyModifiers::SHIFT), &tx);
    assert_eq!(app.focused, 2);

    // The prompt's normal mode uses the same bindings; insert mode does not.
    app.focus_input();
    app.handle_input_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);
    app.handle_key(KeyEvent::new(KeyCode::Char('>'), KeyModifiers::SHIFT), &tx);
    assert_eq!(app.focused, 0);
    app.handle_key(KeyEvent::new(KeyCode::Char('<'), KeyModifiers::SHIFT), &tx);
    assert_eq!(app.focused, 2);
}

#[test]
fn double_ctrl_w_cycles_panes_and_wraps() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let ctrl_w = || KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL);

    for focus in [Focus::Transcript, Focus::Input] {
        let mut app = app_with_panes(&["s1", "s2", "s3"]);
        app.focused = 0;
        if focus == Focus::Input {
            app.focus_input();
            app.input.enter_normal();
        } else {
            app.focus = Focus::Transcript;
        }

        // A single Ctrl-W only arms the gesture.
        app.handle_key(ctrl_w(), &tx);
        assert_eq!(app.focused, 0);
        for expected in [1, 2, 0] {
            app.handle_key(ctrl_w(), &tx);
            assert_eq!(app.focused, expected);
            if expected != 0 {
                app.handle_key(ctrl_w(), &tx);
            }
        }
        assert!(app.focus == focus, "pane focus changed");
    }

    // A stale first press does not pair with a much later one.
    let mut app = app_with_panes(&["s1", "s2"]);
    app.focused = 0;
    app.focus = Focus::Transcript;
    app.ctrl_w_at = Some(Instant::now() - CTRL_W_WINDOW);
    app.handle_key(ctrl_w(), &tx);
    assert_eq!(app.focused, 0);
    app.handle_key(ctrl_w(), &tx);
    assert_eq!(app.focused, 1);

    // Another key between the two presses also breaks the gesture.
    app.focused = 0;
    app.ctrl_w_at = None;
    app.handle_key(ctrl_w(), &tx);
    app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE), &tx);
    app.handle_key(ctrl_w(), &tx);
    assert_eq!(app.focused, 0);
}

#[test]
fn session_picker_focuses_open_sessions_and_opens_the_rest_in_new_panes() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(session_pane("s1", "one"));
    app.views.push(session_pane("s2", "two"));
    app.focused = 1;
    app.sessions = vec![
        Session::new("s1", "one", "/tmp"),
        Session::new("s3", "three", "/tmp"),
    ];

    // Already open: focus its pane instead of attaching a duplicate pane.
    app.open_picker(PickerKind::Sessions, &tx);
    app.picker_enter(PickerKind::Sessions, &tx);
    assert!(app.picker.is_none());
    assert_eq!(app.focused, 0);
    assert_eq!(app.status, "session is already open");
    assert!(rx.try_recv().is_err(), "focusing must not attach again");

    // Not open yet: one picker entry opens it in a new pane.
    app.open_picker(PickerKind::Sessions, &tx);
    let picker = app.picker.as_mut().expect("session picker");
    picker.selected = 1;
    app.picker_enter(PickerKind::Sessions, &tx);
    assert!(matches!(rx.try_recv(), Ok(Command::Attach(id)) if id == "s3"));
}

#[test]
fn new_command_creates_a_session_in_a_fresh_pane_instead_of_opening_the_picker() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(session_pane("s1", "one"));
    app.focused = 0;
    app.focus = Focus::Input;

    app.input.set_text("/new");
    app.handle_input_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    assert!(app.picker.is_none(), "/new opens no picker");
    // Clearing the typed line saves an empty draft first.
    let created = std::iter::from_fn(|| rx.try_recv().ok())
        .find(|command| matches!(command, Command::Create { .. }))
        .expect("create command");
    match created {
        Command::Create { worktree, cwd, .. } => {
            assert_eq!(worktree, Some(false), "must not create a worktree");
            assert_eq!(cwd.as_deref().and_then(|path| path.to_str()), Some("/tmp"));
        }
        _ => panic!("expected a create command"),
    }
}

#[test]
fn pane_title_omits_read_only_badge() {
    let mut app = app_with_panes(&["plan-pane"]);
    app.focused = 0;
    app.views[0].session.mode = SessionMode::Plan;
    let rendered = render_text(&mut app, 80, 20);
    let title = rendered.lines().next().expect("pane title");
    assert!(title.contains("plan-pane"), "{title}");
    assert!(!title.contains(" ro"), "{title}");
}

#[test]
fn running_pane_icon_rotates_and_uses_status_color() {
    let mut app = App::new(None);
    let mut session = Session::new("s1", "one", "/tmp");
    session.status = SessionStatus::Running;
    app.views.push(SessionView::new(session, Vec::new()));
    app.focused = 0;
    app.connected = true;
    app.spinner = 0;

    let backend = ratatui::backend::TestBackend::new(80, 20);
    let mut terminal = ratatui::Terminal::new(backend).unwrap();
    terminal.draw(|frame| app.draw(frame)).unwrap();
    let buffer = terminal.backend().buffer();
    let icons: Vec<_> = buffer
        .content
        .iter()
        .filter(|cell| cell.symbol() == "⠋")
        .collect();
    assert!(!icons.is_empty(), "running icon missing");
    assert!(
        icons
            .iter()
            .all(|cell| cell.fg == composer_accent(app.theme)),
        "running icon should be blue"
    );

    app.spinner = 1;
    terminal.draw(|frame| app.draw(frame)).unwrap();
    let buffer = terminal.backend().buffer();
    assert!(
        buffer.content.iter().any(|cell| cell.symbol() == "⠙"),
        "running icon did not advance"
    );

    app.views[0].session.status = SessionStatus::Idle;
    app.spinner = 0;
    terminal.draw(|frame| app.draw(frame)).unwrap();
    let buffer = terminal.backend().buffer();
    let icons: Vec<_> = buffer
        .content
        .iter()
        .filter(|cell| cell.symbol() == "□")
        .collect();
    assert!(!icons.is_empty(), "idle icon missing");
    assert!(
        icons
            .iter()
            .all(|cell| cell.fg == composer_success(app.theme)),
        "a finished turn the user is looking at turns green"
    );
}

#[test]
fn only_a_running_pane_needs_the_fast_spinner_tick() {
    let mut app = app_with_panes(&["s1"]);
    assert!(!app.animating(), "an idle pane does not animate");
    app.views[0].session.status = SessionStatus::Running;
    assert!(app.animating(), "a running pane needs the fast tick");
    app.views[0].session.status = SessionStatus::Idle;
    assert!(!app.animating(), "the spinner stops when the turn ends");

    // An open microphone scrolls the dictation waveform, so it needs the same
    // fast tick even though no session is running.
    app.voice = Some(0.2);
    assert!(app.animating(), "dictation animates the waveform");
    app.voice = None;
    assert!(!app.animating());
}

#[test]
fn card_ctrl_navigation_works_with_prompt_focus_in_tabby() {
    let (mut app, tx, mut rx) = input_app();
    app.layout = PaneLayout::Tabby;
    app.focus = Focus::Input;
    app.input.enter_insert();

    app.handle_key(
        KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL),
        &tx,
    );
    assert_eq!(app.focused_input().expect("pending").cursors[0], 1);

    app.handle_key(
        KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL),
        &tx,
    );
    assert_eq!(app.focused_input().expect("pending").cursors[0], 0);

    app.handle_key(
        KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL),
        &tx,
    );
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    match rx.try_recv().expect("input command") {
        Command::Input { answers, .. } => {
            assert_eq!(
                answers.get("db").map(Vec::as_slice),
                Some(&["Postgres".to_string()][..])
            )
        }
        _ => panic!("expected an input command"),
    }
}

#[test]
fn slash_exit_quits_without_closing_session_panes() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(session_pane("s1", "one"));
    app.views.push(session_pane("s2", "two"));
    app.focused = 0;
    app.focus = Focus::Input;
    app.input.set_text("/exit");
    app.handle_input_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);

    assert!(app.should_quit, "exit quits the whole TUI");
    assert_eq!(app.views.len(), 2, "exit leaves session panes open");
    assert_eq!(app.views[0].session.id, "s1");
    assert!(app.input.is_empty(), "the command line is cleared");
    match rx.try_recv().expect("draft save") {
        Command::DraftSet { session_id, text } => {
            assert_eq!(session_id, "s1");
            assert!(text.is_empty(), "the command is not kept as a draft");
        }
        _ => panic!("expected a draft save"),
    }
}

#[test]
fn slash_q_quits_with_multiple_panes_open() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(session_pane("s1", "one"));
    app.views.push(session_pane("s2", "two"));
    app.focused = 1;
    app.focus = Focus::Input;
    app.input.set_text("/q");
    app.handle_input_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);

    assert!(app.should_quit, "quit quits the whole TUI");
    assert_eq!(app.views.len(), 2, "quit leaves session panes open");
}

#[test]
fn slash_close_saves_and_closes_the_focused_pane() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(session_pane("s1", "one"));
    app.views.push(session_pane("s2", "two"));
    app.focused = 0;
    app.focus = Focus::Input;
    app.created_sessions.insert("s1".into());
    app.input.set_text("/close");
    app.handle_input_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);

    assert!(!app.should_quit, "another pane is still open");
    assert_eq!(app.views.len(), 1);
    assert_eq!(app.views[0].session.id, "s2");
    assert!(app.input.is_empty(), "the command line is cleared");
    match rx.try_recv().expect("draft save") {
        Command::DraftSet { session_id, text } => {
            assert_eq!(session_id, "s1");
            assert!(text.is_empty(), "the command is not kept as a draft");
        }
        _ => panic!("expected a draft save"),
    }
    match rx.try_recv().expect("conditional delete") {
        Command::DeleteSessionIfEmpty { session_id } => assert_eq!(session_id, "s1"),
        _ => panic!("expected a conditional delete"),
    }
}

#[test]
fn closing_a_created_pane_queues_a_conditional_delete() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(session_pane("s1", "one"));
    app.views.push(session_pane("s2", "two"));
    app.focused = 0;
    app.created_sessions.insert("s1".into());

    app.run_action("close-pane", &tx);

    assert_eq!(app.views.len(), 1);
    assert_eq!(app.views[0].session.id, "s2");
    match rx.try_recv().expect("draft save") {
        Command::DraftSet { session_id, .. } => assert_eq!(session_id, "s1"),
        _ => panic!("expected a draft save"),
    }
    match rx.try_recv().expect("conditional delete") {
        Command::DeleteSessionIfEmpty { session_id } => assert_eq!(session_id, "s1"),
        _ => panic!("expected a conditional delete"),
    }
}

#[test]
fn slash_close_on_the_last_pane_quits_the_client() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(session_pane("s1", "one"));
    app.focused = 0;
    app.focus = Focus::Input;
    app.input.set_text("/close");
    app.handle_input_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);

    assert!(app.should_quit, "closing the last pane quits the TUI");
    assert!(app.should_clear_active_workspace());
    assert_eq!(app.views.len(), 1);
    assert!(app.status.contains("quitting"));
    match rx.try_recv().expect("draft save") {
        Command::DraftSet { session_id, .. } => assert_eq!(session_id, "s1"),
        _ => panic!("expected a draft save"),
    }
}

#[test]
fn plugin_panel_renders_nodes_and_commands_target_the_open_surface() {
    let mut app = App::new(None);
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let node: eix_core::UiNode = serde_json::from_value(serde_json::json!({
        "kind": "group",
        "children": [
            {"kind": "heading", "text": "Issues", "level": 2},
            {"kind": "actions", "actions": [
                {"id": "refresh", "label": "Refresh", "kind": "primary"}
            ]}
        ]
    }))
    .unwrap();
    let result = eix_core::PluginUiRenderResult {
        title: "Issues".into(),
        node: Some(node),
        body: String::new(),
    };
    app.handle_event(
        Event::PluginUiPanel {
            plugin: "acme".into(),
            id: "issues".into(),
            surface: "panel".into(),
            title: "Issues".into(),
            result,
        },
        &tx,
    );
    assert_eq!(app.plugin_panel.as_ref().unwrap().plugin, "acme");
    let text = app.text_view.as_ref().unwrap().lines.join("\n");
    assert!(text.contains("## Issues"));
    assert!(text.contains("/plugins act refresh"));

    app.handle_event(
        Event::PluginUiActionDone {
            plugin: "acme".into(),
            id: "issues".into(),
            action: "refresh".into(),
            result: eix_core::PluginUiActionResult {
                close: true,
                ..Default::default()
            },
        },
        &tx,
    );
    assert!(app.text_view.is_none());
    assert!(app.plugin_panel.is_none());

    app.handle_command_text("/plugins act refresh", &tx, false);
    assert!(app
        .error
        .as_deref()
        .is_some_and(|error| error.contains("no plugin panel open")));
}

#[test]
fn prompt_border_stays_below_the_draft_inside_the_box() {
    let mut app = App::new(None);
    let mut session = Session::new("s1", "one", "/tmp");
    session.model = Some("llmgate/deepseek/deepseek-v4.1-flash#high".into());
    app.views.push(SessionView::new(session, Vec::new()));
    app.focused = 0;
    app.focus = Focus::Input;
    app.connected = true;
    app.git_cwd = Some(std::path::PathBuf::from("/tmp"));
    app.git_branch = Some("main".into());
    app.models.push(ModelInfo {
        id: "llmgate/deepseek/deepseek-v4.1-flash".into(),
        api_model: Some("deepseek/deepseek-v4.1-flash".into()),
        name: "deepseek/deepseek-v4.1-flash".into(),
        provider: "llmgate".into(),
        default: false,
        variants: vec!["high".into()],
        input_cost: None,
        output_cost: None,
        context_tokens: None,
    });
    app.input.set_text("hello footer");

    let rendered = render_text(&mut app, 80, 20);
    let lines: Vec<&str> = rendered.lines().collect();
    let text_row = lines
        .iter()
        .position(|line| line.contains("hello footer"))
        .expect("draft");
    let bottom_row = lines
        .iter()
        .rposition(|line| line.contains('└'))
        .expect("prompt bottom");
    assert!(!lines[bottom_row - 1].contains("Build"), "{rendered}");
    assert!(!lines[bottom_row - 1].contains("deepseek"), "{rendered}");
    let status_row = status_bar_row(&rendered);
    assert!(
        status_row.contains(" I ") && status_row.contains("Full"),
        "{rendered}"
    );
    assert!(status_row.contains("deepseek-v4.1-flash"), "{rendered}");
    assert!(status_row.contains("llmgate"), "{rendered}");
    assert!(status_row.contains("· high"), "{rendered}");
    assert!(status_row.contains("· main"), "{rendered}");
    let top_row = lines
        .iter()
        .position(|line| line.contains('┌'))
        .expect("prompt top border");
    assert!(!lines[top_row].contains("main"), "{rendered}");
    assert!(
        !lines[top_row.saturating_sub(1)].contains('└'),
        "the transcript should not add a second border above the prompt:\n{rendered}"
    );
    assert!(text_row < bottom_row, "{rendered}");
}

#[test]
fn prompt_is_a_minimal_styled_panel_with_command_menu() {
    let mut app = App::new(None);
    // Under the runner's real home, so `compact_path` can shorten it to `~`.
    let workspace = dirs::home_dir().expect("home dir").join("git/eix");
    let mut session = Session::new("s1", "prompt polish", workspace);
    session.model = Some("openai/gpt-5".into());
    session.status = SessionStatus::Running;
    app.views.push(SessionView::new(session, Vec::new()));
    app.focused = 0;
    app.focus = Focus::Input;
    app.connected = true;

    let empty = render_text(&mut app, 80, 20);
    assert!(empty.contains("Full  · ⠋"), "{empty}");
    assert!(!empty.contains("eixd"), "no footer brand: {empty}");
    assert!(!empty.contains("/commands"), "no footer hints: {empty}");
    assert!(empty.contains("1 ⠋ prompt polish"), "{empty}");
    assert!(
        empty.contains('┌'),
        "the composer keeps its border: {empty}"
    );
    assert!(
        empty.contains('┐'),
        "the composer keeps its border: {empty}"
    );
    assert!(!empty.contains("❯"), "{empty}");
    assert!(empty.contains(" N "), "{empty}");
    assert!(!empty.contains("INSERT"), "{empty}");
    let lines: Vec<&str> = empty.lines().collect();
    let top_border = lines
        .iter()
        .position(|line| line.contains('┌'))
        .expect("prompt top border");
    let prompt_bottom = lines
        .iter()
        .rposition(|line| line.contains('└'))
        .expect("prompt bottom");
    let status_bar = status_bar_row(&empty);
    assert!(!lines[top_border].contains("~/git/eix"), "{empty}");
    assert!(!lines[prompt_bottom - 1].contains(" N "), "{empty}");
    assert!(!lines[prompt_bottom - 1].contains("Full"), "{empty}");
    assert!(status_bar.contains(" N · Full  ·"), "{empty}");
    assert!(status_bar.contains("~/git/eix"), "{empty}");
    assert!(!lines[prompt_bottom - 1].contains("gpt-5"), "{empty}");
    assert!(status_bar.contains("gpt-5"), "{empty}");
    assert!(status_bar.contains("openai"), "{empty}");
    assert!(status_bar.contains("medium"), "{empty}");
    assert!(!empty.contains("Message eix…"), "{empty}");
    assert!(!empty.contains("C-j newline"), "{empty}");
    assert!(!empty.contains("Esc normal"), "{empty}");

    app.input.set_text("/cl");
    let menu = render_text(&mut app, 80, 20);
    assert!(menu.contains("/ commands"), "{menu}");
    assert!(menu.contains("❯ /clear"), "{menu}");
    assert!(!menu.contains("Tab complete"), "{menu}");
}

#[test]
fn themed_pane_borders_fade_towards_the_page() {
    let theme = Theme::from_config(&eix_core::ThemeConfig {
        preset: Some("light-eix".into()),
        ..Default::default()
    });
    let background = theme.background.expect("light palette has a page");
    let pane = composer_pane_border(theme);
    let outer = composer_outer_border(theme);

    assert!(matches!(pane, Color::Rgb(..)));
    assert_ne!(pane, background, "the divider should still be a seam");
    assert_ne!(
        pane,
        composer_border(theme),
        "the divider should not be text"
    );
    assert!(
        color_distance(pane, background) < color_distance(composer_border(theme), background),
        "the divider should stay quieter than the muted text tone"
    );
    assert!(
        color_distance(pane, background) > 0,
        "the divider must stay visible against the page"
    );
    assert!(
        color_distance(outer, background) < color_distance(pane, background),
        "the terminal edge should fade further than an internal divider"
    );
    assert!(
        color_distance(outer, background) > 0,
        "the outer frame must stay visible against the page"
    );
}

/// 256-colour terminals receive indexed slots, but pane and prompt borders are
/// blended in RGB before quantising so they never collapse back to the page.
#[test]
fn themed_borders_stay_visible_at_256_colour_depth() {
    let theme = Theme::from_config(&eix_core::ThemeConfig {
        preset: Some("light-eix".into()),
        ..Default::default()
    });
    let background = theme.background.expect("light palette has a page");
    let distance = |color: Color| {
        let (red, green, blue) = crate::tui::theme::rgb(color).expect("resolvable colour");
        let (page_red, page_green, page_blue) =
            crate::tui::theme::rgb(background).expect("page colour");
        (i32::from(red) - i32::from(page_red)).abs()
            + (i32::from(green) - i32::from(page_green)).abs()
            + (i32::from(blue) - i32::from(page_blue)).abs()
    };
    let (pane, outer, focused, blurred) =
        crate::tui::theme::with_depth(crate::tui::theme::Depth::Ansi256, || {
            (
                composer_pane_border(theme),
                composer_outer_border(theme),
                composer_input_border(theme, true),
                composer_input_border(theme, false),
            )
        });
    for border in [pane, outer, focused, blurred] {
        assert!(
            matches!(border, Color::Indexed(_)),
            "256-colour border should be indexed: {border:?}"
        );
        assert!(
            distance(border) > 150,
            "256-colour border should stay visible against the page: {border:?}"
        );
    }
    assert_ne!(pane, outer);
    assert_ne!(outer, focused);
    assert_ne!(focused, background);
}

#[test]
fn prompt_border_keeps_only_a_trace_of_the_accent() {
    let theme = Theme::from_config(&eix_core::ThemeConfig {
        preset: Some("light-eix".into()),
        ..Default::default()
    });
    let background = theme.background.expect("light palette has a page");
    let focused = composer_input_border(theme, true);
    let blurred = composer_input_border(theme, false);

    assert!(matches!(focused, Color::Rgb(..)));
    assert_ne!(
        focused,
        composer_focus(theme),
        "the focused prompt should not paint the full accent"
    );
    assert!(
        color_distance(focused, background) < color_distance(composer_focus(theme), background),
        "the prompt frame should sit closer to the page than the raw accent"
    );
    assert!(
        color_distance(blurred, background)
            < color_distance(composer_pane_border(theme), background),
        "a blurred prompt fades further than an internal pane divider"
    );
}

#[test]
fn default_theme_defers_borders_and_accents_to_the_terminal() {
    let theme = Theme::default();
    assert_eq!(composer_accent(theme), Color::Reset);
    assert_eq!(composer_focus(theme), Color::Reset);
    assert_eq!(composer_border(theme), Color::DarkGray);
    assert_eq!(composer_inactive_border(theme), Color::DarkGray);
    assert_eq!(composer_pane_border(theme), Color::DarkGray);
    assert_eq!(composer_outer_border(theme), Color::DarkGray);
    // The focused prompt must keep a visible frame: `inherit` leaves the
    // accent on `Reset`, so the border falls back to the semantic accent.
    assert_eq!(
        composer_input_border(theme, true),
        crate::tui::theme::Slot::Accent.fallback()
    );
    assert_eq!(
        composer_input_border(theme, true),
        Color::Rgb(122, 162, 247)
    );
    assert_eq!(composer_input_border(theme, false), Color::DarkGray);

    // Presets still paint their own accent hue.
    let preset = Theme::from_config(&eix_core::ThemeConfig {
        preset: Some("dark-github".into()),
        ..Default::default()
    });
    assert!(matches!(composer_accent(preset), Color::Rgb(..)));
}

#[test]
fn stats_sidebar_follows_the_focused_pane() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = command_app_with_turns();
    app.views.push(SessionView::new(
        Session::new("s2", "other", "/tmp"),
        Vec::new(),
    ));
    assert!(app.handle_command_text("/stats", &tx, true));
    drain_commands(&mut rx);
    assert_eq!(app.stats_sidebar.as_ref().unwrap().session_id, "s1");

    app.focus_tab(1);
    // A pane switch has to re-poll at once rather than wait out the timer.
    app.stats_sidebar.as_mut().unwrap().requested = None;
    app.tick(&tx);

    let sidebar = app.stats_sidebar.as_ref().expect("sidebar stays open");
    assert_eq!(sidebar.session_id, "s2");
    assert!(
        sidebar.info.is_none(),
        "the other session's ledger is dropped"
    );
    assert!(
        drain_commands(&mut rx).iter().any(|command| matches!(
            command,
            Command::Stats { session_id } if session_id == "s2"
        )),
        "the switch asks for the new session's ledger"
    );
}

#[test]
fn focused_only_interrupts_for_the_pane_in_view() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = command_app_with_turns();
    app.views.push(SessionView::new(
        Session::new("s2", "other", "/tmp"),
        Vec::new(),
    ));
    app.views[0].session.interrupt = InterruptPolicy::Focused;
    app.views[1].session.interrupt = InterruptPolicy::Focused;
    app.focus = Focus::Input;
    app.views[1].follow = false;

    // The card belongs to the background pane: it must not steal the keyboard.
    app.handle_event(approval_notification("s2", "a2"), &tx);
    assert_eq!(app.focus, Focus::Input);
    assert!(!app.views[1].follow);
    assert!(app.approvals.contains_key("s2"));

    // The same policy still interrupts for the pane already in view.
    app.views[0].follow = false;
    app.handle_event(approval_notification("s1", "a1"), &tx);
    assert_eq!(app.focus, Focus::Transcript);
    assert!(app.views[0].follow);
}

#[test]
fn branch_forks_and_replaces_the_focused_pane() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = command_app_with_turns();
    assert!(app.handle_command_text("/branch feature", &tx, true));
    let sent = drain_commands(&mut rx);
    assert!(sent.iter().any(|command| matches!(
        command,
        Command::Fork {
            session_id,
            branch: true,
            name: Some(name),
            ..
        } if session_id == "s1" && name == "feature"
    )));

    let branch = Session::new("s2", "feature", "/tmp");
    app.handle_event(Event::Branched(branch), &tx);
    // The pane keeps its session until the attach response arrives.
    assert_eq!(view_order(&app), vec!["s1"]);
    assert_eq!(
        app.pending_attach.as_ref().map(|p| p.session_id.as_str()),
        Some("s2")
    );
    assert!(matches!(
        app.pending_attach.as_ref().map(|p| p.slot),
        Some(AttachSlot::Existing(0))
    ));
    assert!(app.sessions.iter().any(|session| session.id == "s2"));
    assert!(drain_commands(&mut rx)
        .iter()
        .any(|command| matches!(command, Command::Attach(id) if id == "s2")));
}

#[test]
fn message_action_picker_has_no_preview_pane() {
    assert!(!PickerKind::MessageActions.shows_preview());
    assert!(PickerKind::Files.shows_preview());
}

fn frame_buffer(app: &mut App, width: u16, height: u16) -> ratatui::buffer::Buffer {
    let backend = ratatui::backend::TestBackend::new(width, height);
    let mut terminal = ratatui::Terminal::new(backend).unwrap();
    terminal.draw(|frame| app.draw(frame)).unwrap();
    terminal.backend().buffer().clone()
}

/// The composer must read as a box under the default `inherit` palette: a
/// transparent surface, a visible accent frame and readable draft text. The
/// border falls back to the semantic accent instead of the terminal's own
/// foreground, so the box stays visible on a light page without an opaque fill.
#[test]
fn composer_box_is_visible_in_the_inherit_theme() {
    let mut app = App::new(None);
    app.views.push(session_pane("s1", "one"));
    app.focused = 0;
    app.focus = Focus::Input;
    app.connected = true;
    app.input.set_text("hello composer");

    let theme = app.theme;
    assert_eq!(composer_background(theme), Color::Reset);
    assert_eq!(
        composer_input_border(theme, true),
        Color::Rgb(122, 162, 247)
    );

    let buffer = frame_buffer(&mut app, 80, 24);
    // 24 rows: body 17, composer 5 (rows 17..=21), status 22, cmdline 23.
    assert_eq!(buffer[(0, 17)].symbol(), "┌");
    assert_eq!(buffer[(79, 17)].symbol(), "┐");
    assert_eq!(buffer[(0, 21)].symbol(), "└");
    assert_eq!(buffer[(79, 21)].symbol(), "┘");
    assert_eq!(buffer[(0, 17)].fg, Color::Rgb(122, 162, 247));
    assert_eq!(buffer[(1, 17)].bg, Color::Reset);
    assert_eq!(buffer[(1, 18)].bg, Color::Reset);
    for x in 0..80 {
        assert_eq!(buffer[(x, 22)].bg, Color::Reset, "status bar at x={x}");
        assert_eq!(buffer[(x, 23)].bg, Color::Reset, "cmdline at x={x}");
    }
    let row: String = (0..80).map(|x| buffer[(x, 18)].symbol()).collect();
    assert!(row.contains("hello composer"), "{row}");
}

/// Presets keep their own page/panel surface and blend the accent into the
/// frame; focused and blurred frames both stay distinct from the page.
#[test]
fn composer_box_is_visible_under_light_and_dark_presets() {
    for (preset, background, focused, blurred) in [
        (
            "light-eix",
            Color::Rgb(252, 253, 253),
            Color::Rgb(63, 125, 246),
            Color::Rgb(163, 163, 163),
        ),
        (
            "dark-github",
            Color::Rgb(13, 17, 23),
            Color::Rgb(180, 145, 220),
            Color::Rgb(95, 102, 111),
        ),
    ] {
        let mut app = App::new(None);
        app.theme = Theme::from_config(&eix_core::ThemeConfig {
            preset: Some(preset.into()),
            ..Default::default()
        });
        app.views.push(session_pane("s1", "one"));
        app.focused = 0;
        app.focus = Focus::Input;
        app.connected = true;
        assert_eq!(composer_background(app.theme), background, "{preset}");
        assert_eq!(composer_input_border(app.theme, true), focused, "{preset}");
        assert_eq!(composer_input_border(app.theme, false), blurred, "{preset}");
        assert_ne!(focused, blurred, "{preset}");

        let buffer = frame_buffer(&mut app, 80, 24);
        assert_eq!(buffer[(0, 17)].symbol(), "┌", "{preset}");
        assert_eq!(buffer[(79, 17)].symbol(), "┐", "{preset}");
        assert_eq!(buffer[(0, 21)].symbol(), "└", "{preset}");
        assert_eq!(buffer[(79, 21)].symbol(), "┘", "{preset}");
        assert_eq!(buffer[(0, 17)].fg, focused, "{preset}");
        assert_eq!(buffer[(1, 18)].bg, background, "{preset}");
    }
}

/// `NO_COLOR` drops every hue, so the frame and the draft still have to be
/// readable from the box-drawing glyphs alone.
#[test]
fn composer_keeps_its_frame_without_colour() {
    let mut app = App::new(None);
    app.views.push(session_pane("s1", "one"));
    app.focused = 0;
    app.focus = Focus::Input;
    app.connected = true;
    app.input.set_text("plain text");

    let buffer = crate::tui::theme::with_depth(crate::tui::theme::Depth::Plain, || {
        frame_buffer(&mut app, 80, 24)
    });
    assert_eq!(buffer[(0, 17)].symbol(), "┌");
    assert_eq!(buffer[(79, 17)].symbol(), "┐");
    assert_eq!(buffer[(0, 21)].symbol(), "└");
    assert_eq!(buffer[(79, 21)].symbol(), "┘");
    assert_eq!(buffer[(0, 17)].fg, Color::Reset);
    let row: String = (0..80).map(|x| buffer[(x, 18)].symbol()).collect();
    assert!(row.contains("plain text"), "{row}");
}

/// A 20×10 terminal keeps the whole prompt box on screen: body 3 rows, the
/// five-row composer (rows 3..=7), status row 8 and cmdline row 9.
#[test]
fn composer_fits_a_tiny_terminal() {
    let mut app = App::new(None);
    app.views.push(session_pane("s1", "one"));
    app.focused = 0;
    app.focus = Focus::Input;
    app.connected = true;
    app.input.set_text("hi");

    let buffer = frame_buffer(&mut app, 20, 10);
    assert_eq!(buffer[(0, 3)].symbol(), "┌");
    assert_eq!(buffer[(19, 3)].symbol(), "┐");
    assert_eq!(buffer[(0, 7)].symbol(), "└");
    assert_eq!(buffer[(19, 7)].symbol(), "┘");
    assert_eq!(buffer[(1, 4)].bg, Color::Reset);
    let row: String = (0..20).map(|x| buffer[(x, 4)].symbol()).collect();
    assert!(row.contains("hi"), "{row}");
}

/// Two panes under the default `inherit` palette and the default `Buttom`
/// layout: the separator between them is the focused lower pane's top frame,
/// drawn in the semantic accent fallback rather than `Reset`; the terminal
/// edge stays a visible muted frame.
#[test]
fn pane_separator_is_visible_in_the_inherit_theme() {
    let mut app = app_with_panes(&["a", "b"]);
    assert_eq!(app.layout, PaneLayout::Buttom);
    assert_eq!(composer_frame(app.theme), Color::Rgb(122, 162, 247));
    let buffer = frame_buffer(&mut app, 80, 20);
    let lower = app.pane_areas[0];
    let upper = app.pane_areas[1];
    assert!(lower.y > upper.y, "Buttom stacks the focused master below");

    // Horizontal separator: the lower pane's rounded top border.
    let sep_row = lower.y;
    assert_eq!(buffer[(lower.x, sep_row)].symbol(), "┌");
    let sep_col = (lower.x..lower.x + lower.width)
        .find(|x| buffer[(*x, sep_row)].symbol() == "─")
        .expect("horizontal separator glyph");
    assert_eq!(buffer[(sep_col, sep_row)].fg, Color::Rgb(122, 162, 247));
    assert_ne!(buffer[(sep_col, sep_row)].fg, Color::Reset);
    // The unfocused pane keeps its muted frame.
    assert_eq!(
        buffer[(upper.x, upper.y + 1)].fg,
        composer_pane_border(app.theme)
    );
    assert_eq!(buffer[(upper.x, upper.y + 1)].fg, Color::DarkGray);
    assert_eq!(buffer[(upper.x, upper.y + 1)].symbol(), "│");
    // Terminal-edge frame is visible (never Reset).
    assert_eq!(buffer[(0, upper.y)].symbol(), "┌");
    assert_eq!(buffer[(0, upper.y)].fg, composer_outer_border(app.theme));
    assert_ne!(buffer[(0, upper.y)].fg, Color::Reset);
}

/// A single full-height pane has no bottom frame, and its focused top and
/// right edges keep the accent colour even though they sit on the terminal
/// boundary. The outer left edge stays muted by `soften_outer_border`; the
/// title and frame remain visible (never `Reset`).
#[test]
fn single_pane_frame_is_visible_in_the_inherit_theme() {
    let mut app = app_with_panes(&["a"]);
    let buffer = frame_buffer(&mut app, 80, 20);
    let pane = app.pane_areas[0];
    assert_eq!(buffer[(pane.x, pane.y)].symbol(), "┌");
    assert_eq!(buffer[(pane.x, pane.y)].fg, composer_frame(app.theme));
    assert_ne!(buffer[(pane.x, pane.y)].fg, Color::Reset);
    let pane_top = pane.x + pane.width - 3;
    assert_eq!(buffer[(pane_top, pane.y)].symbol(), "─");
    assert_eq!(buffer[(pane_top, pane.y)].fg, composer_frame(app.theme));
    assert_eq!(buffer[(pane.x + pane.width - 1, pane.y)].symbol(), "┐");
    assert_eq!(
        buffer[(pane.x + pane.width - 1, pane.y)].fg,
        composer_frame(app.theme)
    );
    assert_eq!(buffer[(pane.x, pane.y + 1)].symbol(), "│");
    assert_eq!(
        buffer[(pane.x, pane.y + 1)].fg,
        composer_outer_border(app.theme)
    );
    assert_eq!(
        buffer[(pane.x + pane.width - 1, pane.y + 1)].fg,
        composer_frame(app.theme)
    );
    let title = (pane.x..pane.x + pane.width)
        .map(|x| &buffer[(x, pane.y)])
        .find(|cell| cell.symbol() == "a")
        .expect("pane title");
    assert_eq!(title.fg, composer_frame(app.theme));
    assert_eq!(title.fg, Color::Rgb(122, 162, 247));
}

/// Presets keep their own accent hue on the focused pane frame and title.
#[test]
fn pane_separator_follows_the_preset_accent() {
    for (preset, accent) in [
        ("light-eix", Color::Rgb(30, 102, 245)),
        ("dark-github", Color::Rgb(210, 168, 255)),
    ] {
        let mut app = app_with_panes(&["a", "b"]);
        app.theme = Theme::from_config(&eix_core::ThemeConfig {
            preset: Some(preset.into()),
            ..Default::default()
        });
        app.layout = PaneLayout::Fibonacci;
        assert_eq!(composer_frame(app.theme), accent, "{preset}");
        assert_ne!(accent, Color::Reset, "{preset}");
        let buffer = frame_buffer(&mut app, 80, 20);
        let left = app.pane_areas[0];
        let right = app.pane_areas[1];
        let shared = &buffer[(left.x + left.width - 1, left.y + 2)];
        assert_eq!(shared.symbol(), "│", "{preset}");
        assert_eq!(shared.fg, accent, "{preset}");
        // The right pane's only frame sits on the terminal edge, so it is the
        // muted outer frame (still visible, and not the focused accent).
        assert_eq!(
            buffer[(right.x + right.width - 1, right.y + 2)].fg,
            composer_outer_border(app.theme),
            "{preset}"
        );
        assert_ne!(buffer[(right.x + right.width - 1, right.y + 2)].fg, accent);
        assert_ne!(
            buffer[(right.x + right.width - 1, right.y + 2)].fg,
            Color::Reset
        );
    }
}

/// `NO_COLOR` keeps the box glyphs (`│`/`─`/`┌`) as the only frame signal.
#[test]
fn pane_separator_keeps_its_glyphs_without_colour() {
    let mut app = app_with_panes(&["a", "b"]);
    app.layout = PaneLayout::Fibonacci;
    let buffer = crate::tui::theme::with_depth(crate::tui::theme::Depth::Plain, || {
        frame_buffer(&mut app, 80, 20)
    });
    let left = app.pane_areas[0];
    let shared = &buffer[(left.x + left.width - 1, left.y + 2)];
    assert_eq!(shared.symbol(), "│");
    assert_eq!(shared.fg, Color::Reset);
    let row: String = (0..80).map(|x| buffer[(x, left.y + 2)].symbol()).collect();
    assert!(row.contains('│') && row.contains('│'), "{row}");
}

/// A 20×10 terminal still renders two panes without panicking, with the frame
/// glyphs inside the screen.
#[test]
fn tiny_terminal_keeps_pane_frames_on_screen() {
    let mut app = app_with_panes(&["a", "b"]);
    let buffer = frame_buffer(&mut app, 20, 10);
    let lower = app.pane_areas[0];
    let upper = app.pane_areas[1];
    assert_eq!(buffer[(0, 0)].symbol(), "┌");
    assert_eq!(lower.y + lower.height, 3, "body is three rows tall");
    assert_eq!(buffer[(lower.x, lower.y)].symbol(), "┌");
    assert_eq!(upper.y, 0);
    assert!(lower.y < 10, "the frame stays on screen");
}
