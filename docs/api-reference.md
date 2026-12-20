# API reference

Everything a client can call on an `eixd` daemon: the four transports, how a request is
authenticated, how errors are reported, and every RPC method with its parameter and result shape.

The authoritative types live in `crates/eix-core/src/protocol.rs`. This page mirrors them; when the
two disagree the code wins. `GET /api/v1/methods` serves the same inventory at runtime, including a
ready-to-send example body per method.

## Contents

- [Transports](#transports)
- [Authentication and scopes](#authentication-and-scopes)
- [Framing](#framing)
- [Errors](#errors)
- [HTTP endpoints](#http-endpoints)
- [REST facade (`/api/v1`)](#rest-facade-apiv1)
- [Discovery](#discovery)
- [Method reference](#method-reference)
- [Notifications](#notifications)
- [Data model](#data-model)
- [Limits](#limits)

## Transports

One request/response protocol, four ways to reach it.

| Transport | Address | Framing | Auth |
| --- | --- | --- | --- |
| Unix socket | `$EIX_SOCKET`, else `$XDG_RUNTIME_DIR/eix.sock` | newline-delimited JSON | filesystem permissions |
| TCP | `[server] tcp`, e.g. `127.0.0.1:7420` | newline-delimited JSON | `auth` request first |
| HTTP `/rpc` | `[server] http`, e.g. `127.0.0.1:7421` | one JSON document per POST | `Authorization` header |
| HTTP `/api/v1` | same listener | REST resources over the same methods | `Authorization` header |

The Unix socket is the default and needs no credential. The TCP and HTTP listeners are opt-in and
refuse to start without `[server] token`.

### Unix socket and TCP

A client writes one JSON-RPC style request per line and reads one line per response. Notifications
(events, token deltas, status changes) may arrive on the same stream at any time and are
distinguished by not having an `id`.

On TCP the first request must be `auth`; anything else is rejected with `unauthorized`. A connection
that does not authenticate within the handshake window is closed with `auth_timeout`. The scope
granted by that token applies to the whole connection.

### HTTP

`POST /rpc` accepts the same request object. `GET /events` streams notifications as
server-sent events. `GET /api/v1/...` exposes resources and maps its failures to HTTP statuses.
`OPTIONS` is answered for CORS preflight.

## Authentication and scopes

Two headers are accepted and mean the same thing:

```http
Authorization: Bearer <token>
X-Eix-Token: <token>
```

`<token>` is either the configured `[server] token` (the owner credential, always `full`) or a
token minted by pairing. Pairing codes carry a scope and the redeemer may narrow it further, never
widen it:

| Scope | Allows |
| --- | --- |
| `read` | Listing and inspecting sessions, events, diffs, todos, context, stats, models, plugins, schedules, integrations, shares, paired clients |
| `submit` | Everything `read` allows, plus creating and editing sessions, submitting prompts, cancelling turns, draft/patch/context edits, schedules, model and config selection |
| `approve` | Everything `submit` allows, plus answering approvals, `shell.run`, `input.respond`, and the tools that can escalate (`exec_command`, `write_stdin`, `spawn_agent`, `web_fetch`, `view_image`, `tool_search`, `use_skill`, `voice.refine`) |
| `full` | Everything, including minting/revoking credentials, shares, plugin lifecycle, `mcp.reload`, `mcp.set_enabled` and `config.reload` |

Scopes are cumulative. A method not listed in any tier requires `submit`, so a newly added mutating
method is closed to read tokens by default.

### Pairing

`POST /pair` is the only unauthenticated write route: the one-time code is the credential.

```bash
curl -s http://127.0.0.1:7421/pair -H 'content-type: application/json' \
  -d '{"code":"ABCD-EFGH","name":"laptop","scope":"submit"}'
```

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `code` | string | yes | Case- and dash-insensitive; single use, valid five minutes |
| `name` | string | no | Label shown by `pair.list` |
| `scope` | string | no | `read`, `submit`, `approve` or `full`; defaults to `full` |

The answer is `{"token": "...", "client": ClientToken}`. The token is shown once; the daemon keeps only
its hash. Repeated failures from one address are rate limited with `429` and `Retry-After: 60`.

## Framing

### Request

```json
{ "jsonrpc": "2.0", "id": 1, "method": "session.list", "params": {} }
```

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `id` | integer | yes | Echoed back; monotonic per connection |
| `method` | string | yes | See [Method reference](#method-reference) |
| `params` | object | no | Omitted means `{}`; every method documents its fields |

`jsonrpc` is accepted and ignored. A missing `params` is treated as an empty object, so methods with
all-optional fields can be called with none.

### Response

```json
{ "id": 1, "result": { "sessions": [] } }
{ "id": 1, "error": { "code": "not_found", "message": "unknown session" } }
```

Exactly one of `result` and `error` is present.

### Notification

```json
{ "method": "session.event", "params": { "session_id": "…", "seq": 42 } }
```

No `id`, never answered. See [Notifications](#notifications).

### Batch

`POST /rpc` also accepts an array of up to **128** requests and answers with one response per entry,
in order. A batch shares one connection and runs sequentially, so `session.create` followed by
`prompt.submit` on the new id works. A larger batch is rejected with `invalid_params`.

## Errors

`error.code` is stable and meant for branching; `error.message` is for humans.

### RPC codes

| Code | Meaning |
| --- | --- |
| `invalid_params` | Missing or malformed field, bad JSON, oversized batch |
| `invalid` | A value parsed but is not acceptable (for example an empty command) |
| `not_found` | Unknown session, patch, process, plugin or method (`method_not_found` on dispatch) |
| `method_not_found` | The dispatcher has no such method |
| `unauthorized` | Missing or wrong token, or a token below the method's scope |
| `permission_denied` | The session mode or a permission rule refused the action |
| `busy` | A turn is running where the call needs an idle session |
| `provider` | The model provider returned an error |
| `unavailable` | A required backend is not configured or not running |
| `internal` | Unexpected daemon failure |
| `rate_limited` | Too many pairing attempts; retry after `Retry-After` |
| `nothing_to_undo` / `nothing_to_redo` | The history has no turn to move over |
| `invalid_export` | The `session.import` document is malformed or of another version |
| `auth_timeout` | A TCP client did not authenticate in time |
| `asr_unavailable`, `asr_provider`, `asr_transport`, `asr_cancelled` | Speech-to-text failures, see [Voice](./voice.md) |

### HTTP status mapping

The REST facade turns a code into a status and returns an RFC 9457 `application/problem+json` body
with `type`, `title`, `status`, `detail` and `code`.

| Status | Codes |
| --- | --- |
| `400` | `invalid_params`, `invalid`, `invalid_export` |
| `401` | `unauthorized` |
| `403` | `forbidden` — the token's scope is below the method's scope |
| `404` | `not_found` |
| `405` | `method_not_found` for an unknown path, or a wrong method on a known path; `Allow` lists the right ones |
| `409` | `busy` |
| `429` | `rate_limited`; `Retry-After: 60` |
| `500` | `internal` |

## HTTP endpoints

| Method | Path | Auth | Purpose |
| --- | --- | --- | --- |
| `GET` | `/health` | none | `{"ok":true,"version":"…"}`; liveness only |
| `GET` | `/openapi.json` | none | OpenAPI 3.1 document for every route |
| `POST` | `/pair` | none | Exchange a one-time code for a token |
| `GET` | `/stats` | yes | Aggregate statistics |
| `POST` | `/rpc` | yes | Every RPC method, single or batched |
| `GET` | `/events` | yes | SSE stream; `?session_id=` filters |
| `POST` | `/asr/{utterance_id}/pcm` | yes | Raw audio chunk upload |
| `GET` | `/api/v1/...` | yes | REST facade, see below |
| `GET` | `/share/{share_id}` | none | Share login and chat page |
| `POST` | `/share/{share_id}/login` | password | Exchange the share password for a cookie |
| `GET` | `/share/{share_id}/api/session` | share cookie | Session name, status and mode |
| `GET` | `/share/{share_id}/api/messages` | share cookie | Projected history and image URLs |
| `POST` | `/share/{share_id}/api/prompt` | share cookie | Guest prompt |
| `GET` | `/share/{share_id}/api/image/{blob}` | share cookie | Image in a shared message |

Unknown paths are `404`; a known path with a wrong method is `405` with `Allow`.

## REST facade (`/api/v1`)

Each route calls the RPC method named in the last column on the caller's behalf, so the scope rules
above apply unchanged.

| Method | Path | Status | RPC |
| --- | --- | --- | --- |
| `GET` | `/api/v1/health` | 200 | none (unauthenticated) |
| `GET` | `/api/v1/methods` | 200 | catalog |
| `GET` | `/api/v1/methods/{method}` | 200 | one method |
| `GET` | `/api/v1/stats` | 200 | `stats` |
| `GET` | `/api/v1/models` | 200 | `model.list` |
| `GET` | `/api/v1/sessions` | 200 | `session.list` |
| `POST` | `/api/v1/sessions` | 201 | `session.create` |
| `GET` | `/api/v1/sessions/{id}` | 200 | `session.get` |
| `PATCH` | `/api/v1/sessions/{id}` | 200 | `session.rename`, `session.mode` or `session.interrupt` |
| `DELETE` | `/api/v1/sessions/{id}` | 204 | `session.delete` |
| `GET` | `/api/v1/sessions/{id}/events` | 200 | `session.events` (`after_seq`, `before_seq`, `limit`) |
| `POST` | `/api/v1/sessions/{id}/prompts` | 202 | `prompt.submit` |
| `DELETE` | `/api/v1/sessions/{id}/prompts` | 200 | `prompt.cancel` |
| `POST` | `/api/v1/sessions/{id}/wait` | 200 | `session.wait` |
| `GET` | `/api/v1/sessions/{id}/approvals` | 200 | `approval.list` |
| `POST` | `/api/v1/sessions/{id}/approvals/{approval_id}` | 200 | `approval.respond` |

### Pagination

`GET /api/v1/sessions` accepts `limit` (default 50, clamped to 1–200) and `cursor`. The response
carries `next_cursor`, which is `null` on the last page:

```json
{ "items": [ /* … */ ], "next_cursor": "50" }
```

`GET /api/v1/sessions/{id}/events` is not offset-paged: pass `after_seq` (required), `before_seq`
and `limit` (up to 5000) and use `has_more` in the answer.

`PATCH /api/v1/sessions/{id}` needs `name` or `mode` in the body; `name` wins when both are present.

### Idempotency

Send `Idempotency-Key: <unique>` on any non-`GET` request. The first successful result is replayed
for ten minutes with `Idempotent-Replayed: true`, so a timed-out `POST .../prompts` cannot submit a
prompt twice. The key is scoped to method plus path, and at most 4096 results are held.

## Discovery

Two routes make the API self-describing.

```bash
curl -s localhost:7421/api/v1/methods -H "X-Eix-Token: $EIX_TOKEN"
curl -s localhost:7421/api/v1/methods/prompt.submit -H "X-Eix-Token: $EIX_TOKEN"
```

`GET /api/v1/methods` returns `{count, documented, methods, rest, detail, rpc}`. `?prefix=session.`
filters. Each entry has `name`, `group`, `summary`, `scope`, `mutating`, `documented` and the `rest`
routes mapped to it. `rest` is also a flat route table, so a resource-oriented client can see which
URL reaches which method.

`GET /api/v1/methods/{method}` adds `params_schema` and `result_schema` (JSON Schema), an `rpc` body
ready to send, the `errors` that apply, and `rest_example` when a REST route exists. Unknown names
are `404 not_found`. Methods owned by a subsystem with no stable DTO report `documented: false` and a
`source` path instead of a guessed schema.

## Method reference

Every method below is called the same way: one `POST /rpc` with the method name and a JSON
object. Two variables keep the commands copy-pasteable:

```bash
export EIX=http://127.0.0.1:7421
export EIX_TOKEN=$(cat ~/.config/eix/token 2>/dev/null || echo "$EIX_TCP_TOKEN")
```

Each section shows the request, the parameters, the response, and the REST route when one
exists. Values in the `params` examples are the minimum that satisfies the schema: replace
`$SESSION_ID` and similar placeholders with real ids from `session.list`.

### `hello`

Handshake: protocol version, daemon version, pid, model and session count. Scope: `read`. Read-only.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"hello","params":{}}'
```

**Parameters**

_No parameters._

**Response**

```json
{
  "protocol": 0,
  "version": "string"
}
```

**REST**: `GET /api/v1/projects/{project_id}/inbox` → `200`

```bash
curl -s -X GET "$EIX/api/v1/projects/$PROJECT_ID/inbox" \
  -H "Authorization: Bearer $EIX_TOKEN"
```

### `ping`

Liveness of one connection; answers `{pong, ts}`. Scope: `read`. Read-only.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"ping","params":{}}'
```

**Parameters**

_No parameters._

**Response**

```json
{
  "pong": false,
  "ts": 0
}
```

### `stats`

Aggregate daemon statistics. Scope: `read`. Read-only.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"stats","params":{}}'
```

**Parameters**

_No parameters._

**Response**

```json
{
  "version": "string"
}
```

**REST**: `GET /api/v1/stats` → `200`

```bash
curl -s -X GET "$EIX/api/v1/stats" \
  -H "Authorization: Bearer $EIX_TOKEN"
```

### `session.list`

Sessions, archived ones only when asked. Scope: `read`. Read-only.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"session.list","params":{"include_archived":false}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `include_archived` | boolean | no |  |

**Response**

```json
{
  "projects": [
    {
      "id": "string",
      "kind": "string",
      "name": "string",
      "root": "string"
    }
  ],
  "sessions": [
    {
      "cwd": "string",
      "id": "string",
      "name": "string",
      "status": "string"
    }
  ]
}
```

**REST**: `GET /api/v1/sessions` → `200`

```bash
curl -s -X GET "$EIX/api/v1/sessions" \
  -H "Authorization: Bearer $EIX_TOKEN"
```

### `project.list`

Projects, newest activity first. Scope: `read`. Read-only.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"project.list","params":{}}'
```

**Parameters**

_No parameters._

**Response**

```json
{
  "projects": [
    {
      "id": "string",
      "kind": "string",
      "name": "string",
      "root": "string"
    }
  ]
}
```

**REST**: `GET /api/v1/projects` → `200`

```bash
curl -s -X GET "$EIX/api/v1/projects" \
  -H "Authorization: Bearer $EIX_TOKEN"
```

### `project.delete`

Delete a project's grouping row only; its threads and files stay. Scope: `submit`. Mutating.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"project.delete","params":{"project_id":"string"}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `project_id` | string | yes |  |

**Response**

```json
{
  "deleted": false
}
```

**REST**: `DELETE /api/v1/projects/{project_id}` → `200`

```bash
curl -s -X DELETE "$EIX/api/v1/projects/$PROJECT_ID" \
  -H "Authorization: Bearer $EIX_TOKEN"
```

### `project.coordinator`

Return the project's coordinator session, creating it when missing. Scope: `submit`. Mutating.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"project.coordinator","params":{"project_id":"string"}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `project_id` | string | yes |  |

**Response**

```json
{
  "project": {
    "id": "string",
    "kind": "string",
    "name": "string",
    "root": "string"
  },
  "session": {
    "cwd": "string",
    "id": "string",
    "name": "string",
    "status": "string"
  }
}
```

**REST**: `POST /api/v1/projects/{project_id}/coordinator` → `200`

```bash
curl -s -X POST "$EIX/api/v1/projects/$PROJECT_ID/coordinator" \
  -H "Authorization: Bearer $EIX_TOKEN"
```

### `project.open`

Resolve the project for a working directory and return its coordinator, creating both when missing. Scope: `submit`. Mutating.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"project.open","params":{"cwd":"string"}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `cwd` | string | yes | Any directory inside the workspace |

**Response**

```json
{
  "project": {
    "id": "string",
    "kind": "string",
    "name": "string",
    "root": "string"
  },
  "session": {
    "cwd": "string",
    "id": "string",
    "name": "string",
    "status": "string"
  }
}
```

### `project.inbox`

Pending approvals, staged writes and questions across a project. Scope: `read`. Read-only.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"project.inbox","params":{"project_id":"string"}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `project_id` | string | yes |  |

**Response**

```json
{
  "items": [
    {
      "id": "string",
      "kind": "string",
      "session_id": "string"
    }
  ],
  "project_id": "string"
}
```

**REST**: `GET /api/v1/projects/{project_id}/tasks` → `200`

```bash
curl -s -X GET "$EIX/api/v1/projects/$PROJECT_ID/tasks" \
  -H "Authorization: Bearer $EIX_TOKEN"
```

### `task.create`

Queue a unit of work in a project. Scope: `submit`. Mutating.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"task.create","params":{"project_id":"string","title":"string"}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `body` | string | no |  |
| `conflict_group` | string|null | no | Tasks sharing this name are one functional change and never run concurrently |
| `priority` | integer | no |  |
| `project_id` | string | yes |  |
| `read_set` | array | no |  |
| `title` | string | yes |  |
| `write_set` | array | no | Paths this task expects to write; empty means read-only |

**Response**

```json
{
  "task": {
    "id": "string",
    "project_id": "string",
    "state": "string",
    "title": "string"
  }
}
```

**REST**: `POST /api/v1/projects/{project_id}/tasks` → `201`

```bash
curl -s -X POST "$EIX/api/v1/projects/$PROJECT_ID/tasks" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"title":"string"}'
```

### `task.list`

Tasks and held write leases of a project. Scope: `read`. Read-only.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"task.list","params":{"project_id":"string"}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `project_id` | string | yes |  |

**Response**

```json
{
  "leases": [
    {
      "path": "string",
      "session_id": "string",
      "task_id": "string"
    }
  ],
  "tasks": [
    {
      "id": "string",
      "project_id": "string",
      "state": "string",
      "title": "string"
    }
  ]
}
```

### `task.assign`

Dispatch a queued task to a worker, taking write leases for its paths. Scope: `submit`. Mutating.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"task.assign","params":{"session_id":"string","task_id":"string"}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `session_id` | string|null | no |  |
| `task_id` | string | yes |  |

**Response**

```json
{
  "task": {
    "id": "string",
    "project_id": "string",
    "state": "string",
    "title": "string"
  }
}
```

**REST**: `POST /api/v1/tasks/{task_id}/assign` → `200`

```bash
curl -s -X POST "$EIX/api/v1/tasks/$TASK_ID/assign" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"session_id":"string"}'
```

### `task.cancel`

Cancel a task and release its leases. Scope: `submit`. Mutating.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"task.cancel","params":{"task_id":"string"}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `task_id` | string | yes |  |

**Response**

```json
{
  "task": {
    "id": "string",
    "project_id": "string",
    "state": "string",
    "title": "string"
  }
}
```

**REST**: `DELETE /api/v1/tasks/{task_id}` → `200`

```bash
curl -s -X DELETE "$EIX/api/v1/tasks/$TASK_ID" \
  -H "Authorization: Bearer $EIX_TOKEN"
```

### `session.get`

One session by id. Scope: `read`. Read-only.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"session.get","params":{"session_id":"string"}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `session_id` | string | yes |  |

**Response**

```json
{
  "session": {
    "cwd": "string",
    "id": "string",
    "name": "string",
    "status": "string"
  }
}
```

**REST**: `GET /api/v1/sessions/{session_id}` → `200`

```bash
curl -s -X GET "$EIX/api/v1/sessions/$SESSION_ID" \
  -H "Authorization: Bearer $EIX_TOKEN"
```

### `session.create`

Create a session, optionally in a fresh git worktree. Scope: `submit`. Mutating.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"session.create","params":{}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `agent` | string | no |  |
| `cwd` | string | no |  |
| `mode` | string | no | Defaults to full |
| `model` | string | no |  |
| `name` | string | no |  |
| `worktree` | boolean | no |  |

**Response**

```json
{
  "session": {
    "cwd": "string",
    "id": "string",
    "name": "string",
    "status": "string"
  }
}
```

**REST**: `POST /api/v1/sessions` → `201`

```bash
curl -s -X POST "$EIX/api/v1/sessions" \
  -H "Authorization: Bearer $EIX_TOKEN"
```

### `session.delete`

Delete a session and its events; fails with `busy` while a turn runs. Scope: `submit`. Mutating.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"session.delete","params":{"session_id":"string"}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `session_id` | string | yes |  |

**Response**

```json
{
  "deleted": false
}
```

**REST**: `DELETE /api/v1/sessions/{session_id}` → `204`

```bash
curl -s -X DELETE "$EIX/api/v1/sessions/$SESSION_ID" \
  -H "Authorization: Bearer $EIX_TOKEN"
```

### `session.delete_if_empty`

Delete a session only when it has no messages. Scope: `submit`. Mutating.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"session.delete_if_empty","params":{"session_id":"string"}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `session_id` | string | yes |  |

**Response**

```json
{
  "deleted": false
}
```

### `session.rename`

Rename a session. Scope: `submit`. Mutating.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"session.rename","params":{"name":"string","session_id":"string"}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `name` | string | yes |  |
| `session_id` | string | yes |  |

**Response**

```json
{
  "session": {
    "cwd": "string",
    "id": "string",
    "name": "string",
    "status": "string"
  }
}
```

**REST**: `PATCH /api/v1/sessions/{session_id}` → `200`

```bash
curl -s -X PATCH "$EIX/api/v1/sessions/$SESSION_ID" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"name":"string"}'
```

### `session.mode`

Change the execution mode (capability ceiling) of a session. Scope: `submit`. Mutating.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"session.mode","params":{"mode":"string","session_id":"string"}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `mode` | string | yes |  |
| `session_id` | string | yes |  |
| `temporary` | boolean | no |  |

**Response**

```json
{
  "session": {
    "cwd": "string",
    "id": "string",
    "name": "string",
    "status": "string"
  }
}
```

**REST**: `PATCH /api/v1/sessions/{session_id}` → `200`

```bash
curl -s -X PATCH "$EIX/api/v1/sessions/$SESSION_ID" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"mode":"string"}'
```

### `session.interrupt`

Choose how eagerly the agent may ask or interrupt the user; never disables both. Scope: `submit`. Mutating.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"session.interrupt","params":{"policy":"string","session_id":"string"}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `policy` | string | yes | always, focused or never; never disables questions and approvals |
| `session_id` | string | yes |  |

**Response**

```json
{
  "session": {
    "cwd": "string",
    "id": "string",
    "name": "string",
    "status": "string"
  }
}
```

**REST**: `PATCH /api/v1/sessions/{session_id}` → `200`

```bash
curl -s -X PATCH "$EIX/api/v1/sessions/$SESSION_ID" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"policy":"string"}'
```

### `session.model`

Pin the model for normal turns; omit to fall back to config. Scope: `submit`. Mutating.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"session.model","params":{"model":"string","session_id":"string"}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `model` | string|null | no |  |
| `session_id` | string | yes |  |

**Response**

```json
{
  "session": {
    "cwd": "string",
    "id": "string",
    "name": "string",
    "status": "string"
  }
}
```

### `session.plan_model`

Pin the model used for Plan-mode turns. Scope: `submit`. Mutating.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"session.plan_model","params":{"model":"string","session_id":"string"}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `model` | string|null | no |  |
| `session_id` | string | yes |  |

**Response**

```json
{
  "session": {
    "cwd": "string",
    "id": "string",
    "name": "string",
    "status": "string"
  }
}
```

### `session.agent`

Choose the session's primary agent; omit for the default prompt. Scope: `submit`. Mutating.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"session.agent","params":{"agent":"string","session_id":"string"}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `agent` | string|null | no |  |
| `session_id` | string | yes |  |

**Response**

```json
{
  "session": {
    "cwd": "string",
    "id": "string",
    "name": "string",
    "status": "string"
  }
}
```

### `session.cd`

Move a session to another working directory. Scope: `submit`. Mutating.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"session.cd","params":{"path":"string","session_id":"string"}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `path` | string | yes |  |
| `session_id` | string | yes |  |

**Response**

```json
{
  "session": {
    "cwd": "string",
    "id": "string",
    "name": "string",
    "status": "string"
  }
}
```

### `session.archive`

Hide a session from the default list, keeping its events. Scope: `submit`. Mutating.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"session.archive","params":{"archived":false,"session_id":"string"}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `archived` | boolean | yes |  |
| `session_id` | string | yes |  |

**Response**

```json
{
  "session": {
    "cwd": "string",
    "id": "string",
    "name": "string",
    "status": "string"
  }
}
```

### `session.fork`

Copy a session's history into a new session. Scope: `submit`. Mutating.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"session.fork","params":{"session_id":"string"}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `at_seq` | integer|null | no | Copy events with seq < at_seq |
| `name` | string|null | no |  |
| `session_id` | string | yes |  |
| `worktree` | boolean|null | no |  |

**Response**

```json
{
  "session": {
    "cwd": "string",
    "id": "string",
    "name": "string",
    "status": "string"
  }
}
```

### `session.rewind`

Fork the session and restore the workspace to a point in its history. Scope: `submit`. Mutating.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"session.rewind","params":{"session_id":"string"}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `at_seq` | integer|null | no |  |
| `name` | string|null | no |  |
| `session_id` | string | yes |  |

**Response**

```json
{
  "session": {
    "cwd": "string",
    "id": "string",
    "name": "string",
    "status": "string"
  }
}
```

### `session.rewind_to`

Roll back to just before a visible user turn. Scope: `submit`. Mutating.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"session.rewind_to","params":{}}'
```

**Parameters**

Not declared here: the payload is owned by `crates/eix-core/src/protocol.rs`. The example above shows only the
mandatory shape; read that module for the fields.

**Response**

Payload owned by `crates/eix-core/src/protocol.rs`; fetch it with the method or read the module.

### `session.revert`

Remove one user turn, roll back only its file changes, and return the message for editing; later turns stay untouched. Scope: `submit`. Mutating.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"session.revert","params":{}}'
```

**Parameters**

Not declared here: the payload is owned by `crates/eix-core/src/protocol.rs`. The example above shows only the
mandatory shape; read that module for the fields.

**Response**

Payload owned by `crates/eix-core/src/protocol.rs`; fetch it with the method or read the module.

### `session.undo`

Undo the last turn, restoring snapshot files. Scope: `submit`. Mutating.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"session.undo","params":{}}'
```

**Parameters**

Not declared here: the payload is owned by `crates/eix-core/src/protocol.rs`. The example above shows only the
mandatory shape; read that module for the fields.

**Response**

Payload owned by `crates/eix-core/src/protocol.rs`; fetch it with the method or read the module.

### `session.redo`

Re-apply a turn undone by `session.undo`. Scope: `submit`. Mutating.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"session.redo","params":{}}'
```

**Parameters**

Not declared here: the payload is owned by `crates/eix-core/src/protocol.rs`. The example above shows only the
mandatory shape; read that module for the fields.

**Response**

Payload owned by `crates/eix-core/src/protocol.rs`; fetch it with the method or read the module.

### `session.todos`

The model-managed todo list. Scope: `read`. Read-only.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"session.todos","params":{"session_id":"string"}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `session_id` | string | yes |  |

**Response**

```json
{
  "items": [
    {
      "content": "string",
      "status": "string"
    }
  ]
}
```

### `session.timeline`

Compact seq/kind/preview timeline for the session. Scope: `read`. Read-only.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"session.timeline","params":{"session_id":"string"}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `session_id` | string | yes |  |

**Response**

```json
{
  "items": [
    {
      "kind": "string",
      "seq": 0
    }
  ]
}
```

### `session.diff`

The workspace diff, optionally index against HEAD. Scope: `read`. Read-only.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"session.diff","params":{"session_id":"string","staged":false}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `session_id` | string | yes |  |
| `staged` | boolean | no |  |

**Response**

```json
{
  "diff": "string"
}
```

### `session.export`

A self-contained JSON document accepted by `session.import`. Scope: `read`. Read-only.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"session.export","params":{"session_id":"string"}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `session_id` | string | yes |  |

**Response**

```json
{
  "json": "string"
}
```

### `session.import`

Create a session from an exported document. Scope: `submit`. Mutating.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"session.import","params":{"json":"string"}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `cwd` | string|null | no |  |
| `json` | string | yes |  |
| `name` | string|null | no |  |

**Response**

```json
{
  "session": {
    "cwd": "string",
    "id": "string",
    "name": "string",
    "status": "string"
  }
}
```

### `session.events`

Persisted events, newest page first. Scope: `read`. Read-only.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"session.events","params":{"session_id":"string"}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `after_seq` | integer | no |  |
| `before_seq` | integer|null | no |  |
| `limit` | integer|null | no |  |
| `session_id` | string | yes |  |

**Response**

```json
{
  "events": [
    {}
  ],
  "has_more": false
}
```

**REST**: `GET /api/v1/sessions/{session_id}/events` → `200`

```bash
curl -s -X GET "$EIX/api/v1/sessions/$SESSION_ID/events" \
  -H "Authorization: Bearer $EIX_TOKEN"
```

### `session.wait`

Block until the session settles, times out, or needs a human. Scope: `read`. Read-only.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"session.wait","params":{"session_id":"string"}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `session_id` | string | yes |  |
| `stop_on_attention` | boolean | no |  |
| `timeout_secs` | integer|null | no |  |
| `turn_id` | string|null | no |  |

**Response**

```json
{
  "session": {
    "cwd": "string",
    "id": "string",
    "name": "string",
    "status": "string"
  }
}
```

**REST**: `POST /api/v1/sessions/{session_id}/wait` → `200`

```bash
curl -s -X POST "$EIX/api/v1/sessions/$SESSION_ID/wait" \
  -H "Authorization: Bearer $EIX_TOKEN"
```

### `session.attach`

Replay a session: the session, newest events and queued prompts. Scope: `submit`. Mutating.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"session.attach","params":{"session_id":"string","tail":"string"}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `session_id` | string | yes |  |
| `tail` | integer|null | no | Newest events to return; omit for the default 2000-event window (DEFAULT_ATTACH_EVENTS), where has_more reports that older events remain |

**Response**

```json
{
  "events": [
    {}
  ],
  "goal": null,
  "has_more": false,
  "queued": [
    "string"
  ],
  "session": {
    "cwd": "string",
    "id": "string",
    "name": "string",
    "status": "string"
  }
}
```

### `session.input_history`

Earlier user messages in this session, newest first. Scope: `read`. Read-only.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"session.input_history","params":{"session_id":"string","since":0}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `before_seq` | integer | no |  |
| `limit` | integer | no |  |
| `session_id` | string | yes |  |
| `since` | integer | yes | Epoch ms window start |

**Response**

```json
{
  "events": [
    {}
  ],
  "has_more": false
}
```

### `session.goal`

Read or update the session goal: set an objective, pause/resume it, or clear it. Scope: `submit`. Mutating.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"session.goal","params":{"session_id":"string"}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `clear` | boolean | no |  |
| `done` | boolean|null | no |  |
| `session_id` | string | yes |  |
| `status` | string|null | no |  |
| `text` | string|null | no |  |

**Response**

```json
{
  "goal": "string"
}
```

### `session.btw`

A one-off side question answered in a throwaway context. Scope: `submit`. Mutating.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"session.btw","params":{"question":"string","session_id":"string"}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `question` | string | yes |  |
| `session_id` | string | yes |  |

**Response**

```json
{
  "btw_id": "string"
}
```

### `btw.cancel`

Cancel the side question running in a session. Scope: `submit`. Mutating.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"btw.cancel","params":{"session_id":"string"}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `session_id` | string | yes |  |

**Response**

```json
{
  "cancelled": false
}
```

### `prompt.submit`

Submit a user message; starts a turn or queues behind the running one. Scope: `submit`. Mutating.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"prompt.submit","params":{"session_id":"string","text":"string"}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `images` | array | no |  |
| `origin` | string | no | `relay` marks machine-generated content delivered by the coordinator; omit for a person typing. |
| `session_id` | string | yes |  |
| `text` | string | yes |  |

**Response**

```json
{
  "session": {
    "cwd": "string",
    "id": "string",
    "name": "string",
    "status": "string"
  },
  "turn_id": "string"
}
```

**REST**: `POST /api/v1/sessions/{session_id}/prompts` → `202`

```bash
curl -s -X POST "$EIX/api/v1/sessions/$SESSION_ID/prompts" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"text":"string"}'
```

### `prompt.cancel`

Cancel the running turn and drop queued prompts. Scope: `submit`. Mutating.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"prompt.cancel","params":{"session_id":"string"}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `session_id` | string | yes |  |

**Response**

```json
{
  "cancelled": false
}
```

**REST**: `DELETE /api/v1/sessions/{session_id}/prompts` → `200`

```bash
curl -s -X DELETE "$EIX/api/v1/sessions/$SESSION_ID/prompts" \
  -H "Authorization: Bearer $EIX_TOKEN"
```

### `approval.list`

Pending approvals, for one session or all of them. Scope: `read`. Read-only.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"approval.list","params":{"session_id":"string"}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `session_id` | string|null | no |  |

**Response**

```json
{
  "approvals": [
    {
      "approval_id": "string",
      "kind": "string",
      "session_id": "string",
      "tool": "string"
    }
  ]
}
```

**REST**: `GET /api/v1/sessions/{session_id}/approvals` → `200`

```bash
curl -s -X GET "$EIX/api/v1/sessions/$SESSION_ID/approvals" \
  -H "Authorization: Bearer $EIX_TOKEN"
```

### `approval.respond`

Answer a pending approval card. Scope: `approve`. Mutating.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"approval.respond","params":{"approval_id":"string","decision":"string","session_id":"string"}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `approval_id` | string | yes |  |
| `decision` | string | yes | approve, deny or always |
| `hunks` | array|null | no |  |
| `reason` | string|null | no |  |
| `scope` | string | no | once, session, project or user |
| `session_id` | string | yes |  |

**Response**

```json
{
  "accepted": false
}
```

**REST**: `POST /api/v1/sessions/{session_id}/approvals/{approval_id}` → `200`

```bash
curl -s -X POST "$EIX/api/v1/sessions/$SESSION_ID/approvals/$APPROVAL_ID" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"decision":"string"}'
```

### `input.respond`

Answer the model's `request_user_input` questions. Scope: `submit`. Mutating.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"input.respond","params":{"session_id":"string"}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `answers` | object | no |  |
| `input_id` | string | no | Empty targets the current request |
| `option_index` | integer|null | no |  |
| `session_id` | string | yes |  |

**Response**

```json
{
  "accepted": false
}
```

### `patch.get`

Read a staged write so it can be edited before approval. Scope: `read`. Read-only.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"patch.get","params":{"patch_id":"string","session_id":"string"}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `patch_id` | string | yes |  |
| `session_id` | string | yes |  |

**Response**

```json
{
  "patch_id": "string",
  "path": "string",
  "session_id": "string",
  "text": "string"
}
```

### `patch.apply`

Apply a staged write, optionally only some hunks. Scope: `submit`. Mutating.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"patch.apply","params":{"patch_id":"string","session_id":"string"}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `hunks` | array|null | no |  |
| `patch_id` | string | yes |  |
| `session_id` | string | yes |  |

**Response**

```json
{
  "accepted": false
}
```

### `patch.reject`

Discard a staged write. Scope: `submit`. Mutating.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"patch.reject","params":{"patch_id":"string","session_id":"string"}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `patch_id` | string | yes |  |
| `reason` | string|null | no |  |
| `session_id` | string | yes |  |

**Response**

```json
{
  "accepted": false
}
```

### `patch.revise`

Replace the text of a staged write before it is applied. Scope: `submit`. Mutating.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"patch.revise","params":{"patch_id":"string","session_id":"string","text":"string"}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `patch_id` | string | yes |  |
| `session_id` | string | yes |  |
| `text` | string | yes |  |

**Response**

```json
{
  "accepted": false
}
```

### `draft.get`

Read the stored prompt draft. Scope: `read`. Read-only.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"draft.get","params":{"session_id":"string","text":"string"}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `session_id` | string | yes |  |
| `text` | string|null | no |  |

**Response**

```json
{
  "session_id": "string",
  "text": "string"
}
```

### `draft.set`

Write the prompt draft; null or empty clears it. Scope: `submit`. Mutating.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"draft.set","params":{"session_id":"string","text":"string"}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `session_id` | string | yes |  |
| `text` | string|null | no |  |

**Response**

```json
{
  "session_id": "string",
  "text": "string"
}
```

### `context.info`

Read-only snapshot of the token ledger for a session. Scope: `read`. Read-only.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"context.info","params":{"session_id":"string"}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `session_id` | string | yes |  |

**Response**

```json
{
  "budget_tokens": 0,
  "entries": [
    {}
  ],
  "sectors": [
    {}
  ],
  "total_tokens": 0
}
```

### `context.compact`

Replace a range of context with a summary. Scope: `submit`. Mutating.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"context.compact","params":{"session_id":"string"}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `from_seq` | integer|null | no |  |
| `generate` | boolean | no |  |
| `session_id` | string | yes |  |
| `summary` | string|null | no |  |
| `to_seq` | integer|null | no |  |

**Response**

```json
{
  "accepted": false,
  "session_id": "string"
}
```

### `context.clear`

Reset a session to an empty conversation, keeping the session row. Scope: `submit`. Mutating.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"context.clear","params":{"session_id":"string"}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `session_id` | string | yes |  |

**Response**

```json
{
  "budget_tokens": 0,
  "entries": [
    {}
  ],
  "sectors": [
    {}
  ],
  "total_tokens": 0
}
```

### `process.list`

Background processes, for one session or all of them. Scope: `read`. Read-only.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"process.list","params":{"session_id":"string"}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `session_id` | string|null | no |  |

**Response**

```json
{
  "processes": [
    {
      "id": "string",
      "session_id": "string",
      "status": "string"
    }
  ]
}
```

### `process.output`

Tail of a background process's output. Scope: `read`. Read-only.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"process.output","params":{"max_bytes":"string","process_id":"string"}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `max_bytes` | integer|null | no |  |
| `process_id` | string | yes |  |

**Response**

```json
{
  "process_id": "string",
  "text": "string"
}
```

### `process.kill`

Kill a background process. Scope: `submit`. Mutating.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"process.kill","params":{"process_id":"string"}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `process_id` | string | yes |  |

**Response**

```json
{
  "killed": false
}
```

### `shell.run`

Run a shell command inside the session workspace. Scope: `approve`. Mutating.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"shell.run","params":{"command":"string","session_id":"string"}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `command` | string | yes |  |
| `session_id` | string | yes |  |

**Response**

```json
{
  "ok": false,
  "output": "string"
}
```

### `schedule.list`

Scheduled and looping prompts. Scope: `read`. Read-only.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"schedule.list","params":{"session_id":"string"}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `session_id` | string|null | no |  |

**Response**

```json
{
  "schedules": [
    {
      "id": "string",
      "kind": "string",
      "prompt": "string",
      "session_id": "string"
    }
  ]
}
```

### `schedule.add`

Add a `loop` or `once` prompt. Scope: `submit`. Mutating.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"schedule.add","params":{"kind":"string","prompt":"string","session_id":"string"}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `at` | integer|null | no | Epoch ms for once |
| `interval_secs` | integer | no | Required for loop |
| `kind` | string | yes | loop or once |
| `prompt` | string | yes |  |
| `session_id` | string | yes |  |

**Response**

```json
{
  "schedule": {
    "id": "string",
    "kind": "string",
    "prompt": "string",
    "session_id": "string"
  }
}
```

### `schedule.remove`

Remove one schedule by id, or every schedule for a session. Scope: `submit`. Mutating.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"schedule.remove","params":{}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `id` | string|null | no |  |
| `kind` | string|null | no |  |
| `session_id` | string|null | no |  |

**Response**

```json
{
  "removed": 0
}
```

### `model.list`

Configured models plus provider auth status. Scope: `read`. Read-only.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"model.list","params":{"refresh":false}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `refresh` | boolean | no | Ignore the cached catalog and crawl every provider now |

**Response**

```json
{
  "models": [
    {
      "id": "string",
      "name": "string"
    }
  ]
}
```

**REST**: `GET /api/v1/models` → `200`

```bash
curl -s -X GET "$EIX/api/v1/models" \
  -H "Authorization: Bearer $EIX_TOKEN"
```

### `model.use`

Set the daemon-wide default model; omit to keep the configured one. Scope: `submit`. Mutating.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"model.use","params":{"model":"string"}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `model` | string|null | no |  |

**Response**

```json
{
  "model": "string"
}
```

### `config.reload`

Re-read the config files and report what was loaded. Scope: `full`. Mutating.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"config.reload","params":{}}'
```

**Parameters**

_No parameters._

**Response**

```json
{
  "reloaded": false
}
```

### `config.subagents`

Set the runtime subagent concurrency cap. Scope: `submit`. Mutating.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"config.subagents","params":{"max_parallel_subagents":0}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `max_parallel_subagents` | integer | yes |  |

**Response**

```json
{
  "max_parallel_subagents": 0
}
```

### `agent.list`

Markdown-defined agents available to sessions. Scope: `read`. Read-only.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"agent.list","params":{"session_id":"string"}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `session_id` | string | yes |  |

**Response**

```json
{
  "agents": [
    {}
  ]
}
```

### `agent.message`

Send a message to a sub-agent session; a busy turn folds it in. Scope: `submit`. Mutating.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"agent.message","params":{"agent_id":"string","message":"string"}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `agent_id` | string | yes |  |
| `from` | string|null | no |  |
| `message` | string | yes |  |

**Response**

```json
{
  "queued": false
}
```

### `agent.stop`

Cancel a sub-agent's turn and drop its queued work. Scope: `submit`. Mutating.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"agent.stop","params":{"agent_id":"string","reason":"string"}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `agent_id` | string | yes |  |
| `reason` | string|null | no |  |

**Response**

```json
{
  "stopped": false
}
```

### `mcp.list`

Configured MCP servers and their tool counts. Scope: `read`. Read-only.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"mcp.list","params":{}}'
```

**Parameters**

_No parameters._

**Response**

```json
{
  "servers": [
    {
      "enabled": false,
      "name": "string"
    }
  ]
}
```

### `mcp.reload`

Drop cached MCP connections so config and tokens take effect. Scope: `full`. Mutating.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"mcp.reload","params":{}}'
```

**Parameters**

_No parameters._

**Response**

```json
{
  "ok": false
}
```

### `mcp.set_enabled`

Enable or disable one MCP server. Scope: `full`. Mutating.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"mcp.set_enabled","params":{"enabled":false,"name":"string"}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `enabled` | boolean | yes |  |
| `name` | string | yes |  |

**Response**

```json
{
  "enabled": false,
  "name": "string"
}
```

### `pair.create`

Mint a one-time pairing code, optionally narrowing its scope. Scope: `full`. Mutating.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"pair.create","params":{"name":"string","scope":"string"}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `name` | string | no |  |
| `scope` | string | no | read, submit, approve or full (default full) |

**Response**

```json
{
  "code": "string",
  "expires_at": 0
}
```

### `pair.list`

Paired client tokens. Scope: `read`. Read-only.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"pair.list","params":{}}'
```

**Parameters**

_No parameters._

**Response**

```json
{
  "clients": [
    {
      "id": "string",
      "name": "string",
      "scope": "string"
    }
  ]
}
```

### `pair.revoke`

Revoke a paired client token. Scope: `full`. Mutating.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"pair.revoke","params":{"id":"string"}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `id` | string | yes |  |

**Response**

```json
{
  "revoked": false
}
```

### `share.create`

Mint a browser share link for one session. Scope: `full`. Mutating.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"share.create","params":{"session_id":"string"}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `session_id` | string | yes |  |

**Response**

```json
{
  "id": "string",
  "password": "string",
  "url": "string"
}
```

### `share.stop`

Revoke one share by id, or every share for a session. Scope: `full`. Mutating.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"share.stop","params":{"session_id":"string","share_id":"string"}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `session_id` | string|null | no |  |
| `share_id` | string|null | no |  |

**Response**

```json
{
  "revoked": 0
}
```

### `share.list`

Active and revoked share links. Scope: `read`. Read-only.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"share.list","params":{}}'
```

**Parameters**

_No parameters._

**Response**

```json
{
  "shares": [
    {}
  ]
}
```

### `integration.list`

Merge queue state, optionally for one session. Scope: `read`. Read-only.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"integration.list","params":{"session_id":"string"}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `session_id` | string|null | no |  |

**Response**

```json
{
  "integrations": [
    {
      "session_id": "string",
      "status": "string"
    }
  ]
}
```

### `integration.continue`

Clear failure counters and requeue a session. Scope: `submit`. Mutating.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"integration.continue","params":{"session_id":"string"}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `session_id` | string | yes |  |

**Response**

```json
{
  "session_id": "string",
  "status": "string"
}
```

### `session.ready`

Request integration for a session worktree. Scope: `submit`. Mutating.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"session.ready","params":{"auto_commit":"string","session_id":"string"}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `auto_commit` | boolean|null | no |  |
| `session_id` | string | yes |  |

**Response**

```json
{
  "session_id": "string",
  "status": "string"
}
```

### `session.worktree.create`

Move an existing session into a new git worktree. Scope: `submit`. Mutating.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"session.worktree.create","params":{"name":"string","session_id":"string"}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `name` | string|null | no |  |
| `session_id` | string | yes |  |

**Response**

```json
{
  "session": {
    "cwd": "string",
    "id": "string",
    "name": "string",
    "status": "string"
  }
}
```

### `session.worktree.remove`

Remove the worktree bound to a session. Scope: `submit`. Mutating.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"session.worktree.remove","params":{"force":false,"session_id":"string"}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `force` | boolean | no |  |
| `session_id` | string | yes |  |

**Response**

```json
{
  "message": "string",
  "removed": false
}
```

### `doctor.report`

Human-readable daemon diagnostics. Scope: `read`. Read-only.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"doctor.report","params":{}}'
```

**Parameters**

_No parameters._

**Response**

```json
{
  "lines": [
    "string"
  ]
}
```

### `picker.query`

Run a file/grep/git/session picker provider. Scope: `read`. Read-only.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"picker.query","params":{"kind":"string"}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `kind` | string | yes |  |
| `query` | string | no |  |
| `session_id` | string|null | no |  |

**Response**

```json
{
  "items": [
    {
      "label": "string",
      "value": "string"
    }
  ],
  "kind": "string"
}
```

### `picker.preview`

Render the preview pane for one picker row. Scope: `read`. Read-only.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"picker.preview","params":{"kind":"string","value":"string"}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `kind` | string | yes |  |
| `limit` | integer|null | no |  |
| `session_id` | string|null | no |  |
| `value` | string | yes |  |

**Response**

```json
{
  "kind": "string",
  "text": "string",
  "value": "string"
}
```

### `picker.record`

Remember an accepted picker row (file frecency). Scope: `submit`. Mutating.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"picker.record","params":{"kind":"string","session_id":"string","value":"string"}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `kind` | string | yes |  |
| `session_id` | string | yes |  |
| `value` | string | yes |  |

**Response**

```json
{
  "ok": false
}
```

### `memory.accept`

Write a staged sub-agent memory note into the shared memory. Scope: `submit`. Mutating.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"memory.accept","params":{"session_id":"string","text":"string"}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `session_id` | string | yes |  |
| `text` | string | yes |  |

**Response**

```json
{
  "chars": 0,
  "ok": false
}
```

### `lsp.workspace`

LSP diagnostics for the session workspace. Scope: `read`. Read-only.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"lsp.workspace","params":{"max_files":"string","session_id":"string"}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `max_files` | integer|null | no |  |
| `session_id` | string | yes |  |

**Response**

```json
{
  "files": [
    {}
  ]
}
```

### `plugin.logs`

Plugin log entries after a cursor. Scope: `read`. Read-only.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"plugin.logs","params":{}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `limit` | integer|null | no |  |
| `name` | string|null | no |  |
| `since` | integer|null | no |  |

**Response**

```json
{
  "entries": [
    {
      "level": "string",
      "message": "string",
      "plugin": "string",
      "seq": 0
    }
  ],
  "next": 0
}
```

### `plugin.logs.clear`

Drop the buffered plugin logs, or one plugin's. Scope: `submit`. Mutating.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"plugin.logs.clear","params":{"name":"string"}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `name` | string|null | no |  |

**Response**

```json
{
  "ok": false
}
```

### `plugin.command.run`

Run a plugin-exposed slash command against a session. Scope: `submit`. Mutating.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"plugin.command.run","params":{"name":"string","session_id":"string"}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `arguments` | string | no |  |
| `name` | string | yes | e.g. plugin/acme/review |
| `session_id` | string | yes |  |

**Response**

```json
{
  "ok": false
}
```

### `plugin.settings`

Read the settings a plugin declared. Scope: `read`. Read-only.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"plugin.settings","params":{"name":"string"}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `name` | string | yes |  |

**Response**

```json
{
  "plugin": "string",
  "values": {}
}
```

### `plugin.settings.set`

Write settings for one plugin. Scope: `full`. Mutating.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"plugin.settings.set","params":{"name":"string","values":{}}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `name` | string | yes |  |
| `values` | object | yes | `settings` is accepted as an alias |

**Response**

```json
{
  "plugin": "string",
  "values": {}
}
```

### `plugin.list`

Installed plugins and their state. Scope: `read`. Read-only.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"plugin.list","params":{}}'
```

**Parameters**

_No parameters._

**Response**

```json
{
  "plugins": [
    {}
  ]
}
```

### `plugin.commands`

Slash commands exposed by plugins. Scope: `read`. Read-only.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"plugin.commands","params":{}}'
```

**Parameters**

_No parameters._

**Response**

```json
{
  "commands": [
    {}
  ]
}
```

### `plugin.doctor`

Plugin health checks. Scope: `read`. Read-only.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"plugin.doctor","params":{}}'
```

**Parameters**

_No parameters._

**Response**

```json
{
  "plugins": [
    {}
  ]
}
```

### `plugin.ui.list`

Panels the installed plugins contribute. Scope: `read`. Read-only.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"plugin.ui.list","params":{}}'
```

**Parameters**

_No parameters._

**Response**

```json
{
  "surfaces": [
    {}
  ]
}
```

### `plugin.ui.render`

Render one plugin panel. Scope: `read`. Read-only.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"plugin.ui.render","params":{"id":"string","plugin":"string","surface":"string"}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `id` | string | yes |  |
| `plugin` | string | yes |  |
| `surface` | string | yes |  |

**Response**

```json
{}
```

### `plugin.ui.action`

Report a UI action to the plugin that owns the panel. Scope: `submit`. Mutating.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"plugin.ui.action","params":{"action":"string","id":"string","plugin":"string"}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `action` | string | yes |  |
| `id` | string | yes |  |
| `plugin` | string | yes |  |
| `values` | object | no |  |

**Response**

```json
{
  "ok": false
}
```

### `plugin.ui.pick`

Query a picker owned by a plugin panel. Scope: `submit`. Mutating.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"plugin.ui.pick","params":{"id":"string","plugin":"string","query":"string"}}'
```

**Parameters**

| Field | Type | Required | Notes |
| --- | --- | --- | --- |
| `id` | string | yes |  |
| `plugin` | string | yes |  |
| `query` | string | yes |  |

**Response**

```json
{
  "items": [
    {}
  ]
}
```

### `plugin.start`

Start a stopped plugin. Scope: `full`. Mutating.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"plugin.start","params":{}}'
```

**Parameters**

Not declared here: the payload is owned by `crates/eix-core/src/plugin.rs`. The example above shows only the
mandatory shape; read that module for the fields.

**Response**

Payload owned by `crates/eix-core/src/plugin.rs`; fetch it with the method or read the module.

### `plugin.stop`

Stop a running plugin. Scope: `full`. Mutating.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"plugin.stop","params":{}}'
```

**Parameters**

Not declared here: the payload is owned by `crates/eix-core/src/plugin.rs`. The example above shows only the
mandatory shape; read that module for the fields.

**Response**

Payload owned by `crates/eix-core/src/plugin.rs`; fetch it with the method or read the module.

### `plugin.restart`

Restart a plugin. Scope: `full`. Mutating.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"plugin.restart","params":{}}'
```

**Parameters**

Not declared here: the payload is owned by `crates/eix-core/src/plugin.rs`. The example above shows only the
mandatory shape; read that module for the fields.

**Response**

Payload owned by `crates/eix-core/src/plugin.rs`; fetch it with the method or read the module.

### `plugin.enable`

Enable a plugin so it loads on next start. Scope: `full`. Mutating.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"plugin.enable","params":{}}'
```

**Parameters**

Not declared here: the payload is owned by `crates/eix-core/src/plugin.rs`. The example above shows only the
mandatory shape; read that module for the fields.

**Response**

Payload owned by `crates/eix-core/src/plugin.rs`; fetch it with the method or read the module.

### `plugin.disable`

Disable a plugin. Scope: `full`. Mutating.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"plugin.disable","params":{}}'
```

**Parameters**

Not declared here: the payload is owned by `crates/eix-core/src/plugin.rs`. The example above shows only the
mandatory shape; read that module for the fields.

**Response**

Payload owned by `crates/eix-core/src/plugin.rs`; fetch it with the method or read the module.

### `plugin.uninstall`

Uninstall a plugin from the store. Scope: `full`. Mutating.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"plugin.uninstall","params":{}}'
```

**Parameters**

Not declared here: the payload is owned by `crates/eix-core/src/plugin.rs`. The example above shows only the
mandatory shape; read that module for the fields.

**Response**

Payload owned by `crates/eix-core/src/plugin.rs`; fetch it with the method or read the module.

### `asr.start`

Begin a speech-to-text utterance. Scope: `submit`. Mutating.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"asr.start","params":{}}'
```

**Parameters**

Not declared here: the payload is owned by `crates/eixd/src/asr.rs`. The example above shows only the
mandatory shape; read that module for the fields.

**Response**

Payload owned by `crates/eixd/src/asr.rs`; fetch it with the method or read the module.

### `asr.pcm`

Upload one PCM chunk of an utterance. Scope: `submit`. Mutating.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"asr.pcm","params":{}}'
```

**Parameters**

Not declared here: the payload is owned by `crates/eixd/src/asr.rs`. The example above shows only the
mandatory shape; read that module for the fields.

**Response**

Payload owned by `crates/eixd/src/asr.rs`; fetch it with the method or read the module.

### `asr.finish`

Finish an utterance and transcribe it. Scope: `submit`. Mutating.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"asr.finish","params":{}}'
```

**Parameters**

Not declared here: the payload is owned by `crates/eixd/src/asr.rs`. The example above shows only the
mandatory shape; read that module for the fields.

**Response**

Payload owned by `crates/eixd/src/asr.rs`; fetch it with the method or read the module.

### `asr.cancel`

Cancel an in-flight utterance. Scope: `submit`. Mutating.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"asr.cancel","params":{}}'
```

**Parameters**

Not declared here: the payload is owned by `crates/eixd/src/asr.rs`. The example above shows only the
mandatory shape; read that module for the fields.

**Response**

Payload owned by `crates/eixd/src/asr.rs`; fetch it with the method or read the module.

### `asr.status`

Status of an utterance (null when unknown). Scope: `read`. Read-only.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"asr.status","params":{}}'
```

**Parameters**

Not declared here: the payload is owned by `crates/eixd/src/asr.rs`. The example above shows only the
mandatory shape; read that module for the fields.

**Response**

Payload owned by `crates/eixd/src/asr.rs`; fetch it with the method or read the module.

### `voice.refine`

Rewrite a dictated prompt with the configured model. Scope: `approve`. Mutating.

```bash
curl -s "$EIX/rpc" \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"id":1,"jsonrpc":"2.0","method":"voice.refine","params":{}}'
```

**Parameters**

Not declared here: the payload is owned by `crates/eixd/src/asr.rs`. The example above shows only the
mandatory shape; read that module for the fields.

**Response**

Payload owned by `crates/eixd/src/asr.rs`; fetch it with the method or read the module.

## Notifications

Delivered on the Unix socket, on the TCP stream, and as `data:` frames on `GET /events`.

| Method | Payload |
| --- | --- |
| `session.event` | An [Event](#event): one persisted unit of session history |
| `session.updated` | The whole `Session` after any change |
| `session.deleted` | `{session_id}` |
| `session.reset` | `{session_id}` after `context.clear` |
| `turn.completed` | Turn summary; what `session.wait` returns in `turn` |
| `model.updated` | `{model, default}` |
| `integration.updated` | `IntegrationState` |
| `plugin.settings.changed` | `{plugin, values}` |
| `config.warning`, `config.error` | `{message}` |
| `stream.lagged` | The subscriber fell behind; re-read with `session.events` |

Event `kind` values are `user_message`, `assistant_message`, `tool_call`, `tool_result`,
`patch_proposed`, `patch_applied`, `patch_rejected`, `patch_conflict`, `approval_required`,
`approval_resolved`, `input_required`, `input_answered`, `snapshot`, `process_started`,
`process_exited`, `status_changed`, `context_compacted`, `context_pinned`, `context_dropped`,
`context_cleared`, `mode`, `permission_evaluated`, `error`, `integration` and `revert`.

## Data model

### Session

| Field | Type | Notes |
| --- | --- | --- |
| `id` | string | Opaque, stable |
| `name` | string | Display name |
| `cwd` | string | Absolute working directory |
| `status` | string | `idle`, `running`, `awaiting_approval`, `awaiting_input`, `error`, `paused` |
| `model` | string? | Pinned model for normal turns |
| `plan_model` | string? | Pinned model for Plan-mode turns |
| `parent_id` | string? | Fork or sub-agent parent |
| `forked_from_seq` | integer? | Copied history boundary, exclusive |
| `worktree` | string? | Bound git worktree |
| `origin` | string | `user`, `fork` or `agent` |
| `mode` | string | `chat`, `plan`, `build`, `auto` or `full` |
| `agent` | string? | Markdown-defined primary agent |
| `archived` | boolean | Hidden from the default list |
| `created_at`, `updated_at` | integer | Epoch milliseconds |

### Event

| Field | Type | Notes |
| --- | --- | --- |
| `session_id` | string | Owner |
| `seq` | integer | Monotonic per session |
| `ts` | integer | Epoch milliseconds |
| `kind` | string | See the list above |
| `payload` | object | Shape depends on `kind`; text events use `{text}` |

### Supporting types

| Type | Fields |
| --- | --- |
| `TodoItem` | `content`, `status` (`pending`, `in_progress`, `completed`, `cancelled`) |
| `Schedule` | `id`, `session_id`, `kind`, `prompt`, `interval_secs`, `next_at`, `created_at` |
| `ApprovalInfo` | `session_id`, `session_name`, `approval_id`, `kind`, `tool`, `summary`, `agent_name?`, `created_ms` |
| `ProcessInfo` | `id`, `session_id`, `command`, `cwd`, `pid`, `status`, `exit_code?`, `started_ms`, `ended_ms?`, `bytes`, `truncated` |
| `ModelInfo` | `id`, `api_model?`, `name`, `provider`, `default`, `variants`, `input_cost?`, `output_cost?`, `context_tokens?` |
| `ClientToken` | `id`, `name`, `scope`, `created_at`, `last_used_at`, `revoked` |
| `ShareInfo` | `id`, `session_id`, `url`, `created_at`, `last_used_at`, `active` |
| `IntegrationState` | `session_id`, `status`, `stage?`, `base_branch?`, `error?`, `log_path?`, `ready_at?`, `next_retry_at?`, `attempts`, `merged_commit?`, `worktree_disabled`, `updated_at` |
| `PluginInfo` | `name`, `version`, `description`, `enabled`, `command`, `state`, `tools`, `commands`, `hooks`, `ui`, `rpc`, `events` |
| `McpServerInfo` | `name`, `enabled`, `command`, `tools`, `resources`, `prompts`, `error?` |
| `AgentSpec` | `name`, `description`, `prompt`, `role`, `model?`, `builtin`, `source?` |
| `ProviderAuthInfo` | `key`, `name`, `kind`, `authenticated`, `source` |
| `PluginLogEntry` | `seq`, `plugin`, `timestamp_ms`, `level`, `message` |

## Limits

| Limit | Value |
| --- | --- |
| Batch size on `/rpc` | 128 requests |
| `session.events` page | 5000 events maximum |
| `session.wait` timeout | 86400 seconds maximum |
| `session.timeline` limit | 1–1000, default 100 |
| `session.input_history` limit | 1–1000, default 500 |
| `plugin.logs` limit | 1–500, default 500 |
| REST `limit` | 1–200, default 50 |
| Idempotency replay | 10 minutes, 4096 entries |
| Pairing code | 5 minutes, single use, 20 failed attempts per minute per address |
| Protocol version | 1 |

## See also

- [HTTP API and SDK](./http-api.md) — configuration of the listeners, SSE details, TypeScript client
- [Permissions](./permissions.md) — how modes and rules turn into approvals
- [Plugins](./plugins.md) — plugin manifest, UI surfaces and settings schema
- [Voice](./voice.md) — ASR backends and the refine pass
- `crates/eix-core/src/protocol.rs` — the authoritative types
