use super::*;

#[tokio::test]
async fn daemon_streams_and_persists_a_turn() -> anyhow::Result<()> {
    run_test(
        "daemon_streams_and_persists_a_turn",
        daemon_streams_and_persists_a_turn_body(),
    )
    .await
}

async fn daemon_streams_and_persists_a_turn_body() -> anyhow::Result<()> {
    let dir = temp_dir("turn");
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
    let data_dir = dir.join("data");
    let daemon = TempDaemon::spawn(
        eixd::run(config, socket.clone(), data_dir.clone()),
        socket.clone(),
    );

    let mut client = connect(&socket).await?;
    let hello: HelloResult = client.request("hello", Value::Null).await?;
    assert_eq!(hello.protocol, PROTOCOL_VERSION);
    assert_eq!(hello.model, "mock-model");

    let created: SessionResult = client
        .request(
            "session.create",
            json!({"name": "e2e", "cwd": dir, "model": "session-model"}),
        )
        .await?;
    let session_id = created.session.id.clone();
    assert_eq!(created.session.name, "e2e");
    assert_eq!(created.session.model.as_deref(), Some("session-model"));

    let submitted: SubmitResult = client
        .request(
            "prompt.submit",
            json!({"session_id": session_id, "text": "say hi"}),
        )
        .await?;
    assert!(!submitted.turn_id.is_empty());

    let mut text = String::new();
    let completed = loop {
        let notification = client.next_notification().await?;
        match notification.method.as_str() {
            "message.delta" => {
                let delta = notification.params["delta"].as_str().unwrap();
                text.push_str(delta);
            }
            "turn.completed"
                if notification.params["session_id"] == session_id.as_str()
                    && notification.params["turn_id"] == submitted.turn_id.as_str() =>
            {
                break notification.params.clone();
            }
            _ => {}
        }
    };
    assert_eq!(text, "Hello from mock");
    assert!(completed["error"].is_null());

    let attached: AttachResult = client
        .request("session.attach", json!({"session_id": session_id}))
        .await?;
    assert_eq!(attached.session.status, eix_core::SessionStatus::Idle);
    let user = attached
        .events
        .iter()
        .find(|e| e.kind == EventKind::UserMessage)
        .expect("user event");
    assert_eq!(user.payload["text"], "say hi");
    let assistant = attached
        .events
        .iter()
        .find(|e| e.kind == EventKind::AssistantMessage)
        .expect("assistant event");
    assert_eq!(assistant.payload["text"], "Hello from mock");
    // The provider's reported model wins over the requested one.
    assert_eq!(assistant.payload["model"], "mock-1");
    assert_eq!(assistant.payload["usage"]["total_tokens"], 5);

    // The provider saw the system + user messages and requested a stream.
    let bodies = bodies.lock().await;
    assert_eq!(bodies.len(), 1);
    let body: Value = serde_json::from_str(&bodies[0])?;
    assert_eq!(body["model"], "session-model");
    assert_eq!(body["stream"], true);
    assert_eq!(body["messages"][0]["role"], "system");
    let user_message = body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "user")
        .expect("user message");
    assert_eq!(user_message["content"], "say hi");
    drop(bodies);

    // Long sessions open at their tail; older pages are fetched with
    // `before_seq` using the first loaded sequence.
    let tail: AttachResult = client
        .request(
            "session.attach",
            json!({"session_id": session_id, "tail": 2}),
        )
        .await?;
    assert!(tail.has_more);
    assert_eq!(tail.events.len(), 2);
    assert!(tail
        .events
        .iter()
        .any(|event| event.kind == EventKind::AssistantMessage));
    let page: EventsResult = client
        .request(
            "session.events",
            json!({
                "session_id": session_id,
                "before_seq": tail.events[0].seq,
                "limit": 10,
            }),
        )
        .await?;
    assert!(page
        .events
        .iter()
        .all(|event| event.seq < tail.events[0].seq));
    assert!(page
        .events
        .iter()
        .any(|event| event.kind == EventKind::UserMessage));
    assert!(!page.has_more);

    assert!(data_dir.join("eix.sqlite3").exists());

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn assistant_images_are_persisted_from_provider_parts() -> anyhow::Result<()> {
    run_test(
        "assistant_images_are_persisted_from_provider_parts",
        assistant_images_are_persisted_from_provider_parts_body(),
    )
    .await
}

async fn assistant_images_are_persisted_from_provider_parts_body() -> anyhow::Result<()> {
    let dir = temp_dir("assistant-image");
    std::fs::create_dir_all(&dir)?;

    let bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mock = tokio::spawn(image_provider(listener, Arc::clone(&bodies)));

    let mut config = Config::default();
    config.default_provider_mut().base_url = format!("http://{addr}/v1");
    config.default_provider_mut().model = "mock-image".to_string();
    config.default_provider_mut().api_key = None;
    config.provider_runtime.timeout_secs = 30;

    let socket = dir.join("eix.sock");
    let daemon = TempDaemon::spawn(
        eixd::run(config, socket.clone(), dir.join("data")),
        socket.clone(),
    );
    let mut client = connect(&socket).await?;
    let created: SessionResult = client
        .request("session.create", json!({"name": "image", "cwd": dir}))
        .await?;
    let session_id = created.session.id.clone();
    let submitted: SubmitResult = client
        .request(
            "prompt.submit",
            json!({"session_id": session_id, "text": "draw it"}),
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
    let assistant = attached
        .events
        .iter()
        .find(|event| event.kind == EventKind::AssistantMessage)
        .expect("assistant event");
    assert_eq!(assistant.payload["text"], "done");
    assert_eq!(assistant.payload["images"][0]["mime"], "image/png");
    assert_eq!(assistant.payload["images"][0]["data"], "QUJD");

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn disconnecting_a_client_does_not_cancel_the_turn() -> anyhow::Result<()> {
    run_test(
        "disconnecting_a_client_does_not_cancel_the_turn",
        disconnecting_a_client_does_not_cancel_the_turn_body(),
    )
    .await
}

async fn disconnecting_a_client_does_not_cancel_the_turn_body() -> anyhow::Result<()> {
    let dir = temp_dir("client-disconnect");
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

    let mut first = connect(&socket).await?;
    let created: SessionResult = first
        .request("session.create", json!({"name": "disconnect", "cwd": dir}))
        .await?;
    let session_id = created.session.id.clone();
    let submitted: SubmitResult = first
        .request(
            "prompt.submit",
            json!({"session_id": session_id, "text": "keep going"}),
        )
        .await?;
    assert!(!submitted.turn_id.is_empty());

    // Wait until the provider has started streaming, then close the client
    // without cancelling the turn.
    loop {
        let notification = first.next_notification().await?;
        if notification.method == "message.delta"
            && notification.params["session_id"] == session_id.as_str()
        {
            break;
        }
    }
    drop(first);
    tokio::time::sleep(Duration::from_millis(100)).await;

    let mut second = connect(&socket).await?;
    let mut attached = None;
    for _ in 0..100 {
        let current: AttachResult = second
            .request("session.attach", json!({"session_id": session_id}))
            .await?;
        if current.session.status == eix_core::SessionStatus::Idle {
            attached = Some(current);
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let attached = attached.expect("the turn should finish after the client disconnects");
    let assistant = attached
        .events
        .iter()
        .find(|event| event.kind == EventKind::AssistantMessage)
        .expect("assistant message persisted");
    let text = assistant.payload["text"].as_str().unwrap_or_default();
    assert!(text.starts_with("part"), "{text}");
    assert_eq!(attached.session.status, eix_core::SessionStatus::Idle);

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn a_prompt_submitted_while_busy_is_queued_and_started() -> anyhow::Result<()> {
    run_test(
        "a_prompt_submitted_while_busy_is_queued_and_started",
        a_prompt_submitted_while_busy_is_queued_and_started_body(),
    )
    .await
}

async fn a_prompt_submitted_while_busy_is_queued_and_started_body() -> anyhow::Result<()> {
    let dir = temp_dir("queue");
    std::fs::create_dir_all(&dir)?;

    let bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    // Delay every answer so the second submit reliably races the first turn.
    let mock = tokio::spawn(mock_provider_delayed(
        listener,
        Arc::clone(&bodies),
        Duration::from_millis(300),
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
        .request("session.create", json!({"name": "queue", "cwd": dir}))
        .await?;
    let session_id = created.session.id.clone();

    let first: SubmitResult = client
        .request(
            "prompt.submit",
            json!({"session_id": session_id, "text": "first"}),
        )
        .await?;
    assert!(!first.queued);
    assert!(!first.turn_id.is_empty());

    let second: SubmitResult = client
        .request(
            "prompt.submit",
            json!({"session_id": session_id, "text": "second"}),
        )
        .await?;
    assert!(second.queued, "the second prompt should be queued");
    assert!(
        second.turn_id.is_empty(),
        "a queued prompt has no turn yet: {}",
        second.turn_id
    );

    // The queued prompt steers the running turn instead of waiting for a new
    // one: the turn folds it in at the next step and answers both together.
    let mut started = Vec::new();
    let mut completed = 0;
    let mut saw_queued = false;
    let mut saw_steered = false;
    while completed < 1 {
        let notification = client.next_notification().await?;
        match notification.method.as_str() {
            "prompt.queued" => {
                saw_queued = true;
                assert_eq!(notification.params["steering"], true);
            }
            "prompt.steered" => {
                saw_steered = true;
                assert_eq!(notification.params["count"], 1);
            }
            "turn.started" => started.push(
                notification.params["turn_id"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
            ),
            "turn.completed" => completed += 1,
            _ => {}
        }
    }
    assert!(saw_queued, "prompt.queued was not emitted");
    assert!(saw_steered, "prompt.steered was not emitted");
    assert_eq!(started.len(), 1, "{started:?}");

    let attached: AttachResult = client
        .request("session.attach", json!({"session_id": session_id}))
        .await?;
    let users = attached
        .events
        .iter()
        .filter(|event| event.kind == EventKind::UserMessage)
        .count();
    let answers = attached
        .events
        .iter()
        .filter(|event| event.kind == EventKind::AssistantMessage)
        .count();
    assert_eq!(users, 2, "both prompts are recorded");
    assert!(answers >= 2, "both turns produced an answer");

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn queued_prompts_survive_a_daemon_restart_and_keep_their_order() -> anyhow::Result<()> {
    run_test(
        "queued_prompts_survive_a_daemon_restart_and_keep_their_order",
        queued_prompts_survive_a_daemon_restart_and_keep_their_order_body(),
    )
    .await
}

async fn queued_prompts_survive_a_daemon_restart_and_keep_their_order_body() -> anyhow::Result<()> {
    let dir = temp_dir("queue-restart");
    std::fs::create_dir_all(&dir)?;

    let bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    // Slow enough that both follow-ups land while the first turn runs.
    let mock = tokio::spawn(mock_provider_delayed(
        listener,
        Arc::clone(&bodies),
        Duration::from_millis(300),
    ));

    let mut config = Config::default();
    config.default_provider_mut().base_url = format!("http://{addr}/v1");
    config.default_provider_mut().model = "mock-model".to_string();
    config.default_provider_mut().api_key = None;
    config.provider_runtime.timeout_secs = 30;

    let socket = dir.join("eix.sock");
    let data = dir.join("data");
    let daemon = TempDaemon::spawn(
        eixd::run(config.clone(), socket.clone(), data.clone()),
        socket.clone(),
    );
    let mut client = connect(&socket).await?;
    let created: SessionResult = client
        .request(
            "session.create",
            json!({"name": "queue-restart", "cwd": dir}),
        )
        .await?;
    let session_id = created.session.id.clone();

    client
        .request::<SubmitResult>(
            "prompt.submit",
            json!({"session_id": session_id, "text": "first"}),
        )
        .await?;
    for text in ["second", "third"] {
        let result: SubmitResult = client
            .request(
                "prompt.submit",
                json!({"session_id": session_id, "text": text}),
            )
            .await?;
        assert!(result.queued, "{text} should be queued");
        while client.next_notification().await?.method != "prompt.queued" {}
    }
    drop(client);

    // A hard stop, not a graceful shutdown: this is the case that used to drop
    // the two waiting prompts.
    daemon.abort();
    tokio::time::sleep(Duration::from_millis(200)).await;

    let daemon = TempDaemon::spawn(
        eixd::run(config, socket.clone(), data.clone()),
        socket.clone(),
    );
    let mut client = connect(&socket).await?;
    let attached: AttachResult = client
        .request("session.attach", json!({"session_id": session_id}))
        .await?;
    // Restoring the queue also restarts it. A prompt the restarted daemon has
    // already taken out of the queue is neither queued nor a user message
    // until its turn records the message, so a single snapshot can legitimately
    // miss one. Poll until that in-flight window closes; a genuinely dropped or
    // reordered prompt never converges and still fails below.
    let mut users = user_texts(&attached);
    let mut queued = attached.queued.clone();
    let mut pending: Vec<String> = users.iter().skip(1).cloned().collect();
    pending.extend(queued.iter().cloned());
    for _ in 0..100 {
        if pending == ["second", "third"] {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        let attached: AttachResult = client
            .request("session.attach", json!({"session_id": session_id}))
            .await?;
        users = user_texts(&attached);
        queued = attached.queued.clone();
        pending = users.iter().skip(1).cloned().collect();
        pending.extend(queued.iter().cloned());
    }
    assert_eq!(
        pending,
        ["second", "third"],
        "the restart dropped or reordered a queued prompt"
    );

    // Both prompts still run, and the transcript keeps their order.
    for _ in 0..100 {
        if users == ["first", "second", "third"] && queued.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        let attached: AttachResult = client
            .request("session.attach", json!({"session_id": session_id}))
            .await?;
        users = user_texts(&attached);
        queued = attached.queued;
    }
    assert_eq!(
        users,
        ["first", "second", "third"],
        "restored prompts keep their original order (queued: {queued:?})"
    );
    assert!(queued.is_empty(), "{queued:?}");

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn cancelling_a_session_drops_its_queued_prompts_and_broadcasts() -> anyhow::Result<()> {
    run_test(
        "cancelling_a_session_drops_its_queued_prompts_and_broadcasts",
        cancelling_a_session_drops_its_queued_prompts_and_broadcasts_body(),
    )
    .await
}

async fn cancelling_a_session_drops_its_queued_prompts_and_broadcasts_body() -> anyhow::Result<()> {
    let dir = temp_dir("queue-cancel");
    std::fs::create_dir_all(&dir)?;

    let bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mock = tokio::spawn(mock_provider_delayed(
        listener,
        Arc::clone(&bodies),
        Duration::from_millis(600),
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
            json!({"name": "queue-cancel", "cwd": dir}),
        )
        .await?;
    let session_id = created.session.id.clone();

    client
        .request::<SubmitResult>(
            "prompt.submit",
            json!({"session_id": session_id, "text": "first"}),
        )
        .await?;
    let second: SubmitResult = client
        .request(
            "prompt.submit",
            json!({"session_id": session_id, "text": "second"}),
        )
        .await?;
    assert!(second.queued, "the second prompt should be queued");
    while client.next_notification().await?.method != "prompt.queued" {}

    client
        .request::<Value>("prompt.cancel", json!({"session_id": session_id}))
        .await?;
    let mut dropped = None;
    loop {
        let notification = client.next_notification().await?;
        match notification.method.as_str() {
            "prompt.cancelled" => {
                dropped = notification.params["dropped"].as_u64();
            }
            "turn.completed" => break,
            _ => {}
        }
    }
    assert_eq!(dropped, Some(1), "the queued prompt was dropped");

    let attached: AttachResult = client
        .request("session.attach", json!({"session_id": session_id}))
        .await?;
    let users = attached
        .events
        .iter()
        .filter(|event| event.kind == EventKind::UserMessage)
        .count();
    assert_eq!(users, 1, "the dropped prompt never started");

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn auto_names_an_unnamed_session_after_the_first_turn() -> anyhow::Result<()> {
    run_test(
        "auto_names_an_unnamed_session_after_the_first_turn",
        auto_names_an_unnamed_session_after_the_first_turn_body(),
    )
    .await
}

async fn auto_names_an_unnamed_session_after_the_first_turn_body() -> anyhow::Result<()> {
    let dir = temp_dir("auto-name");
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
        .request("session.create", json!({"cwd": dir}))
        .await?;
    let session_id = created.session.id.clone();
    let original_name = created.session.name.clone();
    assert!(!original_name.is_empty());

    for text in ["first request"] {
        client
            .request::<SubmitResult>(
                "prompt.submit",
                json!({"session_id": session_id, "text": text}),
            )
            .await?;
        wait_turn(&mut client).await?;
    }

    let mut renamed = None;
    for _ in 0..100 {
        let attached: AttachResult = client
            .request("session.attach", json!({"session_id": session_id}))
            .await?;
        if attached.session.name == "Hello-From-Mock" {
            renamed = Some(attached.session);
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let session = renamed.expect("the first turn should generate a session name");
    assert_ne!(session.name, original_name);
    assert!(
        session
            .name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-'),
        "{}",
        session.name
    );

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn daemon_retries_transient_provider_failures() -> anyhow::Result<()> {
    run_test(
        "daemon_retries_transient_provider_failures",
        daemon_retries_transient_provider_failures_body(),
    )
    .await
}

async fn daemon_retries_transient_provider_failures_body() -> anyhow::Result<()> {
    let dir = temp_dir("retry");
    std::fs::create_dir_all(&dir)?;

    let bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mock = tokio::spawn(flaky_provider(listener, 2, Arc::clone(&bodies)));

    let mut config = Config::default();
    config.default_provider_mut().base_url = format!("http://{addr}/v1");
    config.default_provider_mut().model = "mock-model".to_string();
    config.default_provider_mut().api_key = None;
    config.provider_runtime.timeout_secs = 30;
    config.provider_runtime.retry_attempts = 3;
    config.provider_runtime.retry_base_ms = 1;
    config.provider_runtime.retry_max_secs = 1;

    let socket = dir.join("eix.sock");
    let data_dir = dir.join("data");
    let daemon = TempDaemon::spawn(eixd::run(config, socket.clone(), data_dir), socket.clone());

    let mut client = connect(&socket).await?;
    let _: HelloResult = client.request("hello", Value::Null).await?;
    let created: SessionResult = client
        .request("session.create", json!({"name": "retry", "cwd": dir}))
        .await?;
    let session_id = created.session.id.clone();
    let submitted: SubmitResult = client
        .request(
            "prompt.submit",
            json!({"session_id": session_id, "text": "retry please"}),
        )
        .await?;

    let mut text = String::new();
    let mut retries = 0;
    let completed = loop {
        let notification = client.next_notification().await?;
        match notification.method.as_str() {
            "message.delta"
                if notification.params["session_id"] == session_id.as_str()
                    && notification.params["turn_id"] == submitted.turn_id.as_str() =>
            {
                text.push_str(notification.params["delta"].as_str().unwrap_or_default());
            }
            "turn.retrying" => {
                assert_eq!(notification.params["session_id"], session_id);
                assert_eq!(notification.params["turn_id"], submitted.turn_id);
                assert!(notification.params["attempt"].as_u64().unwrap() >= 2);
                assert_eq!(notification.params["kind"], "transient");
                retries += 1;
            }
            "turn.completed"
                if notification.params["session_id"] == session_id.as_str()
                    && notification.params["turn_id"] == submitted.turn_id.as_str() =>
            {
                break notification.params.clone();
            }
            _ => {}
        }
    };

    assert_eq!(retries, 2);
    assert_eq!(text, "recovered");
    assert!(completed["error"].is_null());
    assert_eq!(bodies.lock().await.len(), 3);

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn daemon_honours_rate_limit_retry_after() -> anyhow::Result<()> {
    run_test(
        "daemon_honours_rate_limit_retry_after",
        daemon_honours_rate_limit_retry_after_body(),
    )
    .await
}

async fn daemon_honours_rate_limit_retry_after_body() -> anyhow::Result<()> {
    let dir = temp_dir("retry-rate-limit");
    std::fs::create_dir_all(&dir)?;

    let bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mock = tokio::spawn(rate_limit_provider(listener, Arc::clone(&bodies)));

    let mut config = Config::default();
    config.default_provider_mut().base_url = format!("http://{addr}/v1");
    config.default_provider_mut().model = "mock-model".to_string();
    config.default_provider_mut().api_key = None;
    config.provider_runtime.timeout_secs = 30;
    config.provider_runtime.retry_attempts = 2;
    config.provider_runtime.retry_base_ms = 500;
    config.provider_runtime.retry_max_secs = 30;

    let socket = dir.join("eix.sock");
    let data_dir = dir.join("data");
    let daemon = TempDaemon::spawn(eixd::run(config, socket.clone(), data_dir), socket.clone());

    let mut client = connect(&socket).await?;
    let _: HelloResult = client.request("hello", Value::Null).await?;
    let created: SessionResult = client
        .request("session.create", json!({"name": "rate-limit", "cwd": dir}))
        .await?;
    let session_id = created.session.id.clone();
    let submitted: SubmitResult = client
        .request(
            "prompt.submit",
            json!({"session_id": session_id, "text": "hello"}),
        )
        .await?;

    let mut text = String::new();
    let mut retries = 0;
    let completed = loop {
        let notification = client.next_notification().await?;
        match notification.method.as_str() {
            "message.delta" => text.push_str(notification.params["delta"].as_str().unwrap()),
            "turn.retrying" => {
                assert_eq!(notification.params["kind"], "rate_limited");
                assert!(
                    notification.params["delay_ms"].as_u64().unwrap() >= 900,
                    "Retry-After should be honoured: {}",
                    notification.params["delay_ms"]
                );
                retries += 1;
            }
            "turn.completed"
                if notification.params["session_id"] == session_id.as_str()
                    && notification.params["turn_id"] == submitted.turn_id.as_str() =>
            {
                break notification.params.clone();
            }
            _ => {}
        }
    };

    assert_eq!(retries, 1);
    assert_eq!(text, "recovered");
    assert!(completed["error"].is_null());
    assert_eq!(bodies.lock().await.len(), 2);

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn daemon_retries_a_gateway_502_with_no_enabled_channel() -> anyhow::Result<()> {
    run_test(
        "daemon_retries_a_gateway_502_with_no_enabled_channel",
        daemon_retries_a_gateway_502_with_no_enabled_channel_body(),
    )
    .await
}

async fn daemon_retries_a_gateway_502_with_no_enabled_channel_body() -> anyhow::Result<()> {
    let dir = temp_dir("retry-upstream-channel");
    std::fs::create_dir_all(&dir)?;

    let bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mock = tokio::spawn(upstream_channel_provider(listener, Arc::clone(&bodies)));

    let mut config = Config::default();
    config.default_provider_mut().base_url = format!("http://{addr}/v1");
    config.default_provider_mut().model = "mock-model".to_string();
    config.default_provider_mut().api_key = None;
    config.provider_runtime.timeout_secs = 30;
    config.provider_runtime.retry_attempts = 3;
    config.provider_runtime.retry_base_ms = 1;
    config.provider_runtime.retry_max_secs = 1;

    let socket = dir.join("eix.sock");
    let data_dir = dir.join("data");
    let daemon = TempDaemon::spawn(eixd::run(config, socket.clone(), data_dir), socket.clone());

    let mut client = connect(&socket).await?;
    let _: HelloResult = client.request("hello", Value::Null).await?;
    let created: SessionResult = client
        .request("session.create", json!({"name": "upstream", "cwd": dir}))
        .await?;
    let session_id = created.session.id.clone();
    let submitted: SubmitResult = client
        .request(
            "prompt.submit",
            json!({"session_id": session_id, "text": "hello"}),
        )
        .await?;

    let mut text = String::new();
    let mut retries = 0;
    let completed = loop {
        let notification = client.next_notification().await?;
        match notification.method.as_str() {
            "message.delta" => text.push_str(notification.params["delta"].as_str().unwrap()),
            "turn.retrying" => {
                // A gateway with no healthy channel is a routing problem, not a
                // bad request, so it draws a backoff instead of ending the turn.
                assert_eq!(notification.params["kind"], "transient");
                retries += 1;
            }
            "turn.completed"
                if notification.params["session_id"] == session_id.as_str()
                    && notification.params["turn_id"] == submitted.turn_id.as_str() =>
            {
                break notification.params.clone();
            }
            _ => {}
        }
    };

    assert_eq!(retries, 1, "the 502 must be retried once");
    assert_eq!(text, "recovered");
    assert!(completed["error"].is_null());
    assert_eq!(bodies.lock().await.len(), 2);

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn daemon_discards_partial_output_before_retrying() -> anyhow::Result<()> {
    run_test(
        "daemon_discards_partial_output_before_retrying",
        daemon_discards_partial_output_before_retrying_body(),
    )
    .await
}

async fn daemon_discards_partial_output_before_retrying_body() -> anyhow::Result<()> {
    let dir = temp_dir("retry-partial");
    std::fs::create_dir_all(&dir)?;

    let bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mock = tokio::spawn(partial_failure_provider(listener, Arc::clone(&bodies)));

    let mut config = Config::default();
    config.default_provider_mut().base_url = format!("http://{addr}/v1");
    config.default_provider_mut().model = "mock-model".to_string();
    config.default_provider_mut().api_key = None;
    config.provider_runtime.timeout_secs = 30;
    config.provider_runtime.retry_attempts = 2;
    config.provider_runtime.retry_base_ms = 1;
    config.provider_runtime.retry_max_secs = 1;

    let socket = dir.join("eix.sock");
    let data_dir = dir.join("data");
    let daemon = TempDaemon::spawn(eixd::run(config, socket.clone(), data_dir), socket.clone());

    let mut client = connect(&socket).await?;
    let _: HelloResult = client.request("hello", Value::Null).await?;
    let created: SessionResult = client
        .request("session.create", json!({"name": "partial", "cwd": dir}))
        .await?;
    let session_id = created.session.id.clone();
    let submitted: SubmitResult = client
        .request(
            "prompt.submit",
            json!({"session_id": session_id, "text": "hello"}),
        )
        .await?;

    let mut text = String::new();
    let mut resets = 0;
    let completed = loop {
        let notification = client.next_notification().await?;
        match notification.method.as_str() {
            "message.delta" => text.push_str(notification.params["delta"].as_str().unwrap()),
            "message.reset" => {
                resets += 1;
                text.clear();
            }
            "turn.completed"
                if notification.params["session_id"] == session_id.as_str()
                    && notification.params["turn_id"] == submitted.turn_id.as_str() =>
            {
                break notification.params.clone();
            }
            _ => {}
        }
    };

    assert_eq!(resets, 1);
    assert_eq!(text, "recovered");
    assert!(completed["error"].is_null());
    let attached: AttachResult = client
        .request("session.attach", json!({"session_id": session_id}))
        .await?;
    let assistant = attached
        .events
        .iter()
        .find(|event| event.kind == EventKind::AssistantMessage)
        .expect("assistant event");
    assert_eq!(assistant.payload["text"], "recovered");
    assert!(!assistant.payload["text"]
        .as_str()
        .unwrap()
        .contains("partial"));

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn daemon_continues_an_answer_cut_by_the_output_limit() -> anyhow::Result<()> {
    run_test(
        "daemon_continues_an_answer_cut_by_the_output_limit",
        daemon_continues_an_answer_cut_by_the_output_limit_body(),
    )
    .await
}

async fn daemon_continues_an_answer_cut_by_the_output_limit_body() -> anyhow::Result<()> {
    let dir = temp_dir("truncated-answer");
    std::fs::create_dir_all(&dir)?;

    let bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mock = tokio::spawn(truncated_answer_provider(listener, Arc::clone(&bodies)));

    let mut config = Config::default();
    config.default_provider_mut().base_url = format!("http://{addr}/v1");
    config.default_provider_mut().model = "mock-model".to_string();
    config.default_provider_mut().api_key = None;
    config.provider_runtime.timeout_secs = 30;

    let socket = dir.join("eix.sock");
    let data_dir = dir.join("data");
    let daemon = TempDaemon::spawn(eixd::run(config, socket.clone(), data_dir), socket.clone());

    let mut client = connect(&socket).await?;
    let _: HelloResult = client.request("hello", Value::Null).await?;
    let created: SessionResult = client
        .request("session.create", json!({"name": "truncated", "cwd": dir}))
        .await?;
    let session_id = created.session.id.clone();
    let submitted: SubmitResult = client
        .request(
            "prompt.submit",
            json!({"session_id": session_id, "text": "draw it"}),
        )
        .await?;

    let mut text = String::new();
    let mut resets = 0;
    loop {
        let notification = client.next_notification().await?;
        match notification.method.as_str() {
            "message.delta" => text.push_str(notification.params["delta"].as_str().unwrap()),
            "message.reset" => {
                resets += 1;
                text.clear();
            }
            "turn.completed"
                if notification.params["session_id"] == session_id.as_str()
                    && notification.params["turn_id"] == submitted.turn_id.as_str() =>
            {
                break;
            }
            _ => {}
        }
    }

    // The continuation must append to the same stream, not reset it: the cut
    // fragment and its continuation form one answer.
    assert_eq!(resets, 0, "a continuation must not clear the stream");
    let expected = "half an answer\n\n```mermaidflowchart LR\nA-->B\n```\n";
    assert_eq!(text, expected);
    let attached: AttachResult = client
        .request("session.attach", json!({"session_id": session_id}))
        .await?;
    let assistant = attached
        .events
        .iter()
        .find(|event| event.kind == EventKind::AssistantMessage)
        .expect("assistant event");
    assert_eq!(assistant.payload["text"], expected);
    // The provider saw the cut fragment as the model's own message and an
    // instruction to resume, rather than a request to start over.
    let bodies = bodies.lock().await;
    assert_eq!(bodies.len(), 2, "one continuation round");
    assert!(bodies[1].contains("half an answer"), "{}", bodies[1]);
    assert!(
        bodies[1].contains("Continue from the exact point"),
        "{}",
        bodies[1]
    );
    // The first request uses the configured default. Because that response
    // spent its budget on reasoning, the continuation asks for a lower effort
    // so it can transcribe instead of re-deriving the plan.
    assert!(!bodies[0].contains("reasoning_effort"), "{}", bodies[0]);
    assert!(
        bodies[1].contains("\"reasoning_effort\":\"low\""),
        "{}",
        bodies[1]
    );
    drop(bodies);

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn daemon_caps_continuations_and_marks_a_still_truncated_answer() -> anyhow::Result<()> {
    run_test(
        "daemon_caps_continuations_and_marks_a_still_truncated_answer",
        daemon_caps_continuations_and_marks_a_still_truncated_answer_body(),
    )
    .await
}

async fn daemon_caps_continuations_and_marks_a_still_truncated_answer_body() -> anyhow::Result<()> {
    let dir = temp_dir("endless-truncation");
    std::fs::create_dir_all(&dir)?;

    let bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mock = tokio::spawn(endless_truncated_provider(listener, Arc::clone(&bodies)));

    let mut config = Config::default();
    config.default_provider_mut().base_url = format!("http://{addr}/v1");
    config.default_provider_mut().model = "mock-model".to_string();
    config.default_provider_mut().api_key = None;
    config.provider_runtime.timeout_secs = 30;

    let socket = dir.join("eix.sock");
    let data_dir = dir.join("data");
    let daemon = TempDaemon::spawn(eixd::run(config, socket.clone(), data_dir), socket.clone());

    let mut client = connect(&socket).await?;
    let _: HelloResult = client.request("hello", Value::Null).await?;
    let created: SessionResult = client
        .request("session.create", json!({"name": "endless", "cwd": dir}))
        .await?;
    let session_id = created.session.id.clone();
    let submitted: SubmitResult = client
        .request(
            "prompt.submit",
            json!({"session_id": session_id, "text": "keep going"}),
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

    // One initial answer, the capped continuations, and three failure-prompted
    // recovery rounds that ask the model to split the remaining work. The
    // fragment is kept, never passed off as complete.
    let requests = bodies.lock().await.clone();
    assert_eq!(requests.len(), 12);
    assert!(
        requests[9].contains("Recovery after repeated truncation failure")
            && requests[9].contains("Split the remaining work into small pieces"),
        "the cap must prompt the model with a split recovery notice: {}",
        requests[9]
    );
    assert!(
        requests[10].contains("Recovery after repeated truncation failure")
            && requests[10].contains("one short continuation"),
        "the second recovery round repeats the failure prompt: {}",
        requests[10]
    );
    assert!(
        requests[11].contains("Recovery after repeated truncation failure")
            && requests[11].contains("one short continuation"),
        "the third recovery round repeats the failure prompt: {}",
        requests[11]
    );
    let attached: AttachResult = client
        .request("session.attach", json!({"session_id": session_id}))
        .await?;
    let assistant = attached
        .events
        .iter()
        .find(|event| event.kind == EventKind::AssistantMessage)
        .expect("assistant event");
    let stored = assistant.payload["text"].as_str().unwrap();
    assert_eq!(stored.matches("chunk ").count(), 12, "{stored}");
    assert!(
        stored.ends_with("[reply truncated at the output token limit; ask again for the rest]"),
        "{stored}"
    );

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn daemon_stops_retrying_a_cut_answer_that_never_emits_text() -> anyhow::Result<()> {
    run_test(
        "daemon_stops_retrying_a_cut_answer_that_never_emits_text",
        daemon_stops_retrying_a_cut_answer_that_never_emits_text_body(),
    )
    .await
}

async fn daemon_stops_retrying_a_cut_answer_that_never_emits_text_body() -> anyhow::Result<()> {
    let dir = temp_dir("silent-truncation");
    std::fs::create_dir_all(&dir)?;

    let bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mock = tokio::spawn(reasoning_only_provider(listener, Arc::clone(&bodies)));

    let mut config = Config::default();
    config.default_provider_mut().base_url = format!("http://{addr}/v1");
    config.default_provider_mut().model = "mock-model".to_string();
    config.default_provider_mut().api_key = None;
    config.provider_runtime.timeout_secs = 30;

    let socket = dir.join("eix.sock");
    let data_dir = dir.join("data");
    let daemon = TempDaemon::spawn(eixd::run(config, socket.clone(), data_dir), socket.clone());

    let mut client = connect(&socket).await?;
    let _: HelloResult = client.request("hello", Value::Null).await?;
    let created: SessionResult = client
        .request("session.create", json!({"name": "silent", "cwd": dir}))
        .await?;
    let session_id = created.session.id.clone();
    let submitted: SubmitResult = client
        .request(
            "prompt.submit",
            json!({"session_id": session_id, "text": "think it through"}),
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

    // One silent cut, two lowered-effort retries, and three failure-prompted
    // recovery rounds asking the model to split the task. A model that keeps
    // spending the whole budget on reasoning is not making progress, so the
    // loop still stops instead of burning rounds.
    let requests = bodies.lock().await.clone();
    assert_eq!(requests.len(), 6);
    assert!(
        !requests[0].contains("reasoning_effort"),
        "the first request runs on the route default: {}",
        requests[0]
    );
    assert!(
        requests[1..]
            .iter()
            .all(|request| request.contains(r#""reasoning_effort":"none""#)),
        "a silent cut turns reasoning off for the rescue rounds: {requests:?}"
    );
    assert!(
        requests[1].contains("Take the next concrete step now")
            && requests[1].contains("call the appropriate tool if work remains")
            && !requests[1].contains("write the final answer now"),
        "a silent cut must allow tools, not force a text-only final answer: {}",
        requests[1]
    );
    assert!(
        requests[3].contains("Recovery after repeated truncation failure")
            && requests[3].contains("failed at the output token limit")
            && requests[3].contains("split the task")
            && requests[3].contains("one small concrete step"),
        "the cap must prompt the model with a split recovery notice: {}",
        requests[3]
    );
    assert!(
        requests[4].contains("Recovery after repeated truncation failure")
            && requests[4].contains("narrow read/search tool"),
        "the second recovery round repeats the failure prompt: {}",
        requests[4]
    );
    assert!(
        requests[5].contains("Recovery after repeated truncation failure")
            && requests[5].contains("narrow read/search tool"),
        "the third recovery round repeats the failure prompt: {}",
        requests[5]
    );
    let attached: AttachResult = client
        .request("session.attach", json!({"session_id": session_id}))
        .await?;
    let assistant = attached
        .events
        .iter()
        .find(|event| event.kind == EventKind::AssistantMessage)
        .expect("assistant event");
    let stored = assistant.payload["text"].as_str().unwrap();
    assert!(
        stored.ends_with(
            "[the output token limit was reached before any visible response or tool call; the model spent its budget on reasoning]"
        ),
        "{stored}"
    );

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn daemon_restarts_truncation_budget_after_a_recovered_step() -> anyhow::Result<()> {
    run_test(
        "daemon_restarts_truncation_budget_after_a_recovered_step",
        daemon_restarts_truncation_budget_after_a_recovered_step_body(),
    )
    .await
}

async fn daemon_restarts_truncation_budget_after_a_recovered_step_body() -> anyhow::Result<()> {
    let dir = temp_dir("long-turn-truncation-budget");
    std::fs::create_dir_all(&dir)?;

    let bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mock = tokio::spawn(alternating_silent_cut_and_tool_provider(
        listener,
        Arc::clone(&bodies),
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
        .request(
            "session.create",
            json!({"name": "long-turn-budget", "cwd": dir}),
        )
        .await?;
    let session_id = created.session.id.clone();
    let submitted: SubmitResult = client
        .request(
            "prompt.submit",
            json!({"session_id": session_id, "text": "work through six steps"}),
        )
        .await?;

    loop {
        let notification = client.next_notification().await?;
        if notification.method == "turn.completed"
            && notification.params["session_id"] == session_id.as_str()
            && notification.params["turn_id"] == submitted.turn_id.as_str()
        {
            assert!(
                notification.params["error"].is_null(),
                "unexpected error: {}",
                notification.params["error"]
            );
            break;
        }
    }

    // Each of the six silent cuts is followed by a successful tool call, so
    // every cut starts a fresh recovery episode. Keeping the whole-turn
    // counters exhausted after the first two cuts used to substitute the
    // opaque marker on the sixth cut and drop the final answer.
    let requests = bodies.lock().await.clone();
    assert_eq!(requests.len(), 13, "six cuts, six steps and a final answer");
    assert!(!requests[2].contains("Recovery after repeated truncation failure"));
    assert!(!requests[10].contains("Recovery after repeated truncation failure"));

    let attached: AttachResult = client
        .request("session.attach", json!({"session_id": session_id}))
        .await?;
    assert!(
        attached
            .events
            .iter()
            .filter(|event| event.kind == EventKind::AssistantMessage)
            .any(|event| event.payload["text"] == "done"),
        "the turn finishes with the final answer"
    );
    assert!(
        !attached
            .events
            .iter()
            .filter(|event| event.kind == EventKind::AssistantMessage)
            .any(|event| event.payload["text"]
                .as_str()
                .is_some_and(|text| text.contains("output token limit"))),
        "a recovered earlier cut must not make a later cut end with a marker"
    );
    assert!(
        attached
            .events
            .iter()
            .filter(|event| event.kind == EventKind::ToolCall)
            .count()
            >= 6,
        "all six recovered steps are executed"
    );
    for step in [2, 4, 6, 8, 10, 12] {
        assert!(
            dir.join(format!("step_{step}.txt")).exists(),
            "step {step} was applied"
        );
    }

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn daemon_recovers_from_a_repeated_silent_cut_with_a_split_prompt() -> anyhow::Result<()> {
    run_test(
        "daemon_recovers_from_a_repeated_silent_cut_with_a_split_prompt",
        daemon_recovers_from_a_repeated_silent_cut_with_a_split_prompt_body(),
    )
    .await
}

async fn daemon_recovers_from_a_repeated_silent_cut_with_a_split_prompt_body() -> anyhow::Result<()>
{
    let dir = temp_dir("silent-cut-recovery");
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join("out.txt"), "before\n")?;

    let bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mock = tokio::spawn(reasoning_cut_then_recovery_tool_provider(
        listener,
        Arc::clone(&bodies),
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
        .request(
            "session.create",
            json!({"name": "recover-silent", "cwd": dir}),
        )
        .await?;
    let session_id = created.session.id.clone();
    let submitted: SubmitResult = client
        .request(
            "prompt.submit",
            json!({"session_id": session_id, "text": "fix out.txt"}),
        )
        .await?;

    loop {
        let notification = client.next_notification().await?;
        if notification.method == "turn.completed"
            && notification.params["session_id"] == session_id.as_str()
            && notification.params["turn_id"] == submitted.turn_id.as_str()
        {
            assert!(
                notification.params["error"].is_null(),
                "unexpected error: {}",
                notification.params["error"]
            );
            break;
        }
    }
    assert_eq!(std::fs::read_to_string(dir.join("out.txt"))?, "fixed\n");

    let requests = bodies.lock().await.clone();
    assert_eq!(
        requests.len(),
        5,
        "three cuts, recovery tool call, final answer"
    );
    assert!(
        requests[3].contains("Recovery after repeated truncation failure")
            && requests[3].contains("split the task")
            && requests[3].contains("one small concrete step"),
        "the cap must hand a failure-recovery prompt to the model: {}",
        requests[3]
    );
    assert!(
        requests[3].contains(r#""reasoning_effort":"none""#),
        "the recovery round keeps lowered reasoning effort: {}",
        requests[3]
    );
    drop(requests);

    let attached: AttachResult = client
        .request("session.attach", json!({"session_id": session_id}))
        .await?;
    assert!(
        attached
            .events
            .iter()
            .filter(|event| event.kind == EventKind::ToolCall)
            .any(|event| event.payload.to_string().contains("call_recover")),
        "the recovery tool call runs after the cap"
    );
    assert!(
        !attached
            .events
            .iter()
            .filter(|event| event.kind == EventKind::AssistantMessage)
            .any(|event| event.payload["text"]
                .as_str()
                .is_some_and(|text| text.contains("output token limit"))),
        "a recovered turn must not store a truncation marker as its final answer"
    );

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn daemon_resumes_a_silent_reasoning_cut_with_a_tool_call() -> anyhow::Result<()> {
    run_test(
        "daemon_resumes_a_silent_reasoning_cut_with_a_tool_call",
        daemon_resumes_a_silent_reasoning_cut_with_a_tool_call_body(),
    )
    .await
}

async fn daemon_resumes_a_silent_reasoning_cut_with_a_tool_call_body() -> anyhow::Result<()> {
    let dir = temp_dir("reasoning-cut-tool");
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join("out.txt"), "before\n")?;

    let bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mock = tokio::spawn(reasoning_cut_then_tool_provider(
        listener,
        Arc::clone(&bodies),
    ));

    let mut config = Config::default();
    config.default_provider_mut().base_url = format!("http://{addr}/v1");
    config.default_provider_mut().model = "gpt-5".to_string();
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
        .request("session.create", json!({"name": "fix-it", "cwd": dir}))
        .await?;
    let session_id = created.session.id.clone();
    let submitted: SubmitResult = client
        .request(
            "prompt.submit",
            json!({"session_id": session_id, "text": "fix out.txt"}),
        )
        .await?;

    loop {
        let notification = client.next_notification().await?;
        if notification.method == "turn.completed"
            && notification.params["session_id"] == session_id.as_str()
            && notification.params["turn_id"] == submitted.turn_id.as_str()
        {
            assert!(
                notification.params["error"].is_null(),
                "unexpected error: {}",
                notification.params["error"]
            );
            break;
        }
    }
    assert_eq!(std::fs::read_to_string(dir.join("out.txt"))?, "fixed\n");

    let bodies = bodies.lock().await;
    assert_eq!(bodies.len(), 3, "cut, tool call, final answer");
    assert!(
        bodies[1].contains("call the appropriate tool if work remains")
            && !bodies[1].contains("write the final answer now"),
        "the rescue prompt must allow tool use: {}",
        bodies[1]
    );
    assert!(
        bodies[0].contains(r#""reasoning_effort":"medium""#),
        "the GPT-5 route starts on its default medium effort: {}",
        bodies[0]
    );
    assert!(
        bodies[1].contains(r#""reasoning_effort":"none""#),
        "the rescue round lowers reasoning effort even for an OpenAI default: {}",
        bodies[1]
    );
    assert!(
        bodies[1].contains(r#""max_completion_tokens":16384"#),
        "the rescue round doubles the completion budget so reasoning can finish: {}",
        bodies[1]
    );
    drop(bodies);

    let attached: AttachResult = client
        .request("session.attach", json!({"session_id": session_id}))
        .await?;
    let assistant = attached
        .events
        .iter()
        .filter(|event| event.kind == EventKind::AssistantMessage)
        .find(|event| event.payload["text"] == "done")
        .expect("final assistant answer");
    assert_eq!(assistant.payload["text"], "done");
    assert!(
        !attached
            .events
            .iter()
            .filter(|event| event.kind == EventKind::AssistantMessage)
            .any(|event| event.payload["text"]
                .as_str()
                .is_some_and(|text| text.contains("output token limit"))),
        "the cut must not be stored as a final refusal"
    );

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn daemon_retries_an_incomplete_tool_call_cut() -> anyhow::Result<()> {
    run_test(
        "daemon_retries_an_incomplete_tool_call_cut",
        daemon_retries_an_incomplete_tool_call_cut_body(),
    )
    .await
}

async fn daemon_retries_an_incomplete_tool_call_cut_body() -> anyhow::Result<()> {
    let dir = temp_dir("incomplete-tool-call");
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join("out.txt"), "before\n")?;

    let bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mock = tokio::spawn(incomplete_tool_call_provider(listener, Arc::clone(&bodies)));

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
        .request("session.create", json!({"name": "retry-patch", "cwd": dir}))
        .await?;
    let session_id = created.session.id.clone();
    let submitted: SubmitResult = client
        .request(
            "prompt.submit",
            json!({"session_id": session_id, "text": "fix out.txt"}),
        )
        .await?;

    loop {
        let notification = client.next_notification().await?;
        if notification.method == "turn.completed"
            && notification.params["session_id"] == session_id.as_str()
            && notification.params["turn_id"] == submitted.turn_id.as_str()
        {
            assert!(
                notification.params["error"].is_null(),
                "unexpected error: {}",
                notification.params["error"]
            );
            break;
        }
    }
    assert_eq!(std::fs::read_to_string(dir.join("out.txt"))?, "fixed\n");

    let bodies = bodies.lock().await;
    assert_eq!(
        bodies.len(),
        3,
        "incomplete call, complete call, final answer"
    );
    assert!(
        bodies[1].contains("incomplete call(s) were discarded")
            && bodies[1].contains("smaller, complete tool call"),
        "the rescue prompt asks for a complete smaller tool call: {}",
        bodies[1]
    );
    assert!(
        !bodies[1]
            .contains("was truncated by the output token limit before any complete tool call"),
        "the failed call must not be fed back as an assistant answer: {}",
        bodies[1]
    );
    drop(bodies);

    let attached: AttachResult = client
        .request("session.attach", json!({"session_id": session_id}))
        .await?;
    assert!(
        !attached
            .events
            .iter()
            .filter(|event| event.kind == EventKind::ToolCall)
            .any(|event| event.payload.to_string().contains("call_bad")),
        "the incomplete call must not be recorded or executed"
    );
    assert!(
        attached
            .events
            .iter()
            .filter(|event| event.kind == EventKind::ToolCall)
            .any(|event| event.payload.to_string().contains("call_fix")),
        "the retried complete call runs"
    );
    assert!(
        !attached
            .events
            .iter()
            .filter(|event| event.kind == EventKind::AssistantMessage)
            .any(|event| event.payload["text"]
                .as_str()
                .is_some_and(|text| text.contains("output token limit"))),
        "the cut must not become a final failure answer"
    );

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn daemon_probes_an_exhausted_quota_once_then_surfaces_it() -> anyhow::Result<()> {
    run_test(
        "daemon_probes_an_exhausted_quota_once_then_surfaces_it",
        daemon_probes_an_exhausted_quota_once_then_surfaces_it_body(),
    )
    .await
}

async fn daemon_probes_an_exhausted_quota_once_then_surfaces_it_body() -> anyhow::Result<()> {
    let dir = temp_dir("quota");
    std::fs::create_dir_all(&dir)?;

    let bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mock = tokio::spawn(quota_provider(listener, Arc::clone(&bodies)));

    let mut config = Config::default();
    config.default_provider_mut().base_url = format!("http://{addr}/v1");
    config.default_provider_mut().model = "mock-model".to_string();
    config.default_provider_mut().api_key = None;
    config.provider_runtime.timeout_secs = 30;
    config.provider_runtime.retry_attempts = 3;
    config.provider_runtime.retry_base_ms = 1;
    config.provider_runtime.retry_max_secs = 1;

    let socket = dir.join("eix.sock");
    let data_dir = dir.join("data");
    let daemon = TempDaemon::spawn(eixd::run(config, socket.clone(), data_dir), socket.clone());

    let mut client = connect(&socket).await?;
    let _: HelloResult = client.request("hello", Value::Null).await?;
    let created: SessionResult = client
        .request("session.create", json!({"name": "quota", "cwd": dir}))
        .await?;
    let session_id = created.session.id.clone();
    let submitted: SubmitResult = client
        .request(
            "prompt.submit",
            json!({"session_id": session_id, "text": "hello"}),
        )
        .await?;

    let mut retries = 0;
    let completed = loop {
        let notification = client.next_notification().await?;
        if notification.method == "turn.completed"
            && notification.params["session_id"] == session_id.as_str()
            && notification.params["turn_id"] == submitted.turn_id.as_str()
        {
            break notification.params.clone();
        }
        if notification.method == "turn.retrying" {
            // A depleted quota draws exactly one slow probe: a rotated key with
            // credits or a topped-up plan recovers here, and a genuinely empty
            // account is surfaced right after instead of being hammered.
            assert_eq!(notification.params["kind"], "quota");
            retries += 1;
        }
    };

    let error = completed["error"].as_str().unwrap_or_default();
    assert!(error.contains("quota"), "{error}");
    assert_eq!(retries, 1, "the quota probe was not attempted");
    assert_eq!(bodies.lock().await.len(), 2);

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn daemon_retries_a_rejected_key_once_then_surfaces_it() -> anyhow::Result<()> {
    run_test(
        "daemon_retries_a_rejected_key_once_then_surfaces_it",
        daemon_retries_a_rejected_key_once_then_surfaces_it_body(),
    )
    .await
}

async fn daemon_retries_a_rejected_key_once_then_surfaces_it_body() -> anyhow::Result<()> {
    let dir = temp_dir("auth");
    std::fs::create_dir_all(&dir)?;

    let bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mock = tokio::spawn(bad_key_provider(listener, Arc::clone(&bodies)));

    let mut config = Config::default();
    config.default_provider_mut().base_url = format!("http://{addr}/v1");
    config.default_provider_mut().model = "mock-model".to_string();
    config.default_provider_mut().api_key = None;
    config.provider_runtime.timeout_secs = 30;
    config.provider_runtime.retry_attempts = 5;
    config.provider_runtime.retry_base_ms = 1;
    config.provider_runtime.retry_max_secs = 1;

    let socket = dir.join("eix.sock");
    let data_dir = dir.join("data");
    let daemon = TempDaemon::spawn(eixd::run(config, socket.clone(), data_dir), socket.clone());

    let mut client = connect(&socket).await?;
    let _: HelloResult = client.request("hello", Value::Null).await?;
    let created: SessionResult = client
        .request("session.create", json!({"name": "auth", "cwd": dir}))
        .await?;
    let session_id = created.session.id.clone();
    let submitted: SubmitResult = client
        .request(
            "prompt.submit",
            json!({"session_id": session_id, "text": "hello"}),
        )
        .await?;

    let mut retries = 0;
    let completed = loop {
        let notification = client.next_notification().await?;
        if notification.method == "turn.completed"
            && notification.params["session_id"] == session_id.as_str()
            && notification.params["turn_id"] == submitted.turn_id.as_str()
        {
            break notification.params.clone();
        }
        if notification.method == "turn.retrying" {
            // The same key stays rejected, so exactly one retry covers the
            // gateway-rotated-key case and the error is surfaced after it.
            assert_eq!(notification.params["kind"], "auth");
            retries += 1;
        }
    };

    let error = completed["error"].as_str().unwrap_or_default();
    assert!(error.contains("API key"), "{error}");
    assert_eq!(retries, 1, "a rejected key must be retried exactly once");
    assert_eq!(bodies.lock().await.len(), 2);

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}
