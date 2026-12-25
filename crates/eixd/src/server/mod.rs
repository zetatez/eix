//! Unix-socket JSON-RPC server and the agent turn loop.
//!
//! A turn is: append the user event -> mark running -> stream provider deltas ->
//! append the assistant event -> mark idle. All state changes are written to
//! SQLite before they are broadcast, so a frontend can always recover by
//! re-attaching and replaying the event log.

use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs;
use std::hash::{Hash, Hasher};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use crate::blob::BlobStore;
use crate::lsp::LspSet;
use crate::memory::MemoryStore;
use anyhow::{bail, Context, Result};
use base64::Engine as _;
use eix_core::event::COMPACTION_PREFIX;
use eix_core::{
    now_ms, payload, AgentListResult, AgentMessageParams, AgentStopParams, ApprovalDecision,
    ApprovalInfo, ApprovalListParams, ApprovalListResult, ApprovalRequiredPayload,
    ApprovalRespondParams, ApprovalResult, ApprovalScope, AttachParams, AttachResult, AuthParams,
    BtwParams, BtwResult, CancelResult, ChatMessage, ClassifierAuditPayload, Config,
    ContextClearParams, ContextClearedPayload, ContextCompactParams, ContextCompactResult,
    ContextCompactedPayload, ContextInfoParams, CreateSessionParams, DoctorReport, DraftParams,
    DraftResult, ErrorPayload, Event, EventKind, EventsParams, EventsResult, ForkParams,
    FunctionCall, GoalParams, GoalResult, HelloResult, ImageAttachment, ImagePart,
    InputAnsweredPayload, InputRequiredPayload, InputRespondParams, InputResult,
    IntegrationContinueParams, IntegrationListParams, IntegrationListResult, IntegrationState,
    IntegrationStatus, InterruptParams, LspWorkspaceParams, McpListResult, McpServerInfo,
    ModeParams, ModelListParams, ModelListResult, ModelRole, ModelUseParams, ModelUseResult,
    Notification, PatchApplyParams, PatchGetParams, PatchGetResult, PatchProposedPayload,
    PatchRejectParams, PatchResult, PatchResultPayload, PatchReviseParams, PermissionAction,
    PermissionRule, PickerParams, PickerPreviewParams, PickerPreviewResult, PluginCommandList,
    PluginCommandRunParams, PluginListResult, PluginLogsParams, PluginSettingsResult,
    PluginUiActionParams, PluginUiPickParams, PluginUiRenderParams, ProcessKillParams,
    ProcessKillResult, ProcessList, ProcessListParams, ProcessOutputParams, ProjectOpenParams,
    ProviderAuthInfo, RenameParams, Request, Response, RevertParams, RevertResult, ReviewMode,
    RewindParams, RewindResult, RewindScope, RewindToParams, RewindToResult, RuleSource,
    ScheduleAddParams, ScheduleListParams, ScheduleListResult, ScheduleRemoveParams,
    ScheduleRemoveResult, ServerMessage, Session, SessionAgentParams, SessionArchiveParams,
    SessionCdParams, SessionExport, SessionExportResult, SessionId, SessionImportParams,
    SessionList, SessionMode, SessionModelParams, SessionOrigin, SessionReadyParams, SessionRef,
    SessionResult, SessionStatus, SessionWaitParams, SessionWaitResult, ShareCreateParams,
    ShareCreated, ShareInfo, ShareListResult, ShareStopParams, ShareStopResult, ShellRunParams,
    ShellRunResult, SnapshotPayload, StatsResult, StatusChangedPayload, SubagentConcurrencyParams,
    SubmitParams, SubmitResult, SubscribeParams, SubscribeResult, TimelineItem, TimelineResult,
    ToolCall, ToolCallPayload, ToolDefinition, ToolResultPayload, UndoResult, UserMessagePayload,
    WorkspaceDiffParams, WorkspaceDiffResult, WorktreeCreateParams, WorktreeRemoveParams,
    WorktreeRemoveResult, PROTOCOL_VERSION, SESSION_EXPORT_VERSION,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::{broadcast, mpsc, oneshot, Mutex, Notify, RwLock, Semaphore};
use uuid::Uuid;

use crate::context::{
    estimate_messages_tokens_with_images, estimate_tool_schema_tokens,
    load_images as load_event_images, Ledger, Sections, StaticContext,
};
use crate::permissions::{
    command_is_parallel_readonly, decide as permission_decide, PermissionDecision,
};
use crate::process::ProcessRegistry;
use crate::provider::{Provider, ProviderError, RetryClass};
use crate::snapshot::{Scope, Snapshotter};
use crate::staging::{StagedPatch, Staging};
use crate::store::{QueuedPromptRow, Store, TokenScope};
use crate::tools;
use eix_core::redact::redact;
use eix_core::risk::assess_command;

/// `stage` marker used while the agent's previous turn is still running.
/// The idle scanner later turns this into a real repair prompt.
const REPAIR_PENDING_STAGE: &str = "repair pending: ";

/// Keep integration notes useful without letting a huge test log fill the
/// transcript. The repair prompt still carries its own (larger) failure tail.
const INTEGRATION_LOG_CHARS: usize = 8_000;

/// Maximum size of one newline-delimited JSON frame. This is checked while
/// reading, before authentication, so an oversized request cannot grow the
/// connection buffer without bound.
const MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;

/// Per-connection outbound queue. A slow client backpressures the bus task
/// instead of making the daemon allocate an unbounded number of notifications.
const SERVER_MESSAGE_QUEUE: usize = 256;

/// A TCP client must send `auth` within this window. Unix clients are trusted
/// by socket permissions and are not subject to the handshake timeout.
const AUTH_TIMEOUT: Duration = Duration::from_secs(10);

/// Drop a connection if a single response or notification cannot be written
/// for this long. Without this, a client that stops reading can pin a task and
/// its queue forever.
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);

/// Bound concurrent remote connections for both the TCP and HTTP listeners.
const MAX_REMOTE_CONNECTIONS: usize = 128;

/// Hard cap for one `session.events` page even when the caller omits `limit`.
const MAX_EVENTS_PAGE: usize = 5_000;

/// Default cap for `session.attach` when the caller omits `tail`.
///
/// A session with tens of thousands of events would otherwise ship the whole
/// log in one JSON document, which exceeds any sane client read limit. 2 000
/// events is several screens of scroll-back plus the tail; older pages remain
/// reachable through `session.events` with `before_seq`, and `has_more` on the
/// reply says the window is partial. An explicit `tail` is honoured unchanged.
const DEFAULT_ATTACH_EVENTS: usize = 2_000;
/// Upper bound for `session.wait`. A caller that asks for more has probably
/// confused seconds with milliseconds, and a day is longer than any turn.
const MAX_WAIT_SECS: u64 = 24 * 60 * 60;

/// Attempts a routed task gets before it stops being retried. Zero would mean
/// "never give up", which cannot be told apart from a task that fails forever.
const MAX_TASK_ATTEMPTS: i64 = 3;

/// How much of a worker's final message is kept as its task report. The base
/// contract asks for under 40 lines, so this fits a normal end-to-end report
/// without cutting the verification tail; only runaway answers are trimmed.
const MAX_TASK_REPORT_CHARS: usize = 8_000;

/// Reports inlined into one coordinator wake. A larger batch is relayed in
/// consecutive turns instead of silently dropping the oldest results.
const MAX_REPORTS_PER_WAKE: usize = 16;

/// Continuation rounds for an answer the provider cut at the output token
/// limit. A cut answer is not a smaller answer: it can stop mid-sentence or
/// inside an unclosed math block, and retrying from scratch just spends the
/// same budget again. Instead the partial text is fed back as the model's own
/// previous message and the model continues it, so each round gets a fresh
/// output budget and the final message is the concatenation. The cap bounds a
/// model that never stops; past it the cut is marked in the text.
const MAX_ANSWER_CONTINUATIONS: u32 = 8;

/// Consecutive continuation rounds that add no visible text or complete tool
/// call. A reasoning model can spend a whole output budget thinking (or leave
/// a tool call unfinished) and still be cut, so one silent round is worth
/// another attempt (the next one turns reasoning off for OpenAI-compatible
/// routes). Past this the model is not making progress and the cut is marked.
const MAX_EMPTY_ANSWER_CONTINUATIONS: u32 = 3;

/// Failure-prompted recovery rounds after the continuation caps are reached.
/// Each round tells the model why the attempt failed and asks it to split the
/// work into one smaller complete step, so a capped turn can still recover
/// without letting an endlessly truncating model loop forever.
const MAX_TRUNCATION_RECOVERIES: u32 = 3;

/// Bound a worker's final message for wake and board excerpts, marking any cut.
///
/// The stored report keeps the whole text so `task_report` can return it; this
/// helper only bounds the copies inlined into a coordinator turn or the board.
pub(super) fn task_report_text(text: &str) -> String {
    let text = text.trim();
    let total = text.chars().count();
    if total > MAX_TASK_REPORT_CHARS {
        format!(
            "{}…\n[report truncated after {MAX_TASK_REPORT_CHARS} of {total} chars; use \
             `task_report` with this task id for the full text]",
            text.chars().take(MAX_TASK_REPORT_CHARS).collect::<String>()
        )
    } else {
        text.to_string()
    }
}

/// Bound fan-out for one read-only tool batch, including `exec_command` lines
/// that passed the read-only risk check.
const PARALLEL_TOOL_CONCURRENCY: usize = 16;

/// Retry budget for transient failures of idempotent tools. Mutating and
/// interactive tools are never retried automatically.
const TOOL_RETRY_ATTEMPTS: u32 = 2;
const TOOL_RETRY_BASE: Duration = Duration::from_millis(250);
const TOOL_RETRY_MAX: Duration = Duration::from_secs(2);

/// Hard cap for the extended recovery window. With the default 60s maximum
/// backoff this allows roughly the configured window without unbounded retries.
const RECOVERY_MAX_ATTEMPTS: u32 = 64;

/// Coordinator wakes held at once.
///
/// The queue carries one entry per project, so this bounds *projects with a
/// pending wake*, not completions: a repeat wake merges into the entry already
/// waiting. A daemon coordinates one project per user workflow, so 256 is far
/// above the dozens a busy machine holds, and at roughly 64 bytes per entry it
/// caps the pathological case at ~16 KB instead of one entry per finished task
/// for as long as a coordinator turn stays stuck.
const PROJECT_WAKE_CAPACITY: usize = 256;

/// Debounce for a coordinator wake batch: a short window so a burst of
/// completions still coalesces, without making a lone completion wait 2 s.
const WAKE_DEBOUNCE: Duration = Duration::from_millis(200);
/// Longest a wake batch waits while new completions keep arriving.
const WAKE_MAX_WAIT: Duration = Duration::from_secs(2);
/// Fallback timer for the task dispatcher; normally a wake notification drives
/// it, this only catches anything the notifications missed.
const TASK_DISPATCH_FALLBACK: Duration = Duration::from_secs(5);
/// How long a write waits for a conflicting lock before failing fast with the
/// holder named.
const WRITE_LOCK_WAIT: Duration = Duration::from_millis(150);

/// Test-only overrides for the wake debounce, its hard cap and the dispatcher
/// fallback. Zero means "use the production constant", so the pinned budget
/// assertions in `tests.rs` keep checking the real values.
#[cfg(test)]
static TEST_WAKE_DEBOUNCE_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
#[cfg(test)]
static TEST_WAKE_MAX_WAIT_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
#[cfg(test)]
static TEST_TASK_DISPATCH_FALLBACK_MS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// Override the three injected timings for one test; pass `None` to use the
/// production default again. The constants themselves never change.
#[cfg(test)]
pub(crate) fn set_test_timings(
    debounce: Option<Duration>,
    max_wait: Option<Duration>,
    fallback: Option<Duration>,
) {
    let store = |slot: &std::sync::atomic::AtomicU64, value: Option<Duration>| {
        slot.store(value.map_or(0, |d| d.as_millis() as u64), Ordering::Relaxed);
    };
    store(&TEST_WAKE_DEBOUNCE_MS, debounce);
    store(&TEST_WAKE_MAX_WAIT_MS, max_wait);
    store(&TEST_TASK_DISPATCH_FALLBACK_MS, fallback);
}

/// Debounce before a wake batch is submitted; `WAKE_DEBOUNCE` in production.
fn wake_debounce() -> Duration {
    #[cfg(test)]
    {
        let ms = TEST_WAKE_DEBOUNCE_MS.load(Ordering::Relaxed);
        if ms > 0 {
            return Duration::from_millis(ms);
        }
    }
    WAKE_DEBOUNCE
}

/// Longest a wake batch waits while completions keep arriving.
fn wake_max_wait() -> Duration {
    #[cfg(test)]
    {
        let ms = TEST_WAKE_MAX_WAIT_MS.load(Ordering::Relaxed);
        if ms > 0 {
            return Duration::from_millis(ms);
        }
    }
    WAKE_MAX_WAIT
}

/// Fallback timer for the task dispatcher.
fn task_dispatch_fallback() -> Duration {
    #[cfg(test)]
    {
        let ms = TEST_TASK_DISPATCH_FALLBACK_MS.load(Ordering::Relaxed);
        if ms > 0 {
            return Duration::from_millis(ms);
        }
    }
    TASK_DISPATCH_FALLBACK
}

/// How often a bus subscriber fell behind, and how many events the newest gap
/// dropped.
///
/// The bus deliberately has no backpressure: a slow subscriber is dropped
/// ahead and recovers by resyncing from the event log. That is the right
/// transport shape, but it used to be invisible, so a client could miss events
/// with nothing in the log saying when it started. `BUS_LAG` is process-wide
/// because the daemon owns one bus; it is diagnostics only.
#[derive(Debug)]
pub(crate) struct BusLag {
    lags: AtomicUsize,
    last_skipped: AtomicUsize,
}

impl BusLag {
    pub(crate) const fn new() -> Self {
        Self {
            lags: AtomicUsize::new(0),
            last_skipped: AtomicUsize::new(0),
        }
    }

    /// Count one `RecvError::Lagged` and log it. Logging is rate-limited to
    /// powers of two: a badly lagged subscriber produces one gap per read, so
    /// an unbounded log would turn a windowing problem into a log flood.
    ///
    /// Called from the three real `Lagged` arms in `util.rs`, `dispatch.rs` and
    /// `http.rs`; `doctor.report` reads the same counters.
    pub(crate) fn lagged(&self, skipped: usize) {
        self.lags.fetch_add(1, Ordering::Relaxed);
        self.last_skipped.store(skipped, Ordering::Relaxed);
        let (lags, last) = self.snapshot();
        if lags.is_power_of_two() {
            crate::log_warn!("eixd: {}", lag_summary(lags, last));
        }
    }

    /// Cumulative lagged reads and the most recent gap.
    pub(crate) fn snapshot(&self) -> (usize, usize) {
        (
            self.lags.load(Ordering::Relaxed),
            self.last_skipped.load(Ordering::Relaxed),
        )
    }
}

/// Counts lagged reads of the daemon event bus. Shared with `http`, which
/// streams the same bus over SSE, and with the socket forwarder.
pub(crate) static BUS_LAG: BusLag = BusLag::new();

/// One sentence naming both numbers, so the log line and the doctor row cannot
/// drift apart.
fn lag_summary(lags: usize, skipped: usize) -> String {
    format!("event bus lag: {lags} lag(s), last gap {skipped} event(s)")
}

/// What happened to one coordinator wake offer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WakeEnqueue {
    /// Added to the queue.
    Queued,
    /// Folded into a wake that was already waiting for this project.
    Merged,
    /// Refused because the queue is full; the offer is parked in the side table
    /// and promoted once the consumer frees a slot.
    Full,
    /// The consumer is gone (shutdown).
    Closed,
}

/// Bounded, coalescing wake queue for coordinator turns.
///
/// Producers are synchronous (a finished tool call or a turn-end hook), so the
/// queue must never await. `try_send` on a bounded channel gives the bound; the
/// side table gives the coalescing, because the channel item is just the
/// project id and the reason lives beside it. Keeping the reason out of the
/// channel is also what lets a duplicate arriving during the coalescing sleep
/// upgrade a queued `Report` to `Act` in place.
struct ProjectWake {
    tx: mpsc::Sender<String>,
    queued: std::sync::Mutex<QueuedWakes>,
}

#[derive(Debug, Default)]
struct QueuedWakes {
    /// Projects in the channel and the reason waiting for each.
    reasons: HashMap<String, WakeReason>,
    /// Projects refused while the channel was full. They are promoted into the
    /// channel as the consumer frees slots, so a full queue delays a wake
    /// instead of dropping it.
    parked: HashMap<String, WakeReason>,
    /// Duplicate offers folded into an existing entry.
    merged: usize,
    /// Offers refused because the channel was full.
    full: usize,
    /// Offers dropped because the parked set was full too. Only reachable with
    /// more distinct projects waking than `capacity` twice over; the project
    /// note is already persisted, so the coordinator still sees the work.
    dropped: usize,
    /// Most offers the parked set may hold, so parking cannot become a second
    /// unbounded queue.
    capacity: usize,
}

impl ProjectWake {
    fn new(capacity: usize) -> (Self, mpsc::Receiver<String>) {
        let (tx, rx) = mpsc::channel(capacity);
        (
            Self {
                tx,
                queued: std::sync::Mutex::new(QueuedWakes {
                    capacity,
                    ..QueuedWakes::default()
                }),
            },
            rx,
        )
    }

    /// Offer one wake. Never blocks and never panics: a full queue returns
    /// `Full` and leaves the queue untouched.
    fn wake(&self, project_id: &str, reason: WakeReason) -> WakeEnqueue {
        // Held across `try_send` so an id can never be in the channel without
        // its reason, or the other way round. Nothing here awaits, so a
        // poisoned lock can only come from a panic elsewhere and is recovered.
        let mut queued = self
            .queued
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(held) = queued.reasons.get_mut(project_id) {
            // A batch that contains any failure is actionable even when other
            // tasks in it finished cleanly.
            if reason == WakeReason::Act {
                *held = WakeReason::Act;
            }
            queued.merged += 1;
            return WakeEnqueue::Merged;
        }
        if let Some(held) = queued.parked.get_mut(project_id) {
            // Already waiting for a slot: the offer merges rather than taking a
            // second one.
            if reason == WakeReason::Act {
                *held = WakeReason::Act;
            }
            queued.merged += 1;
            return WakeEnqueue::Merged;
        }
        match self.tx.try_send(project_id.to_string()) {
            Ok(()) => {
                queued.reasons.insert(project_id.to_string(), reason);
                WakeEnqueue::Queued
            }
            Err(mpsc::error::TrySendError::Full(_)) => {
                queued.full += 1;
                if queued.parked.len() < queued.capacity {
                    queued.parked.insert(project_id.to_string(), reason);
                } else {
                    // Twice the channel bound is already far past any real
                    // workload; refuse rather than grow without limit.
                    queued.dropped += 1;
                    if queued.dropped.is_power_of_two() {
                        crate::log_warn!(
                            "eixd: coordinator wake parking full ({} dropped); the project note is still on the board",
                            queued.dropped
                        );
                    }
                }
                if queued.full.is_power_of_two() {
                    crate::log_warn!(
                        "eixd: coordinator wake queue full ({} refused, {} parked); parking until the consumer frees a slot",
                        queued.full,
                        queued.parked.len()
                    );
                }
                WakeEnqueue::Full
            }
            Err(mpsc::error::TrySendError::Closed(_)) => WakeEnqueue::Closed,
        }
    }

    /// Same call shape the synchronous `note_project_*` hooks already use.
    fn send(&self, wake: (String, WakeReason)) -> WakeEnqueue {
        self.wake(&wake.0, wake.1)
    }

    /// Remove one project from the side table and return its merged reason.
    fn take(&self, project_id: &str) -> Option<WakeReason> {
        self.queued
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .reasons
            .remove(project_id)
    }

    /// Move parked projects into the channel while it has room. Called by the
    /// consumer once per drained batch; a full channel leaves the rest parked.
    fn promote_parked(&self) {
        let mut queued = self
            .queued
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let ready: Vec<String> = queued.parked.keys().cloned().collect();
        for project_id in ready {
            match self.tx.try_send(project_id.clone()) {
                Ok(()) => {
                    if let Some(reason) = queued.parked.remove(&project_id) {
                        queued.reasons.insert(project_id, reason);
                    }
                }
                Err(mpsc::error::TrySendError::Full(_)) => break,
                Err(mpsc::error::TrySendError::Closed(_)) => break,
            }
        }
    }

    /// Queued, parked, merged, refused and dropped counts.
    fn counts(&self) -> (usize, usize, usize, usize, usize) {
        let queued = self
            .queued
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (
            queued.reasons.len(),
            queued.parked.len(),
            queued.merged,
            queued.full,
            queued.dropped,
        )
    }
}

#[cfg(test)]
mod wake_queue_tests {
    use super::*;

    /// `BUS_LAG` is process-wide, so the two tests that move it must not
    /// interleave: one asserts an exact delta, the other an exact last gap.
    static LAG_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn serial_lag() -> std::sync::MutexGuard<'static, ()> {
        LAG_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    #[test]
    fn a_hundred_wakes_for_one_project_leave_one_pending_entry() {
        let (wake, _rx) = ProjectWake::new(PROJECT_WAKE_CAPACITY);
        assert_eq!(wake.wake("p1", WakeReason::Report), WakeEnqueue::Queued);
        for _ in 0..99 {
            assert_eq!(wake.wake("p1", WakeReason::Report), WakeEnqueue::Merged);
        }
        assert_eq!(
            wake.counts(),
            (1, 0, 99, 0, 0),
            "one entry, no parked, 99 merged offers"
        );
        assert_eq!(wake.take("p1"), Some(WakeReason::Report));
        assert_eq!(wake.counts().0, 0);
    }

    #[test]
    fn a_merged_failure_upgrades_a_waiting_report() {
        let (wake, _rx) = ProjectWake::new(PROJECT_WAKE_CAPACITY);
        assert_eq!(wake.wake("p1", WakeReason::Report), WakeEnqueue::Queued);
        assert_eq!(wake.wake("p1", WakeReason::Act), WakeEnqueue::Merged);
        assert_eq!(wake.take("p1"), Some(WakeReason::Act));
    }

    #[test]
    fn a_full_queue_refuses_without_growing_or_blocking() {
        let (wake, _rx) = ProjectWake::new(2);
        assert_eq!(wake.wake("p1", WakeReason::Report), WakeEnqueue::Queued);
        assert_eq!(wake.wake("p2", WakeReason::Report), WakeEnqueue::Queued);
        // A duplicate still merges while full: only *new* projects are refused.
        assert_eq!(wake.wake("p2", WakeReason::Act), WakeEnqueue::Merged);
        assert_eq!(wake.wake("p3", WakeReason::Act), WakeEnqueue::Full);
        assert_eq!(
            wake.counts(),
            (2, 1, 1, 1, 0),
            "queue intact, one offer parked and counted as refused"
        );
        assert_eq!(wake.take("p2"), Some(WakeReason::Act));
        // A parked project merges instead of taking a second slot.
        assert_eq!(wake.wake("p3", WakeReason::Report), WakeEnqueue::Merged);
    }

    #[test]
    fn the_lag_summary_names_the_count_and_the_last_gap() {
        let _serial = serial_lag();
        let before = BUS_LAG.snapshot();
        BUS_LAG.lagged(7);
        BUS_LAG.lagged(41);
        let latest = BUS_LAG.snapshot();
        assert_eq!(latest.0, before.0 + 2, "both lags were counted");
        assert_eq!(latest.1, 41, "the newest gap wins");
        let text = lag_summary(latest.0, latest.1);
        assert!(text.contains(&format!("{} lag(s)", latest.0)), "{text}");
        assert!(text.contains("last gap 41 event(s)"), "{text}");
    }

    /// Drives the real `RecvError::Lagged` arm in `util::spawn_bus`, not the
    /// counter in isolation: a one-slot bus and a stalled sink force the
    /// forwarder to report a gap, which must reach `BUS_LAG`.
    ///
    /// The guard is held across the awaits on purpose: it serialises the whole
    /// test body against the other `BUS_LAG` test, and the process-wide
    /// counter is only meaningful if nothing interleaves.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn a_real_lagged_forwarder_feeds_the_bus_lag_counter() {
        let _serial = serial_lag();
        let before = BUS_LAG.snapshot();
        let (bus, _) = broadcast::channel(1);
        // Capacity one: the forwarder parks on `tx.send` after the first
        // event, so the bus ring overflows while it is parked.
        let (tx, mut rx) = mpsc::channel(1);
        let filter = Arc::new(RwLock::new(None));
        let handle = util::spawn_bus(bus.clone(), tx, filter);
        for index in 0..8 {
            // A send with no receiver only happens if the task died early.
            let _ = bus.send(Notification::new("test.ping", json!({ "n": index })));
        }

        // Drain until the forwarder emits the gap it counted.
        let mut reported = None;
        for _ in 0..16 {
            match tokio::time::timeout(Duration::from_secs(5), rx.recv()).await {
                Ok(Some(ServerMessage::Notification(note))) if note.method == "stream.lagged" => {
                    reported = Some(note.params["skipped"].as_u64().unwrap_or(0));
                    break;
                }
                Ok(Some(_)) => continue,
                Ok(None) => break,
                Err(_) => panic!("the forwarder never reported the gap"),
            }
        }
        handle.abort();

        let skipped = reported.expect("the real Lagged arm must emit stream.lagged");
        assert!(skipped >= 1, "a gap has to name what it dropped");
        let after = BUS_LAG.snapshot();
        // `last_skipped` stores exactly what the arm passed, so this ties the
        // counter to the branch rather than to the test calling `lagged`.
        assert_eq!(
            after.1 as u64, skipped,
            "the counter must record the gap the arm saw"
        );
        // The counter is process-wide and tests run in parallel, so growth is
        // asserted rather than an exact delta.
        assert!(
            after.0 > before.0,
            "the Lagged arm must increment the lag count"
        );
    }
}

/// Coalesce provider fragments before they reach the notification bus. A fast
/// model emits hundreds of tiny deltas per second; sending each one allocates a
/// JSON value and wakes every subscriber. Flush on size, or after this interval
/// so the first tokens still appear promptly.
const STREAM_DELTA_BATCH_BYTES: usize = 8 * 1024;
const STREAM_DELTA_BATCH_INTERVAL: Duration = Duration::from_millis(50);

/// A call that may join a concurrent tool-batch segment. The permission
/// decision is computed before the segment starts so every parallel call
/// records exactly the decision that admitted it.
enum ParallelCall {
    Read(PermissionDecision),
}

/// Buffers streamed content and reasoning until a size or time threshold.
/// `finish_cancelled` and the stored assistant event already keep the full
/// text, so the bus only needs a coarse-grained view for live rendering.
struct DeltaBatcher<'a> {
    bus: &'a broadcast::Sender<Notification>,
    session_id: &'a str,
    turn_id: &'a str,
    content: String,
    reasoning: String,
    /// `None` until the first fragment is sent, which always flushes at once so
    /// the user sees the first token without waiting for the batch interval.
    last_flush: Option<Instant>,
}

impl<'a> DeltaBatcher<'a> {
    fn new(
        bus: &'a broadcast::Sender<Notification>,
        session_id: &'a str,
        turn_id: &'a str,
    ) -> Self {
        Self {
            bus,
            session_id,
            turn_id,
            content: String::new(),
            reasoning: String::new(),
            last_flush: None,
        }
    }

    fn push(&mut self, delta: crate::provider::StreamDelta<'_>) {
        match delta {
            crate::provider::StreamDelta::Content(text) => self.content.push_str(text),
            crate::provider::StreamDelta::Reasoning(text) => self.reasoning.push_str(text),
        }
        if self.content.len() + self.reasoning.len() >= STREAM_DELTA_BATCH_BYTES
            || self
                .last_flush
                .is_none_or(|at| at.elapsed() >= STREAM_DELTA_BATCH_INTERVAL)
        {
            self.flush();
        }
    }

    fn flush(&mut self) {
        if !self.content.is_empty() {
            self.send("message.delta", &self.content);
            self.content.clear();
        }
        if !self.reasoning.is_empty() {
            self.send("reasoning.delta", &self.reasoning);
            self.reasoning.clear();
        }
        self.last_flush = Some(Instant::now());
    }

    fn send(&self, method: &str, delta: &str) {
        let params = json!({
            "session_id": self.session_id,
            "turn_id": self.turn_id,
            "delta": delta,
        });
        let _ = self.bus.send(Notification::from_value(method, params));
    }
}

/// Streams a compaction summary while the summary model writes it. A
/// compaction used to appear as a finished block seconds after `/compact` (or
/// silently, in the middle of a turn), so the client had nothing to show in the
/// meantime. Batched like turn deltas: the summary is long, and one notification
/// per provider chunk would flood the bus.
struct CompactionStream<'a> {
    bus: &'a broadcast::Sender<Notification>,
    session_id: &'a str,
    text: String,
    last_flush: Option<Instant>,
}

impl<'a> CompactionStream<'a> {
    fn new(bus: &'a broadcast::Sender<Notification>, session_id: &'a str) -> Self {
        Self {
            bus,
            session_id,
            text: String::new(),
            last_flush: None,
        }
    }

    fn push(&mut self, delta: &str) {
        self.text.push_str(delta);
        if self.text.len() >= STREAM_DELTA_BATCH_BYTES
            || self
                .last_flush
                .is_none_or(|at| at.elapsed() >= STREAM_DELTA_BATCH_INTERVAL)
        {
            self.flush();
        }
    }

    fn flush(&mut self) {
        if self.text.is_empty() {
            return;
        }
        let delta = std::mem::take(&mut self.text);
        let params = json!({ "session_id": self.session_id, "delta": delta });
        let _ = self
            .bus
            .send(Notification::from_value("context.compacting", params));
        self.last_flush = Some(Instant::now());
    }
}

impl Drop for CompactionStream<'_> {
    /// The summary call can also fail after streaming most of its text; the
    /// client clears the block on `context.compact_failed`.
    fn drop(&mut self) {
        self.flush();
    }
}

/// True when a call is read-only at the risk-analysis level. This is used for
/// both the parallel segment and the earlier sub-agent overlap decision.
fn call_is_parallel_readonly(call: &ToolCall, cwd: &Path) -> bool {
    if tools::parallel_safe(&call.function.name) {
        return true;
    }
    if call.function.name != "exec_command" {
        return false;
    }
    serde_json::from_str::<Value>(&call.function.arguments)
        .ok()
        .is_some_and(|args| command_is_parallel_readonly(&args, cwd))
}

/// Codex-style yield window: how long `exec_command` waits before handing back
/// a session id. Kept inside the range the tool schema advertises.
fn yield_time(args: &Value, default_ms: u64) -> Duration {
    let ms = args
        .get("yield_time_ms")
        .and_then(Value::as_u64)
        .unwrap_or(default_ms)
        .clamp(250, 30_000);
    Duration::from_millis(ms)
}

/// `max_output_tokens` is approximate; four bytes per token matches the
/// context estimator and keeps the daemon's byte cap authoritative.
fn output_cap(args: &Value, default_bytes: usize) -> usize {
    args.get("max_output_tokens")
        .and_then(Value::as_u64)
        .map(|tokens| (tokens as usize).saturating_mul(4))
        .unwrap_or(default_bytes)
        .clamp(1, default_bytes)
}

fn format_process_output(output: &eix_core::ProcessOutput) -> String {
    // A `cat` of an image or archive decodes into replacement glyphs and NULs.
    // Say so instead of returning a context-sized block of noise.
    let mut text = if tools::looks_binary(&output.text) {
        format!(
            "(binary output: {} bytes; not shown. Use `od -c` or `xxd` for a hex view, or `view_image` for images.)",
            output.bytes
        )
    } else {
        compact_progress_frames(&output.text)
    };
    if text.is_empty() {
        text = if output.status.is_running() {
            "(no new output yet)".to_string()
        } else {
            "(no output)".to_string()
        };
    }
    if output.status.is_running() {
        let id = &output.process_id;
        let mut hint = format!("\n\n[session {id} is still running");
        if let Some(percent) = output.percent {
            hint.push_str(&format!(", {percent:.0}%"));
        }
        if let Some(eta) = output.eta_secs {
            hint.push_str(&format!(", about {} left", human_duration(eta)));
        } else if let Some(idle) = output.idle_secs.filter(|idle| *idle >= 10) {
            hint.push_str(&format!(", no output for {}", human_duration(idle)));
        }
        match output.next_check_secs {
            Some(next) if next > 0 => hint.push_str(&format!(
                ". Check again in ~{next}s or do other work first; don't poll in a loop. Use write_stdin with session_id {id:?}"
            )),
            _ => hint.push_str(&format!(
                "; use write_stdin with session_id {id:?} to poll or send input"
            )),
        }
        hint.push(']');
        text.push_str(&hint);
    } else {
        let code = output
            .exit_code
            .map(|code| code.to_string())
            .unwrap_or_else(|| "signal".to_string());
        text.push_str(&format!("\n\nexit code: {code}"));
    }
    if output.truncated {
        // The buffer keeps the start and the end; the middle is elided. Point
        // at a narrower read instead of pretending the output is complete or
        // claiming the start is gone.
        text.push_str(&format!(
            "\n[output truncated: {} bytes produced; the start and end are shown and the middle was elided. If the missing part matters, read that range once (`sed -n 'a,bp'` or `head`), don't rerun the whole command]",
            output.bytes
        ));
    }
    text
}

/// Progress bars redraw the same line with `\r`. Keeping every frame floods the
/// model's context (a single `curl` can emit thousands), so keep the newest
/// frame on each line and drop the rest.
fn compact_progress_frames(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for (index, line) in text.split('\n').enumerate() {
        if index > 0 {
            out.push('\n');
        }
        let trimmed = line.trim_end_matches('\r');
        let frame = trimmed.rsplit('\r').next().unwrap_or(trimmed);
        if !frame.is_empty() || !line.contains('\r') {
            out.push_str(frame);
        }
    }
    out
}

/// Short human duration for a progress hint.
fn human_duration(secs: u64) -> String {
    match secs {
        0..=59 => format!("{secs}s"),
        60..=3599 => format!("{}m {}s", secs / 60, secs % 60),
        _ => format!("{}h {}m", secs / 3600, (secs % 3600) / 60),
    }
}

/// The still-running process for an identical command in the same directory.
/// This is the common polling mistake: the model has a session id but reruns
/// the command instead of polling it with `write_stdin`.
fn duplicate_running<'a>(
    processes: &'a [eix_core::ProcessInfo],
    command: &str,
    cwd: &str,
) -> Option<&'a eix_core::ProcessInfo> {
    let command = command.trim();
    processes.iter().find(|process| {
        process.status.is_running() && process.cwd == cwd && process.command.trim() == command
    })
}

/// `eix doctor` note for an instruction sector over its threshold. The files and
/// the skill catalog are still sent whole: they carry the user's explicit
/// policy, and a silent cut leaves the model following half a rule. The note
/// names the likely causes so the user can decide what to trim.
fn instruction_sector_warning(tokens: usize, threshold: usize) -> Option<String> {
    (tokens > threshold).then(|| {
        let share = (tokens as f64 / threshold.max(1) as f64) * 100.0;
        format!(
            "warning  the instruction sector is {tokens} tokens, {share:.0}% of the \
             {threshold}-token budget for this sector; AGENTS.md files and the skill \
             catalog are sent in full, so shorten the project instructions or install \
             fewer skills to free the space"
        )
    })
}

/// Stable key for the short read-only result cache. Scheduling knobs do not
/// change the result, so a duplicate call with a different yield still hits.
fn read_cache_key(session_id: &str, cwd: &Path, command: &str, args: &Value) -> String {
    let mut stable = args.clone();
    if let Some(object) = stable.as_object_mut() {
        for key in [
            "yield_time_ms",
            "timeout_ms",
            "max_output_tokens",
            "justification",
            "prefix_rule",
        ] {
            object.remove(key);
        }
    }
    format!(
        "{session_id}\u{1f}{}\u{1f}{command}\u{1f}{stable}",
        cwd.display()
    )
}

/// Index of the last call that can change the workspace or daemon state.
/// Sub-agents may start once this call has finished: everything after it is
/// read-only (or another sub-agent start), so a child cannot observe a
/// half-applied mutation. `None` means the whole batch is safe to overlap.
fn last_agent_barrier(calls: &[ToolCall], cwd: &Path) -> Option<usize> {
    calls.iter().enumerate().rev().find_map(|(index, call)| {
        (call.function.name != "spawn_agent" && !call_is_parallel_readonly(call, cwd))
            .then_some(index)
    })
}

fn classifier_cache_key(
    session: &Session,
    tool: &str,
    args: &Value,
    decision: &PermissionDecision,
    intent: &str,
    model: &str,
) -> String {
    let mut hasher = DefaultHasher::new();
    session.id.hash(&mut hasher);
    session.cwd.hash(&mut hasher);
    tool.hash(&mut hasher);
    serde_json::to_string(args)
        .unwrap_or_default()
        .hash(&mut hasher);
    intent.hash(&mut hasher);
    model.hash(&mut hasher);
    decision.risk.level.as_str().hash(&mut hasher);
    for category in &decision.risk.categories {
        category.as_str().hash(&mut hasher);
    }
    format!("{:016x}", hasher.finish())
}

/// Apply a classifier verdict without giving it powers beyond `allow`/`ask`.
/// The reason is copied into the risk reasons so the approval card explains
/// why a call still needs confirmation.
fn apply_classifier_verdict(
    decision: &mut PermissionDecision,
    verdict: &crate::classifier::ClassifierVerdict,
) {
    if verdict.allow {
        decision.action = PermissionAction::Allow;
        decision.force_ask = false;
        decision.reason = format!("classifier allowed: {}", verdict.reason);
    } else {
        decision.reason = format!("classifier requested confirmation: {}", verdict.reason);
    }
    decision
        .risk
        .reasons
        .push(format!("classifier: {}", verdict.reason));
}

fn render_command_log(log: &crate::worktree::CommandLog) -> String {
    let command = format!("$ {}", log.command);
    let output = log.output.trim();
    if output.is_empty() {
        command
    } else {
        format!(
            "{command}\n{}",
            crate::integration::tail(output, INTEGRATION_LOG_CHARS)
        )
    }
}

fn render_command_logs(logs: &[crate::worktree::CommandLog]) -> String {
    if logs.is_empty() {
        return "(no remote commands; using the local base)".to_string();
    }
    logs.iter()
        .map(render_command_log)
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn render_rebase_recovery(recovery: &crate::worktree::RebaseRecovery) -> String {
    let short = |value: &str| value.chars().take(12).collect::<String>();
    let list = |items: &[String]| {
        if items.is_empty() {
            return "none".to_string();
        }
        let max = 8;
        let mut text = items
            .iter()
            .take(max)
            .cloned()
            .collect::<Vec<_>>()
            .join(", ");
        if items.len() > max {
            text.push_str(&format!(" (+{} more)", items.len() - max));
        }
        text
    };
    let mut text = format!(
        "integration recovered · stale rebase aborted\n\
         worktree: {}\n\
         branch: {}\n\
         onto: {}\n\
         HEAD: {}\n\
         conflicts: {}\n\
         staged: {}\n\
         unstaged: {}\n\
         backup: {}\n\
         backup ref: {}",
        recovery.worktree.display(),
        recovery.branch.as_deref().unwrap_or("(detached)"),
        recovery
            .onto
            .as_deref()
            .map(short)
            .unwrap_or_else(|| "(unknown)".into()),
        short(&recovery.head),
        list(&recovery.conflicts),
        list(&recovery.staged),
        list(&recovery.unstaged),
        recovery.backup_dir.display(),
        recovery.backup_ref.as_deref().unwrap_or("(none)"),
    );
    if let Some(patch) = recovery.backup_patch.as_deref() {
        text.push_str(&format!("\npatch: {}", patch.display()));
    }
    if let Some(files) = recovery.backup_files.as_deref() {
        text.push_str(&format!("\nfiles: {}", files.display()));
    }
    if !recovery.untracked.is_empty() {
        text.push_str(&format!(
            "\nuntracked files kept in place: {}",
            list(&recovery.untracked)
        ));
    }
    if recovery.had_work {
        text.push_str(
            "\n\nAny conflict resolution or staged edits were preserved in the backup above; the worktree was restored to the pre-rebase branch and integration continues without them. Reapply the backup if those edits were meant to land.",
        );
    } else {
        text.push_str("\n\nNo tracked rebase work was present; integration can continue.");
    }
    text
}

pub async fn run(config: Config, socket: PathBuf, data_dir: PathBuf) -> Result<()> {
    crate::log::init_from_env();
    fs::create_dir_all(&data_dir)
        .with_context(|| format!("cannot create data dir {}", data_dir.display()))?;
    Store::set_permissions(&data_dir)?;
    // Spill files live outside the workspace; register their root so the path
    // guard and the sandbox mount can reach them.
    eix_core::config::set_spill_root(&data_dir);

    let db_path = data_dir.join("eix.sqlite3");
    let store = Arc::new(Store::open(&db_path)?);
    Store::set_permissions(&db_path)?;
    let provider = arc_swap::ArcSwap::from_pointee(
        Provider::new(&config, &data_dir).map_err(|e| anyhow::anyhow!("{e}"))?,
    );
    let (bus, _) = broadcast::channel(2048);
    let snapshots = Snapshotter::new(data_dir.join("snapshots"));
    let staging = Staging::new(data_dir.join("staging"));
    let processes = Arc::new(ProcessRegistry::new(
        Arc::clone(&store),
        bus.clone(),
        data_dir.clone(),
    ));
    let blobs = BlobStore::new(data_dir.join("blobs"), config.images.clone());
    let memory = MemoryStore::with_max_chars(data_dir.join("memory"), config.memory.max_chars);
    let subagent_concurrency = config.tools.max_parallel_subagents;
    let plugins =
        crate::plugin::PluginManager::new(Arc::clone(&store), data_dir.clone(), bus.clone());
    plugins.load(&config).await;
    let asr = Arc::new(crate::asr::Manager::new(bus.clone()));
    let (project_wake, project_wake_rx) = ProjectWake::new(PROJECT_WAKE_CAPACITY);
    let daemon = Arc::new(Daemon {
        store,
        data_dir: data_dir.clone(),
        socket: socket.clone(),
        build: eix_core::build_version!().to_string(),
        exe: std::env::current_exe().unwrap_or_default(),
        exe_sha256: std::env::current_exe()
            .ok()
            .and_then(|exe| eix_core::doctor::sha256_file(&exe))
            .unwrap_or_default(),
        started_at_ms: eix_core::now_ms() as u64,
        config_loaded_at_ms: std::sync::atomic::AtomicU64::new(eix_core::now_ms() as u64),
        config_path: config
            .explicit_path
            .clone()
            .unwrap_or_else(eix_core::config::default_config_path),
        provider,
        config: arc_swap::ArcSwap::from_pointee(config),
        model_override: arc_swap::ArcSwap::from_pointee(None),
        auth: crate::auth::Store::under_data_dir(&data_dir),
        subagent_concurrency: AtomicUsize::new(subagent_concurrency),
        bus,
        blobs,
        blob_gc_running: AtomicBool::new(false),
        memory,
        started: Instant::now(),
        snapshots,
        snapshot_lock: Mutex::new(()),
        rewind_lock: Mutex::new(()),
        staging,
        processes,
        mcp: Mutex::new(crate::mcp::McpSet::new(data_dir.join("oauth").join("mcp"))),
        plugins,
        asr,
        lsp: Mutex::new(crate::lsp::LspSet::new()),
        todos: Mutex::new(HashMap::new()),
        task_dispatch: Mutex::new(()),
        task_dispatch_wake: Notify::new(),
        coordinator_lock: Mutex::new(()),
        project_wake,
        project_reported: std::sync::Mutex::new(HashMap::new()),
        pending_wakes: std::sync::Mutex::new(HashMap::new()),
        report_only_turns: std::sync::Mutex::new(HashMap::new()),
        board_reads: std::sync::Mutex::new(HashMap::new()),
        turns: Mutex::new(HashMap::new()),
        static_context: crate::context::StaticContextCache::new(),
        turn_ledger_cache: std::sync::Mutex::new(Vec::new()),
        turn_ledger_full_reads: AtomicUsize::new(0),
        goal_waiters: std::sync::Mutex::new(HashSet::new()),
        finished_turns: std::sync::Mutex::new(HashMap::new()),
        idempotent: std::sync::Mutex::new(HashMap::new()),
        worktree_creating: Mutex::new(HashSet::new()),
        integration_lock: Mutex::new(()),
        approvals: Mutex::new(HashMap::new()),
        approval_queue: Mutex::new(HashMap::new()),
        write_locks: WriteLocks::default(),
        always: Mutex::new(HashMap::new()),
        inputs: Mutex::new(HashMap::new()),
        btws: Mutex::new(HashMap::new()),
        notified: std::sync::Mutex::new(HashMap::new()),
        temporary_modes: std::sync::Mutex::new(HashMap::new()),
        skill_tools: Mutex::new(HashMap::new()),
        token_scales: std::sync::Mutex::new(HashMap::new()),
        compactions: std::sync::Mutex::new(HashMap::new()),
        compaction_guards: std::sync::Mutex::new(HashMap::new()),
        new_context_requests: std::sync::Mutex::new(HashSet::new()),
        model_catalog: Mutex::new(ModelCatalogCache::default()),
        context_limits: crate::context_limits::ContextLimits::load(&data_dir),
        classifier_cache: Mutex::new(HashMap::new()),
        read_cache: Mutex::new(ReadCache::default()),
        prompt_cache: Mutex::new(PromptCache::default()),
        ledger_info_cache: std::sync::Mutex::new(HashMap::new()),
        last_context_emit: std::sync::Mutex::new(HashMap::new()),
        workspace_summaries: Mutex::new(HashMap::new()),
        config_rev: AtomicUsize::new(0),
        self_config_write: AtomicBool::new(false),
        pairing: std::sync::Mutex::new(HashMap::new()),
        pairing_failures: std::sync::Mutex::new(PairingFailures::default()),
        share_sessions: std::sync::Mutex::new(HashMap::new()),
        share_failures: std::sync::Mutex::new(HashMap::new()),
    });
    let restored = daemon.staging.load();
    if restored > 0 {
        crate::log_info!("eixd: restored {restored} staged patch(es)");
    }
    daemon.recover().await;
    // Pause goals from an earlier boot and drop their queued continuations
    // before resume_queues can start them.
    daemon.resume_goals();
    daemon.resume_queues();
    // One queue owner per daemon. It serializes merges so a session branch is
    // never rebased while another session is updating the base worktree.
    let integration = Arc::clone(&daemon);
    tokio::spawn(async move {
        integration.integration_loop().await;
    });
    // `/loop` and `/schedule` prompts are due checks, not a second queue: the
    // loop only submits when the session is idle, so a long turn slides the
    // next fire instead of stacking prompts.
    let scheduler = Arc::clone(&daemon);
    tokio::spawn(async move {
        scheduler.schedule_loop().await;
    });
    // The queue is not owned by a coordinator turn: a conflicting task ending
    // must release work immediately.
    let dispatch = Arc::clone(&daemon);
    tokio::spawn(async move {
        dispatch.task_dispatch_loop().await;
    });
    // Terminal tasks and cancellations append a note; this turns that note into
    // a coordinator turn. The daemon does not poll the board on a timer.
    let wake = Arc::clone(&daemon);
    tokio::spawn(async move {
        wake.coordinator_wake_loop(project_wake_rx).await;
    });
    if let Ok(report) = daemon.gc_blobs().await {
        if report.removed > 0 {
            crate::log_info!(
                "eixd: removed {} orphaned image blob(s), {} bytes",
                report.removed,
                report.removed_bytes
            );
        }
    }
    // Retention and the size cap should also apply to a long-running daemon,
    // not only on restart/session deletion.
    let blob_gc = Arc::clone(&daemon);
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(6 * 60 * 60)).await;
            match blob_gc.gc_blobs().await {
                Ok(report) if report.removed > 0 => crate::log_info!(
                    "eixd: removed {} orphaned image blob(s), {} bytes",
                    report.removed,
                    report.removed_bytes
                ),
                Ok(_) => {}
                Err(err) => crate::log_error!("eixd: image blob gc failed: {err:#}"),
            }
        }
    });

    // Retention on the same schedule as blob GC. A long-lived daemon otherwise
    // never trims sessions, logs or credentials until the next restart.
    let retention = Arc::clone(&daemon);
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(60 * 60)).await;
            match retention.sweep_retention().await {
                Ok(report) if !report.is_empty() => crate::log_info!(
                    "eixd: retention removed {} session(s), {} snapshot(s), {} over-cap \
                     snapshot(s), {} process log(s), {} credential(s), {} rotated log(s)",
                    report.sessions,
                    report.snapshots,
                    report.trimmed,
                    report.process_logs,
                    report.credentials,
                    report.rotated_logs
                ),
                Ok(_) => {}
                Err(err) => crate::log_error!("eixd: retention sweep failed: {err:#}"),
            }
        }
    });

    // Checkpoint the WAL while the daemon is idle instead of leaving the
    // automatic checkpoint to interrupt a turn's write. `PASSIVE` never waits
    // for a reader and never truncates, so it is safe beside live queries;
    // retention still truncates hourly.
    let checkpoint = Arc::clone(&daemon);
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(60)).await;
            if !checkpoint.turns.lock().await.is_empty() {
                continue;
            }
            if let Err(err) = checkpoint.store.checkpoint_passive() {
                crate::log_warn!("eixd: idle WAL checkpoint failed: {err:#}");
            }
        }
    });

    // Write locks are leased for one write. A permit whose `Drop` never runs —
    // a killed worker, a panicked scope, a task cancelled mid-write — would
    // otherwise pin the file forever. The reaper reclaims past the deadline and
    // reports the holder; `try_acquire` runs the same reclaim inline, so a path
    // still frees up even if this loop is somehow not running.
    let locks = Arc::clone(&daemon);
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(2)).await;
            for warning in locks.write_locks.reap() {
                crate::log_warn!("eixd: {warning}");
            }
            // A finished or cancelled task must not keep steering placement
            // through a lease row nobody will release.
            match locks.store.expire_task_leases() {
                Ok(0) => {}
                Ok(removed) => crate::log_warn!("eixd: expired {removed} stale task lease(s)"),
                Err(err) => crate::log_error!("eixd: task lease expiry failed: {err:#}"),
            }
        }
    });

    // Hot reload: poll the files the config was assembled from. A parse error
    // keeps the old config and surfaces on `config.error`; the next edit
    // retries. Polling (instead of inotify) keeps the dependency footprint
    // small and works on every platform.
    if !daemon.config.load().watch_paths.is_empty() {
        let watcher = Arc::clone(&daemon);
        tokio::spawn(async move {
            let mut last = watcher.config_mtimes();
            loop {
                tokio::time::sleep(Duration::from_secs(2)).await;
                let now = watcher.config_mtimes();
                if now == last {
                    continue;
                }
                // `plugin.settings.set` sets this before it writes the config.
                // Only consume the marker for an actual change, so a stale flag
                // cannot swallow the next external edit.
                if watcher.self_config_write.swap(false, Ordering::SeqCst) {
                    last = now;
                    continue;
                }
                match watcher.reload_config().await {
                    Ok(paths) => {
                        watcher.emit_value(
                            "config.reloaded",
                            json!({
                                "paths": paths,
                                "max_parallel_subagents": watcher
                                    .subagent_concurrency
                                    .load(Ordering::Relaxed),
                            }),
                        );
                        crate::log_info!("eixd: config reloaded");
                    }
                    Err(err) => {
                        watcher.emit_value("config.error", json!({ "error": err.to_string() }));
                        crate::log_error!("eixd: config reload failed: {err:#}");
                    }
                }
                last = watcher.config_mtimes();
            }
        });
    }

    // The local transport is a socket file on Unix and a named pipe on
    // Windows; `socket` stays the installation identity in both cases, so
    // `--socket` keeps its meaning.
    let endpoint = crate::endpoint::local_endpoint(&socket)?;
    #[cfg(unix)]
    prepare_socket(&socket)?;
    let mut listener = eix_core::transport::bind(&endpoint)
        .await
        .with_context(|| format!("cannot bind {endpoint}"))?;
    #[cfg(unix)]
    Store::set_permissions(&socket)?;

    crate::log_info!(
        "eixd {} listening on {}",
        env!("CARGO_PKG_VERSION"),
        listener.local_address()
    );
    crate::log_info!("  model  {}", daemon.default_model());
    crate::log_info!(
        "  api    {}",
        redact(&daemon.config.load().default_provider().base_url)
    );
    crate::log_info!("  data   {}", db_path.display());

    // Optional HTTP transport. Like TCP it is off unless configured and every
    // route except `/health` requires the shared token.
    let http_addr = daemon
        .config
        .load()
        .server
        .http
        .as_deref()
        .map(str::trim)
        .filter(|addr| !addr.is_empty())
        .map(str::to_string);
    if let Some(addr) = http_addr {
        let token = daemon
            .config
            .load()
            .server
            .token
            .clone()
            .unwrap_or_default();
        if token.trim().is_empty() {
            bail!("server.http is configured but server.token is empty");
        }
        let listener = TcpListener::bind(&addr)
            .await
            .with_context(|| format!("cannot bind http {addr}"))?;
        let local = listener.local_addr()?;
        crate::log_info!("  http   {local} (token required)");
        if !local.ip().is_loopback() {
            crate::log_warn!(
                "eixd: warning: http {local} is not loopback; traffic is plaintext and \
                 protected only by the shared token. Use an SSH tunnel or a TLS proxy."
            );
        }
        let daemon = Arc::clone(&daemon);
        tokio::spawn(async move {
            crate::http::serve(daemon, listener, token).await;
        });
    }

    // Optional remote attach. Off unless configured, because a TCP port does
    // not have the Unix socket's filesystem permissions; every connection must
    // authenticate with `server.token` before any other request is answered.
    let tcp_addr = daemon
        .config
        .load()
        .server
        .tcp
        .as_deref()
        .map(str::trim)
        .filter(|addr| !addr.is_empty())
        .map(str::to_string);
    if let Some(addr) = tcp_addr {
        let token = daemon
            .config
            .load()
            .server
            .token
            .clone()
            .unwrap_or_default();
        if token.trim().is_empty() {
            bail!("server.tcp is configured but server.token is empty");
        }
        let tcp = TcpListener::bind(&addr)
            .await
            .with_context(|| format!("cannot bind tcp {addr}"))?;
        let local = tcp.local_addr()?;
        crate::log_info!("  tcp    {local} (token required)");
        if !local.ip().is_loopback() {
            crate::log_warn!(
                "eixd: warning: tcp {local} is not loopback; traffic is plaintext and \
                 protected only by the shared token. Use an SSH tunnel or a TLS proxy."
            );
        }
        let daemon = Arc::clone(&daemon);
        let connections = Arc::new(Semaphore::new(MAX_REMOTE_CONNECTIONS));
        tokio::spawn(async move {
            loop {
                let Ok(permit) = Arc::clone(&connections).acquire_owned().await else {
                    break;
                };
                let Ok((stream, _)) = tcp.accept().await else {
                    break;
                };
                let daemon = Arc::clone(&daemon);
                let token = token.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    daemon.serve(stream, Transport::Tcp, Some(token)).await;
                });
            }
        });
    }

    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => break,
            // Windows has no SIGINT for a closed console or a logoff; the hook
            // sets a flag and this side polls it, so the shutdown path below
            // (kill children, flush state) still runs. Off Windows this future
            // never resolves.
            _ = crate::winservice::shutdown_requested() => break,
            accepted = listener.accept() => {
                let stream = accepted.context("accept failed")?;
                let daemon = Arc::clone(&daemon);
                tokio::spawn(async move {
                    daemon.serve(stream, Transport::Unix, None).await;
                });
            }
        }
    }

    // Only Unix leaves a socket file behind; a named pipe disappears with its
    // last handle.
    #[cfg(unix)]
    let _ = fs::remove_file(&socket);
    // Background processes are children of this daemon; take them with us.
    daemon.processes.kill_all().await;
    daemon.plugins.shutdown().await;
    Ok(())
}

/// Remove a stale socket, but never steal one from a live daemon.
///
/// Windows binds a named pipe, which leaves no file behind, so only the Unix
/// listener calls this.
#[cfg(unix)]
fn prepare_socket(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("cannot create socket dir {}", parent.display()))?;
        Store::set_permissions(parent)?;
    }
    if path.exists() {
        match std::os::unix::net::UnixStream::connect(path) {
            Ok(_) => bail!(
                "another eixd is already listening at {} (set EIX_SOCKET to use a different one)",
                path.display()
            ),
            Err(_) => {
                fs::remove_file(path)
                    .with_context(|| format!("cannot remove stale socket {}", path.display()))?;
            }
        }
    }
    Ok(())
}

/// What a mutating call is about to change. `apply_patch` carries its targets
/// in the patch document, so the caller resolves them before the snapshot.
enum SnapshotTargets<'a> {
    None,
    Patch(&'a [tools::PatchOp]),
}

/// How long one file may stay locked before the daemon reclaims it.
///
/// A single write is milliseconds; a formatter or a slow disk is seconds. Ten
/// seconds is far beyond any healthy write, so crossing it means the holder is
/// stuck or gone, and the path is worth reclaiming rather than waiting on.
const WRITE_LOCK_TTL: Duration = Duration::from_secs(10);

/// A write that holds its files longer than this is worth one log line: with
/// the permit wrapped around the write alone, a healthy hold is milliseconds,
/// so crossing this means the window grew again.
const WRITE_LOCK_HOLD_WARN: Duration = Duration::from_secs(2);

/// One file's live lock.
struct HeldLock {
    owner: LockOwner,
    /// When the reaper may reclaim this path. Refreshed by same-owner re-entry.
    deadline: Instant,
    /// Set once the "held a long time" line has been emitted, so a slow write
    /// is reported once rather than on every sweep.
    warned: bool,
    /// Re-entry count. A nested or repeated write by the same owner increments
    /// this instead of blocking on itself.
    refs: usize,
}

#[derive(Default)]
struct WriteLocks {
    /// Files a live permit holds right now, with the owner that took them. This
    /// map is the authority: admission is a change here, never a blocking wait
    /// on a per-file mutex, so a stuck holder can always be reclaimed.
    held: std::sync::Mutex<HashMap<PathBuf, HeldLock>>,
    /// TTL override for tests; zero means [`WRITE_LOCK_TTL`].
    ttl_ms: AtomicUsize,
    /// Override for the "held too long" line; zero means
    /// [`WRITE_LOCK_HOLD_WARN`].
    hold_warn_ms: AtomicUsize,
    /// How many slow-hold lines were emitted, so a test can count them
    /// without reading the daemon log.
    hold_warnings: AtomicUsize,
}

/// Who holds a lock. The board and `task.list` report these, so the owner is
/// the real task and session rather than a display string.
#[derive(Clone)]
struct LockOwner {
    /// Short label used in contention errors, e.g. the task id.
    label: String,
    task_id: String,
    session_id: String,
}

/// One write's file locks. Dropping it releases them, on every exit path.
struct WritePermit<'a> {
    locks: &'a WriteLocks,
    paths: Vec<PathBuf>,
    /// When the write was admitted, so the release can report the real window
    /// and not just the fact that a lock existed.
    since: Instant,
}

impl WritePermit<'_> {
    /// How long this permit has been held. A healthy write is milliseconds;
    /// anything longer means the window grew past the write again.
    fn held_for(&self) -> Duration {
        self.since.elapsed()
    }
}

impl Drop for WritePermit<'_> {
    fn drop(&mut self) {
        let held = self.held_for();
        self.locks.release(&self.paths);
        if held >= self.locks.hold_warn() {
            self.locks.hold_warnings.fetch_add(1, Ordering::SeqCst);
            crate::log_warn!(
                "eixd: write lock held for {}ms across {} file(s); the permit is meant to cover the write alone",
                held.as_millis(),
                self.paths.len()
            );
        }
    }
}

/// Why an admission attempt did not grant the files.
enum Admission {
    Granted,
    Blocked { path: PathBuf, holder: String },
}

impl WriteLocks {
    /// A clock and a TTL, so a test can reclaim without waiting a real minute.
    #[cfg(test)]
    fn with_ttl(ttl: Duration) -> Self {
        let locks = Self::default();
        locks
            .ttl_ms
            .store(ttl.as_millis().max(1) as usize, Ordering::SeqCst);
        locks
    }

    fn ttl(&self) -> Duration {
        match self.ttl_ms.load(Ordering::SeqCst) {
            0 => WRITE_LOCK_TTL,
            ms => Duration::from_millis(ms as u64),
        }
    }

    /// Emit a one-line warning this far into a hold, while it is still healthy.
    fn warn_after(&self) -> Duration {
        self.ttl() * 7 / 10
    }

    /// How long a permit may be held before the release reports it. Separate
    /// from the TTL: the TTL reclaims a stuck holder, this surfaces a permit
    /// that is being held far past the write it was meant to cover.
    fn hold_warn(&self) -> Duration {
        match self.hold_warn_ms.load(Ordering::SeqCst) {
            0 => WRITE_LOCK_HOLD_WARN,
            ms => Duration::from_millis(ms as u64),
        }
    }

    /// Files currently locked, with their owner, for the task board.
    fn held_paths(&self) -> Vec<(PathBuf, LockOwner)> {
        let mut held: Vec<(PathBuf, LockOwner)> = self
            .held
            .lock()
            .map(|held| {
                held.iter()
                    .map(|(path, lock)| (path.clone(), lock.owner.clone()))
                    .collect()
            })
            .unwrap_or_default();
        held.sort_by(|left, right| left.0.cmp(&right.0));
        held
    }

    /// Take the per-file locks a write needs, or explain who holds them.
    ///
    /// All-or-nothing under one mutex: the files are either all granted right
    /// now or none are. There is no partial acquisition, so no caller ever
    /// holds one file while waiting for another and a cycle cannot form —
    /// whatever order the caller named the paths in.
    ///
    /// A path whose hold is past its deadline is reclaimed here rather than
    /// waited out, so acquisition makes progress even if the reaper is not
    /// running. A repeated request from the owner that already holds the file
    /// is granted immediately and bumps a refcount instead of blocking on
    /// itself.
    fn admit(&self, paths: &[PathBuf], owner: &LockOwner) -> (Admission, Vec<String>) {
        let now = Instant::now();
        let mut warnings = Vec::new();
        let mut held = match self.held.lock() {
            Ok(held) => held,
            Err(err) => err.into_inner(),
        };
        // Reclaim before judging, so a dead holder never blocks a live write.
        expired(&mut held, now, &mut warnings);

        // No concrete file named: a command whose targets cannot be proven, or
        // a directory target. Locking the directory here would block every
        // unrelated write beneath it, so take nothing. The file still cannot be
        // written behind another worker's back — the concurrent writer holds its
        // own concrete path — and this is the smallest lock that is still sound.
        if paths.is_empty() {
            return (Admission::Granted, warnings);
        }

        // Judge the whole set first: nothing is taken unless everything is free.
        for path in paths {
            if let Some(lock) = held.get(path) {
                if lock.owner.same_owner(owner) {
                    continue;
                }
                return (
                    Admission::Blocked {
                        path: path.clone(),
                        holder: lock.owner.label.clone(),
                    },
                    warnings,
                );
            }
        }
        for path in paths {
            match held.get_mut(path) {
                // Same owner: one more reference, and the hold starts over.
                Some(lock) => {
                    lock.refs += 1;
                    lock.deadline = now + self.ttl();
                    lock.warned = false;
                }
                None => {
                    held.insert(
                        path.clone(),
                        HeldLock {
                            owner: owner.clone(),
                            deadline: now + self.ttl(),
                            warned: false,
                            refs: 1,
                        },
                    );
                }
            }
        }
        (Admission::Granted, warnings)
    }

    /// Build the permit for an admission that already succeeded.
    fn granted(&self, paths: Vec<PathBuf>) -> WritePermit<'_> {
        WritePermit {
            locks: self,
            paths,
            since: Instant::now(),
        }
    }

    /// Drop one reference to each path; the last one frees it.
    fn release(&self, paths: &[PathBuf]) {
        if let Ok(mut held) = self.held.lock() {
            for path in paths {
                if let Some(lock) = held.get_mut(path) {
                    lock.refs = lock.refs.saturating_sub(1);
                    if lock.refs == 0 {
                        held.remove(path);
                    }
                }
            }
        }
    }

    /// Release every file a task or session still holds.
    ///
    /// A terminal task must not keep a path even if its permit is somehow still
    /// alive: the task is not writing any more. Called on done/failed/cancelled
    /// and when a session goes away.
    fn release_owner(&self, task_id: &str, session_id: &str) -> Vec<PathBuf> {
        let mut released = Vec::new();
        if let Ok(mut held) = self.held.lock() {
            held.retain(|path, lock| {
                let mine = (!task_id.is_empty() && lock.owner.task_id == task_id)
                    || (!session_id.is_empty() && lock.owner.session_id == session_id);
                if mine {
                    released.push(path.clone());
                }
                !mine
            });
        }
        released
    }

    /// Reclaim expired holds and warn about ones close to their deadline.
    ///
    /// Both returned kinds of line are meant for the daemon log; the reaper
    /// spawns this on a timer, and `admit` runs the same reclaim inline.
    fn reap(&self) -> Vec<String> {
        let now = Instant::now();
        let mut warnings = Vec::new();
        if let Ok(mut held) = self.held.lock() {
            expired(&mut held, now, &mut warnings);
            let warn_after = self.warn_after();
            for (path, lock) in held.iter_mut() {
                // Time left before the deadline; a healthy slow write is
                // reported once when only a third of the TTL remains.
                let left = lock.deadline.saturating_duration_since(now);
                if !lock.warned && left <= self.ttl().saturating_sub(warn_after) {
                    lock.warned = true;
                    warnings.push(format!(
                        "write lock on {} held by task {} (session {}) is near its TTL; still healthy",
                        path.display(),
                        lock.owner.task_id,
                        &lock.owner.session_id[..lock.owner.session_id.len().min(8)]
                    ));
                }
            }
        }
        warnings
    }

    /// Take the locks a write needs, giving up after `wait`.
    async fn try_acquire<'a>(
        &'a self,
        cwd: &Path,
        paths: &[PathBuf],
        owner: &LockOwner,
        wait: Duration,
    ) -> Result<WritePermit<'a>> {
        // Normalise first: `./a` and `a`, `a/b` and `a//b` must be one key, or
        // two callers could name the same file differently and both proceed.
        let paths = normalize_lock_paths(cwd, paths);
        let deadline = tokio::time::Instant::now() + wait;
        let mut backoff = Duration::from_millis(20);
        loop {
            let (admission, warnings) = self.admit(&paths, owner);
            for warning in warnings {
                crate::log_warn!("eixd: {warning}");
            }
            match admission {
                Admission::Granted => return Ok(self.granted(paths)),
                Admission::Blocked { path, holder } => {
                    if tokio::time::Instant::now() >= deadline {
                        anyhow::bail!(
                            "another write by {holder} holds {}; retry or route the task elsewhere",
                            path.display()
                        );
                    }
                }
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            tokio::time::sleep(backoff.min(remaining)).await;
            backoff = (backoff * 2).min(Duration::from_millis(100));
        }
    }
}

/// Remove every hold past its deadline, recording why.
fn expired(held: &mut HashMap<PathBuf, HeldLock>, now: Instant, warnings: &mut Vec<String>) {
    held.retain(|path, lock| {
        if now < lock.deadline {
            return true;
        }
        warnings.push(format!(
            "reclaimed write lock on {} held by task {} (session {}): past its {}s deadline",
            path.display(),
            lock.owner.task_id,
            &lock.owner.session_id[..lock.owner.session_id.len().min(8)],
            WRITE_LOCK_TTL.as_secs()
        ));
        false
    });
}

/// One stable key per file: absolute, `./` and `//` folded away.
fn normalize_lock_paths(cwd: &Path, paths: &[PathBuf]) -> Vec<PathBuf> {
    let mut keys: Vec<PathBuf> = paths
        .iter()
        .map(|path| {
            let joined = if path.is_absolute() {
                path.clone()
            } else {
                cwd.join(path)
            };
            let mut out = PathBuf::new();
            for part in joined.components() {
                match part {
                    std::path::Component::CurDir => {}
                    other => out.push(other),
                }
            }
            out
        })
        .collect();
    keys.sort();
    keys.dedup();
    keys
}

impl LockOwner {
    /// Whether two owners are the same writer.
    fn same_owner(&self, other: &Self) -> bool {
        self.task_id == other.task_id
            && self.session_id == other.session_id
            && self.label == other.label
    }
}

pub(crate) struct Daemon {
    store: Arc<Store>,
    /// Where the daemon keeps its database, snapshots and blobs. Reported by
    /// `doctor.report`.
    data_dir: PathBuf,
    /// Unix socket the daemon is listening on, also for diagnostics.
    socket: PathBuf,
    /// Build identity of this binary, from `build.rs`.
    build: String,
    /// Executable and digest captured at startup. `eix doctor` compares them
    /// with the file on disk to tell "restart to upgrade" from "already new".
    exe: PathBuf,
    exe_sha256: String,
    /// Unix ms when this process started.
    started_at_ms: u64,
    /// Unix ms when the in-memory config was last replaced.
    config_loaded_at_ms: std::sync::atomic::AtomicU64,
    /// Config file the daemon loaded, for the "config is newer" check.
    config_path: PathBuf,
    provider: arc_swap::ArcSwap<Provider>,
    config: arc_swap::ArcSwap<Config>,
    /// Runtime default model set with `model.use`. `None` follows the config;
    /// sessions with their own pinned model ignore this either way.
    model_override: arc_swap::ArcSwap<Option<String>>,
    /// API keys and OAuth tokens written by `eix auth login`.
    auth: crate::auth::Store,
    /// Runtime cap for concurrent `spawn_agent` calls. Initialized from
    /// `[tools] max_parallel_subagents` and reset by config reload; the TUI can
    /// override it until the next reload or daemon restart.
    subagent_concurrency: AtomicUsize,
    pub(crate) bus: broadcast::Sender<Notification>,
    /// Prompt images, content-addressed on disk.
    blobs: BlobStore,
    /// Set while a background blob GC is running. Deletions arrive in bursts
    /// (one per session) and a second concurrent sweep would rescan the event
    /// table for the same result.
    blob_gc_running: AtomicBool,
    /// Cross-session project notes, injected as a fixed context sector.
    memory: MemoryStore,
    started: Instant,
    /// Pre-execution snapshots for mutating tools.
    snapshots: Snapshotter,
    /// Serializes snapshot capture/pruning. File snapshots are cheap, but
    /// pruning is not safe while another capture is creating its directory;
    /// holding this only around the snapshot (not the mutation) keeps writes to
    /// different files concurrent.
    snapshot_lock: Mutex<()>,
    /// Serializes `/rewind` and `/redo` so a round number and its pre-rewind
    /// snapshot cannot be allocated twice.
    rewind_lock: Mutex<()>,
    /// Staged patch proposals, the session shadow workspace.
    staging: Staging,
    /// Background processes started with `exec_command`.
    processes: Arc<ProcessRegistry>,
    /// Lazily started MCP servers and their tools.
    mcp: Mutex<crate::mcp::McpSet>,
    /// Out-of-process server plugins and their contributions.
    plugins: Arc<crate::plugin::PluginManager>,
    /// Speech-to-text utterances. Independent of sessions except for routing
    /// events, so the UI can dictate without an active turn.
    pub(crate) asr: Arc<crate::asr::Manager>,
    lsp: Mutex<crate::lsp::LspSet>,
    /// Model-managed task lists, keyed by session. In-memory: a daemon
    /// restart clears them.
    todos: Mutex<HashMap<SessionId, Vec<eix_core::TodoItem>>>,
    /// Serializes routing decisions. A manual `route_task` and the background
    /// dispatcher can see the same queued row; without this both would hand it
    /// to a worker.
    task_dispatch: Mutex<()>,
    /// Wakes the task dispatcher as soon as a task is created, finishes, or is
    /// cancelled, instead of waiting for the fallback timer.
    task_dispatch_wake: Notify,
    /// Serializes coordinator creation so two sessions created at once cannot
    /// create two coordinators for one project.
    coordinator_lock: Mutex<()>,
    /// Project ids whose coordinator should be woken with a fresh board. A
    /// channel lets synchronous completion paths notify without holding an
    /// `Arc<Daemon>`. The reason decides whether the turn may route new work.
    project_wake: ProjectWake,
    /// Last timestamp already included in a coordinator wake. Prevents the same
    /// finished task from being re-reported on every wake.
    project_reported: std::sync::Mutex<HashMap<String, i64>>,
    /// Reported projects whose coordinator was busy. The wake is replayed when
    /// that turn ends, so a completion landing during a user turn is not lost.
    pending_wakes: std::sync::Mutex<HashMap<String, WakeReason>>,
    /// Turns started automatically to report verified `Done` work. They are
    /// report-only: board reads, shell/file inspection and verification spawns
    /// are refused so a finished batch cannot grow a second checking round. A
    /// `spawn_task` that declares a write set is new work and stays allowed.
    report_only_turns: std::sync::Mutex<HashMap<SessionId, String>>,
    /// Last turn in which each coordinator called `list_tasks`, with its count.
    /// The board is already injected at turn start, so a second call is polling.
    board_reads: std::sync::Mutex<HashMap<SessionId, (String, u32)>>,
    /// In-flight turns, used for busy checks and cancellation.
    turns: Mutex<HashMap<SessionId, Arc<crate::cancel::Cancel>>>,
    /// Per-daemon static context cache. A process-level static used to let
    /// several daemon instances (each e2e test) share entries and counters.
    static_context: crate::context::StaticContextCache,
    /// Per-daemon turn-start ledger cache: last event snapshot and ledger per
    /// session, so the next turn appends instead of rereading the whole log.
    turn_ledger_cache: std::sync::Mutex<Vec<context::TurnLedgerCache>>,
    /// Full-log turn ledger reads for this daemon, asserted by cache tests.
    turn_ledger_full_reads: AtomicUsize,
    /// Sessions with a background-wake watcher already running for an active
    /// goal, keyed by kind (`goal-shell:<session>`, `goal-child:<session>`).
    goal_waiters: std::sync::Mutex<HashSet<String>>,
    /// Last `turn.completed` payload per session. `session.wait` consults it so
    /// a waiter that arrives just after a turn ended returns immediately
    /// instead of blocking until some later turn finishes.
    finished_turns: std::sync::Mutex<HashMap<SessionId, Value>>,
    /// Results of REST calls carrying an `Idempotency-Key`, so a client that
    /// retries after a timeout gets the original answer instead of a second
    /// prompt. Bounded and short-lived: it only needs to outlive one retry.
    idempotent: std::sync::Mutex<HashMap<String, (u16, Value, Instant)>>,
    /// Sessions with an explicit worktree creation in flight, so two
    /// concurrent requests cannot create two branches.
    worktree_creating: Mutex<HashSet<SessionId>>,
    /// Serializes "queue claims a ready item" against "prompt resets the item
    /// to pending and registers a turn". Without it the rebase can begin in
    /// the gap between those two operations.
    integration_lock: Mutex<()>,
    /// Tool calls blocked on a user decision, keyed by session. A forwarded
    /// sub-agent request is filed under its parent's session, so the parent UI
    /// is the only approval surface.
    approvals: Mutex<HashMap<SessionId, PendingApproval>>,
    /// Approval requests waiting behind the card currently shown for a session.
    approval_queue: Mutex<HashMap<SessionId, VecDeque<ApprovalRequest>>>,
    /// Per-workspace mutexes that serialize mutating sub-agent calls. Keyed by
    /// canonical cwd so unrelated repositories never block each other. The
    /// map lock is synchronous: it only guards lookup/insert.
    write_locks: WriteLocks,
    /// Session-scoped rules created by "Always allow" on the approval card.
    always: Mutex<HashMap<SessionId, Vec<PermissionRule>>>,
    /// `request_user_input` questions blocked on an answer, keyed by session.
    inputs: Mutex<HashMap<SessionId, PendingInput>>,
    /// In-flight `/btw` side questions, keyed by session (for cancellation).
    btws: Mutex<HashMap<SessionId, Arc<crate::cancel::Cancel>>>,
    /// Last attention notification per session, for the cooldown.
    notified: std::sync::Mutex<HashMap<SessionId, Instant>>,
    /// In-memory mode overrides set with `temporary: true`. They last until
    /// the daemon restarts or the mode is changed again.
    temporary_modes: std::sync::Mutex<HashMap<SessionId, SessionMode>>,
    /// Tools allowed by skills loaded with `use_skill`, unioned per session.
    /// Cleared when a new user prompt starts.
    skill_tools: Mutex<HashMap<SessionId, Vec<String>>>,
    /// Per-model multiplier that calibrates local token estimates against
    /// provider-reported prompt usage. Starts at 1.0 and is updated with a
    /// bounded EWMA after each completed request.
    token_scales: std::sync::Mutex<HashMap<String, f64>>,
    /// Background compaction jobs. One model call runs per session; a request
    /// that arrives meanwhile is merged into the pending slot instead of
    /// starting a second call against the same conversation.
    compactions: std::sync::Mutex<HashMap<SessionId, CompactionSlot>>,
    /// Per-session attempt marker for automatic compaction, in memory only. A
    /// failed or non-shrinking summary leaves the context over the threshold;
    /// without this the next round would retry the same input immediately.
    compaction_guards: std::sync::Mutex<HashMap<SessionId, CompactionGuard>>,
    /// Sessions whose next turn should start with a fresh context window. The
    /// `new_context` tool only marks the session; the boundary is appended when
    /// the next turn builds its ledger, so the current turn keeps its history.
    new_context_requests: std::sync::Mutex<HashSet<SessionId>>,
    /// Cached merged model catalog. `/model` may be opened repeatedly; don't
    /// hit every provider on each open.
    model_catalog: Mutex<ModelCatalogCache>,
    /// Context budgets learned from real requests per endpoint + model.
    context_limits: crate::context_limits::ContextLimits,
    /// Recent `allow` verdicts for identical tool calls + intent. Asking again
    /// should not pay for another classifier request.
    classifier_cache: Mutex<HashMap<String, CachedClassifier>>,
    /// Successful read-only command results, reused for a couple of seconds so
    /// an immediate duplicate does not pay for another shell round-trip.
    read_cache: Mutex<ReadCache>,
    /// Rendered skills + loaded agents per workspace. `system_prompt` used to
    /// rescan those directories on every tool round.
    prompt_cache: Mutex<PromptCache>,
    /// Last `context.info` answer per session, reused while the ledger inputs
    /// are unchanged. See `context_info_cached`.
    ledger_info_cache: std::sync::Mutex<HashMap<SessionId, context::CachedLedgerInfo>>,
    /// Last ledger broadcast per session. A rebuild that produces identical
    /// numbers must not resend the whole entry list to every client.
    last_context_emit:
        std::sync::Mutex<HashMap<SessionId, std::sync::Arc<eix_core::ContextLedgerResult>>>,
    /// Top-level workspace listing captured when a session first builds its
    /// ledger. Refreshing it after the agent creates a file would rewrite the
    /// cached system prefix. Keyed by session and validated against `cwd` so
    /// `session.cd` gets a fresh summary.
    workspace_summaries: Mutex<HashMap<SessionId, (PathBuf, Option<String>)>>,
    /// Incremented on every successful config reload so the prompt cache cannot
    /// keep serving a previous `[compat]` / skill configuration.
    config_rev: AtomicUsize,
    /// Set after `plugin.settings.set` writes the config file itself. The
    /// watcher consumes it once so our own write does not trigger a full
    /// plugin restart.
    self_config_write: AtomicBool,
    /// One-time pairing codes created by `pair.create`, keyed by the
    /// canonical (lowercase, dash-free) code. Redeemed codes are removed.
    pairing: std::sync::Mutex<HashMap<String, PairingCode>>,
    /// Failed redemptions in the current window, so guessing stays expensive.
    pairing_failures: std::sync::Mutex<PairingFailures>,
    /// Browser login sessions for active shares, keyed by the SHA-256 of the
    /// cookie token. In-memory: restarting the daemon forces guests to log in
    /// again, while the share password stays valid.
    share_sessions: std::sync::Mutex<HashMap<String, ShareSession>>,
    /// Failed share logins per share id, so guessing stays expensive.
    share_failures: std::sync::Mutex<HashMap<String, PairingFailures>>,
}

#[derive(Debug, Clone)]
struct PairingCode {
    expires_at: i64,
    /// Optional label chosen by `eix pair --name`, used when the redeemer does
    /// not send one.
    name: Option<String>,
    /// Capability the redeemed token will carry.
    scope: TokenScope,
}

#[derive(Debug, Default)]
struct PairingFailures {
    window: Option<Instant>,
    count: u32,
}

/// One browser guest that presented the right password. The cookie only holds
/// an opaque token; this map is the whole session store.
#[derive(Debug, Clone)]
struct ShareSession {
    share_id: String,
    expires_at: i64,
}

/// Browser login sessions last half a day. The password itself does not
/// expire, so a guest can log in again after the cookie lapses.
const SHARE_SESSION_TTL_MS: i64 = 12 * 60 * 60 * 1000;
const SHARE_MAX_FAILURES: u32 = 20;
const SHARE_PAGE_LIMIT: usize = 500;

/// One projected message sent to the browser. Only user prompts and finished
/// assistant text cross this boundary; tool calls, reasoning, system prompts
/// and raw events stay inside the daemon.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct ShareMessage {
    pub seq: u64,
    pub ts: i64,
    pub role: &'static str,
    pub text: String,
    /// Images attached to this message. Blob-backed images use the share's
    /// authenticated image endpoint; only the URL crosses the boundary, never
    /// the local path or the raw bytes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<ShareImage>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct ShareImage {
    pub url: String,
}

/// The newest conversation sequence already covered by an automatic attempt.
#[derive(Debug, Clone, Copy)]
struct CompactionGuard {
    through_seq: u64,
}

/// Whether an automatic compaction may run now. The previous attempt already
/// covered everything up to `through_seq`, so if no new conversation arrived
/// since then, retrying would resend the same input and fail or shrink little
/// in exactly the same way. New messages, tool results, or a manual request
/// make it needed again immediately. There is deliberately no time-based
/// cooldown.
fn compaction_guard_allows(guard: &CompactionGuard, newest_seq: u64) -> bool {
    newest_seq > guard.through_seq
}

/// One request for the background compaction worker.
#[derive(Debug, Clone, Default)]
struct CompactionRequest {
    /// A user `/compact` (or explicit RPC) rather than automatic pressure
    /// relief. Manual requests summarize everything currently in context and
    /// report failures back to the client.
    manual: bool,
    /// Context-length recovery: bypass the threshold and summarize even when
    /// the retention window already covers the conversation.
    force: bool,
    /// Range selected by the caller. `None` lets the worker choose a range
    /// from a freshly built ledger, which is the common automatic path.
    from_seq: Option<u64>,
    to_seq: Option<u64>,
    /// Explicit replacement text (API only); when set, no model call runs.
    summary: Option<String>,
    /// Ask the model for the summary. Automatic requests always do; a manual
    /// request without it writes the mechanical placeholder.
    generate: bool,
    /// The turn that triggered an automatic compaction, for the plugin hooks.
    turn_id: Option<String>,
    /// Request tools, replayed so the summary call shares the turn's prefix
    /// cache. Empty means "use the standard tool set".
    tools: Vec<ToolDefinition>,
}

impl CompactionRequest {
    /// A manual request supersedes a pending automatic one: the user asked for
    /// a full summary, and both would read the same conversation.
    fn merge(self, next: Self) -> Self {
        if next.manual {
            next
        } else {
            self
        }
    }
}

#[derive(Debug, Default)]
struct CompactionSlot {
    running: bool,
    pending: Option<CompactionRequest>,
}

/// The on-disk parts of the system prompt. They only change when the user edits
/// a skill/agent file or reloads the config.
struct PromptResources {
    agents: Vec<eix_core::AgentSpec>,
    skills: String,
    skill_count: usize,
}

impl PromptResources {
    /// No skills or agents. Chat mode must not scan the workspace.
    fn empty() -> Self {
        Self {
            agents: Vec::new(),
            skills: String::new(),
            skill_count: 0,
        }
    }

    fn load(config: &Config, cwd: &Path) -> Self {
        let skills = eix_core::load_skills(cwd, &config.compations);
        // A share of the context budget, scaled by the same plan as every other
        // sector. No model is available here, so an auto budget uses its safe
        // fallback; the plan's floor still lets 25 installed skills keep their
        // descriptions instead of collapsing to names only.
        let budget = config
            .context
            .effective_budget_tokens(None, config.provider_runtime.max_output_tokens as usize);
        let skill_bytes = eix_core::BudgetPlan::for_budget(budget).skill_catalog_bytes;
        Self {
            skill_count: skills.len(),
            skills: eix_core::available_skills_prompt(&skills, skill_bytes),
            agents: eix_core::load_agents(cwd, &config.compations),
        }
    }
}

#[derive(Default)]
struct PromptCache {
    rev: usize,
    loaded_at: Option<Instant>,
    resources: HashMap<PathBuf, Arc<PromptResources>>,
}

/// Skill/agent edits apply within this window even without a config reload.
/// Long enough to cover a multi-round tool loop, short enough to feel live.
const PROMPT_CACHE_TTL: Duration = Duration::from_secs(30);
/// Worktree-heavy setups can have many workspaces; keep the cache bounded.
const PROMPT_CACHE_MAX_WORKSPACES: usize = 64;

/// Identical read-only commands within this window reuse the previous result.
/// Round-trip latency is often several seconds, so the window is intentionally
/// short: it absorbs immediate duplicates without hiding a real change.
const READ_CACHE_TTL: Duration = Duration::from_secs(2);
const READ_CACHE_MAX: usize = 64;
/// The environment section runs `git rev-parse` and `git status`. Tool rounds
/// are often seconds apart, so the command cache's 2 s window missed almost
/// every round and spawned both processes again. The write epoch still
/// invalidates it on an eix edit; this longer window only stretches how long a
/// change made outside eix can stay invisible.
const ENVIRONMENT_CACHE_TTL: Duration = Duration::from_secs(30);

struct CachedClassifier {
    verdict: crate::classifier::ClassifierVerdict,
    expires: Instant,
}

struct CachedCommand {
    outcome: tools::ToolOutcome,
    cached_at: Instant,
    expires: Instant,
    epoch: u64,
}

/// Environment facts are re-rendered on every round. They cost two `git`
/// spawns even when nothing changed, so the same window as a repeated
/// read-only command applies, and a workspace write invalidates them at once.
struct CachedEnvironment {
    key: String,
    text: String,
    expires: Instant,
    epoch: u64,
}

/// Short-lived results for identical read-only `exec_command` calls. A write
/// bumps the epoch, so a cached `git status` cannot survive an edit.
#[derive(Default)]
struct ReadCache {
    entries: HashMap<String, CachedCommand>,
    environment: Option<CachedEnvironment>,
    epoch: u64,
}

impl ReadCache {
    fn get(&mut self, key: &str, now: Instant) -> Option<tools::ToolOutcome> {
        self.entries
            .retain(|_, item| item.expires > now && item.epoch == self.epoch);
        let item = self.entries.get(key)?;
        let mut outcome = item.outcome.clone();
        let age_ms = now.saturating_duration_since(item.cached_at).as_millis();
        outcome.output.push_str(&format!(
            "\n\n[result unchanged: identical read-only command; reused the result from {age_ms}ms ago. A workspace write invalidates this.]"
        ));
        outcome.duration_ms = 0;
        Some(outcome)
    }

    fn put(&mut self, key: String, outcome: tools::ToolOutcome, now: Instant) {
        if self.entries.len() >= READ_CACHE_MAX {
            self.entries
                .retain(|_, item| item.expires > now && item.epoch == self.epoch);
            if self.entries.len() >= READ_CACHE_MAX {
                self.entries.clear();
            }
        }
        self.entries.insert(
            key,
            CachedCommand {
                outcome,
                cached_at: now,
                expires: now + READ_CACHE_TTL,
                epoch: self.epoch,
            },
        );
    }

    fn invalidate(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
        self.entries.clear();
        self.environment = None;
    }

    fn environment(&mut self, key: &str, now: Instant) -> Option<String> {
        let item = self.environment.as_ref()?;
        if item.key != key || item.epoch != self.epoch || item.expires <= now {
            return None;
        }
        Some(item.text.clone())
    }

    fn put_environment(&mut self, key: String, text: String, now: Instant) {
        self.environment = Some(CachedEnvironment {
            key,
            text,
            expires: now + ENVIRONMENT_CACHE_TTL,
            epoch: self.epoch,
        });
    }
}

#[derive(Default)]
struct ModelCatalogCache {
    fetched_at: Option<Instant>,
    models: Vec<eix_core::ModelInfo>,
    warnings: Vec<String>,
    /// Set while a background refresh is in flight, so opening `/model`
    /// repeatedly does not start several crawls of the same providers.
    refreshing: bool,
}

/// Outcome of offering to re-run a sandbox-denied command with more
/// permissions.
enum Escalated {
    /// The user approved and the command ran again outside the sandbox.
    Retried(tools::ToolOutcome),
    /// The user declined (or the turn was cancelled); keep the sandbox error.
    Declined,
}

struct PendingApproval {
    approval_id: String,
    call_id: String,
    tool: String,
    summary: String,
    created_ms: i64,
    /// High/critical risk calls cannot become unlimited "Always" rules.
    allow_always: bool,
    /// Child session blocked on this card, when the request was forwarded from
    /// a sub-agent. `None` for the session's own tool call.
    agent_session: Option<SessionId>,
    /// Child name shown alongside the card, mirroring `agent_session`.
    agent_name: Option<String>,
    responder: oneshot::Sender<ApprovalReply>,
}

/// A fully prepared approval card that has not been shown yet. Cards are shown
/// one at a time per session: a second request (the session's own, or one
/// forwarded from a child) waits in `approval_queue` so concurrent sub-agents
/// never stack cards on top of each other.
struct ApprovalRequest {
    payload: ApprovalCard,
    /// Child that is blocked, when the card was forwarded.
    agent: Option<AgentApproval>,
    responder: oneshot::Sender<ApprovalReply>,
}

/// Everything needed to render and persist an approval card.
struct ApprovalCard {
    approval_id: String,
    call_id: String,
    tool: String,
    summary: String,
    arguments: Value,
    diff: Option<String>,
    hunks: Vec<eix_core::HunkInfo>,
    risk: String,
    risk_categories: Vec<String>,
    reasons: Vec<String>,
    rule: Option<String>,
    justification: Option<String>,
    rule_source: String,
    sandbox: String,
    parsed_command: Option<String>,
    scopes: Vec<String>,
    allow_always: bool,
    created_ms: i64,
    /// Errors the pending write would introduce, from the language server.
    diagnostics: Vec<eix_core::LspDiagnosticInfo>,
}

#[derive(Debug, Clone)]
struct AgentApproval {
    /// Blocked child session.
    session_id: SessionId,
    /// `parent/scout-1`; shown on the parent's card.
    name: String,
}

struct PendingInput {
    input_id: String,
    /// Questions in request order; used to validate answer keys and to map
    /// the legacy `option_index` shortcut onto the first question.
    questions: Vec<eix_core::InputQuestion>,
    /// When the card was raised, so a project-wide list orders it with the
    /// approval cards instead of jumping to the top on every read.
    created_ms: i64,
    responder: oneshot::Sender<std::collections::BTreeMap<String, Vec<String>>>,
}

#[derive(Debug, Clone)]
struct ApprovalReply {
    decision: ApprovalDecision,
    reason: Option<String>,
    /// Formatted patch operations captured when the diff was shown.
    patch_ops: Option<Vec<tools::PatchOp>>,
    /// Flat hunk indexes the user kept. `None` means the whole change.
    hunks: Option<Vec<usize>>,
    /// Where an "Always" decision is remembered.
    scope: ApprovalScope,
}

impl Daemon {
    /// Current daemon fallback model: runtime override, else config default.
    fn default_model(&self) -> String {
        if let Some(model) = self.model_override.load().as_ref() {
            if !model.trim().is_empty() {
                return model.clone();
            }
        }
        self.config.load().default_model().to_string()
    }

    /// Model for one session turn. Plan-mode turns prefer the session's
    /// `/model-plan` pin, then the configured `plan` role, then the session's
    /// normal model. Other turns use the normal model, then the configured
    /// `execute` role.
    fn model_for_session(&self, session: &Session) -> String {
        let config = self.config.load();
        // A review sub-agent gets the dedicated `review` model when one is
        // configured; no explicit session/agent pin overrides it here because
        // the pin was already applied when the sub-agent was created.
        if session.origin == SessionOrigin::Agent
            && session.agent.as_deref().is_some_and(util::is_review_agent)
        {
            if let Some(model) = config.role_model(ModelRole::Review) {
                return model.to_string();
            }
        }
        let role = if session.is_coordinator() {
            // A coordinator routes work; it is not a planning turn even though
            // Plan mode supplies its read-only sandbox ceiling.
            ModelRole::Execute
        } else {
            model_role_for(session.origin, self.session_mode(session))
        };
        resolve_model(
            role,
            session.model.as_deref(),
            session.plan_model.as_deref(),
            config.role_model(ModelRole::Plan),
            config.role_model(ModelRole::Execute),
            &self.default_model(),
        )
    }

    /// Model for background helpers (titles, compaction, permission
    /// classification). An explicit pin still wins; otherwise these use the
    /// `execute` role so planning with an expensive model does not make every
    /// helper call expensive too.
    fn model_for_background(&self, session: &Session) -> String {
        let config = self.config.load();
        resolve_model(
            ModelRole::Execute,
            session.model.as_deref(),
            None,
            None,
            config.role_model(ModelRole::Execute),
            &self.default_model(),
        )
    }

    /// Change the runtime default model. `None`, an empty string or `default`
    /// restores the config default. Sessions with a pinned model are unaffected.
    fn use_model(&self, model: Option<String>) -> Result<String> {
        let config = self.config.load();
        let model = model
            .map(|model| model.trim().to_string())
            .filter(|model| !model.is_empty() && model != "default");
        if let Some(model) = &model {
            let base = model.split('#').next().unwrap_or(model.as_str()).trim();
            let known = config.models().iter().any(|item| item.id == base)
                || base == config.default_model()
                || base
                    .split_once('/')
                    .is_some_and(|(provider, _)| config.providers.contains_key(provider));
            if !known {
                return Err(rpc("invalid_params", format!("unknown model {model:?}")));
            }
        }
        self.model_override.store(Arc::new(model.clone()));
        Ok(model.unwrap_or_else(|| self.default_model()))
    }

    fn emit<T: Serialize>(&self, method: &str, params: &T) {
        let value = serde_json::to_value(params).unwrap_or(Value::Null);
        self.plugins.publish(method, &value);
        let _ = self.bus.send(Notification::from_value(method, value));
    }

    fn emit_value(&self, method: &str, params: Value) {
        self.plugins.publish(method, &params);
        let _ = self.bus.send(Notification::from_value(method, params));
    }

    /// Emit `turn.completed` and remember it, so `session.wait` can answer a
    /// caller that arrives just after the turn ended.
    async fn emit_turn_completed(&self, params: Value) {
        if let Some(session_id) = params.get("session_id").and_then(Value::as_str) {
            // Unregister the turn before publishing `turn.completed`: a client
            // that reacts to the event (`session.undo`, the next prompt) must
            // not observe a turn that is already over as still running.
            self.turns.lock().await.remove(session_id);
            if let Ok(mut finished) = self.finished_turns.lock() {
                finished.insert(session_id.to_string(), params.clone());
            }
            // The report-only flag lives exactly as long as that turn.
            if let Ok(mut turns) = self.report_only_turns.lock() {
                turns.remove(session_id);
            }
            // A dispatched task lives exactly as long as the turn that runs it,
            // so that turn's outcome is the task's outcome. This is the only
            // place every ending passes through: success, cancel, failure.
            let failed = params
                .get("cancelled")
                .and_then(Value::as_bool)
                .unwrap_or(false)
                || params.get("error").is_some_and(|error| !error.is_null());
            // Only the tasks bound to this turn. A task dispatched while an
            // earlier turn was still running has no turn yet; finishing the
            // earlier turn must leave it queued rather than report it done.
            let turn_id = params.get("turn_id").and_then(Value::as_str);
            if let Ok(tasks) = turn_id
                .map(|turn_id| self.store.running_tasks_for_turn(session_id, turn_id))
                .unwrap_or_else(|| Ok(Vec::new()))
            {
                // The worker's last answer is its report. Capture it once and
                // attach it to every task this turn carried. A failed turn
                // keeps both the failure reason and whatever the worker had
                // written: the partial evidence often explains the failure.
                let last = self
                    .store
                    .last_assistant_text(session_id)
                    .ok()
                    .flatten()
                    .filter(|text| !text.trim().is_empty());
                let result = if failed {
                    let reason = params
                        .get("error")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .or_else(|| {
                            params
                                .get("cancelled")
                                .and_then(Value::as_bool)
                                .filter(|cancelled| *cancelled)
                                .map(|_| "turn was cancelled".to_string())
                        });
                    match (reason, last) {
                        (Some(reason), Some(last)) => Some(format!(
                            "{reason}\n\nworker's last message:\n{}",
                            last.trim()
                        )),
                        (Some(reason), None) => Some(reason),
                        (None, last) => last,
                    }
                } else {
                    last
                };
                // Store the report unfiltered: the board and wake inline a
                // bounded excerpt, while `task_report` can return this text
                // whole when the coordinator needs a detail the excerpt cut.
                let result = result.map(|text| text.trim().to_string());
                for task in tasks {
                    // A task that did not finish goes back to the queue so
                    // routing can try another worker; only a task that has
                    // used up its attempts failed. Silently marking it failed
                    // would throw away work the user already handed over.
                    let settled = if failed {
                        self.store.retry_task(&task.id, MAX_TASK_ATTEMPTS)
                    } else {
                        self.store
                            .set_task_state(&task.id, eix_core::TaskState::Done, None)
                    };
                    let Ok(Some(updated)) = settled else {
                        continue;
                    };
                    // A task that reached a terminal state is not writing any
                    // more: release its files now instead of trusting `Drop`,
                    // which a killed worker or a panicking scope can skip.
                    self.write_locks.release_owner(&updated.id, "");
                    let mut result = result.clone();
                    let extra = if updated.state == eix_core::TaskState::Done {
                        // Judge `updated`, not `task`: only the settled row
                        // carries `finished_at`, which bounds the write scan to
                        // this task's own turn window.
                        self.task_scope_violations(&updated)
                    } else {
                        Vec::new()
                    };
                    if !extra.is_empty() {
                        let note = format!(
                            "scope: wrote outside the declared write_set: {}",
                            extra.join(", ")
                        );
                        match result.as_mut() {
                            Some(result) => {
                                result.push('\n');
                                result.push_str(&note);
                            }
                            None => result = Some(note),
                        }
                    }
                    if let Some(result) = result.as_deref() {
                        if let Err(err) = self.store.set_task_result(&updated.id, result) {
                            crate::log_warn!(
                                "eixd: cannot record the result of task {}: {err:#}",
                                updated.id
                            );
                        }
                    }
                    if let Ok(value) = serde_json::to_value(&updated) {
                        self.emit_value("task.updated", value);
                    }
                    if updated.state == eix_core::TaskState::Done {
                        if extra.is_empty() {
                            // Relay this outcome now: one finished task is
                            // enough to summarize, and waking per task keeps the
                            // user from waiting on the whole batch.
                            self.note_project_task_settled(
                                &task.project_id,
                                &format!("task finished: {}", task.title),
                            );
                        } else {
                            // A scope violation is ambiguous work, not a clean
                            // finish; the coordinator may need to decide.
                            self.note_project_task(
                                &task.project_id,
                                &format!(
                                    "task finished but wrote outside its write set: {}",
                                    task.title
                                ),
                            );
                        }
                    } else if updated.state != eix_core::TaskState::Queued {
                        // A requeue is retried by the dispatcher; the coordinator
                        // only needs to decide once the attempts are exhausted.
                        self.note_project_task(
                            &task.project_id,
                            &format!(
                                "task gave up after a failed turn: {} (attempt {})",
                                task.title, updated.attempts
                            ),
                        );
                    }
                }
                // A settled task may free a conflicting worker or open a
                // dependency gate: wake the dispatcher immediately.
                self.wake_task_dispatch();
            }
            // A report that arrived while this coordinator turn was running
            // was parked instead of dropped. Replay it as soon as the turn is
            // over: the task that finished is entitled to its summary even when
            // other tasks of the same batch are still queued or running. The
            // wake carries every report settled since the last relay, so a
            // replay here summarizes what has finished and leaves the rest for
            // their own finishes.
            if let Ok(Some(session)) = self.store.get_session(session_id) {
                if session.is_coordinator() {
                    if let Some(project_id) = session.project_id.as_deref() {
                        let pending = self
                            .pending_wakes
                            .lock()
                            .ok()
                            .and_then(|mut pending| pending.remove(project_id));
                        if let Some(reason) = pending {
                            let _ = self.project_wake.send((project_id.to_string(), reason));
                        }
                    }
                }
            }
        }
        self.emit_value("turn.completed", params);
    }

    fn emit_event(&self, event: &Event) {
        self.emit("session.event", event);
    }

    fn emit_session(&self, session: &Session) {
        self.emit("session.updated", session);
    }

    fn emit_integration(&self, state: &IntegrationState) {
        self.emit("integration.updated", state);
    }

    fn save_integration(&self, state: &IntegrationState) -> Result<()> {
        self.store.save_integration(state)?;
        self.emit_integration(state);
        Ok(())
    }

    /// Persist a human-readable integration milestone in the session log. The
    /// queue is otherwise invisible in the transcript until it injects a
    /// repair turn.
    fn note_integration(&self, session_id: &str, status: IntegrationStatus, text: String) {
        if text.trim().is_empty() {
            return;
        }
        let payload = json!({
            "status": status.as_str(),
            "text": text,
        });
        if let Ok(event) = self
            .store
            .append_event(session_id, EventKind::Integration, payload)
        {
            self.emit_event(&event);
        }
    }

    async fn base_for_repo(&self, repo: &Path) -> Result<String> {
        let config = self.config.load_full();
        let configured = config
            .integration
            .repo_base(repo)
            .unwrap_or(&config.worktree.base)
            .to_string();
        crate::worktree::resolve_base(repo, &configured).await
    }

    /// Base for a new session: the branch checked out in the directory where
    /// the user started it. Explicit `[worktree] base` / per-repo `base`
    /// settings still win; `auto` now means "this branch", not "main/master".
    async fn base_for_session(&self, dir: &Path, repo: &Path) -> Result<String> {
        let config = self.config.load_full();
        let configured = config
            .integration
            .repo_base(repo)
            .unwrap_or(&config.worktree.base)
            .to_string();
        let configured = configured.trim();
        if configured.is_empty() || configured == "auto" {
            if let Some(branch) = crate::worktree::branch(dir).await {
                return Ok(branch);
            }
        }
        crate::worktree::resolve_base(repo, configured).await
    }

    /// Move an existing session into a new worktree and persist both the new
    /// cwd and its integration base. Callers are responsible for claiming the
    /// session in `worktree_creating`.
    async fn move_session_to_worktree(
        &self,
        session: &Session,
        repo: &Path,
        base: &str,
        name: &str,
    ) -> Result<Session> {
        let created = crate::worktree::create_from_base(&session.cwd, name, Some(base)).await?;
        let cwd = worktree_session_cwd(repo, &session.cwd, &created.path);
        // A cwd-derived default follows the worktree directory, so first-turn
        // auto-naming still recognises the session as unnamed.
        let follows_default = session.name == default_name(&session.cwd);
        let updated = match self
            .store
            .set_session_cwd(&session.id, &cwd, Some(&created.path))
        {
            Ok(Some(updated)) => updated,
            Ok(None) => {
                let _ = crate::worktree::remove(&created.path, true).await;
                return Err(rpc("not_found", format!("unknown session {}", session.id)));
            }
            Err(err) => {
                let _ = crate::worktree::remove(&created.path, true).await;
                return Err(err);
            }
        };
        let updated = if follows_default && updated.name != default_name(&updated.cwd) {
            match self.store.rename_session_from(
                &updated.id,
                &default_name(&updated.cwd),
                eix_core::NameSource::Initial,
            ) {
                Ok(Some(renamed)) => renamed,
                _ => updated,
            }
        } else {
            updated
        };
        let state = self
            .store
            .ensure_integration(&session.id, Some(base), false)?;
        self.save_integration(&state)?;
        self.emit_session(&updated);
        Ok(updated)
    }

    /// `session.worktree.create`: attach a worktree to an existing session.
    /// The TUI also checks this before sending, but keep the daemon side
    /// authoritative so another client cannot create a second worktree.
    async fn create_worktree(
        &self,
        params: WorktreeCreateParams,
        origin: Origin,
    ) -> Result<Session> {
        let session = self.require_session(&params.session_id)?;
        if session.is_agent() {
            return Err(rpc(
                "invalid_params",
                "sub-agent sessions cannot have their own worktree",
            ));
        }
        if session.has_worktree() {
            return Err(rpc(
                "invalid_params",
                format!("session {} already has a worktree", session.id),
            ));
        }
        if session.status.is_busy() {
            return Err(rpc(
                "busy",
                "wait for the turn to finish before creating a worktree",
            ));
        }

        // Serialize two explicit create requests for the same session.
        {
            let mut creating = self.worktree_creating.lock().await;
            if !creating.insert(session.id.clone()) {
                return Err(rpc(
                    "busy",
                    format!("session {} is creating its worktree", session.id),
                ));
            }
        }
        let result = async {
            // Re-read after claiming: another request may have finished first.
            let session = self.require_session(&params.session_id)?;
            if session.has_worktree() {
                return Err(rpc(
                    "invalid_params",
                    format!("session {} already has a worktree", session.id),
                ));
            }
            if session.status.is_busy() {
                return Err(rpc(
                    "busy",
                    "wait for the turn to finish before creating a worktree",
                ));
            }
            let Some(repo) = crate::worktree::main_repo(&session.cwd).await else {
                return Err(rpc(
                    "invalid_params",
                    format!("{} is not inside a git work tree", session.cwd.display()),
                ));
            };
            // A worktree is created at the repository root, which may sit
            // outside the workspace a shared token is confined to.
            if origin == Origin::Remote {
                self.validate_remote_cwd(&repo)?;
            }
            // Follow the branch checked out now, so switching branches before
            // `/new-worktree` is respected.
            let base = self.base_for_session(&session.cwd, &repo).await?;
            let requested = params
                .name
                .as_deref()
                .map(str::trim)
                .filter(|name| !name.is_empty());
            let name = requested.unwrap_or(&session.name);
            self.move_session_to_worktree(&session, &repo, &base, name)
                .await
        }
        .await;
        self.worktree_creating
            .lock()
            .await
            .remove(&params.session_id);
        result
    }

    /// Back up and remove a stale rebase so integration never stays wedged.
    /// Returns `Ok(None)` when there is no rebase to recover.
    async fn recover_stale_rebase(
        &self,
        session: &Session,
        worktree: &Path,
        status: IntegrationStatus,
    ) -> Result<Option<crate::worktree::RebaseRecovery>> {
        let Some(recovery) = crate::worktree::recover_rebase(worktree).await? else {
            return Ok(None);
        };
        self.note_integration(&session.id, status, render_rebase_recovery(&recovery));
        Ok(Some(recovery))
    }

    async fn request_ready(
        &self,
        session_id: &str,
        auto_commit: Option<bool>,
    ) -> Result<IntegrationState> {
        self.request_ready_inner(session_id, auto_commit, false)
            .await
    }

    async fn request_ready_inner(
        &self,
        session_id: &str,
        auto_commit: Option<bool>,
        allow_busy: bool,
    ) -> Result<IntegrationState> {
        let config = self.config.load_full();
        let session = self.require_session(session_id)?;
        if !allow_busy
            && (self.turns.lock().await.contains_key(session_id) || session.status.is_busy())
        {
            return Err(rpc(
                "busy",
                format!("session {} is still running", session.id),
            ));
        }
        let Some(worktree) = session.worktree.clone() else {
            return Err(rpc(
                "invalid_params",
                format!("session {} has no worktree", session.id),
            ));
        };
        // Do not race the queue's ready -> syncing claim. Holding this across
        // the commit below is cheap and keeps a late `ready` from overwriting
        // an active rebase/test state.
        let _claim = self.integration_lock.lock().await;
        let mut state = self
            .store
            .get_integration(session_id)?
            .unwrap_or_else(|| IntegrationState::new(&session.id));
        let previous_status = state.status;
        // Never touch a worktree that the queue is actively rebasing/testing/
        // merging. `Repairing` is different: the agent may have gone idle
        // without finishing, so an explicit ready is allowed to recover it.
        if state.status.is_active() && state.status != IntegrationStatus::Repairing {
            return Err(rpc(
                "busy",
                format!(
                    "session {} integration is {}",
                    session.id,
                    state.status.as_str()
                ),
            ));
        }
        if crate::worktree::in_rebase(&worktree).await {
            // An agent calling the `ready` tool may be in the middle of
            // resolving a conflict. Refuse to throw that work away; send it
            // back to finish or abort explicitly. A user/CLI `/ready` (and an
            // agent call with no tracked work) recovers automatically, with a
            // backup, so a stale rebase can never wedge the queue forever.
            if allow_busy && crate::worktree::rebase_has_work(&worktree).await {
                let conflicts = crate::worktree::conflict_files(&worktree).await;
                let branch = crate::worktree::branch(&worktree)
                    .await
                    .unwrap_or_else(|| "(detached)".into());
                let files = if conflicts.is_empty() {
                    "(none; tracked edits are staged or unstaged)".to_string()
                } else {
                    conflicts.join("\n")
                };
                return Err(rpc(
                    "invalid_params",
                    format!(
                        "a rebase is still in progress in {}\n\nBranch: {branch}\nConflicts:\n{files}\n\n\
                         Resolve the conflicts, stage them with `git add <files>`, then run\n\
                         `GIT_EDITOR=true git rebase --continue` until the rebase finishes.\n\
                         To discard the rebase instead, run `git rebase --abort`. Then call ready again.",
                        worktree.display()
                    ),
                ));
            }
            if let Err(err) = self
                .recover_stale_rebase(&session, &worktree, state.status)
                .await
            {
                return Err(rpc(
                    "invalid_params",
                    format!(
                        "cannot recover the in-progress rebase in {}: {err:#}",
                        worktree.display()
                    ),
                ));
            }
        }
        let base = match state.base_branch.clone() {
            Some(base) => base,
            None => {
                let repo = crate::worktree::main_repo(&worktree)
                    .await
                    .unwrap_or_else(|| session.cwd.clone());
                self.base_for_repo(&repo).await?
            }
        };
        let do_commit = auto_commit.unwrap_or(config.integration.auto_commit);
        if !crate::worktree::is_clean(&worktree).await? {
            if !do_commit {
                return Err(rpc(
                    "invalid_params",
                    "worktree has uncommitted changes; commit them or enable integration.auto_commit",
                ));
            }
            if !self.session_mode(&session).can_write() {
                return Err(rpc(
                    "permission_denied",
                    "sessions without write access cannot auto-commit worktree changes",
                ));
            }
            let message = format!(
                "eix: {}\n\nEix-Session: {}",
                session.name.trim(),
                session.id
            );
            crate::worktree::commit_all(&worktree, &message).await?;
        }
        state.status = IntegrationStatus::Ready;
        state.stage = None;
        state.base_branch = Some(base);
        state.error = None;
        state.next_retry_at = None;
        state.ready_at = Some(now_ms());
        // Keep the attempt counter across repair/requeue cycles so repeated
        // failures still trigger notifications and `pause_after`. A new user
        // prompt intentionally starts a fresh cycle; `integration.continue`
        // is the explicit reset for a paused queue.
        state.worktree_disabled = false;
        state.updated_at = now_ms();
        self.save_integration(&state)?;
        if previous_status != IntegrationStatus::Ready {
            let base = state.base_branch.as_deref().unwrap_or("auto");
            self.note_integration(
                &session.id,
                IntegrationStatus::Ready,
                format!("integration queued: base {base}"),
            );
        }
        Ok(state)
    }

    fn integration_continue(&self, session_id: &str) -> Result<IntegrationState> {
        let mut state = self.store.get_integration(session_id)?.ok_or_else(|| {
            rpc(
                "not_found",
                format!("no integration state for {session_id}"),
            )
        })?;
        state.status = IntegrationStatus::Ready;
        state.stage = None;
        state.error = None;
        state.next_retry_at = None;
        state.ready_at = Some(now_ms());
        state.attempts = 0;
        state.updated_at = now_ms();
        self.save_integration(&state)?;
        self.note_integration(
            session_id,
            IntegrationStatus::Ready,
            "integration requeued".into(),
        );
        Ok(state)
    }

    /// Called by the queue loop. It never performs a second concurrent merge:
    /// one daemon task owns the queue and processes one repository item at a
    /// time.
    async fn process_next_integration(self: &Arc<Self>) -> Result<()> {
        // Serialize the ready -> syncing decision with prompt submission.
        let claim = self.integration_lock.lock().await;
        let Some(mut state) = self.store.next_integration(now_ms())? else {
            return Ok(());
        };
        let session = self.require_session(&state.session_id)?;
        if session.archived {
            state.status = IntegrationStatus::Pending;
            state.error = Some("session archived".into());
            state.next_retry_at = None;
            state.updated_at = now_ms();
            self.save_integration(&state)?;
            return Ok(());
        }
        if session.status.is_busy() || self.turns.lock().await.contains_key(&session.id) {
            state.next_retry_at = Some(now_ms() + 10_000);
            state.updated_at = now_ms();
            self.save_integration(&state)?;
            return Ok(());
        }
        let Some(worktree) = session.worktree.clone() else {
            state.status = IntegrationStatus::Pending;
            state.error = Some("session has no worktree".into());
            state.updated_at = now_ms();
            self.save_integration(&state)?;
            return Ok(());
        };
        // Block prompt submission from this point on. integrate_one will
        // repeat the save (harmless) and then work outside this lock.
        state.status = IntegrationStatus::Syncing;
        state.stage = Some("base".into());
        state.updated_at = now_ms();
        self.save_integration(&state)?;
        drop(claim);
        let session_id = session.id.clone();
        match self.integrate_one(session, worktree, state).await {
            Ok(()) => Ok(()),
            Err(err) => {
                // Most failures already move the row to `retrying`. This is
                // the last line of defence against an unexpected error leaving
                // an active status that the queue never picks up again.
                if let Some(state) = self.store.get_integration(&session_id)? {
                    if state.status.is_active() {
                        let session = self.require_session(&session_id)?;
                        return self.retry_integration(&session, state, format!("{err:#}"));
                    }
                }
                Err(err)
            }
        }
    }

    async fn integrate_one(
        self: &Arc<Self>,
        session: Session,
        worktree: PathBuf,
        mut state: IntegrationState,
    ) -> Result<()> {
        let config = self.config.load_full();
        let repo = crate::worktree::main_repo(&worktree)
            .await
            .unwrap_or_else(|| session.cwd.clone());
        // A previous attempt (or a manual git command) may have left a rebase
        // behind. The queue owns an idle worktree, so recover it before trying
        // to rebase again; the backup makes this safe even with conflicts.
        if crate::worktree::in_rebase(&worktree).await {
            if let Err(err) = self
                .recover_stale_rebase(&session, &worktree, state.status)
                .await
            {
                return self
                    .start_repair(
                        &session,
                        &state,
                        "rebase recovery failed",
                        &format!("recover stale rebase: {err:#}"),
                    )
                    .await;
            }
        }
        let base = match state.base_branch.clone() {
            Some(base) => base,
            None => match self.base_for_repo(&repo).await {
                Ok(base) => base,
                Err(err) => {
                    return self
                        .start_repair(
                            &session,
                            &state,
                            "base branch unavailable",
                            &format!("{err:#}"),
                        )
                        .await;
                }
            },
        };
        state.base_branch = Some(base.clone());
        // The base branch is the branch the user was on when the session was
        // created. It may live in a linked worktree rather than the main one;
        // find that checkout before syncing/merging.
        let base_worktree = match crate::worktree::worktree_for_branch(&repo, &base).await {
            Some(path) => path,
            None => {
                return self
                    .start_repair(
                        &session,
                        &state,
                        "base branch not checked out",
                        &format!(
                            "base branch {base} is not checked out in any worktree; check it out before ready"
                        ),
                    )
                    .await;
            }
        };
        state.status = IntegrationStatus::Syncing;
        state.stage = Some("base".into());
        state.updated_at = now_ms();
        self.save_integration(&state)?;
        self.note_integration(
            &session.id,
            IntegrationStatus::Syncing,
            format!("integration syncing: base {base}"),
        );

        let (base_head, sync_commands) = if config.integration.repo_pull_base(&repo) {
            match crate::worktree::sync_base(&base_worktree, &base).await {
                Ok(run) => (run.head, run.commands),
                Err(err) => {
                    let detail = format!("base sync: {err:#}");
                    if detail.contains("uncommitted changes") {
                        return self
                            .start_repair(&session, &state, "base worktree dirty", &detail)
                            .await;
                    }
                    return self.retry_integration(&session, state, detail);
                }
            }
        } else {
            match crate::worktree::require_base(&base_worktree, &base).await {
                Ok(head) => (head, Vec::new()),
                Err(err) => {
                    return self
                        .start_repair(
                            &session,
                            &state,
                            "base branch unavailable",
                            &format!("base head: {err:#}"),
                        )
                        .await;
                }
            }
        };
        self.note_integration(
            &session.id,
            IntegrationStatus::Syncing,
            format!(
                "integration synced: base {base}\n{}",
                render_command_logs(&sync_commands)
            ),
        );

        state.status = IntegrationStatus::Rebasing;
        state.stage = Some("rebase".into());
        state.updated_at = now_ms();
        self.save_integration(&state)?;
        self.note_integration(
            &session.id,
            IntegrationStatus::Rebasing,
            format!("integration rebasing: session branch onto {base}"),
        );
        let rebase = match crate::worktree::rebase(&worktree, &base).await {
            Ok(output) => output,
            Err(err) => {
                return self
                    .start_repair(
                        &session,
                        &state,
                        "rebase failed",
                        &format!("rebase: {err:#}"),
                    )
                    .await;
            }
        };
        if !rebase.success {
            let conflicts = crate::worktree::conflict_files(&worktree).await;
            if !conflicts.is_empty() || crate::worktree::in_rebase(&worktree).await {
                let details = format!(
                    "rebase conflict on {} (base {base}).\nConflicting files:\n{}\n\n{}",
                    crate::worktree::branch(&worktree).await.unwrap_or_default(),
                    conflicts.join("\n"),
                    crate::integration::tail(&rebase.combined(), 8_000)
                );
                let log = crate::worktree::CommandLog {
                    command: format!("git rebase {base}"),
                    output: rebase.combined(),
                };
                self.note_integration(
                    &session.id,
                    IntegrationStatus::Rebasing,
                    format!(
                        "integration rebase conflict · {base}\n{}",
                        render_command_log(&log)
                    ),
                );
                if !config.integration.conflict_repair {
                    // Retrying with the conflicted rebase left in place would
                    // just wedge the next attempt. Preserve it and clear it
                    // before backing off.
                    if let Err(err) = self
                        .recover_stale_rebase(&session, &worktree, state.status)
                        .await
                    {
                        return self.retry_integration(
                            &session,
                            state,
                            format!("{details}\nrebase recovery failed: {err:#}"),
                        );
                    }
                    return self.retry_integration(&session, state, details);
                }
                return self
                    .start_repair(&session, &state, "rebase conflict", &details)
                    .await;
            }
            return self
                .start_repair(
                    &session,
                    &state,
                    "rebase failed",
                    &format!("rebase: {}", rebase.combined()),
                )
                .await;
        }
        let log = crate::worktree::CommandLog {
            command: format!("git rebase {base}"),
            output: rebase.combined(),
        };
        self.note_integration(
            &session.id,
            IntegrationStatus::Rebasing,
            format!("integration rebased: {base}\n{}", render_command_log(&log)),
        );
        let head_before_test = match crate::worktree::head(&worktree).await {
            Ok(head) => head,
            Err(err) => {
                return self.retry_integration(&session, state, format!("head: {err:#}"));
            }
        };

        // A project may pin its own test command in `.eix/project.toml`, which
        // is the only place that knows this repository's layout. It wins over
        // the user config because it travels with the code.
        let conventions = eix_core::ProjectConventions::load(&repo);
        let configured_test = conventions
            .test_command
            .as_deref()
            .map(str::trim)
            .filter(|command| !command.is_empty())
            .unwrap_or_else(|| config.integration.repo_test(&repo));
        let test = match crate::integration::test_command(
            &worktree,
            Some(&session.cwd),
            configured_test,
        ) {
            Some(test) => test,
            None => {
                let details = format!(
                    "no test command configured for {}\n\n\
                     Set [integration] test or [integration.repos.\"{}\"] in the user config.\n\
                     If the repository keeps multiple projects in subdirectories, ask the user\n\
                     which project/command to use before making changes.",
                    worktree.display(),
                    repo.display()
                );
                return self
                    .start_repair(&session, &state, "test command missing", &details)
                    .await;
            }
        };
        state.status = IntegrationStatus::Testing;
        state.stage = Some("test".into());
        state.updated_at = now_ms();
        self.save_integration(&state)?;
        self.note_integration(
            &session.id,
            IntegrationStatus::Testing,
            format!("integration testing: `{test}`"),
        );
        let run = match crate::integration::run_test(
            &worktree,
            &test,
            config.integration.repo_timeout(&repo),
        )
        .await
        {
            Ok(run) => run,
            Err(err) => {
                let details = format!("test: {err:#}");
                self.note_integration(
                    &session.id,
                    IntegrationStatus::Testing,
                    format!("integration test could not run · `{test}`\n{details}"),
                );
                return self
                    .start_repair(&session, &state, "test command could not run", &details)
                    .await;
            }
        };
        let test_log = crate::worktree::CommandLog {
            command: test.clone(),
            output: run.output.clone(),
        };
        if !run.success {
            let reason = if run.timed_out {
                "integration test timed out"
            } else {
                "integration test failed"
            };
            self.note_integration(
                &session.id,
                IntegrationStatus::Testing,
                format!("{reason} · `{test}`\n{}", render_command_log(&test_log)),
            );
            let details = format!(
                "test command failed: `{test}`\n\n{}",
                crate::integration::tail(&run.output, 8_000)
            );
            return self
                .start_repair(&session, &state, "test failure", &details)
                .await;
        }
        self.note_integration(
            &session.id,
            IntegrationStatus::Testing,
            format!(
                "integration test passed: `{test}`\n{}",
                render_command_log(&test_log)
            ),
        );
        match crate::worktree::head(&worktree).await {
            Ok(after) if after == head_before_test => {}
            Ok(_) => {
                return self
                    .start_repair(
                        &session,
                        &state,
                        "test command changed branch HEAD",
                        "The test command created a commit. Integration refuses to merge a branch\n\
                         that changed while it was being tested.",
                    )
                    .await;
            }
            Err(err) => {
                return self.retry_integration(&session, state, format!("head: {err:#}"));
            }
        }
        if !crate::worktree::is_clean(&worktree).await? {
            return self
                .start_repair(
                    &session,
                    &state,
                    "test command left changes",
                    "The test command left tracked changes in the worktree. Integration refuses\n\
                     to merge files that were not part of the session's commit.",
                )
                .await;
        }

        let current_base = match crate::worktree::require_base(&base_worktree, &base).await {
            Ok(head) => head,
            Err(err) => {
                return self
                    .start_repair(
                        &session,
                        &state,
                        "base branch unavailable",
                        &format!("base head: {err:#}"),
                    )
                    .await;
            }
        };
        if current_base != base_head {
            return self.retry_integration(
                &session,
                state,
                "base branch moved during testing; rebasing again".into(),
            );
        }
        let branch = match crate::worktree::branch(&worktree).await {
            Some(branch) => branch,
            None => {
                return self
                    .start_repair(
                        &session,
                        &state,
                        "worktree has no branch",
                        "The session worktree is detached and cannot be merged.",
                    )
                    .await;
            }
        };
        state.status = IntegrationStatus::Merging;
        state.stage = Some("merge".into());
        state.updated_at = now_ms();
        self.save_integration(&state)?;
        self.note_integration(
            &session.id,
            IntegrationStatus::Merging,
            format!("integration merging · {branch} → {base}"),
        );
        let merge_log = match crate::worktree::merge_ff(&base_worktree, &branch).await {
            Ok(log) => log,
            Err(err) => {
                return self
                    .start_repair(
                        &session,
                        &state,
                        "merge failed",
                        &format!("merge {branch} into {base}: {err:#}"),
                    )
                    .await;
            }
        };
        let merged_commit = crate::worktree::head(&base_worktree).await.ok();
        state.status = IntegrationStatus::Merged;
        state.stage = None;
        state.error = None;
        state.next_retry_at = None;
        state.merged_commit = merged_commit;
        state.updated_at = now_ms();
        self.save_integration(&state)?;
        let commit = state
            .merged_commit
            .as_deref()
            .map(|commit| commit.chars().take(7).collect::<String>())
            .unwrap_or_default();
        let headline = if commit.is_empty() {
            format!("integration merged into {base}")
        } else {
            format!("integration merged into {base} · {commit}")
        };
        self.note_integration(
            &session.id,
            IntegrationStatus::Merged,
            format!("{headline}\n{}", render_command_log(&merge_log)),
        );
        self.emit_value(
            "integration.merged",
            json!({
                "session_id": session.id,
                "base": base,
                "commit": state.merged_commit,
            }),
        );
        if config.integration.push {
            match crate::worktree::push_base(&base_worktree, &base).await {
                Ok(log) => self.note_integration(
                    &session.id,
                    IntegrationStatus::Merged,
                    format!("integration pushed · {base}\n{}", render_command_log(&log)),
                ),
                Err(err) => {
                    self.note_integration(
                        &session.id,
                        IntegrationStatus::Merged,
                        format!("integration push failed · {base}\n{err:#}"),
                    );
                    crate::log_error!(
                        "eixd: integration push failed: {}",
                        redact(&format!("{err:#}"))
                    );
                }
            }
        }
        Ok(())
    }

    async fn start_repair(
        self: &Arc<Self>,
        session: &Session,
        state: &IntegrationState,
        reason: &str,
        details: &str,
    ) -> Result<()> {
        let config = self.config.load_full();
        if !config.integration.conflict_repair {
            return self.retry_integration(session, state.clone(), details.to_string());
        }
        // A pending repair is resumed by `resume_pending_repairs` after the
        // previous turn finishes. Do not count it as a new failure twice.
        let resuming = state.status == IntegrationStatus::Repairing
            && state
                .stage
                .as_deref()
                .is_some_and(|stage| stage.starts_with(REPAIR_PENDING_STAGE));
        let mut repairing = state.clone();
        repairing.next_retry_at = None;
        if resuming {
            repairing.stage = Some(reason.to_string());
        } else {
            let paused = self.account_failure(&mut repairing, details);
            if paused {
                repairing.status = IntegrationStatus::Retrying;
                repairing.next_retry_at = Some(i64::MAX / 4);
                self.save_integration(&repairing)?;
                self.notify_failure(session, &repairing);
                self.note_integration(
                    &session.id,
                    IntegrationStatus::Retrying,
                    format!(
                        "integration paused after {} attempts · {reason}\nRun `eix integrate continue` to requeue.",
                        repairing.attempts
                    ),
                );
                return Ok(());
            }

            repairing.status = IntegrationStatus::Repairing;
            repairing.stage = Some(reason.to_string());
        }
        if self.turns.lock().await.contains_key(&session.id) || session.status.is_busy() {
            repairing.stage = Some(format!("{REPAIR_PENDING_STAGE}{reason}"));
            self.save_integration(&repairing)?;
            if !resuming {
                self.notify_failure(session, &repairing);
                self.note_integration(
                    &session.id,
                    IntegrationStatus::Repairing,
                    format!("integration repair pending · {reason}"),
                );
            }
            return Ok(());
        }
        let worktree = session
            .worktree
            .as_ref()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| session.cwd.display().to_string());
        let prompt = format!(
            "Integration failed while landing this session's worktree.\n\n\
             Reason: {reason}\n\
             Worktree: {worktree}\n\n{details}\n\n\
             Please resolve this autonomously. If a rebase is in progress, edit the\n\
             conflicted files, run `git add <files>`, then `GIT_EDITOR=true git rebase --continue`\n\
             until the rebase finishes. If you cannot resolve it, run `git rebase --abort` and explain.\n\
             If the fix needs a human decision (for example which test command to use, or how\n\
             to clean the base worktree), ask with `request_user_input` when the mode allows\n\
             it, otherwise state exactly what a human must decide.\n\
             Do not call `ready` again until something has changed. After resolving, run the\n\
             project tests, then call the `ready` tool (or run `eix ready`) to requeue. Do not\n\
             merge or rebase the base branch yourself.",
        );
        self.save_integration(&repairing)?;
        if !resuming {
            self.notify_failure(session, &repairing);
        }
        self.note_integration(
            &session.id,
            IntegrationStatus::Repairing,
            format!("integration repairing · {reason}"),
        );
        let params = SubmitParams {
            session_id: session.id.clone(),
            text: prompt,
            images: Vec::new(),
            // An integration repair prompt is written by the daemon from a
            // failing merge, not by the person at the keyboard.
            origin: None,
        };
        if let Err(err) = self.submit_inner(params, true).await {
            return self.retry_integration(session, repairing, format!("repair turn: {err:#}"));
        }
        Ok(())
    }

    /// Count a conflict/test/transient failure and return whether automatic
    /// repair should pause for `eix integrate continue`.
    fn account_failure(&self, state: &mut IntegrationState, error: &str) -> bool {
        let config = self.config.load_full();
        state.attempts = state.attempts.saturating_add(1);
        state.error = Some(crate::integration::tail(error, 8_000));
        state.updated_at = now_ms();
        if config.integration.pause_after > 0 && state.attempts >= config.integration.pause_after {
            state.error = Some(format!(
                "{} (paused after {} attempts; run `eix integrate continue`)",
                state.error.clone().unwrap_or_default(),
                state.attempts
            ));
            return true;
        }
        false
    }

    /// Emit one attention notification when the configured failure threshold
    /// is crossed. Later retries keep the same status without spamming.
    fn notify_failure(&self, session: &Session, state: &IntegrationState) {
        let config = self.config.load_full();
        if config.integration.notify_after > 0 && state.attempts == config.integration.notify_after
        {
            self.emit_value(
                "integration.attention",
                json!({
                    "session_id": session.id,
                    "session_name": session.name,
                    "attempts": state.attempts,
                    "error": state.error,
                }),
            );
            // Reuse the configured external alert command. Integration
            // failures are not a session status transition, so the normal
            // transition path would never run it.
            self.notify_attention(session, SessionStatus::Error);
        }
    }

    fn retry_integration(
        &self,
        session: &Session,
        mut state: IntegrationState,
        error: String,
    ) -> Result<()> {
        let config = self.config.load_full();
        let previous_status = state.status;
        let previous_error = state.error.clone();
        let paused_by_config = self.account_failure(&mut state, &error);
        // A transient failure is worth a few retries. A deterministic failure
        // (bad test command, dirty base, repeated merge failure) would produce
        // the same result forever, so stop and hand control back to the user.
        let repeated = previous_status == IntegrationStatus::Retrying
            && state.attempts >= 3
            && state.error == previous_error;
        let paused = paused_by_config || repeated;
        state.status = IntegrationStatus::Retrying;
        state.stage = None;
        if paused {
            state.next_retry_at = Some(i64::MAX / 4);
        } else {
            let base = 5u64.saturating_mul(1u64 << state.attempts.saturating_sub(1).min(6));
            let delay = base.min(config.integration.retry_max_secs.max(5));
            state.next_retry_at = Some(now_ms() + (delay as i64 * 1_000));
        }
        self.save_integration(&state)?;
        self.notify_failure(session, &state);
        // Record the first observation of a failure, not every backoff tick.
        if previous_status != IntegrationStatus::Retrying
            || state.error != previous_error
            || repeated
        {
            let detail = crate::integration::tail(state.error.as_deref().unwrap_or(&error), 2_000);
            let text = if paused {
                if repeated {
                    format!(
                        "integration paused · the same failure repeated {} times · {detail}\nFix the cause, then run `eix integrate continue`.",
                        state.attempts
                    )
                } else {
                    format!(
                        "integration paused after {} attempts · {detail}\nRun `eix integrate continue` to requeue.",
                        state.attempts
                    )
                }
            } else {
                format!(
                    "integration retrying (attempt {}) · {detail}",
                    state.attempts
                )
            };
            self.note_integration(&session.id, IntegrationStatus::Retrying, text);
        }
        Ok(())
    }

    /// A deterministic failure can arrive while the agent is still finishing
    /// the turn that called `ready`. In that case `start_repair` records a
    /// pending marker; once the session is idle, inject the repair prompt.
    async fn resume_pending_repairs(self: &Arc<Self>) -> Result<()> {
        let sessions = self.store.integration_sessions_async().await?;
        for session in sessions {
            if session.is_agent() || !session.has_worktree() {
                continue;
            }
            let Some(state) = self.store.get_integration(&session.id)? else {
                continue;
            };
            if state.status != IntegrationStatus::Repairing || state.worktree_disabled {
                continue;
            }
            let Some(reason) = state
                .stage
                .as_deref()
                .and_then(|stage| stage.strip_prefix(REPAIR_PENDING_STAGE))
            else {
                continue;
            };
            let reason = reason.to_string();
            if reason.trim().is_empty() {
                continue;
            }
            if session.status != SessionStatus::Idle
                || self.turns.lock().await.contains_key(&session.id)
                || self.approvals.lock().await.contains_key(&session.id)
                || self.inputs.lock().await.contains_key(&session.id)
            {
                continue;
            }
            // Do not overwrite a prompt the user is already drafting.
            let (draft, _) = self.store.get_draft(&session.id)?;
            if !draft.trim().is_empty() {
                continue;
            }
            // Let the finishing turn persist its final events first.
            if now_ms().saturating_sub(session.updated_at) < 1_000 {
                continue;
            }
            let details = state.error.clone().unwrap_or_default();
            if let Err(err) = self.start_repair(&session, &state, &reason, &details).await {
                crate::log_error!(
                    "eixd: cannot resume repair for {}: {}",
                    session.id,
                    redact(&format!("{err:#}"))
                );
            }
        }
        Ok(())
    }

    /// Auto-ready and repair-watchdog. Runs on the queue loop; one pass every
    /// few seconds keeps the daemon simple and restart-safe.
    async fn auto_ready_idle(self: &Arc<Self>) -> Result<()> {
        let config = self.config.load_full();
        if !config.integration.auto_ready {
            return Ok(());
        }
        let idle_ms = (config.integration.idle_secs.max(1) as i64) * 1_000;
        let sessions = self.store.integration_sessions_async().await?;
        for session in sessions {
            if session.is_agent() || !session.has_worktree() {
                continue;
            }
            let Some(state) = self.store.get_integration(&session.id)? else {
                continue;
            };
            if state.worktree_disabled {
                continue;
            }
            if !matches!(
                state.status,
                IntegrationStatus::Pending | IntegrationStatus::Repairing
            ) {
                continue;
            }
            if session.status != SessionStatus::Idle
                || self.turns.lock().await.contains_key(&session.id)
                || self.approvals.lock().await.contains_key(&session.id)
                || self.inputs.lock().await.contains_key(&session.id)
            {
                continue;
            }
            let (draft, _) = self.store.get_draft(&session.id)?;
            if !draft.trim().is_empty() {
                continue;
            }
            let idle_needed = if state.status == IntegrationStatus::Repairing {
                idle_ms.min(30_000)
            } else {
                idle_ms
            };
            if now_ms().saturating_sub(session.updated_at) < idle_needed {
                continue;
            }
            if !self.store.has_user_message(&session.id)? {
                continue;
            }
            if state.status == IntegrationStatus::Repairing {
                // A pending marker means the repair prompt was never injected
                // (the previous turn was still running). `resume_pending_repairs`
                // owns that case.
                if state
                    .stage
                    .as_deref()
                    .is_some_and(|stage| stage.starts_with(REPAIR_PENDING_STAGE))
                {
                    continue;
                }
                // A repair turn can end without calling ready, leaving a
                // rebase (and sometimes resolved conflicts) behind. Preserve
                // that state in a backup and abort the rebase so the next
                // ready/queue pass is not wedged. Dirty tracked files still
                // wait for the agent or auto-commit.
                let worktree = session.worktree.as_deref().unwrap_or(&session.cwd);
                if crate::worktree::in_rebase(worktree).await {
                    if let Err(err) = self
                        .recover_stale_rebase(&session, worktree, state.status)
                        .await
                    {
                        crate::log_error!(
                            "eixd: cannot recover stale rebase for {}: {}",
                            session.id,
                            redact(&format!("{err:#}"))
                        );
                        continue;
                    }
                }
                if !crate::worktree::is_clean(&session.cwd).await? {
                    continue;
                }
                let mut next = state;
                next.status = IntegrationStatus::Retrying;
                next.stage = Some("repair watchdog".into());
                next.error = Some(
                    "repair turn finished without eix ready; paused (run `eix integrate continue` or call ready)"
                        .into(),
                );
                next.next_retry_at = Some(i64::MAX / 4);
                next.updated_at = now_ms();
                self.save_integration(&next)?;
                self.note_integration(
                    &session.id,
                    IntegrationStatus::Retrying,
                    "integration paused · repair turn finished without ready\nFix the cause and call `ready`, or run `eix integrate continue`.".into(),
                );
                continue;
            }
            // A dirty worktree is normal while the agent is still working.
            // Wait for it to become clean unless auto-commit is enabled; the
            // next idle scan will try again.
            if !config.integration.auto_commit && !crate::worktree::is_clean(&session.cwd).await? {
                continue;
            }
            if let Err(err) = self.request_ready(&session.id, None).await {
                crate::log_warn!(
                    "eixd: auto-ready skipped for {}: {}",
                    session.id,
                    redact(&format!("{err:#}"))
                );
            }
        }
        Ok(())
    }

    async fn integration_loop(self: Arc<Self>) {
        let mut tick = 0u64;
        loop {
            if self.config.load().integration.enabled {
                if let Err(err) = self.process_next_integration().await {
                    crate::log_info!("eixd: integration queue: {}", redact(&format!("{err:#}")));
                }
                // A repair can only start after the turn that called `ready`
                // has finished, even when auto-ready is disabled.
                if let Err(err) = self.resume_pending_repairs().await {
                    crate::log_info!(
                        "eixd: resume pending repairs: {}",
                        redact(&format!("{err:#}"))
                    );
                }
                // Auto-ready does a git status per idle session; the default
                // idle window is minutes, so a 20-second scan is plenty.
                if tick.is_multiple_of(10) {
                    if let Err(err) = self.auto_ready_idle().await {
                        crate::log_info!(
                            "eixd: idle integration scan: {}",
                            redact(&format!("{err:#}"))
                        );
                    }
                }
            }
            tick = tick.wrapping_add(1);
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }

    /// Fire `/loop` and `/schedule` prompts when they are due and the session
    /// is idle. A busy session keeps its row due, so the prompt fires as soon
    /// as the current turn finishes instead of being lost.
    async fn schedule_loop(self: Arc<Self>) {
        loop {
            if let Err(err) = self.fire_due_schedules().await {
                crate::log_info!("eixd: scheduled prompts: {}", redact(&format!("{err:#}")));
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }

    /// Drain queued work without waiting for a coordinator turn.
    ///
    /// The queue is not owned by a coordinator turn: it owns the invariant
    /// "a queued task is retried while it can run".
    async fn task_dispatch_loop(self: Arc<Self>) {
        loop {
            let timeout = self.config.load().projects.task_timeout_secs;
            if timeout > 0 {
                if let Err(err) = self.expire_running_tasks(timeout).await {
                    crate::log_info!("eixd: task timeout guard: {}", redact(&format!("{err:#}")));
                }
            }
            if let Err(err) = self.dispatch_queued_tasks().await {
                crate::log_info!("eixd: task dispatcher: {}", redact(&format!("{err:#}")));
            }
            // Woken by task creation/terminal state; the timer is only the
            // fallback for anything that did not emit a notification.
            tokio::select! {
                _ = self.task_dispatch_wake.notified() => {}
                _ = tokio::time::sleep(task_dispatch_fallback()) => {}
            }
        }
    }

    /// Nudge the dispatcher so a queued task starts as soon as it can.
    pub(super) fn wake_task_dispatch(&self) {
        self.task_dispatch_wake.notify_one();
    }

    /// Cancel a task whose worker turn outlived `timeout_secs`.
    ///
    /// Off by default: a long test suite is not a stuck task. When enabled this
    /// is a stall guard, not progress polling — it stops the turn and reports
    /// the cancellation, leaving the next move to the coordinator.
    async fn expire_running_tasks(self: &Arc<Self>, timeout_secs: u64) -> Result<()> {
        let now = now_ms();
        let limit = (timeout_secs.min(i64::MAX as u64) as i64).saturating_mul(1_000);
        for task in self.store.running_tasks_async().await? {
            let started = task.started_at.unwrap_or(task.created_at);
            if now.saturating_sub(started) < limit {
                continue;
            }
            let reason = format!("timed out after {timeout_secs}s");
            if let Err(err) = self.cancel_task_by_id(&task.id, Some(&reason)).await {
                crate::log_error!(
                    "eixd: cannot expire task {}: {}",
                    task.id,
                    redact(&format!("{err:#}"))
                );
            }
        }
        Ok(())
    }

    /// One pass of [`Self::task_dispatch_loop`].
    async fn dispatch_queued_tasks(self: &Arc<Self>) -> Result<()> {
        for task in self.store.queued_dispatchable_tasks_async().await? {
            match self
                .assign_task(eix_core::TaskAssignParams {
                    task_id: task.id.clone(),
                    session_id: None,
                })
                .await
            {
                Ok(updated) => {
                    if updated.state == eix_core::TaskState::Queued
                        && updated.blocked_reason.is_some()
                        && updated.depends_on.is_empty()
                    {
                        // A worker exists again (or the conflict cleared):
                        // the old "cannot dispatch" reason is stale. A
                        // dependency wait is not stale, so it stays visible.
                        self.store.set_task_blocked(&updated.id, None)?;
                    }
                }
                Err(err) => {
                    let code = err.downcast_ref::<RpcError>().map(|err| err.code.as_str());
                    if code == Some("no_worker") {
                        let reason = err.to_string();
                        if task.blocked_reason.as_deref() != Some(reason.as_str()) {
                            self.store.set_task_blocked(&task.id, Some(&reason))?;
                            if let Ok(Some(updated)) = self.store.get_task(&task.id) {
                                self.emit_value("task.updated", serde_json::to_value(&updated)?);
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Turn a terminal task note into a coordinator turn.
    ///
    /// The daemon never polls the board: a task reports when its turn ends.
    /// This coalesces a burst of completions into one wake so a project that
    /// finishes ten tasks does not pay for ten coordinator turns.
    async fn coordinator_wake_loop(self: Arc<Self>, mut rx: mpsc::Receiver<String>) {
        while let Some(project_id) = rx.recv().await {
            // Coalesce a burst with a short debounce and a hard cap: a lone
            // completion should not wait a fixed 2 s before its wake.
            let mut ids = vec![project_id];
            let max_deadline = tokio::time::Instant::now() + wake_max_wait();
            let mut debounce = (tokio::time::Instant::now() + wake_debounce()).min(max_deadline);
            let mut closed = false;
            loop {
                let wait_until = debounce.min(max_deadline);
                tokio::select! {
                    next = rx.recv() => match next {
                        Some(more) => {
                            ids.push(more);
                            debounce =
                                (tokio::time::Instant::now() + wake_debounce()).min(max_deadline);
                        }
                        None => {
                            closed = true;
                            break;
                        }
                    },
                    _ = tokio::time::sleep_until(wait_until) => break,
                }
            }
            let mut projects: HashMap<String, WakeReason> = HashMap::new();
            // The queue holds one id per project, so this drains distinct
            // projects that arrived during the debounce. Their reasons live in
            // the side table, where duplicates already merged into one entry.
            for more in ids {
                let Some(reason) = self.project_wake.take(&more) else {
                    continue;
                };
                // A batch that contains any failure is actionable even when
                // other tasks in it finished cleanly.
                let entry = projects.entry(more).or_insert(reason);
                if reason == WakeReason::Act {
                    *entry = WakeReason::Act;
                }
            }
            for (project_id, reason) in projects {
                if let Err(err) = self.notify_project_coordinator(&project_id, reason).await {
                    crate::log_info!(
                        "eixd: coordinator wake {}: {}",
                        project_id,
                        redact(&format!("{err:#}"))
                    );
                }
            }
            // The channel had room again as soon as this batch drained, so
            // offers refused while it was full are promoted now.
            self.project_wake.promote_parked();
            if closed {
                break;
            }
        }
    }

    async fn notify_project_coordinator(
        self: &Arc<Self>,
        project_id: &str,
        reason: WakeReason,
    ) -> Result<()> {
        let Some(project) = self.store.get_project(project_id)? else {
            return Ok(());
        };
        let Some(coordinator_id) = project.coordinator_id.clone() else {
            self.ensure_coordinator(project_id).await?;
            return Ok(());
        };
        let Ok(coordinator) = self.require_session(&coordinator_id) else {
            self.ensure_coordinator(project_id).await?;
            return Ok(());
        };
        if coordinator.status.is_busy() {
            // Do not drop the report: remember it and replay when this turn
            // ends. A user turn that was already running may have started
            // before the task finished, so it has no note to read.
            if let Ok(mut pending) = self.pending_wakes.lock() {
                let entry = pending.entry(project_id.to_string()).or_insert(reason);
                if reason == WakeReason::Act {
                    *entry = WakeReason::Act;
                }
            }
            return Ok(());
        }
        let (text, reported_through, more) = self.coordinator_wake_text(project_id, reason).await?;
        let submitted = self
            .submit_or_queue(SubmitParams {
                session_id: coordinator.id.clone(),
                text,
                images: Vec::new(),
                // A coordinator wake carries a worker's finished report, not a
                // person typing: the TUI renders it as a relay.
                origin: Some("relay".to_string()),
            })
            .await;
        match submitted {
            Ok(result) => {
                // The prompt carries the full report, so this turn never needs
                // to inspect the board or spawn verification work.
                if reason == WakeReason::Report && !result.queued && !result.turn_id.is_empty() {
                    if let Ok(mut turns) = self.report_only_turns.lock() {
                        turns.insert(coordinator.id, result.turn_id);
                    }
                }
                // Advance to the newest report included, not the wall clock: a
                // task finishing while this prompt is built must still appear
                // in the next wake instead of being skipped.
                if let Ok(mut reported) = self.project_reported.lock() {
                    reported.insert(project_id.to_string(), reported_through);
                }
                // A batch larger than one prompt is relayed in consecutive
                // turns. The wake loop parks this one behind the turn that just
                // started and replays it when that turn ends.
                if more {
                    let _ = self.project_wake.send((project_id.to_string(), reason));
                }
            }
            Err(err) => crate::log_error!(
                "eixd: coordinator wake submit failed: {}",
                redact(&format!("{err:#}"))
            ),
        }
        Ok(())
    }

    /// Build a wake prompt that already contains the finished work.
    ///
    /// Asking the model to "review the board" made it call `list_tasks` and
    /// then sometimes spawn a verification task. Inlining the worker reports
    /// removes the reason to call any tool at all: the coordinator only has to
    /// relay the outcome (or decide on a failure).
    async fn coordinator_wake_text(
        &self,
        project_id: &str,
        reason: WakeReason,
    ) -> Result<(String, i64, bool)> {
        let since = self
            .project_reported
            .lock()
            .ok()
            .and_then(|reported| reported.get(project_id).copied())
            // Before the first wake, only surface recent work rather than the
            // whole project history.
            .unwrap_or_else(|| now_ms() - 10 * 60 * 1000);
        let mut fresh: Vec<eix_core::Task> = self
            .store
            .list_tasks(project_id)?
            .into_iter()
            .filter(|task| task.state.is_terminal())
            .filter(|task| task.finished_at.unwrap_or(0) > since)
            .collect();
        // Relay in completion order. If a batch is too large for one turn, this
        // keeps the oldest reports and leaves the newer ones above
        // `reported_through`, so the follow-up wake cannot skip them.
        fresh.sort_by_key(|task| task.finished_at.unwrap_or(0));
        let more = fresh.len() > MAX_REPORTS_PER_WAKE;
        fresh.truncate(MAX_REPORTS_PER_WAKE);
        let mut text = match reason {
            WakeReason::Report => {
                "Finished work follows. The worker's report is the evidence; the daemon already \
                 checked the write scope, so do not inspect the repository, call `list_tasks`, or \
                 spawn a verification task. Summarize each task below separately, one summary per \
                 task, then stop. The user never saw these reports: your message is their only \
                 view. Preserve the outcome, what changed (files or areas), the verification \
                 commands and their exit status, and any real blocker or follow-up. Keep concrete \
                 facts and numbers, do not paste the raw report, invent details, or present a \
                 partial or failed result as done. When a report names a rendered image, embed it \
                 in that task's summary as `![short caption](relative/path.png)` on its own line \
                 with one caption line; describing the picture without the image does not deliver \
                 the figure. The mode shown on each task is the worker's mode as the daemon \
                 resolved it: report that mode, never infer it from your own mode."
                    .to_string()
            }
            WakeReason::Act => {
                "Task work needs a decision. The results are below; use them instead of \
                 re-reading the board. Do not re-run the worker's commands or spawn a task whose \
                 only job is to verify them. Act only if the result shows a real failure, an \
                 out-of-scope write, or a decision the worker could not make. Tell the user what \
                 failed, the evidence, and the smallest next step; keep unrelated successful work \
                 out of the decision."
                    .to_string()
            }
        };
        for task in &fresh {
            text.push_str(&format!(
                "\n\n[{}] {} · task id {} · mode {} ({})",
                task.state.as_str(),
                task.title,
                task.id,
                task.mode.as_str(),
                task.mode_source.as_str()
            ));
            if let Some(reason) = task.blocked_reason.as_deref() {
                text.push_str(&format!("\n  blocked: {reason}"));
            }
            match task.result_summary.as_deref() {
                Some(result) if !result.trim().is_empty() => {
                    text.push_str("\n  report: ");
                    text.push_str(&task_report_text(result));
                }
                _ => text.push_str("\n  report: (the worker returned no written report)"),
            }
            if !task.commands.is_empty() {
                text.push_str(&format!(
                    "\n  declared verification: {}",
                    task.commands.join(" · ")
                ));
            }
            if let Some(session_id) = task.session_id.as_deref() {
                text.push_str(&format!("\n  session: {session_id}"));
            }
        }
        if fresh.is_empty() {
            text.push_str(
                "\n\nNo new terminal result was found; use the board injected at the start of \
                 this turn.",
            );
        }
        // Cards are the other reason a coordinator turn exists. A worker that
        // is blocked on an approval or a question cannot finish until someone
        // answers, so include the exact card instead of making the coordinator
        // go looking for it.
        let inbox = self.project_inbox(project_id).await?;
        let cards: Vec<&eix_core::ProjectInboxItem> = inbox
            .items
            .iter()
            .filter(|item| item.kind == "tool" || item.kind == "input")
            .collect();
        if !cards.is_empty() {
            text.push_str("\n\nPending cards (a worker is blocked until these are answered):");
            for item in cards.iter().take(10) {
                let queued = if item.queued { " · queued" } else { "" };
                text.push_str(&format!(
                    "\n- {} · {} · session {}{queued} · id {}",
                    item.kind, item.session_name, item.session_id, item.id
                ));
                if item.kind == "tool" {
                    text.push_str(&format!("\n  tool {}: {}", item.tool, item.summary));
                } else {
                    let questions = self.inputs.lock().await;
                    if let Some(pending) = questions.get(&item.session_id) {
                        for question in &pending.questions {
                            text.push_str(&format!("\n  Q {}: {}", question.id, question.question));
                            if !question.options.is_empty() {
                                let labels = question
                                    .options
                                    .iter()
                                    .map(|option| option.label.as_str())
                                    .collect::<Vec<_>>()
                                    .join(" · ");
                                text.push_str(&format!("\n    options: {labels}"));
                            }
                        }
                    }
                }
            }
            if cards.len() > 10 {
                text.push_str(&format!("\n- ({} more cards)", cards.len() - 10));
            }
            text.push_str(
                "\nAnswer with `answer` (`action=approval` or `action=question`), passing the \
                 owning session id and card id. Forward the user's answer unchanged: do not \
                 decide the worker's card yourself. If the user already answered it in the \
                 worker session, the tool returns accepted=false; just stop.",
            );
        }
        text.push_str(
            "\n\nDo not call `list_tasks` and do not start another round of checks for work that \
             is already done.",
        );
        let reported_through = fresh
            .iter()
            .filter_map(|task| task.finished_at)
            .max()
            .unwrap_or(since);
        Ok((text, reported_through, more))
    }

    /// Render what a coordinator needs to decide what to do next.
    ///
    /// Deliberately compact: this is a notice, not a transcript dump. It names
    /// the unfinished work, what is leased, and what is waiting on the user.
    fn project_board_snapshot(
        &self,
        project_name: &str,
        project_id: &str,
        tasks: &[eix_core::Task],
    ) -> Result<String> {
        let mut out = format!("Task board update for {project_name}:");
        let mut queued = 0usize;
        let mut running = 0usize;
        let mut done = 0usize;
        let mut failed = 0usize;
        let mut cancelled = 0usize;
        let mut active: Vec<&eix_core::Task> = Vec::new();
        let mut terminal: Vec<&eix_core::Task> = Vec::new();
        for task in tasks {
            match task.state {
                eix_core::TaskState::Queued => {
                    queued += 1;
                    active.push(task);
                }
                eix_core::TaskState::Running => {
                    running += 1;
                    active.push(task);
                }
                eix_core::TaskState::Done => {
                    done += 1;
                    terminal.push(task);
                }
                eix_core::TaskState::Failed => {
                    failed += 1;
                    terminal.push(task);
                }
                eix_core::TaskState::Cancelled => {
                    cancelled += 1;
                    terminal.push(task);
                }
            }
        }
        out.push_str(&format!(
            "\n{queued} queued · {running} running · {done} done · {failed} failed · \
             {cancelled} cancelled"
        ));
        if !tasks.is_empty() && queued + running == 0 {
            out.push_str("\nAll tasks are finished; nothing is running or queued.");
        }
        if !active.is_empty() {
            let now = now_ms();
            out.push_str("\n\nActive:");
            for task in active.iter().take(20) {
                out.push_str(&format!(
                    "\n- [{}] {} · id {}",
                    task.state.as_str(),
                    task.title,
                    task.id
                ));
                if let Some(group) = task.conflict_group.as_deref() {
                    out.push_str(&format!(" · group {group}"));
                }
                if task.attempts > 0 {
                    out.push_str(&format!(" · {} attempt(s)", task.attempts));
                }
                if task.state == eix_core::TaskState::Running {
                    let started = task.started_at.unwrap_or(task.created_at);
                    let minutes = now.saturating_sub(started) / 60_000;
                    out.push_str(&format!(" · running {minutes}m"));
                }
                if let Some(session_id) = task.session_id.as_deref() {
                    out.push_str(&format!(
                        " · session {}",
                        &session_id[..session_id.len().min(8)]
                    ));
                }
                if let Some(reason) = task.blocked_reason.as_deref() {
                    out.push_str(&format!("\n  blocked: {reason}"));
                }
            }
            if active.len() > 20 {
                out.push_str(&format!("\n- ({} more active)", active.len() - 20));
            }
        }
        if !terminal.is_empty() {
            // Newest first: the coordinator needs the outcome of what just
            // happened, not the oldest row in the table.
            terminal.sort_by_key(|task| {
                std::cmp::Reverse(
                    task.finished_at
                        .or(task.started_at)
                        .unwrap_or(task.created_at),
                )
            });
            out.push_str("\n\nRecent finished:");
            for task in terminal.iter().take(8) {
                out.push_str(&format!(
                    "\n- [{}] {} · id {}",
                    task.state.as_str(),
                    task.title,
                    task.id
                ));
                if task.attempts > 0 {
                    out.push_str(&format!(" · {} attempt(s)", task.attempts));
                }
                if let Some(session_id) = task.session_id.as_deref() {
                    out.push_str(&format!(
                        " · session {}",
                        &session_id[..session_id.len().min(8)]
                    ));
                }
                if let Some(result) = task.result_summary.as_deref() {
                    let mut preview = result
                        .lines()
                        .filter(|line| !line.trim().is_empty())
                        .take(3)
                        .map(str::trim)
                        .collect::<Vec<_>>()
                        .join(" ");
                    if preview.chars().count() > 400 {
                        preview = preview.chars().take(400).collect::<String>() + "…";
                    }
                    if !preview.is_empty() {
                        out.push_str(&format!("\n  result: {preview}"));
                    }
                }
                if !task.commands.is_empty() {
                    out.push_str(&format!("\n  verification: {}", task.commands.join(" · ")));
                }
            }
        }
        // A task's write set is what it may touch; a lock is a file being
        // written at this instant. They are different facts, so they are
        // reported separately instead of one "leased paths" block that outlived
        // the write.
        if !active.is_empty() {
            out.push_str("\n\nWrite sets:");
            for task in active.iter().take(20) {
                if task.write_set.is_empty() {
                    continue;
                }
                let paths: Vec<String> = task
                    .write_set
                    .iter()
                    .map(|intent| intent.path.to_string_lossy().to_string())
                    .collect();
                out.push_str(&format!(
                    "\n- {}: {}",
                    &task.id[..task.id.len().min(8)],
                    paths.join(", ")
                ));
            }
        }
        let held = self.write_locks.held_paths();
        if !held.is_empty() {
            out.push_str("\n\nWriting right now:");
            for (path, owner) in &held {
                out.push_str(&format!(
                    "\n- {} · task {}",
                    path.display(),
                    &owner.task_id[..owner.task_id.len().min(8)]
                ));
            }
        }
        let blocked = self.store.sessions_for_project(project_id)?;
        let has_worker = blocked
            .iter()
            .any(|session| !session.is_coordinator() && !session.is_agent() && !session.archived);
        let waiting: Vec<&Session> = blocked
            .iter()
            .filter(|session| session.status.needs_attention())
            .collect();
        if !waiting.is_empty() {
            out.push_str("\nWaiting on you:");
            for session in waiting {
                out.push_str(&format!(
                    "\n- {} ({})",
                    session.name,
                    session.status.as_str()
                ));
            }
        }
        if let Ok(Some(status)) = self.store.project_status(project_id) {
            if !status.trim().is_empty() {
                out.push_str(&format!("\n\nCoordinator report:\n{}", status.trim()));
            }
        }
        if queued > 0 && !has_worker {
            out.push_str(
                "\nNo worker session can take this work, so queued tasks cannot be dispatched. \
                 Pass `worker: true` to `spawn_task`, or cancel the tasks that should not run.",
            );
        }
        out.push_str(
            "\n\nDo not poll: a queued or running task will wake you when it reaches a terminal \
             state, so end the turn instead of calling `list_tasks` again or spawning a task that \
             waits or polls. Answer a progress question from this board; use `list_tasks` only \
             when the user asks for detail that is not shown here. Finished work is relayed as \
             soon as each task settles, even while other tasks are still queued or running; when a \
             wake carries one or more reports, summarize each separately, one summary per task, \
             then stop without waiting for the rest of the batch. Do not open \
             another verification round for work that is already Done. Otherwise dispatch queued \
             work with `route_task`, add a \
             task with `spawn_task`, cancel a mistaken or stuck task with `cancel_task`, or record \
             status with `report`. Do not edit files.",
        );
        Ok(out)
    }

    /// The board a coordinator sees at the start of every turn.
    ///
    /// This is how the user asks for progress: their prompt starts a turn, and
    /// the coordinator reads the current board before answering. Returns `None`
    /// for every non-coordinator, so no other session pays for it.
    async fn coordinator_turn_notice(&self, session: &Session) -> Option<String> {
        if !session.is_coordinator() {
            return None;
        }
        let project_id = session.project_id.as_deref()?;
        let project = self.store.get_project(project_id).ok().flatten()?;
        let tasks = self.store.list_tasks(project_id).ok()?;
        let mut notice = self
            .project_board_snapshot(&project.name, project_id, &tasks)
            .ok()?;
        // Cards matter as much as tasks: a worker blocked on a card is stalled
        // work, and the coordinator is the one who can unblock it.
        match self.project_inbox(project_id).await {
            Ok(inbox) if !inbox.items.is_empty() => {
                let waiting = inbox.items.iter().filter(|item| !item.queued).count();
                let queued = inbox.queued;
                notice.push_str(&format!(
                    "\n\nPending cards: {waiting} on screen, {queued} queued behind them."
                ));
                for item in inbox.items.iter().filter(|item| !item.queued).take(6) {
                    notice.push_str(&format!(
                        "\n- {} ({}): {}",
                        item.session_name, item.kind, item.summary
                    ));
                }
            }
            _ => {}
        }
        Some(notice)
    }

    async fn fire_due_schedules(self: &Arc<Self>) -> Result<()> {
        let now = now_ms();
        for schedule in self.store.due_schedules(now)? {
            let Ok(session) = self.require_session(&schedule.session_id) else {
                // The session was deleted between the query and the check.
                self.store.remove_schedule(&schedule.id)?;
                continue;
            };
            if session.archived || session.status.is_busy() {
                continue;
            }
            // Reserve the slot before submitting: a failing prompt must not
            // retry every second.
            if schedule.kind == "loop" {
                let interval = schedule.interval_secs.max(1) as i64 * 1_000;
                self.store.advance_schedule(&schedule.id, now + interval)?;
            } else {
                self.store.remove_schedule(&schedule.id)?;
            }
            let params = SubmitParams {
                session_id: schedule.session_id.clone(),
                text: schedule.prompt.clone(),
                images: Vec::new(),
                // A schedule replays text the user wrote when they created it.
                origin: None,
            };
            if let Err(err) = self.submit(params).await {
                crate::log_error!(
                    "eixd: scheduled prompt {} failed: {}",
                    schedule.id,
                    redact(&format!("{err:#}"))
                );
            }
        }
        Ok(())
    }

    async fn doctor_lines(&self) -> Result<Vec<String>> {
        let config = self.config.load_full();
        let mut lines = Vec::new();
        lines.push(format!("socket   {}", self.socket.display()));
        lines.push(format!("data     {}", self.data_dir.display()));
        let config_path = eix_core::config::default_config_path();
        lines.push(format!(
            "config   {}{}",
            config_path.display(),
            if config_path.exists() {
                ""
            } else {
                " (missing, defaults)"
            }
        ));
        lines.push(format!(
            "daemon   eixd {} pid {} protocol {} uptime {}s",
            env!("CARGO_PKG_VERSION"),
            std::process::id(),
            PROTOCOL_VERSION,
            self.started.elapsed().as_secs()
        ));
        // Both unbounded paths are reported here so `eix doctor` answers "is
        // the daemon dropping work right now?" without a restart or a debugger.
        let (lags, skipped) = BUS_LAG.snapshot();
        lines.push(format!("bus      {}", lag_summary(lags, skipped)));
        let (queued, parked, merged, full, dropped) = self.project_wake.counts();
        lines.push(format!(
            "wake     {queued} queued · {parked} parked · {merged} merged · {full} refused · {dropped} dropped"
        ));
        lines.push(format!("model    {}", self.default_model()));
        lines.push(format!("api      {}", config.chat_endpoint()));
        lines.push(format!(
            "key      {}",
            if config.api_key().is_some() {
                "present"
            } else {
                "absent (set EIX_API_KEY or the configured env var)"
            }
        ));
        lines.push(format!(
            "sandbox  {} ({})",
            config.tools.sandbox.as_str(),
            eix_core::sandbox::status()
        ));
        lines.push("input    native (built-in Vim editor)".to_string());
        lines.push(format!(
            "snapshot {}",
            if config.tools.snapshots {
                "on (before apply_patch/exec_command)"
            } else {
                "off"
            }
        ));
        lines.push(format!(
            "rules    {} · network {}",
            config.tools.rules.len(),
            if config.tools.sandbox_network {
                "allowed"
            } else {
                "blocked"
            }
        ));
        lines.push("classify auto in auto mode · session model".to_string());
        let mut compat = Vec::new();
        if config.compations.claude_code {
            compat.push("claude");
        }
        if config.compations.opencode {
            compat.push("opencode");
        }
        if config.compations.codex_cli {
            compat.push("codex");
        }
        if config.compations.gemini_cli {
            compat.push("gemini");
        }
        if config.compations.pi {
            compat.push("pi");
        }
        lines.push(format!(
            "compations {}",
            if compat.is_empty() {
                "off (native .eix only)".to_string()
            } else {
                compat.join(", ")
            }
        ));
        let route = config.route(&self.default_model());
        let key = crate::context_limits::key(&route.endpoint, &route.model);
        let budget = config.context.effective_budget_tokens_with_learned(
            self.context_limits.budget(&key),
            route.context_tokens,
            config.provider_runtime.max_output_tokens as usize,
        );
        let budget = self
            .context_limits
            .failure_budget(&key)
            .map_or(budget, |failure| budget.min(failure));
        // The system prompt is never truncated: it states how the agent works,
        // and cutting it silently drops part of that contract. Report the size
        // here instead, so an oversized custom prompt or a large agent/ skill
        // set is visible before it quietly eats the request.
        let prompt_tokens = self.system_prompt_tokens(&config, &self.default_model());
        let system_cap = eix_core::BudgetPlan::for_budget(budget).system_tokens;
        // The instruction sector is never truncated either: `AGENTS.md` and a
        // skill catalog state the user's own policy, and cutting them leaves
        // the model following half a rule. Measure the sector here instead.
        let resources = self.prompt_resources(&config, &config.load_cwd).await;
        let instruction_tokens = crate::context::instruction_sector_tokens(
            &config,
            &config.load_cwd,
            (!resources.skills.is_empty()).then_some(resources.skills.as_str()),
            // `doctor.report` has no session; measure the conventions of the
            // launch directory's own project, which is the one it will run in.
            self.store
                .list_projects()
                .ok()
                .and_then(|projects| {
                    let cwd = config
                        .load_cwd
                        .canonicalize()
                        .unwrap_or_else(|_| config.load_cwd.clone());
                    projects
                        .into_iter()
                        .find(|project| cwd.starts_with(&project.root))
                        .map(|project| PathBuf::from(project.root))
                })
                .as_deref(),
        )
        .await;
        let instruction_cap = eix_core::BudgetPlan::for_budget(budget).instructions_tokens;
        lines.push(format!(
            "context  {} tokens{} · system {} of {} · instructions {} of {} · workspace summary {}",
            budget,
            if config.context.budget_tokens == 0 {
                " (auto)"
            } else {
                ""
            },
            prompt_tokens,
            system_cap,
            instruction_tokens,
            instruction_cap,
            if config.context.workspace_summary {
                "on"
            } else {
                "off"
            }
        ));
        if let Some(warning) = system_prompt_warning(prompt_tokens, system_cap) {
            lines.push(warning);
        }
        if let Some(warning) = instruction_sector_warning(instruction_tokens, instruction_cap) {
            lines.push(warning);
        }
        for warning in &config.security_warnings {
            lines.push(format!("warning  {warning}"));
        }
        lines.push(format!("sessions {}", self.store.session_count()?));
        Ok(lines)
    }

    /// Estimated size of the system prompt the next turn would send: the base
    /// prompt or `provider_runtime.system_prompt`, any model or agent extras,
    /// and the `<available_skills>` catalog. Doctor reports this instead of
    /// trimming the prompt, so an oversized one is visible to the user.
    fn system_prompt_tokens(&self, config: &Config, model: &str) -> usize {
        let session = Session::new("doctor", "doctor", &config.load_cwd);
        let resources = PromptResources::load(config, &config.load_cwd);
        let prompt = stable_system_prompt(config, model, &session, Some(&resources));
        crate::context::estimate_tokens(&prompt)
    }

    /// A daemon restart cannot resume an in-flight HTTP stream. Mark those
    /// sessions errored instead of pretending they are still running.
    async fn recover(&self) {
        self.recover_integrations().await;
        self.reconcile_tasks().await;
        self.backfill_projects().await;
        let running = match self.store.running_sessions() {
            Ok(sessions) => sessions,
            Err(err) => {
                crate::log_error!(
                    "eixd: cannot scan running sessions: {}",
                    redact(&format!("{err:#}"))
                );
                return;
            }
        };
        for session in running {
            // Only a turn that was actually running can be continued: an
            // approval or question is gone after a restart, so continuing
            // would skip the user's decision. A resumed turn is `paused` so
            // every frontend can find it in the session list; the others keep
            // the plain error marker.
            let interrupted = session.status == SessionStatus::Running;
            let message = if interrupted {
                "daemon restarted while this turn was running".to_string()
            } else {
                format!(
                    "daemon restarted while the session was {}",
                    session.status.as_str()
                )
            };
            if let Ok(event) = self.store.append_event(
                &session.id,
                EventKind::Error,
                payload(&ErrorPayload {
                    message: message.clone(),
                    interrupted,
                }),
            ) {
                self.emit_event(&event);
            }
            let target = if interrupted {
                SessionStatus::Paused
            } else {
                SessionStatus::Error
            };
            if let Err(err) = self.transition(&session.id, target) {
                crate::log_error!(
                    "eixd: cannot recover {}: {}",
                    session.id,
                    redact(&format!("{err:#}"))
                );
            }
        }
    }

    /// Attach sessions that predate projects to the project of their directory.
    ///
    /// `project_id` is resolved once, when a session is created, so every
    /// session that already existed when projects landed has `NULL` and
    /// `/project` can only answer "this session belongs to no project". Nothing
    /// else ever wrote that column for them, so the feature looked broken to the
    /// very people who had work in flight. Backfilling at startup converges the
    /// old rows; the next start finds nothing left to do.
    ///
    /// Resolution runs `git` per distinct directory rather than per session, and
    /// agent sessions are skipped: a child belongs to its parent's project, and
    /// guessing one from its cwd would file it under whatever directory the
    /// parent happened to spawn it from.
    async fn backfill_projects(&self) {
        let store = Arc::clone(&self.store);
        let sessions =
            match tokio::task::spawn_blocking(move || store.list_sessions_including(true))
                .await
                .unwrap_or_else(|err| Err(anyhow::anyhow!("session scan task failed: {err}")))
            {
                Ok(sessions) => sessions,
                Err(err) => {
                    crate::log_error!(
                        "eixd: cannot scan sessions for project backfill: {}",
                        redact(&format!("{err:#}"))
                    );
                    return;
                }
            };
        let mut resolved: HashMap<PathBuf, Option<String>> = HashMap::new();
        let mut touched: Vec<String> = Vec::new();
        let mut adopted = 0usize;
        for session in sessions {
            if session.project_id.is_some() || session.is_agent() {
                continue;
            }
            let cwd = session.cwd.clone();
            let project_id = match resolved.get(&cwd) {
                Some(project_id) => project_id.clone(),
                None => {
                    let project_id = match crate::worktree::resolve_root(&cwd).await {
                        Some(root) => {
                            let root_path = root.path.to_string_lossy().to_string();
                            self.store
                                .upsert_project(&root_path, root.kind, &project_name(&root.path))
                                .ok()
                                .map(|project| project.id)
                        }
                        None => None,
                    };
                    resolved.insert(cwd, project_id.clone());
                    project_id
                }
            };
            let Some(project_id) = project_id else {
                continue;
            };
            match self
                .store
                .set_session_project(&session.id, Some(&project_id), session.role)
            {
                Ok(Some(_)) => {
                    adopted += 1;
                    if !touched.contains(&project_id) {
                        touched.push(project_id);
                    }
                }
                Ok(None) => {}
                Err(err) => crate::log_error!(
                    "eixd: cannot attach {} to a project: {}",
                    session.id,
                    redact(&format!("{err:#}"))
                ),
            }
        }
        if adopted == 0 {
            return;
        }
        crate::log_info!("eixd: attached {adopted} pre-project session(s) to their project");
        // A project that just gained sessions needs a coordinator, exactly like
        // one created today. Only the projects this pass touched: a restart must
        // not resurrect a coordinator the user deliberately deleted.
        for project_id in touched {
            let _ = self.ensure_coordinator(&project_id).await;
        }
    }

    /// Start the prompts a previous daemon accepted but never ran. The queue
    /// lives in SQLite, so a restart only has to pump what is already there.
    /// Recovery has just marked interrupted turns `paused`; the pump starts the
    /// waiting prompt and any frontend that also resumes the old turn simply
    /// steers into it instead of running a second turn.
    fn resume_queues(self: &Arc<Self>) {
        let queued = match self.store.list_all_queued() {
            Ok(queued) => queued,
            Err(err) => {
                crate::log_error!(
                    "eixd: cannot read restored queues: {}",
                    redact(&format!("{err:#}"))
                );
                return;
            }
        };
        let mut sessions: Vec<String> = Vec::new();
        for (session_id, _) in queued {
            if !sessions.contains(&session_id) {
                sessions.push(session_id);
            }
        }
        for session_id in sessions {
            let daemon = Arc::clone(self);
            tokio::spawn(async move {
                daemon.pump_queued(&session_id).await;
            });
        }
    }

    /// Active integration rows cannot make progress after a restart: the
    /// worker that owned them is gone. Abort any half-finished rebase (which
    /// restores the pre-rebase branch) and put the item back in the retry
    /// queue; a merge that already landed is a no-op on the next attempt.
    async fn recover_integrations(&self) {
        let states = match self.store.list_integrations() {
            Ok(states) => states,
            Err(err) => {
                crate::log_error!(
                    "eixd: cannot scan integrations: {}",
                    redact(&format!("{err:#}"))
                );
                return;
            }
        };
        for mut state in states {
            if !state.status.is_active() {
                continue;
            }
            if let Ok(Some(session)) = self.store.get_session(&state.session_id) {
                if let Some(worktree) = session.worktree.as_deref() {
                    if crate::worktree::in_rebase(worktree).await {
                        if let Err(err) = self
                            .recover_stale_rebase(&session, worktree, state.status)
                            .await
                        {
                            crate::log_error!(
                                "eixd: cannot recover stale rebase for {}: {}",
                                state.session_id,
                                redact(&format!("{err:#}"))
                            );
                        }
                    }
                }
            }
            state.status = IntegrationStatus::Retrying;
            state.stage = None;
            state.error = Some("daemon restarted during integration; retrying".into());
            state.next_retry_at = Some(now_ms());
            state.updated_at = now_ms();
            if let Err(err) = self.save_integration(&state) {
                crate::log_error!(
                    "eixd: cannot recover integration {}: {}",
                    state.session_id,
                    redact(&format!("{err:#}"))
                );
            }
        }
    }

    /// Recover tasks whose worker turn died with the previous daemon.
    ///
    /// A `running` row holds write leases, so leaving it behind would keep its
    /// paths rented forever. The turn itself cannot be continued — its approval
    /// cards and question prompts died with the process — so each orphan is
    /// either re-queued for a fresh worker turn, recognised as already landed,
    /// or failed once the resume budget is spent. One summary goes to the
    /// coordinator through the ordinary wake gate.
    async fn reconcile_tasks(&self) {
        // Nothing the previous process held may survive into this one.
        match self.store.clear_task_leases() {
            Ok(0) => {}
            Ok(cleared) => crate::log_info!("eixd: cleared {cleared} stale task lease(s)"),
            Err(err) => crate::log_error!(
                "eixd: cannot clear stale task leases: {}",
                redact(&format!("{err:#}"))
            ),
        }

        let tasks = match self.store.running_tasks() {
            Ok(tasks) => tasks,
            Err(err) => {
                crate::log_error!(
                    "eixd: cannot scan running tasks: {}",
                    redact(&format!("{err:#}"))
                );
                return;
            }
        };
        // A clean shutdown leaves nothing to recover: no report, no wake.
        if tasks.is_empty() {
            return;
        }

        let config = self.config.load().projects.clone();
        // One line per recovered task, keyed by project so each coordinator gets
        // a single report about its own work.
        let mut reports: HashMap<String, Vec<String>> = HashMap::new();
        for task in tasks {
            // A card raised by the dead turn would block the resumed run: it has
            // no one left to answer it.
            self.resolve_cards_for_recovery(task.session_id.as_deref())
                .await;

            let merged = task
                .session_id
                .as_deref()
                .and_then(|id| self.store.merged_commit_for_session(id).ok().flatten());
            let outcome = recovery_decision(
                merged.as_deref(),
                task.resumes,
                config.resume_on_restart,
                config.max_resume_attempts,
            );
            let line = match &outcome {
                Recovery::Landed(sha) => {
                    let note = format!("recovered after restart: already merged as {sha}");
                    let _ = self.store.set_task_result(&task.id, &note);
                    match self
                        .store
                        .set_task_state(&task.id, eix_core::TaskState::Done, None)
                    {
                        Ok(Some(updated)) => {
                            if let Ok(value) = serde_json::to_value(&updated) {
                                self.emit_value("task.updated", value);
                            }
                            format!("{} · done ({note})", task.title)
                        }
                        _ => continue,
                    }
                }
                Recovery::Resume(attempt) => {
                    let note = format!(
                        "resumed after restart (resume {attempt} of {})",
                        config.max_resume_attempts
                    );
                    match self.store.resume_task(&task.id, &note) {
                        Ok(Some(updated)) => {
                            if let Ok(value) = serde_json::to_value(&updated) {
                                self.emit_value("task.updated", value);
                            }
                            format!("{} · resumed ({note})", task.title)
                        }
                        Ok(None) => continue,
                        Err(err) => {
                            crate::log_error!(
                                "eixd: cannot resume task {}: {}",
                                task.id,
                                redact(&format!("{err:#}"))
                            );
                            continue;
                        }
                    }
                }
                Recovery::Interrupted(reason) => {
                    let _ = self.store.set_task_result(&task.id, reason);
                    match self
                        .store
                        .set_task_state(&task.id, eix_core::TaskState::Failed, None)
                    {
                        Ok(Some(updated)) => {
                            if let Ok(value) = serde_json::to_value(&updated) {
                                self.emit_value("task.updated", value);
                            }
                            format!("{} · interrupted ({reason})", task.title)
                        }
                        _ => continue,
                    }
                }
            };
            reports.entry(task.project_id).or_default().push(line);
        }

        // Exactly one report per project: relayed on the next idle moment, or
        // parked and replayed as soon as the coordinator's running turn ends.
        for (project_id, lines) in reports {
            self.note_project_task_settled(
                &project_id,
                &format!("daemon restart recovered work: {}", lines.join("; ")),
            );
        }
    }

    /// Release any approval or question card a dead turn left behind.
    ///
    /// The card's owner is gone, so nothing can answer it; resolving it as
    /// unanswered keeps the project view honest and lets the resumed run raise a
    /// fresh card if it still needs one.
    async fn resolve_cards_for_recovery(&self, session_id: Option<&str>) {
        let Some(session_id) = session_id else {
            return;
        };
        let approval = {
            let approvals = self.approvals.lock().await;
            approvals
                .get(session_id)
                .map(|pending| (pending.approval_id.clone(), pending.call_id.clone()))
        };
        if let Some((approval_id, call_id)) = approval {
            self.resolve_approval(
                session_id,
                &approval_id,
                ApprovalReply {
                    decision: ApprovalDecision::Deny,
                    reason: Some("the daemon restarted; the task is being resumed".into()),
                    patch_ops: None,
                    hunks: None,
                    scope: ApprovalScope::Once,
                },
                "restart",
            )
            .await;
            self.record_approval_resolved(session_id, &approval_id, &call_id, "restart", None);
        }
        let pending_input = self.inputs.lock().await.remove(session_id);
        if let Some(pending) = pending_input {
            let _ = pending.responder.send(std::collections::BTreeMap::new());
        }
    }
}

/// What a restart does with a task that was running when the daemon died.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Recovery {
    /// The integration queue already merged this session's branch, so the work
    /// is in the base branch and re-running it would duplicate it. Carries the
    /// commit that landed.
    Landed(String),
    /// Queue it again for a fresh worker turn. Carries the resume number.
    Resume(u32),
    /// Do not re-run: the budget is spent or resumption is switched off.
    Interrupted(String),
}

/// Decide what a restart does with one orphan.
///
/// Landed work wins over everything: re-running it would duplicate a merge.
/// Otherwise resumption needs both the switch and budget left, and the reason
/// says which one ran out so the board never lies about why a task stopped.
fn recovery_decision(
    merged_commit: Option<&str>,
    resumes: u32,
    resume_enabled: bool,
    max_resumes: u32,
) -> Recovery {
    if let Some(sha) = merged_commit {
        return Recovery::Landed(sha.to_string());
    }
    if !resume_enabled {
        return Recovery::Interrupted(
            "interrupted by a daemon restart (automatic resume is off)".to_string(),
        );
    }
    if resumes >= max_resumes {
        return Recovery::Interrupted(format!(
            "interrupted by a daemon restart after {resumes} resume attempt(s); not resumed again"
        ));
    }
    Recovery::Resume(resumes + 1)
}

/// Why a coordinator is being woken.
///
/// `Report` means the work is finished: the prompt carries every result, so the
/// coordinator only relays it to the user. `Act` means a task failed, was
/// cancelled, or wrote outside its scope, so a decision may be needed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WakeReason {
    Report,
    Act,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Transport {
    Unix,
    Tcp,
}

/// Where an RPC came from. A Unix socket is protected by filesystem
/// permissions and runs with the daemon user's own trust; TCP and HTTP clients
/// hold a shared or paired token, so a few capabilities stay local to the owner:
/// running a formatted shell command, minting pairing codes and publishing a
/// session to the web.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Origin {
    Local,
    Remote,
}

impl Transport {
    fn origin(self) -> Origin {
        match self {
            Self::Unix => Origin::Local,
            Self::Tcp => Origin::Remote,
        }
    }
}

mod agent_turns;
mod auto_name;
mod context;
mod dispatch;
mod helpers;
mod prompts;
mod sessions;
mod tool_call;
mod tooling;
mod transport;
mod turns;
mod util;

use helpers::*;
use prompts::*;
use util::*;

pub(crate) use util::{required_scope, RpcError};

/// Build a daemon with the same field wiring as [`run`], but without starting
/// the background loops (`integration_loop`, `schedule_loop`,
/// `task_dispatch_loop`, `coordinator_wake_loop`) and without recovering
/// on-disk state. Tests drive the wake and dispatch paths directly.
#[cfg(test)]
pub(crate) async fn test_daemon(config: Config) -> Result<Arc<Daemon>> {
    let nanos = SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let data_dir =
        std::env::temp_dir().join(format!("eixd-test-daemon-{}-{nanos}", std::process::id()));
    fs::create_dir_all(&data_dir)
        .with_context(|| format!("cannot create data dir {}", data_dir.display()))?;
    eix_core::config::set_spill_root(&data_dir);
    let socket = data_dir.join("eix.sock");
    let db_path = data_dir.join("eix.sqlite3");
    let store = Arc::new(Store::open(&db_path)?);
    let provider = arc_swap::ArcSwap::from_pointee(
        Provider::new(&config, &data_dir).map_err(|e| anyhow::anyhow!("{e}"))?,
    );
    let (bus, _) = broadcast::channel(2048);
    let snapshots = Snapshotter::new(data_dir.join("snapshots"));
    let staging = Staging::new(data_dir.join("staging"));
    let processes = Arc::new(ProcessRegistry::new(
        Arc::clone(&store),
        bus.clone(),
        data_dir.clone(),
    ));
    let blobs = BlobStore::new(data_dir.join("blobs"), config.images.clone());
    let memory = MemoryStore::with_max_chars(data_dir.join("memory"), config.memory.max_chars);
    let subagent_concurrency = config.tools.max_parallel_subagents;
    let plugins =
        crate::plugin::PluginManager::new(Arc::clone(&store), data_dir.clone(), bus.clone());
    plugins.load(&config).await;
    let asr = Arc::new(crate::asr::Manager::new(bus.clone()));
    let (project_wake, _project_wake_rx) = ProjectWake::new(PROJECT_WAKE_CAPACITY);
    Ok(Arc::new(Daemon {
        store,
        data_dir: data_dir.clone(),
        socket,
        build: eix_core::build_version!().to_string(),
        exe: std::env::current_exe().unwrap_or_default(),
        exe_sha256: String::new(),
        started_at_ms: eix_core::now_ms() as u64,
        config_loaded_at_ms: std::sync::atomic::AtomicU64::new(eix_core::now_ms() as u64),
        config_path: config
            .explicit_path
            .clone()
            .unwrap_or_else(eix_core::config::default_config_path),
        provider,
        config: arc_swap::ArcSwap::from_pointee(config),
        model_override: arc_swap::ArcSwap::from_pointee(None),
        auth: crate::auth::Store::under_data_dir(&data_dir),
        subagent_concurrency: AtomicUsize::new(subagent_concurrency),
        bus,
        blobs,
        blob_gc_running: AtomicBool::new(false),
        memory,
        started: Instant::now(),
        snapshots,
        snapshot_lock: Mutex::new(()),
        rewind_lock: Mutex::new(()),
        staging,
        processes,
        mcp: Mutex::new(crate::mcp::McpSet::new(data_dir.join("oauth").join("mcp"))),
        plugins,
        asr,
        lsp: Mutex::new(crate::lsp::LspSet::new()),
        todos: Mutex::new(HashMap::new()),
        task_dispatch: Mutex::new(()),
        task_dispatch_wake: Notify::new(),
        coordinator_lock: Mutex::new(()),
        project_wake,
        project_reported: std::sync::Mutex::new(HashMap::new()),
        pending_wakes: std::sync::Mutex::new(HashMap::new()),
        report_only_turns: std::sync::Mutex::new(HashMap::new()),
        board_reads: std::sync::Mutex::new(HashMap::new()),
        turns: Mutex::new(HashMap::new()),
        static_context: crate::context::StaticContextCache::new(),
        turn_ledger_cache: std::sync::Mutex::new(Vec::new()),
        turn_ledger_full_reads: AtomicUsize::new(0),
        goal_waiters: std::sync::Mutex::new(HashSet::new()),
        finished_turns: std::sync::Mutex::new(HashMap::new()),
        idempotent: std::sync::Mutex::new(HashMap::new()),
        worktree_creating: Mutex::new(HashSet::new()),
        integration_lock: Mutex::new(()),
        approvals: Mutex::new(HashMap::new()),
        approval_queue: Mutex::new(HashMap::new()),
        write_locks: WriteLocks::default(),
        always: Mutex::new(HashMap::new()),
        inputs: Mutex::new(HashMap::new()),
        btws: Mutex::new(HashMap::new()),
        notified: std::sync::Mutex::new(HashMap::new()),
        temporary_modes: std::sync::Mutex::new(HashMap::new()),
        skill_tools: Mutex::new(HashMap::new()),
        token_scales: std::sync::Mutex::new(HashMap::new()),
        compactions: std::sync::Mutex::new(HashMap::new()),
        compaction_guards: std::sync::Mutex::new(HashMap::new()),
        new_context_requests: std::sync::Mutex::new(HashSet::new()),
        model_catalog: Mutex::new(ModelCatalogCache::default()),
        context_limits: crate::context_limits::ContextLimits::load(&data_dir),
        classifier_cache: Mutex::new(HashMap::new()),
        read_cache: Mutex::new(ReadCache::default()),
        prompt_cache: Mutex::new(PromptCache::default()),
        ledger_info_cache: std::sync::Mutex::new(HashMap::new()),
        last_context_emit: std::sync::Mutex::new(HashMap::new()),
        workspace_summaries: Mutex::new(HashMap::new()),
        config_rev: AtomicUsize::new(0),
        self_config_write: AtomicBool::new(false),
        pairing: std::sync::Mutex::new(HashMap::new()),
        pairing_failures: std::sync::Mutex::new(PairingFailures::default()),
        share_sessions: std::sync::Mutex::new(HashMap::new()),
        share_failures: std::sync::Mutex::new(HashMap::new()),
    }))
}

#[cfg(test)]
mod tests;
