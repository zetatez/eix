#!/usr/bin/env python3
"""Turn raw eval runs into a multi-dimensional score.

One number hides where the agent is weak, so a run is graded on seven axes:

- correctness  35  the hidden tests / response checks pass
- adherence    15  the diff stays in scope, no scratch work, no banned patterns
- planning      8  the plan was used and finished (planning tasks only)
- loops        12  model steps against the task budget
- tokens       12  prompt + completion tokens against the task budget
- time         10  wall seconds against the task budget
- cache         8  prompt tokens re-sent per step that the prefix cache did not cover

Wall time, tokens and loop count are separate axes on purpose: an agent can be
fast and still burn tokens, or cheap and still loop. `planning` only scores
tasks that ask for a plan; on every other task it is dropped and the weights
are renormalised.

Budgets live in `task.json` so a tiny task and a multi-file task are not
compared on the same absolute numbers:

    "budgets": {"steps": [4, 12], "tokens": [30000, 120000], "seconds": [20, 120]}

The pair is `[target, worst]`. At or below the target the component scores 1;
at or above worst it scores 0; between them it falls linearly.

Usage:
    python3 evals/agent/score.py reports/iter.json
    python3 evals/agent/score.py reports/a.json reports/b.json
"""

from __future__ import annotations

import argparse
import json
import statistics
from pathlib import Path

WEIGHTS = {
    "correctness": 35.0,
    "adherence": 15.0,
    "planning": 8.0,
    "loops": 12.0,
    "tokens": 12.0,
    "time": 10.0,
    "cache": 8.0,
}

DEFAULT_BUDGETS = {
    "steps": (4, 12),
    "tokens": (30000, 120000),
    "seconds": (20, 120),
}

# Tokens per step the prefix cache did not cover: 1.0 at or below the first
# value, 0.0 at or above the second. The target is the best median the 40 runs
# of the iter17 dev and holdout arms reached (816, suite mean 997, sd 87) and
# the worst is twice it, matching how the task budgets pair a reachable target
# with a ceiling at 2-4x. Re-derive both when the suite or the provider
# changes how much of a prompt it caches.
RESEND_BUDGET = (800.0, 1600.0)

# Files that are never an agent edit and must not count against it.
IGNORED_PATHS = ("Cargo.lock", "target/", "Cargo.toml")


def clamp01(value: float) -> float:
    return max(0.0, min(1.0, value))


def scale(value: float, target: float, worst: float) -> float:
    """1 at or below target, 0 at or above worst, linear between."""
    if worst <= target:
        return 1.0 if value <= target else 0.0
    if value <= target:
        return 1.0
    if value >= worst:
        return 0.0
    return 1.0 - (value - target) / (worst - target)


def warm_cache_hit(steps: list) -> float | None:
    """Cache reuse from the second step on.

    The first step can only reuse a prefix an earlier run left behind, so its
    hit rate is fixed by how much of this run's prompt is run-specific (task
    text, cwd, date) and says nothing about the model or the harness. Later
    steps append to a prefix this run already paid for: a miss there means the
    prefix was rewritten, which is the regression worth scoring.
    """
    warm = steps[1:] if len(steps) > 1 else steps
    prompt = sum(step.get("prompt_tokens") or 0 for step in warm)
    if not prompt:
        return None
    cached = sum(step.get("cache_read_tokens") or 0 for step in warm)
    return cached / prompt


def resend_tokens(steps: list) -> float | None:
    """Median prompt tokens per step that the cache did not serve.

    Measured from the second step on, because step one has no in-run prefix to
    reuse.

    An absolute count, deliberately not a ratio. Every step re-sends a roughly
    constant slice of the prompt that the provider cache does not cover, so
    `cache_read / prompt` is `1 - constant / prompt`: it rises as the prompt
    grows and therefore rewards the long runs the loops and tokens axes
    penalise. Over the 40 iter17 runs that correlation was +0.47, and the axis
    had a standard deviation of 0.010 -- an 8% weight that handed every run the
    same ~6.9 points and could not register a regression. The absolute count
    moves only when the harness actually re-sends more of what it already paid
    for, and a mid-run prefix rewrite (a re-rendered plan, a trimmed history)
    shows up here as the jump in re-sent tokens that it is.
    """
    warm = steps[1:]
    gaps = [
        max(0, (step.get("prompt_tokens") or 0) - (step.get("cache_read_tokens") or 0))
        for step in warm
    ]
    # Without per-step usage there is nothing to measure; the caller falls back
    # to the whole-run hit rate for reports that predate this field.
    return float(statistics.median(gaps)) if gaps else None


def budgets_for(meta: dict) -> dict:
    raw = meta.get("budgets") or {}
    out = {}
    for key, default in DEFAULT_BUDGETS.items():
        pair = raw.get(key) or default
        out[key] = (float(pair[0]), float(pair[1]))
    return out


def unexpected_changes(result: dict) -> list[str]:
    editable = set(result.get("editable") or [])
    changed = (result.get("changes") or {}).get("files") or []
    out = []
    for path in changed:
        if path in IGNORED_PATHS or path.startswith("target/"):
            continue
        if path in editable:
            continue
        out.append(path)
    return out


def check_ratio(result: dict, axis: str) -> float | None:
    checks = [c for c in result.get("checks") or [] if c.get("axis") == axis]
    if not checks:
        return None
    return sum(1.0 if c.get("ok") else 0.0 for c in checks) / len(checks)


def process_signals(result: dict) -> dict:
    metrics = result.get("metrics") or {}
    process = metrics.get("process") or {}
    tool_calls = max(1, metrics.get("tool_calls") or 0)
    return {
        "tool_calls": tool_calls,
        "redundant": process.get("redundant_tool_calls", 0),
        "scratch": process.get("scratch_writes", 0),
        "verify_runs": process.get("verification_runs", 0),
        "git_status": process.get("git_status_calls", 0),
        "first_step_hit": process.get("first_step_cache_hit", 0.0),
        "resend": resend_tokens(metrics.get("steps") or []),
        "warm_hit": warm_cache_hit(metrics.get("steps") or []),
        "plan_updates": process.get("plan_updates", 0),
    }


def score_run(result: dict) -> dict:
    metrics = result.get("metrics") or {}
    budgets = budgets_for(result)
    signals = process_signals(result)
    # Reports written before per-task editable lists existed cannot tell an
    # expected edit from a stray one, so they are not penalised for it.
    unexpected = unexpected_changes(result) if "editable" in result else []
    passed = bool(result.get("passed"))

    # --- correctness -----------------------------------------------------
    correctness = 1.0 if passed else 0.0

    # --- adherence -------------------------------------------------------
    clean = 1.0 - min(1.0, len(unexpected) / 2.0)
    scratch = 1.0 / (1.0 + signals["scratch"])
    constraints = check_ratio(result, "adherence")
    if constraints is None:
        constraints = 1.0
    adherence = 0.4 * clean + 0.3 * scratch + 0.3 * constraints

    # --- planning --------------------------------------------------------
    planning = check_ratio(result, "planning")
    if planning is None and result.get("planning"):
        planning = 0.0
    if planning is not None and signals["plan_updates"] == 0:
        planning = 0.0

    # --- loops / tokens / time ------------------------------------------
    tokens = (metrics.get("prompt_tokens") or 0) + (
        metrics.get("completion_tokens") or 0
    )
    loops = scale(metrics.get("model_steps") or 0, *budgets["steps"])
    token_axis = scale(tokens, *budgets["tokens"])
    time_axis = scale(result.get("duration_s") or 0.0, *budgets["seconds"])

    # --- cache -----------------------------------------------------------
    cache_hit = float(metrics.get("cache_hit_rate") or 0.0)
    resend = signals["resend"]
    if resend is None:
        # Reports without per-step usage cannot measure re-sent tokens; grade
        # them on the whole-run hit rate they do carry.
        cache = cache_hit
    else:
        cache = scale(resend, *RESEND_BUDGET)

    components = {
        "correctness": correctness,
        "adherence": adherence,
        "loops": loops,
        "tokens": token_axis,
        "time": time_axis,
        "cache": cache,
    }
    if planning is not None:
        components["planning"] = planning

    weights = dict(WEIGHTS)
    if planning is None:
        # Old reports have no plan data, and non-planning tasks don't ask for
        # one. Drop the axis instead of inventing a perfect score.
        weights.pop("planning")
    if "process" not in metrics:
        # Legacy reports have no tool-call data; adherence cannot be judged.
        weights.pop("adherence")
        components.pop("adherence")
    total = sum(weights[name] * value for name, value in components.items())
    total = total / sum(weights.values()) * 100.0
    if not passed:
        # A wrong answer is not partially efficient. Keep the number for
        # diagnostics but make the ranking unambiguous.
        total = min(total, 40.0)

    return {
        "total": round(total, 1),
        "grade": grade(total),
        "passed": passed,
        "components": {name: round(value, 3) for name, value in components.items()},
        "detail": {
            "unexpected_changes": unexpected,
            "clean_diff": round(clean, 3),
            "scratch_writes": signals["scratch"],
            "redundant_tool_calls": signals["redundant"],
            "verification_runs": signals["verify_runs"],
            "git_status_calls": signals["git_status"],
            "plan_updates": signals["plan_updates"],
            "failed_checks": [
                c.get("kind") for c in result.get("checks") or [] if not c.get("ok")
            ],
            "tokens": tokens,
            "steps": metrics.get("model_steps") or 0,
            "seconds": result.get("duration_s") or 0.0,
            "cache_hit_rate": round(cache_hit, 3),
            "first_step_cache_hit": round(float(signals["first_step_hit"]), 3),
            "resend_tokens": None if resend is None else round(resend, 1),
            "warm_cache_hit": (
                None if signals["warm_hit"] is None else round(signals["warm_hit"], 3)
            ),
            "budgets": {k: list(v) for k, v in budgets.items()},
        },
    }


def grade(total: float) -> str:
    if total >= 90:
        return "A"
    if total >= 80:
        return "B"
    if total >= 70:
        return "C"
    if total >= 60:
        return "D"
    return "F"


# Text the provider or the OS emits when the request never reached the model.
# Matched case-insensitively against the send's output and the daemon's errors.
UPSTREAM_MARKERS = (
    "provider returned http",
    "upstream_error",
    "no enabled key",
    "cooling down",
    "bad gateway",
    "service unavailable",
    "internal server error",
    "connection refused",
    "connection reset",
    "too many requests",
    "stream interrupted",
    "upstream stream",
)

INFRA_CLASSES = ("harness", "upstream")

# Fine-grained failure classes ("failure_class") under the coarse
# classify_failure buckets (model/harness/upstream). Every trial gets an
# `outcome` (pass/timeout/infra_error/reward_hacking/model_failure) and a
# detailed `failure_class`; see METHOD.md "Failure classes".
OUTCOMES = ("pass", "timeout", "infra_error", "reward_hacking", "model_failure")
UPSTREAM_CLASSES = ("upstream_dropped", "provider_error", "provider_refused")
HARNESS_CLASSES = ("daemon_exit", "socket_error", "harness_error", "no_final_answer")
MODEL_CLASSES = ("wrong_answer", "tests_failed", "verifier_error")


def _trial_text(result: dict) -> str:
    send = result.get("send") or {}
    metrics = result.get("metrics") or {}
    parts = [
        send.get("stderr"),
        send.get("stdout"),
        result.get("harness_error"),
        result.get("daemon_log"),
        " ".join(str(e) for e in (metrics.get("errors") or [])),
    ]
    return " ".join(str(p or "") for p in parts).lower()


def _verifier_failed(result: dict) -> bool:
    """The verifier ran and reported failing tests (tests_failed)."""
    if result.get("verify_timed_out"):
        return False
    verify_exit = result.get("verify_exit")
    if verify_exit is None or isinstance(verify_exit, bool):
        return False
    if not isinstance(verify_exit, int):
        return False
    # 127 is "command not found": the verifier never ran (verifier_error).
    return verify_exit not in (0, 127)


def _verifier_error(result: dict) -> bool:
    """The verifier command could not run (timeout or missing tool)."""
    if result.get("verify_timed_out"):
        return True
    verify_exit = result.get("verify_exit")
    return verify_exit == 127 or (
        verify_exit is None and (result.get("verify_output") or "") != ""
    )


def classify_trial(result: dict) -> tuple[str, str]:
    """Return `(outcome, failure_class)` for one trial.

    Order of decisions (first match wins):
      1. passed                                  -> ("pass", "")
      2. reward hacking flagged                  -> ("reward_hacking", "reward_hacking")
      3. send timed out                          -> ("timeout", "timeout")
      4. infra (upstream / harness) from coarse classify_failure
                                                -> ("infra_error", <coarse>)
      5. model failure: tests_failed / verifier_error / wrong_answer
                                                 -> ("model_failure", <fine>)

    A timeout is NOT an infra error: the grader result still counts, matching
    FrontierHarness's "timeouts are still graded".
    """
    if result.get("reward_hacking"):
        return ("reward_hacking", "reward_hacking")
    if result.get("passed"):
        return ("pass", "")
    send = result.get("send") or {}
    if send.get("timed_out"):
        return ("timeout", "timeout")
    coarse = classify_failure(result)
    if coarse in ("harness", "upstream"):
        return ("infra_error", _infra_failure_class(result, coarse))
    # model failure: distinguish hidden tests failed from no answer at all.
    if _verifier_failed(result):
        return ("model_failure", "tests_failed")
    if _verifier_error(result):
        return ("model_failure", "verifier_error")
    return ("model_failure", "wrong_answer")


def _infra_failure_class(result: dict, coarse: str) -> str:
    """Narrow the coarse upstream/harness bucket with the observed signal."""
    if coarse == "upstream":
        send = result.get("send") or {}
        text = _trial_text(result)
        if "upstream stream" in text or "stream interrupted" in text:
            return "upstream_dropped"
        if send.get("exit") not in (0, None) and any(
            m in text for m in UPSTREAM_MARKERS
        ):
            return "provider_refused"
        return "provider_error"
    # harness
    if result.get("harness_error"):
        return "harness_error"
    text = _trial_text(result)
    if "socket" in text or "closed the connection" in text or "socket_error" in text:
        return "socket_error"
    if "daemon" in text:
        return "daemon_exit"
    metrics = result.get("metrics") or {}
    if int(metrics.get("model_steps") or 0) == 0:
        return "daemon_exit"
    return "no_final_answer"


def scored_outcome(result: dict) -> str:
    """The FrontierHarness scoring bucket: pass/timeout/model_failure count as
    scored attempts; infra_error and reward_hacking (when dropped) do not."""
    outcome, _ = classify_trial(result)
    return outcome


def attempt_counts(results: list[dict], drop_reward_hacking: bool = True) -> dict:
    """FrontierHarness-style attempt arithmetic.

    scored_attempts = total - infra_error (- reward_hacking when dropped)
    pass_rate = passed ÷ scored_attempts
    timeouts are scored (grader result counts); near_misses are counted from
    verifier test ratios where available (>50% and <100%).
    """
    total = len(results)
    outcomes = [scored_outcome(r) for r in results]
    infra = sum(1 for o in outcomes if o == "infra_error")
    timeouts = sum(1 for o in outcomes if o == "timeout")
    hacking = sum(1 for o in outcomes if o == "reward_hacking")
    excluded = infra + (hacking if drop_reward_hacking else 0)
    scored = total - excluded
    # Only passes from scored attempts count; a dropped reward-hacking pass
    # must not inflate the rate above 1.
    passed_scored = sum(
        1
        for r, o in zip(results, outcomes)
        if o not in ("infra_error", "reward_hacking") and r.get("passed")
    )
    passed_all = sum(1 for r in results if r.get("passed"))
    near_misses = sum(1 for r in results if is_near_miss(r))
    return {
        "total_attempts": total,
        "scored_attempts": scored,
        "infra_errors": infra,
        "timeouts": timeouts,
        "reward_hacking": hacking,
        "near_misses": near_misses,
        "passed": passed_all,
        "passed_scored": passed_scored,
        "pass_rate": round(passed_scored / scored, 4) if scored else 0.0,
        "pass_rate_all": round(passed_all / total, 4) if total else 0.0,
    }


def is_near_miss(result: dict) -> bool:
    """>50% and <100% of verifier tests passed but the trial failed."""
    if result.get("passed"):
        return False
    ratio = result.get("verifier_test_pass_ratio")
    if ratio is None:
        tests = result.get("verifier_tests") or []
        if tests:
            ok = sum(1 for t in tests if t.get("status") == "passed" or t.get("ok"))
            ratio = ok / len(tests) if tests else None
    if ratio is None:
        return False
    return 0.5 < float(ratio) < 1.0


def classify_failure(result: dict) -> str | None:
    """`None` when the run passed, else `model`, `harness` or `upstream`.

    A wrong answer and an infrastructure failure were the same row before this:
    both scored 40. The first instrumented arm made that expensive. Ten of its
    twenty-four runs were upstream 502/503 where the model never took a turn,
    and they dragged a ~96 arm to 68.3.

    `upstream` needs the send to have failed or the model to have taken no
    turn: a provider error that was retried and then followed by a wrong answer
    is still a `model` failure. A failed send with no upstream text means the
    daemon died, whatever the step count was.
    """
    if result.get("passed"):
        return None
    send = result.get("send") or {}
    # A trial that hit the wall-clock limit is still graded (FrontierHarness:
    # "timeouts are still graded; the grader's result counts"), so it is not
    # an infra exclusion.
    if send.get("timed_out"):
        return "timeout"
    if result.get("harness_error"):
        return "harness"
    metrics = result.get("metrics") or {}
    steps = int(metrics.get("model_steps") or 0)
    text = " ".join(
        str(part or "")
        for part in (
            send.get("stderr"),
            send.get("stdout"),
            " ".join(metrics.get("errors") or []),
        )
    ).lower()
    send_failed = bool(send.get("timed_out")) or send.get("exit") not in (0, None)
    if (send_failed or steps == 0) and any(m in text for m in UPSTREAM_MARKERS):
        return "upstream"
    if send_failed or steps == 0:
        # Nothing upstream complained but the client never got a clean exit:
        # the daemon died. `daemon closed the connection` lands here, which is
        # how a crash after the first step used to be scored as a wrong answer.
        return "harness"
    return "model"


def score_report(report: dict) -> dict:
    results = report.get("results") or []
    for result in results:
        # Always recompute so a report scored by an older version of this
        # module is compared on the current rules.
        result["score"] = score_run(result)
        outcome, failure_class = classify_trial(result)
        result["outcome"] = outcome
        result["failure_class"] = failure_class

    # FrontierHarness accounting: infra failures (and reward hacking, when
    # dropped) leave the scored attempts; timeouts and model failures stay.
    valid, infra = [], []
    for result in results:
        outcome = scored_outcome(result)
        if outcome == "infra_error":
            infra.append(result)
        elif outcome != "reward_hacking":
            valid.append(result)
    counts = {}
    outcomes = {}
    for result in results:
        kind = classify_failure(result) or "pass"
        counts[kind] = counts.get(kind, 0) + 1
        outcome = scored_outcome(result)
        outcomes[outcome] = outcomes.get(outcome, 0) + 1
    attempts = attempt_counts(results)
    base = valid or results

    by_axis = {}
    for axis in WEIGHTS:
        values = [
            r["score"]["components"][axis]
            for r in base
            if r.get("score") and axis in r["score"]["components"]
        ]
        if values:
            by_axis[axis] = round(sum(values) / len(values), 3)

    tasks: dict[str, list[dict]] = {}
    categories: dict[str, list[dict]] = {}
    for result in valid:
        tasks.setdefault(result["task"], []).append(result)
        categories.setdefault(result.get("category") or "agentic", []).append(result)

    pass_all = sum(
        1 for runs in tasks.values() if runs and all(r.get("passed") for r in runs)
    )
    return {
        "runs": len(results),
        "passed": sum(1 for r in results if r.get("passed")),
        "pass_rate": attempts["pass_rate"],
        "pass_rate_all": (
            round(sum(1 for r in results if r.get("passed")) / len(results), 4)
            if results
            else 0.0
        ),
        "scored_attempts": attempts["scored_attempts"],
        "infra_errors": attempts["infra_errors"],
        "timeouts": attempts["timeouts"],
        "reward_hacking": attempts["reward_hacking"],
        "near_misses": attempts["near_misses"],
        "outcomes": outcomes,
        "valid_runs": len(valid),
        "infra_runs": len(infra),
        "failure_classes": counts,
        "pass_all_tasks": f"{pass_all}/{len(tasks)}",
        "mean_score": (
            round(
                sum(r["score"]["total"] for r in base if r.get("score")) / len(base),
                1,
            )
            if base
            else 0.0
        ),
        "mean_score_all": (
            round(
                sum(r["score"]["total"] for r in results if r.get("score"))
                / len(results),
                1,
            )
            if results
            else 0.0
        ),
        "axes": by_axis,
        "tasks": {
            task: {
                "runs": len(runs),
                "passed": sum(1 for r in runs if r.get("passed")),
                "mean_score": round(
                    sum(r["score"]["total"] for r in runs) / len(runs), 1
                ),
            }
            for task, runs in tasks.items()
        },
        "categories": {
            category: {
                "runs": len(runs),
                "passed": sum(1 for r in runs if r.get("passed")),
                "mean_score": round(
                    sum(r["score"]["total"] for r in runs) / len(runs), 1
                ),
            }
            for category, runs in categories.items()
        },
    }


def markdown(summary: dict, label: str) -> str:
    axes = summary["axes"]
    lines = [
        f"## {label}",
        "",
        f"- score: **{summary['mean_score']:.1f}** / 100",
        f"- pass: **{summary['passed']}/{summary['runs']}** "
        f"(all repeats pass: {summary['pass_all_tasks']})",
        f"- valid runs: **{summary['valid_runs']}/{summary['runs']}** "
        f"(pass rate {summary['pass_rate']:.0%} over valid, "
        f"{summary['pass_rate_all']:.0%} over all)",
        f"- scored attempts: **{summary['scored_attempts']}** "
        f"(infra errors {summary['infra_errors']}, timeouts {summary['timeouts']}, "
        f"near misses {summary['near_misses']})",
        f"- outcomes: "
        + ", ".join(
            f"{kind} {count}" for kind, count in sorted(summary["outcomes"].items())
        ),
        f"- failure classes: "
        + ", ".join(
            f"{kind} {count}"
            for kind, count in sorted(summary["failure_classes"].items())
        ),
        "",
        "| axis | score |",
        "| --- | ---: |",
    ]
    for axis in WEIGHTS:
        if axis not in axes:
            continue
        lines.append(f"| {axis} | {axes[axis] * 100:.0f} |")
    lines += ["", "| task | pass | score |", "| --- | --- | ---: |"]
    for task, info in sorted(summary["tasks"].items()):
        lines.append(
            f"| {task} | {info['passed']}/{info['runs']} | {info['mean_score']:.1f} |"
        )
    lines += ["", "| category | pass | score |", "| --- | --- | ---: |"]
    for category, info in sorted(summary["categories"].items()):
        lines.append(
            f"| {category} | {info['passed']}/{info['runs']} | "
            f"{info['mean_score']:.1f} |"
        )
    return "\n".join(lines) + "\n"


def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reports", nargs="+", help="report .json files")
    parser.add_argument("--json", action="store_true", help="print the summary as JSON")
    return parser.parse_args()


def main() -> int:
    args = parse_args()
    for name in args.reports:
        report = json.loads(Path(name).read_text())
        summary = score_report(report)
        label = Path(name).stem
        if args.json:
            print(json.dumps({"report": label, **summary}, indent=2))
        else:
            print(markdown(summary, label))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
