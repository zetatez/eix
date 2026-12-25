//! End-to-end tests: real Unix socket, real SQLite, streaming mock provider.
//!
//! Each module groups tests by area; shared helpers stay in this root so the
//! modules only need `use super::*`.

// The daemon under test listens on a Unix socket, so the suite is Unix-only.
#![cfg(unix)]

mod agents;
mod blob;
mod history;
mod lifecycle;
mod parallel;
mod plugins;
mod projects;
mod remote;
mod sessions;
mod skills;
mod tools;
mod turn;
mod workspace;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use eix_core::{
    AgentRole, ApprovalResult, AttachResult, Config, DoctorReport, EventKind, EventsResult,
    FormatterConfig, HelloResult, ModelConfig, PermissionAction, PermissionRule, ProviderConfig,
    Request, Response, ServerMessage, SessionMode, SessionResult, SubmitResult, UndoResult,
    WorkspaceDiffResult, PROTOCOL_VERSION,
};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, ReadHalf, WriteHalf};
use tokio::net::{TcpListener, UnixStream};
use tokio::sync::{mpsc, oneshot, Mutex};

type ClientReader = BufReader<ReadHalf<UnixStream>>;

/// User prompts recorded in a session transcript, in order.
fn user_texts(attached: &AttachResult) -> Vec<String> {
    attached
        .events
        .iter()
        .filter(|event| event.kind == EventKind::UserMessage)
        .filter_map(|event| event.payload["text"].as_str().map(str::to_string))
        .collect()
}

/// Answers every request with the same tool call, for a model stuck in a loop.
async fn repeating_tool_provider(
    listener: TcpListener,
    bodies: Arc<Mutex<Vec<String>>>,
    rounds: usize,
) {
    loop {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        let bodies = Arc::clone(&bodies);
        tokio::spawn(async move {
            let Some(body) = read_http_body(&mut socket).await else {
                return;
            };
            let round = {
                let mut bodies = bodies.lock().await;
                bodies.push(body);
                bodies.len() - 1
            };
            // Identical arguments and a fresh call id every round, which is
            // what a model that ignores the previous result produces. Once the
            // pressure guard has had its say, the model answers so the turn can
            // end: there is deliberately no hard stop on the daemon side.
            let chunk = if round < rounds {
                json!({
                    "model": "mock-tools",
                    "choices": [{
                        "delta": {
                            "tool_calls": [{
                                "index": 0,
                                "id": format!("call_{round}"),
                                "type": "function",
                                "function": {
                                    "name": "exec_command",
                                    "arguments": "{\"cmd\":\"cat notes.txt\"}",
                                },
                            }]
                        },
                        "finish_reason": "tool_calls",
                    }],
                })
            } else {
                json!({
                    "model": "mock-tools",
                    "choices": [{
                        "delta": {"content": "finished"},
                        "finish_reason": "stop",
                    }],
                })
            };
            write_sse(&mut socket, &format!("data: {chunk}\n\ndata: [DONE]\n\n")).await;
        });
    }
}

/// Answers the first `rounds` requests with distinct read-only calls (so the
/// doomloop guard does not fire), then returns a final text answer.
async fn progressing_tool_provider(
    listener: TcpListener,
    bodies: Arc<Mutex<Vec<String>>>,
    rounds: usize,
) {
    loop {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        let bodies = Arc::clone(&bodies);
        tokio::spawn(async move {
            let Some(body) = read_http_body(&mut socket).await else {
                return;
            };
            let round = {
                let mut bodies = bodies.lock().await;
                bodies.push(body);
                bodies.len() - 1
            };
            let chunk = if round < rounds {
                json!({
                    "model": "mock-tools",
                    "choices": [{
                        "delta": {
                            "tool_calls": [{
                                "index": 0,
                                "id": format!("call_{round}"),
                                "type": "function",
                                "function": {
                                    "name": "exec_command",
                                    "arguments": format!("{{\"cmd\":\"ls d{round}\"}}"),
                                },
                            }]
                        },
                        "finish_reason": "tool_calls",
                    }],
                })
            } else {
                json!({
                    "model": "mock-tools",
                    "choices": [{
                        "delta": {"content": "finished"},
                        "finish_reason": "stop",
                    }],
                })
            };
            write_sse(&mut socket, &format!("data: {chunk}\n\ndata: [DONE]\n\n")).await;
        });
    }
}

/// Answers each round with a *different* read of the same file, so the
/// identical-batch guard never fires while the inspection guard should.
async fn rereading_tool_provider(
    listener: TcpListener,
    bodies: Arc<Mutex<Vec<String>>>,
    rounds: usize,
) {
    loop {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        let bodies = Arc::clone(&bodies);
        tokio::spawn(async move {
            let Some(body) = read_http_body(&mut socket).await else {
                return;
            };
            let round = {
                let mut bodies = bodies.lock().await;
                bodies.push(body);
                bodies.len() - 1
            };
            let chunk = if round < rounds {
                json!({
                    "model": "mock-tools",
                    "choices": [{
                        "delta": {
                            "tool_calls": [{
                                "index": 0,
                                "id": format!("call_{round}"),
                                "type": "function",
                                "function": {
                                    "name": "exec_command",
                                    "arguments": format!(
                                        "{{\"cmd\":\"sed -n '{}p' notes.txt\"}}",
                                        round + 1
                                    ),
                                },
                            }]
                        },
                        "finish_reason": "tool_calls",
                    }],
                })
            } else {
                json!({
                    "model": "mock-tools",
                    "choices": [{
                        "delta": {"content": "finished"},
                        "finish_reason": "stop",
                    }],
                })
            };
            write_sse(&mut socket, &format!("data: {chunk}\n\ndata: [DONE]\n\n")).await;
        });
    }
}

/// Answers the first two requests with `list_tasks`, then finishes. The second
/// call is the polling loop the daemon must refuse.
async fn polling_list_tasks_provider(listener: TcpListener, bodies: Arc<Mutex<Vec<String>>>) {
    loop {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        let bodies = Arc::clone(&bodies);
        tokio::spawn(async move {
            let Some(body) = read_http_body(&mut socket).await else {
                return;
            };
            let round = {
                let mut bodies = bodies.lock().await;
                bodies.push(body);
                bodies.len() - 1
            };
            let chunk = if round < 2 {
                json!({
                    "model": "mock-tools",
                    "choices": [{
                        "delta": {
                            "tool_calls": [{
                                "index": 0,
                                "id": format!("call_{round}"),
                                "type": "function",
                                "function": {"name": "list_tasks", "arguments": "{}"},
                            }]
                        },
                        "finish_reason": "tool_calls",
                    }],
                })
            } else {
                json!({
                    "model": "mock-tools",
                    "choices": [{
                        "delta": {"content": "waiting for the task to finish"},
                        "finish_reason": "stop",
                    }],
                })
            };
            write_sse(&mut socket, &format!("data: {chunk}\n\ndata: [DONE]\n\n")).await;
        });
    }
}

/// On the automatic completion report, tries to spawn a verification task,
/// then answers normally once the daemon refuses. Worker turns answer directly.
async fn coordinator_tries_to_verify_provider(
    listener: TcpListener,
    bodies: Arc<Mutex<Vec<String>>>,
) {
    loop {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        let bodies = Arc::clone(&bodies);
        tokio::spawn(async move {
            let Some(body) = read_http_body(&mut socket).await else {
                return;
            };
            bodies.lock().await.push(body.clone());
            let coordinator_report =
                body.contains("## Coordinator") && body.contains("Finished work follows");
            let already_refused = body.contains("started automatically to report work");
            let chunk = if coordinator_report && !already_refused {
                json!({
                    "model": "mock-tools",
                    "choices": [{
                        "delta": {
                            "tool_calls": [{
                                "index": 0,
                                "id": "call_verify",
                                "type": "function",
                                "function": {
                                    "name": "spawn_task",
                                    "arguments": "{\"title\":\"verify the work\",\"body\":\"check it again\"}",
                                },
                            }]
                        },
                        "finish_reason": "tool_calls",
                    }],
                })
            } else {
                json!({
                    "model": "mock-tools",
                    "choices": [{
                        "delta": {"content": "the work is finished"},
                        "finish_reason": "stop",
                    }],
                })
            };
            write_sse(&mut socket, &format!("data: {chunk}\n\ndata: [DONE]\n\n")).await;
        });
    }
}

/// The coordinator's automatic report turn answers slowly so the user can steer
/// it; once steered, it calls `list_tasks` to prove report-only was lifted.
async fn coordinator_steered_report_provider(
    listener: TcpListener,
    bodies: Arc<Mutex<Vec<String>>>,
) {
    loop {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        let bodies = Arc::clone(&bodies);
        tokio::spawn(async move {
            let Some(body) = read_http_body(&mut socket).await else {
                return;
            };
            bodies.lock().await.push(body.clone());
            let value: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
            let report = body.contains("Finished work follows");
            let steered = body.contains("please check the board now");
            let events = if report && !steered {
                tokio::time::sleep(Duration::from_millis(700)).await;
                final_text("the work is finished")
            } else if steered && !used_tool(&value, "list_tasks") {
                if body.contains("report-only restriction is lifted") {
                    tool_call_event(json!({}), "list_tasks", "call_board")
                } else {
                    final_text("missing lifted notice")
                }
            } else if used_tool(&value, "list_tasks") {
                final_text("acting on the request")
            } else {
                final_text("unexpected")
            };
            write_sse(&mut socket, &events).await;
        });
    }
}

/// Coordinator requests answer slowly so a worker can finish while the user's
/// coordinator turn is still running; worker requests answer immediately.
async fn slow_coordinator_provider(listener: TcpListener, bodies: Arc<Mutex<Vec<String>>>) {
    loop {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        let bodies = Arc::clone(&bodies);
        tokio::spawn(async move {
            let Some(body) = read_http_body(&mut socket).await else {
                return;
            };
            bodies.lock().await.push(body.clone());
            if body.contains("## Coordinator") {
                tokio::time::sleep(Duration::from_millis(800)).await;
            }
            let chunk = json!({
                "model": "mock-tools",
                "choices": [{
                    "delta": {"content": "ok"},
                    "finish_reason": "stop",
                }],
            });
            write_sse(&mut socket, &format!("data: {chunk}\n\ndata: [DONE]\n\n")).await;
        });
    }
}

/// Which card the worker blocks on in [`coordinator_relays_card_provider`].
#[derive(Clone, Copy)]
enum WorkerCard {
    Approval,
    Question,
}

/// The worker blocks on a card. Its coordinator wake carries the exact card,
/// and the coordinator model answers it with `answer action=approval` /
/// `answer action=question` instead of deciding on the worker's behalf.
async fn coordinator_relays_card_provider(
    listener: TcpListener,
    bodies: Arc<Mutex<Vec<String>>>,
    card: WorkerCard,
) {
    loop {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        let bodies = Arc::clone(&bodies);
        tokio::spawn(async move {
            let Some(body) = read_http_body(&mut socket).await else {
                return;
            };
            bodies.lock().await.push(body.clone());
            let value: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
            let events = if body.contains("## Coordinator") {
                if used_tool(&value, "answer") {
                    final_text("relayed")
                } else if let Some((kind, session, id)) = pending_card(&value) {
                    if kind == "input" {
                        tool_call_event(
                            json!({
                                "action": "question",
                                "session_id": session,
                                "input_id": id,
                                "answers": {"confirm": ["yes"]},
                            }),
                            "answer",
                            "call_answer_question",
                        )
                    } else {
                        tool_call_event(
                            json!({
                                "action": "approval",
                                "session_id": session,
                                "approval_id": id,
                                "decision": "approve",
                            }),
                            "answer",
                            "call_answer_approval",
                        )
                    }
                } else {
                    final_text("no card")
                }
            } else {
                match card {
                    WorkerCard::Approval => {
                        if used_tool(&value, "exec_command") {
                            final_text("done")
                        } else {
                            tool_call_event(json!({"cmd": "rm a.txt"}), "exec_command", "call_rm")
                        }
                    }
                    WorkerCard::Question => {
                        if used_tool(&value, "request_user_input") {
                            final_text("done")
                        } else {
                            tool_call_event(
                                json!({
                                    "questions": [{
                                        "id": "confirm",
                                        "header": "Confirm",
                                        "question": "Should I continue?",
                                        "options": [{"label": "yes"}, {"label": "no"}],
                                    }]
                                }),
                                "request_user_input",
                                "call_question",
                            )
                        }
                    }
                }
            };
            write_sse(&mut socket, &events).await;
        });
    }
}

/// The first pending card in a coordinator wake: kind, owning session and id.
fn pending_card(value: &Value) -> Option<(String, String, String)> {
    for message in value["messages"].as_array()? {
        let Some(text) = message["content"].as_str() else {
            continue;
        };
        for line in text.lines() {
            let Some(rest) = line.strip_prefix("- ") else {
                continue;
            };
            let Some(session_part) = rest.split("· session ").nth(1) else {
                continue;
            };
            let mut parts = session_part.split(" · id ");
            let session = parts.next()?.trim().to_string();
            let id = parts.next()?.trim().to_string();
            let kind = rest.split(" · ").next()?.trim().to_string();
            return Some((kind, session, id));
        }
    }
    None
}

/// Answers the first request with a `sleep` that outlives `timeout_ms`, then
/// stops after the tool result.
async fn timeout_provider(listener: TcpListener) {
    loop {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        tokio::spawn(async move {
            let Some(body) = read_http_body(&mut socket).await else {
                return;
            };
            let value: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
            let has_tool_result = value["messages"]
                .as_array()
                .map(|messages| messages.iter().any(|message| message["role"] == "tool"))
                .unwrap_or(false);
            let events = if has_tool_result {
                let chunk = json!({
                    "model": "mock-timeout",
                    "choices": [{"delta": {"content": "done"}, "finish_reason": "stop"}],
                });
                format!("data: {chunk}\n\ndata: [DONE]\n\n")
            } else {
                tool_call_event(
                    json!({"cmd": "sleep 30", "timeout_ms": 300, "yield_time_ms": 250}),
                    "exec_command",
                    "call_timeout",
                )
            };
            write_sse(&mut socket, &events).await;
        });
    }
}

/// Wait for a specific bus notification, discarding unrelated ones.
async fn wait_notification(client: &mut TestClient, method: &str) -> anyhow::Result<Value> {
    loop {
        let notification = client.next_notification().await?;
        if notification.method == method {
            return Ok(notification.params);
        }
    }
}

async fn wait_turn(client: &mut TestClient) -> anyhow::Result<String> {
    let mut text = String::new();
    loop {
        let notification = client.next_notification().await?;
        match notification.method.as_str() {
            "message.delta" => {
                if let Some(delta) = notification.params["delta"].as_str() {
                    text.push_str(delta);
                }
            }
            "turn.completed" => {
                if let Some(error) = notification.params["error"].as_str() {
                    anyhow::bail!("turn failed: {error}");
                }
                return Ok(text);
            }
            _ => {}
        }
    }
}

/// Applies a fixed patch to a path outside the session workspace.
async fn external_patch_provider(listener: TcpListener, target: String) {
    loop {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        let target = target.clone();
        tokio::spawn(async move {
            let Some(body) = read_http_body(&mut socket).await else {
                return;
            };
            let value: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
            let has_tool_result = value["messages"]
                .as_array()
                .map(|messages| messages.iter().any(|message| message["role"] == "tool"))
                .unwrap_or(false);
            let events = if has_tool_result {
                let chunk = json!({
                    "model": "mock-tools",
                    "choices": [{"delta": {"content": "done"}, "finish_reason": "stop"}],
                });
                format!("data: {chunk}\n\ndata: [DONE]\n\n")
            } else {
                let patch = format!(
                    "*** Begin Patch\n*** Update File: {target}\n@@\n-before\n+after\n*** End Patch\n"
                );
                let arguments = json!({"patchText": patch}).to_string();
                let chunk = json!({
                    "model": "mock-tools",
                    "choices": [{
                        "delta": {
                            "tool_calls": [{
                                "index": 0,
                                "id": "call_1",
                                "type": "function",
                                "function": {"name": "apply_patch", "arguments": arguments},
                            }]
                        },
                        "finish_reason": "tool_calls",
                    }],
                });
                format!("data: {chunk}\n\ndata: [DONE]\n\n")
            };
            write_sse(&mut socket, &events).await;
        });
    }
}

fn git(dir: &Path, args: &[&str]) -> std::process::Output {
    let output = std::process::Command::new("git")
        .args(["-c", "user.email=eix@example.com", "-c", "user.name=eix"])
        .args(args)
        .current_dir(dir)
        .output()
        .expect("run git");
    // `-c` only covers this invocation, but the daemon shells out to git on its
    // own (`worktree::commit_all`), so the identity has to be persisted into the
    // repo config for those commits to succeed. Worktrees share the repo config.
    if args.first() == Some(&"init") && output.status.success() {
        for (key, value) in [("user.email", "eix@example.com"), ("user.name", "eix")] {
            std::process::Command::new("git")
                .args(["config", key, value])
                .current_dir(dir)
                .output()
                .expect("git config");
        }
    }
    output
}

fn git_stdout(dir: &Path, args: &[&str]) -> String {
    let output = git(dir, args);
    assert!(
        output.status.success(),
        "git {}: {}",
        args.join(" "),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

/// Newline-JSON client for the TCP listener (no auto-start, no Unix socket).
struct RawTcp {
    reader: BufReader<ReadHalf<tokio::net::TcpStream>>,
    writer: WriteHalf<tokio::net::TcpStream>,
    next_id: u64,
}

impl RawTcp {
    async fn connect(addr: &str) -> anyhow::Result<Self> {
        let mut last = None;
        for _ in 0..100 {
            match tokio::net::TcpStream::connect(addr).await {
                Ok(stream) => {
                    let (read, write) = tokio::io::split(stream);
                    return Ok(Self {
                        reader: BufReader::new(read),
                        writer: write,
                        next_id: 1,
                    });
                }
                Err(err) => {
                    last = Some(err);
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }
        }
        Err(anyhow::anyhow!(
            "cannot connect to tcp {addr}: {}",
            last.map(|err| err.to_string()).unwrap_or_default()
        ))
    }

    async fn send(&mut self, method: &str, params: Value) -> anyhow::Result<Option<Response>> {
        let id = self.next_id;
        self.next_id += 1;
        let mut line = serde_json::to_vec(&Request::new(id, method, params))?;
        line.push(b'\n');
        self.writer.write_all(&line).await?;
        self.writer.flush().await?;
        let mut buf = String::new();
        if self.reader.read_line(&mut buf).await? == 0 {
            return Ok(None);
        }
        match serde_json::from_str::<ServerMessage>(buf.trim_end())? {
            ServerMessage::Response(response) => Ok(Some(response)),
            ServerMessage::Notification(_) => Ok(None),
        }
    }

    async fn recv_notification(&mut self) -> anyhow::Result<Option<String>> {
        let mut buf = String::new();
        if self.reader.read_line(&mut buf).await? == 0 {
            return Ok(None);
        }
        Ok(
            match serde_json::from_str::<ServerMessage>(buf.trim_end())? {
                ServerMessage::Notification(note) => Some(note.method),
                ServerMessage::Response(_) => None,
            },
        )
    }

    /// Send a request and return its response, discarding any notification
    /// that arrives first. A daemon that broadcasts `session.updated` between
    /// the request and its answer would otherwise make the caller see `None`.
    async fn send_until_response(
        &mut self,
        method: &str,
        params: Value,
    ) -> anyhow::Result<Response> {
        let id = self.next_id;
        self.next_id += 1;
        let mut line = serde_json::to_vec(&Request::new(id, method, params))?;
        line.push(b'\n');
        self.writer.write_all(&line).await?;
        self.writer.flush().await?;
        loop {
            let mut buf = String::new();
            if self.reader.read_line(&mut buf).await? == 0 {
                anyhow::bail!("daemon closed the connection before answering {method}");
            }
            match serde_json::from_str::<ServerMessage>(buf.trim_end())? {
                ServerMessage::Response(response) if response.id == id => return Ok(response),
                ServerMessage::Response(_) | ServerMessage::Notification(_) => continue,
            }
        }
    }
}

struct TestClient {
    reader: ClientReader,
    writer: WriteHalf<UnixStream>,
    next_id: u64,
    /// Notifications seen while waiting for a response.
    pending: std::collections::VecDeque<eix_core::Notification>,
}

impl TestClient {
    async fn request<T: serde::de::DeserializeOwned>(
        &mut self,
        method: &str,
        params: Value,
    ) -> anyhow::Result<T> {
        let id = self.next_id;
        self.next_id += 1;
        let mut line = serde_json::to_vec(&Request::new(id, method, params))?;
        line.push(b'\n');
        self.writer.write_all(&line).await?;
        self.writer.flush().await?;
        loop {
            match read_message(&mut self.reader).await? {
                ServerMessage::Response(Response {
                    id: response_id,
                    result,
                    error,
                }) if response_id == id => {
                    if let Some(error) = error {
                        anyhow::bail!("{}: {}", error.code, error.message);
                    }
                    return Ok(serde_json::from_value(result.unwrap_or(Value::Null))?);
                }
                ServerMessage::Response(other) => {
                    anyhow::bail!("unexpected response id {}", other.id)
                }
                ServerMessage::Notification(notification) => self.pending.push_back(notification),
            }
        }
    }

    async fn next_notification(&mut self) -> anyhow::Result<eix_core::Notification> {
        if let Some(notification) = self.pending.pop_front() {
            return Ok(notification);
        }
        match read_message(&mut self.reader).await? {
            ServerMessage::Notification(notification) => Ok(notification),
            ServerMessage::Response(response) => {
                anyhow::bail!("unexpected response id {}", response.id)
            }
        }
    }

    /// Send a request that is expected to fail and return the error code.
    async fn request_error(&mut self, method: &str, params: Value) -> anyhow::Result<String> {
        let id = self.next_id;
        self.next_id += 1;
        let mut line = serde_json::to_vec(&Request::new(id, method, params))?;
        line.push(b'\n');
        self.writer.write_all(&line).await?;
        self.writer.flush().await?;
        loop {
            match read_message(&mut self.reader).await? {
                ServerMessage::Response(Response {
                    id: response_id,
                    result,
                    error,
                }) if response_id == id => {
                    if let Some(error) = error {
                        return Ok(error.code);
                    }
                    anyhow::bail!("request unexpectedly succeeded: {result:?}");
                }
                ServerMessage::Response(other) => {
                    anyhow::bail!("unexpected response id {}", other.id)
                }
                ServerMessage::Notification(notification) => self.pending.push_back(notification),
            }
        }
    }
}

async fn connect(socket: &Path) -> anyhow::Result<TestClient> {
    let mut last = None;
    for _ in 0..100 {
        match UnixStream::connect(socket).await {
            Ok(stream) => {
                let (read, write) = tokio::io::split(stream);
                return Ok(TestClient {
                    reader: BufReader::new(read),
                    writer: write,
                    next_id: 1,
                    pending: std::collections::VecDeque::new(),
                });
            }
            Err(err) => {
                last = Some(err);
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
    }
    anyhow::bail!("cannot connect to daemon: {:?}", last)
}

async fn read_message(reader: &mut ClientReader) -> anyhow::Result<ServerMessage> {
    let mut line = String::new();
    if reader.read_line(&mut line).await? == 0 {
        anyhow::bail!("daemon closed the connection");
    }
    Ok(serde_json::from_str(line.trim_end())?)
}

async fn mock_provider(listener: TcpListener, bodies: Arc<Mutex<Vec<String>>>) {
    mock_provider_delayed(listener, bodies, Duration::ZERO).await
}

/// Like `mock_provider`, but waits before answering a chat request so a test
/// can submit the next prompt while a turn is still running.
async fn mock_provider_delayed(
    listener: TcpListener,
    bodies: Arc<Mutex<Vec<String>>>,
    delay: Duration,
) {
    loop {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        let bodies = Arc::clone(&bodies);
        tokio::spawn(async move {
            let mut buf = Vec::new();
            let header_end = loop {
                let mut chunk = [0u8; 1024];
                let Ok(n) = socket.read(&mut chunk).await else {
                    return;
                };
                if n == 0 {
                    return;
                }
                buf.extend_from_slice(&chunk[..n]);
                if let Some(pos) = find_header_end(&buf) {
                    break pos;
                }
            };
            let headers = String::from_utf8_lossy(&buf[..header_end]).to_ascii_lowercase();
            let length: usize = headers
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .and_then(|value| value.trim().parse().ok())
                .unwrap_or(0);
            while buf.len() < header_end + length {
                let mut chunk = [0u8; 1024];
                let Ok(n) = socket.read(&mut chunk).await else {
                    return;
                };
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
            }
            if headers.starts_with("get /v1/models") || headers.starts_with("get /models") {
                let body =
                    r#"{"data":[{"id":"mock-auto"},{"id":"mock-other","context_length":12345}]}"#;
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.flush().await;
                return;
            }
            let body = String::from_utf8_lossy(&buf[header_end..header_end + length]).to_string();
            bodies.lock().await.push(body);

            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            let events = concat!(
                "data: {\"model\":\"mock-1\",\"choices\":[{\"delta\":{\"content\":\"Hello \"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{\"content\":\"from \"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{\"content\":\"mock\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":2,\"total_tokens\":5}}\n\n",
                "data: [DONE]\n\n",
            );
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                events.len(),
                events
            );
            let _ = socket.write_all(response.as_bytes()).await;
            let _ = socket.flush().await;
        });
    }
}

/// Reply with an OpenAI-style content array that carries an image part.
async fn image_provider(listener: TcpListener, bodies: Arc<Mutex<Vec<String>>>) {
    loop {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        let bodies = Arc::clone(&bodies);
        tokio::spawn(async move {
            let Some(body) = read_http_body(&mut socket).await else {
                return;
            };
            bodies.lock().await.push(body);
            let events = concat!(
                "data: {\"model\":\"mock-image\",\"choices\":[{\"delta\":{\"content\":[{\"type\":\"image_url\",\"image_url\":{\"url\":\"data:image/png;base64,QUJD\"}}]}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{\"content\":\"done\"},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n",
            );
            write_sse(&mut socket, events).await;
        });
    }
}

/// Like `mock_provider`, but records the raw request headers so tests can
/// assert on provider authentication.
async fn header_capturing_provider(listener: TcpListener, headers: Arc<Mutex<Vec<String>>>) {
    loop {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        let headers = Arc::clone(&headers);
        tokio::spawn(async move {
            let mut buf = Vec::new();
            let header_end = loop {
                let mut chunk = [0u8; 1024];
                let Ok(n) = socket.read(&mut chunk).await else {
                    return;
                };
                if n == 0 {
                    return;
                }
                buf.extend_from_slice(&chunk[..n]);
                if let Some(pos) = find_header_end(&buf) {
                    break pos;
                }
            };
            let raw = String::from_utf8_lossy(&buf[..header_end]).to_string();
            let lower = raw.to_ascii_lowercase();
            let length: usize = lower
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .and_then(|value| value.trim().parse().ok())
                .unwrap_or(0);
            while buf.len() < header_end + length {
                let mut chunk = [0u8; 1024];
                let Ok(n) = socket.read(&mut chunk).await else {
                    return;
                };
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
            }
            headers.lock().await.push(raw);
            let events = concat!(
                "data: {\"model\":\"mock-1\",\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n",
            );
            write_sse(&mut socket, events).await;
        });
    }
}

async fn flaky_provider(listener: TcpListener, failures: usize, bodies: Arc<Mutex<Vec<String>>>) {
    let remaining = Arc::new(Mutex::new(failures));
    loop {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        let bodies = Arc::clone(&bodies);
        let remaining = Arc::clone(&remaining);
        tokio::spawn(async move {
            let Some(body) = read_http_body(&mut socket).await else {
                return;
            };
            bodies.lock().await.push(body);
            let fail = {
                let mut remaining = remaining.lock().await;
                if *remaining > 0 {
                    *remaining -= 1;
                    true
                } else {
                    false
                }
            };
            if fail {
                write_http_error(
                    &mut socket,
                    "503 Service Unavailable",
                    r#"{"error":{"message":"temporarily overloaded"}}"#,
                )
                .await;
                return;
            }
            let events = concat!(
                "data: {\"model\":\"mock-retry\",\"choices\":[{\"delta\":{\"content\":\"recovered\"},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n",
            );
            write_sse(&mut socket, events).await;
        });
    }
}

/// First request answers the exact 502 an upstream gateway returns when its
/// channel pool has no usable key; every later request succeeds.
async fn upstream_channel_provider(listener: TcpListener, bodies: Arc<Mutex<Vec<String>>>) {
    let first = Arc::new(Mutex::new(true));
    loop {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        let bodies = Arc::clone(&bodies);
        let first = Arc::clone(&first);
        tokio::spawn(async move {
            let Some(body) = read_http_body(&mut socket).await else {
                return;
            };
            bodies.lock().await.push(body);
            let first = {
                let mut first = first.lock().await;
                let value = *first;
                *first = false;
                value
            };
            if first {
                write_http_error(
                    &mut socket,
                    "502 Bad Gateway",
                    r#"{"error":{"message":"channel opencode: channel has no enabled key","type":"upstream_error"}}"#,
                )
                .await;
                return;
            }
            let events = concat!(
                "data: {\"model\":\"mock-retry\",\"choices\":[{\"delta\":{\"content\":\"recovered\"},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n",
            );
            write_sse(&mut socket, events).await;
        });
    }
}

/// Always answers 401 with a rejected-key body, so a test can prove the retry is
/// bounded instead of looping on an error that can never clear.
async fn bad_key_provider(listener: TcpListener, bodies: Arc<Mutex<Vec<String>>>) {
    loop {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        let bodies = Arc::clone(&bodies);
        tokio::spawn(async move {
            let Some(body) = read_http_body(&mut socket).await else {
                return;
            };
            bodies.lock().await.push(body);
            write_http_error(
                &mut socket,
                "401 Unauthorized",
                r#"{"error":{"message":"Incorrect API key provided","type":"invalid_request_error"}}"#,
            )
            .await;
        });
    }
}

async fn rate_limit_provider(listener: TcpListener, bodies: Arc<Mutex<Vec<String>>>) {
    let first = Arc::new(Mutex::new(true));
    loop {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        let bodies = Arc::clone(&bodies);
        let first = Arc::clone(&first);
        tokio::spawn(async move {
            let Some(body) = read_http_body(&mut socket).await else {
                return;
            };
            bodies.lock().await.push(body);
            let first = {
                let mut first = first.lock().await;
                let value = *first;
                *first = false;
                value
            };
            if first {
                let body = r#"{"error":{"message":"rate limit exceeded"}}"#;
                let response = format!(
                    "HTTP/1.1 429 Too Many Requests\r\nContent-Type: application/json\r\nRetry-After: 1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.flush().await;
                return;
            }
            let events = concat!(
                "data: {\"model\":\"mock-retry\",\"choices\":[{\"delta\":{\"content\":\"recovered\"},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n",
            );
            write_sse(&mut socket, events).await;
        });
    }
}

async fn partial_failure_provider(listener: TcpListener, bodies: Arc<Mutex<Vec<String>>>) {
    let first = Arc::new(Mutex::new(true));
    loop {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        let bodies = Arc::clone(&bodies);
        let first = Arc::clone(&first);
        tokio::spawn(async move {
            let Some(body) = read_http_body(&mut socket).await else {
                return;
            };
            bodies.lock().await.push(body);
            let first = {
                let mut first = first.lock().await;
                let value = *first;
                *first = false;
                value
            };
            if first {
                // Advertise more bytes than we send, then close: the partial
                // delta reaches the client before the transport fails.
                let events = "data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\n";
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{events}",
                    events.len() + 1024
                );
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.flush().await;
                return;
            }
            let events = concat!(
                "data: {\"model\":\"mock-retry\",\"choices\":[{\"delta\":{\"content\":\"recovered\"},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n",
            );
            write_sse(&mut socket, events).await;
        });
    }
}

/// Answers the first request with a bare text answer cut by the output token
/// limit (the way a reasoning-heavy model can stop mid-figure), then continues
/// it, the way a real provider resumes at the cut point.
async fn truncated_answer_provider(listener: TcpListener, bodies: Arc<Mutex<Vec<String>>>) {
    let first = Arc::new(Mutex::new(true));
    loop {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        let bodies = Arc::clone(&bodies);
        let first = Arc::clone(&first);
        tokio::spawn(async move {
            let Some(body) = read_http_body(&mut socket).await else {
                return;
            };
            bodies.lock().await.push(body);
            let first = {
                let mut first = first.lock().await;
                let value = *first;
                *first = false;
                value
            };
            let events = if first {
                concat!(
                    "data: {\"model\":\"mock-length\",\"choices\":[{\"delta\":{\"content\":\"half an answer\\n\\n```mermaid\"},\"finish_reason\":\"length\"}]}\n\n",
                    // Most of the first budget went to reasoning: the
                    // continuation should lower the effort so the rest of the
                    // answer fits.
                    "data: {\"model\":\"mock-length\",\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":8192,\"total_tokens\":8202,\"completion_tokens_details\":{\"reasoning_tokens\":7311}}}\n\n",
                    "data: [DONE]\n\n",
                )
            } else {
                concat!(
                    "data: {\"model\":\"mock-length\",\"choices\":[{\"delta\":{\"content\":\"flowchart LR\\nA-->B\\n```\\n\"},\"finish_reason\":\"stop\"}]}\n\n",
                    "data: [DONE]\n\n",
                )
            };
            write_sse(&mut socket, events).await;
        });
    }
}

/// Always stops at the output token limit, to prove the continuation cap is
/// bounded and the leftover fragment is marked rather than silently finished.
async fn endless_truncated_provider(listener: TcpListener, bodies: Arc<Mutex<Vec<String>>>) {
    loop {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        let bodies = Arc::clone(&bodies);
        tokio::spawn(async move {
            let Some(body) = read_http_body(&mut socket).await else {
                return;
            };
            bodies.lock().await.push(body);
            let events = concat!(
                "data: {\"model\":\"mock-length\",\"choices\":[{\"delta\":{\"content\":\"chunk \"},\"finish_reason\":\"length\"}]}\n\n",
                "data: [DONE]\n\n",
            );
            write_sse(&mut socket, events).await;
        });
    }
}

/// Spends the whole output budget on reasoning and never emits visible text,
/// to prove the continuation loop stops instead of retrying forever.
async fn reasoning_only_provider(listener: TcpListener, bodies: Arc<Mutex<Vec<String>>>) {
    loop {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        let bodies = Arc::clone(&bodies);
        tokio::spawn(async move {
            let Some(body) = read_http_body(&mut socket).await else {
                return;
            };
            bodies.lock().await.push(body);
            let events = concat!(
                "data: {\"model\":\"mock-length\",\"choices\":[{\"delta\":{\"reasoning_content\":\"thinking in circles\"},\"finish_reason\":\"length\"}]}\n\n",
                "data: {\"model\":\"mock-length\",\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":8192,\"total_tokens\":8202,\"completion_tokens_details\":{\"reasoning_tokens\":8192}}}\n\n",
                "data: [DONE]\n\n",
            );
            write_sse(&mut socket, events).await;
        });
    }
}

/// Spends the first request's whole budget on reasoning, then answers the
/// rescue prompt with a real apply_patch tool call, proving a silent cut does
/// not force a coding turn to stop with a text-only final answer.
async fn reasoning_cut_then_tool_provider(listener: TcpListener, bodies: Arc<Mutex<Vec<String>>>) {
    let turns = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    loop {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        let bodies = Arc::clone(&bodies);
        let turns = Arc::clone(&turns);
        tokio::spawn(async move {
            let Some(body) = read_http_body(&mut socket).await else {
                return;
            };
            let value: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
            bodies.lock().await.push(body);
            let has_tool_result = value["messages"]
                .as_array()
                .map(|messages| messages.iter().any(|message| message["role"] == "tool"))
                .unwrap_or(false);
            let events = if has_tool_result {
                let chunk = json!({
                    "model": "mock-length",
                    "choices": [{"delta": {"content": "done"}, "finish_reason": "stop"}],
                });
                format!("data: {chunk}\n\ndata: [DONE]\n\n")
            } else if turns.fetch_add(1, Ordering::SeqCst) == 0 {
                concat!(
                    "data: {\"model\":\"mock-length\",\"choices\":[{\"delta\":{\"reasoning_content\":\"thinking in circles\"},\"finish_reason\":\"length\"}]}\n\n",
                    "data: {\"model\":\"mock-length\",\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":8192,\"total_tokens\":8202,\"completion_tokens_details\":{\"reasoning_tokens\":8192}}}\n\n",
                    "data: [DONE]\n\n",
                )
                .to_string()
            } else {
                let patch = "*** Begin Patch\n*** Update File: out.txt\n@@\n-before\n+fixed\n*** End Patch\n";
                tool_call_event(json!({"patchText": patch}), "apply_patch", "call_fix")
            };
            write_sse(&mut socket, &events).await;
        });
    }
}

/// Spends the whole budget on reasoning until the continuation cap is reached,
/// then answers the failure-prompted recovery round with a real apply_patch
/// tool call, proving the cap hands the failure back to the model and lets it
/// split into one smaller complete step.
async fn reasoning_cut_then_recovery_tool_provider(
    listener: TcpListener,
    bodies: Arc<Mutex<Vec<String>>>,
) {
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
            let recovery = body.contains("Recovery after repeated truncation failure");
            let has_tool_result = value["messages"]
                .as_array()
                .map(|messages| messages.iter().any(|message| message["role"] == "tool"))
                .unwrap_or(false);
            bodies.lock().await.push(body);
            let events = if has_tool_result {
                let chunk = json!({
                    "model": "mock-length",
                    "choices": [{"delta": {"content": "done"}, "finish_reason": "stop"}],
                });
                format!("data: {chunk}\n\ndata: [DONE]\n\n")
            } else if recovery {
                let patch = "*** Begin Patch\n*** Update File: out.txt\n@@\n-before\n+fixed\n*** End Patch\n";
                tool_call_event(json!({"patchText": patch}), "apply_patch", "call_recover")
            } else {
                concat!(
                    "data: {\"model\":\"mock-length\",\"choices\":[{\"delta\":{\"reasoning_content\":\"thinking in circles\"},\"finish_reason\":\"length\"}]}\n\n",
                    "data: {\"model\":\"mock-length\",\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":8192,\"total_tokens\":8202,\"completion_tokens_details\":{\"reasoning_tokens\":8192}}}\n\n",
                    "data: [DONE]\n\n",
                )
                .to_string()
            };
            write_sse(&mut socket, &events).await;
        });
    }
}

/// Alternates silent reasoning cuts with successful tool calls before a final
/// answer. Used to prove truncation counters cover one consecutive failure
/// episode: earlier recovered cuts must not exhaust the budget for a later cut
/// in the same long turn.
async fn alternating_silent_cut_and_tool_provider(
    listener: TcpListener,
    bodies: Arc<Mutex<Vec<String>>>,
) {
    let turns = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    loop {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        let bodies = Arc::clone(&bodies);
        let turns = Arc::clone(&turns);
        tokio::spawn(async move {
            let Some(body) = read_http_body(&mut socket).await else {
                return;
            };
            bodies.lock().await.push(body);
            let n = turns.fetch_add(1, Ordering::SeqCst) + 1;
            let events = if n >= 13 {
                let chunk = json!({
                    "model": "mock-length",
                    "choices": [{"delta": {"content": "done"}, "finish_reason": "stop"}],
                });
                format!("data: {chunk}\n\ndata: [DONE]\n\n")
            } else if n % 2 == 1 {
                concat!(
                    "data: {\"model\":\"mock-length\",\"choices\":[{\"delta\":{\"reasoning_content\":\"thinking in circles\"},\"finish_reason\":\"length\"}]}\n\n",
                    "data: {\"model\":\"mock-length\",\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":8192,\"total_tokens\":8202,\"completion_tokens_details\":{\"reasoning_tokens\":8192}}}\n\n",
                    "data: [DONE]\n\n",
                )
                .to_string()
            } else {
                let patch = format!(
                    "*** Begin Patch\n*** Add File: step_{n}.txt\n+step {n}\n*** End Patch\n"
                );
                tool_call_event(
                    json!({"patchText": patch}),
                    "apply_patch",
                    &format!("call_{n}"),
                )
            };
            write_sse(&mut socket, &events).await;
        });
    }
}

/// Cuts the first response while it is writing a tool call, leaving invalid
/// arguments, then retries the step as a complete tool call on the rescue
/// prompt. The first failed call must not become a final assistant message.
async fn incomplete_tool_call_provider(listener: TcpListener, bodies: Arc<Mutex<Vec<String>>>) {
    let turns = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    loop {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        let bodies = Arc::clone(&bodies);
        let turns = Arc::clone(&turns);
        tokio::spawn(async move {
            let Some(body) = read_http_body(&mut socket).await else {
                return;
            };
            let value: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
            bodies.lock().await.push(body);
            let has_tool_result = value["messages"]
                .as_array()
                .map(|messages| messages.iter().any(|message| message["role"] == "tool"))
                .unwrap_or(false);
            let events = if has_tool_result {
                let chunk = json!({
                    "model": "mock-length",
                    "choices": [{"delta": {"content": "done"}, "finish_reason": "stop"}],
                });
                format!("data: {chunk}\n\ndata: [DONE]\n\n")
            } else if turns.fetch_add(1, Ordering::SeqCst) == 0 {
                let arguments = "{\"patchText\":\"*** Begin Patch\n*** Update File: out.txt\n@@\n-before\n+fixed";
                let chunk = json!({
                    "model": "mock-length",
                    "choices": [{
                        "delta": {
                            "tool_calls": [{
                                "index": 0,
                                "id": "call_bad",
                                "type": "function",
                                "function": {"name": "apply_patch", "arguments": arguments},
                            }]
                        },
                        "finish_reason": "length",
                    }],
                });
                format!("data: {chunk}\n\ndata: [DONE]\n\n")
            } else {
                let patch = "*** Begin Patch\n*** Update File: out.txt\n@@\n-before\n+fixed\n*** End Patch\n";
                tool_call_event(json!({"patchText": patch}), "apply_patch", "call_fix")
            };
            write_sse(&mut socket, &events).await;
        });
    }
}

async fn quota_provider(listener: TcpListener, bodies: Arc<Mutex<Vec<String>>>) {
    loop {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        let bodies = Arc::clone(&bodies);
        tokio::spawn(async move {
            let Some(body) = read_http_body(&mut socket).await else {
                return;
            };
            bodies.lock().await.push(body);
            write_http_error(
                &mut socket,
                "429 Too Many Requests",
                r#"{"error":{"type":"insufficient_quota","message":"You exceeded your current quota"}}"#,
            )
            .await;
        });
    }
}

async fn write_http_error(socket: &mut tokio::net::TcpStream, status: &str, body: &str) {
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = socket.write_all(response.as_bytes()).await;
    let _ = socket.flush().await;
}

async fn slow_provider(listener: TcpListener) {
    let Ok((mut socket, _)) = listener.accept().await else {
        return;
    };

    let mut buf = Vec::new();
    let header_end = loop {
        let mut chunk = [0u8; 1024];
        let Ok(n) = socket.read(&mut chunk).await else {
            return;
        };
        if n == 0 {
            return;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = find_header_end(&buf) {
            break pos;
        }
    };
    let headers = String::from_utf8_lossy(&buf[..header_end]).to_ascii_lowercase();
    let length: usize = headers
        .lines()
        .find_map(|line| line.strip_prefix("content-length:"))
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(0);
    while buf.len() < header_end + length {
        let mut chunk = [0u8; 1024];
        let Ok(n) = socket.read(&mut chunk).await else {
            return;
        };
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }

    let mut events =
        vec!["data: {\"choices\":[{\"delta\":{\"content\":\"part\"}}]}\n\n".to_string()];
    for _ in 0..20 {
        events.push("data: {\"choices\":[{\"delta\":{\"content\":\".\"}}]}\n\n".to_string());
    }
    events.push("data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n".to_string());
    events.push("data: [DONE]\n\n".to_string());

    let total: usize = events.iter().map(String::len).sum();
    let header = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {total}\r\nConnection: close\r\n\r\n"
    );
    if socket.write_all(header.as_bytes()).await.is_err() {
        return;
    }
    for event in events {
        if socket.write_all(event.as_bytes()).await.is_err() {
            return;
        }
        if socket.flush().await.is_err() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(80)).await;
    }
}

async fn tool_provider(listener: TcpListener, bodies: Arc<Mutex<Vec<String>>>) {
    tool_provider_with_content(listener, bodies, "hello".to_string()).await;
}
async fn tool_provider_with_content(
    listener: TcpListener,
    bodies: Arc<Mutex<Vec<String>>>,
    content: String,
) {
    loop {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        let bodies = Arc::clone(&bodies);
        let content = content.clone();
        tokio::spawn(async move {
            let Some(body) = read_http_body(&mut socket).await else {
                return;
            };
            let value: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
            bodies.lock().await.push(body);

            let has_tool_result = value["messages"]
                .as_array()
                .map(|messages| messages.iter().any(|message| message["role"] == "tool"))
                .unwrap_or(false);
            let events = if has_tool_result {
                let chunk = json!({
                    "model": "mock-tools",
                    "choices": [{"delta": {"content": "done"}, "finish_reason": "stop"}],
                });
                format!("data: {chunk}\n\ndata: [DONE]\n\n")
            } else {
                let added: String = content.lines().map(|line| format!("+{line}\n")).collect();
                let patch = format!(
                    "*** Begin Patch\n*** Update File: out.txt\n@@\n-before\n{added}*** End Patch\n"
                );
                let arguments = json!({"patchText": patch}).to_string();
                let chunk = json!({
                    "model": "mock-tools",
                    "choices": [{
                        "delta": {
                            "tool_calls": [{
                                "index": 0,
                                "id": "call_1",
                                "type": "function",
                                "function": {"name": "apply_patch", "arguments": arguments},
                            }]
                        },
                        "finish_reason": "tool_calls",
                    }],
                });
                format!("data: {chunk}\n\ndata: [DONE]\n\n")
            };
            write_sse(&mut socket, &events).await;
        });
    }
}

/// Mock provider for a two-turn session over a two-line file. The first turn
/// edits `alpha`, the second edits `beta`, so reverting one turn must leave
/// the other line's change alone.
async fn two_line_patch_provider(listener: TcpListener) {
    // One counter per mock instance: the first turn's tool call is request 0,
    // the second turn's is request 1. Never infer the turn from the message
    // text: the daemon injects `<directives>`/`<environment>` as `user`
    // messages, and the directives mention "Unix epoch seconds".
    let turns = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    loop {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        let turns = Arc::clone(&turns);
        tokio::spawn(async move {
            let Some(body) = read_http_body(&mut socket).await else {
                return;
            };
            let value: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
            let messages = value["messages"].as_array();
            // The daemon appends reminder messages after a tool result, so
            // "the last message" is not the result. The last assistant message
            // carrying tool calls means this turn is continuing after one.
            let after_tool = messages
                .and_then(|messages| {
                    messages
                        .iter()
                        .rev()
                        .find(|message| message["role"] == "assistant")
                })
                .and_then(|message| message["tool_calls"].as_array())
                .is_some_and(|calls| !calls.is_empty());
            let has_tools = value["tools"]
                .as_array()
                .is_some_and(|tools| !tools.is_empty());
            // A name/planning request carries no tools; it must not consume a
            // turn slot or answer with a tool call.
            let events = if after_tool || !has_tools {
                let chunk = json!({
                    "model": "mock-tools",
                    "choices": [{"delta": {"content": "done"}, "finish_reason": "stop"}],
                });
                format!("data: {chunk}\n\ndata: [DONE]\n\n")
            } else {
                let turn = turns.fetch_add(1, Ordering::SeqCst);
                let (call_id, patch) = if turn == 0 {
                    (
                        "call_1",
                        "*** Begin Patch\n*** Update File: out.txt\n@@\n-alpha\n+ALPHA\n*** End Patch\n",
                    )
                } else {
                    (
                        "call_2",
                        "*** Begin Patch\n*** Update File: out.txt\n@@\n-beta\n+BETA\n*** End Patch\n",
                    )
                };
                let arguments = json!({ "patchText": patch }).to_string();
                let chunk = json!({
                    "model": "mock-tools",
                    "choices": [{
                        "delta": {
                            "tool_calls": [{
                                "index": 0,
                                "id": call_id,
                                "type": "function",
                                "function": {"name": "apply_patch", "arguments": arguments},
                            }]
                        },
                        "finish_reason": "tool_calls",
                    }],
                });
                format!("data: {chunk}\n\ndata: [DONE]\n\n")
            };
            write_sse(&mut socket, &events).await;
        });
    }
}

async fn skill_guard_provider(listener: TcpListener, bodies: Arc<Mutex<Vec<String>>>) {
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
            let tool_count = value["messages"]
                .as_array()
                .map(|messages| {
                    messages
                        .iter()
                        .filter(|message| message["role"] == "tool")
                        .count()
                })
                .unwrap_or(0);
            let (name, arguments, text) = match tool_count {
                0 => (
                    "use_skill",
                    json!({"name": "locked", "arguments": "alpha beta"}).to_string(),
                    String::new(),
                ),
                1 => (
                    "apply_patch",
                    json!({
                        "patchText": "*** Begin Patch\n*** Add File: x.txt\n+blocked\n*** End Patch\n"
                    })
                    .to_string(),
                    String::new(),
                ),
                _ => ("", String::new(), "done".to_string()),
            };
            if tool_count >= 2 {
                let chunk = json!({
                    "model": "mock-skill",
                    "choices": [{"delta": {"content": text}, "finish_reason": "stop"}],
                });
                write_sse(&mut socket, &format!("data: {chunk}\n\ndata: [DONE]\n\n")).await;
                return;
            }
            let chunk = json!({
                "model": "mock-skill",
                "choices": [{
                    "delta": {
                        "tool_calls": [{
                            "index": 0,
                            "id": format!("call_{tool_count}"),
                            "type": "function",
                            "function": {"name": name, "arguments": arguments},
                        }]
                    },
                    "finish_reason": "tool_calls",
                }],
            });
            write_sse(&mut socket, &format!("data: {chunk}\n\ndata: [DONE]\n\n")).await;
        });
    }
}

async fn skill_provider(listener: TcpListener, bodies: Arc<Mutex<Vec<String>>>) {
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
            let has_tool_result = value["messages"]
                .as_array()
                .map(|messages| messages.iter().any(|message| message["role"] == "tool"))
                .unwrap_or(false);
            let chunk = if has_tool_result {
                json!({
                    "model": "mock-skill",
                    "choices": [{"delta": {"content": "used skill"}, "finish_reason": "stop"}],
                })
            } else {
                json!({
                    "model": "mock-skill",
                    "choices": [{
                        "delta": {
                            "tool_calls": [{
                                "index": 0,
                                "id": "call_skill",
                                "type": "function",
                                "function": {"name": "use_skill", "arguments": "{\"name\":\"deploy\"}"},
                            }]
                        },
                        "finish_reason": "tool_calls",
                    }],
                })
            };
            let events = format!("data: {chunk}\n\ndata: [DONE]\n\n");
            write_sse(&mut socket, &events).await;
        });
    }
}

async fn plan_provider(listener: TcpListener, bodies: Arc<Mutex<Vec<String>>>) {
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
            let has_tool_result = value["messages"]
                .as_array()
                .map(|messages| messages.iter().any(|message| message["role"] == "tool"))
                .unwrap_or(false);
            let chunk = if has_tool_result {
                json!({
                    "model": "mock-todo",
                    "choices": [{"delta": {"content": "planned"}, "finish_reason": "stop"}],
                })
            } else {
                let arguments = json!({
                    "explanation": "two steps",
                    "plan": [
                        {"step": "inspect the code", "status": "completed"},
                        {"step": "write the fix", "status": "in_progress"}
                    ]
                })
                .to_string();
                json!({
                    "model": "mock-todo",
                    "choices": [{
                        "delta": {
                            "tool_calls": [{
                                "index": 0,
                                "id": "call_todo",
                                "type": "function",
                                "function": {"name": "update_plan", "arguments": arguments},
                            }]
                        },
                        "finish_reason": "tool_calls",
                    }],
                })
            };
            let events = format!("data: {chunk}\n\ndata: [DONE]\n\n");
            write_sse(&mut socket, &events).await;
        });
    }
}

async fn verbose_summary_provider(listener: TcpListener, bodies: Arc<Mutex<Vec<String>>>) {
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
            let summarizing = value["messages"]
                .as_array()
                .map(|messages| {
                    messages.iter().any(|message| {
                        message["content"]
                            .as_str()
                            .is_some_and(|text| text.contains("Summarize the conversation"))
                    })
                })
                .unwrap_or(false);
            // A summary as big as the history it should replace.
            let content = if summarizing {
                "the same details again ".repeat(5_000)
            } else {
                "ok".to_string()
            };
            let chunk = json!({
                "model": "mock-verbose",
                "choices": [{"delta": {"content": content}, "finish_reason": "stop"}],
            });
            let events = format!("data: {chunk}\n\ndata: [DONE]\n\n");
            write_sse(&mut socket, &events).await;
        });
    }
}

/// Calls a distinct read-only command until `rounds` tool results exist, then
/// answers. Summary requests get a short summary instead of a tool call, so the
/// compaction path works while the turn keeps running.
async fn relentless_tool_provider(
    listener: TcpListener,
    bodies: Arc<Mutex<Vec<String>>>,
    rounds: usize,
) {
    let requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    loop {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        let bodies = Arc::clone(&bodies);
        let requests = Arc::clone(&requests);
        tokio::spawn(async move {
            let Some(body) = read_http_body(&mut socket).await else {
                return;
            };
            let value: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
            bodies.lock().await.push(body);
            let messages = value["messages"].as_array().cloned().unwrap_or_default();
            let summarizing = messages.iter().any(|message| {
                message["content"].as_str().is_some_and(|text| {
                    text.contains("Summarize the conversation")
                        || text.contains("rolling summary of a coding-agent conversation")
                })
            });
            // Count real rounds, not tool results: compaction folds old results
            // away, so the result count is not the round count.
            let round = if summarizing {
                usize::MAX
            } else {
                requests.fetch_add(1, Ordering::SeqCst)
            };
            let chunk = if summarizing {
                json!({
                    "model": "mock-tools",
                    "choices": [{
                        "delta": {
                            "content": "## Objective\n- keep going\n\n\
                                        ## Work State\n### Active\n- verifying\n\n\
                                        ## Next Move\n1. finish and report\n"
                        },
                        "finish_reason": "stop",
                    }],
                })
            } else if round < rounds {
                // `update_plan` needs no approval and no workspace file, so the
                // turn never blocks on an approval nobody can answer. Each step
                // text is distinct and long, so every round adds a range worth
                // summarizing and the doomloop guard stays quiet.
                let step = format!("round {round}: {}", "x".repeat(3_000));
                let arguments = json!({
                    "plan": [
                        {"step": step, "status": "in_progress"},
                        {"step": "verify and report", "status": "pending"},
                    ]
                })
                .to_string();
                json!({
                    "model": "mock-tools",
                    "choices": [{
                        "delta": {
                            "tool_calls": [{
                                "index": 0,
                                "id": format!("call_{round}"),
                                "type": "function",
                                "function": {
                                    "name": "update_plan",
                                    "arguments": arguments,
                                },
                            }]
                        },
                        "finish_reason": "tool_calls",
                    }],
                })
            } else {
                json!({
                    "model": "mock-tools",
                    "choices": [{
                        "delta": {"content": "finished"},
                        "finish_reason": "stop",
                    }],
                })
            };
            write_sse(&mut socket, &format!("data: {chunk}\n\ndata: [DONE]\n\n")).await;
        });
    }
}

/// Like [`tool_provider`], but keys off the *last* message so a second user
/// turn in the same session calls the tool again.
async fn repeat_tool_provider(listener: TcpListener, bodies: Arc<Mutex<Vec<String>>>) {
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
            let last_is_tool = value["messages"]
                .as_array()
                .and_then(|messages| {
                    // Volatile sections (`<environment>`, `<tasks>`, …) are
                    // appended as user messages after history, so look past
                    // them when deciding whether the last real step was a tool
                    // result.
                    messages.iter().rev().find(|message| {
                        let content = message["content"].as_str().unwrap_or_default();
                        message["role"] != "user"
                            || !["<environment>", "<tasks>", "<context>", "<directives>"]
                                .iter()
                                .any(|tag| content.starts_with(tag))
                    })
                })
                .map(|message| message["role"] == "tool")
                .unwrap_or(false);
            let events = if last_is_tool {
                let chunk = json!({
                    "model": "mock-tools",
                    "choices": [{"delta": {"content": "done"}, "finish_reason": "stop"}],
                });
                format!("data: {chunk}\n\ndata: [DONE]\n\n")
            } else {
                let again = value["messages"].as_array().is_some_and(|messages| {
                    messages.iter().any(|message| {
                        message["role"] == "user"
                            && message["content"]
                                .as_str()
                                .is_some_and(|text| text.contains("write it again"))
                    })
                });
                let patch = if again {
                    "*** Begin Patch\n*** Update File: out.txt\n@@\n-hello\n+again\n*** End Patch\n"
                } else {
                    "*** Begin Patch\n*** Update File: out.txt\n@@\n-before\n+hello\n*** End Patch\n"
                };
                let arguments = json!({"patchText": patch}).to_string();
                let chunk = json!({
                    "model": "mock-tools",
                    "choices": [{
                        "delta": {
                            "tool_calls": [{
                                "index": 0,
                                "id": "call_1",
                                "type": "function",
                                "function": {"name": "apply_patch", "arguments": arguments},
                            }]
                        },
                        "finish_reason": "tool_calls",
                    }],
                });
                format!("data: {chunk}\n\ndata: [DONE]\n\n")
            };
            write_sse(&mut socket, &events).await;
        });
    }
}

/// A provider that asks for the `mock` MCP server's `echo` tool, then answers.
async fn mcp_provider(listener: TcpListener, bodies: Arc<Mutex<Vec<String>>>) {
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
            let tool_count = value["messages"]
                .as_array()
                .map(|messages| {
                    messages
                        .iter()
                        .filter(|message| message["role"] == "tool")
                        .count()
                })
                .unwrap_or(0);
            if tool_count >= 5 {
                let chunk = json!({
                    "model": "mock-tools",
                    "choices": [{"delta": {"content": "done"}, "finish_reason": "stop"}],
                });
                write_sse(&mut socket, &format!("data: {chunk}\n\ndata: [DONE]\n\n")).await;
                return;
            }
            let (name, arguments) = match tool_count {
                0 => ("mcp__mock__echo", json!({"text": "hi"}).to_string()),
                1 => (
                    "mcp",
                    json!({"action": "list_resources", "server": "mock"}).to_string(),
                ),
                2 => (
                    "mcp",
                    json!({"action": "read_resource", "server": "mock", "uri": "file:///note"})
                        .to_string(),
                ),
                3 => (
                    "mcp",
                    json!({"action": "list_prompts", "server": "mock"}).to_string(),
                ),
                _ => (
                    "mcp",
                    json!({"action": "get_prompt", "server": "mock", "name": "review",
                           "arguments": {"path": "src"}})
                    .to_string(),
                ),
            };
            let chunk = json!({
                "model": "mock-tools",
                "choices": [{
                    "delta": {
                        "tool_calls": [{
                            "index": 0,
                            "id": format!("call_mcp_{tool_count}"),
                            "type": "function",
                            "function": {"name": name, "arguments": arguments},
                        }]
                    },
                    "finish_reason": "tool_calls",
                }],
            });
            write_sse(&mut socket, &format!("data: {chunk}\n\ndata: [DONE]\n\n")).await;
        });
    }
}

/// A provider that asks for the mock plugin's `echo` tool, then answers.
async fn plugin_provider(listener: TcpListener, bodies: Arc<Mutex<Vec<String>>>) {
    plugin_provider_for(listener, bodies, "plugin__mock__echo").await;
}

async fn plugin_provider_for(
    listener: TcpListener,
    bodies: Arc<Mutex<Vec<String>>>,
    plugin_tool: &'static str,
) {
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
            // Plugin tools are deferred: round one searches, round two calls
            // the discovered tool, round three stops.
            let tool_results = value["messages"]
                .as_array()
                .map(|messages| {
                    messages
                        .iter()
                        .filter(|message| message["role"] == "tool")
                        .count()
                })
                .unwrap_or(0);
            if tool_results >= 2 {
                let chunk = json!({
                    "model": "mock-plugin",
                    "choices": [{"delta": {"content": "done"}, "finish_reason": "stop"}],
                });
                write_sse(&mut socket, &format!("data: {chunk}\n\ndata: [DONE]\n\n")).await;
                return;
            }
            let (id, name, arguments) = if tool_results == 0 {
                ("call_search", "tool_search", json!({"query": "echo text"}))
            } else {
                ("call_plugin_0", plugin_tool, json!({"text": "hi"}))
            };
            let chunk = json!({
                "model": "mock-plugin",
                "choices": [{
                    "delta": {
                        "tool_calls": [{
                            "index": 0,
                            "id": id,
                            "type": "function",
                            "function": {
                                "name": name,
                                "arguments": arguments.to_string(),
                            },
                        }]
                    },
                    "finish_reason": "tool_calls",
                }],
            });
            write_sse(&mut socket, &format!("data: {chunk}\n\ndata: [DONE]\n\n")).await;
        });
    }
}

/// Parent asks for a write, a child, and a slow read in one batch. The child
/// marks itself started as soon as its provider request arrives.
async fn early_agent_provider(
    listener: TcpListener,
    read_url: String,
    child_started: Arc<AtomicBool>,
) {
    loop {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        let read_url = read_url.clone();
        let child_started = Arc::clone(&child_started);
        tokio::spawn(async move {
            let Some(body) = read_http_body(&mut socket).await else {
                return;
            };
            let value: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
            let text = last_user_text(&value);
            let spawned = used_tool(&value, "spawn_agent");
            let searched = used_tool(&value, "tool_search");

            let chunk = if text == "investigate child" {
                child_started.store(true, Ordering::SeqCst);
                json!({
                    "model": "mock-agent-early",
                    "choices": [{"delta": {"content": "child answer"}, "finish_reason": "stop"}],
                })
            } else if spawned {
                json!({
                    "model": "mock-agent-early",
                    "choices": [{"delta": {"content": "parent done"}, "finish_reason": "stop"}],
                })
            } else if has_tool(&value, "spawn_agent") && has_tool(&value, "web_fetch") {
                let write = json!({
                    "patchText": "*** Begin Patch\n*** Add File: early.txt\n+written\n*** End Patch\n"
                })
                .to_string();
                let spawn =
                    json!({"message": "investigate child", "task_name": "scout"}).to_string();
                let fetch = json!({"url": read_url}).to_string();
                json!({
                    "model": "mock-agent-early",
                    "choices": [{
                        "delta": {
                            "tool_calls": [
                                {
                                    "index": 0,
                                    "id": "call_write",
                                    "type": "function",
                                    "function": {"name": "apply_patch", "arguments": write},
                                },
                                {
                                    "index": 1,
                                    "id": "call_agent",
                                    "type": "function",
                                    "function": {"name": "spawn_agent", "arguments": spawn},
                                },
                                {
                                    "index": 2,
                                    "id": "call_read",
                                    "type": "function",
                                    "function": {"name": "web_fetch", "arguments": fetch},
                                }
                            ]
                        },
                        "finish_reason": "tool_calls",
                    }],
                })
            } else if !searched {
                let search = json!({"query": "spawn sub-agent web fetch url"}).to_string();
                json!({
                    "model": "mock-agent-early",
                    "choices": [{
                        "delta": {
                            "tool_calls": [{
                                "index": 0,
                                "id": "call_search",
                                "type": "function",
                                "function": {"name": "tool_search", "arguments": search},
                            }]
                        },
                        "finish_reason": "tool_calls",
                    }],
                })
            } else {
                json!({
                    "model": "mock-agent-early",
                    "choices": [{"delta": {"content": "parent done"}, "finish_reason": "stop"}],
                })
            };
            write_sse(&mut socket, &format!("data: {chunk}\n\ndata: [DONE]\n\n")).await;
        });
    }
}

/// A provider for the sub-agent test: the parent (whose tool list contains
/// `spawn_agent`) asks for one child; the child (read-only tools) answers;
/// the parent then stops with "parent done".
async fn agent_provider(listener: TcpListener, bodies: Arc<Mutex<Vec<String>>>) {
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

            let text = last_user_text(&value);
            let events = if text == "investigate child" {
                final_text("child answer")
            } else if used_tool(&value, "spawn_agent") {
                final_text("parent done")
            } else if has_tool(&value, "spawn_agent") {
                let arguments =
                    json!({"message": "investigate child", "task_name": "scout"}).to_string();
                let chunk = json!({
                    "model": "mock-agent",
                    "choices": [{
                        "delta": {
                            "tool_calls": [
                                {
                                    "index": 0,
                                    "id": "call_agent",
                                    "type": "function",
                                    "function": {"name": "spawn_agent", "arguments": arguments},
                                },
                                {
                                    "index": 1,
                                    "id": "call_list",
                                    "type": "function",
                                    "function": {"name": "exec_command", "arguments": "{\"cmd\":\"ls\"}"},
                                },
                            ]
                        },
                        "finish_reason": "tool_calls",
                    }],
                });
                format!("data: {chunk}\n\ndata: [DONE]\n\n")
            } else if !used_tool(&value, "tool_search") {
                tool_call_event(
                    json!({"query": "spawn a sub-agent"}),
                    "tool_search",
                    "call_search",
                )
            } else {
                final_text("parent done")
            };
            write_sse(&mut socket, &events).await;
        });
    }
}

fn has_tool_result(value: &Value) -> bool {
    value["messages"]
        .as_array()
        .is_some_and(|messages| messages.iter().any(|message| message["role"] == "tool"))
}

fn has_tool(value: &Value, name: &str) -> bool {
    value["tools"]
        .as_array()
        .is_some_and(|tools| tools.iter().any(|tool| tool["function"]["name"] == name))
}

/// True when an earlier assistant message already called this tool.
fn used_tool(value: &Value, name: &str) -> bool {
    value["messages"].as_array().is_some_and(|messages| {
        messages.iter().any(|message| {
            message["tool_calls"]
                .as_array()
                .is_some_and(|calls| calls.iter().any(|call| call["function"]["name"] == name))
        })
    })
}

fn last_user_text(value: &Value) -> String {
    // The environment block is appended as a later `user` message, so the
    // original task is the first user message, not the newest one.
    value["messages"]
        .as_array()
        .and_then(|messages| messages.iter().find(|message| message["role"] == "user"))
        .and_then(|message| message["content"].as_str())
        .unwrap_or_default()
        .to_string()
}

fn final_text(text: &str) -> String {
    let chunk = json!({
        "model": "mock-agent",
        "choices": [{"delta": {"content": text}, "finish_reason": "stop"}],
    });
    format!("data: {chunk}\n\ndata: [DONE]\n\n")
}

/// One tool_calls chunk carrying several `spawn_agent` calls, so the parent
/// fans out in a single batch.
fn spawn_calls(calls: &[(&str, &str, &str)]) -> String {
    let tool_calls: Vec<Value> = calls
        .iter()
        .enumerate()
        .map(|(index, (id, prompt, name))| {
            json!({
                "index": index,
                "id": id,
                "type": "function",
                "function": {
                    "name": "spawn_agent",
                    "arguments": json!({"message": prompt, "task_name": name}).to_string(),
                },
            })
        })
        .collect();
    let chunk = json!({
        "model": "mock-agent",
        "choices": [{
            "delta": {"tool_calls": tool_calls},
            "finish_reason": "tool_calls",
        }],
    });
    format!("data: {chunk}\n\ndata: [DONE]\n\n")
}

/// Parent spawns one child; the child asks to delete a workspace file.
async fn subagents_inherit_full_mode_without_parent_approvals(
    temporary: bool,
    switch: Option<&str>,
) -> anyhow::Result<()> {
    let dir = temp_dir(if temporary {
        "agent-temporary-full"
    } else {
        "agent-full"
    });
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join("a.txt"), "keep\n")?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let (started_tx, mut started_rx) = mpsc::channel(1);
    let release = std::sync::Arc::new(tokio::sync::Notify::new());
    let gate = switch.map(|_| (started_tx, std::sync::Arc::clone(&release)));
    let mock = tokio::spawn(subagent_approval_provider_inner(listener, gate));
    let mut config = Config::default();
    config.default_provider_mut().base_url = format!("http://{addr}/v1");
    config.default_provider_mut().model = "mock-agent".into();
    config.default_provider_mut().api_key = None;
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
            json!({
                "name": "parent", "cwd": dir, "mode": if temporary || switch == Some("full") { "build" } else { "full" }
            }),
        )
        .await?;
    let parent = created.session;
    if temporary {
        let updated: SessionResult = client
            .request(
                "session.mode",
                json!({
                    "session_id": parent.id, "mode": "full", "temporary": true
                }),
            )
            .await?;
        assert_eq!(updated.session.mode, SessionMode::Full);
    }
    client
        .request::<Value>(
            "prompt.submit",
            json!({"session_id": parent.id, "text": "delegate removal"}),
        )
        .await?;
    if let Some(mode) = switch {
        tokio::time::timeout(Duration::from_secs(10), started_rx.recv())
            .await?
            .expect("child reached provider");
        client
            .request::<SessionResult>(
                "session.mode",
                json!({"session_id": parent.id, "mode": mode}),
            )
            .await?;
        release.notify_one();
    }
    let completed = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let notification = client.next_notification().await?;
            if notification.method == "tool.approval_required" {
                assert_eq!(
                    switch,
                    Some("build"),
                    "Full child must not ask its parent: {:?}",
                    notification.params
                );
                client.request::<Value>("approval.respond", json!({
                    "session_id": parent.id, "approval_id": notification.params["approval_id"],
                    "decision": "deny", "scope": "once"
                })).await?;
            }
            if notification.method == "turn.completed"
                && notification.params["session_id"] == parent.id
            {
                assert!(
                    notification.params["error"].is_null(),
                    "{:?}",
                    notification.params
                );
                return Ok::<_, anyhow::Error>(());
            }
        }
    })
    .await;
    let list: eix_core::SessionList = client.request("session.list", Value::Null).await?;
    daemon.abort();
    mock.abort();
    completed??;
    let child = list
        .sessions
        .iter()
        .find(|session| session.parent_id.as_deref() == Some(parent.id.as_str()))
        .expect("child session");
    // A child persists the parent's *stored* mode at spawn time. A temporary
    // override (or a promotion applied after the child started) applies to the
    // parent's running turn and must not leak into the child's row.
    let expected = if temporary || switch == Some("full") {
        SessionMode::Build
    } else {
        SessionMode::Full
    };
    assert_eq!(
        child.mode, expected,
        "a child must persist the parent's stored mode, not a temporary override"
    );
    assert!(
        dir.join("a.txt").exists() == (switch == Some("build")),
        "child writes must follow the parent's current mode"
    );
    Ok(())
}

async fn subagent_approval_provider(listener: TcpListener) {
    subagent_approval_provider_inner(listener, None).await;
}

async fn subagent_approval_provider_inner(
    listener: TcpListener,
    gate: Option<(mpsc::Sender<()>, std::sync::Arc<tokio::sync::Notify>)>,
) {
    loop {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        let gate = gate.clone();
        tokio::spawn(async move {
            let Some(body) = read_http_body(&mut socket).await else {
                return;
            };
            let value: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
            let text = last_user_text(&value);
            let events = if text == "remove a.txt" {
                if has_tool_result(&value) {
                    final_text("done")
                } else {
                    if let Some((started, release)) = gate {
                        started.send(()).await.expect("test is listening");
                        release.notified().await;
                    }
                    tool_call_event(json!({"cmd": "rm a.txt"}), "exec_command", "call_write")
                }
            } else if used_tool(&value, "spawn_agent") {
                final_text("parent done")
            } else if has_tool(&value, "spawn_agent") {
                spawn_calls(&[("call_agent", "remove a.txt", "scout")])
            } else if !used_tool(&value, "tool_search") {
                tool_call_event(
                    json!({"query": "spawn a sub-agent"}),
                    "tool_search",
                    "call_search",
                )
            } else {
                final_text("parent done")
            };
            write_sse(&mut socket, &events).await;
        });
    }
}

/// Parent spawns two children; each child asks to delete its own file.
async fn subagent_approval_queue_provider(listener: TcpListener) {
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
            let events = if text.starts_with("remove ") {
                if has_tool_result(&value) {
                    final_text("done")
                } else if text.contains("one") {
                    tool_call_event(json!({"cmd": "rm one.txt"}), "exec_command", "call_one")
                } else {
                    tool_call_event(json!({"cmd": "rm two.txt"}), "exec_command", "call_two")
                }
            } else if used_tool(&value, "spawn_agent") {
                final_text("parent done")
            } else if has_tool(&value, "spawn_agent") {
                spawn_calls(&[
                    ("call_agent_one", "remove one.txt", "scout"),
                    ("call_agent_two", "remove two.txt", "scout"),
                ])
            } else if !used_tool(&value, "tool_search") {
                tool_call_event(
                    json!({"query": "spawn a sub-agent"}),
                    "tool_search",
                    "call_search",
                )
            } else {
                final_text("parent done")
            };
            write_sse(&mut socket, &events).await;
        });
    }
}

/// Parent spawns one child; the child tries to ask the user a question.
async fn subagent_question_provider(listener: TcpListener) {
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
            let events = if text == "ask" {
                if has_tool_result(&value) {
                    final_text("done")
                } else {
                    tool_call_event(
                        json!({
                            "questions": [{
                                "id": "which_file",
                                "header": "Which",
                                "question": "Which file should I change?",
                                "options": [
                                    {"label": "a", "description": "first"},
                                    {"label": "b", "description": "second"},
                                ],
                            }],
                        }),
                        "request_user_input",
                        "call_question",
                    )
                }
            } else if used_tool(&value, "spawn_agent") {
                final_text("parent done")
            } else if has_tool(&value, "spawn_agent") {
                spawn_calls(&[("call_agent", "ask", "scout")])
            } else if !used_tool(&value, "tool_search") {
                tool_call_event(
                    json!({"query": "spawn a sub-agent"}),
                    "tool_search",
                    "call_search",
                )
            } else {
                final_text("parent done")
            };
            write_sse(&mut socket, &events).await;
        });
    }
}

/// One turn starts a long-running command and yields it; the next patches.
async fn background_process_provider(listener: TcpListener) {
    loop {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        tokio::spawn(async move {
            let Some(body) = read_http_body(&mut socket).await else {
                return;
            };
            let value: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
            let wants_patch = value["messages"].as_array().is_some_and(|messages| {
                messages.iter().any(|message| {
                    message["role"] == "user"
                        && message["content"]
                            .as_str()
                            .is_some_and(|text| text.contains("patch it"))
                })
            });
            let events = if wants_patch {
                if used_tool(&value, "apply_patch") {
                    final_text("patched")
                } else {
                    let patch = "*** Begin Patch\n*** Add File: after.txt\n+after\n*** End Patch\n";
                    tool_call_event(json!({"patchText": patch}), "apply_patch", "call_patch")
                }
            } else if has_tool_result(&value) {
                final_text("started")
            } else {
                tool_call_event(
                    json!({"cmd": "sleep 30", "yield_time_ms": 250}),
                    "exec_command",
                    "call_start",
                )
            };
            write_sse(&mut socket, &events).await;
        });
    }
}

/// Parent spawns two children; each child applies a patch to its own file.
async fn subagent_patch_provider(listener: TcpListener) {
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
            let events = if text.starts_with("patch ") {
                if has_tool_result(&value) {
                    final_text("done")
                } else {
                    let file = "one.txt";
                    let patch = format!(
                        "*** Begin Patch\n*** Add File: {file}\n+{file} written\n*** End Patch\n"
                    );
                    tool_call_event(json!({"patchText": patch}), "apply_patch", "call_patch")
                }
            } else if used_tool(&value, "spawn_agent") {
                final_text("parent done")
            } else if has_tool(&value, "spawn_agent") {
                spawn_calls(&[
                    ("call_agent_one", "patch one", "scout"),
                    ("call_agent_two", "patch two", "scout"),
                ])
            } else if !used_tool(&value, "tool_search") {
                tool_call_event(
                    json!({"query": "spawn a sub-agent"}),
                    "tool_search",
                    "call_search",
                )
            } else {
                final_text("parent done")
            };
            write_sse(&mut socket, &events).await;
        });
    }
}

async fn wait_for_turn_completed(
    client: &mut TestClient,
    session_id: &str,
) -> anyhow::Result<Value> {
    loop {
        let notification = client.next_notification().await?;
        if notification.method == "turn.completed"
            && notification.params["session_id"] == session_id
        {
            return Ok(notification.params);
        }
    }
}

/// Asks the parent to spawn one child, then never answers the child's request.
/// The test cancels the parent and expects the daemon to close the child's
/// provider call promptly instead of waiting for the HTTP timeout.
async fn hanging_agent_provider(listener: TcpListener) {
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
            if text == "investigate child" {
                // Send one delta, then hold the connection open. Cancellation
                // must end the stream and persist the partial answer.
                use tokio::io::AsyncWriteExt;
                let chunk = json!({
                    "model": "mock-agent",
                    "choices": [{"delta": {"content": "child partial"}, "finish_reason": null}],
                });
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {chunk}\n\n"
                );
                if socket.write_all(response.as_bytes()).await.is_err() {
                    return;
                }
                let _ = socket.flush().await;
                tokio::time::sleep(Duration::from_secs(30)).await;
            } else if has_tool(&value, "spawn_agent") {
                write_sse(
                    &mut socket,
                    &tool_call_event(
                        json!({"message": "investigate child", "task_name": "scout"}),
                        "spawn_agent",
                        "call_agent",
                    ),
                )
                .await;
            } else {
                write_sse(
                    &mut socket,
                    &tool_call_event(
                        json!({"query": "spawn a sub-agent"}),
                        "tool_search",
                        "call_search",
                    ),
                )
                .await;
            }
        });
    }
}

/// Reads a file containing secrets, then asks the daemon to write a value that
/// the daemon must restore from a provider placeholder.
async fn secret_provider(listener: TcpListener, bodies: Arc<Mutex<Vec<String>>>) {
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
            let tool_results = value["messages"]
                .as_array()
                .map(|messages| {
                    messages
                        .iter()
                        .filter(|message| message["role"] == "tool")
                        .count()
                })
                .unwrap_or(0);
            let events = match tool_results {
                0 => tool_call_event(json!({"cmd": "cat secret.txt"}), "exec_command", "call_1"),
                1 => {
                    let placeholder = first_placeholder(&value).unwrap_or_default();
                    let patch = format!(
                        "*** Begin Patch\n*** Add File: out.txt\n+{placeholder}\n*** End Patch\n"
                    );
                    tool_call_event(json!({"patchText": patch}), "apply_patch", "call_2")
                }
                _ => {
                    let placeholder = first_placeholder(&value).unwrap_or_default();
                    let chunk = json!({
                        "model": "mock-secret",
                        "choices": [{"delta": {"content": format!("captured {placeholder}")}, "finish_reason": "stop"}],
                    });
                    format!("data: {chunk}\n\ndata: [DONE]\n\n")
                }
            };
            write_sse(&mut socket, &events).await;
        });
    }
}

fn tool_call_event(arguments: Value, tool: &str, call_id: &str) -> String {
    let chunk = json!({
        "model": "mock-secret",
        "choices": [{
            "delta": {
                "tool_calls": [{
                    "index": 0,
                    "id": call_id,
                    "type": "function",
                    "function": {"name": tool, "arguments": arguments.to_string()},
                }]
            },
            "finish_reason": "tool_calls",
        }],
    });
    format!("data: {chunk}\n\ndata: [DONE]\n\n")
}

fn first_placeholder(value: &Value) -> Option<String> {
    let text = serde_json::to_string(value).ok()?;
    let start = text.find("{{eix_secret_")?;
    let rest = &text[start..];
    let end = rest.find("}}")? + 2;
    Some(rest[..end].to_string())
}

async fn command_provider(listener: TcpListener, bodies: Arc<Mutex<Vec<String>>>) {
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
            let has_tool_result = value["messages"]
                .as_array()
                .map(|messages| messages.iter().any(|message| message["role"] == "tool"))
                .unwrap_or(false);
            let events = if has_tool_result {
                let chunk = json!({
                    "model": "mock-tools",
                    "choices": [{"delta": {"content": "done"}, "finish_reason": "stop"}],
                });
                format!("data: {chunk}\n\ndata: [DONE]\n\n")
            } else {
                // BSD sed needs an explicit backup suffix; the extra file is
                // harmless and keeps the analyzer's in-place write rule.
                let arguments =
                    json!({"cmd": "sed -i.bak 's/before/after/' src/keep.txt"}).to_string();
                let chunk = json!({
                    "model": "mock-tools",
                    "choices": [{
                        "delta": {
                            "tool_calls": [{
                                "index": 0,
                                "id": "call_1",
                                "type": "function",
                                "function": {"name": "exec_command", "arguments": arguments},
                            }]
                        },
                        "finish_reason": "tool_calls",
                    }],
                });
                format!("data: {chunk}\n\ndata: [DONE]\n\n")
            };
            write_sse(&mut socket, &events).await;
        });
    }
}

/// A provider that asks for the same allowed command twice, then answers.
/// Classifier requests are answered with a confident allow; the daemon should
/// cache that verdict and not ask the provider a second time.
async fn classifier_provider(listener: TcpListener, bodies: Arc<Mutex<Vec<String>>>) {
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

            let system = value["messages"]
                .as_array()
                .and_then(|messages| messages.first())
                .and_then(|message| message["content"].as_str())
                .unwrap_or_default();
            if system.contains("eix's execution classifier") {
                let chunk = json!({
                    "model": "mock-classifier",
                    "choices": [{
                        "delta": {"content": "{\"decision\":\"allow\",\"confidence\":0.97,\"reason\":\"the user asked to commit\"}"},
                        "finish_reason": "stop",
                    }],
                });
                write_sse(&mut socket, &format!("data: {chunk}\n\ndata: [DONE]\n\n")).await;
                return;
            }

            let tool_results = value["messages"]
                .as_array()
                .map(|messages| {
                    messages
                        .iter()
                        .filter(|message| message["role"] == "tool")
                        .count()
                })
                .unwrap_or(0);
            let events = match tool_results {
                0 | 1 => {
                    let arguments =
                        json!({"cmd": "git commit --allow-empty -m auto-classified"}).to_string();
                    let chunk = json!({
                        "model": "mock-tools",
                        "choices": [{
                            "delta": {
                                "tool_calls": [{
                                    "index": 0,
                                    "id": format!("call_{}", tool_results + 1),
                                    "type": "function",
                                    "function": {"name": "exec_command", "arguments": arguments},
                                }]
                            },
                            "finish_reason": "tool_calls",
                        }],
                    });
                    format!("data: {chunk}\n\ndata: [DONE]\n\n")
                }
                _ => {
                    let chunk = json!({
                        "model": "mock-tools",
                        "choices": [{"delta": {"content": "done"}, "finish_reason": "stop"}],
                    });
                    format!("data: {chunk}\n\ndata: [DONE]\n\n")
                }
            };
            write_sse(&mut socket, &events).await;
        });
    }
}

/// A provider whose classifier returns invalid output. The daemon must keep
/// the call behind the normal approval prompt.
async fn invalid_classifier_provider(listener: TcpListener) {
    loop {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        tokio::spawn(async move {
            let Some(body) = read_http_body(&mut socket).await else {
                return;
            };
            let value: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
            let system = value["messages"]
                .as_array()
                .and_then(|messages| messages.first())
                .and_then(|message| message["content"].as_str())
                .unwrap_or_default();
            if system.contains("eix's execution classifier") {
                let chunk = json!({
                    "model": "mock-classifier",
                    "choices": [{
                        "delta": {"content": "not a json verdict"},
                        "finish_reason": "stop",
                    }],
                });
                write_sse(&mut socket, &format!("data: {chunk}\n\ndata: [DONE]\n\n")).await;
                return;
            }

            let has_tool_result = value["messages"]
                .as_array()
                .map(|messages| messages.iter().any(|message| message["role"] == "tool"))
                .unwrap_or(false);
            let events = if has_tool_result {
                let chunk = json!({
                    "model": "mock-tools",
                    "choices": [{"delta": {"content": "done"}, "finish_reason": "stop"}],
                });
                format!("data: {chunk}\n\ndata: [DONE]\n\n")
            } else {
                let arguments =
                    json!({"cmd": "git commit --allow-empty -m fallback-approved"}).to_string();
                let chunk = json!({
                    "model": "mock-tools",
                    "choices": [{
                        "delta": {
                            "tool_calls": [{
                                "index": 0,
                                "id": "call_fallback",
                                "type": "function",
                                "function": {"name": "exec_command", "arguments": arguments},
                            }]
                        },
                        "finish_reason": "tool_calls",
                    }],
                });
                format!("data: {chunk}\n\ndata: [DONE]\n\n")
            };
            write_sse(&mut socket, &events).await;
        });
    }
}

/// A provider for the `request_user_input` test: the first round asks a
/// question, the second (after the tool result) stops with "done".
async fn ask_provider(listener: TcpListener, bodies: Arc<Mutex<Vec<String>>>) {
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
            let has_tool_result = value["messages"]
                .as_array()
                .map(|messages| messages.iter().any(|message| message["role"] == "tool"))
                .unwrap_or(false);
            let events = if has_tool_result {
                let chunk = json!({
                    "model": "mock-ask",
                    "choices": [{"delta": {"content": "done"}, "finish_reason": "stop"}],
                });
                format!("data: {chunk}\n\ndata: [DONE]\n\n")
            } else {
                let arguments = json!({
                    "questions": [
                        {
                            "id": "database",
                            "header": "Database",
                            "question": "Which database should we use?",
                            "options": [
                                {"label": "SQLite", "description": "Embedded, no setup"},
                                {"label": "Postgres", "description": "Server, better concurrency"},
                                {"label": "MySQL", "description": "Widely deployed"}
                            ]
                        },
                        {
                            "id": "migration",
                            "header": "Migration",
                            "question": "Migrate the existing data?",
                            "options": [
                                {"label": "Yes", "description": "Run the migration"},
                                {"label": "No", "description": "Start empty"}
                            ]
                        }
                    ]
                })
                .to_string();
                tool_call_events("call_ask", "request_user_input", &arguments)
            };
            write_sse(&mut socket, &events).await;
        });
    }
}

fn tool_call_events(call_id: &str, tool: &str, arguments: &str) -> String {
    let chunk = json!({
        "model": "mock-tools",
        "choices": [{
            "delta": {
                "tool_calls": [{
                    "index": 0,
                    "id": call_id,
                    "type": "function",
                    "function": {"name": tool, "arguments": arguments},
                }]
            },
            "finish_reason": "tool_calls",
        }],
    });
    format!("data: {chunk}\n\ndata: [DONE]\n\n")
}

async fn start_provider(listener: TcpListener, bodies: Arc<Mutex<Vec<String>>>) {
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
            let tool_results = value["messages"]
                .as_array()
                .map(|messages| {
                    messages
                        .iter()
                        .filter(|message| message["role"] == "tool")
                        .count()
                })
                .unwrap_or(0);
            let events = if tool_results == 0 {
                let arguments = json!({
                    "cmd": "echo e2e-process && sleep 30",
                    "yield_time_ms": 200
                })
                .to_string();
                let chunk = json!({
                    "model": "mock-tools",
                    "choices": [{
                        "delta": {
                            "tool_calls": [{
                                "index": 0,
                                "id": "call_1",
                                "type": "function",
                                "function": {"name": "exec_command", "arguments": arguments},
                            }]
                        },
                        "finish_reason": "tool_calls",
                    }],
                });
                format!("data: {chunk}\n\ndata: [DONE]\n\n")
            } else if tool_results == 1 {
                // The first result names the still-running session; poll it.
                let session = value["messages"]
                    .as_array()
                    .and_then(|messages| {
                        messages
                            .iter()
                            .rev()
                            .find(|message| message["role"] == "tool")
                    })
                    .and_then(|message| message["content"].as_str())
                    .and_then(|text| text.split_once("session "))
                    .map(|(_, rest)| rest.split([' ', ';']).next().unwrap_or_default())
                    .unwrap_or_default()
                    .to_string();
                let arguments =
                    json!({"session_id": session, "chars": "", "yield_time_ms": 200}).to_string();
                let chunk = json!({
                    "model": "mock-tools",
                    "choices": [{
                        "delta": {
                            "tool_calls": [{
                                "index": 0,
                                "id": "call_2",
                                "type": "function",
                                "function": {"name": "write_stdin", "arguments": arguments},
                            }]
                        },
                        "finish_reason": "tool_calls",
                    }],
                });
                format!("data: {chunk}\n\ndata: [DONE]\n\n")
            } else {
                let chunk = json!({
                    "model": "mock-tools",
                    "choices": [{"delta": {"content": "done"}, "finish_reason": "stop"}],
                });
                format!("data: {chunk}\n\ndata: [DONE]\n\n")
            };
            write_sse(&mut socket, &events).await;
        });
    }
}

async fn read_http_body(socket: &mut tokio::net::TcpStream) -> Option<String> {
    let mut buf = Vec::new();
    let header_end = loop {
        let mut chunk = [0u8; 1024];
        let n = socket.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = find_header_end(&buf) {
            break pos;
        }
    };
    let headers = String::from_utf8_lossy(&buf[..header_end]).to_ascii_lowercase();
    let length: usize = headers
        .lines()
        .find_map(|line| line.strip_prefix("content-length:"))
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(0);
    while buf.len() < header_end + length {
        let mut chunk = [0u8; 1024];
        let n = socket.read(&mut chunk).await.ok()?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    Some(String::from_utf8_lossy(&buf[header_end..header_end + length]).to_string())
}

async fn write_sse(socket: &mut tokio::net::TcpStream, events: &str) {
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        events.len(),
        events
    );
    let _ = socket.write_all(response.as_bytes()).await;
    let _ = socket.flush().await;
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n").map(|p| p + 4)
}

/// A base short enough for a Unix socket path.
///
/// macOS caps `AF_UNIX` paths at 104 bytes, and the per-user temp directory
/// alone (`/var/folders/...`) leaves too little room for the test label and
/// `eix.sock`. `/tmp` is short there and names the same filesystem.
fn temp_root() -> PathBuf {
    if cfg!(target_os = "macos") {
        PathBuf::from("/tmp")
    } else {
        std::env::temp_dir()
    }
}

fn temp_dir(label: &str) -> PathBuf {
    isolate_global_config();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    temp_root().join(format!("eix-e2e-{label}-{}-{nanos}", std::process::id()))
}

/// A daemon task that cleans up after itself, even when the test panics.
///
/// `Drop` aborts the task and removes the per-test directory that [`temp_dir`]
/// created. A test that unwinds — an assertion failure, a `.unwrap()` — can
/// therefore not leave a daemon running or a directory behind, which is what
/// once let a stray tree hold `target/` for almost three hours.
pub struct TempDaemon {
    handle: tokio::task::JoinHandle<()>,
    /// Directory this test created; its name carries our pid, so `Drop` can
    /// prove the path is ours before deleting it.
    owner: PathBuf,
    /// A real child process standing in for a daemon launched as a process.
    /// `Drop` kills and reaps it, which is what a panic used to leave behind.
    child: Option<std::process::Child>,
}

impl TempDaemon {
    /// Spawn `eixd::run(…)` and tie it to `socket`'s test directory.
    ///
    /// `eixd::run` returns a `Result`, so the future is wrapped to discard it:
    /// the daemon logs its own failure, and a test observes a broken daemon
    /// through the socket rather than through this handle.
    pub fn spawn<F>(future: F, socket: PathBuf) -> Self
    where
        F: std::future::Future<Output = anyhow::Result<()>> + Send + 'static,
    {
        let owner = socket
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("/nonexistent"));
        Self {
            handle: tokio::spawn(async move {
                let _ = future.await;
            }),
            owner,
            child: None,
        }
    }

    /// Tie an OS process to this test's directory.
    ///
    /// `pid` is recorded at spawn, so `Drop` can prove the child is the one
    /// this test started and refuses to signal anything else — a user's own
    /// `eixd` can never be touched from here.
    pub fn spawn_child(child: std::process::Child, socket: PathBuf) -> Self {
        let expected = child.id();
        let owner = socket
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("/nonexistent"));
        Self {
            handle: tokio::spawn(async {}),
            owner,
            child: Some(child).filter(|child| child.id() == expected),
        }
    }

    /// Stop the daemon now; `Drop` still does the directory cleanup.
    pub fn abort(&self) {
        self.handle.abort();
    }

    /// True only for a directory this harness created: the name starts with
    /// `eix-e2e-` and embeds this process's id. `Drop` refuses anything else, so
    /// a mis-wired path cannot delete a user directory.
    fn owns(path: &Path) -> bool {
        path.file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| {
                name.starts_with("eix-e2e-") && name.contains(&format!("-{}-", std::process::id()))
            })
    }
}

impl Drop for TempDaemon {
    fn drop(&mut self) {
        self.handle.abort();
        if let Some(mut child) = self.child.take() {
            // `kill` then `wait`: without the wait the pid lingers as a zombie
            // and the port/socket keeps looking alive to the next test.
            let _ = child.kill();
            let _ = child.wait();
        }
        if Self::owns(&self.owner) {
            let _ = std::fs::remove_dir_all(&self.owner);
        }
    }
}

/// Wall-clock budget for one end-to-end test. A hung test becomes one failure
/// that names it, instead of a build that waits for hours.
pub const DEFAULT_TEST_LIMIT: Duration = Duration::from_secs(60);

/// The effective limit; `EIX_E2E_TIMEOUT_MS` overrides it so a test can prove
/// the timeout path in milliseconds.
pub fn test_limit() -> Duration {
    std::env::var("EIX_E2E_TIMEOUT_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|millis| *millis > 0)
        .map(Duration::from_millis)
        .unwrap_or(DEFAULT_TEST_LIMIT)
}

/// Run one test body under [`test_limit`], reporting a timeout by name.
pub async fn run_test<F>(name: &str, body: F) -> anyhow::Result<()>
where
    F: std::future::Future<Output = anyhow::Result<()>>,
{
    run_test_with(test_limit(), name, body).await
}

/// [`run_test`] with an explicit budget, so a test can prove the timeout path
/// without waiting a minute.
pub async fn run_test_with<F>(limit: Duration, name: &str, body: F) -> anyhow::Result<()>
where
    F: std::future::Future<Output = anyhow::Result<()>>,
{
    let started = std::time::Instant::now();
    match tokio::time::timeout(limit, body).await {
        Ok(result) => result,
        Err(_) => anyhow::bail!(
            "test {name} did not finish within {limit:?} (waited {:?})",
            started.elapsed()
        ),
    }
}

/// Whether `pid` still exists, without `/proc`: that directory is Linux-only,
/// so the guard test has to use the portable Unix existence check.
fn process_is_running(pid: u32) -> bool {
    // SAFETY: signal 0 performs the existence check without delivering a
    // signal. `EPERM` still means the process exists, just not ours.
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// A test that panics still stops its daemon and removes its directory: the
/// guard runs during unwinding, which is the case that once left a daemon
/// holding the build tree for nearly three hours.
#[tokio::test]
async fn a_panicking_test_reaps_its_child_process_and_directory() {
    let dir = temp_dir("guard-panic");
    std::fs::create_dir_all(&dir).expect("scratch dir");
    let socket = dir.join("eix.sock");
    // A real child process: this is what a leaked daemon looked like — a pid
    // that outlived the test that started it.
    let child = std::process::Command::new("sleep")
        .arg("30")
        .spawn()
        .expect("spawn a stand-in daemon");
    let pid = child.id();
    let guard = TempDaemon::spawn_child(child, socket.clone());
    assert!(process_is_running(pid), "child is running");

    // The guard is dropped by stack unwinding only, which is the case that
    // once left a daemon holding the build tree for almost three hours.
    let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        let _guard = guard;
        panic!("simulated assertion failure");
    }));
    assert!(
        unwound.is_err(),
        "the panic must propagate to the test harness"
    );

    // `Drop` kills *and* waits, so the pid disappears rather than lingering as
    // a zombie (a zombie keeps its process-table entry).
    for _ in 0..200 {
        if !process_is_running(pid) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(
        !process_is_running(pid),
        "the child process {pid} outlived its test"
    );
    assert!(
        !Path::new(&dir).exists(),
        "the guard must remove its own directory"
    );
}

/// A hung body becomes a named timeout error instead of a build that waits for
/// hours. The budget is injected so the proof takes milliseconds.
#[tokio::test]
async fn a_hung_test_body_turns_into_a_named_timeout() {
    let started = std::time::Instant::now();
    let result = run_test_with(Duration::from_millis(50), "hung-fixture", async {
        tokio::time::sleep(Duration::from_secs(30)).await;
        Ok(())
    })
    .await;
    let error = result.expect_err("a hung body must fail").to_string();
    assert!(error.contains("hung-fixture"), "{error}");
    assert!(error.contains("did not finish within"), "{error}");
    assert!(
        error.contains("50ms"),
        "the budget is in the message: {error}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "the timeout must fire near its budget: {:?}",
        started.elapsed()
    );

    // A body that finishes inside the budget is unaffected.
    let ok = run_test_with(Duration::from_millis(500), "fast-fixture", async { Ok(()) }).await;
    assert!(ok.is_ok(), "a short body must pass");
}

/// Keep the developer's own `~/.config/eix` out of every test.
///
/// The daemon loads skills, commands and agents from the global config
/// directory when it builds a prompt, so a developer with a `~/.config/eix`
/// installed would see their personal catalog leak into assertions about what
/// the model was told. Every test starts with [`temp_dir`], which is the one
/// chokepoint where this can run before any config read.
///
/// `EIX_CONFIG_DIR` is process-wide, so the directory is chosen once. Tests in
/// this binary run in parallel; a test that started before the first
/// `temp_dir` call could in principle observe the real path, but every test
/// calls it before creating a daemon, so in practice the switch lands first.
fn isolate_global_config() {
    use std::sync::OnceLock;
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        let dir = std::env::temp_dir().join(format!(
            "eix-e2e-config-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::create_dir_all(dir.join("eix"));
        // `EIX_CONFIG` outranks `EIX_CONFIG_DIR`, so it would win over this.
        std::env::remove_var("EIX_CONFIG");
        std::env::set_var("XDG_CONFIG_HOME", &dir);
        std::env::set_var("EIX_CONFIG_DIR", dir.join("eix"));
        dir
    });
}

/// Provider for the memory test: persist a note on the first call, then answer.
/// A second session sees the note in its first request and reports it.
async fn memory_provider(listener: TcpListener, bodies: Arc<Mutex<Vec<String>>>) {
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
            let messages = value["messages"].as_array().cloned().unwrap_or_default();
            let last_is_tool = messages
                .last()
                .map(|message| message["role"] == "tool")
                .unwrap_or(false);
            let has_memory = messages.iter().any(|message| {
                message["content"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("prefers tabs")
            });
            let chunk = if last_is_tool {
                json!({
                    "model": "mock-memory",
                    "choices": [{"delta": {"content": "remembered"}, "finish_reason": "stop"}],
                })
            } else if has_memory {
                json!({
                    "model": "mock-memory",
                    "choices": [{"delta": {"content": "memory visible"}, "finish_reason": "stop"}],
                })
            } else {
                let arguments = json!({"action": "add", "text": "prefers tabs"}).to_string();
                json!({
                    "model": "mock-memory",
                    "choices": [{
                        "delta": {
                            "tool_calls": [{
                                "index": 0,
                                "id": "mem_1",
                                "type": "function",
                                "function": {"name": "memory", "arguments": arguments},
                            }]
                        },
                        "finish_reason": "tool_calls",
                    }],
                })
            };
            let events = format!("data: {chunk}\n\ndata: [DONE]\n\n");
            write_sse(&mut socket, &events).await;
        });
    }
}

/// Provider that asks for two independent file reads in one batch. The daemon
/// should run them concurrently and still append the tool results in call order.
async fn parallel_read_provider(listener: TcpListener) {
    loop {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        tokio::spawn(async move {
            let Some(body) = read_http_body(&mut socket).await else {
                return;
            };
            let value: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
            let messages = value["messages"].as_array().cloned().unwrap_or_default();
            let tool_messages: Vec<_> = messages
                .iter()
                .filter(|message| message["role"] == "tool")
                .collect();
            let chunk = if tool_messages.len() >= 2 {
                let first = tool_messages[tool_messages.len() - 2]["content"]
                    .as_str()
                    .unwrap_or_default();
                let second = tool_messages[tool_messages.len() - 1]["content"]
                    .as_str()
                    .unwrap_or_default();
                let answer = if first.contains("AAA") && second.contains("BBB") {
                    "order ok"
                } else {
                    "wrong order"
                };
                json!({
                    "model": "mock-parallel",
                    "choices": [{"delta": {"content": answer}, "finish_reason": "stop"}],
                })
            } else {
                json!({
                    "model": "mock-parallel",
                    "choices": [{
                        "delta": {
                            "tool_calls": [
                                {
                                    "index": 0,
                                    "id": "read_a",
                                    "type": "function",
                                    "function": {"name": "exec_command", "arguments": "{\"cmd\":\"cat a.txt\"}"},
                                },
                                {
                                    "index": 1,
                                    "id": "read_b",
                                    "type": "function",
                                    "function": {"name": "exec_command", "arguments": "{\"cmd\":\"cat b.txt\"}"},
                                }
                            ]
                        },
                        "finish_reason": "tool_calls",
                    }],
                })
            };
            let events = format!("data: {chunk}\n\ndata: [DONE]\n\n");
            write_sse(&mut socket, &events).await;
        });
    }
}

/// Provider that asks for a secret `cat` and an ordinary one in the same
/// batch. The secret read must still stop for approval instead of joining the
/// concurrent read segment.
async fn parallel_secret_read_provider(listener: TcpListener) {
    loop {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        tokio::spawn(async move {
            let Some(body) = read_http_body(&mut socket).await else {
                return;
            };
            let value: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
            let messages = value["messages"].as_array().cloned().unwrap_or_default();
            let has_tool_results = messages.iter().any(|message| message["role"] == "tool");
            let chunk = if has_tool_results {
                json!({
                    "model": "mock-parallel-secret",
                    "choices": [{"delta": {"content": "read ok"}, "finish_reason": "stop"}],
                })
            } else {
                json!({
                    "model": "mock-parallel-secret",
                    "choices": [{
                        "delta": {
                            "tool_calls": [
                                {
                                    "index": 0,
                                    "id": "read_secret",
                                    "type": "function",
                                    "function": {"name": "exec_command", "arguments": "{\"cmd\":\"cat .env\"}"},
                                },
                                {
                                    "index": 1,
                                    "id": "read_plain",
                                    "type": "function",
                                    "function": {"name": "exec_command", "arguments": "{\"cmd\":\"cat a.txt\"}"},
                                }
                            ]
                        },
                        "finish_reason": "tool_calls",
                    }],
                })
            };
            let events = format!("data: {chunk}\n\ndata: [DONE]\n\n");
            write_sse(&mut socket, &events).await;
        });
    }
}

/// Provider that asks for two independent read-only commands in one batch.
/// Both `cat` commands read from FIFOs, so the test can prove they were
/// started concurrently before either could finish.
async fn parallel_command_provider(listener: TcpListener) {
    loop {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        tokio::spawn(async move {
            let Some(body) = read_http_body(&mut socket).await else {
                return;
            };
            let value: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
            let messages = value["messages"].as_array().cloned().unwrap_or_default();
            let tool_messages: Vec<_> = messages
                .iter()
                .filter(|message| message["role"] == "tool")
                .collect();
            let chunk = if tool_messages.len() >= 2 {
                let first = tool_messages[tool_messages.len() - 2]["content"]
                    .as_str()
                    .unwrap_or_default();
                let second = tool_messages[tool_messages.len() - 1]["content"]
                    .as_str()
                    .unwrap_or_default();
                let answer = if first.contains("AAA") && second.contains("BBB") {
                    "order ok"
                } else {
                    "wrong order"
                };
                json!({
                    "model": "mock-parallel-command",
                    "choices": [{"delta": {"content": answer}, "finish_reason": "stop"}],
                })
            } else {
                let a = json!({"cmd": "cat a.fifo"}).to_string();
                let b = json!({"cmd": "cat b.fifo"}).to_string();
                json!({
                    "model": "mock-parallel-command",
                    "choices": [{
                        "delta": {
                            "tool_calls": [
                                {
                                    "index": 0,
                                    "id": "command_a",
                                    "type": "function",
                                    "function": {"name": "exec_command", "arguments": a},
                                },
                                {
                                    "index": 1,
                                    "id": "command_b",
                                    "type": "function",
                                    "function": {"name": "exec_command", "arguments": b},
                                }
                            ]
                        },
                        "finish_reason": "tool_calls",
                    }],
                })
            };
            let events = format!("data: {chunk}\n\ndata: [DONE]\n\n");
            write_sse(&mut socket, &events).await;
        });
    }
}

/// Provider used by the context-window recovery test. `fail_next` makes the
/// next request return a real 400 context-length error. After the summary
/// request, the retried turn answers `recovered`.
async fn recovery_provider(
    listener: TcpListener,
    fail_next: Arc<AtomicBool>,
    seen_summary: Arc<AtomicBool>,
) {
    loop {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        let fail_next = Arc::clone(&fail_next);
        let seen_summary = Arc::clone(&seen_summary);
        tokio::spawn(async move {
            let Some(body) = read_http_body(&mut socket).await else {
                return;
            };
            if fail_next.swap(false, Ordering::SeqCst) {
                let error = r#"{"error":{"code":"context_length_exceeded","message":"prompt is too long"}}"#;
                write_http_error(&mut socket, "400 Bad Request", error).await;
                return;
            }
            let value: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
            let messages = value["messages"].as_array().cloned().unwrap_or_default();
            let is_summary = messages.iter().any(|message| {
                message["content"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("Summarize the conversation")
            });
            let content = if is_summary {
                seen_summary.store(true, Ordering::SeqCst);
                "summary text"
            } else if seen_summary.load(Ordering::SeqCst) {
                "recovered"
            } else {
                "ok"
            };
            let chunk = json!({
                "model": "mock-recovery",
                "choices": [{"delta": {"content": content}, "finish_reason": "stop"}],
            });
            let events = format!("data: {chunk}\n\ndata: [DONE]\n\n");
            write_sse(&mut socket, &events).await;
        });
    }
}

/// Coordinator mock: asks for one `spawn_task`, then answers. Worker prompts
/// (when `hang_worker`) stay unanswered so the routed task remains running and
/// the test can observe the unfinished board.
async fn coordinator_spawn_provider(listener: TcpListener, hang_worker: bool) {
    loop {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        tokio::spawn(async move {
            let Some(body) = read_http_body(&mut socket).await else {
                return;
            };
            let value: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
            let coordinator = value["tools"].as_array().is_some_and(|tools| {
                tools
                    .iter()
                    .any(|tool| tool["function"]["name"] == "spawn_task")
            });
            if !coordinator {
                if hang_worker {
                    tokio::time::sleep(Duration::from_secs(3600)).await;
                } else {
                    let chunk = json!({
                        "model": "mock-tools",
                        "choices": [{"delta": {"content": "done"}, "finish_reason": "stop"}],
                    });
                    write_sse(&mut socket, &format!("data: {chunk}\n\ndata: [DONE]\n\n")).await;
                }
                return;
            }
            let after_tool = value["messages"]
                .as_array()
                .map(|messages| messages.iter().any(|message| message["role"] == "tool"))
                .unwrap_or(false);
            let events = if after_tool {
                let chunk = json!({
                    "model": "mock-tools",
                    "choices": [{"delta": {"content": "dispatching"}, "finish_reason": "stop"}],
                });
                format!("data: {chunk}\n\ndata: [DONE]\n\n")
            } else {
                let arguments = json!({
                    "title": "rename the coordinator session",
                    "body": "Rename it.",
                    "write_set": ["src/coordinator.rs"],
                })
                .to_string();
                let chunk = json!({
                    "model": "mock-tools",
                    "choices": [{
                        "delta": {
                            "tool_calls": [{
                                "index": 0,
                                "id": "call_spawn",
                                "type": "function",
                                "function": {"name": "spawn_task", "arguments": arguments},
                            }]
                        },
                        "finish_reason": "tool_calls",
                    }],
                });
                format!("data: {chunk}\n\ndata: [DONE]\n\n")
            };
            write_sse(&mut socket, &events).await;
        });
    }
}

/// Answers every request with a short final message after a small delay, so
/// two conflicting tasks overlap and the queue has to drain them in order.
async fn finished_work_provider(listener: TcpListener) {
    loop {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        tokio::spawn(async move {
            let Some(_body) = read_http_body(&mut socket).await else {
                return;
            };
            tokio::time::sleep(Duration::from_millis(60)).await;
            let chunk = json!({
                "model": "mock-tools",
                "choices": [{"delta": {"content": "worker finished"}, "finish_reason": "stop"}],
            });
            write_sse(&mut socket, &format!("data: {chunk}\n\ndata: [DONE]\n\n")).await;
        });
    }
}

/// Route a disjoint task while the only worker is busy, and return the
/// companion session's worktree state.
async fn disjoint_task_companion() -> anyhow::Result<(Option<PathBuf>, PathBuf, PathBuf)> {
    let dir = temp_dir("route-sibling");
    std::fs::create_dir_all(&dir)?;
    assert!(git(&dir, &["init", "-q"]).status.success());
    assert!(git(&dir, &["commit", "-q", "--allow-empty", "-m", "init"])
        .status
        .success());
    let branch_before =
        String::from_utf8_lossy(&git(&dir, &["symbolic-ref", "--short", "HEAD"]).stdout)
            .trim()
            .to_string();

    let bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    // A slow provider keeps the first turn running while the task is routed.
    let mock = tokio::spawn(mock_provider_delayed(
        listener,
        Arc::clone(&bodies),
        Duration::from_secs(30),
    ));

    let mut config = Config::default();
    config.default_provider_mut().base_url = format!("http://{addr}/v1");
    config.default_provider_mut().model = "mock-model".to_string();
    config.default_provider_mut().api_key = None;
    config.provider_runtime.timeout_secs = 60;

    let socket = dir.join("eix.sock");
    let daemon = TempDaemon::spawn(
        eixd::run(config, socket.clone(), dir.join("data")),
        socket.clone(),
    );
    let mut client = connect(&socket).await?;

    let created: SessionResult = client
        .request("session.create", json!({"name": "worker", "cwd": dir}))
        .await?;
    let worker_id = created.session.id.clone();
    let project_id = created.session.project_id.clone().expect("project");

    let _: SubmitResult = client
        .request(
            "prompt.submit",
            json!({"session_id": worker_id, "text": "take your time"}),
        )
        .await?;
    // Wait until the worker is actually busy, so routing sees no idle session.
    for _ in 0..200 {
        let row: SessionResult = client
            .request("session.get", json!({"session_id": worker_id}))
            .await?;
        if row.session.status == eix_core::SessionStatus::Running {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    let task: eix_core::TaskResult = client
        .request(
            "task.create",
            json!({
                "project_id": project_id,
                "title": "unrelated file",
                "write_set": [{"path": "other.txt"}],
            }),
        )
        .await?;
    let assigned: eix_core::TaskResult = client
        .request("task.assign", json!({"task_id": task.task.id}))
        .await?;

    let companion_id = assigned.task.session_id.expect("assigned session");
    assert_ne!(companion_id, worker_id, "the busy worker was reused");

    let list: eix_core::SessionList = client.request("session.list", Value::Null).await?;
    let companion = list
        .sessions
        .iter()
        .find(|session| session.id == companion_id)
        .expect("companion session");
    assert_eq!(companion.project_id.as_deref(), Some(project_id.as_str()));
    assert_eq!(companion.role, eix_core::ProjectRole::Worker);

    // Routing must not create a branch or move HEAD as a side effect.
    let head = git(&dir, &["symbolic-ref", "--short", "HEAD"]);
    assert_eq!(
        String::from_utf8_lossy(&head.stdout).trim(),
        branch_before,
        "routing must not switch the current branch"
    );
    let branches = git(&dir, &["branch", "--list", "eix/*"]);
    assert!(
        String::from_utf8_lossy(&branches.stdout).trim().is_empty(),
        "routing must not create a branch: {}",
        String::from_utf8_lossy(&branches.stdout)
    );

    let worktree = companion.worktree.clone();
    let cwd = companion.cwd.clone();
    daemon.abort();
    mock.abort();
    Ok((worktree, cwd, dir))
}

/// Wait until `task.list` reports `task_id` in `state`.
async fn wait_for_task_state(
    client: &mut TestClient,
    project_id: &str,
    task_id: &str,
    state: eix_core::TaskState,
) -> anyhow::Result<eix_core::Task> {
    for _ in 0..200 {
        let listed: eix_core::TaskList = client
            .request("task.list", json!({"project_id": project_id}))
            .await?;
        if let Some(task) = listed.tasks.into_iter().find(|task| task.id == task_id) {
            if task.state == state {
                return Ok(task);
            }
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    anyhow::bail!("task {task_id} never reached {state}");
}

/// Coordinator requests answer with two `answer action=approval` calls whose targets
/// are the coordinator itself and a worker in another project.
async fn coordinator_card_guard_provider(listener: TcpListener, bodies: Arc<Mutex<Vec<String>>>) {
    loop {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        let bodies = Arc::clone(&bodies);
        tokio::spawn(async move {
            let Some(body) = read_http_body(&mut socket).await else {
                return;
            };
            bodies.lock().await.push(body.clone());
            let value: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
            let events = if used_tool(&value, "answer") {
                final_text("checked")
            } else {
                let text = last_user_text(&value);
                let ids: Vec<&str> = text
                    .split_whitespace()
                    .filter(|token| token.len() == 36 && token.matches('-').count() == 4)
                    .collect();
                let own = ids.first().copied().unwrap_or_default();
                let other = ids.get(1).copied().unwrap_or_default();
                let chunk = json!({
                    "model": "mock-tools",
                    "choices": [{
                        "delta": {
                            "tool_calls": [
                                {
                                    "index": 0,
                                    "id": "call_own",
                                    "type": "function",
                                    "function": {
                                        "name": "answer",
                                        "arguments": json!({
                                            "action": "approval",
                                            "session_id": own,
                                            "approval_id": "bogus",
                                            "decision": "approve",
                                        })
                                        .to_string(),
                                    },
                                },
                                {
                                    "index": 1,
                                    "id": "call_other",
                                    "type": "function",
                                    "function": {
                                        "name": "answer",
                                        "arguments": json!({
                                            "action": "approval",
                                            "session_id": other,
                                            "approval_id": "bogus",
                                            "decision": "approve",
                                        })
                                        .to_string(),
                                    },
                                },
                            ]
                        },
                        "finish_reason": "tool_calls",
                    }],
                });
                format!("data: {chunk}\n\ndata: [DONE]\n\n")
            };
            write_sse(&mut socket, &events).await;
        });
    }
}
