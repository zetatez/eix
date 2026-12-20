use super::*;

/// There is no fixed round cap: the model keeps going past the old 64-round
/// limit and ends the turn by returning a normal answer.
#[tokio::test]
async fn daemon_has_no_fixed_tool_round_cap() -> anyhow::Result<()> {
    run_test(
        "daemon_has_no_fixed_tool_round_cap",
        daemon_has_no_fixed_tool_round_cap_body(),
    )
    .await
}

async fn daemon_has_no_fixed_tool_round_cap_body() -> anyhow::Result<()> {
    let dir = temp_dir("unlimited");
    std::fs::create_dir_all(&dir)?;
    const ROUNDS: usize = 70;
    for round in 0..ROUNDS {
        std::fs::create_dir_all(dir.join(format!("d{round}")))?;
    }

    let bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mock = tokio::spawn(progressing_tool_provider(
        listener,
        Arc::clone(&bodies),
        ROUNDS,
    ));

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
        .request("session.create", json!({"name": "unlimited", "cwd": dir}))
        .await?;
    let session_id = created.session.id.clone();
    let submitted: SubmitResult = client
        .request(
            "prompt.submit",
            json!({"session_id": session_id, "text": "list every directory"}),
        )
        .await?;

    let completed = loop {
        let notification = client.next_notification().await?;
        if notification.method == "turn.completed"
            && notification.params["session_id"] == session_id.as_str()
            && notification.params["turn_id"] == submitted.turn_id.as_str()
        {
            break notification.params.clone();
        }
    };

    assert!(
        completed["error"].is_null(),
        "unexpected error: {}",
        completed["error"]
    );
    // One request per tool round plus the final answer request.
    assert_eq!(bodies.lock().await.len(), ROUNDS + 1);

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

/// A model that keeps sending the same tool call is pushed by the read-only
/// pressure notices, and the turn still ends when the model answers: there is
/// deliberately no hard stop on the daemon side.
#[tokio::test]
async fn daemon_stops_a_repeating_tool_batch() -> anyhow::Result<()> {
    run_test(
        "daemon_stops_a_repeating_tool_batch",
        daemon_stops_a_repeating_tool_batch_body(),
    )
    .await
}

async fn daemon_stops_a_repeating_tool_batch_body() -> anyhow::Result<()> {
    let dir = temp_dir("doomloop");
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join("notes.txt"), "unchanged\n")?;

    // `PRESSURE_CALLS_1` (6) trips the first notice and `PRESSURE_CALLS_2`
    // (12) the second, so twelve identical reads cover both steps.
    const ROUNDS: usize = 12;
    let bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mock = tokio::spawn(repeating_tool_provider(
        listener,
        Arc::clone(&bodies),
        ROUNDS,
    ));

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
        .request("session.create", json!({"name": "doomloop", "cwd": dir}))
        .await?;
    let session_id = created.session.id.clone();
    let submitted: SubmitResult = client
        .request(
            "prompt.submit",
            json!({"session_id": session_id, "text": "read the notes"}),
        )
        .await?;

    let completed = loop {
        let notification = client.next_notification().await?;
        if notification.method == "turn.completed"
            && notification.params["session_id"] == session_id.as_str()
            && notification.params["turn_id"] == submitted.turn_id.as_str()
        {
            break notification.params.clone();
        }
    };

    assert!(
        completed["error"].is_null(),
        "repeating reads must not end the turn with an error: {}",
        completed["error"]
    );
    let bodies = bodies.lock().await;
    // One request per tool round plus the final answer request.
    assert_eq!(bodies.len(), ROUNDS + 1);
    // The notice rides the request after the read that earned it. Identical
    // calls escalate on the repeat signal before the call count: three in a row
    // already trips level 1, so it lands in the fourth request.
    assert!(
        bodies[3].contains("read-only calls over"),
        "third identical read did not warn: {}",
        bodies[3]
    );
    assert!(
        bodies[3].contains("Doom loop"),
        "identical calls should say so: {}",
        bodies[3]
    );
    assert!(
        bodies[6].contains("Inspection pressure"),
        "six identical reads did not escalate: {}",
        bodies[6]
    );

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn daemon_reminds_a_model_that_keeps_rereading_the_same_file() -> anyhow::Result<()> {
    run_test(
        "daemon_reminds_a_model_that_keeps_rereading_the_same_file",
        daemon_reminds_a_model_that_keeps_rereading_the_same_file_body(),
    )
    .await
}

async fn daemon_reminds_a_model_that_keeps_rereading_the_same_file_body() -> anyhow::Result<()> {
    let dir = temp_dir("reread");
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join("notes.txt"), "1\n2\n3\n4\n5\n6\n")?;

    const ROUNDS: usize = 6;
    let bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mock = tokio::spawn(rereading_tool_provider(
        listener,
        Arc::clone(&bodies),
        ROUNDS,
    ));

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
        .request("session.create", json!({"name": "reread", "cwd": dir}))
        .await?;
    let session_id = created.session.id.clone();
    let submitted: SubmitResult = client
        .request(
            "prompt.submit",
            json!({"session_id": session_id, "text": "edit the notes"}),
        )
        .await?;

    let completed = loop {
        let notification = client.next_notification().await?;
        if notification.method == "turn.completed"
            && notification.params["session_id"] == session_id.as_str()
            && notification.params["turn_id"] == submitted.turn_id.as_str()
        {
            break notification.params.clone();
        }
    };

    assert!(
        completed["error"].is_null(),
        "unexpected error: {}",
        completed["error"]
    );
    let bodies = bodies.lock().await;
    assert_eq!(bodies.len(), ROUNDS + 1);
    // Read-only pressure starts at `PRESSURE_CALLS_1` read-only calls, so the
    // fourth read is still silent: inspection only becomes suspicious once the
    // turn keeps reading without editing. "read-only calls over" is the wording
    // of the notice itself; the base system prompt only ever says "read-only
    // calls without an edit".
    assert!(
        !bodies[3].contains("read-only calls over"),
        "warned before the threshold: {}",
        bodies[3],
    );
    // The sixth read trips level 1, and the notice rides the request that
    // follows it.
    assert!(
        bodies[ROUNDS].contains("read-only calls over"),
        "sixth read did not warn: {}",
        bodies[ROUNDS],
    );
    assert!(bodies[ROUNDS].contains("notes.txt"), "{}", bodies[ROUNDS]);

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn context_info_reports_the_token_ledger() -> anyhow::Result<()> {
    run_test(
        "context_info_reports_the_token_ledger",
        context_info_reports_the_token_ledger_body(),
    )
    .await
}

async fn context_info_reports_the_token_ledger_body() -> anyhow::Result<()> {
    let dir = temp_dir("context-info");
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
        .request("session.create", json!({"name": "context", "cwd": dir}))
        .await?;
    let session_id = created.session.id.clone();

    client
        .request::<SubmitResult>(
            "prompt.submit",
            json!({"session_id": session_id, "text": "first question"}),
        )
        .await?;
    wait_turn(&mut client).await?;

    let info: eix_core::ContextLedgerResult = client
        .request("context.info", json!({"session_id": session_id}))
        .await?;
    assert!(info.total_tokens > 0);
    assert!(info.budget_tokens > 0);
    assert!(!info.sectors.is_empty());
    assert!(info.entries.iter().any(|entry| entry.kind == "user"));

    // An idle poll returns the same ledger; the daemon reuses its cached
    // answer while the inputs are unchanged.
    let again: eix_core::ContextLedgerResult = client
        .request("context.info", json!({"session_id": session_id}))
        .await?;
    assert_eq!(again, info);

    // `session.goal` changes the ledger without appending an event, so the
    // next poll must rebuild instead of serving the cached answer.
    client
        .request::<eix_core::GoalResult>(
            "session.goal",
            json!({"session_id": session_id, "text": "ship the release"}),
        )
        .await?;
    let with_goal: eix_core::ContextLedgerResult = client
        .request("context.info", json!({"session_id": session_id}))
        .await?;
    assert!(
        with_goal.entries.iter().any(|entry| entry.id == "goal"),
        "the goal must appear in the ledger: {:?}",
        with_goal.entries
    );
    assert_ne!(with_goal, info);

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn context_clear_starts_a_fresh_context() -> anyhow::Result<()> {
    run_test(
        "context_clear_starts_a_fresh_context",
        context_clear_starts_a_fresh_context_body(),
    )
    .await
}

async fn context_clear_starts_a_fresh_context_body() -> anyhow::Result<()> {
    let dir = temp_dir("clear");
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
        .request("session.create", json!({"name": "clear", "cwd": dir}))
        .await?;
    let session_id = created.session.id.clone();

    // A workspace memory file is part of the context `/clear` promises to drop.
    let memory = eixd::memory::MemoryStore::new(dir.join("data").join("memory"));
    let memory_path = memory.path_for(&dir).await;
    std::fs::create_dir_all(memory_path.parent().unwrap())?;
    std::fs::write(&memory_path, "remember this")?;

    client
        .request::<SubmitResult>(
            "prompt.submit",
            json!({"session_id": session_id, "text": "first question"}),
        )
        .await?;
    wait_turn(&mut client).await?;

    let cleared: eix_core::ContextLedgerResult = client
        .request("context.clear", json!({"session_id": session_id}))
        .await?;
    assert!(
        !cleared
            .entries
            .iter()
            .any(|entry| entry.kind == "user" || entry.kind == "assistant"),
        "clear removes the conversation from the ledger: {:?}",
        cleared.entries
    );
    assert!(
        !memory_path.exists(),
        "clear removes the workspace memory file"
    );

    client
        .request::<SubmitResult>(
            "prompt.submit",
            json!({"session_id": session_id, "text": "second question"}),
        )
        .await?;
    wait_turn(&mut client).await?;

    let bodies = bodies.lock().await;
    let second: Value = serde_json::from_str(&bodies[1])?;
    let second_text = second["messages"].to_string();
    assert!(
        !second_text.contains("first question"),
        "the cleared prompt is not resent: {second_text}"
    );
    assert!(
        !second_text.contains("Hello from mock"),
        "the cleared answer is not resent: {second_text}"
    );
    assert!(second_text.contains("second question"));

    let attached: AttachResult = client
        .request("session.attach", json!({"session_id": session_id}))
        .await?;
    // Nothing from the previous conversation survives, not even a marker.
    assert!(!attached
        .events
        .iter()
        .any(|event| event.kind == EventKind::ContextCleared));
    assert!(!attached.events.iter().any(|event| {
        event.kind == EventKind::UserMessage && event.payload["text"] == "first question"
    }));

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn context_compact_can_generate_a_summary() -> anyhow::Result<()> {
    run_test(
        "context_compact_can_generate_a_summary",
        context_compact_can_generate_a_summary_body(),
    )
    .await
}

async fn context_compact_can_generate_a_summary_body() -> anyhow::Result<()> {
    let dir = temp_dir("compact");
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
        .request("session.create", json!({"name": "compact", "cwd": dir}))
        .await?;
    let session_id = created.session.id.clone();

    client
        .request::<SubmitResult>(
            "prompt.submit",
            json!({"session_id": session_id, "text": "long discussion"}),
        )
        .await?;
    wait_turn(&mut client).await?;

    // No from/to: compact everything that is still in the context. No summary:
    // ask the provider. The RPC only acknowledges the request; the summary is
    // appended when the background task finishes.
    let accepted: eix_core::ContextCompactResult = client
        .request(
            "context.compact",
            json!({
                "session_id": session_id,
                "generate": true,
            }),
        )
        .await?;
    assert!(accepted.accepted);
    // The summary is written by the model, so it streams to the client while it
    // is generated instead of appearing only when the block is stored.
    let mut streamed = String::new();
    let compacted = loop {
        let notification = client.next_notification().await?;
        match notification.method.as_str() {
            "context.compacting" => {
                assert_eq!(notification.params["session_id"], session_id);
                streamed.push_str(notification.params["delta"].as_str().unwrap_or_default());
            }
            "context.compacted" => break notification.params,
            _ => {}
        }
    };
    assert_eq!(
        streamed, "Hello from mock",
        "the whole summary reached the client before it was stored"
    );
    assert_eq!(compacted["session_id"], session_id);
    assert_eq!(compacted["auto"], false);

    client
        .request::<SubmitResult>(
            "prompt.submit",
            json!({"session_id": session_id, "text": "follow up"}),
        )
        .await?;
    wait_turn(&mut client).await?;

    let bodies = bodies.lock().await;
    // bodies[0] = main turn, bodies[1] = summarization, bodies[2] = follow up.
    let summary_request: Value = serde_json::from_str(&bodies[1])?;
    let summary_prompt = summary_request["messages"].to_string();
    // The summary follows the structured checkpoint format another agent can
    // resume from, not a free-form recap.
    assert!(
        summary_prompt.contains("## Work State") && summary_prompt.contains("## Next Move"),
        "the summary follows the checkpoint format: {summary_prompt}"
    );
    assert!(
        summary_prompt.contains("Do not include the <template> tags"),
        "the model is told not to echo the wrapper: {summary_prompt}"
    );
    let follow_up: Value = serde_json::from_str(&bodies[2])?;
    let text = follow_up["messages"].to_string();
    assert!(
        text.contains("Hello from mock"),
        "summary is in context: {text}"
    );
    assert!(text.contains("follow up"));
    assert!(
        !text.contains("long discussion"),
        "old turn was compacted: {text}"
    );

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn context_compact_is_accepted_while_a_turn_is_running() -> anyhow::Result<()> {
    run_test(
        "context_compact_is_accepted_while_a_turn_is_running",
        context_compact_is_accepted_while_a_turn_is_running_body(),
    )
    .await
}

async fn context_compact_is_accepted_while_a_turn_is_running_body() -> anyhow::Result<()> {
    let dir = temp_dir("compact-busy");
    std::fs::create_dir_all(&dir)?;

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let mock = tokio::spawn(mock_provider_delayed(
        listener,
        Arc::clone(&bodies),
        Duration::from_millis(500),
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
            json!({"name": "compact-busy", "cwd": dir}),
        )
        .await?;
    let session_id = created.session.id.clone();

    let submitted: SubmitResult = client
        .request(
            "prompt.submit",
            json!({"session_id": session_id, "text": "long discussion"}),
        )
        .await?;

    // The turn is still waiting on the provider. Compaction must accept the
    // request rather than returning `busy`; the summary runs in the
    // background.
    let accepted: eix_core::ContextCompactResult = client
        .request(
            "context.compact",
            json!({"session_id": session_id, "generate": true}),
        )
        .await?;
    assert!(accepted.accepted);

    let mut completed = false;
    let mut compacted = false;
    while !(completed && compacted) {
        let notification = client.next_notification().await?;
        match notification.method.as_str() {
            "turn.completed" => {
                assert_eq!(notification.params["turn_id"], submitted.turn_id);
                assert!(notification.params["error"].is_null());
                completed = true;
            }
            "context.compacted" => compacted = true,
            _ => {}
        }
    }

    // The point of accepting mid-turn is that the *next* request starts from
    // the summary: the compacted prompt must be gone from what the provider
    // sees, and the summary text must be there instead.
    client
        .request::<SubmitResult>(
            "prompt.submit",
            json!({"session_id": session_id, "text": "carry on"}),
        )
        .await?;
    wait_turn(&mut client).await?;
    let last = {
        let bodies = bodies.lock().await;
        bodies
            .iter()
            .rev()
            .find(|body| body.contains("carry on"))
            .cloned()
            .expect("the follow-up request reached the provider")
    };
    assert!(
        !last.contains("long discussion"),
        "the compacted prompt is still sent: {last}"
    );
    assert!(
        last.contains("Hello from mock"),
        "the summary did not replace the compacted range: {last}"
    );

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn session_cd_moves_the_workspace() -> anyhow::Result<()> {
    run_test(
        "session_cd_moves_the_workspace",
        session_cd_moves_the_workspace_body(),
    )
    .await
}

async fn session_cd_moves_the_workspace_body() -> anyhow::Result<()> {
    let dir = temp_dir("cd");
    std::fs::create_dir_all(dir.join("sub"))?;

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mock = tokio::spawn(mock_provider(listener, Arc::new(Mutex::new(Vec::new()))));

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
        .request("session.create", json!({"name": "cd", "cwd": dir}))
        .await?;
    let session_id = created.session.id.clone();

    let updated: SessionResult = client
        .request(
            "session.cd",
            json!({"session_id": session_id, "path": "sub"}),
        )
        .await?;
    let expected = dir.join("sub").canonicalize()?;
    assert_eq!(updated.session.cwd, expected);

    // An unnamed session keeps following the directory default, so an early
    // cd does not make auto-naming think the title was chosen by hand.
    let unnamed: SessionResult = client
        .request("session.create", json!({"cwd": dir}))
        .await?;
    let moved: SessionResult = client
        .request(
            "session.cd",
            json!({"session_id": unnamed.session.id, "path": "sub"}),
        )
        .await?;
    assert_eq!(moved.session.name, "sub");

    let code = client
        .request_error(
            "session.cd",
            json!({"session_id": session_id, "path": "missing-dir"}),
        )
        .await?;
    assert_eq!(code, "invalid_params");

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn models_agents_and_custom_commands_round_trip() -> anyhow::Result<()> {
    run_test(
        "models_agents_and_custom_commands_round_trip",
        models_agents_and_custom_commands_round_trip_body(),
    )
    .await
}

async fn models_agents_and_custom_commands_round_trip_body() -> anyhow::Result<()> {
    let dir = temp_dir("models-agents");
    std::fs::create_dir_all(dir.join(".eix/agents"))?;
    std::fs::create_dir_all(dir.join(".eix/commands"))?;
    std::fs::write(
        dir.join(".eix/agents/reviewer.md"),
        "---\ndescription: Review changes\nrole: both\n---\n\nFind bugs.\n",
    )?;
    std::fs::write(
        dir.join(".eix/commands/review.md"),
        "---\ndescription: Review a path\nagent: reviewer\n---\n\nReview $ARGUMENTS carefully.\n",
    )?;

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mock = tokio::spawn(mock_provider(listener, Arc::new(Mutex::new(Vec::new()))));

    let mut config = Config::default();
    config.default_provider_mut().base_url = format!("http://{addr}/v1");
    config.default_provider_mut().model = "mock-model".to_string();
    config.default_provider_mut().api_key = None;
    config.models = vec![ModelConfig {
        id: "mock/second".to_string(),
        name: Some("Second".to_string()),
        base_url: format!("http://{addr}/v1"),
        input_cost: Some(1.0),
        output_cost: Some(2.0),
        variants: vec!["high".to_string()],
        ..ModelConfig::default()
    }];
    config.providers.insert(
        "remote".to_string(),
        ProviderConfig {
            name: Some("Remote".to_string()),
            base_url: format!("http://{addr}/v1"),
            ..ProviderConfig::default()
        },
    );

    let socket = dir.join("eix.sock");
    let daemon = TempDaemon::spawn(
        eixd::run(config, socket.clone(), dir.join("data")),
        socket.clone(),
    );

    let mut client = connect(&socket).await?;
    let created: SessionResult = client
        .request("session.create", json!({"name": "catalog", "cwd": dir}))
        .await?;
    let session_id = created.session.id.clone();

    let models: eix_core::ModelListResult = client.request("model.list", Value::Null).await?;
    assert!(models.warnings.is_empty(), "{:?}", models.warnings);
    assert_eq!(models.models.len(), 6);
    assert_eq!(models.models[0].id, "mock-model");
    assert!(models.models[0].default);
    assert_eq!(models.models[1].id, "mock/second");
    assert_eq!(models.models[1].variants, vec!["high"]);
    // Both the default provider and the named provider expose the mock's
    // `/models` catalog, with provider-qualified selection ids.
    assert_eq!(models.models[2].id, "openai/mock-auto");
    assert_eq!(models.models[3].id, "openai/mock-other");
    assert_eq!(models.models[3].context_tokens, Some(12_345));
    assert_eq!(models.models[4].id, "remote/mock-auto");
    assert_eq!(models.models[4].provider, "Remote");
    assert_eq!(models.models[5].id, "remote/mock-other");
    assert_eq!(models.default_model, "mock-model");
    assert!(models
        .providers
        .iter()
        .any(|provider| provider.key == "openai"));

    // `model.use` changes the daemon fallback without touching the session or
    // the config; `default` restores the configured value.
    let switched: eix_core::ModelUseResult = client
        .request("model.use", json!({"model": "mock/second"}))
        .await?;
    assert_eq!(switched.model, "mock/second");
    let after_use: eix_core::ModelListResult = client.request("model.list", Value::Null).await?;
    assert_eq!(after_use.default_model, "mock/second");
    let restored: eix_core::ModelUseResult = client
        .request("model.use", json!({"model": "default"}))
        .await?;
    assert_eq!(restored.model, "mock-model");
    let unknown = client
        .request_error("model.use", json!({"model": "nope/missing"}))
        .await?;
    assert_eq!(unknown, "invalid_params");

    let pinned: SessionResult = client
        .request(
            "session.model",
            json!({"session_id": session_id, "model": "mock/second#high"}),
        )
        .await?;
    assert_eq!(pinned.session.model.as_deref(), Some("mock/second#high"));
    let cleared: SessionResult = client
        .request(
            "session.model",
            json!({"session_id": session_id, "model": null}),
        )
        .await?;
    assert!(cleared.session.model.is_none());

    let agents: eix_core::AgentListResult = client
        .request("agent.list", json!({"session_id": session_id}))
        .await?;
    assert!(agents
        .agents
        .iter()
        .all(|agent| agent.name != "build" && agent.name != "plan"));
    let reviewer = agents
        .agents
        .iter()
        .find(|agent| agent.name == "reviewer")
        .expect("reviewer agent");
    assert_eq!(reviewer.role, AgentRole::Both);
    assert_eq!(reviewer.prompt, "Find bugs.");

    let selected: SessionResult = client
        .request(
            "session.agent",
            json!({"session_id": session_id, "agent": "reviewer"}),
        )
        .await?;
    assert_eq!(selected.session.agent.as_deref(), Some("reviewer"));

    // Mode is independent of the selected agent.
    let planned: SessionResult = client
        .request(
            "session.mode",
            json!({"session_id": session_id, "mode": "plan"}),
        )
        .await?;
    assert_eq!(planned.session.mode, SessionMode::Plan);
    assert_eq!(planned.session.agent.as_deref(), Some("reviewer"));
    let automated: SessionResult = client
        .request(
            "session.mode",
            json!({"session_id": session_id, "mode": "auto"}),
        )
        .await?;
    assert_eq!(automated.session.mode, SessionMode::Auto);

    let code = client
        .request_error(
            "session.agent",
            json!({"session_id": session_id, "agent": "missing"}),
        )
        .await?;
    assert_eq!(code, "invalid_params");

    let commands = eix_core::load_commands(&dir, &eix_core::CompatConfig::default());
    let review = commands
        .iter()
        .find(|command| command.name == "review")
        .expect("review command");
    assert_eq!(review.agent.as_deref(), Some("reviewer"));
    assert_eq!(
        eix_core::expand_command(&review.template, "src/lib.rs"),
        "Review src/lib.rs carefully."
    );

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn stored_api_key_authorizes_provider_requests() -> anyhow::Result<()> {
    run_test(
        "stored_api_key_authorizes_provider_requests",
        stored_api_key_authorizes_provider_requests_body(),
    )
    .await
}

async fn stored_api_key_authorizes_provider_requests_body() -> anyhow::Result<()> {
    let dir = temp_dir("auth-store");
    std::fs::create_dir_all(&dir)?;

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let headers = Arc::new(Mutex::new(Vec::new()));
    let mock = tokio::spawn(header_capturing_provider(listener, Arc::clone(&headers)));

    let mut config = Config::default();
    config.default_provider_mut().base_url = format!("http://{addr}/v1");
    config.default_provider_mut().model = "mock-model".into();
    config.default_provider_mut().api_key = None;
    config.default_provider_mut().api_key_env = String::new();

    // Written before the daemon starts; `eix auth login` uses the same path.
    let data = dir.join("data");
    eixd::auth::Store::under_data_dir(&data).save_api_key("openai", "sk-from-store")?;

    let socket = dir.join("eix.sock");
    let daemon = TempDaemon::spawn(eixd::run(config, socket.clone(), data), socket.clone());
    let mut client = connect(&socket).await?;
    let created: SessionResult = client
        .request("session.create", json!({"name": "auth", "cwd": dir}))
        .await?;
    let _: SubmitResult = client
        .request(
            "prompt.submit",
            json!({"session_id": created.session.id, "text": "hi"}),
        )
        .await?;
    assert_eq!(wait_turn(&mut client).await?, "ok");

    let captured = headers.lock().await;
    assert_eq!(captured.len(), 1, "{captured:?}");
    assert!(
        captured[0]
            .to_ascii_lowercase()
            .contains("authorization: bearer sk-from-store"),
        "{}",
        captured[0]
    );
    drop(captured);

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}
