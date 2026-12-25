use super::*;

#[tokio::test]
async fn cancelling_only_the_child_reports_a_failed_spawn_to_the_parent() -> anyhow::Result<()> {
    run_test(
        "cancelling_only_the_child_reports_a_failed_spawn_to_the_parent",
        cancelling_only_the_child_reports_a_failed_spawn_to_the_parent_body(),
    )
    .await
}

async fn cancelling_only_the_child_reports_a_failed_spawn_to_the_parent_body() -> anyhow::Result<()>
{
    let dir = temp_dir("cancel-child");
    std::fs::create_dir_all(&dir)?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let (started, mut child_request) = mpsc::channel(1);
    let release = Arc::new(tokio::sync::Notify::new());
    let mock = tokio::spawn(subagent_approval_provider_inner(
        listener,
        Some((started, Arc::clone(&release))),
    ));
    let mut config = Config::default();
    config.default_provider_mut().base_url = format!("http://{addr}/v1");
    config.default_provider_mut().model = "mock-agent".to_string();
    config.default_provider_mut().api_key = None;
    let socket = dir.join("eix.sock");
    let daemon = TempDaemon::spawn(
        eixd::run(config, socket.clone(), dir.join("data")),
        socket.clone(),
    );
    let mut client = connect(&socket).await?;
    let created: SessionResult = client
        .request("session.create", json!({"name": "parent", "cwd": dir}))
        .await?;
    let parent = created.session.id;
    let turn: SubmitResult = client
        .request(
            "prompt.submit",
            json!({"session_id": parent, "text": "delegate"}),
        )
        .await?;

    let result = tokio::time::timeout(Duration::from_secs(10), async {
        let spawned = wait_notification(&mut client, "agent.spawned").await?;
        let child = spawned["agent_id"].as_str().expect("spawned child id");
        // The provider holds this child's request open until after the parent finishes.
        assert_eq!(child_request.recv().await, Some(()));
        let cancelled: eix_core::CancelResult = client
            .request("prompt.cancel", json!({"session_id": child}))
            .await?;
        assert!(cancelled.cancelled);

        let completed = wait_notification(&mut client, "agent.completed").await?;
        assert_eq!(completed["session_id"], parent);
        assert_eq!(completed["agent_id"], child);
        assert_eq!(completed["ok"], false, "{completed}");
        let finished = wait_for_turn_completed(&mut client, &parent).await?;
        assert_eq!(finished["turn_id"], turn.turn_id);
        assert_eq!(finished["cancelled"], false, "{finished}");
        assert!(finished["error"].is_null(), "{finished}");

        let attached: AttachResult = client
            .request("session.attach", json!({"session_id": parent}))
            .await?;
        let spawn_result = attached
            .events
            .iter()
            .find(|event| {
                event.kind == EventKind::ToolResult
                    && event.payload["tool"] == "spawn_agent"
                    && event.payload["call_id"] == spawned["call_id"]
            })
            .expect("parent transcript contains the spawn_agent result");
        let payload = &spawn_result.payload;
        assert_eq!(payload["ok"], false, "{payload}");
        assert!(
            payload["duration_ms"].as_u64().is_some_and(|ms| ms > 0),
            "{payload}"
        );
        assert!(attached
            .events
            .iter()
            .any(|event| event.kind == EventKind::AssistantMessage
                && event.payload["text"] == "parent done"));
        Ok::<(), anyhow::Error>(())
    })
    .await;
    release.notify_one();
    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    result?
}

#[tokio::test]
async fn agents_can_be_messaged_and_stopped_through_the_rpc() -> anyhow::Result<()> {
    run_test(
        "agents_can_be_messaged_and_stopped_through_the_rpc",
        agents_can_be_messaged_and_stopped_through_the_rpc_body(),
    )
    .await
}

async fn agents_can_be_messaged_and_stopped_through_the_rpc_body() -> anyhow::Result<()> {
    let dir = temp_dir("agent-message-stop");
    std::fs::create_dir_all(&dir)?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let (started, mut child_request) = mpsc::channel(1);
    let release = Arc::new(tokio::sync::Notify::new());
    let mock = tokio::spawn(subagent_approval_provider_inner(
        listener,
        Some((started, Arc::clone(&release))),
    ));
    let mut config = Config::default();
    config.default_provider_mut().base_url = format!("http://{addr}/v1");
    config.default_provider_mut().model = "mock-agent".to_string();
    config.default_provider_mut().api_key = None;
    let socket = dir.join("eix.sock");
    let daemon = TempDaemon::spawn(
        eixd::run(config, socket.clone(), dir.join("data")),
        socket.clone(),
    );
    let mut client = connect(&socket).await?;
    let created: SessionResult = client
        .request("session.create", json!({"name": "parent", "cwd": dir}))
        .await?;
    let parent = created.session.id;
    let turn: SubmitResult = client
        .request(
            "prompt.submit",
            json!({"session_id": parent, "text": "delegate"}),
        )
        .await?;

    let result = tokio::time::timeout(Duration::from_secs(10), async {
        let spawned = wait_notification(&mut client, "agent.spawned").await?;
        let child = spawned["agent_id"].as_str().expect("spawned child id");
        assert_eq!(child_request.recv().await, Some(()));

        // The child is mid-turn, so the message joins its queue instead of
        // starting a competing turn.
        let message: eix_core::AgentMessageResult = client
            .request(
                "agent.message",
                json!({"agent_id": child, "message": "status?", "from": "parent"}),
            )
            .await?;
        assert!(message.queued);

        // `agent.stop` is for sub-agents only; the parent is a person's session.
        assert_eq!(
            client
                .request_error("agent.stop", json!({"agent_id": parent}))
                .await?,
            "invalid_params"
        );

        let stopped: eix_core::AgentStopResult = client
            .request("agent.stop", json!({"agent_id": child, "reason": "test"}))
            .await?;
        assert!(stopped.stopped);
        // A second stop finds nothing to do, which callers can use to tell
        // "stopped now" from "was already idle".
        let again: eix_core::AgentStopResult = client
            .request("agent.stop", json!({"agent_id": child}))
            .await?;
        assert!(!again.stopped);

        let completed = wait_notification(&mut client, "agent.completed").await?;
        assert_eq!(completed["session_id"], parent);
        assert_eq!(completed["agent_id"], child);
        assert_eq!(completed["ok"], false, "{completed}");
        let finished = wait_for_turn_completed(&mut client, &parent).await?;
        assert_eq!(finished["turn_id"], turn.turn_id);
        assert_eq!(finished["cancelled"], false, "{finished}");
        assert!(finished["error"].is_null(), "{finished}");
        Ok::<(), anyhow::Error>(())
    })
    .await;
    release.notify_one();
    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    result?
}

#[tokio::test]
async fn subagents_inherit_persisted_full_mode() -> anyhow::Result<()> {
    run_test(
        "subagents_inherit_persisted_full_mode",
        subagents_inherit_persisted_full_mode_body(),
    )
    .await
}

async fn subagents_inherit_persisted_full_mode_body() -> anyhow::Result<()> {
    subagents_inherit_full_mode_without_parent_approvals(false, None).await
}

#[tokio::test]
async fn subagents_inherit_temporary_full_mode() -> anyhow::Result<()> {
    run_test(
        "subagents_inherit_temporary_full_mode",
        subagents_inherit_temporary_full_mode_body(),
    )
    .await
}

async fn subagents_inherit_temporary_full_mode_body() -> anyhow::Result<()> {
    subagents_inherit_full_mode_without_parent_approvals(true, None).await
}

#[tokio::test]
async fn existing_subagents_follow_parent_promotion() -> anyhow::Result<()> {
    run_test(
        "existing_subagents_follow_parent_promotion",
        existing_subagents_follow_parent_promotion_body(),
    )
    .await
}

async fn existing_subagents_follow_parent_promotion_body() -> anyhow::Result<()> {
    subagents_inherit_full_mode_without_parent_approvals(false, Some("full")).await
}

#[tokio::test]
async fn existing_subagents_follow_parent_demotion() -> anyhow::Result<()> {
    run_test(
        "existing_subagents_follow_parent_demotion",
        existing_subagents_follow_parent_demotion_body(),
    )
    .await
}

async fn existing_subagents_follow_parent_demotion_body() -> anyhow::Result<()> {
    subagents_inherit_full_mode_without_parent_approvals(false, Some("build")).await
}

#[tokio::test]
async fn existing_subagents_stop_using_revoked_temporary_full() -> anyhow::Result<()> {
    run_test(
        "existing_subagents_stop_using_revoked_temporary_full",
        existing_subagents_stop_using_revoked_temporary_full_body(),
    )
    .await
}

async fn existing_subagents_stop_using_revoked_temporary_full_body() -> anyhow::Result<()> {
    subagents_inherit_full_mode_without_parent_approvals(true, Some("build")).await
}

#[tokio::test]
async fn a_running_background_process_does_not_hold_the_write_lock() -> anyhow::Result<()> {
    run_test(
        "a_running_background_process_does_not_hold_the_write_lock",
        a_running_background_process_does_not_hold_the_write_lock_body(),
    )
    .await
}

async fn a_running_background_process_does_not_hold_the_write_lock_body() -> anyhow::Result<()> {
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
    let daemon = TempDaemon::spawn(
        eixd::run(config, socket.clone(), dir.join("data")),
        socket.clone(),
    );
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
    run_test(
        "memory_tool_persists_across_sessions",
        memory_tool_persists_across_sessions_body(),
    )
    .await
}

async fn memory_tool_persists_across_sessions_body() -> anyhow::Result<()> {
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
    let daemon = TempDaemon::spawn(
        eixd::run(config, socket.clone(), dir.join("data")),
        socket.clone(),
    );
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

/// A parent searches for agent tools, spawns a child, lists agents, then
/// follows up on the same child; the child answers each turn.
async fn followup_provider(listener: TcpListener, bodies: Arc<Mutex<Vec<String>>>) {
    loop {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        let bodies = Arc::clone(&bodies);
        tokio::spawn(async move {
            let Some(body) = read_http_body(&mut socket).await else {
                return;
            };
            let value: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
            bodies.lock().await.push(body);

            let has_user = |needle: &str| {
                value["messages"].as_array().is_some_and(|messages| {
                    messages.iter().any(|message| {
                        message["role"] == "user"
                            && message["content"]
                                .as_str()
                                .is_some_and(|text| text.contains(needle))
                    })
                })
            };
            let latest_agents = || -> Option<String> {
                value["messages"]
                    .as_array()?
                    .iter()
                    .rev()
                    .find_map(|message| {
                        if message["role"] != "tool" {
                            return None;
                        }
                        let parsed: Value =
                            serde_json::from_str(message["content"].as_str()?).ok()?;
                        parsed["agents"][0]["agent_id"].as_str().map(str::to_string)
                    })
            };
            let events = if has_user("child two") {
                final_text("child two answer")
            } else if has_user("child work") {
                final_text("child one answer")
            } else if used_tool(&value, "followup_task") {
                final_text("parent done")
            } else if used_tool(&value, "list_agents") {
                let id = latest_agents().expect("list_agents result carries an id");
                tool_call_event(
                    json!({"target": id, "message": "child two"}),
                    "followup_task",
                    "call_follow",
                )
            } else if used_tool(&value, "spawn_agent") {
                tool_call_event(json!({}), "list_agents", "call_list")
            } else if used_tool(&value, "tool_search") {
                tool_call_event(
                    json!({"message": "child work", "task_name": "scout"}),
                    "spawn_agent",
                    "call_spawn",
                )
            } else {
                tool_call_event(
                    json!({"query": "spawn a sub-agent"}),
                    "tool_search",
                    "call_search",
                )
            };
            write_sse(&mut socket, &events).await;
        });
    }
}

#[tokio::test]
async fn list_agents_and_followup_task_continue_an_idle_child() -> anyhow::Result<()> {
    run_test(
        "list_agents_and_followup_task_continue_an_idle_child",
        list_agents_and_followup_task_continue_an_idle_child_body(),
    )
    .await
}

async fn list_agents_and_followup_task_continue_an_idle_child_body() -> anyhow::Result<()> {
    let dir = temp_dir("followup-task");
    std::fs::create_dir_all(&dir)?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let mock = tokio::spawn(followup_provider(listener, Arc::clone(&bodies)));
    let mut config = Config::default();
    config.default_provider_mut().base_url = format!("http://{addr}/v1");
    config.default_provider_mut().model = "mock-agent".into();
    config.default_provider_mut().api_key = None;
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
        .request("session.create", json!({"name": "parent", "cwd": dir}))
        .await?;
    let parent = created.session.id;
    client
        .request::<SubmitResult>(
            "prompt.submit",
            json!({"session_id": parent, "text": "delegate and follow up"}),
        )
        .await?;
    let finished = tokio::time::timeout(
        Duration::from_secs(20),
        wait_for_turn_completed(&mut client, &parent),
    )
    .await??;
    assert!(finished["error"].is_null(), "{finished}");

    let attached: AttachResult = client
        .request("session.attach", json!({"session_id": parent}))
        .await?;
    let result_of = |tool: &str| {
        attached
            .events
            .iter()
            .find(|event| event.kind == EventKind::ToolResult && event.payload["tool"] == tool)
            .unwrap_or_else(|| panic!("transcript has a {tool} result"))
    };
    let listed = result_of("list_agents");
    assert_eq!(listed.payload["ok"], true, "{:?}", listed.payload);
    assert!(
        listed.payload["output"]
            .as_str()
            .is_some_and(|output| output.contains("\"agents\"")),
        "{:?}",
        listed.payload
    );
    let followed = result_of("followup_task");
    assert_eq!(followed.payload["ok"], true, "{:?}", followed.payload);
    assert!(
        followed.payload["output"]
            .as_str()
            .is_some_and(|output| output.contains("child two answer")),
        "{:?}",
        followed.payload
    );

    let list: eix_core::SessionList = client.request("session.list", Value::Null).await?;
    let child = list
        .sessions
        .iter()
        .find(|session| session.parent_id.as_deref() == Some(parent.as_str()))
        .expect("child session exists");
    assert_eq!(child.status, eix_core::SessionStatus::Idle);

    let bodies = bodies.lock().await;
    assert!(
        bodies
            .iter()
            .any(|body| body.contains("child one answer") && body.contains("child two")),
        "the follow-up must reuse the child's history"
    );

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

/// Finds `new_context` through `tool_search`, asks for it, then reports what
/// the next turn's provider request could see.
async fn new_context_provider(listener: TcpListener) {
    loop {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        tokio::spawn(async move {
            let Some(body) = read_http_body(&mut socket).await else {
                return;
            };
            let value: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
            let text = last_user_text(&value);
            let events = if text == "first task" {
                if used_tool(&value, "context") {
                    final_text("first done")
                } else if has_tool(&value, "context") {
                    tool_call_event(json!({"action": "new"}), "context", "call_context")
                } else {
                    tool_call_event(
                        json!({"query": "start a new context window"}),
                        "tool_search",
                        "call_search",
                    )
                }
            } else if text == "second task" {
                let leaked = value["messages"].as_array().is_some_and(|messages| {
                    messages.iter().any(|message| {
                        (message["role"] == "tool"
                            || message["tool_calls"]
                                .as_array()
                                .is_some_and(|calls| !calls.is_empty()))
                            || (message["role"] == "user"
                                && message["content"]
                                    .as_str()
                                    .is_some_and(|text| text.contains("first task")))
                    })
                });
                final_text(if leaked { "leaked" } else { "clean" })
            } else {
                final_text("unexpected prompt")
            };
            write_sse(&mut socket, &events).await;
        });
    }
}

#[tokio::test]
async fn new_context_starts_the_next_turn_without_old_history() -> anyhow::Result<()> {
    run_test(
        "new_context_starts_the_next_turn_without_old_history",
        new_context_starts_the_next_turn_without_old_history_body(),
    )
    .await
}

async fn new_context_starts_the_next_turn_without_old_history_body() -> anyhow::Result<()> {
    let dir = temp_dir("new-context");
    std::fs::create_dir_all(&dir)?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mock = tokio::spawn(new_context_provider(listener));
    let mut config = Config::default();
    config.default_provider_mut().base_url = format!("http://{addr}/v1");
    config.default_provider_mut().model = "mock-agent".into();
    config.default_provider_mut().api_key = None;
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
        .request("session.create", json!({"name": "fresh", "cwd": dir}))
        .await?;
    let session = created.session.id;
    client
        .request::<SubmitResult>(
            "prompt.submit",
            json!({"session_id": session, "text": "first task"}),
        )
        .await?;
    let first = tokio::time::timeout(
        Duration::from_secs(20),
        wait_for_turn_completed(&mut client, &session),
    )
    .await??;
    assert!(first["error"].is_null(), "{first}");

    client
        .request::<SubmitResult>(
            "prompt.submit",
            json!({"session_id": session, "text": "second task"}),
        )
        .await?;
    let second = tokio::time::timeout(
        Duration::from_secs(20),
        wait_for_turn_completed(&mut client, &session),
    )
    .await??;
    assert!(second["error"].is_null(), "{second}");

    let attached: AttachResult = client
        .request("session.attach", json!({"session_id": session}))
        .await?;
    let cleared = attached
        .events
        .iter()
        .filter(|event| event.kind == EventKind::ContextCleared)
        .count();
    assert_eq!(cleared, 1, "exactly one boundary was written");
    // The transcript keeps the cleared history; only the provider sees a gap.
    assert!(user_texts(&attached).contains(&"first task".to_string()));
    assert!(user_texts(&attached).contains(&"second task".to_string()));
    let answer = attached
        .events
        .iter()
        .rev()
        .find(|event| event.kind == EventKind::AssistantMessage)
        .and_then(|event| event.payload["text"].as_str())
        .unwrap_or_default();
    assert_eq!(answer, "clean", "the next turn kept old history");

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}
