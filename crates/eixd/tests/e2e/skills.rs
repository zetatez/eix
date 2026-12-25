use super::*;

#[tokio::test]
async fn skills_are_listed_in_the_prompt_and_loadable_with_use_skill() -> anyhow::Result<()> {
    run_test(
        "skills_are_listed_in_the_prompt_and_loadable_with_use_skill",
        skills_are_listed_in_the_prompt_and_loadable_with_use_skill_body(),
    )
    .await
}

async fn skills_are_listed_in_the_prompt_and_loadable_with_use_skill_body() -> anyhow::Result<()> {
    let dir = temp_dir("skills");
    std::fs::create_dir_all(dir.join(".eix/skills/deploy"))?;
    std::fs::write(
        dir.join(".eix/skills/deploy/SKILL.md"),
        "---\ndescription: deploy checklist\n---\nRun the deploy checklist before shipping.\n",
    )?;
    std::fs::create_dir_all(dir.join(".claude/skills/audit"))?;
    std::fs::write(
        dir.join(".claude/skills/audit/SKILL.md"),
        "---\ndescription: Claude-compatible audit\nallowed-tools: exec_command\n---\nAudit the workspace.\n",
    )?;

    let bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mock = tokio::spawn(skill_provider(listener, Arc::clone(&bodies)));

    let mut config = Config::default();
    config.default_provider_mut().base_url = format!("http://{addr}/v1");
    config.default_provider_mut().model = "mock-model".to_string();
    config.default_provider_mut().api_key = None;
    config.provider_runtime.timeout_secs = 30;
    config.context.instructions_files = Vec::new();
    config.context.workspace_summary = false;
    config.compations.claude_code = true;

    let socket = dir.join("eix.sock");
    let daemon = TempDaemon::spawn(
        eixd::run(config, socket.clone(), dir.join("data")),
        socket.clone(),
    );
    let mut client = connect(&socket).await?;
    let created: SessionResult = client
        .request("session.create", json!({"name": "skills", "cwd": dir}))
        .await?;
    let submitted: SubmitResult = client
        .request(
            "prompt.submit",
            json!({"session_id": created.session.id, "text": "deploy please"}),
        )
        .await?;
    let mut text = String::new();
    loop {
        let notification = client.next_notification().await?;
        match notification.method.as_str() {
            "message.delta" => {
                text.push_str(notification.params["delta"].as_str().unwrap_or_default())
            }
            "turn.completed"
                if notification.params["session_id"] == created.session.id.as_str()
                    && notification.params["turn_id"] == submitted.turn_id.as_str() =>
            {
                break;
            }
            _ => {}
        }
    }
    assert_eq!(text, "used skill");
    let bodies = bodies.lock().await;
    assert!(bodies.len() >= 2);
    assert!(bodies[0].contains("<available_skills>"));
    assert!(bodies[0].contains("- deploy"), "{}", bodies[0]);
    assert!(bodies[0].contains("- audit"));
    assert!(
        !bodies[0].contains("<allowed_tools>"),
        "tool grants belong to the use_skill result, not the catalog"
    );
    assert!(bodies[1].contains("Run the deploy checklist before shipping."));
    assert!(bodies[1].contains("# skill: deploy"));

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn skills_expand_arguments_and_enforce_allowed_tools() -> anyhow::Result<()> {
    run_test(
        "skills_expand_arguments_and_enforce_allowed_tools",
        skills_expand_arguments_and_enforce_allowed_tools_body(),
    )
    .await
}

async fn skills_expand_arguments_and_enforce_allowed_tools_body() -> anyhow::Result<()> {
    let dir = temp_dir("skill-guard");
    std::fs::create_dir_all(dir.join(".eix/skills/locked"))?;
    std::fs::write(
        dir.join(".eix/skills/locked/SKILL.md"),
        "---\ndescription: locked workflow\nallowed-tools: exec_command\n---\nDo $ARGUMENTS ($1 / $2).\n",
    )?;

    let bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mock = tokio::spawn(skill_guard_provider(listener, Arc::clone(&bodies)));

    let mut config = Config::default();
    config.default_provider_mut().base_url = format!("http://{addr}/v1");
    config.default_provider_mut().model = "mock-model".to_string();
    config.default_provider_mut().api_key = None;
    config.provider_runtime.timeout_secs = 30;
    config.context.instructions_files = Vec::new();
    config.context.workspace_summary = false;

    let socket = dir.join("eix.sock");
    let daemon = TempDaemon::spawn(
        eixd::run(config, socket.clone(), dir.join("data")),
        socket.clone(),
    );
    let mut client = connect(&socket).await?;
    let created: SessionResult = client
        .request("session.create", json!({"name": "guard", "cwd": dir}))
        .await?;
    let submitted: SubmitResult = client
        .request(
            "prompt.submit",
            json!({"session_id": created.session.id, "text": "run the locked workflow"}),
        )
        .await?;
    loop {
        let notification = client.next_notification().await?;
        if notification.method == "turn.completed"
            && notification.params["session_id"] == created.session.id.as_str()
            && notification.params["turn_id"] == submitted.turn_id.as_str()
        {
            break;
        }
    }

    let attached: AttachResult = client
        .request("session.attach", json!({"session_id": created.session.id}))
        .await?;
    let results: Vec<_> = attached
        .events
        .iter()
        .filter(|event| event.kind == EventKind::ToolResult)
        .collect();
    let skill = results
        .iter()
        .find(|event| event.payload["tool"] == "use_skill")
        .expect("use_skill result");
    let output = skill.payload["output"].as_str().unwrap_or_default();
    assert!(output.contains("Do alpha beta (alpha / beta)."), "{output}");
    assert!(output.contains("Allowed tools"), "{output}");
    let write = results
        .iter()
        .find(|event| event.payload["tool"] == "apply_patch")
        .expect("blocked patch result");
    assert_eq!(write.payload["ok"], false);
    assert_eq!(write.payload["denied"], true);
    assert!(
        write.payload["output"]
            .as_str()
            .unwrap_or_default()
            .contains("does not allow"),
        "{}",
        write.payload["output"]
    );
    assert!(!dir.join("x.txt").exists(), "the write must not run");

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn update_plan_tool_updates_the_session_task_list() -> anyhow::Result<()> {
    run_test(
        "update_plan_tool_updates_the_session_task_list",
        update_plan_tool_updates_the_session_task_list_body(),
    )
    .await
}

async fn update_plan_tool_updates_the_session_task_list_body() -> anyhow::Result<()> {
    let dir = temp_dir("todos");
    std::fs::create_dir_all(&dir)?;
    let bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mock = tokio::spawn(plan_provider(listener, Arc::clone(&bodies)));

    let mut config = Config::default();
    config.default_provider_mut().base_url = format!("http://{addr}/v1");
    config.default_provider_mut().model = "mock-model".to_string();
    config.default_provider_mut().api_key = None;
    config.provider_runtime.timeout_secs = 30;
    config.context.instructions_files = Vec::new();
    config.context.workspace_summary = false;

    let socket = dir.join("eix.sock");
    let daemon = TempDaemon::spawn(
        eixd::run(config, socket.clone(), dir.join("data")),
        socket.clone(),
    );
    let mut client = connect(&socket).await?;
    let created: SessionResult = client
        .request("session.create", json!({"name": "todos", "cwd": dir}))
        .await?;
    let session_id = created.session.id.clone();
    let submitted: SubmitResult = client
        .request(
            "prompt.submit",
            json!({"session_id": session_id, "text": "plan the work"}),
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

    let todos: eix_core::TodoList = client
        .request("session.todos", json!({"session_id": session_id}))
        .await?;
    assert_eq!(todos.items.len(), 2);
    assert_eq!(todos.items[0].content, "inspect the code");
    assert_eq!(todos.items[0].status, "completed");
    assert_eq!(todos.items[1].status, "in_progress");
    // A plan update is not a denial: transcripts must not mark it as one.
    let attached: AttachResult = client
        .request("session.attach", json!({"session_id": session_id}))
        .await?;
    let plan_result = attached
        .events
        .iter()
        .find(|event| event.kind == EventKind::ToolResult && event.payload["tool"] == "update_plan")
        .expect("update_plan result");
    assert_eq!(plan_result.payload["ok"], true);
    assert_eq!(plan_result.payload["denied"], false);
    let bodies = bodies.lock().await;
    assert!(bodies[0].contains("\"name\":\"update_plan\""));
    assert!(bodies[1].contains("[>] write the fix"));

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn a_summary_that_does_not_shrink_history_falls_back_to_a_rollover() -> anyhow::Result<()> {
    run_test(
        "a_summary_that_does_not_shrink_history_falls_back_to_a_rollover",
        a_summary_that_does_not_shrink_history_falls_back_to_a_rollover_body(),
    )
    .await
}

async fn a_summary_that_does_not_shrink_history_falls_back_to_a_rollover_body() -> anyhow::Result<()>
{
    let dir = temp_dir("no-shrink");
    std::fs::create_dir_all(&dir)?;

    let bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mock = tokio::spawn(verbose_summary_provider(listener, Arc::clone(&bodies)));

    let mut config = Config::default();
    config.default_provider_mut().base_url = format!("http://{addr}/v1");
    config.default_provider_mut().model = "mock-verbose".to_string();
    config.default_provider_mut().api_key = None;
    config.provider_runtime.timeout_secs = 30;
    config.context.instructions_files = Vec::new();
    config.context.workspace_summary = false;
    // Below the budget, so trimming keeps the history intact, but far enough
    // over the threshold that compaction is attempted on every round.
    config.context.budget_tokens = 8_000;
    config.context.auto_compact_threshold = 0.5;

    let socket = dir.join("eix.sock");
    let daemon = TempDaemon::spawn(
        eixd::run(config, socket.clone(), dir.join("data")),
        socket.clone(),
    );
    let mut client = connect(&socket).await?;
    let created: SessionResult = client
        .request("session.create", json!({"name": "no-shrink", "cwd": dir}))
        .await?;
    let session_id = created.session.id.clone();

    let padding = "build the thing carefully ".repeat(120);
    // The summary runs beside the turn, so `context.compacted` can land before
    // that turn's `turn.completed` or after it. Record it either way: a
    // compaction that already arrived is never sent twice, so waiting for it
    // again below would hang.
    let mut compacted = None;
    for text in [padding.clone(), padding.clone(), padding] {
        let submitted: SubmitResult = client
            .request(
                "prompt.submit",
                json!({"session_id": session_id, "text": text}),
            )
            .await?;
        loop {
            let notification = client.next_notification().await?;
            if notification.method == "context.compacted" {
                compacted = Some(notification.params);
                continue;
            }
            if notification.method == "turn.completed"
                && notification.params["turn_id"] == submitted.turn_id.as_str()
            {
                assert!(notification.params["error"].is_null());
                break;
            }
        }
    }

    // The summary may still be running after the last `turn.completed`.
    while compacted.is_none() {
        let notification = client.next_notification().await?;
        if notification.method == "context.compacted" {
            compacted = Some(notification.params);
        }
    }
    let compacted = compacted.expect("rollover compaction notification");
    assert_eq!(compacted["auto"], true);

    let attached: AttachResult = client
        .request("session.attach", json!({"session_id": session_id}))
        .await?;
    // A summary that is as large as the history it replaces would never free
    // room. Instead of committing it (or retrying forever), the daemon keeps
    // the segment out of the provider context with a deterministic rollover
    // note; the full text stays in the event log.
    let event = attached
        .events
        .iter()
        .find(|event| event.kind == EventKind::ContextCompacted)
        .expect("rollover compaction event");
    let summary_text = event.payload["summary"].as_str().expect("summary");
    assert!(
        summary_text.contains("could not shrink the history enough"),
        "{summary_text}"
    );
    let bodies = bodies.lock().await;
    assert!(
        bodies
            .iter()
            .any(|body| body.contains("Summarize the conversation")),
        "the summary was never requested"
    );

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn rolling_compaction_sends_only_the_delta_and_previous_summary() -> anyhow::Result<()> {
    run_test(
        "rolling_compaction_sends_only_the_delta_and_previous_summary",
        rolling_compaction_sends_only_the_delta_and_previous_summary_body(),
    )
    .await
}

async fn rolling_compaction_sends_only_the_delta_and_previous_summary_body() -> anyhow::Result<()> {
    let dir = temp_dir("incremental-compact");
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
    config.context.instructions_files = Vec::new();
    config.context.workspace_summary = false;
    config.context.budget_tokens = 100_000;
    // Every round is over the threshold, so the second compaction runs as soon
    // as a summarizable turn exists.
    config.context.auto_compact_threshold = 0.0001;

    let socket = dir.join("eix.sock");
    let daemon = TempDaemon::spawn(
        eixd::run(config, socket.clone(), dir.join("data")),
        socket.clone(),
    );
    let mut client = connect(&socket).await?;
    let created: SessionResult = client
        .request("session.create", json!({"name": "incremental", "cwd": dir}))
        .await?;
    let session_id = created.session.id.clone();

    client
        .request::<SubmitResult>(
            "prompt.submit",
            json!({"session_id": session_id, "text": "alpha original"}),
        )
        .await?;
    wait_turn(&mut client).await?;

    // Establish a baseline summary manually. Rolling auto-compaction should
    // build on it instead of replaying this history again.
    let accepted: eix_core::ContextCompactResult = client
        .request(
            "context.compact",
            json!({"session_id": session_id, "generate": true}),
        )
        .await?;
    assert!(accepted.accepted);
    let manual = wait_notification(&mut client, "context.compacted").await?;
    assert_eq!(manual["auto"], false);

    // Beta alone has no older turn to fold.
    client
        .request::<SubmitResult>(
            "prompt.submit",
            json!({"session_id": session_id, "text": "beta delta"}),
        )
        .await?;
    wait_turn(&mut client).await?;

    // Gamma gives the automatic path an older turn. Collect the compaction
    // notification even when it lands before `turn.completed`.
    let submitted: SubmitResult = client
        .request(
            "prompt.submit",
            json!({"session_id": session_id, "text": "gamma delta"}),
        )
        .await?;
    let mut compacted = None;
    loop {
        let notification = client.next_notification().await?;
        if notification.method == "context.compacted" {
            compacted = Some(notification.params.clone());
        }
        if notification.method == "turn.completed"
            && notification.params["turn_id"] == submitted.turn_id.as_str()
        {
            assert!(notification.params["error"].is_null());
            break;
        }
    }
    while compacted.is_none() {
        let notification = client.next_notification().await?;
        if notification.method == "context.compacted" {
            compacted = Some(notification.params);
        }
    }
    let compacted = compacted.expect("auto compaction notification");
    assert_eq!(compacted["auto"], true);

    let bodies = bodies.lock().await;
    let parsed: Vec<Value> = bodies
        .iter()
        .map(|body| serde_json::from_str(body))
        .collect::<Result<_, _>>()?;
    let incremental = parsed
        .iter()
        .find(|body| {
            body["messages"]
                .to_string()
                .contains("Previous rolling summary")
        })
        .expect("incremental summary request");
    let messages = incremental["messages"].as_array().expect("messages");
    let text = incremental["messages"].to_string();
    assert!(
        text.contains("beta delta"),
        "the new turns are summarized: {text}"
    );
    assert!(
        text.contains("Hello from mock"),
        "the previous summary is carried forward: {text}"
    );
    assert!(
        !text.contains("alpha original"),
        "old history must not be replayed on every compaction: {text}"
    );
    assert!(
        messages.iter().all(|message| message["role"] != "system"),
        "incremental input must not replay the stable prefix: {text}"
    );
    assert!(
        incremental["tools"]
            .as_array()
            .is_none_or(|tools| tools.is_empty()),
        "tool schemas are dead weight in an incremental summary: {}",
        incremental["tools"]
    );

    drop(bodies);
    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn auto_compaction_summarizes_old_turns_before_overflow() -> anyhow::Result<()> {
    run_test(
        "auto_compaction_summarizes_old_turns_before_overflow",
        auto_compaction_summarizes_old_turns_before_overflow_body(),
    )
    .await
}

async fn auto_compaction_summarizes_old_turns_before_overflow_body() -> anyhow::Result<()> {
    let dir = temp_dir("auto-compact");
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
    config.context.instructions_files = Vec::new();
    config.context.workspace_summary = false;
    config.context.budget_tokens = 100_000;
    // Force the path without depending on how many tokens the prompt has.
    config.context.auto_compact_threshold = 0.0001;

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

    let mut compacted = None;
    for text in ["one", "two", "three"] {
        let submitted: SubmitResult = client
            .request(
                "prompt.submit",
                json!({"session_id": session_id, "text": text}),
            )
            .await?;
        loop {
            let notification = client.next_notification().await?;
            if notification.method == "context.compacted" {
                compacted = Some(notification.params.clone());
            }
            if notification.method == "turn.completed"
                && notification.params["turn_id"] == submitted.turn_id.as_str()
            {
                assert!(notification.params["error"].is_null());
                break;
            }
        }
    }
    // The summary runs beside the turn, so it may finish after the last
    // `turn.completed`. Wait for the completion notification instead of
    // assuming it already landed.
    while compacted.is_none() {
        let notification = client.next_notification().await?;
        if notification.method == "context.compacted" {
            compacted = Some(notification.params);
        }
    }
    let compacted = compacted.expect("auto compaction notification");
    assert_eq!(compacted["auto"], true);
    assert_eq!(compacted["messages"], 2);

    let attached: AttachResult = client
        .request("session.attach", json!({"session_id": session_id}))
        .await?;
    let event = attached
        .events
        .iter()
        .find(|event| event.kind == EventKind::ContextCompacted)
        .expect("auto compaction event");
    // The stored summary carries an explicit continuation prefix so the next
    // model does not restart completed work.
    let summary_text = event.payload["summary"].as_str().expect("summary");
    assert!(
        summary_text.contains("Another model started this task"),
        "{summary_text}"
    );
    assert!(summary_text.ends_with("Hello from mock"), "{summary_text}");

    // The next turn rebuilds its ledger from the event log and must load the
    // summary that the previous turn queued in the background.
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
            assert!(notification.params["error"].is_null());
            break;
        }
    }

    let bodies = bodies.lock().await;
    let parsed: Vec<Value> = bodies
        .iter()
        .map(|body| serde_json::from_str(body))
        .collect::<Result<_, _>>()?;
    let summary = parsed
        .iter()
        .find(|body| {
            body["messages"].as_array().is_some_and(|messages| {
                messages.iter().any(|message| {
                    message["content"]
                        .as_str()
                        .unwrap_or_default()
                        .contains("Summarize the conversation")
                })
            })
        })
        .expect("summary request");
    assert!(summary["messages"].to_string().contains("one"));
    let fourth = parsed
        .iter()
        .find(|body| {
            body["messages"].as_array().is_some_and(|messages| {
                messages.iter().any(|message| {
                    message["role"] == "user"
                        && message["content"]
                            .as_str()
                            .unwrap_or_default()
                            .contains("four")
                })
            })
        })
        .expect("fourth turn request");
    assert!(fourth["messages"]
        .as_array()
        .unwrap()
        .iter()
        .any(|message| {
            message["role"] == "system"
                && message["content"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("[compacted 2 messages")
        }));

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

/// A long turn must keep compacting instead of stopping after the first couple
/// of summaries. The old cap of two left a long task with only the pressure
/// note, which reads as "the window is full, wrap up", and turns ended with a
/// partial patch. Compaction is bounded per turn only to break a provider loop.
#[tokio::test]
async fn a_long_turn_keeps_compacting_instead_of_stopping() -> anyhow::Result<()> {
    run_test(
        "a_long_turn_keeps_compacting_instead_of_stopping",
        a_long_turn_keeps_compacting_instead_of_stopping_body(),
    )
    .await
}

async fn a_long_turn_keeps_compacting_instead_of_stopping_body() -> anyhow::Result<()> {
    let dir = temp_dir("compact-repeat");
    std::fs::create_dir_all(&dir)?;

    let bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mock = tokio::spawn(relentless_tool_provider(listener, Arc::clone(&bodies), 9));

    let mut config = Config::default();
    config.default_provider_mut().base_url = format!("http://{addr}/v1");
    config.default_provider_mut().model = "mock-tools".to_string();
    config.default_provider_mut().api_key = None;
    config.provider_runtime.timeout_secs = 30;
    config.context.instructions_files = Vec::new();
    config.context.workspace_summary = false;
    config.context.budget_tokens = 100_000;
    // Every round is over the threshold, so each round asks for a compaction.
    config.context.auto_compact_threshold = 0.0001;
    // Small but non-zero: the turn keeps a few hundred tokens verbatim and the
    // rest is a real summarizable range. Zero would leave a single-entry
    // conversation with nothing to fold.
    config.context.auto_compact_keep_tokens = 500;

    let socket = dir.join("eix.sock");
    let daemon = TempDaemon::spawn(
        eixd::run(config, socket.clone(), dir.join("data")),
        socket.clone(),
    );
    let mut client = connect(&socket).await?;
    let created: SessionResult = client
        .request(
            "session.create",
            json!({"name": "compact-repeat", "cwd": dir}),
        )
        .await?;
    let session_id = created.session.id.clone();

    let submitted: SubmitResult = client
        .request(
            "prompt.submit",
            json!({"session_id": session_id, "text": "work through it"}),
        )
        .await?;
    let mut metrics = None;
    let completed;
    loop {
        let notification = client.next_notification().await?;
        match notification.method.as_str() {
            "turn.metrics" => metrics = Some(notification.params.clone()),
            "turn.completed" if notification.params["turn_id"] == submitted.turn_id.as_str() => {
                completed = notification.params.clone();
                break;
            }
            _ => {}
        }
    }
    assert!(completed["error"].is_null(), "{completed}");
    // Tool results are summarized away as the turn runs, so the round count is
    // not fixed; the final answer is.
    assert!(completed["rounds"].as_u64().unwrap_or(0) > 3, "{completed}");

    let metrics = metrics.expect("turn.metrics");
    let compactions = metrics["auto_compactions"].as_u64().unwrap_or(0);
    assert!(
        compactions >= 4,
        "a long turn must keep compacting, not stop after two: {metrics}"
    );

    let attached: AttachResult = client
        .request("session.attach", json!({"session_id": session_id}))
        .await?;
    assert!(
        attached.events.iter().any(|event| {
            event.kind == EventKind::AssistantMessage
                && event.payload["text"]
                    .as_str()
                    .is_some_and(|text| text.contains("finished"))
        }),
        "the turn must end with the model's answer, not a truncated hand-off"
    );
    assert!(
        bodies
            .lock()
            .await
            .iter()
            .any(|body| body.contains("Summarize the conversation")),
        "no summary was ever requested inside the turn"
    );

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn config_reload_switches_the_default_model() -> anyhow::Result<()> {
    run_test(
        "config_reload_switches_the_default_model",
        config_reload_switches_the_default_model_body(),
    )
    .await
}

async fn config_reload_switches_the_default_model_body() -> anyhow::Result<()> {
    let dir = temp_dir("reload");
    std::fs::create_dir_all(&dir)?;
    let config_path = dir.join("config.toml");
    std::fs::write(
        &config_path,
        "[providers.openai]\ndefault = true\nbase_url = \"http://127.0.0.1:9/v1\"\nmodel = \"first-model\"\napi_key = \"test\"\n",
    )?;

    let mut config = Config::default();
    config.default_provider_mut().base_url = "http://127.0.0.1:9/v1".into();
    config.default_provider_mut().model = "first-model".into();
    config.default_provider_mut().api_key = Some("test".into());
    // Mark the file as the authoritative source so `reload` reads it again.
    config.explicit_path = Some(config_path.clone());
    config.load_cwd = dir.clone();
    config.watch_paths = vec![config_path.clone()];

    let socket = dir.join("eix.sock");
    let daemon = TempDaemon::spawn(
        eixd::run(config, socket.clone(), dir.join("data")),
        socket.clone(),
    );
    let mut client = connect(&socket).await?;
    let created: SessionResult = client
        .request("session.create", json!({"name": "reload", "cwd": dir}))
        .await?;
    let session_id = created.session.id.clone();
    let before: eix_core::ModelListResult = client.request("model.list", Value::Null).await?;
    assert_eq!(before.models[0].id, "first-model");

    std::fs::write(
        &config_path,
        "[providers.openai]\ndefault = true\nbase_url = \"http://127.0.0.1:9/v1\"\nmodel = \"second-model\"\napi_key = \"test\"\n",
    )?;
    let reloaded: Value = client.request("config.reload", Value::Null).await?;
    assert_eq!(reloaded["reloaded"], true);
    let after: eix_core::ModelListResult = client.request("model.list", Value::Null).await?;
    assert_eq!(after.models[0].id, "second-model");
    // The session still exists; only new turns use the new default.
    let attached: AttachResult = client
        .request("session.attach", json!({"session_id": session_id}))
        .await?;
    assert_eq!(attached.session.id, session_id);

    daemon.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}
