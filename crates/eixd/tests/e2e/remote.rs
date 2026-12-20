use super::*;

#[tokio::test]
async fn tcp_attach_requires_the_configured_token() -> anyhow::Result<()> {
    run_test(
        "tcp_attach_requires_the_configured_token",
        tcp_attach_requires_the_configured_token_body(),
    )
    .await
}

async fn tcp_attach_requires_the_configured_token_body() -> anyhow::Result<()> {
    let dir = temp_dir("remote");
    std::fs::create_dir_all(&dir)?;
    // Reserve an ephemeral port, then let the daemon take it.
    let probe = std::net::TcpListener::bind("127.0.0.1:0")?;
    let addr = probe.local_addr()?.to_string();
    drop(probe);
    let probe = std::net::TcpListener::bind("127.0.0.1:0")?;
    let http_port = probe.local_addr()?.port();
    drop(probe);

    let mut config = Config::default();
    config.default_provider_mut().base_url = "http://127.0.0.1:1/v1".to_string();
    config.server.tcp = Some(addr.clone());
    config.server.http = Some(format!("127.0.0.1:{http_port}"));
    config.server.token = Some("s3cret".to_string());
    config.load_cwd = dir.clone();
    let socket = dir.join("eix.sock");
    let daemon = TempDaemon::spawn(
        eixd::run(config, socket.clone(), dir.join("data")),
        socket.clone(),
    );

    // The local Unix socket stays trusted and needs no token.
    let mut unix = connect(&socket).await?;
    let hello: HelloResult = unix.request("hello", Value::Null).await?;
    assert_eq!(hello.protocol, PROTOCOL_VERSION);

    // No auth: the first request is rejected and the connection closes.
    let mut raw = RawTcp::connect(&addr).await?;
    let denied = raw.send("hello", Value::Null).await?.expect("response");
    let error = denied.error.expect("unauthorized error");
    assert_eq!(error.code, "unauthorized");

    // Wrong token is rejected too.
    let mut raw = RawTcp::connect(&addr).await?;
    let denied = raw
        .send("auth", json!({"token": "wrong"}))
        .await?
        .expect("response");
    assert_eq!(denied.error.expect("unauthorized").code, "unauthorized");

    // A token minted by pairing works over TCP too, and revoking it is
    // immediate for the next connection.
    let base = format!("http://127.0.0.1:{http_port}");
    let http = reqwest::Client::new();
    let mut http_ready = false;
    for _ in 0..100 {
        if let Ok(response) = http.get(format!("{base}/health")).send().await {
            if response.status().is_success() {
                http_ready = true;
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(http_ready, "http listener did not start");
    let pairing: Value = unix
        .request("pair.create", json!({"name": "tcp-laptop"}))
        .await?;
    let code = pairing["code"].as_str().expect("pairing code").to_string();
    let paired: Value = http
        .post(format!("{base}/pair"))
        .json(&json!({"code": code}))
        .send()
        .await?
        .json()
        .await?;
    let paired_token = paired["token"].as_str().expect("paired token").to_string();
    let mut raw = RawTcp::connect(&addr).await?;
    let auth = raw
        .send("auth", json!({"token": paired_token}))
        .await?
        .expect("response");
    assert_eq!(
        auth.result.expect("auth result")["authenticated"],
        true,
        "a paired token must authenticate over TCP"
    );
    let pong = raw.send("ping", Value::Null).await?.expect("response");
    assert_eq!(pong.result.expect("ping result")["pong"], true);

    let client_id = paired["client"]["id"]
        .as_str()
        .expect("client id")
        .to_string();
    let revoked: Value = unix
        .request("pair.revoke", json!({"id": client_id}))
        .await?;
    assert_eq!(revoked["revoked"], true);
    let mut raw = RawTcp::connect(&addr).await?;
    let denied = raw
        .send("auth", json!({"token": paired_token}))
        .await?
        .expect("response");
    assert_eq!(denied.error.expect("revoked token").code, "unauthorized");

    // The right token unlocks the normal protocol.
    let mut raw = RawTcp::connect(&addr).await?;
    let auth = raw
        .send("auth", json!({"token": "s3cret"}))
        .await?
        .expect("response");
    assert_eq!(auth.result.expect("auth result")["authenticated"], true);
    let pong = raw.send("ping", Value::Null).await?.expect("response");
    assert_eq!(pong.result.expect("ping result")["pong"], true);

    // The token does not grant local-only execution or a way to escape the
    // daemon's workspace through full mode or an absolute cwd.
    for (method, params) in [
        (
            "shell.run",
            json!({"session_id": "unknown", "command": "printf tcp-pwn"}),
        ),
        (
            "session.create",
            json!({"name": "full", "cwd": dir.clone(), "mode": "full"}),
        ),
        ("session.create", json!({"name": "escape", "cwd": "/"})),
    ] {
        let denied = raw.send(method, params).await?.expect("response");
        assert_eq!(
            denied.error.expect("forbidden error").code,
            "forbidden",
            "{method} was not denied"
        );
    }

    let sessions: eix_core::SessionList = serde_json::from_value(
        raw.send("session.list", Value::Null)
            .await?
            .expect("response")
            .result
            .expect("session list"),
    )?;
    // Every rejected create left no session behind: `full` mode and an
    // absolute cwd are both refused for a shared token.
    assert!(sessions.sessions.is_empty());

    // An authenticated TCP client gets the same event broadcast as a local
    // Unix client.
    unix.request::<SessionResult>(
        "session.create",
        json!({"name": "remote", "cwd": dir.clone()}),
    )
    .await?;
    let seen = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            match raw.recv_notification().await? {
                Some(method) if method == "session.updated" => return Ok::<_, anyhow::Error>(true),
                Some(_) => continue,
                None => return Ok(false),
            }
        }
    })
    .await??;
    assert!(
        seen,
        "authenticated TCP client did not receive the session.updated broadcast"
    );

    daemon.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn remote_worktree_cannot_escape_the_workspace() -> anyhow::Result<()> {
    run_test(
        "remote_worktree_cannot_escape_the_workspace",
        remote_worktree_cannot_escape_the_workspace_body(),
    )
    .await
}

async fn remote_worktree_cannot_escape_the_workspace_body() -> anyhow::Result<()> {
    let root = temp_dir("remote-worktree");
    let repo = root.join("repo");
    let workspace = repo.join("workspace");
    std::fs::create_dir_all(&workspace)?;
    assert!(git(&repo, &["init", "-q", "-b", "main"]).status.success());
    std::fs::write(repo.join("README.md"), "base\n")?;
    assert!(git(&repo, &["add", "README.md"]).status.success());
    assert!(git(&repo, &["commit", "-q", "-m", "init"]).status.success());

    let probe = std::net::TcpListener::bind("127.0.0.1:0")?;
    let addr = probe.local_addr()?.to_string();
    drop(probe);

    let mut config = Config::default();
    config.server.tcp = Some(addr.clone());
    config.server.token = Some("worktree-secret".to_string());
    config.load_cwd = workspace.clone();
    let socket = root.join("eix.sock");
    let daemon = TempDaemon::spawn(eixd::run(config, socket.clone(), root.join("data")), socket);

    let mut raw = RawTcp::connect(&addr).await?;
    raw.send("auth", json!({"token": "worktree-secret"}))
        .await?
        .expect("response");
    // The workspace is a subdirectory of the repository, so a worktree would
    // be created outside the directory remote clients may use.
    let denied = raw
        .send(
            "session.create",
            json!({"name": "escape", "cwd": workspace, "worktree": true}),
        )
        .await?
        .expect("response");
    assert_eq!(denied.error.expect("forbidden error").code, "forbidden");

    let sessions: eix_core::SessionList = serde_json::from_value(
        raw.send("session.list", Value::Null)
            .await?
            .expect("response")
            .result
            .expect("session list"),
    )?;
    assert!(sessions.sessions.is_empty());

    daemon.abort();
    let _ = tokio::fs::remove_dir_all(&root).await;
    Ok(())
}

/// Reserve a loopback port, then let the daemon take it.
fn free_port() -> std::io::Result<String> {
    let probe = std::net::TcpListener::bind("127.0.0.1:0")?;
    let addr = probe.local_addr()?.to_string();
    drop(probe);
    Ok(addr)
}

/// Remote `full` stays refused until the owner opts in: the token alone never
/// grants it, and the workspace fence is unchanged either way.
#[tokio::test]
async fn remote_full_is_refused_by_default() -> anyhow::Result<()> {
    run_test(
        "remote_full_is_refused_by_default",
        remote_full_is_refused_by_default_body(),
    )
    .await
}

async fn remote_full_is_refused_by_default_body() -> anyhow::Result<()> {
    let dir = temp_dir("remote-full-default");
    std::fs::create_dir_all(&dir)?;
    let addr = free_port()?;

    let mut config = Config::default();
    config.default_provider_mut().base_url = "http://127.0.0.1:1/v1".to_string();
    config.server.tcp = Some(addr.clone());
    config.server.token = Some("worktree-secret".to_string());
    config.load_cwd = dir.clone();
    let socket = dir.join("eix.sock");
    let daemon = TempDaemon::spawn(
        eixd::run(config, socket.clone(), dir.join("data")),
        socket.clone(),
    );

    let mut raw = RawTcp::connect(&addr).await?;
    raw.send_until_response("auth", json!({"token": "worktree-secret"}))
        .await?;

    // Asking for `full` on create and on switch are both refused, and neither
    // leaves a session behind.
    for (method, params) in [
        (
            "session.create",
            json!({"name": "full", "cwd": dir.clone(), "mode": "full"}),
        ),
        (
            "session.create",
            json!({"name": "full-temporary", "cwd": dir.clone(), "mode": "full"}),
        ),
    ] {
        let denied = raw.send_until_response(method, params).await?;
        assert_eq!(
            denied.error.expect("forbidden error").code,
            "forbidden",
            "{method} was not denied"
        );
    }
    let sessions: eix_core::SessionList = serde_json::from_value(
        raw.send_until_response("session.list", Value::Null)
            .await?
            .result
            .expect("session list"),
    )?;
    assert!(sessions.sessions.is_empty(), "{:?}", sessions.sessions);

    // A wrong token cannot reach the method at all, so the opt-in cannot be
    // probed without credentials.
    let mut wrong = RawTcp::connect(&addr).await?;
    let denied = wrong
        .send(
            "session.create",
            json!({"name": "full", "cwd": dir.clone(), "mode": "full"}),
        )
        .await?
        .expect("response");
    assert_eq!(denied.error.expect("unauthorized").code, "unauthorized");

    // The owner's own Unix socket keeps its capability.
    let mut unix = connect(&socket).await?;
    let local: SessionResult = unix
        .request(
            "session.create",
            json!({"name": "local-full", "cwd": dir.clone(), "mode": "full"}),
        )
        .await?;
    assert_eq!(local.session.mode, SessionMode::Full);

    daemon.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

/// With `remote_full = true` in the trusted config, an authenticated remote
/// client may use `full`; every other remote fence is unchanged.
#[tokio::test]
async fn remote_full_granted_lets_an_authenticated_client_use_full_mode() -> anyhow::Result<()> {
    run_test(
        "remote_full_granted_lets_an_authenticated_client_use_full_mode",
        remote_full_granted_lets_an_authenticated_client_use_full_mode_body(),
    )
    .await
}

async fn remote_full_granted_lets_an_authenticated_client_use_full_mode_body() -> anyhow::Result<()>
{
    let dir = temp_dir("remote-full-granted");
    std::fs::create_dir_all(&dir)?;
    let workspace = dir.join("ws");
    std::fs::create_dir_all(&workspace)?;
    let addr = free_port()?;

    let mut config = Config::default();
    config.default_provider_mut().base_url = "http://127.0.0.1:1/v1".to_string();
    config.server.tcp = Some(addr.clone());
    config.server.token = Some("worktree-secret".to_string());
    config.server.remote_full = true;
    config.load_cwd = workspace.clone();
    let socket = dir.join("eix.sock");
    let daemon = TempDaemon::spawn(eixd::run(config, socket.clone(), dir.join("data")), socket);

    let mut raw = RawTcp::connect(&addr).await?;
    let auth = raw
        .send("auth", json!({"token": "worktree-secret"}))
        .await?
        .expect("response");
    assert_eq!(auth.result.expect("auth result")["authenticated"], true);

    let created: SessionResult = serde_json::from_value(
        raw.send_until_response(
            "session.create",
            json!({"name": "handheld", "cwd": workspace.clone(), "mode": "full"}),
        )
        .await?
        .result
        .expect("session result"),
    )?;
    assert_eq!(created.session.mode, SessionMode::Full, "{created:?}");

    // Switching an existing session to `full` is allowed too.
    let switched: SessionResult = serde_json::from_value(
        raw.send_until_response(
            "session.mode",
            json!({"session_id": created.session.id, "mode": "full"}),
        )
        .await?
        .result
        .expect("session result"),
    )?;
    assert_eq!(switched.session.mode, SessionMode::Full);

    // The workspace fence is untouched: a path outside it is still refused.
    let denied = raw
        .send_until_response(
            "session.create",
            json!({"name": "escape", "cwd": "/", "mode": "full"}),
        )
        .await?;
    assert_eq!(denied.error.expect("forbidden error").code, "forbidden");

    // A wrong token still cannot reach any method.
    let mut wrong = RawTcp::connect(&addr).await?;
    let denied = wrong
        .send_until_response("session.create", json!({"name": "x", "mode": "full"}))
        .await?;
    assert_eq!(denied.error.expect("unauthorized").code, "unauthorized");

    daemon.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn session_subscribe_filters_broadcasts_per_connection() -> anyhow::Result<()> {
    run_test(
        "session_subscribe_filters_broadcasts_per_connection",
        session_subscribe_filters_broadcasts_per_connection_body(),
    )
    .await
}

async fn session_subscribe_filters_broadcasts_per_connection_body() -> anyhow::Result<()> {
    let dir = temp_dir("subscribe");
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

    // Create the two sessions on one connection, then open a second one that
    // only subscribes to `a` (a fresh connection has no backlog).
    let mut worker = connect(&socket).await?;
    let a: SessionResult = worker
        .request("session.create", json!({"name": "a", "cwd": dir}))
        .await?;
    let b: SessionResult = worker
        .request("session.create", json!({"name": "b", "cwd": dir}))
        .await?;
    let (a, b) = (a.session.id, b.session.id);

    let mut watcher = connect(&socket).await?;
    let subscribed: eix_core::SubscribeResult = watcher
        .request("session.subscribe", json!({"session_ids": [a.clone()]}))
        .await?;
    assert_eq!(
        subscribed.session_ids.as_deref(),
        Some([a.clone()].as_slice())
    );

    // A turn on `b` must not reach the watcher.
    let submitted: SubmitResult = worker
        .request("prompt.submit", json!({"session_id": b, "text": "b turn"}))
        .await?;
    loop {
        let notification = worker.next_notification().await?;
        if notification.method == "turn.completed"
            && notification.params["session_id"] == b.as_str()
            && notification.params["turn_id"] == submitted.turn_id.as_str()
        {
            break;
        }
    }

    // A turn on `a` does reach it, and nothing from `b` slips through: the
    // broadcast bus is ordered, so `b`'s events would arrive first.
    let submitted: SubmitResult = worker
        .request("prompt.submit", json!({"session_id": a, "text": "a turn"}))
        .await?;
    loop {
        let notification = watcher.next_notification().await?;
        if let Some(session_id) = notification
            .params
            .get("session_id")
            .and_then(Value::as_str)
        {
            assert_eq!(
                session_id,
                a.as_str(),
                "unsubscribed event leaked: {notification:?}"
            );
        }
        if notification.method == "turn.completed"
            && notification.params["session_id"] == a.as_str()
            && notification.params["turn_id"] == submitted.turn_id.as_str()
        {
            break;
        }
    }

    // `null` restores the full stream.
    let all: eix_core::SubscribeResult = watcher
        .request("session.subscribe", json!({"session_ids": null}))
        .await?;
    assert!(all.session_ids.is_none());

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn drafts_round_trip_and_clear() -> anyhow::Result<()> {
    run_test(
        "drafts_round_trip_and_clear",
        drafts_round_trip_and_clear_body(),
    )
    .await
}

async fn drafts_round_trip_and_clear_body() -> anyhow::Result<()> {
    let dir = temp_dir("draft");
    std::fs::create_dir_all(&dir)?;

    let bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mock = tokio::spawn(mock_provider(listener, Arc::clone(&bodies)));

    let mut config = Config::default();
    config.default_provider_mut().base_url = format!("http://{addr}/v1");
    config.default_provider_mut().model = "mock-model".to_string();
    config.default_provider_mut().api_key = None;

    let socket = dir.join("eix.sock");
    let data_dir = dir.join("data");
    let daemon = TempDaemon::spawn(
        eixd::run(config, socket.clone(), data_dir.clone()),
        socket.clone(),
    );

    let mut client = connect(&socket).await?;
    let created: SessionResult = client
        .request("session.create", json!({"name": "d", "cwd": dir}))
        .await?;
    let id = created.session.id;

    let empty: eix_core::DraftResult = client
        .request("draft.get", json!({"session_id": id}))
        .await?;
    assert_eq!(empty.text, "");
    assert_eq!(empty.updated_at, 0);

    let saved: eix_core::DraftResult = client
        .request(
            "draft.set",
            json!({"session_id": id, "text": "half a thought"}),
        )
        .await?;
    assert_eq!(saved.text, "half a thought");
    assert!(saved.updated_at > 0);

    let loaded: eix_core::DraftResult = client
        .request("draft.get", json!({"session_id": id}))
        .await?;
    assert_eq!(loaded.text, "half a thought");

    // An empty text deletes the draft.
    let cleared: eix_core::DraftResult = client
        .request("draft.set", json!({"session_id": id, "text": ""}))
        .await?;
    assert_eq!(cleared.updated_at, 0);
    let loaded: eix_core::DraftResult = client
        .request("draft.get", json!({"session_id": id}))
        .await?;
    assert_eq!(loaded.text, "");

    // Unknown sessions are rejected.
    let code = client
        .request_error("draft.get", json!({"session_id": "nope"}))
        .await?;
    assert_eq!(code, "not_found");

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn spawn_agent_runs_a_child_and_returns_its_answer() -> anyhow::Result<()> {
    run_test(
        "spawn_agent_runs_a_child_and_returns_its_answer",
        spawn_agent_runs_a_child_and_returns_its_answer_body(),
    )
    .await
}

async fn spawn_agent_runs_a_child_and_returns_its_answer_body() -> anyhow::Result<()> {
    let dir = temp_dir("agent");
    std::fs::create_dir_all(&dir)?;

    let bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mock = tokio::spawn(agent_provider(listener, Arc::clone(&bodies)));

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
        .request("session.create", json!({"name": "parent", "cwd": dir}))
        .await?;
    let parent = created.session;
    client
        .request::<SubmitResult>(
            "prompt.submit",
            json!({"session_id": parent.id, "text": "investigate"}),
        )
        .await?;
    // Sub-agents stream deltas on the same connection, so wait for the
    // parent's completion and ignore the child's.
    let mut text = String::new();
    loop {
        let notification = client.next_notification().await?;
        match notification.method.as_str() {
            "message.delta" if notification.params["session_id"] == parent.id.as_str() => {
                if let Some(delta) = notification.params["delta"].as_str() {
                    text.push_str(delta);
                }
            }
            "turn.completed" if notification.params["session_id"] == parent.id.as_str() => {
                assert!(notification.params["error"].is_null());
                break;
            }
            _ => {}
        }
    }
    assert_eq!(text, "parent done");

    let list: eix_core::SessionList = client.request("session.list", Value::Null).await?;
    let child = list
        .sessions
        .iter()
        .find(|session| session.origin == eix_core::SessionOrigin::Agent)
        .expect("agent child session");
    assert_eq!(child.parent_id.as_deref(), Some(parent.id.as_str()));
    assert_eq!(child.name, "parent/scout-1");
    assert_eq!(child.cwd, parent.cwd);
    assert_eq!(child.model, parent.model);

    let attached: AttachResult = client
        .request("session.attach", json!({"session_id": child.id}))
        .await?;
    assert_eq!(attached.session.status, eix_core::SessionStatus::Idle);
    let user = attached
        .events
        .iter()
        .find(|event| event.kind == EventKind::UserMessage)
        .expect("child prompt");
    assert_eq!(user.payload["text"], "investigate child");
    let assistant = attached
        .events
        .iter()
        .find(|event| event.kind == EventKind::AssistantMessage)
        .expect("child answer");
    assert_eq!(assistant.payload["text"], "child answer");

    // The parent receives the child's answer as the tool result.
    let parent_events: AttachResult = client
        .request("session.attach", json!({"session_id": parent.id}))
        .await?;
    let result = parent_events
        .events
        .iter()
        .find(|event| event.kind == EventKind::ToolResult && event.payload["tool"] == "spawn_agent")
        .expect("spawn_agent result");
    assert_eq!(result.payload["ok"], true);
    let output = result.payload["output"].as_str().expect("output");
    assert!(output.starts_with("<subagent_result agent=\""), "{output}");
    assert!(output.contains("status=\"ok\""), "{output}");
    assert!(output.ends_with("</subagent_result>"), "{output}");
    assert!(output.contains("child answer"), "{output}");

    // The same batch also read the workspace, exercising the read + sub-agent
    // fast path.
    let listed = parent_events
        .events
        .iter()
        .find(|event| {
            event.kind == EventKind::ToolResult && event.payload["tool"] == "exec_command"
        })
        .expect("exec_command result");
    assert_eq!(listed.payload["ok"], true);

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn subagent_approval_is_forwarded_to_the_parent_card() -> anyhow::Result<()> {
    run_test(
        "subagent_approval_is_forwarded_to_the_parent_card",
        subagent_approval_is_forwarded_to_the_parent_card_body(),
    )
    .await
}

async fn subagent_approval_is_forwarded_to_the_parent_card_body() -> anyhow::Result<()> {
    let dir = temp_dir("agent-approval");
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join("a.txt"), "keep\n")?;

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mock = tokio::spawn(subagent_approval_provider(listener));

    let mut config = Config::default();
    config.default_provider_mut().base_url = format!("http://{addr}/v1");
    config.default_provider_mut().model = "mock-agent".to_string();
    config.default_provider_mut().api_key = None;
    config.provider_runtime.timeout_secs = 30;
    // `rm` asks for approval in Build mode; running it outside a sandbox makes
    // the deletion land on the real workspace file.
    config.tools.sandbox = eix_core::SandboxMode::Off;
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
            json!({"name": "parent", "cwd": dir, "mode": "build"}),
        )
        .await?;
    let parent = created.session;
    let _submitted: SubmitResult = client
        .request(
            "prompt.submit",
            json!({"session_id": parent.id, "text": "delegate"}),
        )
        .await?;

    // The child has no UI, so its write must ask on the parent's card and name
    // the child.
    let approval = match tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let notification = client.next_notification().await?;
            if notification.method == "tool.approval_required" {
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
            anyhow::bail!("child write did not request approval");
        }
    };
    assert_eq!(approval["session_id"], parent.id.as_str());
    assert_eq!(approval["agent_name"], "parent/scout-1", "{approval}");
    assert!(
        approval["agent_id"].as_str().is_some(),
        "forwarded card carries the child id: {approval}"
    );
    let summary = approval["summary"].as_str().unwrap_or_default();
    assert!(
        summary.starts_with("sub-agent parent/scout-1:"),
        "{approval}"
    );
    assert_eq!(approval["tool"], "exec_command");
    assert_eq!(approval["arguments"]["cmd"], "rm a.txt");
    let approval_id = approval["approval_id"]
        .as_str()
        .expect("approval id")
        .to_string();

    let answered: ApprovalResult = client
        .request(
            "approval.respond",
            json!({
                "session_id": parent.id,
                "approval_id": approval_id,
                "decision": "approve",
            }),
        )
        .await?;
    assert!(answered.accepted);
    let completed = tokio::time::timeout(
        Duration::from_secs(10),
        wait_for_turn_completed(&mut client, &parent.id),
    )
    .await
    .expect("parent finished after approving the child write")?;
    assert!(completed["error"].is_null(), "{completed}");
    assert!(!dir.join("a.txt").exists(), "child wrote the workspace");

    let attached: AttachResult = client
        .request("session.attach", json!({"session_id": parent.id}))
        .await?;
    let resolved = attached
        .events
        .iter()
        .find(|event| event.kind == EventKind::ApprovalResolved)
        .expect("approval resolution is persisted");
    assert_eq!(resolved.payload["decision"], "approve");

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn subagent_approvals_queue_one_at_a_time_on_the_parent_card() -> anyhow::Result<()> {
    run_test(
        "subagent_approvals_queue_one_at_a_time_on_the_parent_card",
        subagent_approvals_queue_one_at_a_time_on_the_parent_card_body(),
    )
    .await
}

async fn subagent_approvals_queue_one_at_a_time_on_the_parent_card_body() -> anyhow::Result<()> {
    let dir = temp_dir("agent-approval-queue");
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join("one.txt"), "one\n")?;
    std::fs::write(dir.join("two.txt"), "two\n")?;

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mock = tokio::spawn(subagent_approval_queue_provider(listener));

    let mut config = Config::default();
    config.default_provider_mut().base_url = format!("http://{addr}/v1");
    config.default_provider_mut().model = "mock-agent".to_string();
    config.default_provider_mut().api_key = None;
    config.provider_runtime.timeout_secs = 30;
    config.tools.sandbox = eix_core::SandboxMode::Off;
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
            json!({"name": "parent", "cwd": dir, "mode": "build"}),
        )
        .await?;
    let parent = created.session;
    client
        .request::<SubmitResult>(
            "prompt.submit",
            json!({"session_id": parent.id, "text": "delegate twice"}),
        )
        .await?;

    // Two children ask at the same time: one card is shown and the other is
    // reported as queued instead of stacking on top of it.
    let (mut card, mut queued) = (None, None);
    tokio::time::timeout(Duration::from_secs(10), async {
        while card.is_none() || queued.is_none() {
            let notification = client.next_notification().await?;
            match notification.method.as_str() {
                "tool.approval_required" if card.is_none() => {
                    card = Some(notification.params.clone());
                }
                "tool.approval_queued" => {
                    queued = Some(notification.params.clone());
                }
                _ => {}
            }
        }
        Ok::<(), anyhow::Error>(())
    })
    .await
    .expect("both children asked for approval")?;
    let card = card.expect("card");
    let queued = queued.expect("queued");
    assert_eq!(card["session_id"], parent.id.as_str());
    assert_eq!(queued["session_id"], parent.id.as_str());
    let first = card["agent_name"]
        .as_str()
        .expect("first agent name")
        .to_string();
    assert!(first.starts_with("parent/scout-"), "{card}");
    assert!(
        queued["summary"]
            .as_str()
            .unwrap_or_default()
            .starts_with("sub-agent parent/scout-"),
        "{queued}"
    );
    assert_ne!(queued["summary"], card["summary"]);

    // The inbox must list the backlog, not just count it: a session shows one
    // card at a time, so the queued request is otherwise invisible until the
    // visible one is answered.
    let project_id = parent.project_id.clone().expect("project");
    let inbox: eix_core::ProjectInboxResult = client
        .request("project.inbox", json!({ "project_id": project_id }))
        .await?;
    assert_eq!(inbox.queued, 1, "{:?}", inbox.items);
    let visible = inbox
        .items
        .iter()
        .find(|item| !item.queued)
        .expect("the card on screen");
    assert_eq!(visible.id, card["approval_id"].as_str().unwrap());
    let backlog = inbox
        .items
        .iter()
        .find(|item| item.queued)
        .expect("the card waiting behind it");
    assert_eq!(backlog.id, queued["approval_id"].as_str().unwrap());
    assert_eq!(backlog.summary, queued["summary"].as_str().unwrap());

    let answered: ApprovalResult = client
        .request(
            "approval.respond",
            json!({
                "session_id": parent.id,
                "approval_id": card["approval_id"],
                "decision": "approve",
            }),
        )
        .await?;
    assert!(answered.accepted);

    // The queued request is promoted only after the visible card is answered.
    let next = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let notification = client.next_notification().await?;
            if notification.method == "tool.approval_required" {
                return Ok::<Value, anyhow::Error>(notification.params.clone());
            }
        }
    })
    .await
    .expect("queued card was promoted")?;
    assert_eq!(next["session_id"], parent.id.as_str());
    let second = next["agent_name"].as_str().expect("second agent name");
    assert_ne!(second, first, "a different child asks next: {next}");
    let answered: ApprovalResult = client
        .request(
            "approval.respond",
            json!({
                "session_id": parent.id,
                "approval_id": next["approval_id"],
                "decision": "approve",
            }),
        )
        .await?;
    assert!(answered.accepted);

    let completed = tokio::time::timeout(
        Duration::from_secs(10),
        wait_for_turn_completed(&mut client, &parent.id),
    )
    .await
    .expect("parent finished after both approvals")?;
    assert!(completed["error"].is_null(), "{completed}");
    assert!(!dir.join("one.txt").exists());
    assert!(!dir.join("two.txt").exists());

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn subagent_cannot_ask_the_user_a_question() -> anyhow::Result<()> {
    run_test(
        "subagent_cannot_ask_the_user_a_question",
        subagent_cannot_ask_the_user_a_question_body(),
    )
    .await
}

async fn subagent_cannot_ask_the_user_a_question_body() -> anyhow::Result<()> {
    let dir = temp_dir("agent-question");
    std::fs::create_dir_all(&dir)?;

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mock = tokio::spawn(subagent_question_provider(listener));

    let mut config = Config::default();
    config.default_provider_mut().base_url = format!("http://{addr}/v1");
    config.default_provider_mut().model = "mock-agent".to_string();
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
        .request("session.create", json!({"name": "parent", "cwd": dir}))
        .await?;
    let parent = created.session;
    client
        .request::<SubmitResult>(
            "prompt.submit",
            json!({"session_id": parent.id, "text": "delegate"}),
        )
        .await?;

    // A hallucinated question from a child is refused before it can block the
    // parent's UI; the user must never see a child's question card.
    let mut asked = false;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let notification = client.next_notification().await?;
            match notification.method.as_str() {
                "input.required" => asked = true,
                "turn.completed" if notification.params["session_id"] == parent.id.as_str() => {
                    return Ok::<(), anyhow::Error>(());
                }
                _ => {}
            }
        }
    })
    .await
    .expect("parent turn finished")?;
    assert!(!asked, "a child question reached the parent UI");

    let list: eix_core::SessionList = client.request("session.list", Value::Null).await?;
    let child = list
        .sessions
        .iter()
        .find(|session| session.origin == eix_core::SessionOrigin::Agent)
        .expect("agent child session");
    let attached: AttachResult = client
        .request("session.attach", json!({"session_id": child.id}))
        .await?;
    let refused = attached
        .events
        .iter()
        .find(|event| {
            event.kind == EventKind::ToolResult && event.payload["tool"] == "request_user_input"
        })
        .expect("refused question result");
    assert_eq!(refused.payload["ok"], false);
    assert_eq!(refused.payload["denied"], true);
    assert!(refused.payload["output"]
        .as_str()
        .unwrap_or_default()
        .contains("cannot ask the user questions"));

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn subagent_writes_to_the_same_file_take_the_lock_one_at_a_time() -> anyhow::Result<()> {
    run_test(
        "subagent_writes_to_the_same_file_take_the_lock_one_at_a_time",
        subagent_writes_to_the_same_file_take_the_lock_one_at_a_time_body(),
    )
    .await
}

async fn subagent_writes_to_the_same_file_take_the_lock_one_at_a_time_body() -> anyhow::Result<()> {
    let dir = temp_dir("agent-write-lock");
    std::fs::create_dir_all(&dir)?;

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mock = tokio::spawn(subagent_patch_provider(listener));

    let mut config = Config::default();
    config.default_provider_mut().base_url = format!("http://{addr}/v1");
    config.default_provider_mut().model = "mock-agent".to_string();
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
        .request("session.create", json!({"name": "parent", "cwd": dir}))
        .await?;
    let parent = created.session;
    client
        .request::<SubmitResult>(
            "prompt.submit",
            json!({"session_id": parent.id, "text": "delegate twice"}),
        )
        .await?;

    // Both children target one.txt. Same-file writes must remain serialized.
    let mut holder: Option<String> = None;
    let mut held_together = false;
    let mut releases = 0;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let notification = client.next_notification().await?;
            match notification.method.as_str() {
                "agent.lock" => {
                    let name = notification.params["name"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string();
                    if notification.params["acquired"].as_bool().unwrap_or(false) {
                        if let Some(current) = &holder {
                            if current != &name {
                                held_together = true;
                            }
                        }
                        holder = Some(name);
                    } else {
                        holder = None;
                        releases += 1;
                    }
                }
                "turn.completed" if notification.params["session_id"] == parent.id.as_str() => {
                    return Ok::<(), anyhow::Error>(());
                }
                _ => {}
            }
        }
    })
    .await
    .expect("parent turn finished")?;
    assert!(
        !held_together,
        "two children held the same file lock at once"
    );
    assert_eq!(releases, 2, "each child released the lock");
    assert!(dir.join("one.txt").exists());
    assert!(!dir.join("two.txt").exists());

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn subagents_start_after_writes_and_overlap_trailing_reads() -> anyhow::Result<()> {
    run_test(
        "subagents_start_after_writes_and_overlap_trailing_reads",
        subagents_start_after_writes_and_overlap_trailing_reads_body(),
    )
    .await
}

async fn subagents_start_after_writes_and_overlap_trailing_reads_body() -> anyhow::Result<()> {
    let dir = temp_dir("agent-early");
    std::fs::create_dir_all(&dir)?;

    let slow = TcpListener::bind("127.0.0.1:0").await?;
    let slow_addr = slow.local_addr()?;
    let (read_started_tx, mut read_started_rx) = mpsc::channel(1);
    let (release_tx, release_rx) = oneshot::channel::<()>();
    let slow_http = tokio::spawn(async move {
        let Ok((mut socket, _)) = slow.accept().await else {
            return;
        };
        let mut buf = [0u8; 2048];
        let _ = socket.read(&mut buf).await;
        let _ = read_started_tx.send(()).await;
        let _ = release_rx.await;
        let body = "slow body";
        let response = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let _ = socket.write_all(response.as_bytes()).await;
    });

    let child_started = Arc::new(AtomicBool::new(false));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mock = tokio::spawn(early_agent_provider(
        listener,
        format!("http://{slow_addr}/slow"),
        Arc::clone(&child_started),
    ));

    let mut config = Config::default();
    config.default_provider_mut().base_url = format!("http://{addr}/v1");
    config.default_provider_mut().model = "mock-agent-early".to_string();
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
        .request("session.create", json!({"name": "parent", "cwd": dir}))
        .await?;
    let parent = created.session.id.clone();
    let submitted: SubmitResult = client
        .request(
            "prompt.submit",
            json!({"session_id": parent, "text": "write, inspect, and verify"}),
        )
        .await?;

    let read_started = tokio::time::timeout(Duration::from_secs(10), read_started_rx.recv()).await;
    if !matches!(read_started, Ok(Some(()))) {
        let _ = release_tx.send(());
        daemon.abort();
        mock.abort();
        slow_http.abort();
        anyhow::bail!("the trailing read never started");
    }
    let child_ok = tokio::time::timeout(Duration::from_secs(5), async {
        while !child_started.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .is_ok();
    // Let the blocked read finish even when the assertion below will fail.
    let _ = release_tx.send(());

    let mut text = String::new();
    let completed = loop {
        let notification = client.next_notification().await?;
        match notification.method.as_str() {
            "message.delta" if notification.params["session_id"] == parent.as_str() => {
                if let Some(delta) = notification.params["delta"].as_str() {
                    text.push_str(delta);
                }
            }
            "turn.completed"
                if notification.params["session_id"] == parent.as_str()
                    && notification.params["turn_id"] == submitted.turn_id.as_str() =>
            {
                break notification.params.clone();
            }
            _ => {}
        }
    };

    assert!(completed["error"].is_null(), "{completed}");
    assert_eq!(text, "parent done");
    assert!(
        child_ok,
        "the child should start after the write and overlap the trailing read"
    );
    assert_eq!(std::fs::read_to_string(dir.join("early.txt"))?, "written\n");

    daemon.abort();
    mock.abort();
    slow_http.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn cancelling_the_parent_stops_a_running_sub_agent() -> anyhow::Result<()> {
    run_test(
        "cancelling_the_parent_stops_a_running_sub_agent",
        cancelling_the_parent_stops_a_running_sub_agent_body(),
    )
    .await
}

async fn cancelling_the_parent_stops_a_running_sub_agent_body() -> anyhow::Result<()> {
    let dir = temp_dir("agent-cancel");
    std::fs::create_dir_all(&dir)?;

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mock = tokio::spawn(hanging_agent_provider(listener));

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
        .request("session.create", json!({"name": "parent", "cwd": dir}))
        .await?;
    let parent = created.session.id.clone();
    let submitted: SubmitResult = client
        .request(
            "prompt.submit",
            json!({"session_id": parent, "text": "investigate"}),
        )
        .await?;

    // Wait until the child exists and its request is hanging.
    let child = loop {
        let notification = client.next_notification().await?;
        if notification.method == "agent.spawned" {
            break notification.params["agent_id"]
                .as_str()
                .expect("agent id")
                .to_string();
        }
    };
    // Cancellation is event-driven now, so it can win the race against the
    // child's first chunk. Wait for that chunk: the point of this test is that
    // a cancelled child keeps its partial answer, not that it starts first.
    loop {
        let notification = client.next_notification().await?;
        if notification.method == "message.delta"
            && notification.params["session_id"] == child.as_str()
        {
            break;
        }
    }
    let cancelled: eix_core::CancelResult = client
        .request("prompt.cancel", json!({"session_id": parent}))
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

    // The parent's `turn.completed` can be observed just before the child has
    // persisted its cancellation, so poll briefly instead of racing it.
    let mut attached = client
        .request::<AttachResult>("session.attach", json!({"session_id": child}))
        .await?;
    for _ in 0..100 {
        if attached
            .events
            .iter()
            .any(|event| event.kind == EventKind::AssistantMessage)
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        attached = client
            .request::<AttachResult>("session.attach", json!({"session_id": child}))
            .await?;
    }
    assert_eq!(attached.session.status, eix_core::SessionStatus::Idle);
    let assistant = attached
        .events
        .iter()
        .find(|event| event.kind == EventKind::AssistantMessage)
        .unwrap_or_else(|| panic!("child cancellation event: {:?}", attached.events));
    assert_eq!(assistant.payload["cancelled"], true);

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn request_user_input_blocks_the_turn_until_the_user_answers() -> anyhow::Result<()> {
    run_test(
        "request_user_input_blocks_the_turn_until_the_user_answers",
        request_user_input_blocks_the_turn_until_the_user_answers_body(),
    )
    .await
}

async fn request_user_input_blocks_the_turn_until_the_user_answers_body() -> anyhow::Result<()> {
    let dir = temp_dir("ask");
    std::fs::create_dir_all(&dir)?;

    let bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mock = tokio::spawn(ask_provider(listener, Arc::clone(&bodies)));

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
        .request("session.create", json!({"name": "ask", "cwd": dir}))
        .await?;
    let session_id = created.session.id;
    client
        .request::<SubmitResult>(
            "prompt.submit",
            json!({"session_id": session_id, "text": "pick a database"}),
        )
        .await?;

    let mut saw_question = false;
    let mut text = String::new();
    loop {
        let notification = client.next_notification().await?;
        match notification.method.as_str() {
            "input.required" if notification.params["session_id"] == session_id.as_str() => {
                let questions = notification.params["questions"]
                    .as_array()
                    .expect("questions");
                assert_eq!(questions.len(), 2);
                assert_eq!(questions[0]["question"], "Which database should we use?");
                let options = questions[0]["options"].as_array().expect("options");
                assert_eq!(options.len(), 3);
                assert_eq!(options[0]["label"], "SQLite");
                assert_eq!(questions[1]["id"], "migration");
                let input_id = notification.params["input_id"].clone();
                // A partial answer is rejected and keeps the request pending.
                let partial: eix_core::InputResult = client
                    .request(
                        "input.respond",
                        json!({
                            "session_id": session_id,
                            "input_id": input_id,
                            "answers": { "database": ["Postgres"] },
                        }),
                    )
                    .await?;
                assert!(!partial.accepted);
                let result: eix_core::InputResult = client
                    .request(
                        "input.respond",
                        json!({
                            "session_id": session_id,
                            "input_id": input_id,
                            "answers": {
                                "database": ["Postgres"],
                                "migration": ["Yes"],
                            },
                        }),
                    )
                    .await?;
                assert!(result.accepted);
                saw_question = true;
            }
            "message.delta" if notification.params["session_id"] == session_id.as_str() => {
                if let Some(delta) = notification.params["delta"].as_str() {
                    text.push_str(delta);
                }
            }
            "turn.completed" if notification.params["session_id"] == session_id.as_str() => {
                assert!(notification.params["error"].is_null());
                break;
            }
            _ => {}
        }
    }
    assert!(saw_question, "the daemon never asked");
    assert_eq!(text, "done");

    let attached: AttachResult = client
        .request("session.attach", json!({"session_id": session_id}))
        .await?;
    assert_eq!(attached.session.status, eix_core::SessionStatus::Idle);
    let asked = attached
        .events
        .iter()
        .find(|event| event.kind == EventKind::InputRequired)
        .expect("question event");
    assert_eq!(
        asked.payload["questions"][0]["question"],
        "Which database should we use?"
    );
    assert_eq!(
        asked.payload["questions"][0]["options"][2]["label"],
        "MySQL"
    );
    let answered = attached
        .events
        .iter()
        .find(|event| event.kind == EventKind::InputAnswered)
        .expect("answer event");
    assert_eq!(answered.payload["answers"]["database"][0], "Postgres");
    assert_eq!(answered.payload["answers"]["migration"][0], "Yes");
    let result = attached
        .events
        .iter()
        .find(|event| {
            event.kind == EventKind::ToolResult && event.payload["tool"] == "request_user_input"
        })
        .expect("request_user_input result");
    assert_eq!(result.payload["ok"], true);
    let output = result.payload["output"].as_str().expect("output");
    assert!(output.contains("User answered"), "{output}");
    assert!(output.contains("Postgres"), "{output}");
    assert!(output.contains("migration"), "{output}");

    // The selected label reached the provider as the tool result.
    let bodies = bodies.lock().await;
    assert_eq!(bodies.len(), 2);
    let second: Value = serde_json::from_str(&bodies[1])?;
    let tool_message = second["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "tool")
        .expect("tool message");
    assert!(tool_message["content"]
        .as_str()
        .unwrap()
        .contains("Postgres"));

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn picker_query_lists_workspace_files() -> anyhow::Result<()> {
    run_test(
        "picker_query_lists_workspace_files",
        picker_query_lists_workspace_files_body(),
    )
    .await
}

async fn picker_query_lists_workspace_files_body() -> anyhow::Result<()> {
    let dir = temp_dir("picker-files");
    let workspace = dir.join("workspace");
    std::fs::create_dir_all(workspace.join("src"))?;
    std::fs::create_dir_all(workspace.join(".git"))?;
    std::fs::create_dir_all(workspace.join("target/debug"))?;
    std::fs::write(workspace.join("src/main.rs"), "fn main() {}")?;
    std::fs::write(workspace.join("README.md"), "# eix")?;
    std::fs::write(workspace.join("shot.png"), b"png")?;
    std::fs::write(workspace.join(".git/config"), "secret")?;
    std::fs::write(workspace.join("target/debug/eix"), "binary")?;

    let config = Config::default();
    let socket = dir.join("eix.sock");
    let daemon = TempDaemon::spawn(
        eixd::run(config, socket.clone(), dir.join("data")),
        socket.clone(),
    );

    let mut client = connect(&socket).await?;
    let created: SessionResult = client
        .request(
            "session.create",
            json!({"name": "picker", "cwd": workspace}),
        )
        .await?;
    let session_id = created.session.id.clone();

    let result: eix_core::PickerResult = client
        .request(
            "picker.query",
            json!({"kind": "files", "session_id": session_id}),
        )
        .await?;
    assert_eq!(result.kind, eix_core::KIND_FILES);
    let values: Vec<&str> = result
        .items
        .iter()
        .map(|item| item.value.as_str())
        .collect();
    assert_eq!(values, vec!["README.md", "shot.png", "src/main.rs"]);

    let filtered: eix_core::PickerResult = client
        .request(
            "picker.query",
            json!({"kind": "files", "session_id": session_id, "query": "main"}),
        )
        .await?;
    assert_eq!(filtered.items.len(), 1);
    assert_eq!(filtered.items[0].value, "src/main.rs");

    let images: eix_core::PickerResult = client
        .request(
            "picker.query",
            json!({"kind": "images", "session_id": session_id}),
        )
        .await?;
    assert_eq!(images.kind, eix_core::KIND_IMAGES);
    let values: Vec<&str> = images
        .items
        .iter()
        .map(|item| item.value.as_str())
        .collect();
    assert_eq!(values, vec!["shot.png"]);
    assert!(images.items[0].detail.as_deref().unwrap().ends_with(" B"));

    let preview: eix_core::PickerPreviewResult = client
        .request(
            "picker.preview",
            json!({
                "kind": "files",
                "session_id": session_id,
                "value": "src/main.rs",
            }),
        )
        .await?;
    assert_eq!(preview.kind, eix_core::KIND_FILES);
    assert_eq!(preview.value, "src/main.rs");
    assert!(preview.text.contains("fn main() {}"), "{}", preview.text);

    let grep: eix_core::PickerResult = client
        .request(
            "picker.query",
            json!({"kind": "grep", "session_id": session_id, "query": "MAIN"}),
        )
        .await?;
    assert_eq!(grep.kind, eix_core::KIND_GREP);
    assert_eq!(grep.items.len(), 1);
    assert_eq!(grep.items[0].value, "src/main.rs:1");
    assert!(grep.items[0].detail.as_deref().unwrap().contains("fn main"));

    // The session must belong to the daemon, and the kind must be known.
    assert_eq!(
        client
            .request_error(
                "picker.query",
                json!({"kind": "files", "session_id": "missing"}),
            )
            .await?,
        "not_found"
    );
    assert_eq!(
        client
            .request_error(
                "picker.query",
                json!({"kind": "nope", "session_id": session_id})
            )
            .await?,
        "invalid_params"
    );

    daemon.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn picker_query_lists_git_worktrees_and_branches() -> anyhow::Result<()> {
    run_test(
        "picker_query_lists_git_worktrees_and_branches",
        picker_query_lists_git_worktrees_and_branches_body(),
    )
    .await
}

async fn picker_query_lists_git_worktrees_and_branches_body() -> anyhow::Result<()> {
    let dir = temp_dir("picker-git");
    let workspace = dir.join("workspace");
    std::fs::create_dir_all(&workspace)?;
    let init = git(&workspace, &["init", "-q"]);
    assert!(
        init.status.success(),
        "git init: {}",
        String::from_utf8_lossy(&init.stderr)
    );
    let commit = git(&workspace, &["commit", "-q", "--allow-empty", "-m", "init"]);
    assert!(
        commit.status.success(),
        "git commit: {}",
        String::from_utf8_lossy(&commit.stderr)
    );
    assert!(git(&workspace, &["branch", "feature"]).status.success());
    let linked = workspace.join("linked");
    let add = git(
        &workspace,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "eix/linked",
            linked.to_str().unwrap(),
        ],
    );
    assert!(
        add.status.success(),
        "git worktree add: {}",
        String::from_utf8_lossy(&add.stderr)
    );

    let config = Config::default();
    let socket = dir.join("eix.sock");
    let daemon = TempDaemon::spawn(
        eixd::run(config, socket.clone(), dir.join("data")),
        socket.clone(),
    );

    let mut client = connect(&socket).await?;
    let created: SessionResult = client
        .request("session.create", json!({"name": "git", "cwd": workspace}))
        .await?;
    let session_id = created.session.id.clone();

    let trees: eix_core::PickerResult = client
        .request(
            "picker.query",
            json!({"kind": "worktrees", "session_id": session_id}),
        )
        .await?;
    assert_eq!(trees.kind, eix_core::KIND_WORKTREES);
    assert!(
        trees
            .items
            .iter()
            .any(|item| item.detail.as_deref() == Some("eix/linked")),
        "linked worktree missing: {trees:?}"
    );
    assert!(trees.items.iter().all(|item| item.preview.is_some()));

    let branches: eix_core::PickerResult = client
        .request(
            "picker.query",
            json!({"kind": "branches", "session_id": session_id, "query": "feat"}),
        )
        .await?;
    assert_eq!(branches.kind, eix_core::KIND_BRANCHES);
    assert_eq!(branches.items.len(), 1);
    assert_eq!(branches.items[0].value, "feature");

    let combined: eix_core::PickerResult = client
        .request(
            "picker.query",
            json!({"kind": "git", "session_id": session_id}),
        )
        .await?;
    assert_eq!(combined.kind, eix_core::KIND_GIT);
    // `git worktree` reports the canonical path; the fixture path may run
    // through a symlink (`/tmp` on macOS).
    let linked = linked.canonicalize().unwrap_or(linked);
    assert!(
        combined.items.iter().any(|item| {
            item.value == linked.to_string_lossy().as_ref()
                && item.detail.as_deref() == Some("worktree · eix/linked")
        }),
        "linked worktree missing from combined picker: {combined:?}"
    );
    assert!(
        combined
            .items
            .iter()
            .any(|item| item.value == "feature" && item.detail.as_deref() == Some("branch · init")),
        "branch missing from combined picker: {combined:?}"
    );

    daemon.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}
