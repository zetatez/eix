use super::*;

#[tokio::test]
async fn user_shell_commands_are_recorded_and_read_only_sessions_only_allow_safe_commands(
) -> anyhow::Result<()> {
    run_test(
        "user_shell_commands_are_recorded_and_read_only_sessions_only_allow_safe_commands",
        user_shell_commands_are_recorded_and_read_only_sessions_only_allow_safe_commands_body(),
    )
    .await
}

async fn user_shell_commands_are_recorded_and_read_only_sessions_only_allow_safe_commands_body(
) -> anyhow::Result<()> {
    let dir = temp_dir("shell-run");
    std::fs::create_dir_all(&dir)?;
    let mut config = Config::default();
    config.tools.snapshots = false;
    let socket = dir.join("eix.sock");
    let daemon = TempDaemon::spawn(
        eixd::run(config, socket.clone(), dir.join("data")),
        socket.clone(),
    );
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
    run_test(
        "undo_and_redo_toggle_the_newest_turn",
        undo_and_redo_toggle_the_newest_turn_body(),
    )
    .await
}

async fn undo_and_redo_toggle_the_newest_turn_body() -> anyhow::Result<()> {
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
    let daemon = TempDaemon::spawn(
        eixd::run(config, socket.clone(), dir.join("data")),
        socket.clone(),
    );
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
    run_test(
        "rewind_to_any_turn_respects_the_scope",
        rewind_to_any_turn_respects_the_scope_body(),
    )
    .await
}

async fn rewind_to_any_turn_respects_the_scope_body() -> anyhow::Result<()> {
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
    let daemon = TempDaemon::spawn(
        eixd::run(config, socket.clone(), dir.join("data")),
        socket.clone(),
    );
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
    run_test(
        "undo_and_redo_restore_workspace_files",
        undo_and_redo_restore_workspace_files_body(),
    )
    .await
}

async fn undo_and_redo_restore_workspace_files_body() -> anyhow::Result<()> {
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
    let daemon = TempDaemon::spawn(
        eixd::run(config, socket.clone(), root.join("data")),
        socket.clone(),
    );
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
async fn revert_refuses_while_a_turn_is_still_running() -> anyhow::Result<()> {
    run_test(
        "revert_refuses_while_a_turn_is_still_running",
        revert_refuses_while_a_turn_is_still_running_body(),
    )
    .await
}

async fn revert_refuses_while_a_turn_is_still_running_body() -> anyhow::Result<()> {
    let root = temp_dir("revert-busy");
    let dir = root.join("workspace");
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join("out.txt"), "alpha\nbeta\n")?;

    // The second turn streams slowly, so the revert lands mid-turn.
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mock = tokio::spawn(two_line_patch_provider(listener));

    let mut config = Config::default();
    config.default_provider_mut().base_url = format!("http://{addr}/v1");
    config.default_provider_mut().model = "mock-model".to_string();
    config.default_provider_mut().api_key = None;
    config.provider_runtime.timeout_secs = 30;

    let socket = root.join("eix.sock");
    let daemon = TempDaemon::spawn(
        eixd::run(config, socket.clone(), root.join("data")),
        socket.clone(),
    );
    let mut client = connect(&socket).await?;
    let created: SessionResult = client
        .request("session.create", json!({"name": "busy", "cwd": dir}))
        .await?;
    let session_id = created.session.id.clone();

    client
        .request::<SubmitResult>(
            "prompt.submit",
            json!({"session_id": session_id, "text": "first turn"}),
        )
        .await?;
    assert_eq!(wait_turn(&mut client).await?, "done");
    let attached: AttachResult = client
        .request("session.attach", json!({"session_id": session_id}))
        .await?;
    let first = attached
        .events
        .iter()
        .find(|event| event.kind == EventKind::UserMessage)
        .expect("user event")
        .seq;
    let after_first = std::fs::read_to_string(dir.join("out.txt"))?;

    // A turn is running: the revert has to refuse and say what to do instead.
    client
        .request::<SubmitResult>(
            "prompt.submit",
            json!({"session_id": session_id, "text": "second turn"}),
        )
        .await?;
    let error = client
        .request_error(
            "session.revert",
            json!({"session_id": session_id, "at_seq": first}),
        )
        .await?;
    assert_eq!(error, "busy");
    // Nothing was truncated or rolled back.
    assert_eq!(std::fs::read_to_string(dir.join("out.txt"))?, after_first);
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

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&root).await;
    Ok(())
}

/// Answers with one `git commit` shell call, then a final text.
async fn git_commit_provider(listener: TcpListener) {
    loop {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        tokio::spawn(async move {
            let Some(body) = read_http_body(&mut socket).await else {
                return;
            };
            let value: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
            let events = if used_tool(&value, "exec_command") {
                final_text("done")
            } else {
                tool_call_events(
                    "call_commit",
                    "exec_command",
                    "{\"cmd\":\"git commit -qam done\"}",
                )
            };
            write_sse(&mut socket, &events).await;
        });
    }
}

#[tokio::test]
async fn revert_never_rewrites_a_turn_that_contains_a_commit() -> anyhow::Result<()> {
    run_test(
        "revert_never_rewrites_a_turn_that_contains_a_commit",
        revert_never_rewrites_a_turn_that_contains_a_commit_body(),
    )
    .await
}

async fn revert_never_rewrites_a_turn_that_contains_a_commit_body() -> anyhow::Result<()> {
    let root = temp_dir("revert-commit");
    let dir = root.join("workspace");
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join("out.txt"), "alpha\n")?;
    assert!(git(&dir, &["init", "-q"]).status.success());
    assert!(git(&dir, &["add", "."]).status.success());
    assert!(git(&dir, &["commit", "-qm", "init"]).status.success());
    std::fs::write(dir.join("out.txt"), "beta\n")?;

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mock = tokio::spawn(git_commit_provider(listener));

    let mut config = Config::default();
    config.default_provider_mut().base_url = format!("http://{addr}/v1");
    config.default_provider_mut().model = "mock-model".to_string();
    config.default_provider_mut().api_key = None;
    config.provider_runtime.timeout_secs = 30;

    let socket = root.join("eix.sock");
    let daemon = TempDaemon::spawn(
        eixd::run(config, socket.clone(), root.join("data")),
        socket.clone(),
    );
    let mut client = connect(&socket).await?;
    let created: SessionResult = client
        .request(
            "session.create",
            json!({"name": "revert-commit", "cwd": dir}),
        )
        .await?;
    let session_id = created.session.id.clone();

    client
        .request::<SubmitResult>(
            "prompt.submit",
            json!({"session_id": session_id, "text": "commit the work"}),
        )
        .await?;
    assert_eq!(wait_turn(&mut client).await?, "done");
    let head = git(&dir, &["rev-parse", "HEAD"]).stdout;

    let attached: AttachResult = client
        .request("session.attach", json!({"session_id": session_id}))
        .await?;
    let at_seq = attached
        .events
        .iter()
        .find(|event| event.kind == EventKind::UserMessage)
        .expect("user event")
        .seq;

    // Without explicit consent the whole revert stops: nothing is removed.
    let error = client
        .request_error(
            "session.revert",
            json!({"session_id": session_id, "at_seq": at_seq}),
        )
        .await?;
    assert_eq!(error, "commit_in_window");
    assert_eq!(git(&dir, &["rev-parse", "HEAD"]).stdout, head);
    let attached: AttachResult = client
        .request("session.attach", json!({"session_id": session_id}))
        .await?;
    assert!(attached
        .events
        .iter()
        .any(|event| event.kind == EventKind::UserMessage));

    // With consent it removes the turn but leaves the commit and its files
    // exactly as they are.
    let reverted: Value = client
        .request(
            "session.revert",
            json!({
                "session_id": session_id,
                "at_seq": at_seq,
                "allow_commit_window": true,
            }),
        )
        .await?;
    assert_eq!(reverted["message"], "commit the work");
    assert_eq!(reverted["files_reverted"], 0, "{reverted}");
    assert!(!reverted["commits"]
        .as_array()
        .unwrap_or(&Vec::new())
        .is_empty());
    assert_eq!(git(&dir, &["rev-parse", "HEAD"]).stdout, head);
    assert_eq!(std::fs::read_to_string(dir.join("out.txt"))?, "beta\n");

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&root).await;
    Ok(())
}

#[tokio::test]
async fn revert_removes_the_turn_rolls_back_files_and_returns_the_message() -> anyhow::Result<()> {
    run_test(
        "revert_removes_the_turn_rolls_back_files_and_returns_the_message",
        revert_removes_the_turn_rolls_back_files_and_returns_the_message_body(),
    )
    .await
}

async fn revert_removes_the_turn_rolls_back_files_and_returns_the_message_body(
) -> anyhow::Result<()> {
    let root = temp_dir("revert-last");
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
    let daemon = TempDaemon::spawn(
        eixd::run(config, socket.clone(), root.join("data")),
        socket.clone(),
    );
    let mut client = connect(&socket).await?;
    let created: SessionResult = client
        .request("session.create", json!({"name": "revert-last", "cwd": dir}))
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
        // Each turn must have actually applied its patch: a `ToolResult` with
        // `ok` true and no approval card left pending. Without this the
        // workspace assertion below would be the first place a dropped call
        // shows up, and only as a file diff.
        let result = attached
            .events
            .iter()
            .find(|event| {
                event.kind == EventKind::ToolResult
                    && event.payload["tool"] == "apply_patch"
                    && event.payload["call_id"] == format!("call_{}", user_seqs.len())
            })
            .unwrap_or_else(|| panic!("no apply_patch result for {text}"));
        assert_eq!(result.payload["ok"], true, "{text}: {:?}", result.payload);
        assert!(
            !attached
                .events
                .iter()
                .any(|event| event.kind == EventKind::ApprovalRequired),
            "{text}: the patch must not wait for approval"
        );
    }
    assert_eq!(
        std::fs::read_to_string(dir.join("out.txt"))?,
        "ALPHA\nBETA\n"
    );

    // Revert to the second message: it and everything after it go away, its own
    // write is rolled back, and the text comes back for editing.
    let reverted: Value = client
        .request(
            "session.revert",
            json!({"session_id": session_id, "at_seq": user_seqs[1]}),
        )
        .await?;
    assert_eq!(reverted["at_seq"], user_seqs[1]);
    assert_eq!(reverted["message"], "second turn");
    assert_eq!(reverted["already_gone"], false);
    assert!(
        reverted["events_removed"].as_u64().unwrap_or(0) > 0,
        "{reverted}"
    );
    assert_eq!(reverted["files_reverted"], 1, "{reverted}");
    assert_eq!(reverted["files_skipped"], 0, "{reverted}");
    // Only the removed turn's write is undone; the first turn's stays.
    assert_eq!(
        std::fs::read_to_string(dir.join("out.txt"))?,
        "ALPHA\nbeta\n"
    );

    // The store agrees after a reload: the message and its turn are gone.
    let attached: AttachResult = client
        .request("session.attach", json!({"session_id": session_id}))
        .await?;
    assert!(
        !attached
            .events
            .iter()
            .any(|event| event.kind == EventKind::UserMessage
                && event.payload["text"] == "second turn"),
        "the reverted message must not survive a reload"
    );
    assert!(attached.events.iter().any(|event| {
        event.kind == EventKind::UserMessage && event.payload["text"] == "first turn"
    }));

    // A second revert of the same message is a no-op, not an error.
    let again: Value = client
        .request(
            "session.revert",
            json!({"session_id": session_id, "at_seq": user_seqs[1]}),
        )
        .await?;
    assert_eq!(again["already_gone"], true, "{again}");
    assert_eq!(again["events_removed"], 0);
    assert_eq!(
        std::fs::read_to_string(dir.join("out.txt"))?,
        "ALPHA\nbeta\n"
    );

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&root).await;
    Ok(())
}

#[tokio::test]
async fn revert_removes_one_turn_and_keeps_later_turns() -> anyhow::Result<()> {
    run_test(
        "revert_removes_one_turn_and_keeps_later_turns",
        revert_removes_one_turn_and_keeps_later_turns_body(),
    )
    .await
}

async fn revert_removes_one_turn_and_keeps_later_turns_body() -> anyhow::Result<()> {
    let root = temp_dir("revert-middle");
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
    let daemon = TempDaemon::spawn(
        eixd::run(config, socket.clone(), root.join("data")),
        socket.clone(),
    );
    let mut client = connect(&socket).await?;
    let created: SessionResult = client
        .request(
            "session.create",
            json!({"name": "revert-middle", "cwd": dir}),
        )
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
        let result = attached
            .events
            .iter()
            .find(|event| {
                event.kind == EventKind::ToolResult
                    && event.payload["tool"] == "apply_patch"
                    && event.payload["call_id"] == format!("call_{}", user_seqs.len())
            })
            .unwrap_or_else(|| panic!("no apply_patch result for {text}"));
        assert_eq!(result.payload["ok"], true, "{text}: {:?}", result.payload);
        assert!(
            !attached
                .events
                .iter()
                .any(|event| event.kind == EventKind::ApprovalRequired),
            "{text}: the patch must not wait for approval"
        );
    }
    assert_eq!(
        std::fs::read_to_string(dir.join("out.txt"))?,
        "ALPHA\nBETA\n"
    );

    // Remove only the first turn: its files go back, the second turn's line
    // stays as it is.
    let reverted: Value = client
        .request(
            "session.revert",
            json!({"session_id": session_id, "at_seq": user_seqs[0]}),
        )
        .await?;
    assert_eq!(reverted["at_seq"], user_seqs[0]);
    assert_eq!(reverted["message"], "first turn");
    assert_eq!(reverted["already_gone"], false);
    assert!(
        reverted["events_removed"].as_u64().unwrap_or(0) > 0,
        "{reverted}"
    );
    assert_eq!(reverted["files_reverted"], 1, "{reverted}");
    assert_eq!(reverted["files_skipped"], 0, "{reverted}");
    assert_eq!(
        std::fs::read_to_string(dir.join("out.txt"))?,
        "alpha\nBETA\n"
    );

    // Only that turn disappeared: the second turn and its files stay visible.
    let attached: AttachResult = client
        .request("session.attach", json!({"session_id": session_id}))
        .await?;
    assert!(
        !attached
            .events
            .iter()
            .any(|event| event.kind == EventKind::UserMessage
                && event.payload["text"] == "first turn"),
        "the reverted turn must not survive a reload"
    );
    assert!(attached.events.iter().any(
        |event| event.kind == EventKind::UserMessage && event.payload["text"] == "second turn"
    ));

    // One redo restores both the hidden turn and the files it rolled back.
    let _: Value = client
        .request("session.redo", json!({"session_id": session_id}))
        .await?;
    assert_eq!(
        std::fs::read_to_string(dir.join("out.txt"))?,
        "ALPHA\nBETA\n"
    );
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

    // Reverting an assistant event is not a turn checkpoint.
    assert!(client
        .request::<Value>(
            "session.revert",
            json!({"session_id": session_id, "at_seq": user_seqs[1] + 1}),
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
    run_test(
        "workspace_diff_and_doctor_report_the_daemon_view",
        workspace_diff_and_doctor_report_the_daemon_view_body(),
    )
    .await
}

async fn workspace_diff_and_doctor_report_the_daemon_view_body() -> anyhow::Result<()> {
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
    let daemon = TempDaemon::spawn(
        eixd::run(Config::default(), socket.clone(), root.join("data")),
        socket.clone(),
    );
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
    run_test(
        "always_allow_skips_later_patches_for_the_same_path",
        always_allow_skips_later_patches_for_the_same_path_body(),
    )
    .await
}

async fn always_allow_skips_later_patches_for_the_same_path_body() -> anyhow::Result<()> {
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
    let daemon = TempDaemon::spawn(
        eixd::run(config, socket.clone(), dir.join("data")),
        socket.clone(),
    );
    let mut client = connect(&socket).await?;
    let created: SessionResult = client
        .request(
            "session.create",
            json!({"name": "always", "cwd": dir, "mode": "build"}),
        )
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
