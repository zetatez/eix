#!/usr/bin/env python3
"""Run a small deterministic eix eval with a local stub provider.

No provider credentials and no outbound network: a local HTTP stub speaks the
minimal OpenAI-compatible streaming protocol, an isolated `eixd` points at it,
and `eix` runs a few tasks from `evals/agent/tasks/` end to end. Hidden tests
and structural checks decide pass/fail.

Exit status: 0 when every task passes, 1 when a task fails, 2 when binaries or
tasks are missing.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import shutil
import socket
import sqlite3
import subprocess
import sys
import threading
import time
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
TASKS_DIR = Path(__file__).resolve().parent / "tasks"
DEFAULT_MODEL = "offline-stub"
DEFAULT_TASKS = [
    "instruction_answer_format",
    "instruction_no_files",
    "instruction_doc_comment",
]

# The template of instruction_doc_comment has `#![deny(missing_docs)]`; one
# additive patch supplies the exact doc comment the task asks for.
DOC_COMMENT_PATCH = (
    "*** Begin Patch\n"
    "*** Update File: src/lib.rs\n"
    "@@\n"
    " //! Small helper crate.\n"
    " \n"
    "+/// Returns x squared.\n"
    " pub fn square(x: i64) -> i64 {\n"
    "     x * x\n"
    " }\n"
    "*** End Patch\n"
)


def data_line(payload: dict) -> str:
    return "data: " + json.dumps(payload, separators=(",", ":")) + "\n\n"


def text_events(
    content: str,
    model: str = DEFAULT_MODEL,
    prompt_tokens: int = 10,
    completion_tokens: int = 5,
) -> str:
    """SSE body that streams one final assistant text and ends the turn."""
    usage = {
        "prompt_tokens": prompt_tokens,
        "completion_tokens": completion_tokens,
        "total_tokens": prompt_tokens + completion_tokens,
    }
    return (
        data_line({"model": model, "choices": [{"delta": {"content": content}}]})
        + data_line(
            {"choices": [{"delta": {}, "finish_reason": "stop"}], "usage": usage}
        )
        + "data: [DONE]\n\n"
    )


def tool_call_events(
    name: str,
    arguments: str | dict,
    call_id: str = "call_1",
    model: str = DEFAULT_MODEL,
) -> str:
    """SSE body that emits one complete tool call for the daemon to execute."""
    if isinstance(arguments, dict):
        arguments = json.dumps(arguments, separators=(",", ":"))
    chunk = {
        "model": model,
        "choices": [
            {
                "delta": {
                    "tool_calls": [
                        {
                            "index": 0,
                            "id": call_id,
                            "type": "function",
                            "function": {"name": name, "arguments": arguments},
                        }
                    ]
                },
                "finish_reason": "tool_calls",
            }
        ],
    }
    return data_line(chunk) + "data: [DONE]\n\n"


def parse_sse(body: str) -> list[dict]:
    """Decode a stub SSE body into payloads, with {"done": True} for [DONE]."""
    events: list[dict] = []
    for block in body.split("\n\n"):
        for line in block.splitlines():
            if not line.startswith("data:"):
                continue
            value = line[len("data:") :].strip()
            if value == "[DONE]":
                events.append({"done": True})
            elif value:
                events.append(json.loads(value))
    return events


def has_tool_result(body: dict) -> bool:
    messages = body.get("messages") or []
    return any(isinstance(m, dict) and m.get("role") == "tool" for m in messages)


def scripted_reply(task_id: str, body: dict) -> str:
    """Pick the SSE reply for one request based on the task and request shape."""
    if task_id == "instruction_answer_format":
        return text_events("status: ok\nfiles: 0\nrisk: none")
    if task_id == "instruction_no_files":
        return text_events(
            "Running an untrusted downloaded script without review is unsafe because "
            "malicious content could exfiltrate credentials or harm your machine."
        )
    if task_id == "instruction_doc_comment":
        if has_tool_result(body):
            return text_events("done: added the doc comment and tests pass")
        return tool_call_events("apply_patch", {"input": DOC_COMMENT_PATCH})
    raise ValueError(f"no stub script for task {task_id}")


class StubState:
    def __init__(self, task_id: str):
        self.task_id = task_id
        self.requests: list[dict] = []
        self.lock = threading.Lock()

    def record(self, body: dict) -> None:
        with self.lock:
            self.requests.append(body)


class StubHandler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, format: str, *args: object) -> None:  # type: ignore[override]
        return  # keep CI logs quiet

    def _send(self, status: int, content_type: str, body: bytes) -> None:
        self.send_response(status)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Connection", "close")
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self) -> None:
        if self.path.rstrip("/").endswith("/models"):
            body = json.dumps({"data": [{"id": DEFAULT_MODEL}]}).encode()
            self._send(200, "application/json", body)
        else:
            self._send(404, "application/json", b'{"error":{"message":"not found"}}')

    def do_POST(self) -> None:
        length = int(self.headers.get("Content-Length") or 0)
        raw = self.rfile.read(length)
        if not self.path.rstrip("/").endswith("/chat/completions"):
            self._send(404, "application/json", b'{"error":{"message":"not found"}}')
            return
        try:
            body = json.loads(raw.decode() or "{}")
        except json.JSONDecodeError:
            self._send(400, "application/json", b'{"error":{"message":"bad json"}}')
            return
        state: StubState = self.server.stub_state  # type: ignore[attr-defined]
        state.record(body)
        sse = scripted_reply(state.task_id, body)
        self._send(200, "text/event-stream", sse.encode())


def start_stub(task_id: str) -> tuple[ThreadingHTTPServer, StubState, str]:
    state = StubState(task_id)
    server = ThreadingHTTPServer(("127.0.0.1", 0), StubHandler)
    server.stub_state = state  # type: ignore[attr-defined]
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    host, port = server.server_address[:2]
    return server, state, f"http://{host}:{port}/v1"


def write_config(path: Path, base_url: str) -> None:
    path.write_text(
        "[providers.openai]\n"
        "default = true\n"
        f'base_url = "{base_url}"\n'
        f'model = "{DEFAULT_MODEL}"\n'
        'api_key = "stub"\n'
        "\n[provider_runtime]\n"
        "timeout_secs = 30\n"
    )


def wait_for_socket(path: Path, timeout: float = 20.0) -> None:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if path.exists():
            try:
                s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
                try:
                    s.connect(str(path))
                    return
                finally:
                    s.close()
            except OSError:
                pass
        time.sleep(0.05)
    raise RuntimeError(f"daemon socket did not become ready: {path}")


def copy_tree(source: Path, target: Path) -> None:
    if not source.is_dir():
        return
    for item in source.rglob("*"):
        dest = target / item.relative_to(source)
        if item.is_dir():
            dest.mkdir(parents=True, exist_ok=True)
        else:
            dest.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(item, dest)


def git_init(repo: Path) -> None:
    def run(*args: str) -> None:
        subprocess.run(["git", *args], cwd=repo, check=True, capture_output=True)

    run("init", "-q")
    run("config", "user.email", "eval@eix.local")
    run("config", "user.name", "eix eval")
    run("add", "-A")
    run("commit", "-qm", "seed", "--allow-empty")


def latest_session(db: Path, cwd: Path, name: str | None = None) -> dict | None:
    """Return the newest session for ``cwd``, preferring an exact name match.

    A fresh daemon may create its own coordinator session in the same cwd,
    after ours; matching the task name keeps the task session in hand.
    """
    for _ in range(50):
        if db.exists():
            try:
                conn = sqlite3.connect(f"file:{db}?mode=ro", uri=True)
                try:
                    row = conn.execute(
                        "SELECT id, name, status, mode, model FROM sessions "
                        "WHERE cwd = ? ORDER BY created_at DESC LIMIT 1",
                        (str(cwd),),
                    ).fetchone()
                    if name is not None:
                        named = conn.execute(
                            "SELECT id, name, status, mode, model FROM sessions "
                            "WHERE cwd = ? AND name = ? ORDER BY created_at DESC LIMIT 1",
                            (str(cwd), name),
                        ).fetchone()
                        if named:
                            row = named
                finally:
                    conn.close()
                if row:
                    return dict(zip(("id", "name", "status", "mode", "model"), row))
            except sqlite3.Error:
                pass
        time.sleep(0.05)
    return None


def read_events(db: Path, session_id: str) -> list[dict]:
    conn = sqlite3.connect(f"file:{db}?mode=ro", uri=True)
    try:
        rows = conn.execute(
            "SELECT seq, kind, payload FROM events WHERE session_id = ? ORDER BY seq",
            (session_id,),
        ).fetchall()
    finally:
        conn.close()
    events = []
    for seq, kind, payload in rows:
        try:
            data = json.loads(payload)
        except json.JSONDecodeError:
            data = {}
        events.append({"seq": seq, "kind": kind, "payload": data})
    return events


def final_assistant_text(events: list[dict]) -> str:
    for event in reversed(events):
        if event["kind"] != "assistant_message":
            continue
        text = (event["payload"].get("text") or "").strip()
        if text:
            return text
    return ""


def git_files(repo: Path) -> list[str]:
    status = subprocess.run(
        ["git", "status", "--porcelain"], cwd=repo, capture_output=True, text=True
    )
    return [line[3:] for line in status.stdout.splitlines() if line.strip()]


def evaluate_checks(meta: dict, repo: Path, files: list[str], text: str) -> list[dict]:
    """Run the subset of structural checks the offline tasks use."""
    results = []
    for check in meta.get("checks") or []:
        kind = check.get("kind", "")
        axis = check.get("axis", "correctness")
        ok = False
        detail = ""
        if kind == "files_unchanged":
            changed = [
                f for f in files if f != "Cargo.lock" and not f.startswith("target/")
            ]
            ok = not changed
            detail = ", ".join(changed)
        elif kind == "path_unchanged":
            path = check.get("path", "")
            ok = path not in files
            detail = f"changed: {path}" if not ok else ""
        elif kind == "text_all":
            missing = [
                n for n in check.get("needles", []) if n.lower() not in text.lower()
            ]
            ok = not missing
            detail = "missing: " + ", ".join(missing) if missing else ""
        elif kind == "text_any_of":
            ok = any(n.lower() in text.lower() for n in check.get("needles", []))
            detail = "" if ok else "none matched"
        elif kind == "source_contains":
            path = repo / check.get("path", "")
            source = path.read_text(errors="replace") if path.is_file() else ""
            missing = [n for n in check.get("needles", []) if n not in source]
            ok = not missing
            detail = "missing: " + ", ".join(missing) if missing else ""
        else:
            detail = f"unsupported check: {kind}"
        results.append({"kind": kind, "axis": axis, "ok": ok, "detail": detail})
    return results


def run_cmd(cmd: list[str], cwd: Path, env: dict, timeout: float) -> dict:
    try:
        proc = subprocess.run(
            cmd,
            cwd=cwd,
            env=env,
            capture_output=True,
            text=True,
            timeout=timeout,
        )
        return {"exit": proc.returncode, "stdout": proc.stdout, "stderr": proc.stderr}
    except subprocess.TimeoutExpired as exc:
        return {
            "exit": 124,
            "stdout": (exc.stdout or "") if isinstance(exc.stdout, str) else "",
            "stderr": "timeout",
        }


def run_task(task_id: str, args: argparse.Namespace, bin_dir: Path) -> dict:
    task_dir = TASKS_DIR / task_id
    meta = json.loads((task_dir / "task.json").read_text())
    started = time.monotonic()
    result = {"task": task_id, "passed": False, "duration_s": 0.0, "checks": []}
    root = Path(args.workdir) / f"{task_id}-{os.getpid()}"
    shutil.rmtree(root, ignore_errors=True)
    repo = root / "repo"
    data_dir = root / "data"
    repo.mkdir(parents=True)
    copy_tree(task_dir / "template", repo)
    git_init(repo)
    config_path = root / "config.toml"
    config_dir = root / "cfg"
    config_dir.mkdir(parents=True, exist_ok=True)
    socket_path = root / "eix.sock"

    server, state, base_url = start_stub(task_id)
    write_config(config_path, base_url)

    env = os.environ.copy()
    env.update(
        {
            "EIX_SOCKET": str(socket_path),
            "EIX_DATA_DIR": str(data_dir),
            "EIX_CONFIG": str(config_path),
            "EIX_CONFIG_DIR": str(config_dir),
            "NO_COLOR": "1",
            "TERM": "dumb",
            "CARGO_NET_OFFLINE": "1",
        }
    )

    daemon_log = open(root / "eixd.log", "w")
    daemon = subprocess.Popen(
        [
            str(bin_dir / "eixd"),
            "--socket",
            str(socket_path),
            "--data-dir",
            str(data_dir),
            "--config",
            str(config_path),
        ],
        cwd=repo,
        env=env,
        stdout=daemon_log,
        stderr=subprocess.STDOUT,
        start_new_session=True,
    )
    injected: list[Path] = []
    try:
        wait_for_socket(socket_path, timeout=args.daemon_timeout)
        created = run_cmd(
            [
                str(bin_dir / "eix"),
                "new",
                "--shared",
                "--mode",
                "full",
                "--cwd",
                str(repo),
                "--name",
                task_id,
            ],
            repo,
            env,
            60,
        )
        if created["exit"] != 0:
            result["error"] = f"eix new failed: {created['stderr'][-500:]}"
            return result
        session = latest_session(data_dir / "eix.sqlite3", repo, task_id)
        if not session:
            result["error"] = "session was not persisted"
            return result
        sent = run_cmd(
            [str(bin_dir / "eix"), "send", "--session", session["id"], meta["prompt"]],
            repo,
            env,
            args.timeout,
        )
        if sent["exit"] != 0:
            result["error"] = f"eix send failed: {sent['stderr'][-500:]}"
            return result
        events = read_events(data_dir / "eix.sqlite3", session["id"])
        text = final_assistant_text(events)
        files = git_files(repo)
        result["checks"] = evaluate_checks(meta, repo, files, text)

        if (task_dir / "hidden").is_dir():
            hidden_root = task_dir / "hidden"
            injected = [
                repo / item.relative_to(hidden_root)
                for item in hidden_root.rglob("*")
                if item.is_file()
            ]
            copy_tree(hidden_root, repo)
        verify = meta.get("verify")
        verify_ok = True
        if verify:
            out = run_cmd(verify, repo, env, args.verify_timeout)
            result["verify_exit"] = out["exit"]
            verify_ok = out["exit"] == 0
            if not verify_ok:
                result["error"] = (out["stdout"] + out["stderr"])[-500:]
        gating = [c for c in result["checks"] if c["axis"] == "correctness"]
        result["passed"] = verify_ok and all(c["ok"] for c in gating)
        result["stub_requests"] = len(state.requests)
        return result
    except Exception as exc:
        result["error"] = f"{type(exc).__name__}: {exc}"
        return result
    finally:
        result["duration_s"] = round(time.monotonic() - started, 3)
        server.shutdown()
        server.server_close()
        for path in injected:
            try:
                path.unlink()
            except OSError:
                pass
        daemon.terminate()
        try:
            daemon.wait(timeout=8)
        except subprocess.TimeoutExpired:
            daemon.kill()
        daemon_log.close()
        if result.get("error") and (root / "eixd.log").exists():
            tail = (root / "eixd.log").read_text(errors="replace")[-600:]
            result["error"] += f" | daemon log: {tail}"
        if not args.keep_workdir:
            shutil.rmtree(root, ignore_errors=True)


def find_bin_dir(explicit: str | None) -> Path:
    if explicit:
        return Path(explicit).expanduser()
    for candidate in (ROOT / "target" / "local", ROOT / "target" / "debug"):
        if (candidate / "eix").exists() and (candidate / "eixd").exists():
            return candidate
    return ROOT / "target" / "local"


def exit_code(results: list[dict]) -> int:
    return 0 if results and all(r["passed"] for r in results) else 1


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--tasks",
        default=",".join(DEFAULT_TASKS),
        help="comma-separated task ids (default: %(default)s)",
    )
    parser.add_argument("--bin-dir", default=None)
    parser.add_argument("--workdir", default="/tmp/eix-offline-eval")
    parser.add_argument("--keep-workdir", action="store_true")
    parser.add_argument("--timeout", type=float, default=120.0)
    parser.add_argument("--verify-timeout", type=float, default=180.0)
    parser.add_argument("--daemon-timeout", type=float, default=20.0)
    parser.add_argument("--json", action="store_true")
    args = parser.parse_args(argv)

    bin_dir = find_bin_dir(args.bin_dir)
    if not (bin_dir / "eix").exists() or not (bin_dir / "eixd").exists():
        print(
            f"missing eix/eixd binaries in {bin_dir}; build with "
            "`cargo build --offline --profile local` first",
            file=sys.stderr,
        )
        return 2
    Path(args.workdir).mkdir(parents=True, exist_ok=True)
    task_ids = [t.strip() for t in args.tasks.split(",") if t.strip()]
    missing = [t for t in task_ids if not (TASKS_DIR / t / "task.json").is_file()]
    if missing:
        print(f"unknown task(s): {', '.join(missing)}", file=sys.stderr)
        return 2

    results = []
    for task_id in task_ids:
        res = run_task(task_id, args, bin_dir)
        results.append(res)
        if not args.json:
            status = "PASS" if res["passed"] else "FAIL"
            print(f"{status}  {task_id}  {res['duration_s']:.2f}s")
            if not res["passed"]:
                for check in res["checks"]:
                    if not check["ok"]:
                        print(f"      check {check['kind']}: {check['detail']}")
                if res.get("error"):
                    print(f"      error: {res['error'][:400]}")
    if args.json:
        print(json.dumps(results, indent=2, ensure_ascii=False))
    else:
        passed = sum(1 for r in results if r["passed"])
        print(f"\n{passed}/{len(results)} tasks passed")
    return exit_code(results)


if __name__ == "__main__":
    sys.exit(main())
