//! Dynamically discovered context budgets, cached per endpoint and model.
//!
//! Providers often report no window at all: some gateways list only model ids.
//! Pinning an unknown endpoint to a conservative 32k makes the model re-read
//! files every time trimming drops an earlier result. Instead of probing with a
//! separate request, the daemon learns from the task's own traffic:
//!
//! - a successful request reports the prompt size that actually fit; when it
//!   approaches the current budget, the budget grows one 1.5x step for the next
//!   round (so a small task never grows and pays nothing);
//! - a context-length error records the request size that failed and sets a
//!   smaller budget, which the existing compact-and-retry path then uses;
//! - the result is persisted beside the database, so a restart keeps what
//!   earlier turns learned.
//!
//! The file is keyed by `endpoint|model`, pruned by age, and bounded in size.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// Upper bound for upward growth. A misreported success cannot expand the
/// budget without limit.
pub const PROBE_MAX_TOKENS: usize = 4_194_304;
/// Never shrink below this; a tiny budget cannot hold the system prompt.
const MIN_BUDGET_TOKENS: usize = 4_096;
/// Grow only when the untrimmed context reaches this share of the budget.
const GROW_AT: f64 = 0.85;
/// Multiplier for the next budget after a near-full success.
const GROWTH: f64 = 1.5;
/// Fall back to this share of the failed prompt when the provider does not
/// name its limit. Leaves room for the completion and estimation error.
const FAILURE_SHARE: f64 = 0.75;
/// Records older than this are irrelevant: the endpoint or model is gone.
const MAX_AGE_SECS: u64 = 90 * 24 * 60 * 60;
/// Bound the cache so a user who tries many gateways keeps a small file.
const MAX_ENTRIES: usize = 256;
const FILE_VERSION: u32 = 1;

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Limit {
    /// Largest untrimmed context seen to succeed.
    #[serde(default)]
    ok: u64,
    /// Smallest prompt that hit a context-length error.
    #[serde(default)]
    fail: u64,
    /// Prompt-budget ceiling confirmed by a provider-reported window. Zero when
    /// the provider never named one.
    #[serde(default)]
    cap: usize,
    /// Prompt budget currently used for this route.
    budget: usize,
    #[serde(default)]
    updated_at: u64,
}

#[derive(Default, Serialize, Deserialize)]
struct LimitsFile {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    models: HashMap<String, Limit>,
}

pub struct ContextLimits {
    path: PathBuf,
    inner: Mutex<LimitsFile>,
}

impl ContextLimits {
    /// Load the cache from `data_dir`, ignoring a missing or corrupt file.
    pub fn load(data_dir: &Path) -> Self {
        let path = data_dir.join("model_limits.json");
        let inner = fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<LimitsFile>(&bytes).ok())
            .filter(|file| file.version == 0 || file.version == FILE_VERSION)
            .unwrap_or_default();
        Self {
            path,
            inner: Mutex::new(inner),
        }
    }

    /// Learned budget for one route, if a previous turn needed more or less.
    pub fn budget(&self, key: &str) -> Option<usize> {
        self.inner
            .lock()
            .expect("context limit mutex poisoned")
            .models
            .get(key)
            .map(|limit| limit.budget)
            .filter(|budget| *budget >= MIN_BUDGET_TOKENS)
    }

    /// Budget proven necessary by a failed request. Unlike [`budget`], this
    /// never reflects upward probing: it is `Some` only after a real
    /// context-length error, so a known (but misreported) model window can
    /// still be lowered to what the endpoint actually accepts.
    pub fn failure_budget(&self, key: &str) -> Option<usize> {
        self.inner
            .lock()
            .expect("context limit mutex poisoned")
            .models
            .get(key)
            .filter(|limit| limit.fail > 0)
            .map(|limit| limit.budget)
            .filter(|budget| *budget >= MIN_BUDGET_TOKENS)
    }

    /// Record a request that succeeded. `demand` is the untrimmed context size
    /// the task wanted. Returns a larger budget when the context is close to
    /// the current one; a small task therefore never grows.
    pub fn observe_success(&self, key: &str, demand: u64, current_budget: usize) -> Option<usize> {
        if demand == 0 || current_budget == 0 {
            return None;
        }
        if (demand as f64) < current_budget as f64 * GROW_AT {
            return None;
        }
        let mut file = self.inner.lock().expect("context limit mutex poisoned");
        let now = now_secs();
        let limit = file.models.entry(key.to_string()).or_insert(Limit {
            ok: demand,
            fail: 0,
            cap: 0,
            budget: current_budget,
            updated_at: now,
        });
        limit.updated_at = now;
        limit.ok = limit.ok.max(demand);
        // A prior failure and a provider-reported window are both hard
        // ceilings: never grow past either.
        let ceiling = if limit.fail > 0 {
            limit.fail.saturating_sub(1) as usize
        } else {
            PROBE_MAX_TOKENS
        };
        let ceiling = if limit.cap > 0 {
            ceiling.min(limit.cap)
        } else {
            ceiling
        };
        let wanted = (limit.budget as f64 * GROWTH) as usize;
        // One step per successful request, never a jump straight to `demand`.
        // `demand` is the prompt that actually fit; a backlog larger than the
        // budget must not drag the next budget past the model window in one
        // step, or the next request pays for the overflow.
        let next = wanted
            .max(limit.budget + 1)
            .min(ceiling)
            .min(PROBE_MAX_TOKENS);
        if next <= limit.budget {
            return None;
        }
        limit.budget = next;
        self.save_locked(&mut file, now);
        Some(next)
    }

    /// Record a context-length error. `hint` is the window named in the error,
    /// when the provider reports one; `reserve` is the completion headroom to
    /// subtract from it. Returns the new budget.
    pub fn observe_failure(
        &self,
        key: &str,
        prompt_tokens: u64,
        hint: Option<usize>,
        reserve: usize,
    ) -> Option<usize> {
        if prompt_tokens == 0 && hint.is_none() {
            return None;
        }
        let mut file = self.inner.lock().expect("context limit mutex poisoned");
        let now = now_secs();
        let limit = file.models.entry(key.to_string()).or_insert(Limit {
            ok: 0,
            fail: 0,
            cap: 0,
            budget: MIN_BUDGET_TOKENS,
            updated_at: now,
        });
        limit.updated_at = now;
        if prompt_tokens > 0 {
            limit.fail = if limit.fail == 0 {
                prompt_tokens
            } else {
                limit.fail.min(prompt_tokens)
            };
        }
        let observed_fail = if prompt_tokens > 0 {
            prompt_tokens
        } else {
            limit.fail
        };
        let next = if let Some(hint) = hint.filter(|hint| *hint > reserve) {
            // Remember the provider's own ceiling so later successes cannot
            // grow the budget past what the model actually accepts.
            limit.cap = hint - reserve;
            hint - reserve
        } else if limit.ok > 0 && limit.ok < observed_fail {
            // Bisect between the largest success and the smallest failure.
            ((limit.ok as u128 + observed_fail as u128) / 2) as usize
        } else {
            (observed_fail as f64 * FAILURE_SHARE) as usize
        };
        let ceiling = observed_fail.saturating_sub(1) as usize;
        let next = next
            .max(MIN_BUDGET_TOKENS)
            .min(ceiling.max(MIN_BUDGET_TOKENS))
            .min(PROBE_MAX_TOKENS);
        if next != limit.budget {
            limit.budget = next;
        }
        let budget = limit.budget;
        self.save_locked(&mut file, now);
        Some(budget)
    }

    fn save_locked(&self, file: &mut LimitsFile, now: u64) {
        file.version = FILE_VERSION;
        file.models
            .retain(|_, limit| now.saturating_sub(limit.updated_at) <= MAX_AGE_SECS);
        if file.models.len() > MAX_ENTRIES {
            let mut entries: Vec<(String, u64)> = file
                .models
                .iter()
                .map(|(key, limit)| (key.clone(), limit.updated_at))
                .collect();
            entries.sort_by_key(|(_, updated)| *updated);
            let drop_count = file.models.len() - MAX_ENTRIES;
            for (key, _) in entries.into_iter().take(drop_count) {
                file.models.remove(&key);
            }
        }
        let Ok(bytes) = serde_json::to_vec_pretty(file) else {
            return;
        };
        let tmp = self.path.with_extension("json.tmp");
        if fs::write(&tmp, bytes).is_ok() {
            let _ = fs::rename(&tmp, &self.path);
        }
    }
}

/// Cache key for one route: the same model behind two gateways can have a
/// different window.
pub fn key(endpoint: &str, model: &str) -> String {
    let base = model
        .rsplit_once('#')
        .map_or(model, |(model, _)| model)
        .trim();
    format!("{}|{}", endpoint.trim_end_matches('/'), base)
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("eix-context-limits-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    #[test]
    fn a_small_task_does_not_grow_the_budget() {
        let dir = temp_dir("small");
        let limits = ContextLimits::load(&dir);
        let key = key("http://localhost:1/v1", "model");
        assert_eq!(limits.observe_success(&key, 1_000, 32_000), None);
        assert_eq!(limits.budget(&key), None);
        assert_eq!(limits.observe_success(&key, 20_000, 32_000), None);
        assert_eq!(limits.budget(&key), None);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_full_context_grows_only_after_real_demand() {
        let dir = temp_dir("grow");
        let limits = ContextLimits::load(&dir);
        let key = key("http://localhost:1/v1", "model");
        let next = limits
            .observe_success(&key, 30_000, 32_000)
            .expect("growth");
        assert!(next > 32_000);
        assert_eq!(limits.budget(&key), Some(next));
        // The demand grew with the budget; a later success can grow again.
        let next = limits
            .observe_success(&key, next as u64 - 1, next)
            .expect("second growth");
        assert!(next > 32_000);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_huge_backlog_grows_the_budget_one_step_at_a_time() {
        let dir = temp_dir("jump");
        let limits = ContextLimits::load(&dir);
        let key = key("http://localhost:1/v1", "model");
        // The untrimmed backlog can be far larger than the request that just
        // succeeded. Growth must still be a single 1.5x step so it cannot
        // overshoot the model window in one jump.
        assert_eq!(
            limits.observe_success(&key, 4_000_000, 32_000),
            Some(48_000)
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn failure_bisects_between_success_and_limit() {
        let dir = temp_dir("fail");
        let limits = ContextLimits::load(&dir);
        let key = key("http://localhost:1/v1", "model");
        limits
            .observe_success(&key, 30_000, 32_000)
            .expect("growth");
        let window = limits
            .observe_failure(&key, 80_000, None, 16_384)
            .expect("budget");
        assert!(window < 80_000);
        assert!(window >= MIN_BUDGET_TOKENS);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_reported_limit_wins_over_an_estimate() {
        let dir = temp_dir("hint");
        let limits = ContextLimits::load(&dir);
        let key = key("http://localhost:1/v1", "model");
        let budget = limits
            .observe_failure(&key, 900_000, Some(131_072), 16_384)
            .expect("budget");
        assert_eq!(budget, 131_072 - 16_384);
        // A prior failure stops upward growth.
        assert_eq!(limits.observe_success(&key, 130_000, budget), None);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_failure_budget_is_kept_separate_from_probe_growth() {
        let dir = temp_dir("failure-budget");
        let limits = ContextLimits::load(&dir);
        let key = key("http://localhost:1/v1", "model");
        // Growth alone is not evidence that a known window is wrong.
        let grown = limits
            .observe_success(&key, 30_000, 32_000)
            .expect("growth");
        assert_eq!(limits.budget(&key), Some(grown));
        assert_eq!(limits.failure_budget(&key), None);
        // A real context-length error creates a ceiling that callers can apply
        // even when the provider advertised a larger window.
        let lowered = limits
            .observe_failure(&key, 80_000, None, 16_384)
            .expect("budget");
        assert_eq!(limits.failure_budget(&key), Some(lowered));
        assert!(lowered < 80_000);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn learned_limits_survive_a_restart_and_ignore_corruption() {
        let dir = temp_dir("persist");
        let key = key("http://localhost:1/v1", "model");
        {
            let limits = ContextLimits::load(&dir);
            limits.observe_failure(&key, 100_000, None, 16_384);
        }
        let limits = ContextLimits::load(&dir);
        assert!(limits.budget(&key).is_some_and(|budget| budget < 100_000));

        fs::write(dir.join("model_limits.json"), "{not json").expect("write");
        let limits = ContextLimits::load(&dir);
        assert_eq!(limits.budget(&key), None);
        let _ = fs::remove_dir_all(dir);
    }
}
