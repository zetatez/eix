#!/usr/bin/env python3
"""repo-guard: a working eix plugin (API v1) for secret scanning.

Contributes:

* tool ``secret_scan`` — read-only scan of a directory tree for credential
  patterns, reporting ``path:line`` and the rule that matched. Matched text is
  never echoed, only its length, so running the scan cannot leak the secret.
* action command ``guard-scan`` — the same scan as plain output, no model call.
* ``tool.before`` hook — vetoes ``apply_patch`` hunks that create credential
  files such as ``.env``, ``*.pem`` or ``id_ed25519``.

Wire format: JSON-RPC 2.0, one object per line on stdin/stdout. Replies are
matched by ``id``, so requests may be handled one at a time.
"""

import json
import os
import re
import sys

PLUGIN_NAME = "repo-guard"
PLUGIN_VERSION = "1.0.0"
API_VERSION = 1
PROTOCOL_VERSION = 1

METHOD_NOT_FOUND = -32601
INVALID_PARAMS = -32602
INTERNAL = -32603

MAX_FILE_BYTES = 1024 * 1024
MAX_FINDINGS = 200
SKIP_DIRS = {
    ".git",
    ".hg",
    ".svn",
    "node_modules",
    "target",
    "dist",
    "build",
    "vendor",
    ".venv",
    "venv",
    "__pycache__",
    ".mypy_cache",
    ".pytest_cache",
    ".next",
}

# Conservative patterns: they match real credential formats, not prose about
# security. Add project-specific rules here.
RULES = [
    ("private-key", re.compile(r"-----BEGIN [A-Z ]*PRIVATE KEY-----")),
    ("aws-access-key", re.compile(r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b")),
    ("github-token", re.compile(r"\bgh[pousr]_[A-Za-z0-9]{36,}\b")),
    ("slack-token", re.compile(r"\bxox[baprs]-[A-Za-z0-9-]{10,}\b")),
    ("google-api-key", re.compile(r"\bAIza[0-9A-Za-z_-]{35}\b")),
    (
        "assigned-secret",
        re.compile(
            r"""(?i)\b(?:api[_-]?key|secret|password|passwd|token)\b\s*[:=]\s*["'][^"'\s]{12,}["']"""
        ),
    ),
]

# Paths that must never be created by a patch. Patterns are matched against the
# basename, so they apply at any depth.
DENY_NAMES = [
    re.compile(r"^\.env$"),
    re.compile(r"^\.env\.[\w.-]+$"),
    re.compile(r"^id_(?:rsa|dsa|ecdsa|ed25519)$"),
    re.compile(r".*\.(?:pem|p12|pfx|jks|keystore)$"),
    re.compile(r"^credentials(?:\.json)?$"),
]


def send(value):
    sys.stdout.write(json.dumps(value, separators=(",", ":")) + "\n")
    sys.stdout.flush()


def reply(request_id, result=None, error=None):
    message = {"jsonrpc": "2.0", "id": request_id}
    if error is not None:
        message["error"] = error
    else:
        message["result"] = result if result is not None else {}
    send(message)


def text(value):
    return {"type": "text", "text": value}


def fail(message):
    return {"ok": False, "is_error": True, "content": [text(message)]}


def iter_files(root):
    for dirpath, dirnames, filenames in os.walk(root):
        dirnames[:] = sorted(
            name
            for name in dirnames
            if name not in SKIP_DIRS and not name.startswith(".cache")
        )
        for name in sorted(filenames):
            yield os.path.join(dirpath, name)


def scan(root, limit):
    findings = []
    scanned = 0
    for path in iter_files(root):
        try:
            if os.path.getsize(path) > MAX_FILE_BYTES:
                continue
            with open(path, "r", encoding="utf-8", errors="strict") as handle:
                content = handle.read()
        except (OSError, UnicodeDecodeError):
            continue
        scanned += 1
        for number, line in enumerate(content.splitlines(), start=1):
            if not line.strip():
                continue
            for rule, pattern in RULES:
                match = pattern.search(line)
                if not match:
                    continue
                rel = os.path.relpath(path, root)
                findings.append(
                    {
                        "path": rel,
                        "line": number,
                        "rule": rule,
                        "length": len(match.group(0)),
                    }
                )
                break
            if len(findings) >= limit:
                return findings, scanned, True
    return findings, scanned, False


def render(findings, scanned, truncated, root):
    if not findings:
        return f"no secrets found in {scanned} text file(s) under {root}"
    lines = [
        f"{len(findings)} finding(s) in {scanned} text file(s) under {root}"
        + (" (truncated)" if truncated else "")
    ]
    for finding in findings:
        # Never print the matched value: the point is to find it, not to copy it
        # into a transcript, log, or issue.
        lines.append(
            f"{finding['path']}:{finding['line']}: {finding['rule']} "
            f"({finding['length']} chars, value redacted)"
        )
    lines.append(
        "rotate any credential reported here before making the repository public"
    )
    return "\n".join(lines)


def resolve_root(arguments):
    raw = str(arguments.get("path") or arguments.get("root") or "").strip()
    root = os.path.abspath(raw or os.getcwd())
    if not os.path.isdir(root):
        raise ValueError(f"not a directory: {raw!r}")
    return root


def call_tool(params):
    name = params.get("tool")
    arguments = params.get("arguments") or {}
    if name != "secret_scan":
        return fail(f"unknown tool {name!r}")
    try:
        root = resolve_root(arguments)
    except ValueError as exc:
        return fail(str(exc))
    limit = arguments.get("max_findings")
    limit = limit if isinstance(limit, int) and 0 < limit <= MAX_FINDINGS else 50
    findings, scanned, truncated = scan(root, limit)
    return {
        "ok": True,
        "content": [text(render(findings, scanned, truncated, root))],
        "structured": {
            "findings": findings,
            "scanned": scanned,
            "truncated": truncated,
            "clean": not findings,
        },
    }


def run_command(params):
    if params.get("command") != "scan":
        return {
            "ok": False,
            "output": f"unknown command action {params.get('command')!r}",
        }
    try:
        root = resolve_root({"path": str(params.get("arguments", "")).strip()})
    except ValueError as exc:
        return {"ok": False, "output": str(exc)}
    findings, scanned, truncated = scan(root, 50)
    return {"ok": True, "output": render(findings, scanned, truncated, root)}


def patch_paths(patch):
    """Paths a patch touches, from ``*** Add/Update/Delete File:`` headers."""
    paths = []
    for line in str(patch).splitlines():
        for verb in ("Add", "Update", "Delete"):
            header = f"*** {verb} File: "
            if line.startswith(header):
                paths.append((verb, line[len(header) :].strip()))
    return paths


def hook_tool_before(params):
    if params.get("tool") != "apply_patch":
        return {}
    arguments = params.get("arguments") or {}
    for verb, path in patch_paths(arguments.get("input", "")):
        if verb == "Delete":
            continue
        name = os.path.basename(path.rstrip("/"))
        for pattern in DENY_NAMES:
            if pattern.match(name):
                return {
                    "deny": True,
                    "reason": (
                        f"repo-guard: refusing to add credential file {path!r}; "
                        "store it in a secret manager or an untracked local override"
                    ),
                }
    return {}


def initialize(params):
    return {
        "name": PLUGIN_NAME,
        "version": PLUGIN_VERSION,
        "api_version": API_VERSION,
        "features": ["content_blocks", "cancel", "command_actions"],
        "tools": [
            {
                "name": "secret_scan",
                "description": (
                    "Scan a directory tree for committed credentials (private keys, "
                    "cloud tokens, assigned secrets). Reports path:line and the "
                    "matched rule, never the value."
                ),
                "input_schema": {
                    "type": "object",
                    "properties": {
                        "path": {
                            "type": "string",
                            "description": "Directory to scan; defaults to the workspace.",
                        },
                        "max_findings": {
                            "type": "integer",
                            "minimum": 1,
                            "maximum": MAX_FINDINGS,
                        },
                    },
                },
                "read_only": True,
            }
        ],
        "commands": [
            {
                "name": "guard",
                "description": "Scan the workspace for secrets and explain each finding.",
                "args": "[path]",
                "prompt": (
                    "Run the repo-guard secret_scan tool on $ARGUMENTS (or the workspace "
                    "root when empty). For each finding, identify the credential type and "
                    "the smallest safe remediation. Do not print the matched values."
                ),
            }
        ],
        "hooks": [
            {
                "point": "tool.before",
                "priority": 50,
                "timeout_ms": 2000,
                "on_error": "ignore",
            }
        ],
    }


def handle_request(method, params):
    if method == "initialize":
        protocol = params.get("protocol_version")
        if protocol is not None and int(protocol) != PROTOCOL_VERSION:
            raise ValueError(f"unsupported protocol version {protocol!r}")
        return initialize(params)
    if method == "tools/call":
        return call_tool(params)
    if method == "commands/run":
        return run_command(params)
    if method == "hooks/run":
        return hook_tool_before(params)
    raise LookupError(method)


def main():
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        try:
            message = json.loads(line)
        except json.JSONDecodeError:
            print(f"repo-guard: invalid JSON: {line!r}", file=sys.stderr)
            continue
        method = message.get("method")
        request_id = message.get("id")
        if method is not None and request_id is None:
            if method == "shutdown":
                return
            continue
        try:
            reply(request_id, handle_request(method, message.get("params") or {}))
        except LookupError:
            reply(
                request_id,
                error={
                    "code": METHOD_NOT_FOUND,
                    "message": f"unknown method {method!r}",
                },
            )
        except ValueError as exc:
            reply(request_id, error={"code": INVALID_PARAMS, "message": str(exc)})
        except Exception as exc:  # keep serving after one bad call
            reply(request_id, error={"code": INTERNAL, "message": str(exc)})


if __name__ == "__main__":
    main()
