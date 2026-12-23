#!/usr/bin/env python3
"""Unit tests for verify_references.py. Pure stdlib, no cargo.

python3 evals/agent/test_verify_references.py
"""

from __future__ import annotations

import io
import tempfile
import unittest
from contextlib import redirect_stdout
from pathlib import Path

import verify_references as vr


def make_task(root: Path, name: str, solution: str | None = None) -> Path:
    """Create a fake task with template, hidden tests and optional solution."""
    task = root / name
    (task / "template" / "src").mkdir(parents=True)
    (task / "hidden" / "tests").mkdir(parents=True)
    (task / "task.json").write_text(
        '{"id": "%s", "verify": ["cargo", "test", "--offline", "--quiet"]}' % name
    )
    (task / "template" / "src" / "lib.rs").write_text("// template\n")
    (task / "hidden" / "tests" / "hidden_eval.rs").write_text("// hidden\n")
    if solution == "apply.sh":
        sol = task / "solution"
        sol.mkdir()
        (sol / "apply.sh").write_text("#!/bin/sh\necho fixed\n")
    elif solution == "patch":
        sol = task / "solution"
        sol.mkdir()
        (sol / "patch").write_text("--- a/x\n+++ b/x\n")
    elif solution == "empty":
        (task / "solution").mkdir()
    return task


class DiscoveryTests(unittest.TestCase):
    def test_solution_kind_recognizes_apply_patch_and_absent(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            make_task(root, "with_sh", "apply.sh")
            make_task(root, "with_patch", "patch")
            make_task(root, "empty_solution", "empty")
            make_task(root, "no_solution")
            self.assertEqual(
                vr.solution_kind(root / "with_sh" / "solution"), "apply.sh"
            )
            self.assertEqual(
                vr.solution_kind(root / "with_patch" / "solution"), "patch"
            )
            self.assertIsNone(vr.solution_kind(root / "empty_solution" / "solution"))
            self.assertIsNone(vr.solution_kind(root / "no_solution" / "solution"))
            self.assertIsNone(vr.solution_kind(None))

    def test_discover_tasks_marks_only_real_solutions_as_covered(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            make_task(root, "covered_sh", "apply.sh")
            make_task(root, "covered_patch", "patch")
            make_task(root, "empty_solution", "empty")
            make_task(root, "no_solution")
            (root / "not_a_task").mkdir()
            tasks = vr.discover_tasks(root)
            self.assertEqual(
                [task.name for task in tasks],
                ["covered_patch", "covered_sh", "empty_solution", "no_solution"],
            )
            self.assertEqual(
                {task.name for task in tasks if task.solution is not None},
                {"covered_patch", "covered_sh"},
            )
            self.assertIsNone(
                next(task for task in tasks if task.name == "empty_solution").solution
            )


class CoverageTests(unittest.TestCase):
    def test_coverage_of_three_out_of_130_is_exact(self):
        tasks = [vr.Task(f"task_{i}", Path("."), None) for i in range(130)]
        for i in range(3):
            tasks[i].solution = Path("solution")
        coverage = vr.coverage_summary(tasks)
        self.assertEqual(coverage["total"], 130)
        self.assertEqual(coverage["covered"], 3)
        self.assertEqual(coverage["uncovered"], 127)
        self.assertEqual(coverage["text"], "3/130")
        self.assertEqual(coverage["percent"], 2.3)

    def test_coverage_of_empty_suite_does_not_divide_by_zero(self):
        coverage = vr.coverage_summary([])
        self.assertEqual(coverage["total"], 0)
        self.assertEqual(coverage["covered"], 0)
        self.assertEqual(coverage["uncovered"], 0)
        self.assertEqual(coverage["text"], "0/0")
        self.assertEqual(coverage["percent"], 0.0)

    def test_uncovered_tasks_are_counted_but_not_failures(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            make_task(root, "covered", "apply.sh")
            make_task(root, "plain")
            tasks = vr.discover_tasks(root)
            coverage = vr.coverage_summary(tasks)
            self.assertEqual(coverage["covered"], 1)
            self.assertEqual(coverage["uncovered"], 1)
            self.assertEqual(coverage["text"], "1/2")
            # No solution: check_task reports uncovered without touching a work tree.
            plain = next(task for task in tasks if task.name == "plain")
            result = vr.check_task(plain, root / "work")
            self.assertEqual(result["status"], "uncovered")
            self.assertTrue(result["ok"])
            self.assertIsNone(result["before_exit"])
            self.assertIsNone(result["after_exit"])
            self.assertFalse((root / "work").exists())


class FilterTests(unittest.TestCase):
    def setUp(self):
        self.tasks = [
            vr.Task(name, Path(name), None) for name in ("alpha", "beta", "gamma")
        ]

    def test_parse_task_names_comma_and_repeated(self):
        self.assertEqual(
            vr.parse_task_names(["alpha,beta", " gamma ", "", "alpha"]),
            ["alpha", "beta", "gamma", "alpha"],
        )
        self.assertEqual(vr.parse_task_names(None), [])

    def test_filter_by_tasks_keeps_order_and_intersects(self):
        selected = vr.select_tasks(self.tasks, ["gamma", "alpha", "missing"])
        self.assertEqual([task.name for task in selected], ["alpha", "gamma"])

    def test_limit_applies_after_task_filter(self):
        selected = vr.select_tasks(self.tasks, ["beta", "gamma"], limit=1)
        self.assertEqual([task.name for task in selected], ["beta"])
        self.assertEqual(
            [task.name for task in vr.select_tasks(self.tasks, None, limit=2)],
            ["alpha", "beta"],
        )

    def test_main_filters_tasks_and_reports_coverage(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            make_task(root, "alpha")
            make_task(root, "beta")
            buf = io.StringIO()
            with redirect_stdout(buf):
                code = vr.main(["--tasks-dir", str(root), "--tasks", "alpha"])
            self.assertEqual(code, 0)
            out = buf.getvalue()
            self.assertIn("alpha: uncovered", out)
            self.assertNotIn("beta: uncovered", out)
            self.assertIn("coverage: 0/2 (uncovered 2)", out)

    def test_main_rejects_unknown_tasks(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            make_task(root, "alpha")
            err = io.StringIO()
            from contextlib import redirect_stderr

            with redirect_stderr(err):
                code = vr.main(["--tasks-dir", str(root), "--tasks", "nope"])
            self.assertEqual(code, 2)
            self.assertIn("unknown tasks: nope", err.getvalue())


class CommandTests(unittest.TestCase):
    def test_offline_cmd_inserts_offline_after_cargo_test(self):
        self.assertEqual(
            vr.offline_cmd(["cargo", "test", "--quiet"]),
            ["cargo", "test", "--offline", "--quiet"],
        )
        self.assertEqual(
            vr.offline_cmd(["cargo", "test", "--offline", "--quiet"]),
            ["cargo", "test", "--offline", "--quiet"],
        )
        self.assertEqual(vr.offline_cmd(["echo", "hi"]), ["echo", "hi"])


if __name__ == "__main__":
    unittest.main()
