use super::*;

#[tokio::test]
async fn user_shell_commands_are_recorded_and_read_only_sessions_only_allow_safe_commands(
) -> anyhow::Result<()> {
    let dir = temp_dir("shell-run");
    std::fs::create_dir_all(&dir)?;
    let mut config = Config::default();
    config.tools.snapshots = false;
    let socket = dir.join("eix.sock");
    let daemon = tokio::spawn(eixd::run(config, socket.clone(), dir.join("data")));
    let mut client = connect(&socket).await?;

    let created: SessionResult = client
        .request("session.create", json!({"name": "shell", "cwd": dir}))
        .await?;
    let result: eix_core::ShellRunResult = client
        .request(
            "shell.run",
            json!({"session_id": created.session.id, "command": "printf shell-ok"}),
        )
        .await?;
    assert!(result.ok, "{}", result.output);
    assert!(result.output.contains("shell-ok"));

    let attached: AttachResult = client
        .request("session.attach", json!({"session_id": created.session.id}))
        .await?;
    assert!(attached
        .events
        .iter()
        .any(|event| event.kind == EventKind::ToolCall
            && event.payload["tool"] == "exec_command"
            && event.payload["arguments"]["command"] == "printf shell-ok"));
    assert!(attached
        .events
        .iter()
        .any(|event| event.kind == EventKind::ToolResult
            && event.payload["tool"] == "exec_command"
            && event.payload["ok"] == true));

    let readonly: SessionResult = client
        .request(
            "session.create",
            json!({"name": "readonly", "cwd": dir, "mode": "plan"}),
        )
        .await?;
    let allowed: eix_core::ShellRunResult = client
        .request(
            "shell.run",
            json!({"session_id": readonly.session.id, "command": "printf safe"}),
        )
        .await?;
    assert!(allowed.ok, "{}", allowed.output);
    assert!(allowed.output.contains("safe"));

    assert!(client
        .request::<eix_core::ShellRunResult>(
            "shell.run",
            json!({
                "session_id": readonly.session.id,
                "command": "printf nope > blocked.txt",
            }),
        )
        .await
        .is_err());
    assert!(!dir.join("blocked.txt").exists());

    daemon.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn undo_and_redo_toggle_the_newest_turn() -> anyhow::Result<()> {
    let dir = temp_dir("undo");
    std::fs::create_dir_all(&dir)?;

    let bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mock = tokio::spawn(mock_provider(listener, Arc::clone(&bodies)));

    let mut config = Config::default();
    config.default_provider_mut().base_url = format!("http://{addr}/v1");
    config.default_provider_mut().model = "mock-model".to_string();
    config.default_provider_mut().api_key = None;
    config.provider_runtime.timeout_secs = 30;

    let socket = dir.join("eix.sock");
    let daemon = tokio::spawn(eixd::run(config, socket.clone(), dir.join("data")));
    let mut client = connect(&socket).await?;
    let created: SessionResult = client
        .request("session.create", json!({"name": "undo", "cwd": dir}))
        .await?;
    let session_id = created.session.id.clone();
    let submitted: SubmitResult = client
        .request(
            "prompt.submit",
            json!({"session_id": session_id, "text": "remember this"}),
        )
        .await?;
    loop {
        let notification = client.next_notification().await?;
        if notification.method == "turn.completed"
            && notification.params["session_id"] == session_id.as_str()
            && notification.params["turn_id"] == submitted.turn_id.as_str()
        {
            break;
        }
    }

    let attached: AttachResult = client
        .request("session.attach", json!({"session_id": session_id}))
        .await?;
    let before = attached.events.len();
    assert!(before >= 2);

    let undone: Value = client
        .request("session.undo", json!({"session_id": session_id}))
        .await?;
    assert!(undone["changed"].as_u64().unwrap_or(0) >= 2);
    let attached: AttachResult = client
        .request("session.attach", json!({"session_id": session_id}))
        .await?;
    assert!(!attached
        .events
        .iter()
        .any(|event| event.kind == EventKind::UserMessage));
    assert!(!attached
        .events
        .iter()
        .any(|event| event.kind == EventKind::AssistantMessage));

    let redone: Value = client
        .request("session.redo", json!({"session_id": session_id}))
        .await?;
    assert!(redone["changed"].as_u64().unwrap_or(0) >= 2);
    let attached: AttachResult = client
        .request("session.attach", json!({"session_id": session_id}))
        .await?;
    assert_eq!(attached.events.len(), before);
    assert!(attached
        .events
        .iter()
        .any(|event| event.kind == EventKind::UserMessage
            && event.payload["text"] == "remember this"));

    client
        .request::<Value>("session.undo", json!({"session_id": session_id}))
        .await?;
    assert!(client
        .request::<Value>("session.undo", json!({"session_id": session_id}))
        .await
        .is_err());

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn rewind_to_any_turn_respects_the_scope() -> anyhow::Result<()> {
    let dir = temp_dir("rewind-scope");
    std::fs::create_dir_all(&dir)?;

    let bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mock = tokio::spawn(mock_provider(listener, Arc::clone(&bodies)));

    let mut config = Config::default();
    config.default_provider_mut().base_url = format!("http://{addr}/v1");
    config.default_provider_mut().model = "mock-model".to_string();
    config.default_provider_mut().api_key = None;
    config.provider_runtime.timeout_secs = 30;

    let socket = dir.join("eix.sock");
    let daemon = tokio::spawn(eixd::run(config, socket.clone(), dir.join("data")));
    let mut client = connect(&socket).await?;
    let created: SessionResult = client
        .request("session.create", json!({"name": "rewind", "cwd": dir}))
        .await?;
    let session_id = created.session.id.clone();

    let mut user_seqs = Vec::new();
    for text in ["first turn", "second turn"] {
        let submitted: SubmitResult = client
            .request(
                "prompt.submit",
                json!({"session_id": session_id, "text": text}),
            )
            .await?;
        loop {
            let notification = client.next_notification().await?;
            if notification.method == "turn.completed"
                && notification.params["session_id"] == session_id.as_str()
                && notification.params["turn_id"] == submitted.turn_id.as_str()
            {
                break;
            }
        }
        let attached: AttachResult = client
            .request("session.attach", json!({"session_id": session_id}))
            .await?;
        let user = attached
            .events
            .iter()
            .filter(|event| event.kind == EventKind::UserMessage)
            .find(|event| event.payload["text"] == text)
            .expect("user event");
        user_seqs.push(user.seq);
    }

    // Conversation-only hides the second turn but leaves every event on disk.
    let rewound: Value = client
        .request(
            "session.rewind_to",
            json!({
                "session_id": session_id,
                "at_seq": user_seqs[1],
                "scope": "conversation",
            }),
        )
        .await?;
    assert_eq!(rewound["at_seq"], user_seqs[1]);
    assert!(rewound["changed"].as_u64().unwrap_or(0) >= 2);
    let attached: AttachResult = client
        .request("session.attach", json!({"session_id": session_id}))
        .await?;
    assert!(
        attached
            .events
            .iter()
            .any(|event| event.kind == EventKind::UserMessage
                && event.payload["text"] == "first turn")
    );
    assert!(!attached.events.iter().any(
        |event| event.kind == EventKind::UserMessage && event.payload["text"] == "second turn"
    ));

    // Redo restores that range.
    let redone: Value = client
        .request("session.redo", json!({"session_id": session_id}))
        .await?;
    assert!(redone["changed"].as_u64().unwrap_or(0) >= 2);
    let attached: AttachResult = client
        .request("session.attach", json!({"session_id": session_id}))
        .await?;
    assert!(attached.events.iter().any(
        |event| event.kind == EventKind::UserMessage && event.payload["text"] == "second turn"
    ));

    // Files-only keeps the conversation visible and changes no events.
    let rewound: Value = client
        .request(
            "session.rewind_to",
            json!({
                "session_id": session_id,
                "at_seq": user_seqs[0],
                "scope": "files",
            }),
        )
        .await?;
    assert_eq!(rewound["changed"], 0);
    let attached: AttachResult = client
        .request("session.attach", json!({"session_id": session_id}))
        .await?;
    assert!(attached.events.iter().any(
        |event| event.kind == EventKind::UserMessage && event.payload["text"] == "second turn"
    ));

    // Both hides the first turn and everything after it.
    let rewound: Value = client
        .request(
            "session.rewind_to",
            json!({
                "session_id": session_id,
                "at_seq": user_seqs[0],
                "scope": "both",
            }),
        )
        .await?;
    assert!(rewound["changed"].as_u64().unwrap_or(0) >= 2);
    let attached: AttachResult = client
        .request("session.attach", json!({"session_id": session_id}))
        .await?;
    assert!(!attached
        .events
        .iter()
        .any(|event| event.kind == EventKind::UserMessage));

    // An assistant event is not a checkpoint.
    assert!(client
        .request::<Value>(
            "session.rewind_to",
            json!({
                "session_id": session_id,
                "at_seq": user_seqs[0] + 1,
                "scope": "conversation",
            }),
        )
        .await
        .is_err());

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn undo_and_redo_restore_workspace_files() -> anyhow::Result<()> {
    let root = temp_dir("undo-files");
    let dir = root.join("workspace");
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join("out.txt"), "before")?;

    let bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mock = tokio::spawn(tool_provider(listener, Arc::clone(&bodies)));

    let mut config = Config::default();
    config.default_provider_mut().base_url = format!("http://{addr}/v1");
    config.default_provider_mut().model = "mock-model".to_string();
    config.default_provider_mut().api_key = None;
    config.provider_runtime.timeout_secs = 30;

    let socket = root.join("eix.sock");
    let daemon = tokio::spawn(eixd::run(config, socket.clone(), root.join("data")));
    let mut client = connect(&socket).await?;
    let created: SessionResult = client
        .request("session.create", json!({"name": "undo-files", "cwd": dir}))
        .await?;
    let session_id = created.session.id.clone();

    client
        .request::<SubmitResult>(
            "prompt.submit",
            json!({"session_id": session_id, "text": "write out.txt"}),
        )
        .await?;
    assert_eq!(wait_turn(&mut client).await?, "done");
    assert_eq!(std::fs::read_to_string(dir.join("out.txt"))?, "hello");

    let undone: UndoResult = client
        .request("session.undo", json!({"session_id": session_id}))
        .await?;
    assert!(undone.changed >= 2, "{undone:?}");
    assert!(undone.files_restored >= 1, "{undone:?}");
    assert!(undone.warnings.is_empty(), "{undone:?}");
    assert_eq!(std::fs::read_to_string(dir.join("out.txt"))?, "before");

    let redone: UndoResult = client
        .request("session.redo", json!({"session_id": session_id}))
        .await?;
    assert!(redone.changed >= 2, "{redone:?}");
    assert!(redone.files_restored >= 1, "{redone:?}");
    assert_eq!(std::fs::read_to_string(dir.join("out.txt"))?, "hello");

    // Undoing again rolls the files back once more; the redo snapshot is
    // consumed, so a second redo has nothing left to replay.
    let undone: UndoResult = client
        .request("session.undo", json!({"session_id": session_id}))
        .await?;
    assert!(undone.files_restored >= 1, "{undone:?}");
    assert_eq!(std::fs::read_to_string(dir.join("out.txt"))?, "before");

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&root).await;
    Ok(())
}

#[tokio::test]
async fn revert_turn_keeps_later_turns_changes() -> anyhow::Result<()> {
    let root = temp_dir("revert-turn");
    let dir = root.join("workspace");
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join("out.txt"), "alpha\nbeta\n")?;

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mock = tokio::spawn(two_line_patch_provider(listener));

    let mut config = Config::default();
    config.default_provider_mut().base_url = format!("http://{addr}/v1");
    config.default_provider_mut().model = "mock-model".to_string();
    config.default_provider_mut().api_key = None;
    config.provider_runtime.timeout_secs = 30;

    let socket = root.join("eix.sock");
    let daemon = tokio::spawn(eixd::run(config, socket.clone(), root.join("data")));
    let mut client = connect(&socket).await?;
    let created: SessionResult = client
        .request("session.create", json!({"name": "revert-turn", "cwd": dir}))
        .await?;
    let session_id = created.session.id.clone();

    let mut user_seqs = Vec::new();
    for text in ["first turn", "second turn"] {
        client
            .request::<SubmitResult>(
                "prompt.submit",
                json!({"session_id": session_id, "text": text}),
            )
            .await?;
        assert_eq!(wait_turn(&mut client).await?, "done");
        let attached: AttachResult = client
            .request("session.attach", json!({"session_id": session_id}))
            .await?;
        let user = attached
            .events
            .iter()
            .filter(|event| event.kind == EventKind::UserMessage)
            .find(|event| event.payload["text"] == text)
            .expect("user event");
        user_seqs.push(user.seq);
    }
    assert_eq!(
        std::fs::read_to_string(dir.join("out.txt"))?,
        "ALPHA\nBETA\n"
    );

    // Undo only the first turn: the second turn's line stays as it is.
    let reverted: Value = client
        .request(
            "session.revert_turn",
            json!({"session_id": session_id, "at_seq": user_seqs[0]}),
        )
        .await?;
    assert_eq!(reverted["at_seq"], user_seqs[0]);
    assert_eq!(reverted["files_reverted"], 1, "{reverted}");
    assert_eq!(reverted["files_skipped"], 0, "{reverted}");
    assert_eq!(
        std::fs::read_to_string(dir.join("out.txt"))?,
        "alpha\nBETA\n"
    );

    // The conversation is untouched: both user messages are still visible.
    let attached: AttachResult = client
        .request("session.attach", json!({"session_id": session_id}))
        .await?;
    assert!(attached.events.iter().any(
        |event| event.kind == EventKind::UserMessage && event.payload["text"] == "second turn"
    ));
    // Like `git revert`, the only new record is an append-only marker.
    let marker = attached
        .events
        .iter()
        .find(|event| event.kind == EventKind::Revert)
        .expect("revert marker");
    assert_eq!(marker.payload["at_seq"], user_seqs[0]);
    assert_eq!(marker.payload["files_reverted"], 1);
    assert_eq!(marker.payload["files_skipped"], 0);
    let text = marker.payload["text"].as_str().unwrap_or_default();
    assert!(text.contains("first turn"), "{text}");
    assert!(text.contains("1 file(s) restored"), "{text}");
    assert_eq!(
        marker.seq,
        attached
            .events
            .iter()
            .map(|event| event.seq)
            .max()
            .unwrap_or(0),
        "the marker must be appended at the end"
    );

    // Reverting an assistant event is not a turn checkpoint.
    assert!(client
        .request::<Value>(
            "session.revert_turn",
            json!({"session_id": session_id, "at_seq": user_seqs[0] + 1}),
        )
        .await
        .is_err());

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&root).await;
    Ok(())
}

#[tokio::test]
async fn workspace_diff_and_doctor_report_the_daemon_view() -> anyhow::Result<()> {
    let root = temp_dir("diff-doctor");
    let dir = root.join("workspace");
    std::fs::create_dir_all(&dir)?;
    assert!(git(&dir, &["init", "-q"]).status.success());
    std::fs::write(dir.join("tracked.txt"), "old\n")?;
    assert!(git(&dir, &["add", "."]).status.success());
    assert!(git(&dir, &["commit", "-qm", "init"]).status.success());
    std::fs::write(dir.join("tracked.txt"), "new\n")?;
    std::fs::write(dir.join("untracked.txt"), "fresh\n")?;

    let socket = root.join("eix.sock");
    let daemon = tokio::spawn(eixd::run(
        Config::default(),
        socket.clone(),
        root.join("data"),
    ));
    let mut client = connect(&socket).await?;
    let created: SessionResult = client
        .request("session.create", json!({"name": "diff", "cwd": dir}))
        .await?;
    let session_id = created.session.id.clone();

    let diff: WorkspaceDiffResult = client
        .request("session.diff", json!({"session_id": session_id}))
        .await?;
    assert_eq!(diff.files, 1, "{}", diff.diff);
    assert!(diff.diff.contains("tracked.txt"), "{}", diff.diff);
    assert!(diff.diff.contains("-old"), "{}", diff.diff);
    assert!(diff.diff.contains("+new"), "{}", diff.diff);
    assert!(!diff.truncated);
    assert!(
        diff.notes.iter().any(|note| note.contains("untracked.txt")),
        "{:?}",
        diff.notes
    );

    // The staged view compares the index to HEAD, so the unstaged edit and the
    // untracked file are both absent.
    let staged: WorkspaceDiffResult = client
        .request(
            "session.diff",
            json!({"session_id": session_id, "staged": true}),
        )
        .await?;
    assert_eq!(staged.files, 0);
    assert!(staged.diff.trim().is_empty(), "{}", staged.diff);
    assert!(staged.notes.is_empty(), "{:?}", staged.notes);

    let doctor: DoctorReport = client.request("doctor.report", Value::Null).await?;
    assert!(
        doctor
            .lines
            .iter()
            .any(|line| line.starts_with("socket") && line.contains("eix.sock")),
        "{:?}",
        doctor.lines
    );
    assert!(
        doctor.lines.iter().any(|line| line.starts_with("data")),
        "{:?}",
        doctor.lines
    );
    assert!(
        doctor
            .lines
            .iter()
            .any(|line| line.starts_with("daemon") && line.contains("protocol")),
        "{:?}",
        doctor.lines
    );

    daemon.abort();
    let _ = tokio::fs::remove_dir_all(&root).await;
    Ok(())
}

#[tokio::test]
async fn always_allow_skips_later_patches_for_the_same_path() -> anyhow::Result<()> {
    let dir = temp_dir("always");
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join("out.txt"), "before")?;

    let bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mock = tokio::spawn(repeat_tool_provider(listener, Arc::clone(&bodies)));

    let mut config = Config::default();
    config.tools.auto_apply_workspace_edits = false;
    config.default_provider_mut().base_url = format!("http://{addr}/v1");
    config.default_provider_mut().model = "mock-model".to_string();
    config.default_provider_mut().api_key = None;
    config.provider_runtime.timeout_secs = 30;

    let socket = dir.join("eix.sock");
    let daemon = tokio::spawn(eixd::run(config, socket.clone(), dir.join("data")));
    let mut client = connect(&socket).await?;
    let created: SessionResult = client
        .request("session.create", json!({"name": "always", "cwd": dir}))
        .await?;
    let session_id = created.session.id.clone();

    let first: SubmitResult = client
        .request(
            "prompt.submit",
            json!({"session_id": session_id, "text": "write it"}),
        )
        .await?;
    let proposed = loop {
        let notification = client.next_notification().await?;
        if notification.method == "tool.approval_required" {
            break notification.params.clone();
        }
    };
    let approval_id = proposed["approval_id"].as_str().unwrap().to_string();
    let answered: eix_core::ApprovalResult = client
        .request(
            "approval.respond",
            json!({
                "session_id": session_id,
                "approval_id": approval_id,
                "decision": "always",
            }),
        )
        .await?;
    assert!(answered.accepted);
    loop {
        let notification = client.next_notification().await?;
        if notification.method == "turn.completed"
            && notification.params["turn_id"] == first.turn_id.as_str()
        {
            assert!(notification.params["error"].is_null());
            break;
        }
    }
    assert_eq!(std::fs::read_to_string(dir.join("out.txt"))?, "hello");

    let submitted: SubmitResult = client
        .request(
            "prompt.submit",
            json!({"session_id": session_id, "text": "write it again"}),
        )
        .await?;
    loop {
        let notification = client.next_notification().await?;
        if notification.method == "turn.completed"
            && notification.params["turn_id"] == submitted.turn_id.as_str()
        {
            assert!(notification.params["error"].is_null());
            break;
        }
    }

    let attached: AttachResult = client
        .request("session.attach", json!({"session_id": session_id}))
        .await?;
    let applied: Vec<_> = attached
        .events
        .iter()
        .filter(|event| event.kind == EventKind::PatchApplied)
        .collect();
    assert_eq!(applied.len(), 2, "both writes were applied");
    assert!(
        applied[1].payload["message"]
            .as_str()
            .is_some_and(|message| message.contains("rule")),
        "write was not marked as rule-approved: {}",
        applied[1].payload
    );
    let audits: Vec<_> = attached
        .events
        .iter()
        .filter(|event| event.kind == EventKind::PermissionEvaluated)
        .collect();
    assert!(
        audits.iter().any(|event| event.payload["action"] == "ask"),
        "missing ask audit: {audits:?}"
    );
    let allowed = audits
        .iter()
        .find(|event| event.payload["action"] == "allow")
        .expect("session rule should produce an allow audit");
    assert_eq!(allowed.payload["rule_source"], "session");
    assert!(
        allowed.payload["rule"]
            .as_str()
            .is_some_and(|rule| rule.starts_with("always-apply_patch-")),
        "unexpected rule audit: {}",
        allowed.payload
    );

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}
