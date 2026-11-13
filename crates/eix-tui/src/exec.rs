//! `eix exec`: one non-interactive turn.
//!
//! The command is aimed at scripts and CI: the final answer goes to stdout
//! (or `-o`), progress and diagnostics go to stderr, and `--json` switches
//! stdout to JSONL. It reuses the split-connection [`Requester`] because the
//! daemon may ask for approval or a question while the turn is still running;
//! a request/response-only client could not answer those.
//!
//! The session defaults to a fresh `build` session in the current directory,
//! which keeps `eix exec "..."` safe to run from a shell. `--session`/`--last`
//! continue an existing conversation instead.

use std::collections::BTreeMap;
use std::io::{self, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use eix_core::{
    ApprovalDecision, ApprovalScope, AssistantMessagePayload, AttachResult, Endpoint, Event,
    EventKind, InterruptPolicy, Session, SessionList, SubmitResult,
};
use serde_json::{json, Value};
use tokio::sync::mpsc;

use crate::client::ensure_endpoint;
use crate::tui::net::{NetEvent, Requester};

/// What to do when the daemon asks to run a tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AskPolicy {
    /// Deny every approval. This is the safe default for unattended runs.
    Deny,
    /// Approve once, without asking.
    Allow,
    /// Tell the session never to ask; tool calls that need permission then
    /// fail in the daemon instead of blocking.
    Never,
}

impl AskPolicy {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "deny" => Some(Self::Deny),
            "allow" | "auto" => Some(Self::Allow),
            "never" => Some(Self::Never),
            _ => None,
        }
    }
}

pub struct ExecOptions {
    pub endpoint: Endpoint,
    pub data_dir: PathBuf,
    pub config: Option<PathBuf>,
    pub prompt: Option<String>,
    pub session: Option<String>,
    pub last: bool,
    pub mode: Option<String>,
    pub model: Option<String>,
    pub cwd: Option<PathBuf>,
    pub ephemeral: bool,
    pub ask: AskPolicy,
    pub json: bool,
    pub output: Option<PathBuf>,
}

pub async fn run(opts: ExecOptions) -> Result<()> {
    if opts.session.is_some() && opts.last {
        bail!("--session and --last are mutually exclusive");
    }
    if opts.ephemeral && (opts.session.is_some() || opts.last) {
        bail!("--ephemeral only applies to a new session");
    }

    let mut prompt = opts.prompt.clone().unwrap_or_default();
    if prompt.trim().is_empty() && !io::stdin().is_terminal() {
        io::stdin()
            .read_to_string(&mut prompt)
            .context("cannot read prompt from stdin")?;
    }
    if prompt.trim().is_empty() {
        bail!("usage: eix exec [--json] [-o FILE] [--ephemeral] [--ask MODE] [--last] PROMPT");
    }

    ensure_endpoint(&opts.endpoint, &opts.data_dir, opts.config.as_deref()).await?;
    let (requester, mut events) = Requester::connect(&opts.endpoint).await?;

    let session = resolve_session(&requester, &opts).await?;
    if opts.ask == AskPolicy::Never && session.interrupt != InterruptPolicy::Never {
        let _ = requester
            .request(
                "session.interrupt",
                json!({ "session_id": session.id, "policy": "never" }),
            )
            .await;
    }

    if opts.json {
        emit_json(json!({
            "type": "session",
            "session_id": session.id,
            "name": session.name,
            "cwd": session.cwd,
            "mode": session.mode.as_str(),
        }));
    }

    let submit: SubmitResult = serde_json::from_value(
        requester
            .request(
                "prompt.submit",
                json!({
                    "session_id": session.id,
                    "text": prompt.trim(),
                    "images": [],
                }),
            )
            .await?,
    )?;

    let mut state = TurnState {
        session_id: session.id.to_string(),
        turn_id: submit.turn_id.clone(),
        json: opts.json,
        ask: opts.ask,
        final_text: None,
        streamed: String::new(),
        cancelled: false,
        error: None,
    };

    while state.error.is_none() {
        let notification = match next_event(&mut events).await? {
            Some(notification) => notification,
            None => break,
        };
        if state.handle(&requester, notification).await? {
            break;
        }
    }

    if state.final_text.is_none() {
        state.final_text = fallback_answer(&requester, &session.id).await?;
    }
    let text = state.final_text.unwrap_or_default();

    if let Some(path) = opts.output.as_deref() {
        write_output(path, &text)?;
    }
    if opts.json {
        emit_json(json!({
            "type": "final",
            "text": text,
            "cancelled": state.cancelled,
            "error": state.error,
        }));
    } else if opts.output.is_none() && !text.is_empty() {
        print!("{text}");
        if !text.ends_with('\n') {
            println!();
        }
    }

    if opts.ephemeral {
        delete_session(&requester, &session.id).await;
    }

    match state.error {
        Some(error) => bail!("{error}"),
        None => Ok(()),
    }
}

struct TurnState {
    session_id: String,
    turn_id: String,
    json: bool,
    ask: AskPolicy,
    final_text: Option<String>,
    streamed: String,
    cancelled: bool,
    error: Option<String>,
}

impl TurnState {
    /// Handle one daemon notification. Returns true when the turn is over.
    async fn handle(
        &mut self,
        requester: &Requester,
        notification: eix_core::Notification,
    ) -> Result<bool> {
        let params = &notification.params;
        let Some(session_id) = params.get("session_id").and_then(Value::as_str) else {
            return Ok(false);
        };
        if session_id != self.session_id {
            return Ok(false);
        }
        let turn_id = params.get("turn_id").and_then(Value::as_str);
        let same_turn =
            self.turn_id.is_empty() || turn_id.is_none_or(|turn_id| turn_id == self.turn_id);

        match notification.method.as_str() {
            "turn.started" => {
                if let Some(turn_id) = turn_id {
                    if self.turn_id.is_empty() {
                        self.turn_id = turn_id.to_string();
                    }
                }
                self.progress("turn started");
                Ok(false)
            }
            "message.delta" => {
                if !same_turn {
                    return Ok(false);
                }
                if let Some(delta) = params.get("delta").and_then(Value::as_str) {
                    self.streamed.push_str(delta);
                }
                Ok(false)
            }
            "message.reset" => {
                if same_turn {
                    self.streamed.clear();
                }
                Ok(false)
            }
            "tool.started" => {
                let tool = params.get("tool").and_then(Value::as_str).unwrap_or("tool");
                self.progress(&format!("tool {tool} started"));
                if self.json {
                    emit_json(json!({
                        "type": "tool",
                        "phase": "started",
                        "tool": tool,
                        "call_id": params.get("call_id"),
                    }));
                }
                Ok(false)
            }
            "tool.completed" => {
                let tool = params.get("tool").and_then(Value::as_str).unwrap_or("tool");
                let ok = params.get("ok").and_then(Value::as_bool).unwrap_or(false);
                let denied = params
                    .get("denied")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let label = if denied {
                    "denied"
                } else if ok {
                    "completed"
                } else {
                    "failed"
                };
                self.progress(&format!("tool {tool} {label}"));
                if self.json {
                    emit_json(json!({
                        "type": "tool",
                        "phase": "completed",
                        "tool": tool,
                        "call_id": params.get("call_id"),
                        "ok": ok,
                        "denied": denied,
                    }));
                }
                Ok(false)
            }
            "tool.approval_required" => {
                if !same_turn {
                    return Ok(false);
                }
                self.answer_approval(requester, params).await;
                Ok(false)
            }
            "input.required" => {
                if !same_turn {
                    return Ok(false);
                }
                self.answer_input(requester, params).await;
                Ok(false)
            }
            "session.event" => {
                if let Ok(event) = serde_json::from_value::<Event>(params.clone()) {
                    self.record_event(&event);
                }
                Ok(false)
            }
            "turn.completed" => {
                if !same_turn {
                    return Ok(false);
                }
                self.cancelled = params
                    .get("cancelled")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                self.error = params
                    .get("error")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                if let Some(usage) = params.get("usage") {
                    if self.json && !usage.is_null() {
                        emit_json(json!({ "type": "usage", "usage": usage }));
                    }
                }
                self.progress("turn completed");
                Ok(true)
            }
            "stream.lagged" => {
                if let Some(skipped) = params.get("skipped") {
                    self.progress(&format!("warning: dropped {skipped} notifications"));
                }
                Ok(false)
            }
            _ => Ok(false),
        }
    }

    fn record_event(&mut self, event: &Event) {
        if self.json {
            emit_json(json!({ "type": "event", "event": event }));
        }
        if event.kind != EventKind::AssistantMessage {
            return;
        }
        let Ok(payload) = serde_json::from_value::<AssistantMessagePayload>(event.payload.clone())
        else {
            return;
        };
        if payload.tool_calls.is_empty() && !payload.text.trim().is_empty() {
            self.final_text = Some(payload.text);
        }
    }

    async fn answer_approval(&self, requester: &Requester, params: &Value) {
        let approval_id = params
            .get("approval_id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let tool = params.get("tool").and_then(Value::as_str).unwrap_or("tool");
        let summary = params
            .get("summary")
            .and_then(Value::as_str)
            .unwrap_or(tool);
        let allow = self.ask == AskPolicy::Allow;
        let decision = if allow {
            ApprovalDecision::Approve
        } else {
            ApprovalDecision::Deny
        };
        self.progress(&format!(
            "approval {}: {summary}",
            if allow { "allowed" } else { "denied" }
        ));
        if self.json {
            emit_json(json!({
                "type": "approval",
                "approval_id": approval_id,
                "tool": tool,
                "summary": summary,
                "decision": if allow { "approve" } else { "deny" },
            }));
        }
        let _ = requester
            .request(
                "approval.respond",
                json!({
                    "session_id": self.session_id,
                    "approval_id": approval_id,
                    "decision": decision,
                    "scope": ApprovalScope::Once,
                    "reason": if allow {
                        Value::Null
                    } else {
                        json!("denied by eix exec (non-interactive)")
                    },
                }),
            )
            .await;
    }

    async fn answer_input(&self, requester: &Requester, params: &Value) {
        let input_id = params
            .get("input_id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let mut answers: BTreeMap<String, Vec<String>> = BTreeMap::new();
        if let Some(questions) = params.get("questions").and_then(Value::as_array) {
            for question in questions {
                let Some(id) = question.get("id").and_then(Value::as_str) else {
                    continue;
                };
                if let Some(label) = question
                    .get("options")
                    .and_then(Value::as_array)
                    .and_then(|options| options.first())
                    .and_then(|option| option.get("label"))
                    .and_then(Value::as_str)
                {
                    answers.insert(id.to_string(), vec![label.to_string()]);
                }
            }
        }
        if answers.is_empty() {
            return;
        }
        self.progress("question answered with the recommended option");
        if self.json {
            emit_json(json!({
                "type": "input",
                "input_id": input_id,
                "answers": answers,
            }));
        }
        let _ = requester
            .request(
                "input.respond",
                json!({
                    "session_id": self.session_id,
                    "input_id": input_id,
                    "answers": answers,
                }),
            )
            .await;
    }

    fn progress(&self, message: &str) {
        if !self.json {
            eprintln!("[exec] {message}");
        }
    }
}

async fn next_event(
    events: &mut mpsc::Receiver<NetEvent>,
) -> Result<Option<eix_core::Notification>> {
    match events.recv().await {
        Some(NetEvent::Notification(notification)) => Ok(Some(notification)),
        Some(NetEvent::Closed(reason)) => bail!("daemon connection closed: {reason}"),
        None => Ok(None),
    }
}

async fn resolve_session(requester: &Requester, opts: &ExecOptions) -> Result<Session> {
    if opts.last {
        let list: SessionList = serde_json::from_value(
            requester
                .request("session.list", json!({ "include_archived": false }))
                .await?,
        )?;
        return list
            .sessions
            .into_iter()
            .max_by_key(|session| session.updated_at)
            .context("no sessions yet — run `eix new` or `eix exec` first");
    }
    if let Some(needle) = opts.session.as_deref() {
        let list: SessionList = serde_json::from_value(
            requester
                .request("session.list", json!({ "include_archived": true }))
                .await?,
        )?;
        let mut matches: Vec<Session> = list
            .sessions
            .into_iter()
            .filter(|session| session.id == needle || session.id.starts_with(needle))
            .collect();
        return match matches.len() {
            1 => Ok(matches.remove(0)),
            0 => bail!("unknown session {needle:?}"),
            _ => bail!("session id {needle:?} is ambiguous"),
        };
    }

    let cwd = match opts.cwd.clone() {
        Some(cwd) => cwd,
        None => std::env::current_dir().context("cannot determine current directory")?,
    };
    let mode = opts.mode.clone().unwrap_or_else(|| "build".to_string());
    Ok(serde_json::from_value::<eix_core::SessionResult>(
        requester
            .request(
                "session.create",
                json!({
                    "name": Value::Null,
                    "cwd": cwd,
                    "model": opts.model.clone(),
                    "worktree": false,
                    "mode": mode,
                    "agent": Value::Null,
                }),
            )
            .await?,
    )?
    .session)
}

/// The daemon publishes the final assistant text as an event, but a cancelled
/// or failed turn may not have one. Fall back to the persisted transcript.
async fn fallback_answer(requester: &Requester, session_id: &str) -> Result<Option<String>> {
    let attach: AttachResult = serde_json::from_value(
        requester
            .request("session.attach", json!({ "session_id": session_id }))
            .await?,
    )?;
    for event in attach.events.into_iter().rev() {
        if event.kind != EventKind::AssistantMessage {
            continue;
        }
        let Ok(payload) = serde_json::from_value::<AssistantMessagePayload>(event.payload) else {
            continue;
        };
        if payload.tool_calls.is_empty() && !payload.text.trim().is_empty() {
            return Ok(Some(payload.text));
        }
    }
    Ok(None)
}

fn write_output(path: &Path, text: &str) -> Result<()> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("cannot create {}", parent.display()))?;
    }
    std::fs::write(path, text).with_context(|| format!("cannot write {}", path.display()))
}

fn emit_json(value: Value) {
    println!("{value}");
    io::stdout().flush().ok();
}

/// Best-effort cleanup for `--ephemeral`. The turn has already ended, so the
/// only likely failure is a slow status write; retry briefly rather than
/// leaving the session behind.
async fn delete_session(requester: &Requester, session_id: &str) {
    for attempt in 0..3 {
        match requester
            .request("session.delete", json!({ "session_id": session_id }))
            .await
        {
            Ok(_) => return,
            Err(err) if attempt < 2 => {
                eprintln!("[exec] cannot delete ephemeral session yet: {err:#}");
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            Err(err) => eprintln!("[exec] cannot delete ephemeral session: {err:#}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::AskPolicy;

    #[test]
    fn ask_policy_parses_the_documented_values() {
        assert_eq!(AskPolicy::parse("deny"), Some(AskPolicy::Deny));
        assert_eq!(AskPolicy::parse("allow"), Some(AskPolicy::Allow));
        assert_eq!(AskPolicy::parse("never"), Some(AskPolicy::Never));
        assert_eq!(AskPolicy::parse("auto"), Some(AskPolicy::Allow));
        assert_eq!(AskPolicy::parse("sometimes"), None);
    }
}
