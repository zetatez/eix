use super::*;

#[tokio::test]
async fn subagent_concurrency_can_change_at_runtime() -> anyhow::Result<()> {
    run_test(
        "subagent_concurrency_can_change_at_runtime",
        subagent_concurrency_can_change_at_runtime_body(),
    )
    .await
}

async fn subagent_concurrency_can_change_at_runtime_body() -> anyhow::Result<()> {
    let dir = temp_dir("subagent-concurrency");
    std::fs::create_dir_all(&dir)?;

    let mut config = Config::default();
    config.default_provider_mut().base_url = "http://127.0.0.1:9/v1".into();
    config.default_provider_mut().model = "test-model".into();
    config.default_provider_mut().api_key = Some("test".into());
    config.tools.max_parallel_subagents = 8;

    let socket = dir.join("eix.sock");
    let daemon = TempDaemon::spawn(
        eixd::run(config, socket.clone(), dir.join("data")),
        socket.clone(),
    );
    let mut client = connect(&socket).await?;

    let hello: HelloResult = client.request("hello", Value::Null).await?;
    assert_eq!(hello.max_parallel_subagents, 8);

    let updated: Value = client
        .request("config.subagents", json!({ "max_parallel_subagents": 64 }))
        .await?;
    assert_eq!(updated["max_parallel_subagents"], 64);
    let hello: HelloResult = client.request("hello", Value::Null).await?;
    assert_eq!(hello.max_parallel_subagents, 64);

    for value in [0, 1, 3, 6, 12, 48, 100, 512] {
        assert_eq!(
            client
                .request_error(
                    "config.subagents",
                    json!({ "max_parallel_subagents": value }),
                )
                .await?,
            "invalid_params",
            "{value}"
        );
    }

    daemon.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn sessions_can_be_exported_imported_archived_and_deleted() -> anyhow::Result<()> {
    run_test(
        "sessions_can_be_exported_imported_archived_and_deleted",
        sessions_can_be_exported_imported_archived_and_deleted_body(),
    )
    .await
}

async fn sessions_can_be_exported_imported_archived_and_deleted_body() -> anyhow::Result<()> {
    let dir = temp_dir("session-management");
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
        .request("session.create", json!({"name": "original", "cwd": dir}))
        .await?;
    let original_id = created.session.id.clone();
    let submitted: SubmitResult = client
        .request(
            "prompt.submit",
            json!({"session_id": original_id, "text": "say hi"}),
        )
        .await?;
    loop {
        let notification = client.next_notification().await?;
        if notification.method == "turn.completed"
            && notification.params["session_id"] == original_id.as_str()
            && notification.params["turn_id"] == submitted.turn_id.as_str()
        {
            break;
        }
    }

    let timeline: eix_core::TimelineResult = client
        .request("session.timeline", json!({"session_id": original_id}))
        .await?;
    assert!(timeline
        .items
        .iter()
        .any(|item| item.kind == "user_message"));
    assert!(timeline
        .items
        .iter()
        .all(|item| item.kind == "user_message"));

    let exported: eix_core::SessionExportResult = client
        .request("session.export", json!({"session_id": original_id}))
        .await?;
    let document: eix_core::SessionExport = serde_json::from_str(&exported.json)?;
    assert_eq!(document.version, eix_core::SESSION_EXPORT_VERSION);
    assert!(!document.events.is_empty());

    let imported: SessionResult = client
        .request(
            "session.import",
            json!({"json": exported.json, "name": "imported", "cwd": dir}),
        )
        .await?;
    assert_ne!(imported.session.id, original_id);
    assert_eq!(imported.session.name, "imported");
    let attached: AttachResult = client
        .request("session.attach", json!({"session_id": imported.session.id}))
        .await?;
    assert_eq!(attached.events.len(), document.events.len());
    assert!(attached
        .events
        .iter()
        .any(|event| event.kind == EventKind::AssistantMessage
            && event.payload["text"] == "Hello from mock"));

    let archived: SessionResult = client
        .request(
            "session.archive",
            json!({"session_id": original_id, "archived": true}),
        )
        .await?;
    assert!(archived.session.archived);
    let active: eix_core::SessionList = client.request("session.list", Value::Null).await?;
    assert!(!active.sessions.iter().any(|s| s.id == original_id));
    let all: eix_core::SessionList = client
        .request("session.list", json!({"include_archived": true}))
        .await?;
    assert!(all.sessions.iter().any(|s| s.id == original_id));

    let deleted: Value = client
        .request("session.delete", json!({"session_id": imported.session.id}))
        .await?;
    assert_eq!(deleted["deleted"], true);
    assert!(client
        .request::<AttachResult>("session.attach", json!({"session_id": imported.session.id}),)
        .await
        .is_err());
    let remaining: eix_core::SessionList = client
        .request("session.list", json!({"include_archived": true}))
        .await?;
    assert!(remaining
        .sessions
        .iter()
        .all(|s| s.id != imported.session.id));

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn unused_sessions_can_be_discarded_without_losing_work() -> anyhow::Result<()> {
    run_test(
        "unused_sessions_can_be_discarded_without_losing_work",
        unused_sessions_can_be_discarded_without_losing_work_body(),
    )
    .await
}

async fn unused_sessions_can_be_discarded_without_losing_work_body() -> anyhow::Result<()> {
    let dir = temp_dir("delete-empty");
    std::fs::create_dir_all(&dir)?;

    let socket = dir.join("eix.sock");
    let daemon = TempDaemon::spawn(
        eixd::run(Config::default(), socket.clone(), dir.join("data")),
        socket.clone(),
    );
    let mut client = connect(&socket).await?;

    let empty: SessionResult = client
        .request("session.create", json!({"name": "empty", "cwd": dir}))
        .await?;
    let drafted: SessionResult = client
        .request("session.create", json!({"name": "drafted", "cwd": dir}))
        .await?;

    client
        .request::<eix_core::DraftResult>(
            "draft.set",
            json!({"session_id": drafted.session.id, "text": "keep me"}),
        )
        .await?;
    let kept: Value = client
        .request(
            "session.delete_if_empty",
            json!({"session_id": drafted.session.id}),
        )
        .await?;
    assert_eq!(kept["deleted"], false);

    let discarded: Value = client
        .request(
            "session.delete_if_empty",
            json!({"session_id": empty.session.id}),
        )
        .await?;
    assert_eq!(discarded["deleted"], true);
    let list: eix_core::SessionList = client.request("session.list", Value::Null).await?;
    assert!(!list.sessions.iter().any(|s| s.id == empty.session.id));

    // Clearing the draft makes that session discardable too.
    client
        .request::<eix_core::DraftResult>(
            "draft.set",
            json!({"session_id": drafted.session.id, "text": ""}),
        )
        .await?;
    let discarded: Value = client
        .request(
            "session.delete_if_empty",
            json!({"session_id": drafted.session.id}),
        )
        .await?;
    assert_eq!(discarded["deleted"], true);

    daemon.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn image_attachments_are_stored_and_sent_as_content_parts() -> anyhow::Result<()> {
    run_test(
        "image_attachments_are_stored_and_sent_as_content_parts",
        image_attachments_are_stored_and_sent_as_content_parts_body(),
    )
    .await
}

async fn image_attachments_are_stored_and_sent_as_content_parts_body() -> anyhow::Result<()> {
    let dir = temp_dir("images");
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join("pixel.png"), b"\x89PNG\r\n\x1a\nnot-a-real-png")?;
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
    let socket = dir.join("eix.sock");
    let daemon = TempDaemon::spawn(
        eixd::run(config, socket.clone(), dir.join("data")),
        socket.clone(),
    );
    let mut client = connect(&socket).await?;
    let created: SessionResult = client
        .request("session.create", json!({"name": "images", "cwd": dir}))
        .await?;
    let submitted: SubmitResult = client
        .request(
            "prompt.submit",
            json!({
                "session_id": created.session.id,
                "text": "what is this?",
                "images": ["pixel.png"],
            }),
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
    let user = attached
        .events
        .iter()
        .find(|event| event.kind == EventKind::UserMessage)
        .expect("user event");
    assert_eq!(user.payload["images"][0]["path"], "pixel.png");
    assert_eq!(user.payload["images"][0]["mime"], "image/png");
    let blob = user.payload["images"][0]["blob"]
        .as_str()
        .expect("event references a blob");
    assert_eq!(blob.len(), 64);
    assert!(user.payload["images"][0]["data"]
        .as_str()
        .unwrap_or_default()
        .is_empty());
    assert!(dir.join("data/blobs").join(&blob[..2]).join(blob).is_file());

    // Exports hydrate blob bytes so another machine can import the session.
    let exported: eix_core::SessionExportResult = client
        .request("session.export", json!({"session_id": created.session.id}))
        .await?;
    let document: eix_core::SessionExport = serde_json::from_str(&exported.json)?;
    let exported_image = document
        .events
        .iter()
        .find(|event| event.kind == EventKind::UserMessage)
        .and_then(|event| event.payload["images"][0].as_object())
        .expect("exported image");
    assert!(!exported_image["data"]
        .as_str()
        .unwrap_or_default()
        .is_empty());

    // Import must not depend on the exporting machine's blob directory. Remove
    // the local blob first, then import the hydrated export and check that the
    // bytes were written back under the same content hash.
    let blob_path = dir.join("data/blobs").join(&blob[..2]).join(blob);
    std::fs::remove_file(&blob_path)?;
    let imported: SessionResult = client
        .request(
            "session.import",
            json!({"json": exported.json, "name": "imported-images"}),
        )
        .await?;
    assert_ne!(imported.session.id, created.session.id);
    assert!(blob_path.is_file(), "import did not restore the image blob");
    let imported_attach: AttachResult = client
        .request("session.attach", json!({"session_id": imported.session.id}))
        .await?;
    let imported_user = imported_attach
        .events
        .iter()
        .find(|event| event.kind == EventKind::UserMessage)
        .expect("imported user event");
    assert_eq!(imported_user.payload["images"][0]["blob"], blob);
    assert!(imported_user.payload["images"][0]["data"]
        .as_str()
        .unwrap_or_default()
        .is_empty());

    let bodies = bodies.lock().await;
    let body: Value = serde_json::from_str(&bodies[0])?;
    let content = &body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "user")
        .unwrap()["content"];
    assert!(content.is_array());
    assert_eq!(content[0]["type"], "text");
    assert_eq!(content[1]["type"], "image_url");
    assert!(content[1]["image_url"]["url"]
        .as_str()
        .unwrap()
        .starts_with("data:image/png;base64,"));

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn http_transport_serves_health_rpc_and_server_sent_events() -> anyhow::Result<()> {
    run_test(
        "http_transport_serves_health_rpc_and_server_sent_events",
        http_transport_serves_health_rpc_and_server_sent_events_body(),
    )
    .await
}

async fn http_transport_serves_health_rpc_and_server_sent_events_body() -> anyhow::Result<()> {
    let dir = temp_dir("http");
    std::fs::create_dir_all(&dir)?;
    let port = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        listener.local_addr()?.port()
    };
    let mut config = Config::default();
    config.server.http = Some(format!("127.0.0.1:{port}"));
    config.server.token = Some("http-secret".to_string());
    // Remote callers are contained by the directory the config was loaded
    // from, just as they are for a daemon started with `Config::load`.
    config.load_cwd = dir.clone();
    let socket = dir.join("eix.sock");
    let daemon = TempDaemon::spawn(
        eixd::run(config, socket.clone(), dir.join("data")),
        socket.clone(),
    );
    let mut local = connect(&socket).await?;

    let base = format!("http://127.0.0.1:{port}");
    let http = reqwest::Client::new();
    let mut health = None;
    for _ in 0..100 {
        if let Ok(response) = http.get(format!("{base}/health")).send().await {
            if response.status().is_success() {
                health = Some(response.json::<Value>().await?);
                break;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let health = health.expect("http server did not start");
    assert_eq!(health["ok"], true);

    let preflight = http
        .request(reqwest::Method::OPTIONS, format!("{base}/rpc"))
        .send()
        .await?;
    assert_eq!(preflight.status(), 204);
    assert_eq!(
        preflight
            .headers()
            .get("access-control-allow-origin")
            .and_then(|value| value.to_str().ok()),
        Some("*")
    );

    let stats = http
        .get(format!("{base}/stats"))
        .bearer_auth("http-secret")
        .send()
        .await?;
    assert_eq!(stats.status(), 200);
    let stats: Value = stats.json().await?;
    assert!(stats["db_bytes"].as_u64().unwrap_or_default() > 0);

    let sdk = eix_sdk::Client::new(&base, "http-secret");
    assert_eq!(sdk.health().await?.version, env!("CARGO_PKG_VERSION"));
    assert_eq!(sdk.stats().await?.version, env!("CARGO_PKG_VERSION"));

    let unauthorized = http
        .post(format!("{base}/rpc"))
        .json(&json!({"id": 1, "method": "hello", "params": null}))
        .send()
        .await?;
    assert_eq!(unauthorized.status(), 401);

    let response = http
        .post(format!("{base}/rpc"))
        .bearer_auth("http-secret")
        .json(&json!({"id": 2, "method": "hello", "params": null}))
        .send()
        .await?;
    assert_eq!(response.status(), 200);
    let response: Value = response.json().await?;
    assert_eq!(response["id"], 2);
    assert_eq!(response["result"]["protocol"], PROTOCOL_VERSION);

    let mut events = http
        .get(format!("{base}/events"))
        .bearer_auth("http-secret")
        .send()
        .await?
        .bytes_stream();
    use futures_util::StreamExt;
    // Headers are flushed before the handler subscribes to the daemon bus.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let created = http
        .post(format!("{base}/rpc"))
        .bearer_auth("http-secret")
        .json(&json!({
            "id": 3,
            "method": "session.create",
            "params": {"name": "http", "cwd": dir},
        }))
        .send()
        .await?;
    assert_eq!(created.status(), 200);
    let created: Value = created.json().await?;
    let target = created["result"]["session"]["id"]
        .as_str()
        .expect("created session id")
        .to_string();

    // Remote clients cannot execute local shell commands, enable full mode, or
    // point a session outside the daemon's workspace.
    for (id, method, params) in [
        (
            4,
            "shell.run",
            json!({"session_id": target.clone(), "command": "printf remote-pwn"}),
        ),
        (
            5,
            "session.mode",
            json!({"session_id": target.clone(), "mode": "full"}),
        ),
        (
            6,
            "session.create",
            json!({"name": "full", "cwd": dir.clone(), "mode": "full"}),
        ),
        (7, "session.create", json!({"name": "escape", "cwd": "/"})),
        (
            8,
            "session.cd",
            json!({"session_id": target.clone(), "path": "/"}),
        ),
    ] {
        let response = http
            .post(format!("{base}/rpc"))
            .bearer_auth("http-secret")
            .json(&json!({"id": id, "method": method, "params": params}))
            .send()
            .await?;
        assert_eq!(response.status(), 200);
        let response: Value = response.json().await?;
        assert_eq!(
            response["error"]["code"], "forbidden",
            "{method} was not refused for a remote client: {response}"
        );
    }

    // A local full-mode session stays with the owner: importing, forking,
    // rewinding or prompting it is forbidden for a shared token.
    let local_session: SessionResult = local
        .request(
            "session.create",
            json!({"name": "local-full", "cwd": dir.clone()}),
        )
        .await?;
    local
        .request::<Value>(
            "session.mode",
            json!({"session_id": local_session.session.id, "mode": "full"}),
        )
        .await?;
    let exported: Value = local
        .request(
            "session.export",
            json!({"session_id": local_session.session.id}),
        )
        .await?;
    let export_json = exported["json"].as_str().expect("export json").to_string();
    for (id, method, params) in [
        (
            9,
            "session.import",
            json!({"json": export_json, "cwd": dir.clone()}),
        ),
        (
            10,
            "session.fork",
            json!({"session_id": local_session.session.id}),
        ),
        (
            11,
            "session.rewind",
            json!({"session_id": local_session.session.id}),
        ),
        (
            12,
            "prompt.submit",
            json!({"session_id": local_session.session.id, "text": "remote full"}),
        ),
        (
            14,
            "session.ready",
            json!({"session_id": local_session.session.id}),
        ),
        (
            15,
            "integration.continue",
            json!({"session_id": local_session.session.id}),
        ),
    ] {
        let response = http
            .post(format!("{base}/rpc"))
            .bearer_auth("http-secret")
            .json(&json!({"id": id, "method": method, "params": params}))
            .send()
            .await?;
        assert_eq!(response.status(), 200);
        let response: Value = response.json().await?;
        assert_eq!(
            response["error"]["code"], "forbidden",
            "{method} was not refused for a remote client: {response}"
        );
    }

    // A remote client must not be able to run a turn in a local session whose
    // working directory is outside the exposed workspace.
    let outside_session: SessionResult = local
        .request(
            "session.create",
            json!({"name": "local-outside", "cwd": "/"}),
        )
        .await?;
    for (id, method, params) in [
        (
            13,
            "prompt.submit",
            json!({"session_id": outside_session.session.id, "text": "escape"}),
        ),
        (
            16,
            "session.ready",
            json!({"session_id": outside_session.session.id}),
        ),
        (
            17,
            "integration.continue",
            json!({"session_id": outside_session.session.id}),
        ),
    ] {
        let response = http
            .post(format!("{base}/rpc"))
            .bearer_auth("http-secret")
            .json(&json!({"id": id, "method": method, "params": params}))
            .send()
            .await?;
        assert_eq!(response.status(), 200);
        let response: Value = response.json().await?;
        assert_eq!(
            response["error"]["code"], "forbidden",
            "{method} was not refused for a remote client: {response}"
        );
    }

    let mut seen = String::new();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        let next = tokio::time::timeout(std::time::Duration::from_millis(500), events.next()).await;
        let Ok(Some(Ok(chunk))) = next else { continue };
        seen.push_str(&String::from_utf8_lossy(&chunk));
        if seen.contains("session.updated") {
            break;
        }
    }
    assert!(seen.contains("session.updated"), "no SSE event: {seen}");

    // The SDK uses the same HTTP surface. Exercise typed create/stats plus a
    // session-filtered event stream: another session's updates must not leak.
    let mut filtered = sdk.events(&[target.as_str()]).await?;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let other = sdk
        .create_session(&eix_core::CreateSessionParams {
            name: Some("other".into()),
            cwd: Some(dir.clone()),
            ..Default::default()
        })
        .await?;
    sdk.request(
        "session.rename",
        json!({"session_id": target.clone(), "name": "renamed"}),
    )
    .await?;

    let mut saw_other = false;
    let mut saw_target = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline && !saw_target {
        let next = tokio::time::timeout(Duration::from_millis(500), filtered.next()).await;
        let Ok(Some(Ok(notification))) = next else {
            continue;
        };
        if notification.params.to_string().contains(&other.session.id) {
            saw_other = true;
        }
        if notification.method == "session.updated"
            && notification.params["id"].as_str() == Some(target.as_str())
        {
            saw_target = true;
        }
    }
    assert!(
        saw_target,
        "filtered stream did not deliver the target session"
    );
    assert!(!saw_other, "filtered stream leaked another session");
    assert!(sdk
        .sessions(true)
        .await?
        .sessions
        .iter()
        .any(|session| session.id == target));
    assert!(sdk.stats().await?.sessions >= 2);

    // One batch round trip covers the whole orchestration loop: a session that
    // is already known plus a cheap liveness call, answered in request order.
    let batch = http
        .post(format!("{base}/rpc"))
        .bearer_auth("http-secret")
        .json(&json!([
            {"id": 21, "method": "session.get", "params": {"session_id": target}},
            {"id": 22, "method": "session.wait", "params": {"session_id": target}},
            {"id": 23, "method": "ping"},
        ]))
        .send()
        .await?;
    assert_eq!(batch.status(), 200);
    let batch: Value = batch.json().await?;
    let batch = batch.as_array().expect("batch response is an array");
    assert_eq!(batch.len(), 3);
    for (response, id) in batch.iter().zip([21, 22, 23]) {
        assert_eq!(response["id"], id, "responses keep request order");
        assert!(
            response.get("error").is_none(),
            "batch entry {id} failed: {response}"
        );
    }
    assert_eq!(batch[0]["result"]["session"]["id"], target.as_str());
    // The session is idle, so the wait returns instead of blocking.
    assert_eq!(batch[1]["result"]["timed_out"], false);
    assert_eq!(batch[2]["result"]["pong"], true);

    // A malformed entry rejects the batch instead of returning a partial list.
    for (body, reason) in [
        (json!([]), "empty batch"),
        (
            json!([{"id": 24, "method": "ping"}, {"method": "ping"}]),
            "entry",
        ),
    ] {
        let rejected = http
            .post(format!("{base}/rpc"))
            .bearer_auth("http-secret")
            .json(&body)
            .send()
            .await?;
        assert_eq!(rejected.status(), 400, "{reason} was accepted");
    }
    let unknown_wait = http
        .post(format!("{base}/rpc"))
        .bearer_auth("http-secret")
        .json(&json!({
            "id": 25,
            "method": "session.wait",
            "params": {"session_id": "nope", "timeout_secs": 1},
        }))
        .send()
        .await?;
    let unknown_wait: Value = unknown_wait.json().await?;
    assert_eq!(unknown_wait["error"]["code"], "not_found");

    // REST facade: resource paths, standard status codes, `Location` on create.
    let created = http
        .post(format!("{base}/api/v1/sessions"))
        .bearer_auth("http-secret")
        .json(&json!({"name": "rest", "cwd": dir}))
        .send()
        .await?;
    assert_eq!(created.status(), 201);
    let location = created
        .headers()
        .get("location")
        .and_then(|value| value.to_str().ok())
        .expect("Location header")
        .to_string();
    let created: Value = created.json().await?;
    assert_eq!(created["name"], "rest");
    let listed: Value = http
        .get(format!("{base}/api/v1/sessions"))
        .bearer_auth("http-secret")
        .send()
        .await?
        .json()
        .await?;
    assert!(listed["items"]
        .as_array()
        .is_some_and(|list| list.len() >= 2));
    assert_eq!(listed["next_cursor"], Value::Null);
    // Pages are bounded, and `limit` is honoured.
    let page: Value = http
        .get(format!("{base}/api/v1/sessions?limit=1"))
        .bearer_auth("http-secret")
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(page["items"].as_array().map(Vec::len), Some(1));
    assert!(page["next_cursor"].is_string());
    let fetched: Value = http
        .get(format!("{base}{location}"))
        .bearer_auth("http-secret")
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(fetched["id"], created["id"]);
    // An idle session returns from `wait` immediately.
    let waited: Value = http
        .post(format!("{base}{location}/wait"))
        .bearer_auth("http-secret")
        .json(&json!({"timeout_secs": 5}))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(waited["timed_out"], false);
    let missing = http
        .get(format!("{base}/api/v1/sessions/nope"))
        .bearer_auth("http-secret")
        .send()
        .await?;
    assert_eq!(missing.status(), 404);
    let missing_type = missing
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string();
    assert!(
        missing_type.starts_with("application/problem+json"),
        "errors are RFC 9457 problems, got {missing_type}"
    );
    let missing: Value = missing.json().await?;
    assert_eq!(missing["status"], 404);
    assert_eq!(missing["code"], "not_found");
    // A known path with the wrong method is 405, not 404.
    let wrong_method = http
        .put(format!("{base}/api/v1/sessions"))
        .bearer_auth("http-secret")
        .send()
        .await?;
    assert_eq!(wrong_method.status(), 405);
    assert_eq!(
        wrong_method
            .headers()
            .get("allow")
            .and_then(|value| value.to_str().ok()),
        Some("GET, POST")
    );
    // A retried create with the same key replays the first answer.
    let mut replay = None;
    for _ in 0..2 {
        let response = http
            .post(format!("{base}/api/v1/sessions"))
            .bearer_auth("http-secret")
            .header("idempotency-key", "e2e-create")
            .json(&json!({"name": "idem", "cwd": dir}))
            .send()
            .await?;
        replay = Some((
            response.status(),
            response
                .headers()
                .get("idempotent-replayed")
                .and_then(|value| value.to_str().ok())
                .map(str::to_string),
            response.json::<Value>().await?,
        ));
        if replay
            .as_ref()
            .is_some_and(|(_, marker, _)| marker.is_some())
        {
            break;
        }
    }
    let (status, marker, body) = replay.expect("idempotent create");
    assert_eq!(status, 201);
    assert_eq!(marker.as_deref(), Some("true"));
    assert_eq!(body["name"], "idem");
    let removed = http
        .delete(format!("{base}{location}"))
        .bearer_auth("http-secret")
        .send()
        .await?;
    assert_eq!(removed.status(), 204);

    // Discovery: a client can learn the whole surface without out-of-band docs.
    let catalog: Value = http
        .get(format!("{base}/api/v1/methods"))
        .bearer_auth("http-secret")
        .send()
        .await?
        .json()
        .await?;
    let count = catalog["count"].as_u64().expect("method count");
    assert!(count >= 95, "catalog only listed {count} methods");
    let names: Vec<&str> = catalog["methods"]
        .as_array()
        .expect("methods")
        .iter()
        .filter_map(|method| method["name"].as_str())
        .collect();
    for expected in [
        "prompt.submit",
        "session.create",
        "session.wait",
        "shell.run",
    ] {
        assert!(names.contains(&expected), "catalog is missing {expected}");
    }
    // Every catalogued REST route is really served by the facade.
    let rest_routes = catalog["rest"].as_array().expect("rest table");
    assert!(rest_routes
        .iter()
        .any(|route| route["rpc"] == "prompt.submit"));
    let prompt_submit: Value = http
        .get(format!("{base}/api/v1/methods/prompt.submit"))
        .bearer_auth("http-secret")
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(prompt_submit["scope"], "submit");
    assert_eq!(
        prompt_submit["params_schema"]["properties"]["text"]["type"],
        "string"
    );
    assert!(prompt_submit["params_schema"]["required"]
        .as_array()
        .is_some_and(|required| required.iter().any(|field| field == "text")));
    assert!(prompt_submit["rpc"]["body"]["params"]["text"].is_string());
    assert!(prompt_submit["rest_example"]
        .as_str()
        .is_some_and(|example| example.contains("/api/v1/sessions/{session_id}/prompts")));
    let unknown = http
        .get(format!("{base}/api/v1/methods/nope.nope"))
        .bearer_auth("http-secret")
        .send()
        .await?;
    assert_eq!(unknown.status(), 404);

    // The OpenAPI document is public and describes the pairing route too.
    let openapi = http.get(format!("{base}/openapi.json")).send().await?;
    assert_eq!(openapi.status(), 200);
    let openapi: Value = openapi.json().await?;
    assert_eq!(openapi["openapi"], "3.1.0");
    assert_eq!(openapi["info"]["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(
        openapi["components"]["schemas"]["RpcBatch"]["maxItems"],
        128
    );
    assert!(openapi["components"]["schemas"]["RpcResponseList"].is_object());
    for path in [
        "/health",
        "/stats",
        "/rpc",
        "/events",
        "/pair",
        "/api/v1/methods",
        "/api/v1/methods/{method}",
    ] {
        assert!(
            openapi["paths"].get(path).is_some(),
            "openapi is missing {path}"
        );
    }

    // Pairing: the local owner mints a one-time code; the client redeems it
    // over unauthenticated HTTP for a durable token.
    let pairing: Value = local
        .request("pair.create", json!({"name": "laptop"}))
        .await?;
    let code = pairing["code"].as_str().expect("pairing code").to_string();
    assert_eq!(code.len(), 19);
    assert!(pairing["http"]
        .as_str()
        .unwrap_or_default()
        .ends_with("/pair"));

    // Codes are case- and dash-insensitive.
    let loose = code.replace('-', "").to_uppercase();
    let exchanged = http
        .post(format!("{base}/pair"))
        .json(&json!({"code": loose}))
        .send()
        .await?;
    assert_eq!(exchanged.status(), 200, "pairing failed");
    let exchanged: Value = exchanged.json().await?;
    let paired = exchanged["token"]
        .as_str()
        .expect("paired token")
        .to_string();
    assert_eq!(exchanged["client"]["name"], "laptop");
    assert!(exchanged["client"]["id"]
        .as_str()
        .unwrap_or_default()
        .starts_with("ct_"));

    // The minted token opens the same remote surface as the configured one.
    let stats = http
        .get(format!("{base}/stats"))
        .header("x-eix-token", &paired)
        .send()
        .await?;
    assert_eq!(stats.status(), 200);
    let hello = http
        .post(format!("{base}/rpc"))
        .bearer_auth(&paired)
        .json(&json!({"id": 90, "method": "hello", "params": null}))
        .send()
        .await?;
    assert_eq!(hello.status(), 200);
    let hello: Value = hello.json().await?;
    assert_eq!(hello["result"]["protocol"], PROTOCOL_VERSION);

    // Pairing stays with the owner: a paired client cannot mint another code,
    // even at `full` scope, because that would let it grow its own credentials.
    let minted = http
        .post(format!("{base}/rpc"))
        .bearer_auth(&paired)
        .json(&json!({"id": 91, "method": "pair.create", "params": {}}))
        .send()
        .await?;
    let minted: Value = minted.json().await?;
    assert_eq!(
        minted["error"]["code"], "forbidden",
        "pair.create was not refused: {minted}"
    );

    let listed: Value = local.request("pair.list", json!({})).await?;
    let clients = listed["clients"].as_array().expect("client list");
    assert_eq!(clients.len(), 1);
    assert_eq!(clients[0]["name"], "laptop");
    assert_eq!(clients[0]["revoked"], false);
    assert!(clients[0]["last_used_at"].as_i64().is_some());
    let client_id = clients[0]["id"].as_str().expect("client id").to_string();

    // Codes are single use.
    let reused = http
        .post(format!("{base}/pair"))
        .json(&json!({"code": code}))
        .send()
        .await?;
    assert_eq!(reused.status(), 401);

    // Revocation takes effect immediately for both HTTP and the token check.
    let revoked: Value = local
        .request("pair.revoke", json!({"id": client_id}))
        .await?;
    assert_eq!(revoked["revoked"], true);
    let after = http
        .get(format!("{base}/stats"))
        .bearer_auth(&paired)
        .send()
        .await?;
    assert_eq!(after.status(), 401);
    assert_eq!(
        http.get(format!("{base}/stats"))
            .bearer_auth("http-secret")
            .send()
            .await?
            .status(),
        200,
        "revoking one client must not disable the configured token"
    );

    daemon.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn share_links_require_the_generated_password_and_can_be_revoked() -> anyhow::Result<()> {
    run_test(
        "share_links_require_the_generated_password_and_can_be_revoked",
        share_links_require_the_generated_password_and_can_be_revoked_body(),
    )
    .await
}

async fn share_links_require_the_generated_password_and_can_be_revoked_body() -> anyhow::Result<()>
{
    let dir = temp_dir("share");
    std::fs::create_dir_all(&dir)?;
    let port = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        listener.local_addr()?.port()
    };
    let bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let provider = TcpListener::bind("127.0.0.1:0").await?;
    let provider_addr = provider.local_addr()?;
    let mock = tokio::spawn(mock_provider(provider, Arc::clone(&bodies)));

    let mut config = Config::default();
    config.default_provider_mut().base_url = format!("http://{provider_addr}/v1");
    config.default_provider_mut().model = "mock-model".to_string();
    config.default_provider_mut().api_key = None;
    config.server.http = Some(format!("127.0.0.1:{port}"));
    config.server.token = Some("http-secret".to_string());
    config.server.public_url = Some("https://eix.example.test".to_string());
    config.load_cwd = dir.clone();

    let socket = dir.join("eix.sock");
    let daemon = TempDaemon::spawn(
        eixd::run(config, socket.clone(), dir.join("data")),
        socket.clone(),
    );
    let mut local = connect(&socket).await?;

    let base = format!("http://127.0.0.1:{port}");
    let http = reqwest::Client::new();
    for _ in 0..100 {
        if http
            .get(format!("{base}/health"))
            .send()
            .await
            .is_ok_and(|response| response.status().is_success())
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let session: SessionResult = local
        .request(
            "session.create",
            json!({"name": "shared", "cwd": dir, "model": "mock-model", "mode": "build"}),
        )
        .await?;
    let session_id = session.session.id.clone();

    // Attach one image before sharing so the guest view can prove it keeps
    // attachments without exposing the local path or raw event payload.
    std::fs::write(dir.join("pixel.png"), b"\x89PNG\r\n\x1a\nnot-a-real-png")?;
    let submitted: SubmitResult = local
        .request(
            "prompt.submit",
            json!({
                "session_id": session_id,
                "text": "what is this?",
                "images": ["pixel.png"],
            }),
        )
        .await?;
    loop {
        let notification = local.next_notification().await?;
        if notification.method == "turn.completed"
            && notification.params["session_id"] == session_id.as_str()
            && notification.params["turn_id"] == submitted.turn_id.as_str()
        {
            break;
        }
    }

    let share: Value = local
        .request("share.create", json!({"session_id": session_id}))
        .await?;
    let share_id = share["id"].as_str().expect("share id").to_string();
    let password = share["password"].as_str().expect("password").to_string();
    assert_eq!(
        share["url"],
        format!("https://eix.example.test/share/{share_id}")
    );
    assert_eq!(password.len(), 19);
    assert_eq!(password.matches('-').count(), 3);
    assert!(password
        .chars()
        .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-'));

    let listed: Value = local.request("share.list", json!({})).await?;
    assert_eq!(listed["shares"][0]["id"], share_id);
    assert_eq!(listed["shares"][0]["active"], true);

    // The page is public, but its APIs are not.
    let page = http.get(format!("{base}/share/{share_id}")).send().await?;
    assert_eq!(page.status(), 200);
    assert!(page
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("text/html")));
    let html = page.text().await?;
    assert!(html.contains("eix share"));
    assert!(!html.contains("__SHARE_ID_JSON__"));

    let unauthorized = http
        .get(format!("{base}/share/{share_id}/api/messages"))
        .send()
        .await?;
    assert_eq!(unauthorized.status(), 401);

    let wrong = http
        .post(format!("{base}/share/{share_id}/login"))
        .json(&json!({"password": "wrong-password"}))
        .send()
        .await?;
    assert_eq!(wrong.status(), 401);

    let login = http
        .post(format!("{base}/share/{share_id}/login"))
        .json(&json!({"password": password}))
        .send()
        .await?;
    assert_eq!(login.status(), 200);
    let set_cookie = login
        .headers()
        .get("set-cookie")
        .and_then(|value| value.to_str().ok())
        .expect("share cookie")
        .to_string();
    assert!(set_cookie.contains("HttpOnly"));
    assert!(set_cookie.contains("SameSite=Lax"));
    assert!(
        set_cookie.contains("; Secure"),
        "a https public_url must mark the cookie secure"
    );
    let cookie = set_cookie
        .split(';')
        .next()
        .expect("name=value")
        .to_string();

    let summary: Value = http
        .get(format!("{base}/share/{share_id}/api/session"))
        .header("cookie", &cookie)
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(summary["name"], "shared");
    assert_eq!(summary["mode"], "build");

    let history: Value = http
        .get(format!("{base}/share/{share_id}/api/messages"))
        .header("cookie", &cookie)
        .send()
        .await?
        .json()
        .await?;
    let messages = history["messages"].as_array().expect("message list");
    let image_message = messages
        .iter()
        .find(|message| message["role"] == "user" && message["text"] == "what is this?")
        .expect("projected image prompt");
    let image_url = image_message["images"][0]["url"]
        .as_str()
        .expect("image url")
        .to_string();
    assert!(
        image_url.starts_with(&format!("/share/{share_id}/api/image/")),
        "{image_url}"
    );
    assert!(
        !image_url.contains("pixel.png"),
        "the local path must not reach the guest"
    );

    // The blob endpoint needs the share cookie and sniffs the content type.
    assert_eq!(
        http.get(format!("{base}{image_url}"))
            .send()
            .await?
            .status(),
        401
    );
    let image = http
        .get(format!("{base}{image_url}"))
        .header("cookie", &cookie)
        .send()
        .await?;
    assert_eq!(image.status(), 200);
    assert_eq!(image.headers()["content-type"], "image/png");
    assert_eq!(
        image.bytes().await?.as_ref(),
        b"\x89PNG\r\n\x1a\nnot-a-real-png"
    );

    // A guest prompt goes through the normal turn path and appears as a
    // projected user/assistant pair, never as raw events or tool calls.
    let submitted = http
        .post(format!("{base}/share/{share_id}/api/prompt"))
        .header("cookie", &cookie)
        .json(&json!({"text": "hello from the web"}))
        .send()
        .await?;
    assert_eq!(submitted.status(), 200);
    let submitted: Value = submitted.json().await?;
    assert_eq!(submitted["ok"], true);

    let mut messages = Vec::new();
    for _ in 0..100 {
        let page: Value = http
            .get(format!("{base}/share/{share_id}/api/messages"))
            .header("cookie", &cookie)
            .send()
            .await?
            .json()
            .await?;
        messages = page["messages"].as_array().cloned().unwrap_or_default();
        if messages
            .iter()
            .any(|message| message["role"] == "assistant")
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        messages
            .iter()
            .any(|message| message["role"] == "user" && message["text"] == "hello from the web"),
        "missing guest prompt: {messages:?}"
    );
    assert!(
        messages.iter().any(|message| message["role"] == "assistant"
            && message["text"]
                .as_str()
                .is_some_and(|text| text.contains("Hello from mock"))),
        "missing assistant reply: {messages:?}"
    );

    // A paired/remote client cannot mint, list or revoke shares.
    let denied: Value = http
        .post(format!("{base}/rpc"))
        .bearer_auth("http-secret")
        .json(&json!({
            "id": 70,
            "method": "share.create",
            "params": {"session_id": session_id},
        }))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(denied["error"]["code"], "forbidden");

    let stopped: Value = local
        .request("share.stop", json!({"session_id": session_id}))
        .await?;
    assert_eq!(stopped["revoked"], 1);
    assert_eq!(
        http.get(format!("{base}/share/{share_id}/api/messages"))
            .header("cookie", &cookie)
            .send()
            .await?
            .status(),
        401,
        "revocation must invalidate existing cookies"
    );
    let login = http
        .post(format!("{base}/share/{share_id}/login"))
        .json(&json!({"password": password}))
        .send()
        .await?;
    assert_eq!(login.status(), 401, "the password must stop working too");

    let listed: Value = local.request("share.list", json!({})).await?;
    assert_eq!(listed["shares"][0]["active"], false);

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

/// Read one complete HTTP response: status, raw headers, and the
/// `Content-Length`-delimited body.
async fn read_http_response(
    socket: &mut tokio::net::TcpStream,
) -> anyhow::Result<(u16, String, String)> {
    let mut buf = Vec::new();
    let header_end = loop {
        let mut chunk = [0u8; 1024];
        let n = socket.read(&mut chunk).await?;
        if n == 0 {
            anyhow::bail!("connection closed before the response headers");
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = find_header_end(&buf) {
            break pos;
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let status: u16 = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .ok_or_else(|| anyhow::anyhow!("malformed status line: {head}"))?;
    let length: usize = head
        .to_ascii_lowercase()
        .lines()
        .find_map(|line| line.strip_prefix("content-length:"))
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(0);
    while buf.len() < header_end + length {
        let mut chunk = [0u8; 1024];
        let n = socket.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let body = String::from_utf8_lossy(&buf[header_end..header_end + length]).to_string();
    Ok((status, head, body))
}

/// One `/rpc` connection carries several requests: the phone polls every
/// 900 ms, and a fresh TLS handshake per poll is the cost this removes.
#[tokio::test]
async fn http_rpc_reuses_one_connection_for_several_requests() -> anyhow::Result<()> {
    run_test(
        "http_rpc_reuses_one_connection_for_several_requests",
        http_rpc_reuses_one_connection_for_several_requests_body(),
    )
    .await
}

async fn http_rpc_reuses_one_connection_for_several_requests_body() -> anyhow::Result<()> {
    let dir = temp_dir("http-keep-alive");
    std::fs::create_dir_all(&dir)?;
    let port = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        listener.local_addr()?.port()
    };
    let token = "e2e-keepalive-token";
    let mut config = Config::default();
    config.server.http = Some(format!("127.0.0.1:{port}"));
    config.server.token = Some(token.to_string());
    config.load_cwd = dir.clone();
    let socket = dir.join("eix.sock");
    let daemon = TempDaemon::spawn(eixd::run(config, socket.clone(), dir.join("data")), socket);

    // Wait for the listener through /health, which does not share this socket.
    let http = reqwest::Client::new();
    let mut ready = false;
    for _ in 0..100 {
        if let Ok(response) = http
            .get(format!("http://127.0.0.1:{port}/health"))
            .send()
            .await
        {
            if response.status().is_success() {
                ready = true;
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(ready, "http listener did not start");

    let request = |id: u64, with_auth: bool| {
        let body = json!({"id": id, "method": "session.list", "params": null}).to_string();
        let auth = if with_auth {
            format!("Authorization: Bearer {token}\r\n")
        } else {
            String::new()
        };
        format!(
            "POST /rpc HTTP/1.1\r\nHost: 127.0.0.1\r\n{auth}Content-Type: application/json\r\n\
             Content-Length: {}\r\n\r\n{body}",
            body.len()
        )
    };

    let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port)).await?;
    stream.write_all(request(1, true).as_bytes()).await?;
    stream.flush().await?;
    let (status, head, body) = read_http_response(&mut stream).await?;
    assert_eq!(status, 200, "{head}");
    let lower = head.to_ascii_lowercase();
    assert!(lower.contains("connection: keep-alive"), "{head}");
    assert!(!lower.contains("connection: close"), "{head}");
    let declared: usize = lower
        .lines()
        .find_map(|line| line.strip_prefix("content-length:"))
        .and_then(|value| value.trim().parse().ok())
        .expect("content-length");
    assert_eq!(declared, body.len(), "declared length must match the body");
    let first: Value = serde_json::from_str(&body)?;
    assert_eq!(first["id"], 1, "{first}");

    // Second request on the *same* socket: a 200 here is the proof of reuse,
    // because no new TCP connection was made.
    stream.write_all(request(2, true).as_bytes()).await?;
    stream.flush().await?;
    let (status, head, body) = read_http_response(&mut stream).await?;
    assert_eq!(
        status, 200,
        "reused connection refused the second call: {head}"
    );
    let second: Value = serde_json::from_str(&body)?;
    assert_eq!(second["id"], 2, "{second}");
    assert_eq!(second["result"], first["result"], "same session list");

    // A request without the token on the reused connection is still refused.
    stream.write_all(request(3, false).as_bytes()).await?;
    stream.flush().await?;
    let (status, head, _) = read_http_response(&mut stream).await?;
    assert_eq!(status, 401, "{head}");

    daemon.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}
