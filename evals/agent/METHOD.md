# Evaluation method and the self-iteration loop

`HISTORY.md` records what happened. This file defines how a change earns a
place in it: what gets measured, how much evidence counts, and which gates a
change has to clear before it is adopted.

The design follows one rule: a mechanism is only worth having if it can fail.
Every gate below names the observation that would reject the change, and every
instrument named in "Instrumentation" is missing from the harness today.

## 1. What the current harness cannot see

Measured against the code, not against the docs:

| gap | where | why it blocks a decision |
| --- | --- | --- |
| no per-step timestamp | `run_eval.py:212-221` records `seq`, tokens and `chars` only | a shrinking cached prefix (prefix rewrite) and a provider TTL expiry look identical |
| no cost | never computed | the cost axes are fractions of a token budget, so a run can "win" on tokens while costing more |
| no peak or compaction signal | prompt tokens are summed, never maxed | whether compaction ever fired is unknown, so those code paths are untested |
| no failure classification | `errors` is a list of strings (`run_eval.py:235`); `passed` is a bool | an `upstream stream interrupted` run and a wrong answer are the same row |
| no reference solutions | searched `evals/agent`: no `solution/`, `reference/` or `expected/` files | `HISTORY.md` claims every task was verified twice; only the template-fails half is reproducible |
| no eval in CI | `.github/workflows/ci.yml` runs fmt, clippy, test, distro, math, macos, msrv | nothing stops a prompt change from landing unmeasured |

The first three are instrumentation, and they are cheap. The last three are
process, and they are the ones that make the loop honest.

## 2. Tiers

Four tiers, distinguished by what they can detect, not by how long they take.
Pick the cheapest tier that can answer the question.

| tier | scope | cost | detects |
| --- | --- | --- | --- |
| L0 | `cargo test`, clippy, the harness unit tests | seconds | broken code, broken scoring math |
| L1 | 20-task fast suite, 2 repeats | ~15 min | a prompt or tool change that moved steps or tokens |
| L2 | all 130 tasks, 1-3 repeats | 1.5-4 h | regressions the 20 tasks do not contain; overfitting |
| L3 | one axis, purpose-built probe | 5-90 min | a specific mechanism: long context, cache, planning |

The 20-task L1 list is in `HISTORY.md`. Note that `--tasks` defaults to every
directory under `tasks/`, i.e. all 130 (`run_eval.py:839-842`), so every
comparison must pass the list explicitly; silently comparing 20 tasks to 130
has produced a wrong conclusion before.

### The overfitting problem

`iter14` and `iter15` were both tuned against the same 20 tasks. That is one
edit away from fitting the tasks rather than the agent: a prompt line that
helps exactly `instruction_api_shape` and `planning_multifile` looks like a
2-point win and generalises to nothing.

Split L1 into two halves that are never tuned on the same iteration. The split
follows the category census of the full suite (coding 42, math 52, instruction
10, hallucination 10, science 8, planning 8), but L1 only samples 20 of those
130, so two categories are represented by a single task each and cannot be
balanced across the halves.

**dev** (14) — an iteration may inspect these per task:

```
fix_pagination, merge_inventory, refactor_dupes, validate_config,
agentic_csv, agentic_diff_stats, agentic_trap_rain, math_modpow,
math_stats, instruction_exact, instruction_no_unsafe, planning_multifile,
agentic_roman, hallucination_missing_dependency
```

**holdout** (8) — aggregate only, never inspected per task while tuning:

```
agentic_lru, agentic_bitfield, math_determinant, math_mod_inverse,
instruction_api_shape, planning_refactor, hallucination_missing_api,
science_ideal_gas
```

The high-variance tasks sit in dev on purpose: `agentic_diff_stats` spreads
21k-96k prompt tokens and `planning_multifile` 66k-128k, so a reading of them
needs per-task eyes anyway. Keeping them out of holdout means the holdout
aggregate stays readable at 2 repeats.

The holdout is the only half that covers all six categories: dev samples five,
and `scientific-reasoning` appears only here (`science_ideal_gas`). Dev gained
`hallucination_missing_dependency` in the `iter18` re-derivation below, so a
dev-only win now says something about hallucination control but still nothing
about science. The holdout also keeps the tasks that discriminate most
cleanly: `math_determinant` (the intended trap), `instruction_api_shape` (the
cache-collapse case), and `planning_refactor`.

Rotate the holdout every three iterations, and re-derive it from L2 failures so
it keeps measuring something the current prompt does not already handle. A
task that enters dev because it failed L2 must leave the holdout, or the loop
is testing the fix against the case that motivated it.

The `iter18` re-derivation took both L2 failures, `agentic_roman` (integer
underflow on a non-canonical numeral) and `hallucination_missing_dependency`
(edited `Cargo.toml` when the task forbids any edit). Neither was in the
holdout, so nothing had to leave it.

Two failures out of 130 is also within the flake rate of a single pass. Both
tasks were re-run eight times each: `agentic_roman` failed 1/8 and
`hallucination_missing_dependency` 0/8. A single L2 failure is therefore a lead
worth a dev slot, not a verdict; it cannot support a "this regressed" claim on
its own.

## 3. Evidence standards

A single run cannot separate a 0.1-step change from noise. Observed spread on
this suite (`HISTORY.md`, Variance): per-task step SD **1.25**, token CV
**13.9%**, and the same binary produced 24.8k / 23.0k / 24.4k tokens per task
over three full-suite runs.

With `r` repeats, the standard error of a per-task mean is `sd / sqrt(r)`. At
`r = 2` and CV 13.9% the detectable change is about 10%; at `r = 3` it drops to
about 8%. Stated as a rule:

| claim | minimum evidence |
| --- | --- |
| "this prompt line helps" | L1, 2 repeats, plus a stated mechanism |
| "this is a regression" | L1, 3 repeats, or any lost pass on a previously passing task |
| "this made it cheaper" | L2, 3 repeats, medians not means |
| "this axis now means something" | L2, plus a re-scored historical arm (see `2fa07b2`) |

Cost axes are compared by **median of per-task means**, never by the suite
mean: `planning_multifile` alone ranges 66k-128k tokens and drags any mean it
is part of.

### Decision states

Three outcomes, not two. `compare.py` already returns 1 on a lost pass; extend
that to:

- `regressed`: a lost pass, or a score delta below `-2` on any axis.
- `noise`: every axis within `+-2` and no pass lost. Not evidence. Do not
  describe it as an improvement in a commit message.
- `improved`: no pass lost, and at least one axis above `+2` with a mechanism
  that explains which axis.

`+2` is calibrated to the observed axis spread, not to intuition. Re-derive it
when the suite changes; a gate that has never rejected anything is decoration.

## 4. Instrumentation

Ordered by what unblocks the most decisions per line of code.

1. **Per-step wall time.** Done. Each step in `metrics.steps` carries
   `elapsed_ms`, computed from the previous event's `ts` (milliseconds, see
   `eix-core/src/lib.rs:110`). This is what separates a prefix rewrite (short
   step, smaller cached prefix) from a provider TTL expiry (long step).
2. **Peak prompt and compaction count.** Done. `peak_prompt_tokens` is the max
   single-step prompt, `compactions` counts `context_compacted` events
   (`eix-core/src/event.rs:71`). Both are reported in the summary. Zero
   compactions means the context settings in `config.rs` and `context.rs`
   remain unexecuted code that the eval claims to cover.
3. **Cost per run.** `uncached_in * 0.15 + cache_read * 0.003 + out * 0.6` per
   million, from the prices already documented in `HISTORY.md`. Report it next
   to tokens so a token win that costs more is visible.
4. **Failure class.** Done. `score.classify_failure` splits `passed: false`
   into `model`, `harness` (a dead daemon, whatever the step count) and
   `upstream` (a provider 5xx before the work started). Infra runs keep their
   row but leave the pass denominator and the axis means; `run_eval.py`
   retries them (`--retries`, default 2) and records the attempt count, and
   `compare.py` excludes them so one flaky request cannot read as a regression.
   The first instrumented arm is why this mattered: 10 of its 24 runs were
   upstream 502/503 and dragged a 96.7 arm down to 68.3.
5. **Reference solutions.** One `solution/` per code task, and an L0 check that
   runs the template (must fail), the solution (must pass) and the solution
   with the hidden tests removed (must not pass). This is what makes "the task
   measures the thing" a checked claim rather than a remembered one.

Items 1-3 were additive fields in an existing dict; item 4 added summary fields
and a retry around the run loop. Item 5 is per-task work and should be filled in
as tasks are touched, not as a big-bang migration; tasks without a solution are
marked `unverified` and excluded from L2 conclusions.

## 5. The iteration loop

One pass of the loop is one arm in `HISTORY.md`. Six steps, and a change that
cannot fill in step 2 is not ready for step 3.

```
 observe -> hypothesise -> smallest change -> L1 -> gate -> record
    ^                                              |
    +---------------- reject, revert ---------------+
```

1. **Observe.** Read the worst axis from the last arm, or a named failure mode.
   "The cache axis is low" is not an observation until it is a number with a
   cause; the `iter15` cache work only started when the 0.813-0.859 band showed
   the axis was pinned by the run-specific prefix.
2. **Hypothesise.** Write the mechanism as a prediction: which axis moves, in
   which direction, by how much, and what would falsify it. A change with no
   predicted axis is a guess and belongs in a branch, not in an arm.
3. **Smallest change.** One variable per arm. Narrow probes answer narrow
   questions: `iter5-touch` (2 tasks) and `iter13-plan` (2 tasks) produced
   readable answers because nothing else moved. Broad arms do not: `iter2` and
   `iter3` each bundled a schema cut with other edits, so attributing the
   first-request drop needed both arms and a separate three-run comparison.
4. **L1.** Run dev and holdout. Never look at holdout per task while tuning.
5. **Gate.** Apply the decision states above. A `noise` result is a real
   outcome: record it and stop. Reverting on noise is how a loop oscillates.
6. **Record.** Add one row to `HISTORY.md` and one line to the phase narrative.
   The row carries `tasks x repeats`, so a later reader can tell a 2-task probe
   from a 130-task claim.

### Promotion rules

A change lands on `master` only when:

- L0 is green, including the harness unit tests;
- L1 shows no lost pass and no axis below `-2`;
- the predicted axis moved by more than the noise band, or the change is
  justified as hygiene with an explicit "no axis is expected to move" note;
- the commit message names the arm and quotes the numbers.

Anything else stays unmerged, or merges behind an explicit "unmeasured" note.
`0198653` is the model to copy: prompt edit, three tasks added, and the numbers
that say what it did.

### Rejection is the normal case

Most hypotheses do not survive. `HISTORY.md` already carries four: hiding more
tools (no cash gain, risk of a `tool_search` step), lowering the tool-output
cap (never fires), trusting a single full-suite pass, and scoring first-step
cache. A loop that adopts most of what it tries is not measuring.

### Cadence

| when | what |
| --- | --- |
| every prompt or tool-schema change | L0 + L1 dev |
| before merging anything that touches the loop | L1 dev + holdout |
| every third arm, or a model change | L2, 3 repeats, full 130 |
| before a release | L2 + one L3 probe on the weakest axis |
| after a task is edited, or a checker rejects a correct answer | L0 reference-solution check for that task |

The last row is not optional: checkers have already rejected correct answers in
four rounds of repair (`HISTORY.md`, "Checker repairs"). A task edit without
the three-way check can silently turn a pass into a fail and be read as a model
regression.

## 6. Automation

The loop is four existing commands and one missing one. `run_eval.py`,
`score.py` and `compare.py` exist; the gate is the gap.

```
evals/agent/iterate.py <arm-name> --tasks dev|holdout|full --repeats N
```

It should, in order: run the arm and write `reports/<arm>.json`; re-score the
previous arm with the current `score.py`; diff the two; print the decision
state; and append the `HISTORY.md` row only after a human confirms. Refusing to
write the row automatically is deliberate: the row is a claim, and a claim
needs a mechanism attached.

Until that exists, the protocol is the command block in `HISTORY.md` plus
`compare.py`, which is enough for L1. Do not build `iterate.py` before the
instrumentation in section 4 lands; a gate over unknowns only produces
confident noise.

## 7. Roadmap

Each step is independently verifiable, and each makes the next one checkable.

1. ~~Per-step `elapsed_ms`, peak prompt, compaction count (items 1-2).~~ Done:
   `run_eval.py` now records all three. Verified by unit tests over synthetic
   event streams (`test_score.py`), including that `peak_prompt_tokens` is the
   max and not the sum. Historical runs cannot be back-filled: their databases
   are gone, so `elapsed_ms` starts with the next arm.
2. ~~Failure classes (item 4).~~ Done. Verified by five tests: a provider
   refusal and a post-step daemon crash both land in the infra buckets, a
   dead daemon before the first turn is `harness`, a retried 502 before a wrong
   answer stays `model`, and infra runs leave the pass denominator
   (`test_score.py`).
3. Split L1 into dev and holdout; record which task set each arm used.
4. `iterate.py` gate over what 1-3 now expose.
5. Reference solutions for the 20 L1 tasks (item 5), then the rest.
6. An L3 long-context probe that crosses the compaction trigger at
   ~111.6k prompt tokens. Nothing has ever exercised `reserve_tokens`,
   `auto_compact_threshold` or `auto_compact_keep_tokens`; until one does, their
   correctness is assumed, not measured.

Step 6 is the one with the most unknown risk behind it, and the observation
that motivated this whole document.
