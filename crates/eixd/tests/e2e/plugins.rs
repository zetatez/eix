use super::*;

#[tokio::test]
async fn mcp_tools_are_listed_and_require_approval() -> anyhow::Result<()> {
    run_test(
        "mcp_tools_are_listed_and_require_approval",
        mcp_tools_are_listed_and_require_approval_body(),
    )
    .await
}

async fn mcp_tools_are_listed_and_require_approval_body() -> anyhow::Result<()> {
    if std::process::Command::new("python3")
        .arg("--version")
        .output()
        .is_err()
    {
        return Ok(()); // no Python: nothing to run the stdio server with
    }
    let dir = temp_dir("mcp");
    std::fs::create_dir_all(&dir)?;
    let script = dir.join("server.py");
    std::fs::write(
        &script,
        r#"import sys, json

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": msg["id"], "result": {
            "protocolVersion": "2025-06-18",
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "mock", "version": "0"}}})
    elif method == "notifications/initialized":
        pass
    elif method == "tools/list":
        send({"jsonrpc": "2.0", "id": msg["id"], "result": {"tools": [{
            "name": "echo",
            "description": "Echo text",
            "inputSchema": {"type": "object",
                            "properties": {"text": {"type": "string"}},
                            "required": ["text"]}}]}})
    elif method == "tools/call":
        text = msg["params"]["arguments"].get("text", "")
        send({"jsonrpc": "2.0", "id": msg["id"], "result": {
            "content": [{"type": "text", "text": "echo:" + text}]}})
    elif method == "resources/list":
        send({"jsonrpc": "2.0", "id": msg["id"], "result": {"resources": [{
            "uri": "file:///note", "name": "note",
            "description": "A note", "mimeType": "text/plain"}]}})
    elif method == "resources/read":
        send({"jsonrpc": "2.0", "id": msg["id"], "result": {"contents": [{
            "uri": "file:///note", "mimeType": "text/plain",
            "text": "note body"}]}})
    elif method == "prompts/list":
        send({"jsonrpc": "2.0", "id": msg["id"], "result": {"prompts": [{
            "name": "review", "description": "Review a path",
            "arguments": [{"name": "path", "required": True}]}]}})
    elif method == "prompts/get":
        send({"jsonrpc": "2.0", "id": msg["id"], "result": {
            "description": "Review prompt",
            "messages": [{"role": "user", "content": {
                "type": "text", "text": "review this"}}]}})
    else:
        send({"jsonrpc": "2.0", "id": msg.get("id"),
              "error": {"code": -32601, "message": "unknown method"}})
"#,
    )?;

    let bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mock = tokio::spawn(mcp_provider(listener, Arc::clone(&bodies)));

    let mut config = Config::default();
    config.default_provider_mut().base_url = format!("http://{addr}/v1");
    config.default_provider_mut().model = "mock-model".to_string();
    config.default_provider_mut().api_key = None;
    config.provider_runtime.timeout_secs = 30;
    config.mcp.servers.insert(
        "mock".to_string(),
        eix_core::McpServerConfig {
            command: "python3".to_string(),
            args: vec![script.to_string_lossy().into_owned()],
            // Servers are opt-in; this test drives the enabled path.
            enabled: true,
            ..eix_core::McpServerConfig::default()
        },
    );
    // `mcp.set_enabled` persists the flag; keep it inside the test directory
    // instead of the developer's real config file.
    config.explicit_path = Some(dir.join("config.toml"));

    let socket = dir.join("eix.sock");
    let daemon = TempDaemon::spawn(
        eixd::run(config, socket.clone(), dir.join("data")),
        socket.clone(),
    );
    let mut client = connect(&socket).await?;

    let created: SessionResult = client
        .request(
            "session.create",
            json!({"name": "mcp", "cwd": dir, "mode": "build"}),
        )
        .await?;
    let session_id = created.session.id.clone();

    let mcp: eix_core::McpListResult = client.request("mcp.list", Value::Null).await?;
    assert_eq!(mcp.servers.len(), 1);
    assert_eq!(mcp.servers[0].name, "mock");
    assert!(mcp.servers[0].enabled);
    assert!(mcp.servers[0].error.is_none(), "{:?}", mcp.servers[0].error);
    assert_eq!(mcp.servers[0].tools, 1);
    assert_eq!(mcp.servers[0].resources, 1);
    assert_eq!(mcp.servers[0].prompts, 1);

    // Disabling drops the live client and persists `enabled = false`.
    let toggled: Value = client
        .request("mcp.set_enabled", json!({"name": "mock", "enabled": false}))
        .await?;
    assert_eq!(toggled["enabled"], false);
    let mcp: eix_core::McpListResult = client.request("mcp.list", Value::Null).await?;
    assert!(!mcp.servers[0].enabled);
    assert_eq!(mcp.servers[0].tools, 0);
    let saved = std::fs::read_to_string(dir.join("config.toml"))?;
    assert!(
        saved.contains("enabled = false"),
        "toggle was not persisted: {saved}"
    );

    // Re-enabling spawns the server again on the next listing.
    client
        .request::<Value>("mcp.set_enabled", json!({"name": "mock", "enabled": true}))
        .await?;
    let mcp: eix_core::McpListResult = client.request("mcp.list", Value::Null).await?;
    assert!(mcp.servers[0].enabled);
    assert_eq!(mcp.servers[0].tools, 1);
    assert!(mcp.servers[0].error.is_none(), "{:?}", mcp.servers[0].error);

    let _: SubmitResult = client
        .request(
            "prompt.submit",
            json!({"session_id": session_id, "text": "echo something"}),
        )
        .await?;

    let approval = loop {
        let notification = client.next_notification().await?;
        if notification.method == "tool.approval_required" {
            break notification.params.clone();
        }
    };
    assert_eq!(approval["tool"], "mcp__mock__echo");
    assert!(approval["summary"]
        .as_str()
        .unwrap()
        .contains("mcp__mock__echo"));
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
    let tool_result = |name: &str| {
        attached
            .events
            .iter()
            .find(|event| event.kind == EventKind::ToolResult && event.payload["tool"] == name)
            .unwrap_or_else(|| panic!("missing tool result for {name}"))
    };
    let echo = tool_result("mcp__mock__echo");
    assert!(
        echo.payload["output"].as_str().unwrap().contains("echo:hi"),
        "{}",
        echo.payload["output"]
    );
    assert!(tool_result("mcp_list_resources").payload["output"]
        .as_str()
        .unwrap()
        .contains("file:///note"));
    assert!(tool_result("mcp_read_resource").payload["output"]
        .as_str()
        .unwrap()
        .contains("note body"));
    let prompt_outputs: Vec<&str> = attached
        .events
        .iter()
        .filter(|event| {
            event.kind == EventKind::ToolResult && event.payload["tool"] == "mcp_prompt"
        })
        .map(|event| event.payload["output"].as_str().unwrap_or_default())
        .collect();
    assert!(
        prompt_outputs
            .iter()
            .any(|output| output.contains("review")),
        "{prompt_outputs:?}"
    );
    assert!(
        prompt_outputs
            .iter()
            .any(|output| output.contains("review this")),
        "{prompt_outputs:?}"
    );

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn plugin_tools_and_commands_are_hosted() -> anyhow::Result<()> {
    run_test(
        "plugin_tools_and_commands_are_hosted",
        plugin_tools_and_commands_are_hosted_body(),
    )
    .await
}

async fn plugin_tools_and_commands_are_hosted_body() -> anyhow::Result<()> {
    if std::process::Command::new("python3")
        .arg("--version")
        .output()
        .is_err()
    {
        return Ok(()); // no Python: nothing to run the plugin with
    }
    let dir = temp_dir("plugin");
    std::fs::create_dir_all(&dir)?;
    let script = dir.join("plugin.py");
    std::fs::write(
        &script,
        r#"import sys, json

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": msg["id"], "result": {
            "name": "mock",
            "version": "0.1.0",
            "api_version": 1,
            "features": ["content_blocks", "cancel"],
            "tools": [{
                "name": "echo",
                "description": "Echo text",
                "input_schema": {"type": "object",
                                 "properties": {"text": {"type": "string"}},
                                 "required": ["text"]},
                "read_only": True}],
            "commands": [{
                "name": "review",
                "description": "Review a path",
                "args": "<path>",
                "prompt": "Review $ARGUMENTS"}],
            "hooks": [{
                "point": "tool.after",
                "priority": 10,
                "timeout_ms": 0,
                "on_error": "ignore"}],
            "events": []}})
    elif method == "tools/call":
        text = msg["params"]["arguments"].get("text", "")
        send({"jsonrpc": "2.0", "id": msg["id"], "result": {
            "ok": True,
            "content": [{"type": "text", "text": "plugin:" + text}]}})
    elif method == "commands/run":
        arguments = msg["params"].get("arguments", "")
        send({"jsonrpc": "2.0", "id": msg["id"], "result": {
            "ok": True,
            "output": "words:" + str(len(arguments.split()))}})
    elif method == "hooks/run":
        output = msg["params"].get("output", "")
        send({"jsonrpc": "2.0", "id": msg["id"], "result": {
            "output": output + "|hooked"}})
    else:
        send({"jsonrpc": "2.0", "id": msg.get("id"),
              "error": {"code": -32601, "message": "unknown method"}})
"#,
    )?;
    std::fs::write(
        dir.join("eix-plugin.toml"),
        r#"schema = 1
name = "mock"
version = "0.1.0"
api_version = 1
description = "Mock plugin"
capabilities = ["tools", "commands", "hooks"]
settings = "settings.schema.json"

[components.server]
command = "python3"
entry = "plugin.py"

[[contributes.commands]]
name = "triage"
description = "Triage an issue"
args = "<issue>"
prompt = "Triage $ARGUMENTS"

[[contributes.commands]]
name = "count"
description = "Count words"
args = "<text>"
action = "count"
"#,
    )?;
    std::fs::write(
        dir.join("settings.schema.json"),
        r#"{
          "type": "object",
          "properties": {
            "project": {"type": "string", "title": "Project"}
          }
        }"#,
    )?;

    std::fs::create_dir_all(dir.join("prompts"))?;
    std::fs::write(
        dir.join("prompts/eix-plugin.toml"),
        r#"schema = 1
name = "prompts"
version = "0.2.0"
api_version = 1
description = "Declarative commands only"
capabilities = ["commands"]

[[contributes.commands]]
name = "triage"
description = "Triage an issue"
args = "<issue>"
prompt = "Triage $ARGUMENTS"
"#,
    )?;

    let bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mock = tokio::spawn(plugin_provider(listener, Arc::clone(&bodies)));

    let mut config = Config::default();
    config.default_provider_mut().base_url = format!("http://{addr}/v1");
    config.default_provider_mut().model = "mock-model".to_string();
    config.default_provider_mut().api_key = None;
    config.load_cwd = dir.clone();
    config.provider_runtime.timeout_secs = 30;
    config.plugins.insert(
        "mock".to_string(),
        eix_core::PluginConfig {
            // The manifest supplies the process command and the declarative
            // `triage`/`count` commands; the plugin server supplies `echo` and
            // `review`.
            manifest: Some(std::path::PathBuf::from("eix-plugin.toml")),
            settings: std::collections::BTreeMap::from([(
                "project".to_string(),
                Value::String("acme".into()),
            )]),
            ..eix_core::PluginConfig::default()
        },
    );
    config.plugins.insert(
        "prompts".to_string(),
        eix_core::PluginConfig {
            // No server component: this package is declarative only and must
            // not spawn a process.
            manifest: Some(std::path::PathBuf::from("prompts/eix-plugin.toml")),
            ..eix_core::PluginConfig::default()
        },
    );

    let socket = dir.join("eix.sock");
    let daemon = TempDaemon::spawn(
        eixd::run(config, socket.clone(), dir.join("data")),
        socket.clone(),
    );
    let mut client = connect(&socket).await?;

    let list: eix_core::PluginListResult = client.request("plugin.list", Value::Null).await?;
    assert_eq!(list.plugins.len(), 2);
    let mock_info = list
        .plugins
        .iter()
        .find(|plugin| plugin.name == "mock")
        .expect("mock plugin");
    assert_eq!(mock_info.state, eix_core::PluginState::Ready);
    assert_eq!(mock_info.version, "0.1.0");
    assert_eq!(mock_info.tools, 1);
    assert_eq!(mock_info.commands, 3);
    assert_eq!(mock_info.hooks, 1);
    assert!(mock_info.error.is_none());
    let prompts = list
        .plugins
        .iter()
        .find(|plugin| plugin.name == "prompts")
        .expect("declarative plugin");
    assert_eq!(prompts.state, eix_core::PluginState::Ready);
    assert_eq!(prompts.command, "");
    assert_eq!(prompts.tools, 0);
    assert_eq!(prompts.commands, 1);
    assert!(prompts.error.is_none());

    let commands: eix_core::PluginCommandList =
        client.request("plugin.commands", Value::Null).await?;
    assert_eq!(commands.commands.len(), 4);
    let review = commands
        .commands
        .iter()
        .find(|command| command.name == "plugin/mock/review")
        .expect("runtime command");
    assert_eq!(review.prompt, "Review $ARGUMENTS");
    let triage = commands
        .commands
        .iter()
        .find(|command| command.name == "plugin/mock/triage")
        .expect("declarative command");
    assert_eq!(triage.prompt, "Triage $ARGUMENTS");
    let count = commands
        .commands
        .iter()
        .find(|command| command.name == "plugin/mock/count")
        .expect("declarative action command");
    assert!(count.action);
    let prompts_triage = commands
        .commands
        .iter()
        .find(|command| command.name == "plugin/prompts/triage")
        .expect("declarative-only command");
    assert_eq!(prompts_triage.prompt, "Triage $ARGUMENTS");

    let created: SessionResult = client
        .request(
            "session.create",
            json!({"name": "plugin", "cwd": dir, "mode": "build"}),
        )
        .await?;
    let session_id = created.session.id.clone();

    // Action commands call `commands/run` and return text without a model turn.
    let action: eix_core::PluginCommandRunResult = client
        .request(
            "plugin.command.run",
            json!({
                "name": "plugin/mock/count",
                "arguments": "one two three",
                "session_id": session_id,
            }),
        )
        .await?;
    assert!(action.ok);
    assert_eq!(action.output.as_deref(), Some("words:3"));
    assert!(action.prompt.is_none());

    // Settings expose the manifest schema and the configured values.
    let settings: eix_core::PluginSettingsResult = client
        .request("plugin.settings", json!({"name": "mock"}))
        .await?;
    assert_eq!(settings.plugin, "mock");
    assert_eq!(
        settings.schema.as_ref().unwrap()["properties"]["project"]["title"],
        "Project"
    );
    assert_eq!(settings.values["project"], "acme");

    let _: SubmitResult = client
        .request(
            "prompt.submit",
            json!({"session_id": session_id, "text": "echo something"}),
        )
        .await?;

    let approval = loop {
        let notification = client.next_notification().await?;
        if notification.method == "tool.approval_required" {
            break notification.params.clone();
        }
    };
    assert_eq!(approval["tool"], "plugin__mock__echo");
    let approval_id = approval["approval_id"].as_str().unwrap().to_string();
    let answered: ApprovalResult = client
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
    let result = attached
        .events
        .iter()
        .find(|event| {
            event.kind == EventKind::ToolResult && event.payload["tool"] == "plugin__mock__echo"
        })
        .expect("plugin tool result");
    assert!(
        result.payload["output"]
            .as_str()
            .unwrap()
            .contains("plugin:hi"),
        "{}",
        result.payload["output"]
    );
    // `tool.after` hooks can rewrite the recorded output.
    assert_eq!(
        result.payload["output"].as_str().unwrap(),
        "plugin:hi|hooked",
        "{}",
        result.payload["output"]
    );
    let snapshot = attached
        .events
        .iter()
        .find(|event| {
            event.kind == EventKind::Snapshot && event.payload["tool"] == "plugin__mock__echo"
        })
        .expect("plugin call snapshot");
    assert_eq!(snapshot.payload["scope"], "tree");
    assert_eq!(snapshot.payload["ok"], true);

    let bodies = bodies.lock().await;
    assert_eq!(bodies.len(), 3);
    let first: Value = serde_json::from_str(&bodies[0])?;
    let advertised = |body: &Value, name: &str| {
        body["tools"]
            .as_array()
            .is_some_and(|tools| tools.iter().any(|tool| tool["function"]["name"] == name))
    };
    // The base request only carries `tool_search`; the plugin schema arrives
    // after the search result and is then used for the actual call.
    assert!(advertised(&first, "tool_search"), "{}", first["tools"]);
    assert!(!advertised(&first, "plugin__mock__echo"));
    let second: Value = serde_json::from_str(&bodies[1])?;
    assert!(
        advertised(&second, "plugin__mock__echo"),
        "{}",
        second["tools"]
    );
    drop(bodies);

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
#[ignore = "needs `cargo build -p eix-plugin-hello-dylib`"]
async fn dylib_plugin_is_hosted_through_the_manager() -> anyhow::Result<()> {
    let library = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/debug/libeix_plugin_hello_dylib.so");
    if !library.exists() {
        eprintln!("skipping: {} does not exist", library.display());
        return Ok(());
    }

    let dir = temp_dir("dylib");
    std::fs::create_dir_all(&dir)?;

    let bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mock = tokio::spawn(plugin_provider_for(
        listener,
        Arc::clone(&bodies),
        "plugin__hello-dylib__echo",
    ));

    let mut config = Config::default();
    config.default_provider_mut().base_url = format!("http://{addr}/v1");
    config.default_provider_mut().model = "mock-model".to_string();
    config.default_provider_mut().api_key = None;
    config.load_cwd = dir.clone();
    config.provider_runtime.timeout_secs = 30;
    config.plugins.insert(
        "hello-dylib".to_string(),
        eix_core::PluginConfig {
            library: Some(library.clone()),
            capabilities: vec![
                eix_core::PluginCapability::Tools,
                eix_core::PluginCapability::Commands,
            ],
            ..eix_core::PluginConfig::default()
        },
    );

    let socket = dir.join("eix.sock");
    let daemon = TempDaemon::spawn(
        eixd::run(config, socket.clone(), dir.join("data")),
        socket.clone(),
    );
    let mut client = connect(&socket).await?;

    let list: eix_core::PluginListResult = client.request("plugin.list", Value::Null).await?;
    assert_eq!(list.plugins.len(), 1);
    let info = &list.plugins[0];
    assert_eq!(info.name, "hello-dylib");
    assert_eq!(info.state, eix_core::PluginState::Ready);
    assert_eq!(info.tools, 1);
    assert_eq!(info.commands, 1);
    assert!(info.command.ends_with("libeix_plugin_hello_dylib.so"));
    assert!(info.error.is_none());

    let commands: eix_core::PluginCommandList =
        client.request("plugin.commands", Value::Null).await?;
    let sync = commands
        .commands
        .iter()
        .find(|command| command.name == "plugin/hello-dylib/sync")
        .expect("action command from describe");
    assert!(sync.action);

    let created: SessionResult = client
        .request(
            "session.create",
            json!({"name": "dylib", "cwd": dir, "mode": "build"}),
        )
        .await?;
    let session_id = created.session.id.clone();

    let action: eix_core::PluginCommandRunResult = client
        .request(
            "plugin.command.run",
            json!({
                "name": "plugin/hello-dylib/sync",
                "arguments": "--full",
                "session_id": session_id,
            }),
        )
        .await?;
    assert!(action.ok);
    assert_eq!(action.output.as_deref(), Some("synced --full"));

    let _: SubmitResult = client
        .request(
            "prompt.submit",
            json!({"session_id": session_id, "text": "echo something"}),
        )
        .await?;

    let approval = loop {
        let notification = client.next_notification().await?;
        if notification.method == "tool.approval_required" {
            break notification.params.clone();
        }
    };
    assert_eq!(approval["tool"], "plugin__hello-dylib__echo");
    let approval_id = approval["approval_id"].as_str().unwrap().to_string();
    let answered: ApprovalResult = client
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
    let result = attached
        .events
        .iter()
        .find(|event| {
            event.kind == EventKind::ToolResult
                && event.payload["tool"] == "plugin__hello-dylib__echo"
        })
        .expect("dylib tool result");
    assert!(
        result.payload["output"].as_str().unwrap().contains("hi"),
        "{}",
        result.payload["output"]
    );

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn exec_command_timeout_kills_the_process() -> anyhow::Result<()> {
    run_test(
        "exec_command_timeout_kills_the_process",
        exec_command_timeout_kills_the_process_body(),
    )
    .await
}

async fn exec_command_timeout_kills_the_process_body() -> anyhow::Result<()> {
    let dir = temp_dir("exec-timeout");
    std::fs::create_dir_all(&dir)?;

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mock = tokio::spawn(timeout_provider(listener));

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
    // `sleep` is not provably read-only, so use full mode to skip the approval
    // card and exercise the timeout itself.
    let created: SessionResult = client
        .request(
            "session.create",
            json!({"name": "timeout", "cwd": dir, "mode": "full"}),
        )
        .await?;
    let session_id = created.session.id.clone();
    let started = std::time::Instant::now();
    let submitted: SubmitResult = client
        .request(
            "prompt.submit",
            json!({"session_id": session_id, "text": "run it"}),
        )
        .await?;
    loop {
        let notification = client.next_notification().await?;
        if notification.method == "turn.completed"
            && notification.params["turn_id"] == submitted.turn_id.as_str()
        {
            break;
        }
    }
    // `timeout_ms` is a hard limit: the 30s sleep must not run to completion.
    assert!(
        started.elapsed() < std::time::Duration::from_secs(20),
        "timeout did not interrupt the command"
    );

    let attached: AttachResult = client
        .request("session.attach", json!({"session_id": session_id}))
        .await?;
    let result = attached
        .events
        .iter()
        .find(|event| {
            event.kind == EventKind::ToolResult && event.payload["tool"] == "exec_command"
        })
        .expect("exec_command result");
    assert_eq!(result.payload["ok"], false);
    let output = result.payload["output"].as_str().expect("output");
    assert!(output.contains("command timed out after 300ms"), "{output}");

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}
