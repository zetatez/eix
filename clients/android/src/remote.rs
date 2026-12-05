//! Blocking remote client for a computer running eix.
//!
//! The daemon exposes the same JSON-RPC methods on `POST /rpc` that the TUI and
//! the CLI use, authenticated with `Authorization: Bearer <token>`
//! (`crates/eixd/src/http.rs`). This module speaks only that surface:
//!
//! * `session.list` → `{sessions: [{id, name, …}], …}`
//! * `session.attach {session_id}` → `{events: [{seq, kind, payload}, …], …}`
//! * `prompt.submit {session_id, text}` → `{session, turn_id, queued}`
//!
//! Every call opens its own connection and is meant for a background thread;
//! nothing here touches Android APIs. `RemoteError`'s `Display` never prints the
//! token, and a redirect is refused rather than followed, so a credential cannot
//! be replayed against another origin.
//!
//! Contract limits, measured against the daemon source:
//!
//! * `session.attach` returns the persisted event log. A reply that is still
//!   streaming is persisted one `assistant_message` per chunk, so the text seen
//!   here includes whatever has been written so far but is not a token stream.
//! * Live token-by-token updates arrive on `GET /events` as Server-Sent Events.
//!   That stream has no `Last-Event-ID` resume (`crates/eixd/src/http.rs`), so a
//!   dropped connection can only be recovered by re-attaching; this client does
//!   not subscribe to it and reports that as a limitation.
//!
//! Dependency needs (the integration task owns the manifest): `reqwest` with
//! `blocking` + `rustls-tls` (+ `json`, or use `serde_json` directly as below),
//! `serde` with `derive`, and `serde_json`.

use std::fmt;
use std::io::Read;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{json, Value};

/// One session row as the caller sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    pub id: String,
    pub title: String,
    /// `running`, `queued`, `idle`, … as the daemon reports it. `None` when the
    /// field is absent, which the UI shows as "unknown" instead of guessing.
    pub status: Option<String>,
    /// The session's pinned model, when the daemon reports one.
    pub model: Option<String>,
}

impl Session {
    /// Whether this row says a turn is running or queued.
    pub fn is_running(&self) -> bool {
        matches!(self.status.as_deref(), Some("running") | Some("queued"))
    }
}

/// What `prompt.submit` reported back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubmitOutcome {
    /// True when a turn was already running and the daemon queued this prompt.
    pub queued: bool,
    /// The session status the reply carried, when it carried one.
    pub status: Option<String>,
}

/// One model a session can be pinned to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelOption {
    pub id: String,
    pub name: String,
}

/// One transcript row: `role` is `user` or `assistant`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    pub role: String,
    pub text: String,
    /// Attachments the daemon put on `user_message.payload.images[]`. Empty for
    /// an assistant row, or for a user row that has none.
    pub images: Vec<crate::media::Attachment>,
}

/// Failure of one remote call.
///
/// `Display` is safe to log: it carries an HTTP status or an RPC code, never the
/// token, and never a response body (which can hold private transcript text).
#[derive(Debug)]
pub enum RemoteError {
    /// The base URL is unusable: not absolute, has credentials, or uses
    /// plaintext HTTP for anything but an exact loopback host.
    InvalidUrl(&'static str),
    /// A caller-supplied argument is empty or malformed (token, session id,
    /// prompt text). Kept apart from [`Self::InvalidUrl`] so a log line names what
    /// the caller has to fix.
    InvalidArgument(&'static str),
    /// The transport failed: DNS, connect, TLS, timeout, or a truncated body.
    Transport(String),
    /// The daemon answered with a non-2xx status.
    Status(u16),
    /// The daemon answered with a JSON-RPC `error` object.
    Rpc { code: String, message: String },
    /// The body did not match the documented shape.
    Protocol(&'static str),
}

impl fmt::Display for RemoteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidUrl(why) => write!(f, "invalid base URL: {why}"),
            Self::InvalidArgument(why) => write!(f, "invalid argument: {why}"),
            Self::Transport(why) => write!(f, "{}", transport_hint(why)),
            Self::Status(401) => write!(
                f,
                "the daemon rejected the credential (401) — check the token for this host"
            ),
            Self::Status(status) => write!(f, "eix answered HTTP {status}"),
            Self::Rpc { code, message } => write!(f, "eix refused: {code}: {message}"),
            Self::Protocol(what) => write!(f, "unexpected response from eix: {what}"),
        }
    }
}

/// Turn a transport failure into a sentence that says what the user can change.
///
/// The three cases a handheld user actually hits are a certificate the phone
/// does not trust, a host that is not reachable, and a slow daemon. Guessing at
/// anything finer would invent detail the transport did not report.
fn transport_hint(why: &str) -> String {
    let lower = why.to_ascii_lowercase();
    if lower.contains("certificate")
        || lower.contains("tls")
        || lower.contains("handshake")
        || lower.contains("invalid dnsname")
    {
        return format!(
            "the host's certificate is not trusted by this device ({why}) — use a certificate \
             this phone trusts, or reach the daemon over its trusted name"
        );
    }
    if lower.contains("timed out") || lower.contains("timeout") {
        return format!("the host did not answer in time ({why})");
    }
    if lower.contains("connection failed") || lower.contains("connect") {
        return format!(
            "cannot reach the host ({why}) — check the address and that the daemon \
                        listens on it"
        );
    }
    format!("cannot reach eix: {why}")
}

impl std::error::Error for RemoteError {}

/// Connect deadline for one call.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Read deadline for one call.
pub const READ_TIMEOUT: Duration = Duration::from_secs(30);
/// Largest response body accepted; a transcript page is far below this.
pub const MAX_BODY_BYTES: usize = 8 * 1024 * 1024;

/// Events asked for on the first attach, largest first. `session.attach`
/// without a `tail` returns the whole log, which for a long thread exceeds
/// [`MAX_BODY_BYTES`] and fails the read outright. A heavy thread can still
/// exceed the cap with a large tail, because tool results are persisted in the
/// log too, so each rejected size falls back to a smaller window.
const ATTACH_TAILS: [usize; 3] = [2_000, 400, 80];

/// Message [`read_bounded`] reports when the cap is what stopped the read.
const CAP_MESSAGE: &str = "body exceeds the read cap";

/// Older pages fetched after a tailed attach, and their size.
const HISTORY_PAGE: usize = 150;
const MAX_HISTORY_PAGES: usize = 20;

/// How long a send waits for its own user message to appear in the log.
const SEND_VISIBLE_TIMEOUT: Duration = Duration::from_secs(2);
const SEND_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Newest events one incremental poll asks for. The daemon clamps this itself;
/// a small page keeps a poll cheap and leaves the rest for the next one.
pub const POLL_PAGE: usize = 200;

/// One pending approval, as the daemon's event log records it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalCard {
    pub approval_id: String,
    pub tool: String,
    pub summary: String,
    /// `low`, `medium`, `high` or `critical`; empty when unclassified.
    pub risk: String,
    /// The unified diff a write would apply, when the tool has one.
    pub diff: Option<String>,
    pub seq: u64,
}

/// One option of a question the model asked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuestionOption {
    pub label: String,
}

/// One question of a blocking `request_user_input` call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Question {
    pub id: String,
    pub header: String,
    pub text: String,
    pub options: Vec<QuestionOption>,
}

/// The model is blocked until these are answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputCard {
    pub input_id: String,
    pub questions: Vec<Question>,
    pub seq: u64,
}

/// One event from the tail of the log, narrowed to what a client acts on.
///
/// `approval_resolved` and `input_answered` are kept so a card that was already
/// dealt with (on another device, or by a cancelled turn) can be retired
/// instead of hanging around as a dead prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TailEvent {
    Message(Message),
    Approval(ApprovalCard),
    ApprovalResolved {
        approval_id: String,
        decision: String,
    },
    Input(InputCard),
    InputAnswered {
        input_id: String,
    },
    /// The session's own status changed; the rail and title follow it without
    /// a second list request.
    Status {
        status: String,
    },
}

/// Everything one incremental read produced.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Tail {
    pub events: Vec<TailEvent>,
    /// Highest sequence in the log after this read, so the next poll asks for
    /// exactly what it has not seen.
    pub max_seq: u64,
    /// The daemon had more after this page.
    pub has_more: bool,
}

/// Blocking client for one daemon.
pub struct RemoteClient {
    http: reqwest::blocking::Client,
    rpc_url: String,
    token: String,
    /// Owner-authenticated blob route, when the daemon exposes one. Empty means
    /// blob-only images fall back to their placeholder instead of pretending to
    /// load.
    blob_route: Option<String>,
}

impl RemoteClient {
    /// Build a client for `base_url` (`https://…`, or `http://` on an exact
    /// loopback host for a local machine or USB tunnel).
    pub fn new(base_url: &str, token: &str) -> Result<Self, RemoteError> {
        if token.trim().is_empty() {
            return Err(RemoteError::InvalidArgument("a token is required"));
        }
        let rpc_url = rpc_endpoint(base_url)?;
        let http = reqwest::blocking::Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(READ_TIMEOUT)
            // Never follow a redirect: it would replay the bearer token against
            // whatever origin the daemon (or a proxy) names.
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|err| RemoteError::Transport(err.to_string()))?;
        Ok(Self {
            http,
            rpc_url,
            token: token.to_string(),
            blob_route: None,
        })
    }

    /// Point blob fetching at an owner-authenticated route, e.g.
    /// `/api/v1/blob/{blob}`. `{blob}` is replaced with the id. Absent, every
    /// blob-only attachment keeps its placeholder.
    pub fn with_blob_route(mut self, route: impl Into<String>) -> Self {
        let route = route.into();
        self.blob_route = (!route.trim().is_empty()).then(|| route.trim().to_string());
        self
    }

    /// Bytes for a content-addressed blob of one session, through the same
    /// bearer token.
    ///
    /// The daemon's owner route is `GET /api/v1/blob/<session_id>/<blob>`, and it
    /// only answers a blob that this session's own events reference, so the
    /// session is part of the request rather than a client-side filter.
    ///
    /// `None` when no route is configured, an id is malformed, or the daemon
    /// answers non-2xx: the media layer turns that into a visible placeholder,
    /// never a fake image.
    pub fn blob_bytes(&self, session: &str, blob: &str) -> Option<Vec<u8>> {
        let route = self.blob_route.as_ref()?;
        let plain = |text: &str| {
            !text.is_empty()
                && text.len() <= 128
                && text
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        };
        // Checked before a URL is built: a slash or a dot could retarget the
        // request at another route.
        if !plain(session) || !plain(blob) {
            return None;
        }
        let base = self.rpc_url.strip_suffix("/rpc")?;
        let url = format!(
            "{base}{}",
            route.replace("{session}", session).replace("{blob}", blob)
        );
        let mut response = self
            .http
            .get(&url)
            .header("authorization", format!("Bearer {}", self.token))
            .send()
            .ok()?;
        if !response.status().is_success() {
            return None;
        }
        let bytes = read_bounded(&mut response).ok()?;
        (!bytes.is_empty()).then_some(bytes)
    }

    /// One bounded read of everything past `after_seq`.
    ///
    /// The daemon's `/events` stream has no `Last-Event-ID`, so a reconnect can
    /// only resume by asking for a sequence. `seq > after_seq` is exclusive on
    /// the daemon side, which is what makes this an increment rather than a
    /// re-read.
    pub fn poll_tail(&self, id: &str, after_seq: u64) -> Result<Tail, RemoteError> {
        require_id(id)?;
        let result = self.rpc(
            "session.events",
            json!({
                "session_id": id,
                "after_seq": after_seq,
                "limit": POLL_PAGE,
            }),
        )?;
        let rows = take_events(&result)?;
        let has_more = result
            .get("has_more")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let max_seq = rows.iter().map(|row| row.seq).max().unwrap_or(after_seq);
        Ok(Tail {
            events: tail_events(rows),
            max_seq,
            has_more,
        })
    }

    /// The newest page of the log, for seeding a poll after a full load.
    ///
    /// `session.events` with a `before_seq` past the end returns the tail rather
    /// than the head, which is where a pending card lives.
    pub fn latest_tail(&self, id: &str) -> Result<Tail, RemoteError> {
        require_id(id)?;
        let result = self.rpc(
            "session.events",
            json!({
                "session_id": id,
                "before_seq": u64::MAX,
                "limit": POLL_PAGE,
            }),
        )?;
        let rows = take_events(&result)?;
        let has_more = result
            .get("has_more")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let max_seq = rows.iter().map(|row| row.seq).max().unwrap_or(0);
        Ok(Tail {
            events: tail_events(rows),
            max_seq,
            has_more,
        })
    }

    /// Pending approvals for one session, when the daemon exposes the list.
    ///
    /// A card raised before the newest page is not in that page, so this is what
    /// keeps it from being missed on a fresh open.
    pub fn pending_approvals(&self, id: &str) -> Result<Vec<ApprovalCard>, RemoteError> {
        require_id(id)?;
        let result = self.rpc("approval.list", json!({ "session_id": id }))?;
        let rows = row_list::<Value>(&result, "approvals", "approval list")?;
        Ok(rows
            .iter()
            .filter_map(|row| {
                Some(ApprovalCard {
                    approval_id: string_field(row, "approval_id")?,
                    tool: string_field(row, "tool").unwrap_or_default(),
                    summary: string_field(row, "summary").unwrap_or_default(),
                    risk: string_field(row, "risk").unwrap_or_default(),
                    diff: string_field(row, "diff"),
                    seq: 0,
                })
            })
            .collect())
    }

    /// Answer one approval. `false` means the daemon considered the card stale,
    /// which a caller must not retry blindly.
    pub fn approve(
        &self,
        id: &str,
        approval_id: &str,
        decision: &str,
    ) -> Result<bool, RemoteError> {
        require_id(id)?;
        if approval_id.trim().is_empty() {
            return Err(RemoteError::InvalidArgument("an approval id is required"));
        }
        let decision = match decision {
            "approve" | "deny" | "always" => decision,
            _ => return Err(RemoteError::InvalidArgument("unknown approval decision")),
        };
        let result = self.rpc(
            "approval.respond",
            json!({
                "session_id": id,
                "approval_id": approval_id,
                "decision": decision,
                "scope": "once",
            }),
        )?;
        Ok(result
            .get("accepted")
            .and_then(Value::as_bool)
            .unwrap_or(false))
    }

    /// Answer the model's blocking question. Values are keyed by question id.
    pub fn answer(&self, id: &str, input_id: &str, answers: Value) -> Result<bool, RemoteError> {
        require_id(id)?;
        let result = self.rpc(
            "input.respond",
            json!({
                "session_id": id,
                "input_id": input_id,
                "answers": answers,
            }),
        )?;
        Ok(result
            .get("accepted")
            .and_then(Value::as_bool)
            .unwrap_or(false))
    }

    /// Sessions as `[{id, title}]`, archived ones excluded.
    pub fn list_sessions(&self) -> Result<Vec<Session>, RemoteError> {
        let result = self.rpc("session.list", json!({}))?;
        parse_sessions(&result)
    }

    /// One session's persisted transcript, oldest first.
    pub fn load_session(&self, id: &str) -> Result<Vec<Message>, RemoteError> {
        require_id(id)?;
        // Ask for a tail, not the whole log: an untailed attach of a long thread
        // trips the body cap and the read fails instead of showing the most
        // recent exchange. Tool results live in the log too, so even a bounded
        // tail can be too large; each rejection steps down to a smaller window
        // rather than surfacing a failure the user cannot act on.
        let mut events = Vec::new();
        for tail in ATTACH_TAILS {
            let result = self.rpc("session.attach", json!({ "session_id": id, "tail": tail }));
            match result {
                Ok(result) => {
                    events = take_events(&result)?;
                    break;
                }
                Err(RemoteError::Protocol(CAP_MESSAGE)) => continue,
                Err(error) => return Err(error),
            }
        }
        if events.is_empty() {
            // Every tail was rejected for size, or the thread is empty; one
            // more attempt at the smallest window tells the two apart.
            let result = self.rpc(
                "session.attach",
                json!({ "session_id": id, "tail": *ATTACH_TAILS.last().unwrap_or(&80) }),
            )?;
            events = take_events(&result)?;
        }
        let mut pages = 0;
        while pages < MAX_HISTORY_PAGES {
            let Some(first) = events.first() else {
                break;
            };
            let before = first.seq;
            if before <= 1 {
                break;
            }
            let page = match self.rpc(
                "session.events",
                json!({
                    "session_id": id,
                    "before_seq": before,
                    "limit": HISTORY_PAGE,
                }),
            ) {
                Ok(page) => page,
                // A daemon without paging must not turn a readable transcript
                // into a failed load: keep the tail already in hand.
                Err(_) => break,
            };
            let older = take_events(&page)?;
            if older.is_empty() {
                break;
            }
            pages += 1;
            // Overlap is possible when the daemon pages inclusively; keep each
            // sequence once so a boundary event is not shown twice.
            let floor = events.first().map(|event| event.seq).unwrap_or(0);
            let mut older: Vec<EventRow> = older
                .into_iter()
                .filter(|event| event.seq < floor)
                .collect();
            if older.is_empty() {
                break;
            }
            older.append(&mut events);
            events = older;
        }
        Ok(messages_from(events))
    }

    /// Submit a prompt. The turn runs in the daemon; this returns once the
    /// daemon has accepted it.
    ///
    /// The user's line is persisted by the turn, which starts asynchronously,
    /// so an immediate attach can still miss it. Poll the tail briefly so a
    /// caller that reloads straight after sending sees the prompt it just sent.
    pub fn send_prompt(&self, id: &str, text: &str) -> Result<SubmitOutcome, RemoteError> {
        require_id(id)?;
        if text.trim().is_empty() {
            return Err(RemoteError::InvalidArgument("prompt text is required"));
        }
        let result = self.rpc("prompt.submit", json!({ "session_id": id, "text": text }))?;
        let outcome = SubmitOutcome {
            queued: result
                .get("queued")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            status: session_status(&result),
        };
        self.await_user_message(id, text.trim());
        Ok(outcome)
    }

    /// Cancel the running turn, and drop anything queued behind it.
    ///
    /// `cancelled` is the daemon's own answer: `false` means there was nothing
    /// running, which the UI shows as "already finished" rather than an error.
    pub fn cancel_turn(&self, id: &str) -> Result<bool, RemoteError> {
        require_id(id)?;
        let result = self.rpc("prompt.cancel", json!({ "session_id": id }))?;
        Ok(result
            .get("cancelled")
            .and_then(Value::as_bool)
            .unwrap_or(false))
    }

    /// Create a session. The daemon picks the working directory and mode from
    /// its own defaults; only the name is the caller's.
    pub fn create_session(&self, name: &str) -> Result<Session, RemoteError> {
        let name = name.trim();
        if name.is_empty() {
            return Err(RemoteError::InvalidArgument("a thread name is required"));
        }
        let result = self.rpc("session.create", json!({ "name": name }))?;
        let session = result
            .get("session")
            .ok_or(RemoteError::Protocol("created session"))?;
        parse_session(session).ok_or(RemoteError::Protocol("created session"))
    }

    /// Models a session can be pinned to.
    pub fn models(&self) -> Result<Vec<ModelOption>, RemoteError> {
        let result = self.rpc("model.list", json!({}))?;
        let rows: Vec<ModelRow> = row_list(&result, "models", "model list")?;
        Ok(rows
            .into_iter()
            .filter(|row| !row.id.trim().is_empty())
            .map(|row| ModelOption {
                id: row.id,
                name: row.name,
            })
            .collect())
    }

    /// Pin this session to `model`; an empty string restores the fallback chain.
    pub fn set_model(&self, id: &str, model: &str) -> Result<Session, RemoteError> {
        require_id(id)?;
        let result = self.rpc("session.model", json!({ "session_id": id, "model": model }))?;
        let session = result
            .get("session")
            .ok_or(RemoteError::Protocol("updated session"))?;
        parse_session(session).ok_or(RemoteError::Protocol("updated session"))
    }

    /// Best effort: a turn that is queued behind another still gets its line
    /// written, but a slow daemon must not turn a successful submit into an
    /// error, so the wait is bounded and never reports failure.
    fn await_user_message(&self, id: &str, text: &str) {
        let deadline = std::time::Instant::now() + SEND_VISIBLE_TIMEOUT;
        while std::time::Instant::now() < deadline {
            let Ok(result) = self.rpc("session.attach", json!({ "session_id": id, "tail": 20 }))
            else {
                return;
            };
            let Ok(events) = take_events(&result) else {
                return;
            };
            let seen = events.iter().rev().take(8).any(|event| {
                event.kind == "user_message"
                    && event
                        .payload
                        .get("text")
                        .and_then(Value::as_str)
                        .is_some_and(|seen| seen.trim() == text)
            });
            if seen {
                return;
            }
            std::thread::sleep(SEND_POLL_INTERVAL);
        }
    }

    fn rpc(&self, method: &str, params: Value) -> Result<Value, RemoteError> {
        let body = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": method,
            "params": params,
        })
        .to_string();
        let mut response = self
            .http
            .post(&self.rpc_url)
            .header("content-type", "application/json")
            .header("accept", "application/json")
            .header("authorization", format!("Bearer {}", self.token))
            .body(body)
            .send()
            .map_err(|err| RemoteError::Transport(quiet(err)))?;
        let status = response.status();
        if status.is_redirection() {
            return Err(RemoteError::Status(status.as_u16()));
        }
        let bytes = read_bounded(&mut response)?;
        if !status.is_success() {
            return Err(RemoteError::Status(status.as_u16()));
        }
        let reply: Value =
            serde_json::from_slice(&bytes).map_err(|_| RemoteError::Protocol("not JSON"))?;
        if let Some(error) = reply.get("error") {
            return Err(RemoteError::Rpc {
                code: error
                    .get("code")
                    .map(stringify)
                    .unwrap_or_else(|| "unknown".to_string()),
                message: error
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("no message")
                    .to_string(),
            });
        }
        Ok(reply.get("result").cloned().unwrap_or(Value::Null))
    }
}

/// Trim a transport error so a URL's userinfo can never reach a log line.
fn quiet(err: reqwest::Error) -> String {
    if err.is_timeout() {
        "request timed out".to_string()
    } else if err.is_connect() {
        "connection failed".to_string()
    } else {
        "transport error".to_string()
    }
}

fn read_bounded(response: &mut reqwest::blocking::Response) -> Result<Vec<u8>, RemoteError> {
    let mut buffer = Vec::new();
    response
        .take(MAX_BODY_BYTES as u64 + 1)
        .read_to_end(&mut buffer)
        .map_err(|_| RemoteError::Transport("truncated body".to_string()))?;
    if buffer.len() > MAX_BODY_BYTES {
        return Err(RemoteError::Protocol("body exceeds the read cap"));
    }
    Ok(buffer)
}

fn stringify(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

fn require_id(id: &str) -> Result<(), RemoteError> {
    if id.trim().is_empty() {
        return Err(RemoteError::InvalidArgument("a session id is required"));
    }
    Ok(())
}

#[derive(Deserialize)]
struct SessionRow {
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    model: Option<String>,
}

#[derive(Deserialize)]
struct EventRow {
    #[serde(default)]
    seq: u64,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    payload: Value,
}

fn parse_sessions(result: &Value) -> Result<Vec<Session>, RemoteError> {
    let rows: Vec<SessionRow> = row_list(result, "sessions", "session list")?;
    Ok(rows
        .into_iter()
        // A row without an id cannot be opened; skip it rather than failing the
        // whole list, which is what one malformed entry used to do.
        .filter(|row| !row.id.trim().is_empty())
        .map(|row| Session {
            id: row.id,
            title: row.name,
            status: row.status,
            model: row.model,
        })
        .collect())
}

#[derive(Deserialize)]
struct ModelRow {
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
}

/// The `status` a reply carries, wherever the daemon nested it: `prompt.submit`
/// repeats the session, `session.create`/`session.model` return it directly.
fn session_status(value: &Value) -> Option<String> {
    value
        .get("status")
        .or_else(|| {
            value
                .get("session")
                .and_then(|session| session.get("status"))
        })
        .and_then(Value::as_str)
        .map(str::to_string)
}

fn parse_session(value: &Value) -> Option<Session> {
    let row: SessionRow = serde_json::from_value(value.clone()).ok()?;
    (!row.id.trim().is_empty()).then(|| Session {
        id: row.id,
        title: row.name,
        status: row.status,
        model: row.model,
    })
}

/// Decode an array field, tolerating a missing one and skipping entries that
/// cannot be read instead of discarding the whole page.
fn row_list<T: serde::de::DeserializeOwned>(
    result: &Value,
    field: &str,
    what: &'static str,
) -> Result<Vec<T>, RemoteError> {
    let Some(array) = result.get(field).and_then(Value::as_array) else {
        // A missing list is an empty one; a non-array is a protocol change.
        return match result.get(field) {
            None | Some(Value::Null) => Ok(Vec::new()),
            Some(_) => Err(RemoteError::Protocol(what)),
        };
    };
    Ok(array
        .iter()
        .filter_map(|row| serde_json::from_value(row.clone()).ok())
        .collect())
}

fn take_events(result: &Value) -> Result<Vec<EventRow>, RemoteError> {
    row_list(result, "events", "event log")
}

fn messages_from(rows: Vec<EventRow>) -> Vec<Message> {
    let mut messages = Vec::new();
    for row in rows {
        let role = match row.kind.as_str() {
            "user_message" => "user",
            "assistant_message" => "assistant",
            _ => continue,
        };
        let Some(text) = row.payload.get("text").and_then(Value::as_str) else {
            continue;
        };
        // Whitespace-only chunks are streamed separators, not a message.
        if text.trim().is_empty() {
            continue;
        }
        messages.push(Message {
            role: role.to_string(),
            text: text.to_string(),
            images: crate::media::transcript_images(&row.payload),
        });
    }
    messages
}

/// Narrow a raw page of events to what the UI acts on.
///
/// Messages keep their order; a card carries its own sequence so a later
/// resolution can be matched by id. Unknown kinds are dropped rather than
/// guessed at, so a daemon that grows a new event type cannot corrupt a
/// transcript.
fn tail_events(rows: Vec<EventRow>) -> Vec<TailEvent> {
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        match row.kind.as_str() {
            "user_message" | "assistant_message" => {
                let role = if row.kind == "user_message" {
                    "user"
                } else {
                    "assistant"
                };
                let Some(text) = row.payload.get("text").and_then(Value::as_str) else {
                    continue;
                };
                if text.trim().is_empty() {
                    continue;
                }
                out.push(TailEvent::Message(Message {
                    role: role.to_string(),
                    text: text.to_string(),
                    images: crate::media::transcript_images(&row.payload),
                }));
            }
            "approval_required" => {
                let Some(approval_id) = string_field(&row.payload, "approval_id") else {
                    continue;
                };
                out.push(TailEvent::Approval(ApprovalCard {
                    approval_id,
                    tool: string_field(&row.payload, "tool").unwrap_or_default(),
                    summary: string_field(&row.payload, "summary").unwrap_or_default(),
                    risk: string_field(&row.payload, "risk").unwrap_or_default(),
                    diff: string_field(&row.payload, "diff"),
                    seq: row.seq,
                }));
            }
            "approval_resolved" => {
                let Some(approval_id) = string_field(&row.payload, "approval_id") else {
                    continue;
                };
                out.push(TailEvent::ApprovalResolved {
                    approval_id,
                    decision: string_field(&row.payload, "decision").unwrap_or_default(),
                });
            }
            "input_required" => {
                let Some(input_id) = string_field(&row.payload, "input_id") else {
                    continue;
                };
                let questions = row
                    .payload
                    .get("questions")
                    .and_then(Value::as_array)
                    .map(|array| {
                        array
                            .iter()
                            .map(|question| Question {
                                id: string_field(question, "id").unwrap_or_default(),
                                header: string_field(question, "header").unwrap_or_default(),
                                text: string_field(question, "question").unwrap_or_default(),
                                options: question
                                    .get("options")
                                    .and_then(Value::as_array)
                                    .map(|options| {
                                        options
                                            .iter()
                                            .filter_map(|option| {
                                                string_field(option, "label")
                                                    .map(|label| QuestionOption { label })
                                            })
                                            .collect()
                                    })
                                    .unwrap_or_default(),
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                out.push(TailEvent::Input(InputCard {
                    input_id,
                    questions,
                    seq: row.seq,
                }));
            }
            "input_answered" => {
                if let Some(input_id) = string_field(&row.payload, "input_id") {
                    out.push(TailEvent::InputAnswered { input_id });
                }
            }
            "status_changed" => {
                // `to` is the state now; `from` is history and not shown.
                if let Some(status) = string_field(&row.payload, "to") {
                    out.push(TailEvent::Status { status });
                }
            }
            _ => {}
        }
    }
    out
}

fn string_field(value: &Value, field: &str) -> Option<String> {
    value
        .get(field)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

/// Validate `base_url` and resolve it to the JSON-RPC endpoint.
///
/// HTTPS keeps reqwest's Rustls verification, including the hostname check.
/// Plaintext HTTP is accepted only for an exact loopback host — the local
/// machine or a USB tunnel — so a token cannot cross a network in the clear by
/// accident. Credentials in the URL are rejected outright.
fn rpc_endpoint(base_url: &str) -> Result<String, RemoteError> {
    let url = reqwest::Url::parse(base_url.trim())
        .map_err(|_| RemoteError::InvalidUrl("not an absolute URL"))?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err(RemoteError::InvalidUrl(
            "credentials belong in the token, not the URL",
        ));
    }
    match url.scheme() {
        "https" => {}
        "http" => {
            let host = url.host_str().unwrap_or_default();
            if !is_loopback(host) {
                return Err(RemoteError::InvalidUrl(
                    "plaintext HTTP is only allowed for a loopback host",
                ));
            }
        }
        _ => return Err(RemoteError::InvalidUrl("only http and https are supported")),
    }
    if url.fragment().is_some() {
        return Err(RemoteError::InvalidUrl(
            "a fragment is not part of a base URL",
        ));
    }
    let mut base = url.as_str().trim_end_matches('/').to_string();
    if let Some(index) = base.find(['?', '#']) {
        base.truncate(index);
    }
    Ok(format!("{base}/rpc"))
}

fn is_loopback(host: &str) -> bool {
    // `Url::host_str` keeps the brackets of an IPv6 literal: `[::1]`.
    matches!(host, "127.0.0.1" | "::1" | "[::1]" | "localhost")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;

    /// One canned HTTP exchange over a loopback socket: the test never talks to
    /// a real daemon, and the fake token exists only inside this process.
    fn serve_once(response: &'static str) -> (String, std::thread::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("loopback bind");
        let port = listener.local_addr().expect("addr").port();
        let handle = std::thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept");
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            let mut head = String::new();
            let mut length = 0usize;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).expect("read") == 0 {
                    break;
                }
                if let Some(rest) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = rest.trim().parse().unwrap_or(0);
                }
                head.push_str(&line);
                if line == "\r\n" {
                    break;
                }
            }
            let mut body = vec![0u8; length];
            reader.read_exact(&mut body).expect("body");
            let mut stream = stream;
            stream.write_all(response.as_bytes()).expect("write");
            format!("{head}{}", String::from_utf8_lossy(&body))
        });
        (format!("http://127.0.0.1:{port}"), handle)
    }

    #[test]
    fn plaintext_is_refused_for_anything_but_exact_loopback() {
        for bad in [
            "http://192.168.1.10:7421",
            "http://10.0.0.5",
            "http://example.com",
            "http://127.0.0.1.nip.io",
        ] {
            assert!(
                matches!(rpc_endpoint(bad), Err(RemoteError::InvalidUrl(_))),
                "{bad} must be refused"
            );
        }
        for ok in [
            "http://127.0.0.1:7421",
            "http://localhost:7421",
            "http://[::1]:7421",
        ] {
            let endpoint = rpc_endpoint(ok).expect(ok);
            assert!(endpoint.ends_with("/rpc"), "{endpoint}");
        }
        assert_eq!(
            rpc_endpoint("https://eix.example.com/").expect("https"),
            "https://eix.example.com/rpc"
        );
    }

    /// The three failures a handheld user hits must read differently: an
    /// untrusted certificate, a host that is not there, and a rejected token.
    #[test]
    fn connection_failures_say_what_to_change() {
        let tls = RemoteError::Transport("certificate verify failed".to_string()).to_string();
        assert!(tls.contains("certificate is not trusted"), "{tls}");

        let unreachable = RemoteError::Transport("connection failed".to_string()).to_string();
        assert!(
            unreachable.contains("cannot reach the host"),
            "{unreachable}"
        );
        assert!(
            !unreachable.contains("certificate"),
            "a reachability failure must not blame the certificate: {unreachable}"
        );

        let slow = RemoteError::Transport("request timed out".to_string()).to_string();
        assert!(slow.contains("did not answer in time"), "{slow}");

        let denied = RemoteError::Status(401).to_string();
        assert!(
            denied.contains("401") && denied.contains("token"),
            "{denied}"
        );
        assert!(
            !denied.contains("certificate") && !denied.contains("cannot reach"),
            "a 401 is neither a TLS nor a reachability failure: {denied}"
        );
    }

    #[test]
    fn url_credentials_and_fragments_are_rejected() {
        assert!(matches!(
            rpc_endpoint("https://user:pw@eix.example.com"),
            Err(RemoteError::InvalidUrl(_))
        ));
        assert!(matches!(
            rpc_endpoint("https://eix.example.com/#frag"),
            Err(RemoteError::InvalidUrl(_))
        ));
        // An empty token or id is a caller mistake, not a URL problem: the log
        // line has to say which one, or it sends the reader to the wrong place.
        let blank = match RemoteClient::new("https://eix.example.com", "  ") {
            Ok(_) => panic!("a blank token must not build a client"),
            Err(err) => err,
        };
        assert!(matches!(blank, RemoteError::InvalidArgument(_)));
        assert_eq!(blank.to_string(), "invalid argument: a token is required");
        assert_eq!(
            rpc_endpoint("https://eix.example.com").expect("a valid URL still parses"),
            "https://eix.example.com/rpc"
        );
    }

    #[test]
    fn fixtures_map_the_documented_shapes() {
        let sessions = serde_json::json!({
            "sessions": [
                {"id": "s1", "name": "retry work", "cwd": "/w", "status": "idle"},
                {"id": "s2", "name": "docs"}
            ]
        });
        assert_eq!(
            parse_sessions(&sessions).expect("sessions"),
            vec![
                Session {
                    id: "s1".into(),
                    title: "retry work".into(),
                    // Present on the wire, so it is parsed rather than dropped.
                    status: Some("idle".into()),
                    model: None,
                },
                Session {
                    id: "s2".into(),
                    title: "docs".into(),
                    status: None,
                    model: None,
                }
            ]
        );

        let attach = serde_json::json!({
            "events": [
                {"seq": 1, "kind": "user_message", "payload": {"text": "run the tests"}},
                {"seq": 2, "kind": "tool_call", "payload": {"tool": "exec_command"}},
                {"seq": 3, "kind": "assistant_message", "payload": {"text": "all green"}},
                {"seq": 4, "kind": "assistant_message", "payload": {"text": ""}}
            ]
        });
        assert_eq!(
            messages_from(take_events(&attach).expect("events")),
            vec![
                Message {
                    role: "user".into(),
                    text: "run the tests".into(),
                    images: Vec::new()
                },
                Message {
                    role: "assistant".into(),
                    text: "all green".into(),
                    images: Vec::new()
                }
            ]
        );
    }

    /// Chinese prompt and reply, with the reply encoded as `\u` escapes the way
    /// a JSON encoder is free to write them. Parsed from real wire bytes, not a
    /// `json!` value, so the escape decoding is part of what this covers.
    #[test]
    fn chinese_text_survives_the_wire_verbatim() {
        let wire = r#"{"events":[
            {"seq":1,"kind":"user_message","payload":{"text":"\u5e2e\u6211\u770b\u770b\u8fd9\u4e2a bug"}},
            {"seq":2,"kind":"assistant_message","payload":{"text":"\u4f60\u597d\uff0c\u4e16\u754c"}}
        ]}"#;
        let attach: Value = serde_json::from_str(wire).expect("fixture is JSON");
        let messages = messages_from(take_events(&attach).expect("events"));
        assert_eq!(
            messages,
            vec![
                Message {
                    role: "user".into(),
                    text: "帮我看看这个 bug".into(),
                    images: Vec::new()
                },
                Message {
                    role: "assistant".into(),
                    text: "你好，世界".into(),
                    images: Vec::new()
                }
            ]
        );
    }

    /// A row the client cannot open must not take the rest of the list with it;
    /// one missing `id` used to fail the whole `session.list` decode.
    #[test]
    fn one_malformed_session_row_does_not_drop_the_list() {
        let result = serde_json::json!({
            "sessions": [
                {"name": "no id here"},
                {"id": "s2", "name": "可用"},
                {"id": "s3"}
            ]
        });
        assert_eq!(
            parse_sessions(&result).expect("sessions"),
            vec![
                Session {
                    id: "s2".into(),
                    title: "可用".into(),
                    status: None,
                    model: None,
                },
                Session {
                    id: "s3".into(),
                    title: String::new(),
                    status: None,
                    model: None,
                }
            ]
        );
    }

    /// Each completed round is persisted as its own `assistant_message`, so the
    /// transcript must keep every round, in order, without deduplicating equal
    /// text or swallowing a whitespace-only separator.
    #[test]
    fn streamed_rounds_are_kept_in_order_without_duplicates() {
        let attach = serde_json::json!({
            "events": [
                {"seq": 1, "kind": "assistant_message", "payload": {"text": "第一步完成。"}},
                {"seq": 2, "kind": "assistant_message", "payload": {"text": "   "}},
                {"seq": 3, "kind": "assistant_message", "payload": {"text": "第二步完成。"}}
            ]
        });
        let messages = messages_from(take_events(&attach).expect("events"));
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].text, "第一步完成。");
        assert_eq!(messages[1].text, "第二步完成。");
    }

    #[test]
    fn a_real_exchange_sends_the_bearer_and_parses_the_result() {
        let body = r#"{"jsonrpc":"2.0","id":1,"result":{"sessions":[{"id":"s1","name":"one"}]}}"#;
        let response = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
            body.len()
        );
        let (base, handle) = serve_once(Box::leak(response.into_boxed_str()));
        let client = RemoteClient::new(&base, "fake-token-for-tests").expect("client");
        let sessions = client.list_sessions().expect("list");
        let request = handle.join().expect("server");
        assert_eq!(
            sessions,
            vec![Session {
                id: "s1".into(),
                title: "one".into(),
                status: None,
                model: None,
            }]
        );
        // Header names are matched case-insensitively on the wire, and reqwest
        // writes them lowercased.
        let head = request.to_ascii_lowercase();
        assert!(
            head.contains("authorization: bearer fake-token-for-tests"),
            "{request}"
        );
        assert!(request.contains("\"method\":\"session.list\""), "{request}");
    }

    #[test]
    fn an_rpc_error_surfaces_its_code_without_the_body() {
        let body = r#"{"jsonrpc":"2.0","id":1,"error":{"code":"forbidden","message":"full mode"}}"#;
        let response = format!(
            "HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n{body}",
            body.len()
        );
        let (base, handle) = serve_once(Box::leak(response.into_boxed_str()));
        let client = RemoteClient::new(&base, "fake-token-for-tests").expect("client");
        let error = client.send_prompt("s1", "hi").expect_err("must fail");
        let _ = handle.join();
        assert_eq!(error.to_string(), "eix refused: forbidden: full mode");
    }

    #[test]
    fn a_redirect_is_refused_instead_of_followed() {
        let response = "HTTP/1.1 302 Found\r\nlocation: https://elsewhere.example/rpc\r\ncontent-length: 0\r\n\r\n";
        let (base, handle) = serve_once(response);
        let client = RemoteClient::new(&base, "fake-token-for-tests").expect("client");
        assert!(matches!(
            client.list_sessions(),
            Err(RemoteError::Status(302))
        ));
        let _ = handle.join();
    }
}
