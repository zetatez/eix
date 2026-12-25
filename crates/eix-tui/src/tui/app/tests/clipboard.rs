//! Paste handling: images, file URIs and clipboard text.

#![allow(clippy::needless_raw_string_hashes)]

use super::*;

#[test]
fn paste_recognizes_image_paths_and_file_uris() {
    let dir = std::env::temp_dir().join(format!(
        "eix-paste-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let first = dir.join("shot one.png");
    let second = dir.join("two.jpg");
    std::fs::write(&first, b"png").unwrap();
    std::fs::write(&second, b"jpg").unwrap();

    assert_eq!(
        parse_image_paths("shot one.png", &dir),
        Some(vec!["shot one.png".to_string()])
    );
    assert_eq!(
        parse_image_paths("\"shot one.png\" 'two.jpg'", &dir),
        Some(vec!["shot one.png".to_string(), "two.jpg".to_string()])
    );
    let uri = format!("file://{}", first.to_string_lossy().replace(' ', "%20"));
    assert_eq!(
        parse_image_paths(&uri, &dir),
        Some(vec![first.to_string_lossy().into_owned()])
    );
    assert_eq!(parse_image_paths("hello world", &dir), None);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn clipboard_paste_prefers_images_then_falls_back_to_text() {
    let dir = std::env::temp_dir().join(format!(
        "eix-clipboard-priority-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let mut app = App::new(None);
    app.pasted_dir = dir.clone();

    // An image and text together: the image is attached, the text is dropped.
    app.apply_clipboard(
        Some(b"\x89PNG\r\n\x1a\nbytes".to_vec()),
        Some("copied html".into()),
    );
    assert_eq!(app.pending_images.len(), 1);
    assert_eq!(app.input.text(), "[image 1]");
    assert!(app.status.contains("1 image(s)"), "{}", app.status);

    // Text alone still pastes as before.
    app.apply_clipboard(None, Some("hello".into()));
    assert_eq!(app.input.text(), "[image 1]hello");
    assert_eq!(app.status, "pasted 5 chars");
    assert_eq!(app.pending_images.len(), 1);

    // Empty clipboard reports the helpers users need instead of failing mute.
    app.apply_clipboard(None, None);
    assert!(app.status.contains("clipboard is empty"), "{}", app.status);
    assert!(app.status.contains("wl-paste"), "{}", app.status);

    // Unusable image bytes are refused, never attached, and the reason is
    // shown rather than silently pasting whatever text happened to ride along.
    app.apply_clipboard(Some(b"<html></html>".to_vec()), Some("fallback".into()));
    assert_eq!(app.pending_images.len(), 1);
    assert_eq!(app.input.text(), "[image 1]hello");
    assert!(
        app.status.contains("PNG, JPEG, GIF or WebP"),
        "{}",
        app.status
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn clipboard_image_mime_prefers_png_and_ignores_text() {
    assert_eq!(
        crate::tui::clipboard_image_mime("text/plain\nimage/png\nimage/jpeg"),
        Some("image/png")
    );
    assert_eq!(
        crate::tui::clipboard_image_mime("image/jpeg\n"),
        Some("image/jpeg")
    );
    assert_eq!(
        crate::tui::clipboard_image_mime("text/plain\nUTF8_STRING"),
        None
    );
}

#[test]
fn clipboard_image_bytes_are_sniffed_and_non_images_rejected() {
    use crate::tui::image_extension;
    assert_eq!(image_extension(b"\x89PNG\r\n\x1a\nrest"), Some("png"));
    assert_eq!(
        image_extension(&[0xff, 0xd8, 0xff, 0xe0, 0x00]),
        Some("jpg")
    );
    assert_eq!(image_extension(b"GIF89a...."), Some("gif"));
    assert_eq!(image_extension(b"GIF87a...."), Some("gif"));
    assert_eq!(image_extension(b"RIFF\0\0\0\0WEBPVP8 "), Some("webp"));
    assert_eq!(image_extension(b"RIFF\0\0\0\0WAVEfmt "), None);
    assert_eq!(image_extension(b"<html>not an image</html>"), None);
    assert_eq!(image_extension(b""), None);
}

#[test]
fn clipboard_image_is_saved_and_queued_for_the_next_prompt() {
    let dir = std::env::temp_dir().join(format!(
        "eix-clipboard-image-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let mut app = App::new(None);
    app.pasted_dir = dir.clone();

    app.attach_clipboard_image(b"\x89PNG\r\n\x1a\nbytes")
        .expect("clipboard image attaches");
    app.attach_clipboard_image(&[0xff, 0xd8, 0xff, 0xe0, 0x01])
        .expect("second image attaches");

    assert_eq!(app.pending_images.len(), 2);
    for path in &app.pending_images {
        assert!(path.starts_with(dir.to_string_lossy().as_ref()), "{path}");
        assert!(std::path::Path::new(path).is_file(), "{path}");
    }
    assert!(app.pending_images.iter().any(|path| path.ends_with(".png")));
    assert!(app.status.contains("2 image(s)"), "{}", app.status);
    assert!(app.attach_clipboard_image(b"").is_err());
    assert!(app.attach_clipboard_image(b"plain clipboard text").is_err());
    assert_eq!(app.pending_images.len(), 2);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn pruning_pasted_images_keeps_thirty_days_and_referenced_files() {
    let dir = std::env::temp_dir().join(format!(
        "eix-prune-pasted-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();

    let stale = dir.join("paste-stale.png");
    let fresh = dir.join("paste-fresh.png");
    let referenced = dir.join("paste-referenced.png");
    let current = dir.join("paste-current.png");
    for path in [&stale, &fresh, &referenced, &current] {
        std::fs::write(path, b"\x89PNG\r\n\x1a\n").unwrap();
    }

    let age = |days: u64| {
        std::time::SystemTime::now() - std::time::Duration::from_secs(days * 24 * 60 * 60)
    };
    for (path, days) in [
        (&stale, 31),
        (&fresh, 29),
        (&referenced, 31),
        (&current, 31),
    ] {
        let file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
        file.set_times(std::fs::FileTimes::new().set_modified(age(days)))
            .unwrap();
    }

    let kept = vec![referenced.to_string_lossy().into_owned()];
    super::super::event::prune_pasted_images(&dir, &current, &kept);

    // Past the 30 day window and unreferenced: gone.
    assert!(!stale.exists());
    // Twenty-nine days old proves the window is 30 days, not 7.
    assert!(fresh.exists());
    // A prompt that still names a file keeps it alive however old it is.
    assert!(referenced.exists());
    // The file just written is never a candidate.
    assert!(current.exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn normal_paste_takes_clipboard_images_then_text() {
    let dir = std::env::temp_dir().join(format!(
        "eix-normal-clipboard-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let mut app = App::new(None);
    app.pasted_dir = dir.clone();

    // An image wins over any text riding along: `p` attaches, not pastes HTML.
    assert!(app.apply_clipboard_normal(
        Some(b"\x89PNG\r\n\x1a\nbytes".to_vec()),
        Some("copied html".into()),
        true,
    ));
    assert_eq!(app.pending_images.len(), 1);
    assert_eq!(app.input.text(), "[image 1]");
    assert!(app.status.contains("1 image(s)"), "{}", app.status);

    // Text alone pastes like a yank in normal mode.
    assert!(app.apply_clipboard_normal(None, Some("hello".into()), true));
    assert_eq!(app.input.text(), "[image 1]hello");
    assert_eq!(app.status, "pasted 5 chars");

    // Bytes that are not an image are refused, but they still consumed the key.
    assert!(app.apply_clipboard_normal(Some(b"<html></html>".to_vec()), None, true));
    assert_eq!(app.pending_images.len(), 1);
    assert!(
        app.status.contains("PNG, JPEG, GIF or WebP"),
        "{}",
        app.status
    );

    // An empty clipboard leaves `p` to Vim's own register handling.
    assert!(!app.apply_clipboard_normal(None, None, true));
    assert_eq!(app.input.text(), "[image 1]hello");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn yanking_in_the_prompt_copies_to_the_system_clipboard() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.input.set_text("hello");
    app.input.enter_normal();
    app.focus = Focus::Input;

    app.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE), &tx);
    app.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE), &tx);

    assert_eq!(app.take_clipboard().as_deref(), Some("hello\n"));
    assert_eq!(
        app.toasts.last().map(|toast| toast.text.as_str()),
        Some("Copied 6 chars")
    );

    // A later movement key does not re-copy the old yank.
    app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE), &tx);
    assert_eq!(app.take_clipboard(), None);
}

#[test]
fn visual_yank_in_the_prompt_copies_to_the_system_clipboard() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.input.set_text("hello");
    app.input.enter_normal();
    app.focus = Focus::Input;

    for ch in ['0', 'v', 'l', 'l', 'y'] {
        app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE), &tx);
    }

    assert_eq!(app.take_clipboard().as_deref(), Some("hel"));
    assert_eq!(
        app.toasts.last().map(|toast| toast.text.as_str()),
        Some("Copied 3 chars")
    );
}

#[test]
fn multiline_paste_becomes_draft_text_without_submitting() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Command>();
    let mut app = app_with_panes(&["s1"]);
    app.focus = Focus::Transcript;

    // A terminal that reports a paste as one event must never turn its
    // newlines into Enter presses: that used to send one prompt per line.
    app.handle_paste("first line\r\nsecond line\nthird line");

    assert_eq!(app.input.text(), "first line\nsecond line\nthird line");
    assert_eq!(app.input.mode(), Mode::Insert, "paste lands in insert mode");
    assert!(
        matches!(app.focus, Focus::Input),
        "paste always lands in the prompt, never in a pane"
    );
    assert_eq!(app.focused, 0, "paste must not switch panes");
    assert!(
        rx.try_recv().is_err(),
        "pasting text must not submit a prompt per line"
    );
    drop(tx);
}

#[test]
fn pasted_tab_indentation_survives_in_the_prompt() {
    let mut app = app_with_panes(&["s1"]);
    app.focus = Focus::Transcript;

    // A clipboard copied from a tab-indented editor must not lose its
    // indentation in the composer: the renderer measures a literal tab as
    // zero cells, so paste expands it to four spaces like a typed Tab.
    app.handle_paste("def f():\n\tif x:\n\t\treturn 1\n");

    assert_eq!(app.input.text(), "def f():\n    if x:\n        return 1\n");
    let rendered = render_text(&mut app, 40, 16);
    assert!(rendered.contains("    if x:"), "{rendered}");
    assert!(rendered.contains("        return 1"), "{rendered}");
}

#[test]
fn pasted_images_show_inside_the_prompt() {
    let mut app = app_with_panes(&["s1"]);
    app.focus = Focus::Input;
    app.input.enter_insert();
    let dir = std::env::temp_dir().join(format!(
        "eix-strip-draw-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("paste-4242.png");
    std::fs::write(&file, vec![0u8; 512]).unwrap();

    // Without attachments the prompt is just the draft.
    let plain = render_text(&mut app, 80, 24);
    assert!(!plain.contains("paste-4242.png"), "{plain}");

    app.pending_images = vec![file.to_string_lossy().into_owned()];
    let rendered = render_text(&mut app, 80, 24);
    assert!(rendered.contains("[image 1]"), "{rendered}");
    assert!(!rendered.contains("paste-4242.png"), "{rendered}");
    assert!(!rendered.contains("512 B"), "{rendered}");

    // Submitting clears the message, and the placeholder goes with it.
    app.pending_images.clear();
    let cleared = render_text(&mut app, 80, 24);
    assert!(!cleared.contains("[image 1]"), "{cleared}");
    assert!(!cleared.contains("paste-4242.png"), "{cleared}");
    let _ = std::fs::remove_dir_all(&dir);
}

fn placeholder_dir(label: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "eix-{label}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn pasting_images_inserts_numbered_placeholders() {
    let dir = placeholder_dir("placeholder-numbered");
    let mut app = app_with_panes(&["s1"]);
    app.pasted_dir = dir.clone();
    app.focus = Focus::Input;
    app.input.enter_insert();

    app.attach_clipboard_image(b"\x89PNG\r\n\x1a\nbytes")
        .expect("first image attaches");
    assert_eq!(app.input.text(), "[image 1]");
    assert_eq!(app.pending_images.len(), 1);
    assert_eq!(app.next_image_index(), 2);

    app.attach_clipboard_image(&[0xff, 0xd8, 0xff, 0xe0, 0x01])
        .expect("second image attaches");
    assert!(
        app.input.text().contains("[image 1]"),
        "{}",
        app.input.text()
    );
    assert!(
        app.input.text().contains("[image 2]"),
        "{}",
        app.input.text()
    );
    assert_eq!(app.pending_images.len(), 2);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn pasting_several_image_paths_numbers_them_in_order() {
    let dir = placeholder_dir("placeholder-multi");
    for name in ["one.png", "two.jpg", "three.gif"] {
        std::fs::write(dir.join(name), b"bytes").unwrap();
    }
    let mut app = app_with_panes(&["s1"]);
    app.views[0].session.cwd = dir.clone();
    app.focus = Focus::Input;
    app.input.enter_insert();

    app.handle_paste("one.png\ntwo.jpg\nthree.gif");

    assert_eq!(app.input.text(), "[image 1] [image 2] [image 3]");
    assert_eq!(app.pending_images.len(), 3);
    assert_eq!(app.next_image_index(), 4);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn submitting_keeps_only_the_images_the_text_still_names() {
    let dir = placeholder_dir("placeholder-submit");
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    app.focused = 0;
    app.focus = Focus::Input;
    app.pasted_dir = dir.clone();
    app.pending_images = vec![
        dir.join("a.png").to_string_lossy().into_owned(),
        dir.join("b.png").to_string_lossy().into_owned(),
    ];
    // Text before, between and after the placeholders survives untouched.
    app.input
        .set_text("before [image 1] middle [image 2] after");
    app.submit(&tx);

    let Some(Command::Submit {
        session_id,
        text,
        images,
    }) = find_command(&mut rx, |command| matches!(command, Command::Submit { .. }))
    else {
        panic!("expected a submit");
    };
    assert_eq!(session_id, "s1");
    assert_eq!(text, "before [image 1] middle [image 2] after");
    assert_eq!(images.len(), 2);
    assert_eq!(images[0], dir.join("a.png").to_string_lossy());
    assert_eq!(images[1], dir.join("b.png").to_string_lossy());

    // Once the daemon accepts it, the draft and the attachments are gone.
    app.submitted(SubmitResult {
        session: app.views[0].session.clone(),
        turn_id: "t1".into(),
        queued: false,
    });
    assert!(app.input.is_empty(), "{}", app.input.text());
    assert!(app.pending_images.is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn deleting_a_placeholder_drops_only_that_image() {
    let dir = placeholder_dir("placeholder-delete");
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    app.focused = 0;
    app.focus = Focus::Input;
    app.pasted_dir = dir.clone();
    app.pending_images = vec![
        dir.join("a.png").to_string_lossy().into_owned(),
        dir.join("b.png").to_string_lossy().into_owned(),
    ];
    // The first placeholder was edited away; only `[image 2]` remains.
    app.input.set_text("keep [image 2]");
    app.submit(&tx);

    let Some(Command::Submit { text, images, .. }) =
        find_command(&mut rx, |command| matches!(command, Command::Submit { .. }))
    else {
        panic!("expected a submit");
    };
    assert_eq!(text, "keep [image 2]");
    assert_eq!(
        images,
        vec![dir.join("b.png").to_string_lossy().into_owned()]
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn submitting_attachments_without_placeholders_keeps_the_old_behavior() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    app.focused = 0;
    app.focus = Focus::Input;
    app.pending_images = vec!["/spill/a.png".into(), "/spill/b.png".into()];
    app.input.set_text("plain prompt");
    app.submit(&tx);

    let Some(Command::Submit { text, images, .. }) =
        find_command(&mut rx, |command| matches!(command, Command::Submit { .. }))
    else {
        panic!("expected a submit");
    };
    assert_eq!(text, "plain prompt");
    assert_eq!(
        images,
        vec!["/spill/a.png".to_string(), "/spill/b.png".to_string()]
    );
}
