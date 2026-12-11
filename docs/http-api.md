# HTTP API and SDK

For the full method-by-method reference (parameters, results, scopes, error codes), see
[API reference](./api-reference.md).

Besides its Unix socket, the daemon can listen on TCP and HTTP. Frontends (TUI, CLI, Neovim,
third-party scripts) all speak the same JSON-RPC methods, defined in
`crates/eix-core/src/protocol.rs`.

## 1. Enabling the listeners

```toml
[server]
tcp = "127.0.0.1:7420"   # newline-delimited JSON-RPC
http = "127.0.0.1:7421"   # JSON-RPC + SSE
token = "<shared-secret>"
public_url = "https://eix.example.com"  # optional: base URL for /share links
```

Whenever `tcp` or `http` is non-empty, `token` is required. An empty string disables the
corresponding listener. `/share` needs `http`; `public_url` is the hostname guests should use
(for example a TLS reverse proxy or an SSH-tunnel address).

Connecting a client:

```bash
eix --tcp 127.0.0.1:7421 --token "$EIX_TCP_TOKEN"
```

The equivalent environment variables are `EIX_TCP` and `EIX_TCP_TOKEN`.

## 2. Endpoints

| Method | Path                              | Auth                                       | Purpose                                                           |
| ---    | ---                               | ---                                        | ---                                                               |
| `GET`  | `/health`                         | no                                         | Returns `{{"ok":true,"version":"…"}}`; use it for liveness checks |
| `GET`  | `/openapi.json`                   | no                                         | OpenAPI document, ready for code generators                       |
| `POST` | `/pair`                           | no (exchanges a one-time code for a token) | Pairing                                                           |
| `GET`  | `/stats`                          | yes                                        | Aggregate statistics                                              |
| `GET`  | `/events`                         | yes                                        | SSE event stream                                                  |
| `POST` | `/rpc`                            | yes                                        | Every JSON-RPC call                                               |
| `POST` | `/asr/<utterance>/pcm`            | yes                                        | Speech chunk upload, see [Voice input](./voice.md)                |
| `GET`  | `/share/<share>`                  | no                                         | Share login and chat page                                         |
| `POST` | `/share/<share>/login`            | no (password)                              | Exchange the share password for a cookie                          |
| `GET`  | `/share/<share>/api/session`      | share cookie                               | Session name, status and mode                                     |
| `GET`  | `/share/<share>/api/messages`     | share cookie                               | Projected user/assistant history and image URLs                   |
| `POST` | `/share/<share>/api/prompt`       | share cookie                               | Submit a guest prompt                                             |
| `GET`  | `/share/<share>/api/image/<blob>` | share cookie                               | Image attached to a shared message                                |

Two headers authenticate a request: `Authorization: Bearer <token>` or `X-Eix-Token`.

`/pair` is the only write endpoint that is deliberately unauthenticated: the one-time pairing code
is itself the credential, so a client does not need the token first. Its request body is read
before the auth check.

## 3. One RPC call

```bash
curl -s http://127.0.0.1:7421/rpc \
  -H "Authorization: Bearer $EIX_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"jsonrpc":"2.0","id":1,"method":"session.list","params":{}}'
```

Responses follow JSON-RPC 2.0: success carries `result`, failure carries `error` with a `code`.
Method names and parameter shapes are authoritative in `crates/eix-core/src/protocol.rs`, and
`/openapi.json` lists the same set.

`/rpc` also accepts a JSON array of up to 128 requests and answers with one response per entry, in
request order. Calls run sequentially on the same connection, so a `session.create` followed by a
`prompt.submit` for the new id works in one round trip. A malformed or empty batch is rejected with
`400`; entries that fail at the RPC layer still return their own `error` object.

### Driving sessions from an agent

`prompt.submit` returns a `turn_id` and starts the turn asynchronously. Instead of polling
`session.get`, call `session.wait` with that `turn_id`: it blocks until the turn emits
`turn.completed` and returns the session plus the completion payload (`cancelled`, `error`, `cost`,
`duration_ms`, `rounds`). `timeout_secs` caps the wait (clamped to one day) and sets `timed_out`
when the deadline passes; `stop_on_attention` returns early when the session needs a human
(approval, question, error) so a driver without an approval UI does not block forever.

```bash
curl -s http://127.0.0.1:7421/rpc -H "Authorization: Bearer $TOKEN" -H 'content-type: application/json' -d '[
  {"id":1,"method":"session.create","params":{"name":"task-1","cwd":"/work/repo"}},
  {"id":2,"method":"prompt.submit","params":{"session_id":"S","text":"run the tests"}},
  {"id":3,"method":"session.wait","params":{"session_id":"S","turn_id":"T","timeout_secs":900}}
]'
```

Read results back with `session.events` (paged with `before_seq`/`limit`) or the `/events` stream.

### REST facade (`/api/v1`)

For callers that prefer resources and status codes over JSON-RPC, `/api/v1` exposes the same
methods with standard HTTP semantics. Both surfaces call the same daemon dispatch, so they cannot
drift; `/rpc` remains the escape hatch for anything not listed here.

| Method   | Path                                            | Status | Purpose                                                                      |
| ---      | ---                                             | ---    | ---                                                                          |
| `GET`    | `/api/v1/health`                                | 200    | Liveness (no auth)                                                           |
| `GET`    | `/api/v1/sessions`                              | 200    | `{items, next_cursor}`; `?include_archived=1`, `?limit=1-200`, `?cursor=`    |
| `POST`   | `/api/v1/sessions`                              | 201    | Create; `Location` points at the new session                                 |
| `GET`    | `/api/v1/sessions/{id}`                         | 200    | One session                                                                  |
| `PATCH`  | `/api/v1/sessions/{id}`                         | 200    | `{"name"}` or `{"mode"}`                                                     |
| `DELETE` | `/api/v1/sessions/{id}`                         | 204    | Delete (409 while running)                                                   |
| `GET`    | `/api/v1/sessions/{id}/events`                  | 200    | Persisted events; `after_seq`, `before_seq`, `limit`                         |
| `GET`    | `/api/v1/blob/{id}/{blob}`                      | 200    | Raw image bytes; only blobs that session references                          |
| `POST`   | `/api/v1/sessions/{id}/prompts`                 | 202    | `{"text","images","origin?"}`; returns `turn_id`; `origin` stays out of the body for a local prompt |
| `DELETE` | `/api/v1/sessions/{id}/prompts`                 | 200    | Cancel the turn and drop the queue                                           |
| `POST`   | `/api/v1/sessions/{id}/wait`                    | 200    | Block until settled; same body as `session.wait`                             |
| `GET`    | `/api/v1/sessions/{id}/approvals`               | 200    | Pending approvals                                                            |
| `POST`   | `/api/v1/sessions/{id}/approvals/{approval_id}` | 200    | `{"decision","reason","scope"}`                                              |
| `GET`    | `/api/v1/stats`                                 | 200    | Aggregate statistics                                                         |
| `GET`    | `/api/v1/models`                                | 200    | Model catalog                                                                |
| `GET`    | `/api/v1/methods`                               | 200    | Every RPC method, its scope and its REST route; `?prefix=session.` filters   |
| `GET`    | `/api/v1/methods/{method}`                      | 200    | Params/result schema, a callable RPC example and a `curl` for the REST route |

Failures are RFC 9457 `application/problem+json` bodies: `type`, `title`, `status`, `detail`, plus
`code` (the stable RPC error code). Statuses are `400` (invalid params/JSON), `401`, `403`, `404`
(`not_found`), `405` (path exists, wrong method — the `Allow` header lists the methods), `409`
(`busy`) and `429` (with `Retry-After`).

Send `Idempotency-Key: <value>` on a mutation to retry it safely: the daemon replays the first
result for ten minutes with `Idempotent-Replayed: true`, so a timed-out `POST /prompts` never
submits twice.

Pagination: `GET /sessions` returns at most `limit` (default 50) sessions. Pass `next_cursor` back
as `cursor` until it is `null`.

### Discovering the API

Two routes make the daemon self-describing, so a client can be written without reading this file:

```bash
curl -s http://127.0.0.1:7421/api/v1/methods -H "Authorization: Bearer $TOKEN"
curl -s http://127.0.0.1:7421/api/v1/methods/prompt.submit -H "Authorization: Bearer $TOKEN"
```

The collection answers `{count, documented, methods, rest}`. Each entry carries `name`, `group`,
`summary`, the `scope` the token needs, whether it `mutating`, and the REST routes that map to it.
`rest` is the whole route table inverted, so a client that prefers resources can see which URL
reaches which method. `documented` counts the entries that carry full schemas.

The single-method answer adds `params_schema` and `result_schema` (JSON Schema, derived from the
DTOs in `crates/eix-core/src/protocol.rs`), an `rpc` example body to copy, `errors` with the
statuses that apply, and `rest_example` with a ready `curl` when a REST route exists. An unknown
name is a `404` problem.

The catalog is declared in `crates/eixd/src/api_catalog.rs`. Two tests keep it honest: every listed
name must exist as a dispatch arm in `server.rs`, and every documented entry must carry both
schemas. Methods whose payload belongs to a subsystem with no stable struct (plugins, ASR) are
listed with `documented: false` and a `source` pointer instead of a guessed schema.

### Token scopes

The configured `[server] token` is the owner credential and holds `full`. Pairing codes carry a
scope (`read`, `submit`, `approve`, `full`, default `full` so existing tools keep working) and the
redeemer may narrow it but
never widen it:

- `read` — list and inspect sessions, events, diffs, todos, stats and models.
- `submit` — everything `read` allows, plus creating sessions, submitting prompts and cancelling
  turns.
- `approve` — everything `submit` allows, plus answering approvals, running shell tools and
  spawning sub-agents.
- `full` — everything `approve` allows, plus minting and revoking pairing codes, creating shares
  and reloading daemon configuration.

Mint a code at the desired level with `pair.create` (`{"name":"ci","scope":"read"}`); `POST /pair`
accepts an optional `scope` that can only lower it.

```bash
B=http://127.0.0.1:7421/api/v1
H="Authorization: Bearer $TOKEN"
id=$(curl -s $B/sessions -H "$H" -H 'content-type: application/json' \
  -d '{"name":"task-1","cwd":"/work/repo"}' | jq -r .id)
turn=$(curl -s $B/sessions/$id/prompts -H "$H" -H 'content-type: application/json' \
  -d '{"text":"run the tests"}' | jq -r .turn_id)
curl -s $B/sessions/$id/wait -H "$H" -H 'content-type: application/json' \
  -d "{\"turn_id\":\"$turn\",\"timeout_secs\":900}"
```

HTTP and TCP hold the same RPC surface as the Unix socket except for what stays with the owner:
`shell.run`, `pair.create` / `pair.list` / `pair.revoke` and `share.create` / `share.list` /
`share.stop` are refused with `forbidden`, a session may not be created or `cd`-ed outside the
daemon's workspace, and a `full`-mode session cannot be created, imported, forked, rewound or
prompted over them. Keep `[server] http` bound to a trusted interface anyway: within that surface
the bearer token is the only gate.

## 4. Subscribing to events

`GET /events` returns `text/event-stream`. Repeat the `session_id` query parameter to filter;
without it you receive every event.

```bash
curl -N http://127.0.0.1:7421/events?session_id=s-123 \
  -H "Authorization: Bearer $EIX_TOKEN"
```

Filter semantics: events for sessions in the list arrive, and so do global notifications. Frames
are separated by a blank line and a single frame may be split across TCP segments, so parse on
frame boundaries, never on chunk boundaries.

## 5. Share links

`/share` in the TUI (or the local-only `share.create` RPC) mints a browser link for one session:

```json
{
  "id": "sh_…",
  "session_id": "s-…",
  "url": "https://eix.example.com/share/sh_…",
  "password": "abcd-efgh-jkmn-pqrs",
  "created_at": 1760000000000,
  "warning": null
}
```

The password is shown once and is stored only as a salted SHA-256 hash. Creating a new share for
the same session revokes the previous one. `share.stop` accepts either `share_id` or `session_id`;
`share.list` reports active and revoked links without the password. All three RPC methods are
local-only: a paired client cannot mint, enumerate or revoke shares.

Guests open the URL, enter the password, and receive an `HttpOnly; SameSite=Lax` cookie scoped to
`/share/<share>`. Login failures are rate-limited. The page renders only `user_message` and
`assistant_message` text and attached images; tool calls, tool output, reasoning and system context
are never sent. Images reference an authenticated blob endpoint, so local paths and raw bytes stay
inside the daemon (legacy inline images are sent as data URIs). Prompts go through the session's
normal queue, so its mode and permission rules still apply. A full-mode session refuses guest
prompts because a browser guest is not the local owner.

Revoking a share invalidates existing cookies immediately. Restarting the daemon clears browser
login sessions (guests log in again) while the share password stays valid until revoked.

## 6. Client SDKs

### Rust

`crates/eix-sdk` is a thin wrapper over this HTTP surface. After `Client::new(base, token)`:

| Method                            | Purpose                                         |
| ---                               | ---                                             |
| `health()`                        | Liveness                                        |
| `stats()`                         | Statistics                                      |
| `sessions(include_archived)`      | Session list                                    |
| `create_session(&params)`         | Create a session                                |
| `set_mode(session_id, mode)`      | Change the execution mode                       |
| `set_interrupt(session_id, policy)`| Choose when cards may interrupt                 |
| `submit(&params)`                 | Submit one user turn                            |
| `wait(&params)`                   | Block until a session settles or needs a human  |
| `cancel(session_id)`              | Cancel the current turn                         |
| `approve(&params)`                | Answer an approval request                      |
| `projects()`                      | Projects and their workload                     |
| `project_coordinator(project_id)` | The project's coordinator session               |
| `project_inbox(project_id)`       | Pending approvals, writes and questions         |
| `create_task(&params)`            | Create a routed task                            |
| `tasks(project_id)`               | List a project's tasks                          |
| `assign_task(&params)`            | Route a task to a session                       |
| `cancel_task(task_id)`            | Cancel a task                                   |
| `request(method, params)`         | Any method, returning `Value`                   |
| `request_typed::<P, T>(…)`        | The same call, typed                            |
| `events(&[session_id])`           | Returns an `EventStream`                        |

`Client` is cheap to clone and shares a request counter and connection pool internally.
`EventStream` is an async stream that yields parsed events frame by frame; it buffers raw bytes
until a frame boundary is complete, so a UTF-8 character split across segments is never truncated.

Errors fall into three cases: `Unauthorized` (401), `Status { status, body }` (any other non-2xx),
and `Rpc { code, message }` (protocol-level failure). An incomplete frame yields
`IncompleteEvent`, which usually means the connection closed mid-frame.

### Go

`clients/go` is a dependency-free module (`github.com/zetatez/eix/clients/go`) that uses the
standard library for HTTP and SSE. After `eix.New(base, token)`:

| Method                                | Purpose                                                 |
| ---                                   | ---                                                     |
| `Health(ctx)` / `OpenAPI(ctx)`        | Liveness and the OpenAPI document (no token)            |
| `Stats(ctx)`                          | Statistics                                              |
| `Pair(ctx, code, name)`               | Redeem a one-time pairing code                          |
| `Sessions(ctx, includeArchived)`      | Session list                                            |
| `Session(ctx, id)`                    | One session by id                                       |
| `Attach(ctx, id, tail)`               | Session plus its recent events, queued prompts and goal  |
| `CreateSession(ctx, params)`          | Create a session                                        |
| `Prompt(ctx, id, text, images)`       | Submit one user turn                                    |
| `Wait(ctx, id, opts)`                 | Block until the session settles                         |
| `SetMode` / `SetInterrupt`            | Session policy                                          |
| `Rename(ctx, id, name)`               | Pin a session name                                      |
| `Approvals(ctx, id)`                  | Pending approval cards                                  |
| `Approve` / `Always` / `Deny`         | Answer an approval request                              |
| `Answer` / `RespondInput`             | Answer the model's questions                            |
| `Events(ctx, ids...)`                 | SSE reader; `Next()` returns one notification at a time |
| `PromptStream(ctx, id, text, images)` | Events for one prompt, ending at `turn.completed`       |
| `RPC(ctx, method, params, out)`       | Any method, typed or raw                                |

`SetInterrupt` controls both how eagerly a card may pull the user's focus and
whether the agent may ask at all. It is stored on the session.

### TypeScript

For the TypeScript client, see `clients/ts/README.md`.

## 7. Security

- `token` is the only credential and grants full control of the daemon: it can approve writes and
  read every session. Do not ship it in frontend code or shared scripts.
- Listeners bind to `127.0.0.1` by default. For cross-machine access put the daemon behind an SSH
  tunnel or a reverse proxy; never expose it directly to the internet.
- After `/pair` issues a token, older tokens stay valid. Rotate by changing the config and
  restarting the daemon.
- A share link is a second, narrower credential: it only reaches one session and only the
  projected conversation. Treat the URL and password as sensitive, use HTTPS (`public_url` starting
  with `https://` marks the cookie `Secure`), and revoke with `/share stop` when the conversation is
  over.
