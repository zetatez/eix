use super::*;

use crate::tui::workspace::{ActiveWorkspace, WorkspaceLayout};
use eix_core::InputOption;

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
    assert_eq!(app.input.text(), "");
    assert!(app.status.contains("1 image(s)"), "{}", app.status);

    // Text alone still pastes as before.
    app.apply_clipboard(None, Some("hello".into()));
    assert_eq!(app.input.text(), "hello");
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
    assert_eq!(app.input.text(), "hello");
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
fn wrapping_respects_display_width() {
    assert_eq!(wrap_text("abcdef", 3), vec!["abc", "def"]);
    assert_eq!(wrap_text("a\n\nb", 10), vec!["a", "", "b"]);
    assert_eq!(wrap_text("世界", 2), vec!["世", "界"]);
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
    super::event::prune_pasted_images(&dir, &current, &kept);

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
    assert_eq!(app.input.text(), "");
    assert!(app.status.contains("1 image(s)"), "{}", app.status);

    // Text alone pastes like a yank in normal mode.
    assert!(app.apply_clipboard_normal(None, Some("hello".into()), true));
    assert_eq!(app.input.text(), "hello");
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
    assert_eq!(app.input.text(), "hello");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn truncate_uses_cell_width() {
    assert_eq!(truncate("abcdef", 4), "abc…");
    assert_eq!(truncate("世界abc", 5), "世界…");
    assert_eq!(truncate("abc", 10), "abc");
}

#[test]
fn fuzzy_matches_subsequences() {
    assert!(fuzzy_score("ses", "session").is_some());
    assert!(fuzzy_score("xyz", "session").is_none());
    assert!(fuzzy_score("", "anything").is_some());
}

#[test]
fn app_starts_in_normal_mode() {
    let mut app = App::new(None);
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    assert_eq!(app.input.mode(), Mode::Normal);

    app.handle_key(KeyEvent::new(KeyCode::Char('i'), KeyModifiers::NONE), &tx);
    assert_eq!(app.input.mode(), Mode::Insert);
}

#[test]
fn holding_the_dictation_key_opens_and_closes_the_microphone() {
    let mut app = App::new(None);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let key = KeyEvent::new(KeyCode::Char('m'), KeyModifiers::NONE);

    // Dictation sits behind the leader, so the space opens the chord first.
    app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
    app.handle_key(key, &tx);
    assert!(matches!(
        rx.try_recv(),
        Ok(Command::VoiceStart { file: None, .. })
    ));
    assert!(app.voice_hold);

    // Auto-repeat while the key stays down must not stop the capture.
    app.handle_key(
        KeyEvent::new_with_kind(KeyCode::Char('m'), KeyModifiers::NONE, KeyEventKind::Repeat),
        &tx,
    );
    assert!(app.voice_hold);
    assert!(rx.try_recv().is_err());

    // The release arrives after the leader prefix is gone, so it has to be
    // recognised from the chord table rather than a pending leader.
    app.handle_key(
        KeyEvent::new_with_kind(
            KeyCode::Char('m'),
            KeyModifiers::NONE,
            KeyEventKind::Release,
        ),
        &tx,
    );
    assert!(!app.voice_hold);
    assert!(matches!(rx.try_recv(), Ok(Command::VoiceStop)));
}

#[test]
fn a_release_without_a_press_does_not_stop_typed_dictation() {
    let mut app = App::new(None);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    app.handle_prompt_command("/voice", &tx);
    rx.try_recv().expect("VoiceStart");

    app.handle_key(
        KeyEvent::new_with_kind(
            KeyCode::Char('m'),
            KeyModifiers::NONE,
            KeyEventKind::Release,
        ),
        &tx,
    );
    // Typed dictation is not hold-to-dictate, so a stray release must not
    // close the microphone that `/voice` opened.
    assert!(app.voice.is_some());
    assert!(rx.try_recv().is_err());
}

#[test]
fn ctrl_m_toggles_dictation_without_a_key_to_hold() {
    let mut app = App::new(None);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let toggle = KeyEvent::new(KeyCode::Char('m'), KeyModifiers::CONTROL);

    // It reaches the microphone from insert mode, where the leader chord cannot.
    app.handle_key(KeyEvent::new(KeyCode::Char('i'), KeyModifiers::NONE), &tx);
    assert_eq!(app.input.mode(), Mode::Insert);
    app.handle_key(toggle, &tx);
    assert!(matches!(
        rx.try_recv(),
        Ok(Command::VoiceStart { file: None, .. })
    ));
    assert!(app.voice.is_some());

    // Nothing is held down, so key-up must leave the capture running.
    app.handle_key(
        KeyEvent::new_with_kind(
            KeyCode::Char('m'),
            KeyModifiers::CONTROL,
            KeyEventKind::Release,
        ),
        &tx,
    );
    assert!(!app.voice_hold);
    assert!(app.voice.is_some());
    assert!(rx.try_recv().is_err());

    // Auto-repeat while the key stays down must not stop it either.
    app.handle_key(
        KeyEvent::new_with_kind(
            KeyCode::Char('m'),
            KeyModifiers::CONTROL,
            KeyEventKind::Repeat,
        ),
        &tx,
    );
    assert!(app.voice.is_some());
    assert!(rx.try_recv().is_err());

    // The second press is what closes the utterance.
    app.handle_key(toggle, &tx);
    assert!(app.voice.is_none());
    assert!(matches!(rx.try_recv(), Ok(Command::VoiceStop)));

    // It also stops a capture that `/voice` opened, which has no key to release.
    app.handle_prompt_command("/voice", &tx);
    rx.try_recv().expect("VoiceStart");
    app.handle_key(toggle, &tx);
    assert!(app.voice.is_none());
    assert!(matches!(rx.try_recv(), Ok(Command::VoiceStop)));
}

#[test]
fn a_transcript_that_lands_after_capture_still_reaches_the_prompt() {
    let mut app = App::new(None);
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let key = KeyEvent::new(KeyCode::Char('m'), KeyModifiers::NONE);

    app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
    app.handle_key(key, &tx);
    app.handle_event(
        Event::Voice(super::super::voice::VoiceEvent::Speech {
            utterance_id: "u1".into(),
        }),
        &tx,
    );
    // Release and capture shutdown both precede `asr.final`: `asr.finish` is
    // acknowledged immediately and the transcript is computed afterwards.
    app.handle_key(
        KeyEvent::new_with_kind(
            KeyCode::Char('m'),
            KeyModifiers::NONE,
            KeyEventKind::Release,
        ),
        &tx,
    );
    app.handle_event(Event::Voice(super::super::voice::VoiceEvent::Done), &tx);

    app.handle_event(
        Event::Notification(eix_core::Notification::new(
            "asr.final",
            serde_json::json!({
                "utterance_id": "u1",
                "seq": 1,
                "text": "run the tests",
                "interim": false,
            }),
        )),
        &tx,
    );

    assert_eq!(app.input.text(), "run the tests");
    assert!(app.voice_utterances.is_empty(), "the id is released");
}

#[test]
fn dictation_draws_a_waveform_popup_and_clears_it_when_capture_ends() {
    let mut app = App::new(None);
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();

    // Silence while the microphone is open still has to be visible: the popup
    // is the confirmation that capture started at all.
    app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
    app.handle_key(KeyEvent::new(KeyCode::Char('m'), KeyModifiers::NONE), &tx);
    let rendered = render_text(&mut app, 80, 24);
    assert!(rendered.contains("dictating"), "{rendered}");
    assert!(rendered.contains("release to stop"), "{rendered}");
    assert!(rendered.contains("mic 0%"), "{rendered}");

    // The trace keeps its history, so a loud frame must widen it while a room
    // stays flat. Compare a silent window against the same window with speech.
    for _ in 0..8 {
        app.handle_event(
            Event::Voice(super::super::voice::VoiceEvent::Level(0.0)),
            &tx,
        );
    }
    let silent = render_text(&mut app, 80, 24);
    let silent_bars = silent.chars().filter(|ch| *ch == '█').count();
    for _ in 0..8 {
        app.handle_event(
            Event::Voice(super::super::voice::VoiceEvent::Level(0.9)),
            &tx,
        );
    }
    let loud = render_text(&mut app, 80, 24);
    assert!(loud.contains("mic 90%"), "{loud}");
    assert!(
        loud.chars().filter(|ch| *ch == '█').count() > silent_bars,
        "speech must draw a wider trace than silence:\n{silent}\n{loud}"
    );

    // A level outside 0..=1 is clamped, so a noisy device cannot overrun the
    // rows the waveform is drawn into.
    app.handle_event(
        Event::Voice(super::super::voice::VoiceEvent::Level(4.0)),
        &tx,
    );
    assert_eq!(app.voice_wave.back().copied(), Some(1.0));

    // The history is bounded so a long dictation cannot grow the buffer without
    // limit, and closing the microphone removes the popup entirely.
    for _ in 0..(VOICE_WAVE_SAMPLES * 2) {
        app.handle_event(
            Event::Voice(super::super::voice::VoiceEvent::Level(0.3)),
            &tx,
        );
    }
    assert_eq!(app.voice_wave.len(), VOICE_WAVE_SAMPLES);

    app.handle_event(Event::Voice(super::super::voice::VoiceEvent::Done), &tx);
    assert!(app.voice_wave.is_empty());
    let stopped = render_text(&mut app, 80, 24);
    assert!(!stopped.contains("dictating"), "{stopped}");
}

#[test]
fn a_partial_previews_above_the_draft_without_inserting_it() {
    let mut app = App::new(None);
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    app.handle_key(KeyEvent::new(KeyCode::Char('i'), KeyModifiers::NONE), &tx);
    app.input.insert_text("hello");
    app.voice_utterances.push("u1".into());

    app.handle_event(
        Event::Notification(eix_core::Notification::new(
            "asr.partial",
            serde_json::json!({
                "utterance_id": "u1",
                "seq": 1,
                "text": "run the tests",
                "stable_len": 3,
            }),
        )),
        &tx,
    );
    // The hypothesis is revised on every event, so it must not touch the draft.
    assert_eq!(app.input.text(), "hello");
    assert_eq!(app.voice_preview, Some(("run the tests".to_string(), 3)));

    // A byte count from a helper must not split a character.
    app.handle_event(
        Event::Notification(eix_core::Notification::new(
            "asr.partial",
            serde_json::json!({
                "utterance_id": "u1",
                "seq": 2,
                "text": "你好",
                "stable_len": 2,
            }),
        )),
        &tx,
    );
    assert_eq!(app.voice_preview, Some(("你好".to_string(), 0)));

    app.handle_event(
        Event::Notification(eix_core::Notification::new(
            "asr.final",
            serde_json::json!({
                "utterance_id": "u1",
                "seq": 3,
                "text": "run the tests",
                "interim": false,
            }),
        )),
        &tx,
    );
    assert!(
        app.voice_preview.is_none(),
        "the final replaces the preview"
    );
    assert_eq!(app.input.text(), "hello run the tests");
}

#[test]
fn a_transcript_from_another_client_is_ignored() {
    let mut app = App::new(None);
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();

    app.handle_event(
        Event::Notification(eix_core::Notification::new(
            "asr.final",
            serde_json::json!({
                "utterance_id": "someone-else",
                "seq": 1,
                "text": "not mine",
                "interim": false,
            }),
        )),
        &tx,
    );

    assert_eq!(app.input.text(), "");
}

#[test]
fn one_rewrite_covers_the_whole_dictation_not_each_pause() {
    let mut app = App::new(None);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    app.voice_hold = true;
    app.voice_utterances.push("u1".into());
    app.voice_utterances.push("u2".into());

    let final_ = |id: &str, text: &str| {
        Event::Notification(eix_core::Notification::new(
            "asr.final",
            serde_json::json!({
                "utterance_id": id,
                "seq": 1,
                "text": text,
                "interim": false,
            }),
        ))
    };
    app.handle_event(final_("u1", "run the tests"), &tx);
    // A pause inside one dictation is not the end of it: nothing is refined
    // while an utterance is still awaited.
    assert!(
        !matches!(rx.try_recv(), Ok(Command::VoiceRefine { .. })),
        "a pause must not cost a rewrite"
    );

    app.handle_event(final_("u2", "and commit"), &tx);
    app.handle_event(Event::Voice(super::super::voice::VoiceEvent::Done), &tx);
    match rx.try_recv() {
        Ok(Command::VoiceRefine { text }) => {
            assert_eq!(text, "run the tests and commit");
        }
        _ => panic!("expected exactly one rewrite for the whole dictation"),
    }
    assert!(rx.try_recv().is_err(), "exactly one rewrite pass");
}

#[test]
fn startup_attaches_the_session_for_the_launch_directory() {
    let cwd = std::env::current_dir().expect("cwd");
    let mut app = App::new(None);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let other = Session::new("other", "other", "/tmp/eix-other-workspace");
    let here = Session::new("here", "here", cwd);
    app.handle_event(Event::Sessions(vec![other, here]), &tx);

    assert_eq!(app.selected, 1);
    assert!(matches!(rx.try_recv(), Ok(Command::Attach(id)) if id == "here"));
}

#[test]
fn an_open_goal_shows_in_the_statusline_and_survives_reattach() {
    let mut app = App::new(None);
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let session = Session::new("s1", "one", "/tmp/eix-workspace");
    app.sessions = vec![session.clone()];
    let goal = eix_core::Goal {
        text: "ship the release".into(),
        done: false,
        created_at: 1,
        updated_at: 2,
    };
    app.handle_event(
        Event::Goal {
            session_id: "s1".into(),
            goal: Some(goal.clone()),
        },
        &tx,
    );
    let text: String = app
        .status_bar_workspace()
        .expect("status line")
        .spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect();
    assert!(text.contains("◎ ship the release"), "{text}");

    // A completed goal keeps no marker: it is no longer why the turn runs.
    app.handle_event(
        Event::Goal {
            session_id: "s1".into(),
            goal: Some(eix_core::Goal {
                done: true,
                ..goal.clone()
            }),
        },
        &tx,
    );
    let text: String = app
        .status_bar_workspace()
        .expect("status line")
        .spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect();
    assert!(!text.contains("◎"), "{text}");

    // Reattaching restores the daemon's goal: `Event::Goal` only fires on a
    // change, so a reconnect would otherwise lose the marker.
    app.pending_attach = Some(PendingAttach {
        session_id: "s1".into(),
        slot: AttachSlot::New,
    });
    app.handle_event(
        Event::Attached(AttachResult {
            session,
            events: Vec::new(),
            has_more: false,
            queued: Vec::new(),
            goal: Some(goal),
        }),
        &tx,
    );
    let text: String = app
        .status_bar_workspace()
        .expect("status line")
        .spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect();
    assert!(text.contains("◎ ship the release"), "{text}");

    // A bare `/goal` reports the current goal, so an empty answer means "none
    // set" the first time and "just cleared" only after one was shown.
    app.handle_event(
        Event::Goal {
            session_id: "s1".into(),
            goal: None,
        },
        &tx,
    );
    assert_eq!(app.status, "goal cleared");
    app.handle_event(
        Event::Goal {
            session_id: "s1".into(),
            goal: None,
        },
        &tx,
    );
    assert_eq!(app.status, "no goal set");
}

#[test]
fn startup_restores_saved_panes_layout_and_focus() {
    let mut app = App::new(None);
    app.restore_workspace(ActiveWorkspace {
        sessions: vec!["a".into(), "b".into()],
        focused: Some("a".into()),
        layout: WorkspaceLayout::Fibonacci,
    });
    assert_eq!(app.layout, PaneLayout::Fibonacci);
    assert_eq!(app.workspace_state().layout, WorkspaceLayout::Fibonacci);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let sessions = vec![
        Session::new("a", "a", "/tmp/eix-workspace"),
        Session::new("b", "b", "/tmp/eix-workspace"),
    ];
    app.handle_event(Event::Sessions(sessions.clone()), &tx);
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
fn startup_falls_back_to_the_latest_workspace_session_for_stale_restore_ids() {
    let cwd = std::env::current_dir().expect("cwd");
    let mut app = App::new(None);
    app.restore_workspace(ActiveWorkspace {
        sessions: vec!["deleted".into()],
        focused: Some("deleted".into()),
        layout: WorkspaceLayout::Tabby,
    });
    assert_eq!(app.layout, PaneLayout::Tabby);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let sessions = vec![
        Session::new("newest", "newest", cwd.clone()),
        Session::new("older", "older", cwd),
    ];
    app.handle_event(Event::Sessions(sessions), &tx);

    assert!(matches!(rx.try_recv(), Ok(Command::Attach(id)) if id == "newest"));
    assert!(!matches!(rx.try_recv(), Ok(Command::Create { .. })));
}

#[test]
fn explicit_session_ignores_saved_restore_state() {
    let cwd = std::env::current_dir().expect("cwd");
    let mut app = App::new(Some("explicit".into()));
    app.restore_workspace(ActiveWorkspace {
        sessions: vec!["saved".into()],
        focused: Some("saved".into()),
        layout: WorkspaceLayout::Horizontal,
    });
    assert_eq!(app.layout, PaneLayout::Fibonacci);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let sessions = vec![
        Session::new("explicit", "explicit", cwd.clone()),
        Session::new("saved", "saved", cwd),
    ];
    app.handle_event(Event::Sessions(sessions), &tx);

    assert!(matches!(rx.try_recv(), Ok(Command::Attach(id)) if id == "explicit"));
    assert!(app.restore_queue.is_empty());
    assert!(app.restore_focused.is_none());
}

#[test]
fn startup_creates_a_session_when_the_launch_directory_has_none() {
    let mut app = App::new(None);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    app.handle_event(
        Event::Sessions(vec![Session::new(
            "other",
            "other",
            "/tmp/eix-other-workspace",
        )]),
        &tx,
    );

    assert!(matches!(
        rx.try_recv(),
        Ok(Command::Create {
            worktree: None,
            cwd: None,
            ..
        })
    ));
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
fn timeline_picker_lists_only_user_inputs_and_jumps() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let events = vec![
        SessionEvent::new(
            "s1",
            1,
            EventKind::UserMessage,
            serde_json::json!({"text": "first request"}),
        ),
        SessionEvent::new(
            "s1",
            2,
            EventKind::AssistantMessage,
            serde_json::json!({"text": "first answer", "model": "test"}),
        ),
        SessionEvent::new(
            "s1",
            3,
            EventKind::UserMessage,
            serde_json::json!({"text": "second request"}),
        ),
    ];
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("s1", "timeline", "/tmp"),
        events,
    ));
    app.focused = 0;
    let _ = render_text(&mut app, 80, 20);
    let line = app.views[0]
        .user_lines
        .iter()
        .find(|(seq, _)| *seq == 3)
        .map(|(_, line)| *line)
        .expect("user line");

    app.open_picker(PickerKind::Timeline, &tx);
    let picker = app.picker.as_ref().expect("timeline picker");
    assert_eq!(picker.kind, PickerKind::Timeline);
    let values: Vec<&str> = picker
        .items
        .iter()
        .map(|item| item.value.as_str())
        .collect();
    assert_eq!(values, ["3", "1"]);
    assert_eq!(picker.selected, 0);
    assert!(picker.items[0].label.contains(':'));
    assert!(picker.items[0]
        .preview
        .as_deref()
        .is_some_and(|preview| preview.contains("second request")));

    app.picker_enter(PickerKind::Timeline, &tx);
    assert!(app.picker.is_none());
    assert!(!app.views[0].follow);
    assert_eq!(app.views[0].scroll, line.saturating_sub(2));
    assert!(app.status.contains("jumped to e3"));
}

#[test]
fn timeline_picker_is_isolated_per_session() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("s1", "one", "/tmp"),
        vec![SessionEvent::new(
            "s1",
            1,
            EventKind::UserMessage,
            serde_json::json!({"text": "first session"}),
        )],
    ));
    app.views.push(SessionView::new(
        Session::new("s2", "two", "/tmp"),
        vec![
            SessionEvent::new(
                "s2",
                1,
                EventKind::UserMessage,
                serde_json::json!({"text": "second session A"}),
            ),
            SessionEvent::new(
                "s2",
                2,
                EventKind::UserMessage,
                serde_json::json!({"text": "second session B"}),
            ),
        ],
    ));
    app.focused = 1;

    app.open_picker(PickerKind::Timeline, &tx);
    let picker = app.picker.as_ref().expect("timeline picker");
    let previews: Vec<&str> = picker
        .items
        .iter()
        .filter_map(|item| item.preview.as_deref())
        .collect();
    assert_eq!(previews.len(), 2);
    assert!(previews
        .iter()
        .all(|text| text.starts_with("second session")));
    assert!(previews.iter().all(|text| !text.contains("first session")));
}

#[test]
fn leader_h_opens_the_timeline_picker() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let events = vec![SessionEvent::new(
        "s1",
        1,
        EventKind::UserMessage,
        serde_json::json!({"text": "hello"}),
    )];
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("s1", "timeline", "/tmp"),
        events,
    ));
    app.focused = 0;

    app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
    app.handle_key(KeyEvent::new(KeyCode::Char('h'), KeyModifiers::NONE), &tx);
    let picker = app.picker.as_ref().expect("timeline picker");
    assert_eq!(picker.kind, PickerKind::Timeline);
    assert_eq!(picker.items.len(), 1);
}

#[test]
fn ctrl_g_opens_the_git_window_while_leader_o_opens_sessions() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("s1", "one", "/tmp"),
        Vec::new(),
    ));
    app.focused = 0;

    app.handle_key(
        KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL),
        &tx,
    );
    assert!(
        app.git_changes.enabled,
        "Ctrl-g opens the git window, not the old picker"
    );
    assert!(app.picker.is_none());
    app.toggle_git_changes();

    app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
    app.handle_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::NONE), &tx);
    let picker = app.picker.as_ref().expect("session picker");
    assert_eq!(picker.kind, PickerKind::Sessions);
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
fn focused_pane_border_uses_the_accent_color() {
    let mut app = app_with_panes(&["a", "b"]);
    app.focused = 0;
    let backend = ratatui::backend::TestBackend::new(80, 20);
    let mut terminal = ratatui::Terminal::new(backend).unwrap();
    terminal.draw(|frame| app.draw(frame)).unwrap();
    let buffer = terminal.backend().buffer();
    let left = app.pane_areas[0];
    let right = app.pane_areas[1];
    // The shared edge belongs to the focused left pane; the terminal-edge
    // frame is muted by `soften_outer_border`.
    let focused = &buffer[(left.x + left.width - 1, left.y + 2)];
    let outer = &buffer[(left.x, left.y + 2)];
    let inactive = &buffer[(right.x + right.width - 1, right.y + 2)];

    assert_eq!(
        focused.fg,
        composer_focus(app.theme),
        "shared focused pane border should be brighter"
    );
    assert_eq!(
        focused.symbol(),
        "┊",
        "focused pane border should use the fine dashed line"
    );
    assert_eq!(
        outer.fg,
        composer_outer_border(app.theme),
        "the outer frame should fade into the page"
    );
    assert_eq!(outer.symbol(), "┊");
    let corner = &buffer[(left.x, left.y)];
    assert_eq!(
        corner.fg,
        composer_outer_border(app.theme),
        "the outer corner should fade into the page"
    );
    assert_eq!(corner.symbol(), "╭");
    assert_eq!(
        inactive.fg,
        composer_pane_border(app.theme),
        "inactive pane border should stay muted"
    );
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
        composer_focus(app.theme),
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
    for layout in [PaneLayout::StackHori, PaneLayout::StackVert] {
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

fn app_with_panes(ids: &[&str]) -> App {
    let mut app = App::new(None);
    for id in ids {
        app.views.push(SessionView::new(
            Session::new(*id, format!("session {id}"), "/tmp"),
            Vec::new(),
        ));
    }
    app.connected = true;
    app
}

fn view_order(app: &App) -> Vec<&str> {
    app.views
        .iter()
        .map(|view| view.session.id.as_str())
        .collect()
}

fn type_text(app: &mut App, tx: &UnboundedSender<Command>, text: &str) {
    for ch in text.chars() {
        app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE), tx);
    }
}

#[test]
fn sending_and_status_changes_keep_the_session_order() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["a", "b", "c"]);
    app.focused = 0;

    let submitted = SubmitResult {
        session: app.views[2].session.clone(),
        turn_id: "turn-c".into(),
        queued: false,
    };
    app.submitted(submitted);
    assert_eq!(view_order(&app), vec!["a", "b", "c"]);
    assert_eq!(app.focused, 0);
    assert_eq!(app.focused_session_id().as_deref(), Some("a"));

    let mut idle = app.views[2].session.clone();
    idle.status = SessionStatus::Idle;
    app.notification(
        eix_core::Notification::new("session.updated", serde_json::to_value(idle).unwrap()),
        &tx,
    );
    assert_eq!(view_order(&app), vec!["a", "b", "c"]);
    assert_eq!(app.focused, 0);
}

#[test]
fn session_updates_do_not_replace_the_focused_draft() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["a", "b"]);
    app.focused = 0;
    app.focus = Focus::Input;
    app.input_session = Some("a".to_string());
    app.input.set_text("draft for a");

    let mut ready = app.views[1].session.clone();
    ready.status = SessionStatus::AwaitingApproval;
    app.notification(
        eix_core::Notification::new("session.updated", serde_json::to_value(ready).unwrap()),
        &tx,
    );
    assert_eq!(view_order(&app), vec!["a", "b"]);
    assert_eq!(app.focused_session_id().as_deref(), Some("a"));
    assert_eq!(app.input.text(), "draft for a");

    // The tick-driven draft sync must keep the text attached to pane 1.
    app.tick(&tx);
    assert_eq!(app.focused_session_id().as_deref(), Some("a"));
    assert_eq!(app.input.text(), "draft for a");
}

#[test]
fn jumping_to_a_session_keeps_the_linked_order() {
    let mut app = app_with_panes(&["a", "b", "c", "d"]);
    app.focused = 0;

    assert!(app.jump_to_session("c"));
    assert_eq!(app.focused, 2);
    assert_eq!(app.focused_session_id().as_deref(), Some("c"));
    assert_eq!(view_order(&app), vec!["a", "b", "c", "d"]);

    app.cycle_pane(1);
    assert_eq!(app.focused_session_id().as_deref(), Some("d"));
    app.cycle_pane(1);
    assert_eq!(app.focused_session_id().as_deref(), Some("a"));
    app.cycle_pane(-1);
    assert_eq!(app.focused_session_id().as_deref(), Some("d"));
    assert_eq!(view_order(&app), vec!["a", "b", "c", "d"]);

    assert!(!app.jump_to_session("missing"));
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
        layout: WorkspaceLayout::Hacker,
    });
    assert_eq!(app.layout, PaneLayout::Tabby);

    app.restore_workspace(ActiveWorkspace {
        sessions: Vec::new(),
        focused: None,
        layout: WorkspaceLayout::Horizontal,
    });
    assert_eq!(app.layout, PaneLayout::Horizontal);
}

#[test]
fn new_apps_start_in_the_fibonacci_layout() {
    assert_eq!(App::new(None).layout, PaneLayout::Fibonacci);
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
        PaneLayout::Hacker,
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
    assert!(lines[prompt_top].contains('╭'), "{rendered}");
    assert!(status_bar_row(&rendered).contains("Build ·"), "{rendered}");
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
fn tabs_clipped_by_the_strip_have_no_hit_box() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["a", "b", "c"]);
    app.layout = PaneLayout::Tabby;
    app.focused = 0;
    app.focus_input();
    // Two 15-cell labels plus a separator already fill 31 cells, so the
    // second tab is clipped and the third never starts.
    let _ = render_text(&mut app, 24, 20);
    assert_eq!(
        app.tab_areas
            .iter()
            .map(|(_, index)| *index)
            .collect::<Vec<_>>(),
        vec![0, 1]
    );
    let (rect, _) = app.tab_areas[1];
    assert!(rect.width < 15, "clipped hit box: {rect:?}");

    app.handle_mouse(
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: rect.x + 1,
            row: rect.y,
            modifiers: KeyModifiers::NONE,
        },
        &tx,
    );
    assert_eq!(app.focused, 1);

    // The hidden third tab must not react to a click at its old origin.
    app.handle_mouse(
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 23,
            row: rect.y,
            modifiers: KeyModifiers::NONE,
        },
        &tx,
    );
    assert_eq!(app.focused, 1);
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
fn every_tab_shows_its_session_status_icon() {
    let mut app = app_with_panes(&["a", "b", "c"]);
    app.layout = PaneLayout::Tabby;
    app.focused = 0;
    app.views[1].session.status = SessionStatus::Running;
    app.views[2].session.status = SessionStatus::Error;

    let rendered = render_text(&mut app, 80, 20);
    let tab_row = rendered
        .lines()
        .find(|line| line.contains("session c"))
        .expect("tab strip");
    assert!(tab_row.contains("□ 1 session a"), "{rendered}");
    // A background session's spinner keeps turning in its tab even though
    // another pane owns the transcript.
    let spinner = app.status_icon(SessionStatus::Running);
    assert!(
        tab_row.contains(&format!("{spinner} 2 session b")),
        "{rendered}"
    );
    assert!(tab_row.contains("✗ 3 session c"), "{rendered}");
}

fn line_text(line: &Line<'_>) -> String {
    line.spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect()
}

fn turn_completed(
    session_id: &str,
    error: Option<&str>,
    cancelled: bool,
) -> eix_core::Notification {
    eix_core::Notification::new(
        "turn.completed",
        serde_json::json!({
            "session_id": session_id,
            "turn_id": format!("turn-{session_id}"),
            "cancelled": cancelled,
            "error": error,
        }),
    )
}

#[test]
fn the_status_bar_traces_the_running_turn_and_its_tokens() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("s1", "meter", "/tmp"),
        Vec::new(),
    ));
    app.focused = 0;

    // 200 tokens (a warm-up step), then 1000 (a tool-heavy step).
    for (seq, prompt, completion) in [(2, 150, 50), (3, 700, 300)] {
        app.views[0].events.push(SessionEvent::new(
            "s1",
            seq,
            EventKind::UserMessage,
            serde_json::json!({ "text": "" }),
        ));
        app.views[0].events.push(SessionEvent::new(
            "s1",
            seq + 1,
            EventKind::AssistantMessage,
            serde_json::json!({
                "text": "",
                "model": "test",
                "usage": {"prompt_tokens": prompt, "completion_tokens": completion},
            }),
        ));
    }
    app.tick(&tx);
    let meter = app.status_meter.as_ref().expect("usage produces a meter");
    assert_eq!(meter.tokens, 1_000, "only the trailing turn is counted");
    assert!(
        meter
            .spark
            .chars()
            .all(|c| ('\u{2801}'..='\u{28ff}').contains(&c)),
        "the trace is braille: {:?}",
        meter.spark
    );

    let drawn = render_text(&mut app, 100, 20);
    let bar = status_bar_row(&drawn);
    assert!(bar.contains("1.0k tok"), "{bar}");
}

#[test]
fn the_status_bar_reports_what_the_last_turn_cost() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("s1", "cost", "/tmp"),
        Vec::new(),
    ));
    app.focused = 0;
    app.views[0].events.push(SessionEvent::new(
        "s1",
        1,
        EventKind::UserMessage,
        serde_json::json!({ "text": "hi" }),
    ));
    app.views[0].events.push(SessionEvent::new(
        "s1",
        2,
        EventKind::AssistantMessage,
        serde_json::json!({
            "text": "hello",
            "model": "test",
            "usage": {"prompt_tokens": 600, "completion_tokens": 400},
        }),
    ));
    app.notification(
        eix_core::Notification::new(
            "turn.completed",
            serde_json::json!({
                "session_id": "s1",
                "turn_id": "turn-s1",
                "cancelled": false,
                "error": null,
                "cost": 0.0125,
            }),
        ),
        &tx,
    );

    let drawn = render_text(&mut app, 100, 20);
    let bar = status_bar_row(&drawn);
    assert!(bar.contains("1.0k tok"), "{bar}");
    assert!(bar.contains("$0.0125"), "{bar}");

    // A turn that reports no price leaves the last one visible rather than
    // blanking the column and looking like a reset.
    app.notification(turn_completed("s1", None, false), &tx);
    let bar = status_bar_row(&render_text(&mut app, 100, 20)).to_string();
    assert!(bar.contains("$0.0125"), "{bar}");
}

#[test]
fn a_finished_background_turn_marks_its_session_unread() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["a", "b"]);
    app.focused = 0;

    app.notification(turn_completed("b", None, false), &tx);

    assert!(app.views[1].unread, "background pane should stay marked");
    assert!(!app.views[0].unread, "the focused pane was already seen");
}

#[test]
fn failed_or_cancelled_turns_do_not_mark_unread() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["a", "b"]);
    app.focused = 0;

    app.notification(turn_completed("b", Some("boom"), false), &tx);
    assert!(!app.views[1].unread, "errors use the attention marker");

    app.notification(turn_completed("b", None, true), &tx);
    assert!(!app.views[1].unread, "a cancelled turn is not unread");
}

#[test]
fn a_new_turn_clears_a_stale_finished_hint() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["a", "b"]);
    app.focused = 0;
    app.notification(turn_completed("b", None, false), &tx);
    assert!(app.views[1].unread);

    let mut running = app.views[1].session.clone();
    running.status = SessionStatus::Running;
    app.notification(
        eix_core::Notification::new("session.updated", serde_json::to_value(&running).unwrap()),
        &tx,
    );
    assert!(!app.views[1].unread);
}

#[test]
fn focusing_a_finished_tab_clears_its_unread_hint() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["a", "b"]);
    app.layout = PaneLayout::Tabby;
    app.focused = 0;
    app.notification(turn_completed("b", None, false), &tx);
    assert!(app.views[1].unread);

    app.focus_pane(1);
    // The hint clears when the pane is actually drawn, not on focus alone.
    let _ = render_text(&mut app, 80, 20);
    assert!(!app.views[1].unread);
}

#[test]
fn an_unread_tab_uses_the_success_colour_and_a_dot() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["a", "b"]);
    app.layout = PaneLayout::Tabby;
    app.focused = 0;
    app.notification(turn_completed("b", None, false), &tx);

    let backend = ratatui::backend::TestBackend::new(80, 20);
    let mut terminal = ratatui::Terminal::new(backend).unwrap();
    terminal.draw(|frame| app.draw(frame)).unwrap();
    let buffer = terminal.backend().buffer();

    let row = (0..buffer.area.height)
        .find(|y| row_text(buffer, *y).contains("session b"))
        .expect("tab strip row");
    let text = row_text(buffer, row);
    let start = text.find("session b").expect("tab label") as u16;
    assert!(text.contains("session b•"), "missing unread marker: {text}");
    assert_eq!(
        buffer[(start, row)].fg,
        composer_success(app.theme),
        "unread tab should be green: {text}"
    );
    // The active tab keeps its accent colour and no dot.
    let active = text.find("session a").expect("active tab") as u16;
    assert_eq!(buffer[(active, row)].fg, composer_accent(app.theme));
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

fn row_text(buffer: &ratatui::buffer::Buffer, y: u16) -> String {
    (0..buffer.area.width)
        .map(|x| buffer[(x, y)].symbol())
        .collect()
}

fn render_transcript_at(view: &SessionView, width: usize, tick: u64) -> String {
    let live = view.live();
    transcript::render_with_subagents(
        &view.events,
        live,
        &[],
        &view.folds,
        width,
        Theme::default(),
        tick,
        &view.subagents,
        None,
    )
    .lines
    .iter()
    .map(line_text)
    .collect::<Vec<_>>()
    .join("\n")
}

fn render_transcript(view: &SessionView, width: usize) -> String {
    render_transcript_at(view, width, 0)
}

#[test]
fn transcript_renders_tool_cards() {
    let session = Session::new("s1", "tools", "/tmp");
    let events = vec![
        SessionEvent::new(
            "s1",
            1,
            EventKind::ToolCall,
            serde_json::json!({
                "call_id": "c1",
                "tool": "apply_patch",
                "arguments": {
                    "patchText": "*** Begin Patch\n*** Update File: out.txt\n@@\n-hello\n+hello\n*** End Patch\n",
                },
            }),
        ),
        SessionEvent::new(
            "s1",
            2,
            EventKind::ToolResult,
            serde_json::json!({
                "call_id": "c1",
                "tool": "apply_patch",
                "ok": true,
                "denied": false,
                "output": "applied 1 hunk to out.txt",
            }),
        ),
    ];
    let mut view = SessionView::new(session, events);

    // File writes stay open by default so their diff/content is visible.
    // The status still sits directly below the summary, not right-aligned.
    let expanded = render_transcript(&view, 60);
    let lines: Vec<&str> = expanded.lines().collect();
    let summary_line = lines
        .iter()
        .position(|line| line.contains("apply_patch out.txt"))
        .expect("summary line");
    assert!(!lines[summary_line].contains("ok"), "{expanded}");
    assert_eq!(lines[summary_line + 1].trim(), "● ok", "{expanded}");
    assert!(lines[summary_line + 1].starts_with("     "), "{expanded}");
    assert!(expanded.contains("applied 1 hunk to out.txt"));
    // The raw patch text is not dumped next to the result.
    assert!(!expanded.contains("Begin Patch"), "{expanded}");
    assert!(!expanded.contains("output"), "{expanded}");

    // The explicit fold still collapses it.
    view.folds.insert(FoldId::Event(1), false);
    let collapsed = render_transcript(&view, 60);
    assert!(!collapsed.contains("applied 1 hunk to out.txt"));
}

#[test]
fn apply_patch_cards_open_by_default() {
    let session = Session::new("s1", "tools", "/tmp");
    let events = vec![
        SessionEvent::new(
            "s1",
            1,
            EventKind::ToolCall,
            serde_json::json!({
                "call_id": "c1",
                "tool": "apply_patch",
                "arguments": {
                    "patchText": "*** Begin Patch\n*** Update File: src/one.rs\n*** Update File: src/two.rs\n*** End Patch\n",
                },
            }),
        ),
        SessionEvent::new(
            "s1",
            2,
            EventKind::PatchProposed,
            serde_json::json!({
                "patch_id": "p1",
                "call_id": "c1",
                "tool": "apply_patch",
                "path": "src/one.rs",
                "summary": "apply_patch (2 files)",
                "diff": "--- a/src/one.rs\n+++ b/src/one.rs\n@@ -1 +1 @@\n-old one\n+new one\n--- a/src/two.rs\n+++ b/src/two.rs\n@@ -1 +1 @@\n-old two\n+new two\n",
            }),
        ),
        SessionEvent::new(
            "s1",
            3,
            EventKind::ToolResult,
            serde_json::json!({
                "call_id": "c1",
                "tool": "apply_patch",
                "ok": true,
                "denied": false,
                "output": "applied patch",
            }),
        ),
    ];
    let view = SessionView::new(session, events);
    let rendered = render_transcript(&view, 80);
    assert!(rendered.contains("new one"), "{rendered}");
    assert!(rendered.contains("new two"), "{rendered}");
    assert!(rendered.contains("── src/one.rs"), "{rendered}");
    assert!(rendered.contains("── src/two.rs"), "{rendered}");
    // The raw patch arguments are not dumped next to the diff.
    assert!(!rendered.contains("patchText"), "{rendered}");
}

#[test]
fn auto_applied_write_renders_its_diff() {
    let session = Session::new("s1", "tools", "/tmp");
    let events = vec![
        SessionEvent::new(
            "s1",
            1,
            EventKind::ToolCall,
            serde_json::json!({
                "call_id": "c1",
                "tool": "apply_patch",
                "arguments": {"path": "out.txt", "content": "new line\n"},
            }),
        ),
        SessionEvent::new(
            "s1",
            2,
            EventKind::PatchApplied,
            serde_json::json!({
                "patch_id": "p1",
                "call_id": "c1",
                "path": "out.txt",
                "applied": true,
                "conflict": false,
                "diff": "--- a/out.txt\n+++ b/out.txt\n@@ -1 +1 @@\n-old line\n+new line\n",
            }),
        ),
        SessionEvent::new(
            "s1",
            3,
            EventKind::ToolResult,
            serde_json::json!({
                "call_id": "c1",
                "tool": "apply_patch",
                "ok": true,
                "denied": false,
                "output": "wrote 9 bytes to out.txt",
            }),
        ),
    ];
    let view = SessionView::new(session, events);
    let rendered = render_transcript(&view, 80);
    assert!(rendered.contains("old line"), "{rendered}");
    assert!(rendered.contains("new line"), "{rendered}");
    assert!(rendered.contains("── out.txt"), "{rendered}");
    assert!(rendered.contains('│'), "{rendered}");
}

#[test]
fn applied_patch_diff_replaces_the_staged_preview() {
    let session = Session::new("s1", "tools", "/tmp");
    let events = vec![
        SessionEvent::new(
            "s1",
            1,
            EventKind::ToolCall,
            serde_json::json!({
                "call_id": "c1",
                "tool": "apply_patch",
                "arguments": {"path": "out.rs", "content": "fn raw(){}\n"},
            }),
        ),
        SessionEvent::new(
            "s1",
            2,
            EventKind::PatchProposed,
            serde_json::json!({
                "patch_id": "p1",
                "call_id": "c1",
                "tool": "apply_patch",
                "path": "out.rs",
                "summary": "write out.rs",
                "diff": "--- a/out.rs\n+++ b/out.rs\n@@ -1 +1 @@\n-fn old(){}\n+fn raw(){}\n",
            }),
        ),
        SessionEvent::new(
            "s1",
            3,
            EventKind::PatchApplied,
            serde_json::json!({
                "patch_id": "p1",
                "call_id": "c1",
                "path": "out.rs",
                "applied": true,
                "conflict": false,
                "diff": "--- a/out.rs\n+++ b/out.rs\n@@ -1 +1,3 @@\n-fn old(){}\n+fn raw() {}\n+\n+// formatted\n",
            }),
        ),
        SessionEvent::new(
            "s1",
            4,
            EventKind::ToolResult,
            serde_json::json!({
                "call_id": "c1",
                "tool": "apply_patch",
                "ok": true,
                "denied": false,
                "output": "wrote out.rs",
            }),
        ),
    ];
    let view = SessionView::new(session, events);
    let rendered = render_transcript(&view, 80);
    // The applied event carries the final, formatted bytes; the staged
    // preview must not keep showing the pre-format content.
    assert!(rendered.contains("// formatted"), "{rendered}");
    assert!(!rendered.contains("+fn raw(){}"), "{rendered}");
}

fn parent_spawn_events() -> Vec<SessionEvent> {
    vec![SessionEvent::new(
        "parent",
        1,
        EventKind::ToolCall,
        serde_json::json!({
            "call_id": "call-1",
            "tool": "spawn_agent",
            "arguments": {"name": "scout", "prompt": "inspect the parser"},
        }),
    )]
}

#[test]
fn subagent_card_has_a_fixed_live_window_and_folds() {
    let session = Session::new("parent", "parent", "/tmp");
    let mut view = SessionView::new(session, parent_spawn_events());
    view.upsert_subagent("child-1".into(), "call-1".into(), "parent/scout-1".into());
    view.push_subagent_event(
        "child-1",
        SessionEvent::new(
            "child-1",
            1,
            EventKind::UserMessage,
            serde_json::json!({"text": "inspect the parser"}),
        ),
    );
    view.push_subagent_event(
        "child-1",
        SessionEvent::new(
            "child-1",
            2,
            EventKind::ToolCall,
            serde_json::json!({
                "call_id": "c2",
                "tool": "exec_command",
                "arguments": {"cmd": "cat src/parser.rs"},
            }),
        ),
    );
    view.push_subagent_event(
        "child-1",
        SessionEvent::new(
            "child-1",
            3,
            EventKind::ToolResult,
            serde_json::json!({
                "call_id": "c2",
                "tool": "exec_command",
                "ok": true,
                "denied": false,
                "output": "fn parse() {}",
            }),
        ),
    );

    let rendered = render_transcript(&view, 60);
    assert!(
        rendered.contains("↳ parent/scout-1 · running"),
        "{rendered}"
    );
    assert!(rendered.contains("▶ inspect the parser"), "{rendered}");
    assert!(rendered.contains("▤ $ cat src/parser.rs"), "{rendered}");
    assert!(
        rendered.contains("✓ exec_command: fn parse() {}"),
        "{rendered}"
    );
    // Five fixed rows between the window borders.
    assert_eq!(rendered.matches("│ ").count(), 5, "{rendered}");
    assert!(
        rendered.contains('╭') && rendered.contains('╰'),
        "{rendered}"
    );

    view.folds.insert(FoldId::Event(1), false);
    let folded = render_transcript(&view, 60);
    assert!(folded.contains("↳ parent/scout-1 · running"), "{folded}");
    assert!(!folded.contains("read src/parser.rs"), "{folded}");
    assert!(!folded.contains('╭'), "{folded}");
}

#[test]
fn completed_subagent_shows_only_its_result() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("parent", "parent", "/tmp"),
        parent_spawn_events(),
    ));
    app.handle_event(
        Event::Notification(eix_core::Notification::new(
            "agent.spawned",
            serde_json::json!({
                "session_id": "parent",
                "agent_id": "child-1",
                "call_id": "call-1",
                "name": "parent/scout-1",
            }),
        )),
        &tx,
    );
    app.handle_event(
        Event::Notification(eix_core::Notification::new(
            "session.event",
            serde_json::to_value(SessionEvent::new(
                "child-1",
                1,
                EventKind::ToolCall,
                serde_json::json!({
                    "call_id": "c2",
                    "tool": "exec_command",
                    "arguments": {"cmd": "cat src/parser.rs"},
                }),
            ))
            .unwrap(),
        )),
        &tx,
    );
    let running = render_transcript(&app.views[0], 60);
    assert!(running.contains("▤ $ cat src/parser.rs"), "{running}");

    app.handle_event(
        Event::Notification(eix_core::Notification::new(
            "agent.completed",
            serde_json::json!({
                "session_id": "parent",
                "agent_id": "child-1",
                "call_id": "call-1",
                "name": "parent/scout-1",
                "ok": true,
                "result": "the parser is fine",
            }),
        )),
        &tx,
    );
    let done = render_transcript(&app.views[0], 60);
    assert!(done.contains("↳ parent/scout-1 · done"), "{done}");
    assert!(done.contains("the parser is fine"), "{done}");
    assert!(!done.contains("read src/parser.rs"), "{done}");
    assert!(!done.contains('╭'), "{done}");
}

#[test]
fn failed_subagent_shows_only_the_error() {
    let session = Session::new("parent", "parent", "/tmp");
    let mut view = SessionView::new(session, parent_spawn_events());
    view.upsert_subagent("child-1".into(), "call-1".into(), "parent/scout-1".into());
    view.push_subagent_event(
        "child-1",
        SessionEvent::new(
            "child-1",
            1,
            EventKind::ToolCall,
            serde_json::json!({
                "call_id": "c2",
                "tool": "exec_command",
                "arguments": {"cmd": "cat src/parser.rs"},
            }),
        ),
    );
    view.complete_subagent(
        "child-1",
        "call-1",
        "parent/scout-1",
        false,
        None,
        Some("provider exploded".into()),
    );

    let rendered = render_transcript(&view, 60);
    assert!(rendered.contains("↳ parent/scout-1 · failed"), "{rendered}");
    assert!(rendered.contains("provider exploded"), "{rendered}");
    assert!(!rendered.contains("read src/parser.rs"), "{rendered}");
    assert!(!rendered.contains('╭'), "{rendered}");
}

#[test]
fn subagent_card_shows_streamed_thinking() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("parent", "parent", "/tmp"),
        parent_spawn_events(),
    ));
    app.handle_event(
        Event::Notification(eix_core::Notification::new(
            "agent.spawned",
            serde_json::json!({
                "session_id": "parent",
                "agent_id": "child-1",
                "call_id": "call-1",
                "name": "parent/scout-1",
            }),
        )),
        &tx,
    );
    // The child has no pane of its own; its reasoning deltas still belong in
    // the parent's card.
    for (method, delta) in [
        ("reasoning.delta", "reading the parser, "),
        ("reasoning.delta", "then the lexer"),
        ("message.delta", "partial answer"),
    ] {
        app.handle_event(
            Event::Notification(eix_core::Notification::new(
                method,
                serde_json::json!({
                    "session_id": "child-1",
                    "turn_id": "t1",
                    "delta": delta,
                }),
            )),
            &tx,
        );
    }
    let running = render_transcript(&app.views[0], 60);
    assert!(
        running.contains(&format!(
            "{} Thinking…",
            crate::tui::transcript::THINKING_ICON
        )),
        "{running}"
    );
    assert!(running.contains("reading the parser,"), "{running}");
    assert!(running.contains("then the lexer"), "{running}");
    // Answer text is not mirrored live; it arrives with the stored event.
    assert!(!running.contains("partial answer"), "{running}");
    assert_eq!(running.matches("│ ").count(), 5, "{running}");

    // The stored message carries the same reasoning, so the live copy goes
    // away instead of showing up twice.
    app.handle_event(
        Event::Notification(eix_core::Notification::new(
            "session.event",
            serde_json::to_value(SessionEvent::new(
                "child-1",
                1,
                EventKind::AssistantMessage,
                serde_json::json!({
                    "text": "done",
                    "model": "mock",
                    "reasoning": "reading the parser, then the lexer",
                }),
            ))
            .unwrap(),
        )),
        &tx,
    );
    let stored = render_transcript(&app.views[0], 60);
    assert!(
        !stored.contains(&format!(
            "{} Thinking…",
            crate::tui::transcript::THINKING_ICON
        )),
        "{stored}"
    );
    assert!(
        stored.contains(&format!(
            "{} reading the parser, then the lexer",
            crate::tui::transcript::THINKING_ICON
        )),
        "{stored}"
    );
}

#[test]
fn subagent_thinking_keeps_only_the_visible_tail() {
    let session = Session::new("parent", "parent", "/tmp");
    let mut view = SessionView::new(session, parent_spawn_events());
    view.upsert_subagent("child-1".into(), "call-1".into(), "parent/scout-1".into());

    let mut long = String::from("first thought\n");
    for _ in 0..80 {
        long.push_str("middle filler line\n");
    }
    long.push_str("newest thought");
    view.push_subagent_delta("child-1", "t1", true, &long);

    let rendered = render_transcript(&view, 60);
    assert!(rendered.contains("newest thought"), "{rendered}");
    assert!(!rendered.contains("first thought"), "{rendered}");
    assert!(rendered.contains('…'), "{rendered}");
    assert_eq!(rendered.matches("│ ").count(), 5, "{rendered}");

    // Short multi-line thinking fits whole; the first line is not mistaken for
    // a truncated head.
    let mut short = SessionView::new(
        Session::new("parent", "parent", "/tmp"),
        parent_spawn_events(),
    );
    short.upsert_subagent("child-1".into(), "call-1".into(), "parent/scout-1".into());
    short.push_subagent_delta("child-1", "t1", true, "first line\nsecond line");
    let rendered = render_transcript(&short, 60);
    assert!(rendered.contains("first line"), "{rendered}");
    assert!(rendered.contains("second line"), "{rendered}");

    // A new turn starts with a clean buffer, and a retry drops the partial
    // buffer so the re-streamed thinking does not double up.
    view.push_subagent_delta("child-1", "t2", true, "second turn");
    assert_eq!(view.subagents["child-1"].reasoning, "second turn");
    view.clear_subagent_reasoning("child-1", "t2");
    assert!(view.subagents["child-1"].reasoning.is_empty());
}

#[test]
fn subagents_command_opens_the_live_child_picker() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["parent"]);
    app.views[0].upsert_subagent("child-1".into(), "call-1".into(), "parent/review-2".into());
    app.views[0].upsert_subagent("child-2".into(), "call-2".into(), "parent/scout-1".into());

    assert!(app.handle_prompt_command("/subagents", &tx));
    assert_eq!(
        app.picker.as_ref().map(|picker| picker.kind),
        Some(PickerKind::SubagentActivity)
    );
    let filtered = app.picker_filtered();
    let names: Vec<String> = filtered
        .iter()
        .map(|&index| app.views[0].subagents_sorted()[index].1.name.clone())
        .collect();
    assert_eq!(names, ["parent/review-2", "parent/scout-1"]);

    // The query matches names, ids, status and call ids.
    app.picker.as_mut().expect("picker").query = "scout".into();
    let filtered = app.picker_filtered();
    assert_eq!(filtered.len(), 1);
    assert_eq!(
        app.views[0].subagents_sorted()[filtered[0]].1.name,
        "parent/scout-1"
    );

    app.picker.as_mut().expect("picker").query = "failed".into();
    assert!(app.picker_filtered().is_empty());
}

#[test]
fn subagents_only_open_through_the_command() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["parent"]);
    app.focus = Focus::Transcript;
    app.views[0].upsert_subagent("child-1".into(), "call-1".into(), "parent/scout-1".into());

    // Subagents is low-frequency: no leader chord, only /subagents.
    for ch in ['p', 'i'] {
        app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
        app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE), &tx);
        assert!(app.picker.is_none(), "leader+{ch} should stay free");
        assert!(!app.pending_leader, "leader+{ch} should clear the prefix");
    }
}

#[test]
fn subagents_without_children_falls_back_to_the_limit_picker() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["parent"]);

    assert!(app.handle_prompt_command("/subagents", &tx));
    assert_eq!(
        app.picker.as_ref().map(|picker| picker.kind),
        Some(PickerKind::Subagents)
    );
    app.picker = None;

    // The explicit spelling still opens the limit picker even with children.
    app.views[0].upsert_subagent("child-1".into(), "call-1".into(), "parent/scout-1".into());
    assert!(app.handle_prompt_command("/subagents limit", &tx));
    assert_eq!(
        app.picker.as_ref().map(|picker| picker.kind),
        Some(PickerKind::Subagents)
    );
}

#[test]
fn subagent_picker_previews_live_activity() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["parent"]);
    let view = &mut app.views[0];
    view.upsert_subagent("child-1".into(), "call-1".into(), "parent/scout-1".into());
    view.push_subagent_event(
        "child-1",
        SessionEvent::new(
            "child-1",
            1,
            EventKind::ToolCall,
            serde_json::json!({
                "call_id": "c1",
                "tool": "exec_command",
                "arguments": {"cmd": "cargo test"},
            }),
        ),
    );
    view.push_subagent_event(
        "child-1",
        SessionEvent::new(
            "child-1",
            2,
            EventKind::ToolResult,
            serde_json::json!({
                "call_id": "c1",
                "tool": "exec_command",
                "ok": true,
                "denied": false,
                "output": "all good",
            }),
        ),
    );
    view.push_subagent_event(
        "child-1",
        SessionEvent::new(
            "child-1",
            3,
            EventKind::Error,
            serde_json::json!({"message": "parser exploded"}),
        ),
    );
    view.push_subagent_delta("child-1", "t1", true, "checking the parser");
    view.push_subagent_delta("child-1", "t1", false, "partial answer");

    app.open_picker(PickerKind::SubagentActivity, &tx);
    let rendered = render_text(&mut app, 100, 30);
    assert!(rendered.contains("subagents — live activity"), "{rendered}");
    assert!(rendered.contains("live activity"), "{rendered}");
    assert!(rendered.contains("cargo test"), "{rendered}");
    assert!(rendered.contains("parser exploded"), "{rendered}");
    assert!(rendered.contains("checking the parser"), "{rendered}");
    assert!(rendered.contains("✎ Answer…"), "{rendered}");
    assert!(rendered.contains("partial answer"), "{rendered}");

    // The preview is keyed by the live revision, so later child activity
    // replaces the cached text instead of freezing the first frame.
    app.views[0].push_subagent_event(
        "child-1",
        SessionEvent::new(
            "child-1",
            4,
            EventKind::ToolCall,
            serde_json::json!({
                "call_id": "c2",
                "tool": "exec_command",
                "arguments": {"cmd": "rg TODO src"},
            }),
        ),
    );
    let rendered = render_text(&mut app, 100, 30);
    assert!(rendered.contains("rg TODO"), "{rendered}");
}

#[test]
fn subagent_picker_keeps_the_list_narrow_and_the_preview_wide() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["parent"]);
    app.views[0].upsert_subagent("child-1".into(), "call-1".into(), "parent/review-2".into());
    app.views[0].push_subagent_event(
        "child-1",
        SessionEvent::new(
            "child-1",
            1,
            EventKind::ToolCall,
            serde_json::json!({
                "call_id": "c1",
                "tool": "exec_command",
                "arguments": {"cmd": "rg 0123456789012345678901 src"},
            }),
        ),
    );
    app.open_picker(PickerKind::SubagentActivity, &tx);
    let rendered = render_text(&mut app, 100, 30);
    // The preview owns most of the dialog, so the command stays on one line;
    // the old 42% pane wrapped it.
    assert!(
        rendered.contains("rg 0123456789012345678901 src"),
        "{rendered}"
    );
    // The narrow list still shows the whole child name and its status.
    assert!(rendered.contains("parent/review-2"), "{rendered}");
    assert!(rendered.contains("running"), "{rendered}");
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
fn running_command_with_pending_approval_stays_expanded() {
    let session = Session::new("s1", "tools", "/workspace");
    let events = vec![
        SessionEvent::new(
            "s1",
            1,
            EventKind::ToolCall,
            serde_json::json!({
                "call_id": "c1",
                "tool": "exec_command",
                "arguments": {"cmd": "rm -rf build", "cwd": "/workspace"},
            }),
        ),
        SessionEvent::new(
            "s1",
            2,
            EventKind::ApprovalRequired,
            serde_json::json!({
                "approval_id": "a1",
                "call_id": "c1",
                "tool": "exec_command",
                "summary": "exec_command: rm -rf build",
                "arguments": {"cmd": "rm -rf build", "cwd": "/workspace"},
            }),
        ),
    ];
    let view = SessionView::new(session, events);
    let rendered = render_transcript(&view, 60);
    assert!(rendered.contains("approval required"), "{rendered}");
    assert!(rendered.contains("cwd: /workspace"), "{rendered}");
}

#[test]
fn completed_command_result_stays_open_briefly_then_collapses() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("s1", "tools", "/tmp"),
        vec![SessionEvent::new(
            "s1",
            1,
            EventKind::ToolCall,
            serde_json::json!({
                "call_id": "c1",
                "tool": "exec_command",
                "arguments": {"cmd": "echo hi"},
            }),
        )],
    ));

    app.handle_event(
        Event::Notification(eix_core::Notification::new(
            "session.event",
            serde_json::to_value(SessionEvent::new(
                "s1",
                2,
                EventKind::ToolResult,
                serde_json::json!({
                    "call_id": "c1",
                    "tool": "exec_command",
                    "ok": true,
                    "denied": false,
                    "output": "hi there",
                }),
            ))
            .expect("event json"),
        )),
        &tx,
    );

    // The result is expanded as soon as it lands, without a click.
    let open = render_transcript(&app.views[0], 60);
    assert!(open.contains("hi there"), "{open}");
    assert_eq!(
        app.views[0].folds.get(&FoldId::Event(1)),
        Some(&true),
        "the result card should be open"
    );

    // The next tick after the linger closes it again.
    app.views[0]
        .auto_collapse
        .insert(FoldId::Event(1), Instant::now());
    app.tick(&tx);
    let closed = render_transcript(&app.views[0], 60);
    assert!(!closed.contains("hi there"), "{closed}");
    assert!(closed.contains("echo hi"), "{closed}");
    assert_eq!(app.views[0].folds.get(&FoldId::Event(1)), None);
}

#[test]
fn expanded_command_omits_redundant_labels_and_gutter() {
    let session = Session::new("s1", "tools", "/tmp");
    let events = vec![
        SessionEvent::new(
            "s1",
            1,
            EventKind::ToolCall,
            serde_json::json!({
                "call_id": "c1",
                "tool": "exec_command",
                "arguments": {"command": "echo hi"},
            }),
        ),
        SessionEvent::new(
            "s1",
            2,
            EventKind::ToolResult,
            serde_json::json!({
                "call_id": "c1",
                "tool": "exec_command",
                "ok": true,
                "denied": false,
                "output": "hi",
            }),
        ),
    ];
    let mut view = SessionView::new(session, events);
    view.folds.insert(FoldId::Event(1), true);
    let expanded = render_transcript(&view, 60);

    // The header already shows `$ echo hi`; the body is only the output.
    assert!(!expanded.contains("input"), "{expanded}");
    assert!(!expanded.contains("output"), "{expanded}");
    assert!(!expanded.contains('│'), "{expanded}");
    let output = expanded
        .lines()
        .find(|line| line.trim() == "hi")
        .expect("command output line");
    assert_eq!(output, "    hi");
}

#[test]
fn long_command_wraps_in_header_without_repeating_in_body() {
    let session = Session::new("s1", "tools", "/tmp");
    let command = format!("echo {}", "x".repeat(120));
    let events = vec![
        SessionEvent::new(
            "s1",
            1,
            EventKind::ToolCall,
            serde_json::json!({
                "call_id": "c1",
                "tool": "exec_command",
                "arguments": {"command": command, "cwd": "/tmp"},
            }),
        ),
        SessionEvent::new(
            "s1",
            2,
            EventKind::ToolResult,
            serde_json::json!({
                "call_id": "c1",
                "tool": "exec_command",
                "ok": true,
                "denied": false,
                "output": "done",
            }),
        ),
    ];
    let mut view = SessionView::new(session, events);
    view.folds.insert(FoldId::Event(1), true);
    let expanded = render_transcript(&view, 60);
    let lines: Vec<&str> = expanded.lines().collect();

    // The command is no longer elided and its status sits on the line
    // below the wrapped command instead of at the right edge.
    assert!(lines[0].contains("$ echo"), "{expanded}");
    assert!(!lines[0].contains("ok"), "{expanded}");
    assert!(!expanded.contains('…'), "{expanded}");
    let status_line = lines
        .iter()
        .position(|line| line.trim() == "● ok")
        .expect("status line");
    assert!(status_line > 0, "{expanded}");
    assert!(
        lines[status_line - 1].starts_with("     ") && lines[status_line - 1].contains('x'),
        "{expanded}"
    );
    // The command wraps onto continuation lines aligned under the summary.
    assert!(
        lines
            .iter()
            .any(|line| line.starts_with("     ") && line.contains('x')),
        "{expanded}"
    );
    // No truncated header plus a full repeated command line in the body.
    assert_eq!(expanded.matches("$ echo").count(), 1, "{expanded}");
    assert!(
        !lines.iter().any(|line| line.starts_with("    $ ")),
        "{expanded}"
    );
    // Every byte of the command is shown exactly once.
    assert_eq!(expanded.matches('x').count(), 120, "{expanded}");
}

#[test]
fn transcript_renders_chat_turns_and_thinking() {
    let session = Session::new("s1", "chat", "/tmp");
    let events = vec![
        SessionEvent::new(
            "s1",
            1,
            EventKind::UserMessage,
            serde_json::json!({"text": "hi there"}),
        ),
        SessionEvent::new(
            "s1",
            2,
            EventKind::AssistantMessage,
            serde_json::json!({
                "text": "hello",
                "model": "m",
                "reasoning": "pondering",
                "cancelled": false,
            }),
        ),
    ];
    let view = SessionView::new(session, events);
    let rendered = render_transcript(&view, 40);
    // No role prefixes; user turns sit right and agent turns sit left.
    assert!(!rendered.contains("you>"));
    assert!(!rendered.contains("eix>"));
    let lines: Vec<&str> = rendered.lines().collect();
    let user = lines.iter().find(|line| line.contains("hi there")).unwrap();
    assert!(
        user.starts_with(' ') && user.contains("│ hi there │"),
        "user turn should be a right-aligned bubble: {user:?}"
    );
    assert!(lines
        .iter()
        .any(|line| line.contains(crate::tui::transcript::THINKING_ICON)
            && line.contains("Thinking")));
    // Stored thinking is collapsed by default.
    assert!(!rendered.contains("pondering"));
    let mut view = view;
    view.folds.insert(FoldId::Event(2), true);
    assert!(render_transcript(&view, 40).contains("pondering"));
}

#[test]
fn user_messages_render_in_a_bubble() {
    let session = Session::new("s1", "chat", "/tmp");
    let events = vec![SessionEvent::new(
        "s1",
        1,
        EventKind::UserMessage,
        serde_json::json!({"text": "hi there"}),
    )];
    let view = SessionView::new(session, events);
    let rendered = render_transcript(&view, 40);
    let lines: Vec<&str> = rendered.lines().collect();
    assert_eq!(lines.len(), 3, "{rendered}");
    assert!(rendered.contains("╭"), "{rendered}");
    assert!(rendered.contains("│ hi there │"), "{rendered}");
    assert!(rendered.contains("╰"), "{rendered}");
    assert!(
        lines.iter().all(|line| UnicodeWidthStr::width(*line) == 38),
        "{rendered:?}"
    );
    assert!(!rendered.contains("you>"), "{rendered}");
    assert!(!rendered.contains("eix>"), "{rendered}");
}

#[test]
fn transcript_marks_context_events() {
    let session = Session::new("s1", "ctx", "/tmp");
    let events = vec![
        SessionEvent::new(
            "s1",
            1,
            EventKind::UserMessage,
            serde_json::json!({ "text": "old question" }),
        ),
        SessionEvent::new(
            "s1",
            2,
            EventKind::ContextCompacted,
            serde_json::json!({
                "from_seq": 1,
                "to_seq": 1,
                "messages": 1,
                "tokens": 10,
                // Stored summaries carry the instruction addressed to the next
                // model; the transcript must show only the summary itself.
                "summary": format!(
                    "{}\n\n## Objective\n- ship the checkpoint",
                    eix_core::event::COMPACTION_PREFIX
                ),
            }),
        ),
        SessionEvent::new("s1", 3, EventKind::ContextCleared, serde_json::json!({})),
    ];
    let view = SessionView::new(session, events);
    let rendered = render_transcript(&view, 60);
    assert!(rendered.contains("context compacted"));
    assert!(
        !rendered.contains("message(s)"),
        "the note no longer counts messages: {rendered}"
    );
    assert!(rendered.contains("Objective"));
    assert!(rendered.contains("ship the checkpoint"));
    assert!(
        !rendered.contains("Another model started"),
        "the instruction prefix is not part of the summary: {rendered}"
    );
    assert!(rendered.contains("context cleared"));
    // A legacy context-cleared event stays visible in the transcript.
    assert!(rendered.contains("old question"));
}

#[test]
fn clear_resets_the_session_in_place() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let session = Session::new("s1", "ctx", "/tmp");
    let events = vec![SessionEvent::new(
        "s1",
        1,
        EventKind::UserMessage,
        serde_json::json!({ "text": "old question" }),
    )];
    let mut app = App::new(None);
    app.views.push(SessionView::new(session, events));
    app.focused = 0;
    app.views[0].history_has_more = true;
    app.views[0].scroll = 4;
    app.views[0].follow = false;
    render_text(&mut app, 60, 12);
    assert!(app.views[0].history_cache.is_some());

    app.handle_event(
        Event::Reset {
            session_id: "s1".into(),
        },
        &tx,
    );

    let view = &app.views[0];
    assert!(view.events.is_empty());
    assert!(view.history_cache.is_none());
    assert!(!view.history_has_more);
    assert!(view.tail.lines.is_empty());
    assert_eq!(view.scroll, 0);
    assert!(view.follow);
    assert!(view.text_lines.is_empty());
    assert_eq!(app.status, "session cleared · history and memory removed");
}

#[test]
fn automatic_compaction_shows_the_summary_it_wrote() {
    let session = Session::new("s1", "ctx", "/tmp");
    let events = vec![SessionEvent::new(
        "s1",
        1,
        EventKind::ContextCompacted,
        serde_json::json!({
            "from_seq": 1,
            "to_seq": 1,
            "messages": 1,
            "tokens": 10,
            "summary": "internal rolling summary",
            "rolling": true,
        }),
    )];
    let view = SessionView::new(session, events);
    let rendered = render_transcript(&view, 60);
    assert!(rendered.contains("context compacted"));
    // An automatic compaction shows the text the next model continues from:
    // hiding it left the user unable to tell what had been replaced.
    assert!(rendered.contains("internal rolling summary"));
}

#[test]
fn a_rolling_compaction_replaces_the_summary_it_absorbed() {
    let session = Session::new("s1", "ctx", "/tmp");
    let events = vec![
        SessionEvent::new(
            "s1",
            1,
            EventKind::ContextCompacted,
            serde_json::json!({
                "from_seq": 1,
                "to_seq": 1,
                "messages": 1,
                "tokens": 10,
                "summary": "early notes",
            }),
        ),
        SessionEvent::new(
            "s1",
            2,
            EventKind::ContextCompacted,
            serde_json::json!({
                "from_seq": 1,
                "to_seq": 2,
                "messages": 2,
                "tokens": 20,
                "summary": "later notes, which include the early ones",
                "rolling": true,
            }),
        ),
    ];
    let view = SessionView::new(session, events);
    let rendered = render_transcript(&view, 60);
    // The rolling summary already contains the earlier one; repeating it would
    // print the same state twice, and the newer block is what the model uses.
    assert!(rendered.contains("later notes"));
    assert!(!rendered.contains("early notes"), "{rendered}");
    assert_eq!(rendered.matches("context compacted").count(), 1);
}

#[test]
fn a_compaction_summary_streams_into_the_transcript() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("s1", "ctx", "/tmp"),
        Vec::new(),
    ));
    app.focused = 0;

    // The daemon streams the summary while the summary model writes it, so
    // `/compact` is visible as it happens instead of after several seconds.
    for delta in ["1. Goal: ship the ", "compaction view\n"] {
        app.handle_event(
            Event::Notification(eix_core::Notification::new(
                "context.compacting",
                serde_json::json!({ "session_id": "s1", "delta": delta }),
            )),
            &tx,
        );
    }
    let rendered = render_text(&mut app, 60, 16);
    assert!(rendered.contains("context compacted"), "{rendered}");
    assert!(
        rendered.contains("Goal: ship the compaction view"),
        "{rendered}"
    );
    assert!(
        !app.views[0]
            .tail
            .lines
            .iter()
            .any(|line| line_text(line).contains("...")),
        "a compaction in flight must not show the waiting dots"
    );

    // The stored event takes over from the streamed text.
    app.handle_event(
        Event::Notification(eix_core::Notification::new(
            "session.event",
            serde_json::to_value(SessionEvent::new(
                "s1",
                1,
                EventKind::ContextCompacted,
                serde_json::json!({
                    "from_seq": 1,
                    "to_seq": 1,
                    "messages": 3,
                    "tokens": 30,
                    "summary": "1. Goal: ship the compaction view",
                }),
            ))
            .unwrap(),
        )),
        &tx,
    );
    assert!(app.views[0].compaction.is_none());
    let rendered = render_text(&mut app, 60, 16);
    assert_eq!(
        rendered.matches("context compacted").count(),
        1,
        "the streamed copy is replaced, not appended: {rendered}"
    );
}

#[test]
fn a_failed_compaction_drops_the_streamed_summary() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("s1", "ctx", "/tmp"),
        Vec::new(),
    ));
    app.focused = 0;
    app.handle_event(
        Event::Notification(eix_core::Notification::new(
            "context.compacting",
            serde_json::json!({ "session_id": "s1", "delta": "half a summary" }),
        )),
        &tx,
    );
    assert!(app.views[0].compaction.is_some());

    // A summary that barely shrinks the history is thrown away, so the block
    // must not stay on screen as if it had replaced anything.
    app.handle_event(
        Event::Notification(eix_core::Notification::new(
            "context.compact_skipped",
            serde_json::json!({ "session_id": "s1", "auto": true }),
        )),
        &tx,
    );
    assert!(app.views[0].compaction.is_none());
    let rendered = render_text(&mut app, 60, 16);
    assert!(!rendered.contains("half a summary"), "{rendered}");
}

#[test]
fn a_superseded_summary_does_not_detach_tool_results() {
    let session = Session::new("s1", "ctx", "/tmp");
    let call = |seq: u64, id: &str, cmd: &str| {
        SessionEvent::new(
            "s1",
            seq,
            EventKind::ToolCall,
            serde_json::json!({ "call_id": id, "tool": "exec_command", "arguments": {"cmd": cmd} }),
        )
    };
    let result = |seq: u64, id: &str| {
        SessionEvent::new(
            "s1",
            seq,
            EventKind::ToolResult,
            serde_json::json!({ "call_id": id, "tool": "exec_command", "ok": true, "output": "done" }),
        )
    };
    let events = vec![
        call(1, "c1", "one"),
        SessionEvent::new(
            "s1",
            2,
            EventKind::ContextCompacted,
            serde_json::json!({
                "from_seq": 1, "to_seq": 1, "messages": 1, "tokens": 10,
                "summary": "early notes",
            }),
        ),
        call(3, "c2", "two"),
        SessionEvent::new(
            "s1",
            4,
            EventKind::ContextCompacted,
            serde_json::json!({
                "from_seq": 1, "to_seq": 3, "messages": 2, "tokens": 20,
                "summary": "later notes", "rolling": true,
            }),
        ),
        result(5, "c1"),
        result(6, "c2"),
    ];
    let view = SessionView::new(session, events);
    let rendered = render_transcript(&view, 60);
    // Dropping the absorbed block shifts later slots; a stale call-id index
    // would merge these results into the wrong card (or none at all).
    assert_eq!(rendered.matches("ok").count(), 2, "{rendered}");
    assert!(!rendered.contains("running"), "{rendered}");
}

#[test]
fn transcript_hides_mode_changes() {
    let session = Session::new("s1", "modes", "/tmp");
    let events = vec![
        SessionEvent::new(
            "s1",
            1,
            EventKind::UserMessage,
            serde_json::json!({ "text": "start in plan" }),
        ),
        SessionEvent::new(
            "s1",
            2,
            EventKind::Mode,
            serde_json::json!({
                "from": "plan",
                "to": "build",
                "temporary": false,
            }),
        ),
        SessionEvent::new(
            "s1",
            3,
            EventKind::AssistantMessage,
            serde_json::json!({
                "text": "now building",
                "model": "m",
                "cancelled": false,
            }),
        ),
    ];
    let view = SessionView::new(session, events);
    let rendered = render_transcript(&view, 60);
    assert!(rendered.contains("start in plan"), "{rendered}");
    assert!(rendered.contains("now building"), "{rendered}");
    assert!(!rendered.contains("mode plan"), "{rendered}");
    assert!(!rendered.contains('◆'), "{rendered}");
}

#[test]
fn transcript_cache_refreshes_after_new_events() {
    let session = Session::new("s1", "cache", "/tmp");
    let events = vec![SessionEvent::new(
        "s1",
        1,
        EventKind::UserMessage,
        serde_json::json!({ "text": "first turn" }),
    )];
    let mut app = App::new(None);
    app.views.push(SessionView::new(session, events));
    app.focused = 0;
    assert!(render_text(&mut app, 60, 12).contains("first turn"));

    app.views[0].events.push(SessionEvent::new(
        "s1",
        2,
        EventKind::UserMessage,
        serde_json::json!({ "text": "second turn" }),
    ));
    app.views[0].events_rev += 1;
    assert!(render_text(&mut app, 60, 12).contains("second turn"));
}

#[test]
fn transcript_aligns_user_right_and_agent_left() {
    let session = Session::new("s1", "align", "/tmp");
    let events = vec![
        SessionEvent::new(
            "s1",
            1,
            EventKind::UserMessage,
            serde_json::json!({ "text": "question" }),
        ),
        SessionEvent::new(
            "s1",
            2,
            EventKind::AssistantMessage,
            serde_json::json!({ "text": "answer", "model": "test" }),
        ),
    ];
    let mut app = App::new(None);
    app.views.push(SessionView::new(session, events));
    app.focused = 0;
    render_text(&mut app, 40, 12);

    let lines = &app.views[0].history_cache.as_ref().unwrap().lines;
    let user = lines
        .iter()
        .find(|line| text_line(line).contains("question"))
        .expect("user line");
    let agent = lines
        .iter()
        .find(|line| text_line(line).contains("answer"))
        .expect("agent line");
    let indent = |line: &Line<'static>| {
        let text = text_line(line);
        text.len().saturating_sub(text.trim_start().len())
    };
    assert!(
        indent(user) > indent(agent),
        "user line should sit right of the agent line: {:?} vs {:?}",
        text_line(user),
        text_line(agent)
    );

    let rendered = render_text(&mut app, 40, 20);
    let user_x = rendered
        .lines()
        .find(|line| line.contains("question"))
        .and_then(|line| line.find("question"))
        .expect("rendered user line");
    let agent_x = rendered
        .lines()
        .find(|line| line.contains("answer"))
        .and_then(|line| line.find("answer"))
        .expect("rendered agent line");
    assert!(
        user_x > agent_x,
        "user text should render right of agent text: {rendered}"
    );
}

#[test]
fn live_tail_renders_over_cached_history() {
    let session = Session::new("s1", "cache", "/tmp");
    let events = vec![SessionEvent::new(
        "s1",
        1,
        EventKind::UserMessage,
        serde_json::json!({ "text": "stored history" }),
    )];
    let mut app = App::new(None);
    app.views.push(SessionView::new(session, events));
    app.focused = 0;
    app.views[0].stream = Some(StreamState {
        turn_id: "t1".into(),
        text: "half an answer".into(),
        reasoning: String::new(),
    });
    assert!(render_text(&mut app, 60, 12).contains("half an answer"));

    app.views[0].stream.as_mut().unwrap().text = "full answer".into();
    assert!(render_text(&mut app, 60, 12).contains("full answer"));
}

#[test]
fn cached_history_honors_fold_changes() {
    let session = Session::new("s1", "cache", "/tmp");
    let events = vec![SessionEvent::new(
        "s1",
        2,
        EventKind::AssistantMessage,
        serde_json::json!({
            "text": "answer",
            "model": "test",
            "reasoning": "hidden chain",
        }),
    )];
    let mut app = App::new(None);
    app.views.push(SessionView::new(session, events));
    app.focused = 0;
    let folded = render_text(&mut app, 60, 24);
    assert!(folded.contains("Thinking"));
    assert!(!folded.contains("hidden chain"), "{folded:?}");

    app.views[0].folds.insert(FoldId::Event(2), true);
    let unfolded = render_text(&mut app, 60, 24);
    assert!(unfolded.contains("hidden chain"), "{unfolded:?}");
}

#[test]
fn cached_history_renders_only_the_visible_window() {
    let session = Session::new("s1", "cache", "/tmp");
    let events: Vec<_> = (0..20)
        .map(|index| {
            SessionEvent::new(
                "s1",
                index + 1,
                EventKind::UserMessage,
                serde_json::json!({ "text": format!("turn {index}") }),
            )
        })
        .collect();
    let mut app = App::new(None);
    app.views.push(SessionView::new(session, events));
    app.focused = 0;
    app.views[0].follow = false;
    app.views[0].scroll = 0;
    let top = render_text(&mut app, 60, 12);
    assert!(top.contains("turn 0"), "{top}");
    assert!(!top.contains("turn 19"), "{top}");

    app.views[0].follow = true;
    let bottom = render_text(&mut app, 60, 12);
    assert!(bottom.contains("turn 19"), "{bottom}");
}

#[test]
fn history_page_prepends_older_events_and_keeps_scroll() {
    let session = Session::new("s1", "paged", "/tmp");
    let recent: Vec<_> = (10..20)
        .map(|index| {
            SessionEvent::new(
                "s1",
                index + 1,
                EventKind::UserMessage,
                serde_json::json!({ "text": format!("turn {index}") }),
            )
        })
        .collect();
    let older: Vec<_> = (0..10)
        .map(|index| {
            SessionEvent::new(
                "s1",
                index + 1,
                EventKind::UserMessage,
                serde_json::json!({ "text": format!("turn {index}") }),
            )
        })
        .collect();
    let mut app = App::new(None);
    app.views.push(SessionView::new(session, recent));
    app.focused = 0;
    app.views[0].history_has_more = true;
    render_text(&mut app, 60, 12);

    app.views[0].follow = false;
    app.views[0].scroll = 4;
    app.history_page("s1".into(), older, false);
    assert_eq!(app.views[0].events.len(), 20);
    assert_eq!(app.views[0].events[0].seq, 1);
    assert_eq!(app.views[0].events_rev, 1);

    render_text(&mut app, 60, 12);
    assert!(
        app.views[0].scroll > 4,
        "viewport should move by the prepended line count"
    );
    app.views[0].ensure_text_lines();
    assert!(app.views[0]
        .text_lines
        .iter()
        .any(|line| line.contains("turn 0")));
    assert!(!app.views[0].history_has_more);
    assert!(app.take_history_request().is_none());
}

#[test]
fn history_request_loads_one_page_at_a_time() {
    let session = Session::new("s1", "paged", "/tmp");
    let events: Vec<_> = (0..10)
        .map(|index| {
            SessionEvent::new(
                "s1",
                index + 101,
                EventKind::UserMessage,
                serde_json::json!({ "text": format!("turn {index}") }),
            )
        })
        .collect();
    let mut app = App::new(None);
    app.views.push(SessionView::new(session, events));
    app.focused = 0;
    app.views[0].history_has_more = true;
    app.views[0].follow = false;
    app.views[0].scroll = 0;
    render_text(&mut app, 60, 12);

    let (session_id, before_seq) = app
        .take_history_request()
        .expect("scrolling to the top requests an older page");
    assert_eq!(session_id, "s1");
    assert_eq!(before_seq, 101);
    assert!(app.views[0].history_loading);
    assert!(!app.views[0].history_armed);

    render_text(&mut app, 60, 12);
    assert!(
        app.take_history_request().is_none(),
        "an in-flight page must not be requested twice"
    );

    let older: Vec<_> = (1..=100)
        .map(|seq| {
            SessionEvent::new(
                "s1",
                seq,
                EventKind::UserMessage,
                serde_json::json!({ "text": format!("older {seq}") }),
            )
        })
        .collect();
    app.history_page(session_id, older, false);
    render_text(&mut app, 60, 12);
    assert_eq!(app.views[0].events.len(), 110);
    assert_eq!(app.views[0].events[0].seq, 1);
    assert!(!app.views[0].history_loading);
    assert!(!app.views[0].history_has_more);
    assert!(app.views[0].scroll > 0);
    assert!(app.take_history_request().is_none());
}

#[test]
fn expanded_tool_card_shows_the_full_long_command() {
    let session = Session::new("s1", "tools", "/tmp");
    let command = format!("echo {} ENDMARK", "x".repeat(70));
    let events = vec![SessionEvent::new(
        "s1",
        1,
        EventKind::ToolCall,
        serde_json::json!({
            "call_id": "c1",
            "tool": "exec_command",
            "arguments": {"command": command, "cwd": "/tmp"},
        }),
    )];
    let mut view = SessionView::new(session, events);

    let open = render_transcript(&view, 60);
    assert!(open.contains("ENDMARK"), "{open}");
    assert!(open.contains("cwd: /tmp"), "{open}");

    view.folds.insert(FoldId::Event(1), false);
    let collapsed = render_transcript(&view, 60);
    assert!(!collapsed.contains("ENDMARK"), "{collapsed}");
    assert!(collapsed.contains('…'), "{collapsed}");
}

#[test]
fn transcript_streams_live_thinking_in_a_fixed_window() {
    let session = Session::new("s1", "chat", "/tmp");
    let mut view = SessionView::new(session, Vec::new());
    view.stream = Some(StreamState {
        turn_id: "t1".into(),
        text: String::new(),
        reasoning: "first thought\nsecond thought".into(),
    });
    let short = render_transcript(&view, 40);
    assert!(short.contains("Thinking…"), "{short}");
    assert!(short.contains("first thought"), "{short}");
    assert!(short.contains("second thought"), "{short}");
    assert!(!short.contains('╭') && !short.contains('╰'), "{short}");
    // Twelve fixed timeline rows, each with a rule or node prefix.
    let timeline_rows = short
        .lines()
        .filter(|line| {
            line.chars()
                .nth(4)
                .is_some_and(|cell| matches!(cell, '│' | '◦' | '·' | '▸' | '⋮'))
        })
        .count();
    assert_eq!(timeline_rows, 12, "{short}");
    assert!(short.contains("    ◦ "), "{short}");

    // A long chain of thought keeps the same height and only shows its tail.
    view.stream.as_mut().unwrap().reasoning = (1..=40)
        .map(|line| format!("thought {line}"))
        .collect::<Vec<_>>()
        .join("\n");
    let long = render_transcript(&view, 40);
    assert_eq!(short.lines().count(), long.lines().count(), "{long}");
    assert!(long.contains("    ⋮ "), "{long}");
    assert!(long.contains("thought 40"), "{long}");
    assert!(!long.contains("thought 1\n"), "{long}");
}

#[test]
fn thinking_timeline_nodes_follow_content() {
    let session = Session::new("s1", "chat", "/tmp");
    let mut view = SessionView::new(session, Vec::new());
    view.stream = Some(StreamState {
        turn_id: "t1".into(),
        text: String::new(),
        reasoning: "first thought\n\n## Plan\nmore detail\n\nnext paragraph".into(),
    });
    let rendered = render_transcript(&view, 40);
    assert!(rendered.contains("    ◦ "), "{rendered}");
    assert!(rendered.contains("    ▸ "), "{rendered}");
    assert!(rendered.contains("    · "), "{rendered}");
}

#[test]
fn live_thinking_collapses_once_the_answer_starts() {
    let session = Session::new("s1", "chat", "/tmp");
    let mut view = SessionView::new(session, Vec::new());
    view.stream = Some(StreamState {
        turn_id: "t1".into(),
        text: "the answer".into(),
        reasoning: "thinking out loud".into(),
    });
    let rendered = render_transcript(&view, 40);
    assert!(
        rendered.contains(crate::tui::transcript::THINKING_ICON) && rendered.contains("Thinking"),
        "{rendered}"
    );
    assert!(!rendered.contains("thinking out loud"), "{rendered}");
    assert!(rendered.contains("the answer"), "{rendered}");
}

#[test]
fn waiting_placeholder_cycles_dots_and_yields_to_streamed_text() {
    let session = Session::new("s1", "chat", "/tmp");
    let mut view = SessionView::new(session, Vec::new());
    view.stream = Some(StreamState {
        turn_id: "t1".into(),
        text: String::new(),
        reasoning: String::new(),
    });

    for (tick, dots) in [(0, "."), (1, "."), (2, ".."), (4, "..."), (6, ".")] {
        let rendered = render_transcript_at(&view, 40, tick);
        assert!(
            rendered.lines().any(|line| line.trim() == dots),
            "tick {tick}: {rendered}"
        );
    }

    view.stream.as_mut().unwrap().text = "answer".into();
    let rendered = render_transcript_at(&view, 40, 4);
    assert!(rendered.contains("answer"), "{rendered}");
    assert!(
        !rendered
            .lines()
            .any(|line| matches!(line.trim(), "." | ".." | "...")),
        "{rendered}"
    );

    let stream = view.stream.as_mut().unwrap();
    stream.text.clear();
    stream.reasoning = "thinking".into();
    let rendered = render_transcript_at(&view, 40, 4);
    assert!(rendered.contains("Thinking…"), "{rendered}");
    assert!(
        !rendered
            .lines()
            .any(|line| matches!(line.trim(), "." | ".." | "...")),
        "{rendered}"
    );
}

#[test]
fn running_turn_keeps_dots_after_a_tool_result() {
    let mut session = Session::new("s1", "chat", "/tmp");
    session.status = SessionStatus::Running;
    let events = vec![
        SessionEvent::new(
            "s1",
            1,
            EventKind::ToolCall,
            serde_json::json!({
                "call_id": "c1",
                "tool": "exec_command",
                "arguments": {"command": "cargo test"},
            }),
        ),
        SessionEvent::new(
            "s1",
            2,
            EventKind::ToolResult,
            serde_json::json!({
                "call_id": "c1",
                "tool": "exec_command",
                "ok": true,
                "denied": false,
                "output": "test result: ok",
            }),
        ),
    ];
    let mut view = SessionView::new(session, events);
    // The tool result is stored and the stream was cleared, but the turn is
    // still running until the next step arrives.
    assert!(view.stream.is_none());
    for (tick, dots) in [(0, "."), (2, ".."), (4, "...")] {
        let rendered = render_transcript_at(&view, 60, tick);
        assert!(
            rendered.lines().any(|line| line.trim() == dots),
            "tick {tick}: {rendered}"
        );
    }

    view.session.status = SessionStatus::Idle;
    let rendered = render_transcript_at(&view, 60, 4);
    assert!(
        !rendered
            .lines()
            .any(|line| matches!(line.trim(), "." | ".." | "...")),
        "{rendered}"
    );
}

#[test]
fn reasoning_delta_accumulates_before_the_answer() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("s1", "chat", "/tmp"),
        Vec::new(),
    ));
    for (method, delta) in [("reasoning.delta", "think"), ("message.delta", "answer")] {
        app.handle_event(
            Event::Notification(eix_core::Notification::new(
                method,
                serde_json::json!({
                    "session_id": "s1",
                    "turn_id": "t1",
                    "delta": delta,
                }),
            )),
            &tx,
        );
    }
    let stream = app.views[0].stream.as_ref().expect("stream");
    assert_eq!(stream.reasoning, "think");
    assert_eq!(stream.text, "answer");
}

#[test]
fn retry_notification_clears_the_partial_stream() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("s1", "chat", "/tmp"),
        Vec::new(),
    ));
    app.views[0].stream = Some(StreamState {
        turn_id: "t1".into(),
        text: "partial".into(),
        reasoning: "part".into(),
    });

    app.handle_event(
        Event::Notification(eix_core::Notification::new(
            "turn.retrying",
            serde_json::json!({
                "session_id": "s1",
                "turn_id": "t1",
                "attempt": 2,
                "max_attempts": 6,
                "delay_ms": 500,
                "kind": "rate_limited",
                "reason": "provider returned HTTP 429: rate limited",
            }),
        )),
        &tx,
    );

    assert!(app.views[0].stream.is_none());
    assert!(
        app.status.contains("rate limited · retrying 2/6"),
        "{}",
        app.status
    );
    assert!(app.status.contains("0.5s"), "{}", app.status);
}

#[test]
fn recovery_retry_hides_the_attempt_denominator() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("s1", "chat", "/tmp"),
        Vec::new(),
    ));

    app.handle_event(
        Event::Notification(eix_core::Notification::new(
            "turn.retrying",
            serde_json::json!({
                "session_id": "s1",
                "turn_id": "t1",
                "attempt": 12,
                "max_attempts": 0,
                "delay_ms": 30000,
                "kind": "transient",
                "reason": "upstream stream interrupted",
            }),
        )),
        &tx,
    );

    assert!(
        app.status.contains("upstream error · retrying 12 in 30.0s"),
        "{}",
        app.status
    );
    assert!(!app.status.contains("12/0"), "{}", app.status);
}

#[test]
fn clicking_a_fold_toggles_it() {
    let mut app = App::new(None);
    let session = Session::new("s1", "tools", "/tmp");
    let mut view = SessionView::new(session, Vec::new());
    view.slots = vec![Some(transcript::Fold {
        id: FoldId::Event(1),
        open: false,
    })];
    app.views.push(view);
    app.pane_areas = vec![Rect::new(0, 0, 40, 10)];
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();

    let click = |kind, row| MouseEvent {
        kind,
        column: 3,
        row,
        modifiers: KeyModifiers::NONE,
    };
    let press = MouseEventKind::Down(MouseButton::Left);
    let release = MouseEventKind::Up(MouseButton::Left);
    // The first inner row is the block header. A click toggles on release
    // so the same gesture can also start a drag selection.
    app.handle_mouse(click(press, 1), &tx);
    app.handle_mouse(click(release, 1), &tx);
    assert_eq!(app.views[0].folds.get(&FoldId::Event(1)), Some(&true));
    app.views[0].slots[0] = Some(transcript::Fold {
        id: FoldId::Event(1),
        open: true,
    });
    app.handle_mouse(click(press, 1), &tx);
    app.handle_mouse(click(release, 1), &tx);
    assert_eq!(app.views[0].folds.get(&FoldId::Event(1)), Some(&false));
}

#[test]
fn clicking_a_subagent_card_opens_the_child_session() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    let parent = Session::new("parent", "parent", "/tmp");
    let mut child = Session::new("child-1", "parent/scout-1", "/tmp");
    child.origin = eix_core::SessionOrigin::Agent;
    child.parent_id = Some("parent".into());
    app.sessions = vec![parent.clone(), child.clone()];
    let mut view = SessionView::new(parent, parent_spawn_events());
    view.upsert_subagent("child-1".into(), "call-1".into(), "parent/scout-1".into());
    view.slots = vec![Some(transcript::Fold {
        id: FoldId::Event(1),
        open: true,
    })];
    view.text_lines = vec!["  ● ↳ parent/scout-1 · running".into()];
    app.views.push(view);
    app.pane_areas = vec![Rect::new(0, 0, 60, 10)];

    let mouse = |kind, column, row| MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    };
    app.handle_mouse(mouse(MouseEventKind::Down(MouseButton::Left), 6, 1), &tx);
    app.handle_mouse(mouse(MouseEventKind::Up(MouseButton::Left), 6, 1), &tx);

    assert_eq!(
        app.pending_attach
            .as_ref()
            .map(|pending| pending.session_id.as_str()),
        Some("child-1")
    );
    match rx.try_recv() {
        Ok(Command::Attach(session_id)) => assert_eq!(session_id, "child-1"),
        Ok(_) => panic!("unexpected command"),
        Err(err) => panic!("unexpected command error: {err}"),
    }
}

#[test]
fn subagent_transcript_shows_a_parent_link() {
    let mut app = App::new(None);
    let mut child = Session::new("child-1", "parent/scout-1", "/tmp");
    child.origin = eix_core::SessionOrigin::Agent;
    child.parent_id = Some("parent".into());
    app.views.push(SessionView::new(child, Vec::new()));

    let rendered = render_text(&mut app, 80, 20);
    assert!(
        rendered.contains("← parent agent · click to return"),
        "{rendered}"
    );
}

#[test]
fn clicking_the_parent_link_returns_to_the_parent_agent() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    let parent = Session::new("parent", "parent", "/tmp");
    let mut child = Session::new("child-1", "parent/scout-1", "/tmp");
    child.origin = eix_core::SessionOrigin::Agent;
    child.parent_id = Some("parent".into());
    app.sessions = vec![parent.clone(), child.clone()];
    app.views.push(SessionView::new(parent, Vec::new()));
    let mut child_view = SessionView::new(child, Vec::new());
    child_view.text_lines = vec!["  ← parent agent · click to return".into()];
    app.views.push(child_view);
    app.focused = 1;
    app.pane_areas = vec![Rect::new(0, 0, 30, 10), Rect::new(30, 0, 30, 10)];

    let mouse = |kind, column, row| MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    };
    app.handle_mouse(mouse(MouseEventKind::Down(MouseButton::Left), 40, 1), &tx);
    app.handle_mouse(mouse(MouseEventKind::Up(MouseButton::Left), 40, 1), &tx);

    assert_eq!(app.focused, 0);
    assert_eq!(app.views.len(), 1, "the child pane should close");
    assert_eq!(app.views[0].session.id, "parent");
    assert_eq!(app.status, "parent agent focused");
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
fn dragging_the_transcript_copies_the_selected_cells() {
    let mut app = App::new(None);
    let mut view = SessionView::new(Session::new("s1", "tools", "/tmp"), Vec::new());
    view.text_lines = vec!["hello world".into(), "second line".into()];
    app.views.push(view);
    app.pane_areas = vec![Rect::new(0, 0, 40, 10)];
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();

    let mouse = |kind, column, row| MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    };
    app.handle_mouse(mouse(MouseEventKind::Down(MouseButton::Left), 1, 1), &tx);
    app.handle_mouse(mouse(MouseEventKind::Drag(MouseButton::Left), 6, 1), &tx);
    app.handle_mouse(mouse(MouseEventKind::Up(MouseButton::Left), 6, 1), &tx);

    assert_eq!(app.take_clipboard().as_deref(), Some("hello"));
    assert_eq!(
        app.toasts.last().map(|toast| toast.text.as_str()),
        Some("Copied 5 chars")
    );
    assert!(app.views[0].selection.is_some());

    let rendered = render_text(&mut app, 40, 12);
    let top_right = rendered.lines().nth(1).unwrap_or_default();
    let column = top_right.find("Copied 5 chars").unwrap_or_default();
    assert!(column > 20, "{rendered}");

    // The copied text also seeds the prompt register, so normal-mode `p`
    // pastes it even without a native clipboard helper.
    assert!(app.input.has_register_text());
    app.focus = Focus::Input;
    app.input.enter_normal();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    app.handle_key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::NONE), &tx);
    assert_eq!(app.input.text(), "hello");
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
fn pasting_into_the_command_line_keeps_it_on_one_line() {
    let mut app = App::new(None);
    app.open_cmdline();

    app.handle_paste("/perm build\n/quit");

    assert_eq!(
        app.cmdline.as_ref().map(|cmdline| cmdline.text.as_str()),
        Some("/perm build /quit"),
        "newlines cannot open a second command"
    );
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
fn selection_text_spans_lines_and_respects_wide_glyphs() {
    let lines = vec!["hello world".to_string(), "second line".to_string()];
    let selection = TextSelection {
        anchor: (0, 6),
        cursor: (1, 6),
        dragging: false,
        moved: true,
    };
    assert_eq!(
        selection_text(&lines, &HashMap::new(), &selection),
        "world\nsecond"
    );

    let wide = vec!["你a".to_string()];
    let selection = TextSelection {
        anchor: (0, 0),
        cursor: (0, 2),
        dragging: false,
        moved: true,
    };
    assert_eq!(selection_text(&wide, &HashMap::new(), &selection), "你");
    let selection = TextSelection {
        anchor: (0, 0),
        cursor: (0, 3),
        dragging: false,
        moved: true,
    };
    assert_eq!(selection_text(&wide, &HashMap::new(), &selection), "你a");
}

#[test]
fn selection_copies_display_math_as_latex_once() {
    let lines = vec![
        "before".to_string(),
        "  a + b".to_string(),
        "  ─────".to_string(),
        "    c".to_string(),
        "after".to_string(),
    ];
    let mut copy = HashMap::new();
    for line in 1..=3 {
        copy.insert(line, "\\frac{a+b}{c}".to_string());
    }
    let selection = TextSelection {
        anchor: (0, 0),
        cursor: (4, 5),
        dragging: false,
        moved: true,
    };
    assert_eq!(
        selection_text(&lines, &copy, &selection),
        "before\n\\frac{a+b}{c}\nafter"
    );
}

#[test]
fn selection_highlight_is_reverse_video_and_keeps_text() {
    let mut lines = vec![Line::from("hello world")];
    let selection = TextSelection {
        anchor: (0, 6),
        cursor: (0, 11),
        dragging: false,
        moved: true,
    };
    highlight_selection(&mut lines, &selection);
    assert_eq!(text_line(&lines[0]), "hello world");
    let reversed: String = lines[0]
        .spans
        .iter()
        .filter(|span| span.style.add_modifier.contains(Modifier::REVERSED))
        .map(|span| span.content.as_ref())
        .collect();
    assert_eq!(reversed, "world");
}

#[test]
fn background_attention_is_marked_and_cleared() {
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

    app.handle_event(
        Event::Notification(eix_core::Notification::new(
            "session.attention",
            serde_json::json!({"session_id": "s2", "status": "awaiting_approval"}),
        )),
        &tx,
    );
    // Attention is marked in place; the pane order does not change.
    assert_eq!(app.views[0].session.id, "s1");
    assert_eq!(app.views[1].session.id, "s2");
    assert_eq!(app.views[1].session.status, SessionStatus::AwaitingApproval);
    assert_eq!(app.focused, 0);
    assert!(!app.pane_needs_attention(0));
    assert!(app.pane_needs_attention(1));
    assert_eq!(app.attention_count(), 1);

    app.focus_next_attention();
    assert_eq!(app.focused, 1);
    assert!(!app.pane_needs_attention(1));
    assert_eq!(app.attention_count(), 0);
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
}

#[test]
fn attach_replays_a_pending_approval() {
    let session = Session::new("s1", "tools", "/tmp");
    let approval = SessionEvent::new(
        "s1",
        1,
        EventKind::ApprovalRequired,
        serde_json::json!({
            "approval_id": "a1",
            "call_id": "c1",
            "tool": "apply_patch",
            "summary": "apply_patch out.txt",
            "arguments": {"path": "out.txt", "content": "x"},
            "diff": "--- a/out.txt\n+++ b/out.txt\n@@ -1 +1 @@\n-x\n+y\n",
        }),
    );
    let result = SessionEvent::new(
        "s1",
        2,
        EventKind::ToolResult,
        serde_json::json!({
            "call_id": "c1",
            "tool": "apply_patch",
            "ok": true,
            "denied": false,
            "output": "done",
        }),
    );

    let pending = SessionView::new(session.clone(), vec![approval.clone()]).pending_approval();
    let pending = pending.expect("restored approval");
    assert_eq!(pending.approval_id, "a1");
    assert!(pending
        .diff
        .as_deref()
        .is_some_and(|diff| diff.contains("+y")));

    let resolved = SessionView::new(session, vec![approval, result]).pending_approval();
    assert!(resolved.is_none());
}

#[test]
fn approval_card_shows_the_full_long_command() {
    let command = format!("echo {} ENDMARK", "x".repeat(220));
    let session = Session::new("s1", "tools", "/tmp");
    let event = SessionEvent::new(
        "s1",
        1,
        EventKind::ApprovalRequired,
        serde_json::json!({
            "approval_id": "a1",
            "call_id": "c1",
            "tool": "exec_command",
            "summary": "exec_command: echo (truncated)",
            "arguments": {"command": command, "cwd": "/tmp"},
            "scopes": ["once", "session", "user"],
        }),
    );
    let pending = SessionView::new(session.clone(), vec![event])
        .pending_approval()
        .expect("pending command approval");
    assert_eq!(
        pending.summary,
        format!("$ {command}\nscopes: once, session, user")
    );

    let mut app = App::new(None);
    app.views.push(SessionView::new(session, Vec::new()));
    app.focused = 0;
    app.focus = Focus::Transcript;
    app.approvals.insert("s1".to_string(), pending);

    let rendered = render_text(&mut app, 72, 30);
    assert!(rendered.contains("$ echo"), "{rendered}");
    assert!(rendered.contains("ENDMARK"), "{rendered}");
    assert!(rendered.contains("Approve"), "{rendered}");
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
fn reason_prompt_uses_its_own_dialog_above_the_composer() {
    let (mut app, tx, _rx) = app_with_diff(None);
    app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE), &tx);
    for ch in "这个改动超出范围".chars() {
        app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE), &tx);
    }

    let rendered = render_text(&mut app, 60, 20);
    let lines: Vec<&str> = rendered.lines().collect();
    // Exactly one dialog: the old implementation reused the composer title and
    // the prompt body, which is what produced the overlap/garbling.
    assert_eq!(rendered.matches("deny reason").count(), 1, "{rendered}");
    // The approval card is still fully readable above the editor.
    assert!(rendered.contains("Deny with reason…"), "{rendered}");

    let title = lines
        .iter()
        .position(|line| line.contains("deny reason"))
        .expect("reason dialog");
    let text = lines
        .iter()
        .position(|line| line.contains('这') && line.contains('围'))
        .expect("typed reason");
    assert!(title < text, "{rendered}");
    // The dialog replaces the composer slot: its bottom border is immediately
    // followed by the status bar, with no composer row bleeding through.
    let bottom = lines
        .iter()
        .position(|line| line.contains("Enter denies"))
        .expect("reason dialog footer");
    assert!(bottom > text, "{rendered}");
    let next = lines
        .iter()
        .skip(bottom + 1)
        .find(|line| !line.trim().is_empty())
        .expect("status bar below the reason dialog");
    assert!(
        next.contains("Build"),
        "unexpected row: {next:?}\n{rendered}"
    );
}

#[test]
fn reason_prompt_edits_multibyte_text_and_enter_denies() {
    let (mut app, tx, mut rx) = app_with_diff(None);
    app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE), &tx);
    for ch in "下载太慢".chars() {
        app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE), &tx);
    }
    // Backspace must remove one whole character, not one byte.
    app.handle_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE), &tx);
    // Cursor motion is by character too, so the insert lands before 太.
    app.handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE), &tx);
    app.handle_key(KeyEvent::new(KeyCode::Char('很'), KeyModifiers::NONE), &tx);

    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);

    match rx.try_recv().expect("approval command") {
        Command::Approval {
            session_id,
            approval_id,
            decision,
            reason,
            ..
        } => {
            assert_eq!(session_id, "s1");
            assert_eq!(approval_id, "a1");
            assert_eq!(decision, ApprovalDecision::Deny);
            assert_eq!(reason.as_deref(), Some("下载很太"));
        }
        _ => panic!("expected a denial command"),
    }
    assert!(app.reason_prompt.is_none());
}

#[test]
fn a_stale_leader_prefix_does_not_swallow_the_approval_key() {
    let (mut app, tx, mut rx) = app_with_diff(None);
    // The user tapped the leader just before the card arrived.
    app.pending_leader = true;

    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);

    assert!(!app.pending_leader);
    match rx.try_recv().expect("approval command") {
        Command::Approval { decision, .. } => assert_eq!(decision, ApprovalDecision::Approve),
        _ => panic!("expected an approval command"),
    }
}

#[test]
fn stale_approval_response_reloads_the_live_card() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut session = Session::new("s1", "tools", "/tmp");
    session.status = SessionStatus::AwaitingApproval;
    let live = SessionEvent::new(
        "s1",
        1,
        EventKind::ApprovalRequired,
        serde_json::json!({
            "approval_id": "a2",
            "call_id": "c2",
            "tool": "exec_command",
            "summary": "exec_command: ls",
            "arguments": {"cmd": "ls"},
        }),
    );
    let mut app = App::new(None);
    app.views.push(SessionView::new(session, vec![live]));
    app.focused = 0;
    app.focus = Focus::Transcript;
    // The card still points at the request that was just superseded.
    app.approvals.insert(
        "s1".to_string(),
        PendingApproval {
            kind: PendingKind::Tool,
            approval_id: "a1".to_string(),
            call_id: "c1".to_string(),
            tool: "exec_command".to_string(),
            summary: "$ ls".to_string(),
            diff: None,
            path: None,
            hunks: Vec::new(),
            selected: Vec::new(),
            cursor: 0,
        },
    );

    app.handle_event(
        Event::Approval {
            approval_id: "a1".to_string(),
            accepted: false,
        },
        &tx,
    );

    let pending = app.approvals.get("s1").expect("card reloaded");
    assert_eq!(pending.approval_id, "a2");
    // Enter now answers the live request instead of resending the dead id.
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    match rx.try_recv().expect("approval command") {
        Command::Approval { approval_id, .. } => assert_eq!(approval_id, "a2"),
        _ => panic!("expected an approval command"),
    }
}

fn app_with_diff(
    diff: Option<&str>,
) -> (
    App,
    tokio::sync::mpsc::UnboundedSender<Command>,
    tokio::sync::mpsc::UnboundedReceiver<Command>,
) {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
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
            diff: diff.map(str::to_string),
            path: None,
            hunks: Vec::new(),
            selected: Vec::new(),
            cursor: 0,
        },
    );
    (app, tx, rx)
}

fn hunk(index: usize, header: &str, lines: &[&str]) -> HunkInfo {
    HunkInfo {
        index,
        header: header.to_string(),
        lines: lines.iter().map(|line| line.to_string()).collect(),
    }
}

fn app_with_hunks(hunks: Vec<HunkInfo>) -> App {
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
            diff: Some("unused".to_string()),
            path: None,
            selected: vec![true; hunks.len()],
            hunks,
            cursor: 0,
        },
    );
    app
}

#[test]
fn approval_reason_is_sent_with_a_denial() {
    let (mut app, tx, mut rx) = app_with_diff(None);

    app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE), &tx);
    assert!(app.reason_prompt.is_some());
    for ch in "scope".chars() {
        app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE), &tx);
    }
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    assert!(app.reason_prompt.is_none());

    match rx.try_recv().expect("deny command") {
        Command::Approval {
            decision, reason, ..
        } => {
            assert_eq!(decision, ApprovalDecision::Deny);
            assert_eq!(reason.as_deref(), Some("scope"));
        }
        _ => panic!("expected a denial"),
    }
}

#[test]
fn editing_a_staged_patch_requests_its_content() {
    let (mut app, tx, mut rx) = app_with_diff(Some("@@ -1 +1 @@\n-x\n+y\n"));
    if let Some(approval) = app.approvals.get_mut("s1") {
        approval.kind = PendingKind::Patch;
        approval.path = Some("out.txt".to_string());
    }

    app.handle_key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE), &tx);
    match rx.try_recv().expect("patch.get command") {
        Command::PatchGet {
            session_id,
            patch_id,
        } => {
            assert_eq!(session_id, "s1");
            assert_eq!(patch_id, "a1");
        }
        _ => panic!("expected a patch.get command"),
    }
}

#[test]
fn inbox_lists_and_answers_pending_approvals() {
    let (mut app, tx, mut rx) = app_with_diff(None);
    app.sessions.push(Session::new("s1", "tools", "/tmp"));

    app.run_action("approvals", &tx);
    let inbox = app.inbox.as_ref().expect("inbox opened");
    assert_eq!(inbox.items.len(), 1);
    assert_eq!(inbox.items[0].session_name, "tools");

    app.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE), &tx);
    match rx.try_recv().expect("approval command") {
        Command::Approval {
            session_id,
            decision,
            ..
        } => {
            assert_eq!(session_id, "s1");
            assert_eq!(decision, ApprovalDecision::Approve);
        }
        _ => panic!("expected an approval command"),
    }

    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);
    assert!(app.inbox.is_none());
}

#[test]
fn diff_review_scrolls_and_closes() {
    let (mut app, tx, _rx) =
        app_with_diff(Some("--- a/out.txt\n+++ b/out.txt\n@@ -1 +1 @@\n-x\n+y\n"));

    app.handle_transcript_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE), &tx);
    assert!(app.diff_view.is_some());

    app.handle_transcript_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE), &tx);
    assert_eq!(app.diff_view.as_ref().map(|view| view.scroll), Some(1));

    app.handle_transcript_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);
    assert!(app.diff_view.is_none());
}

#[test]
fn diff_review_answers_the_approval() {
    let (mut app, tx, mut rx) = app_with_diff(Some("@@ -1 +1 @@\n-x\n+y\n"));

    app.handle_transcript_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE), &tx);
    app.handle_transcript_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE), &tx);
    assert!(app.diff_view.is_none());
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

    app.handle_transcript_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE), &tx);
    app.handle_transcript_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE), &tx);
    match rx.try_recv().expect("deny command") {
        Command::Approval { decision, .. } => {
            assert_eq!(decision, ApprovalDecision::Deny);
        }
        _ => panic!("expected a deny command"),
    }
}

#[test]
fn diff_review_applies_only_selected_hunks() {
    let hunks = vec![
        hunk(0, "@@ -1,2 +1,2 @@", &["@@ -1,2 +1,2 @@", "-a", "+A"]),
        hunk(1, "@@ -8,2 +8,2 @@", &["@@ -8,2 +8,2 @@", "-b", "+B"]),
    ];
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_hunks(hunks);
    app.handle_transcript_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE), &tx);
    // Move to the second hunk and deselect it.
    app.handle_transcript_key(KeyEvent::new(KeyCode::Char(']'), KeyModifiers::NONE), &tx);
    app.handle_transcript_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
    app.handle_transcript_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE), &tx);

    match rx.try_recv().expect("approval command") {
        Command::Approval {
            decision, hunks, ..
        } => {
            assert_eq!(decision, ApprovalDecision::Approve);
            assert_eq!(hunks, Some(vec![0]));
        }
        _ => panic!("expected an approval command"),
    }
}

#[test]
fn diff_review_approves_everything_when_all_hunks_are_selected() {
    let hunks = vec![
        hunk(0, "@@ -1 +1 @@", &["@@ -1 +1 @@", "-a", "+A"]),
        hunk(1, "@@ -8 +8 @@", &["@@ -8 +8 @@", "-b", "+B"]),
    ];
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_hunks(hunks);
    app.handle_transcript_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE), &tx);
    app.handle_transcript_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE), &tx);
    match rx.try_recv().expect("approval command") {
        Command::Approval { hunks, .. } => assert!(hunks.is_none()),
        _ => panic!("expected an approval command"),
    }
}

#[test]
fn diff_review_refuses_to_apply_with_no_hunks_selected() {
    let hunks = vec![
        hunk(0, "@@ -1 +1 @@", &["@@ -1 +1 @@", "-a", "+A"]),
        hunk(1, "@@ -8 +8 @@", &["@@ -8 +8 @@", "-b", "+B"]),
    ];
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_hunks(hunks);
    app.handle_transcript_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE), &tx);
    // `a` deselects everything because everything starts selected.
    app.handle_transcript_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE), &tx);
    app.handle_transcript_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE), &tx);
    assert!(rx.try_recv().is_err());
    assert!(app.status.contains("no hunks selected"));
    assert!(app.diff_view.is_some());
}

#[test]
fn diff_review_needs_a_diff() {
    let (mut app, tx, _rx) = app_with_diff(None);
    app.handle_transcript_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE), &tx);
    assert!(app.diff_view.is_none());
    assert!(app.status.contains("no diff"));
}

#[test]
fn apply_patch_card_uses_the_whole_diff_budget() {
    let mut diff = String::from("--- a/out.txt\n+++ b/out.txt\n@@ -1,15 +1,15 @@\n");
    for index in 0..15 {
        diff.push_str(&format!("-old_{index}\n+new_{index}\n"));
    }
    let (mut app, _tx, _rx) = app_with_diff(Some(&diff));
    let rendered = render_text(&mut app, 80, 40);
    // The card no longer stops at eight rows for file changes.
    assert!(rendered.contains("old_14"), "{rendered}");
    assert!(rendered.contains("new_14"), "{rendered}");
    assert!(rendered.contains('│'), "{rendered}");
}

fn process_info(id: &str, status: ProcessStatus) -> ProcessInfo {
    ProcessInfo {
        id: id.into(),
        session_id: "s1".into(),
        command: "npm run dev".into(),
        cwd: "/tmp".into(),
        pid: 42,
        status,
        exit_code: None,
        started_ms: 0,
        ended_ms: None,
        bytes: 0,
        truncated: false,
        log: "/tmp/x.log".into(),
    }
}

#[test]
fn process_view_keeps_the_selection_across_refreshes() {
    let mut view = ProcessView::new("s1".into());
    view.set_list(ProcessList {
        processes: vec![
            process_info("aaaaaaaa-1", ProcessStatus::Running),
            process_info("bbbbbbbb-2", ProcessStatus::Exited),
        ],
    });
    view.cursor = 1;
    // A newer process appears at the front; the cursor follows the id.
    view.set_list(ProcessList {
        processes: vec![
            process_info("cccccccc-3", ProcessStatus::Running),
            process_info("aaaaaaaa-1", ProcessStatus::Running),
            process_info("bbbbbbbb-2", ProcessStatus::Exited),
        ],
    });
    assert_eq!(
        view.selected().map(|process| process.id.as_str()),
        Some("bbbbbbbb-2")
    );
    // Shrinking the list clamps the cursor.
    view.set_list(ProcessList {
        processes: vec![process_info("aaaaaaaa-1", ProcessStatus::Running)],
    });
    assert_eq!(view.cursor, 0);
}

#[test]
fn process_view_only_appends_output_for_the_shown_process() {
    let mut view = ProcessView::new("s1".into());
    view.set_tail(ProcessOutput {
        process_id: "aaaaaaaa-1".into(),
        text: "one\n".into(),
        bytes: 4,
        truncated: false,
        status: ProcessStatus::Running,
        exit_code: None,
        percent: None,
        eta_secs: None,
        next_check_secs: None,
        idle_secs: None,
    });
    view.append("bbbbbbbb-2", "ignored");
    assert_eq!(view.tail, "one\n");
    view.append("aaaaaaaa-1", "two\n");
    assert_eq!(view.tail, "one\ntwo\n");

    // Exits are reflected in the list.
    view.set_list(ProcessList {
        processes: vec![process_info("aaaaaaaa-1", ProcessStatus::Running)],
    });
    view.mark_exited("aaaaaaaa-1", ProcessStatus::Killed, None);
    assert_eq!(view.selected().unwrap().status, ProcessStatus::Killed);
}

#[test]
fn process_dialog_uses_the_shared_overlay_size() {
    let mut app = app_with_panes(&["s1"]);
    app.process_view = Some(ProcessView::new("s1".into()));
    let text = render_text(&mut app, 80, 24);
    let area = Rect::new(0, 0, 80, 24);
    let rect = search_dialog_rect(area);
    let top = text
        .lines()
        .nth(rect.y as usize)
        .expect("process dialog top border");
    assert_eq!(
        top.chars().position(|ch| ch == '┌'),
        Some(rect.x as usize),
        "{text}"
    );
    assert!(top.contains("processes · s1"), "{text}");
}

#[test]
fn opening_processes_sends_a_list_request_and_closes_with_q() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("s1", "one", "/tmp"),
        Vec::new(),
    ));
    app.handle_transcript_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
    app.handle_transcript_key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::NONE), &tx);
    assert!(app.process_view.is_some());
    assert!(rx.try_recv().is_ok());

    app.handle_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE), &tx);
    assert!(app.process_view.is_none());
    assert!(!app.should_quit, "q closes the overlay, not the app");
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
fn slash_and_question_search_the_current_transcript_vim_style() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    app.views[0].text_lines = ["zero", "one", "alpha here", "three", "alpha again"]
        .into_iter()
        .map(str::to_string)
        .collect();
    app.focus_input();
    app.input.enter_normal();

    app.handle_key(KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE), &tx);
    type_text(&mut app, &tx, "alpha");
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);

    let search = app.transcript_search.as_ref().expect("transcript search");
    assert_eq!(search.query, "alpha");
    assert_eq!(search.matches, vec![2, 4]);
    assert_eq!(search.current, 0);
    assert_eq!(app.views[0].scroll, 0);
    assert!(app.status.contains("/alpha · 1/2"));

    // n / N cycle matches without leaving normal mode.
    app.handle_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE), &tx);
    assert_eq!(app.transcript_search.as_ref().unwrap().current, 1);
    assert_eq!(app.views[0].scroll, 2);
    app.handle_key(KeyEvent::new(KeyCode::Char('N'), KeyModifiers::NONE), &tx);
    assert_eq!(app.transcript_search.as_ref().unwrap().current, 0);

    // `?` searches backward from the current viewport.
    app.handle_key(KeyEvent::new(KeyCode::Char('?'), KeyModifiers::SHIFT), &tx);
    type_text(&mut app, &tx, "alpha");
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    let search = app.transcript_search.as_ref().unwrap();
    assert_eq!(search.current, 1);
    assert!(app.status.contains("?alpha · 2/2"));

    // Esc leaves search mode and removes the highlight state.
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);
    assert!(app.transcript_search.is_none());
    assert_eq!(app.status, "search cleared");
}

#[test]
fn command_line_shows_a_dynamic_filtered_command_menu() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    app.focus_input();
    app.input.enter_normal();

    app.handle_key(KeyEvent::new(KeyCode::Char(':'), KeyModifiers::NONE), &tx);
    assert!(!app.cmdline_menu_open(), "the menu must wait for Tab");
    assert!(!app.cmdline_matches().is_empty());

    type_text(&mut app, &tx, "mod");
    assert!(!app.cmdline_menu_open(), "typing alone must not open it");
    app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE), &tx);
    assert!(app.cmdline_menu_open(), "Tab enables the command menu");
    let names: Vec<&str> = app
        .cmdline_matches()
        .into_iter()
        .map(|spec| spec.name.as_str())
        .collect();
    assert!(names.contains(&"model"), "{names:?}");
    assert!(names.iter().all(|name| name.starts_with("mod")));

    // Arguments hide the command menu.
    type_text(&mut app, &tx, " provider/model");
    assert!(!app.cmdline_menu_open());

    // `/` and `?` command lines are transcript searches, not command menus.
    app.cmdline = None;
    app.handle_key(KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE), &tx);
    assert!(!app.cmdline_menu_open());
    assert!(app.cmdline_matches().is_empty());
}

#[test]
fn command_line_menu_navigates_with_ctrl_keys() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    app.focus_input();
    app.input.enter_normal();

    app.handle_key(KeyEvent::new(KeyCode::Char(':'), KeyModifiers::NONE), &tx);
    type_text(&mut app, &tx, "re");
    app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE), &tx);
    assert_eq!(
        app.cmdline.as_ref().map(|cmdline| cmdline.text.as_str()),
        Some("ready")
    );
    let names: Vec<&str> = app
        .cmdline_matches()
        .into_iter()
        .map(|spec| spec.name.as_str())
        .collect();
    assert_eq!(
        names,
        vec!["ready", "reload", "rewind", "revert", "redo", "rename"]
    );
    assert_eq!(app.cmdline_menu_cursor, None);

    app.handle_key(
        KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL),
        &tx,
    );
    assert_eq!(app.cmdline_menu_cursor, Some(1));
    assert_eq!(
        app.selected_cmdline_match().map(|spec| spec.name.as_str()),
        Some("reload")
    );
    assert_eq!(
        app.cmdline.as_ref().map(|cmdline| cmdline.text.as_str()),
        Some("ready"),
        "moving the menu cursor must not rewrite the typed prefix"
    );

    app.handle_key(
        KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL),
        &tx,
    );
    assert_eq!(app.cmdline_menu_cursor, Some(0));
    app.handle_key(
        KeyEvent::new(KeyCode::Char('n'), KeyModifiers::CONTROL),
        &tx,
    );
    assert_eq!(app.cmdline_menu_cursor, Some(1));
    app.handle_key(
        KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL),
        &tx,
    );
    assert_eq!(app.cmdline_menu_cursor, Some(0));

    // Terminals may report Ctrl-J as Ctrl-Enter; both move the menu.
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL), &tx);
    assert_eq!(app.cmdline_menu_cursor, Some(1));
    // Enter accepts the highlighted row, not the completed first match.
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    assert!(app.cmdline.is_none());
}

#[test]
fn normal_search_keys_open_the_command_line() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    for (focus, key, prompt) in [
        (
            Focus::Input,
            KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE),
            '/',
        ),
        (
            Focus::Input,
            KeyEvent::new(KeyCode::Char('?'), KeyModifiers::SHIFT),
            '?',
        ),
        (
            Focus::Transcript,
            KeyEvent::new(KeyCode::Char('#'), KeyModifiers::SHIFT),
            '#',
        ),
    ] {
        let mut app = app_with_panes(&["s1"]);
        app.focus = focus;
        if focus == Focus::Input {
            app.input.enter_normal();
        }
        app.handle_key(key, &tx);
        let cmdline = app.cmdline.as_ref().expect("command line");
        assert_eq!(cmdline.prompt, prompt);
        assert!(cmdline.text.is_empty());
    }
}

#[test]
fn picker_kinds_map_to_daemon_providers() {
    assert_eq!(PickerKind::Files.data_kind(), Some(eix_core::KIND_FILES));
    assert_eq!(PickerKind::Images.data_kind(), Some(eix_core::KIND_IMAGES));
    assert_eq!(PickerKind::Grep.data_kind(), Some(eix_core::KIND_GREP));
    assert_eq!(PickerKind::Git.data_kind(), Some(eix_core::KIND_GIT));
    assert!(PickerKind::Sessions.data_kind().is_none());
    assert!(PickerKind::Commands.data_kind().is_none());
    assert!(PickerKind::Themes.data_kind().is_none());
    assert!(!PickerKind::Files.title().is_empty());
    assert!(!PickerKind::Commands.hint().is_empty());
}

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
fn file_picker_inserts_at_path_into_the_native_prompt() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.picker = Some(Picker {
        kind: PickerKind::Files,
        query: String::new(),
        selected: 0,
        provider: None,
        scope: None,
        items: vec![PickerItem::new("src/main.rs"), PickerItem::new("README.md")],
        items_rev: 0,
        filter: PickerFilterCache::default(),
        scroll: 0,
        loading: false,
        preview: PickerPreview::default(),
        preview_request: None,
    });
    app.handle_picker_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    assert!(app.picker.is_none());
    assert_eq!(app.input.text(), "@src/main.rs");
    assert!(matches!(app.focus, Focus::Input));
}

#[test]
fn skills_picker_inserts_a_mention_instead_of_the_body() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.input.set_text("please ");
    app.picker = Some(Picker {
        kind: PickerKind::Skills,
        query: String::new(),
        selected: 0,
        provider: None,
        scope: None,
        items: vec![PickerItem::new("review")],
        items_rev: 0,
        filter: PickerFilterCache::default(),
        scroll: 0,
        loading: false,
        preview: PickerPreview::default(),
        preview_request: None,
    });
    app.handle_picker_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    assert!(app.picker.is_none());
    assert_eq!(app.input.text(), "please @review");
    assert!(matches!(app.focus, Focus::Input));
    assert_eq!(app.status, "inserted @review");
}

#[test]
fn skills_command_inserts_a_mention_and_keeps_arguments() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = command_app_with_turns();

    assert!(app.handle_command_text("/skills review src/lib.rs", &tx, true));
    assert_eq!(app.input.text(), "@review src/lib.rs");
    assert!(matches!(app.focus, Focus::Input));
    assert_eq!(app.status, "inserted @review");
}

#[test]
fn image_picker_searches_and_attaches_at_path() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    assert!(app.handle_command_text("/image", &tx, true));
    let picker = app.picker.as_ref().expect("image picker");
    assert_eq!(picker.kind, PickerKind::Images);
    assert!(picker.loading);

    let mut query_command = None;
    while let Ok(command) = rx.try_recv() {
        if let Command::PickerData { .. } = command {
            query_command = Some(command);
            break;
        }
    }
    match query_command.expect("image query") {
        Command::PickerData {
            session_id,
            kind,
            query,
        } => {
            assert_eq!(session_id, "s1");
            assert_eq!(kind, eix_core::KIND_IMAGES);
            assert!(query.is_none());
        }
        _ => unreachable!("matched PickerData above"),
    }

    app.handle_event(
        Event::PickerData {
            kind: eix_core::KIND_IMAGES.into(),
            items: vec![
                PickerItem::new("shots/one.png"),
                PickerItem::new("shots/two.jpg"),
            ],
            query: None,
        },
        &tx,
    );
    assert_eq!(app.picker.as_ref().unwrap().items.len(), 2);

    // Typing filters locally; Enter attaches the row and inserts `@path`.
    app.picker.as_mut().unwrap().query = "two".into();
    assert_eq!(app.filtered_items().len(), 1);
    app.handle_picker_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    assert!(app.picker.is_none());
    assert_eq!(app.input.text(), "@shots/two.jpg");
    assert_eq!(app.pending_images, vec!["shots/two.jpg".to_string()]);
}

#[test]
fn grep_picker_searches_live_and_inserts_at_path_line() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    app.open_grep_picker("needle", &tx);
    let picker = app.picker.as_ref().expect("grep picker");
    assert_eq!(picker.kind, PickerKind::Grep);
    assert_eq!(picker.query, "needle");
    assert!(app.picker_query_due);

    app.flush_picker_query(&tx);
    match rx.try_recv().expect("grep query") {
        Command::PickerData {
            session_id,
            kind,
            query,
        } => {
            assert_eq!(session_id, "s1");
            assert_eq!(kind, eix_core::KIND_GREP);
            assert_eq!(query.as_deref(), Some("needle"));
        }
        _ => panic!("expected a picker command"),
    }

    app.handle_event(
        Event::PickerData {
            kind: eix_core::KIND_GREP.into(),
            items: vec![PickerItem::new("src/main.rs:3")
                .with_label("src/main.rs:3")
                .with_detail("let needle = 1;")],
            query: Some("needle".into()),
        },
        &tx,
    );
    assert_eq!(app.picker.as_ref().unwrap().items.len(), 1);

    // The next keystroke clears the old rows; a response for the old
    // query must not repopulate them.
    app.handle_picker_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE), &tx);
    assert!(app.picker.as_ref().unwrap().items.is_empty());
    app.handle_event(
        Event::PickerData {
            kind: eix_core::KIND_GREP.into(),
            items: vec![PickerItem::new("src/main.rs:3")],
            query: Some("needle".into()),
        },
        &tx,
    );
    assert!(app.picker.as_ref().unwrap().items.is_empty());

    app.flush_picker_query(&tx);
    match rx.try_recv().expect("updated grep query") {
        Command::PickerData { query, .. } => {
            assert_eq!(query.as_deref(), Some("needlex"));
        }
        _ => panic!("expected a picker command"),
    }
    app.handle_event(
        Event::PickerData {
            kind: eix_core::KIND_GREP.into(),
            items: vec![PickerItem::new("src/main.rs:3")],
            query: Some("needlex".into()),
        },
        &tx,
    );
    app.handle_picker_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    assert!(app.picker.is_none());
    assert_eq!(app.input.text(), "@src/main.rs:3");
}

#[test]
fn grep_command_opens_with_an_initial_query() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    assert!(app.handle_command_text("/grep TODO", &tx, true));
    let picker = app.picker.as_ref().expect("grep picker");
    assert_eq!(picker.kind, PickerKind::Grep);
    assert_eq!(picker.query, "TODO");
    assert!(picker.loading);
    assert!(app.picker_query_due);
}

#[test]
fn file_picker_preview_requests_the_selected_file() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    app.picker = Some(Picker {
        kind: PickerKind::Files,
        query: String::new(),
        selected: 0,
        provider: None,
        scope: None,
        items: vec![PickerItem::new("src/a.rs"), PickerItem::new("src/b.rs")],
        items_rev: 0,
        filter: PickerFilterCache::default(),
        scroll: 0,
        loading: false,
        preview: PickerPreview::default(),
        preview_request: None,
    });

    let filtered = app.picker_filtered();
    app.sync_picker_preview(&filtered, 0);
    let (kind, session_id, value) = app.take_picker_preview_request().unwrap();
    assert_eq!(kind, eix_core::KIND_FILES);
    assert_eq!(session_id.as_deref(), Some("s1"));
    assert_eq!(value, "src/a.rs");

    app.picker.as_mut().unwrap().selected = 1;
    let filtered = app.picker_filtered();
    app.sync_picker_preview(&filtered, 1);
    let (_, _, value) = app.take_picker_preview_request().unwrap();
    assert_eq!(value, "src/b.rs");

    // A response for the previous row must not overwrite the new preview.
    app.handle_event(
        Event::PickerPreview {
            kind: eix_core::KIND_FILES.into(),
            value: "src/a.rs".into(),
            text: Some("old contents".into()),
            error: None,
        },
        &tx,
    );
    assert!(app.picker.as_ref().unwrap().preview.text.is_none());
    app.handle_event(
        Event::PickerPreview {
            kind: eix_core::KIND_FILES.into(),
            value: "src/b.rs".into(),
            text: Some("fn b() {}".into()),
            error: None,
        },
        &tx,
    );
    assert_eq!(
        app.picker_preview_lines(&filtered, usize::MAX),
        vec!["fn b() {}".to_string()]
    );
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
fn file_picker_draws_the_lazy_preview_on_the_right() {
    let mut app = app_with_panes(&["s1"]);
    app.picker = Some(Picker {
        kind: PickerKind::Files,
        query: String::new(),
        selected: 0,
        provider: None,
        scope: None,
        items: vec![PickerItem::new("src/a.rs")],
        items_rev: 0,
        filter: PickerFilterCache::default(),
        scroll: 0,
        loading: false,
        preview: PickerPreview {
            key: Some("src/a.rs".into()),
            text: Some("   1 │ fn a() {}".into()),
            rendered: None,
            rendered_width: 0,
            error: None,
            loading: false,
        },
        preview_request: None,
    });

    let rendered = render_text(&mut app, 100, 24);
    assert!(rendered.contains("fn a() {}"), "{rendered}");
}

#[test]
fn picker_repaints_its_whole_rect_every_frame() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    app.open_picker(PickerKind::Models, &tx);

    let backend = ratatui::backend::TestBackend::new(80, 24);
    let mut terminal = ratatui::Terminal::new(backend).unwrap();
    let first = terminal
        .draw(|frame| app.draw(frame))
        .unwrap()
        .buffer
        .clone();
    let second = terminal
        .draw(|frame| app.draw(frame))
        .unwrap()
        .buffer
        .clone();
    assert_eq!(first, second, "two idle picker frames must be identical");

    // An identical frame still has to write the popup: the terminal may be
    // showing something else there (an image or a stale frame), so its border
    // is forced through the diff instead of trusting the previous buffer.
    let repainted: std::collections::HashSet<(u16, u16)> =
        first.diff_iter(&second).map(|(x, y, _)| (x, y)).collect();
    let rect = search_dialog_rect(Rect::new(0, 0, 80, 24));
    for y in rect.top()..rect.bottom() {
        for x in rect.left()..rect.right() {
            assert!(
                repainted.contains(&(x, y)),
                "cell ({x}, {y}) of the picker was not repainted"
            );
        }
    }
}

#[test]
fn file_preview_highlights_by_extension() {
    let rendered = super::overlay_draw::file_preview_rendered(
        "src/lib.rs",
        "   1 │ fn main() { let x = \"hello\"; }",
        Theme::default(),
    );
    let colors: std::collections::HashSet<_> = rendered.lines[0]
        .spans
        .iter()
        .map(|span| span.style.fg)
        .collect();
    assert!(
        colors.len() > 2,
        "expected syntax colors beyond the gutter: {:?}",
        rendered.lines[0]
    );

    // Long source lines stay on one row; the pane clips them on the right
    // instead of wrapping into continuation rows.
    let long = format!("   1 │ {}", "x".repeat(200));
    let clipped = super::overlay_draw::file_preview_rendered("src/a.rs", &long, Theme::default());
    assert_eq!(clipped.lines.len(), 1, "{:?}", clipped.lines);
    assert!(clipped.lines[0].spans[0].content.starts_with("   1 │"));
}

#[test]
fn file_picker_clips_long_preview_lines() {
    let mut app = app_with_panes(&["s1"]);
    app.picker = Some(Picker {
        kind: PickerKind::Files,
        query: String::new(),
        selected: 0,
        provider: None,
        scope: None,
        items: vec![PickerItem::new("src/a.rs")],
        items_rev: 0,
        filter: PickerFilterCache::default(),
        scroll: 0,
        loading: false,
        preview: PickerPreview {
            key: Some("src/a.rs".into()),
            text: Some(format!("   1 │ {}", "x".repeat(300))),
            rendered: None,
            rendered_width: 0,
            error: None,
            loading: false,
        },
        preview_request: None,
    });

    let rendered = render_text(&mut app, 100, 24);
    let clipped = rendered
        .lines()
        .filter(|line| line.contains("xxxx"))
        .count();
    assert_eq!(
        clipped, 1,
        "preview wrapped instead of clipping: {rendered}"
    );
}

#[test]
fn an_interrupted_turn_resumes_after_attach() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    let mut session = Session::new("s1", "one", "/tmp");
    session.status = SessionStatus::Paused;
    app.sessions = vec![session.clone()];
    app.pending_attach = Some(PendingAttach {
        session_id: "s1".into(),
        slot: AttachSlot::New,
    });
    let events = vec![
        SessionEvent::new(
            "s1",
            1,
            EventKind::UserMessage,
            serde_json::json!({"text": "do the thing"}),
        ),
        SessionEvent::new(
            "s1",
            2,
            EventKind::Error,
            serde_json::json!({
                "message": "daemon restarted while this turn was running",
                "interrupted": true,
            }),
        ),
    ];
    app.handle_event(
        Event::Attached(AttachResult {
            session,
            events,
            has_more: false,
            queued: Vec::new(),
            goal: None,
        }),
        &tx,
    );
    // The resume prompt is sent on the next tick, not while attaching.
    assert!(find_command(&mut rx, |command| matches!(command, Command::Submit { .. })).is_none());

    app.tick(&tx);
    let Some(Command::Submit {
        session_id, text, ..
    }) = find_command(&mut rx, |command| matches!(command, Command::Submit { .. }))
    else {
        panic!("interrupted turn did not resume");
    };
    assert_eq!(session_id, "s1");
    assert!(text.contains("Continue from where you left off"), "{text}");

    // One resume per run: a second tick must not submit again.
    app.tick(&tx);
    assert!(find_command(&mut rx, |command| matches!(command, Command::Submit { .. })).is_none());
}

#[test]
fn errors_and_agent_sessions_do_not_resume() {
    for (status, agent) in [(SessionStatus::Error, false), (SessionStatus::Paused, true)] {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(None);
        let mut session = Session::new("s1", "one", "/tmp");
        session.status = status;
        if agent {
            session.origin = eix_core::SessionOrigin::Agent;
        }
        app.sessions = vec![session.clone()];
        app.pending_attach = Some(PendingAttach {
            session_id: "s1".into(),
            slot: AttachSlot::New,
        });
        app.handle_event(
            Event::Attached(AttachResult {
                session,
                events: Vec::new(),
                has_more: false,
                queued: Vec::new(),
                goal: None,
            }),
            &tx,
        );
        app.tick(&tx);
        assert!(
            find_command(&mut rx, |command| matches!(command, Command::Submit { .. })).is_none(),
            "status={status:?} agent={agent}"
        );
    }
}

#[test]
fn startup_resumes_every_paused_session() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    let mut paused = Session::new("paused", "paused", "/tmp/eix-paused-workspace");
    paused.status = SessionStatus::Paused;
    let mut child = Session::new("child", "child", "/tmp/eix-paused-workspace");
    child.status = SessionStatus::Paused;
    child.origin = eix_core::SessionOrigin::Agent;
    let idle = Session::new("idle", "idle", "/tmp/eix-paused-workspace");

    app.handle_event(Event::Sessions(vec![paused, child, idle]), &tx);
    app.tick(&tx);
    let Some(Command::Submit {
        session_id, text, ..
    }) = find_command(&mut rx, |command| matches!(command, Command::Submit { .. }))
    else {
        panic!("paused session was not resumed");
    };
    assert_eq!(session_id, "paused");
    assert!(text.contains("Continue from where you left off"), "{text}");
    // Only the one paused user session is resumed.
    app.tick(&tx);
    assert!(find_command(&mut rx, |command| matches!(command, Command::Submit { .. })).is_none());
}

#[test]
fn session_picker_preview_requests_the_selected_session_history() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.sessions = vec![
        Session::new("s1", "one", "/tmp"),
        Session::new("s2", "two", "/tmp"),
    ];
    app.picker = Some(Picker {
        kind: PickerKind::Sessions,
        query: String::new(),
        selected: 0,
        provider: None,
        scope: None,
        items: Vec::new(),
        items_rev: 0,
        filter: PickerFilterCache::default(),
        scroll: 0,
        loading: false,
        preview: PickerPreview::default(),
        preview_request: None,
    });

    let filtered = app.picker_filtered();
    app.sync_picker_preview(&filtered, 0);
    let (kind, session_id, value) = app.take_picker_preview_request().unwrap();
    assert_eq!(kind, eix_core::KIND_SESSION_PREVIEW);
    assert!(session_id.is_none());
    assert_eq!(value, "s1");

    app.handle_event(
        Event::PickerPreview {
            kind: eix_core::KIND_SESSION_PREVIEW.into(),
            value: "s1".into(),
            text: Some("you:\n  hello".into()),
            error: None,
        },
        &tx,
    );
    assert_eq!(
        app.picker_preview_lines(&filtered, usize::MAX),
        vec!["you:".to_string(), "  hello".to_string()]
    );
}

#[test]
fn session_picker_preview_renders_markdown_and_display_math() {
    let mut app = App::new(None);
    app.sessions = vec![Session::new("s1", "one", "/tmp")];
    app.picker = Some(Picker {
        kind: PickerKind::Sessions,
        query: String::new(),
        selected: 0,
        provider: None,
        scope: None,
        items: Vec::new(),
        items_rev: 0,
        filter: PickerFilterCache::default(),
        scroll: 0,
        loading: false,
        preview: PickerPreview {
            key: Some("s1".into()),
            text: Some("**bold**\n\n$$\\frac{a}{b}$$\n".into()),
            rendered: None,
            rendered_width: 0,
            error: None,
            loading: false,
        },
        preview_request: None,
    });

    let filtered = app.picker_filtered();
    let rich = app
        .picker_preview_rich(&filtered, 20, 60)
        .expect("rich session preview");
    let text = rich
        .lines
        .iter()
        .map(line_text)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!text.contains("**"), "{text}");
    assert!(!text.contains("$$"), "{text}");
    assert!(text.contains("bold"), "{text}");
    assert!(text.contains('─') || text.contains("a/b"), "{text}");
}

#[test]
fn session_picker_hides_subagents_and_marks_worktrees_before_ids() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    let mut worktree = Session::new("s2", "worktree", "/tmp/wt");
    worktree.worktree = Some(std::path::PathBuf::from("/tmp/wt"));
    let mut child = Session::new("s3", "child", "/tmp");
    child.origin = eix_core::SessionOrigin::Agent;
    child.parent_id = Some("s1".into());
    app.sessions = vec![Session::new("s1", "normal", "/tmp"), worktree, child];

    app.open_picker(PickerKind::Sessions, &tx);
    let filtered = app.picker_filtered();
    assert_eq!(filtered, vec![0, 1]);
    assert_eq!(app.picker.as_ref().unwrap().selected, 0);

    // Searching goes through the same agent filter.
    app.picker.as_mut().unwrap().query = "child".into();
    assert!(app.filtered_sessions().is_empty());
    app.picker.as_mut().unwrap().query = "worktree".into();
    assert_eq!(app.filtered_sessions(), vec![1]);
    app.picker.as_mut().unwrap().query.clear();

    let rendered = render_text(&mut app, 120, 30);
    assert!(!rendered.contains("child"), "{rendered}");
    assert!(!rendered.contains('↳'), "{rendered}");
    let row = rendered
        .lines()
        .find(|line| line.contains("worktree"))
        .unwrap_or_else(|| panic!("worktree row missing: {rendered}"));
    let name = row.find("worktree").expect("name");
    let marker = row.find('⑂').expect("worktree marker");
    let id = row.find("s2").expect("session id");
    assert!(name < marker && marker < id, "{row:?}");
}

#[test]
fn projects_picker_groups_by_cwd_and_sorts_by_newest_session() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    let mut alpha_old = Session::new("a1", "alpha-old", "/tmp/eix-project-a");
    alpha_old.updated_at = 1_000;
    let mut alpha_new = Session::new("a2", "alpha-new", "/tmp/eix-project-a");
    alpha_new.updated_at = 3_000;
    let mut beta = Session::new("b1", "beta", "/tmp/eix-project-b");
    beta.updated_at = 2_000;
    let mut child = Session::new("c1", "hidden-child", "/tmp/eix-project-c");
    child.origin = eix_core::SessionOrigin::Agent;
    child.updated_at = 9_999;
    app.sessions = vec![alpha_old, alpha_new, beta, child];

    app.open_picker(PickerKind::Projects, &tx);
    let items = &app.picker.as_ref().unwrap().items;
    assert_eq!(items.len(), 2, "subagents must not form projects");
    assert_eq!(items[0].value, "/tmp/eix-project-a");
    assert_eq!(items[1].value, "/tmp/eix-project-b");
    assert!(items[0].detail.as_deref().unwrap().contains("2 sessions"));
    assert!(items[1].detail.as_deref().unwrap().contains("1 session"));

    let preview = items[0].preview.as_deref().unwrap();
    let newest = preview.find("alpha-new").expect("newest session");
    let older = preview.find("alpha-old").expect("older session");
    assert!(newest < older, "{preview}");

    // Searching by a session name finds the project that contains it.
    app.picker.as_mut().unwrap().query = "alpha-new".into();
    assert_eq!(app.picker_filtered(), vec![0]);
    app.picker.as_mut().unwrap().query = "project-b".into();
    assert_eq!(app.picker_filtered(), vec![1]);
}

#[test]
fn projects_picker_drills_into_scoped_sessions_and_opens_one() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    let mut alpha_new = Session::new("a2", "alpha-new", "/tmp/eix-project-a");
    alpha_new.updated_at = 3_000;
    let mut alpha_old = Session::new("a1", "alpha-old", "/tmp/eix-project-a");
    alpha_old.updated_at = 1_000;
    let mut beta = Session::new("b1", "beta", "/tmp/eix-project-b");
    beta.updated_at = 9_000;
    // Deliberately not in daemon order: the scoped picker must sort by time.
    app.sessions = vec![alpha_old, alpha_new, beta];

    app.open_picker(PickerKind::Projects, &tx);
    // The newest project is selected first; move to project A explicitly.
    app.picker.as_mut().unwrap().selected = 1;
    app.picker_enter(PickerKind::Projects, &tx);

    let picker = app.picker.as_ref().expect("scoped session picker");
    assert_eq!(picker.kind, PickerKind::Sessions);
    assert_eq!(
        picker.scope.as_deref(),
        Some(std::path::Path::new("/tmp/eix-project-a"))
    );
    // Only this project's sessions remain, newest first even though the
    // session list arrived in the opposite order.
    assert_eq!(app.picker_filtered(), vec![1, 0]);

    // Search stays inside the project.
    app.picker.as_mut().unwrap().query = "alpha-old".into();
    assert_eq!(app.picker_filtered(), vec![0]);
    app.picker.as_mut().unwrap().query.clear();

    // Select the older session and confirm its global index reaches Attach.
    app.picker.as_mut().unwrap().selected = 1;
    app.picker_enter(PickerKind::Sessions, &tx);
    assert!(matches!(rx.try_recv(), Ok(Command::Attach(id)) if id == "a1"));
}

#[test]
fn projects_command_opens_the_project_picker() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.sessions = vec![Session::new("s1", "one", "/tmp/eix-project-a")];
    assert!(app.handle_command_text("/projects", &tx, true));
    assert_eq!(
        app.picker.as_ref().map(|picker| picker.kind),
        Some(PickerKind::Projects)
    );
}

#[test]
fn projects_picker_reports_when_there_is_nothing_to_show() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.open_picker(PickerKind::Projects, &tx);
    assert!(app.picker_filtered().is_empty());
    assert_eq!(app.status, "projects: no sessions yet");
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
    assert!(app.handle_prompt_command("/colorscheme nord", &tx));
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
fn a_ruled_paper_preset_stripes_the_page_but_not_the_prompt() {
    let mut app = App::new(None);
    app.theme_config.preset = Some("light-cornell".into());
    app.theme = Theme::from_config(&app.theme_config);
    let session = Session::new("s1", "stripes", "/home/shiyi/git/eix");
    app.views.push(SessionView::new(session, Vec::new()));
    app.focused = 0;

    let page = app.theme.background.expect("cornell has a page");
    let stripe = app.theme.stripe.expect("cornell has stripes");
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
fn f1_toggles_the_help_overlay() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);

    app.handle_key(KeyEvent::new(KeyCode::F(1), KeyModifiers::NONE), &tx);
    assert!(app.help, "the first F1 opens help");
    app.handle_key(KeyEvent::new(KeyCode::F(1), KeyModifiers::NONE), &tx);
    assert!(!app.help, "the second F1 closes it again");
    assert!(app.help_scope.is_none());

    // A third press starts over with a fresh filter.
    app.open_help();
    app.help_query = "approval".into();
    app.handle_key(KeyEvent::new(KeyCode::F(1), KeyModifiers::NONE), &tx);
    assert!(!app.help);
    app.handle_key(KeyEvent::new(KeyCode::F(1), KeyModifiers::NONE), &tx);
    assert!(app.help);
    assert!(app.help_query.is_empty(), "reopening resets the filter");
}

#[test]
fn help_overlay_filters_and_selects_key_entries() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.open_help();

    for ch in "approval".chars() {
        app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE), &tx);
    }
    assert!(app.help);
    assert_eq!(app.help_query, "approval");
    let count = help_entry_count(&app.help_query);
    assert!(count >= 2, "{count}");

    app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), &tx);
    assert_eq!(app.help_selected, 1);
    app.handle_key(KeyEvent::new(KeyCode::End, KeyModifiers::NONE), &tx);
    assert_eq!(app.help_selected, count - 1);

    // Plain q/j/k are search input, not shortcuts.
    app.handle_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE), &tx);
    assert!(app.help);
    assert_eq!(app.help_query, "approvalq");

    app.handle_key(
        KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL),
        &tx,
    );
    assert!(app.help_query.is_empty());
    assert_eq!(app.help_selected, 0);

    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);
    assert!(!app.help);
}

#[test]
fn help_accepts_ctrl_j_k_and_ctrl_n_p() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.open_help();

    for (key, expected) in [('j', 1), ('k', 0), ('n', 1), ('p', 0)] {
        app.handle_key(
            KeyEvent::new(KeyCode::Char(key), KeyModifiers::CONTROL),
            &tx,
        );
        assert_eq!(app.help_selected, expected, "Ctrl-{key}");
    }
}

#[test]
fn help_overlay_renders_section_rules() {
    let mut app = App::new(None);
    app.open_help();

    let text = render_text(&mut app, 120, 40);
    assert!(text.contains("▍ common"), "{text}");
    assert!(text.contains("type to search"), "{text}");
    assert!(text.contains("help ·"), "{text}");
}

#[test]
fn help_search_renders_the_selected_match() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.open_help();
    for ch in "approvals inbox".chars() {
        app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE), &tx);
    }

    let text = render_text(&mut app, 120, 40);
    assert!(text.contains("/approvals"), "{text}");
    assert!(text.contains("pending-approval inbox"), "{text}");
    assert!(text.contains("› /approvals"), "{text}");
}

#[test]
fn help_key_descriptions_align() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.open_help();
    for ch in "layout".chars() {
        app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE), &tx);
    }

    let text = render_text(&mut app, 120, 40);
    let long = text
        .lines()
        .find(|line| line.contains("Space v"))
        .expect("long key row");
    let short = text
        .lines()
        .find(|line| line.contains("Space l"))
        .expect("short key row");
    let column = |line: &str, needle: &str| {
        let index = line.find(needle).expect("description");
        UnicodeWidthStr::width(&line[..index])
    };
    assert_eq!(
        column(long, "horizontal"),
        column(short, "cycle the enabled"),
        "{text}"
    );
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
    });

    let rendered = render_text(&mut app, 60, 20);
    let column = |needle: &str| {
        rendered
            .lines()
            .find_map(|line| {
                line.find(needle)
                    .map(|index| UnicodeWidthStr::width(&line[..index]))
            })
            .expect("command description")
    };
    assert_eq!(
        column("first description"),
        column("second description"),
        "{rendered}"
    );
}

#[test]
fn picker_detail_columns_align_for_every_kind() {
    let kinds = [
        PickerKind::Files,
        PickerKind::Grep,
        PickerKind::Git,
        PickerKind::Commands,
        PickerKind::Models,
        PickerKind::PlanModels,
        PickerKind::Agents,
        PickerKind::Subagents,
        PickerKind::Modes,
        PickerKind::Timeline,
        PickerKind::Fork,
        PickerKind::Effort,
        PickerKind::Diff,
        PickerKind::Skills,
        PickerKind::Themes,
        PickerKind::Mcp,
        PickerKind::Todos,
        PickerKind::Projects,
    ];
    for kind in kinds {
        let mut app = App::new(None);
        app.picker = Some(Picker {
            kind,
            query: String::new(),
            selected: 0,
            provider: None,
            scope: None,
            items: vec![
                PickerItem::new("a").with_label("a").with_detail("first"),
                PickerItem::new("b")
                    .with_label("long-label")
                    .with_detail("second"),
                PickerItem::new("c")
                    .with_label("a-very-long-label-that-exceeds-the-cap")
                    .with_detail("third"),
            ],
            items_rev: 0,
            filter: PickerFilterCache::default(),
            scroll: 0,
            loading: false,
            preview: PickerPreview::default(),
            preview_request: None,
        });

        let rendered = render_text(&mut app, 60, 20);
        if kind == PickerKind::Timeline {
            assert!(rendered.contains("long-label"), "{rendered}");
            for detail in ["first", "second", "third"] {
                assert!(!rendered.contains(detail), "{rendered}");
            }
            continue;
        }
        let column = |needle: &str| {
            rendered
                .lines()
                .find_map(|line| {
                    line.find(needle)
                        .map(|index| UnicodeWidthStr::width(&line[..index]))
                })
                .unwrap_or_else(|| panic!("{kind:?}: missing {needle}\n{rendered}"))
        };
        let first = column("first");
        assert_eq!(first, column("second"), "{kind:?}\n{rendered}");
        assert_eq!(first, column("third"), "{kind:?}\n{rendered}");
    }
}

#[test]
fn session_picker_metadata_columns_align() {
    let mut app = App::new(None);
    app.sessions = vec![
        Session::new("aaaaaaaa1", "a", "/tmp/one"),
        Session::new("bbbbbbbb2", "a much longer session name", "/tmp/two"),
    ];
    app.picker = Some(Picker {
        kind: PickerKind::Sessions,
        query: String::new(),
        selected: 0,
        provider: None,
        scope: None,
        items: Vec::new(),
        items_rev: 0,
        filter: PickerFilterCache::default(),
        scroll: 0,
        loading: false,
        preview: PickerPreview::default(),
        preview_request: None,
    });

    let rendered = render_text(&mut app, 80, 20);
    let column = |needle: &str| {
        rendered
            .lines()
            .find_map(|line| {
                line.find(needle)
                    .map(|index| UnicodeWidthStr::width(&line[..index]))
            })
            .unwrap_or_else(|| panic!("missing {needle}\n{rendered}"))
    };
    assert_eq!(column("aaaaaaaa"), column("bbbbbbbb"), "{rendered}");
    assert_eq!(column("/tmp/one"), column("/tmp/two"), "{rendered}");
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
fn plugin_commands_join_the_menu_without_shadowing_builtins() {
    let cwd = std::env::current_dir().unwrap();
    let commands = merge_commands(
        &cwd,
        &eix_core::CompatConfig::default(),
        &[
            eix_core::PluginCommandInfo {
                plugin: "acme".into(),
                name: "plugin/acme/review".into(),
                args: "<path>".into(),
                description: "review from a plugin".into(),
                prompt: "Review $ARGUMENTS".into(),
                action: false,
            },
            eix_core::PluginCommandInfo {
                plugin: "acme".into(),
                name: "help".into(),
                args: String::new(),
                description: "must not shadow the built-in".into(),
                prompt: "shadowed".into(),
                action: false,
            },
        ],
    );
    let review = commands
        .iter()
        .find(|command| command.name == "plugin/acme/review")
        .expect("plugin command");
    assert_eq!(review.template.as_deref(), Some("Review $ARGUMENTS"));
    let help = commands
        .iter()
        .find(|command| command.name == "help")
        .expect("built-in help");
    assert_ne!(help.template.as_deref(), Some("shadowed"));
}

#[test]
fn command_palette_filters_across_label_value_and_detail() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.open_picker(PickerKind::Commands, &tx);
    for c in "git worktrees".chars() {
        app.handle_picker_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE), &tx);
    }
    let filtered = app.picker_filtered();
    assert_eq!(filtered.len(), 1);
    assert_eq!(app.picker.as_ref().unwrap().items[filtered[0]].value, "git");
}

#[test]
fn data_picker_requests_its_provider() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("s1", "one", "/tmp"),
        Vec::new(),
    ));
    app.focused = 0;
    app.open_picker(PickerKind::Git, &tx);
    assert!(app.picker.as_ref().unwrap().loading);
    match rx.try_recv().expect("picker command") {
        Command::PickerData {
            session_id,
            kind,
            query,
        } => {
            assert_eq!(session_id, "s1");
            assert_eq!(kind, eix_core::KIND_GIT);
            assert!(query.is_none());
        }
        _ => panic!("expected a picker command"),
    }
}

#[test]
fn data_picker_without_a_session_stays_closed() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.open_picker(PickerKind::Files, &tx);
    assert!(app.picker.is_none());
    assert!(rx.try_recv().is_err());
}

#[test]
fn banner_helpers_are_compact() {
    assert_eq!(
        short_model("deepseek/deepseek-v4.1-flash"),
        "deepseek-v4.1-flash"
    );
    assert_eq!(short_model("gpt-4o"), "gpt-4o");
    assert_eq!(compact_path("/tmp/x"), "/tmp/x");
    if let Some(home) = std::env::var_os("HOME").filter(|home| !home.is_empty()) {
        let home = home.to_string_lossy();
        assert_eq!(compact_path(&format!("{home}/git/eix")), "~/git/eix");
    }
}

#[test]
fn prompt_height_grows_for_long_drafts() {
    let mut input = Editor::new();
    // Short drafts keep the minimum 3 editor rows + 2 borders.
    assert_eq!(prompt_input_height(40, 80, &input), 5);
    assert_eq!(prompt_input_height(100, 80, &input), 5);

    // A long command grows the box so wrapped rows stay visible, but the
    // cap is 12 rows total and short terminals still win.
    input.set_text(&"x".repeat(1_000));
    assert_eq!(prompt_input_height(40, 80, &input), 12);
    assert_eq!(prompt_input_height(12, 80, &input), 7);
    assert_eq!(prompt_input_height(8, 80, &input), 4);
}

#[test]
fn attachments_take_rows_from_the_prompt_instead_of_growing_it() {
    assert_eq!(attachment_rows(&[]), 0);
    assert!(attachment_rows(&["/tmp/paste-1.png".to_string()]) >= 1);

    // A full draft plus a strip still stops at the same twelve-row cap, so the
    // attachment never eats the transcript.
    assert_eq!(prompt_input_height_for_rows(40, 1_000, 0), 12);
    assert_eq!(prompt_input_height_for_rows(40, 1_000, 1), 12);
    assert_eq!(prompt_input_height_for_rows(40, 1_000, 3), 12);
    // The draft keeps its three rows even when the strip is tall.
    assert_eq!(prompt_input_height_for_rows(40, 1_000, 7), 12);
}

#[test]
fn attachment_label_names_the_file_and_stays_inside_the_strip() {
    let dir = std::env::temp_dir().join(format!(
        "eix-strip-label-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("paste-1790.png");
    std::fs::write(&file, vec![0u8; 2_048]).unwrap();
    let path = file.to_string_lossy().into_owned();

    assert_eq!(attachment_label(&[], 40), "");
    let label = attachment_label(std::slice::from_ref(&path), 40);
    assert!(label.contains("[image]"), "{label}");
    assert!(label.contains("paste-1790.png"), "{label}");
    assert!(label.contains("2.0 KiB"), "{label}");
    // Several images are numbered so the strip says which one it previews.
    let many = attachment_label(&[path.clone(), path.clone()], 40);
    assert!(many.contains("[image 1/2]"), "{many}");
    // A long name is cut instead of running into the border.
    let narrow = attachment_label(std::slice::from_ref(&path), 12);
    assert!(narrow.chars().count() <= 12, "{narrow}");
    let _ = std::fs::remove_dir_all(&dir);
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
    assert!(rendered.contains("[image]"), "{rendered}");
    assert!(rendered.contains("paste-4242.png"), "{rendered}");
    assert!(rendered.contains("512 B"), "{rendered}");

    // Submitting clears the message, and the placeholder goes with it.
    app.pending_images.clear();
    let cleared = render_text(&mut app, 80, 24);
    assert!(!cleared.contains("paste-4242.png"), "{cleared}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn backspace_at_the_start_of_the_draft_detaches_the_image_in_the_strip() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    app.focus = Focus::Input;
    app.input.enter_insert();
    app.pending_images = vec!["/spill/paste-1.png".into(), "/spill/paste-2.png".into()];

    // Inside the draft Backspace keeps deleting text; the attachment only goes
    // when the cursor is before the first character.
    app.input.set_text("hello");
    app.handle_input_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE), &tx);
    assert_eq!(app.input.text(), "hell");
    assert_eq!(app.pending_images.len(), 2);

    // Deleting the rest of the text leaves the images alone until the cursor
    // reaches the start; the attachment sits before the text, so the next
    // Backspace takes one.
    for _ in 0.."hell".len() {
        app.handle_input_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE), &tx);
    }
    assert_eq!(app.input.text(), "");
    assert_eq!(app.pending_images.len(), 2);
    app.handle_input_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE), &tx);
    assert_eq!(app.pending_images, vec!["/spill/paste-2.png".to_string()]);

    // The strip shows the first image, so removing it moves the next one up and
    // the status counts what is left.
    assert!(app.status.contains("removed image"), "{}", app.status);
    assert!(app.status.contains("1 image(s)"), "{}", app.status);
    app.handle_input_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE), &tx);
    assert!(app.pending_images.is_empty());
    assert!(app.status.contains("removed image"), "{}", app.status);

    // With nothing attached the key still reaches the editor.
    app.input.set_text("hi");
    app.handle_input_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE), &tx);
    assert_eq!(app.input.text(), "h");
    assert!(app.pending_images.is_empty());
}

#[test]
fn detaching_an_image_leaves_the_file_for_earlier_turns() {
    let dir = std::env::temp_dir().join(format!(
        "eix-detach-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("paste-7.png");
    std::fs::write(&file, b"bytes").unwrap();
    let mut app = App::new(None);
    app.pending_images = vec![file.to_string_lossy().into_owned()];

    assert!(app.detach_image());
    assert!(app.pending_images.is_empty());
    assert!(file.is_file());
    assert!(app.status.contains("paste-7.png"), "{}", app.status);
    // Nothing left to remove, so the caller must not swallow the key.
    assert!(!app.detach_image());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn esc_keeps_focus_in_the_prompt_until_a_triple_press() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.focus = Focus::Input;
    app.input.enter_insert();

    // Leaving insert mode does not arm the gesture.
    app.handle_input_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);
    assert!(matches!(app.focus, Focus::Input));
    assert_eq!(app.input.mode(), Mode::Normal);
    assert!(app.esc_at.is_none());

    app.handle_input_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);
    assert!(matches!(app.focus, Focus::Input));
    assert!(app.esc_at.is_some());
    assert_eq!(app.esc_count, 1);

    app.handle_input_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);
    assert!(matches!(app.focus, Focus::Input));
    assert!(app.esc_at.is_some());
    assert_eq!(app.esc_count, 2);

    app.handle_input_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);
    assert!(matches!(app.focus, Focus::Transcript));
    assert!(app.esc_at.is_none());
    assert_eq!(app.esc_count, 0);
}

#[test]
fn triple_escape_after_insert_aborts_a_busy_session() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    let mut session = Session::new("s1", "one", "/tmp");
    session.status = SessionStatus::Running;
    app.views.push(SessionView::new(session, Vec::new()));
    app.focused = 0;
    app.focus = Focus::Input;
    app.input.enter_insert();

    // One Esc leaves insert mode; the next three within the window abort.
    app.handle_input_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);
    assert_eq!(app.input.mode(), Mode::Normal);
    for _ in 0..3 {
        app.handle_input_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);
    }
    match rx.try_recv().expect("abort command") {
        Command::Abort(session_id) => assert_eq!(session_id, "s1"),
        _ => panic!("expected an abort command"),
    }
}

#[test]
fn triple_escape_in_transcript_and_after_cmdline_aborts() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    let mut session = Session::new("s1", "one", "/tmp");
    session.status = SessionStatus::Running;
    app.views.push(SessionView::new(session, Vec::new()));
    app.focused = 0;
    app.focus = Focus::Transcript;

    app.handle_key(KeyEvent::new(KeyCode::Char(':'), KeyModifiers::NONE), &tx);
    assert!(app.cmdline.is_some());
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);
    assert!(app.cmdline.is_none());
    assert!(matches!(app.focus, Focus::Transcript));

    for _ in 0..3 {
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);
    }
    match rx.try_recv().expect("abort command") {
        Command::Abort(session_id) => assert_eq!(session_id, "s1"),
        _ => panic!("expected an abort command"),
    }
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
fn colon_command_line_preserves_the_prompt_draft() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    app.focus_input();
    app.input.set_text("draft");
    app.input.enter_normal();

    app.handle_key(KeyEvent::new(KeyCode::Char(':'), KeyModifiers::NONE), &tx);
    assert!(app.cmdline.is_some());
    type_text(&mut app, &tx, "help");
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);

    assert!(app.help);
    assert!(app.cmdline.is_none());
    assert_eq!(app.input.text(), "draft");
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
fn command_line_bang_runs_a_shell_command() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    app.focus_input();
    app.input.enter_normal();

    app.handle_key(KeyEvent::new(KeyCode::Char(':'), KeyModifiers::NONE), &tx);
    type_text(&mut app, &tx, "!printf hi");
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);

    assert!(app.cmdline.is_none());
    match rx.try_recv().expect("shell command") {
        Command::RunShell {
            session_id,
            command,
            insert_output,
        } => {
            assert_eq!(session_id, "s1");
            assert_eq!(command, "printf hi");
            assert!(!insert_output);
        }
        _ => panic!("unexpected command"),
    }
}

#[test]
fn command_line_read_shell_inserts_output_into_the_prompt() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    app.focus_input();
    app.input.enter_normal();

    app.handle_key(KeyEvent::new(KeyCode::Char(':'), KeyModifiers::NONE), &tx);
    type_text(&mut app, &tx, "r!printf hi");
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);

    assert!(app.cmdline.is_none());
    app.handle_event(
        Event::ShellRan {
            ok: true,
            output: "hi\n".into(),
            insert_output: true,
        },
        &tx,
    );
    assert_eq!(app.input.text(), "hi");
    assert!(matches!(app.focus, Focus::Input));
    assert!(app.status.contains("read 1 line"));
}

#[test]
fn command_line_esc_cancels_without_running_the_command() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    app.focus_input();
    app.input.set_text("draft");
    app.input.enter_normal();

    app.handle_key(KeyEvent::new(KeyCode::Char(':'), KeyModifiers::NONE), &tx);
    type_text(&mut app, &tx, "quit");
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);

    assert!(!app.should_quit);
    assert!(app.cmdline.is_none());
    assert_eq!(app.input.text(), "draft");
}

#[test]
fn command_line_edits_at_the_cursor() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    app.focus_input();
    app.input.enter_normal();

    app.handle_key(KeyEvent::new(KeyCode::Char(':'), KeyModifiers::NONE), &tx);
    type_text(&mut app, &tx, "hep");
    app.handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE), &tx);
    type_text(&mut app, &tx, "l");
    assert_eq!(
        app.cmdline.as_ref().map(|cmdline| cmdline.text.as_str()),
        Some("help")
    );
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);

    assert!(app.help);
}

#[test]
fn command_line_unknown_commands_keep_the_draft() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    app.focus_input();
    app.input.set_text("draft");
    app.input.enter_normal();

    app.handle_key(KeyEvent::new(KeyCode::Char(':'), KeyModifiers::NONE), &tx);
    type_text(&mut app, &tx, "nope");
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);

    assert!(app
        .error
        .as_deref()
        .is_some_and(|error| error.contains("unknown command")));
    assert!(app.cmdline.is_none());
    assert_eq!(app.input.text(), "draft");
}

#[test]
fn command_line_history_browses_previous_entries() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    app.focus_input();
    app.input.set_text("draft");
    app.input.enter_normal();

    app.handle_key(KeyEvent::new(KeyCode::Char(':'), KeyModifiers::NONE), &tx);
    type_text(&mut app, &tx, "w");
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    assert_eq!(app.status, "draft saved");
    assert_eq!(app.input.text(), "draft");

    app.handle_key(KeyEvent::new(KeyCode::Char(':'), KeyModifiers::NONE), &tx);
    assert_eq!(
        app.cmdline.as_ref().map(|cmdline| cmdline.text.as_str()),
        Some("")
    );
    app.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE), &tx);
    assert_eq!(
        app.cmdline.as_ref().map(|cmdline| cmdline.text.as_str()),
        Some("w")
    );
    app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), &tx);
    assert_eq!(
        app.cmdline.as_ref().map(|cmdline| cmdline.text.as_str()),
        Some("")
    );

    // With the command menu closed, Ctrl-P/N keep browsing history.
    app.handle_key(
        KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL),
        &tx,
    );
    assert_eq!(
        app.cmdline.as_ref().map(|cmdline| cmdline.text.as_str()),
        Some("w")
    );
    app.handle_key(
        KeyEvent::new(KeyCode::Char('n'), KeyModifiers::CONTROL),
        &tx,
    );
    assert_eq!(
        app.cmdline.as_ref().map(|cmdline| cmdline.text.as_str()),
        Some("")
    );
}

#[test]
fn command_line_tab_completes_command_names() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    app.focus_input();
    app.input.enter_normal();

    app.handle_key(KeyEvent::new(KeyCode::Char(':'), KeyModifiers::NONE), &tx);
    type_text(&mut app, &tx, "hel");
    app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE), &tx);
    assert_eq!(
        app.cmdline.as_ref().map(|cmdline| cmdline.text.as_str()),
        Some("help")
    );
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    assert!(app.help);
}

#[test]
fn command_line_esc_dismisses_menu_before_closing() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    app.focus_input();
    app.input.enter_normal();

    app.handle_key(KeyEvent::new(KeyCode::Char(':'), KeyModifiers::NONE), &tx);
    type_text(&mut app, &tx, "mod");
    assert!(!app.cmdline_menu_open());
    app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE), &tx);
    assert!(app.cmdline_menu_open());
    let text = app
        .cmdline
        .as_ref()
        .map(|cmdline| cmdline.text.clone())
        .expect("command line");

    // The first Esc closes only the popup and keeps the typed command.
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);
    assert!(!app.cmdline_menu_open());
    assert!(!app.cmdline_menu_armed);
    assert_eq!(
        app.cmdline.as_ref().map(|cmdline| cmdline.text.as_str()),
        Some(text.as_str())
    );

    // A second Esc closes the command line itself.
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);
    assert!(app.cmdline.is_none());
    assert_eq!(app.input.mode(), Mode::Normal);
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
fn command_line_w_saves_and_returns_to_normal_mode() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    app.focus_input();
    app.input.set_text("keep me");
    app.input.enter_normal();

    app.handle_key(KeyEvent::new(KeyCode::Char(':'), KeyModifiers::NONE), &tx);
    type_text(&mut app, &tx, "w");
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);

    assert_eq!(app.input.mode(), Mode::Normal);
    assert_eq!(app.input.text(), "keep me");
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
fn command_line_qa_quits_after_saving_the_draft() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    app.focus_input();
    app.input.set_text("keep me");
    app.input.enter_normal();

    app.handle_key(KeyEvent::new(KeyCode::Char(':'), KeyModifiers::NONE), &tx);
    type_text(&mut app, &tx, "qa");
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);

    assert!(app.should_quit);
    assert!(app.should_clear_active_workspace());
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
fn command_line_is_visible_by_default() {
    let mut app = app_with_panes(&["s1"]);
    app.focus_input();
    app.input.enter_normal();

    let text = render_text(&mut app, 80, 20);
    let lines: Vec<&str> = text.lines().collect();
    assert!(lines.last().unwrap().trim().is_empty(), "{text}");
    assert!(!lines.last().unwrap().contains(':'), "{text}");
    assert!(
        status_bar_row(&text).trim_start().starts_with("N · Build"),
        "{text}"
    );
}

#[test]
fn command_line_renders_below_the_status_bar() {
    let mut app = app_with_panes(&["s1"]);
    app.focus_input();
    app.input.enter_normal();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    app.handle_key(KeyEvent::new(KeyCode::Char(':'), KeyModifiers::NONE), &tx);
    type_text(&mut app, &tx, "model");

    let text = render_text(&mut app, 80, 20);
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.last().unwrap().trim_end(), ":model");
    assert!(
        status_bar_row(&text).trim_start().starts_with("C · Build"),
        "{text}"
    );

    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);
    let text = render_text(&mut app, 80, 20);
    let lines: Vec<&str> = text.lines().collect();
    assert!(lines.last().unwrap().trim().is_empty(), "{text}");
    assert!(
        status_bar_row(&text).trim_start().starts_with("N · Build"),
        "{text}"
    );
    assert!(!lines.last().unwrap().contains(":model"), "{text}");
}

#[test]
fn colon_from_the_transcript_opens_the_command_line() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    app.focus = Focus::Transcript;
    app.handle_key(KeyEvent::new(KeyCode::Char(':'), KeyModifiers::NONE), &tx);
    assert!(app.cmdline.is_some());
}

#[test]
fn ctrl_c_and_ctrl_d_quit_from_any_mode() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    for key in ['c', 'd'] {
        let mut app = App::new(None);
        app.focus_input();
        assert_eq!(app.input.mode(), Mode::Insert);
        app.handle_key(
            KeyEvent::new(KeyCode::Char(key), KeyModifiers::CONTROL),
            &tx,
        );
        assert!(app.should_quit, "Ctrl-{key} should quit from insert mode");
        assert!(!app.should_clear_active_workspace());

        let mut app = App::new(None);
        app.focus = Focus::Transcript;
        app.handle_key(
            KeyEvent::new(KeyCode::Char(key), KeyModifiers::CONTROL),
            &tx,
        );
        assert!(
            app.should_quit,
            "Ctrl-{key} should quit from the transcript"
        );
        assert!(!app.should_clear_active_workspace());
    }
}

#[test]
fn other_keys_break_the_esc_gesture() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.focus = Focus::Input;
    app.input.enter_normal();

    let esc = || KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
    app.handle_input_key(esc(), &tx);
    app.handle_input_key(esc(), &tx);
    assert_eq!(app.esc_count, 2);

    app.handle_input_key(KeyEvent::new(KeyCode::F(12), KeyModifiers::NONE), &tx);
    assert_eq!(app.esc_count, 0, "a regular key restarts the streak");

    app.handle_input_key(esc(), &tx);
    assert_eq!(app.esc_count, 1);
    assert!(matches!(app.focus, Focus::Input));
}

#[test]
fn transcript_leader_matches_the_prompt_leader() {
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
    app.focus = Focus::Transcript;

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
    app.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE), &tx);
    assert!(app.picker.is_none(), "leader+a is not the command palette");
    assert_eq!(app.status, "no pending approvals");

    app.handle_key(
        KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL),
        &tx,
    );
    assert!(
        app.git_changes.enabled,
        "Ctrl-g opens the git window, not the old picker"
    );
    app.toggle_git_changes();

    app.picker = None;
    app.handle_key(
        KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL),
        &tx,
    );
    assert!(matches!(
        app.picker.as_ref().map(|picker| picker.kind),
        Some(PickerKind::Commands)
    ));

    app.picker = None;
    app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
    app.handle_key(KeyEvent::new(KeyCode::Char('?'), KeyModifiers::NONE), &tx);
    assert!(!app.help, "leader+? no longer opens help");
    app.handle_key(KeyEvent::new(KeyCode::Char('?'), KeyModifiers::NONE), &tx);
    assert!(app.cmdline.is_some(), "bare ? opens the command line");
    assert!(!app.help, "? no longer opens help");
    app.cmdline = None;
    app.handle_key(KeyEvent::new(KeyCode::F(1), KeyModifiers::NONE), &tx);
    assert!(app.help, "F1 still opens help");
}

#[test]
fn leader_hint_disappears_on_the_next_key() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    app.focus = Focus::Transcript;
    app.status = "previous status".into();

    app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
    assert!(app.pending_leader);
    assert!(app.status.starts_with("leader:"));

    // An unknown leader key still dismisses the hint and restores the
    // status that was visible before `<Space>`.
    app.handle_key(KeyEvent::new(KeyCode::Char('z'), KeyModifiers::NONE), &tx);
    assert!(!app.pending_leader);
    assert_eq!(app.status, "previous status");
    let text = render_text(&mut app, 80, 20);
    assert!(!text.contains("leader:"), "{text}");

    // A working leader action also replaces the hint rather than leaving
    // it on screen.
    app.focus = Focus::Transcript;
    app.status = "previous status".into();
    app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
    app.handle_key(KeyEvent::new(KeyCode::Char('v'), KeyModifiers::NONE), &tx);
    assert_eq!(app.layout, PaneLayout::Horizontal);
    let text = render_text(&mut app, 80, 20);
    assert!(!text.contains("leader:"), "{text}");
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
fn shift_z_quits_from_prompt_normal_mode() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("s1", "one", "/tmp"),
        Vec::new(),
    ));
    app.focused = 0;
    app.focus_input();
    app.input.enter_normal();

    app.handle_key(KeyEvent::new(KeyCode::Char('Z'), KeyModifiers::SHIFT), &tx);
    assert!(app.should_quit);
}

#[test]
fn new_worktree_moves_the_focused_session_and_warns_when_it_already_has_one() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("s1", "one", "/tmp"),
        Vec::new(),
    ));
    app.focused = 0;

    app.run_action("new-worktree", &tx);
    match rx.try_recv().expect("worktree command") {
        Command::CreateWorktree { session_id, name } => {
            assert_eq!(session_id, "s1");
            assert!(name.is_none());
        }
        _ => panic!("expected a worktree command"),
    }

    let mut moved = app.views[0].session.clone();
    moved.worktree = Some("/tmp/.worktrees/one".into());
    app.handle_event(Event::Updated(moved), &tx);

    app.run_action("new-worktree", &tx);
    assert!(
        rx.try_recv().is_err(),
        "an existing worktree must not create another one"
    );
    assert_eq!(app.status, "this session already has a worktree");
}

#[test]
fn new_session_reuses_the_focused_worktree_without_creating_one() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    let mut session = Session::new("s1", "one", "/tmp/repo/.worktrees/feat/src");
    session.worktree = Some("/tmp/repo/.worktrees/feat".into());
    app.views.push(SessionView::new(session, Vec::new()));
    app.focused = 0;

    app.new_session(&tx);
    match rx.try_recv().expect("create command") {
        Command::Create {
            worktree,
            cwd,
            name,
            ..
        } => {
            assert_eq!(worktree, Some(false), "must never create a second worktree");
            assert_eq!(
                cwd,
                Some(std::path::PathBuf::from("/tmp/repo/.worktrees/feat/src"))
            );
            assert_eq!(name, None);
        }
        _ => panic!("expected a create command"),
    }
    assert!(!app.commands.iter().any(|spec| spec.name == "new-shared"));
    assert!(app.handle_command_text("/new-shared", &tx, false));
    assert!(app
        .error
        .as_deref()
        .is_some_and(|error| error.contains("unknown command /new-shared")));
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
fn leader_n_keeps_the_prompt_in_normal_mode_after_attaching() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("s1", "one", "/tmp"),
        Vec::new(),
    ));
    app.focused = 0;
    app.focus_input();
    app.input.enter_normal();
    app.input_session = Some("s1".to_string());

    app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
    app.handle_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE), &tx);

    let created = Session::new("s2", "two", "/tmp");
    app.handle_event(Event::Created(created.clone()), &tx);
    app.handle_event(
        Event::Attached(AttachResult {
            session: created,
            events: Vec::new(),
            has_more: false,
            queued: Vec::new(),
            goal: None,
        }),
        &tx,
    );
    app.tick(&tx);

    assert_eq!(app.focused, 1);
    assert!(matches!(app.focus, Focus::Input));
    assert_eq!(app.input.mode(), Mode::Normal);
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
fn prompt_normal_mode_matches_transcript_for_tui_actions() {
    fn pane_app() -> App {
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
        app.keybinds = Keybinds::from_config(&std::collections::BTreeMap::from([(
            "help".to_string(),
            "F2".to_string(),
        )]));
        app
    }

    #[derive(Debug, PartialEq, Eq)]
    struct Snapshot {
        help: bool,
        processes: bool,
        picker: Option<u8>,
        panes: usize,
        focused: usize,
        scroll: Option<(usize, bool)>,
        leader: bool,
    }

    fn snapshot(app: &App) -> Snapshot {
        Snapshot {
            help: app.help,
            processes: app.process_view.is_some(),
            picker: app.picker.as_ref().map(|picker| picker.kind as u8),
            panes: app.views.len(),
            focused: app.focused,
            scroll: app.focused_view().map(|view| (view.scroll, view.follow)),
            leader: app.pending_leader,
        }
    }

    let scenarios = vec![
        vec![KeyEvent::new(KeyCode::Char('?'), KeyModifiers::SHIFT)],
        vec![KeyEvent::new(KeyCode::Char('#'), KeyModifiers::SHIFT)],
        vec![KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE)],
        vec![KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL)],
        vec![KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL)],
        vec![
            KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL),
        ],
        vec![KeyEvent::new(KeyCode::F(2), KeyModifiers::NONE)],
        vec![
            KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE),
        ],
        vec![
            KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE),
        ],
        vec![
            KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Char('b'), KeyModifiers::NONE),
        ],
        vec![
            KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Char('?'), KeyModifiers::SHIFT),
        ],
        vec![
            KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
        ],
    ];

    for keys in scenarios {
        let (pane_tx, _pane_rx) = tokio::sync::mpsc::unbounded_channel();
        let (prompt_tx, _prompt_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut pane = pane_app();
        pane.focus = Focus::Transcript;
        let mut prompt = pane_app();
        prompt.focus_input();
        prompt.input.enter_normal();

        for key in keys.clone() {
            pane.handle_key(key, &pane_tx);
            prompt.handle_key(key, &prompt_tx);
        }

        assert_eq!(
            snapshot(&pane),
            snapshot(&prompt),
            "transcript and prompt normal mode disagreed on {keys:?}"
        );
    }
}

#[test]
fn config_remaps_global_and_leader_actions() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    for id in ["s1", "s2"] {
        app.views
            .push(SessionView::new(Session::new(id, id, "/tmp"), Vec::new()));
    }
    app.focused = 0;
    app.focus = Focus::Transcript;
    app.keybinds = Keybinds::from_config(&std::collections::BTreeMap::from([
        ("sessions".to_string(), "C-t".to_string()),
        ("new_session".to_string(), "leader N".to_string()),
        ("help".to_string(), "F2".to_string()),
        ("close_pane".to_string(), "C-q".to_string()),
        ("quit".to_string(), "C-x".to_string()),
    ]));

    // The sessions override replaces the leader-o default, and Ctrl-G opens the
    // git window. Ctrl-T wins over reasoning because overrides are matched
    // first.
    app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
    app.handle_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::NONE), &tx);
    assert!(app.picker.is_none());
    app.handle_key(
        KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL),
        &tx,
    );
    assert!(app.git_changes.enabled, "Ctrl-g opens the git window");
    app.toggle_git_changes();
    app.handle_key(
        KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL),
        &tx,
    );
    assert!(matches!(
        app.picker.as_ref().map(|picker| picker.kind),
        Some(PickerKind::Sessions)
    ));
    app.picker = None;
    // Picker queries queued while the overlays opened must not mask the
    // Create command below.
    while rx.try_recv().is_ok() {}

    // Leader actions can be remapped independently of the prefix.
    app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
    app.handle_key(KeyEvent::new(KeyCode::Char('N'), KeyModifiers::SHIFT), &tx);
    assert!(matches!(rx.try_recv(), Ok(Command::Create { .. })));

    // F1 is replaced by F2.
    app.handle_key(KeyEvent::new(KeyCode::F(2), KeyModifiers::NONE), &tx);
    assert!(app.help);
    app.help = false;
    app.handle_key(KeyEvent::new(KeyCode::F(1), KeyModifiers::NONE), &tx);
    assert!(!app.help);

    // q and Z are inert after their actions move elsewhere.
    app.handle_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE), &tx);
    assert_eq!(app.views.len(), 2);
    app.handle_key(KeyEvent::new(KeyCode::Char('Z'), KeyModifiers::SHIFT), &tx);
    assert!(!app.should_quit);
    app.handle_key(
        KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
        &tx,
    );
    assert!(!app.should_quit);

    app.handle_key(
        KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL),
        &tx,
    );
    assert_eq!(app.views.len(), 1);
    app.handle_key(
        KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL),
        &tx,
    );
    assert!(app.should_quit);
}

#[test]
fn config_leader_prefix_replaces_space() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("s1", "one", "/tmp"),
        Vec::new(),
    ));
    app.focused = 0;
    app.focus = Focus::Transcript;
    app.keybinds = Keybinds::from_config(&std::collections::BTreeMap::from([
        ("leader".to_string(), "C-b".to_string()),
        ("new_session".to_string(), "leader n".to_string()),
    ]));

    // Space is no longer a leader; the old chord must stay inert.
    app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
    assert!(!app.pending_leader);
    app.handle_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE), &tx);
    assert!(rx.try_recv().is_err());

    // Ctrl-B is now the leader, even though it is also a default page-up
    // binding; the leader prefix has priority.
    app.handle_key(
        KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL),
        &tx,
    );
    assert!(app.pending_leader);
    app.handle_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE), &tx);
    assert!(matches!(rx.try_recv(), Ok(Command::Create { .. })));
}

#[test]
fn config_bare_letter_is_normal_only() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("s1", "one", "/tmp"),
        Vec::new(),
    ));
    app.focused = 0;
    app.focus = Focus::Transcript;
    app.keybinds = Keybinds::from_config(&std::collections::BTreeMap::from([(
        "sessions".to_string(),
        "o".to_string(),
    )]));

    app.handle_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::NONE), &tx);
    assert!(matches!(
        app.picker.as_ref().map(|picker| picker.kind),
        Some(PickerKind::Sessions)
    ));
    app.picker = None;

    // In insert mode the bare letter types instead of opening the picker.
    app.focus_input();
    app.handle_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::NONE), &tx);
    assert_eq!(app.input.text(), "o");
    assert!(app.picker.is_none());
}

#[test]
fn prompt_normal_mode_ctrl_b_f_page_the_transcript() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let events: Vec<_> = (1..=30)
        .map(|seq| {
            SessionEvent::new(
                "s1",
                seq,
                EventKind::UserMessage,
                serde_json::json!({ "text": format!("turn {seq}") }),
            )
        })
        .collect();
    let mut app = App::new(None);
    app.views
        .push(SessionView::new(Session::new("s1", "one", "/tmp"), events));
    app.focused = 0;
    app.connected = true;
    app.focus_input();
    app.input.enter_normal();
    let _ = render_text(&mut app, 80, 12);
    let max = app.views[0]
        .line_count
        .saturating_sub(app.pane_areas[0].height.saturating_sub(1) as usize);
    app.views[0].follow = true;

    // Already at the tail: paging down keeps following.
    app.handle_key(
        KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL),
        &tx,
    );
    assert_eq!(app.views[0].scroll, max);
    assert!(app.views[0].follow);

    // Paging up pauses follow, and paging back down resumes it.
    app.handle_key(
        KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL),
        &tx,
    );
    assert_eq!(app.views[0].scroll, max.saturating_sub(10));
    assert!(!app.views[0].follow);
    app.handle_key(
        KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL),
        &tx,
    );
    assert_eq!(app.views[0].scroll, max);
    assert!(app.views[0].follow);
}

#[test]
fn scrolling_near_the_tail_resumes_following() {
    let events: Vec<_> = (1..=30)
        .map(|seq| {
            SessionEvent::new(
                "s1",
                seq,
                EventKind::UserMessage,
                serde_json::json!({ "text": format!("turn {seq}") }),
            )
        })
        .collect();
    let mut app = App::new(None);
    app.views
        .push(SessionView::new(Session::new("s1", "one", "/tmp"), events));
    app.focused = 0;
    app.connected = true;
    let _ = render_text(&mut app, 80, 12);
    let max = app.views[0]
        .line_count
        .saturating_sub(app.pane_areas[0].height.saturating_sub(1) as usize);

    // A wheel-up from the tail pauses exactly one line above it.
    app.views[0].follow = true;
    app.views[0].scroll = 0;
    app.scroll_focused(-1);
    assert_eq!(app.views[0].scroll, max.saturating_sub(1));
    assert!(!app.views[0].follow);

    // One line down is still paused; two lines from the tail re-attaches.
    app.views[0].scroll = max.saturating_sub(4);
    app.views[0].follow = false;
    app.scroll_focused(1);
    assert_eq!(app.views[0].scroll, max.saturating_sub(3));
    assert!(!app.views[0].follow);
    app.scroll_focused(1);
    assert_eq!(app.views[0].scroll, max);
    assert!(app.views[0].follow);
}

#[test]
fn scrolling_up_an_empty_transcript_keeps_following() {
    let mut app = app_with_panes(&["s1"]);
    app.focused = 0;
    app.views[0].follow = true;
    app.scroll_focused(-3);
    assert_eq!(app.views[0].scroll, 0);
    assert!(app.views[0].follow);
}

#[test]
fn ctrl_b_f_page_dialog_overlays() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let control = |ch| KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL);

    // Help filter results.
    let mut app = App::new(None);
    app.open_help();
    let help_last = help_entry_count("").saturating_sub(1);
    app.handle_key(control('f'), &tx);
    assert_eq!(app.help_selected, 8.min(help_last));
    app.handle_key(control('b'), &tx);
    assert_eq!(app.help_selected, 0);
    app.help = false;

    // Picker rows.
    app.sessions = (0..15)
        .map(|i| Session::new(format!("s{i}"), format!("s{i}"), "/tmp"))
        .collect();
    app.open_picker(PickerKind::Sessions, &tx);
    assert_eq!(app.picker.as_ref().unwrap().selected, 0);
    app.handle_key(control('f'), &tx);
    assert_eq!(app.picker.as_ref().unwrap().selected, 10);
    app.handle_key(control('b'), &tx);
    assert_eq!(app.picker.as_ref().unwrap().selected, 0);
    app.picker = None;

    // Cross-session approval inbox.
    app.inbox = Some(InboxView {
        items: (0..15)
            .map(|i| InboxItem {
                session_id: format!("s{i}"),
                session_name: format!("s{i}"),
                tool: "exec_command".into(),
                summary: format!("item {i}"),
                kind: PendingKind::Tool,
            })
            .collect(),
        cursor: 0,
    });
    app.handle_key(control('f'), &tx);
    assert_eq!(app.inbox.as_ref().unwrap().cursor, 10);
    app.handle_key(control('b'), &tx);
    assert_eq!(app.inbox.as_ref().unwrap().cursor, 0);
    app.inbox = None;

    // Background process output.
    let mut processes = ProcessView::new("s1".into());
    processes.processes = (0..15)
        .map(|i| ProcessInfo {
            id: format!("p{i}"),
            session_id: "s1".into(),
            command: format!("cmd {i}"),
            cwd: "/tmp".into(),
            pid: i as u32,
            status: ProcessStatus::Running,
            exit_code: None,
            started_ms: 0,
            ended_ms: None,
            bytes: 0,
            truncated: false,
            log: String::new(),
        })
        .collect();
    processes.scroll = 100;
    app.process_view = Some(processes);
    app.handle_key(control('f'), &tx);
    assert_eq!(app.process_view.as_ref().unwrap().scroll, 80);
    app.handle_key(control('b'), &tx);
    assert_eq!(app.process_view.as_ref().unwrap().scroll, 100);
    app.process_view = None;

    // `/btw` side-question overlay.
    app.btw = Some(BtwView {
        session_id: "s1".into(),
        btw_id: "b1".into(),
        question: "why?".into(),
        text: "answer".into(),
        error: None,
        done: true,
        scroll: 0,
    });
    app.handle_key(control('f'), &tx);
    assert_eq!(app.btw.as_ref().unwrap().scroll, 8);
    app.handle_key(control('b'), &tx);
    assert_eq!(app.btw.as_ref().unwrap().scroll, 0);

    // Diff review.
    let mut diff_app = app_with_hunks(
        (0..20)
            .map(|i| hunk(i, "@@ -1 +1 @@", &["@@ -1 +1 @@", "-a", "+A"]))
            .collect(),
    );
    diff_app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE), &tx);
    assert!(diff_app.diff_view.is_some());
    diff_app.handle_key(control('f'), &tx);
    assert_eq!(diff_app.diff_view.as_ref().unwrap().scroll, 10);
    diff_app.handle_key(control('b'), &tx);
    assert_eq!(diff_app.diff_view.as_ref().unwrap().scroll, 0);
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
fn normal_mode_enter_promotes_the_focused_session() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    for focus in [Focus::Transcript, Focus::Input] {
        let mut app = app_with_panes(&["a", "b", "c"]);
        app.focused = 2;
        if focus == Focus::Input {
            app.focus_input();
            app.input.enter_normal();
        } else {
            app.focus = Focus::Transcript;
        }

        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
        assert_eq!(view_order(&app), vec!["c", "a", "b"]);
        assert_eq!(app.focused, 0);
        assert_eq!(app.focused_session_id().as_deref(), Some("c"));
        assert!(app.focus == focus, "Enter changed the focus");
        assert_eq!(app.status, "session c promoted to first");
        if focus == Focus::Input {
            assert_eq!(app.input.mode(), Mode::Normal);
        }
    }
}

#[test]
fn ctrl_w_still_deletes_a_word_in_insert_mode() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1", "s2"]);
    app.focused = 0;
    app.focus_input();
    type_text(&mut app, &tx, "one two");

    app.handle_key(
        KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL),
        &tx,
    );
    assert_eq!(app.focused, 0);
    assert_eq!(app.input.text(), "one ");
}

#[test]
fn leader_o_opens_the_session_picker() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.focus_input();
    app.handle_input_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);

    app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
    app.handle_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::NONE), &tx);
    assert!(matches!(
        app.picker.as_ref().map(|picker| picker.kind),
        Some(PickerKind::Sessions)
    ));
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
fn picker_accepts_ctrl_j_and_ctrl_k() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.sessions = vec![
        Session::new("s1", "one", "/tmp"),
        Session::new("s2", "two", "/tmp"),
        Session::new("s3", "three", "/tmp"),
    ];
    app.open_picker(PickerKind::Sessions, &tx);
    assert_eq!(app.picker.as_ref().unwrap().selected, 0);

    app.handle_picker_key(
        KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL),
        &tx,
    );
    assert_eq!(app.picker.as_ref().unwrap().selected, 1);
    app.handle_picker_key(
        KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL),
        &tx,
    );
    assert_eq!(app.picker.as_ref().unwrap().selected, 0);
}

#[test]
fn list_overlays_wrap_stepping_past_either_end() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let control = |ch| KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL);

    // Picker rows: k on the first row lands on the last, j on the last row
    // comes back to the first.
    let mut app = App::new(None);
    app.sessions = vec![
        Session::new("s1", "one", "/tmp"),
        Session::new("s2", "two", "/tmp"),
        Session::new("s3", "three", "/tmp"),
    ];
    app.open_picker(PickerKind::Sessions, &tx);
    app.handle_picker_key(control('k'), &tx);
    assert_eq!(app.picker.as_ref().unwrap().selected, 2);
    app.handle_picker_key(control('j'), &tx);
    assert_eq!(app.picker.as_ref().unwrap().selected, 0);
    // Legacy terminals report Ctrl-J as Ctrl-Enter; it also steps forward.
    app.handle_picker_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL), &tx);
    assert_eq!(app.picker.as_ref().unwrap().selected, 1);
    app.picker = None;

    // Help filter results.
    app.open_help();
    let last = help_entry_count("").saturating_sub(1);
    app.handle_key(control('k'), &tx);
    assert_eq!(app.help_selected, last);
    app.handle_key(control('n'), &tx);
    assert_eq!(app.help_selected, 0);
    app.handle_key(control('p'), &tx);
    assert_eq!(app.help_selected, last);
    app.help = false;

    // Cross-session approval inbox.
    app.inbox = Some(InboxView {
        items: (0..3)
            .map(|i| InboxItem {
                session_id: format!("s{i}"),
                session_name: format!("s{i}"),
                tool: "exec_command".into(),
                summary: format!("item {i}"),
                kind: PendingKind::Tool,
            })
            .collect(),
        cursor: 0,
    });
    app.handle_key(control('k'), &tx);
    assert_eq!(app.inbox.as_ref().unwrap().cursor, 2);
    app.handle_key(control('j'), &tx);
    assert_eq!(app.inbox.as_ref().unwrap().cursor, 0);
    app.inbox = None;

    // Background process list.
    let mut processes = ProcessView::new("s1".into());
    processes.processes = (0..3)
        .map(|i| ProcessInfo {
            id: format!("p{i}"),
            session_id: "s1".into(),
            command: format!("cmd {i}"),
            cwd: "/tmp".into(),
            pid: i as u32,
            status: ProcessStatus::Running,
            exit_code: None,
            started_ms: 0,
            ended_ms: None,
            bytes: 0,
            truncated: false,
            log: String::new(),
        })
        .collect();
    app.process_view = Some(processes);
    app.handle_key(control('p'), &tx);
    assert_eq!(app.process_view.as_ref().unwrap().cursor, 2);
    app.handle_key(control('n'), &tx);
    assert_eq!(app.process_view.as_ref().unwrap().cursor, 0);
    app.process_view = None;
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
fn status_bar_keeps_every_session_mode_aligned() {
    fn left(app: &App) -> String {
        app.status_bar_left()
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    let mut app = App::new(None);
    app.connected = true;
    app.views.push(SessionView::new(
        Session::new("s1", "one", "/tmp"),
        Vec::new(),
    ));
    app.focused = 0;
    app.views[0].session.model = Some("llmgate/deepseek/deepseek-v4.1-flash#high".into());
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

    app.views[0].session.mode = SessionMode::Build;
    let reference = left(&app);
    assert_eq!(
        reference,
        " N · Build · □ · deepseek-v4.1-flash · llmgate · high"
    );
    let first_dot = reference.find('·').expect("separator");

    // Every label is padded to Build's width, so neither the total line
    // length nor the first separator moves when the mode changes.
    for mode in [SessionMode::Plan, SessionMode::Auto, SessionMode::Full] {
        app.views[0].session.mode = mode;
        let line = left(&app);
        assert_eq!(line.len(), reference.len(), "{mode:?}: {line}");
        assert_eq!(line.find('·'), Some(first_dot), "{mode:?}: {line}");
        assert_eq!(
            app.status_bar_left().spans[2].content.chars().count(),
            SESSION_MODE_WIDTH,
            "{mode:?}"
        );
    }
}

#[test]
fn status_bar_keeps_the_interrupt_policy_out_of_the_badge_row() {
    let mut app = App::new(None);
    app.connected = true;
    let mut session = Session::new("s1", "one", "/tmp");
    session.model = Some("llmgate/deepseek/deepseek-v4.1-flash#high".into());
    app.views.push(SessionView::new(session, Vec::new()));
    app.focused = 0;

    // `/interrupt` is opt-in: the status bar ends at the reasoning effort and
    // never gains a policy badge, whatever the session is set to.
    for policy in [
        InterruptPolicy::Focused,
        InterruptPolicy::Never,
        InterruptPolicy::Always,
    ] {
        app.views[0].session.interrupt = policy;
        let line = line_text(&app.status_bar_left());
        assert!(line.ends_with("high"), "{policy:?}: {line}");
        assert!(!line.contains("focused"), "{policy:?}: {line}");
        assert!(!line.contains("always"), "{policy:?}: {line}");
        assert!(!line.contains("never"), "{policy:?}: {line}");
    }
}

#[test]
fn status_bar_colors_every_session_mode_differently() {
    let mut app = App::new(None);
    app.connected = true;
    app.views.push(SessionView::new(
        Session::new("s1", "one", "/tmp"),
        Vec::new(),
    ));
    app.focused = 0;

    let mut colors = Vec::new();
    for mode in [
        SessionMode::Plan,
        SessionMode::Build,
        SessionMode::Auto,
        SessionMode::Full,
    ] {
        app.views[0].session.mode = mode;
        let line = app.status_bar_left();
        let badge = &line.spans[2];
        assert_eq!(badge.content.trim(), mode.label());
        colors.push(badge.style.fg.expect("mode badge color"));
    }
    for (index, color) in colors.iter().enumerate() {
        for other in &colors[index + 1..] {
            assert_ne!(color, other, "{colors:?}");
        }
    }
}

#[test]
fn badge_text_contrasts_with_light_and_dark_accents() {
    assert_eq!(
        badge_text_color(Color::Rgb(250, 250, 250)),
        COMPOSER_BADGE_TEXT
    );
    assert_eq!(
        badge_text_color(Color::Rgb(3, 47, 98)),
        COMPOSER_BADGE_TEXT_LIGHT
    );
    assert_eq!(badge_text_color(Color::Cyan), COMPOSER_BADGE_TEXT);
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
fn prompt_header_uses_icon_for_idle_and_animated_running() {
    let mut app = App::new(None);
    assert_eq!(app.status_glyph(SessionStatus::Idle), "□");
    assert_eq!(app.status_glyph(SessionStatus::Running), "⠋");
    app.spinner = 1;
    assert_eq!(app.status_glyph(SessionStatus::Running), "⠙");
    app.spinner = 2;
    assert_eq!(app.status_glyph(SessionStatus::Running), "⠹");
    app.spinner = 3;
    assert_eq!(app.status_glyph(SessionStatus::Running), "⠸");
    app.spinner = 9;
    assert_eq!(app.status_glyph(SessionStatus::Running), "⠏");
    app.spinner = 10;
    assert_eq!(app.status_glyph(SessionStatus::Running), "⠋");
    assert_eq!(
        app.status_glyph(SessionStatus::AwaitingApproval),
        "⚠ awaiting_approval"
    );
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
fn a_finished_background_session_shows_an_orange_icon_until_viewed() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["a", "b"]);
    app.layout = PaneLayout::Tabby;
    app.focused = 0;
    app.notification(turn_completed("b", None, false), &tx);
    assert!(app.views[1].unread);

    let backend = ratatui::backend::TestBackend::new(80, 20);
    let mut terminal = ratatui::Terminal::new(backend).unwrap();
    terminal.draw(|frame| app.draw(frame)).unwrap();
    let icons: Vec<_> = terminal
        .backend()
        .buffer()
        .content
        .iter()
        .filter(|cell| cell.symbol() == "□")
        .map(|cell| cell.fg)
        .collect();
    let unseen = status_icon_color(SessionStatus::Idle, true, app.theme);
    let seen = status_icon_color(SessionStatus::Idle, false, app.theme);
    assert_ne!(unseen, seen, "the two states need distinct colours");
    assert!(
        icons.contains(&unseen),
        "the unseen finished session keeps the orange icon"
    );
    assert!(icons.contains(&seen), "the focused session's icon is green");

    // Looking at the pane marks the turn as seen, so the orange goes away.
    app.focus_pane(1);
    terminal.draw(|frame| app.draw(frame)).unwrap();
    assert!(
        terminal
            .backend()
            .buffer()
            .content
            .iter()
            .filter(|cell| cell.symbol() == "□")
            .all(|cell| cell.fg == composer_success(app.theme)),
        "viewing the finished session turns its icon green"
    );
}

#[test]
fn a_config_problem_is_reported_before_the_first_frame() {
    let mut app = App::new(None);
    app.report_config_problem("theme.preset \"nope\" is unknown".into(), false);
    assert_eq!(app.status, "config warning");
    assert!(
        app.config_problem().unwrap().contains("unknown"),
        "the dialog carries the detail"
    );
    assert!(!app.quit_on_dismiss, "a warning leaves the session usable");

    // A successful request must not clear the report: unlike `error`, this is
    // the only record of a setting that was ignored.
    app.hello = Some(eix_core::HelloResult {
        version: "test".into(),
        pid: 1,
        protocol: 1,
        model: "m".into(),
        base_url: "http://127.0.0.1:1/v1".into(),
        sessions: 0,
        max_parallel_subagents: 1,
    });
    assert!(app.config_problem().is_some(), "hello must not clear it");

    app.report_config_problem("cannot parse config".into(), true);
    assert_eq!(app.status, "config error");
    assert!(!app.quit_on_dismiss);

    app.report_disconnect("daemon did not start".into());
    assert_eq!(app.status, "daemon stopped");
    assert_eq!(app.error_message(), Some("daemon did not start"));
    assert!(
        app.quit_on_dismiss,
        "with no daemon left the dialog is the only thing to close"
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
fn spinner_advances_by_elapsed_time_not_tick_count() {
    let mut app = App::new(None);
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    // A tick delayed by a streaming burst (or a slow draw) must catch up on the
    // frames it missed instead of repeating one frame or slowing down.
    app.spinner_at = Instant::now() - Duration::from_millis(350);
    app.tick(&tx);
    assert_eq!(app.spinner, 3);
    // The tick right after it has no frame due yet.
    app.tick(&tx);
    assert_eq!(app.spinner, 3);
}

#[test]
fn status_bar_shows_git_branch_without_worktree_badge() {
    let mut app = App::new(None);
    let cwd = std::path::PathBuf::from("/tmp/eix-repo");
    let mut session = Session::new("s1", "one", cwd.clone());
    session.worktree = Some(cwd.join(".worktrees/feat"));
    app.views.push(SessionView::new(session, Vec::new()));
    app.focused = 0;
    app.git_cwd = Some(cwd);
    app.git_branch = Some("eix/feat".into());
    app.git_checked = Some(Instant::now());

    let workspace = app.status_bar_workspace().expect("workspace");
    let workspace = line_text(&workspace);
    assert!(workspace.contains("eix-repo"), "{workspace}");
    assert!(workspace.contains("eix/feat"), "{workspace}");
    assert!(
        app.status_bar_middle().is_none(),
        "a worktree badge should not occupy the status line"
    );

    // A cached branch for another cwd must not leak into this session.
    app.git_cwd = Some(std::path::PathBuf::from("/tmp/other"));
    let workspace = app.status_bar_workspace().expect("workspace");
    let workspace = line_text(&workspace);
    assert!(!workspace.contains("eix/feat"), "{workspace}");
}

#[test]
fn mode_feedback_stays_out_of_toasts() {
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("s1", "one", "/tmp"),
        Vec::new(),
    ));
    app.focused = 0;

    app.status = "mode: full".into();
    let text = render_text(&mut app, 80, 20);
    let bar = status_bar_row(&text);
    assert!(!bar.contains("mode: full"), "{bar}");
    assert!(
        !text
            .lines()
            .nth(1)
            .is_some_and(|line| line.contains("mode: full")),
        "{text}"
    );
    assert!(app.status_bar_middle().is_none());
    assert!(app.toasts.is_empty());

    app.integrations.insert(
        "s1".into(),
        IntegrationState {
            session_id: "s1".into(),
            status: IntegrationStatus::Merged,
            ..IntegrationState::default()
        },
    );
    app.status = "integration · merged".into();
    let text = render_text(&mut app, 80, 20);
    assert!(!text.contains("integration · merged"), "{text}");
    assert!(app.status_bar_middle().is_none());
    assert!(app.toasts.is_empty());
}

#[test]
fn command_feedback_stays_out_of_toasts() {
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("s1", "one", "/tmp"),
        Vec::new(),
    ));
    app.focused = 0;
    for status in [
        "patch applied: go/main.go",
        "patch staged: go/main.go",
        "process abcd1234 started: go test",
        "process abcd1234 exited (0)",
        "running shell command…",
        "reading shell output…",
        "approval sent",
        "answer sent",
        "answered: Option A",
        "draft saved",
        "config reloaded",
        "no changes",
    ] {
        app.status = status.into();
        let text = render_text(&mut app, 80, 20);
        assert!(
            !text
                .lines()
                .nth(1)
                .is_some_and(|line| line.contains(status)),
            "{status}: {text}"
        );
        let bar = status_bar_row(&text);
        assert!(!bar.contains(status), "{status}: {bar}");
        assert!(app.status_bar_middle().is_none(), "{status}");
        assert!(app.toasts.is_empty(), "{status}");
    }
}

#[test]
fn config_reload_finishes_with_a_top_right_toast() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);

    app.handle_event(
        Event::ConfigReloaded {
            paths: vec!["/tmp/global.yaml".into(), "/tmp/project.yaml".into()],
            max_parallel_subagents: 8,
        },
        &tx,
    );

    assert_eq!(app.status, "config reloaded (2 layer(s))");
    assert_eq!(app.subagent_concurrency, 8);
    let toast = app.toasts.last().expect("reload toast");
    assert_eq!(toast.text, "config reloaded (2 layer(s))");
    assert_eq!(toast.tone, ToastTone::Success);

    let text = render_text(&mut app, 80, 20);
    assert!(
        text.lines()
            .nth(1)
            .is_some_and(|line| line.contains("config reloaded (2 layer(s))")),
        "{text}"
    );
}

#[test]
fn config_reload_refreshes_user_commands() {
    let dir = std::env::temp_dir().join(format!(
        "eix-commands-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let commands_dir = dir.join(".eix/cmds");
    std::fs::create_dir_all(&commands_dir).unwrap();
    std::fs::write(commands_dir.join("live.md"), "first\n").unwrap();

    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("s1", "one", dir.clone()),
        Vec::new(),
    ));
    app.focused = 0;
    app.set_compat(eix_core::CompatConfig::default());

    let template = |app: &App, name: &str| {
        app.commands
            .iter()
            .find(|spec| spec.name == name)
            .and_then(|spec| spec.template.clone())
    };
    assert_eq!(template(&app, "live").as_deref(), Some("first"));

    std::fs::write(commands_dir.join("live.md"), "second\n").unwrap();
    std::fs::write(commands_dir.join("new.md"), "new\n").unwrap();
    app.handle_event(
        Event::ConfigReloaded {
            paths: Vec::new(),
            max_parallel_subagents: 4,
        },
        &tx,
    );

    assert_eq!(template(&app, "live").as_deref(), Some("second"));
    assert_eq!(template(&app, "new").as_deref(), Some("new"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn prompt_normal_mode_tab_cycles_modes() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("s1", "one", "/tmp"),
        Vec::new(),
    ));
    app.focused = 0;
    app.focus_input();
    app.status = "ready".into();
    app.handle_input_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);

    app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE), &tx);
    assert_eq!(app.views[0].session.mode, SessionMode::Auto);
    // The mode lives in the status bar, not in the transient app status.
    assert_eq!(app.status, "ready");
    match rx.try_recv().expect("set auto mode") {
        Command::SetMode {
            session_id,
            mode,
            temporary,
        } => {
            assert_eq!(session_id, "s1");
            assert_eq!(mode, SessionMode::Auto);
            assert!(!temporary);
        }
        _ => panic!("unexpected command"),
    }

    app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE), &tx);
    assert_eq!(app.views[0].session.mode, SessionMode::Full);
    assert_eq!(app.status, "ready");
    match rx.try_recv().expect("set full mode") {
        Command::SetMode {
            session_id, mode, ..
        } => {
            assert_eq!(session_id, "s1");
            assert_eq!(mode, SessionMode::Full);
        }
        _ => panic!("unexpected command"),
    }
}

#[test]
fn prompt_normal_mode_shift_tab_cycles_backward() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("s1", "one", "/tmp"),
        Vec::new(),
    ));
    app.focused = 0;
    app.focus_input();
    app.status = "ready".into();
    app.handle_input_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);

    // Build → Plan → Chat. The reverse walk stays available from the
    // prompt without a round-trip through the transcript.
    for (key, expected) in [
        (
            KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT),
            SessionMode::Plan,
        ),
        (
            KeyEvent::new(KeyCode::Tab, KeyModifiers::SHIFT),
            SessionMode::Chat,
        ),
    ] {
        app.handle_input_key(key, &tx);
        assert_eq!(app.views[0].session.mode, expected);
        assert_eq!(app.status, "ready");
        match rx.try_recv().expect("set mode") {
            Command::SetMode {
                session_id, mode, ..
            } => {
                assert_eq!(session_id, "s1");
                assert_eq!(mode, expected);
            }
            _ => panic!("unexpected command"),
        }
    }
}

#[test]
fn switching_a_manual_mode_to_build_restores_write_access() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    let mut session = Session::new("s1", "one", "/tmp");
    session.mode = SessionMode::Plan;
    session.agent = Some("reviewer".into());
    app.views.push(SessionView::new(session, Vec::new()));
    app.focused = 0;

    app.toggle_mode(&tx);

    assert_eq!(app.views[0].session.mode, SessionMode::Build);
    // The custom agent stays selected; mode is independent of the agent.
    assert_eq!(app.views[0].session.agent.as_deref(), Some("reviewer"));
    match rx.try_recv().expect("set build mode") {
        Command::SetMode { mode, .. } => assert_eq!(mode, SessionMode::Build),
        _ => panic!("unexpected command"),
    }
}

#[test]
fn tab_and_shift_tab_cycle_modes_but_never_switch_sessions() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1", "s2"]);
    app.focus = Focus::Transcript;

    app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE), &tx);
    assert_eq!(app.views[0].session.mode, SessionMode::Auto);
    match rx.try_recv().expect("set auto mode") {
        Command::SetMode {
            session_id, mode, ..
        } => {
            assert_eq!(session_id, "s1");
            assert_eq!(mode, SessionMode::Auto);
        }
        _ => panic!("unexpected command"),
    }

    app.handle_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT), &tx);
    assert_eq!(app.focused, 0, "Shift-Tab never switches sessions");
    assert_eq!(app.views[0].session.mode, SessionMode::Build);
    match rx.try_recv().expect("set build mode") {
        Command::SetMode {
            session_id, mode, ..
        } => {
            assert_eq!(session_id, "s1");
            assert_eq!(mode, SessionMode::Build);
        }
        _ => panic!("unexpected command"),
    }
}

#[test]
fn prompt_normal_mode_ctrl_j_and_k_browse_submitted_history() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    let events = vec![
        SessionEvent::new(
            "s1",
            1,
            EventKind::UserMessage,
            serde_json::json!({ "text": "first" }),
        ),
        SessionEvent::new(
            "s1",
            2,
            EventKind::UserMessage,
            serde_json::json!({ "text": "second" }),
        ),
    ];
    app.views
        .push(SessionView::new(Session::new("s1", "one", "/tmp"), events));
    app.focused = 0;
    app.focus_input();
    app.input.set_text("draft");
    app.handle_input_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);

    // Ctrl-K recalls newest first; the live draft is restored by Ctrl-J.
    app.handle_key(
        KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL),
        &tx,
    );
    assert_eq!(app.input.text(), "second");
    app.handle_key(
        KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL),
        &tx,
    );
    assert_eq!(app.input.text(), "first");
    app.handle_key(
        KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL),
        &tx,
    );
    assert_eq!(app.input.text(), "second");
    app.handle_key(
        KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL),
        &tx,
    );
    assert_eq!(app.input.text(), "draft");
    assert!(app.history_index.is_none());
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

fn input_app() -> (
    App,
    UnboundedSender<Command>,
    tokio::sync::mpsc::UnboundedReceiver<Command>,
) {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("s1", "ask", "/tmp"),
        Vec::new(),
    ));
    app.focused = 0;
    app.focus = Focus::Transcript;
    app.inputs.insert(
        "s1".to_string(),
        PendingInput::new(
            "i1".to_string(),
            "c1".to_string(),
            vec![InputQuestion {
                id: "db".to_string(),
                header: "Database".to_string(),
                question: "Which database?".to_string(),
                options: vec![
                    InputOption {
                        label: "SQLite".to_string(),
                        description: Some("embedded".to_string()),
                    },
                    InputOption {
                        label: "Postgres".to_string(),
                        description: None,
                    },
                    InputOption {
                        label: "MySQL".to_string(),
                        description: None,
                    },
                ],
            }],
        ),
    );
    (app, tx, rx)
}

#[test]
fn input_keys_pick_options_and_enter_answers() {
    let (mut app, tx, mut rx) = input_app();
    let key = |code, modifiers| KeyEvent::new(code, modifiers);

    app.handle_transcript_key(key(KeyCode::Char('j'), KeyModifiers::NONE), &tx);
    assert_eq!(app.focused_input().expect("pending").cursors[0], 1);
    app.handle_transcript_key(key(KeyCode::Char('p'), KeyModifiers::CONTROL), &tx);
    assert_eq!(app.focused_input().expect("pending").cursors[0], 0);
    app.handle_transcript_key(key(KeyCode::Char('n'), KeyModifiers::CONTROL), &tx);
    assert_eq!(app.focused_input().expect("pending").cursors[0], 1);

    app.handle_transcript_key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
    match rx.try_recv().expect("input command") {
        Command::Input {
            session_id,
            input_id,
            answers,
        } => {
            assert_eq!(session_id, "s1");
            assert_eq!(input_id, "i1");
            assert_eq!(
                answers.get("db").map(Vec::as_slice),
                Some(&["Postgres".to_string()][..])
            );
        }
        _ => panic!("expected an input command"),
    }
}

#[test]
fn number_keys_answer_without_moving_the_cursor() {
    let (mut app, tx, mut rx) = input_app();
    app.handle_transcript_key(KeyEvent::new(KeyCode::Char('3'), KeyModifiers::NONE), &tx);
    match rx.try_recv().expect("input command") {
        Command::Input { answers, .. } => {
            assert_eq!(
                answers.get("db").map(Vec::as_slice),
                Some(&["MySQL".to_string()][..])
            )
        }
        _ => panic!("expected an input command"),
    }
}

#[test]
fn question_card_uses_markdown_checkboxes() {
    let (mut app, _, _rx) = input_app();
    let text = render_text(&mut app, 80, 30);
    assert!(text.contains("- [x] SQLite"), "{text}");
    assert!(text.contains("- [ ] Postgres"), "{text}");
    assert!(text.contains("- [ ] MySQL"), "{text}");

    app.move_input_cursor(1);
    let text = render_text(&mut app, 80, 30);
    assert!(text.contains("- [ ] SQLite"), "{text}");
    assert!(text.contains("- [x] Postgres"), "{text}");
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

/// Two-question request used by the tab and "Other" tests.
fn multi_input_app() -> (
    App,
    UnboundedSender<Command>,
    tokio::sync::mpsc::UnboundedReceiver<Command>,
) {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("s1", "ask", "/tmp"),
        Vec::new(),
    ));
    app.focused = 0;
    app.focus = Focus::Transcript;
    let options = |labels: &[&str]| {
        labels
            .iter()
            .map(|label| InputOption {
                label: label.to_string(),
                description: None,
            })
            .collect::<Vec<_>>()
    };
    app.inputs.insert(
        "s1".to_string(),
        PendingInput::new(
            "i1".to_string(),
            "c1".to_string(),
            vec![
                InputQuestion {
                    id: "db".to_string(),
                    header: "Database".to_string(),
                    question: "Which database?".to_string(),
                    options: options(&["SQLite", "Postgres"]),
                },
                InputQuestion {
                    id: "deploy".to_string(),
                    header: "Deploy".to_string(),
                    question: "Deploy where?".to_string(),
                    options: options(&["Fly", "Local"]),
                },
            ],
        ),
    );
    (app, tx, rx)
}

#[test]
fn multi_question_tabs_submit_one_answer_map() {
    let (mut app, tx, mut rx) = multi_input_app();
    let text = render_text(&mut app, 80, 30);
    assert!(text.contains("questions 1/2"), "{text}");
    assert!(text.contains("Database"), "{text}");

    // Answering the first question jumps to the still-unanswered tab and does
    // not send anything yet.
    app.handle_transcript_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    assert!(rx.try_recv().is_err(), "must wait for every question");
    assert_eq!(app.focused_input().expect("pending").tab, 1);
    let text = render_text(&mut app, 80, 30);
    assert!(text.contains("questions 2/2"), "{text}");
    assert!(text.contains("Deploy where?"), "{text}");

    // Tab switches back and forth; the committed answer marker follows.
    app.handle_transcript_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE), &tx);
    assert_eq!(app.focused_input().expect("pending").tab, 0);
    let text = render_text(&mut app, 80, 30);
    assert!(text.contains("✓ Database"), "{text}");

    app.handle_transcript_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE), &tx);
    app.handle_transcript_key(KeyEvent::new(KeyCode::Char('2'), KeyModifiers::NONE), &tx);
    match rx.try_recv().expect("input command") {
        Command::Input {
            session_id,
            input_id,
            answers,
        } => {
            assert_eq!(session_id, "s1");
            assert_eq!(input_id, "i1");
            assert_eq!(
                answers.get("db").map(Vec::as_slice),
                Some(&["SQLite".to_string()][..])
            );
            assert_eq!(
                answers.get("deploy").map(Vec::as_slice),
                Some(&["Local".to_string()][..])
            );
        }
        _ => panic!("expected an input command"),
    }
}

#[test]
fn other_row_accepts_a_free_form_answer() {
    let (mut app, tx, mut rx) = multi_input_app();
    // The synthetic row sits after the real options.
    for _ in 0..2 {
        app.handle_transcript_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE), &tx);
    }
    app.handle_transcript_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    let pending = app.focused_input().expect("pending");
    assert!(pending.editing, "Enter on Other starts the editor");
    assert_eq!(pending.cursors[0], 2);

    for ch in "DuckDB".chars() {
        app.handle_transcript_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE), &tx);
    }
    let text = render_text(&mut app, 80, 30);
    assert!(text.contains("Other: DuckDB"), "{text}");

    app.handle_transcript_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    assert!(rx.try_recv().is_err(), "second question is still open");
    let pending = app.focused_input().expect("pending");
    assert_eq!(pending.answers[0].as_deref(), Some("DuckDB"));
    assert_eq!(pending.tab, 1);

    app.handle_transcript_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    match rx.try_recv().expect("input command") {
        Command::Input { answers, .. } => {
            assert_eq!(
                answers.get("db").map(Vec::as_slice),
                Some(&["DuckDB".to_string()][..])
            );
            assert_eq!(
                answers.get("deploy").map(Vec::as_slice),
                Some(&["Fly".to_string()][..])
            );
        }
        _ => panic!("expected an input command"),
    }
}

#[test]
fn approval_card_uses_markdown_checkboxes() {
    let (mut app, _, _rx) = input_app();
    app.inputs.clear();
    app.approvals.insert(
        "s1".to_string(),
        PendingApproval {
            kind: PendingKind::Tool,
            approval_id: "a1".to_string(),
            call_id: "c1".to_string(),
            tool: "exec_command".to_string(),
            summary: "exec_command: ls".to_string(),
            diff: None,
            path: None,
            hunks: Vec::new(),
            selected: Vec::new(),
            cursor: 0,
        },
    );

    let text = render_text(&mut app, 80, 30);
    assert!(text.contains("- [x] Approve"), "{text}");
    assert!(text.contains("- [ ] Always allow"), "{text}");

    app.move_approval_cursor(1);
    let text = render_text(&mut app, 80, 30);
    assert!(text.contains("- [ ] Approve"), "{text}");
    assert!(text.contains("- [x] Always allow"), "{text}");
}

#[test]
fn approval_ctrl_navigation_works_with_prompt_focus() {
    let (mut app, tx, mut rx) = input_app();
    app.inputs.clear();
    app.layout = PaneLayout::Tabby;
    app.focus = Focus::Input;
    app.approvals.insert(
        "s1".to_string(),
        PendingApproval {
            kind: PendingKind::Tool,
            approval_id: "a1".to_string(),
            call_id: "c1".to_string(),
            tool: "exec_command".to_string(),
            summary: "exec_command: ls".to_string(),
            diff: None,
            path: None,
            hunks: Vec::new(),
            selected: Vec::new(),
            cursor: 0,
        },
    );

    app.handle_key(
        KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL),
        &tx,
    );
    assert_eq!(app.focused_approval().expect("approval").cursor, 1);

    app.handle_key(
        KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL),
        &tx,
    );
    assert_eq!(app.focused_approval().expect("approval").cursor, 0);
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    match rx.try_recv().expect("approval command") {
        Command::Approval { decision, .. } => {
            assert_eq!(decision, ApprovalDecision::Approve)
        }
        _ => panic!("expected an approval command"),
    }
}

#[test]
fn pending_input_replays_from_events() {
    let events = vec![SessionEvent::new(
        "s1",
        1,
        EventKind::InputRequired,
        eix_core::payload(&InputRequiredPayload {
            input_id: "i1".to_string(),
            call_id: "c1".to_string(),
            questions: vec![InputQuestion {
                id: "q".to_string(),
                header: "Q".to_string(),
                question: "Which?".to_string(),
                options: vec![
                    InputOption {
                        label: "A".to_string(),
                        description: None,
                    },
                    InputOption {
                        label: "B".to_string(),
                        description: None,
                    },
                ],
            }],
        }),
    )];
    let view = SessionView::new(Session::new("s1", "ask", "/tmp"), events);
    let pending = view.pending_input().expect("pending question");
    assert_eq!(pending.questions[0].question, "Which?");
    assert_eq!(pending.questions[0].options.len(), 2);
    assert_eq!(pending.cursors[0], 0);
}

#[test]
fn approval_actions_lead_with_the_recommendation() {
    let mut approval = PendingApproval {
        kind: PendingKind::Tool,
        approval_id: "a1".to_string(),
        call_id: "c1".to_string(),
        tool: "exec_command".to_string(),
        summary: "exec_command: ls".to_string(),
        diff: None,
        path: None,
        hunks: Vec::new(),
        selected: Vec::new(),
        cursor: 0,
    };
    assert_eq!(
        approval.actions(),
        vec![
            ApprovalAction::Approve,
            ApprovalAction::Always,
            ApprovalAction::Deny,
            ApprovalAction::Reason
        ]
    );
    approval.path = Some("src/main.rs".to_string());
    approval.diff = Some("@@ -1 +1 @@".to_string());
    assert_eq!(
        approval.actions(),
        vec![
            ApprovalAction::Approve,
            ApprovalAction::Always,
            ApprovalAction::Review,
            ApprovalAction::Open,
            ApprovalAction::Deny,
            ApprovalAction::Reason,
        ]
    );
    assert_eq!(approval.action_label(ApprovalAction::Approve), "Approve");
    approval.kind = PendingKind::Patch;
    assert_eq!(
        approval.action_label(ApprovalAction::Approve),
        "Apply change"
    );
}

#[test]
fn live_approval_notification_keeps_risk_metadata() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("s1", "chat", "/tmp"),
        Vec::new(),
    ));
    app.handle_event(
        Event::Notification(eix_core::Notification::new(
            "tool.approval_required",
            serde_json::json!({
                "session_id": "s1",
                "turn_id": "t1",
                "approval_id": "a1",
                "call_id": "c1",
                "tool": "exec_command",
                "summary": "exec_command: truncated",
                "arguments": {"command": "curl https://example.com/?token=x"},
                "risk": "high",
                "risk_categories": ["network"],
                "reasons": ["fetches a URL from the network: https://example.com/?…"],
                "rule": "net",
                "rule_source": "user",
                "sandbox": "auto",
                "scopes": ["once"],
                "parsed_command": "curl https://example.com/?token=x",
                "allow_always": false,
            }),
        )),
        &tx,
    );
    let pending = app.approvals.get("s1").expect("approval");
    assert!(
        pending.summary.starts_with("[HIGH] $ curl"),
        "{}",
        pending.summary
    );
    assert!(
        pending.summary.contains("risk: network"),
        "{}",
        pending.summary
    );
    assert!(
        pending.summary.contains("rule: net (user)"),
        "{}",
        pending.summary
    );
    assert!(
        pending.summary.contains("sandbox: auto"),
        "{}",
        pending.summary
    );
    assert!(
        pending.summary.contains("scopes: once"),
        "{}",
        pending.summary
    );
    assert!(
        !pending.summary.contains("parsed:"),
        "approval cards should stay short: {}",
        pending.summary
    );
    assert!(pending.summary.contains(NO_ALWAYS_MARKER));
    assert!(!pending.actions().contains(&ApprovalAction::Always));
}

#[test]
fn high_risk_and_forced_ask_cards_hide_always() {
    let mut approval = PendingApproval {
        kind: PendingKind::Tool,
        approval_id: "a1".to_string(),
        call_id: "c1".to_string(),
        tool: "exec_command".to_string(),
        summary: "[HIGH] exec_command: rm -rf /".to_string(),
        diff: None,
        path: None,
        hunks: Vec::new(),
        selected: Vec::new(),
        cursor: 0,
    };
    assert!(!approval.actions().contains(&ApprovalAction::Always));

    approval.summary = format!("[MEDIUM] apply_patch out.txt{NO_ALWAYS_MARKER}");
    assert!(!approval.actions().contains(&ApprovalAction::Always));

    approval.summary = "[MEDIUM] apply_patch out.txt".to_string();
    assert!(approval.actions().contains(&ApprovalAction::Always));
}

#[test]
fn enter_approves_the_recommended_action() {
    let (mut app, tx, mut rx) = input_app();
    app.inputs.clear();
    app.approvals.insert(
        "s1".to_string(),
        PendingApproval {
            kind: PendingKind::Tool,
            approval_id: "a1".to_string(),
            call_id: "c1".to_string(),
            tool: "exec_command".to_string(),
            summary: "exec_command: ls".to_string(),
            diff: None,
            path: None,
            hunks: Vec::new(),
            selected: Vec::new(),
            cursor: 0,
        },
    );
    app.handle_transcript_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    match rx.try_recv().expect("approval command") {
        Command::Approval { decision, .. } => {
            assert_eq!(decision, ApprovalDecision::Approve)
        }
        _ => panic!("expected an approval command"),
    }
}

fn session_pane(id: &str, name: &str) -> SessionView {
    SessionView::new(Session::new(id, name, "/tmp"), Vec::new())
}

#[test]
fn config_rejects_arguments_instead_of_opening_the_wrong_file() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(session_pane("s1", "one"));
    app.focused = 0;
    app.config_path = Some("/tmp/eix-explicit/config.toml".into());

    // `/config` opens one file. A trailing word is a usage error rather than a
    // sub-option, so a typo never launches an editor on the wrong path.
    assert!(app.handle_command_text("/config project", &tx, true));
    assert!(
        app.error
            .as_deref()
            .is_some_and(|error| error.contains("takes no arguments")),
        "{:?}",
        app.error
    );
}

#[test]
fn cleanup_deletes_a_created_session_that_was_never_used() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(session_pane("s1", "one"));
    app.handle_event(Event::Created(Session::new("s1", "one", "/tmp")), &tx);
    while rx.try_recv().is_ok() {}

    app.cleanup_empty_sessions(&tx);
    match rx.try_recv().expect("delete command") {
        Command::DeleteSessionIfEmpty { session_id } => assert_eq!(session_id, "s1"),
        _ => panic!("expected a conditional delete"),
    }
}

#[test]
fn cleanup_keeps_an_unused_shell_out_of_the_saved_workspace() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    app.handle_event(Event::Created(Session::new("s1", "one", "/tmp")), &tx);

    app.cleanup_empty_sessions(&tx);
    let active = app.workspace_state();
    assert!(
        active.sessions.is_empty(),
        "an unused shell must not be saved for the next run"
    );
    assert_eq!(active.focused, None);
}

#[test]
fn cleanup_discards_a_shell_while_its_draft_is_still_loading() {
    // Quitting right after the pane attaches finds the draft load in flight.
    // That read says nothing about stored input; the daemon re-checks the
    // draft atomically, so the unused shell must still be discarded.
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    app.handle_event(Event::Created(Session::new("s1", "one", "/tmp")), &tx);
    while rx.try_recv().is_ok() {}
    app.input_session = Some("s1".into());
    app.draft_loading = Some("s1".into());

    app.cleanup_empty_sessions(&tx);
    match rx.try_recv().expect("delete command") {
        Command::DeleteSessionIfEmpty { session_id } => assert_eq!(session_id, "s1"),
        _ => panic!("expected a conditional delete"),
    }
    assert!(app.workspace_state().sessions.is_empty());
}

#[test]
fn a_new_session_with_typed_text_stays_in_the_workspace() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    app.handle_event(Event::Created(Session::new("s1", "one", "/tmp")), &tx);
    app.input_session = Some("s1".into());
    app.input.set_text("unsent draft");

    app.cleanup_empty_sessions(&tx);
    let active = app.workspace_state();
    assert_eq!(active.sessions, vec!["s1".to_string()]);
    assert_eq!(active.focused.as_deref(), Some("s1"));
}

#[test]
fn cleanup_keeps_a_created_session_after_an_event_or_draft() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(session_pane("s1", "one"));
    app.handle_event(Event::Created(Session::new("s1", "one", "/tmp")), &tx);
    while rx.try_recv().is_ok() {}

    let event = SessionEvent {
        session_id: "s1".into(),
        seq: 1,
        ts: 0,
        kind: EventKind::UserMessage,
        payload: serde_json::json!({"text": "hi"}),
    };
    app.handle_event(
        Event::Notification(eix_core::Notification::new("session.event", event)),
        &tx,
    );
    app.cleanup_empty_sessions(&tx);
    assert!(rx.try_recv().is_err(), "a used session must be kept");

    // A draft in the prompt is also input.
    app.handle_event(Event::Created(Session::new("s2", "two", "/tmp")), &tx);
    while rx.try_recv().is_ok() {}
    app.input_session = Some("s2".into());
    app.input.set_text("unsent draft");
    app.cleanup_empty_sessions(&tx);
    assert!(rx.try_recv().is_err(), "a draft must keep the session");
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
fn attention_queue_and_keys_are_no_longer_prompt_commands() {
    let names: Vec<String> = builtin_commands()
        .into_iter()
        .map(|spec| spec.name)
        .collect();
    for removed in ["attention", "queue", "keys"] {
        assert!(
            !names.iter().any(|name| name == removed),
            "/{removed} is still registered"
        );
    }

    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    for removed in ["attention", "queue", "keys"] {
        app.error = None;
        assert!(app.handle_prompt_command(&format!("/{removed}"), &tx));
        assert!(
            app.error
                .as_deref()
                .is_some_and(|error| error.contains(&format!("unknown command /{removed}"))),
            "expected /{removed} to be unknown, got {:?}",
            app.error
        );
    }
}

#[test]
fn cancel_is_no_longer_a_prompt_command() {
    assert_eq!(command_alias("cancel"), None);
    let names: Vec<String> = builtin_commands()
        .into_iter()
        .map(|spec| spec.name)
        .collect();
    assert!(names.iter().any(|name| name == "abort"));
    assert!(!names.iter().any(|name| name == "cancel"));

    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    assert!(app.handle_prompt_command("/cancel", &tx));
    assert!(
        app.error
            .as_deref()
            .is_some_and(|error| error.contains("unknown command /cancel")),
        "expected /cancel to be unknown, got {:?}",
        app.error
    );
}

#[test]
fn fzf_command_opens_the_file_picker_and_files_stays_an_alias() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);

    assert!(app.handle_prompt_command("/fzf", &tx));
    assert_eq!(
        app.picker.as_ref().map(|picker| picker.kind),
        Some(PickerKind::Files)
    );
    app.picker = None;

    assert!(app.handle_prompt_command("/files", &tx));
    assert_eq!(
        app.picker.as_ref().map(|picker| picker.kind),
        Some(PickerKind::Files)
    );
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
fn help_documents_every_builtin_command() {
    let documented: Vec<&str> = HELP_SECTIONS
        .iter()
        .filter(|section| section.scope == "commands")
        .flat_map(|section| section.entries.iter())
        .map(|entry| entry.key)
        .collect();
    for spec in builtin_commands() {
        let bare = format!("/{}", spec.name);
        assert!(
            documented
                .iter()
                .any(|key| *key == bare || key.starts_with(&format!("{bare} "))),
            "{bare} is missing from /help"
        );
    }
}

#[test]
fn help_opens_filtered_references_and_scoped_keys_help() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);

    assert!(app.handle_prompt_command("/help approval", &tx));
    assert!(app.help);
    assert_eq!(app.help_scope, None);
    assert_eq!(app.help_query, "approval");
    assert!(help_entry_count_in(&app.help_query, app.help_scope) > 0);

    app.help = false;
    app.open_keys_help("space");
    assert!(app.help);
    assert_eq!(app.help_scope, Some("keys"));
    assert_eq!(app.help_query, "space");
    let rows = help_rows_in(&app.help_query, app.help_scope);
    assert!(!rows.is_empty());
    let key_titles: Vec<&str> = HELP_SECTIONS
        .iter()
        .filter(|section| section.scope == "keys")
        .map(|section| section.title)
        .collect();
    assert!(rows.iter().all(|row| !matches!(
        row,
        HelpRow::Section(title) if !key_titles.contains(title)
    )));

    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);
    assert!(!app.help);
    assert_eq!(app.help_scope, None);
}

#[test]
fn mcp_and_todos_commands_open_searchable_pickers() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(session_pane("s1", "one"));
    app.focused = 0;

    assert!(app.handle_prompt_command("/mcp", &tx));
    assert!(matches!(
        app.picker.as_ref().map(|picker| picker.kind),
        Some(PickerKind::Mcp)
    ));
    app.handle_event(
        Event::Mcp(vec![
            eix_core::McpServerInfo {
                name: "files".into(),
                enabled: true,
                command: "npx server".into(),
                tools: 2,
                resources: 0,
                prompts: 0,
                error: None,
            },
            eix_core::McpServerInfo {
                name: "notes".into(),
                enabled: false,
                command: "npx notes".into(),
                tools: 0,
                resources: 0,
                prompts: 0,
                error: None,
            },
        ]),
        &tx,
    );
    assert_eq!(app.picker.as_ref().unwrap().items.len(), 2);
    assert!(!app.picker.as_ref().unwrap().loading);

    // Typing filters the rows, and Space toggles the highlighted server.
    for ch in "fil".chars() {
        app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE), &tx);
    }
    assert_eq!(app.picker_filtered().len(), 1);
    // Drop `ListMcp` from opening the picker; only the toggle matters here.
    while rx.try_recv().is_ok() {}
    app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
    assert!(matches!(
        rx.try_recv(),
        Ok(Command::SetMcpEnabled {
            name,
            enabled: false,
        }) if name == "files"
    ));

    app.picker = None;
    assert!(app.handle_prompt_command("/todos", &tx));
    assert!(matches!(
        app.picker.as_ref().map(|picker| picker.kind),
        Some(PickerKind::Todos)
    ));
    app.handle_event(
        Event::Todos(vec![eix_core::TodoItem {
            content: "write tests".into(),
            status: "in_progress".into(),
        }]),
        &tx,
    );
    assert_eq!(app.picker.as_ref().unwrap().items.len(), 1);
    assert!(!app.picker.as_ref().unwrap().loading);
}

#[test]
fn mcp_picker_searches_and_space_toggles_the_highlighted_server() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(session_pane("s1", "one"));
    app.focused = 0;

    let server = |name: &str, enabled: bool| eix_core::McpServerInfo {
        name: name.into(),
        enabled,
        command: format!("npx {name}"),
        tools: 2,
        resources: 0,
        prompts: 0,
        error: None,
    };

    assert!(app.handle_prompt_command("/mcp", &tx));
    app.handle_event(
        Event::Mcp(vec![server("files", true), server("search", false)]),
        &tx,
    );
    let labels: Vec<String> = app
        .picker
        .as_ref()
        .unwrap()
        .items
        .iter()
        .map(|item| item.label.clone())
        .collect();
    assert_eq!(labels, vec!["[x] files", "[ ] search"]);

    // Typing filters the rows; the marker keeps the state searchable too.
    app.picker.as_mut().unwrap().query = "sea".into();
    let filtered = app.filtered_items();
    assert_eq!(filtered.len(), 1);
    assert_eq!(
        app.picker.as_ref().unwrap().items[filtered[0]].value,
        "search"
    );

    // Space flips the highlighted server instead of typing a space.
    app.handle_picker_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
    let sent = drain_commands(&mut rx);
    assert!(
        sent.iter().any(|command| matches!(
            command,
            Command::SetMcpEnabled { name, enabled } if name == "search" && *enabled
        )),
        "unexpected commands: {}",
        sent.len()
    );
    assert_eq!(app.status, "mcp: search enabling…");

    // The daemon re-lists after the toggle; keep the query and the row.
    app.handle_event(
        Event::Mcp(vec![server("files", true), server("search", true)]),
        &tx,
    );
    let picker = app.picker.as_ref().unwrap();
    assert_eq!(picker.query, "sea");
    let filtered = app.filtered_items();
    assert_eq!(picker.items[filtered[picker.selected]].value, "search");
    assert_eq!(picker.items[filtered[picker.selected]].label, "[x] search");
}

#[test]
fn model_command_opens_the_picker_and_preselects_the_current_model() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    let mut pane = session_pane("s1", "one");
    pane.session.model = Some("router/gpt-5".into());
    app.views.push(pane);
    app.focused = 0;

    assert!(app.handle_prompt_command("/model", &tx));
    assert!(matches!(
        app.picker.as_ref().map(|picker| picker.kind),
        Some(PickerKind::Models)
    ));
    assert!(app.picker.as_ref().unwrap().loading);

    app.handle_event(
        Event::Models {
            models: vec![
                eix_core::ModelInfo {
                    id: "openai/gpt-4o".into(),
                    api_model: Some("gpt-4o".into()),
                    name: "gpt-4o".into(),
                    provider: "openai".into(),
                    default: false,
                    variants: Vec::new(),
                    input_cost: None,
                    output_cost: None,
                    context_tokens: None,
                },
                eix_core::ModelInfo {
                    id: "router/gpt-5".into(),
                    api_model: Some("gpt-5".into()),
                    name: "GPT-5".into(),
                    provider: "Router".into(),
                    default: false,
                    variants: Vec::new(),
                    input_cost: None,
                    output_cost: None,
                    context_tokens: None,
                },
            ],
            warnings: vec!["local: HTTP 401".into()],
            default_model: "gpt-4o".into(),
        },
        &tx,
    );
    let picker = app.picker.as_ref().expect("model picker");
    assert!(!picker.loading);
    assert_eq!(picker.items[picker.selected].value, "router/gpt-5");
    assert_eq!(picker.items[0].label, "@default");
    assert_eq!(picker.items[0].detail.as_deref(), Some("daemon default"));
    assert_eq!(picker.items[1].label, "gpt-4o");
    assert_eq!(picker.items[1].value, "openai/gpt-4o");
    assert_eq!(picker.items[1].detail.as_deref(), Some("openai"));
    assert_eq!(picker.items[2].label, "gpt-5");
    assert_eq!(picker.items[2].value, "router/gpt-5");
    assert_eq!(picker.items[2].detail.as_deref(), Some("Router"));
    assert!(app.status.contains("local: HTTP 401"));
}

#[test]
fn model_plan_command_opens_its_picker_and_sets_the_plan_pin() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    let mut pane = session_pane("s1", "one");
    pane.session.model = Some("openai/gpt-4o".into());
    pane.session.plan_model = Some("router/gpt-5".into());
    app.views.push(pane);
    app.focused = 0;

    assert!(app.handle_prompt_command("/model-plan", &tx));
    assert!(matches!(
        app.picker.as_ref().map(|picker| picker.kind),
        Some(PickerKind::PlanModels)
    ));
    assert!(app.picker.as_ref().unwrap().loading);

    app.handle_event(
        Event::Models {
            models: vec![
                eix_core::ModelInfo {
                    id: "openai/gpt-4o".into(),
                    api_model: Some("gpt-4o".into()),
                    name: "gpt-4o".into(),
                    provider: "openai".into(),
                    default: false,
                    variants: Vec::new(),
                    input_cost: None,
                    output_cost: None,
                    context_tokens: None,
                },
                eix_core::ModelInfo {
                    id: "router/gpt-5".into(),
                    api_model: Some("gpt-5".into()),
                    name: "GPT-5".into(),
                    provider: "Router".into(),
                    default: false,
                    variants: Vec::new(),
                    input_cost: None,
                    output_cost: None,
                    context_tokens: None,
                },
            ],
            warnings: Vec::new(),
            default_model: "gpt-4o".into(),
        },
        &tx,
    );
    let picker = app.picker.as_ref().expect("plan model picker");
    assert!(!picker.loading);
    // Selection follows `plan_model`, not the normal `model` pin.
    assert_eq!(picker.items[picker.selected].value, "router/gpt-5");

    app.picker.as_mut().unwrap().selected = 1;
    app.picker_enter(PickerKind::PlanModels, &tx);
    assert!(app.picker.is_none());
    let mut plan_commands = Vec::new();
    while let Ok(command) = rx.try_recv() {
        if let Command::SetPlanModel { session_id, model } = command {
            plan_commands.push((session_id, model));
        }
    }
    assert_eq!(
        plan_commands,
        vec![("s1".to_string(), Some("openai/gpt-4o".to_string()))]
    );

    // `default` clears the pin so Plan mode falls back to the role or `/model`.
    assert!(app.handle_prompt_command("/model-plan default", &tx));
    let mut plan_commands = Vec::new();
    while let Ok(command) = rx.try_recv() {
        if let Command::SetPlanModel { session_id, model } = command {
            plan_commands.push((session_id, model));
        }
    }
    assert_eq!(plan_commands, vec![("s1".to_string(), None)]);
}

#[test]
fn ctrl_slash_opens_the_model_picker_from_both_focus_modes() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();

    let mut transcript = App::new(None);
    transcript.focus = Focus::Transcript;
    transcript.handle_key(
        KeyEvent::new(KeyCode::Char('/'), KeyModifiers::CONTROL),
        &tx,
    );
    assert!(matches!(
        transcript.picker.as_ref().map(|picker| picker.kind),
        Some(PickerKind::Models)
    ));
    assert!(transcript.picker.as_ref().unwrap().loading);

    let mut prompt = App::new(None);
    prompt.focus_input();
    prompt.handle_key(
        KeyEvent::new(KeyCode::Char('_'), KeyModifiers::CONTROL),
        &tx,
    );
    assert!(matches!(
        prompt.picker.as_ref().map(|picker| picker.kind),
        Some(PickerKind::Models)
    ));
    assert!(prompt.picker.as_ref().unwrap().loading);

    let mut legacy = App::new(None);
    legacy.focus = Focus::Transcript;
    legacy.handle_key(
        KeyEvent::new(KeyCode::Char('7'), KeyModifiers::CONTROL),
        &tx,
    );
    assert!(matches!(
        legacy.picker.as_ref().map(|picker| picker.kind),
        Some(PickerKind::Models)
    ));
}

#[test]
fn slash_quit_alias_still_quits_after_saving() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(session_pane("s1", "one"));
    app.focused = 0;
    app.focus = Focus::Input;
    app.input.set_text("/quit");
    app.handle_input_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);

    assert!(app.should_quit, "the last pane quits the app");
    assert_eq!(app.views.len(), 1);
    match rx.try_recv().expect("draft save") {
        Command::DraftSet { session_id, text } => {
            assert_eq!(session_id, "s1");
            assert!(text.is_empty());
        }
        _ => panic!("expected a draft save"),
    }
}

#[test]
fn submitting_while_busy_queues_and_flushes_when_idle() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(session_pane("s1", "one"));
    app.focused = 0;
    app.focus = Focus::Input;
    app.views[0].session.status = SessionStatus::Running;
    app.input.set_text("next prompt");
    app.handle_input_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);

    assert_eq!(app.queue_len("s1"), 1);
    assert!(app.input.is_empty());
    let mut submitted = false;
    while let Ok(command) = rx.try_recv() {
        if matches!(command, Command::Submit { .. }) {
            submitted = true;
        }
    }
    assert!(!submitted, "busy sessions must not receive a submit");

    app.views[0].session.status = SessionStatus::Idle;
    app.tick(&tx);
    let mut text = None;
    while let Ok(command) = rx.try_recv() {
        if let Command::Submit { text: value, .. } = command {
            text = Some(value);
        }
    }
    assert_eq!(text.as_deref(), Some("next prompt"));
    assert!(app.submitting);
    assert_eq!(app.queue_len("s1"), 0);
}

#[test]
fn cancelling_a_turn_discards_its_queue_and_keeps_it_struck_through() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    app.focused = 0;
    app.focus = Focus::Input;
    app.views[0].session.status = SessionStatus::Running;
    for text in ["first queued", "second queued"] {
        app.input.set_text(text);
        app.handle_input_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    }
    assert_eq!(app.queue_len("s1"), 2);
    while rx.try_recv().is_ok() {}

    app.abort(&tx);

    assert!(matches!(rx.try_recv(), Ok(Command::Abort(id)) if id == "s1"));
    assert_eq!(app.queue_len("s1"), 0, "the queue is discarded");
    assert_eq!(app.status, "aborting · 2 queued prompt(s) dropped");
    let kept = app.queues.get("s1").expect("kept only for display");
    assert_eq!(kept.len(), 2);
    assert!(kept.iter().all(|prompt| prompt.cancelled));

    // The discarded prompts must never reach the daemon, not even when the
    // session reports idle again: that is what polluted the next turn.
    app.views[0].session.status = SessionStatus::Idle;
    app.tick(&tx);
    while let Ok(command) = rx.try_recv() {
        assert!(
            !matches!(command, Command::Submit { .. }),
            "a discarded prompt was sent after the cancel"
        );
    }

    // The next turn replaces them, so the struck-through rows do not linger.
    app.handle_event(
        Event::Notification(eix_core::Notification::new(
            "turn.started",
            serde_json::json!({"session_id": "s1", "turn_id": "turn-1"}),
        )),
        &tx,
    );
    assert!(
        app.queues.get("s1").is_none_or(VecDeque::is_empty),
        "a new turn clears the cancelled rows"
    );
}

#[test]
fn a_discarded_queue_row_renders_struck_through() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    app.focused = 0;
    app.focus = Focus::Input;
    app.views[0].session.status = SessionStatus::Running;
    app.input.set_text("do the thing");
    app.handle_input_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    app.abort(&tx);
    app.views[0].session.status = SessionStatus::Idle;

    let rendered = render_text(&mut app, 70, 20);
    assert!(rendered.contains("cancelled"), "{rendered}");
    assert!(!rendered.contains("⏳ queued"), "{rendered}");

    let backend = ratatui::backend::TestBackend::new(70, 20);
    let mut terminal = ratatui::Terminal::new(backend).unwrap();
    terminal.draw(|frame| app.draw(frame)).unwrap();
    assert!(
        terminal
            .backend()
            .buffer()
            .content
            .iter()
            .any(|cell| cell.modifier.contains(Modifier::CROSSED_OUT)),
        "the discarded prompt is struck through"
    );
}

#[test]
fn cancelling_also_drops_the_prompt_already_handed_to_the_daemon() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    app.focused = 0;
    app.views[0].session.status = SessionStatus::Running;
    app.queued_inflight = Some(("s1".into(), "in flight".into()));

    app.abort(&tx);

    assert!(app.queued_inflight.is_none());
    assert_eq!(app.queue_len("s1"), 0);
    // The busy race must not put the cancelled prompt back into the queue.
    app.handle_event(
        Event::Error {
            context: "submit".into(),
            message: "session s1 is already running".into(),
        },
        &tx,
    );
    assert_eq!(app.queue_len("s1"), 0);
    while let Ok(command) = rx.try_recv() {
        assert!(!matches!(command, Command::Submit { .. }));
    }
}

#[test]
fn a_cancelled_queue_row_can_be_recalled() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    app.focused = 0;
    app.focus = Focus::Input;
    app.views[0].session.status = SessionStatus::Running;
    app.input.set_text("dropped");
    app.handle_input_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    app.abort(&tx);

    assert_eq!(
        app.take_queued("s1", 0),
        Some(("dropped".to_string(), true))
    );
    assert_eq!(app.queue_len("s1"), 0, "the recalled row is gone");
    assert!(
        app.queues.get("s1").is_none(),
        "an emptied queue is removed"
    );
}

#[test]
fn double_clicking_a_cancelled_prompt_restores_it_to_the_input() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    app.focused = 0;
    app.focus = Focus::Input;
    app.views[0].session.status = SessionStatus::Running;
    app.input.set_text("dropped");
    app.handle_input_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    app.abort(&tx);
    while rx.try_recv().is_ok() {}

    let _ = render_text(&mut app, 80, 24);
    app.views[0].ensure_text_lines();
    let line = app.views[0]
        .text_lines
        .iter()
        .position(|line| line.contains("cancelled"))
        .expect("cancelled prompt row");
    assert_eq!(app.views[0].queued_at(line), Some(0));
    let rect = app.pane_areas[0];
    let borders = pane_borders(&app.pane_areas, 0);
    let row =
        rect.y + u16::from(borders.contains(Borders::TOP)) + (line - app.views[0].scroll) as u16;
    let column = rect.x + u16::from(borders.contains(Borders::LEFT)) + 2;
    let click = |kind| MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    };

    app.handle_mouse(click(MouseEventKind::Down(MouseButton::Left)), &tx);
    app.handle_mouse(click(MouseEventKind::Up(MouseButton::Left)), &tx);
    app.handle_mouse(click(MouseEventKind::Down(MouseButton::Left)), &tx);
    app.handle_mouse(click(MouseEventKind::Up(MouseButton::Left)), &tx);

    assert_eq!(app.input.text(), "dropped");
    assert!(
        app.queues.get("s1").is_none(),
        "the cancelled row is removed after recall"
    );
    assert!(matches!(app.focus, Focus::Input));
    let mut saved = None;
    while let Ok(command) = rx.try_recv() {
        if let Command::DraftSet { session_id, text } = command {
            assert_eq!(session_id, "s1");
            saved = Some(text);
        }
    }
    assert_eq!(saved.as_deref(), Some("dropped"));
}

#[test]
fn double_clicking_a_queued_prompt_restores_it_to_the_input() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    app.focused = 0;
    app.focus = Focus::Input;
    app.views[0].session.status = SessionStatus::Running;
    app.input.set_text("draft to queue");
    app.handle_input_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    assert_eq!(app.queue_len("s1"), 1);
    while rx.try_recv().is_ok() {}

    let _ = render_text(&mut app, 80, 24);
    app.views[0].ensure_text_lines();
    let line = app.views[0]
        .text_lines
        .iter()
        .position(|line| line.contains("queued"))
        .expect("queued prompt row");
    assert_eq!(app.views[0].queued_at(line), Some(0));
    let rect = app.pane_areas[0];
    let borders = pane_borders(&app.pane_areas, 0);
    let row =
        rect.y + u16::from(borders.contains(Borders::TOP)) + (line - app.views[0].scroll) as u16;
    let column = rect.x + u16::from(borders.contains(Borders::LEFT)) + 2;
    let click = |kind| MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    };

    app.handle_mouse(click(MouseEventKind::Down(MouseButton::Left)), &tx);
    app.handle_mouse(click(MouseEventKind::Up(MouseButton::Left)), &tx);
    assert_eq!(app.queue_len("s1"), 1, "one click keeps the prompt queued");
    app.handle_mouse(click(MouseEventKind::Down(MouseButton::Left)), &tx);
    app.handle_mouse(click(MouseEventKind::Up(MouseButton::Left)), &tx);

    assert_eq!(
        app.queue_len("s1"),
        0,
        "the double click cancels the prompt"
    );
    assert_eq!(app.input.text(), "draft to queue");
    assert!(matches!(app.focus, Focus::Input));
    let mut saved = None;
    while let Ok(command) = rx.try_recv() {
        if let Command::DraftSet { session_id, text } = command {
            assert_eq!(session_id, "s1");
            saved = Some(text);
        }
    }
    assert_eq!(saved.as_deref(), Some("draft to queue"));
}

#[test]
fn a_busy_race_requeues_the_inflight_prompt() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(session_pane("s1", "one"));
    app.focused = 0;
    app.views[0].session.status = SessionStatus::Running;
    app.input.set_text("queued");
    app.handle_input_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    app.views[0].session.status = SessionStatus::Idle;
    app.tick(&tx);
    while rx.try_recv().is_ok() {}

    app.handle_event(
        Event::Error {
            context: "submit".into(),
            message: "session s1 is already running".into(),
        },
        &tx,
    );
    assert!(!app.submitting);
    assert_eq!(app.queue_len("s1"), 1);

    app.tick(&tx);
    let mut text = None;
    while let Ok(command) = rx.try_recv() {
        if let Command::Submit { text: value, .. } = command {
            text = Some(value);
        }
    }
    assert_eq!(text.as_deref(), Some("queued"));
}

#[test]
fn a_stale_busy_error_queues_the_prompt() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(session_pane("s1", "one"));
    app.focused = 0;
    app.focus = Focus::Input;
    app.input.set_text("retry me");
    app.handle_input_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    while rx.try_recv().is_ok() {}

    // The TUI thought the session was idle, but the daemon was busy.
    app.handle_event(
        Event::Error {
            context: "submit".into(),
            message: "busy: session s1 is already running".into(),
        },
        &tx,
    );
    assert_eq!(app.queue_len("s1"), 1);
    assert!(app.input.is_empty());
    assert!(app.error.is_none());
    assert!(!app.submitting);
}

#[test]
fn leader_x_keeps_the_prompt_in_normal_mode() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(session_pane("s1", "one"));
    app.focused = 0;
    app.views[0].session.status = SessionStatus::Running;
    app.focus = Focus::Input;
    app.input.enter_normal();

    app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
    app.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE), &tx);

    assert_eq!(app.input.mode(), Mode::Normal);
    assert!(matches!(rx.try_recv(), Ok(Command::Abort(id)) if id == "s1"));

    // A delayed draft load must not push the prompt back into insert mode.
    app.input_session = Some("s1".to_string());
    app.handle_event(
        Event::Draft {
            session_id: "s1".to_string(),
            text: "restored draft".to_string(),
        },
        &tx,
    );
    assert_eq!(app.input.mode(), Mode::Normal);
    assert_eq!(app.input.text(), "restored draft");
}

#[test]
fn triple_esc_in_normal_mode_aborts_a_running_turn() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(session_pane("s1", "one"));
    app.focused = 0;
    app.views[0].session.status = SessionStatus::Running;
    app.focus_input();
    let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
    app.handle_input_key(esc, &tx); // insert -> normal
    app.handle_input_key(esc, &tx); // arm 1
    app.handle_input_key(esc, &tx); // arm 2
    app.handle_input_key(esc, &tx); // abort
    let mut cancelled = None;
    while let Ok(command) = rx.try_recv() {
        if let Command::Abort(id) = command {
            cancelled = Some(id);
        }
    }
    assert_eq!(cancelled.as_deref(), Some("s1"));
    assert!(matches!(app.focus, Focus::Input));
}

#[test]
fn cd_completion_lists_matching_directories() {
    let dir = std::env::temp_dir().join(format!(
        "eix-cd-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(dir.join("src/app")).unwrap();
    std::fs::create_dir_all(dir.join("scripts")).unwrap();
    std::fs::create_dir_all(dir.join(".hidden")).unwrap();
    std::fs::write(dir.join("src/main.rs"), "fn main() {}").unwrap();

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("s1", "one", dir.clone()),
        Vec::new(),
    ));
    app.focused = 0;
    app.focus = Focus::Input;

    app.input.set_text("/cd s");
    assert_eq!(app.cd_matches(), vec!["scripts/", "src/"]);
    assert!(app.cd_menu_open());

    // Tab accepts the first row; the trailing slash lists the next level.
    app.handle_input_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE), &tx);
    assert_eq!(app.input.text(), "/cd scripts/");

    // Enter on an existing directory switches to exactly that path.
    app.handle_input_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    let mut cwd = None;
    while let Ok(command) = rx.try_recv() {
        if let Command::SetCwd { path, .. } = command {
            cwd = Some(path);
        }
    }
    assert_eq!(cwd.as_deref(), Some("scripts/"));

    // Listing children must not make Enter jump into the first child.
    app.input.set_text("/cd src/");
    assert_eq!(app.cd_matches(), vec!["src/app/"]);
    app.handle_input_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    let mut cwd = None;
    while let Ok(command) = rx.try_recv() {
        if let Command::SetCwd { path, .. } = command {
            cwd = Some(path);
        }
    }
    assert_eq!(cwd.as_deref(), Some("src/"));

    // Hidden directories only show after a leading dot.
    app.input.set_text("/cd .");
    assert_eq!(app.cd_matches(), vec![".hidden/"]);

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn slash_commands_dispatch_requests_and_clear_the_prompt() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(session_pane("s1", "one"));
    app.focused = 0;
    app.focus = Focus::Input;

    app.input.set_text("/clear");
    app.handle_input_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    assert!(app.input.is_empty());
    let mut cleared = false;
    while let Ok(command) = rx.try_recv() {
        if let Command::ClearContext { session_id } = command {
            assert_eq!(session_id, "s1");
            cleared = true;
        }
    }
    assert!(cleared);

    app.input.set_text("/cd /tmp");
    app.handle_input_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    let mut cwd = None;
    while let Ok(command) = rx.try_recv() {
        if let Command::SetCwd { path, .. } = command {
            cwd = Some(path);
        }
    }
    assert_eq!(cwd.as_deref(), Some("/tmp"));

    app.input.set_text("/compact");
    app.handle_input_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    let mut compacted = false;
    while let Ok(command) = rx.try_recv() {
        if let Command::CompactContext { .. } = command {
            compacted = true;
        }
    }
    assert!(compacted);

    // Compaction reads the session itself, so a stray argument is a usage
    // error rather than a prompt for the summary model.
    app.input.set_text("/compact tighten it");
    app.handle_input_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    let mut rejected = false;
    while let Ok(command) = rx.try_recv() {
        if let Command::CompactContext { .. } = command {
            rejected = true;
        }
    }
    assert!(!rejected);
    assert!(
        app.error
            .as_deref()
            .is_some_and(|error| error.contains("takes no arguments")),
        "{:?}",
        app.error
    );

    app.input.set_text("/btw why is the sky blue?");
    app.handle_input_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    let mut question = None;
    while let Ok(command) = rx.try_recv() {
        if let Command::Btw {
            question: value, ..
        } = command
        {
            question = Some(value);
        }
    }
    assert_eq!(question.as_deref(), Some("why is the sky blue?"));
    assert!(app.btw.is_some());
    app.btw = None;

    app.input.set_text("/help");
    app.handle_input_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    assert!(app.help);

    app.input.set_text("/init");
    app.handle_input_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    assert!(app.input.text().contains("AGENTS.md"));
    let mut submitted = false;
    while let Ok(command) = rx.try_recv() {
        if matches!(command, Command::Submit { .. }) {
            submitted = true;
        }
    }
    assert!(!submitted, "/init only stages a prompt");

    app.input.set_text("/model global openai/gpt-5");
    app.handle_input_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    let mut global = None;
    while let Ok(command) = rx.try_recv() {
        if let Command::UseModel { model } = command {
            global = Some(model);
        }
    }
    assert_eq!(global, Some(Some("openai/gpt-5".to_string())));

    app.input.set_text("/model global default");
    app.handle_input_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    let mut cleared = false;
    while let Ok(command) = rx.try_recv() {
        if let Command::UseModel { model } = command {
            cleared = model.is_none();
        }
    }
    assert!(cleared, "/model global default clears the override");
}

#[test]
fn command_menu_filters_completes_and_runs() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.focus_input();
    app.input.set_text("/cl");
    assert!(app.command_menu_open());
    let names: Vec<&str> = app
        .command_matches()
        .iter()
        .map(|spec| spec.name.as_str())
        .collect();
    assert!(names.contains(&"clear"), "{names:?}");
    assert!(names.iter().all(|name| name.starts_with("cl")), "{names:?}");
    app.complete_command();
    assert_eq!(app.input.text(), "/clear");

    app.input.set_text("/hel");
    app.handle_input_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    assert!(app.help, "Enter runs the highlighted command");
}

#[test]
fn subagents_command_and_picker_adjust_the_runtime_limit() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);

    assert!(app.handle_prompt_command("/subagents 8", &tx));
    assert!(app.error.is_none());
    assert!(app.status.contains('8'));
    match rx.try_recv().expect("set command") {
        Command::SetSubagentConcurrency { value } => assert_eq!(value, 8),
        _ => panic!("expected a subagent concurrency command"),
    }

    app.handle_event(Event::SubagentConcurrency { value: 8 }, &tx);
    assert_eq!(app.subagent_concurrency, 8);
    assert!(app.status.contains("runtime"));

    app.open_picker(PickerKind::Subagents, &tx);
    let selected_value = {
        let picker = app.picker.as_ref().expect("subagent picker");
        assert_eq!(picker.kind, PickerKind::Subagents);
        picker.items[picker.selected].value.clone()
    };
    assert_eq!(selected_value, "8");
    let values = {
        let picker = app.picker.as_ref().expect("subagent picker");
        picker
            .items
            .iter()
            .map(|item| item.value.as_str())
            .collect::<Vec<_>>()
    };
    assert_eq!(values, ["2", "4", "8", "16", "32", "64", "128", "256"]);

    let next = {
        let picker = app.picker.as_ref().expect("subagent picker");
        picker
            .items
            .iter()
            .position(|item| item.value == "16")
            .expect("16 row")
    };
    app.picker.as_mut().expect("picker").selected = next;
    app.picker_enter(PickerKind::Subagents, &tx);
    assert!(app.picker.is_none());
    match rx.try_recv().expect("picker command") {
        Command::SetSubagentConcurrency { value } => assert_eq!(value, 16),
        _ => panic!("expected a subagent concurrency command"),
    }

    for invalid in ["0", "1", "3", "6", "12", "24", "48", "100", "512"] {
        assert!(app.handle_prompt_command(&format!("/subagents {invalid}"), &tx));
        assert!(
            app.error
                .as_deref()
                .is_some_and(|err| err.contains("2, 4, 8, 16, 32, 64, 128, or 256")),
            "{invalid}"
        );
    }
    assert!(
        rx.try_recv().is_err(),
        "invalid values must not reach the daemon"
    );
}

#[test]
fn perm_command_opens_a_searchable_picker() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("s1", "chat", "/tmp"),
        Vec::new(),
    ));

    assert!(app.handle_prompt_command("/perm", &tx));
    let values = {
        let picker = app.picker.as_ref().expect("mode picker");
        assert_eq!(picker.kind, PickerKind::Modes);
        picker
            .items
            .iter()
            .map(|item| item.value.as_str())
            .collect::<Vec<_>>()
    };
    assert_eq!(values, ["chat", "plan", "build", "auto", "full"]);
    let current = app
        .picker
        .as_ref()
        .expect("picker")
        .items
        .iter()
        .find(|item| item.value == "build")
        .expect("build row");
    assert!(current.label.contains("(current)"), "{:?}", current.label);

    app.picker.as_mut().expect("picker").query = "full".into();
    app.picker.as_mut().expect("picker").selected = 0;
    app.picker_enter(PickerKind::Modes, &tx);
    assert!(app.picker.is_none());
    let mut selected = None;
    while let Ok(command) = rx.try_recv() {
        if let Command::SetMode { mode, .. } = command {
            selected = Some(mode);
        }
    }
    assert_eq!(selected, Some(SessionMode::Full));
}

#[test]
fn mode_is_no_longer_an_alias_for_perm() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("s1", "chat", "/tmp"),
        Vec::new(),
    ));
    app.focused = 0;
    app.focus_input();

    // Without the hidden alias, `/mode` only matches the longer `/model`
    // prefix instead of resolving to `/perm`.
    app.input.set_text("/mode");
    let names: Vec<&str> = app
        .command_matches()
        .iter()
        .map(|spec| spec.name.as_str())
        .collect();
    assert_eq!(names, ["model", "model-plan"]);

    assert!(app.handle_prompt_command("/mode", &tx));
    assert!(
        app.error
            .as_deref()
            .is_some_and(|error| error.contains("unknown command /mode")),
        "expected /mode to be unknown, got {:?}",
        app.error
    );

    // The canonical command still opens the mode picker.
    app.focus_input();
    app.input.set_text("/perm");
    app.handle_input_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    assert!(matches!(
        app.picker.as_ref().map(|picker| picker.kind),
        Some(PickerKind::Modes)
    ));

    // And `/model` remains unambiguous.
    app.picker = None;
    app.focus_input();
    app.input.set_text("/model");
    let names: Vec<&str> = app
        .command_matches()
        .iter()
        .map(|spec| spec.name.as_str())
        .collect();
    assert_eq!(names, ["model", "model-plan"]);
    app.handle_input_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    assert!(matches!(
        app.picker.as_ref().map(|picker| picker.kind),
        Some(PickerKind::Models)
    ));
}

#[test]
fn tab_and_shift_tab_cycle_every_session_mode() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    app.focus = Focus::Transcript;

    // The default is Build; Tab walks forward through the full ring.
    assert_eq!(app.views[0].session.mode, SessionMode::Build);
    for expected in [
        SessionMode::Auto,
        SessionMode::Full,
        SessionMode::Chat,
        SessionMode::Plan,
        SessionMode::Build,
    ] {
        app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE), &tx);
        assert_eq!(app.views[0].session.mode, expected);
        match rx.try_recv().expect("set mode") {
            Command::SetMode { mode, .. } => assert_eq!(mode, expected),
            _ => panic!("unexpected command"),
        }
    }

    // Shift-Tab mirrors the ring: Build → Plan → Chat → Full → Auto → Build.
    // Terminals encode it as either BackTab or Shift+Tab; both must work.
    for (step, expected) in [
        SessionMode::Plan,
        SessionMode::Chat,
        SessionMode::Full,
        SessionMode::Auto,
        SessionMode::Build,
    ]
    .into_iter()
    .enumerate()
    {
        let key = if step % 2 == 0 {
            KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT)
        } else {
            KeyEvent::new(KeyCode::Tab, KeyModifiers::SHIFT)
        };
        app.handle_key(key, &tx);
        assert_eq!(app.views[0].session.mode, expected);
        match rx.try_recv().expect("set mode") {
            Command::SetMode { mode, .. } => assert_eq!(mode, expected),
            _ => panic!("unexpected command"),
        }
    }
}

#[test]
fn leader_m_no_longer_opens_the_mode_picker() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    app.focus = Focus::Transcript;
    let mode = app.focused_view().map(|view| view.session.mode);

    app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
    app.handle_key(KeyEvent::new(KeyCode::Char('m'), KeyModifiers::NONE), &tx);

    assert!(app.picker.is_none(), "leader+m should stay free");
    assert_eq!(
        app.focused_view().map(|view| view.session.mode),
        mode,
        "leader+m must not change the mode"
    );
}

#[test]
fn old_permission_command_is_gone() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("s1", "chat", "/tmp"),
        Vec::new(),
    ));

    assert!(app.handle_prompt_command("/permission", &tx));
    assert!(app.picker.is_none());
    assert!(app
        .error
        .as_deref()
        .is_some_and(|error| error.contains("unknown command /permission")));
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

fn render_text(app: &mut App, width: u16, height: u16) -> String {
    let backend = ratatui::backend::TestBackend::new(width, height);
    let mut terminal = ratatui::Terminal::new(backend).unwrap();
    terminal.draw(|frame| app.draw(frame)).unwrap();
    let buffer = terminal.backend().buffer();
    let mut out = String::new();
    for y in 0..buffer.area.height {
        for x in 0..buffer.area.width {
            out.push_str(buffer[(x, y)].symbol());
        }
        out.push('\n');
    }
    out
}

/// The status bar sits directly above the always-visible command line.
fn status_bar_row(rendered: &str) -> &str {
    let mut lines = rendered.lines().rev();
    lines.next().expect("command line row");
    lines.next().expect("status bar row")
}

#[test]
fn prompt_grows_to_show_a_long_command() {
    let mut app = App::new(None);
    app.focus = Focus::Input;
    app.input
        .set_text(&format!("echo {} ENDMARK", "x".repeat(300)));

    let rendered = render_text(&mut app, 80, 40);
    assert!(rendered.contains("echo"), "{rendered}");
    assert!(rendered.contains("ENDMARK"), "{rendered}");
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
        .rposition(|line| line.contains('╰'))
        .expect("prompt bottom");
    assert!(!lines[bottom_row - 1].contains("Build"), "{rendered}");
    assert!(!lines[bottom_row - 1].contains("deepseek"), "{rendered}");
    let status_row = status_bar_row(&rendered);
    assert!(status_row.contains(" I · Build ·"), "{rendered}");
    assert!(status_row.contains("deepseek-v4.1-flash"), "{rendered}");
    assert!(status_row.contains("llmgate"), "{rendered}");
    assert!(status_row.contains("· high"), "{rendered}");
    assert!(status_row.contains("· main"), "{rendered}");
    let top_row = lines
        .iter()
        .position(|line| line.contains('╭'))
        .expect("prompt top border");
    assert!(!lines[top_row].contains("main"), "{rendered}");
    assert!(
        !lines[top_row.saturating_sub(1)].contains('└'),
        "the transcript should not add a second border above the prompt:\n{rendered}"
    );
    assert!(text_row < bottom_row, "{rendered}");
}

#[test]
fn status_bar_keeps_workspace_metadata_when_narrow() {
    let mut app = App::new(None);
    let mut session = Session::new("s1", "one", "/tmp");
    session.model = Some("provider/a-very-long-model-name#high".into());
    app.views.push(SessionView::new(session, Vec::new()));
    app.focused = 0;
    app.connected = true;
    app.git_cwd = Some(std::path::PathBuf::from("/tmp"));
    app.git_branch = Some("main".into());

    let rendered = render_text(&mut app, 40, 20);
    let bar = status_bar_row(&rendered);
    assert!(bar.contains("/tmp · main"), "{bar}");
    assert!(bar.contains("Build ·"), "{bar}");
    assert!(UnicodeWidthStr::width(bar) <= 40, "{bar}");
}

#[test]
fn ctrl_t_cycles_reasoning_strength() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    let mut session = Session::new("s1", "one", "/tmp");
    session.model = Some("deepseek/deepseek-v4.1-flash".into());
    app.views.push(SessionView::new(session, Vec::new()));
    app.focused = 0;
    app.focus = Focus::Input;
    app.input.enter_insert();
    app.connected = true;

    // No suffix means the default medium, so the first step is high.
    assert_eq!(app.model_header_parts().2.as_deref(), Some("medium"));
    app.status = "ready".into();
    for (expected, variant) in [
        ("deepseek/deepseek-v4.1-flash#high", "high"),
        ("deepseek/deepseek-v4.1-flash#low", "low"),
        ("deepseek/deepseek-v4.1-flash", "medium"),
        ("deepseek/deepseek-v4.1-flash#high", "high"),
        ("deepseek/deepseek-v4.1-flash#low", "low"),
    ] {
        app.handle_key(
            KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL),
            &tx,
        );
        assert_eq!(app.views[0].session.model.as_deref(), Some(expected));
        assert_eq!(app.model_header_parts().2.as_deref(), Some(variant));
        assert_eq!(
            app.status, "ready",
            "Ctrl-T must not duplicate the reasoning label"
        );
        assert!(app.input.text().is_empty());
        match rx.try_recv().expect("set model command") {
            Command::SetModel { model, .. } => {
                assert_eq!(model.as_deref(), Some(expected));
            }
            _ => panic!("unexpected command"),
        }
    }
}

#[test]
fn prompt_is_a_minimal_styled_panel_with_command_menu() {
    let mut app = App::new(None);
    let mut session = Session::new("s1", "prompt polish", "/home/shiyi/git/eix");
    session.model = Some("openai/gpt-5".into());
    session.status = SessionStatus::Running;
    app.views.push(SessionView::new(session, Vec::new()));
    app.focused = 0;
    app.focus = Focus::Input;
    app.connected = true;

    let empty = render_text(&mut app, 80, 20);
    assert!(empty.contains("Build · ⠋"), "{empty}");
    assert!(!empty.contains("eixd"), "no footer brand: {empty}");
    assert!(!empty.contains("/cmds"), "no footer hints: {empty}");
    assert!(empty.contains("1 ⠋ prompt polish"), "{empty}");
    assert!(
        empty.contains('╭'),
        "the composer keeps its border: {empty}"
    );
    assert!(
        empty.contains('╮'),
        "the composer keeps its border: {empty}"
    );
    assert!(!empty.contains("❯"), "{empty}");
    assert!(empty.contains(" N "), "{empty}");
    assert!(!empty.contains("INSERT"), "{empty}");
    let lines: Vec<&str> = empty.lines().collect();
    let top_border = lines
        .iter()
        .position(|line| line.contains('╭'))
        .expect("prompt top border");
    let prompt_bottom = lines
        .iter()
        .rposition(|line| line.contains('╰'))
        .expect("prompt bottom");
    let status_bar = status_bar_row(&empty);
    assert!(!lines[top_border].contains("~/git/eix"), "{empty}");
    assert!(!lines[prompt_bottom - 1].contains(" N "), "{empty}");
    assert!(!lines[prompt_bottom - 1].contains("Build"), "{empty}");
    assert!(status_bar.contains(" N · Build ·"), "{empty}");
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
fn status_feedback_uses_top_right_toasts() {
    let mut app = App::new(None);
    let mut session = Session::new("s1", "status test", "/tmp");
    session.model = Some("openai/gpt-5".into());
    app.views.push(SessionView::new(session, Vec::new()));
    app.focused = 0;
    app.focus = Focus::Input;
    app.connected = true;

    // Lifecycle chatter, progress, popup contents and successful command
    // feedback are already visible elsewhere; none of them become toasts.
    for hidden in [
        "attached",
        "connected to eixd 0.1.0",
        "idle",
        "running",
        "sending…",
        "sending queued prompt…",
        "retrying 2/5",
        "model: loading provider catalogs…",
        "approvals · Enter opens · y/n answer · Esc closes",
        "mode: full",
        "pane closed",
        "no tasks",
        "no MCP servers configured (see [mcp.servers])",
        "no branch matched",
        "3 model(s)",
        "inserted skill foo",
        "colorscheme preview · Enter apply · Esc cancel",
        "no images attached",
    ] {
        app.status = hidden.into();
        let text = render_text(&mut app, 80, 20);
        let bar = status_bar_row(&text);
        assert!(!bar.contains(hidden), "{hidden}: {bar}");
        assert!(
            !text
                .lines()
                .nth(1)
                .is_some_and(|line| line.contains(hidden)),
            "{hidden}: {text}"
        );
        assert!(app.toasts.is_empty(), "{hidden}");
    }
    assert!(!status_bar_row(&render_text(&mut app, 80, 20)).contains("status test"));

    app.status = "retrying 2/5".into();
    let text = render_text(&mut app, 80, 20);
    let bar = status_bar_row(&text);
    assert!(bar.contains("Build ·"), "{bar}");
    assert!(!bar.contains("retrying 2/5"), "{bar}");
    assert!(bar.contains("gpt-5"), "{bar}");

    // The primary group is ordered Vim mode → agent mode → model →
    // provider → reasoning, and cwd stays pinned to the right edge.
    assert!(bar.trim_start().starts_with("N · Build ·"), "{bar}");
    let vim_mode = bar.find('N').unwrap();
    let build = bar.find("Build").unwrap();
    let model = bar.find("gpt-5").unwrap();
    let provider = bar.find("openai").unwrap();
    let reasoning = bar.find("medium").unwrap();
    assert!(
        vim_mode < build && build < model && model < provider && provider < reasoning,
        "{bar}"
    );
    assert!(bar.trim_end().ends_with("/tmp"), "{bar}");
    assert!(app.status_bar_middle().is_none());

    // A failure with no other visible surface is worth one warning toast.
    app.status = "cannot close the last pane".into();
    let text = render_text(&mut app, 80, 20);
    assert!(
        text.lines()
            .nth(1)
            .is_some_and(|line| line.contains("cannot close the last pane")),
        "{text}"
    );
    assert!(
        !status_bar_row(&text).contains("cannot close the last pane"),
        "{text}"
    );
    assert_eq!(
        app.toasts.last().map(|toast| toast.tone),
        Some(ToastTone::Warning)
    );

    // The mode badge follows the active context, not the editor buffer.
    app.focus = Focus::Transcript;
    let text = render_text(&mut app, 80, 20);
    let bar = status_bar_row(&text);
    assert!(bar.trim_start().starts_with("N · Build ·"), "{text}");
}

#[test]
fn warning_status_filter_is_narrow() {
    for status in [
        "cannot close the last pane",
        "no session",
        "no session to search",
        "no previous search",
        "no matches",
        "no earlier prompts in this session",
        "no pending approvals",
        "no queued prompts",
        "no queued prompt at that index",
        "no diff to review",
        "no hunks selected; press a to select all",
        "this approval has no file to open",
        "no integration state yet",
        "reasoning: no model",
        "that session is no longer listed",
        "session 3 is not open",
        "process is not running",
        "approval was stale; the daemon is still waiting",
        "editor: permission denied",
        "usage: :r!<shell command>",
        "dropped 3 notifications",
        "wait for the running turn before sending images",
        "patch conflict: go/main.go",
        "queue index out of range",
    ] {
        assert!(status_needs_warning(status), "{status}");
    }

    for status in [
        "sending…",
        "upstream error · retrying 2/5 in 1.5s: 500",
        "rate limited · retrying 1/5 in 4.0s",
        "model: loading provider catalogs…",
        "approvals · Enter opens · y/n answer · Esc closes",
        "mode → Build",
        "pane closed",
        "session created",
        "draft saved",
        "no tasks",
        "no MCP servers configured (see [mcp.servers])",
        "no branch matched",
        "no images attached",
        "no changes",
        "3 model(s)",
        "inserted skill foo",
        "colorscheme preview · Enter apply · Esc cancel",
        "patch applied: go/main.go",
        "process abcd1234 exited (0)",
        "sub-agent finished",
        "session is already open",
    ] {
        assert!(!status_needs_warning(status), "{status}");
    }
}

#[test]
fn visible_error_dialog_suppresses_duplicate_warning() {
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("s1", "one", "/tmp"),
        Vec::new(),
    ));
    app.focused = 0;
    app.error = Some("provider returned 500".into());
    app.status = "config error".into();

    assert!(app.status_warning_is_redundant());
    let text = render_text(&mut app, 80, 20);
    assert!(text.contains("provider returned 500"), "{text}");
    assert!(app.toasts.is_empty());
}

#[test]
fn open_picker_suppresses_status_warnings() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("s1", "one", "/tmp"),
        Vec::new(),
    ));
    app.focused = 0;
    app.open_picker(PickerKind::Commands, &tx);
    app.status = "mcp: error — connection refused".into();

    assert!(app.status_warning_is_redundant());
    let _text = render_text(&mut app, 80, 20);
    assert!(app.toasts.is_empty());
}

#[test]
fn attention_alerts_render_top_right_without_moving_the_statusline() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    let mut session = Session::new("s1", "status test", "/tmp");
    session.model = Some("openai/gpt-5".into());
    app.views.push(SessionView::new(session, Vec::new()));
    app.views.push(SessionView::new(
        Session::new("s2", "worker", "/tmp"),
        Vec::new(),
    ));
    app.focused = 0;
    app.focus = Focus::Input;
    app.connected = true;
    app.status = "retrying 2/5".into();

    app.handle_event(
        Event::Notification(eix_core::Notification::new(
            "session.attention",
            serde_json::json!({"session_id": "s2", "status": "awaiting_approval"}),
        )),
        &tx,
    );

    let text = render_text(&mut app, 80, 20);
    assert!(
        text.lines()
            .nth(1)
            .is_some_and(|line| line.contains("worker · awaiting_approval in pane 2")),
        "{text}"
    );
    let bar = status_bar_row(&text);
    assert!(!bar.contains("worker · awaiting_approval"), "{bar}");
    assert!(!bar.contains("retrying 2/5"), "{bar}");
    assert!(bar.contains("gpt-5"), "{bar}");
    assert_eq!(
        app.toasts.last().map(|toast| toast.tone),
        Some(ToastTone::Warning)
    );

    // Expiry removes the notice without replaying the alert or moving the
    // persistent statusline metadata.
    app.toasts.last_mut().expect("attention toast").expires_at =
        Instant::now() - Duration::from_millis(1);
    let text = render_text(&mut app, 80, 20);
    assert!(!text.contains("worker · awaiting_approval"), "{text}");
    let bar = status_bar_row(&text);
    assert!(bar.contains("gpt-5"), "{bar}");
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
    assert_eq!(composer_background(app.theme), Color::Reset);
    assert_eq!(dialog_background(app.theme), Color::Reset);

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

    // Floating overlays also stay transparent; only the selected row may carry
    // a highlight fill.
    app.open_picker(PickerKind::Themes, &tx);
    terminal.draw(|frame| app.draw(frame)).unwrap();
    let dialog = search_dialog_rect(terminal.backend().buffer().area);
    let buffer = terminal.backend().buffer();
    assert_eq!(
        buffer[(dialog.x + 2, dialog.y + 1)].bg,
        Color::Reset,
        "default picker painted an opaque dialog"
    );
    assert_eq!(
        buffer[(pane.x + 2, pane.y + 2)].bg,
        Color::Reset,
        "default picker repainted the pane background"
    );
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
        color_distance(pane, background) < color_distance(composer_border(theme), background) / 2,
        "the divider should sit much closer to the page than the muted text tone"
    );
    assert!(
        color_distance(outer, background) < color_distance(pane, background),
        "the terminal edge should fade further than an internal divider"
    );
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

fn color_distance(a: Color, b: Color) -> i32 {
    match (a, b) {
        (Color::Rgb(ar, ag, ab), Color::Rgb(br, bg, bb)) => {
            (i32::from(ar) - i32::from(br)).abs()
                + (i32::from(ag) - i32::from(bg)).abs()
                + (i32::from(ab) - i32::from(bb)).abs()
        }
        _ => 0,
    }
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
    assert_eq!(composer_input_border(theme, true), Color::Reset);
    assert_eq!(composer_input_border(theme, false), Color::DarkGray);

    // Presets still paint their own accent hue.
    let preset = Theme::from_config(&eix_core::ThemeConfig {
        preset: Some("dark-github".into()),
        ..Default::default()
    });
    assert!(matches!(composer_accent(preset), Color::Rgb(..)));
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

#[test]
fn prompt_errors_render_in_a_dialog_not_the_input_header() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(session_pane("s1", "one"));
    app.focused = 0;
    app.focus = Focus::Input;
    app.connected = true;
    app.error = Some("provider returned 500".into());

    let text = render_text(&mut app, 80, 20);
    assert!(text.contains("Build ·"), "{text}");
    assert!(!text.contains("error: provider returned 500"), "{text}");
    assert!(text.contains(" error "), "{text}");
    assert!(text.contains("provider returned 500"), "{text}");

    // The dialog is modal; typing does not reach the editor.
    let mode = app.input.mode();
    app.handle_key(KeyEvent::new(KeyCode::Char('i'), KeyModifiers::NONE), &tx);
    assert!(app.error.is_some());
    assert_eq!(app.input.mode(), mode);

    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);
    assert!(app.error.is_none());
    let text = render_text(&mut app, 80, 20);
    assert!(!text.contains("provider returned 500"), "{text}");
}

#[test]
fn a_message_mentioning_slash_exit_is_still_sent() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(session_pane("s1", "one"));
    app.focused = 0;
    app.focus = Focus::Input;
    app.input.set_text("please run /exit later");
    app.handle_input_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);

    assert!(!app.should_quit);
    assert_eq!(app.views.len(), 1);
    match rx.try_recv().expect("submit") {
        Command::Submit { text, .. } => assert_eq!(text, "please run /exit later"),
        _ => panic!("expected a submit"),
    }
}

fn find_command(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<Command>,
    matches: impl Fn(&Command) -> bool,
) -> Option<Command> {
    while let Ok(command) = rx.try_recv() {
        if matches(&command) {
            return Some(command);
        }
    }
    None
}

#[test]
fn rename_diff_doctor_goal_and_schedules_dispatch_to_the_daemon() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);

    assert!(app.handle_prompt_command("/rename auth flow", &tx));
    assert!(matches!(
        find_command(&mut rx, |command| matches!(command, Command::RenameSession { .. })),
        Some(Command::RenameSession { name, .. }) if name == "auth flow"
    ));

    assert!(app.handle_prompt_command("/diff staged", &tx));
    assert!(matches!(
        find_command(&mut rx, |command| matches!(
            command,
            Command::WorkspaceDiff { .. }
        )),
        Some(Command::WorkspaceDiff { staged: true, .. })
    ));

    assert!(app.handle_prompt_command("/doctor", &tx));
    assert!(find_command(&mut rx, |command| matches!(command, Command::Doctor)).is_some());

    assert!(app.handle_prompt_command("/goal ship the release", &tx));
    assert!(matches!(
        find_command(&mut rx, |command| matches!(command, Command::Goal { .. })),
        Some(Command::Goal {
            text: Some(text),
            done: None,
            clear: false,
            ..
        }) if text == "ship the release"
    ));

    assert!(app.handle_prompt_command("/goal done", &tx));
    assert!(matches!(
        find_command(&mut rx, |command| matches!(command, Command::Goal { .. })),
        Some(Command::Goal {
            done: Some(true),
            ..
        })
    ));

    assert!(app.handle_prompt_command("/loop 10m check the build", &tx));
    assert!(matches!(
        find_command(&mut rx, |command| matches!(command, Command::AddSchedule { .. })),
        Some(Command::AddSchedule {
            kind,
            interval_secs: 600,
            prompt,
            ..
        }) if kind == "loop" && prompt == "check the build"
    ));

    assert!(app.handle_prompt_command("/schedule +30m run the tests", &tx));
    assert!(matches!(
        find_command(&mut rx, |command| matches!(command, Command::AddSchedule { .. })),
        Some(Command::AddSchedule {
            kind,
            at: Some(at),
            prompt,
            ..
        }) if kind == "once" && prompt == "run the tests" && at > eix_core::now_ms()
    ));

    assert!(app.handle_prompt_command("/loop stop", &tx));
    assert!(matches!(
        find_command(&mut rx, |command| matches!(command, Command::RemoveSchedules { .. })),
        Some(Command::RemoveSchedules {
            session_id: Some(_),
            kind: Some(kind),
            ..
        }) if kind == "loop"
    ));
}

#[test]
fn rename_and_schedule_reject_empty_arguments() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);

    assert!(app.handle_prompt_command("/rename ", &tx));
    assert!(app
        .error
        .as_deref()
        .is_some_and(|err| err.contains("/rename")));
    assert!(find_command(&mut rx, |command| matches!(
        command,
        Command::RenameSession { .. }
    ))
    .is_none());

    assert!(app.handle_prompt_command("/loop nonsense prompt", &tx));
    assert!(app
        .error
        .as_deref()
        .is_some_and(|err| err.contains("/loop")));
    assert!(find_command(&mut rx, |command| matches!(
        command,
        Command::AddSchedule { .. }
    ))
    .is_none());
}

#[test]
fn duration_and_schedule_parsing_accepts_compound_units() {
    use super::command::{parse_duration, parse_schedule_at};

    assert_eq!(parse_duration("90s"), Some(90));
    assert_eq!(parse_duration("10m"), Some(600));
    assert_eq!(parse_duration("1h30m"), Some(5_400));
    assert_eq!(parse_duration("1d"), Some(86_400));
    assert_eq!(parse_duration("5"), Some(5));
    assert_eq!(parse_duration("0"), None);
    assert_eq!(parse_duration("m"), None);
    assert_eq!(parse_duration("5x"), None);

    let at = parse_schedule_at("+10m").expect("relative schedule");
    assert!(at >= eix_core::now_ms() + 9 * 60 * 1_000);
}

#[test]
fn builtin_review_commands_expand_into_prompts() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);

    for (command, needle) in [
        ("/code-review the parser", "Review the current changes"),
        ("/security-review", "security review"),
        ("/simplify", "Simplify the code"),
        ("/verify", "Verify the current change"),
    ] {
        assert!(app.handle_prompt_command(command, &tx), "{command}");
        let Some(Command::Submit { text, .. }) =
            find_command(&mut rx, |command| matches!(command, Command::Submit { .. }))
        else {
            panic!("{command} did not submit a prompt");
        };
        assert!(text.contains(needle), "{command}: {text}");
        assert!(
            !text.contains("$ARGUMENTS"),
            "{command} left the placeholder: {text}"
        );
        // Pretend the daemon finished the previous turn; otherwise the next
        // command is queued instead of submitted.
        app.submitting = false;
        app.submitting_session = None;
    }

    // The focus argument is appended to the template.
    assert!(app.handle_prompt_command("/code-review the parser", &tx));
    let Some(Command::Submit { text, .. }) =
        find_command(&mut rx, |command| matches!(command, Command::Submit { .. }))
    else {
        panic!("code-review did not submit a prompt");
    };
    assert!(text.contains("the parser"), "{text}");
}

#[test]
fn diff_opens_a_searchable_picker_with_per_file_previews() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    app.open_picker(PickerKind::Diff, &tx);
    let diff = "\
diff --git a/src/main.rs b/src/main.rs
--- a/src/main.rs
+++ b/src/main.rs
@@ -1 +1,2 @@
 fn main() {}
+let added = 1;
diff --git a/README.md b/README.md
--- a/README.md
+++ b/README.md
@@ -1 +1 @@
-old
+new
";
    app.handle_event(
        Event::WorkspaceDiff {
            result: eix_core::WorkspaceDiffResult {
                diff: diff.into(),
                files: 2,
                truncated: false,
                notes: vec!["untracked: new.rs".into()],
            },
            staged: false,
        },
        &tx,
    );
    let picker = app.picker.as_ref().expect("diff picker");
    assert_eq!(picker.kind, PickerKind::Diff);
    assert!(!picker.loading);
    let values: Vec<&str> = picker
        .items
        .iter()
        .map(|item| item.value.as_str())
        .collect();
    assert_eq!(values, ["src/main.rs", "README.md", "<notes>"]);
    assert_eq!(picker.items[0].detail.as_deref(), Some("+1 -0"));
    assert_eq!(picker.items[1].detail.as_deref(), Some("+1 -1"));
    assert!(picker.items[0]
        .preview
        .as_deref()
        .is_some_and(|preview| preview.contains("+let added = 1;")));
    assert!(picker.items[0]
        .preview
        .as_deref()
        .is_some_and(|preview| !preview.contains("README")));
    assert!(picker.items[2]
        .preview
        .as_deref()
        .is_some_and(|preview| preview.contains("untracked: new.rs")));
    assert_eq!(app.status, "diff: 2 file(s) · notes at the end");

    // Typing searches file rows; notes stay in the list for the empty query.
    app.picker.as_mut().unwrap().query = "read".into();
    let filtered = app.filtered_items();
    assert_eq!(filtered.len(), 1);
    assert_eq!(
        app.picker.as_ref().unwrap().items[filtered[0]].value,
        "README.md"
    );

    // Enter opens the selected file in the scrollable full-screen view.
    app.handle_picker_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
    assert!(app.picker.is_none());
    let view = app.text_view.as_ref().expect("file diff overlay");
    assert!(view.title.contains("README.md"));
    assert!(view.lines.iter().any(|line| line == "+new"));
}

#[test]
fn diff_picker_parses_deleted_binary_and_quoted_paths() {
    let diff = "\
diff --git a/old.txt b/old.txt
deleted file mode 100644
--- a/old.txt
+++ /dev/null
@@ -1 +0,0 @@
-bye
diff --git a/logo.png b/logo.png
Binary files a/logo.png and b/logo.png differ
diff --git \"a/with space.txt\" \"b/with space.txt\"
--- \"a/with space.txt\"
+++ \"b/with space.txt\"
@@ -1 +1 @@
-a
+b
";
    let items = diff_picker_items(diff, &[]);
    let values: Vec<&str> = items.iter().map(|item| item.value.as_str()).collect();
    assert_eq!(values, ["old.txt", "logo.png", "with space.txt"]);
    assert_eq!(items[0].detail.as_deref(), Some("+0 -1"));
    assert_eq!(items[1].detail.as_deref(), Some("binary"));

    let empty = diff_picker_items("", &[]);
    assert_eq!(empty[0].value, "<none>");
    assert_eq!(empty[0].label, "no changes");
}

#[test]
fn diff_picker_previews_old_and_new_side_by_side_with_syntax_colors() {
    let mut app = app_with_panes(&["s1"]);
    let diff = "\
diff --git a/src/main.rs b/src/main.rs
--- a/src/main.rs
+++ b/src/main.rs
@@ -1 +1 @@
-let old = 1;
+let new = 2;
";
    app.picker = Some(Picker {
        kind: PickerKind::Diff,
        query: String::new(),
        selected: 0,
        provider: None,
        scope: None,
        items: vec![PickerItem::new("src/main.rs")
            .with_label("src/main.rs")
            .with_detail("+1 -1")
            .with_preview(diff)],
        items_rev: 0,
        filter: PickerFilterCache::default(),
        scroll: 0,
        loading: false,
        preview: PickerPreview::default(),
        preview_request: None,
    });

    let filtered = app.picker_filtered();
    let rich = app
        .picker_preview_rich(&filtered, 12, 120)
        .expect("diff preview renders side by side");
    let rows: Vec<String> = rich.lines.iter().map(|line| line_text(line)).collect();
    // `vim -d`: the deletion stays on the left of the same row as its addition.
    let changed = rows
        .iter()
        .find(|row| row.contains("let old"))
        .unwrap_or_else(|| panic!("no changed row in {rows:?}"));
    assert!(changed.contains(" │ "), "{changed:?}");
    assert!(changed.contains("let new"), "{changed:?}");
    assert!(
        changed.find("let old") < changed.find("let new"),
        "{changed:?}"
    );
    // The reset theme paints no background, so an RGB foreground is syntect.
    let syntax = rich.lines.iter().any(|line| {
        line.spans
            .iter()
            .filter_map(|span| span.style.fg)
            .any(|color| matches!(color, Color::Rgb(..)))
    });
    assert!(syntax, "the code columns should be syntax highlighted");

    // The pane shows one screen; Enter opens the rest in the overlay.
    let short = app.picker_preview_rich(&filtered, 2, 120).expect("rebuilt");
    assert_eq!(short.lines.len(), 2);
    assert!(line_text(&short.lines[1]).contains("Enter opens the full diff"));

    // Too narrow for two code columns: unified highlighting instead of a
    // squeezed pair.
    let narrow = app.picker_preview_rich(&filtered, 12, 16).expect("narrow");
    let narrow: Vec<String> = narrow.lines.iter().map(|line| line_text(line)).collect();
    assert!(narrow.iter().any(|row| row.contains("let old")));
    assert!(narrow.iter().any(|row| row.contains("let new")));
    assert!(!narrow.iter().any(|row| row.contains(" │ ")), "{narrow:?}");

    // The notes row is prose, so it keeps the wrapped plain-text path.
    app.picker.as_mut().unwrap().items = vec![PickerItem::new("<notes>")
        .with_label("diff notes")
        .with_preview("untracked: a.rs")];
    app.picker.as_mut().unwrap().preview = PickerPreview::default();
    let notes = app.picker_filtered();
    assert!(app.picker_preview_rich(&notes, 12, 120).is_none());
}

#[test]
fn text_overlay_scrolls_and_closes() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    let text = (1..=40)
        .map(|line| format!("+line {line}"))
        .collect::<Vec<_>>()
        .join("\n");
    app.open_text_view("diff · s1", &text);
    let view = app.text_view.as_ref().expect("text overlay");
    assert!(view.title.contains("diff"));
    assert_eq!(view.lines.len(), 40);

    app.handle_key(KeyEvent::new(KeyCode::Char('G'), KeyModifiers::NONE), &tx);
    assert_eq!(app.text_view.as_ref().unwrap().scroll, usize::MAX);
    // Drawing clamps "end" to the last page instead of an out-of-range index.
    let _ = render_text(&mut app, 80, 20);
    let scroll = app.text_view.as_ref().unwrap().scroll;
    assert!(scroll < app.text_view.as_ref().unwrap().lines.len());

    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);
    assert!(app.text_view.is_none());
}

#[test]
fn doctor_results_open_in_the_text_overlay() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    app.handle_event(
        Event::Doctor(vec!["socket /tmp/eix.sock".into(), "snapshot on".into()]),
        &tx,
    );
    let view = app.text_view.as_ref().expect("doctor overlay");
    assert_eq!(view.title, "doctor");
    assert!(view.doctor.is_some());
    assert!(view.lines.iter().any(|line| line.contains("/tmp/eix.sock")));
    assert!(view.lines.iter().any(|line| line.contains("snapshot")));
    assert!(view.lines.iter().any(|line| line.contains("paths")));
    assert!(view.lines.iter().any(|line| line.contains("tools")));
}

#[test]
fn doctor_overlay_renders_sections_and_warns() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = app_with_panes(&["s1"]);
    app.handle_event(
        Event::Doctor(vec![
            "socket   /tmp/eix.sock".into(),
            "data     /tmp/data".into(),
            "model    provider/model".into(),
            "key      absent (set EIX_API_KEY)".into(),
            "warning  api key is stored in plain text".into(),
        ]),
        &tx,
    );
    let text = render_text(&mut app, 120, 40);
    assert!(text.contains("▍ paths"), "{text}");
    assert!(text.contains("▍ model"), "{text}");
    assert!(text.contains("▍ warnings"), "{text}");
    assert!(text.contains("1 warning needs attention"), "{text}");
    assert!(text.contains("! api key is stored"), "{text}");
    assert!(text.contains("socket"), "{text}");
}

fn command_app_with_turns() -> App {
    let events = vec![
        SessionEvent::new(
            "s1",
            1,
            EventKind::UserMessage,
            serde_json::json!({"text": "first request"}),
        ),
        SessionEvent::new(
            "s1",
            2,
            EventKind::AssistantMessage,
            serde_json::json!({"text": "first answer", "model": "test"}),
        ),
        SessionEvent::new(
            "s1",
            3,
            EventKind::UserMessage,
            serde_json::json!({"text": "second request"}),
        ),
        SessionEvent::new(
            "s1",
            4,
            EventKind::AssistantMessage,
            serde_json::json!({"text": "second answer", "model": "test"}),
        ),
        SessionEvent::new(
            "s1",
            5,
            EventKind::UserMessage,
            serde_json::json!({"text": "third request"}),
        ),
    ];
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("s1", "rewind", "/tmp"),
        events,
    ));
    app.focused = 0;
    app
}

fn drain_commands(rx: &mut tokio::sync::mpsc::UnboundedReceiver<Command>) -> Vec<Command> {
    let mut commands = Vec::new();
    while let Ok(command) = rx.try_recv() {
        commands.push(command);
    }
    commands
}

#[test]
fn undo_aliases_rewind_and_opens_the_checkpoint_picker() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = command_app_with_turns();
    assert!(app.handle_command_text("/undo", &tx, true));

    let picker = app.picker.as_ref().expect("rewind picker");
    assert_eq!(picker.kind, PickerKind::Rewind);
    assert_eq!(
        picker
            .items
            .iter()
            .map(|item| item.value.as_str())
            .collect::<Vec<_>>(),
        vec!["5", "3", "1"]
    );
}

#[test]
fn rewind_number_counts_back_from_the_newest_turn_and_takes_a_scope() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = command_app_with_turns();
    assert!(app.handle_command_text("/rewind 2 files", &tx, true));

    let sent = drain_commands(&mut rx);
    assert!(
        sent.iter().any(|command| matches!(
            command,
            Command::Rewind {
                session_id,
                at_seq: 3,
                scope: eix_core::RewindScope::Files,
            } if session_id == "s1"
        )),
        "unexpected commands: {}",
        sent.len()
    );

    // A literal event sequence is accepted too.
    assert!(app.handle_command_text("/rewind e1 chat", &tx, true));
    let sent = drain_commands(&mut rx);
    assert!(sent.iter().any(|command| matches!(
        command,
        Command::Rewind {
            at_seq: 1,
            scope: eix_core::RewindScope::Conversation,
            ..
        }
    )));
}

#[test]
fn rewind_rejects_unknown_checkpoints_and_scopes() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = command_app_with_turns();
    assert!(app.handle_command_text("/rewind 99", &tx, true));
    assert!(app.error.is_some());
    assert!(!drain_commands(&mut rx)
        .iter()
        .any(|command| matches!(command, Command::Rewind { .. })));

    app.error = None;
    assert!(app.handle_command_text("/rewind 1 sideways", &tx, true));
    assert!(app.error.is_some());
    assert!(!drain_commands(&mut rx)
        .iter()
        .any(|command| matches!(command, Command::Rewind { .. })));
}

#[test]
fn context_command_requests_the_ledger_and_renders_it() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = command_app_with_turns();
    assert!(app.handle_command_text("/context all", &tx, true));
    assert!(drain_commands(&mut rx).iter().any(|command| matches!(
        command,
        Command::ContextInfo {
            session_id,
            all: true,
        } if session_id == "s1"
    )));

    let info = eix_core::ContextLedgerResult {
        entries: vec![eix_core::ContextEntryInfo {
            id: "e1".into(),
            sector: eix_core::Sector::History,
            kind: "user".into(),
            tokens: 12,
            chars: 40,
            preview: "first request".into(),
            detail: "first request".into(),
            pinned: false,
            dropped: false,
            compacted: false,
            auto: false,
            editable: true,
        }],
        sectors: vec![eix_core::ContextSectorInfo {
            sector: eix_core::Sector::History,
            tokens: 12,
            budget_tokens: 100,
            entries: 1,
            pinned: 0,
            dropped: 0,
        }],
        total_tokens: 12,
        untrimmed_tokens: 12,
        budget_tokens: 100,
        trimmed: 0,
        cache: eix_core::ContextCacheInfo::default(),
    };
    app.handle_event(
        Event::ContextInfo {
            session_id: "s1".into(),
            all: true,
            info,
        },
        &tx,
    );
    let view = app.text_view.as_ref().expect("context overlay");
    let text = view.lines.join("\n");
    assert!(text.contains("history"), "{text}");
    assert!(text.contains("first request"), "{text}");
    assert!(text.contains("12 / 100 tokens"), "{text}");
}

#[test]
fn stats_command_requests_the_ledger_and_draws_charts() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = command_app_with_turns();
    assert!(app.handle_command_text("/stats", &tx, true));
    assert!(drain_commands(&mut rx).iter().any(|command| matches!(
        command,
        Command::Stats { session_id } if session_id == "s1"
    )));

    let info = eix_core::ContextLedgerResult {
        entries: Vec::new(),
        sectors: vec![
            eix_core::ContextSectorInfo {
                sector: eix_core::Sector::System,
                tokens: 300,
                budget_tokens: 1_000,
                entries: 1,
                pinned: 1,
                dropped: 0,
            },
            eix_core::ContextSectorInfo {
                sector: eix_core::Sector::History,
                tokens: 200,
                budget_tokens: 1_000,
                entries: 2,
                pinned: 0,
                dropped: 0,
            },
        ],
        total_tokens: 500,
        untrimmed_tokens: 500,
        budget_tokens: 1_000,
        trimmed: 0,
        cache: eix_core::ContextCacheInfo {
            prompt_tokens: 1_000,
            cache_read_tokens: 800,
            cache_creation_tokens: 100,
            steps: 2,
        },
    };
    // The pressure and cache plots need two steps that reported usage; the
    // fixture's assistant events carry none.
    for (seq, prompt, cached) in [(6, 400, 200), (7, 900, 700)] {
        app.views[0].events.push(SessionEvent::new(
            "s1",
            seq,
            EventKind::AssistantMessage,
            serde_json::json!({"text": "", "model": "test",
                "usage": {"prompt_tokens": prompt, "completion_tokens": 10,
                          "cache_read_tokens": cached}}),
        ));
    }
    app.handle_event(
        Event::Stats {
            session_id: "s1".into(),
            info,
        },
        &tx,
    );
    // The reply fills the sidebar, not a modal overlay: `/stats` must never take
    // the screen or the keyboard.
    assert!(app.stats_sidebar_open(), "the sidebar stays open");
    assert!(app.text_view.is_none(), "no modal overlay was opened");
    let data = &app.stats_sidebar.as_ref().expect("sidebar").data;
    assert_eq!(data.total_tokens, 500);
    assert_eq!(data.cache.read, 800);
    assert_eq!(data.sectors.len(), 2);

    // The braille plot renders as dot characters, in the right fifth of the
    // frame, while the transcript keeps the rest.
    let drawn = render_text(&mut app, 120, 50);
    // The label column is padded so every metric starts its value in the same
    // cell; assert the label and the value rather than their spacing.
    assert!(
        drawn
            .lines()
            .any(|line| { line.contains("ctx") && line.contains("500/1.0k") }),
        "{drawn}"
    );
    let sidebar_col = 120 - 24;
    assert!(
        drawn.lines().any(|line| {
            let cells: Vec<char> = line.chars().collect();
            cells.len() >= 120
                && cells[sidebar_col..]
                    .iter()
                    .collect::<String>()
                    .contains("stats ·")
        }),
        "expected the stats title in the right fifth:\n{drawn}"
    );
    assert!(
        drawn.contains("rewind"),
        "the transcript stays visible:\n{drawn}"
    );
    assert!(
        drawn
            .chars()
            .any(|c| ('\u{2801}'..='\u{28ff}').contains(&c)),
        "expected braille dots in:\n{drawn}"
    );

    // Running `/stats` again hides it, and the panes get the full width back.
    assert!(app.handle_command_text("/stats", &tx, true));
    assert!(!app.stats_sidebar_open(), "the second /stats closes it");
    let drawn = render_text(&mut app, 120, 50);
    assert!(!drawn.contains("stats · s1"), "{drawn}");
}

#[test]
fn stats_sidebar_intercepts_no_keys() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = command_app_with_turns();
    assert!(app.handle_command_text("/stats", &tx, true));
    assert!(app.stats_sidebar_open());

    // `Esc` is not the way out, and a modal overlay never opens: keys keep
    // reaching the editor exactly as they did before the sidebar appeared.
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);
    assert!(app.stats_sidebar_open(), "Esc leaves the sidebar alone");
    assert!(app.text_view.is_none(), "no modal overlay took the keys");

    app.handle_key(KeyEvent::new(KeyCode::Char('i'), KeyModifiers::NONE), &tx);
    assert_eq!(
        app.input.mode(),
        Mode::Insert,
        "the prompt still takes keys"
    );
    for character in "hello".chars() {
        app.handle_key(
            KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE),
            &tx,
        );
    }
    assert_eq!(app.input.text(), "hello");
    assert!(app.stats_sidebar_open(), "typing never closes it");
}

#[test]
fn status_is_an_alias_for_stats() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = command_app_with_turns();

    // `leader w` and `/stats` are the same toggle; `/status` stays accepted so
    // the sidebar can be reached by either spelling. The menu only lists the
    // canonical name, so the alias never widens the picker.
    assert_eq!(command_alias("status"), Some("stats"));
    assert!(app.handle_command_text("/status", &tx, true));
    assert!(app.error.is_none(), "{:?}", app.error);
    assert!(app.stats_sidebar_open(), "/status opens the sidebar");
    assert!(app.handle_command_text("/status", &tx, true));
    assert!(!app.stats_sidebar_open(), "the second /status closes it");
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
fn stats_sidebar_rebuilds_the_charts_as_the_turn_grows() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = command_app_with_turns();
    assert!(app.handle_command_text("/stats", &tx, true));
    app.handle_event(
        Event::Stats {
            session_id: "s1".into(),
            info: eix_core::ContextLedgerResult {
                total_tokens: 500,
                budget_tokens: 1_000,
                ..Default::default()
            },
        },
        &tx,
    );
    let before = app.stats_sidebar.as_ref().unwrap().data.steps.len();

    // A step that reports usage mid-turn, the way streaming events arrive.
    app.views[0].events.push(SessionEvent::new(
        "s1",
        9,
        EventKind::AssistantMessage,
        serde_json::json!({"text": "", "model": "test",
            "usage": {"prompt_tokens": 400, "completion_tokens": 10,
                      "cache_read_tokens": 200}}),
    ));
    app.views[0].events_rev += 1;
    app.tick(&tx);

    let sidebar = app.stats_sidebar.as_ref().unwrap();
    assert_eq!(
        sidebar.data.steps.len(),
        before + 1,
        "the pressure plot picked up the new step without reopening /stats"
    );
}

#[test]
fn effort_sets_the_model_variant() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = command_app_with_turns();
    app.views[0].session.model = Some("mock-model".into());

    assert!(app.handle_command_text("/effort high", &tx, true));
    let sent = drain_commands(&mut rx);
    assert!(sent.iter().any(|command| matches!(
        command,
        Command::SetModel {
            session_id,
            model: Some(model),
        } if session_id == "s1" && model == "mock-model#high"
    )));
    assert_eq!(
        app.views[0].session.model.as_deref(),
        Some("mock-model#high")
    );

    assert!(app.handle_command_text("/effort medium", &tx, true));
    let sent = drain_commands(&mut rx);
    assert!(sent.iter().any(|command| matches!(
        command,
        Command::SetModel {
            model: Some(model),
            ..
        } if model == "mock-model"
    )));
}

#[test]
fn editor_switches_between_vim_and_plain_editing() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = command_app_with_turns();
    assert!(!app.input.is_plain(), "the Vim editor is the default");

    // Plain editing: a letter that is a Vim command types verbatim, and Esc no
    // longer switches modes.
    assert!(app.handle_command_text("/editor plain", &tx, true));
    assert!(app.error.is_none(), "{:?}", app.error);
    assert!(app.input.is_plain());
    app.input
        .handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE));
    app.input
        .handle_key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::NONE));
    assert_eq!(app.input.text(), "dw");
    app.input
        .handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert_eq!(app.input.mode(), Mode::Insert, "plain mode keeps typing");

    // The badge says `T` (typing) instead of a Vim mode letter.
    let line = line_text(&app.status_bar_left());
    assert!(line.starts_with(" T "), "plain badge: {line:?}");

    // Switching back restores the modal editor. A slash command clears the
    // prompt before it dispatches, so what matters here is that the prompt is
    // immediately usable again; the draft itself is preserved by
    // `Editor::set_plain`, which the editor tests cover directly.
    assert!(app.handle_command_text("/editor vim", &tx, true));
    assert!(!app.input.is_plain());
    // Vim editing is back: Esc leaves insert mode again.
    app.input
        .handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert_eq!(
        app.input.mode(),
        Mode::Normal,
        "vim modal editing is restored"
    );
    app.input
        .handle_key(KeyEvent::new(KeyCode::Char('i'), KeyModifiers::NONE));
    app.input
        .handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE));
    assert_eq!(app.input.text(), "x", "i returns to insert mode and types");

    // A typo is a usage error, not a silent fallback.
    assert!(app.handle_command_text("/editor emacs-ultra", &tx, true));
    assert!(app.error.is_some());
    assert!(!app.input.is_plain(), "unchanged after a rejected name");
}

#[test]
fn plain_editing_leaves_the_prompt_on_a_single_esc() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = command_app_with_turns();
    assert!(app.handle_command_text("/editor plain", &tx, true));
    app.focus_input();
    assert_eq!(app.focus, Focus::Input);

    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);
    // No mode to leave and no triple-tap to learn: one Esc hands the keyboard
    // back to the transcript, and the draft stays intact.
    assert_eq!(
        app.focus,
        Focus::Transcript,
        "a single Esc leaves the prompt"
    );
    assert!(app.input.is_plain(), "the editor choice is untouched");
    assert!(!app.should_quit);
}

#[test]
fn editor_opens_a_picker_with_the_current_flavour_selected() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = command_app_with_turns();

    // No argument opens the picker instead of printing a status line.
    assert!(app.handle_command_text("/editor", &tx, true));
    let picker = app.picker.as_ref().expect("editor picker");
    assert_eq!(picker.kind, PickerKind::Editor);
    assert_eq!(
        picker
            .items
            .iter()
            .map(|item| item.value.as_str())
            .collect::<Vec<_>>(),
        vec!["vim", "plain"]
    );
    assert_eq!(picker.selected, 0, "vim is the default");
    assert!(app.input.is_plain() == false, "opening changes nothing");

    // Enter on the plain row switches the prompt and closes the overlay.
    app.picker.as_mut().unwrap().selected = 1;
    app.picker_enter(PickerKind::Editor, &tx);
    assert!(app.picker.is_none());
    assert!(app.input.is_plain(), "the picker applied the choice");

    // Reopening preselects the flavour now in use.
    assert!(app.handle_command_text("/editor", &tx, true));
    let picker = app.picker.as_ref().expect("editor picker");
    assert_eq!(picker.selected, 1, "plain is current");
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);
    assert!(app.picker.is_none(), "Esc closes the picker");
    assert!(app.input.is_plain(), "closing keeps the applied flavour");
}

#[test]
fn effort_opens_a_picker_with_the_current_level_selected() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = command_app_with_turns();
    app.views[0].session.model = Some("mock-model#high".into());

    assert!(app.handle_command_text("/effort", &tx, true));
    let picker = app.picker.as_ref().expect("effort picker");
    assert_eq!(picker.kind, PickerKind::Effort);
    assert_eq!(
        picker
            .items
            .iter()
            .map(|item| item.value.as_str())
            .collect::<Vec<_>>(),
        vec!["low", "medium", "high"]
    );
    // `high` is preselected, so moving up once lands on `medium`.
    let high = picker.items.len() - 1;
    assert_eq!(picker.selected, high);
    assert!(!drain_commands(&mut rx)
        .iter()
        .any(|command| matches!(command, Command::SetModel { .. })));

    app.picker.as_mut().unwrap().selected = 1;
    app.picker_enter(PickerKind::Effort, &tx);
    assert!(app.picker.is_none());
    let sent = drain_commands(&mut rx);
    assert!(sent.iter().any(|command| matches!(
        command,
        Command::SetModel {
            session_id,
            model: Some(model),
        } if session_id == "s1" && model == "mock-model"
    )));
    assert_eq!(app.status, "effort: medium");
}

#[test]
fn interrupt_policy_names_round_trip_and_ignore_unknown_values() {
    for policy in [
        InterruptPolicy::Always,
        InterruptPolicy::Focused,
        InterruptPolicy::Never,
    ] {
        assert_eq!(InterruptPolicy::parse(policy.as_str()), Some(policy));
        // Spelling is forgiving here too, like the other text commands.
        assert_eq!(
            InterruptPolicy::parse(&policy.as_str().to_uppercase()),
            Some(policy)
        );
    }
    assert_eq!(InterruptPolicy::parse("sometimes"), None);
    assert_eq!(InterruptPolicy::default(), InterruptPolicy::Focused);
}

#[test]
fn interrupt_opens_a_picker_with_the_current_choice_selected() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = command_app_with_turns();

    assert!(app.handle_command_text("/interrupt", &tx, true));
    let picker = app.picker.as_ref().expect("interrupt picker");
    assert_eq!(picker.kind, PickerKind::Interrupt);
    assert_eq!(
        picker
            .items
            .iter()
            .map(|item| item.value.as_str())
            .collect::<Vec<_>>(),
        vec!["always", "focused", "never"]
    );
    assert_eq!(picker.selected, 1, "focused is the default");

    app.picker.as_mut().unwrap().selected = 2;
    app.picker_enter(PickerKind::Interrupt, &tx);
    assert!(app.picker.is_none());
    // The policy lives on the session, so other clients read the same value.
    assert_eq!(app.views[0].session.interrupt, InterruptPolicy::Never);
    assert!(
        drain_commands(&mut rx).iter().any(|command| matches!(
            command,
            Command::SetInterrupt { session_id, policy }
                if session_id == "s1" && *policy == InterruptPolicy::Never
        )),
        "the choice is sent to the daemon, not only kept locally"
    );

    // The text form sets the same preference, and a typo is a usage error
    // rather than a silent fallback to some other policy.
    assert!(app.handle_command_text("/interrupt focused", &tx, true));
    assert_eq!(app.views[0].session.interrupt, InterruptPolicy::Focused);
    // The Vim command line form reaches the same command.
    assert!(app.handle_command_text(":interrupt always", &tx, true));
    assert_eq!(app.views[0].session.interrupt, InterruptPolicy::Always);
    assert!(app.handle_command_text("/interrupt focused", &tx, true));
    assert_eq!(app.views[0].session.interrupt, InterruptPolicy::Focused);
    assert!(app.handle_command_text("/interrupt sometimes", &tx, true));
    assert!(app.error.is_some(), "an unknown policy is rejected");
    assert_eq!(
        app.views[0].session.interrupt,
        InterruptPolicy::Focused,
        "unchanged"
    );
}

#[test]
fn ctrl_r_no_longer_changes_the_interrupt_policy() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = command_app_with_turns();
    app.focus = Focus::Transcript;
    app.views[0].session.interrupt = InterruptPolicy::Focused;

    app.handle_key(
        KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL),
        &tx,
    );
    assert_eq!(app.views[0].session.interrupt, InterruptPolicy::Focused);
    assert!(
        !drain_commands(&mut rx)
            .iter()
            .any(|command| matches!(command, Command::SetInterrupt { .. })),
        "the shortcut is gone; only /interrupt sets the policy"
    );
}

fn approval_notification(session_id: &str, approval_id: &str) -> Event {
    Event::Notification(eix_core::Notification::new(
        "tool.approval_required",
        serde_json::json!({
            "session_id": session_id,
            "turn_id": "t1",
            "approval_id": approval_id,
            "call_id": format!("call-{approval_id}"),
            "tool": "exec_command",
            "summary": "exec_command: ls",
            "arguments": {"command": "ls"},
            "risk": "medium",
            "allow_always": true,
        }),
    ))
}

#[test]
fn never_lets_a_card_wait_without_taking_the_keyboard() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = command_app_with_turns();
    app.views.push(SessionView::new(
        Session::new("s2", "other", "/tmp"),
        Vec::new(),
    ));
    // Focus the other pane, so `s1` is a background pane. The status bar's
    // attention counter deliberately skips the focused pane, and this policy is
    // about cards the user is *not* looking at.
    app.focused = 1;
    app.views[0].session.interrupt = InterruptPolicy::Never;
    app.focus = Focus::Input;
    app.views[0].follow = false;

    app.handle_event(approval_notification("s1", "a1"), &tx);

    assert!(app.approvals.contains_key("s1"), "the card still exists");
    assert_eq!(app.focus, Focus::Input, "the prompt keeps the keyboard");
    assert!(!app.views[0].follow, "the pane does not scroll to the card");
    assert_eq!(
        app.attention_count(),
        1,
        "the background card is counted, so it is not silently lost"
    );

    // A question blocks its turn the same way, so it follows the same policy.
    app.handle_event(
        Event::Notification(eix_core::Notification::new(
            "input.required",
            serde_json::json!({
                "session_id": "s1",
                "input_id": "i1",
                "call_id": "c1",
                "questions": [],
            }),
        )),
        &tx,
    );
    assert!(app.inputs.contains_key("s1"));
    assert_eq!(app.focus, Focus::Input);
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
fn diff_command_opens_a_loading_picker_and_requests_the_workspace_diff() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = command_app_with_turns();

    assert!(app.handle_command_text("/diff", &tx, true));
    let picker = app.picker.as_ref().expect("diff picker");
    assert_eq!(picker.kind, PickerKind::Diff);
    assert!(picker.loading);
    assert_eq!(app.status, "diff: loading…");
    let sent = drain_commands(&mut rx);
    assert!(sent.iter().any(|command| matches!(
        command,
        Command::WorkspaceDiff { session_id, staged } if session_id == "s1" && !staged
    )));

    assert!(app.handle_command_text("/diff staged", &tx, true));
    let sent = drain_commands(&mut rx);
    assert!(sent.iter().any(|command| matches!(
        command,
        Command::WorkspaceDiff { session_id, staged } if session_id == "s1" && *staged
    )));
    assert_eq!(app.status, "diff (staged): loading…");
}

#[test]
fn share_command_creates_and_stops_a_web_link() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = command_app_with_turns();

    assert!(app.handle_command_text("/share", &tx, true));
    let sent = drain_commands(&mut rx);
    assert!(sent.iter().any(|command| matches!(
        command,
        Command::Share { session_id } if session_id == "s1"
    )));
    assert_eq!(app.status, "share: creating link…");

    assert!(app.handle_command_text("/share stop", &tx, true));
    let sent = drain_commands(&mut rx);
    assert!(sent.iter().any(|command| matches!(
        command,
        Command::StopShare { session_id } if session_id == "s1"
    )));
    assert_eq!(app.status, "share: revoking link…");

    assert!(app.handle_command_text("/share list", &tx, true));
    assert_eq!(app.error.as_deref(), Some("usage: /share [stop]"));
}

#[test]
fn delete_removes_the_session_without_a_second_confirmation() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = command_app_with_turns();
    assert!(app.handle_command_text("/delete", &tx, true));

    let sent = drain_commands(&mut rx);
    assert!(sent.iter().any(|command| matches!(
        command,
        Command::DeleteSession { session_id } if session_id == "s1"
    )));
    assert_eq!(app.status, "deleting…");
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
fn fork_opens_a_picker_of_user_messages() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = command_app_with_turns();
    assert!(app.handle_command_text("/fork", &tx, true));

    let picker = app.picker.as_ref().expect("fork picker");
    assert_eq!(picker.kind, PickerKind::Fork);
    assert_eq!(
        picker
            .items
            .iter()
            .map(|item| item.value.as_str())
            .collect::<Vec<_>>(),
        vec!["5", "3", "1", "@all"]
    );
    assert!(!drain_commands(&mut rx)
        .iter()
        .any(|command| matches!(command, Command::Fork { .. })));

    // The newest message is selected first; Enter forks before it.
    app.picker_enter(PickerKind::Fork, &tx);
    let sent = drain_commands(&mut rx);
    assert!(
        sent.iter().any(|command| matches!(
            command,
            Command::Fork {
                session_id,
                at_seq: Some(5),
                name: None,
                branch: false,
            } if session_id == "s1"
        )),
        "unexpected commands: {}",
        sent.len()
    );
    assert!(app.picker.is_none());
    assert!(app.status.contains("e5"));
}

#[test]
fn fork_picker_reaches_older_messages_and_a_full_fork() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = command_app_with_turns();

    assert!(app.handle_command_text("/fork", &tx, true));
    app.picker.as_mut().unwrap().selected = 1;
    app.picker_enter(PickerKind::Fork, &tx);
    assert!(drain_commands(&mut rx).iter().any(|command| matches!(
        command,
        Command::Fork {
            at_seq: Some(3),
            name: None,
            ..
        }
    )));

    assert!(app.handle_command_text("/fork", &tx, true));
    let picker = app.picker.as_mut().unwrap();
    picker.selected = picker.items.len() - 1;
    app.picker_enter(PickerKind::Fork, &tx);
    assert!(drain_commands(&mut rx).iter().any(|command| matches!(
        command,
        Command::Fork {
            at_seq: None,
            name: None,
            ..
        }
    )));
}

/// Click the transcript row at `line`, inside its content rather than the
/// right-alignment padding, using the pane rect from the last draw.
fn click_transcript_line(app: &mut App, line: usize, tx: &UnboundedSender<Command>) {
    let rect = app.pane_areas[0];
    let text = app.views[0]
        .text_lines
        .get(line)
        .map(String::as_str)
        .unwrap_or_default();
    let leading = text.len() - text.trim_start_matches(' ').len();
    let mouse = |kind| MouseEvent {
        kind,
        column: rect.x + 2 + leading as u16,
        row: rect.y + 1 + line as u16,
        modifiers: KeyModifiers::NONE,
    };
    app.handle_mouse(mouse(MouseEventKind::Down(MouseButton::Left)), tx);
    app.handle_mouse(mouse(MouseEventKind::Up(MouseButton::Left)), tx);
}

#[test]
fn clicking_a_user_message_opens_the_turn_action_picker() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = command_app_with_turns();
    render_text(&mut app, 80, 30);
    app.views[0].ensure_text_lines();

    // An agent reply is not a checkpoint: clicking it must stay inert.
    let answer_line = app.views[0]
        .text_lines
        .iter()
        .position(|text| text.contains("second answer"))
        .expect("rendered answer");
    click_transcript_line(&mut app, answer_line, &tx);
    assert!(app.picker.is_none());

    let request_line = app.views[0]
        .text_lines
        .iter()
        .position(|text| text.contains("second request"))
        .expect("rendered request");
    // The right-alignment padding beside the bubble is not a click target.
    let rect = app.pane_areas[0];
    let padding = |kind| MouseEvent {
        kind,
        column: rect.x + 1,
        row: rect.y + 1 + request_line as u16,
        modifiers: KeyModifiers::NONE,
    };
    app.handle_mouse(padding(MouseEventKind::Down(MouseButton::Left)), &tx);
    app.handle_mouse(padding(MouseEventKind::Up(MouseButton::Left)), &tx);
    assert!(app.picker.is_none());

    click_transcript_line(&mut app, request_line, &tx);

    let picker = app.picker.as_ref().expect("message action picker");
    assert_eq!(picker.kind, PickerKind::MessageActions);
    assert_eq!(
        picker
            .items
            .iter()
            .map(|item| item.value.as_str())
            .collect::<Vec<_>>(),
        vec!["fork", "revert", "rewind"]
    );
    assert_eq!(
        picker
            .items
            .iter()
            .map(|item| item.label.as_str())
            .collect::<Vec<_>>(),
        vec!["fork", "revert", "rewind"]
    );
    assert!(picker.items.iter().all(|item| item.preview.is_none()));
    assert_eq!(app.pending_message_seq, Some(3));

    // `revert` undoes only that turn's files and keeps the conversation.
    app.picker.as_mut().unwrap().selected = 1;
    app.picker_enter(PickerKind::MessageActions, &tx);
    assert!(drain_commands(&mut rx).iter().any(|command| matches!(
        command,
        Command::RevertTurn {
            session_id,
            at_seq: 3,
        } if session_id == "s1"
    )));
    assert!(app.picker.is_none());
    assert_eq!(app.pending_message_seq, None);
}

#[test]
fn right_clicking_a_user_message_opens_the_same_picker() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = command_app_with_turns();
    render_text(&mut app, 80, 30);
    app.views[0].ensure_text_lines();
    let request_line = app.views[0]
        .text_lines
        .iter()
        .position(|text| text.contains("second request"))
        .expect("rendered request");
    let rect = app.pane_areas[0];
    let text = &app.views[0].text_lines[request_line];
    let leading = text.len() - text.trim_start_matches(' ').len();
    let mouse = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Right),
        column: rect.x + 2 + leading as u16,
        row: rect.y + 1 + request_line as u16,
        modifiers: KeyModifiers::NONE,
    };
    app.handle_mouse(mouse, &tx);

    let picker = app.picker.as_ref().expect("message action picker");
    assert_eq!(picker.kind, PickerKind::MessageActions);
    assert_eq!(app.pending_message_seq, Some(3));
    assert!(drain_commands(&mut rx).is_empty());
}

#[test]
fn clicking_a_picker_row_runs_it_directly() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = command_app_with_turns();
    render_text(&mut app, 80, 30);
    app.views[0].ensure_text_lines();
    let request_line = app.views[0]
        .text_lines
        .iter()
        .position(|text| text.contains("second request"))
        .expect("rendered request");
    click_transcript_line(&mut app, request_line, &tx);
    // Lay the dialog out once so the rows have hit boxes.
    render_text(&mut app, 80, 30);
    let (row, index) = *app
        .picker_row_areas
        .iter()
        .find(|(_, index)| *index == 1)
        .expect("revert row");
    assert_eq!(index, 1);
    let mouse = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: row.x + 2,
        row: row.y,
        modifiers: KeyModifiers::NONE,
    };
    app.handle_mouse(mouse, &tx);

    assert!(drain_commands(&mut rx).iter().any(|command| matches!(
        command,
        Command::RevertTurn {
            session_id,
            at_seq: 3,
        } if session_id == "s1"
    )));
    assert!(app.picker.is_none());
}

#[test]
fn message_action_picker_has_no_preview_pane() {
    assert!(!PickerKind::MessageActions.shows_preview());
    assert!(PickerKind::Files.shows_preview());
}

#[test]
fn message_action_dialog_fits_its_three_rows() {
    let area = Rect::new(0, 0, 100, 40);
    let compact = search_dialog_rect_fitting(area, 3);
    assert_eq!(compact.height, 7, "borders, search line and three rows");
    assert!(compact.height < search_dialog_rect(area).height);
    assert_eq!(compact.width, search_dialog_rect(area).width);

    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = command_app_with_turns();
    app.pending_message_seq = Some(3);
    app.open_picker(PickerKind::MessageActions, &tx);
    render_text(&mut app, area.width, area.height);
    assert_eq!(app.picker_row_areas.len(), 3);
    let first = app.picker_row_areas[0].0;
    assert_eq!(first.y, compact.y + 3);
    assert_eq!(app.picker_row_areas.last().unwrap().0.y, compact.y + 3 + 2);
}

#[test]
fn revert_command_searches_user_history_and_reverts_one_turn() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = command_app_with_turns();
    assert!(app.handle_command_text("/revert", &tx, true));

    let picker = app.picker.as_ref().expect("revert picker");
    assert_eq!(picker.kind, PickerKind::Revert);
    assert_eq!(
        picker
            .items
            .iter()
            .map(|item| item.value.as_str())
            .collect::<Vec<_>>(),
        vec!["5", "3", "1"]
    );
    assert!(picker.items[0].label.contains("third request"));
    assert!(!drain_commands(&mut rx)
        .iter()
        .any(|command| matches!(command, Command::RevertTurn { .. })));

    // Typing searches the prompt text, not just the sequence number.
    app.picker.as_mut().unwrap().query = "second".into();
    let filtered = app.picker_filtered();
    assert_eq!(filtered.len(), 1);
    app.picker.as_mut().unwrap().selected = 0;
    app.picker_enter(PickerKind::Revert, &tx);

    assert!(drain_commands(&mut rx).iter().any(|command| matches!(
        command,
        Command::RevertTurn {
            session_id,
            at_seq: 3,
        } if session_id == "s1"
    )));
    assert!(app.picker.is_none());
    assert!(app.status.contains("e3"));
}

#[test]
fn revert_command_accepts_a_sequence_or_history_index() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = command_app_with_turns();

    // The second-newest user message is e3.
    assert!(app.handle_command_text("/revert 2", &tx, true));
    assert!(drain_commands(&mut rx).iter().any(|command| matches!(
        command,
        Command::RevertTurn {
            session_id,
            at_seq: 3,
        } if session_id == "s1"
    )));

    assert!(app.handle_command_text("/revert e1", &tx, true));
    assert!(drain_commands(&mut rx)
        .iter()
        .any(|command| matches!(command, Command::RevertTurn { at_seq: 1, .. })));

    assert!(app.handle_command_text("/revert 99", &tx, true));
    assert!(!drain_commands(&mut rx)
        .iter()
        .any(|command| matches!(command, Command::RevertTurn { .. })));
    assert!(app
        .error
        .as_deref()
        .is_some_and(|error| error.contains("99")));
}

#[test]
fn user_message_actions_fork_and_rewind_at_the_clicked_turn() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = command_app_with_turns();
    render_text(&mut app, 80, 30);
    app.views[0].ensure_text_lines();
    let request_line = app.views[0]
        .text_lines
        .iter()
        .position(|text| text.contains("third request"))
        .expect("rendered request");

    // Fork opens the new pane without touching the original conversation.
    click_transcript_line(&mut app, request_line, &tx);
    app.picker.as_mut().unwrap().selected = 0;
    app.picker_enter(PickerKind::MessageActions, &tx);
    let sent = drain_commands(&mut rx);
    assert!(
        sent.iter().any(|command| matches!(
            command,
            Command::Fork {
                session_id,
                at_seq: Some(5),
                name: None,
                branch: false,
            } if session_id == "s1"
        )),
        "unexpected commands: {}",
        sent.len()
    );

    // Rewind hides the message and everything after it, and restores files.
    click_transcript_line(&mut app, request_line, &tx);
    app.picker.as_mut().unwrap().selected = 2;
    app.picker_enter(PickerKind::MessageActions, &tx);
    assert!(drain_commands(&mut rx).iter().any(|command| matches!(
        command,
        Command::Rewind {
            session_id,
            at_seq: 5,
            scope: eix_core::RewindScope::Both,
        } if session_id == "s1"
    )));
}

#[test]
fn fork_with_a_name_still_forks_everything() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = command_app_with_turns();
    assert!(app.handle_command_text("/fork feature", &tx, true));
    assert!(app.picker.is_none());
    assert!(drain_commands(&mut rx).iter().any(|command| matches!(
        command,
        Command::Fork {
            at_seq: None,
            name: Some(name),
            ..
        } if name == "feature"
    )));
}

#[test]
fn fork_picker_needs_a_user_message() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(None);
    app.views.push(SessionView::new(
        Session::new("s1", "empty", "/tmp"),
        Vec::new(),
    ));
    app.focused = 0;

    assert!(app.handle_command_text("/fork", &tx, true));
    assert!(app.picker.is_none());
    assert!(app.status.contains("no user message"));
    assert!(!drain_commands(&mut rx)
        .iter()
        .any(|command| matches!(command, Command::Fork { .. })));
}

#[test]
fn transcript_links_are_clickable_only_for_openable_schemes() {
    let events = vec![SessionEvent::new(
        "s1",
        1,
        EventKind::AssistantMessage,
        serde_json::json!({
            "text": "See [docs](https://example.com/x) and [rel](notes.md).",
            "model": "test"
        }),
    )];
    let mut view = SessionView::new(Session::new("s1", "links", "/tmp"), events);
    view.ensure_history(60, 40, Theme::default());
    view.ensure_text_lines();

    let link = view.links.first().cloned().expect("web link");
    assert_eq!(link.url, "https://example.com/x");
    assert!(view.link_at(link.line, link.start).is_some());
    assert!(view
        .link_at(link.line, link.start.saturating_sub(1))
        .is_none());
    // Relative links stay visible but never reach the desktop opener.
    let relative = view
        .links
        .iter()
        .find(|link| link.url == "notes.md")
        .expect("relative link span");
    assert!(view.link_at(relative.line, relative.start).is_none());
}

#[test]
fn openable_urls_reject_non_navigation_schemes() {
    assert!(is_openable_url("https://example.com"));
    assert!(is_openable_url("HTTP://example.com"));
    assert!(is_openable_url("mailto:dev@example.com"));
    assert!(is_openable_url("file:///tmp/a.txt"));
    assert!(!is_openable_url("javascript:alert(1)"));
    assert!(!is_openable_url("notes.md"));
    assert!(!is_openable_url("#section"));
}

#[test]
fn a_bare_url_in_an_agent_reply_reaches_the_desktop_opener() {
    let events = vec![SessionEvent::new(
        "s1",
        1,
        EventKind::AssistantMessage,
        serde_json::json!({
            "text": "Docs live at https://example.com/guide for details.",
            "model": "test"
        }),
    )];
    let mut view = SessionView::new(Session::new("s1", "links", "/tmp"), events);
    view.ensure_history(80, 40, Theme::default());
    view.ensure_text_lines();

    let link = view
        .links
        .first()
        .cloned()
        .expect("bare URL becomes a link");
    assert_eq!(link.url, "https://example.com/guide");
    assert_eq!(view.link_at(link.line, link.start), Some(link.url.as_str()));
    assert_eq!(
        view.link_at(link.line, link.end - 1),
        Some(link.url.as_str())
    );
    // The trailing sentence period is prose, not part of the target.
    assert!(view.link_at(link.line, link.end).is_none());
    assert!(view
        .text_lines
        .get(link.line)
        .is_some_and(|text| text.contains("https://example.com/guide for details.")));
}
