//! Dictation: capture, previews and the waveform popup.

#![allow(clippy::needless_raw_string_hashes)]

use super::super::*;
use super::*;

#[test]
fn holding_the_dictation_key_opens_and_closes_the_microphone() {
    let mut app = App::new(None);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let key = KeyEvent::new(KeyCode::Char('m'), KeyModifiers::NONE);

    // Hold-to-dictate is no longer a default; opt into it like a user would.
    app.keybinds = Keybinds::from_config(&std::collections::BTreeMap::from([(
        "voice".to_string(),
        "leader m".to_string(),
    )]));

    // The chord sits behind the leader, so the space opens it first.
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
fn dictation_draws_a_waveform_popup_and_clears_it_when_capture_ends() {
    let mut app = App::new(None);
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    app.keybinds = Keybinds::from_config(&std::collections::BTreeMap::from([(
        "voice".to_string(),
        "leader m".to_string(),
    )]));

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
            Event::Voice(super::super::super::voice::VoiceEvent::Level(0.0)),
            &tx,
        );
    }
    let silent = render_text(&mut app, 80, 24);
    let silent_bars = silent.chars().filter(|ch| *ch == '█').count();
    for _ in 0..8 {
        app.handle_event(
            Event::Voice(super::super::super::voice::VoiceEvent::Level(0.9)),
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
        Event::Voice(super::super::super::voice::VoiceEvent::Level(4.0)),
        &tx,
    );
    assert_eq!(app.voice_wave.back().copied(), Some(1.0));

    // The history is bounded so a long dictation cannot grow the buffer without
    // limit, and closing the microphone removes the popup entirely.
    for _ in 0..(VOICE_WAVE_SAMPLES * 2) {
        app.handle_event(
            Event::Voice(super::super::super::voice::VoiceEvent::Level(0.3)),
            &tx,
        );
    }
    assert_eq!(app.voice_wave.len(), VOICE_WAVE_SAMPLES);

    app.handle_event(
        Event::Voice(super::super::super::voice::VoiceEvent::Done),
        &tx,
    );
    assert!(app.voice_wave.is_empty());
    let stopped = render_text(&mut app, 80, 24);
    assert!(!stopped.contains("dictating"), "{stopped}");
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
    app.handle_event(
        Event::Voice(super::super::super::voice::VoiceEvent::Done),
        &tx,
    );
    match rx.try_recv() {
        Ok(Command::VoiceRefine { text }) => {
            assert_eq!(text, "run the tests and commit");
        }
        _ => panic!("expected exactly one rewrite for the whole dictation"),
    }
    assert!(rx.try_recv().is_err(), "exactly one rewrite pass");
}
