use super::*;

#[tokio::test]
async fn subagents_inherit_persisted_full_mode() -> anyhow::Result<()> {
    subagents_inherit_full_mode_without_parent_approvals(false, None).await
}

#[tokio::test]
async fn subagents_inherit_temporary_full_mode() -> anyhow::Result<()> {
    subagents_inherit_full_mode_without_parent_approvals(true, None).await
}

#[tokio::test]
async fn existing_subagents_follow_parent_promotion() -> anyhow::Result<()> {
    subagents_inherit_full_mode_without_parent_approvals(false, Some("full")).await
}

#[tokio::test]
async fn existing_subagents_follow_parent_demotion() -> anyhow::Result<()> {
    subagents_inherit_full_mode_without_parent_approvals(false, Some("build")).await
}

#[tokio::test]
async fn existing_subagents_stop_using_revoked_temporary_full() -> anyhow::Result<()> {
    subagents_inherit_full_mode_without_parent_approvals(true, Some("build")).await
}

#[tokio::test]
async fn a_running_background_process_does_not_hold_the_write_lock() -> anyhow::Result<()> {
    let dir = temp_dir("lock-background");
    std::fs::create_dir_all(&dir)?;

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mock = tokio::spawn(background_process_provider(listener));

    let mut config = Config::default();
    config.default_provider_mut().base_url = format!("http://{addr}/v1");
    config.default_provider_mut().model = "mock-agent".to_string();
    config.default_provider_mut().api_key = None;
    config.provider_runtime.timeout_secs = 30;
    config.tools.sandbox = eix_core::SandboxMode::Off;

    let socket = dir.join("eix.sock");
    let daemon = tokio::spawn(eixd::run(config, socket.clone(), dir.join("data")));
    let mut client = connect(&socket).await?;
    let created: SessionResult = client
        .request(
            "session.create",
            json!({"name": "lock", "cwd": dir, "mode": "full"}),
        )
        .await?;
    let session_id = created.session.id.clone();

    client
        .request::<SubmitResult>(
            "prompt.submit",
            json!({"session_id": session_id, "text": "start a server"}),
        )
        .await?;
    assert_eq!(wait_turn(&mut client).await?, "started");
    let list: eix_core::ProcessList = client
        .request("process.list", json!({"session_id": session_id}))
        .await?;
    assert_eq!(list.processes.len(), 1);
    assert_eq!(list.processes[0].status, eix_core::ProcessStatus::Running);
    let process_id = list.processes[0].id.clone();

    // The command yielded because it was still running. That ended the tool
    // call, so the next edit in this workspace must not queue behind the
    // process until a cancelled turn reports "waiting for write locks".
    client
        .request::<SubmitResult>(
            "prompt.submit",
            json!({"session_id": session_id, "text": "patch it"}),
        )
        .await?;
    let answer = tokio::time::timeout(Duration::from_secs(20), wait_turn(&mut client))
        .await
        .expect("a background process must not keep the write lock")?;
    assert_eq!(answer, "patched");
    assert!(dir.join("after.txt").exists());

    let _: eix_core::ProcessKillResult = client
        .request("process.kill", json!({"process_id": process_id}))
        .await?;
    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn memory_tool_persists_across_sessions() -> anyhow::Result<()> {
    let dir = temp_dir("memory");
    std::fs::create_dir_all(&dir)?;

    let bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mock = tokio::spawn(memory_provider(listener, Arc::clone(&bodies)));

    let mut config = Config::default();
    config.default_provider_mut().base_url = format!("http://{addr}/v1");
    config.default_provider_mut().model = "mock-memory".to_string();
    config.default_provider_mut().api_key = None;
    config.provider_runtime.timeout_secs = 30;
    config.context.instructions_files = Vec::new();
    config.context.workspace_summary = false;
    config.context.auto_compact = false;

    let socket = dir.join("eix.sock");
    let daemon = tokio::spawn(eixd::run(config, socket.clone(), dir.join("data")));
    let mut client = connect(&socket).await?;

    let created: SessionResult = client
        .request("session.create", json!({"name": "memory-one", "cwd": dir}))
        .await?;
    let first: SubmitResult = client
        .request(
            "prompt.submit",
            json!({"session_id": created.session.id, "text": "remember my preference"}),
        )
        .await?;
    loop {
        let notification = client.next_notification().await?;
        if notification.method == "turn.completed"
            && notification.params["turn_id"] == first.turn_id.as_str()
        {
            assert!(notification.params["error"].is_null());
            break;
        }
    }
    let attached: AttachResult = client
        .request("session.attach", json!({"session_id": created.session.id}))
        .await?;
    assert!(attached
        .events
        .iter()
        .any(|event| { event.kind == EventKind::ToolCall && event.payload["tool"] == "memory" }));

    let second: SessionResult = client
        .request("session.create", json!({"name": "memory-two", "cwd": dir}))
        .await?;
    let submitted: SubmitResult = client
        .request(
            "prompt.submit",
            json!({"session_id": second.session.id, "text": "what do you remember?"}),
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
        .request("session.attach", json!({"session_id": second.session.id}))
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
    assert_eq!(answer, "memory visible");

    let bodies = bodies.lock().await;
    assert!(bodies
        .iter()
        .any(|body| { body.contains("Project memory") && body.contains("prefers tabs") }));

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}
