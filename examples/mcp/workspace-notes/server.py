#!/usr/bin/env python3
"""A complete stdio MCP server for eix, using only the Python standard library.

Transport: MCP over newline-delimited JSON-RPC 2.0 on stdin/stdout, matching
``[mcp.servers.*] command = "python3"``. The server answers:

* ``initialize`` / ``notifications/initialized`` / ``ping``
* ``tools/list`` / ``tools/call`` — ``search_notes`` (read-only) and
  ``add_note`` (writes the JSON store)
* ``resources/list`` / ``resources/read`` — every note as ``notes://<id>``
* ``prompts/list`` / ``prompts/get`` — ``summarize`` with ``count``

Notes live in ``$NOTES_FILE`` (default ``./notes.json``), so the example never
touches a path outside the directory you deploy it to.
"""

import json
import os
import sys
import time
import uuid

PROTOCOL_VERSION = "2025-06-18"
SERVER_INFO = {"name": "workspace-notes", "version": "1.0.0"}
MAX_NOTES = 500


def store_path():
    return os.path.abspath(os.environ.get("NOTES_FILE") or "notes.json")


def load_notes():
    path = store_path()
    try:
        with open(path, "r", encoding="utf-8") as handle:
            data = json.load(handle)
    except FileNotFoundError:
        return []
    except (OSError, json.JSONDecodeError) as exc:
        print(f"workspace-notes: cannot read {path}: {exc}", file=sys.stderr)
        return []
    return [note for note in data if isinstance(note, dict) and note.get("id")]


def save_notes(notes):
    path = store_path()
    directory = os.path.dirname(path)
    if directory:
        os.makedirs(directory, exist_ok=True)
    temp = f"{path}.tmp"
    with open(temp, "w", encoding="utf-8") as handle:
        json.dump(notes[-MAX_NOTES:], handle, indent=2, sort_keys=True)
        handle.write("\n")
    os.replace(temp, path)


def text(value):
    return {"type": "text", "text": value}


def result(value):
    return {"content": [text(value)]}


def error_result(message):
    return {"content": [text(message)], "isError": True}


def tool_search(arguments):
    query = str(arguments.get("query", "")).strip().lower()
    limit = arguments.get("limit")
    limit = limit if isinstance(limit, int) and 0 < limit <= 50 else 10
    notes = load_notes()
    if query:
        notes = [
            note
            for note in notes
            if query in str(note.get("title", "")).lower()
            or query in str(note.get("text", "")).lower()
        ]
    notes = notes[-limit:][::-1]
    if not notes:
        return result(f"no notes match {query!r}" if query else "no notes yet")
    lines = [f"{len(notes)} note(s):"]
    for note in notes:
        lines.append(
            f"[{note['id']}] {note.get('title', '(untitled)')}\n{note.get('text', '')}"
        )
    return result("\n\n".join(lines))


def tool_add(arguments):
    title = str(arguments.get("title", "")).strip()
    body = str(arguments.get("text", "")).strip()
    if not title:
        return error_result("title is required")
    if not body:
        return error_result("text is required")
    notes = load_notes()
    note = {
        "id": uuid.uuid4().hex[:12],
        "title": title,
        "text": body,
        "created": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
    }
    notes.append(note)
    save_notes(notes)
    return result(f"added note {note['id']} ({len(notes)} total)")


TOOLS = [
    {
        "name": "search_notes",
        "description": "Search saved notes by title or body. Read-only.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "query": {"type": "string", "description": "Substring to look for."},
                "limit": {"type": "integer", "minimum": 1, "maximum": 50},
            },
        },
        "annotations": {
            "readOnlyHint": True,
            "idempotentHint": True,
            "openWorldHint": False,
        },
    },
    {
        "name": "add_note",
        "description": "Append one note to the local JSON store.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "title": {"type": "string"},
                "text": {"type": "string"},
            },
            "required": ["title", "text"],
        },
        # Not idempotent: calling twice creates two notes. eix never retries it
        # automatically, and the model should verify before repeating a call
        # whose result it did not see.
        "annotations": {
            "readOnlyHint": False,
            "idempotentHint": False,
            "destructiveHint": False,
            "openWorldHint": False,
        },
    },
]


def handle(method, params):
    if method == "initialize":
        return {
            "protocolVersion": PROTOCOL_VERSION,
            "capabilities": {
                "tools": {"listChanged": False},
                "resources": {},
                "prompts": {},
            },
            "serverInfo": SERVER_INFO,
        }
    if method == "ping":
        return {}
    if method == "tools/list":
        return {"tools": TOOLS}
    if method == "tools/call":
        name = params.get("name")
        arguments = params.get("arguments") or {}
        if name == "search_notes":
            return tool_search(arguments)
        if name == "add_note":
            return tool_add(arguments)
        return error_result(f"unknown tool {name!r}")
    if method == "resources/list":
        return {
            "resources": [
                {
                    "uri": f"notes://{note['id']}",
                    "name": note.get("title", note["id"]),
                    "mimeType": "text/plain",
                }
                for note in load_notes()
            ]
        }
    if method == "resources/read":
        uri = str(params.get("uri", ""))
        note_id = uri.removeprefix("notes://")
        for note in load_notes():
            if note["id"] == note_id:
                body = f"{note.get('title', '')}\n\n{note.get('text', '')}"
                return {
                    "contents": [{"uri": uri, "mimeType": "text/plain", "text": body}]
                }
        raise ValueError(f"unknown resource {uri!r}")
    if method == "prompts/list":
        return {
            "prompts": [
                {
                    "name": "summarize",
                    "description": "Summarize the most recent notes.",
                    "arguments": [{"name": "count", "required": False}],
                }
            ]
        }
    if method == "prompts/get":
        if params.get("name") != "summarize":
            raise ValueError(f"unknown prompt {params.get('name')!r}")
        count = str((params.get("arguments") or {}).get("count", "5"))
        notes = load_notes()[-int(count) :] if count.isdigit() else load_notes()[-5:]
        body = "\n\n".join(
            f"- {note.get('title')}: {note.get('text')}" for note in notes
        )
        return {
            "description": f"last {len(notes)} note(s)",
            "messages": [
                {
                    "role": "user",
                    "content": {
                        "type": "text",
                        "text": f"Summarize these notes:\n{body}",
                    },
                }
            ],
        }
    raise LookupError(method)


def main():
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        try:
            message = json.loads(line)
        except json.JSONDecodeError:
            print(f"workspace-notes: invalid JSON: {line!r}", file=sys.stderr)
            continue
        method = message.get("method")
        request_id = message.get("id")
        if method is None:
            continue
        if request_id is None:
            # notifications/initialized and friends need no reply.
            continue
        try:
            answer = {
                "jsonrpc": "2.0",
                "id": request_id,
                "result": handle(method, message.get("params") or {}),
            }
        except LookupError:
            answer = {
                "jsonrpc": "2.0",
                "id": request_id,
                "error": {"code": -32601, "message": f"unknown method {method!r}"},
            }
        except ValueError as exc:
            answer = {
                "jsonrpc": "2.0",
                "id": request_id,
                "error": {"code": -32602, "message": str(exc)},
            }
        except Exception as exc:  # keep the server alive after one bad call
            answer = {
                "jsonrpc": "2.0",
                "id": request_id,
                "error": {"code": -32603, "message": str(exc)},
            }
        sys.stdout.write(json.dumps(answer, separators=(",", ":")) + "\n")
        sys.stdout.flush()


if __name__ == "__main__":
    main()
