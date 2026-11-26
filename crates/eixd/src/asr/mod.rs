//! Speech-to-text sessions owned by the daemon.
//!
//! Audio arrives in PCM chunks, either as base64 in `asr.pcm` or as the body
//! of `POST /asr/{utterance}/pcm`. Recognition runs in a background task, so a
//! slow engine never blocks the RPC loop, and results are published on the
//! existing event bus as `asr.partial`, `asr.final` and `asr.error`.
//!
//! Two engines share the pipeline:
//!
//! - `local`: an external helper process (`[voice.local] command`) speaking
//!   newline-delimited JSON. Keeping ONNX/whisper out of this binary is what
//!   lets the default build stay free of C++ toolchains.
//! - `cloud`: a WebSocket stream for the providers that document one
//!   (Deepgram, OpenAI realtime), and one HTTPS POST per utterance for a
//!   plain HTTP gateway.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use eix_core::asr::{
    AsrError, AsrErrorKind, AsrEvent, BackendKind, Caps, CloudProvider, PcmFormat, Support,
    VoiceConfig, Word, MAX_UTTERANCE_SECS, SAMPLE_RATE,
};
use eix_core::config::ModelRoute;
use eix_core::ChatMessage;
use eix_core::Notification;
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::process::Command;
use tokio::sync::{broadcast, mpsc, Mutex};
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

use crate::provider::Provider;

/// Audio queued ahead of the engine. 32 chunks of 100 ms covers a hiccup of
/// about three seconds before audio has to be dropped.
const QUEUE: usize = 32;
/// Largest accepted single upload. Larger bodies are rejected before they are
/// buffered, since one utterance is capped at five minutes of 16 kHz PCM.
pub const MAX_CHUNK_BYTES: usize = 1024 * 1024;
/// Hard cap on the audio kept for one utterance.
const MAX_UTTERANCE_BYTES: usize = SAMPLE_RATE as usize * 2 * MAX_UTTERANCE_SECS as usize;

/// Time the provider gets to report the last transcript after the audio end
/// marker. It only starts at `Finish`, so a long dictation is never cut off.
const CLOUD_FINAL_TIMEOUT: Duration = Duration::from_secs(20);
/// Time an upload endpoint gets to answer. It starts at `Finish` and covers
/// five minutes of audio, so it is generous rather than tight.
const CLOUD_UPLOAD_TIMEOUT: Duration = Duration::from_secs(120);
/// Deepgram closes a socket that goes quiet for ten seconds, so a pause in
/// dictation keeps it alive with no audio attached.
const CLOUD_KEEPALIVE: Duration = Duration::from_secs(5);
/// Decode time allowed once the client has said the utterance is over. Model
/// load dominates on short speech, so this is generous; it starts at `Finish`,
/// not at `Start`, so a long dictation is never cut off by it.
const LOCAL_FINAL_TIMEOUT: Duration = Duration::from_secs(30);
/// Slack above the utterance cap, for a helper that stops answering while the
/// speaker is still talking. Only a wedged process can reach it.
const LOCAL_STREAM_SLACK: u64 = 30;

#[derive(Debug, Clone)]
pub struct StartInfo {
    pub utterance_id: String,
    pub format: PcmFormat,
    pub caps: Caps,
    pub backend: BackendKind,
}

struct Handle {
    session_id: Option<String>,
    tx: mpsc::Sender<Cmd>,
    bytes: Arc<AtomicU64>,
    /// Bytes dropped because the engine queue was full. The engine drains it
    /// on its next loop iteration and reports one `asr.overrun`.
    pending_drop: Arc<AtomicU64>,
}

enum Cmd {
    Audio(Vec<u8>),
    Finish,
    Cancel,
}

/// Sessions are keyed by utterance id, not session id: one conversation can
/// hold a new utterance before the previous one's final arrives.
pub struct Manager {
    bus: broadcast::Sender<Notification>,
    sessions: Mutex<HashMap<String, Handle>>,
}

/// Optional second pass over a finished transcript by a chat model.
///
/// Small ASR models mishear identifiers and drop punctuation, so the raw text
/// is sent through the configured chat model before it reaches the client.
/// Every failure keeps the raw transcript: dictation must never lose words to
/// a model that is slow, down, or answers the text instead of cleaning it.
#[derive(Clone)]
pub struct Refiner {
    provider: Arc<Provider>,
    route: ModelRoute,
    timeout: Duration,
    prompt: String,
    vocabulary: Vec<String>,
}

impl Refiner {
    pub fn new(
        provider: Arc<Provider>,
        route: ModelRoute,
        config: &eix_core::asr::RefineConfig,
        vocabulary: &[String],
    ) -> Self {
        Self {
            provider,
            route,
            timeout: Duration::from_millis(u64::from(config.timeout_ms.clamp(500, 60_000))),
            prompt: config.prompt.clone(),
            vocabulary: vocabulary.to_vec(),
        }
    }

    pub(crate) async fn rewrite(&self, text: &str) -> Rewrite {
        let messages = refine_messages(text, &self.prompt, &self.vocabulary);
        let cancel = AtomicBool::new(false);
        let completion = tokio::time::timeout(
            self.timeout,
            self.provider
                .stream_chat(&messages, &self.route, &[], &cancel, |_| {}, |_| {}),
        )
        .await;
        let Ok(Ok(completion)) = completion else {
            return Rewrite::Failed;
        };
        clean_refined(text, &completion.text)
    }
}

/// Outcome of one rewrite pass over a finished transcript.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Rewrite {
    /// The model returned edited text to publish instead of the raw transcript.
    Edited(String),
    /// The model judged the transcript already correct. Not a failure.
    Unchanged,
    /// Timeout, provider error, or output unusable as an edit.
    Failed,
}

fn refine_messages(raw: &str, extra: &str, vocabulary: &[String]) -> Vec<ChatMessage> {
    let mut system = String::from(
        "You edit raw speech-to-text into what the speaker meant to type into a coding agent's input box.\n\
Return only the edited transcript: no explanation, no quotes, no code fences.\n\
\n\
Accuracy:\n\
- Fix misheard words using the surrounding context: identifiers, file paths, CLI flags, product and API names.\n\
- Restore punctuation, capitalisation and spacing. Start a new paragraph only when the topic changes.\n\
- Keep the speaker's language. Never translate.\n\
\n\
Fluency:\n\
- Remove fillers (um, uh, er, like, you know, 嗯, 呃, 那个, 就是) and stutters.\n\
- Drop false starts the speaker abandoned mid-word, and collapse repetitions caused by a pause or by a\n\
  recogniser loop (\"the the config config\") into one copy.\n\
- Join fragments left by a broken train of thought into complete sentences, adding the connectives the\n\
  speaker left out (and, then, but, so), so each point reads as one coherent thought.\n\
\n\
Organisation:\n\
- Group points that belong together, and split unrelated topics into separate paragraphs.\n\
- When the speaker said the qualification before the request, put the main request first and the\n\
  qualification after it. Drop or reword nothing to do so.\n\
- Prefer reordering to rewriting: the speaker's own words are the safest carrier of intent.\n\
\n\
Meaning is fixed:\n\
- Do not answer questions, add facts, drop requests, weaken instructions, or invent detail.\n\
- Do not summarise: every distinct request and constraint must survive. Stay close to the original length.\n\
- When a word is ambiguous and the context does not resolve it, keep what the speaker said.\n\
- If nothing needs fixing, return the text unchanged.",
    );
    if !extra.trim().is_empty() {
        system.push_str("\n\nAdditional instructions:\n");
        system.push_str(extra.trim());
    }
    // A model that "corrects" an identifier into a dictionary word is the one
    // failure mode the rules above cannot prevent, so name the exceptions.
    let vocabulary: Vec<&str> = vocabulary
        .iter()
        .map(|word| word.trim())
        .filter(|word| !word.is_empty())
        .collect();
    if !vocabulary.is_empty() {
        system.push_str("\n\nSpell these exactly as written; they are names, not typos:\n");
        for word in vocabulary {
            system.push_str("- ");
            system.push_str(word);
            system.push('\n');
        }
    }
    vec![ChatMessage::system(system), ChatMessage::user(raw)]
}

/// Accept a rewrite only when it plausibly is one: output that is empty, long
/// enough to be a model replying to the transcript, or short enough to be a
/// summary of it is a failure, and unchanged text is a pass with no edit.
fn clean_refined(raw: &str, output: &str) -> Rewrite {
    let mut text = output.trim();
    if let Some(rest) = text.strip_prefix("```") {
        // Drop an optional language tag and the closing fence.
        let rest = rest.split_once('\n').map(|(_, body)| body).unwrap_or(rest);
        text = rest.trim_end_matches("```").trim();
    }
    let text = text.trim().trim_matches('"').trim();
    let raw_len = raw.trim().chars().count();
    let edited_len = text.chars().count();
    if text.is_empty() {
        return Rewrite::Failed;
    }
    if text == raw.trim() {
        return Rewrite::Unchanged;
    }
    if edited_len > raw_len * 3 + 120 {
        return Rewrite::Failed;
    }
    // Tidying invites summarising, so a rewrite that keeps under a quarter of a
    // long transcript is treated as a summary and rejected. Short inputs are
    // exempt: a stutter-heavy fragment can legitimately shrink that far.
    if raw_len >= 80 && edited_len * 4 < raw_len {
        return Rewrite::Failed;
    }
    Rewrite::Edited(text.to_string())
}

/// Publish a transcript at once, then publish the rewrite as a second final.
///
/// The raw text used to wait for the chat model, which made a finished
/// utterance sit silent for as long as the model took (up to `timeout_ms`).
/// Now the engine's own output is inserted immediately and the cleaned text
/// follows as `refined: true`, which tells the client to replace what it
/// inserted rather than append to it.
async fn publish(
    emitter: &Emitter,
    seq: u64,
    text: String,
    words: Vec<Word>,
    degraded: bool,
    refiner: Option<&Refiner>,
) {
    emitter.final_(seq, text.clone(), words, false, degraded, false);
    let Some(refiner) = refiner.filter(|_| !text.trim().is_empty()) else {
        return;
    };
    match refiner.rewrite(&text).await {
        Rewrite::Edited(edited) => {
            emitter.final_(seq + 1, edited, Vec::new(), false, false, true);
        }
        Rewrite::Unchanged => {}
        Rewrite::Failed => {
            // Nothing changes on screen, but the flag still says the second
            // pass failed, which the single-final version expressed as
            // `degraded`.
            emitter.final_(seq + 1, text, Vec::new(), false, true, true);
        }
    }
}

impl Manager {
    pub fn new(bus: broadcast::Sender<Notification>) -> Self {
        Self {
            bus,
            sessions: Mutex::new(HashMap::new()),
        }
    }

    /// Open a new utterance. `api_key` is only read for the cloud backend.
    pub async fn start(
        &self,
        config: &VoiceConfig,
        session_id: Option<String>,
        api_key: Option<String>,
        refiner: Option<Refiner>,
    ) -> Result<StartInfo, AsrError> {
        config.validate()?;
        let caps = caps_for(config);
        let emitter = Emitter {
            bus: self.bus.clone(),
            utterance_id: String::new(),
            session_id: session_id.clone(),
        };
        let engine = match config.backend {
            BackendKind::Cloud => Engine::Cloud(CloudConfig::from_voice(config, api_key)?),
            BackendKind::Local => Engine::Local(LocalConfig::from_voice(config)?),
        };

        let (tx, rx) = mpsc::channel(QUEUE);
        let bytes = Arc::new(AtomicU64::new(0));
        let pending_drop = Arc::new(AtomicU64::new(0));
        let utterance_id = uuid::Uuid::new_v4().to_string();
        let emitter = Emitter {
            utterance_id: utterance_id.clone(),
            ..emitter
        };
        let drops = Arc::clone(&pending_drop);
        tokio::spawn(async move {
            drive(engine, rx, emitter, caps, drops, refiner).await;
        });
        self.sessions.lock().await.insert(
            utterance_id.clone(),
            Handle {
                session_id,
                tx,
                bytes,
                pending_drop,
            },
        );
        Ok(StartInfo {
            utterance_id,
            format: PcmFormat::CANONICAL,
            caps,
            backend: config.backend,
        })
    }

    /// Queue one PCM chunk. Returns the utterance's total size afterwards.
    pub async fn push(&self, utterance_id: &str, pcm: Vec<u8>) -> Result<u64, AsrError> {
        if pcm.is_empty() {
            return Err(AsrError::format("audio chunk is empty"));
        }
        if pcm.len() > MAX_CHUNK_BYTES {
            return Err(AsrError::format(format!(
                "audio chunk exceeds {MAX_CHUNK_BYTES} bytes"
            )));
        }
        if !pcm.len().is_multiple_of(2) {
            return Err(AsrError::format(
                "PCM16 audio must contain an even number of bytes",
            ));
        }
        let (tx, bytes, pending_drop, total) = {
            let sessions = self.sessions.lock().await;
            let handle = sessions
                .get(utterance_id)
                .ok_or_else(|| AsrError::new(AsrErrorKind::Internal, "unknown utterance"))?;
            let total = handle.bytes.load(Ordering::Relaxed) + pcm.len() as u64;
            (
                handle.tx.clone(),
                Arc::clone(&handle.bytes),
                Arc::clone(&handle.pending_drop),
                total,
            )
        };
        if total as usize > MAX_UTTERANCE_BYTES {
            let _ = tx.send(Cmd::Finish).await;
            return Err(AsrError::new(
                AsrErrorKind::Format,
                format!("utterance exceeds {MAX_UTTERANCE_SECS} seconds"),
            ));
        }
        bytes.fetch_add(pcm.len() as u64, Ordering::Relaxed);
        // A full queue means the engine is behind. Dropping the chunk keeps
        // the socket reader responsive; the UI is told audio was lost.
        match tx.try_send(Cmd::Audio(pcm)) {
            Ok(()) => Ok(total),
            Err(mpsc::error::TrySendError::Full(chunk)) => {
                let dropped = match &chunk {
                    Cmd::Audio(pcm) => pcm.len(),
                    _ => 0,
                };
                pending_drop.fetch_add(dropped as u64, Ordering::Relaxed);
                Ok(total)
            }
            Err(mpsc::error::TrySendError::Closed(_)) => Err(AsrError::new(
                AsrErrorKind::Internal,
                "utterance already finished",
            )),
        }
    }

    pub async fn finish(&self, utterance_id: &str) -> Result<(), AsrError> {
        let tx = self.sender(utterance_id).await?;
        tx.send(Cmd::Finish)
            .await
            .map_err(|_| AsrError::new(AsrErrorKind::Internal, "utterance already finished"))
    }

    pub async fn cancel(&self, utterance_id: &str) -> Result<(), AsrError> {
        let tx = self.sender(utterance_id).await?;
        let _ = tx.send(Cmd::Cancel).await;
        Ok(())
    }

    /// Drop every utterance of a session, used when the session is deleted or
    /// the client disappears mid-sentence.
    pub async fn cancel_session(&self, session_id: &str) {
        let handles: Vec<mpsc::Sender<Cmd>> = {
            let sessions = self.sessions.lock().await;
            sessions
                .values()
                .filter(|handle| handle.session_id.as_deref() == Some(session_id))
                .map(|handle| handle.tx.clone())
                .collect()
        };
        for tx in handles {
            let _ = tx.send(Cmd::Cancel).await;
        }
    }

    pub async fn status(&self, utterance_id: &str) -> Option<Value> {
        let sessions = self.sessions.lock().await;
        sessions.get(utterance_id).map(|handle| {
            json!({
                "utterance_id": utterance_id,
                "session_id": handle.session_id,
                "bytes": handle.bytes.load(Ordering::Relaxed),
            })
        })
    }

    async fn sender(&self, utterance_id: &str) -> Result<mpsc::Sender<Cmd>, AsrError> {
        self.sessions
            .lock()
            .await
            .get(utterance_id)
            .map(|handle| handle.tx.clone())
            .ok_or_else(|| AsrError::new(AsrErrorKind::Internal, "unknown utterance"))
    }
}

fn caps_for(config: &VoiceConfig) -> Caps {
    match config.backend {
        BackendKind::Local => Caps {
            partials: true,
            stable_prefix: true,
            word_timestamps: false,
            punctuation: true,
            diarization: Support::No,
            max_stream_secs: None,
        },
        BackendKind::Cloud => Caps {
            // A socket provider sends hypotheses while the speaker is still
            // talking; an upload provider only answers once the audio ended.
            partials: config.cloud.provider.streams(),
            stable_prefix: config.cloud.provider.streams(),
            // Only Deepgram reports word timings on the streaming socket.
            word_timestamps: config.cloud.provider == CloudProvider::Deepgram,
            punctuation: true,
            // `Word` has no speaker field and `Final::speaker` is always
            // `None`, so claiming diarization here would be a promise the
            // pipeline cannot keep.
            diarization: Support::No,
            max_stream_secs: None,
        },
    }
}

#[derive(Clone)]
struct Emitter {
    bus: broadcast::Sender<Notification>,
    utterance_id: String,
    session_id: Option<String>,
}

impl Emitter {
    fn send(&self, method: &str, mut params: Value) {
        params["utterance_id"] = json!(self.utterance_id);
        if let Some(session_id) = &self.session_id {
            params["session_id"] = json!(session_id);
        }
        let _ = self.bus.send(Notification::from_value(method, params));
    }

    fn partial(&self, seq: u64, text: String, stable_len: usize) {
        self.send(
            "asr.partial",
            json!({ "seq": seq, "text": text, "stable_len": stable_len }),
        );
    }

    fn final_(
        &self,
        seq: u64,
        text: String,
        words: Vec<Word>,
        interim: bool,
        degraded: bool,
        refined: bool,
    ) {
        self.send(
            "asr.final",
            serde_json::to_value(AsrEvent::Final {
                seq,
                text,
                words,
                speaker: None,
                degraded,
                interim,
                refined,
            })
            .unwrap_or(Value::Null),
        );
    }

    fn error(&self, seq: u64, err: AsrError) {
        let retryable = err.retryable();
        self.send(
            "asr.error",
            serde_json::to_value(AsrEvent::Error {
                seq,
                kind: err.kind,
                message: err.message,
                retryable,
            })
            .unwrap_or(Value::Null),
        );
    }

    fn overrun(&self, seq: u64, dropped_bytes: usize) {
        self.send(
            "asr.overrun",
            json!({ "seq": seq, "dropped_ms": bytes_to_ms(dropped_bytes) }),
        );
    }
}

fn bytes_to_ms(bytes: usize) -> u32 {
    (bytes as u64 * 1000 / (SAMPLE_RATE as u64 * 2)) as u32
}

enum Engine {
    Local(LocalConfig),
    Cloud(CloudConfig),
}

struct LocalConfig {
    command: std::path::PathBuf,
    args: Vec<String>,
}

impl LocalConfig {
    fn from_voice(config: &VoiceConfig) -> Result<Self, AsrError> {
        let command = match config.local.command.clone() {
            Some(command) => command,
            None => discover_helper()?,
        };
        if !command.exists() {
            return Err(AsrError::unavailable(format!(
                "local asr helper {} does not exist",
                command.display()
            )));
        }
        let mut args = config.local.args.clone();
        let engine = if config.local.engine.trim().is_empty() {
            auto_engine(config.local.model_dir.as_deref())
        } else {
            config.local.engine.trim()
        };
        if args.is_empty() {
            args.push("--engine".into());
            args.push(engine.to_string());
        }
        // Independent of `--engine`: a model is useful with or without it, and
        // silently dropping it would leave the engine without a model file.
        if !args.iter().any(|arg| arg == "--model") {
            let model = config.local.model_dir.clone().or_else(|| match engine {
                "sherpa" | "sherpa-onnx" => sense_voice_model(),
                _ => discover_model(),
            });
            if let Some(model) = model {
                args.push("--model".into());
                args.push(model.display().to_string());
            }
        }
        if !config.language.trim().is_empty() {
            args.push("--language".into());
            args.push(config.language.trim().to_string());
        }
        if config.local.threads > 0 {
            args.push("--threads".into());
            args.push(config.local.threads.to_string());
        }
        // Decoder bias is the only way a batch model learns a name it never saw
        // in training. `args` wins when the user already passed one.
        if !args.iter().any(|arg| arg == "--hotwords") {
            let hotwords: Vec<&str> = config
                .vocabulary
                .iter()
                .map(|word| word.trim())
                .filter(|word| !word.is_empty())
                .collect();
            if !hotwords.is_empty() {
                args.push("--hotwords".into());
                args.push(hotwords.join(","));
            }
        }
        Ok(Self { command, args })
    }
}

/// The engine to use when `[voice.local] engine` is unset.
///
/// The configured model wins: an ONNX file is a sherpa model, and handing it to
/// whisper fails with `invalid model data (bad magic)` only after the model was
/// loaded, which reads like a broken download rather than a wrong engine.
/// Otherwise SenseVoice when it is installed, because it is far better on
/// Chinese than a whisper model small enough to dictate with.
fn auto_engine(model: Option<&std::path::Path>) -> &'static str {
    let onnx = model.is_some_and(|path| path.extension().is_some_and(|ext| ext == "onnx"));
    if onnx || sense_voice_model().is_some() {
        "sherpa"
    } else {
        "whisper"
    }
}

/// Locate the local helper the way a shipped install lays it out: `PATH` first
/// (covers `cargo install` and distro packages), then next to the daemon (a
/// build tree), then the per-user bin directory.
fn discover_helper() -> Result<std::path::PathBuf, AsrError> {
    let mut candidates: Vec<std::path::PathBuf> = Vec::new();
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            candidates.push(dir.join("eix-asr"));
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("eix-asr"));
        }
    }
    if let Some(home) = std::env::var_os("HOME") {
        candidates.push(std::path::PathBuf::from(home).join(".local/bin/eix-asr"));
    }
    candidates
        .into_iter()
        .find(|candidate| candidate.is_file())
        .ok_or_else(|| {
            AsrError::unavailable(
                "no eix-asr helper found: build it with `cargo build -p eix-asr` \
                 and put it on PATH, or set [voice.local] command",
            )
        })
}

/// Best installed model when none is configured: the largest `ggml-*.bin` in
/// `<data-dir>/models`. Larger whisper models are more accurate, so "largest"
/// is the right guess without asking the user to name one.
fn discover_model() -> Option<std::path::PathBuf> {
    let dir = eix_core::config::data_dir().join("models");
    let mut best: Option<(u64, std::path::PathBuf)> = None;
    for entry in std::fs::read_dir(dir).ok()? {
        let entry = entry.ok()?;
        let path = entry.path();
        if path.extension().is_some_and(|ext| ext == "bin") {
            let size = entry.metadata().ok().map(|meta| meta.len()).unwrap_or(0);
            if best.as_ref().is_none_or(|(largest, _)| size > *largest) {
                best = Some((size, path));
            }
        }
    }
    best.map(|(_, path)| path)
}

/// The SenseVoice model, if one is installed. Its `tokens.txt` sits next to it,
/// which is the layout the published archive uses.
///
/// A truncated download leaves a file that exists but cannot load, so require
/// a plausible size and the vocabulary beside it. Missing either means "not
/// installed" and the engine falls back to whisper instead of failing at the
/// first utterance.
fn sense_voice_model() -> Option<std::path::PathBuf> {
    let dir = eix_core::config::data_dir().join("models/sense-voice");
    const MIN_BYTES: u64 = 10 * 1024 * 1024;
    if !dir.join("tokens.txt").is_file() {
        return None;
    }
    for name in ["model.int8.onnx", "model.onnx"] {
        let path = dir.join(name);
        if path
            .metadata()
            .is_ok_and(|meta| meta.is_file() && meta.len() >= MIN_BYTES)
        {
            return Some(path);
        }
    }
    None
}

struct CloudConfig {
    url: String,
    api_key: String,
    provider: CloudProvider,
    /// Model id sent in the provider query and in the session update.
    model: String,
    /// Language hint; a socket provider carries it in the query, an upload
    /// provider in the form, so both need it after the URL is built.
    language: String,
}

impl CloudConfig {
    /// Deepgram expects `Token <key>`; OpenAI-style gateways expect `Bearer`.
    fn authorization(&self) -> String {
        if self.provider == CloudProvider::Deepgram {
            format!("Token {}", self.api_key)
        } else {
            format!("Bearer {}", self.api_key)
        }
    }

    fn from_voice(config: &VoiceConfig, api_key: Option<String>) -> Result<Self, AsrError> {
        let provider = config.cloud.provider;
        let api_key = api_key
            .map(|key| key.trim().to_string())
            .filter(|key| !key.is_empty())
            .ok_or_else(|| {
                let slot = config
                    .cloud
                    .credential
                    .clone()
                    .unwrap_or_else(|| provider.credential_key().to_string());
                AsrError::unavailable(format!(
                    "no API key for {slot}; run `eix auth login {slot}`"
                ))
            })?;
        let mut url = config
            .cloud
            .endpoint
            .clone()
            .filter(|url| !url.trim().is_empty())
            .unwrap_or_else(|| provider.default_endpoint().to_string());
        if url.is_empty() {
            return Err(AsrError::unavailable(
                "cloud backend needs [voice.cloud] endpoint",
            ));
        }
        // The listen endpoint is a WebSocket; audio is framed by whichever
        // provider protocol sits on it, so the scheme is kept as configured.
        let model = {
            let configured = config.cloud.model.trim();
            if configured.is_empty() {
                match provider {
                    CloudProvider::Deepgram => "nova-3",
                    CloudProvider::OpenAi | CloudProvider::Transcribe => "gpt-4o-transcribe",
                    CloudProvider::Custom => "",
                }
                .to_string()
            } else {
                configured.to_string()
            }
        };
        // An upload endpoint takes its parameters in the form, so the URL is
        // left exactly as configured.
        if provider.streams() {
            // Ask for the canonical PCM layout explicitly; the endpoint
            // otherwise assumes 8 kHz mu-law for telephony clients.
            url.push(if url.contains('?') { '&' } else { '?' });
            if provider == CloudProvider::OpenAi {
                url.push_str("intent=transcription&");
            } else {
                url.push_str(&format!(
                    "encoding=linear16&sample_rate={SAMPLE_RATE}&channels=1&punctuate=true&"
                ));
            }
            if !model.is_empty() {
                url.push_str("model=");
                url.push_str(&url_encode(&model));
                url.push('&');
            }
            // OpenAI carries the language inside the session update, not the
            // query.
            if provider != CloudProvider::OpenAi && !config.language.trim().is_empty() {
                url.push_str("language=");
                url.push_str(&url_encode(config.language.trim()));
                url.push('&');
            }
            while url.ends_with('&') {
                url.pop();
            }
        }
        Ok(Self {
            url,
            api_key,
            provider,
            model,
            language: config.language.trim().to_string(),
        })
    }
}

/// Consume the command queue until the utterance finishes or is cancelled.
async fn drive(
    engine: Engine,
    rx: mpsc::Receiver<Cmd>,
    emitter: Emitter,
    caps: Caps,
    drops: Arc<AtomicU64>,
    refiner: Option<Refiner>,
) {
    match engine {
        Engine::Local(config) => run_local(config, rx, emitter, caps, drops, refiner).await,
        Engine::Cloud(config) => run_cloud(config, rx, emitter, drops, refiner).await,
    }
}

/// Bytes lost to a full queue since the last call.
fn take_dropped(drops: &AtomicU64) -> usize {
    drops.swap(0, Ordering::Relaxed) as usize
}

/// What the helper reader is waiting on: its next protocol line, or the writer
/// reporting that the client stopped the utterance.
enum Next {
    Line(std::io::Result<Option<String>>),
    InputClosed(Option<bool>),
}

/// Helper protocol: the child reads raw PCM16 LE mono 16 kHz on stdin and
/// writes one JSON object per line on stdout:
///
/// ```text
/// {"type":"partial","text":"hel","stable_len":0}
/// {"type":"final","text":"hello","words":[]}
/// {"type":"error","kind":"unavailable","message":"no model"}
/// ```
async fn run_local(
    config: LocalConfig,
    mut rx: mpsc::Receiver<Cmd>,
    emitter: Emitter,
    _caps: Caps,
    drops: Arc<AtomicU64>,
    refiner: Option<Refiner>,
) {
    let mut child = match Command::new(&config.command)
        .args(&config.args)
        .arg("--protocol")
        .arg("eix-asr/1")
        .arg("--rate")
        .arg(SAMPLE_RATE.to_string())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
    {
        Ok(child) => child,
        Err(err) => {
            emitter.error(
                0,
                AsrError::unavailable(format!("cannot start {}: {err}", config.command.display())),
            );
            return;
        }
    };
    let Some(mut stdin) = child.stdin.take() else {
        emitter.error(
            0,
            AsrError::new(AsrErrorKind::Internal, "helper has no stdin"),
        );
        return;
    };
    let Some(stdout) = child.stdout.take() else {
        emitter.error(
            0,
            AsrError::new(AsrErrorKind::Internal, "helper has no stdout"),
        );
        return;
    };
    // Speech is written from a separate task so a helper that is slow to
    // consume stdin cannot starve the reader that publishes partials. The
    // writer reports why it stopped: `true` means the client cancelled, which
    // still owes the UI an interim final.
    let (done_tx, mut done_rx) = mpsc::channel::<bool>(1);
    let writer = tokio::spawn(async move {
        let mut cancelled = false;
        while let Some(command) = rx.recv().await {
            match command {
                Cmd::Audio(pcm) => {
                    if stdin.write_all(&pcm).await.is_err() {
                        break;
                    }
                }
                Cmd::Finish => break,
                Cmd::Cancel => {
                    cancelled = true;
                    break;
                }
            }
        }
        let _ = stdin.shutdown().await;
        drop(stdin);
        let _ = done_tx.send(cancelled).await;
    });

    let mut lines = BufReader::new(stdout).lines();
    let mut seq = 0;
    // A helper that never answers while the speaker is talking can only be
    // wedged, so the live phase gets the utterance cap plus slack. The decode
    // deadline starts when the client says the utterance is over, not at
    // `Start`: a batch engine prints nothing until then, and starting the clock
    // early cut every dictation longer than 30 seconds off mid-sentence.
    let live_deadline =
        tokio::time::Instant::now() + Duration::from_secs(u64::from(MAX_UTTERANCE_SECS));
    let live_deadline = live_deadline + Duration::from_secs(LOCAL_STREAM_SLACK);
    let mut decode_deadline: Option<tokio::time::Instant> = None;
    let mut input_closed = false;
    let mut cancelled = false;
    let mut finished = false;
    loop {
        let deadline = decode_deadline.unwrap_or(live_deadline);
        let next = tokio::time::timeout_at(deadline, async {
            tokio::select! {
                line = lines.next_line() => Next::Line(line),
                reason = done_rx.recv(), if !input_closed => Next::InputClosed(reason),
            }
        })
        .await;
        let line = match next {
            // `finish` is in: the helper has until `LOCAL_FINAL_TIMEOUT` to
            // decode, which is what the old deadline measured from `start`.
            Err(_) => {
                let message = if decode_deadline.is_some() {
                    "local helper timed out while decoding"
                } else {
                    "local helper stopped answering"
                };
                emitter.error(seq + 1, AsrError::new(AsrErrorKind::Transport, message));
                break;
            }
            Ok(Next::InputClosed(reason)) => {
                input_closed = true;
                cancelled = reason.unwrap_or(false);
                decode_deadline = Some(tokio::time::Instant::now() + LOCAL_FINAL_TIMEOUT);
                continue;
            }
            Ok(Next::Line(Ok(Some(line)))) => line,
            Ok(Next::Line(Ok(None))) | Ok(Next::Line(Err(_))) => break,
        };
        let Ok(value) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        match value["type"].as_str().unwrap_or_default() {
            "partial" => {
                let text = value["text"].as_str().unwrap_or_default().to_string();
                let stable = value["stable_len"].as_u64().unwrap_or(0) as usize;
                if text.is_empty() {
                    continue;
                }
                seq += 1;
                // Clamp to a char boundary: a helper may count UTF-8 bytes, and the
                // client slices text[..stable_len].
                let stable = stable.min(text.len());
                let stable = (0..=stable)
                    .rev()
                    .find(|i| text.is_char_boundary(*i))
                    .unwrap_or(0);
                emitter.partial(seq, text, stable);
                let dropped = take_dropped(&drops);
                if dropped > 0 {
                    seq += 1;
                    emitter.overrun(seq, dropped);
                }
            }
            "final" => {
                let text = value["text"].as_str().unwrap_or_default().to_string();
                let words = serde_json::from_value(value["words"].clone()).unwrap_or_default();
                let degraded = value["degraded"].as_bool().unwrap_or(false);
                seq += 1;
                publish(&emitter, seq, text, words, degraded, refiner.as_ref()).await;
                finished = true;
                break;
            }
            "error" => {
                let kind =
                    serde_json::from_value(value["kind"].clone()).unwrap_or(AsrErrorKind::Internal);
                let message = value["message"]
                    .as_str()
                    .unwrap_or("local helper failed")
                    .to_string();
                seq += 1;
                emitter.error(seq, AsrError::new(kind, message));
                break;
            }
            _ => {}
        }
    }
    // Cancelled before the helper produced anything: the UI still wants an
    // interim final so it stops waiting for a transcript that will not come.
    if cancelled && !finished {
        seq += 1;
        emitter.final_(seq, String::new(), Vec::new(), true, false, false);
    }
    if finished {
        let _ = child.wait().await;
    } else {
        let _ = child.kill().await;
    }
    let _ = done_rx.recv().await;
    writer.abort();
}

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// How one streaming utterance ended.
enum Outcome {
    Final { text: String, words: Vec<Word> },
    Cancelled { text: String },
}

/// What one provider message changed, if anything.
#[derive(Debug)]
enum Update {
    Ignore,
    Partial {
        text: String,
        stable: usize,
    },
    /// The provider will not add more text to this utterance.
    Done,
}

async fn run_cloud(
    config: CloudConfig,
    mut rx: mpsc::Receiver<Cmd>,
    emitter: Emitter,
    drops: Arc<AtomicU64>,
    refiner: Option<Refiner>,
) {
    let mut seq = 0;
    let outcome = if config.provider.streams() {
        transcribe_stream(&config, &mut rx, &emitter, &drops, &mut seq).await
    } else {
        transcribe_upload(&config, &mut rx, &emitter, &drops, &mut seq).await
    };
    match outcome {
        Ok(Outcome::Final { text, words }) => {
            seq += 1;
            publish(&emitter, seq, text, words, false, refiner.as_ref()).await;
        }
        // A cancelled utterance still owes the client a closing event, with any
        // hypothesis heard so far so the words are not lost.
        Ok(Outcome::Cancelled { text }) => {
            seq += 1;
            emitter.final_(seq, text, Vec::new(), true, false, false);
        }
        Err(err) => {
            seq += 1;
            emitter.error(seq, err);
        }
    }
}

/// Open the provider stream, forward audio as it arrives, and publish each
/// hypothesis. Returns the final transcript, or the last hypothesis on cancel.
async fn transcribe_stream(
    config: &CloudConfig,
    rx: &mut mpsc::Receiver<Cmd>,
    emitter: &Emitter,
    drops: &AtomicU64,
    seq: &mut u64,
) -> Result<Outcome, AsrError> {
    let (mut sink, mut stream) = connect(config).await?;
    if config.provider != CloudProvider::Deepgram {
        send_json(&mut sink, &session_update(config)).await?;
    }
    let mut committed = String::new();
    let mut interim = String::new();
    let mut words: Vec<Word> = Vec::new();
    let mut keepalive = tokio::time::interval(CLOUD_KEEPALIVE);
    keepalive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // `None` means the speaker is still talking: no deadline applies yet.
    let mut deadline: Option<tokio::time::Instant> = None;
    let far = tokio::time::Instant::now() + Duration::from_secs(3600);
    loop {
        tokio::select! {
            command = rx.recv() => match command {
                Some(Cmd::Audio(pcm)) => {
                    send_audio(&mut sink, config.provider, pcm).await?;
                    let dropped = take_dropped(drops);
                    if dropped > 0 {
                        *seq += 1;
                        emitter.overrun(*seq, dropped);
                    }
                }
                Some(Cmd::Cancel) => {
                    let _ = sink.send(WsMessage::Close(None)).await;
                    return Ok(Outcome::Cancelled {
                        text: join_transcript(&committed, &interim),
                    });
                }
                // `Finish`, or the client disappeared: no more audio is coming.
                Some(Cmd::Finish) | None => {
                    end_audio(&mut sink, config.provider).await?;
                    deadline = Some(tokio::time::Instant::now() + CLOUD_FINAL_TIMEOUT);
                }
            },
            message = stream.next() => {
                let Some(message) = message else { break };
                let message = message.map_err(|err| {
                    AsrError::new(AsrErrorKind::Transport, format!("cloud stream failed: {err}"))
                })?;
                let WsMessage::Text(text) = message else { continue };
                let Ok(value) = serde_json::from_str::<Value>(text.as_str()) else { continue };
                match absorb(config.provider, &value, &mut committed, &mut interim, &mut words)? {
                    Update::Ignore => {}
                    // Before `Finish` a provider may report a segment boundary;
                    // that only ends the utterance once the audio has ended.
                    Update::Done => {
                        if deadline.is_some() {
                            break;
                        }
                    }
                    Update::Partial { text, stable } => {
                        if text.trim().is_empty() {
                            continue;
                        }
                        *seq += 1;
                        emitter.partial(*seq, text, stable);
                    }
                }
            }
            _ = tokio::time::sleep_until(deadline.unwrap_or(far)), if deadline.is_some() => {
                return Err(AsrError::new(
                    AsrErrorKind::Transport,
                    "cloud stream timed out after the audio ended",
                ));
            }
            _ = keepalive.tick() => {
                if config.provider == CloudProvider::Deepgram && deadline.is_none() {
                    send_json(&mut sink, &json!({ "type": "KeepAlive" })).await?;
                }
            }
        }
    }
    Ok(Outcome::Final {
        text: join_transcript(&committed, &interim).trim().to_string(),
        words,
    })
}

/// Wrap canonical PCM in a WAV container. Upload endpoints sniff the container
/// rather than trusting a MIME type, and each of them accepts WAV.
fn wav_bytes(pcm: &[u8]) -> Vec<u8> {
    let data_len = pcm.len() as u32;
    let mut out = Vec::with_capacity(pcm.len() + 44);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&SAMPLE_RATE.to_le_bytes());
    out.extend_from_slice(&(SAMPLE_RATE * 2).to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    out.extend_from_slice(pcm);
    out
}

/// Buffer the whole utterance, then upload it in one request. This is what a
/// provider without a listening socket offers: nothing can be published before
/// the speaker stops, which is why `caps_for` reports no partials.
async fn transcribe_upload(
    config: &CloudConfig,
    rx: &mut mpsc::Receiver<Cmd>,
    emitter: &Emitter,
    drops: &AtomicU64,
    seq: &mut u64,
) -> Result<Outcome, AsrError> {
    let mut audio: Vec<u8> = Vec::new();
    let mut cancelled = false;
    loop {
        match rx.recv().await {
            Some(Cmd::Audio(pcm)) => {
                audio.extend_from_slice(&pcm);
                let dropped = take_dropped(drops);
                if dropped > 0 {
                    *seq += 1;
                    emitter.overrun(*seq, dropped);
                }
            }
            Some(Cmd::Cancel) => {
                cancelled = true;
                break;
            }
            // `Finish`, or the client disappeared: no more audio is coming.
            Some(Cmd::Finish) | None => break,
        }
    }
    if cancelled {
        return Ok(Outcome::Cancelled {
            text: String::new(),
        });
    }
    if audio.is_empty() {
        return Err(AsrError::format("no audio was captured"));
    }
    let part = reqwest::multipart::Part::bytes(wav_bytes(&audio))
        .file_name("audio.wav")
        .mime_str("audio/wav")
        .map_err(|err| AsrError::new(AsrErrorKind::Internal, err.to_string()))?;
    let mut form = reqwest::multipart::Form::new().part("file", part);
    if !config.model.is_empty() {
        form = form.text("model", config.model.clone());
    }
    if !config.language.is_empty() {
        form = form.text("language", config.language.clone());
    }
    let client = reqwest::Client::builder()
        .timeout(CLOUD_UPLOAD_TIMEOUT)
        .build()
        .map_err(|err| AsrError::new(AsrErrorKind::Internal, err.to_string()))?;
    let response = client
        .post(&config.url)
        .header("Authorization", config.authorization())
        .multipart(form)
        .send()
        .await
        .map_err(|err| {
            AsrError::new(
                AsrErrorKind::Transport,
                format!("transcription upload failed: {err}"),
            )
        })?;
    let status = response.status();
    let body = response.text().await.map_err(|err| {
        AsrError::new(
            AsrErrorKind::Transport,
            format!("transcription reply failed: {err}"),
        )
    })?;
    if !status.is_success() {
        return Err(AsrError::new(
            AsrErrorKind::Provider,
            format!("transcription returned {status}: {}", body.trim()),
        ));
    }
    let value: Value = serde_json::from_str(&body).map_err(|err| {
        AsrError::new(
            AsrErrorKind::Format,
            format!("transcription reply is not JSON: {err}"),
        )
    })?;
    let Some((text, words)) = parse_cloud(&value, config.provider) else {
        return Err(AsrError::format("transcription reply carries no text"));
    };
    Ok(Outcome::Final {
        text: text.trim().to_string(),
        words,
    })
}

/// Connect with the provider's credential header. The key is inserted rather
/// than logged, and a key that cannot be a header value is reported as config.
async fn connect(
    config: &CloudConfig,
) -> Result<(SplitSink<Socket, WsMessage>, SplitStream<Socket>), AsrError> {
    let mut request = config.url.as_str().into_client_request().map_err(|err| {
        AsrError::new(
            AsrErrorKind::Provider,
            format!("invalid cloud endpoint {:?}: {err}", config.url),
        )
    })?;
    let value = config.authorization().parse().map_err(|_| {
        AsrError::new(
            AsrErrorKind::Unavailable,
            "the API key cannot be sent as a header value",
        )
    })?;
    request.headers_mut().insert("Authorization", value);
    let (socket, _) = connect_async(request).await.map_err(|err| {
        AsrError::new(
            AsrErrorKind::Transport,
            format!("cannot open the cloud stream: {err}"),
        )
    })?;
    Ok(socket.split())
}

/// OpenAI-style sessions need their audio format before the first frame.
fn session_update(config: &CloudConfig) -> Value {
    json!({
        "type": "transcription_session.update",
        "session": {
            "input_audio_format": "pcm16",
            "input_audio_transcription": { "model": config.model },
            // The daemon decides when the utterance ends, so no VAD.
            "turn_detection": Value::Null,
        }
    })
}

async fn send_json(sink: &mut SplitSink<Socket, WsMessage>, value: &Value) -> Result<(), AsrError> {
    sink.send(WsMessage::text(value.to_string()))
        .await
        .map_err(|err| {
            AsrError::new(
                AsrErrorKind::Transport,
                format!("cloud stream write failed: {err}"),
            )
        })
}

/// Deepgram takes raw frames; the OpenAI-shaped providers take base64 JSON.
async fn send_audio(
    sink: &mut SplitSink<Socket, WsMessage>,
    provider: CloudProvider,
    pcm: Vec<u8>,
) -> Result<(), AsrError> {
    match provider {
        CloudProvider::Deepgram => sink.send(WsMessage::binary(pcm)).await.map_err(|err| {
            AsrError::new(
                AsrErrorKind::Transport,
                format!("cloud stream write failed: {err}"),
            )
        }),
        _ => {
            let audio = base64::engine::general_purpose::STANDARD.encode(&pcm);
            send_json(
                sink,
                &json!({ "type": "input_audio_buffer.append", "audio": audio }),
            )
            .await
        }
    }
}

async fn end_audio(
    sink: &mut SplitSink<Socket, WsMessage>,
    provider: CloudProvider,
) -> Result<(), AsrError> {
    match provider {
        CloudProvider::Deepgram => send_json(sink, &json!({ "type": "CloseStream" })).await,
        _ => send_json(sink, &json!({ "type": "input_audio_buffer.commit" })).await,
    }
}

/// Fold one provider message into the running transcript.
fn absorb(
    provider: CloudProvider,
    value: &Value,
    committed: &mut String,
    interim: &mut String,
    words: &mut Vec<Word>,
) -> Result<Update, AsrError> {
    let kind = value["type"].as_str().unwrap_or_default();
    if provider == CloudProvider::Deepgram {
        if kind != "Results" {
            // `Metadata` closes the stream; other events are informational.
            return Ok(if kind == "Metadata" {
                Update::Done
            } else {
                Update::Ignore
            });
        }
        let Some((text, found)) = parse_cloud(value, provider) else {
            return Ok(Update::Ignore);
        };
        if value["is_final"].as_bool().unwrap_or(false) {
            if !committed.is_empty() && !text.trim().is_empty() {
                committed.push(' ');
            }
            committed.push_str(text.trim());
            words.extend(found);
            interim.clear();
        } else {
            *interim = text;
        }
        return Ok(Update::Partial {
            text: join_transcript(committed, interim),
            stable: committed.trim_end().len(),
        });
    }
    if kind.ends_with("input_audio_transcription.delta") {
        if let Some(delta) = value["delta"].as_str() {
            interim.push_str(delta);
        }
        Ok(Update::Partial {
            text: join_transcript(committed, interim),
            stable: committed.len(),
        })
    } else if kind.ends_with("input_audio_transcription.completed") {
        let text = value["transcript"]
            .as_str()
            .unwrap_or(interim)
            .trim()
            .to_string();
        *committed = text;
        interim.clear();
        Ok(Update::Done)
    } else if kind.ends_with("input_audio_transcription.failed") || kind == "error" {
        let message = value["error"]["message"]
            .as_str()
            .or_else(|| value["message"].as_str())
            .unwrap_or("the cloud stream rejected the audio");
        Err(AsrError::new(AsrErrorKind::Provider, message.to_string()))
    } else {
        Ok(Update::Ignore)
    }
}

/// `committed` is final; `interim` is the segment still being spoken.
fn join_transcript(committed: &str, interim: &str) -> String {
    let committed = committed.trim();
    let interim = interim.trim();
    match (committed.is_empty(), interim.is_empty()) {
        (true, _) => interim.to_string(),
        (false, true) => committed.to_string(),
        (false, false) => format!("{committed} {interim}"),
    }
}

/// Percent-encode a query value. A model or language with `&`, `+` or a space
/// would otherwise split the query and silently drop the rest of it.
fn url_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(char::from(byte))
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// Accept both the Deepgram (`results.channels[0].alternatives[0]`) and the
/// OpenAI-compatible (`text`) shapes, so a custom gateway only needs one.
fn parse_cloud(body: &Value, provider: CloudProvider) -> Option<(String, Vec<Word>)> {
    let alternative = if matches!(provider, CloudProvider::OpenAi | CloudProvider::Transcribe) {
        None
    } else {
        // REST answers with `results.channels[0]`; the streaming socket sends
        // the same object without the outer `results`.
        body["results"]["channels"][0]["alternatives"][0]
            .as_object()
            .or_else(|| body["channel"]["alternatives"][0].as_object())
    };
    if let Some(alternative) = alternative {
        let text = alternative.get("transcript")?.as_str()?.to_string();
        let words = alternative
            .get("words")
            .and_then(Value::as_array)
            .map(|words| {
                words
                    .iter()
                    .filter_map(|word| {
                        Some(Word {
                            text: word["word"].as_str()?.to_string(),
                            start_ms: (word["start"].as_f64()? * 1000.0) as u32,
                            end_ms: (word["end"].as_f64()? * 1000.0) as u32,
                            confidence: word["confidence"].as_f64().map(|value| value as f32),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        return Some((text, words));
    }
    let text = body["text"].as_str()?.to_string();
    Some((text, Vec::new()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(backend: BackendKind) -> VoiceConfig {
        VoiceConfig {
            enabled: true,
            backend,
            ..VoiceConfig::default()
        }
    }

    /// A stand-in helper: `sh` reads the PCM it is given and prints whatever
    /// `body` says on stdout, which is the whole protocol contract the daemon
    /// depends on. No binary, model, or temporary file is involved.
    #[cfg(unix)]
    fn stub_config(body: &str) -> VoiceConfig {
        let mut config = config(BackendKind::Local);
        config.local.command = Some(std::path::PathBuf::from("/bin/sh"));
        config.local.args = vec!["-c".to_string(), body.to_string()];
        config
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_local_final_is_published_with_its_session() {
        let (bus, mut events) = broadcast::channel(16);
        let manager = Manager::new(bus);
        let start = manager
            .start(
                &stub_config("cat >/dev/null; echo '{\"type\":\"final\",\"text\":\"hello\"}'"),
                Some("s1".into()),
                None,
                None,
            )
            .await
            .expect("start");
        assert_eq!(start.format, PcmFormat::CANONICAL);
        // 3200 bytes = 1600 samples = 100 ms.
        manager
            .push(&start.utterance_id, vec![0; 3200])
            .await
            .expect("push");
        manager.finish(&start.utterance_id).await.expect("finish");
        let notification = loop {
            let event = events.recv().await.expect("event");
            if event.method == "asr.final" {
                break event;
            }
        };
        assert_eq!(notification.params["session_id"], "s1");
        assert_eq!(notification.params["text"], "hello");
        assert_eq!(notification.params["type"], "final");
        // No refiner is configured, so the raw text is the only final.
        assert_eq!(notification.params["refined"], false);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn odd_length_audio_is_rejected() {
        let (bus, _events) = broadcast::channel(16);
        let manager = Manager::new(bus);
        let start = manager
            .start(&stub_config("cat >/dev/null"), None, None, None)
            .await
            .expect("start");
        let err = manager
            .push(&start.utterance_id, vec![0; 3])
            .await
            .expect_err("reject odd length");
        assert_eq!(err.kind, AsrErrorKind::Format);
        manager.cancel(&start.utterance_id).await.expect("cancel");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cancel_produces_an_interim_final() {
        let (bus, mut events) = broadcast::channel(16);
        let manager = Manager::new(bus);
        let start = manager
            // A helper that answers nothing: the cancel path alone has to
            // close the utterance, or the client would wait forever.
            .start(&stub_config("cat >/dev/null"), None, None, None)
            .await
            .expect("start");
        manager.cancel(&start.utterance_id).await.expect("cancel");
        let notification = loop {
            let event = events.recv().await.expect("event");
            if event.method == "asr.final" {
                break event;
            }
        };
        assert_eq!(notification.params["interim"], true);
        assert_eq!(notification.params["text"], "");
    }

    #[tokio::test]
    async fn cloud_backend_requires_a_key() {
        let (bus, _events) = broadcast::channel(16);
        let manager = Manager::new(bus);
        let err = manager
            .start(&config(BackendKind::Cloud), None, None, None)
            .await
            .expect_err("missing key");
        assert_eq!(err.kind, AsrErrorKind::Unavailable);
    }

    /// A one-shot HTTP server: it reads the upload, answers with a fixed
    /// transcript, and hands the raw request back for inspection.
    async fn upload_server() -> (String, tokio::task::JoinHandle<Vec<u8>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let handle = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let mut buf = Vec::new();
            let header_end = loop {
                let mut chunk = [0u8; 1024];
                let read = socket.read(&mut chunk).await.expect("read headers");
                assert!(read > 0, "client closed before the headers ended");
                buf.extend_from_slice(&chunk[..read]);
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos + 4;
                }
            };
            let headers = String::from_utf8_lossy(&buf[..header_end]).to_ascii_lowercase();
            let length: usize = headers
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .and_then(|value| value.trim().parse().ok())
                .expect("content-length");
            while buf.len() < header_end + length {
                let mut chunk = [0u8; 4096];
                let read = socket.read(&mut chunk).await.expect("read body");
                assert!(read > 0, "client closed mid-body");
                buf.extend_from_slice(&chunk[..read]);
            }
            let body = br#"{"text":"run the tests"}"#;
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            socket.write_all(reply.as_bytes()).await.expect("write");
            socket.write_all(body).await.expect("write body");
            buf
        });
        (format!("http://{addr}/v1/audio/transcriptions"), handle)
    }

    #[tokio::test]
    async fn an_upload_backend_posts_one_wav_and_publishes_the_reply() {
        let (endpoint, server) = upload_server().await;
        let mut voice = config(BackendKind::Cloud);
        voice.cloud.provider = CloudProvider::Transcribe;
        voice.cloud.endpoint = Some(endpoint);
        voice.cloud.model = "qwen/qwen3-asr-flash".into();
        voice.language = "en".into();
        let (bus, mut events) = broadcast::channel(16);
        let manager = Manager::new(bus);
        let start = manager
            .start(&voice, Some("s1".into()), Some("k".into()), None)
            .await
            .expect("start");
        // Nothing can be heard before the upload, so no preview is promised.
        assert!(!start.caps.partials);
        manager
            .push(&start.utterance_id, vec![7; 3200])
            .await
            .expect("push");
        manager.finish(&start.utterance_id).await.expect("finish");
        let notification = loop {
            let event = events.recv().await.expect("event");
            if event.method == "asr.final" {
                break event;
            }
        };
        assert_eq!(notification.params["text"], "run the tests");
        assert_eq!(notification.params["session_id"], "s1");

        let request = server.await.expect("server");
        let head = String::from_utf8_lossy(&request[..request.len().min(2048)]).to_lowercase();
        assert!(head.starts_with("post /v1/audio/transcriptions "), "{head}");
        assert!(head.contains("multipart/form-data"), "{head}");
        // The key travels as a header, never in the URL or the form.
        let auth = ["bearer", "k"].join(" ");
        assert!(head.contains(&format!("authorization: {auth}")), "{head}");
        // The audio travels as WAV, and the model and language ride in the form.
        assert!(request.windows(4).any(|w| w == b"RIFF"), "WAV header");
        let form = String::from_utf8_lossy(&request);
        assert!(form.contains("qwen/qwen3-asr-flash"));
        assert!(form.contains("name=\"language\""));
        assert!(form.contains("audio.wav"));
    }

    #[test]
    fn cloud_payload_shapes_are_both_understood() {
        let deepgram = json!({
            "results": { "channels": [ { "alternatives": [ {
                "transcript": "hello world",
                "words": [ { "word": "hello", "start": 0.1, "end": 0.4 } ]
            } ] } ] }
        });
        let (text, words) = parse_cloud(&deepgram, CloudProvider::Deepgram).expect("deepgram");
        assert_eq!(text, "hello world");
        assert_eq!(words[0].start_ms, 100);

        let openai = json!({ "text": "hi" });
        let (text, words) = parse_cloud(&openai, CloudProvider::OpenAi).expect("openai");
        assert_eq!(text, "hi");
        assert!(words.is_empty());
    }

    #[test]
    fn every_backend_negotiates_caps() {
        let local = config(BackendKind::Local);
        let cloud = config(BackendKind::Cloud);
        assert!(caps_for(&local).stable_prefix);
        // The default cloud provider streams over a WebSocket and the local
        // helper re-decodes as audio arrives, so both have previews.
        assert!(caps_for(&local).partials);
        assert!(caps_for(&cloud).partials);
        assert!(caps_for(&cloud).word_timestamps);
        // Nothing fills `Final::speaker`, so cloud must not claim diarization.
        assert_eq!(caps_for(&cloud).diarization, Support::No);
    }

    #[test]
    fn an_onnx_model_never_reaches_the_whisper_engine() {
        // The extension decides the engine, so a configured SenseVoice model
        // cannot be loaded by whisper, which fails with `bad magic` only after
        // it is loaded and so reads like a corrupt download.
        assert_eq!(
            auto_engine(Some(std::path::Path::new("/m/model.int8.onnx"))),
            "sherpa"
        );
        // A whisper file does not force its engine: the installed SenseVoice
        // still wins, exactly as it does with no model configured at all.
        assert_eq!(
            auto_engine(Some(std::path::Path::new("/m/ggml-base.bin"))),
            auto_engine(None)
        );
    }

    #[test]
    fn an_upload_backend_promises_no_partials() {
        let mut upload = config(BackendKind::Cloud);
        upload.cloud.provider = CloudProvider::Transcribe;
        // Nothing can be transcribed before the upload, so the UI must not be
        // told to expect a preview it will never receive.
        assert!(!caps_for(&upload).partials);
        assert!(!caps_for(&upload).stable_prefix);
        assert!(!caps_for(&upload).word_timestamps);

        let mut socket = config(BackendKind::Cloud);
        socket.cloud.provider = CloudProvider::OpenAi;
        assert!(caps_for(&socket).partials);
        let cloud = CloudConfig::from_voice(&socket, Some("k".into())).expect("config");
        assert!(cloud
            .url
            .starts_with("wss://api.openai.com/v1/realtime?intent=transcription"));
        assert!(cloud.url.contains("model=gpt-4o-transcribe"));
    }

    #[test]
    fn an_upload_url_is_left_exactly_as_configured() {
        let mut upload = config(BackendKind::Cloud);
        upload.cloud.provider = CloudProvider::Transcribe;
        upload.cloud.model = "qwen/qwen3-asr-flash".into();
        upload.cloud.endpoint = Some("http://127.0.0.1:3210/v1/audio/transcriptions".into());
        let cloud = CloudConfig::from_voice(&upload, Some("k".into())).expect("config");
        // Model and language travel in the form, not in the query, so a
        // gateway that matches the path exactly still routes the request.
        assert_eq!(cloud.url, "http://127.0.0.1:3210/v1/audio/transcriptions");
        assert_eq!(cloud.model, "qwen/qwen3-asr-flash");
        assert_eq!(cloud.authorization(), "Bearer k");
    }

    #[test]
    fn uploaded_audio_is_wrapped_in_a_wav_header() {
        let pcm = vec![0u8; 320];
        let wav = wav_bytes(&pcm);
        assert_eq!(wav.len(), pcm.len() + 44);
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(&wav[36..40], b"data");
        // One channel, 16 bits, 16 kHz: the layout the capture loop produces.
        assert_eq!(u16::from_le_bytes([wav[22], wav[23]]), 1);
        assert_eq!(u16::from_le_bytes([wav[34], wav[35]]), 16);
        assert_eq!(
            u32::from_le_bytes([wav[24], wav[25], wav[26], wav[27]]),
            SAMPLE_RATE
        );
        assert_eq!(
            u32::from_le_bytes([wav[40], wav[41], wav[42], wav[43]]),
            320
        );
    }

    #[test]
    fn deepgram_segments_commit_and_extend_the_transcript() {
        let mut committed = String::new();
        let mut interim = String::new();
        let mut words = Vec::new();
        let segment = json!({
            "type": "Results",
            "is_final": false,
            "channel": { "alternatives": [ { "transcript": "run the" } ] }
        });
        let update = absorb(
            CloudProvider::Deepgram,
            &segment,
            &mut committed,
            &mut interim,
            &mut words,
        )
        .expect("partial");
        assert!(matches!(update, Update::Partial { text, stable: 0 } if text == "run the"));

        let final_segment = json!({
            "type": "Results",
            "is_final": true,
            "channel": { "alternatives": [ {
                "transcript": "run the tests",
                "words": [ { "word": "tests", "start": 0.2, "end": 0.5 } ]
            } ] }
        });
        absorb(
            CloudProvider::Deepgram,
            &final_segment,
            &mut committed,
            &mut interim,
            &mut words,
        )
        .expect("final");
        assert_eq!(committed, "run the tests");
        assert_eq!(words[0].end_ms, 500);
        // A committed segment is what later partials treat as stable.
        assert_eq!(
            join_transcript(&committed, &interim),
            "run the tests".to_string()
        );
    }

    #[test]
    fn openai_deltas_accumulate_until_the_transcript_completes() {
        let mut committed = String::new();
        let mut interim = String::new();
        let mut words = Vec::new();
        for delta in ["run ", "the tests"] {
            let value = json!({
                "type": "conversation.item.input_audio_transcription.delta",
                "delta": delta,
            });
            absorb(
                CloudProvider::OpenAi,
                &value,
                &mut committed,
                &mut interim,
                &mut words,
            )
            .expect("delta");
        }
        assert_eq!(join_transcript(&committed, &interim), "run the tests");

        let done = json!({
            "type": "conversation.item.input_audio_transcription.completed",
            "transcript": "run the tests.",
        });
        assert!(matches!(
            absorb(
                CloudProvider::OpenAi,
                &done,
                &mut committed,
                &mut interim,
                &mut words
            )
            .expect("completed"),
            Update::Done
        ));
        assert_eq!(committed, "run the tests.");
        assert!(interim.is_empty());
    }

    #[test]
    fn a_provider_error_message_reaches_the_client() {
        let value = json!({
            "type": "conversation.item.input_audio_transcription.failed",
            "error": { "message": "quota exceeded" },
        });
        let err = absorb(
            CloudProvider::OpenAi,
            &value,
            &mut String::new(),
            &mut String::new(),
            &mut Vec::new(),
        )
        .expect_err("failed");
        assert_eq!(err.kind, AsrErrorKind::Provider);
        assert_eq!(err.message, "quota exceeded");
    }

    #[test]
    fn a_cloud_session_asks_for_the_canonical_audio_layout() {
        let mut voice = config(BackendKind::Cloud);
        voice.cloud.provider = CloudProvider::Deepgram;
        let cloud = CloudConfig::from_voice(&voice, Some("k".into())).expect("config");
        assert!(
            cloud.url.starts_with("wss://api.deepgram.com/v1/listen?"),
            "{cloud_url}",
            cloud_url = cloud.url
        );
        assert!(cloud.url.contains("sample_rate=16000"));
        assert_eq!(cloud.model, "nova-3");
        // The key stays out of the URL; it travels as a header.
        assert!(!cloud.url.contains('k'));
        assert_eq!(cloud.authorization(), "Token k");
    }

    #[test]
    fn hard_breaks_between_partials_are_joined_once() {
        assert_eq!(join_transcript("hi", "there"), "hi there");
        assert_eq!(join_transcript("", "there"), "there");
        assert_eq!(join_transcript("hi", ""), "hi");
        assert_eq!(join_transcript("  hi  ", "  "), "hi");
    }

    #[test]
    fn refined_text_replaces_the_raw_transcript() {
        let raw = "so we need to edit the vox config";
        assert_eq!(
            clean_refined(raw, "So we need to edit the [voice] config."),
            Rewrite::Edited("So we need to edit the [voice] config.".to_string())
        );
        // Fenced output is unwrapped rather than pasted with backticks.
        assert_eq!(
            clean_refined(raw, "```text\nSo we need to edit the [voice] config.\n```"),
            Rewrite::Edited("So we need to edit the [voice] config.".to_string())
        );
    }

    #[test]
    fn unusable_rewrites_fall_back_to_the_raw_text() {
        let raw = "run cargo test";
        // "Already correct" is a successful pass, not a degraded one.
        assert_eq!(clean_refined(raw, raw), Rewrite::Unchanged);
        assert_eq!(clean_refined(raw, "\"run cargo test\""), Rewrite::Unchanged);
        assert_eq!(clean_refined(raw, "   "), Rewrite::Failed);
        // A model that answers the transcript instead of editing it is
        // rejected: dictation never grows into a paragraph.
        let answer = "Sure, I can help with that. ".repeat(20);
        assert_eq!(clean_refined(raw, &answer), Rewrite::Failed);
    }

    #[test]
    fn a_summarised_transcript_is_rejected() {
        // 100 chars in, 20 out: tidying a rambling dictation must not become a
        // summary of the requests it contained.
        let raw = "so the idea is that we add a flag to the config, and also we should \
                   document it, and then make sure the tests cover the fallback";
        assert_eq!(
            clean_refined(raw, "Add a flag and document it."),
            Rewrite::Failed
        );
        // The same collapse is allowed on a short fragment, where it is just a
        // stutter being removed.
        assert_eq!(
            clean_refined("Run run the the test", "Run the test."),
            Rewrite::Edited("Run the test.".to_string())
        );
    }

    #[test]
    fn refine_prompt_keeps_extra_instructions() {
        let messages = refine_messages("hello wrold", "Prefer British spelling.", &[]);
        assert_eq!(messages.len(), 2);
        assert!(messages[0].content.contains("Prefer British spelling."));
        assert!(messages[0].content.contains("speech-to-text"));
        assert_eq!(messages[1].content, "hello wrold");

        // Empty extras do not leave an empty heading behind.
        let messages = refine_messages("hi", "  ", &[]);
        assert!(!messages[0].content.contains("Additional instructions"));
    }

    #[test]
    fn vocabulary_is_named_in_the_rewrite_prompt() {
        let vocabulary = [
            "eixd".to_string(),
            "  ".to_string(),
            "SenseVoice".to_string(),
        ];
        let messages = refine_messages("run eix dee", "", &vocabulary);
        let system = &messages[0].content;
        assert!(system.contains("- eixd"));
        assert!(system.contains("- SenseVoice"));
        // Blank entries would render as an empty bullet.
        assert!(!system.contains("- \n"));

        let messages = refine_messages("hi", "", &[]);
        assert!(!messages[0].content.contains("Spell these exactly"));
    }
}
