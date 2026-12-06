use super::*;

#[tokio::test]
async fn read_only_tool_batch_keeps_call_order() -> anyhow::Result<()> {
    run_test(
        "read_only_tool_batch_keeps_call_order",
        read_only_tool_batch_keeps_call_order_body(),
    )
    .await
}

async fn read_only_tool_batch_keeps_call_order_body() -> anyhow::Result<()> {
    let dir = temp_dir("parallel-read");
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join("a.txt"), "AAA\n")?;
    std::fs::write(dir.join("b.txt"), "BBB\n")?;

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mock = tokio::spawn(parallel_read_provider(listener));

    let mut config = Config::default();
    config.default_provider_mut().base_url = format!("http://{addr}/v1");
    config.default_provider_mut().model = "mock-parallel".to_string();
    config.default_provider_mut().api_key = None;
    config.provider_runtime.timeout_secs = 30;
    config.context.instructions_files = Vec::new();
    config.context.workspace_summary = false;
    config.context.auto_compact = false;

    let socket = dir.join("eix.sock");
    let daemon = TempDaemon::spawn(
        eixd::run(config, socket.clone(), dir.join("data")),
        socket.clone(),
    );
    let mut client = connect(&socket).await?;
    let created: SessionResult = client
        .request("session.create", json!({"name": "parallel", "cwd": dir}))
        .await?;
    let submitted: SubmitResult = client
        .request(
            "prompt.submit",
            json!({"session_id": created.session.id, "text": "read both files"}),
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
        .request("session.attach", json!({"session_id": created.session.id}))
        .await?;
    let answer = attached
        .events
        .iter()
        .rev()
        .find(|event| event.kind == EventKind::AssistantMessage)
        .map(|event| {
            event.payload["text"]
                .as_str()
                .unwrap_or_default()
                .to_string()
        })
        .unwrap_or_default();
    assert_eq!(answer, "order ok");

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn parallel_read_batch_keeps_secret_paths_behind_approval() -> anyhow::Result<()> {
    run_test(
        "parallel_read_batch_keeps_secret_paths_behind_approval",
        parallel_read_batch_keeps_secret_paths_behind_approval_body(),
    )
    .await
}

async fn parallel_read_batch_keeps_secret_paths_behind_approval_body() -> anyhow::Result<()> {
    let dir = temp_dir("parallel-secret-read");
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join(".env"), "PASSWORD=hunter2\n")?;
    std::fs::write(dir.join("a.txt"), "ordinary\n")?;

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mock = tokio::spawn(parallel_secret_read_provider(listener));

    let mut config = Config::default();
    config.default_provider_mut().base_url = format!("http://{addr}/v1");
    config.default_provider_mut().model = "mock-parallel-secret".to_string();
    config.default_provider_mut().api_key = None;
    config.provider_runtime.timeout_secs = 30;
    config.context.instructions_files = Vec::new();
    config.context.workspace_summary = false;
    config.context.auto_compact = false;

    let socket = dir.join("eix.sock");
    let daemon = TempDaemon::spawn(
        eixd::run(config, socket.clone(), dir.join("data")),
        socket.clone(),
    );
    let mut client = connect(&socket).await?;
    let created: SessionResult = client
        .request(
            "session.create",
            json!({"name": "parallel-secret-read", "cwd": dir, "mode": "build"}),
        )
        .await?;
    let session_id = created.session.id.clone();
    let submitted: SubmitResult = client
        .request(
            "prompt.submit",
            json!({"session_id": session_id, "text": "read both files"}),
        )
        .await?;
    let turn_id = submitted.turn_id.clone();

    let approval = match tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let notification = client.next_notification().await?;
            if notification.method == "tool.approval_required"
                && notification.params["session_id"] == session_id.as_str()
                && notification.params["turn_id"] == turn_id.as_str()
            {
                return Ok::<Value, anyhow::Error>(notification.params.clone());
            }
        }
    })
    .await
    {
        Ok(result) => result?,
        Err(_) => {
            daemon.abort();
            mock.abort();
            anyhow::bail!("secret read did not request approval");
        }
    };
    assert_eq!(approval["tool"], "exec_command");
    assert_eq!(approval["arguments"]["cmd"], "cat .env");
    let approval_id = approval["approval_id"]
        .as_str()
        .expect("approval id")
        .to_string();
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

    let completed = match tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let notification = client.next_notification().await?;
            if notification.method == "turn.completed"
                && notification.params["session_id"] == session_id.as_str()
                && notification.params["turn_id"] == turn_id.as_str()
            {
                return Ok::<Value, anyhow::Error>(notification.params.clone());
            }
        }
    })
    .await
    {
        Ok(result) => result?,
        Err(_) => {
            daemon.abort();
            mock.abort();
            anyhow::bail!("turn did not finish after approving the secret read");
        }
    };
    assert!(completed["error"].is_null(), "{completed}");

    let attached: AttachResult = client
        .request("session.attach", json!({"session_id": session_id}))
        .await?;
    let reads: Vec<_> = attached
        .events
        .iter()
        .filter(|event| {
            event.kind == EventKind::ToolResult && event.payload["tool"] == "exec_command"
        })
        .collect();
    assert_eq!(reads.len(), 2);
    assert!(reads.iter().any(|event| event.payload["output"]
        .as_str()
        .unwrap_or_default()
        .contains("PASSWORD=hunter2")));

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn read_only_commands_run_concurrently_and_keep_call_order() -> anyhow::Result<()> {
    run_test(
        "read_only_commands_run_concurrently_and_keep_call_order",
        read_only_commands_run_concurrently_and_keep_call_order_body(),
    )
    .await
}

async fn read_only_commands_run_concurrently_and_keep_call_order_body() -> anyhow::Result<()> {
    let dir = temp_dir("parallel-command");
    std::fs::create_dir_all(&dir)?;
    let fifo_a = dir.join("a.fifo");
    let fifo_b = dir.join("b.fifo");
    let status = std::process::Command::new("mkfifo")
        .arg(&fifo_a)
        .arg(&fifo_b)
        .status()?;
    anyhow::ensure!(status.success(), "mkfifo failed");

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mock = tokio::spawn(parallel_command_provider(listener));

    let mut config = Config::default();
    config.default_provider_mut().base_url = format!("http://{addr}/v1");
    config.default_provider_mut().model = "mock-parallel-command".to_string();
    config.default_provider_mut().api_key = None;
    config.provider_runtime.timeout_secs = 30;
    config.context.instructions_files = Vec::new();
    config.context.workspace_summary = false;
    config.context.auto_compact = false;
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
            json!({"name": "parallel-command", "cwd": dir}),
        )
        .await?;
    let submitted: SubmitResult = client
        .request(
            "prompt.submit",
            json!({"session_id": created.session.id, "text": "read both fifos"}),
        )
        .await?;

    let session_id = created.session.id.clone();
    let turn_id = submitted.turn_id.clone();
    let outcome = tokio::time::timeout(Duration::from_secs(10), async {
        let mut started = 0usize;
        loop {
            let notification = client.next_notification().await?;
            match notification.method.as_str() {
                "tool.started" if notification.params["session_id"] == session_id.as_str() => {
                    started += 1;
                    if started == 2 {
                        let a = fifo_a.clone();
                        let b = fifo_b.clone();
                        tokio::spawn(async move {
                            let _ = tokio::fs::write(a, b"AAA\n").await;
                        });
                        tokio::spawn(async move {
                            let _ = tokio::fs::write(b, b"BBB\n").await;
                        });
                    }
                }
                "turn.completed"
                    if notification.params["session_id"] == session_id.as_str()
                        && notification.params["turn_id"] == turn_id.as_str() =>
                {
                    anyhow::ensure!(
                        started >= 2,
                        "both read-only commands should start before either finishes"
                    );
                    return Ok::<Value, anyhow::Error>(notification.params.clone());
                }
                _ => {}
            }
        }
    })
    .await;

    let completed = match outcome {
        Ok(result) => result?,
        Err(_) => {
            daemon.abort();
            mock.abort();
            anyhow::bail!(
                "timed out waiting for both exec_command calls; they likely ran sequentially"
            );
        }
    };
    assert!(completed["error"].is_null(), "{completed}");

    let attached: AttachResult = client
        .request("session.attach", json!({"session_id": session_id}))
        .await?;
    let answer = attached
        .events
        .iter()
        .rev()
        .find(|event| event.kind == EventKind::AssistantMessage)
        .map(|event| {
            event.payload["text"]
                .as_str()
                .unwrap_or_default()
                .to_string()
        })
        .unwrap_or_default();
    assert_eq!(answer, "order ok");

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn context_length_error_forces_compaction_and_retries() -> anyhow::Result<()> {
    run_test(
        "context_length_error_forces_compaction_and_retries",
        context_length_error_forces_compaction_and_retries_body(),
    )
    .await
}

async fn context_length_error_forces_compaction_and_retries_body() -> anyhow::Result<()> {
    let dir = temp_dir("context-recovery");
    std::fs::create_dir_all(&dir)?;

    let fail_next = Arc::new(AtomicBool::new(false));
    let seen_summary = Arc::new(AtomicBool::new(false));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mock = tokio::spawn(recovery_provider(
        listener,
        Arc::clone(&fail_next),
        Arc::clone(&seen_summary),
    ));

    let mut config = Config::default();
    config.default_provider_mut().base_url = format!("http://{addr}/v1");
    config.default_provider_mut().model = "mock-recovery".to_string();
    config.default_provider_mut().api_key = None;
    config.provider_runtime.timeout_secs = 30;
    config.context.instructions_files = Vec::new();
    config.context.workspace_summary = false;
    config.context.budget_tokens = 100_000;
    config.context.auto_compact = true;
    config.context.auto_compact_threshold = 0.99;

    let socket = dir.join("eix.sock");
    let daemon = TempDaemon::spawn(
        eixd::run(config, socket.clone(), dir.join("data")),
        socket.clone(),
    );
    let mut client = connect(&socket).await?;
    let created: SessionResult = client
        .request("session.create", json!({"name": "recovery", "cwd": dir}))
        .await?;
    let session_id = created.session.id.clone();

    for text in ["one", "two", "three"] {
        let submitted: SubmitResult = client
            .request(
                "prompt.submit",
                json!({"session_id": session_id, "text": text}),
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
    }

    fail_next.store(true, Ordering::SeqCst);
    let submitted: SubmitResult = client
        .request(
            "prompt.submit",
            json!({"session_id": session_id, "text": "four"}),
        )
        .await?;
    loop {
        let notification = client.next_notification().await?;
        if notification.method == "turn.completed"
            && notification.params["turn_id"] == submitted.turn_id.as_str()
        {
            assert!(
                notification.params["error"].is_null(),
                "{}",
                notification.params["error"]
            );
            break;
        }
    }

    let attached: AttachResult = client
        .request("session.attach", json!({"session_id": session_id}))
        .await?;
    assert!(attached
        .events
        .iter()
        .any(|event| event.kind == EventKind::ContextCompacted));
    let answer = attached
        .events
        .iter()
        .rev()
        .find(|event| event.kind == EventKind::AssistantMessage)
        .map(|event| {
            event.payload["text"]
                .as_str()
                .unwrap_or_default()
                .to_string()
        })
        .unwrap_or_default();
    assert_eq!(answer, "recovered");
    assert!(seen_summary.load(Ordering::SeqCst));

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn the_session_goal_rides_on_attach() -> anyhow::Result<()> {
    run_test(
        "the_session_goal_rides_on_attach",
        the_session_goal_rides_on_attach_body(),
    )
    .await
}

async fn the_session_goal_rides_on_attach_body() -> anyhow::Result<()> {
    let dir = temp_dir("goal");
    std::fs::create_dir_all(&dir)?;

    // Setting and reading a goal never calls a model, so no provider is served.
    let mut config = Config::default();
    config.default_provider_mut().base_url = "http://127.0.0.1:1/v1".to_string();
    config.default_provider_mut().model = "mock-model".to_string();
    config.default_provider_mut().api_key = None;

    let socket = dir.join("eix.sock");
    let daemon = TempDaemon::spawn(
        eixd::run(config, socket.clone(), dir.join("data")),
        socket.clone(),
    );

    let mut client = connect(&socket).await?;
    let created: SessionResult = client
        .request("session.create", json!({"name": "goal", "cwd": dir}))
        .await?;
    let session_id = created.session.id.clone();

    let attached: AttachResult = client
        .request("session.attach", json!({"session_id": session_id}))
        .await?;
    assert!(attached.goal.is_none(), "a fresh session has no goal");

    let set: eix_core::GoalResult = client
        .request(
            "session.goal",
            json!({"session_id": session_id, "text": "ship the release"}),
        )
        .await?;
    let goal = set.goal.expect("goal result");
    assert_eq!(goal.text, "ship the release");
    assert!(!goal.done);

    // A reconnecting client gets the goal with the attach, so it can show the
    // marker without a second round trip.
    let attached: AttachResult = client
        .request("session.attach", json!({"session_id": session_id}))
        .await?;
    assert_eq!(
        attached.goal.expect("goal on attach").text,
        "ship the release"
    );

    // Completing it keeps it visible to the client but out of the context
    // injection, which only carries open goals.
    let done: eix_core::GoalResult = client
        .request(
            "session.goal",
            json!({"session_id": session_id, "done": true}),
        )
        .await?;
    assert!(done.goal.expect("goal result").done);

    let cleared: eix_core::GoalResult = client
        .request(
            "session.goal",
            json!({"session_id": session_id, "clear": true}),
        )
        .await?;
    assert!(cleared.goal.is_none());
    let attached: AttachResult = client
        .request("session.attach", json!({"session_id": session_id}))
        .await?;
    assert!(attached.goal.is_none());

    daemon.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}
