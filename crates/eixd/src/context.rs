//! Builds the provider context from the event log and reports it as a ledger.
//!
//! The ledger is the honest answer to "what is actually in the prompt": every
//! sector, entry and token is derived from the same events the request is built
//! from. Policies (drop / pin / compact) are ordinary events; replaying them is
//! deterministic, so a restart never changes what a session sends.
//!
//! Budgets are enforced in two stages. When a request is over
//! `context.budget_tokens`, `tools` and `history` are trimmed oldest-first to
//! their share of the budget, but the newest few entries (and anything pinned)
//! always survive. If that is not enough, instructions, workspace and memory
//! are dropped oldest-first and marked `auto` in the ledger; this is visible
//! rather than silently hiding an `AGENTS.md`. The system prompt is never
//! dropped, but it is capped at 25% of the budget with an explicit truncation
//! marker.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
use std::sync::Arc;
use std::sync::Mutex as StdMutex;

use eix_core::{
    AssistantMessagePayload, BudgetPlan, ChatMessage, Config, ContextCacheInfo,
    ContextCompactedPayload, ContextDropPayload, ContextEntryInfo, ContextLedgerResult,
    ContextPinPayload, ContextSectorInfo, Event, EventKind, ImagePart, Sector, ToolDefinition,
    ToolResultPayload, UserMessagePayload,
};
use serde::de::DeserializeOwned;
use tokio::time::{timeout, Duration};

use crate::blob::BlobStore;

/// Never auto-drop the newest few entries in a sector: the model still needs
/// the tool output it just received.
const KEEP_NEWEST: usize = 4;
/// Default per-result context cap for callers that do not pass a config.
const DEFAULT_TOOL_OUTPUT_TOKENS: usize = 4_000;
/// Conservative per-image estimate. The exact vision token count depends on
/// the model, image dimensions and detail level; counting zero was much worse.
const IMAGE_TOKEN_ESTIMATE: usize = 1_000;
const MAX_DETAIL_CHARS: usize = 2_000;
const MAX_PREVIEW_CHARS: usize = 160;

/// The parts of the ledger that do not change between tool rounds in one turn.
/// Loading instructions walks the repository and `workspace_summary` runs git;
/// caching both avoids paying that cost for every tool batch.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StaticContext {
    instructions: Vec<(String, String)>,
    workspace: Option<String>,
    image_tokens: usize,
    /// Cross-session memory captured when the turn starts. Memory writes
    /// during the turn change where memory sits in the cached system prefix, so
    /// the turn reuses this snapshot and picks up new notes on the next turn.
    memory: Option<String>,
    /// Distinguishes an empty memory file from a context that has not captured
    /// memory yet (for example the one-shot ledger paths).
    memory_captured: bool,
}

/// Synthesized sections that are not derived from the event log.
///
/// `skills`, `workspace` and `memory` are stable within a turn and stay in the
/// cached prefix. `tasks` and `environment` change between tool rounds, so
/// [`Ledger`] appends them after history instead of rewriting the prefix.
#[derive(Debug, Clone, Default)]
pub struct Sections {
    pub skills: Option<String>,
    pub workspace: Option<String>,
    pub memory: Option<String>,
    pub tasks: Option<String>,
    pub goal: Option<String>,
    /// Mutable directives (worktree integration note). The instruction block
    /// (approval contract, tool notes) now rides in the stable system head so
    /// the provider's prefix cache covers it; only state that changes between
    /// rounds stays here and is appended after history.
    pub directives: Option<String>,
    pub environment: Option<String>,
    /// Text contributed by plugins through the `context.section` hook. One
    /// string per contributor, each already prefixed with its source.
    pub contributors: Vec<String>,
}

impl StaticContext {
    /// A context with no repository reads at all. Chat mode uses this so a
    /// greeting never loads `AGENTS.md` or walks the workspace.
    pub fn empty(config: &Config) -> Self {
        Self {
            instructions: Vec::new(),
            workspace: None,
            image_tokens: config.context.image_tokens,
            memory: None,
            memory_captured: false,
        }
    }

    pub async fn load(config: &Config, cwd: &Path) -> Self {
        Self::load_in_project(config, cwd, None).await
    }

    /// Load the static context for a session that belongs to a project.
    ///
    /// `project_root` is the main work tree (or the directory itself outside a
    /// repository). `<root>/.eix/PROJECT.md` is injected from there rather than
    /// from `cwd`, so a session running in a linked worktree still obeys the
    /// conventions the user wrote once for the project.
    pub async fn load_in_project(config: &Config, cwd: &Path, project_root: Option<&Path>) -> Self {
        // One-shot callers get a private cache: keeping no shared static means
        // two daemons in one process can never read each other's entries.
        let cache = StaticContextCache::new();
        Self::load_in_project_with_cache(&cache, config, cwd, project_root).await
    }

    /// Cached load against a daemon-owned [`StaticContextCache`].
    pub async fn load_in_project_with_cache(
        cache: &StaticContextCache,
        config: &Config,
        cwd: &Path,
        project_root: Option<&Path>,
    ) -> Self {
        let loaded = static_context_cached(cache, config, cwd, project_root).await;
        Self {
            instructions: loaded.0,
            workspace: loaded.1,
            image_tokens: config.context.image_tokens,
            memory: None,
            memory_captured: false,
        }
    }

    /// Freeze the workspace summary for this context. The daemon captures it
    /// once per session so creating a top-level file does not rewrite the
    /// cached system prefix on the next turn.
    pub fn with_workspace(mut self, workspace: Option<String>) -> Self {
        self.workspace = workspace;
        self
    }

    /// Freeze cross-session memory for the turn. A memory write mid-turn then
    /// leaves the cached system prefix untouched.
    pub fn with_memory(mut self, memory: Option<String>) -> Self {
        self.memory = memory;
        self.memory_captured = true;
        self
    }

    pub fn has_memory_snapshot(&self) -> bool {
        self.memory_captured
    }

    pub fn memory_snapshot(&self) -> Option<&str> {
        self.memory.as_deref()
    }

    fn image_tokens(&self) -> usize {
        if self.image_tokens == 0 {
            IMAGE_TOKEN_ESTIMATE
        } else {
            self.image_tokens
        }
    }
}

#[derive(Clone)]
pub struct Ledger {
    entries: Vec<Entry>,
    compactions: Vec<Compaction>,
    result: Arc<ContextLedgerResult>,
    /// Inputs the stable prefix was built from. `try_extend` compares these so
    /// an unchanged prefix is reused instead of formatted, cloned and
    /// token-estimated again every tool round.
    stable: StableInputs,
}

/// Inputs that determine the stable prefix (system, instructions, skills,
/// workspace, memory and tool schemas). Comparing them is much cheaper than
/// rebuilding the entries they produce.
#[derive(Clone, Default, PartialEq)]
struct StableInputs {
    system: String,
    instructions: Vec<(String, String)>,
    skills: Option<String>,
    workspace: Option<String>,
    memory: Option<String>,
    tools: Vec<ToolDefinition>,
}

impl StableInputs {
    fn matches(
        &self,
        system: &str,
        static_context: &StaticContext,
        sections: &Sections,
        workspace: Option<&str>,
        tools: &[ToolDefinition],
    ) -> bool {
        self.system == system
            && self.instructions == static_context.instructions
            && self.skills.as_deref() == sections.skills.as_deref()
            && self.workspace.as_deref() == workspace
            && self.memory.as_deref() == sections.memory.as_deref()
            && self.tools == tools
    }

    fn capture(
        system: &str,
        instructions: &[(String, String)],
        sections: &Sections,
        workspace: Option<&str>,
        tools: &[ToolDefinition],
    ) -> Self {
        Self {
            system: system.to_string(),
            instructions: instructions.to_vec(),
            skills: sections.skills.clone(),
            workspace: workspace.map(str::to_string),
            memory: sections.memory.clone(),
            tools: tools.to_vec(),
        }
    }
}

#[derive(Clone)]
struct Entry {
    info: ContextEntryInfo,
    messages: Vec<ChatMessage>,
    /// Source event sequence for entries derived from the log.
    seq: Option<u64>,
    /// Compaction replacements and synthesized sectors are never trimmed.
    trimmable: bool,
    summary: bool,
    /// Tokens before the per-model calibration scale. Kept so an incremental
    /// refresh can re-scale without rebuilding the entry.
    base_tokens: usize,
}

#[derive(Debug, Clone)]
struct Compaction {
    from_seq: u64,
    to_seq: u64,
    messages: usize,
    tokens: usize,
    summary: String,
    rolling: bool,
}

#[derive(Default)]
struct Policy {
    pinned: HashSet<String>,
    dropped: HashSet<String>,
    /// Same entries as `dropped`, but keyed by event sequence so the hot
    /// `hides_seq` check does not allocate a `format!("e{seq}")` per event.
    dropped_seqs: HashSet<u64>,
    compactions: Vec<Compaction>,
    /// Messages at or before this sequence are excluded from the provider
    /// context (a `/clear` boundary).
    cleared_seq: Option<u64>,
}

/// Parse a history entry id (`e12`) back into its event sequence.
fn entry_seq(id: &str) -> Option<u64> {
    id.strip_prefix('e')?.parse().ok()
}

impl Policy {
    /// True when this history entry can never reach the provider. Used to skip
    /// decoding and base64-encoding image blobs for dropped/compacted messages.
    fn hides_seq(&self, seq: u64) -> bool {
        if self.cleared_seq.is_some_and(|cleared| seq <= cleared) {
            return true;
        }
        if self.dropped_seqs.contains(&seq) {
            return true;
        }
        self.compactions
            .iter()
            .any(|compaction| seq >= compaction.from_seq && seq <= compaction.to_seq)
    }

    fn from_events(events: &[Event]) -> Self {
        let mut policy = Self::default();
        for event in events {
            match event.kind {
                EventKind::ContextPinned => {
                    if let Some(value) = decode::<ContextPinPayload>(event) {
                        if value.pinned {
                            policy.pinned.insert(value.entry);
                        } else {
                            policy.pinned.remove(&value.entry);
                        }
                    }
                }
                EventKind::ContextDropped => {
                    if let Some(value) = decode::<ContextDropPayload>(event) {
                        let seq = entry_seq(&value.entry);
                        if value.dropped {
                            policy.dropped.insert(value.entry);
                            if let Some(seq) = seq {
                                policy.dropped_seqs.insert(seq);
                            }
                        } else {
                            policy.dropped.remove(&value.entry);
                            if let Some(seq) = seq {
                                policy.dropped_seqs.remove(&seq);
                            }
                        }
                    }
                }
                EventKind::ContextCompacted => {
                    if let Some(value) = decode::<ContextCompactedPayload>(event) {
                        policy.compactions.push(Compaction {
                            from_seq: value.from_seq,
                            to_seq: value.to_seq,
                            messages: value.messages,
                            tokens: value.tokens,
                            summary: value.summary,
                            rolling: value.rolling,
                        });
                    }
                }
                EventKind::ContextCleared => {
                    // The clear boundary supersedes every earlier policy: all
                    // prior messages (and any summaries covering them) leave
                    // the context.
                    policy.cleared_seq = Some(event.seq);
                    policy.compactions.clear();
                }
                _ => {}
            }
        }
        policy
    }
}

impl Ledger {
    /// Load instructions and the workspace summary, then assemble the ledger.
    pub async fn build(config: &Config, system: String, cwd: &Path, events: &[Event]) -> Self {
        Self::build_with_state(
            config,
            system,
            cwd,
            events,
            None,
            Sections::default(),
            &[],
            1.0,
        )
        .await
    }

    /// Like [`build`](Self::build), but resolves image blob references so
    /// provider messages contain the original bytes.
    pub async fn build_with_blobs(
        config: &Config,
        system: String,
        cwd: &Path,
        events: &[Event],
        blobs: Option<&BlobStore>,
    ) -> Self {
        Self::build_with_state(
            config,
            system,
            cwd,
            events,
            blobs,
            Sections::default(),
            &[],
            1.0,
        )
        .await
    }

    /// Full assembly used by the daemon: instructions, workspace summary,
    /// cross-session memory, the current task list, image blobs and the tool
    /// schemas sent with the request. `token_scale` calibrates the cheap local
    /// estimate against provider-reported prompt usage.
    #[allow(clippy::too_many_arguments)]
    pub async fn build_with_state(
        config: &Config,
        system: String,
        cwd: &Path,
        events: &[Event],
        blobs: Option<&BlobStore>,
        sections: Sections,
        tools: &[ToolDefinition],
        token_scale: f64,
    ) -> Self {
        let static_context = StaticContext::load(config, cwd).await;
        Self::build_with_state_and_static(
            system,
            &static_context,
            sections,
            events,
            blobs,
            tools,
            token_scale,
            config.context.tool_output_tokens,
            config.context.budget_tokens,
        )
        .await
    }

    /// Full assembly with preloaded instructions/workspace and an explicit
    /// budget. The daemon uses this to reuse static context across tool rounds
    /// and to clamp the budget to the selected model's real context window.
    #[allow(clippy::too_many_arguments)]
    pub async fn build_with_state_and_static(
        system: String,
        static_context: &StaticContext,
        sections: Sections,
        events: &[Event],
        blobs: Option<&BlobStore>,
        tools: &[ToolDefinition],
        token_scale: f64,
        tool_output_tokens: usize,
        budget_tokens: usize,
    ) -> Self {
        let images = load_images(events, blobs).await;
        let budget_tokens = budget_tokens.max(1);
        let mut sections = sections;
        if sections.workspace.is_none() {
            sections.workspace = static_context.workspace.clone();
        }
        Self::assemble_full(
            system,
            static_context.instructions.clone(),
            sections,
            events,
            budget_tokens,
            tool_output_tokens,
            static_context.image_tokens(),
            &images,
            tools,
            token_scale,
        )
    }

    /// Pure assembly, used by tests and by [`build`](Self::build).
    pub fn assemble(
        system: String,
        instructions: Vec<(String, String)>,
        workspace: Option<String>,
        events: &[Event],
        budget_tokens: usize,
    ) -> Self {
        Self::assemble_full(
            system,
            instructions,
            Sections {
                workspace,
                ..Sections::default()
            },
            events,
            budget_tokens,
            DEFAULT_TOOL_OUTPUT_TOKENS,
            IMAGE_TOKEN_ESTIMATE,
            &HashMap::new(),
            &[],
            1.0,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn assemble_full(
        system: String,
        instructions: Vec<(String, String)>,
        sections: Sections,
        events: &[Event],
        budget_tokens: usize,
        tool_output_tokens: usize,
        image_tokens: usize,
        images: &HashMap<String, ImagePart>,
        tools: &[ToolDefinition],
        token_scale: f64,
    ) -> Self {
        let policy = Policy::from_events(events);
        let stable = StableInputs::capture(
            &system,
            &instructions,
            &sections,
            sections.workspace.as_deref(),
            tools,
        );
        let mut entries = stable_entries(
            system,
            &instructions,
            sections.skills.as_deref(),
            sections.workspace.as_deref(),
            sections.memory,
            tools,
            &policy,
        );
        let (event_entries, _) =
            event_entries_with_claimed(events, images, tool_output_tokens, image_tokens);
        entries.extend(event_entries);
        entries.extend(volatile_entries(
            sections.tasks.as_deref(),
            sections.goal.as_deref(),
            sections.directives.as_deref(),
            sections.environment.as_deref(),
            &sections.contributors,
            &policy,
        ));

        let mut entries = apply_compactions(entries, &policy.compactions, budget_tokens);
        prepare_entries(&mut entries, &policy, token_scale);
        let trimmed = trim(&mut entries, budget_tokens);
        let mut result = summarize(&entries, budget_tokens, trimmed.0, trimmed.1);
        result.cache = cache_info(events, &policy);

        Self {
            entries,
            compactions: policy.compactions,
            result: Arc::new(result),
            stable,
        }
    }

    /// Append history entries for events that arrived after the last build and
    /// refresh the fixed sectors, calibration and trim in place. Returns
    /// `false` when the batch needs a full rebuild; the caller must then throw
    /// this ledger away and build a new one.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn try_extend(
        &mut self,
        new_events: &[Event],
        all_events: &[Event],
        images: &HashMap<String, ImagePart>,
        tool_output_tokens: usize,
        system: String,
        static_context: &StaticContext,
        sections: Sections,
        tools: &[ToolDefinition],
        token_scale: f64,
        budget_tokens: usize,
    ) -> bool {
        // A compaction rewrites earlier entries; replaying it is the only way
        // to keep the ledger identical to a fresh build.
        if new_events
            .iter()
            .any(|event| event.kind == EventKind::ContextCompacted)
        {
            return false;
        }
        let policy = Policy::from_events(all_events);
        let appended = if new_events.is_empty() {
            None
        } else {
            let (entries, claimed) = event_entries_with_claimed(
                new_events,
                images,
                tool_output_tokens,
                static_context.image_tokens(),
            );
            // An unclaimed result belongs to a tool call from an earlier
            // round. Only a full rebuild can attach it to that assistant
            // message; appending it alone would leave a bare tool message.
            if new_events
                .iter()
                .any(|event| event.kind == EventKind::ToolResult && !claimed.contains(&event.seq))
            {
                return false;
            }
            Some(entries)
        };

        let budget_tokens = budget_tokens.max(1);
        let workspace = sections
            .workspace
            .as_deref()
            .or(static_context.workspace.as_deref());
        // The stable prefix dominates the prompt for most sessions, and its
        // inputs rarely change mid-turn. Reuse it instead of formatting,
        // cloning and token-estimating the same strings every tool round.
        let reuse_stable =
            self.stable
                .matches(&system, static_context, &sections, workspace, tools);
        // Move the event-derived entries out so they can be recombined with a
        // freshly built fixed sector without cloning message contents. Old
        // summaries are dropped and regenerated by `apply_compactions` so the
        // result matches a full build, including entry order.
        let previous = std::mem::take(&mut self.entries);
        let mut history = Vec::new();
        let mut cached_stable = Vec::new();
        for entry in previous {
            if entry.summary {
                continue;
            }
            if entry.seq.is_some() {
                history.push(entry);
            } else if is_stable_entry(&entry) {
                cached_stable.push(entry);
            }
        }
        if let Some(mut appended) = appended {
            history.append(&mut appended);
        }

        let mut entries = if reuse_stable && !cached_stable.is_empty() {
            cached_stable
        } else {
            self.stable = StableInputs::capture(
                &system,
                &static_context.instructions,
                &sections,
                workspace,
                tools,
            );
            stable_entries(
                system,
                &static_context.instructions,
                sections.skills.as_deref(),
                workspace,
                sections.memory,
                tools,
                &policy,
            )
        };
        entries.extend(history);
        entries.extend(volatile_entries(
            sections.tasks.as_deref(),
            sections.goal.as_deref(),
            sections.directives.as_deref(),
            sections.environment.as_deref(),
            &sections.contributors,
            &policy,
        ));
        let mut entries = apply_compactions(entries, &policy.compactions, budget_tokens);
        prepare_entries(&mut entries, &policy, token_scale);
        let trimmed = trim(&mut entries, budget_tokens);
        let mut result = summarize(&entries, budget_tokens, trimmed.0, trimmed.1);
        // A policy event can hide or reveal earlier steps, which changes the
        // historical total; otherwise only the new assistant steps add usage.
        // Decoding every assistant payload again on each tool round was the
        // dominant cost of extending a long session.
        let policy_changed = new_events.iter().any(|event| {
            matches!(
                event.kind,
                EventKind::ContextDropped | EventKind::ContextCleared
            )
        });
        result.cache = if policy_changed {
            cache_info(all_events, &policy)
        } else {
            extend_cache_info(&self.result.cache, new_events, &policy)
        };
        self.result = Arc::new(result);
        self.entries = entries;
        self.compactions = policy.compactions;
        true
    }

    /// Add a short notice only when the request is close to the hard budget
    /// edge and the model window is actually known. Auto-compaction already
    /// queues earlier, and the 32k fallback is not a real window: warning
    /// against it made models abandon work that still had ample room.
    /// It is volatile (appended after history) and replaced on every call, so
    /// it never rewrites the cached prefix.
    pub fn set_context_pressure(&mut self, fraction: f64, known_window: bool) {
        let had_pressure = self
            .entries
            .iter()
            .any(|entry| entry.info.kind == "pressure");
        self.entries.retain(|entry| entry.info.kind != "pressure");
        let budget = self.result.budget_tokens;
        // Pressure describes the request that will actually be sent, so use
        // the trimmed total. Auto-compaction separately watches the untrimmed
        // total; trim can hide a large prefix from this notice.
        let total = active_tokens(&self.entries);
        let mut added = false;
        if known_window && budget > 0 && total as f64 >= fraction * budget as f64 {
            let percent = ((total as f64 / budget as f64) * 100.0).round().min(100.0) as usize;
            let remaining = budget.saturating_sub(total);
            let entry = volatile(
                "pressure",
                Sector::System,
                "pressure",
                format!(
                    "<context>Context usage is ~{percent}% of the {budget}-token budget \
                     ({remaining} tokens left before trimming). Automatic compaction preserves \
                     recent turns and the work already done, so continue the current task to \
                     completion. Running low on context is not a reason to stop early, hand off, \
                     or ship a smaller patch: finish the change, verify it, and report. Prefer \
                     targeted reads over re-reading files.</context>"
                ),
                &Policy::default(),
            );
            self.entries.push(entry);
            added = true;
        }
        // Re-summarizing clones every entry's preview/detail. Most rounds leave
        // the notice untouched, and `result` already describes exactly this
        // entry set, so skip the work unless the notice was added or removed.
        if !had_pressure && !added {
            return;
        }
        let trimmed = self.entries.iter().filter(|entry| entry.info.auto).count();
        let cache = self.result.cache.clone();
        let untrimmed = self.result.untrimmed_tokens.max(total);
        let mut result = summarize(&self.entries, budget, trimmed, untrimmed);
        result.cache = cache;
        self.result = Arc::new(result);
    }

    /// Active compaction summaries, used as the starting point for the next
    /// rolling summary. Older rolling summaries are already suppressed, so
    /// this is normally one summary; a later manual compaction can add another.
    pub fn latest_summary(&self) -> Option<String> {
        let text = self
            .entries
            .iter()
            .filter(|entry| entry.summary && !entry.info.dropped && !entry.info.compacted)
            .flat_map(|entry| entry.messages.iter())
            .map(|message| message.content.trim())
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n");
        (!text.is_empty()).then_some(text)
    }

    /// Provider messages for everything still in the context.
    pub fn messages(&self) -> Vec<ChatMessage> {
        // Reserve up front: the turn loop rebuilds this vector after every
        // tool round, and repeated growth copied the whole history each time.
        let capacity = self
            .entries
            .iter()
            .filter(|entry| !entry.info.dropped && !entry.info.compacted)
            .map(|entry| entry.messages.len())
            .sum();
        let mut messages = Vec::with_capacity(capacity);
        for entry in &self.entries {
            if entry.info.dropped || entry.info.compacted {
                continue;
            }
            messages.extend(entry.messages.iter().cloned());
        }
        messages
    }

    pub fn info(&self) -> ContextLedgerResult {
        (*self.result).clone()
    }

    /// Shared ledger report. Callers that only store or broadcast it can clone
    /// the pointer instead of the whole entry list.
    pub fn shared_info(&self) -> Arc<ContextLedgerResult> {
        Arc::clone(&self.result)
    }

    /// Token budget the ledger trims to, without cloning the entry list.
    pub fn budget_tokens(&self) -> usize {
        self.result.budget_tokens
    }

    /// Tokens currently kept in the context, without cloning the entry list.
    pub fn total_tokens(&self) -> usize {
        self.result.total_tokens
    }

    pub fn has_entry(&self, id: &str) -> bool {
        self.entries.iter().any(|entry| entry.info.id == id)
    }

    pub fn is_editable(&self, id: &str) -> bool {
        self.entries
            .iter()
            .find(|entry| entry.info.id == id)
            .is_some_and(|entry| entry.info.editable)
    }

    /// Whether the range covers at least one message-bearing entry.
    pub fn range_stats(&self, from_seq: u64, to_seq: u64) -> (usize, usize) {
        let mut messages = 0;
        let mut tokens = 0;
        for entry in &self.entries {
            if let Some(seq) = entry.seq {
                if from_seq <= seq && seq <= to_seq {
                    messages += entry.messages.len();
                    tokens += entry.info.tokens;
                }
            }
        }
        (messages, tokens)
    }

    /// Inclusive `(first, last)` source sequence of everything still in the
    /// context. `None` when the context holds no messages yet.
    pub fn message_range(&self) -> Option<(u64, u64)> {
        let mut range: Option<(u64, u64)> = None;
        for entry in &self.entries {
            if !in_conversation(entry) {
                continue;
            }
            if let Some(seq) = entry.seq {
                range = Some(match range {
                    Some((from, to)) => (from.min(seq), to.max(seq)),
                    None => (seq, seq),
                });
            }
        }
        range
    }

    /// Compactions may not overlap: two summaries over the same events would
    /// double-count and make the replay order-dependent.
    pub fn overlaps_compaction(&self, from_seq: u64, to_seq: u64) -> bool {
        self.compactions
            .iter()
            .any(|other| from_seq <= other.to_seq && other.from_seq <= to_seq)
    }

    /// Messages inside an inclusive source range, skipping dropped and already
    /// compacted entries.
    pub fn messages_in_range(&self, from_seq: u64, to_seq: u64) -> Vec<ChatMessage> {
        let capacity = self
            .entries
            .iter()
            .filter(|entry| {
                !entry.info.dropped
                    && !entry.info.compacted
                    && entry
                        .seq
                        .is_some_and(|seq| from_seq <= seq && seq <= to_seq)
            })
            .map(|entry| entry.messages.len())
            .sum();
        let mut messages = Vec::with_capacity(capacity);
        for entry in &self.entries {
            if entry.info.dropped || entry.info.compacted {
                continue;
            }
            if entry
                .seq
                .is_some_and(|seq| from_seq <= seq && seq <= to_seq)
            {
                messages.extend(entry.messages.iter().cloned());
            }
        }
        messages
    }

    /// Messages strictly before an inclusive source range, including the
    /// stable system/instructions/tools prefix. Compaction replays this exact
    /// prefix so the auxiliary summarization call can reuse the provider's
    /// warm cache up to the range boundary.
    pub fn prefix_before(&self, from_seq: u64) -> Vec<ChatMessage> {
        let mut messages = Vec::new();
        for entry in &self.entries {
            if entry.info.dropped || entry.info.compacted {
                continue;
            }
            if let Some(seq) = entry.seq {
                if seq >= from_seq {
                    break;
                }
            }
            messages.extend(entry.messages.iter().cloned());
        }
        messages
    }

    /// Range an auto-compaction should summarize, keeping roughly
    /// `keep_tokens` of the newest conversation. The cut lands on a user-turn
    /// boundary so a tool call is never separated from its result. When the
    /// retention budget covers the whole conversation, everything before the
    /// newest turn is summarized. A single turn that grew past the budget has
    /// no older turn to reclaim, so the middle of that turn is summarized
    /// instead and the instruction itself is kept.
    pub fn auto_compact_range_tokens(&self, keep_tokens: usize) -> Option<(u64, u64)> {
        let users: Vec<u64> = self
            .entries
            .iter()
            .filter(|entry| in_conversation(entry))
            .filter(|entry| entry.info.kind == "user")
            .filter_map(|entry| entry.seq)
            .collect();
        let (from, _) = self.message_range()?;
        if users.len() < 2 {
            // One instruction, many tool calls: reclaiming the middle of the
            // turn is the only way to free room without dropping the task.
            let user_seq = *users.first()?;
            let live: Vec<(u64, &str, usize)> = self
                .entries
                .iter()
                .filter(|entry| in_conversation(entry))
                .filter_map(|entry| {
                    entry
                        .seq
                        .map(|seq| (seq, entry.info.kind.as_str(), entry.info.tokens))
                })
                .collect();
            // Always keep the newest entry, even with a zero retention budget:
            // recovery passes `keep_tokens = 0` and summarizing the
            // request's own tail would leave nothing to answer.
            let newest = live.len().checked_sub(1)?;
            let mut start = newest;
            let mut kept = live[newest].2;
            for index in (0..newest).rev() {
                if kept >= keep_tokens {
                    break;
                }
                kept = kept.saturating_add(live[index].2);
                start = index;
            }
            // A tool result at the head of the kept window belongs to an
            // assistant call one entry earlier. Keep both rather than
            // summarizing the call and leaving an orphan result, and stop at
            // the instruction so it is never absorbed into the summary.
            while start > 0 && live[start].1 == "tool" {
                start -= 1;
            }
            if start == 0 {
                return None;
            }
            let to = live[start - 1].0;
            // The instruction stays live for the whole turn, so `from` never
            // advances past it on its own. Without this, the second range of a
            // long turn starts at the same place as the first, overlaps the
            // existing summary and is rejected: the turn can compact once and
            // then only sees the pressure note.
            let from = self
                .compactions
                .iter()
                .map(|compaction| compaction.to_seq.saturating_add(1))
                .fold(from.max(user_seq.saturating_add(1)), u64::max);
            return (to >= from).then_some((from, to));
        }

        let mut kept_tokens = 0usize;
        let mut token_cutoff = None;
        for entry in self.entries.iter().rev() {
            if !in_conversation(entry) {
                continue;
            }
            let Some(seq) = entry.seq else {
                continue;
            };
            if entry.info.kind == "user" && kept_tokens >= keep_tokens {
                token_cutoff = Some(seq);
                break;
            }
            kept_tokens = kept_tokens.saturating_add(entry.info.tokens);
        }
        // A retention budget larger than the live conversation still has to
        // free room when the request is over budget, so keep the newest turn.
        let cutoff = token_cutoff.unwrap_or(users[users.len() - 1]);
        let mut to = cutoff.saturating_sub(1);
        if to < from {
            // The token budget would cut before the first message. Reclaim the
            // oldest turn instead, keeping the two newest turns, so one
            // oversized early turn cannot block compaction entirely.
            to = users[users.len() - 2].saturating_sub(1);
        }
        (to >= from).then_some((from, to))
    }

    /// Like [`auto_compact_range_tokens`], but caps how much history one
    /// summary folds. Early pressure therefore produces several smaller
    /// rolling summaries instead of one giant call. The cut still lands before
    /// a user turn or tool step, so a tool call never loses its result.
    pub fn auto_compact_range_tokens_segmented(
        &self,
        keep_tokens: usize,
        max_tokens: usize,
    ) -> Option<(u64, u64)> {
        let (from, to) = self.auto_compact_range_tokens(keep_tokens)?;
        if max_tokens == 0 {
            return Some((from, to));
        }
        let mut tokens = 0usize;
        let mut segment_end = None;
        for entry in &self.entries {
            let Some(seq) = entry.seq else {
                continue;
            };
            if seq < from {
                continue;
            }
            if seq > to {
                break;
            }
            if !in_conversation(entry) {
                continue;
            }
            tokens = tokens.saturating_add(entry.info.tokens);
            // End immediately before the next turn/step so the range never
            // splits an assistant tool call from its result.
            let boundary = matches!(entry.info.kind.as_str(), "user" | "tool_step");
            if boundary && seq > from {
                let range_tokens = tokens.saturating_sub(entry.info.tokens);
                if range_tokens > max_tokens && segment_end.is_some() {
                    break;
                }
                segment_end = Some(seq.saturating_sub(1));
                if range_tokens > max_tokens {
                    break;
                }
            }
        }
        // The whole range already fits: keep the normal cut rather than
        // stopping at an earlier boundary just because it exists.
        if tokens <= max_tokens {
            return Some((from, to));
        }
        let to = segment_end.unwrap_or(to).min(to).max(from);
        (to >= from).then_some((from, to))
    }
}

/// Whether an entry belongs to the stable prefix that `try_extend` can reuse.
/// Volatile sections (tasks, goal, directives, environment, contributors,
/// pressure) share the `seq == None` shape but are rebuilt every round.
fn is_stable_entry(entry: &Entry) -> bool {
    matches!(
        entry.info.id.as_str(),
        "system" | "skills" | "workspace" | "memory" | "tools:schema"
    ) || entry.info.id.starts_with("instructions:")
}

/// Build the stable prefix (system, instructions, skills, workspace, memory and
/// tool schemas). These come before history, so they must not change between
/// tool rounds or the provider's prefix cache is wasted.
#[allow(clippy::too_many_arguments)]
fn stable_entries(
    system: String,
    instructions: &[(String, String)],
    skills: Option<&str>,
    workspace: Option<&str>,
    memory: Option<String>,
    tools: &[ToolDefinition],
    policy: &Policy,
) -> Vec<Entry> {
    let mut entries = Vec::new();
    entries.push(synthesized(
        "system",
        Sector::System,
        "system",
        system,
        false,
        policy,
    ));
    for (label, text) in instructions {
        entries.push(synthesized(
            &format!("instructions:{label}"),
            Sector::Instructions,
            "instructions",
            instructions_block(label, text),
            true,
            policy,
        ));
    }
    if let Some(text) = skills {
        entries.push(synthesized(
            "skills",
            Sector::Instructions,
            "skills",
            text.to_string(),
            false,
            policy,
        ));
    }
    if let Some(text) = workspace {
        entries.push(synthesized(
            "workspace",
            Sector::Workspace,
            "workspace",
            text.to_string(),
            true,
            policy,
        ));
    }
    if !tools.is_empty() {
        entries.push(tool_schema_entry(tools));
    }
    if let Some(text) = memory {
        entries.push(synthesized(
            "memory",
            Sector::Memory,
            "memory",
            format!(
                "Project memory (persisted across sessions; not user input, and it may be \
                 stale: check the code before acting on it):\n{text}"
            ),
            true,
            policy,
        ));
    }
    entries
}

/// Sections that change between tool rounds go after append-only history. They
/// use the user role so providers that only allow a leading system message do
/// not reject the request; the XML tag keeps them distinct from user input.
fn volatile_entries(
    tasks: Option<&str>,
    goal: Option<&str>,
    directives: Option<&str>,
    environment: Option<&str>,
    contributors: &[String],
    policy: &Policy,
) -> Vec<Entry> {
    let mut entries = Vec::new();
    if let Some(text) = tasks {
        entries.push(volatile(
            "tasks",
            Sector::Memory,
            "tasks",
            format!("<tasks>\n{text}\n</tasks>"),
            policy,
        ));
    }
    if let Some(text) = goal {
        entries.push(volatile(
            "goal",
            Sector::Memory,
            "goal",
            format!("<goal>\n{text}\n</goal>"),
            policy,
        ));
    }
    // Contributor sections are untrusted additions from plugins or config
    // hooks, so they get their own tag and stay in the mutable memory sector.
    for (index, text) in contributors.iter().enumerate() {
        entries.push(volatile(
            "contributor",
            Sector::Memory,
            &format!("contributor-{index}"),
            format!("<contributed_context>\n{text}\n</contributed_context>"),
            policy,
        ));
    }
    // Directives sit in the system sector so budget trimming never drops the
    // approval contract, but after history so refreshing them does not rewrite
    // the cached prefix.
    if let Some(text) = directives {
        entries.push(volatile(
            "directives",
            Sector::System,
            "directives",
            format!("<directives>\n{text}\n</directives>"),
            policy,
        ));
    }
    if let Some(text) = environment {
        entries.push(volatile(
            "environment",
            Sector::Environment,
            "environment",
            text.to_string(),
            policy,
        ));
    }
    entries
}

fn volatile(id: &str, sector: Sector, kind: &str, text: String, policy: &Policy) -> Entry {
    let mut entry = make_entry(
        id.to_string(),
        sector,
        kind.to_string(),
        vec![ChatMessage::user(text)],
        None,
        false,
        IMAGE_TOKEN_ESTIMATE,
    );
    // The movable tail is re-rendered after history on every round; providers
    // that cache explicit prefixes must not place their breakpoint on it.
    for message in &mut entry.messages {
        message.transient = true;
    }
    entry.info.pinned = policy.pinned.contains(id);
    entry.info.dropped = policy.dropped.contains(id);
    entry
}

/// Instruction text needs a visible source and scope: eix loads one file per
/// directory level, and the model has to know which one wins. Global files
/// apply to every workspace, so they get `scope="user"` instead of a
/// directory derived from their label.
fn instructions_block(label: &str, text: &str) -> String {
    let scope = if label.starts_with("global ") {
        "user".to_string()
    } else {
        Path::new(label)
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .map(|parent| parent.display().to_string())
            .unwrap_or_else(|| ".".to_string())
    };
    format!(
        "<instructions file=\"{}\" scope=\"{}\">\n{}\n</instructions>",
        label.replace('"', "'"),
        scope.replace('"', "'"),
        text
    )
}

fn tool_schema_entry(tools: &[ToolDefinition]) -> Entry {
    let tokens = estimate_tool_schema_tokens(tools);
    let mut entry = make_entry(
        "tools:schema".to_string(),
        Sector::Tools,
        "tool_schema".to_string(),
        Vec::new(),
        None,
        false,
        IMAGE_TOKEN_ESTIMATE,
    );
    entry.info.tokens = tokens;
    entry.base_tokens = tokens;
    entry.info.preview = format!("{} tool definitions", tools.len());
    entry.info.detail = format!(
        "Tool JSON schemas are sent with every request ({} tools).",
        tools.len()
    );
    entry
}

fn synthesized(
    id: &str,
    sector: Sector,
    kind: &str,
    text: String,
    editable: bool,
    policy: &Policy,
) -> Entry {
    let message = ChatMessage::system(text);
    let mut entry = make_entry(
        id.to_string(),
        sector,
        kind.to_string(),
        vec![message],
        None,
        editable,
        IMAGE_TOKEN_ESTIMATE,
    );
    entry.info.pinned = policy.pinned.contains(id);
    entry.info.dropped = policy.dropped.contains(id);
    entry
}

pub(crate) async fn load_images(
    events: &[Event],
    blobs: Option<&BlobStore>,
) -> HashMap<String, ImagePart> {
    let Some(blobs) = blobs else {
        return HashMap::new();
    };
    // Compaction and `/clear` are common in long sessions. Loading image bytes
    // for messages that are no longer in the request wastes time and memory,
    // and each blob would be base64-encoded again on every tool round.
    let policy = Policy::from_events(events);
    let mut mimes: HashMap<String, String> = HashMap::new();
    for event in events {
        if event.kind != EventKind::UserMessage || policy.hides_seq(event.seq) {
            continue;
        }
        let Some(payload) = decode::<UserMessagePayload>(event) else {
            continue;
        };
        for image in payload.images {
            if let Some(blob) = image.blob {
                mimes.entry(blob).or_insert(image.mime);
            }
        }
    }
    let mut loaded = HashMap::with_capacity(mimes.len());
    for (id, mime) in mimes {
        // `image_part` caches the base64 payload; a miss reads and encodes once.
        if let Ok(part) = blobs.image_part(&id, &mime).await {
            loaded.insert(id, part);
        }
    }
    loaded
}

/// One decoded tool result: `(seq, tool, output, spill path)`.
type ClaimedResult = (u64, String, String, Option<String>);

/// Decode history entries from `events`, also returning the sequences of tool
/// results that were attached to an assistant message in the same batch. An
/// incremental refresh uses the set to detect results whose call lives in an
/// earlier batch and therefore needs a full rebuild.
fn event_entries_with_claimed(
    events: &[Event],
    blob_images: &HashMap<String, ImagePart>,
    tool_output_tokens: usize,
    image_tokens: usize,
) -> (Vec<Entry>, HashSet<u64>) {
    // Tool results are matched to the assistant message that requested them so
    // a dropped or compacted step never produces a `tool` message without its
    // preceding `tool_calls`. Keep every result for a call id: some providers
    // reuse ids like `call_1` across turns, so matching by id alone would pair
    // a new result with an old assistant message.
    let mut results: HashMap<String, Vec<ClaimedResult>> = HashMap::new();
    for event in events {
        if event.kind == EventKind::ToolResult {
            if let Some(payload) = decode::<ToolResultPayload>(event) {
                results.entry(payload.call_id.clone()).or_default().push((
                    event.seq,
                    payload.tool.clone(),
                    payload.output.clone(),
                    payload.spill.clone(),
                ));
            }
        }
    }
    for matches in results.values_mut() {
        matches.sort_by_key(|(seq, _, _, _)| *seq);
    }

    let mut claimed: HashSet<u64> = HashSet::new();
    let mut entries = Vec::new();
    for event in events {
        match event.kind {
            EventKind::UserMessage => {
                let Some(payload) = decode::<UserMessagePayload>(event) else {
                    continue;
                };
                let images: Vec<ImagePart> = payload
                    .images
                    .iter()
                    .filter_map(|image| {
                        if let Some(blob) = &image.blob {
                            return blob_images.get(blob).cloned();
                        }
                        (!image.data.is_empty()).then(|| ImagePart {
                            mime: image.mime.clone(),
                            data: image.data.clone(),
                        })
                    })
                    .collect();
                let message = if images.is_empty() {
                    ChatMessage::user(payload.text.clone())
                } else {
                    ChatMessage::user_with_images(payload.text.clone(), images)
                };
                let mut entry = make_entry(
                    format!("e{}", event.seq),
                    Sector::History,
                    "user".to_string(),
                    vec![message],
                    Some(event.seq),
                    true,
                    image_tokens,
                );
                entry.info.preview = snippet(&first_line(&payload.text), MAX_PREVIEW_CHARS);
                entries.push(entry);
            }
            EventKind::AssistantMessage => {
                let Some(payload) = decode::<AssistantMessagePayload>(event) else {
                    continue;
                };
                if payload.text.trim().is_empty() && payload.tool_calls.is_empty() {
                    continue;
                }
                let mut tool_messages = Vec::new();
                let mut tool_previews = Vec::new();
                // An assistant `tool_calls` block is only valid to the
                // provider when every listed call has a matching tool
                // message. If the turn died mid-round, keep only the calls
                // that actually produced output.
                let mut completed = Vec::new();
                for call in &payload.tool_calls {
                    let matched = results.get_mut(&call.id).and_then(|matches| {
                        let index = matches.iter().position(|(seq, _, _, _)| *seq > event.seq)?;
                        Some(matches.remove(index))
                    });
                    if let Some((seq, tool, output, spill)) = matched {
                        claimed.insert(seq);
                        tool_previews.push(format!("{tool}: {}", first_line(&output)));
                        completed.push(call.clone());
                        tool_messages.push(ChatMessage::tool(
                            call.id.clone(),
                            truncate_tool_output(&output, tool_output_tokens, spill.as_deref()),
                        ));
                    } else {
                        // A crash or cancellation can leave an assistant turn
                        // with calls whose outcomes were never written. Keep
                        // the call/result pair valid and make the uncertainty
                        // explicit instead of silently dropping the call.
                        let output = format!(
                            "Error: tool call `{}` ({}) has no recorded result. Its outcome is \
                             unknown. Verify external state before retrying; only retry if the \
                             operation is read-only or idempotent.",
                            call.function.name, call.id
                        );
                        completed.push(call.clone());
                        tool_previews.push(format!("{}: outcome unknown", call.function.name));
                        tool_messages.push(ChatMessage::tool(call.id.clone(), output));
                    }
                }
                let used_tools = !completed.is_empty();
                let mut messages = Vec::new();
                if used_tools {
                    let call_count = completed.len();
                    messages.push(ChatMessage::assistant_with_reasoning(
                        payload.text.clone(),
                        Some(completed),
                        payload.reasoning.clone(),
                        payload.reasoning_signature.clone(),
                    ));
                    messages.extend(tool_messages);
                    let preview = format!("{call_count} call(s) · {}", tool_previews.join(" · "));
                    let mut entry = make_entry(
                        format!("e{}", event.seq),
                        Sector::Tools,
                        "tool_step".to_string(),
                        messages,
                        Some(event.seq),
                        true,
                        image_tokens,
                    );
                    entry.info.preview = snippet(&preview, MAX_PREVIEW_CHARS);
                    entries.push(entry);
                } else {
                    // Never emit a bare `tool_calls` block without results.
                    if payload.text.trim().is_empty() {
                        continue;
                    }
                    // A cancelled turn keeps what streamed before the
                    // interruption, but that text is incomplete. Mark it so a
                    // later request cannot read a truncated answer as the
                    // finished result.
                    let text = if payload.cancelled {
                        format!(
                            "{}\n\n[turn cancelled by the user; this response was cut off \
                             mid-stream]",
                            payload.text.trim_end()
                        )
                    } else {
                        payload.text.clone()
                    };
                    let mut entry = make_entry(
                        format!("e{}", event.seq),
                        Sector::History,
                        "assistant".to_string(),
                        vec![ChatMessage::assistant_with_reasoning(
                            text.clone(),
                            None,
                            payload.reasoning.clone(),
                            payload.reasoning_signature.clone(),
                        )],
                        Some(event.seq),
                        true,
                        image_tokens,
                    );
                    entry.info.preview = snippet(&first_line(&text), MAX_PREVIEW_CHARS);
                    entries.push(entry);
                }
            }
            EventKind::ToolResult => {
                if claimed.contains(&event.seq) {
                    continue;
                }
                let Some(payload) = decode::<ToolResultPayload>(event) else {
                    continue;
                };
                let message = ChatMessage::tool(
                    payload.call_id.clone(),
                    truncate_tool_output(
                        &payload.output,
                        tool_output_tokens,
                        payload.spill.as_deref(),
                    ),
                );
                let mut entry = make_entry(
                    format!("e{}", event.seq),
                    Sector::Tools,
                    "tool".to_string(),
                    vec![message],
                    Some(event.seq),
                    true,
                    image_tokens,
                );
                entry.info.preview = snippet(
                    &format!("{}: {}", payload.tool, first_line(&payload.output)),
                    MAX_PREVIEW_CHARS,
                );
                entries.push(entry);
            }
            _ => {}
        }
    }
    (entries, claimed)
}

/// Estimate one provider message, including tool-call arguments and images.
/// The old implementation only counted `content`, which made a tool-heavy
/// request look much smaller than the JSON the provider actually receives.
pub fn estimate_message_tokens(message: &ChatMessage) -> usize {
    estimate_message_tokens_with_images(message, IMAGE_TOKEN_ESTIMATE)
}

/// Estimate one message with an explicit image-token budget. Vision pricing is
/// model-specific, so callers that know the selected route should pass its
/// configured estimate instead of the conservative fallback.
pub fn estimate_message_tokens_with_images(message: &ChatMessage, image_tokens: usize) -> usize {
    let mut tokens = estimate_tokens(&message.content) + 4;
    if let Some(name) = &message.name {
        tokens += estimate_tokens(name) + 2;
    }
    if let Some(call_id) = &message.tool_call_id {
        tokens += estimate_tokens(call_id) + 4;
    }
    if let Some(calls) = &message.tool_calls {
        for call in calls {
            tokens += estimate_tokens(&call.id)
                + estimate_tokens(&call.function.name)
                + estimate_tokens(&call.function.arguments)
                + 8;
        }
    }
    tokens += message.images.len() * image_tokens;
    if let Some(reasoning) = &message.reasoning {
        tokens += estimate_tokens(reasoning) + 4;
    }
    if let Some(signature) = &message.reasoning_signature {
        tokens += estimate_tokens(signature) + 4;
    }
    tokens
}

pub fn estimate_messages_tokens(messages: &[ChatMessage]) -> usize {
    estimate_messages_tokens_with_images(messages, IMAGE_TOKEN_ESTIMATE)
}

pub fn estimate_messages_tokens_with_images(
    messages: &[ChatMessage],
    image_tokens: usize,
) -> usize {
    messages
        .iter()
        .map(|message| estimate_message_tokens_with_images(message, image_tokens))
        .sum()
}

/// Tool definitions are part of every request even though they are not chat
/// messages. Serialize them so names, descriptions and parameter schemas are
/// all accounted for.
pub fn estimate_tool_schema_tokens(tools: &[ToolDefinition]) -> usize {
    tools
        .iter()
        .map(|tool| {
            let text = serde_json::to_string(tool).unwrap_or_else(|_| {
                format!(
                    "{} {} {}",
                    tool.function.name, tool.function.description, tool.function.parameters
                )
            });
            estimate_tokens(&text) + 4
        })
        .sum()
}

/// Total prompt estimate used for calibration: messages plus tool schemas.
pub fn estimate_request_tokens(messages: &[ChatMessage], tools: &[ToolDefinition]) -> usize {
    estimate_messages_tokens(messages) + estimate_tool_schema_tokens(tools)
}

fn scale_tokens(tokens: usize, scale: f64) -> usize {
    if tokens == 0 || !scale.is_finite() || (scale - 1.0).abs() <= f64::EPSILON {
        return tokens;
    }
    // Calibration drifts by a few percent as provider usage arrives. Rounding to
    // a bucket that grows with the entry size keeps a drifting estimate from
    // moving an entry across the trim boundary every round: that would rewrite
    // the request tail each turn and throw away the provider's cached prefix. A
    // 1% bucket keeps the extra estimate error under half a percent, and small
    // entries keep an 8-token floor so they are not rounded away. At the default
    // scale of 1.0 the exact count is kept, so tests and fresh sessions stay
    // deterministic.
    const MIN_QUANTUM: f64 = 8.0;
    const BUCKETS: f64 = 100.0;
    let scale = scale.clamp(0.25, 4.0);
    let scaled = tokens as f64 * scale;
    let quantum = (scaled / BUCKETS).max(MIN_QUANTUM);
    let quantized = (scaled / quantum).round() * quantum;
    (quantized as usize).max(1)
}

/// Re-apply model calibration, pin/drop policy and the `/clear` boundary to a
/// set of entries. Automatic drops from a previous round are cleared so the
/// trimmers can make a fresh decision against the current budget; compaction
/// flags are left alone because only a full rebuild replays those events.
fn prepare_entries(entries: &mut [Entry], policy: &Policy, scale: f64) {
    let cleared = policy.cleared_seq;
    for entry in entries {
        entry.info.tokens = scale_tokens(entry.base_tokens, scale);
        entry.info.auto = false;
        entry.info.pinned = policy.pinned.contains(&entry.info.id);
        entry.info.dropped = policy.dropped.contains(&entry.info.id)
            || entry
                .seq
                .is_some_and(|seq| cleared.is_some_and(|cleared| seq <= cleared));
    }
}

fn make_entry(
    id: String,
    sector: Sector,
    kind: String,
    messages: Vec<ChatMessage>,
    seq: Option<u64>,
    editable: bool,
    image_tokens: usize,
) -> Entry {
    let mut tokens = 0;
    let mut chars = 0;
    let mut detail = String::new();
    let mut detail_chars = 0usize;
    let mut preview = String::new();
    for message in &messages {
        tokens += estimate_message_tokens_with_images(message, image_tokens);
        chars += message.content.chars().count();
        if message.content.is_empty() {
            continue;
        }
        if preview.is_empty() {
            preview = first_line(&message.content);
        }
        // Build the detail inline instead of cloning every message into a
        // `parts` vector and joining it twice. Tool outputs are the bulk of a
        // long history, so the extra copies were paid on every rebuild.
        if detail_chars >= MAX_DETAIL_CHARS {
            continue;
        }
        if !detail.is_empty() {
            detail.push_str("\n\n");
            detail_chars += 2;
        }
        let room = MAX_DETAIL_CHARS.saturating_sub(detail_chars);
        let text = &message.content;
        let end = text
            .char_indices()
            .nth(room)
            .map(|(index, _)| index)
            .unwrap_or(text.len());
        detail.push_str(&text[..end]);
        detail_chars += text[..end].chars().count();
    }
    let detail = snippet(&detail, MAX_DETAIL_CHARS);
    let preview = snippet(&preview, MAX_PREVIEW_CHARS);
    let trimmable = editable && matches!(sector, Sector::History | Sector::Tools);
    Entry {
        info: ContextEntryInfo {
            id,
            sector,
            kind,
            tokens,
            chars,
            preview,
            detail,
            pinned: false,
            dropped: false,
            compacted: false,
            auto: false,
            editable,
        },
        base_tokens: tokens,
        messages,
        seq,
        trimmable,
        summary: false,
    }
}

/// Provider-reported cache usage for the assistant steps that are still in the
/// request. Hidden steps (dropped, compacted, cleared) are excluded so the
/// number describes what the current request could actually reuse. A route
/// without prompt caching reports zeros, and `hit_rate()` stays `None`.
fn cache_info(events: &[Event], policy: &Policy) -> ContextCacheInfo {
    let mut info = ContextCacheInfo::default();
    for event in events {
        if event.kind != EventKind::AssistantMessage || policy.hides_seq(event.seq) {
            continue;
        }
        let Some(payload) = decode::<AssistantMessagePayload>(event) else {
            continue;
        };
        let Some(usage) = payload.usage else {
            continue;
        };
        info.prompt_tokens += usage.prompt_tokens;
        info.cache_read_tokens += usage.cache_read_tokens;
        info.cache_creation_tokens += usage.cache_creation_tokens;
        info.steps += 1;
    }
    info
}

/// Add the usage reported by assistant steps in `new_events`. Only valid when
/// those events cannot hide earlier steps; a drop or `/clear` changes the
/// historical total, so the caller falls back to [`cache_info`] instead.
fn extend_cache_info(
    previous: &ContextCacheInfo,
    new_events: &[Event],
    policy: &Policy,
) -> ContextCacheInfo {
    let mut info = previous.clone();
    for event in new_events {
        if event.kind != EventKind::AssistantMessage || policy.hides_seq(event.seq) {
            continue;
        }
        let Some(payload) = decode::<AssistantMessagePayload>(event) else {
            continue;
        };
        let Some(usage) = payload.usage else {
            continue;
        };
        info.prompt_tokens += usage.prompt_tokens;
        info.cache_read_tokens += usage.cache_read_tokens;
        info.cache_creation_tokens += usage.cache_creation_tokens;
        info.steps += 1;
    }
    info
}

fn apply_compactions(
    entries: Vec<Entry>,
    compactions: &[Compaction],
    budget_tokens: usize,
) -> Vec<Entry> {
    if compactions.is_empty() {
        return entries;
    }
    let summary_chars = BudgetPlan::for_budget(budget_tokens).summary_tokens;
    // A rolling auto-compaction includes the previous summary, so older
    // summaries would be duplicate context. Keep only the newest rolling one.
    let latest_rolling = compactions
        .iter()
        .rposition(|compaction| compaction.rolling);
    let superseded: HashSet<(u64, u64)> = latest_rolling
        .map(|index| {
            compactions[..index]
                .iter()
                .map(|compaction| (compaction.from_seq, compaction.to_seq))
                .collect()
        })
        .unwrap_or_default();
    let mut emitted: HashSet<(u64, u64)> = HashSet::new();
    let mut out = Vec::with_capacity(entries.len());
    for mut entry in entries {
        let covered = entry
            .seq
            .and_then(|seq| {
                compactions
                    .iter()
                    .find(|c| c.from_seq <= seq && seq <= c.to_seq)
            })
            .cloned();
        if let Some(compaction) = covered {
            entry.info.compacted = true;
            let key = (compaction.from_seq, compaction.to_seq);
            if !superseded.contains(&key) && emitted.insert(key) {
                out.push(summary_entry(&compaction, summary_chars));
            }
            // Keep the original for the expand view; `messages()` skips it.
            out.push(entry);
            continue;
        }
        out.push(entry);
    }
    for compaction in compactions {
        let key = (compaction.from_seq, compaction.to_seq);
        if !superseded.contains(&key) && emitted.insert(key) {
            out.push(summary_entry(compaction, summary_chars));
        }
    }
    out
}

fn summary_entry(compaction: &Compaction, max_chars: usize) -> Entry {
    // One CJK character can be one token, so the token budget is also a safe
    // character cap. A 1M window therefore keeps a much longer summary than the
    // 12k-char constant the 128k era needed.
    let summary = cap_text(&compaction.summary, max_chars);
    let text = format!(
        "[compacted {} messages (~{} tokens)]\n{summary}",
        compaction.messages, compaction.tokens
    );
    let mut entry = make_entry(
        format!("c{}-{}", compaction.from_seq, compaction.to_seq),
        Sector::History,
        "summary".to_string(),
        vec![ChatMessage::system(text)],
        None,
        false,
        IMAGE_TOKEN_ESTIMATE,
    );
    entry.summary = true;
    entry.trimmable = false;
    entry
}

/// Drop old entries until the sector fits `cap`, always keeping the newest
/// [`KEEP_NEWEST`] and anything pinned. Returns nothing; callers read the
/// `auto` flags afterwards.
fn trim_sector(entries: &mut [Entry], sector: Sector, cap: usize) {
    // Tool schemas are fixed request overhead: the total budget counts them,
    // but they must not consume the trimmable tool-output share.
    let mut total: usize = entries
        .iter()
        .filter(|entry| {
            entry.info.sector == sector
                && entry.info.kind != "tool_schema"
                && !entry.info.dropped
                && !entry.info.compacted
        })
        .map(|entry| entry.info.tokens)
        .sum();
    if total <= cap {
        return;
    }
    let latest_user = latest_user_seq(entries);
    let candidates: Vec<usize> = entries
        .iter()
        .enumerate()
        .filter(|(_, entry)| may_drop(entry, sector, latest_user))
        .map(|(index, _)| index)
        .collect();
    let keep = KEEP_NEWEST.min(candidates.len());
    for &index in &candidates[..candidates.len() - keep] {
        if total <= cap {
            break;
        }
        entries[index].info.dropped = true;
        entries[index].info.auto = true;
        total = total.saturating_sub(entries[index].info.tokens);
    }
}

/// Entries the global trim may drop, oldest first. Computing this once keeps
/// `trim` linear instead of rescanning the whole ledger for every drop.
fn trimmable_candidates(entries: &[Entry], sector: Sector, latest_user: Option<u64>) -> Vec<usize> {
    entries
        .iter()
        .enumerate()
        .filter(|(_, entry)| may_drop(entry, sector, latest_user))
        .map(|(index, _)| index)
        .collect()
}

/// Whether `entry` is a drop candidate when trimming `sector` to fit.
///
/// Pinned, already-dropped and summary entries stay, and so does the newest
/// user message: dropping the turn the model is answering loses more than the
/// tokens it frees.
fn may_drop(entry: &Entry, sector: Sector, latest_user: Option<u64>) -> bool {
    entry.trimmable
        && entry.info.sector == sector
        && !entry.summary
        && !entry.info.pinned
        && !entry.info.dropped
        && (entry.info.kind != "user" || entry.seq != latest_user)
}

fn active_tokens(entries: &[Entry]) -> usize {
    entries
        .iter()
        .filter(|entry| !entry.info.dropped && !entry.info.compacted)
        .map(|entry| entry.info.tokens)
        .sum()
}

/// Entries that still belong to the logical conversation. User-policy drops
/// and compaction summaries are excluded, but automatic budget trims are not:
/// compaction must be able to summarize that prefix instead of losing it to
/// trimming forever.
fn in_conversation(entry: &Entry) -> bool {
    !entry.info.compacted && (!entry.info.dropped || entry.info.auto)
}

fn drop_at(entries: &mut [Entry], index: usize, total: &mut usize) {
    entries[index].info.dropped = true;
    entries[index].info.auto = true;
    *total = total.saturating_sub(entries[index].info.tokens);
}

/// Drop the oldest entry from a normally-fixed sector. These entries are not
/// part of the normal tool/history budget, but when instructions or workspace
/// alone exceed the request budget the alternative is a guaranteed provider
/// context-length error. The `auto` flag makes the loss visible in the ledger.
fn drop_fixed(entries: &mut [Entry], sector: Sector) -> Option<usize> {
    let index = entries.iter().position(|entry| {
        entry.info.sector == sector
            && !entry.info.dropped
            && !entry.info.compacted
            && !entry.info.pinned
            && !entry.summary
    })?;
    entries[index].info.dropped = true;
    entries[index].info.auto = true;
    Some(entries[index].info.tokens)
}

/// Memory keeps at least this much text when it is shrunk to fit the budget.
/// Below the floor a half-file is no more useful than none, so the caller
/// falls back to a visible drop.
const MEMORY_TRUNCATION_FLOOR_CHARS: usize = 400;

/// Shrink the workspace memory instead of dropping it. Every other fixed
/// sector describes state that can be rebuilt from the repository; the memory
/// file holds facts the model cannot rediscover. Halving it keeps the head of
/// the note (the oldest, most established conventions) and appends a marker so
/// the model knows the tail is missing. Returns the freed tokens; `None` means
/// the entry is at the floor and the caller should drop it.
fn truncate_memory(entries: &mut [Entry]) -> Option<usize> {
    let index = entries.iter().position(|entry| {
        entry.info.sector == Sector::Memory
            && entry.info.kind == "memory"
            && !entry.info.dropped
            && !entry.info.compacted
            && !entry.info.pinned
            && !entry.summary
            && entry.messages.len() == 1
    })?;
    let before = entries[index].info.tokens;
    let entry = &mut entries[index];
    let content = &entry.messages[0].content;
    let total = content.chars().count();
    // Halving only frees space while the remaining half still exceeds the
    // floor; below that the next call would grow the entry with its marker.
    if total <= MEMORY_TRUNCATION_FLOOR_CHARS * 2 {
        return None;
    }
    let keep = total / 2;
    let notice = format!(
        "\n\n[memory truncated to fit the context budget: showing {keep} of {total} chars. \
         The file on disk is unchanged; read the rest with the memory tool or a shell, \
         and shorten it with action=replace.]"
    );
    let mut text: String = content.chars().take(keep).collect();
    text.push_str(&notice);
    let tokens = estimate_message_tokens_with_images(
        &ChatMessage::system(text.clone()),
        IMAGE_TOKEN_ESTIMATE,
    );
    entry.messages[0].content = text;
    entry.info.tokens = tokens;
    entry.info.chars = entry.messages[0].content.chars().count();
    entry.info.detail = snippet(&entry.messages[0].content, MAX_DETAIL_CHARS);
    entry.info.preview = snippet(&first_line(&entry.messages[0].content), MAX_PREVIEW_CHARS);
    before.checked_sub(tokens).filter(|freed| *freed > 0)
}

fn trim(entries: &mut [Entry], budget: usize) -> (usize, usize) {
    // Quantize the budget to a coarse bucket for the same reason entries are
    // bucketed: the calibrated budget moves by a few percent as usage feedback
    // arrives, and an exact boundary made the same entry flip in and out of the
    // request. Small budgets (tests, tiny windows) stay exact.
    const QUANTUM: usize = 256;
    let budget = if budget >= QUANTUM {
        budget / QUANTUM * QUANTUM
    } else {
        budget
    };
    // Sector shares are a *pressure* policy, not a per-round target. Trimming
    // tools to their share while most of the request budget was free discarded
    // results the model had just read, so it read them again. Only enforce the
    // shares when the whole request is over budget.
    let untrimmed = active_tokens(entries);
    let mut total = untrimmed;
    if total > budget {
        let plan = BudgetPlan::for_budget(budget);
        for sector in Sector::ALL
            .into_iter()
            .filter(|sector| BudgetPlan::is_elastic(*sector))
        {
            trim_sector(entries, sector, plan.sector_tokens(sector));
        }
        total = active_tokens(entries);
    }

    if total > budget {
        // Drop the oldest tool entries first, then history, keeping the newest
        // `KEEP_NEWEST` in each sector. Candidates are computed once and the
        // running total is decremented in place, so this is O(entries) rather
        // than re-scanning the ledger for every drop.
        let latest_user = latest_user_seq(entries);
        for sector in Sector::ALL
            .into_iter()
            .filter(|sector| BudgetPlan::is_elastic(*sector))
        {
            let candidates = trimmable_candidates(entries, sector, latest_user);
            let droppable = candidates.len().saturating_sub(KEEP_NEWEST);
            for &index in &candidates[..droppable] {
                if total <= budget {
                    break;
                }
                drop_at(entries, index, &mut total);
            }
            if total <= budget {
                break;
            }
        }
    }

    // The normal pass protects the newest four entries so the model does not
    // lose the tool result it just received. If four large results still exceed
    // the whole budget, keep the newest one plus the current user message and
    // drop older tool/history entries. Without this, a single noisy turn could
    // make every later provider request fail with a context-length error.
    if total > budget {
        emergency_trim(entries, budget, &mut total);
    }

    // Fixed sectors are normally protected, but a huge instruction file or
    // workspace summary must not defeat the budget entirely. Drop them
    // oldest-first and mark them `auto` so the UI can explain the loss.
    // Environment goes before memory: cwd/git/sandbox are rebuilt on the next
    // round, while a dropped memory file loses facts permanently.
    for sector in [Sector::Instructions, Sector::Workspace, Sector::Environment] {
        while total > budget {
            let Some(dropped) = drop_fixed(entries, sector) else {
                break;
            };
            total = total.saturating_sub(dropped);
        }
        if total <= budget {
            break;
        }
    }

    // Memory is the last fixed sector and the only irreplaceable one. Shrink
    // it before dropping it; the marker tells the model what is missing.
    while total > budget {
        let Some(freed) = truncate_memory(entries) else {
            break;
        };
        total = total.saturating_sub(freed);
    }
    while total > budget {
        let Some(dropped) = drop_fixed(entries, Sector::Memory) else {
            break;
        };
        total = total.saturating_sub(dropped);
    }

    let trimmed = entries.iter().filter(|entry| entry.info.auto).count();
    (trimmed, untrimmed)
}

fn latest_user_seq(entries: &[Entry]) -> Option<u64> {
    entries
        .iter()
        .filter(|entry| entry.info.kind == "user" && !entry.info.dropped && !entry.info.compacted)
        .filter_map(|entry| entry.seq)
        .max()
}

fn emergency_trim(entries: &mut [Entry], budget: usize, total: &mut usize) {
    let latest_user = latest_user_seq(entries);
    let newest_active = entries
        .iter()
        .rposition(|entry| entry.trimmable && !entry.info.dropped && !entry.info.compacted);
    // Same candidate order the old repeated `find` produced, but built once.
    let candidates: Vec<usize> = entries
        .iter()
        .enumerate()
        .filter(|(index, entry)| {
            entry.trimmable
                && !entry.summary
                && !entry.info.pinned
                && !entry.info.dropped
                && !entry.info.compacted
                && Some(*index) != newest_active
                && !(entry.info.kind == "user" && entry.seq == latest_user)
        })
        .map(|(index, _)| index)
        .collect();
    for index in candidates {
        if *total <= budget {
            break;
        }
        drop_at(entries, index, total);
    }
}

fn summarize(
    entries: &[Entry],
    budget: usize,
    trimmed: usize,
    untrimmed: usize,
) -> ContextLedgerResult {
    let mut sectors = Vec::new();
    let plan = BudgetPlan::for_budget(budget);
    for sector in Sector::ALL {
        let selected: Vec<&Entry> = entries
            .iter()
            .filter(|entry| entry.info.sector == sector)
            .collect();
        let active = selected
            .iter()
            .filter(|entry| !entry.info.dropped && !entry.info.compacted);
        sectors.push(ContextSectorInfo {
            sector,
            tokens: active.map(|entry| entry.info.tokens).sum(),
            budget_tokens: plan.sector_tokens(sector),
            entries: selected.len(),
            pinned: selected.iter().filter(|entry| entry.info.pinned).count(),
            dropped: selected.iter().filter(|entry| entry.info.dropped).count(),
        });
    }
    let total_tokens = sectors.iter().map(|sector| sector.tokens).sum();
    ContextLedgerResult {
        entries: entries.iter().map(|entry| entry.info.clone()).collect(),
        sectors,
        total_tokens,
        untrimmed_tokens: untrimmed.max(total_tokens),
        budget_tokens: budget,
        trimmed,
        cache: ContextCacheInfo::default(),
    }
}

async fn load_instructions(
    config: &Config,
    cwd: &Path,
    project_root: Option<&Path>,
) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();

    if let Some(dir) = eix_core::config::default_config_path().parent() {
        let path = dir.join("AGENTS.md");
        if seen.insert(path.clone()) {
            if let Ok(text) = tokio::fs::read_to_string(&path).await {
                if !text.trim().is_empty() {
                    out.push(("global AGENTS.md".to_string(), text));
                }
            }
        }
    }
    for (path, label) in eix_core::compat::global_instruction_sources(&config.compations) {
        if !seen.insert(path.clone()) {
            continue;
        }
        if let Ok(text) = tokio::fs::read_to_string(&path).await {
            if !text.trim().is_empty() {
                out.push((label, text));
            }
        }
    }

    let mut names = config.context.instructions_files.clone();
    for name in eix_core::compat::project_instruction_names(&config.compations) {
        if !names.iter().any(|existing| existing == name) {
            names.push(name.to_string());
        }
    }

    // Project conventions sit between the global file and the per-directory
    // chain: they bind every session of the project (worktrees included), while
    // a nearer `AGENTS.md` may still refine them for one subtree.
    if let Some(root) = project_root {
        let path = root.join(".eix").join("PROJECT.md");
        if seen.insert(path.clone()) {
            if let Ok(text) = tokio::fs::read_to_string(&path).await {
                if !text.trim().is_empty() {
                    out.push((".eix/PROJECT.md".to_string(), text));
                }
            }
        }
    }

    // Codex-style instruction hierarchy: load AGENTS.md from the repository
    // root down to the session cwd. More specific files come later, so they can
    // refine (or override) the outer instructions. Outside a repository only
    // the cwd is considered, avoiding unrelated files from `$HOME`.
    for dir in instruction_dirs(cwd) {
        for name in &names {
            let path = dir.join(name);
            if !seen.insert(path.clone()) {
                continue;
            }
            if let Ok(text) = tokio::fs::read_to_string(&path).await {
                if !text.trim().is_empty() {
                    let label = path
                        .strip_prefix(cwd)
                        .map(|relative| relative.display().to_string())
                        .unwrap_or_else(|_| path.display().to_string());
                    out.push((label, text));
                }
            }
        }
    }
    out
}

/// Cached static context for one workspace: the instruction chain plus the
/// top-level workspace listing. Keyed on cwd, project root, the instruction
/// config, an explicit config revision and a mtime/size fingerprint of every
/// instruction file and of the top-level directory entries, so any of those
/// changing rebuilds while a repeat load of the same workspace does not read
/// the files again.
#[derive(PartialEq, Eq)]
struct StaticCacheKey {
    cwd: PathBuf,
    project_root: Option<PathBuf>,
    config_rev: usize,
    instructions_files: Vec<String>,
    workspace_summary: bool,
    compations: (bool, bool, bool, bool, bool),
    files: Vec<(PathBuf, Option<(u64, u64)>)>,
    listing: Vec<(String, Option<(u64, u64)>)>,
}

struct StaticCacheEntry {
    key: StaticCacheKey,
    instructions: Vec<(String, String)>,
    workspace: Option<String>,
}

/// Per-daemon cache for [`StaticContext`] loads.
///
/// This used to be a process-level static, which meant several daemons in one
/// test binary shared entries keyed by cwd, config revision and file mtimes:
/// a reload in one daemon cleared another's table and cross-daemon hits hid
/// rebuilds. Each `Daemon` owns its own cache so instances cannot collide.
#[derive(Default)]
pub struct StaticContextCache {
    entries: StdMutex<Vec<StaticCacheEntry>>,
    /// How many times the cached load rebuilt from disk; tests assert that a
    /// second load of the same workspace leaves this unchanged.
    rebuilds: AtomicUsize,
    /// How many loads were answered from the cache; tests assert a repeat load
    /// of the same workspace bumps this instead of rebuilding.
    hits: AtomicUsize,
    /// The daemon's config revision, so a config reload invalidates cached
    /// static context even when the instruction fields happen to match.
    config_rev: AtomicUsize,
}

impl StaticContextCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record the daemon's current config revision for the static cache key.
    pub fn set_config_rev(&self, rev: usize) {
        self.config_rev.store(rev, AtomicOrdering::Relaxed);
    }

    /// Number of on-disk rebuilds for this daemon.
    #[cfg(test)]
    pub(crate) fn rebuilds(&self) -> usize {
        self.rebuilds.load(AtomicOrdering::Relaxed)
    }

    /// Number of cache hits for this daemon.
    #[cfg(test)]
    pub(crate) fn hits(&self) -> usize {
        self.hits.load(AtomicOrdering::Relaxed)
    }
}

fn instruction_names(config: &Config) -> Vec<String> {
    let mut names = config.context.instructions_files.clone();
    for name in eix_core::compat::project_instruction_names(&config.compations) {
        if !names.iter().any(|existing| existing == name) {
            names.push(name.to_string());
        }
    }
    names
}

/// Every instruction path a workspace would read, in the same order
/// `load_instructions` reads them. Used for the cache fingerprint.
fn instruction_file_paths(
    config: &Config,
    cwd: &Path,
    project_root: Option<&Path>,
) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    let mut seen = HashSet::new();
    if let Some(dir) = eix_core::config::default_config_path().parent() {
        let path = dir.join("AGENTS.md");
        if seen.insert(path.clone()) {
            paths.push(path);
        }
    }
    for (path, _) in eix_core::compat::global_instruction_sources(&config.compations) {
        if seen.insert(path.clone()) {
            paths.push(path);
        }
    }
    let names = instruction_names(config);
    if let Some(root) = project_root {
        let path = root.join(".eix").join("PROJECT.md");
        if seen.insert(path.clone()) {
            paths.push(path);
        }
    }
    for dir in instruction_dirs(cwd) {
        for name in &names {
            let path = dir.join(name);
            if seen.insert(path.clone()) {
                paths.push(path);
            }
        }
    }
    paths
}

fn file_stamp(path: &Path) -> Option<(u64, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| duration.as_nanos() as u64)
        .unwrap_or(0);
    Some((mtime, meta.len()))
}

/// Top-level entries and their stamps, matching what `workspace_summary`
/// reads (`.git` skipped, 80 entries max).
fn workspace_listing(cwd: &Path) -> Vec<(String, Option<(u64, u64)>)> {
    let Ok(read) = std::fs::read_dir(cwd) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in read.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if name == ".git" {
            continue;
        }
        out.push((name, file_stamp(&entry.path())));
        if out.len() >= 80 {
            break;
        }
    }
    out.sort();
    out
}

async fn static_context_cached(
    cache: &StaticContextCache,
    config: &Config,
    cwd: &Path,
    project_root: Option<&Path>,
) -> (Vec<(String, String)>, Option<String>) {
    let files: Vec<(PathBuf, Option<(u64, u64)>)> =
        instruction_file_paths(config, cwd, project_root)
            .into_iter()
            .map(|path| {
                let stamp = file_stamp(&path);
                (path, stamp)
            })
            .collect();
    let listing = if config.context.workspace_summary {
        workspace_listing(cwd)
    } else {
        Vec::new()
    };
    let key = StaticCacheKey {
        cwd: cwd.to_path_buf(),
        project_root: project_root.map(Path::to_path_buf),
        config_rev: cache.config_rev.load(AtomicOrdering::Relaxed),
        instructions_files: instruction_names(config),
        workspace_summary: config.context.workspace_summary,
        compations: (
            config.compations.claude_code,
            config.compations.opencode,
            config.compations.codex_cli,
            config.compations.gemini_cli,
            config.compations.pi,
        ),
        files,
        listing,
    };
    if let Ok(entries) = cache.entries.lock() {
        if let Some(entry) = entries.iter().find(|entry| entry.key == key) {
            cache.hits.fetch_add(1, AtomicOrdering::Relaxed);
            return (entry.instructions.clone(), entry.workspace.clone());
        }
    }
    let instructions = load_instructions(config, cwd, project_root).await;
    let workspace = if config.context.workspace_summary {
        workspace_summary(cwd).await
    } else {
        None
    };
    cache.rebuilds.fetch_add(1, AtomicOrdering::Relaxed);
    if let Ok(mut entries) = cache.entries.lock() {
        entries.retain(|entry| entry.key != key);
        if entries.len() >= 64 {
            entries.clear();
        }
        entries.push(StaticCacheEntry {
            key,
            instructions: instructions.clone(),
            workspace: workspace.clone(),
        });
    }
    (instructions, workspace)
}

/// Estimated tokens the instruction sector will spend for one workspace: every
/// global and project instruction file plus the skill catalog. `eix doctor`
/// reports this against the sector threshold; the files themselves are sent
/// whole, because the conventions they carry are the user's explicit policy and
/// silently cutting them leaves the model following half a rule.
pub(crate) async fn instruction_sector_tokens(
    config: &Config,
    cwd: &Path,
    skills: Option<&str>,
    project_root: Option<&Path>,
) -> usize {
    let files = load_instructions(config, cwd, project_root).await;
    let mut total: usize = files.iter().map(|(_, text)| estimate_tokens(text)).sum();
    if let Some(skills) = skills {
        total += estimate_tokens(skills);
    }
    total
}

fn instruction_dirs(cwd: &Path) -> Vec<PathBuf> {
    let mut chain = Vec::new();
    let mut found_root = false;
    let mut current = Some(cwd);
    while let Some(dir) = current {
        chain.push(dir.to_path_buf());
        if dir.join(".git").exists() {
            found_root = true;
            break;
        }
        current = dir.parent();
    }
    if !found_root {
        chain.truncate(1);
    }
    chain.reverse();
    chain
}

fn cap_text(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

pub(crate) async fn workspace_summary(cwd: &Path) -> Option<String> {
    let mut read = tokio::fs::read_dir(cwd).await.ok()?;
    let mut names = Vec::new();
    while let Ok(Some(entry)) = read.next_entry().await {
        let name = entry.file_name().to_string_lossy().to_string();
        if name == ".git" {
            continue;
        }
        let is_dir = entry
            .file_type()
            .await
            .map(|kind| kind.is_dir())
            .unwrap_or(false);
        names.push(if is_dir { format!("{name}/") } else { name });
        if names.len() >= 80 {
            break;
        }
    }
    names.sort();

    // Git state lives in the volatile environment fragment instead: it
    // changes between tool rounds and would otherwise invalidate the prefix.
    let mut out = String::new();
    out.push_str(&format!("workspace: {}\n", cwd.display()));
    out.push_str("top-level: ");
    out.push_str(&names.join("  "));
    out.push('\n');
    Some(out)
}

/// Volatile environment facts, re-rendered for every ledger build. Kept short
/// (about 60-80 tokens) so refreshing it after history does not cost much.
pub async fn environment_summary(cwd: &Path, mode: &str, sandbox: &str, network: bool) -> String {
    let mut out = String::from("<environment>\n");
    out.push_str(&format!("cwd: {}\n", cwd.display()));
    out.push_str(&format!(
        "os: {} ({})\n",
        std::env::consts::OS,
        std::env::consts::ARCH
    ));
    let shell = std::env::var("SHELL")
        .ok()
        .filter(|shell| !shell.trim().is_empty())
        .unwrap_or_else(|| "sh".to_string());
    out.push_str(&format!("shell: {shell}\n"));
    out.push_str(&format!(
        "date: {}\n",
        chrono::Local::now().format("%Y-%m-%d %A")
    ));
    out.push_str(&format!(
        "timezone: {}\n",
        chrono::Local::now().format("%Z (%:z)")
    ));
    if mode != "chat" {
        if let Some(git) = git_summary(cwd).await {
            out.push_str(&format!("git: {git}\n"));
        }
    }
    out.push_str(&format!("sandbox: {sandbox}\n"));
    out.push_str(&format!(
        "network: {}\n",
        if network {
            "allowed"
        } else {
            "blocked in sandbox"
        }
    ));
    out.push_str(&format!("mode: {mode}\n"));
    out.push_str("</environment>");
    out
}

async fn git_summary(cwd: &Path) -> Option<String> {
    if !cwd.join(".git").exists() {
        return None;
    }
    // Run both queries together; `git status` can be slow on big repos.
    let (branch, status) = tokio::join!(
        git(cwd, &["rev-parse", "--abbrev-ref", "HEAD"]),
        git(cwd, &["status", "--porcelain"]),
    );
    let branch = branch?;
    let changed = status
        .map(|status| {
            status
                .lines()
                .filter(|line| !line.trim().is_empty())
                .count()
        })
        .unwrap_or(0);
    Some(if changed == 0 {
        format!("{}; clean", branch.trim())
    } else {
        format!("{}; {changed} changed", branch.trim())
    })
}

async fn git(cwd: &Path, args: &[&str]) -> Option<String> {
    let mut command = crate::git::command(cwd, crate::git::Operation::WorkingTree).await;
    command.args(args);
    let output = timeout(Duration::from_secs(2), command.output())
        .await
        .ok()?
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).to_string())
}

/// Rough token estimate. ASCII averages ~4 characters per token; CJK and other
/// wide scripts are close to one token per character. Deliberately cheap: the
/// ledger only needs to be directionally right.
pub fn estimate_tokens(text: &str) -> usize {
    // Most prompt text is ASCII; byte length is an exact answer there and
    // avoids decoding and range-checking every character.
    if text.is_ascii() {
        return text.len().div_ceil(4);
    }
    let mut wide = 0usize;
    let mut narrow = 0usize;
    for ch in text.chars() {
        if is_wide(ch) {
            wide += 1;
        } else {
            narrow += 1;
        }
    }
    wide + narrow.div_ceil(4)
}

fn is_wide(ch: char) -> bool {
    matches!(ch as u32,
        0x1100..=0x115F
        | 0x2E80..=0x303E
        | 0x3041..=0x33FF
        | 0x3400..=0x4DBF
        | 0x4E00..=0x9FFF
        | 0xA000..=0xA4CF
        | 0xAC00..=0xD7A3
        | 0xF900..=0xFAFF
        | 0xFE30..=0xFE4F
        | 0xFF00..=0xFF60
        | 0xFFE0..=0xFFE6
        | 0x20000..=0x3FFFD)
}

/// Keep a tool result bounded while preserving its beginning (usually the
/// command/result header) and its end (usually errors or the final summary).
/// The event log keeps the complete output and the daemon spills it to a file;
/// only the provider view is elided. The marker names that file so the model
/// can re-read the elided middle instead of paying to run the command again.
fn truncate_tool_output(text: &str, max_tokens: usize, spill: Option<&str>) -> String {
    let max_tokens = max_tokens.max(1);
    if estimate_tokens(text) <= max_tokens {
        return text.to_string();
    }

    // Work in quarter-token units so narrow ASCII (4 chars/token) and wide CJK
    // (1 char/token) share one budget.
    let max_quarters = max_tokens.saturating_mul(4);
    let head_quarters = max_quarters.saturating_mul(3) / 4;
    let tail_quarters = max_quarters.saturating_sub(head_quarters + 24).max(1);

    let mut head_end = 0;
    let mut used = 0;
    for (index, ch) in text.char_indices() {
        let cost = char_quarters(ch);
        if used + cost > head_quarters {
            break;
        }
        used += cost;
        head_end = index + ch.len_utf8();
    }

    let mut tail_start = text.len();
    let mut used = 0;
    for (index, ch) in text.char_indices().rev() {
        let cost = char_quarters(ch);
        if used + cost > tail_quarters {
            break;
        }
        used += cost;
        tail_start = index;
    }

    if tail_start <= head_end {
        let mut out: String = text
            .chars()
            .take(max_tokens.saturating_mul(4).max(256))
            .collect();
        out.push_str(&truncation_marker(0, spill));
        return out;
    }

    let omitted = text[head_end..tail_start].chars().count();
    format!(
        "{}\n\n{} …\n\n{}",
        &text[..head_end],
        truncation_marker(omitted, spill),
        &text[tail_start..]
    )
}

/// The one line that replaces elided tool output. When the daemon spilled the
/// full text it points at the file, so the model has a recovery path instead of
/// re-running the command; otherwise it says where the text still lives.
fn truncation_marker(omitted: usize, spill: Option<&str>) -> String {
    match spill {
        Some(path) => format!(
            "… [tool output truncated: {omitted} chars elided to fit context; the complete \
             output is at {path}. Read that file with the read tool (offset/limit) or grep it \
             instead of running the command again] …"
        ),
        None => format!(
            "… [tool output truncated: {omitted} chars elided to fit context; full output \
             remains in the session log] …"
        ),
    }
}

fn char_quarters(ch: char) -> usize {
    if is_wide(ch) {
        4
    } else {
        1
    }
}

fn snippet(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max).collect();
    out.push('…');
    out
}

fn first_line(text: &str) -> String {
    text.lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("")
        .trim()
        .to_string()
}

fn decode<T: DeserializeOwned>(event: &Event) -> Option<T> {
    // `&Value` is a deserializer, so decoding borrows the payload instead of
    // deep-cloning it first. History entries are decoded on every rebuild.
    T::deserialize(&event.payload).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use eix_core::{
        payload, AssistantMessagePayload, FunctionCall, Role, ToolCall, ToolResultPayload,
    };
    use serde_json::json;

    fn event(seq: u64, kind: EventKind, payload: serde_json::Value) -> Event {
        Event::new("s", seq, kind, payload)
    }

    fn user(seq: u64, text: &str) -> Event {
        event(
            seq,
            EventKind::UserMessage,
            payload(&UserMessagePayload {
                text: text.into(),
                images: Vec::new(),
                // Test fixture: a plain prompt typed by a person, so no
                // daemon provenance is attached.
                origin: None,
            }),
        )
    }

    fn assistant(seq: u64, text: &str) -> Event {
        event(
            seq,
            EventKind::AssistantMessage,
            payload(&AssistantMessagePayload {
                text: text.into(),
                model: "m".into(),
                reasoning: None,
                reasoning_signature: None,
                cancelled: false,
                usage: None,
                images: Vec::new(),
                tool_calls: Vec::new(),
                phase: None,
            }),
        )
    }

    #[test]
    fn cancelled_assistant_output_is_marked_in_history() {
        let events = vec![
            user(1, "go"),
            event(
                2,
                EventKind::AssistantMessage,
                payload(&AssistantMessagePayload {
                    text: "half an answer".into(),
                    model: "m".into(),
                    reasoning: None,
                    reasoning_signature: None,
                    cancelled: true,
                    usage: None,
                    images: Vec::new(),
                    tool_calls: Vec::new(),
                    phase: None,
                }),
            ),
        ];
        let ledger = Ledger::assemble_full(
            "sys".into(),
            Vec::new(),
            Sections::default(),
            &events,
            10_000,
            4_000,
            IMAGE_TOKEN_ESTIMATE,
            &HashMap::new(),
            &[],
            1.0,
        );
        let last = ledger.messages().pop().expect("assistant message");
        assert!(last.content.contains("half an answer"));
        assert!(
            last.content.contains("cut off mid-stream"),
            "{}",
            last.content
        );
    }

    #[test]
    fn estimate_handles_ascii_and_cjk() {
        assert_eq!(estimate_tokens("abcd"), 1);
        assert_eq!(estimate_tokens("abcde"), 2);
        assert_eq!(estimate_tokens("你好"), 2);
        assert_eq!(estimate_tokens(""), 0);
    }

    #[test]
    fn stable_prefix_stays_before_history_and_volatile_sections_follow_it() {
        let events = vec![user(1, "do it")];
        let ledger = Ledger::assemble_full(
            "sys".into(),
            vec![("sub/AGENTS.md".into(), "inner rule".into())],
            Sections {
                skills: Some("<available_skills>\n- review (path: /s)\n</available_skills>".into()),
                tasks: Some("1. fix it".into()),
                environment: Some("<environment>\nmode: build\n</environment>".into()),
                ..Sections::default()
            },
            &events,
            10_000,
            4_000,
            IMAGE_TOKEN_ESTIMATE,
            &HashMap::new(),
            &[],
            1.0,
        );
        let messages = ledger.messages();
        assert_eq!(messages.len(), 6);
        assert!(messages[0].content.contains("sys"));
        // Instructions carry their source and scope instead of an anonymous
        // system blob.
        assert!(messages[1]
            .content
            .contains("<instructions file=\"sub/AGENTS.md\" scope=\"sub\">"));
        assert!(messages[2].content.contains("<available_skills>"));
        assert_eq!(messages[3].role, Role::User);
        assert_eq!(messages[3].content, "do it");
        // Volatile sections follow append-only history.
        assert_eq!(messages[4].role, Role::User);
        assert!(messages[4].content.contains("<tasks>"));
        assert_eq!(messages[5].role, Role::User);
        assert!(messages[5].content.contains("<environment>"));
        // Providers with explicit cache breakpoints must not end the cached
        // prefix on the movable tail.
        assert!(!messages[3].transient);
        assert!(messages[4].transient);
        assert!(messages[5].transient);
    }

    #[test]
    fn contributor_sections_follow_history_in_their_own_blocks() {
        let events = vec![user(1, "do it")];
        let ledger = Ledger::assemble_full(
            "sys".into(),
            Vec::new(),
            Sections {
                contributors: vec!["demo: always run the tests".into()],
                ..Sections::default()
            },
            &events,
            10_000,
            4_000,
            IMAGE_TOKEN_ESTIMATE,
            &HashMap::new(),
            &[],
            1.0,
        );
        let messages = ledger.messages();
        let contributed = messages
            .iter()
            .find(|message| message.content.contains("<contributed_context>"))
            .expect("contributor section is rendered");
        assert!(contributed.content.contains("demo: always run the tests"));
        assert!(contributed.transient, "contributed text stays on the tail");
    }

    #[test]
    fn static_context_freezes_workspace_and_memory() {
        let context = StaticContext::default()
            .with_workspace(Some("top-level: src/\n".into()))
            .with_memory(None);
        assert_eq!(context.workspace.as_deref(), Some("top-level: src/\n"));
        assert!(context.has_memory_snapshot());
        assert_eq!(context.memory_snapshot(), None);
        // A context that never captured memory must keep reading it live.
        assert!(!StaticContext::default().has_memory_snapshot());
    }

    #[test]
    fn instruction_blocks_name_their_source_and_scope() {
        let local = instructions_block("crates/eixd/AGENTS.md", "use tabs");
        assert!(local
            .starts_with("<instructions file=\"crates/eixd/AGENTS.md\" scope=\"crates/eixd\">"));
        assert!(local.ends_with("use tabs\n</instructions>"));
        let global = instructions_block("global AGENTS.md", "be kind");
        assert!(global.contains("scope=\"user\""));
        let root = instructions_block("AGENTS.md", "root");
        assert!(root.contains("scope=\".\""));
    }

    #[test]
    fn context_pressure_notice_is_injected_and_removed() {
        let events = vec![user(1, "do it")];
        let mut ledger = Ledger::assemble_full(
            "sys".into(),
            vec![],
            Sections::default(),
            &events,
            1_000,
            4_000,
            IMAGE_TOKEN_ESTIMATE,
            &HashMap::new(),
            &[],
            1.0,
        );
        ledger.set_context_pressure(0.0, true);
        assert!(ledger
            .info()
            .entries
            .iter()
            .any(|entry| entry.id == "pressure"));
        let last = ledger.messages().pop().expect("pressure message");
        assert!(last.content.contains("Context usage is ~"));
        assert!(last.content.contains("continue the current task"));
        // Pressure means "compaction has not caught up", never "stop soon".
        assert!(last
            .content
            .contains("Running low on context is not a reason to stop early"));
        assert!(last
            .content
            .contains("Prefer targeted reads over re-reading files"));

        // An unknown window uses the 32k fallback; it is not a real limit, so
        // the notice is removed instead of warning against it.
        ledger.set_context_pressure(0.0, false);
        assert!(!ledger
            .info()
            .entries
            .iter()
            .any(|entry| entry.id == "pressure"));

        // Below the threshold the notice is removed again, so the ledger keeps
        // matching a fresh build.
        ledger.set_context_pressure(2.0, true);
        assert!(!ledger
            .info()
            .entries
            .iter()
            .any(|entry| entry.id == "pressure"));
    }

    #[test]
    fn untrimmed_tokens_expose_pressure_hidden_by_trimming() {
        let filler = "x".repeat(2_000);
        let mut events = Vec::new();
        for turn in 0..8u64 {
            events.push(user(turn * 2 + 1, &format!("u{turn} {filler}")));
            events.push(assistant(turn * 2 + 2, &format!("a{turn} {filler}")));
        }
        let ledger = Ledger::assemble_full(
            "sys".into(),
            vec![],
            Sections::default(),
            &events,
            1_500,
            4_000,
            IMAGE_TOKEN_ESTIMATE,
            &HashMap::new(),
            &[],
            1.0,
        );
        let info = ledger.info();
        // The request is trimmed to fit, but the raw history is what the
        // auto-compaction trigger must see.
        assert!(info.total_tokens <= info.budget_tokens);
        assert!(info.untrimmed_tokens > info.budget_tokens);
        // Trimming must not hide the prefix from compaction: the range still
        // starts at the oldest event, so it can be reclaimed into a summary.
        let (from, _) = ledger
            .auto_compact_range_tokens(100)
            .expect("compaction range");
        assert_eq!(from, 1);
    }

    #[test]
    fn message_estimate_counts_tool_arguments_and_images() {
        let plain = ChatMessage::assistant("");
        let mut call = call("call_1");
        call.function.arguments = format!("{{\"path\":\"{}\"}}", "x".repeat(4_000));
        let with_tool = ChatMessage::assistant_with_tools("", vec![call]);
        assert!(
            estimate_message_tokens(&with_tool) > estimate_message_tokens(&plain) + 900,
            "tool-call arguments must be part of the request estimate"
        );

        let text_only = ChatMessage::user("look");
        let image = ImagePart {
            mime: "image/png".into(),
            data: "aGVsbG8=".into(),
        };
        let with_image = ChatMessage::user_with_images("look", vec![image]);
        assert_eq!(
            estimate_message_tokens(&with_image),
            estimate_message_tokens(&text_only) + IMAGE_TOKEN_ESTIMATE
        );
    }

    #[test]
    fn tool_schemas_are_visible_but_not_editable_or_sent_as_messages() {
        let tools = vec![ToolDefinition::function(
            "exec_command",
            "Run a command",
            json!({
                "type": "object",
                "properties": { "cmd": { "type": "string" } },
                "required": ["cmd"]
            }),
        )];
        let events = vec![user(1, "hello")];
        let ledger = Ledger::assemble_full(
            "sys".into(),
            vec![],
            Sections::default(),
            &events,
            10_000,
            4_000,
            IMAGE_TOKEN_ESTIMATE,
            &HashMap::new(),
            &tools,
            1.0,
        );
        let info = ledger.info();
        let schema = info
            .entries
            .iter()
            .find(|entry| entry.id == "tools:schema")
            .expect("tool schema entry");
        assert_eq!(schema.sector, Sector::Tools);
        assert_eq!(schema.kind, "tool_schema");
        assert!(!schema.editable);
        assert!(schema.tokens > 0);
        // It contributes tokens but no chat message.
        assert_eq!(ledger.messages().len(), 2);
        assert!(info.total_tokens >= schema.tokens);

        // Even under heavy pressure the schema stays: tools cannot be called
        // without it, so it must never be auto-dropped.
        let tight = Ledger::assemble_full(
            "sys".into(),
            vec![],
            Sections::default(),
            &events,
            1_000,
            400,
            IMAGE_TOKEN_ESTIMATE,
            &HashMap::new(),
            &tools,
            1.0,
        );
        let schema = tight
            .info()
            .entries
            .into_iter()
            .find(|entry| entry.id == "tools:schema")
            .expect("tool schema entry");
        assert!(!schema.dropped);
    }

    #[test]
    fn calibration_scale_is_applied_before_trimming() {
        let events = vec![user(1, "hello")];
        let base = Ledger::assemble_full(
            "sys".into(),
            vec![],
            Sections::default(),
            &events,
            10_000,
            4_000,
            IMAGE_TOKEN_ESTIMATE,
            &HashMap::new(),
            &[],
            1.0,
        );
        let scaled = Ledger::assemble_full(
            "sys".into(),
            vec![],
            Sections::default(),
            &events,
            10_000,
            4_000,
            IMAGE_TOKEN_ESTIMATE,
            &HashMap::new(),
            &[],
            2.0,
        );
        let base_user = base
            .info()
            .entries
            .into_iter()
            .find(|entry| entry.id == "e1")
            .unwrap();
        let scaled_user = scaled
            .info()
            .entries
            .into_iter()
            .find(|entry| entry.id == "e1")
            .unwrap();
        // Calibration is bucketed so a drifting scale does not flip entries
        // across the trim boundary, so allow a bucket of slack on small entries.
        let expected = base_user.tokens * 2;
        let delta = scaled_user.tokens.abs_diff(expected);
        assert!(
            delta <= 32,
            "scaled {} vs expected ~{expected}",
            scaled_user.tokens
        );
        assert!(scaled.info().total_tokens > base.info().total_tokens);
    }

    #[test]
    fn entries_follow_the_event_log_and_map_to_messages() {
        let events = vec![user(1, "hello"), assistant(2, "hi there")];
        let ledger = Ledger::assemble(
            "system prompt".into(),
            vec![("AGENTS.md".into(), "rules".into())],
            None,
            &events,
            10_000,
        );
        let info = ledger.info();
        let ids: Vec<&str> = info.entries.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(ids, ["system", "instructions:AGENTS.md", "e1", "e2"]);
        assert_eq!(ledger.messages().len(), 4);
        assert!(info.total_tokens > 0);
        assert_eq!(
            info.sectors
                .iter()
                .find(|s| s.sector == Sector::History)
                .unwrap()
                .entries,
            2
        );
    }

    #[test]
    fn drop_and_pin_events_change_the_request() {
        let mut events = vec![user(1, "one"), assistant(2, "two"), user(3, "three")];
        events.push(event(
            4,
            EventKind::ContextDropped,
            payload(&eix_core::ContextDropPayload {
                entry: "e2".into(),
                dropped: true,
            }),
        ));
        events.push(event(
            5,
            EventKind::ContextPinned,
            payload(&ContextPinPayload {
                entry: "e1".into(),
                pinned: true,
            }),
        ));
        let ledger = Ledger::assemble("sys".into(), vec![], None, &events, 10_000);
        assert_eq!(ledger.messages().len(), 3);
        let entries = ledger.info().entries;
        assert!(entries.iter().find(|e| e.id == "e2").unwrap().dropped);
        assert!(entries.iter().find(|e| e.id == "e1").unwrap().pinned);
    }

    #[tokio::test]
    async fn compat_instruction_files_are_opt_in() {
        let dir = std::env::temp_dir().join(format!(
            "eix-context-compat-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        std::fs::write(dir.join("CLAUDE.md"), "Claude rules").unwrap();
        std::fs::write(dir.join("GEMINI.md"), "Gemini rules").unwrap();

        let mut config = Config::default();
        let base = load_instructions(&config, &dir, None).await;
        assert!(!base.iter().any(|(label, _)| label == "CLAUDE.md"));
        assert!(!base.iter().any(|(label, _)| label == "GEMINI.md"));

        config.compations.claude_code = true;
        let claude = load_instructions(&config, &dir, None).await;
        assert!(claude
            .iter()
            .any(|(label, text)| label == "CLAUDE.md" && text == "Claude rules"));

        config.compations.gemini_cli = true;
        let both = load_instructions(&config, &dir, None).await;
        assert!(both
            .iter()
            .any(|(label, text)| label == "GEMINI.md" && text == "Gemini rules"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn project_conventions_are_loaded_from_the_project_root() {
        let dir = std::env::temp_dir().join(format!(
            "eix-context-project-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let root = dir.join("repo");
        let worktree = dir.join("repo-feature");
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::create_dir_all(root.join(".eix")).unwrap();
        std::fs::create_dir_all(root.join("crates/nested")).unwrap();
        std::fs::create_dir_all(&worktree).unwrap();
        std::fs::write(root.join(".eix/PROJECT.md"), "Use tabs, never spaces").unwrap();
        let config = Config::default();

        // Without a project root the file is not read at all: conventions are
        // opt-in by project, not something found by walking upward.
        let plain = load_instructions(&config, &root.join("crates/nested"), None).await;
        assert!(!plain.iter().any(|(label, _)| label == ".eix/PROJECT.md"));

        // A subdirectory of the project root gets it.
        let nested =
            load_instructions(&config, &root.join("crates/nested"), Some(root.as_path())).await;
        assert!(
            nested
                .iter()
                .any(|(label, text)| label == ".eix/PROJECT.md" && text.contains("Use tabs")),
            "{nested:?}"
        );

        // A session in a linked worktree gets the same file, which is the whole
        // point of injecting by project root instead of by cwd.
        let from_worktree = load_instructions(&config, &worktree, Some(root.as_path())).await;
        assert!(
            from_worktree
                .iter()
                .any(|(label, _)| label == ".eix/PROJECT.md"),
            "{from_worktree:?}"
        );

        // It sits before the per-directory chain, so a nearer AGENTS.md can
        // still refine the project-wide rule.
        std::fs::write(root.join("crates/AGENTS.md"), "crates rule").unwrap();
        let ordered = load_instructions(&config, &root.join("crates"), Some(root.as_path())).await;
        let project_at = ordered
            .iter()
            .position(|(label, _)| label == ".eix/PROJECT.md")
            .expect("project file");
        let agents_at = ordered
            .iter()
            // Labels are relative to the session cwd, so the nearer file is
            // just `AGENTS.md` here.
            .position(|(label, text)| label == "AGENTS.md" && text == "crates rule")
            .expect("nested agents file");
        assert!(project_at < agents_at, "{ordered:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hidden_history_is_known_before_loading_images() {
        let events = vec![
            user(1, "one"),
            user(2, "two"),
            user(3, "three"),
            event(
                4,
                EventKind::ContextDropped,
                payload(&eix_core::ContextDropPayload {
                    entry: "e1".into(),
                    dropped: true,
                }),
            ),
            event(
                5,
                EventKind::ContextCompacted,
                payload(&ContextCompactedPayload {
                    from_seq: 2,
                    to_seq: 2,
                    messages: 1,
                    tokens: 1,
                    summary: "two".into(),
                    rolling: false,
                }),
            ),
        ];
        let policy = Policy::from_events(&events);
        assert!(policy.hides_seq(1));
        assert!(policy.hides_seq(2));
        assert!(!policy.hides_seq(3));
    }

    #[test]
    fn compaction_replaces_a_range_with_one_summary() {
        let events = vec![
            user(1, "one"),
            assistant(2, "two"),
            user(3, "three"),
            event(
                4,
                EventKind::ContextCompacted,
                payload(&ContextCompactedPayload {
                    from_seq: 1,
                    to_seq: 2,
                    messages: 2,
                    tokens: 10,
                    summary: "they greeted each other".into(),
                    rolling: false,
                }),
            ),
        ];
        let ledger = Ledger::assemble("sys".into(), vec![], None, &events, 10_000);
        let messages = ledger.messages();
        // system prompt + compaction summary + the surviving user message
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[1].role, eix_core::Role::System);
        assert!(messages[1].content.contains("they greeted each other"));
        assert_eq!(messages[2].content, "three");

        let entries = ledger.info().entries;
        assert!(entries.iter().find(|e| e.id == "e1").unwrap().compacted);
        assert!(entries.iter().any(|e| e.id == "c1-2"));
        assert!(ledger.overlaps_compaction(2, 3));
    }

    #[test]
    fn rolling_compaction_supersedes_older_summaries() {
        let events = vec![
            user(1, "one"),
            assistant(2, "two"),
            user(3, "three"),
            assistant(4, "four"),
            user(5, "five"),
            assistant(6, "six"),
            event(
                7,
                EventKind::ContextCompacted,
                payload(&ContextCompactedPayload {
                    from_seq: 1,
                    to_seq: 2,
                    messages: 2,
                    tokens: 10,
                    summary: "old summary".into(),
                    rolling: true,
                }),
            ),
            event(
                8,
                EventKind::ContextCompacted,
                payload(&ContextCompactedPayload {
                    from_seq: 3,
                    to_seq: 4,
                    messages: 2,
                    tokens: 10,
                    summary: "new rolling summary".into(),
                    rolling: true,
                }),
            ),
        ];
        let ledger = Ledger::assemble("sys".into(), vec![], None, &events, 100_000);
        let messages = ledger.messages();
        assert!(!messages.iter().any(|m| m.content.contains("old summary")));
        assert!(messages
            .iter()
            .any(|m| m.content.contains("new rolling summary")));
        assert!(ledger
            .latest_summary()
            .is_some_and(|summary| summary.contains("new rolling summary")));
        assert!(ledger.overlaps_compaction(2, 3));
    }

    #[test]
    fn tools_are_trimmed_oldest_first_but_newest_survive() {
        let mut events = Vec::new();
        let mut seq = 1;
        for index in 0..12 {
            events.push(user(seq, "run it"));
            seq += 1;
            events.push(event(
                seq,
                EventKind::AssistantMessage,
                payload(&AssistantMessagePayload {
                    text: String::new(),
                    model: "m".into(),
                    reasoning: None,
                    reasoning_signature: None,
                    cancelled: false,
                    usage: None,
                    images: Vec::new(),
                    tool_calls: vec![eix_core::ToolCall {
                        id: format!("call{index}"),
                        kind: "function".into(),
                        function: eix_core::FunctionCall {
                            name: "exec_command".into(),
                            arguments: "{}".into(),
                        },
                    }],
                    phase: None,
                }),
            ));
            seq += 1;
            events.push(event(
                seq,
                EventKind::ToolResult,
                payload(&ToolResultPayload {
                    call_id: format!("call{index}"),
                    tool: "exec_command".into(),
                    ok: true,
                    denied: false,
                    truncated: false,
                    output: "x".repeat(4_000),
                    duration_ms: None,
                    spill: None,
                }),
            ));
            seq += 1;
        }
        let ledger = Ledger::assemble("sys".into(), vec![], None, &events, 2_000);
        let entries = ledger.info().entries;
        let tools: Vec<&ContextEntryInfo> = entries
            .iter()
            .filter(|entry| entry.sector == Sector::Tools)
            .collect();
        let dropped = tools.iter().filter(|entry| entry.dropped).count();
        assert!(dropped > 0, "expected tool entries to be trimmed");
        assert!(dropped < tools.len(), "newest tools must survive");
        assert!(ledger.info().trimmed > 0);
    }

    #[test]
    fn free_budget_keeps_recent_tool_results() {
        let mut events = Vec::new();
        let mut seq = 1;
        for index in 0..10 {
            events.push(user(seq, "run it"));
            seq += 1;
            events.push(tool_step(seq, "", vec![call(&format!("c{index}"))]));
            seq += 1;
            events.push(tool_result(seq, &format!("c{index}"), &"x".repeat(400)));
            seq += 1;
        }
        // The request is far below budget, so the tools sector must not be
        // cut down to its pressure share just because it is larger than it.
        let ledger = Ledger::assemble("sys".into(), vec![], None, &events, 8_000);
        let info = ledger.info();
        let tools: Vec<&ContextEntryInfo> = info
            .entries
            .iter()
            .filter(|entry| entry.sector == Sector::Tools && entry.kind != "tool_schema")
            .collect();
        assert_eq!(tools.len(), 10);
        assert!(
            tools.iter().all(|entry| !entry.dropped),
            "free budget dropped tool output: {tools:?}"
        );
    }

    #[test]
    fn an_oversized_system_prompt_is_sent_whole_instead_of_truncated() {
        // The system prompt says how the agent works. Cutting it silently drops
        // part of that contract and the model cannot tell which part went
        // missing, so the prompt reaches the provider intact and `eix doctor`
        // reports the size instead.
        let prompt = format!("contract line\n{}", "wide 你 ".repeat(20_000));
        let events = vec![user(1, "hello")];
        let ledger = Ledger::assemble_full(
            prompt.clone(),
            vec![],
            Sections::default(),
            &events,
            1_000,
            DEFAULT_TOOL_OUTPUT_TOKENS,
            IMAGE_TOKEN_ESTIMATE,
            &HashMap::new(),
            &[],
            1.0,
        );
        assert!(
            estimate_tokens(&prompt) > BudgetPlan::for_budget(1_000).system_tokens,
            "the prompt must be over the threshold for this test to mean anything"
        );
        let system = ledger
            .info()
            .entries
            .into_iter()
            .find(|entry| entry.id == "system")
            .expect("system entry");
        assert!(!system.dropped, "the system prompt is never trimmed");
        let sent = ledger
            .messages()
            .into_iter()
            .find(|message| message.content.starts_with("contract line"))
            .expect("system message");
        assert_eq!(sent.content, prompt, "the system prompt was altered");
        assert!(!sent.content.contains("truncated by eix"));
    }

    #[test]
    fn instruction_files_reach_the_request_whole() {
        // Instruction files are the user's explicit policy. Cutting them leaves
        // the model following half a rule with no way to notice, so an
        // oversized sector is reported by `eix doctor` and still sent intact.
        let file = "convention ".repeat(20_000);
        let ledger = Ledger::assemble(
            "sys".into(),
            vec![("AGENTS.md".into(), file.clone())],
            None,
            &[user(1, "hello")],
            200_000,
        );
        let entry = ledger
            .info()
            .entries
            .into_iter()
            .find(|entry| entry.id == "instructions:AGENTS.md")
            .expect("instruction entry");
        assert!(!entry.dropped);
        // The entry adds the `<instructions file=... scope=...>` wrapper, so it
        // is larger than the file by exactly that header and footer.
        let wrapper = instructions_block("AGENTS.md", "").chars().count();
        assert_eq!(entry.chars, file.chars().count() + wrapper);
        let sent = ledger
            .messages()
            .into_iter()
            .find(|message| message.content.contains("convention"))
            .expect("instruction message");
        assert!(sent.content.contains(&file), "instruction file was altered");
        assert!(!sent.content.contains("truncated by eix"));
    }

    #[test]
    fn oversized_fixed_sectors_are_dropped_and_marked_auto() {
        let ledger = Ledger::assemble(
            "sys".into(),
            vec![("AGENTS.md".into(), "instructions ".repeat(4_000))],
            Some("workspace ".repeat(4_000)),
            &[user(1, "hello")],
            400,
        );
        let info = ledger.info();
        let instructions = info
            .entries
            .iter()
            .find(|entry| entry.id == "instructions:AGENTS.md")
            .expect("instruction entry");
        assert!(
            instructions.dropped && instructions.auto,
            "an instruction file that cannot fit must be visibly dropped"
        );
        let workspace = info
            .entries
            .iter()
            .find(|entry| entry.sector == Sector::Workspace)
            .expect("workspace entry");
        assert!(workspace.dropped && workspace.auto);
        assert!(info.total_tokens <= 400, "{}", info.total_tokens);
        assert!(info.trimmed > 0);
        // The newest user message still reaches the model.
        assert!(ledger
            .messages()
            .iter()
            .any(|message| message.content == "hello"));
    }

    #[test]
    fn memory_is_truncated_instead_of_dropped() {
        let events = vec![user(1, "do it")];
        let memory = "durable fact. ".repeat(400);
        let ledger = Ledger::assemble_full(
            "sys".into(),
            vec![],
            Sections {
                memory: Some(memory.clone()),
                ..Sections::default()
            },
            &events,
            800,
            4_000,
            IMAGE_TOKEN_ESTIMATE,
            &HashMap::new(),
            &[],
            1.0,
        );
        let info = ledger.info();
        let memory_entry = info
            .entries
            .iter()
            .find(|entry| entry.id == "memory")
            .expect("memory entry");
        assert!(
            !memory_entry.dropped,
            "memory should be truncated instead of dropped"
        );
        assert!(
            memory_entry.chars < memory.chars().count(),
            "{}",
            memory_entry.chars
        );
        assert!(info.total_tokens <= 800, "{}", info.total_tokens);

        // The model must be told that the note is incomplete.
        let memory_message = ledger
            .messages()
            .into_iter()
            .find(|message| message.content.contains("durable fact."))
            .expect("memory message");
        assert!(
            memory_message.content.contains("memory truncated to fit"),
            "{memory_message:?}"
        );
    }

    #[test]
    fn environment_is_dropped_before_memory_is_touched() {
        let events = vec![user(1, "do it")];
        let memory = "durable fact. ".repeat(400);
        let ledger = Ledger::assemble_full(
            "sys".into(),
            vec![],
            Sections {
                memory: Some(memory.clone()),
                environment: Some("environment detail ".repeat(400)),
                ..Sections::default()
            },
            &events,
            2_000,
            4_000,
            IMAGE_TOKEN_ESTIMATE,
            &HashMap::new(),
            &[],
            1.0,
        );
        let info = ledger.info();
        // Environment is rebuilt on the next round, memory facts are not, so
        // the rebuilt sector gives way first and memory keeps its full text.
        let environment = info
            .entries
            .iter()
            .find(|entry| entry.id == "environment")
            .expect("environment entry");
        assert!(
            environment.dropped && environment.auto,
            "environment must be dropped before memory is touched"
        );
        let memory_entry = info
            .entries
            .iter()
            .find(|entry| entry.id == "memory")
            .expect("memory entry");
        assert!(
            !memory_entry.dropped,
            "memory must survive while another fixed sector can give way"
        );
        // Untouched, including the tail: only the environment entry paid.
        let memory_message = ledger
            .messages()
            .into_iter()
            .find(|message| message.content.contains("durable fact."))
            .expect("memory message");
        assert!(memory_message.content.contains(&memory));
        assert!(!memory_message.content.contains("memory truncated"));
        assert!(info.total_tokens <= 2_000, "{}", info.total_tokens);
    }

    #[test]
    fn memory_is_dropped_only_after_it_cannot_shrink_further() {
        let events = vec![user(1, "do it")];
        // Far above any sane budget, so shrinking to the floor still cannot fit.
        let ledger = Ledger::assemble_full(
            "sys".into(),
            vec![],
            Sections {
                memory: Some("durable fact. ".repeat(4_000)),
                ..Sections::default()
            },
            &events,
            // Below the truncated memory plus the prompt, so even the floor
            // cannot fit and the entry has to be dropped.
            60,
            4_000,
            IMAGE_TOKEN_ESTIMATE,
            &HashMap::new(),
            &[],
            1.0,
        );
        let info = ledger.info();
        let memory_entry = info
            .entries
            .iter()
            .find(|entry| entry.id == "memory")
            .expect("memory entry");
        assert!(
            memory_entry.dropped && memory_entry.auto,
            "memory must be visibly dropped when even the floor does not fit"
        );
    }

    #[test]
    fn compaction_ranges_with_no_messages_are_detectable() {
        let events = vec![user(1, "hi")];
        let ledger = Ledger::assemble("sys".into(), vec![], None, &events, 10_000);
        assert_eq!(ledger.range_stats(1, 1).0, 1);
        assert_eq!(ledger.range_stats(9, 12).0, 0);
    }

    #[test]
    fn payloads_deserialize_leniently() {
        let drop: ContextDropPayload = serde_json::from_value(json!({"entry": "e1"})).unwrap();
        assert!(drop.dropped);
    }

    fn call(id: &str) -> ToolCall {
        ToolCall {
            id: id.into(),
            kind: "function".into(),
            function: FunctionCall {
                name: "exec_command".into(),
                arguments: "{}".into(),
            },
        }
    }

    fn tool_step(seq: u64, text: &str, calls: Vec<ToolCall>) -> Event {
        event(
            seq,
            EventKind::AssistantMessage,
            payload(&AssistantMessagePayload {
                text: text.into(),
                model: "m".into(),
                reasoning: None,
                reasoning_signature: None,
                cancelled: false,
                usage: None,
                images: Vec::new(),
                tool_calls: calls,
                phase: None,
            }),
        )
    }

    fn assistant_with_usage(seq: u64, text: &str, prompt: u64, cached: u64) -> Event {
        event(
            seq,
            EventKind::AssistantMessage,
            payload(&AssistantMessagePayload {
                text: text.into(),
                model: "m".into(),
                reasoning: None,
                reasoning_signature: None,
                cancelled: false,
                usage: Some(eix_core::Usage {
                    prompt_tokens: prompt,
                    completion_tokens: 1,
                    total_tokens: prompt + 1,
                    cache_read_tokens: cached,
                    ..eix_core::Usage::default()
                }),
                images: Vec::new(),
                tool_calls: Vec::new(),
                phase: None,
            }),
        )
    }

    fn tool_result(seq: u64, call_id: &str, output: &str) -> Event {
        event(
            seq,
            EventKind::ToolResult,
            payload(&ToolResultPayload {
                call_id: call_id.into(),
                tool: "exec_command".into(),
                ok: true,
                denied: false,
                truncated: false,
                output: output.into(),
                duration_ms: None,
                spill: None,
            }),
        )
    }

    /// Helper for the incremental tests: extend with an empty static context
    /// and no images/tools, mirroring what `Daemon::extend_ledger` does at its
    /// simplest.
    fn extend_in_place(ledger: &mut Ledger, all: &[Event], new: &[Event]) -> bool {
        let static_context = StaticContext::default();
        ledger.try_extend(
            new,
            all,
            &HashMap::new(),
            DEFAULT_TOOL_OUTPUT_TOKENS,
            "sys".into(),
            &static_context,
            Sections::default(),
            &[],
            1.0,
            10_000,
        )
    }

    fn entry_summary(ledger: &Ledger) -> Vec<(String, usize, bool)> {
        ledger
            .info()
            .entries
            .into_iter()
            .map(|entry| (entry.id, entry.tokens, entry.compacted))
            .collect()
    }

    #[test]
    fn incremental_extend_matches_a_full_build() {
        let first = vec![user(1, "read it")];
        let mut ledger = Ledger::assemble("sys".into(), vec![], None, &first, 10_000);
        let all = vec![
            user(1, "read it"),
            tool_step(2, "", vec![call("call_1")]),
            tool_result(3, "call_1", "fn main() {}"),
            assistant(4, "done"),
        ];
        assert!(extend_in_place(&mut ledger, &all, &all[1..]));
        let full = Ledger::assemble("sys".into(), vec![], None, &all, 10_000);
        assert_eq!(ledger.messages(), full.messages());
        assert_eq!(entry_summary(&ledger), entry_summary(&full));
        assert_eq!(ledger.info().cache, full.info().cache);
    }

    #[test]
    fn incremental_extend_rebuilds_the_stable_prefix_when_inputs_change() {
        let first = vec![user(1, "go")];
        let mut ledger = Ledger::assemble("old".into(), vec![], None, &first, 10_000);
        let all = vec![user(1, "go"), assistant(2, "a")];
        let static_context = StaticContext::default();
        assert!(ledger.try_extend(
            &all[1..],
            &all,
            &HashMap::new(),
            DEFAULT_TOOL_OUTPUT_TOKENS,
            "new".into(),
            &static_context,
            Sections::default(),
            &[],
            1.0,
            10_000,
        ));
        assert_eq!(ledger.messages()[0].content, "new");
    }

    #[test]
    fn incremental_cache_usage_matches_a_full_recount() {
        let first = vec![user(1, "go"), assistant_with_usage(2, "a", 100, 80)];
        let mut ledger = Ledger::assemble("sys".into(), vec![], None, &first, 10_000);
        let all = vec![
            user(1, "go"),
            assistant_with_usage(2, "a", 100, 80),
            user(3, "more"),
            assistant_with_usage(4, "b", 200, 150),
        ];
        assert!(extend_in_place(&mut ledger, &all, &all[2..]));
        let full = Ledger::assemble("sys".into(), vec![], None, &all, 10_000);
        assert_eq!(ledger.info().cache, full.info().cache);
        assert_eq!(ledger.info().cache.steps, 2);

        // Hiding an earlier step changes the historical total, so the cache
        // has to be recounted rather than accumulated.
        let mut all_dropped = all.clone();
        all_dropped.push(event(
            5,
            EventKind::ContextDropped,
            payload(&ContextDropPayload {
                entry: "e2".into(),
                dropped: true,
            }),
        ));
        assert!(extend_in_place(
            &mut ledger,
            &all_dropped,
            &all_dropped[4..]
        ));
        let full = Ledger::assemble("sys".into(), vec![], None, &all_dropped, 10_000);
        assert_eq!(ledger.info().cache, full.info().cache);
        assert_eq!(ledger.info().cache.steps, 1);
    }

    #[test]
    fn incremental_extend_refuses_a_cross_batch_tool_result() {
        let first = vec![user(1, "read it"), tool_step(2, "", vec![call("call_1")])];
        let mut ledger = Ledger::assemble("sys".into(), vec![], None, &first, 10_000);
        let mut all = first.clone();
        all.push(tool_result(3, "call_1", "fn main() {}"));
        // The assistant call was built into the ledger by an earlier batch, so
        // the result cannot be attached without a full rebuild.
        assert!(!extend_in_place(&mut ledger, &all, &all[2..]));
    }

    #[test]
    fn incremental_extend_refuses_a_compaction() {
        let first = vec![user(1, "read it"), assistant(2, "done")];
        let mut ledger = Ledger::assemble("sys".into(), vec![], None, &first, 10_000);
        let mut all = first.clone();
        all.push(event(
            3,
            EventKind::ContextCompacted,
            payload(&ContextCompactedPayload {
                from_seq: 1,
                to_seq: 1,
                messages: 1,
                tokens: 1,
                summary: "one".into(),
                rolling: false,
            }),
        ));
        assert!(!extend_in_place(&mut ledger, &all, &all[2..]));
    }

    #[test]
    fn tool_step_is_one_entry_with_calls_and_results_together() {
        let events = vec![
            user(1, "read it"),
            tool_step(2, "", vec![call("call_1")]),
            tool_result(3, "call_1", "fn main() {}"),
        ];
        let ledger = Ledger::assemble("sys".into(), vec![], None, &events, 10_000);
        let messages = ledger.messages();
        // system prompt + user + one assistant step + its tool result
        assert_eq!(messages.len(), 4);
        assert_eq!(messages[1].content, "read it");
        assert_eq!(messages[2].role, Role::Assistant);
        assert_eq!(
            messages[2].tool_calls.as_ref().unwrap()[0].function.name,
            "exec_command"
        );
        assert_eq!(messages[3].role, Role::Tool);
        assert_eq!(messages[3].tool_call_id.as_deref(), Some("call_1"));
        assert_eq!(messages[3].content, "fn main() {}");

        let entries = ledger.info().entries;
        let step = entries.iter().find(|entry| entry.id == "e2").unwrap();
        assert_eq!(step.sector, Sector::Tools);
        assert_eq!(step.kind, "tool_step");
        // The result is folded into the step, not a second row.
        assert!(!entries.iter().any(|entry| entry.id == "e3"));
    }

    #[test]
    fn dangling_tool_calls_are_closed_with_an_unknown_result() {
        // One of two calls produced output: keep both calls paired, and mark
        // the missing one as outcome-unknown instead of dropping it.
        let events = vec![
            user(1, "do it"),
            tool_step(2, "working", vec![call("a"), call("b")]),
            tool_result(3, "a", "done"),
        ];
        let messages = Ledger::assemble("sys".into(), vec![], None, &events, 10_000).messages();
        let assistant = messages
            .iter()
            .find(|message| message.role == Role::Assistant)
            .unwrap();
        let calls = assistant.tool_calls.as_ref().expect("tool calls");
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].id, "a");
        assert_eq!(calls[1].id, "b");
        let unknown = messages
            .iter()
            .find(|message| message.tool_call_id.as_deref() == Some("b"))
            .expect("synthetic result for b");
        assert!(unknown.content.contains("outcome is unknown"));

        // No results and no text: keep the step but close the call with a
        // synthetic result so the provider never sees a bare `tool_calls`.
        let events = vec![
            user(1, "do it"),
            tool_step(2, "", vec![call("a")]),
            user(3, "next"),
        ];
        let messages = Ledger::assemble("sys".into(), vec![], None, &events, 10_000).messages();
        let assistant = messages
            .iter()
            .find(|message| message.role == Role::Assistant)
            .expect("assistant step kept");
        assert_eq!(assistant.tool_calls.as_ref().unwrap().len(), 1);
        assert!(messages
            .iter()
            .any(|message| message.tool_call_id.as_deref() == Some("a")));
    }

    #[test]
    fn compaction_prefix_is_an_exact_request_prefix() {
        let events = vec![
            user(1, "one"),
            assistant(2, "a1"),
            user(3, "two"),
            assistant(4, "a2"),
        ];
        let ledger = Ledger::assemble("sys".into(), vec![], None, &events, 10_000);
        let mut replay = ledger.prefix_before(3);
        replay.extend(ledger.messages_in_range(3, 4));
        assert_eq!(replay, ledger.messages());
    }

    #[test]
    fn auto_compact_keeps_recent_tokens_without_a_turn_floor() {
        let filler = "x".repeat(4_000);
        let events = vec![
            user(1, &format!("one {filler}")),
            assistant(2, &format!("a1 {filler}")),
            user(3, &format!("two {filler}")),
            assistant(4, &format!("a2 {filler}")),
            user(5, &format!("three {filler}")),
            assistant(6, &format!("a3 {filler}")),
            user(7, &format!("four {filler}")),
            assistant(8, &format!("a4 {filler}")),
        ];
        let ledger = Ledger::assemble("sys".into(), vec![], None, &events, 1_000_000);
        // Keep roughly the two newest turns (seq 5..8); there is no minimum
        // turn count any more.
        assert_eq!(ledger.auto_compact_range_tokens(2_500), Some((1, 4)));

        // A retention budget larger than the live conversation still keeps the
        // newest turn and summarizes everything before it.
        assert_eq!(ledger.auto_compact_range_tokens(usize::MAX), Some((1, 6)));

        let range = ledger.messages_in_range(1, 4);
        assert_eq!(range.len(), 4, "two user/assistant pairs");

        // After a compaction, the next range starts after the summary.
        let mut events = events;
        events.push(event(
            9,
            EventKind::ContextCompacted,
            payload(&ContextCompactedPayload {
                from_seq: 1,
                to_seq: 4,
                messages: 4,
                tokens: 10,
                summary: "earlier talk".into(),
                rolling: false,
            }),
        ));
        events.push(user(10, "five"));
        events.push(assistant(11, "a5"));
        let ledger = Ledger::assemble("sys".into(), vec![], None, &events, 100_000);
        assert_eq!(ledger.auto_compact_range_tokens(0), Some((5, 9)));
    }

    #[test]
    fn auto_compact_segments_a_large_prefix_at_turn_boundaries() {
        let filler = "x".repeat(4_000);
        let events = vec![
            user(1, &format!("one {filler}")),
            assistant(2, &format!("a1 {filler}")),
            user(3, &format!("two {filler}")),
            assistant(4, &format!("a2 {filler}")),
            user(5, &format!("three {filler}")),
            assistant(6, &format!("a3 {filler}")),
            user(7, &format!("four {filler}")),
            assistant(8, &format!("a4 {filler}")),
        ];
        let ledger = Ledger::assemble("sys".into(), vec![], None, &events, 1_000_000);
        // Without a segment cap the first summary folds the two oldest turns.
        assert_eq!(ledger.auto_compact_range_tokens(2_500), Some((1, 4)));
        // A cap of roughly one turn stops before the second user turn instead
        // of summarizing the whole prefix in one provider call.
        assert_eq!(
            ledger.auto_compact_range_tokens_segmented(2_500, 2_500),
            Some((1, 2))
        );
        // A cap larger than the whole prefix leaves the normal range intact.
        assert_eq!(
            ledger.auto_compact_range_tokens_segmented(2_500, usize::MAX),
            Some((1, 4))
        );
    }

    #[test]
    fn auto_compact_falls_back_when_the_token_cut_lands_before_the_first_turn() {
        let filler = "x".repeat(4_000);
        let events = vec![
            user(1, "one"),
            assistant(2, "a1"),
            user(3, &format!("two {filler}")),
            assistant(4, &format!("a2 {filler}")),
            user(5, &format!("three {filler}")),
            assistant(6, &format!("a3 {filler}")),
            user(7, &format!("four {filler}")),
            assistant(8, &format!("a4 {filler}")),
        ];
        let ledger = Ledger::assemble("sys".into(), vec![], None, &events, 1_000_000);
        // The token cut would land on the first user turn (nothing before it),
        // so reclaim the two oldest turns instead and keep the newest two.
        assert_eq!(ledger.auto_compact_range_tokens(6_000), Some((1, 4)));
    }

    #[test]
    fn auto_compact_reclaims_the_middle_of_a_single_turn() {
        let filler = "x".repeat(4_000);
        let events = vec![
            user(1, "go"),
            tool_step(2, "a", vec![call("c1")]),
            tool_result(3, "c1", &filler),
            tool_step(4, "a", vec![call("c2")]),
            tool_result(5, "c2", &filler),
            tool_step(6, "a", vec![call("c3")]),
            tool_result(7, "c3", &filler),
        ];
        let ledger = Ledger::assemble("sys".into(), vec![], None, &events, 1_000_000);
        // One instruction that looped over tools has no older turn to fold, so
        // the middle of that turn is summarized while the instruction (seq 1)
        // and the newest step (seq 6) stay verbatim.
        assert_eq!(ledger.auto_compact_range_tokens(100), Some((2, 4)));
        // A window that already covers the whole turn leaves nothing to fold.
        assert_eq!(ledger.auto_compact_range_tokens(usize::MAX), None);
    }

    #[test]
    fn a_single_turn_compacts_again_after_the_previous_summary() {
        let filler = "x".repeat(4_000);
        let mut events = vec![
            user(1, "go"),
            tool_step(2, "a", vec![call("c1")]),
            tool_result(3, "c1", &filler),
            tool_step(4, "a", vec![call("c2")]),
            tool_result(5, "c2", &filler),
            event(
                6,
                EventKind::ContextCompacted,
                payload(&ContextCompactedPayload {
                    from_seq: 2,
                    to_seq: 4,
                    messages: 3,
                    tokens: 10,
                    summary: "earlier steps".into(),
                    rolling: true,
                }),
            ),
        ];
        events.extend([
            tool_step(7, "a", vec![call("c3")]),
            tool_result(8, "c3", &filler),
            tool_step(9, "a", vec![call("c4")]),
            tool_result(10, "c4", &filler),
        ]);
        let ledger = Ledger::assemble("sys".into(), vec![], None, &events, 1_000_000);
        // The instruction (seq 1) stays live for the whole turn, so the second
        // range must start after the first summary instead of overlapping it.
        // Overlapping ranges are rejected, which used to leave a long turn with
        // one compaction and nothing but the pressure notice afterwards.
        let (from, to) = ledger
            .auto_compact_range_tokens(100)
            .expect("a second range for the same instruction");
        assert!(from > 4, "second range overlaps the first summary: {from}");
        assert!(from <= to);
        assert!(!ledger.overlaps_compaction(from, to));
    }

    #[test]
    fn tool_output_is_elided_for_the_provider_but_kept_whole_in_the_log() {
        let events = vec![
            user(1, "run it"),
            tool_step(2, "", vec![call("call_1")]),
            tool_result(3, "call_1", &format!("HEAD\n{}\nTAIL", "x".repeat(20_000))),
        ];
        let ledger = Ledger::assemble_full(
            "sys".into(),
            vec![],
            Sections::default(),
            &events,
            100_000,
            100,
            IMAGE_TOKEN_ESTIMATE,
            &HashMap::new(),
            &[],
            1.0,
        );
        let tool = ledger
            .messages()
            .into_iter()
            .find(|message| message.role == Role::Tool)
            .unwrap();
        assert!(tool.content.contains("HEAD"));
        assert!(tool.content.contains("TAIL"));
        assert!(tool.content.contains("truncated"));
        assert!(tool.content.chars().count() < 1_000);
        // The event payload still has the full output.
        let original =
            serde_json::from_value::<ToolResultPayload>(events[2].payload.clone()).unwrap();
        assert!(original.output.chars().count() > 20_000);
    }

    #[test]
    fn spilled_tool_output_names_the_file_in_the_marker() {
        let spill = "/data/spill/s1/call_1.txt";
        let events = vec![
            user(1, "run it"),
            tool_step(2, "", vec![call("call_1")]),
            event(
                3,
                EventKind::ToolResult,
                payload(&ToolResultPayload {
                    call_id: "call_1".into(),
                    tool: "exec_command".into(),
                    ok: true,
                    denied: false,
                    truncated: false,
                    output: format!("HEAD\n{}\nTAIL", "x".repeat(20_000)),
                    duration_ms: None,
                    spill: Some(spill.into()),
                }),
            ),
        ];
        let ledger = Ledger::assemble_full(
            "sys".into(),
            vec![],
            Sections::default(),
            &events,
            100_000,
            100,
            IMAGE_TOKEN_ESTIMATE,
            &HashMap::new(),
            &[],
            1.0,
        );
        let tool = ledger
            .messages()
            .into_iter()
            .find(|message| message.role == Role::Tool)
            .unwrap();
        // The model needs a way back to the complete output, not just a notice
        // that something was cut.
        assert!(tool.content.contains(spill), "{}", tool.content);
        assert!(tool.content.contains("Read that file"), "{}", tool.content);
        assert!(!tool.content.contains("remains in the session log"));
        assert!(tool.content.contains("HEAD"));
        assert!(tool.content.contains("TAIL"));
    }

    #[test]
    fn cache_usage_is_aggregated_over_visible_steps() {
        let usage = |prompt: u64, read: u64, created: u64| {
            Some(eix_core::Usage {
                prompt_tokens: prompt,
                completion_tokens: 10,
                total_tokens: prompt + 10,
                cache_read_tokens: read,
                cache_creation_tokens: created,
                ..eix_core::Usage::default()
            })
        };
        let step = |seq: u64, usage| {
            event(
                seq,
                EventKind::AssistantMessage,
                payload(&AssistantMessagePayload {
                    text: "ok".into(),
                    model: "m".into(),
                    reasoning: None,
                    reasoning_signature: None,
                    cancelled: false,
                    usage,
                    images: Vec::new(),
                    tool_calls: Vec::new(),
                    phase: None,
                }),
            )
        };
        let events = vec![
            user(1, "go"),
            step(2, usage(1_000, 800, 100)),
            user(3, "more"),
            step(4, usage(2_000, 1_800, 0)),
        ];
        let info = Ledger::assemble("sys".into(), vec![], None, &events, 100_000).info();
        assert_eq!(info.cache.steps, 2);
        assert_eq!(info.cache.prompt_tokens, 3_000);
        assert_eq!(info.cache.cache_read_tokens, 2_600);
        assert_eq!(info.cache.cache_creation_tokens, 100);
        assert_eq!(info.cache.hit_rate(), Some(2_600.0 / 3_000.0));

        // A step hidden by a compaction no longer contributes: the current
        // request cannot reuse its cache any more.
        let mut compacted = events.clone();
        compacted.insert(
            2,
            event(
                5,
                EventKind::ContextCompacted,
                payload(&eix_core::ContextCompactedPayload {
                    from_seq: 1,
                    to_seq: 2,
                    messages: 2,
                    tokens: 100,
                    summary: "earlier".into(),
                    rolling: false,
                }),
            ),
        );
        let info = Ledger::assemble("sys".into(), vec![], None, &compacted, 100_000).info();
        assert_eq!(info.cache.steps, 1);
        assert_eq!(info.cache.prompt_tokens, 2_000);
    }

    #[test]
    fn an_empty_cache_report_has_no_hit_rate() {
        let info = Ledger::assemble("sys".into(), vec![], None, &[user(1, "hi")], 10_000).info();
        assert_eq!(info.cache, ContextCacheInfo::default());
        assert_eq!(info.cache.hit_rate(), None);
    }

    #[test]
    fn memory_stays_fixed_and_tasks_are_volatile() {
        let events = vec![user(1, "do it")];
        let ledger = Ledger::assemble_full(
            "sys".into(),
            vec![],
            Sections {
                memory: Some("prefers focused diffs".into()),
                tasks: Some("Current task list:\n[ ] fix it".into()),
                goal: Some("ship the release without regressions".into()),
                ..Sections::default()
            },
            &events,
            10_000,
            4_000,
            IMAGE_TOKEN_ESTIMATE,
            &HashMap::new(),
            &[],
            1.0,
        );
        let info = ledger.info();
        assert!(info.entries.iter().any(|entry| entry.id == "memory"));
        assert!(info.entries.iter().any(|entry| entry.id == "tasks"));
        assert!(info.entries.iter().any(|entry| entry.id == "goal"));
        let memory = info
            .sectors
            .iter()
            .find(|sector| sector.sector == Sector::Memory)
            .unwrap();
        assert_eq!(memory.entries, 3);
        assert!(memory.tokens > 0);

        // Memory is part of the cacheable prefix; tasks follow history so a
        // task update does not invalidate the prefix.
        let messages = ledger.messages();
        let position = |needle: &str| {
            messages
                .iter()
                .position(|message| message.content.contains(needle))
                .unwrap_or_else(|| panic!("missing {needle:?}"))
        };
        assert!(position("prefers focused diffs") < position("do it"));
        assert!(position("<tasks>") > position("do it"));
        assert!(position("<goal>") > position("do it"));
        assert!(position("ship the release without regressions") > position("do it"));
    }

    #[test]
    fn emergency_trim_keeps_the_current_user_turn_and_newest_tool_result() {
        let mut events = Vec::new();
        let mut seq = 1;
        for index in 0..6 {
            events.push(user(seq, "go"));
            seq += 1;
            events.push(tool_step(seq, "", vec![call(&format!("c{index}"))]));
            seq += 1;
            events.push(tool_result(seq, &format!("c{index}"), &"x".repeat(20_000)));
            seq += 1;
        }
        let ledger = Ledger::assemble_full(
            "sys".into(),
            vec![],
            Sections::default(),
            &events,
            1_500,
            400,
            IMAGE_TOKEN_ESTIMATE,
            &HashMap::new(),
            &[],
            1.0,
        );
        let info = ledger.info();
        assert!(info.total_tokens <= info.budget_tokens, "{info:?}");
        let entries = info.entries;
        assert!(entries
            .iter()
            .any(|entry| entry.kind == "user" && entry.id == format!("e{}", seq - 3)));
        assert!(entries
            .iter()
            .filter(|entry| entry.sector == Sector::Tools)
            .any(|entry| !entry.dropped));
    }

    #[test]
    fn instruction_chain_stops_at_the_repository_root() {
        use std::time::{SystemTime, UNIX_EPOCH};
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("eix-instructions-{nanos}"));
        let crate_dir = root.join("crate");
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::create_dir_all(&crate_dir).unwrap();
        let dirs = instruction_dirs(&crate_dir);
        assert_eq!(dirs, vec![root.clone(), crate_dir.clone()]);
        // A directory outside a repository only contributes itself.
        let loose = std::env::temp_dir().join(format!("eix-loose-{nanos}"));
        std::fs::create_dir_all(&loose).unwrap();
        assert_eq!(instruction_dirs(&loose), vec![loose.clone()]);
        let _ = std::fs::remove_dir_all(root);
        let _ = std::fs::remove_dir_all(loose);
    }

    #[test]
    fn reused_tool_call_ids_match_the_following_result() {
        // Some providers return `call_1` on every turn. The result after each
        // assistant message must pair with that message, not with the first
        // turn's call of the same id.
        let events = vec![
            user(1, "first"),
            tool_step(2, "", vec![call("call_1")]),
            tool_result(3, "call_1", "first result"),
            user(4, "second"),
            tool_step(5, "", vec![call("call_1")]),
            tool_result(6, "call_1", "second result"),
        ];
        let messages = Ledger::assemble("sys".into(), vec![], None, &events, 10_000).messages();
        let tools: Vec<_> = messages
            .iter()
            .filter(|message| message.role == Role::Tool)
            .map(|message| message.content.as_str())
            .collect();
        assert_eq!(tools, vec!["first result", "second result"]);
        assert_eq!(messages.last().unwrap().content, "second result");
    }
}
