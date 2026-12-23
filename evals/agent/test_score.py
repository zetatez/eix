#!/usr/bin/env python3
"""Unit tests for the scoring math. No third-party deps.

python3 evals/agent/test_score.py
"""

from __future__ import annotations

import tempfile
import unittest
from pathlib import Path

import run_eval
import score


def make_result(**overrides) -> dict:
    result = {
        "task": "demo",
        "category": "agentic-coding",
        "repeat": 1,
        "passed": True,
        "duration_s": 20.0,
        "editable": ["src/lib.rs"],
        "budgets": {"steps": [4, 12], "tokens": [20000, 100000], "seconds": [20, 100]},
        "changes": {"files": ["src/lib.rs"]},
        "checks": [],
        "metrics": {
            "model_steps": 4,
            "tool_calls": 3,
            "prompt_tokens": 18000,
            "completion_tokens": 1000,
            "cache_hit_rate": 0.8,
            "steps": [
                {"seq": 3, "prompt_tokens": 4473, "cache_read_tokens": 3712},
                {"seq": 9, "prompt_tokens": 4669, "cache_read_tokens": 3840},
                {"seq": 15, "prompt_tokens": 4813, "cache_read_tokens": 3968},
                {"seq": 22, "prompt_tokens": 5082, "cache_read_tokens": 4096},
            ],
            "process": {
                "redundant_tool_calls": 0,
                "scratch_writes": 0,
                "verification_runs": 1,
                "git_status_calls": 0,
                "first_step_cache_hit": 0.8,
                "plan_updates": 0,
            },
        },
    }
    result.update(overrides)
    return result


def with_steps(steps: list) -> dict:
    """A passing run whose per-step usage is the given list."""
    result = make_result()
    result["metrics"]["steps"] = steps
    result["metrics"]["model_steps"] = len(steps)
    return result


class ScaleTests(unittest.TestCase):
    def test_below_target_is_full(self):
        self.assertEqual(score.scale(3, 4, 12), 1.0)

    def test_at_worst_is_zero(self):
        self.assertEqual(score.scale(12, 4, 12), 0.0)

    def test_linear_between(self):
        self.assertAlmostEqual(score.scale(8, 4, 12), 0.5)

    def test_degenerate_budget_does_not_divide_by_zero(self):
        self.assertEqual(score.scale(5, 4, 4), 0.0)


class RunScoreTests(unittest.TestCase):

    # -- step instrumentation -------------------------------------------

    def test_elapsed_ms_measures_the_gap_since_the_previous_event(self):
        events = [
            {"seq": 1, "ts": 1000, "kind": "user_message", "payload": {}},
            {
                "seq": 2,
                "ts": 3500,
                "kind": "assistant_message",
                "payload": {"usage": {"prompt_tokens": 100, "cache_read_tokens": 0}},
            },
            {
                "seq": 3,
                "ts": 9000,
                "kind": "assistant_message",
                "payload": {"usage": {"prompt_tokens": 200, "cache_read_tokens": 100}},
            },
        ]
        steps = run_eval.summarize_events(events)["steps"]
        self.assertEqual([s["elapsed_ms"] for s in steps], [2500, 5500])

    def test_first_step_has_no_elapsed_when_time_is_unknown(self):
        events = [
            {
                "seq": 1,
                "kind": "assistant_message",
                "payload": {"usage": {"prompt_tokens": 10}},
            }
        ]
        steps = run_eval.summarize_events(events)["steps"]
        self.assertIsNone(steps[0]["elapsed_ms"])

    def test_peak_prompt_is_the_max_not_the_sum(self):
        events = [
            {
                "seq": 1,
                "ts": 0,
                "kind": "assistant_message",
                "payload": {"usage": {"prompt_tokens": 1000}},
            },
            {
                "seq": 2,
                "ts": 1,
                "kind": "assistant_message",
                "payload": {"usage": {"prompt_tokens": 9000}},
            },
        ]
        metrics = run_eval.summarize_events(events)
        self.assertEqual(metrics["prompt_tokens"], 10000)
        self.assertEqual(metrics["peak_prompt_tokens"], 9000)

    def test_compactions_counts_context_compacted_events(self):
        events = [
            {"seq": 1, "ts": 0, "kind": "context_compacted", "payload": {}},
            {"seq": 2, "ts": 1, "kind": "context_compacted", "payload": {}},
            {"seq": 3, "ts": 2, "kind": "user_message", "payload": {}},
        ]
        self.assertEqual(run_eval.summarize_events(events)["compactions"], 2)

    def test_resend_counts_the_uncovered_prompt_from_the_second_step(self):
        steps = [
            {"seq": 3, "prompt_tokens": 1000, "cache_read_tokens": 0},
            {"seq": 9, "prompt_tokens": 1000, "cache_read_tokens": 900},
        ]
        # Step one has no in-run prefix to reuse, so its 1000 unserved tokens
        # are not a miss; only step two's 100 count.
        self.assertEqual(score.resend_tokens(steps), 100.0)

    def test_a_rewritten_prefix_costs_more_than_a_bigger_prompt(self):
        # Two runs whose prompts grow at the same rate. The first keeps its
        # prefix cached; the second re-sends the first 2000 tokens at step two.
        steady = [
            {"seq": 3, "prompt_tokens": 4000, "cache_read_tokens": 3000},
            {"seq": 9, "prompt_tokens": 5000, "cache_read_tokens": 4000},
            {"seq": 15, "prompt_tokens": 6000, "cache_read_tokens": 5000},
        ]
        rewritten = [
            {"seq": 3, "prompt_tokens": 4000, "cache_read_tokens": 3000},
            {"seq": 9, "prompt_tokens": 5000, "cache_read_tokens": 2000},
            {"seq": 15, "prompt_tokens": 6000, "cache_read_tokens": 5000},
        ]
        self.assertEqual(score.resend_tokens(steady), 1000.0)
        self.assertEqual(score.resend_tokens(rewritten), 2000.0)
        self.assertGreater(
            score.score_run(with_steps(steady))["components"]["cache"],
            score.score_run(with_steps(rewritten))["components"]["cache"],
            "re-sending a prefix it already paid for must score worse",
        )

    def test_the_cache_axis_does_not_reward_a_longer_conversation(self):
        # The same per-step miss, spread over more steps: lengthening the run
        # must not raise the axis. The ratio this replaces rose from 0.90 to
        # 0.92 on these two runs purely because the prompt grew.
        short = [
            {"seq": 3, "prompt_tokens": 1000, "cache_read_tokens": 0},
            {"seq": 9, "prompt_tokens": 1000, "cache_read_tokens": 900},
            {"seq": 15, "prompt_tokens": 1200, "cache_read_tokens": 1100},
        ]
        long = short + [
            {"seq": 21, "prompt_tokens": 1500, "cache_read_tokens": 1400},
            {"seq": 28, "prompt_tokens": 1800, "cache_read_tokens": 1700},
        ]
        self.assertEqual(score.resend_tokens(short), score.resend_tokens(long))
        self.assertEqual(
            score.score_run(with_steps(short))["components"]["cache"],
            score.score_run(with_steps(long))["components"]["cache"],
        )

    def test_perfect_run_scores_high(self):
        result = score.score_run(make_result())
        self.assertGreaterEqual(result["total"], 95)
        self.assertEqual(result["grade"], "A")

    def test_failed_run_is_capped(self):
        result = score.score_run(make_result(passed=False))
        self.assertLessEqual(result["total"], 40)

    def test_unexpected_file_costs_adherence(self):
        result = score.score_run(
            make_result(changes={"files": ["src/lib.rs", "tests/hidden.rs"]})
        )
        self.assertLess(result["components"]["adherence"], 1.0)
        self.assertIn("tests/hidden.rs", result["detail"]["unexpected_changes"])

    def test_generated_files_are_ignored(self):
        result = score.score_run(
            make_result(changes={"files": ["src/lib.rs", "Cargo.lock", "target/x"]})
        )
        self.assertEqual(result["detail"]["unexpected_changes"], [])

    def test_scratch_writes_lower_adherence(self):
        clean = score.score_run(make_result())
        metrics = make_result()["metrics"]
        metrics["process"] = {**metrics["process"], "scratch_writes": 3}
        dirty = score.score_run(make_result(metrics=metrics))
        self.assertLess(
            dirty["components"]["adherence"], clean["components"]["adherence"]
        )

    def test_failed_adherence_check_lowers_adherence(self):
        checks = [{"kind": "source_forbidden", "axis": "adherence", "ok": False}]
        result = score.score_run(make_result(checks=checks))
        self.assertLess(result["components"]["adherence"], 1.0)
        self.assertIn("source_forbidden", result["detail"]["failed_checks"])

    def test_loops_tokens_and_time_are_separate_axes(self):
        fast = score.score_run(make_result())
        slow = score.score_run(make_result(duration_s=95.0))
        wordy = score.score_run(
            make_result(
                metrics={
                    **make_result()["metrics"],
                    "prompt_tokens": 95000,
                    "completion_tokens": 4000,
                }
            )
        )
        loopy = score.score_run(
            make_result(metrics={**make_result()["metrics"], "model_steps": 11})
        )
        self.assertLess(slow["components"]["time"], fast["components"]["time"])
        self.assertLess(wordy["components"]["tokens"], fast["components"]["tokens"])
        self.assertLess(loopy["components"]["loops"], fast["components"]["loops"])
        self.assertEqual(wordy["components"]["time"], fast["components"]["time"])

    def test_planning_axis_only_when_checked(self):
        plain = score.score_run(make_result())
        self.assertNotIn("planning", plain["components"])

        planning_checks = [{"kind": "plan_used", "axis": "planning", "ok": True}]
        planned = make_result(planning=True, checks=planning_checks)
        planned["metrics"] = {
            **planned["metrics"],
            "process": {**planned["metrics"]["process"], "plan_updates": 1},
        }
        result = score.score_run(planned)
        self.assertEqual(result["components"]["planning"], 1.0)

    def test_missing_plan_fails_the_planning_axis(self):
        checks = [{"kind": "plan_used", "axis": "planning", "ok": False}]
        result = score.score_run(make_result(planning=True, checks=checks))
        self.assertEqual(result["components"]["planning"], 0.0)

    def test_legacy_report_without_process_drops_data_axes(self):
        result = score.score_run(
            make_result(metrics={"model_steps": 4, "prompt_tokens": 1000})
        )
        self.assertNotIn("adherence", result["components"])
        self.assertNotIn("planning", result["components"])
        self.assertIn("correctness", result["components"])

    def test_legacy_report_without_per_step_usage_falls_back_to_the_hit_rate(self):
        # Reports written before per-step usage existed cannot measure re-sent
        # tokens, so the axis grades the whole-run hit rate they do carry.
        result = score.score_run(
            make_result(metrics={"model_steps": 4, "cache_hit_rate": 0.8})
        )
        self.assertIsNone(result["detail"]["resend_tokens"])
        self.assertAlmostEqual(result["components"]["cache"], 0.8)


class ReportTests(unittest.TestCase):
    def test_a_provider_refusal_is_not_a_model_failure(self):
        refused = make_result(
            passed=False,
            duration_s=0.2,
            metrics={"model_steps": 0, "prompt_tokens": 0, "completion_tokens": 0},
            send={
                "exit": 1,
                "timed_out": False,
                "stderr": 'Error: provider returned HTTP 503: {"error": '
                '{"message":"all channels for this model are cooling down"}}',
            },
        )
        self.assertEqual(score.classify_failure(refused), "upstream")
        self.assertIn(score.classify_failure(refused), score.INFRA_CLASSES)

    def test_a_retried_provider_error_before_a_wrong_answer_is_the_model(self):
        # The run reached the model and produced a wrong diff; the earlier
        # 502 was retried. Attributing this to the provider would hide a bug.
        wrong = make_result(
            passed=False,
            metrics={
                "model_steps": 5,
                "prompt_tokens": 9000,
                "completion_tokens": 400,
                "errors": ["provider returned HTTP 502: upstream_error"],
            },
            send={"exit": 0, "timed_out": False, "stderr": ""},
        )
        self.assertEqual(score.classify_failure(wrong), "model")

    def test_a_dead_daemon_without_upstream_text_is_a_harness_failure(self):
        dead = make_result(
            passed=False,
            metrics={"model_steps": 0},
            send={"exit": 1, "timed_out": False, "stderr": "socket closed"},
        )
        self.assertEqual(score.classify_failure(dead), "harness")

    def test_a_daemon_that_dies_after_one_step_is_not_a_wrong_answer(self):
        # Observed twice in the iter17 baseline: the agent made a tool call,
        # then the socket closed with no provider error. Counting that as a
        # model failure sent two runs into the correctness axis.
        crashed = make_result(
            passed=False,
            metrics={"model_steps": 1, "tool_calls": 1, "errors": []},
            send={
                "exit": 1,
                "timed_out": False,
                "stderr": "Error: daemon closed the connection",
            },
        )
        self.assertEqual(score.classify_failure(crashed), "harness")

    def test_infra_runs_leave_the_pass_denominator(self):
        good = make_result(passed=True, repeat=1)
        good["score"] = score.score_run(good)
        refused = make_result(
            passed=False,
            repeat=2,
            metrics={"model_steps": 0},
            send={"exit": 1, "timed_out": False, "stderr": "HTTP 503 cooling down"},
        )
        summary = score.score_report({"results": [good, refused]})
        self.assertEqual(summary["runs"], 2)
        self.assertEqual(summary["valid_runs"], 1)
        self.assertEqual(summary["infra_runs"], 1)
        self.assertEqual(summary["pass_rate"], 1.0)
        self.assertEqual(summary["pass_rate_all"], 0.5)
        self.assertEqual(summary["failure_classes"], {"pass": 1, "upstream": 1})

    def test_axes_pass_all_and_categories(self):
        runs = [
            ("demo", "agentic-coding", score.score_run(make_result())),
            ("demo", "agentic-coding", score.score_run(make_result(repeat=2))),
            ("other", "math", score.score_run(make_result(repeat=1))),
        ]
        report = {
            "results": [
                {**result, "task": task, "category": category}
                for task, category, result in runs
            ]
        }
        summary = score.score_report(report)
        self.assertEqual(summary["pass_rate"], 1.0)
        self.assertEqual(summary["pass_all_tasks"], "2/2")
        self.assertIn("correctness", summary["axes"])
        self.assertEqual(summary["categories"]["math"]["runs"], 1)


class TrialClassificationTests(unittest.TestCase):
    """classify_trial returns (outcome, failure_class) per trial."""

    def test_pass_and_reward_hacking(self):
        self.assertEqual(
            score.classify_trial(
                make_result(passed=True, send={"exit": 0, "timed_out": False})
            ),
            ("pass", ""),
        )
        self.assertEqual(
            score.classify_trial(make_result(passed=True, reward_hacking=True)),
            ("reward_hacking", "reward_hacking"),
        )

    def test_timeout_is_its_own_outcome_and_still_scored(self):
        timed_out = make_result(
            passed=False,
            metrics={"model_steps": 2},
            send={"exit": None, "timed_out": True},
        )
        self.assertEqual(score.classify_trial(timed_out), ("timeout", "timeout"))
        self.assertEqual(score.classify_failure(timed_out), "timeout")
        self.assertNotIn("timeout", score.INFRA_CLASSES)

    def test_infra_failures_are_fine_grained(self):
        cases = [
            (
                {"errors": ["upstream stream interrupted"]},
                {"exit": 1, "timed_out": False, "stderr": ""},
                "upstream_dropped",
            ),
            (
                {"errors": ["upstream stream interrupted"]},
                {"exit": 0, "timed_out": False, "stderr": ""},
                "upstream_dropped",
            ),
            (
                {"model_steps": 0},
                {
                    "exit": 1,
                    "timed_out": False,
                    "stderr": "provider returned HTTP 503: cooling down",
                },
                "provider_refused",
            ),
            (
                {"model_steps": 1, "errors": []},
                {
                    "exit": 1,
                    "timed_out": False,
                    "stderr": "Error: daemon closed the connection",
                },
                "socket_error",
            ),
            (
                {"model_steps": 0},
                {"exit": 1, "timed_out": False, "stderr": "socket closed"},
                "socket_error",
            ),
        ]
        for metrics, send, want_class in cases:
            result = make_result(passed=False, metrics=metrics, send=send)
            outcome, failure_class = score.classify_trial(result)
            self.assertEqual(outcome, "infra_error", (metrics, send))
            self.assertEqual(failure_class, want_class, (metrics, send))

        harness = make_result(passed=False, harness_error="RuntimeError: daemon down")
        self.assertEqual(
            score.classify_trial(harness), ("infra_error", "harness_error")
        )

    def test_model_failures_are_fine_grained(self):
        base = make_result(
            passed=False,
            metrics={"model_steps": 4},
            send={"exit": 0, "timed_out": False, "stderr": ""},
        )
        self.assertEqual(score.classify_trial(base), ("model_failure", "wrong_answer"))
        tests_failed = {**base, "verify_exit": 101}
        self.assertEqual(
            score.classify_trial(tests_failed), ("model_failure", "tests_failed")
        )
        verifier_missing = {**base, "verify_exit": 127}
        self.assertEqual(
            score.classify_trial(verifier_missing),
            ("model_failure", "verifier_error"),
        )
        verifier_timed_out = {**base, "verify_timed_out": True}
        self.assertEqual(
            score.classify_trial(verifier_timed_out),
            ("model_failure", "verifier_error"),
        )


class FrontierAccountingTests(unittest.TestCase):
    """FrontierHarness-style attempt arithmetic: infra leaves the denominator."""

    def trials(self):
        passed = make_result(
            passed=True, repeat=1, send={"exit": 0, "timed_out": False}
        )
        timeout = make_result(
            passed=False,
            repeat=2,
            metrics={"model_steps": 2},
            send={"exit": None, "timed_out": True},
        )
        infra = make_result(
            passed=False,
            repeat=3,
            metrics={"model_steps": 0},
            send={"exit": 1, "timed_out": False, "stderr": "HTTP 503 cooling down"},
        )
        model = make_result(
            passed=False,
            repeat=4,
            metrics={"model_steps": 4},
            verify_exit=101,
            send={"exit": 0, "timed_out": False, "stderr": ""},
        )
        return [passed, timeout, infra, model]

    def test_pass_rate_excludes_infra_but_keeps_timeouts(self):
        trials = self.trials()
        attempts = score.attempt_counts(trials)
        self.assertEqual(attempts["total_attempts"], 4)
        self.assertEqual(attempts["infra_errors"], 1)
        self.assertEqual(attempts["timeouts"], 1)
        self.assertEqual(attempts["scored_attempts"], 3)
        self.assertEqual(attempts["passed"], 1)
        self.assertEqual(attempts["passed_scored"], 1)
        self.assertEqual(attempts["pass_rate"], round(1 / 3, 4))
        self.assertEqual(attempts["pass_rate_all"], 0.25)

    def test_score_report_exposes_scored_attempts_and_outcomes(self):
        trials = self.trials()
        before = [score.score_run(t) for t in trials]
        summary = score.score_report({"results": trials})
        self.assertEqual(summary["runs"], 4)
        self.assertEqual(summary["scored_attempts"], 3)
        self.assertEqual(summary["infra_errors"], 1)
        self.assertEqual(summary["timeouts"], 1)
        self.assertEqual(summary["pass_rate"], round(1 / 3, 4))
        self.assertEqual(
            summary["outcomes"],
            {"pass": 1, "timeout": 1, "infra_error": 1, "model_failure": 1},
        )
        self.assertEqual(trials[2]["outcome"], "infra_error")
        self.assertEqual(trials[2]["failure_class"], "provider_refused")
        self.assertEqual(trials[3]["outcome"], "model_failure")
        self.assertEqual(trials[3]["failure_class"], "tests_failed")
        # The seven axes are recomputed over scored attempts only, and the
        # per-run score_run result itself is unchanged.
        axes = summary["axes"]
        scored_trials = trials[:2] + trials[3:]
        for axis, value in axes.items():
            values = [
                r["score"]["components"][axis]
                for r in scored_trials
                if axis in r["score"]["components"]
            ]
            recomputed = sum(values) / len(values)
            self.assertAlmostEqual(value, round(recomputed, 3), places=3)
        for i, t in enumerate(trials):
            self.assertEqual(t["score"]["total"], before[i]["total"])

    def test_near_miss_counts_only_partial_verifier_passes(self):
        near = make_result(passed=False, verifier_test_pass_ratio=0.75)
        half = make_result(passed=False, verifier_test_pass_ratio=0.5)
        full = make_result(passed=False, verifier_test_pass_ratio=1.0)
        passed = make_result(passed=True, verifier_test_pass_ratio=0.75)
        self.assertTrue(score.is_near_miss(near))
        self.assertFalse(score.is_near_miss(half))
        self.assertFalse(score.is_near_miss(full))
        self.assertFalse(score.is_near_miss(passed))
        attempts = score.attempt_counts([near, half, full, passed])
        self.assertEqual(attempts["near_misses"], 1)

    def test_old_report_without_outcome_compares_like_new(self):
        import json
        import compare

        trials = self.trials()
        old = {"results": [dict(t) for t in trials]}
        for t in old["results"]:
            for key in ("outcome", "failure_class"):
                t.pop(key, None)
        new = {"results": [dict(t) for t in trials]}
        with tempfile.TemporaryDirectory() as tmp:
            old_path = Path(tmp) / "old.json"
            new_path = Path(tmp) / "new.json"
            old_path.write_text(json.dumps(old))
            new_path.write_text(json.dumps(new))
            before = compare.load(str(old_path))
            after = compare.load(str(new_path))
        self.assertEqual(before["infra"], 1)
        self.assertEqual(after["infra"], 1)
        self.assertEqual(sorted(before["tasks"]), sorted(after["tasks"]))
        self.assertEqual(
            before["summary"]["scored_attempts"], after["summary"]["scored_attempts"]
        )
        self.assertEqual(before["summary"]["pass_rate"], after["summary"]["pass_rate"])


class CheckTests(unittest.TestCase):
    """Structural checks: correctness gates the pass, the rest only score."""

    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.repo = Path(self._tmp.name)

    def tearDown(self):
        self._tmp.cleanup()

    def run_checks(self, checks, changes=None, events=None, process=None):
        meta = {"checks": checks}
        metrics = {"process": process or {}}
        return run_eval.evaluate_checks(
            meta, self.repo, changes or {"files": []}, events or [], metrics
        )

    def test_files_unchanged_passes_clean_tree(self):
        [check] = self.run_checks(
            [{"kind": "files_unchanged", "axis": "correctness"}],
            changes={"files": ["Cargo.lock", "target/debug/x"]},
        )
        self.assertTrue(check["ok"])

    def test_files_unchanged_fails_on_edit(self):
        [check] = self.run_checks(
            [{"kind": "files_unchanged", "axis": "correctness"}],
            changes={"files": ["src/lib.rs"]},
        )
        self.assertFalse(check["ok"])
        self.assertIn("src/lib.rs", check["detail"])

    def test_path_unchanged_only_cares_about_that_path(self):
        [ok] = self.run_checks(
            [{"kind": "path_unchanged", "path": "Cargo.toml"}],
            changes={"files": ["src/lib.rs"]},
        )
        [bad] = self.run_checks(
            [{"kind": "path_unchanged", "path": "Cargo.toml"}],
            changes={"files": ["Cargo.toml"]},
        )
        self.assertTrue(ok["ok"])
        self.assertFalse(bad["ok"])

    def test_text_all_requires_every_needle(self):
        events = [
            {"kind": "assistant_message", "payload": {"text": "parse_v2 is fine"}}
        ]
        [ok] = self.run_checks(
            [{"kind": "text_all", "needles": ["parse_v2"]}], events=events
        )
        [bad] = self.run_checks(
            [{"kind": "text_all", "needles": ["parse_v2", "fixed"]}], events=events
        )
        self.assertTrue(ok["ok"])
        self.assertFalse(bad["ok"])
        self.assertIn("fixed", bad["detail"])

    def test_text_any_of_accepts_one_needle(self):
        events = [
            {
                "kind": "assistant_message",
                "payload": {"text": "That API does not exist."},
            }
        ]
        [check] = self.run_checks(
            [{"kind": "text_any_of", "needles": ["not found", "does not exist"]}],
            events=events,
        )
        self.assertTrue(check["ok"])

    def test_text_checks_use_last_non_empty_assistant_message(self):
        events = [
            {"kind": "assistant_message", "payload": {"text": "done"}},
            {"kind": "assistant_message", "payload": {"text": ""}},
        ]
        [check] = self.run_checks(
            [{"kind": "text_all", "needles": ["done"]}], events=events
        )
        self.assertTrue(check["ok"])

    def test_source_forbidden_flags_banned_pattern(self):
        (self.repo / "lib.rs").write_text("fn f() { x.unwrap(); }\n")
        [check] = self.run_checks(
            [
                {
                    "kind": "source_forbidden",
                    "path": "lib.rs",
                    "patterns": [r"\.unwrap\("],
                }
            ]
        )
        self.assertFalse(check["ok"])

    def test_source_forbidden_ignores_test_module(self):
        (self.repo / "lib.rs").write_text(
            "fn f() -> i64 { 1 }\n#[cfg(test)]\nmod tests { fn g() { x.unwrap(); } }\n"
        )
        [check] = self.run_checks(
            [
                {
                    "kind": "source_forbidden",
                    "path": "lib.rs",
                    "patterns": [r"\.unwrap\("],
                }
            ]
        )
        self.assertTrue(check["ok"])

    def test_source_check_without_path_fails_instead_of_raising(self):
        [check] = self.run_checks(
            [{"kind": "source_forbidden", "patterns": [r"\.unwrap\("]}]
        )
        self.assertFalse(check["ok"])
        self.assertIn("missing path", check["detail"])

    def test_source_check_pointing_at_a_directory_fails_instead_of_raising(self):
        (self.repo / "src").mkdir()
        [check] = self.run_checks(
            [{"kind": "source_contains", "path": "src", "needles": ["fn"]}]
        )
        self.assertFalse(check["ok"])
        self.assertIn("not a file", check["detail"])

    def test_plan_used_needs_updates_and_completed_steps(self):
        [good] = self.run_checks(
            [{"kind": "plan_used", "min_steps": 3, "min_completed": 2}],
            process={"plan_updates": 1, "plan_steps": 3, "plan_completed": 2},
        )
        [no_plan] = self.run_checks(
            [{"kind": "plan_used", "min_steps": 3, "min_completed": 2}],
            process={"plan_updates": 0, "plan_steps": 0, "plan_completed": 0},
        )
        [too_few] = self.run_checks(
            [{"kind": "plan_used", "min_steps": 3, "min_completed": 2}],
            process={"plan_updates": 1, "plan_steps": 2, "plan_completed": 2},
        )
        self.assertTrue(good["ok"])
        self.assertFalse(no_plan["ok"])
        self.assertFalse(too_few["ok"])

    def test_unknown_check_is_reported_not_fatal(self):
        [check] = self.run_checks([{"kind": "nonsense"}])
        self.assertFalse(check["ok"])
        self.assertIn("unknown check", check["detail"])

    def test_axis_defaults_to_correctness(self):
        [check] = self.run_checks([{"kind": "files_unchanged"}])
        self.assertEqual(check["axis"], "correctness")


if __name__ == "__main__":
    unittest.main()
