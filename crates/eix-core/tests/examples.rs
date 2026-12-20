//! Validate the shipped `examples/` against the real loaders and wire protocols.
//!
//! The examples are copied into a scratch `.eix` tree, loaded through
//! `load_agents` / `load_skills` / `load_commands`, parsed as config, and the
//! plugin and MCP server are driven over their actual JSON-RPC transports.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use eix_core::{CompatConfig, Config, PluginCapability, PluginManifest};
use serde_json::{json, Value};

fn examples() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples")
}

/// Serializes the tests in this file: they all call [`global_config`], which
/// sets a process-wide environment variable that the loaders read.
fn env_guard() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    // A failure in one test must not turn the others into poison errors.
    LOCK.lock().unwrap_or_else(|poison| poison.into_inner())
}

/// A scratch stand-in for `~/.config/eix`, installed once per test binary.
///
/// `EIX_CONFIG_DIR` is process-wide, so every test in this file calls this
/// first: it both keeps the loaders away from the real user config and proves
/// that copying the examples into the global directory is enough to load them.
fn global_config() -> &'static Path {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        let dir = scratch("global");
        copy_tree(&examples().join("agents"), &dir.join("agents"));
        copy_tree(&examples().join("skills"), &dir.join("skills"));
        copy_tree(&examples().join("commands"), &dir.join("commands"));
        std::env::set_var("EIX_CONFIG_DIR", &dir);
        dir
    })
}

fn scratch(label: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "eix-examples-{label}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), &target).unwrap();
        }
    }
}

fn python() -> Option<Command> {
    let mut command = Command::new("python3");
    command
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command.status().ok().filter(|status| status.success())?;
    Some(Command::new("python3"))
}

/// A plugin or MCP server on stdin/stdout, read on a worker thread so a
/// regression fails the test instead of hanging it.
struct Peer {
    child: Child,
    stdin: ChildStdin,
    lines: Receiver<String>,
}

impl Peer {
    fn spawn(mut command: Command) -> Self {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn example process");
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        Self {
            child,
            stdin,
            lines,
        }
    }

    fn send(&mut self, message: &Value) {
        let mut line = serde_json::to_string(message).unwrap();
        line.push('\n');
        self.stdin.write_all(line.as_bytes()).unwrap();
        self.stdin.flush().unwrap();
    }

    fn next(&self) -> Value {
        let line = self
            .lines
            .recv_timeout(Duration::from_secs(10))
            .expect("example process answered within 10s");
        serde_json::from_str(&line).expect("example replied with one JSON object per line")
    }

    fn request(&mut self, id: u64, method: &str, params: Value) -> Value {
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        loop {
            let reply = self.next();
            if reply.get("id").and_then(Value::as_u64) == Some(id) {
                assert!(reply.get("error").is_none(), "{method} failed: {reply}");
                return reply.get("result").cloned().unwrap_or(Value::Null);
            }
        }
    }
}

impl Drop for Peer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn protocol_version(manifest: &PluginManifest) -> Value {
    json!({
        "protocol_version": manifest.api_version,
        "api_version": manifest.api_version,
        "plugin": {"name": manifest.name, "version": manifest.version},
        "host": {"name": "eix", "version": "test"},
        "features": [],
        "capabilities": manifest.capabilities,
        "workspace": examples(),
        "config": {"settings": {}},
    })
}

#[test]
fn agents_load_with_roles_and_prompts() {
    let _guard = env_guard();
    let global = global_config();
    // An empty workspace: the agents can only come from the global config
    // directory, which is exactly what `install.py` populates.
    let root = scratch("agents-workspace");
    let agents = eix_core::load_agents(&root, &CompatConfig::default());
    for name in [
        "reviewer",
        "test-writer",
        "security-auditor",
        "docs-writer",
        "debugger",
        "migration-writer",
        "perf-hunter",
        "verifier",
        "api-designer",
        "architect",
        "product-manager",
        "backend-developer",
        "frontend-developer",
    ] {
        let agent = eix_core::find_agent(&root, name, &CompatConfig::default())
            .unwrap_or_else(|| panic!("{name} did not load"));
        assert!(!agent.description.is_empty(), "{name} has no description");
        assert!(agent.prompt.len() > 200, "{name} prompt is too thin");
        assert!(!agent.builtin, "{name} should be a user agent");
        assert!(agent.source.as_ref().is_some_and(
            |path| path.starts_with(global) && path.ends_with(format!("agents/{name}.md"))
        ));
    }
    // Roles decide where an agent may appear: `spawn_agent` rejects primary-
    // only agents and the session picker rejects subagent-only ones.
    assert!(
        eix_core::find_agent(&root, "reviewer", &CompatConfig::default())
            .unwrap()
            .role
            .can_primary()
    );
    let test_writer = eix_core::find_agent(&root, "test-writer", &CompatConfig::default()).unwrap();
    assert!(test_writer.role.can_subagent());
    assert!(!test_writer.role.can_primary());
    // The product and delivery roles are picked in the TUI and spawned alike,
    // so `both` has to survive a frontmatter edit.
    for name in [
        "architect",
        "product-manager",
        "backend-developer",
        "frontend-developer",
    ] {
        let agent = eix_core::find_agent(&root, name, &CompatConfig::default()).unwrap();
        assert!(agent.role.can_primary(), "{name} must be selectable");
        assert!(agent.role.can_subagent(), "{name} must be spawnable");
    }
    // The built-in agent stays available alongside the examples.
    assert!(agents
        .iter()
        .any(|agent| agent.name == "explore" && agent.builtin));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn commands_expand_arguments() {
    let _guard = env_guard();
    let global = global_config();
    let root = scratch("commands-workspace");
    let commands = eix_core::load_commands(&root, &CompatConfig::default());
    for name in [
        "commit",
        "fix-tests",
        "explain",
        "pr",
        "refactor-safely",
        "implement",
        "add-tests",
        "fix-lint",
        "audit",
        "resolve-the-conflicts",
        "clean-dead-code",
    ] {
        let command = commands
            .iter()
            .find(|command| command.name == name)
            .unwrap_or_else(|| panic!("{name} did not load"));
        assert!(!command.description.is_empty(), "{name} has no description");
        assert!(command.template.len() > 100, "{name} template is too thin");
        assert!(
            command.source.starts_with(global),
            "{name} did not load from the global config directory"
        );
    }
    let explain = commands
        .iter()
        .find(|command| command.name == "explain")
        .unwrap();
    let expanded = eix_core::expand_command(&explain.template, "the scheduler");
    assert!(expanded.contains("the scheduler"));
    assert!(!expanded.contains("$ARGUMENTS"));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn skills_load_and_reach_the_catalog() {
    let _guard = env_guard();
    let global = global_config();
    let root = scratch("skills-workspace");
    let skills = eix_core::load_skills(&root, &CompatConfig::default());
    for name in [
        "db-migration",
        "incident-response",
        "performance-profiling",
        "release-checklist",
        "api-contract",
        "debugging",
        "test-design",
        "sql-performance",
        "container-image",
        "eix-config-voice",
        "eix-config-latex",
        "eix-doctor",
        "project-onboarding",
        "git-conflict",
        "docs-sync",
        "dependency-upgrade",
    ] {
        let skill = eix_core::find_skill(&root, name, &CompatConfig::default())
            .unwrap_or_else(|| panic!("{name} did not load"));
        assert!(!skill.description.is_empty(), "{name} has no description");
        assert!(skill.body.len() > 500, "{name} body is too thin");
        if matches!(name, "git-conflict" | "docs-sync" | "dependency-upgrade") {
            assert!(skill.body.lines().count() <= 60, "{name} exceeds 60 lines");
            assert!(skill.body.len() <= 4000, "{name} exceeds 4000 bytes");
        }
        if matches!(
            name,
            "eix-config-voice" | "eix-config-latex" | "eix-doctor" | "project-onboarding"
        ) {
            assert!(
                skill.body.lines().count() <= 100,
                "{name} exceeds 100 lines"
            );
            assert!(skill.body.len() <= 6000, "{name} exceeds 6000 bytes");
        }
        if matches!(name, "eix-config-voice" | "eix-config-latex") {
            // A Windows checkout may keep CRLF, and the fence split is exact.
            let body = skill.body.replace("\r\n", "\n");
            let mut snippets = 0;
            for block in body.split("```toml\n").skip(1) {
                let snippet = block.split("```").next().unwrap();
                let config: Config = toml::from_str(snippet)
                    .unwrap_or_else(|error| panic!("{name} has invalid TOML: {error}"));
                if name == "eix-config-voice" {
                    assert!(config.voice.enabled);
                    assert!(!config.voice.refine.enabled);
                } else {
                    assert!(config.math.images);
                    assert_eq!(config.math.preamble, r"\newcommand{\R}{\mathbb{R}}");
                }
                snippets += 1;
            }
            assert!(snippets > 0, "{name} has no tested TOML example");
        }
        assert!(
            skill.allowed_tools.is_empty(),
            "{name} should not restrict tools"
        );
        assert!(
            skill.source.starts_with(global),
            "{name} did not load from the global config directory"
        );
    }
    let catalog = eix_core::available_skills_prompt(&skills, 8 * 1024);
    for name in [
        "db-migration",
        "incident-response",
        "api-contract",
        "eix-doctor",
        "project-onboarding",
        "git-conflict",
        "docs-sync",
        "dependency-upgrade",
    ] {
        assert!(catalog.contains(name), "catalog omits {name}");
    }
    assert!(catalog.contains("use_skill"));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn config_fragments_parse_into_real_settings() {
    let _guard = env_guard();
    let root = scratch("config");
    let path = root.join("config.toml");
    let mut text = String::new();
    for fragment in [
        examples().join("plugins/repo-guard/config.toml"),
        examples().join("mcp/workspace-notes/config.toml"),
    ] {
        text.push_str(&std::fs::read_to_string(&fragment).unwrap());
        text.push('\n');
    }
    std::fs::write(&path, &text).unwrap();
    let config = Config::load(Some(&path)).expect("example fragments are valid config");

    let server = config
        .mcp
        .servers
        .get("workspace-notes")
        .expect("mcp server registered");
    assert_eq!(server.command, "python3");
    assert!(server.enabled);
    assert_eq!(server.allowed_tools, vec!["search_notes", "add_note"]);
    assert!(server.env.contains_key("NOTES_FILE"));
    assert!(!server.args.is_empty());

    let plugin = config.plugins.get("repo-guard").expect("plugin registered");
    assert!(plugin.enabled);
    assert!(plugin.manifest.is_some());
    assert!(plugin.capabilities.contains(&PluginCapability::Hooks));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn plugin_manifest_and_runtime_agree() {
    let _guard = env_guard();
    let directory = examples().join("plugins/repo-guard");
    let manifest = PluginManifest::load(&directory.join("eix-plugin.toml")).unwrap();
    assert_eq!(manifest.name, "repo-guard");
    assert!(manifest.capabilities.contains(&PluginCapability::Tools));
    assert!(manifest.capabilities.contains(&PluginCapability::Hooks));
    let scan = manifest
        .contributes
        .commands
        .iter()
        .find(|command| command.name == "guard-scan")
        .expect("declarative scan command");
    assert_eq!(scan.action.as_deref(), Some("scan"));
    let (program, args) = manifest
        .server_command(&directory)
        .expect("server component");

    let Some(_) = python() else {
        eprintln!("python3 unavailable; skipping plugin runtime check");
        return;
    };
    let mut command = Command::new(&program);
    command.args(&args).current_dir(&directory);
    let mut peer = Peer::spawn(command);
    let init = peer.request(1, "initialize", protocol_version(&manifest));
    assert_eq!(init["api_version"], eix_core::PLUGIN_API_VERSION);
    assert_eq!(init["tools"][0]["name"], "secret_scan");
    assert_eq!(init["hooks"][0]["point"], "tool.before");

    // A synthetic credential: build it at runtime so this file never contains a
    // string that a secret scanner would flag.
    let token = format!("ghp_{}", "a".repeat(36));
    let notes = scratch("plugin-scan");
    std::fs::write(notes.join("config.txt"), format!("token = {token}\n")).unwrap();
    let scan = peer.request(
        2,
        "tools/call",
        json!({"tool": "secret_scan", "arguments": {"path": notes}}),
    );
    let text = scan["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("github-token"), "rule missing: {text}");
    assert!(text.contains("config.txt:1"), "location missing: {text}");
    assert!(!text.contains(&token), "the matched value leaked: {text}");
    assert_eq!(scan["structured"]["clean"], false);

    // The hook vetoes credential files and leaves ordinary patches alone.
    let deny = peer.request(
        3,
        "hooks/run",
        json!({
            "point": "tool.before",
            "tool": "apply_patch",
            "arguments": {"input": "*** Begin Patch\n*** Add File: deploy/.env\n+TOKEN=1\n*** End Patch"}
        }),
    );
    assert_eq!(deny["deny"], true);
    assert!(deny["reason"].as_str().unwrap().contains(".env"));
    let allow = peer.request(
        4,
        "hooks/run",
        json!({
            "point": "tool.before",
            "tool": "apply_patch",
            "arguments": {"input": "*** Begin Patch\n*** Update File: src/lib.rs\n+x\n*** End Patch"}
        }),
    );
    assert_eq!(allow, json!({}));
    let _ = std::fs::remove_dir_all(&notes);
}

#[test]
fn mcp_server_speaks_the_stdio_protocol() {
    let _guard = env_guard();
    let Some(mut command) = python() else {
        eprintln!("python3 unavailable; skipping MCP check");
        return;
    };
    let directory = examples().join("mcp/workspace-notes");
    let notes = scratch("mcp-notes").join("notes.json");
    command
        .arg(directory.join("server.py"))
        .env("NOTES_FILE", &notes)
        .current_dir(&directory);
    let mut peer = Peer::spawn(command);

    let init = peer.request(
        1,
        "initialize",
        json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": {"name": "eix-test", "version": "0"}
        }),
    );
    assert_eq!(init["protocolVersion"], "2025-06-18");
    assert_eq!(init["serverInfo"]["name"], "workspace-notes");

    let tools = peer.request(2, "tools/list", json!({}));
    let add = tools["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "add_note")
        .expect("add_note");
    // eix shows these hints in the description and never treats them as a
    // promise, so the example must declare the non-idempotent one honestly.
    assert_eq!(add["annotations"]["idempotentHint"], false);
    assert_eq!(add["annotations"]["readOnlyHint"], false);

    let added = peer.request(
        3,
        "tools/call",
        json!({"name": "add_note", "arguments": {"title": "Release", "text": "run make release"}}),
    );
    assert!(added["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("added note"));
    let found = peer.request(
        4,
        "tools/call",
        json!({"name": "search_notes", "arguments": {"query": "release"}}),
    );
    assert!(found["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("make release"));

    let resources = peer.request(5, "resources/list", json!({}));
    assert_eq!(resources["resources"].as_array().unwrap().len(), 1);
    let uri = resources["resources"][0]["uri"].as_str().unwrap();
    let read = peer.request(6, "resources/read", json!({"uri": uri}));
    assert!(read["contents"][0]["text"]
        .as_str()
        .unwrap()
        .contains("run make release"));

    let prompts = peer.request(7, "prompts/list", json!({}));
    assert_eq!(prompts["prompts"][0]["name"], "summarize");
    let prompt = peer.request(
        8,
        "prompts/get",
        json!({"name": "summarize", "arguments": {"count": "3"}}),
    );
    assert!(prompt["messages"][0]["content"]["text"]
        .as_str()
        .unwrap()
        .contains("Release"));
}
