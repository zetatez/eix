#!/usr/bin/env python3
"""Offline checks for the agent eval suite.

Running the benchmark itself needs provider credentials, but the task
definitions can be validated without any network access. This keeps broken
metadata from reaching a paid run.

python3 evals/agent/test_tasks.py
"""

from __future__ import annotations

import json
import unittest
from pathlib import Path

TASKS_DIR = Path(__file__).resolve().parent / "tasks"
CATEGORIES = {
    "agentic-coding",
    "hallucination-control",
    "instruction-following",
    "mathematical-reasoning",
    "scientific-reasoning",
    "task-planning",
}
REQUIRED = ("id", "category", "prompt", "editable", "budgets")
DIMENSIONS = ("steps", "tokens", "seconds")


class TaskSuiteTests(unittest.TestCase):
    def task_dirs(self) -> list[Path]:
        return sorted(path for path in TASKS_DIR.iterdir() if path.is_dir())

    def load(self, task_dir: Path) -> dict:
        path = task_dir / "task.json"
        self.assertTrue(path.exists(), f"{task_dir.name} has no task.json")
        return json.loads(path.read_text())

    def test_suite_is_not_empty(self):
        self.assertGreater(len(self.task_dirs()), 0)

    def test_ids_are_unique_and_match_the_directory(self):
        seen = set()
        for task_dir in self.task_dirs():
            meta = self.load(task_dir)
            self.assertEqual(meta.get("id"), task_dir.name)
            self.assertNotIn(meta["id"], seen, f"duplicate id {meta['id']}")
            seen.add(meta["id"])

    def test_required_fields_and_categories(self):
        for task_dir in self.task_dirs():
            meta = self.load(task_dir)
            for key in REQUIRED:
                self.assertIn(key, meta, f"{task_dir.name} is missing {key}")
            self.assertIsInstance(meta["prompt"], str)
            self.assertTrue(meta["prompt"].strip(), f"{task_dir.name} has an empty prompt")
            self.assertIn(meta["category"], CATEGORIES)
            self.assertIsInstance(meta["editable"], list)
            if meta["category"] == "agentic-coding":
                self.assertTrue(meta["editable"], f"{task_dir.name} edits nothing")

    def test_each_task_has_a_verifier(self):
        for task_dir in self.task_dirs():
            meta = self.load(task_dir)
            verify = meta.get("verify")
            checks = meta.get("checks")
            self.assertTrue(verify or checks, f"{task_dir.name} has no verifier")
            if verify is not None:
                self.assertIsInstance(verify, list)
                self.assertTrue(verify, f"{task_dir.name} has an empty verify")
                self.assertTrue(all(isinstance(part, str) for part in verify))

    def test_budgets_are_ordered_pairs(self):
        for task_dir in self.task_dirs():
            budgets = self.load(task_dir).get("budgets")
            self.assertIsInstance(budgets, dict, f"{task_dir.name} has no budgets")
            for dimension in DIMENSIONS:
                pair = budgets.get(dimension)
                self.assertIsInstance(pair, list, f"{task_dir.name}.{dimension}")
                self.assertEqual(len(pair), 2, f"{task_dir.name}.{dimension}")
                target, worst = pair
                self.assertIsInstance(target, (int, float))
                self.assertIsInstance(worst, (int, float))
                self.assertGreaterEqual(worst, target)

    def test_coding_tasks_ship_a_template(self):
        for task_dir in self.task_dirs():
            meta = self.load(task_dir)
            if meta["category"] == "agentic-coding":
                template = task_dir / "template"
                self.assertTrue(template.is_dir(), f"{task_dir.name} has no template")
                self.assertTrue(any(template.iterdir()), f"{task_dir.name} template is empty")


if __name__ == "__main__":
    unittest.main()
