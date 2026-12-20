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
//!
//! Exit codes are stable for scripts:
//! `0` success, `1` usage/config error, `2` a tool approval was denied,
//! `3` the turn failed, `4` the wall clock ran out, `5` the final answer did
//! not match `--output-schema`.

use std::collections::BTreeMap;
use std::fmt;
use std::io::{self, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use eix_core::{
    ApprovalDecision, ApprovalScope, AssistantMessagePayload, AttachResult, Config, Endpoint,
    Event, EventKind, InterruptPolicy, Session, SessionList, SubmitResult,
};
use serde_json::{json, Value};
use tokio::sync::mpsc;

use crate::client::ensure_endpoint_with_overrides;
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

/// A failure with a stable process exit code. `main` downcasts to it so
/// scripts can distinguish "the agent said no" from "the turn crashed".
#[derive(Debug)]
pub struct ExecExit {
    pub code: u8,
    pub message: String,
}

impl ExecExit {
    fn new(code: u8, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl fmt::Display for ExecExit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ExecExit {}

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
    pub images: Vec<String>,
    /// Wall-clock limit for the whole run, in seconds.
    pub timeout: Option<u64>,
    /// JSON Schema the final answer must satisfy.
    pub schema: Option<PathBuf>,
    /// `-c key=value` config overrides for a daemon this process starts.
    pub overrides: Vec<String>,
}

pub async fn run(opts: ExecOptions) -> Result<()> {
    if opts.session.is_some() && opts.last {
        bail!("--session and --last are mutually exclusive");
    }
    if opts.ephemeral && (opts.session.is_some() || opts.last) {
        bail!("--ephemeral only applies to a new session");
    }

    let mut prompt = opts.prompt.clone().unwrap_or_default();
    if prompt.trim() == "-" && !io::stdin().is_terminal() {
        prompt.clear();
    }
    if prompt.trim().is_empty() && !io::stdin().is_terminal() {
        io::stdin()
            .read_to_string(&mut prompt)
            .context("cannot read prompt from stdin")?;
    }
    if prompt.trim().is_empty() {
        bail!(
            "usage: eix exec [--json] [-o FILE] [--timeout SECS] [--ephemeral] [--ask MODE] PROMPT"
        );
    }

    let schema = match opts.schema.as_deref() {
        Some(path) => Some(load_schema(path)?),
        None => None,
    };
    preflight(&opts)?;

    ensure_endpoint_with_overrides(
        &opts.endpoint,
        &opts.data_dir,
        opts.config.as_deref(),
        &opts.overrides,
    )
    .await?;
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

    let mut prompt = prompt.trim().to_string();
    if let Some(schema) = schema.as_ref() {
        prompt = schema_prompt(&prompt, schema);
    }

    // One turn, plus at most one corrective round for `--output-schema`.
    let mut corrected = false;
    let (outcome, text, schema_error) = loop {
        let images = if corrected {
            Vec::new()
        } else {
            opts.images.clone()
        };
        let outcome =
            run_turn(&requester, &mut events, &opts, &session.id, &prompt, images).await?;
        let text = match outcome.final_text.clone() {
            Some(text) => text,
            None => fallback_answer(&requester, &session.id)
                .await?
                .unwrap_or_default(),
        };
        let mut schema_error = None;
        if let Some(schema) = schema.as_ref() {
            if let Err(err) = validate(schema, &text) {
                if !corrected && !outcome.cancelled && outcome.error.is_none() && !outcome.timed_out
                {
                    // Hand the model its own output and the exact violation,
                    // then validate the corrected answer.
                    corrected = true;
                    prompt = correction_prompt(&text, schema, &err);
                    continue;
                }
                schema_error = Some(err);
            }
        }
        break (outcome, text, schema_error);
    };

    let denied = outcome.denied;
    if let Some(path) = opts.output.as_deref() {
        write_output(path, &text)?;
    }
    if opts.json {
        emit_json(json!({
            "type": "final",
            "text": text,
            "cancelled": outcome.cancelled,
            "error": outcome.error,
            "denied": denied,
            "timed_out": outcome.timed_out,
            "schema_error": schema_error,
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

    if outcome.timed_out {
        return Err(ExecExit::new(
            4,
            format!("exec timed out after {}s", opts.timeout.unwrap_or_default()),
        )
        .into());
    }
    if let Some(error) = outcome.error {
        return Err(ExecExit::new(3, error).into());
    }
    if let Some(error) = schema_error {
        return Err(ExecExit::new(5, format!("answer does not match schema: {error}")).into());
    }
    if denied > 0 {
        return Err(ExecExit::new(2, format!("{denied} tool approval(s) were denied")).into());
    }
    Ok(())
}

async fn run_turn(
    requester: &Requester,
    events: &mut mpsc::Receiver<NetEvent>,
    opts: &ExecOptions,
    session_id: &str,
    prompt: &str,
    images: Vec<String>,
) -> Result<TurnState> {
    let submit: SubmitResult = serde_json::from_value(
        requester
            .request(
                "prompt.submit",
                json!({
                    "session_id": session_id,
                    "text": prompt,
                    "images": images,
                }),
            )
            .await?,
    )?;
    let mut state = TurnState {
        session_id: session_id.to_string(),
        turn_id: submit.turn_id.clone(),
        json: opts.json,
        ask: opts.ask,
        final_text: None,
        streamed: String::new(),
        cancelled: false,
        error: None,
        denied: 0,
        timed_out: false,
    };
    match opts
        .timeout
        .map(|secs| tokio::time::Instant::now() + Duration::from_secs(secs))
    {
        Some(deadline) => {
            match tokio::time::timeout_at(deadline, drive(requester, events, &mut state)).await {
                Ok(result) => result?,
                Err(_) => {
                    state.timed_out = true;
                    let _ = requester
                        .request("prompt.cancel", json!({ "session_id": session_id }))
                        .await;
                }
            }
        }
        None => drive(requester, events, &mut state).await?,
    }
    Ok(state)
}

fn schema_prompt(prompt: &str, schema: &Value) -> String {
    format!(
        "{prompt}\n\nReturn your final answer as a single JSON value that satisfies this JSON \
         schema. Do not wrap it in Markdown fences or add commentary.\n\n{}",
        serde_json::to_string_pretty(schema).unwrap_or_else(|_| schema.to_string())
    )
}

fn correction_prompt(answer: &str, schema: &Value, error: &str) -> String {
    format!(
        "The previous answer did not satisfy the required JSON schema: {error}\n\nSchema:\n{}\n\n\
         Previous answer:\n{answer}\n\nReply with only a corrected JSON value.",
        serde_json::to_string_pretty(schema).unwrap_or_else(|_| schema.to_string())
    )
}

fn load_schema(path: &Path) -> Result<Value> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("cannot read schema {}", path.display()))?;
    let value: Value = serde_json::from_str(&text)
        .with_context(|| format!("schema {} is not valid JSON", path.display()))?;
    if !value.is_object() {
        bail!("schema {} must be a JSON object", path.display());
    }
    Ok(value)
}

/// A deliberately small subset of JSON Schema: enough for the structured
/// outputs scripts ask for, without pulling a validator dependency into the
/// CLI. Unknown keywords are ignored, so a richer schema still works for the
/// parts this checks (type / required / properties / items / enum).
fn validate(schema: &Value, text: &str) -> Result<(), String> {
    let trimmed = text.trim();
    let unwrapped = trimmed
        .strip_prefix("```json")
        .or_else(|| trimmed.strip_prefix("```"))
        .and_then(|rest| rest.strip_suffix("```"))
        .map(str::trim)
        .unwrap_or(trimmed);
    let value: Value = serde_json::from_str(unwrapped).map_err(|err| format!("not JSON: {err}"))?;
    validate_value(schema, &value, "$")
}

fn validate_value(schema: &Value, value: &Value, path: &str) -> Result<(), String> {
    if let Some(kind) = schema.get("type").and_then(Value::as_str) {
        let ok = match kind {
            "object" => value.is_object(),
            "array" => value.is_array(),
            "string" => value.is_string(),
            "number" => value.is_number(),
            "integer" => value.as_i64().is_some() || value.as_u64().is_some(),
            "boolean" => value.is_boolean(),
            "null" => value.is_null(),
            _ => true,
        };
        if !ok {
            return Err(format!("{path}: expected {kind}, found {}", kind_of(value)));
        }
    }
    if let Some(options) = schema.get("enum").and_then(Value::as_array) {
        if !options.contains(value) {
            return Err(format!(
                "{path}: value is not one of the allowed enum values"
            ));
        }
    }
    match value {
        Value::Object(map) => {
            if let Some(required) = schema.get("required").and_then(Value::as_array) {
                for key in required.iter().filter_map(Value::as_str) {
                    if !map.contains_key(key) {
                        return Err(format!("{path}: missing required property {key:?}"));
                    }
                }
            }
            if let Some(properties) = schema.get("properties").and_then(Value::as_object) {
                for (key, child) in properties {
                    if let Some(value) = map.get(key) {
                        validate_value(child, value, &format!("{path}.{key}"))?;
                    }
                }
            }
        }
        Value::Array(items) => {
            if let Some(child) = schema.get("items") {
                for (index, value) in items.iter().enumerate() {
                    validate_value(child, value, &format!("{path}[{index}]"))?;
                }
            }
        }
        _ => {}
    }
    Ok(())
}

fn kind_of(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(number) if number.as_i64().is_some() || number.as_u64().is_some() => {
            "integer"
        }
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

/// Catch the most common first-run failure before starting a turn (and before
/// paying for a provider request). A local endpoint may legitimately have no
/// key, so that is only a warning.
fn preflight(opts: &ExecOptions) -> Result<()> {
    let (config, _) = Config::load_relaxed_with_overrides(opts.config.as_deref(), &opts.overrides)?;
    if opts.model.is_none()
        && config.default_provider().model.trim().is_empty()
        && config.models.is_empty()
    {
        bail!("no model configured; set `model` in the config or pass --model");
    }
    if config.api_key().is_none() && config.chat_endpoint().starts_with("https://") {
        eprintln!(
            "[exec] warning: no API key configured; the provider may reject the request (run `eix doctor`)"
        );
    }
    Ok(())
}

async fn drive(
    requester: &Requester,
    events: &mut mpsc::Receiver<NetEvent>,
    state: &mut TurnState,
) -> Result<()> {
    while state.error.is_none() && !state.timed_out {
        let notification = match next_event(events).await? {
            Some(notification) => notification,
            None => break,
        };
        if state.handle(requester, notification).await? {
            break;
        }
    }
    Ok(())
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
    denied: usize,
    timed_out: bool,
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
                if denied {
                    self.denied += 1;
                }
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

    async fn answer_approval(&mut self, requester: &Requester, params: &Value) {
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
        if !allow {
            self.denied += 1;
        }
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
    use super::{validate, AskPolicy};
    use serde_json::json;

    #[test]
    fn ask_policy_parses_the_documented_values() {
        assert_eq!(AskPolicy::parse("deny"), Some(AskPolicy::Deny));
        assert_eq!(AskPolicy::parse("allow"), Some(AskPolicy::Allow));
        assert_eq!(AskPolicy::parse("never"), Some(AskPolicy::Never));
        assert_eq!(AskPolicy::parse("auto"), Some(AskPolicy::Allow));
        assert_eq!(AskPolicy::parse("sometimes"), None);
    }

    #[test]
    fn schema_validation_covers_the_common_keywords() {
        let schema = json!({
            "type": "object",
            "required": ["summary", "count"],
            "properties": {
                "summary": {"type": "string"},
                "count": {"type": "integer"},
                "items": {"type": "array", "items": {"type": "string"}}
            }
        });
        assert!(validate(&schema, r#"{"summary":"ok","count":2}"#).is_ok());
        assert!(validate(&schema, "```json\n{\"summary\":\"ok\",\"count\":2}\n```").is_ok());
        assert!(validate(&schema, r#"{"summary":"ok"}"#).is_err());
        assert!(validate(&schema, r#"{"summary":"ok","count":"two"}"#).is_err());
        assert!(validate(&schema, "not json").is_err());
    }
}
