#!/usr/bin/env python3
"""Verify that reference solutions turn failing tasks into passing ones.

For every task under `tasks/` that ships a `solution/` directory:

1. copy `template/` into a temporary directory;
2. run the task's visible `verify` command and require it to fail;
3. apply the solution (`solution/apply.sh`, or a `*.patch` / `patch` file);
4. copy `hidden/` in (same layout as run_eval.py) and run the tests online-free
   with `cargo test --offline`, requiring exit 0.

Tasks without a solution are reported as `uncovered` and are not failures.
Exit status is 0 only when every checked covered task fails before and passes
after the solution.

    python3 evals/agent/verify_references.py --tasks fix_pagination,math_isqrt
    python3 evals/agent/verify_references.py --limit 3
"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import subprocess
import sys
import tempfile
from dataclasses import dataclass
from pathlib import Path

TASKS_DIR = Path(__file__).resolve().parent / "tasks"
VERIFY_TIMEOUT = 180.0


@dataclass
class Task:
    name: str
    path: Path
    solution: Path | None


def solution_kind(solution_dir: Path | None) -> str | None:
    """Return the kind of solution bundled in a task, or None when absent."""
    if solution_dir is None or not solution_dir.is_dir():
        return None
    if (solution_dir / "apply.sh").is_file():
        return "apply.sh"
    if (solution_dir / "patch").is_file():
        return "patch"
    patches = sorted(solution_dir.glob("*.patch"))
    return patches[0].name if patches else None


def discover_tasks(tasks_dir: Path = TASKS_DIR) -> list[Task]:
    """Return every task directory that has a task.json, sorted by name."""
    tasks = []
    for path in sorted(tasks_dir.iterdir()):
        if not path.is_dir() or not (path / "task.json").is_file():
            continue
        solution = path / "solution"
        if solution_kind(solution) is None:
            solution = None
        tasks.append(Task(name=path.name, path=path, solution=solution))
    return tasks


def parse_task_names(values: list[str] | None) -> list[str]:
    """Flatten repeated/comma-separated --tasks values into task names."""
    names: list[str] = []
    for value in values or []:
        for item in value.split(","):
            item = item.strip()
            if item:
                names.append(item)
    return names


def select_tasks(
    tasks: list[Task], names: list[str] | None = None, limit: int | None = None
) -> list[Task]:
    """Filter tasks by --tasks names, then cap the result with --limit."""
    selected = tasks
    if names:
        wanted = set(names)
        selected = [task for task in tasks if task.name in wanted]
    if limit is not None:
        selected = selected[: max(0, limit)]
    return selected


def coverage_summary(tasks: list[Task]) -> dict:
    """Coverage over the whole suite: covered / total, uncovered is not failure."""
    total = len(tasks)
    covered = sum(1 for task in tasks if task.solution is not None)
    uncovered = total - covered
    percent = round(covered * 100.0 / total, 1) if total else 0.0
    return {
        "total": total,
        "covered": covered,
        "uncovered": uncovered,
        "percent": percent,
        "text": f"{covered}/{total}",
    }


def offline_cmd(cmd: list[str]) -> list[str]:
    """Run cargo offline: insert --offline right after `cargo test`."""
    if cmd and cmd[0] == "cargo" and "--offline" not in cmd:
        return [cmd[0], *cmd[1:2], "--offline", *cmd[2:]]
    return list(cmd)


def copy_tree(source: Path, target: Path) -> None:
    """Copy a tree preserving relative layout (same as run_eval.copy_tree)."""
    for item in source.rglob("*"):
        rel = item.relative_to(source)
        dest = target / rel
        if item.is_dir():
            dest.mkdir(parents=True, exist_ok=True)
        else:
            dest.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(item, dest)


def inject_hidden(task_dir: Path, repo: Path) -> int:
    """Copy hidden/ into repo the way run_eval.py does; return file count."""
    hidden_root = task_dir / "hidden"
    if not hidden_root.is_dir():
        return 0
    files = [item for item in hidden_root.rglob("*") if item.is_file()]
    copy_tree(hidden_root, repo)
    return len(files)


def apply_solution(solution_dir: Path, repo: Path) -> None:
    """Run apply.sh from repo root, or apply the bundled patch."""
    apply_sh = solution_dir / "apply.sh"
    if apply_sh.is_file():
        proc = subprocess.run(
            ["sh", str(apply_sh)], cwd=repo, capture_output=True, text=True, timeout=60
        )
        if proc.returncode != 0:
            raise RuntimeError(f"apply.sh failed: {proc.stderr or proc.stdout}")
        return
    patch_file = solution_dir / "patch"
    if not patch_file.is_file():
        patches = sorted(solution_dir.glob("*.patch"))
        if not patches:
            raise RuntimeError(f"no apply.sh or patch in {solution_dir}")
        patch_file = patches[0]
    if shutil.which("patch"):
        cmd = ["patch", "-p1", "-i", str(patch_file)]
    else:
        cmd = ["git", "apply", str(patch_file)]
    proc = subprocess.run(cmd, cwd=repo, capture_output=True, text=True, timeout=60)
    if proc.returncode != 0:
        raise RuntimeError(f"patch failed: {proc.stderr or proc.stdout}")


def run_cmd(cmd: list[str], cwd: Path, env: dict[str, str]) -> tuple[int, str]:
    try:
        proc = subprocess.run(
            cmd,
            cwd=cwd,
            env=env,
            capture_output=True,
            text=True,
            timeout=VERIFY_TIMEOUT,
        )
        return proc.returncode, (proc.stdout + proc.stderr)[-4000:]
    except subprocess.TimeoutExpired as exc:
        raw_stdout = exc.stdout or ""
        raw_stderr = exc.stderr or ""
        if isinstance(raw_stdout, bytes):
            raw_stdout = raw_stdout.decode("utf-8", "replace")
        if isinstance(raw_stderr, bytes):
            raw_stderr = raw_stderr.decode("utf-8", "replace")
        out = raw_stdout + raw_stderr
        return 124, f"timeout: {out[-2000:]}"


def check_task(task: Task, work_root: Path) -> dict:
    """Copy template, expect visible failure, apply solution, expect hidden pass."""
    if task.solution is None:
        return {
            "task": task.name,
            "covered": False,
            "status": "uncovered",
            "before_exit": None,
            "after_exit": None,
            "ok": True,
            "detail": "",
        }
    meta = json.loads((task.path / "task.json").read_text())
    repo = work_root / task.name / "repo"
    repo.mkdir(parents=True)
    copy_tree(task.path / "template", repo)
    env = os.environ.copy()
    env["CARGO_TARGET_DIR"] = str(work_root / task.name / "target")
    env["CARGO_NET_OFFLINE"] = "true"

    verify_cmd = offline_cmd(meta.get("verify") or ["cargo", "test", "--quiet"])
    before_exit, before_out = run_cmd(verify_cmd, repo, env)

    result: dict = {
        "task": task.name,
        "covered": True,
        "status": "failed",
        "before_exit": before_exit,
        "after_exit": None,
        "ok": False,
        "detail": "",
    }
    if before_exit == 0:
        result.update(
            status="failed",
            ok=False,
            detail="visible tests passed before applying the solution",
        )
        return result

    try:
        apply_solution(task.solution, repo)
    except Exception as exc:
        result.update(status="failed", ok=False, detail=str(exc))
        return result

    if inject_hidden(task.path, repo) == 0:
        result.update(status="failed", ok=False, detail="no hidden tests found")
        return result

    hidden_cmd = offline_cmd(
        meta.get("verify") or ["cargo", "test", "--offline", "--quiet"]
    )
    after_exit, after_out = run_cmd(hidden_cmd, repo, env)
    if after_exit != 0:
        result.update(
            status="failed",
            after_exit=after_exit,
            ok=False,
            detail=after_out[-500:],
        )
        return result

    result.update(
        status="passed",
        after_exit=after_exit,
        ok=True,
        detail=f"before exit {before_exit}, after exit {after_exit}",
    )
    return result


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser()
    parser.add_argument(
        "--tasks",
        action="append",
        default=[],
        help="comma-separated or repeated task ids (default: all)",
    )
    parser.add_argument(
        "--limit",
        type=int,
        default=None,
        help="check at most this many tasks after filtering",
    )
    parser.add_argument(
        "--tasks-dir",
        default=str(TASKS_DIR),
        help="task directory (default: evals/agent/tasks)",
    )
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    tasks_dir = Path(args.tasks_dir)
    if not tasks_dir.is_dir():
        print(f"tasks directory not found: {tasks_dir}", file=sys.stderr)
        return 2
    all_tasks = discover_tasks(tasks_dir)
    names = parse_task_names(args.tasks)
    if names:
        known = {task.name for task in all_tasks}
        missing = [name for name in names if name not in known]
        if missing:
            print(f"unknown tasks: {', '.join(missing)}", file=sys.stderr)
            return 2
    selected = select_tasks(all_tasks, names, args.limit)

    coverage = coverage_summary(all_tasks)
    results = []
    with tempfile.TemporaryDirectory(prefix="eix-ref-") as tmp:
        for task in selected:
            result = check_task(task, Path(tmp))
            results.append(result)
            if result["status"] == "uncovered":
                print(f"{task.name}: uncovered")
                continue
            label = "PASS" if result["ok"] else "FAIL"
            print(
                f"{task.name}: {label} (before exit {result['before_exit']}, "
                f"after exit {result['after_exit']})"
            )
            if not result["ok"] and result["detail"]:
                print(f"  {result['detail']}")

    checked = [r for r in results if r["covered"]]
    failed = [r for r in checked if not r["ok"]]
    print(
        f"checked covered: {len(checked)}, passed: {len(checked) - len(failed)}, "
        f"failed: {len(failed)}"
    )
    print(f"coverage: {coverage['text']} (uncovered {coverage['uncovered']})")
    return 0 if not failed else 1


if __name__ == "__main__":
    raise SystemExit(main())
