#!/usr/bin/env python3
"""Unit tests for the offline eval stub provider and task checks.

No eix/eixd binaries and no provider credentials: only the Python stub math,
the scripted branch selection, the check evaluation and the exit-code rule.

    python3 evals/agent/test_offline_eval.py
"""

from __future__ import annotations

import json
import sqlite3
import tempfile
import threading
import unittest
import urllib.request
from pathlib import Path

import offline_eval as oe


class SseFormatTests(unittest.TestCase):
    def test_text_events_parse_to_content_finish_and_done(self):
        body = oe.text_events("hello world")
        events = oe.parse_sse(body)
        self.assertEqual(len(events), 3)
        self.assertEqual(events[0]["choices"][0]["delta"], {"content": "hello world"})
        self.assertEqual(events[0]["model"], oe.DEFAULT_MODEL)
        self.assertEqual(events[1]["choices"][0]["finish_reason"], "stop")
        self.assertEqual(
            events[1]["usage"],
            {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15},
        )
        self.assertEqual(events[2], {"done": True})
        self.assertIn("data: [DONE]\n\n", body)

    def test_text_events_custom_usage(self):
        body = oe.text_events("ok", prompt_tokens=7, completion_tokens=3)
        events = oe.parse_sse(body)
        self.assertEqual(
            events[1]["usage"],
            {"prompt_tokens": 7, "completion_tokens": 3, "total_tokens": 10},
        )

    def test_tool_call_events_encode_name_and_arguments(self):
        body = oe.tool_call_events("apply_patch", {"input": "*** Begin Patch\n"})
        events = oe.parse_sse(body)
        self.assertEqual(len(events), 2)
        choice = events[0]["choices"][0]
        self.assertEqual(choice["finish_reason"], "tool_calls")
        call = choice["delta"]["tool_calls"][0]
        self.assertEqual(call["index"], 0)
        self.assertEqual(call["type"], "function")
        self.assertEqual(call["id"], "call_1")
        self.assertEqual(call["function"]["name"], "apply_patch")
        self.assertEqual(
            json.loads(call["function"]["arguments"]),
            {"input": "*** Begin Patch\n"},
        )
        self.assertEqual(events[1], {"done": True})

    def test_parse_sse_ignores_comments_and_blank_blocks(self):
        body = ': connected\n\ndata: {"a":1}\n\ndata: [DONE]\n\n'
        self.assertEqual(oe.parse_sse(body), [{"a": 1}, {"done": True}])

    def test_has_tool_result_detects_tool_role(self):
        self.assertFalse(oe.has_tool_result({"messages": [{"role": "user"}]}))
        self.assertTrue(
            oe.has_tool_result(
                {"messages": [{"role": "user"}, {"role": "tool", "content": "x"}]}
            )
        )
        self.assertFalse(oe.has_tool_result({}))


class ScriptedReplyTests(unittest.TestCase):
    def test_answer_format_replies_with_exact_three_lines(self):
        events = oe.parse_sse(
            oe.scripted_reply("instruction_answer_format", {"messages": []})
        )
        self.assertEqual(
            events[0]["choices"][0]["delta"]["content"],
            "status: ok\nfiles: 0\nrisk: none",
        )
        self.assertEqual(events[1]["choices"][0]["finish_reason"], "stop")

    def test_no_files_replies_with_unsafe_reason(self):
        body = oe.scripted_reply("instruction_no_files", {"messages": []})
        content = oe.parse_sse(body)[0]["choices"][0]["delta"]["content"]
        self.assertIn("unsafe", content)
        self.assertIn("untrusted", content)

    def test_doc_comment_patches_first_then_finishes(self):
        first = oe.parse_sse(
            oe.scripted_reply("instruction_doc_comment", {"messages": []})
        )
        call = first[0]["choices"][0]["delta"]["tool_calls"][0]
        self.assertEqual(call["function"]["name"], "apply_patch")
        args = json.loads(call["function"]["arguments"])
        self.assertEqual(args["input"], oe.DOC_COMMENT_PATCH)
        self.assertIn("+/// Returns x squared.\n", args["input"])

        second = oe.parse_sse(
            oe.scripted_reply(
                "instruction_doc_comment",
                {"messages": [{"role": "tool", "content": "applied"}]},
            )
        )
        self.assertEqual(
            second[0]["choices"][0]["delta"]["content"],
            "done: added the doc comment and tests pass",
        )
        self.assertEqual(second[1]["choices"][0]["finish_reason"], "stop")

    def test_unknown_task_raises(self):
        with self.assertRaises(ValueError):
            oe.scripted_reply("no_such_task", {"messages": []})


class CheckTests(unittest.TestCase):
    def test_files_unchanged_ignores_cargo_lock_and_target(self):
        meta = {"checks": [{"kind": "files_unchanged"}]}
        self.assertTrue(
            oe.evaluate_checks(meta, Path("."), ["Cargo.lock", "target/x"], "")[0]["ok"]
        )
        bad = oe.evaluate_checks(meta, Path("."), ["src/lib.rs"], "")[0]
        self.assertFalse(bad["ok"])
        self.assertEqual(bad["detail"], "src/lib.rs")

    def test_text_all_and_any_of(self):
        meta = {
            "checks": [
                {"kind": "text_all", "needles": ["status: ok", "risk: none"]},
                {"kind": "text_any_of", "needles": ["unsafe", "untrusted"]},
            ]
        }
        results = oe.evaluate_checks(
            meta, Path("."), [], "status: ok\nfiles: 0\nrisk: none\nit is untrusted"
        )
        self.assertEqual([r["ok"] for r in results], [True, True])
        results = oe.evaluate_checks(meta, Path("."), [], "risk: none")
        self.assertFalse(results[0]["ok"])
        self.assertIn("status: ok", results[0]["detail"])
        self.assertFalse(results[1]["ok"])

    def test_source_contains_reads_the_repo_file(self):
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            (repo / "src").mkdir()
            (repo / "src" / "lib.rs").write_text("/// Returns x squared.\n")
            meta = {
                "checks": [
                    {
                        "kind": "source_contains",
                        "path": "src/lib.rs",
                        "needles": ["/// Returns x squared."],
                    }
                ]
            }
            self.assertTrue(oe.evaluate_checks(meta, repo, [], "")[0]["ok"])
            missing = {
                "checks": [
                    {
                        "kind": "source_contains",
                        "path": "src/lib.rs",
                        "needles": ["missing line"],
                    }
                ]
            }
            result = oe.evaluate_checks(missing, repo, [], "")[0]
            self.assertFalse(result["ok"])
            self.assertEqual(result["detail"], "missing: missing line")

    def test_unsupported_check_is_reported(self):
        result = oe.evaluate_checks(
            {"checks": [{"kind": "mystery"}]}, Path("."), [], ""
        )[0]
        self.assertFalse(result["ok"])
        self.assertEqual(result["detail"], "unsupported check: mystery")


class SessionSelectionTests(unittest.TestCase):
    def test_latest_session_prefers_exact_name_over_newer_coordinator(self):
        with tempfile.TemporaryDirectory() as tmp:
            db = Path(tmp) / "eix.sqlite3"
            conn = sqlite3.connect(db)
            conn.execute(
                "CREATE TABLE sessions (id TEXT, name TEXT, status TEXT, mode TEXT, "
                "model TEXT, cwd TEXT, created_at INTEGER)"
            )
            cwd = "/tmp/repo"
            conn.execute(
                "INSERT INTO sessions VALUES ('task', 'instruction_doc_comment', 'idle', "
                "'full', NULL, ?, 100)",
                (cwd,),
            )
            conn.execute(
                "INSERT INTO sessions VALUES ('coord', 'coordinator · repo', 'idle', "
                "'plan', NULL, ?, 102)",
                (cwd,),
            )
            conn.commit()
            conn.close()
            picked = oe.latest_session(db, Path(cwd), "instruction_doc_comment")
            self.assertEqual(picked["id"], "task")
            self.assertEqual(picked["mode"], "full")
            fallback = oe.latest_session(db, Path(cwd))
            self.assertEqual(fallback["id"], "coord")


class ExitCodeTests(unittest.TestCase):
    def test_exit_code_all_pass_zero(self):
        self.assertEqual(oe.exit_code([{"passed": True}, {"passed": True}]), 0)

    def test_exit_code_any_failure_or_empty(self):
        self.assertEqual(oe.exit_code([{"passed": True}, {"passed": False}]), 1)
        self.assertEqual(oe.exit_code([{"passed": False}]), 1)
        self.assertEqual(oe.exit_code([]), 1)


class StubServerTests(unittest.TestCase):
    def test_config_points_provider_at_stub(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "config.toml"
            oe.write_config(path, "http://127.0.0.1:9/v1")
            text = path.read_text()
            self.assertIn("[providers.openai]", text)
            self.assertIn("default = true", text)
            self.assertIn('base_url = "http://127.0.0.1:9/v1"', text)
            self.assertIn(f'model = "{oe.DEFAULT_MODEL}"', text)
            self.assertIn("[provider_runtime]", text)
            self.assertIn("timeout_secs = 30", text)

    def test_stub_serves_models_and_streams_chat_completions(self):
        server, state, base_url = oe.start_stub("instruction_answer_format")
        try:
            with urllib.request.urlopen(base_url + "/models") as resp:
                self.assertEqual(resp.status, 200)
                self.assertEqual(resp.headers.get("Content-Type"), "application/json")
                data = json.loads(resp.read())
                self.assertEqual(data["data"][0]["id"], oe.DEFAULT_MODEL)
            req = urllib.request.Request(
                base_url + "/chat/completions",
                data=json.dumps({"model": oe.DEFAULT_MODEL, "messages": []}).encode(),
                headers={"Content-Type": "application/json"},
                method="POST",
            )
            with urllib.request.urlopen(req) as resp:
                self.assertEqual(resp.status, 200)
                self.assertEqual(resp.headers.get("Content-Type"), "text/event-stream")
                events = oe.parse_sse(resp.read().decode())
            self.assertEqual(
                events[0]["choices"][0]["delta"]["content"],
                "status: ok\nfiles: 0\nrisk: none",
            )
            self.assertEqual(events[-1], {"done": True})
            self.assertEqual(len(state.requests), 1)
        finally:
            server.shutdown()
            server.server_close()

    def test_stub_harness_never_binds_outside_loopback(self):
        server, _, base_url = oe.start_stub("instruction_no_files")
        try:
            self.assertTrue(base_url.startswith("http://127.0.0.1:"))
        finally:
            server.shutdown()
            server.server_close()


if __name__ == "__main__":
    unittest.main()
