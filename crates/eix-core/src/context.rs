//! Context ledger types shared by the daemon and every frontend.
//!
//! The daemon owns the actual ledger (it decides what enters a request); these
//! types describe the result so a client can render and edit it without knowing
//! how messages are reconstructed from the event log.

use serde::{Deserialize, Serialize};

/// One bucket of the context window. Caps come from [`BudgetPlan`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Sector {
    /// The built-in system prompt.
    System,
    /// `AGENTS.md` and other configured instruction files.
    Instructions,
    /// A compact snapshot of the workspace (top-level entries).
    Workspace,
    /// Volatile environment facts: cwd, OS, shell, date, git, sandbox, mode.
    Environment,
    /// Conversation turns.
    History,
    /// Tool calls and their output.
    Tools,
    /// Cross-session notes plus the current task list (`memory` / `tasks`).
    Memory,
}

/// Smallest request budget a user may configure. Smaller budgets cannot hold
/// the system prompt, the instruction files and one tool round, so a model
/// that reports 1M would be driven like an 8k one.
pub const MIN_BUDGET_TOKENS: usize = 128_000;

/// Where one request's tokens go, derived from the budget alone.
///
/// The fixed sectors are sized in absolute tokens and grow much slower than the
/// window: the system prompt, an `AGENTS.md` and a directory listing do not get
/// bigger just because the model does. History keeps a flat share, and tools
/// take the remainder, so a 1M request spends its space on the conversation
/// instead of on a fixed 12%-of-window file listing nobody can fill.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BudgetPlan {
    pub budget_tokens: usize,
    pub system_tokens: usize,
    pub instructions_tokens: usize,
    pub workspace_tokens: usize,
    pub environment_tokens: usize,
    pub history_tokens: usize,
    pub tools_tokens: usize,
    pub memory_tokens: usize,
    /// Newest conversation kept verbatim beside a compaction summary.
    pub keep_tokens: usize,
    /// Largest summary the ledger sends, in tokens.
    pub summary_tokens: usize,
    /// Byte cap for the `<available_skills>` catalog.
    pub skill_catalog_bytes: usize,
    /// Per-result cap for tool output in the provider view.
    pub tool_output_tokens: usize,
}

impl BudgetPlan {
    pub fn for_budget(budget_tokens: usize) -> Self {
        let budget = budget_tokens.max(1);
        // Absolute caps that only creep up with the window. Each one is the
        // measured size of its source plus headroom: a large custom prompt, a
        // repo-wide AGENTS.md, a top-level listing, the worktree environment.
        //
        // The system share is a warning threshold, not a truncation point: the
        // prompt is never cut, because silently shortening the contract that
        // says how the agent works is worse than spending the tokens. The
        // ceiling matches what comparable harnesses ship (codex's main prompt
        // is ~5.4-6k tokens, opencode's variants 0.6-2.2k); eix's own base plus
        // directives plus a 25-skill catalog measures ~3.5k.
        let system_tokens = (budget / 48).clamp(4_096, 8_192);
        let instructions_tokens = (budget / 16).clamp(8_192, 32_768);
        let workspace_tokens = (budget / 64).clamp(1_024, 8_192);
        let environment_tokens = (budget / 128).clamp(512, 4_096);
        let memory_tokens = (budget / 32).clamp(4_096, 16_384);
        let history_tokens = (budget as f64 * 0.30) as usize;
        // Tools are the elastic sector: whatever the fixed share and history do
        // not use, with a floor so a huge instruction file cannot starve the
        // model of the results it just read.
        let fixed = system_tokens
            + instructions_tokens
            + workspace_tokens
            + environment_tokens
            + memory_tokens
            + history_tokens;
        let tools_tokens = budget.saturating_sub(fixed).max(budget / 4).max(1);
        // Retention scales with the window, but the ceiling keeps very large
        // windows from carrying a huge verbatim tail after every compaction.
        // Codex keeps roughly 20k tokens of recent user turns; a 16k-24k band
        // is close to that while leaving room for a long recent tool step.
        let keep_tokens = (budget / 8).clamp(16_000, 24_000).min(budget / 2).max(1);
        let summary_tokens = (budget / 64).clamp(3_000, 16_000);
        // Two percent of the budget in tokens, expressed in bytes (four ASCII
        // bytes per token), capped so a machine with hundreds of skills cannot
        // turn the catalog into a second instruction file.
        let skill_catalog_bytes = (budget / 12).clamp(8_192, 32_768);
        let tool_output_tokens = (budget / 64).clamp(4_000, 16_000);
        Self {
            budget_tokens: budget,
            system_tokens,
            instructions_tokens,
            workspace_tokens,
            environment_tokens,
            history_tokens,
            tools_tokens,
            memory_tokens,
            keep_tokens,
            summary_tokens,
            skill_catalog_bytes,
            tool_output_tokens,
        }
    }

    /// Tokens this sector may use before the global budget is enforced. The
    /// fixed sectors are informational: only `Tools` and `History` are trimmed
    /// to their cap, and only when the whole request is over budget.
    pub fn sector_tokens(&self, sector: Sector) -> usize {
        match sector {
            Sector::System => self.system_tokens,
            Sector::Instructions => self.instructions_tokens,
            Sector::Workspace => self.workspace_tokens,
            Sector::Environment => self.environment_tokens,
            Sector::History => self.history_tokens,
            Sector::Tools => self.tools_tokens,
            Sector::Memory => self.memory_tokens,
        }
    }

    /// Sectors whose cap is enforced by trimming. Everything else is protected
    /// and only dropped when the request cannot fit at all.
    pub fn is_elastic(sector: Sector) -> bool {
        matches!(sector, Sector::Tools | Sector::History)
    }
}

impl Sector {
    /// Fixed display/accounting order.
    pub const ALL: [Sector; 7] = [
        Sector::System,
        Sector::Instructions,
        Sector::Workspace,
        Sector::Environment,
        Sector::History,
        Sector::Tools,
        Sector::Memory,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Instructions => "instructions",
            Self::Workspace => "workspace",
            Self::Environment => "environment",
            Self::History => "history",
            Self::Tools => "tools",
            Self::Memory => "memory",
        }
    }
}

impl std::str::FromStr for Sector {
    type Err = ();

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Ok(match value {
            "system" => Self::System,
            "instructions" => Self::Instructions,
            "workspace" => Self::Workspace,
            "environment" => Self::Environment,
            "history" => Self::History,
            "tools" => Self::Tools,
            "memory" => Self::Memory,
            _ => return Err(()),
        })
    }
}

/// One row of the ledger. `id` is stable for the lifetime of the underlying
/// source: `system`, `workspace`, `instructions:<file>` or `e<event seq>`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ContextEntryInfo {
    pub id: String,
    pub sector: Sector,
    /// `system`, `instructions`, `workspace`, `user`, `assistant`, `tool_step`,
    /// `tool`, `tool_schema` or `summary`.
    pub kind: String,
    pub tokens: usize,
    pub chars: usize,
    /// First line, truncated for display.
    pub preview: String,
    /// Longer text (still capped) for the expand view.
    pub detail: String,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default)]
    pub dropped: bool,
    /// Covered by a compaction; still in the log, not sent to the provider.
    #[serde(default)]
    pub compacted: bool,
    /// Dropped automatically to fit the budget rather than by an explicit
    /// policy event.
    #[serde(default)]
    pub auto: bool,
    /// Whether automatic trimming may target this entry.
    #[serde(default)]
    pub editable: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ContextSectorInfo {
    pub sector: Sector,
    pub tokens: usize,
    pub budget_tokens: usize,
    pub entries: usize,
    #[serde(default)]
    pub pinned: usize,
    #[serde(default)]
    pub dropped: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextCacheInfo {
    /// Prompt tokens reported across the assistant steps still in context.
    #[serde(default)]
    pub prompt_tokens: u64,
    /// The subset of `prompt_tokens` served from the provider prefix cache.
    #[serde(default)]
    pub cache_read_tokens: u64,
    /// Prompt tokens written to the provider cache by those steps.
    #[serde(default)]
    pub cache_creation_tokens: u64,
    /// Number of assistant steps that reported usage.
    #[serde(default)]
    pub steps: usize,
}

impl ContextCacheInfo {
    /// Share of reported prompt tokens that reused the provider cache, in
    /// `0.0..=1.0`. `None` until a provider reports usage, usually because the
    /// route has no prompt caching.
    pub fn hit_rate(&self) -> Option<f64> {
        (self.prompt_tokens > 0).then(|| self.cache_read_tokens as f64 / self.prompt_tokens as f64)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ContextLedgerResult {
    pub entries: Vec<ContextEntryInfo>,
    pub sectors: Vec<ContextSectorInfo>,
    pub total_tokens: usize,
    /// Active tokens before budget trimming. Auto-compaction uses this so the
    /// trimmer cannot hide pressure by silently dropping old output.
    #[serde(default)]
    pub untrimmed_tokens: usize,
    pub budget_tokens: usize,
    /// Entries dropped automatically to fit the budget (not a user policy).
    #[serde(default)]
    pub trimmed: usize,
    /// Provider-reported cache efficiency for the steps still in context.
    #[serde(default)]
    pub cache: ContextCacheInfo,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sectors_round_trip() {
        for sector in Sector::ALL {
            assert_eq!(sector.as_str().parse::<Sector>(), Ok(sector));
        }
        assert!("nope".parse::<Sector>().is_err());
    }

    #[test]
    fn budget_plan_keeps_fixed_sectors_absolute_across_windows() {
        let small = BudgetPlan::for_budget(128_000 - 16_384);
        let large = BudgetPlan::for_budget(1_000_000 - 16_384);
        // The system prompt does not grow with the model, so its threshold must
        // not either. A 1M window spending 5% here would be 49k, far past what
        // any harness ships; 8k covers the largest comparable prompt.
        assert_eq!(small.system_tokens, 4_096);
        assert_eq!(large.system_tokens, 8_192);
        assert!(large.system_tokens < large.budget_tokens / 100);
        // Same for the workspace listing: it is a top-level directory scan.
        assert!(large.workspace_tokens <= 8_192);
        // Retention grows with the window up to a Codex-like ceiling; a 1M
        // window must not carry a 128k verbatim tail after every compaction.
        assert_eq!(small.keep_tokens, 16_000);
        assert_eq!(large.keep_tokens, 24_000);
        assert!(large.summary_tokens > small.summary_tokens);
        assert!(large.skill_catalog_bytes > small.skill_catalog_bytes);
        assert!(large.tool_output_tokens > small.tool_output_tokens);
    }

    #[test]
    fn budget_plan_always_leaves_room_for_tools_and_protects_small_windows() {
        for budget in [16_384, 111_616, 245_616, 495_616, 983_616] {
            let plan = BudgetPlan::for_budget(budget);
            assert!(
                plan.tools_tokens >= plan.budget_tokens / 4,
                "tools share collapsed at {budget}: {plan:?}"
            );
            assert!(
                plan.keep_tokens <= plan.budget_tokens / 2,
                "retention must leave room for compaction to free space"
            );
            // The fixed caps are accounting/display values; they must not claim
            // more than the window itself.
            assert!(plan.system_tokens + plan.workspace_tokens < plan.budget_tokens);
        }
        // A tiny window still yields a usable plan rather than a zero budget.
        let tiny = BudgetPlan::for_budget(0);
        assert_eq!(tiny.budget_tokens, 1);
        assert!(tiny.tools_tokens >= 1);
    }
}
