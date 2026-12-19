//! Palette presets, slots and their contrast.

#![allow(clippy::needless_raw_string_hashes)]

use super::*;
use crate::tui::glyphs;
use crate::tui::theme::Slot;

#[test]
fn command_palette_ids_are_unique() {
    let items = command_items(&builtin_commands());
    assert!(items.len() >= 10);
    let mut ids: Vec<&str> = items.iter().map(|item| item.value.as_str()).collect();
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(ids.len(), items.len());
    assert!(items.iter().all(|item| !item.label.is_empty()));
    assert!(items.iter().any(|item| item.value == "q"));
}

#[test]
fn command_palette_enter_runs_the_command() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.open_picker(PickerKind::Commands, &tx);
    let help = app
        .picker
        .as_ref()
        .unwrap()
        .items
        .iter()
        .position(|item| item.value == "help")
        .expect("help command");
    app.picker.as_mut().unwrap().selected = help;
    app.handle_picker_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    assert!(app.help);
    assert!(app.picker.is_none());
    assert!(app.help_query.is_empty());
    assert_eq!(app.help_selected, 0);
}

#[test]
fn colorscheme_command_opens_picker_and_escape_restores() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.theme_config.preset = Some("dark-github".into());
    app.theme = Theme::from_config(&app.theme_config);
    let saved = app.theme;

    assert!(app.handle_prompt_command("/colorscheme", &tx));
    assert!(matches!(
        app.picker.as_ref().map(|picker| picker.kind),
        Some(PickerKind::Themes)
    ));
    assert!(app.theme_picker_backup.is_some());

    app.handle_picker_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), &tx);
    app.tick(&tx);
    assert_ne!(app.theme.preset, Some("dark-github"));
    app.handle_picker_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);
    assert!(app.picker.is_none());
    assert_eq!(app.theme, saved);
    assert_eq!(app.theme_config.preset.as_deref(), Some("dark-github"));
    assert!(app.theme_picker_backup.is_none());

    // Colorscheme arguments no longer switch directly; the picker is the only path.
    assert!(app.handle_prompt_command("/colorscheme dark-github", &tx));
    assert!(app.picker.is_none());
    assert!(app
        .error
        .as_deref()
        .is_some_and(|error| error.contains("usage: /colorscheme")));
}

#[test]
fn applied_theme_is_what_gets_persisted_for_the_next_launch() {
    let mut app = App::new(None);
    app.theme_config.preset = Some("dark-github".into());
    app.theme = Theme::from_config(&app.theme_config);
    assert_eq!(app.theme_pref(), "dark-github");

    // The picker path updates both the live theme and the persisted preset.
    app.apply_theme_picker("light-github");
    assert_eq!(app.theme.preset, Some("light-github"));
    assert_eq!(app.theme_pref(), "light-github");

    // Clearing the preset must be remembered too, not fall back to config.
    app.apply_theme_picker(THEME_INHERIT_VALUE);
    assert_eq!(app.theme.preset, None);
    assert_eq!(app.theme_pref(), THEME_INHERIT_VALUE);
    // The persisted value is the `[theme] preset` spelling, not an internal
    // sentinel, so it can be written back into a config unchanged.
    assert_eq!(app.theme_pref(), "inherit");
    assert_eq!(app.status, "colorscheme → inherit");
}

#[test]
fn theme_alias_is_not_available() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    assert!(app.handle_prompt_command("/theme", &tx));
    assert!(app.picker.is_none());
    assert!(app
        .error
        .as_deref()
        .is_some_and(|error| error.contains("unknown command /theme")));
}

#[test]
fn a_custom_ruled_paper_palette_stripes_the_page_but_not_the_prompt() {
    let mut app = App::new(None);
    app.theme_config.preset = Some("journal".into());
    app.theme_config.custom.insert(
        "journal".into(),
        eix_core::CustomTheme {
            background: Some("#f8f8f8".into()),
            normal: Some("#4a545e".into()),
            stripe: Some("#ededed".into()),
            ..Default::default()
        },
    );
    app.theme = Theme::from_config(&app.theme_config);
    let session = Session::new("s1", "stripes", "/home/shiyi/git/eix");
    app.views.push(SessionView::new(session, Vec::new()));
    app.focused = 0;

    let page = app.theme.background.expect("journal has a page");
    let stripe = app.theme.stripe.expect("journal has stripes");
    let backend = ratatui::backend::TestBackend::new(80, 24);
    let mut terminal = ratatui::Terminal::new(backend).unwrap();
    terminal.draw(|frame| app.draw(frame)).unwrap();

    // Odd rows inside the pane carry the tint, even rows keep the page.
    assert_eq!(terminal.backend().buffer()[(5, 1)].bg, stripe);
    assert_eq!(terminal.backend().buffer()[(5, 2)].bg, page);
    assert_eq!(terminal.backend().buffer()[(5, 3)].bg, stripe);
    // The border row is part of the page, so it stripes with it.
    assert_eq!(terminal.backend().buffer()[(5, 0)].bg, page);

    // The status bar and command line sit below the body: an odd row there must
    // stay flat, otherwise the tint would leak past the panes.
    let status = terminal.backend().buffer()[(30, 22)].bg;
    let cmdline = terminal.backend().buffer()[(30, 23)].bg;
    assert_ne!(status, stripe, "status bar must not stripe");
    assert_ne!(cmdline, stripe, "command line must not stripe");
}

#[test]
fn theme_picker_enter_commits_the_preview() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.open_picker(PickerKind::Themes, &tx);
    app.handle_picker_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), &tx);
    app.tick(&tx);
    let first = eix_core::THEME_PRESETS[0].name;
    assert_eq!(app.theme.preset, Some(first));

    app.handle_picker_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    assert!(app.picker.is_none());
    assert!(app.theme_picker_backup.is_none());
    assert_eq!(app.theme_config.preset.as_deref(), Some(first));
    assert_eq!(app.theme.preset, Some(first));
    assert!(app.status.contains(&format!("colorscheme → {first}")));
}

#[test]
fn theme_preview_waits_for_the_tick_so_a_held_key_reflows_once() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.open_picker(PickerKind::Themes, &tx);
    let original = app.theme;

    // Rapid navigation must not repaint the transcript per row.
    for _ in 0..5 {
        app.handle_picker_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), &tx);
    }
    assert_eq!(app.theme, original);
    assert!(app.theme_preview.is_some());

    app.tick(&tx);
    let landed = app.picker.as_ref().expect("picker open").selected;
    let expected = theme_picker_items(&app.theme_config.custom)[landed]
        .value
        .clone();
    assert_eq!(
        app.theme.preset,
        (expected != THEME_INHERIT_VALUE).then_some(expected.as_str())
    );
    assert!(app.theme_preview.is_none());
}

#[test]
fn theme_preview_matches_the_highlight_on_the_same_frame() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    let session = Session::new("s1", "theme preview", "/tmp");
    app.views.push(SessionView::new(session, Vec::new()));
    app.focused = 0;
    app.open_picker(PickerKind::Themes, &tx);

    // Move two rows without ticking: the next draw must already paint the
    // second row's theme, not leave the palette one selection behind.
    app.handle_picker_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), &tx);
    app.handle_picker_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), &tx);
    let selected = app.picker.as_ref().expect("picker open").selected;
    let expected = theme_picker_items(&app.theme_config.custom)[selected]
        .value
        .clone();

    let backend = ratatui::backend::TestBackend::new(80, 24);
    let mut terminal = ratatui::Terminal::new(backend).unwrap();
    terminal.draw(|frame| app.draw(frame)).unwrap();

    let expected_preset = (expected != THEME_INHERIT_VALUE).then_some(expected.as_str());
    assert_eq!(
        app.theme.preset, expected_preset,
        "the drawn frame must use the highlighted palette"
    );
    if let Some(background) = app.theme.background {
        assert_eq!(
            terminal.backend().buffer()[(0, 0)].bg,
            background,
            "the rendered page must use the previewed theme"
        );
    }
}

#[test]
fn cancelled_theme_preview_leaves_no_staged_palette() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.theme_config.preset = Some("dark-dracula".into());
    app.theme = Theme::from_config(&app.theme_config);
    app.open_picker(PickerKind::Themes, &tx);
    app.handle_picker_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), &tx);

    app.handle_picker_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);
    assert!(app.theme_preview.is_none());
    assert_eq!(app.theme.preset, Some("dark-dracula"));

    // A later tick must not resurrect the abandoned preview.
    app.tick(&tx);
    assert_eq!(app.theme.preset, Some("dark-dracula"));
}

#[test]
fn theme_picker_lists_inherit_then_sorted_presets() {
    let items = theme_picker_items(&Default::default());
    let values: Vec<&str> = items.iter().map(|item| item.value.as_str()).collect();
    let mut presets: Vec<&str> = THEME_PRESETS.iter().map(|preset| preset.name).collect();
    // Light palettes first, then dark, each group alphabetical by scheme.
    presets.sort_by_key(|name| {
        let (brightness, scheme) = name.split_once('-').expect("brightness prefix");
        (brightness == "dark", scheme)
    });
    let expected: Vec<&str> = std::iter::once(THEME_INHERIT_VALUE)
        .chain(presets)
        .collect();
    assert_eq!(values, expected);
    assert_eq!(values[0], THEME_INHERIT_VALUE);
}

#[test]
fn theme_picker_appends_custom_palettes_after_presets() {
    let custom = std::collections::BTreeMap::from([
        (
            "zebra".to_string(),
            eix_core::CustomTheme {
                normal: Some("#dddddd".into()),
                ..Default::default()
            },
        ),
        (
            "paper".to_string(),
            eix_core::CustomTheme {
                background: Some("#fbfaf6".into()),
                ..Default::default()
            },
        ),
    ]);
    let items = theme_picker_items(&custom);
    let values: Vec<&str> = items.iter().map(|item| item.value.as_str()).collect();

    // Built-ins keep their grouped order; user palettes follow, sorted by name.
    let builtin_end = 1 + THEME_PRESETS.len();
    let mut presets: Vec<&str> = THEME_PRESETS.iter().map(|preset| preset.name).collect();
    presets.sort_by_key(|name| {
        let (brightness, scheme) = name.split_once('-').expect("brightness prefix");
        (brightness == "dark", scheme)
    });
    assert_eq!(&values[builtin_end..], ["paper", "zebra"]);
    assert_eq!(&values[1..builtin_end], presets);

    // The preview shows the palette's own slots so two custom themes are
    // distinguishable before applying them.
    let paper = items.iter().find(|item| item.value == "paper").unwrap();
    let preview = paper
        .preview
        .as_deref()
        .expect("custom theme has a preview");
    assert!(preview.contains("#fbfaf6"), "{preview}");
    assert_eq!(paper.detail.as_deref(), Some("[theme.custom]"));
}

#[test]
fn command_palette_keeps_the_prompt_draft() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.focus_input();
    app.input.set_text("keep this draft");
    app.open_picker(PickerKind::Commands, &tx);
    let help = app
        .picker
        .as_ref()
        .unwrap()
        .items
        .iter()
        .position(|item| item.value == "help")
        .expect("help command");
    app.picker.as_mut().unwrap().selected = help;

    app.handle_picker_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    assert!(app.help);
    assert_eq!(app.input.text(), "keep this draft");
}

#[test]
fn command_palette_aligns_descriptions() {
    let commands = vec![
        builtin("a", "", "first description"),
        builtin("long-command", "[arg]", "second description"),
    ];
    let mut app = App::new(None);
    app.picker = Some(Picker {
        kind: PickerKind::Commands,
        query: String::new(),
        selected: 0,
        provider: None,
        scope: None,
        items: command_items(&commands),
        items_rev: 0,
        filter: PickerFilterCache::default(),
        scroll: 0,
        loading: false,
        preview: PickerPreview::default(),
        preview_request: None,
        marks: Vec::new(),
    });

    let rendered = render_text(&mut app, 60, 20);
    let column = |needle: &str| {
        rendered
            .lines()
            .find_map(|line| line.find(needle).map(|index| glyphs::width(&line[..index])))
            .expect("command description")
    };
    assert_eq!(
        column("first description"),
        column("second description"),
        "{rendered}"
    );
}

#[test]
fn command_palette_includes_user_commands() {
    let mut commands = builtin_commands();
    commands.push(CommandSpec {
        name: "deploy".into(),
        args: "[env]".into(),
        description: "custom deployment command".into(),
        template: Some("deploy {{args}}".into()),
        agent: None,
        model: None,
        action: false,
    });
    let items = command_items(&commands);
    assert!(items.iter().any(|item| {
        item.value == "deploy"
            && item.label == "/deploy [env]"
            && item.detail.as_deref() == Some("custom deployment command")
    }));
}

#[test]
fn command_palette_filters_across_label_value_and_detail() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.open_picker(PickerKind::Commands, &tx);
    for c in "compact history".chars() {
        app.handle_picker_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE), &tx);
    }
    let filtered = app.picker_filtered();
    assert_eq!(filtered.len(), 1);
    assert_eq!(
        app.picker.as_ref().unwrap().items[filtered[0]].value,
        "compact"
    );
}

#[test]
fn ctrl_p_in_prompt_normal_mode_opens_the_palette() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.focus_input();

    // Insert mode still types a literal colon.
    app.handle_input_key(KeyEvent::new(KeyCode::Char(':'), KeyModifiers::NONE), &tx);
    assert!(app.picker.is_none());
    assert!(app.cmdline.is_none());
    assert_eq!(app.input.text(), ":");

    // In normal mode Ctrl-P opens the interactive command palette instead
    // of editing the draft, matching the transcript binding.
    app.input.clear();
    app.input.enter_normal();
    app.handle_key(
        KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL),
        &tx,
    );
    assert!(matches!(
        app.picker.as_ref().map(|picker| picker.kind),
        Some(PickerKind::Commands)
    ));

    // A bare colon in normal mode opens the Vim command line, not the
    // palette, and leaves the draft untouched.
    app.picker = None;
    app.handle_key(KeyEvent::new(KeyCode::Char(':'), KeyModifiers::NONE), &tx);
    assert!(app.picker.is_none());
    assert!(app.cmdline.is_some());
    assert!(app.input.is_empty());
}

#[test]
fn command_line_colorscheme_opens_the_picker() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    app.focus_input();
    app.input.set_text("draft");
    app.input.enter_normal();

    app.handle_key(KeyEvent::new(KeyCode::Char(':'), KeyModifiers::NONE), &tx);
    type_text(&mut app, &tx, "colorscheme");
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);

    assert!(app.cmdline.is_none());
    assert!(matches!(
        app.picker.as_ref().map(|picker| picker.kind),
        Some(PickerKind::Themes)
    ));
    assert!(app.theme_picker_backup.is_some());
    assert_eq!(app.input.text(), "draft");
}

#[test]
fn leader_c_opens_the_colorscheme_picker() {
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
    app.focus = Focus::Transcript;

    app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
    app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE), &tx);

    assert_eq!(app.views.len(), 2, "leader+c no longer closes the pane");
    assert_eq!(
        app.picker.as_ref().map(|picker| picker.kind),
        Some(PickerKind::Themes)
    );
}

#[test]
fn session_mode_colors_stay_distinct_and_readable_in_every_theme() {
    let mut themes = vec![Theme::default()];
    themes.extend(THEME_PRESETS.iter().map(|preset| {
        Theme::from_config(&eix_core::ThemeConfig {
            preset: Some(preset.name.to_string()),
            ..Default::default()
        })
    }));

    for theme in themes {
        let colors: Vec<Color> = [
            SessionMode::Chat,
            SessionMode::Plan,
            SessionMode::Build,
            SessionMode::Auto,
            SessionMode::Full,
        ]
        .into_iter()
        .map(|mode| session_mode_color(mode, theme))
        .collect();
        for (index, color) in colors.iter().enumerate() {
            for other in &colors[index + 1..] {
                assert_ne!(
                    color, other,
                    "mode colors collide for preset {:?}: {colors:?}",
                    theme.preset
                );
            }
        }
        if let Some(Color::Rgb(red, green, blue)) = theme.background {
            let background = relative_luminance(red, green, blue);
            for color in &colors {
                let Color::Rgb(red, green, blue) = *color else {
                    continue;
                };
                assert!(
                    contrast_ratio(relative_luminance(red, green, blue), background)
                        >= MIN_ACCENT_CONTRAST,
                    "mode color {color:?} is too faint on preset {:?}",
                    theme.preset
                );
            }
        }
    }
}

#[test]
fn selection_highlight_keeps_text_readable_in_every_theme() {
    let mut themes = vec![Theme::default()];
    themes.extend(THEME_PRESETS.iter().map(|preset| {
        Theme::from_config(&eix_core::ThemeConfig {
            preset: Some(preset.name.to_string()),
            ..Default::default()
        })
    }));

    for theme in themes {
        let background = composer_selection(theme);
        let text = badge_text_color(background);
        let (Color::Rgb(br, bg, bb), Color::Rgb(tr, tg, tb)) = (background, text) else {
            continue;
        };
        let ratio = contrast_ratio(
            relative_luminance(br, bg, bb),
            relative_luminance(tr, tg, tb),
        );
        assert!(
            ratio >= MIN_ACCENT_CONTRAST,
            "selection text is too faint for preset {:?}: {ratio}",
            theme.preset
        );
    }
}

#[test]
fn leader_actions_dispatch_like_palette_commands() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);

    app.run_action("help", &tx);
    assert!(app.help);

    app.help = false;
    app.run_action("sessions", &tx);
    assert!(matches!(
        app.picker.as_ref().map(|picker| picker.kind),
        Some(PickerKind::Sessions)
    ));

    app.picker = None;
    app.run_action("not-an-action", &tx);
    assert!(app.picker.is_none());
}

#[test]
fn command_palette_mirrors_the_slash_command_menu() {
    let commands = builtin_commands();
    let items: Vec<PickerItem> = command_items(&commands)
        .into_iter()
        .filter(|item| !is_command_header(item))
        .collect();
    assert_eq!(items.len(), commands.len());
    for spec in &commands {
        let item = items
            .iter()
            .find(|item| item.value == spec.name)
            .unwrap_or_else(|| panic!("/{} is missing from the palette", spec.name));
        assert_eq!(item.label, command_label(spec, "/"));
        assert_eq!(item.detail.as_deref(), Some(spec.description.as_str()));
    }
}

#[test]
fn ctrl_p_in_prompt_insert_mode_opens_the_palette() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.focus_input();
    app.input.set_text("keep this draft");

    // Ctrl-P works while typing, not only from normal mode, and opening the
    // palette must leave the draft untouched.
    app.handle_key(
        KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL),
        &tx,
    );
    assert!(matches!(
        app.picker.as_ref().map(|picker| picker.kind),
        Some(PickerKind::Commands)
    ));
    assert_eq!(app.input.text(), "keep this draft");
}

#[test]
fn command_palette_navigation_skips_category_headers() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    app.focus = Focus::Transcript;

    app.handle_key(
        KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL),
        &tx,
    );
    assert_eq!(
        app.picker.as_ref().map(|picker| picker.kind),
        Some(PickerKind::Commands)
    );
    assert_eq!(app.selected_picker_value().as_deref(), Some("help"));

    // Walking the whole list never lands on a category header.
    for _ in 0..builtin_commands().len() {
        app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), &tx);
        assert!(
            app.selected_picker_value().is_some(),
            "selection landed on a category header"
        );
    }

    // Filtering hides headers instead of fuzzy-matching their titles.
    for ch in "fzf".chars() {
        app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE), &tx);
    }
    let filtered = app.picker_filtered();
    assert!(!filtered.is_empty());
    assert!(filtered
        .iter()
        .all(|&index| !is_command_header(&app.picker.as_ref().unwrap().items[index])));
}

#[test]
fn command_palette_groups_common_first() {
    let items = command_items(&builtin_commands());
    let headers: Vec<&str> = items
        .iter()
        .filter(|item| is_command_header(item))
        .map(|item| item.label.as_str())
        .collect();
    assert_eq!(
        headers,
        vec![
            "common",
            "files & search",
            "conversation",
            "sessions",
            "tools",
            "review",
            "settings",
        ]
    );
    // The first row is a header, and every header has commands after it.
    assert!(is_command_header(&items[0]));
    assert!(!is_command_header(&items[1]));
    // Common commands lead the list.
    assert_eq!(items[1].value, "help");
}

#[test]
fn default_theme_keeps_the_prompt_transparent() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(session_pane("s1", "one"));
    app.focused = 0;
    app.focus = Focus::Input;
    app.connected = true;
    assert!(app.theme.background.is_none());
    // The prompt and bottom chrome stay transparent in the inherit palette;
    // only floating dialogs paint an opaque surface.
    assert_eq!(composer_background(app.theme), Color::Reset);
    assert_eq!(dialog_background(app.theme), Slot::OverlayBg.fallback());

    let backend = ratatui::backend::TestBackend::new(80, 24);
    let mut terminal = ratatui::Terminal::new(backend).unwrap();
    terminal.draw(|frame| app.draw(frame)).unwrap();

    // The pane interior has no fill of its own: it shows the terminal canvas.
    let pane = app.pane_areas[0];
    let buffer = terminal.backend().buffer();
    for y in pane.y + 1..pane.y + pane.height - 1 {
        for x in pane.x + 1..pane.x + pane.width - 1 {
            assert_eq!(
                buffer[(x, y)].bg,
                Color::Reset,
                "pane gained an opaque fill at ({x}, {y})"
            );
        }
    }
    // The prompt, status bar and command line are transparent too.
    for (x, y) in [
        (1, 17),
        (1, 18),
        (1, 19),
        (1, 20),
        (1, 21),
        (30, 22),
        (30, 23),
    ] {
        assert_eq!(
            buffer[(x, y)].bg,
            Color::Reset,
            "inherit chrome gained an opaque fill at ({x}, {y})"
        );
    }

    // Floating pickers paint an opaque surface so the transcript cannot show
    // through; the pane outside the dialog keeps the terminal canvas.
    app.open_picker(PickerKind::Themes, &tx);
    terminal.draw(|frame| app.draw(frame)).unwrap();
    let dialog = search_dialog_rect(terminal.backend().buffer().area);
    let buffer = terminal.backend().buffer();
    let overlay_bg = Slot::OverlayBg.fallback();
    assert_eq!(
        buffer[(dialog.x + 2, dialog.y + 1)].bg,
        overlay_bg,
        "default picker must paint an opaque dialog"
    );
    assert_eq!(
        buffer[(pane.x + 2, pane.y + 2)].bg,
        Color::Reset,
        "default picker repainted the pane background"
    );
}

#[test]
fn picker_frame_is_inset_opaque_and_keeps_all_four_borders() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(session_pane("s1", "one"));
    app.focused = 0;
    app.connected = true;
    app.open_picker(PickerKind::Themes, &tx);

    let backend = ratatui::backend::TestBackend::new(100, 30);
    let mut terminal = ratatui::Terminal::new(backend).unwrap();
    terminal.draw(|frame| app.draw(frame)).unwrap();
    let buffer = terminal.backend().buffer();
    let area = buffer.area;
    let rect = search_dialog_rect(area);
    let corners = glyphs::border_set();

    // The frame never touches the terminal edge, so no status line or clip can
    // swallow its corners.
    assert!(rect.x >= 1 && rect.y >= 1, "{rect:?}");
    assert!(rect.right() < area.right() && rect.bottom() < area.bottom());
    // Every cell inside the frame is opaque, including the border and title;
    // only the selected row may carry its own highlight fill.
    let overlay_bg = Slot::OverlayBg.fallback();
    for y in rect.top()..rect.bottom() {
        for x in rect.left()..rect.right() {
            assert_ne!(
                buffer[(x, y)].bg,
                Color::Reset,
                "dialog cell ({x}, {y}) is transparent"
            );
        }
    }
    assert_eq!(buffer[(rect.left(), rect.top())].bg, overlay_bg);
    assert_eq!(buffer[(rect.right() - 1, rect.bottom() - 1)].bg, overlay_bg);
    // The title and hint never overwrite the frame itself.
    assert_eq!(buffer[(rect.left(), rect.top())].symbol(), corners.top_left);
    assert_eq!(
        buffer[(rect.right() - 1, rect.top())].symbol(),
        corners.top_right
    );
    assert_eq!(
        buffer[(rect.left(), rect.bottom() - 1)].symbol(),
        corners.bottom_left
    );
    assert_eq!(
        buffer[(rect.right() - 1, rect.bottom() - 1)].symbol(),
        corners.bottom_right
    );
    let top: String = (rect.left()..rect.right())
        .map(|x| buffer[(x, rect.top())].symbol())
        .collect();
    assert!(top.contains("colorschemes — live preview (29)"), "{top}");
    let bottom: String = (rect.left()..rect.right())
        .map(|x| buffer[(x, rect.bottom() - 1)].symbol())
        .collect();
    assert!(bottom.contains(corners.horizontal_bottom), "{bottom}");
    assert!(!bottom.contains("Enter apply"), "{bottom}");
    let hint_row: String = (rect.left()..rect.right())
        .map(|x| buffer[(x, rect.bottom() - 2)].symbol())
        .collect();
    assert!(hint_row.contains("Enter apply"), "{hint_row}");
}

fn marker_app() -> App {
    let events = vec![SessionEvent::new(
        "s1",
        1,
        EventKind::AssistantMessage,
        serde_json::json!({
            "text": "MARKER-TEXT stays under the dialog",
            "model": "test",
        }),
    )];
    let mut app = App::new(None);
    app.views
        .push(SessionView::new(Session::new("s1", "one", "/tmp"), events));
    app.focused = 0;
    app.connected = true;
    app
}

fn render_buffer(app: &mut App, width: u16, height: u16) -> ratatui::buffer::Buffer {
    let backend = ratatui::backend::TestBackend::new(width, height);
    let mut terminal = ratatui::Terminal::new(backend).unwrap();
    terminal.draw(|frame| app.draw(frame)).unwrap();
    terminal.backend().buffer().clone()
}

fn region_text(buffer: &ratatui::buffer::Buffer, rect: Rect) -> String {
    let mut out = String::new();
    for y in rect.top()..rect.bottom() {
        for x in rect.left()..rect.right() {
            out.push_str(buffer[(x, y)].symbol());
        }
    }
    out
}

#[test]
fn the_open_picker_hides_the_transcript_underneath_in_true_color_and_plain() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = marker_app();

    // Without the picker the marker text is visible in the transcript.
    let base = render_buffer(&mut app, 100, 30);
    assert!(
        region_text(&base, base.area).contains("MARKER-TEXT"),
        "marker text missing from the base frame"
    );

    app.open_picker(PickerKind::Themes, &tx);
    let buffer = render_buffer(&mut app, 100, 30);
    let rect = search_dialog_rect(buffer.area);
    let corners = glyphs::border_set();
    let inside = region_text(&buffer, rect);
    assert!(
        !inside.contains("MARKER-TEXT"),
        "transcript leaked through the dialog: {inside}"
    );
    assert!(
        !inside.contains("MARKER"),
        "underlying text leaked through the dialog: {inside}"
    );
    assert_eq!(buffer[(rect.left(), rect.top())].symbol(), corners.top_left);
    assert_eq!(
        buffer[(rect.right() - 1, rect.top())].symbol(),
        corners.top_right
    );
    assert_eq!(
        buffer[(rect.left(), rect.bottom() - 1)].symbol(),
        corners.bottom_left
    );
    assert_eq!(
        buffer[(rect.right() - 1, rect.bottom() - 1)].symbol(),
        corners.bottom_right
    );

    // NO_COLOR / Plain depth: no colour is painted, yet the dialog still
    // blanks the underlying cells and keeps its border runes.
    let buffer = crate::tui::theme::with_depth(crate::tui::theme::Depth::Plain, || {
        render_buffer(&mut app, 100, 30)
    });
    let rect = search_dialog_rect(buffer.area);
    let inside = region_text(&buffer, rect);
    assert!(
        !inside.contains("MARKER-TEXT"),
        "Plain depth leaked transcript text: {inside}"
    );
    assert_eq!(buffer[(rect.left(), rect.top())].symbol(), corners.top_left);
    assert_eq!(
        buffer[(rect.right() - 1, rect.top())].symbol(),
        corners.top_right
    );
    assert_eq!(
        buffer[(rect.left(), rect.bottom() - 1)].symbol(),
        corners.bottom_left
    );
    assert_eq!(
        buffer[(rect.right() - 1, rect.bottom() - 1)].symbol(),
        corners.bottom_right
    );
}

#[test]
fn a_tiny_terminal_never_panics_and_clamps_the_picker_frame() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = marker_app();
    app.open_picker(PickerKind::Themes, &tx);

    // width < 20 hits the early "terminal too small for eix" branch, so no
    // dialog is drawn and nothing panics.
    let narrow = render_text(&mut app, 10, 3);
    assert!(narrow.contains("terminal"), "{narrow}");
    assert!(
        !narrow.contains('┌'),
        "no dialog expected below the threshold: {narrow}"
    );

    // 20×5 sits exactly on the threshold (width is not < 20), so the normal
    // layout runs and the frame is clamped inside the screen.
    let buffer = render_buffer(&mut app, 20, 5);
    let rect = search_dialog_rect(buffer.area);
    let corners = glyphs::border_set();
    assert_eq!(rect, Rect::new(1, 1, 18, 3), "clamped frame for 20x5");
    assert_eq!(buffer[(rect.left(), rect.top())].symbol(), corners.top_left);
    assert_eq!(
        buffer[(rect.right() - 1, rect.top())].symbol(),
        corners.top_right
    );
    assert_eq!(
        buffer[(rect.left(), rect.bottom() - 1)].symbol(),
        corners.bottom_left
    );
    assert_eq!(
        buffer[(rect.right() - 1, rect.bottom() - 1)].symbol(),
        corners.bottom_right
    );

    // Just above the threshold the one-cell margin still holds and all four
    // corners stay visible.
    let buffer = render_buffer(&mut app, 22, 8);
    let rect = search_dialog_rect(buffer.area);
    assert_eq!(rect, Rect::new(1, 1, 20, 6), "clamped frame for 22x8");
    assert_eq!(buffer[(rect.left(), rect.top())].symbol(), corners.top_left);
    assert_eq!(
        buffer[(rect.right() - 1, rect.top())].symbol(),
        corners.top_right
    );
    assert_eq!(
        buffer[(rect.left(), rect.bottom() - 1)].symbol(),
        corners.bottom_left
    );
    assert_eq!(
        buffer[(rect.right() - 1, rect.bottom() - 1)].symbol(),
        corners.bottom_right
    );
}

#[test]
fn a_wide_transcript_glyph_on_the_dialog_edge_does_not_erase_the_border() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let make_app = |texts: Vec<String>| {
        let events = texts
            .into_iter()
            .enumerate()
            .map(|(i, text)| {
                SessionEvent::new(
                    "s1",
                    i as u64 + 1,
                    EventKind::AssistantMessage,
                    serde_json::json!({ "text": text, "model": "test" }),
                )
            })
            .collect();
        let mut app = App::new(None);
        app.views
            .push(SessionView::new(Session::new("s1", "one", "/tmp"), events));
        app.focused = 0;
        app.connected = true;
        app
    };

    let mut probe = make_app(vec!["A".into(); 4]);
    let probe_buffer = render_buffer(&mut probe, 100, 30);
    let rect = search_dialog_rect(probe_buffer.area);
    // Assistant messages occupy every other transcript row; this one sits
    // inside the dialog's vertical span.
    let row = rect.top() + 1;
    let event = ((row - 1) / 2) as usize;
    let start_x = (0..probe_buffer.area.width)
        .find(|&x| probe_buffer[(x, 1)].symbol() == "A")
        .expect("transcript text is visible");
    let padding = rect.left().saturating_sub(1).saturating_sub(start_x) as usize;
    let mut texts = vec!["A".to_string(); event + 1];
    texts[event] = format!("{}界保持", "A".repeat(padding));
    let mut app = make_app(texts);
    let base = render_buffer(&mut app, 100, 30);
    assert_eq!(base[(rect.left() - 1, row)].symbol(), "界");

    app.open_picker(PickerKind::Themes, &tx);
    let buffer = render_buffer(&mut app, 100, 30);
    assert_eq!(buffer[(rect.left() - 1, row)].symbol(), " ");
    assert_eq!(
        buffer[(rect.left(), row)].symbol(),
        glyphs::border_set().vertical_left
    );
    for y in rect.top()..rect.bottom() {
        assert_ne!(
            buffer[(rect.left() - 1, y)].symbol(),
            "界",
            "a wide glyph still straddles the dialog border on row {y}"
        );
    }
}

#[test]
fn the_transcript_outside_the_picker_frame_still_renders() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = marker_app();
    app.open_picker(PickerKind::Themes, &tx);
    let buffer = render_buffer(&mut app, 100, 30);
    let rect = search_dialog_rect(buffer.area);
    let mut outside = String::new();
    for y in 0..buffer.area.height {
        for x in 0..buffer.area.width {
            let in_dialog =
                x >= rect.left() && x < rect.right() && y >= rect.top() && y < rect.bottom();
            if in_dialog {
                continue;
            }
            outside.push_str(buffer[(x, y)].symbol());
        }
        outside.push('\n');
    }
    assert!(
        outside.contains("MARKER-TEXT"),
        "the frame outside the dialog was cleared: {outside}"
    );
    assert!(
        !region_text(&buffer, rect).contains("MARKER-TEXT"),
        "marker text leaked into the dialog"
    );
}

#[test]
fn default_theme_inverts_mode_badges_instead_of_filling_them() {
    let style = composer_mode_style(Mode::Normal, true, Theme::default());
    assert_eq!(style.bg, None, "default badge should not paint a fill");
    assert!(style.add_modifier.contains(Modifier::REVERSED));

    let preset = Theme::from_config(&eix_core::ThemeConfig {
        preset: Some("dark-github".into()),
        ..Default::default()
    });
    let style = composer_mode_style(Mode::Normal, true, preset);
    assert_eq!(style.bg, Some(composer_accent(preset)));
}

/// Render one coordinator pane and return the buffer plus the row its title
/// sits on.
fn coordinator_header(name: &str, status: SessionStatus) -> (ratatui::buffer::Buffer, u16) {
    let mut coordinator = Session::new("coord", name, "/tmp/eix-header");
    coordinator.role = eix_core::ProjectRole::Coordinator;
    coordinator.status = status;
    coordinator.updated_at = eix_core::now_ms();
    let mut app = App::new(None);
    app.views.push(SessionView::new(coordinator, Vec::new()));
    app.focused = 0;
    app.connected = true;
    let backend = ratatui::backend::TestBackend::new(60, 12);
    let mut terminal = ratatui::Terminal::new(backend).unwrap();
    terminal.draw(|frame| app.draw(frame)).unwrap();
    let buffer = terminal.backend().buffer().clone();
    let row = (0..buffer.area.height)
        .find(|y| (0..buffer.area.width).any(|x| buffer[(x, *y)].symbol() == coordinator_mark()))
        .expect("coordinator title row");
    (buffer, row)
}

fn header_row(buffer: &ratatui::buffer::Buffer, row: u16) -> String {
    (0..buffer.area.width)
        .map(|x| buffer[(x, row)].symbol())
        .collect()
}

fn column_of(buffer: &ratatui::buffer::Buffer, row: u16, symbol: &str) -> u16 {
    (0..buffer.area.width)
        .find(|x| buffer[(*x, row)].symbol() == symbol)
        .unwrap_or_else(|| panic!("{symbol} missing from {}", header_row(buffer, row)))
}

#[test]
fn a_running_coordinator_header_keeps_one_cell_between_badge_and_icon() {
    let (buffer, row) = coordinator_header("lead", SessionStatus::Running);
    let text = header_row(&buffer, row);
    // Index badge, spinner, coordinator badge, name: each decorative glyph owns
    // the separator cell after it. Before the fix the row read ` 1 ⠋◆  lead`,
    // with the spinner sharing an edge with the diamond.
    assert!(
        text.starts_with("┌ 1 ⠋ ◆ lead "),
        "unexpected coordinator title row: {text}"
    );
    let icon = column_of(&buffer, row, "⠋");
    let badge = column_of(&buffer, row, coordinator_mark());
    let name = column_of(&buffer, row, "l");
    assert_eq!(icon, 4, "the spinner must sit in its own column: {text}");
    assert_eq!(
        badge,
        icon + glyphs::width(glyphs::current().spinner[0]) as u16 + 1,
        "the badge must start one cell after the spinner: {text}"
    );
    assert_eq!(
        name,
        badge + glyphs::width(coordinator_mark()) as u16 + 1,
        "the name must start one cell after the badge: {text}"
    );
    // Whichever width a font gives the ambiguous runes, no neighbouring
    // element starts in the cell after a glyph.
    assert_eq!(buffer[(icon + 1, row)].symbol(), " ", "{text}");
    assert_eq!(buffer[(badge + 1, row)].symbol(), " ", "{text}");
}

#[test]
fn idle_and_running_coordinator_headers_differ_only_in_the_icon() {
    let (running, row) = coordinator_header("lead", SessionStatus::Running);
    let running_text = header_row(&running, row);
    let (idle, idle_row) = coordinator_header("lead", SessionStatus::Idle);
    let idle_text = header_row(&idle, idle_row);

    assert_eq!(
        running_text.replace('⠋', "□"),
        idle_text,
        "idle and running headers must differ only in the icon glyph"
    );
    assert_eq!(column_of(&idle, idle_row, glyphs::current().idle), 4);
    assert_eq!(
        column_of(&idle, idle_row, coordinator_mark()),
        column_of(&running, row, coordinator_mark()),
        "the badge must not move when the status changes"
    );
    assert_eq!(
        column_of(&idle, idle_row, "l"),
        column_of(&running, row, "l"),
        "the name must not shift when the status changes"
    );
    // Both states must leave the separator cell after the icon, not just the
    // same column: before the fix the badge followed the icon immediately.
    for (buffer, row, icon) in [
        (&running, row, "⠋"),
        (&idle, idle_row, glyphs::current().idle),
    ] {
        let column = column_of(buffer, row, icon);
        assert_eq!(
            buffer[(column + 1, row)].symbol(),
            " ",
            "{} has no separator after the icon: {}",
            icon,
            header_row(buffer, row)
        );
    }
}

#[test]
fn an_empty_coordinator_name_does_not_collapse_the_icon_onto_the_badge() {
    let (buffer, row) = coordinator_header("", SessionStatus::Running);
    let text = header_row(&buffer, row);
    assert!(
        text.starts_with("┌ 1 ⠋ ◆ "),
        "an empty name collapsed the header: {text}"
    );
    let icon = column_of(&buffer, row, "⠋");
    let badge = column_of(&buffer, row, coordinator_mark());
    assert_ne!(icon, badge, "the icon collapsed onto the badge: {text}");
    assert_eq!(
        buffer[(badge + glyphs::width(coordinator_mark()) as u16, row)].symbol(),
        " ",
        "the badge has no trailing separator: {text}"
    );
}

#[test]
fn a_cjk_coordinator_name_leaves_the_icon_one_cell_after_its_last_cell() {
    let (buffer, row) = coordinator_header("协调者", SessionStatus::Running);
    let text = header_row(&buffer, row);
    assert!(
        text.starts_with("┌ 1 ⠋ ◆ 协"),
        "the wide name pushed the title out of place: {text}"
    );
    // A double-width name must not move the chrome in front of it, and it must
    // start on the cell after the badge's separator. The buffer keeps one cell
    // per scalar and blanks the second cell of a wide rune, so the assertions
    // are made on columns rather than on the flattened row string.
    let icon = column_of(&buffer, row, "⠋");
    let badge = column_of(&buffer, row, coordinator_mark());
    let name = column_of(&buffer, row, "协");
    assert_eq!(icon, 4, "the spinner moved for a wide name: {text}");
    assert_eq!(
        name,
        badge + glyphs::width(coordinator_mark()) as u16 + 1,
        "the wide name does not start after the badge: {text}"
    );
    // The trailing cell of a wide rune is blank, never another element.
    assert_eq!(buffer[(name + 1, row)].symbol(), " ", "{text}");
}
