use super::*;

#[tokio::test]
async fn btw_answers_without_touching_the_log() -> anyhow::Result<()> {
    run_test(
        "btw_answers_without_touching_the_log",
        btw_answers_without_touching_the_log_body(),
    )
    .await
}

async fn btw_answers_without_touching_the_log_body() -> anyhow::Result<()> {
    let dir = temp_dir("btw");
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
        .request("session.create", json!({"name": "btw", "cwd": dir}))
        .await?;
    let session_id = created.session.id.clone();

    client
        .request::<SubmitResult>(
            "prompt.submit",
            json!({"session_id": session_id, "text": "main question"}),
        )
        .await?;
    wait_turn(&mut client).await?;

    let before: AttachResult = client
        .request("session.attach", json!({"session_id": session_id}))
        .await?;
    let events_before = before.events.len();

    let result: eix_core::BtwResult = client
        .request(
            "session.btw",
            json!({"session_id": session_id, "question": "quick side question"}),
        )
        .await?;
    assert!(!result.btw_id.is_empty());

    let completed = loop {
        let notification = client.next_notification().await?;
        if notification.method == "btw.completed" {
            break notification.params.clone();
        }
    };
    assert_eq!(completed["error"], Value::Null);
    assert_eq!(completed["text"], "Hello from mock");

    let after: AttachResult = client
        .request("session.attach", json!({"session_id": session_id}))
        .await?;
    assert_eq!(after.events.len(), events_before, "btw adds no events");

    let bodies = bodies.lock().await;
    let btw: Value = serde_json::from_str(&bodies[1])?;
    let text = btw["messages"].to_string();
    assert!(text.contains("quick side question"));
    assert!(
        !text.contains("main question"),
        "the side question is answered out of context: {text}"
    );

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn cancel_keeps_the_partial_answer_and_returns_to_idle() -> anyhow::Result<()> {
    run_test(
        "cancel_keeps_the_partial_answer_and_returns_to_idle",
        cancel_keeps_the_partial_answer_and_returns_to_idle_body(),
    )
    .await
}

async fn cancel_keeps_the_partial_answer_and_returns_to_idle_body() -> anyhow::Result<()> {
    let dir = temp_dir("cancel");
    std::fs::create_dir_all(&dir)?;

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mock = tokio::spawn(slow_provider(listener));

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
        .request("session.create", json!({"name": "cancel", "cwd": dir}))
        .await?;
    let session_id = created.session.id.clone();

    let submitted: SubmitResult = client
        .request(
            "prompt.submit",
            json!({"session_id": session_id, "text": "go"}),
        )
        .await?;

    // Wait until the first token is on the wire, then cancel.
    loop {
        let notification = client.next_notification().await?;
        if notification.method == "message.delta"
            && notification.params["session_id"] == session_id.as_str()
        {
            break;
        }
    }
    let cancelled: eix_core::CancelResult = client
        .request("prompt.cancel", json!({"session_id": session_id}))
        .await?;
    assert!(cancelled.cancelled);

    let completed = loop {
        let notification = client.next_notification().await?;
        if notification.method == "turn.completed"
            && notification.params["turn_id"] == submitted.turn_id.as_str()
        {
            break notification.params.clone();
        }
    };
    assert_eq!(completed["cancelled"], true);

    let attached: AttachResult = client
        .request("session.attach", json!({"session_id": session_id}))
        .await?;
    assert_eq!(attached.session.status, eix_core::SessionStatus::Idle);
    let assistant = attached
        .events
        .iter()
        .find(|e| e.kind == EventKind::AssistantMessage)
        .expect("partial assistant event");
    assert_eq!(assistant.payload["text"], "part");
    assert_eq!(assistant.payload["cancelled"], true);

    // Nothing is running now, so a second cancel is a no-op.
    let again: eix_core::CancelResult = client
        .request("prompt.cancel", json!({"session_id": session_id}))
        .await?;
    assert!(!again.cancelled);

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[allow(clippy::field_reassign_with_default)]
#[tokio::test]
async fn auto_applied_write_records_its_diff() -> anyhow::Result<()> {
    run_test(
        "auto_applied_write_records_its_diff",
        auto_applied_write_records_its_diff_body(),
    )
    .await
}

async fn auto_applied_write_records_its_diff_body() -> anyhow::Result<()> {
    let dir = temp_dir("auto-diff");
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join("out.txt"), "before")?;

    let bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mock = tokio::spawn(tool_provider(listener, Arc::clone(&bodies)));

    // Defaults apply in-workspace edits immediately, so this write never
    // produces a `patch_proposed` event. The formatter changes the bytes after
    // the write; the recorded diff must show the formatted result.
    let mut config = Config {
        formatter: FormatterConfig {
            command: Some("perl -pi -e 's/hello/HELLO/'".into()),
            extensions: vec!["txt".into()],
            timeout_secs: 30,
        }
        .into(),
        ..Config::default()
    };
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
        .request("session.create", json!({"name": "auto-diff", "cwd": dir}))
        .await?;
    let session_id = created.session.id.clone();

    let submitted: SubmitResult = client
        .request(
            "prompt.submit",
            json!({"session_id": session_id, "text": "write out.txt"}),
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
    assert_eq!(std::fs::read_to_string(dir.join("out.txt"))?, "HELLO");

    let attached: AttachResult = client
        .request("session.attach", json!({"session_id": session_id}))
        .await?;
    assert!(
        !attached
            .events
            .iter()
            .any(|event| event.kind == EventKind::PatchProposed),
        "default writes apply without staging"
    );
    let applied = attached
        .events
        .iter()
        .find(|event| event.kind == EventKind::PatchApplied)
        .expect("auto patch event");
    assert_eq!(applied.payload["path"], "out.txt");
    let diff = applied.payload["diff"].as_str().expect("auto patch diff");
    assert!(diff.contains("+++ b/out.txt"), "diff was: {diff}");
    assert!(diff.contains("+HELLO"), "diff was: {diff}");
    assert!(!diff.contains("+hello"), "diff was: {diff}");

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn full_mode_patches_a_file_outside_the_workspace() -> anyhow::Result<()> {
    run_test(
        "full_mode_patches_a_file_outside_the_workspace",
        full_mode_patches_a_file_outside_the_workspace_body(),
    )
    .await
}

async fn full_mode_patches_a_file_outside_the_workspace_body() -> anyhow::Result<()> {
    let dir = temp_dir("full-external-workspace");
    std::fs::create_dir_all(&dir)?;
    let outside = temp_dir("full-external-target");
    std::fs::create_dir_all(&outside)?;
    let target = outside.join("far.txt");
    std::fs::write(&target, "before")?;

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mock = tokio::spawn(external_patch_provider(
        listener,
        target.to_string_lossy().to_string(),
    ));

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
        .request(
            "session.create",
            json!({"name": "full-external", "cwd": dir, "mode": "full"}),
        )
        .await?;
    let session_id = created.session.id.clone();
    let submitted: SubmitResult = client
        .request(
            "prompt.submit",
            json!({"session_id": session_id, "text": "edit the file outside the workspace"}),
        )
        .await?;

    loop {
        let notification = client.next_notification().await?;
        if notification.method == "turn.completed"
            && notification.params["turn_id"] == submitted.turn_id.as_str()
        {
            // Full is the user's opt-in to any directory: neither the write
            // lock nor the patch parser may refuse the target, and the turn
            // must not surface a workspace-escape error.
            assert!(
                notification.params["error"].is_null(),
                "{}",
                notification.params["error"]
            );
            break;
        }
    }
    assert_eq!(std::fs::read_to_string(&target)?, "after");

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    let _ = tokio::fs::remove_dir_all(&outside).await;
    Ok(())
}

#[tokio::test]
async fn plan_mode_refuses_writes_and_mode_is_logged() -> anyhow::Result<()> {
    run_test(
        "plan_mode_refuses_writes_and_mode_is_logged",
        plan_mode_refuses_writes_and_mode_is_logged_body(),
    )
    .await
}

async fn plan_mode_refuses_writes_and_mode_is_logged_body() -> anyhow::Result<()> {
    let dir = temp_dir("read-only");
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

    let socket = dir.join("eix.sock");
    let daemon = TempDaemon::spawn(
        eixd::run(config, socket.clone(), dir.join("data")),
        socket.clone(),
    );
    let mut client = connect(&socket).await?;

    let created: SessionResult = client
        .request(
            "session.create",
            json!({"name": "read-only", "cwd": dir, "mode": "plan"}),
        )
        .await?;
    let session_id = created.session.id.clone();
    assert_eq!(created.session.mode, SessionMode::Plan);

    let submitted: SubmitResult = client
        .request(
            "prompt.submit",
            json!({"session_id": session_id, "text": "write out.txt"}),
        )
        .await?;
    assert!(!submitted.turn_id.is_empty());

    let completed = loop {
        let notification = client.next_notification().await?;
        if notification.method == "turn.completed" {
            break notification.params.clone();
        }
    };
    assert!(completed["error"].is_null());

    let attached: AttachResult = client
        .request("session.attach", json!({"session_id": session_id}))
        .await?;
    assert!(
        !attached
            .events
            .iter()
            .any(|event| event.kind == EventKind::PatchProposed),
        "a read-only session must not stage writes"
    );
    let result = attached
        .events
        .iter()
        .find(|event| event.kind == EventKind::ToolResult)
        .expect("tool result event");
    assert_eq!(result.payload["ok"], false);
    assert_eq!(result.payload["denied"], true);
    assert!(
        result.payload["output"]
            .as_str()
            .unwrap_or_default()
            .contains("read-only"),
        "tool output was: {}",
        result.payload
    );
    assert_eq!(std::fs::read_to_string(dir.join("out.txt"))?, "before");
    // Plan mode keeps the Build tool catalog so the provider cache survives
    // mode switches. Mutating calls are denied by policy, not by hiding
    // schemas.
    let first: Value = serde_json::from_str(&bodies.lock().await[0])?;
    assert!(
        first["tools"].as_array().is_some_and(|tools| tools
            .iter()
            .any(|tool| tool["function"]["name"] == "apply_patch")),
        "read-only tools were: {}",
        first["tools"]
    );
    assert!(
        first["tools"].as_array().is_some_and(|tools| tools
            .iter()
            .any(|tool| tool["function"]["name"] == "exec_command")),
        "exec_command should remain available for read-only inspection"
    );

    // Persisted change: row + mode event.
    let changed: SessionResult = client
        .request(
            "session.mode",
            json!({"session_id": session_id, "mode": "build"}),
        )
        .await?;
    assert_eq!(changed.session.mode, SessionMode::Build);
    let attached: AttachResult = client
        .request("session.attach", json!({"session_id": session_id}))
        .await?;
    let event = attached
        .events
        .iter()
        .find(|event| event.kind == EventKind::Mode)
        .expect("mode event");
    assert_eq!(event.payload["from"], "plan");
    assert_eq!(event.payload["to"], "build");
    assert_eq!(event.payload["temporary"], false);

    // Temporary override applies immediately and is visible on reads...
    let temporary: SessionResult = client
        .request(
            "session.mode",
            json!({
                "session_id": session_id,
                "mode": "full",
                "temporary": true,
            }),
        )
        .await?;
    assert_eq!(temporary.session.mode, SessionMode::Full);
    let listed: eix_core::SessionList = client.request("session.list", Value::Null).await?;
    let row = listed
        .sessions
        .iter()
        .find(|session| session.id == session_id)
        .expect("session row");
    assert_eq!(row.mode, SessionMode::Full);
    // ...and is announced as temporary in the event log.
    let attached: AttachResult = client
        .request("session.attach", json!({"session_id": session_id}))
        .await?;
    let temp_event = attached
        .events
        .iter()
        .rev()
        .find(|event| event.kind == EventKind::Mode)
        .expect("temporary mode event");
    assert_eq!(temp_event.payload["to"], "full");
    assert_eq!(temp_event.payload["temporary"], true);

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn command_snapshots_the_workspace_before_running() -> anyhow::Result<()> {
    run_test(
        "command_snapshots_the_workspace_before_running",
        command_snapshots_the_workspace_before_running_body(),
    )
    .await
}

async fn command_snapshots_the_workspace_before_running_body() -> anyhow::Result<()> {
    let dir = temp_dir("command-snapshot");
    std::fs::create_dir_all(dir.join("src"))?;
    std::fs::write(dir.join("src/keep.txt"), "before")?;

    let bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mock = tokio::spawn(command_provider(listener, Arc::clone(&bodies)));

    let mut config = Config::default();
    config.default_provider_mut().base_url = format!("http://{addr}/v1");
    config.default_provider_mut().model = "mock-model".to_string();
    config.default_provider_mut().api_key = None;
    config.provider_runtime.timeout_secs = 30;
    // The snapshot, not the filesystem sandbox, is under test here.
    config.tools.sandbox = eix_core::SandboxMode::Off;

    let socket = dir.join("eix.sock");
    let daemon = TempDaemon::spawn(
        eixd::run(config, socket.clone(), dir.join("data")),
        socket.clone(),
    );

    let mut client = connect(&socket).await?;
    let created: SessionResult = client
        .request(
            "session.create",
            json!({"name": "cmd", "cwd": dir, "mode": "build"}),
        )
        .await?;
    let session_id = created.session.id.clone();

    let _: SubmitResult = client
        .request(
            "prompt.submit",
            json!({"session_id": session_id, "text": "run it"}),
        )
        .await?;

    let approval = loop {
        let notification = client.next_notification().await?;
        if notification.method == "tool.approval_required" {
            break notification.params.clone();
        }
    };
    assert_eq!(approval["tool"], "exec_command");
    let approval_id = approval["approval_id"].as_str().unwrap().to_string();

    let answered: eix_core::ApprovalResult = client
        .request(
            "approval.respond",
            json!({
                "session_id": session_id,
                "approval_id": approval_id,
                "decision": "approve",
            }),
        )
        .await?;
    assert!(answered.accepted);

    let completed = loop {
        let notification = client.next_notification().await?;
        if notification.method == "turn.completed" {
            break notification.params.clone();
        }
    };
    assert!(completed["error"].is_null());

    let attached: AttachResult = client
        .request("session.attach", json!({"session_id": session_id}))
        .await?;
    let snapshot = attached
        .events
        .iter()
        .find(|e| e.kind == EventKind::Snapshot)
        .expect("snapshot event");
    assert_eq!(snapshot.payload["ok"], true);
    assert_eq!(snapshot.payload["tool"], "exec_command");
    assert_eq!(snapshot.payload["scope"], "tree");
    assert!(
        snapshot.payload["files"].as_u64().unwrap_or(0) >= 1,
        "snapshot was: {}",
        snapshot.payload
    );

    let snapshot_id = snapshot.payload["snapshot_id"].as_str().unwrap();
    let saved = dir
        .join("data/snapshots")
        .join(&session_id)
        .join(snapshot_id)
        .join("files/src/keep.txt");
    assert_eq!(std::fs::read_to_string(&saved)?, "before");
    assert_eq!(std::fs::read_to_string(dir.join("src/keep.txt"))?, "after");

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn read_only_commands_run_without_approval_and_secrets_stay_local() -> anyhow::Result<()> {
    run_test(
        "read_only_commands_run_without_approval_and_secrets_stay_local",
        read_only_commands_run_without_approval_and_secrets_stay_local_body(),
    )
    .await
}

async fn read_only_commands_run_without_approval_and_secrets_stay_local_body() -> anyhow::Result<()>
{
    let dir = temp_dir("readonly-redact");
    std::fs::create_dir_all(&dir)?;
    std::fs::write(
        dir.join("secret.txt"),
        "PASSWORD=hunter2\nOPENAI_API_KEY=sk-live-e2e-secret-1234567890\n",
    )?;

    let bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mock = tokio::spawn(secret_provider(listener, Arc::clone(&bodies)));

    let mut config = Config::default();
    config.default_provider_mut().base_url = format!("http://{addr}/v1");
    config.default_provider_mut().model = "mock-model".to_string();
    config.default_provider_mut().api_key = None;
    config.provider_runtime.timeout_secs = 30;
    config.tools.sandbox = eix_core::SandboxMode::Off;
    config.context.instructions_files = Vec::new();
    config.context.workspace_summary = false;

    let socket = dir.join("eix.sock");
    let daemon = TempDaemon::spawn(
        eixd::run(config, socket.clone(), dir.join("data")),
        socket.clone(),
    );

    let mut client = connect(&socket).await?;
    let created: SessionResult = client
        .request("session.create", json!({"name": "redact", "cwd": dir}))
        .await?;
    let session_id = created.session.id.clone();

    let submitted: SubmitResult = client
        .request(
            "prompt.submit",
            json!({"session_id": session_id, "text": "inspect the secret file"}),
        )
        .await?;

    let mut prompted = false;
    let completed = loop {
        let notification = client.next_notification().await?;
        match notification.method.as_str() {
            "tool.approval_required" => prompted = true,
            "turn.completed"
                if notification.params["session_id"] == session_id.as_str()
                    && notification.params["turn_id"] == submitted.turn_id.as_str() =>
            {
                break notification.params.clone();
            }
            _ => {}
        }
    };
    assert!(!prompted, "`cat` must run without an approval prompt");
    assert!(completed["error"].is_null(), "{completed}");

    let attached: AttachResult = client
        .request("session.attach", json!({"session_id": session_id}))
        .await?;
    let assistant = attached
        .events
        .iter()
        .rev()
        .find(|event| event.kind == EventKind::AssistantMessage)
        .expect("assistant message");
    // The model only saw a placeholder and echoed it; the daemon restored the
    // original before persisting/displaying the assistant message.
    assert_eq!(assistant.payload["text"], "captured hunter2");
    assert!(attached.events.iter().any(|event| {
        event.kind == EventKind::ToolResult
            && event.payload["tool"] == "exec_command"
            && event.payload["ok"] == true
    }));
    assert!(
        !attached.events.iter().any(|event| {
            event.kind == EventKind::Snapshot && event.payload["tool"] == "exec_command"
        }),
        "read-only commands must not capture a workspace snapshot"
    );
    let write_call = attached
        .events
        .iter()
        .find(|event| event.kind == EventKind::ToolCall && event.payload["tool"] == "apply_patch")
        .expect("apply_patch call");
    // `repair_tool_call` normalizes the wire alias `patchText` to the schema's
    // canonical `input` before the call is persisted, so accept either key.
    let patch_arguments = &write_call.payload["arguments"];
    let patch_text = patch_arguments["input"]
        .as_str()
        .or_else(|| patch_arguments["patchText"].as_str())
        .unwrap_or_default();
    assert!(
        patch_text.contains("+hunter2"),
        "arguments were: {patch_arguments}"
    );

    let bodies = bodies.lock().await;
    assert!(bodies.len() >= 3, "expected three provider requests");
    for (index, body) in bodies.iter().enumerate() {
        assert!(
            !body.contains("hunter2"),
            "request {index} leaked the password: {body}"
        );
        assert!(
            !body.contains("sk-live-e2e-secret-1234567890"),
            "request {index} leaked the API key: {body}"
        );
    }
    assert!(
        bodies[1].contains("{{eix_secret_"),
        "the tool result should contain a placeholder: {}",
        bodies[1]
    );
    drop(bodies);

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn permission_rule_skips_the_prompt() -> anyhow::Result<()> {
    run_test(
        "permission_rule_skips_the_prompt",
        permission_rule_skips_the_prompt_body(),
    )
    .await
}

async fn permission_rule_skips_the_prompt_body() -> anyhow::Result<()> {
    let dir = temp_dir("allow-rule");
    std::fs::create_dir_all(dir.join("src"))?;
    std::fs::write(dir.join("src/keep.txt"), "before")?;

    let bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mock = tokio::spawn(command_provider(listener, Arc::clone(&bodies)));

    let mut config = Config::default();
    config.default_provider_mut().base_url = format!("http://{addr}/v1");
    config.default_provider_mut().model = "mock-model".to_string();
    config.default_provider_mut().api_key = None;
    config.provider_runtime.timeout_secs = 30;
    config.tools.sandbox = eix_core::SandboxMode::Off;
    config.tools.rules = vec![PermissionRule {
        tool: "exec_command".to_string(),
        command: Some(vec!["sed".to_string()]),
        action: PermissionAction::Allow,
        ..Default::default()
    }];

    let socket = dir.join("eix.sock");
    let daemon = TempDaemon::spawn(
        eixd::run(config, socket.clone(), dir.join("data")),
        socket.clone(),
    );

    let mut client = connect(&socket).await?;
    let created: SessionResult = client
        .request("session.create", json!({"name": "auto", "cwd": dir}))
        .await?;
    let session_id = created.session.id.clone();

    let _: SubmitResult = client
        .request(
            "prompt.submit",
            json!({"session_id": session_id, "text": "run it"}),
        )
        .await?;

    let mut prompted = false;
    let completed = loop {
        let notification = client.next_notification().await?;
        if notification.method == "tool.approval_required" {
            prompted = true;
        }
        if notification.method == "turn.completed" {
            break notification.params.clone();
        }
    };
    assert!(!prompted, "an auto-approved command must not prompt");
    assert!(completed["error"].is_null());

    // The command really ran, and it was still snapshotted first.
    assert_eq!(std::fs::read_to_string(dir.join("src/keep.txt"))?, "after");
    let attached: AttachResult = client
        .request("session.attach", json!({"session_id": session_id}))
        .await?;
    let snapshot = attached
        .events
        .iter()
        .find(|e| e.kind == EventKind::Snapshot)
        .expect("auto-approved runs are snapshotted");
    assert_eq!(snapshot.payload["tool"], "exec_command");
    let result = attached
        .events
        .iter()
        .rev()
        .find(|e| e.kind == EventKind::ToolResult)
        .expect("tool result event");
    assert_eq!(result.payload["denied"], false);
    assert_eq!(result.payload["ok"], true);

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn auto_classifier_allows_and_caches_safe_tool_calls() -> anyhow::Result<()> {
    run_test(
        "auto_classifier_allows_and_caches_safe_tool_calls",
        auto_classifier_allows_and_caches_safe_tool_calls_body(),
    )
    .await
}

async fn auto_classifier_allows_and_caches_safe_tool_calls_body() -> anyhow::Result<()> {
    let dir = temp_dir("classifier-auto");
    std::fs::create_dir_all(&dir)?;
    let git = |args: &[&str]| {
        let status = std::process::Command::new("git")
            .args(args)
            .current_dir(&dir)
            .status()
            .expect("run git");
        assert!(status.success(), "git {args:?} failed");
    };
    git(&["init", "-q"]);
    git(&["config", "user.email", "eix@example.test"]);
    git(&["config", "user.name", "eix"]);

    let bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mock = tokio::spawn(classifier_provider(listener, Arc::clone(&bodies)));

    let mut config = Config::default();
    config.default_provider_mut().base_url = format!("http://{addr}/v1");
    config.default_provider_mut().model = "mock-model".to_string();
    config.default_provider_mut().api_key = None;
    config.provider_runtime.timeout_secs = 30;
    config.tools.sandbox = eix_core::SandboxMode::Off;
    config.context.instructions_files = Vec::new();
    config.context.workspace_summary = false;

    let socket = dir.join("eix.sock");
    let daemon = TempDaemon::spawn(
        eixd::run(config, socket.clone(), dir.join("data")),
        socket.clone(),
    );
    let mut client = connect(&socket).await?;
    let created: SessionResult = client
        .request(
            "session.create",
            json!({"name": "classifier", "cwd": dir, "mode": "auto"}),
        )
        .await?;
    let session_id = created.session.id.clone();
    let submitted: SubmitResult = client
        .request(
            "prompt.submit",
            json!({"session_id": session_id, "text": "commit the current work"}),
        )
        .await?;

    let mut prompted = false;
    let completed = loop {
        let notification = client.next_notification().await?;
        if notification.method == "tool.approval_required" {
            prompted = true;
        }
        if notification.method == "turn.completed"
            && notification.params["session_id"] == session_id.as_str()
            && notification.params["turn_id"] == submitted.turn_id.as_str()
        {
            break notification.params.clone();
        }
    };
    assert!(!prompted, "classifier should avoid the approval prompt");
    assert!(completed["error"].is_null(), "{completed}");

    let attached: AttachResult = client
        .request("session.attach", json!({"session_id": session_id}))
        .await?;
    let permissions: Vec<_> = attached
        .events
        .iter()
        .filter(|event| event.kind == EventKind::PermissionEvaluated)
        .filter_map(|event| event.payload.get("classifier"))
        .collect();
    assert_eq!(permissions.len(), 2, "{permissions:?}");
    assert_eq!(permissions[0]["decision"], "allow");
    assert_eq!(permissions[0]["cached"], false);
    assert_eq!(permissions[1]["decision"], "allow");
    assert_eq!(permissions[1]["cached"], true);

    let results: Vec<_> = attached
        .events
        .iter()
        .filter(|event| event.kind == EventKind::ToolResult)
        .collect();
    assert_eq!(results.len(), 2, "{results:?}");
    assert!(results.iter().all(|event| event.payload["ok"] == true));

    let output = std::process::Command::new("git")
        .args(["log", "--format=%s"])
        .current_dir(&dir)
        .output()?;
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("auto-classified"),
        "the classifier-approved commit did not run"
    );

    let bodies = bodies.lock().await;
    let classifier_requests = bodies
        .iter()
        .filter(|body| body.contains("eix's execution classifier"))
        .count();
    assert_eq!(
        classifier_requests, 1,
        "the cached second call re-ran the classifier"
    );

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn auto_classifier_invalid_output_falls_back_to_approval() -> anyhow::Result<()> {
    run_test(
        "auto_classifier_invalid_output_falls_back_to_approval",
        auto_classifier_invalid_output_falls_back_to_approval_body(),
    )
    .await
}

async fn auto_classifier_invalid_output_falls_back_to_approval_body() -> anyhow::Result<()> {
    let dir = temp_dir("classifier-fallback");
    std::fs::create_dir_all(&dir)?;
    let git = |args: &[&str]| {
        let status = std::process::Command::new("git")
            .args(args)
            .current_dir(&dir)
            .status()
            .expect("run git");
        assert!(status.success(), "git {args:?} failed");
    };
    git(&["init", "-q"]);
    git(&["config", "user.email", "eix@example.test"]);
    git(&["config", "user.name", "eix"]);

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mock = tokio::spawn(invalid_classifier_provider(listener));

    let mut config = Config::default();
    config.default_provider_mut().base_url = format!("http://{addr}/v1");
    config.default_provider_mut().model = "mock-model".to_string();
    config.default_provider_mut().api_key = None;
    config.provider_runtime.timeout_secs = 30;
    config.tools.sandbox = eix_core::SandboxMode::Off;
    config.context.instructions_files = Vec::new();
    config.context.workspace_summary = false;

    let socket = dir.join("eix.sock");
    let daemon = TempDaemon::spawn(
        eixd::run(config, socket.clone(), dir.join("data")),
        socket.clone(),
    );
    let mut client = connect(&socket).await?;
    let created: SessionResult = client
        .request(
            "session.create",
            json!({"name": "classifier-fallback", "cwd": dir, "mode": "auto"}),
        )
        .await?;
    let session_id = created.session.id.clone();
    let _: SubmitResult = client
        .request(
            "prompt.submit",
            json!({"session_id": session_id, "text": "commit the current work"}),
        )
        .await?;

    let approval = loop {
        let notification = client.next_notification().await?;
        if notification.method == "tool.approval_required" {
            break notification.params.clone();
        }
    };
    assert_eq!(approval["tool"], "exec_command");
    assert!(
        approval["reasons"]
            .as_array()
            .is_some_and(|reasons| reasons.iter().any(|reason| reason
                .as_str()
                .is_some_and(|reason| reason.contains("classifier returned no JSON")))),
        "approval should explain the classifier fallback: {approval}"
    );
    let approval_id = approval["approval_id"].as_str().unwrap().to_string();
    let answered: eix_core::ApprovalResult = client
        .request(
            "approval.respond",
            json!({
                "session_id": session_id,
                "approval_id": approval_id,
                "decision": "approve",
            }),
        )
        .await?;
    assert!(answered.accepted);

    loop {
        let notification = client.next_notification().await?;
        if notification.method == "turn.completed" {
            assert!(notification.params["error"].is_null());
            break;
        }
    }

    let attached: AttachResult = client
        .request("session.attach", json!({"session_id": session_id}))
        .await?;
    let classifier = attached
        .events
        .iter()
        .find(|event| event.kind == EventKind::PermissionEvaluated)
        .and_then(|event| event.payload.get("classifier"))
        .expect("classifier audit");
    assert_eq!(classifier["decision"], "ask");
    assert!(classifier["reason"]
        .as_str()
        .unwrap()
        .contains("no JSON verdict"));

    let output = std::process::Command::new("git")
        .args(["log", "--format=%s"])
        .current_dir(&dir)
        .output()?;
    assert!(String::from_utf8_lossy(&output.stdout).contains("fallback-approved"));

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn permission_rule_cannot_bypass_a_read_only_session() -> anyhow::Result<()> {
    run_test(
        "permission_rule_cannot_bypass_a_read_only_session",
        permission_rule_cannot_bypass_a_read_only_session_body(),
    )
    .await
}

async fn permission_rule_cannot_bypass_a_read_only_session_body() -> anyhow::Result<()> {
    let dir = temp_dir("allow-rule-readonly");
    std::fs::create_dir_all(dir.join("src"))?;
    std::fs::write(dir.join("src/keep.txt"), "before")?;

    let bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mock = tokio::spawn(command_provider(listener, Arc::clone(&bodies)));

    let mut config = Config::default();
    config.default_provider_mut().base_url = format!("http://{addr}/v1");
    config.default_provider_mut().model = "mock-model".to_string();
    config.default_provider_mut().api_key = None;
    config.provider_runtime.timeout_secs = 30;
    config.tools.sandbox = eix_core::SandboxMode::Off;
    // A catch-all rule must still lose to the session's read-only level.
    config.tools.rules = vec![PermissionRule {
        tool: "*".to_string(),
        action: PermissionAction::Allow,
        ..Default::default()
    }];

    let socket = dir.join("eix.sock");
    let daemon = TempDaemon::spawn(
        eixd::run(config, socket.clone(), dir.join("data")),
        socket.clone(),
    );

    let mut client = connect(&socket).await?;
    let created: SessionResult = client
        .request(
            "session.create",
            json!({"name": "ro", "cwd": dir, "mode": "plan"}),
        )
        .await?;
    let session_id = created.session.id.clone();

    let _: SubmitResult = client
        .request(
            "prompt.submit",
            json!({"session_id": session_id, "text": "run it"}),
        )
        .await?;

    let mut prompted = false;
    loop {
        let notification = client.next_notification().await?;
        if notification.method == "tool.approval_required" {
            prompted = true;
        }
        if notification.method == "turn.completed" {
            break;
        }
    }
    assert!(!prompted, "read-only must refuse, not prompt");
    assert_eq!(std::fs::read_to_string(dir.join("src/keep.txt"))?, "before");

    let attached: AttachResult = client
        .request("session.attach", json!({"session_id": session_id}))
        .await?;
    let result = attached
        .events
        .iter()
        .rev()
        .find(|e| e.kind == EventKind::ToolResult)
        .expect("tool result event");
    assert_eq!(result.payload["denied"], true);

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn attention_runs_the_notification_command() -> anyhow::Result<()> {
    run_test(
        "attention_runs_the_notification_command",
        attention_runs_the_notification_command_body(),
    )
    .await
}

async fn attention_runs_the_notification_command_body() -> anyhow::Result<()> {
    let dir = temp_dir("notify");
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
    config.tools.auto_apply_workspace_edits = false;
    let notified_path = dir.join("notified");
    config.notifications.command = Some(format!(
        "printf '%s %s' \"$EIX_SESSION_NAME\" \"$EIX_STATUS\" > {}",
        notified_path.display()
    ));
    config.notifications.cooldown_secs = 0;

    let socket = dir.join("eix.sock");
    let daemon = TempDaemon::spawn(
        eixd::run(config, socket.clone(), dir.join("data")),
        socket.clone(),
    );

    let mut client = connect(&socket).await?;
    let created: SessionResult = client
        .request(
            "session.create",
            json!({"name": "notify", "cwd": dir, "mode": "build"}),
        )
        .await?;
    let session_id = created.session.id.clone();
    client
        .request::<SubmitResult>(
            "prompt.submit",
            json!({"session_id": session_id, "text": "write out.txt"}),
        )
        .await?;

    // The command runs off the event loop, so poll briefly for its output.
    let mut notified = String::new();
    for _ in 0..100 {
        if let Ok(text) = tokio::fs::read_to_string(&notified_path).await {
            notified = text;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(notified, "notify awaiting_approval");

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn background_process_streams_output_and_can_be_killed() -> anyhow::Result<()> {
    run_test(
        "background_process_streams_output_and_can_be_killed",
        background_process_streams_output_and_can_be_killed_body(),
    )
    .await
}

async fn background_process_streams_output_and_can_be_killed_body() -> anyhow::Result<()> {
    let dir = temp_dir("process");
    std::fs::create_dir_all(&dir)?;

    let bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mock = tokio::spawn(start_provider(listener, Arc::clone(&bodies)));

    let mut config = Config::default();
    config.default_provider_mut().base_url = format!("http://{addr}/v1");
    config.default_provider_mut().model = "mock-model".to_string();
    config.default_provider_mut().api_key = None;
    config.provider_runtime.timeout_secs = 30;
    config.tools.sandbox = eix_core::SandboxMode::Off;

    let socket = dir.join("eix.sock");
    let data_dir = dir.join("data");
    let daemon = TempDaemon::spawn(
        eixd::run(config, socket.clone(), data_dir.clone()),
        socket.clone(),
    );

    let mut client = connect(&socket).await?;
    let created: SessionResult = client
        .request(
            "session.create",
            json!({"name": "process", "cwd": dir, "mode": "full"}),
        )
        .await?;
    let session_id = created.session.id.clone();

    let submitted: SubmitResult = client
        .request(
            "prompt.submit",
            json!({"session_id": session_id, "text": "start the server"}),
        )
        .await?;
    assert!(!submitted.turn_id.is_empty());
    let answer = wait_turn(&mut client).await?;
    assert_eq!(answer, "done");

    // The model got a process id back, read its output, and then finished.
    {
        let bodies = bodies.lock().await;
        assert_eq!(bodies.len(), 3, "start, read, finish");
        let value: Value = serde_json::from_str(
            bodies
                .iter()
                .find(|body| body.matches("\"role\":\"tool\"").count() >= 2)
                .expect("output round trip"),
        )?;
        let tools: Vec<&Value> = value["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|message| message["role"] == "tool")
            .collect();
        let started = tools[0]["content"].as_str().unwrap();
        assert!(started.contains("e2e-process"), "output was: {started:?}");
        assert!(started.contains("still running"), "output was: {started:?}");
        assert!(
            started.contains("Check again in"),
            "the poll hint should schedule the next check: {started:?}"
        );
        let output = tools[1]["content"].as_str().unwrap();
        assert!(output.contains("still running"), "output was: {output:?}");
    }

    let list: eix_core::ProcessList = client
        .request("process.list", json!({"session_id": session_id}))
        .await?;
    assert_eq!(list.processes.len(), 1);
    let process = &list.processes[0];
    assert_eq!(process.status, eix_core::ProcessStatus::Running);
    let process_id = process.id.clone();

    let mut text = String::new();
    for _ in 0..100 {
        let output: eix_core::ProcessOutput = client
            .request("process.output", json!({"process_id": process_id}))
            .await?;
        text = output.text;
        if text.contains("e2e-process") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(text.contains("e2e-process"), "output was: {text:?}");

    let killed: eix_core::ProcessKillResult = client
        .request("process.kill", json!({"process_id": process_id}))
        .await?;
    assert!(killed.killed);

    let mut status = eix_core::ProcessStatus::Running;
    for _ in 0..150 {
        let output: eix_core::ProcessOutput = client
            .request("process.output", json!({"process_id": process_id}))
            .await?;
        status = output.status;
        if !status.is_running() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(status, eix_core::ProcessStatus::Killed);

    let again: eix_core::ProcessKillResult = client
        .request("process.kill", json!({"process_id": process_id}))
        .await?;
    assert!(!again.killed);

    let attached: AttachResult = client
        .request("session.attach", json!({"session_id": session_id}))
        .await?;
    let started = attached
        .events
        .iter()
        .position(|event| event.kind == EventKind::ProcessStarted)
        .expect("process started event");
    let exited = attached
        .events
        .iter()
        .position(|event| event.kind == EventKind::ProcessExited)
        .expect("process exited event");
    assert!(started < exited);

    let log = data_dir
        .join("processes")
        .join(&session_id)
        .join(format!("{process_id}.log"));
    assert!(log.exists(), "log at {}", log.display());
    assert!(tokio::fs::read_to_string(&log)
        .await?
        .contains("e2e-process"));

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn transient_web_fetch_failure_is_retried() -> anyhow::Result<()> {
    run_test(
        "transient_web_fetch_failure_is_retried",
        transient_web_fetch_failure_is_retried_body(),
    )
    .await
}

async fn transient_web_fetch_failure_is_retried_body() -> anyhow::Result<()> {
    let dir = temp_dir("tool-retry");
    std::fs::create_dir_all(&dir)?;

    // The first fetch gets a retryable 503; the second succeeds.
    let flaky = TcpListener::bind("127.0.0.1:0").await?;
    let flaky_addr = flaky.local_addr()?;
    let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let hits_server = Arc::clone(&hits);
    let flaky_task = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = flaky.accept().await else {
                return;
            };
            let mut buf = [0u8; 1024];
            let _ = socket.read(&mut buf).await;
            let hit = hits_server.fetch_add(1, Ordering::SeqCst);
            let (status, body) = if hit == 0 {
                ("503 Service Unavailable", "busy")
            } else {
                ("200 OK", "recovered")
            };
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = socket.write_all(response.as_bytes()).await;
        }
    });

    let bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let url = format!("http://{flaky_addr}/data");
    let provider = tokio::spawn({
        let bodies = Arc::clone(&bodies);
        async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                let Some(body) = read_http_body(&mut socket).await else {
                    return;
                };
                let value: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                bodies.lock().await.push(body);
                let tool_results = value["messages"]
                    .as_array()
                    .map(|messages| {
                        messages
                            .iter()
                            .filter(|message| message["role"] == "tool")
                            .count()
                    })
                    .unwrap_or(0);
                let events = if tool_results == 0 {
                    let arguments = json!({"url": url}).to_string();
                    let chunk = json!({
                        "model": "mock-tools",
                        "choices": [{
                            "delta": {
                                "tool_calls": [{
                                    "index": 0,
                                    "id": "call_1",
                                    "type": "function",
                                    "function": {"name": "web_fetch", "arguments": arguments},
                                }]
                            },
                            "finish_reason": "tool_calls",
                        }],
                    });
                    format!("data: {chunk}\n\ndata: [DONE]\n\n")
                } else {
                    let chunk = json!({
                        "model": "mock-tools",
                        "choices": [{"delta": {"content": "done"}, "finish_reason": "stop"}],
                    });
                    format!("data: {chunk}\n\ndata: [DONE]\n\n")
                };
                write_sse(&mut socket, &events).await;
            }
        }
    });

    let mut config = Config::default();
    config.default_provider_mut().base_url = format!("http://{addr}/v1");
    config.default_provider_mut().model = "mock-model".to_string();
    config.default_provider_mut().api_key = None;
    config.provider_runtime.timeout_secs = 30;
    config.tools.sandbox = eix_core::SandboxMode::Off;

    let socket = dir.join("eix.sock");
    let daemon = TempDaemon::spawn(
        eixd::run(config, socket.clone(), dir.join("data")),
        socket.clone(),
    );

    let mut client = connect(&socket).await?;
    let created: SessionResult = client
        .request("session.create", json!({"name": "retry", "cwd": dir}))
        .await?;
    client
        .request::<SubmitResult>(
            "prompt.submit",
            json!({"session_id": created.session.id, "text": "fetch it"}),
        )
        .await?;
    assert_eq!(wait_turn(&mut client).await?, "done");
    assert_eq!(
        hits.load(Ordering::SeqCst),
        2,
        "the transient failure should be retried exactly once"
    );
    let saw_recovered = bodies
        .lock()
        .await
        .iter()
        .any(|body| body.contains("recovered"));
    assert!(
        saw_recovered,
        "the successful retry must reach the model as the tool result"
    );

    daemon.abort();
    provider.abort();
    flaky_task.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}
