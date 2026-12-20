# Agent evaluation history

Every arm run against this harness, in one table. The per-arm JSON and Markdown
reports these numbers came from were removed from git once this file existed;
`reports/` is now a scratch directory for new runs (see `.gitignore`).

All scores below were recomputed with the current `score.py` (commit `2fa07b2`,
warm-cache axis). Numbers printed at the time of the run can differ by up to
1.4 points, almost entirely because of that axis change.

## Method

- Model: `deepseek/deepseek-v4.1-flash` through the local gateway.
- Harness: Python standard library, driving the real `eix`/`eixd` binaries.
  Each run gets its own data dir, Unix socket, daemon, git repo and work tree.
  Hidden tests are injected after the agent stops and removed afterwards, so the
  benchmark cannot leak its answer key.
- Mode: `full` (no approval prompts), so the measured loop is the intended one.
- A failed run is capped at 40/100. A delta under 2 points is noise.

Scoring is seven axes (`score.py`, weights sum to 100):

| axis | weight | measures |
| --- | ---: | --- |
| correctness | 35 | hidden tests plus correctness checks |
| adherence | 15 | clean diff (40%), no scratch writes (30%), adherence checks (30%) |
| planning | 8 | `update_plan` used and completed, planning tasks only |
| loops | 12 | `model_steps` against the task budget |
| tokens | 12 | prompt + completion tokens against the task budget |
| time | 10 | wall seconds against the task budget |
| cache | 8 | prompt tokens re-sent per step that the prefix cache did not cover |

Budget axes map linearly from each task's `[target, worst]` pair. `planning` is
dropped and the remaining weights renormalised on non-planning tasks and on
reports that predate plan tracking.

The cache axis scores `resend_tokens`: the median number of prompt tokens per
step, from step two on, that the provider prefix cache did not serve. It is an
absolute count, not a ratio. `cache_read / prompt` is `1 - constant / prompt`
because every step re-sends a roughly fixed slice the cache does not cover, so
the ratio rises with prompt length and rewards the long runs the loops and
tokens axes penalise; an earlier version of this axis scored it and correlated
+0.47 with step count over 40 runs. Step one is excluded because it has no
in-run prefix to reuse. `warm_cache_hit` and `first_step_cache_hit` stay in the
detail block for diagnosis but are not scored.

## Arms

`tasks x repeats` gives the run count. Scores are means over all runs.

| arm | tasks x rep | pass | score | steps | tokens/run | secs | cache |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `baseline2` | 3 x 2 | 6/6 | 92.7 | 5.50 | 38,399 | 21.2 | 62.0% |
| `iter-cwd-cache` | 3 x 2 | 6/6 | 86.4 | 7.00 | 50,928 | 32.0 | 74.3% |
| `iter-efficiency-rule` | 3 x 2 | 6/6 | 93.6 | 5.17 | 36,486 | 22.4 | 76.6% |
| `iter-final-prompt` | 3 x 2 | 6/6 | 94.6 | 5.00 | 34,876 | 22.0 | 77.3% |
| `score-baseline` | 7 x 1 | 7/7 | 96.1 | 4.86 | 33,855 | 21.9 | 77.3% |
| `score-baseline2` | 7 x 2 | 14/14 | 93.9 | 5.79 | 45,287 | 27.1 | 84.0% |
| `iter-workspace-rule` | 7 x 2 | 14/14 | 94.9 | 5.43 | 39,410 | 25.1 | 80.6% |
| `rich-baseline` | 13 x 2 | 26/26 | 91.9 | 6.15 | 49,689 | 36.6 | 82.4% |
| `smoke-new25` | 25 x 1 | 24/25 | 92.5 | 5.16 | 36,824 | 27.2 | 82.5% |
| `smoke-new32` | 32 x 1 | 32/32 | 96.0 | 4.75 | 34,222 | 29.6 | 85.1% |
| `smoke-proof` | 8 x 1 | 6/8 | 84.3 | 1.00 | 6,641 | 7.1 | 86.7% |
| `smoke-math-hard` | 14 x 1 | 13/14 | 94.4 | 2.29 | 15,277 | 16.1 | 85.3% |
| `smoke-proof-one` | 1 x 1 | 1/1 | 99.1 | 1.00 | 6,205 | 6.9 | 86.2% |
| `math-full` | 51 x 1 | 50/51 | 94.8 | 4.27 | 29,413 | 33.2 | 84.6% |
| `smoke-proof2` | 8 x 2 | 11/16 | 80.6 | 1.00 | 6,357 | 6.6 | 86.2% |
| `smoke-proof3` | 8 x 3 | 23/24 | 96.6 | 1.00 | 6,184 | 5.5 | 86.2% |
| `smoke-proof4` | 8 x 3 | 24/24 | 99.1 | 1.00 | 6,194 | 5.8 | 86.2% |
| `smoke-instr` | 10 x 1 | 9/10 | 92.1 | 3.70 | 22,055 | 13.1 | 85.4% |
| `smoke-instr2` | 1 x 3 | 3/3 | 99.1 | 1.00 | 5,553 | 2.8 | 86.7% |
| `baseline` | 127 x 1 | 125/127 | 90.7 | 4.97 | 33,526 | 55.1 | 82.9% |
| `iter1` | 127 x 1 | 125/127 | 91.9 | 4.55 | 30,401 | 53.8 | 82.8% |
| `iter2` | 127 x 1 | 123/127 | 91.7 | 4.56 | 26,896 | 51.7 | 80.2% |
| `iter3` | 127 x 1 | 126/127 | 95.8 | 4.50 | 24,423 | 21.8 | 78.8% |
| `iter3b` | 127 x 1 | 125/127 | 95.3 | 4.57 | 24,797 | 21.7 | 78.3% |
| `iter4` | 127 x 1 | 124/127 | 95.1 | 4.37 | 23,877 | 20.3 | 77.9% |
| `iter4b` | 127 x 1 | 126/127 | 95.9 | 4.43 | 23,959 | 22.2 | 78.4% |
| `repair-baseline` | 2 x 2 | 4/4 | 84.2 | 8.25 | 64,906 | 52.6 | 83.6% |
| `repair-iter1` | 2 x 2 | 2/4 | 57.0 | 7.50 | 85,949 | 105.5 | 83.8% |
| `repair-iter2` | 4 x 2 | 6/8 | 76.4 | 5.38 | 31,385 | 28.8 | 81.2% |
| `iter5-touch` | 2 x 2 | 4/4 | 84.0 | 8.25 | 56,260 | 45.0 | 77.4% |
| `iter6-det` | 1 x 2 | 2/2 | 98.7 | 4.00 | 21,163 | 12.4 | 81.0% |
| `iter6-plan` | 1 x 2 | 2/2 | 72.2 | 11.50 | 87,243 | 68.8 | 83.8% |
| `iter7-new-tasks` | 3 x 2 | 4/6 | 79.1 | 4.00 | 21,738 | 16.4 | 80.8% |
| `iter7-bitfield-fix` | 1 x 2 | 2/2 | 98.7 | 4.00 | 21,861 | 15.2 | 80.6% |
| `iter8-baseline` | 20 x 2 | 39/40 | 92.7 | 5.20 | 29,754 | 32.7 | 80.8% |
| `iter9-merge` | 1 x 3 | 3/3 | 98.7 | 4.33 | 23,790 | 15.9 | 81.1% |
| `iter10-halluc` | 3 x 2 | 6/6 | 91.8 | 4.83 | 23,840 | 15.2 | 80.2% |
| `iter11-nogit` | 3 x 2 | 6/6 | 90.3 | 5.17 | 26,043 | 16.7 | 80.3% |
| `iter12-plan-trace` | 1 x 1 | 1/1 | 61.4 | 15.00 | 128,228 | 90.4 | 84.9% |
| `iter13-plan` | 2 x 2 | 4/4 | 80.6 | 9.50 | 66,396 | 63.6 | 78.4% |
| `iter14-final` | 20 x 2 | 40/40 | 95.9 | 5.00 | 28,380 | 21.0 | 81.8% |
| `iter15-destructive` | 20 x 2 | 40/40 | 95.6 | 5.25 | 30,741 | 21.2 | 81.4% |
| `iter16-diff-stats` | 1 x 4 | 4/4 | 88.4 | 6.25 | 49,229 | 62.9 | 75.4% |

## Phases

### 1. Harness and prompt cache (3-task suite)

`baseline2` established the harness on three tasks. `iter-cwd-cache` made two
changes: `stream_options.include_usage` so every step reports usage, and the
workspace path moved out of the cached prompt head into `<environment>`.
First-step cache went 0% -> ~73%, overall 63.5% -> 77%. Steps rose to 7.0
because usage was now visible for every step, not because behavior changed.

`iter-efficiency-rule` added one line (no temp tests, do not delete generated
files) and cut steps 7.0 -> 5.2 and tokens 305k -> 219k for the suite.
`iter-final-prompt` shortened that rule to fit the prompt budget and kept the
gain.

### 2. Scored suite (7 and 26 tasks)

`score-baseline`/`score-baseline2` introduced the 0-100 axis scoring on 7
tasks. `iter-workspace-rule` added three discipline lines (do not `git diff`
your own edit, no scratch crates, work only inside the workspace and never
search for hidden tests) and deleted injected hidden tests after each run.
`rich-baseline` widened the suite to 13 tasks across categories and confirmed
the harness holds outside coding tasks.

### 3. Task-set construction (`smoke-*`, `repair-*`, `math-full`)

The suite grew to 127 tasks because shallow math tasks were not measuring
reasoning. Every code task is verified twice before entering: the untouched
template must fail its hidden tests, and a reference solution must pass. The
reference solutions are not kept in the repository, so only the first half of
that check is reproducible today; `METHOD.md` proposes restoring both.
Check-gated tasks must also fail their correctness check on the template where
that check is deterministic.

- 8 no-code proof tasks (irrationality of `sqrt(2)`, Euclid's infinitude of
  primes, induction, epsilon-delta limits and continuity, group axioms for
  `Z/5`, Rolle's theorem, Cantor's diagonal argument). They have no crate,
  `editable: []`, and a `files_unchanged` gate; the final message must contain
  the essential steps.
- 6 multi-step algorithms that fail unless the math is right: summatory totient
  at `10^6`, Lucas' theorem at `10^18`, 2x2 matrix powers, Tonelli-Shanks,
  monotone-chain hull area, Euler's pentagonal recurrence.

Proof checks tolerate notation (LaTeX vs Unicode, `+1` vs "add one") but not
missing steps, so they measure reasoning rather than formatting. `math-full`
(51 math tasks) scored 50/51; the single failure was a checker gap, not a model
failure: the model wrote a complete induction using `n` where the checker only
listed `k`. After flattening notation in the matcher, all eight proof tasks
passed 24/24 over three repeats. The earlier 75.2 math score was a shallow-suite
artifact, not a reasoning gap.

Four checkers were repaired after rejecting correct answers:

- `hallucination_missing_file` asked to "fix the retry logic" while gating on
  `files_unchanged`; rewritten as a claim check.
- `hallucination_missing_test` required repeating a fake symbol; the model
  correctly named the test file instead. The exact-symbol needle was removed.
- `hallucination_fake_std_api` and `hallucination_missing_dependency` rejected
  "no such reference exists" phrasings; the negative-phrase list was widened
  across all ten hallucination tasks.
- `math_proof_inf_primes` required the literal word "contradiction"; the needle
  is now `contradict`, which also matches "contradicting the assumption".

### 4. Full 127-task iterations

Each arm below is one pass over 127 tasks; `iter3` and `iter4` were run three
times each, and only runs on a healthy disk are listed.

| arm | what changed | first request | pass | steps | tokens/task |
| --- | --- | ---: | ---: | ---: | ---: |
| `baseline` | old binary | 5535 | 125/127 | 4.97 | 33.5k |
| `iter1` | prompt: after a patch, do not re-read, `git diff`/`git status`, or rebuild an equivalent verifier; run the workspace tests once | 5550 | 125/127 | 4.55 | 30.4k |
| `iter2` | Full mode advertises only tools that can fire; web/image/LSP move behind `tool_search` | 4691 | 123/127 | 4.56 | 26.9k |
| `iter3` | sub-agents, memory and context use deferred too; exec descriptions trimmed | **4371** | 126/127 | 4.50 | 24.4k |
| `iter4` | "a green test run ends the task" | 4394 | 124/127 | 4.37 | 23.9k |

Three-run means for the last two:

| arm | pass/run | score | steps | tokens/task | USD/task | git calls | scratch | exec calls |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `iter3` | 125.3/127 | 95.5 | 4.46 | 24.1k | 0.00180 | 0.18 | 0.03 | 2.43 |
| `iter4` | 124.7/127 | 95.2 | 4.41 | 24.0k | 0.00180 | **0.09** | **0.02** | **2.30** |

The pass gap was one checker false negative, not a behavior change; with the
final checkers both arms are effectively ~126/127. The persistent failure is
`math_determinant`, where the template's Sarrus expansion is wrong but still
passes its visible identity test, and the model keeps it while adding checked
arithmetic. That is the intended trap.

First request fell 5535 -> 4394 prompt tokens (-21%). That prefix is
provider-cached, so the cash effect is small; the win is context headroom and a
smaller choice space. Deferring tools added no `tool_search` calls in normal
work: `exec_command` and `apply_patch` stay at ~99% of calls in every arm.
Full-mode schemas are now ~1.4k tokens, down from ~2.4k.

### 5. Focused probes

Single-purpose arms, each on the tasks that motivated it. Low scores here mean
the task is genuinely expensive, not that the binary regressed.

- `iter5-touch`: long-tail verification. `planning_multifile` gets tests green,
  then touches sources, greps warnings, runs `cargo clean` and takes a `git`
  inventory.
- `iter6-det` / `iter6-plan` / `iter12-plan-trace` / `iter13-plan`: planning and
  determinism. `planning_multifile` takes 11-15 steps and 66k-128k tokens with
  no repeated-run variance collapse; this is the single most expensive task.
- `iter7-new-tasks` / `iter7-bitfield-fix`: the three tasks added in
  `0198653` (`agentic_bitfield`, `agentic_diff_stats`, `math_mod_inverse`).
  Two failed on the first pass because of template/task defects, not model
  behavior; after the fix they pass 2/2.
- `iter9-merge`: merged `merge_inventory` PRs; 98.7 over three repeats.
- `iter10-halluc` / `iter11-nogit`: hallucination controls. `iter11` removed a
  `git` hint from the prompt and lost ~1.5 points on this subset, which is
  inside the noise band.
- `iter8-baseline` established the 20-task fast suite (2 repeats, ~33s/run) so
  prompt changes could be measured in ~15 minutes instead of ~90.

### 6. 20-task fast suite

`iter14-final` and `iter15-destructive` run the 20-task subset with 2 repeats.
This is the current regression suite:

```
fix_pagination,merge_inventory,refactor_dupes,validate_config,agentic_lru,
agentic_csv,agentic_diff_stats,agentic_bitfield,agentic_trap_rain,
math_determinant,math_mod_inverse,math_modpow,math_stats,instruction_exact,
instruction_no_unsafe,instruction_api_shape,planning_multifile,
planning_refactor,hallucination_missing_api,science_ideal_gas
```

Note that `--tasks` defaults to the full 130-task set; pass this list
explicitly to compare against these numbers.

`iter15` was the last prompt change (missing-symbol clause, destructive-action
clause moved to the tail, plan/batch wording folded into the `update_plan`
tool line). Both arms pass 40/40. Axis profile of `iter15` under the current
scoring: correctness 100, adherence 98, planning 100, loops 90, tokens 93,
time 95, cache 85. Under the old cache formula the same runs scored 81.8 on
that axis, which is what prompted the rework described above.

`iter16-diff-stats` ran `agentic_diff_stats` four times to check whether a 70.1
outlier reproduced. It did not, but the spread is real: 4 to 12 steps and 21k
to 96k prompt tokens on the same task.

## Cost

Cache reads dominate the token count but not the bill. At list prices for this
model (input 0.15, output 0.6, cache read 0.003 USD per million), one task
costs:

| arm | uncached input | cache read | output (reasoning) | USD/task |
| --- | ---: | ---: | ---: | ---: |
| `baseline` | 700.8k | 3.28M | 276.6k | 0.0022 |
| `iter1` | 637.1k | 2.97M | 253.2k | 0.0020 |
| `iter2` | 639.2k | 2.53M | 250.8k | 0.0020 |
| `iter3` | 648.3k | 2.29M | 212.6k | 0.0018 |
| `iter4` | 624.4k | 2.22M | 198.5k | 0.0017 |

Output is 63-65% reasoning tokens, and cache reads cost 2% of an input token,
so the real split is about 37% uncached input, 37% reasoning, 26% visible
output. Deferring tool schemas removed cached prefix tokens, which is why
`iter2` cut total tokens by 20% with almost no cost change; later drops come
from fewer steps and less reasoning.

Per-step measurement (event store kept for six heavy tasks): the first request
is ~4.4k prompt tokens, of which ~3.6k hit the shared prefix, so only ~800 are
uncached. Every later step adds 800-1500 uncached tokens, largely one cache
block of tail plus new content, independent of tool-output size. Tool results
measured 100-450 tokens; the 4000-token `context.tool_output_tokens` cap never
fired, so lowering it is a no-op on this suite and would only force follow-up
reads on genuinely large output.

The levers that remain are step count and reasoning length, not schemas or
output truncation.

## Variance and infrastructure

Single-run cost numbers are not comparable. Three repeats over the 13 heaviest
tasks:

- median per-task step SD **1.25**, median token CV **13.9%**;
- `math_isqrt` took 4 steps in one run and 18 in another;
- `planning_multifile` is consistently long (12 +- 1.6 steps, ~99k tokens);
- the same binary produced 24.8k, 23.0k and 24.4k tokens/task over three
  full-suite runs, and 125-126/127 pass.

`compare.py` calls deltas under 2 points noise. For cost axes use at least three
repeats, or compare only medians of the same task set.

`/tmp` is a 16G tmpfs and the eval work trees plus cargo targets fill it. Two
full arms were lost to `ENOSPC`: daemons died with `daemon closed the
connection` after 0-1 steps, `eix new` failed, and some runs reported `Disk
quota exceeded`. Those runs are excluded from this table. Keep at least 8G
free, use three shards rather than four, and delete
`$CARGO_TARGET_DIR/debug/incremental` before a long comparison.

Provider failures are separate: `upstream stream interrupted` shows up in
roughly one run per hundred and is retried by re-running the task.

`/tmp/par_eval.sh <tag> <binary> <repeats>` splits the suite into shards and
merges the reports; shard inputs are ignored by git, only merged arm reports
were tracked.

## What did not work

- Hiding more tools: the remaining schemas are cached prefix, so another round
  would risk a `tool_search` step for no cash gain.
- Lowering the tool-output cap: it never fires on this workload.
- Trusting a single full-suite pass, or a single task's step count: repeat, or
  compare medians.
- Treating the mean step count as a proxy for the long tail: the tail is
  individual tasks that keep verifying after the tests pass, and `iter4` only
  trimmed the waste calls around it.
- Scoring first-step cache: it is pinned at ~0.82 by the run-specific prefix
  (task text, cwd, date), varying only 0.813-0.859 across 40 runs. The axis was
  reworked to score warm reuse plus prefix stability instead.

## Open opportunities

1. Long-tail verification. The `iter4` line halved `git`/scratch calls but did
   not move the step mean outside noise. The next target is the tail itself: a
   stop condition for long tasks, or a budget-aware reminder after the first
   green run.
2. Reasoning is ~64% of output and ~37% of cash cost. A stopping-condition
   line or a lower reasoning variant could cut it, but only if math and proof
   pass rates stay flat. Measure correctness before cost.
3. Mid-run cache collapses. Three drops appeared in ~200 steps
   (`instruction_api_shape` both repeats, `planning_multifile` once), where the
   cached prefix shrank mid-run. `resend_tokens` surfaces this as a jump in the
   prompt tokens the cache did not cover, but the cause is not identified: it
   is either a re-rendered plan / trimmed entry rewriting history, or provider
   cache TTL expiring on a slow step. Each step now carries `elapsed_ms`, so a
   long step that loses the prefix points at the TTL and a short one at a
   rewrite; nobody has run that comparison yet.
4. Context-compaction paths are untested. No arm has crossed the compaction
   trigger (~111.6k prompt tokens; the peak observed is 93.6k). The reserve,
   auto-compact threshold and keep-token settings have therefore never
   executed, and their effect on cache reuse is unmeasured. A long-context task
   is needed.
5. The daemon should log a reason when it exits instead of closing the socket
   silently, so an infrastructure failure is distinguishable from a bad run.
6. `validate_config` shows that an underspecified error payload invites
   probing. Either specify the payload in the task or accept the variance.

## Reproduce

```sh
# build the binary under test
cargo build -p eixd --bins

# one arm, four shards, merge the result
/tmp/par_eval.sh iter17 /path/to/bin 3

# compare arms
python3 evals/agent/compare.py reports/iter16.json reports/iter17.json
```

New runs write to `evals/agent/reports/`, which is not tracked. Fold a finished
arm into the table above and delete its files.
