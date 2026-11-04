# Neovim

The Neovim frontend is [`eix.nvim`](https://github.com/zetatez/eix.nvim). It follows
[opencode.nvim](https://github.com/nickjvandyke/opencode.nvim): keep the agent's own terminal UI and
add the editor glue around it.

`eix.nvim` never draws a chat transcript and never embeds a terminal. `eixd` owns sessions, the event
log, tools, approvals and context; the TUI owns streaming, diffs and approval review. Neovim is one
more daemon client: it submits prompts, forwards attention events to `vim.notify`, and opens the real
`eix` TUI in its own terminal window.

```text
Neovim ──(JSON-RPC, one connection)──┐
                                     ├── eixd ── SQLite event log ── providers / tools
eix TUI ─(newline JSON-RPC)──────────┘
```

Because the daemon is shared, a prompt sent from Neovim shows up in the TUI window mid-turn, and a
session started in the TUI is the same session Neovim picks up. Closing either window leaves the
daemon and a running turn alone.

## 1. What the plugin does

| Action                             | Effect                                                                 |
| ---                                | ---                                                                    |
| `:EixAsk` / `<Plug>(EixAsk)`       | Floating prompt at the cursor, context placeholders expanded on submit |
| `:EixSelect` / `<Plug>(EixSelect)` | Picker: common prompts, free-form ask, or open the TUI                 |
| `:Eix` / `<Plug>(EixToggle)`       | Open the TUI in a terminal window, or close that window again          |
| `<Plug>(EixOperator)`              | `g@` operator that sends the motion/visual range as `@this`            |
| statusline                         | `icon eix · session · mode · model`                                    |
| notifications                      | Approvals, questions, turn errors and stream gaps go to `vim.notify`   |

Approvals, models, agents, modes, forks, rewind and background processes stay in the TUI. The plugin
does not duplicate those pickers; it tells you that something is waiting.

## 2. Requirements

- Neovim 0.11 or newer.
- `eix` on `PATH`, or `eix_cmd` configured.
- A daemon. With `auto_start` (default) the plugin runs `eix status --json`, which starts the daemon
  when it is not already running.
- A terminal emulator (`st`, `kitty`, `ghostty`, `wezterm`, `alacritty`, `foot`, `konsole`,
  `gnome-terminal`, `xterm`) or `tmux`, for the TUI window.
- Optional: `fzf` plus `fzf-lua` for a fuzzy `select()`; otherwise `vim.ui.select` is used.
- Optional on X11: `wmctrl`, so `:Eix` can find the TUI window by title and close it. Without it
  `:Eix` only ever opens a new window. `xdotool` is a fallback for closing a window whose TUI
  process cannot be found.

## 3. Setup and keymaps

```lua
{
  "zetatez/eix.nvim",
  config = function()
    require("eix").setup()
  end,
  keys = {
    { "<leader>s", "<Plug>(EixAsk)", mode = { "n", "x" }, desc = "Ask eix…" },
    { "<leader>o", "<Plug>(EixSelect)", mode = { "n", "x" }, desc = "Select eix…" },
    { "<leader>t", "<Plug>(EixToggle)", desc = "Toggle eix TUI" },
  },
}
```

Commands and `<Plug>` mappings exist without `setup()`; `setup()` only merges options.

| Mapping               | Mode | Effect                                           |
| ---                   | ---  | ---                                              |
| `<Plug>(EixAsk)`      | n    | Ask about the current line, pre-filled `@this: ` |
| `<Plug>(EixAsk)`      | x    | Leave visual mode, ask about the selection       |
| `<Plug>(EixSelect)`   | n, x | Prompt picker                                    |
| `<Plug>(EixToggle)`   | n    | Toggle the TUI window                            |
| `<Plug>(EixOperator)` | n    | `g@` operator, sends `@this`                     |

`<Plug>(EixAsk)` pre-fills `@this: `, so the current line or visual range is attached unless you
delete it. `<CR>` submits, `<Esc>` and `<C-c>` cancel.

To send a range without the float:

```lua
vim.keymap.set("n", "<leader>go", "<Plug>(EixOperator)", { desc = "Send range to eix" })
-- then <leader>go ip, <leader>go G, <leader>go i{
```

Use the API when the prompt is not `@this`:

```lua
vim.keymap.set("n", "go", function()
  return require("eix").operator("Explain @this")
end, { expr = true, desc = "Explain range with eix" })
```

## 4. Commands

| Command             | Description                                      |
| ---                 | ---                                              |
| `:Eix [session_id]` | Toggle the TUI window; with an id, that session. |
| `:EixAsk [text]`    | Open the ask float, optionally pre-filled.       |
| `:EixSelect`        | Open the prompt picker.                          |

`:EixAsk` is range-aware:

```vim
:'<,'>EixAsk
:10,20EixAsk why is this slow?
```

The text reaches the float unchanged except for one rule: a non-empty argument that does not contain
an `@` is prefixed with `@this: `, so the command range (or the current line) gets attached. With no
argument the float opens with `@this: ` already in the buffer. To send a prompt without context,
delete the prefix or call `require("eix").prompt(text, { context = false })`.

## 5. The ask float

`ask()` opens a cursor-relative float: `ask.width` (default `0.4`) of the editor width, clamped to at
least 24 columns and to the editor width minus 8, and one to five lines high. It sits above the
cursor when there is room and below it otherwise. On submit the text is expanded with
[context placeholders](#8-context-placeholders) and sent with `prompt.submit` to the session for the
current [workspace](#7-workspace). Called while a float is already open, `ask()` cancels it first so
context is captured from the editor window, not from the float.

```lua
require("eix").ask("@this: what does this do?")
require("eix").ask() -- empty prompt
```

Overlapping turns are handled at two levels. When the daemon accepts a prompt behind a running turn
it answers `queued: true` with an empty `turn_id`; the run folds it in at its next step or starts it
when the turn ends, and the plugin opens the TUI window (once per session) while the turn streams.
When the daemon answers `busy` instead (an integration owns the session, for example) the plugin
keeps a per-session queue and reports `eix: queued · N prompt(s) waiting`. That queue is flushed one
prompt at a time on `turn.completed`, on `session.updated` with no status or `idle`, and after a
reconnect. `session.deleted` drops it, and a prompt that can never be delivered is dropped with an
error instead of stalling the queue. `prompt()` and the operator mapping share this path.

## 6. The TUI terminal

`eix` is a full-screen TUI, so it runs in its own terminal window rather than inside Neovim. The
launcher is picked in this order:

1. `terminal.cmd`, when configured. Forces that terminal.
2. `tmux new-window` when Neovim runs inside tmux.
3. `terminal.prefer`: the first entry that is installed.
4. The terminal Neovim itself runs in (process tree, then environment hints), then the default order:
   `st`, `kitty`, `ghostty`, `wezterm`, `alacritty`, `foot`, `konsole`, `gnome-terminal`, `xterm`.

Pin an order when detection does not fit:

```lua
require("eix").setup({
  terminal = { prefer = { "kitty", "st" } }, -- first installed wins
})
```

`terminal.cmd` is a command prefix followed by `sh -c <script>`, so any terminal works:

```lua
require("eix").setup({
  terminal = { cmd = { "ghostty", "-e" } },
})
```

The spawned command carries the daemon flags the plugin resolved, then the session:

```sh
st -T 'eix · project' -e sh -c "cd /path/to/project && printf '\033]2;eix · project\007' && exec eix --socket /run/user/1000/eix.sock tui --session <id>"
```

Consequences worth knowing:

- **Same daemon, same directory.** The window starts in the session's `cwd` and is pointed at the
  same endpoint (`--socket`, or `--tcp` + `--token`), so the TUI and Neovim see one session.
- **Toggle, not launcher.** The window title is `eix · <session name>`, falling back to the directory
  name (then `eix`). `:Eix` matches titles with `tmux list-windows` inside tmux, otherwise with
  `wmctrl -l`; a match is closed, otherwise a window is spawned. Closing runs `tmux kill-window`, or
  sends `kill -TERM` to the TUI processes behind the window, falling back to `xdotool windowclose`
  / `wmctrl -i -c` when no TUI process is found. Only the TUI goes away: the daemon and a running turn keep
  going. `open()` always spawns; `auto_open` spawns at most once per session.
- **Detached on purpose.** The terminal is started from a short-lived `sh -c '<argv> &'`, which
  reparents it to init. Window managers with a "swallow" patch (dwm and its forks) otherwise hide the
  terminal that runs Neovim when a new window descends from it.
- **No display, no window.** Without `DISPLAY`, `WAYLAND_DISPLAY` or tmux, and without
  `terminal.cmd`, `open()` reports `no display available to open a terminal` instead of spawning
  something that cannot show.

## 7. Workspace

Sessions, the TUI and `@diff` use the directory of the file in the current buffer, not Neovim's
working directory:

- file inside a git repository: the repository root (`git rev-parse --show-toplevel`)
- file outside git: the file's own directory
- no file, or a buffer with a `buftype` (scratch, terminal, help): Neovim's working directory

So `:Eix` from `lua/eix/ui/ask.lua` starts eix at the repository root even if Neovim was started
elsewhere. The plugin reuses the most recently updated session whose `cwd` matches; when there is
none it creates one named after the directory. Pass `cwd` to `prompt()` or `open()` to override,
`force_new = true` to skip session reuse, and `session` as an id or a session table to target one.

## 8. Context placeholders

Expanded on submit, before the prompt reaches the daemon:

| Placeholder    | Content                                                                    |
| ---            | ---                                                                        |
| `@this`        | Current line, or the active/visual range                                   |
| `@buffer`      | Whole current buffer, with a path and line range header                    |
| `@buffers`     | Paths of loaded, listed file buffers                                       |
| `@diagnostics` | Diagnostics for the buffer, filtered to the range                          |
| `@quickfix`    | File-backed quickfix entries                                               |
| `@visible`     | Text visible in the current tab page                                       |
| `@diff`        | Uncommitted `git diff` for the workspace (`HEAD` first, then the worktree) |

Placeholders only match on word boundaries, so `mail@this.example` and `@buffers2` are left alone.
Each expansion is capped by `context.max_lines` (300) and `context.max_bytes` (60000). Disable one
with:

```lua
require("eix").setup({
  context = { placeholders = { ["@diff"] = false } },
})
```

Context always comes from the window you are editing, never from the TUI.

## 9. Statusline and notifications

```lua
vim.o.statusline = "%{%v:lua.eix_statusline()%} " .. vim.o.statusline
```

Renders `<icon> eix <name> <mode> · <model>`, and nothing while disconnected or before a session
is active. The icon follows the session status: `○` idle, `●` running, `⚠` awaiting approval,
`◐` awaiting input, `✗` error, `◌` paused.

Highlight groups: `EixStatusIdle` (Comment), `EixStatusRunning` (DiagnosticOk),
`EixStatusAttention` (DiagnosticWarn, shared by approval and input), `EixStatusError`
(DiagnosticError), `EixStatusPaused` (DiagnosticInfo), `EixStatusName` (Title), `EixStatusMeta`
(Comment). They are re-applied on `ColorScheme`.

`vim.notify` reports `tool.approval_required` and `patch.proposed` (WARN, naming the tool or path and
the summary), `input.required` (WARN), `turn.completed` with an error (ERROR), `stream.lagged` (WARN,
with the number of skipped events), `config.error` (ERROR) and `integration.attention` (WARN). Turn
events for other sessions update the session list but not the statusline. `notifications = false`
silences all of it.

## 10. Lua API

```lua
local eix = require("eix")

eix.setup(opts)              -- merge options; safe to call again
eix.ask(default?, range?)    -- floating prompt, submits through prompt()
eix.prompt(text, opts?)      -- expand placeholders, then prompt.submit
eix.operator(text)           -- returns "g@"; sets operatorfunc
eix.operator_range(kind?)    -- range covered by the last g@ motion
eix.select()
eix.open(opts?, cb?)         -- always spawn a terminal
eix.toggle(opts?, cb?)       -- open, or close the existing window
eix.statusline()
```

`prompt()` options: `session` (id or table), `cwd`, `force_new`, `range`, `context = false` to skip
expansion, `open = false` to suppress the TUI window. Empty or whitespace-only text is ignored.
`ask()` takes a pre-filled string and an optional range. `operator_range(kind?)` returns `nil` when
the motion marked no range; `kind` is `char` (default), `line` or `block`. `open()` also takes `once`.
`toggle()`'s callback gets `(err?, closed?)`.

```lua
eix.prompt("@this: extract this into a function", { range = eix.operator_range("line") })
eix.prompt("run the test suite", { open = false })
eix.open({ cwd = "~/src/other-project" })
```

Without `session`, the newest session whose `cwd` matches the workspace is reused, and one is
created when there is none.

## 11. Events and autocmds

```lua
local events = require("eix.events")

local off = events.on("turn.completed", function(params) end)
events.on("message.delta", function(params) end)
events.on("event:patch_applied", function(event) end)
off()
```

| Name                                 | Payload                              |
| ---                                  | ---                                  |
| any notification method              | `params`                             |
| `notification`                       | the whole `{method, params}` message |
| `event` / `event:<kind>`             | a persisted `session.event`          |
| `connected` / `disconnected`         | `hello` result / reason string       |
| `lagged`                             | `stream.lagged` params               |
| `session:active` / `session:created` | a session table                      |

`User` autocmds fire for everything except token deltas, with `data = {method, params}`: `EixEvent`
(all), `EixTurnCompleted`, `EixApprovalRequired`, `EixPatchProposed`, `EixInputRequired`,
`EixSessionUpdated`, `EixStreamLagged`, `EixSessionEvent`. Use `events.on("message.delta", …)`
for streaming.

## 12. Configuration

```lua
require("eix").setup({
  eix_cmd = "eix",        -- string or argv table
  endpoint = nil,         -- unix path or "tcp://host:port"
  socket = nil,           -- explicit unix socket; wins over endpoint
  token = nil,            -- token for a TCP endpoint
  auto_start = true,      -- discover/start through `eix status --json`
  auto_reconnect = true,  -- 500 ms → 30 s backoff
  request_timeout = 0,    -- milliseconds; 0 disables
  auto_open = true,       -- open the TUI after a prompt (once per session)
  notifications = true,
  terminal = { cmd = nil, prefer = nil },
  ask = { width = 0.4 },
  select = { prompts = { ["Review this"] = "Review @this for correctness and readability" } },
  context = { max_lines = 300, max_bytes = 60000, placeholders = {} },
})
```

Options are merged into the defaults, and `select.prompts`, `context.placeholders` and `terminal` merge
key by key. The built-in prompts are `Add tests`, `Document this`, `Explain this`, `Fix diagnostics`,
`Implement this`, `Optimize this` and `Review this`; the picker adds `Ask freely…` first and
`Open eix` last, and sorts the prompts by name.

Endpoint resolution order: `socket`, `endpoint`, `EIX_TCP`, `EIX_SOCKET`, the default socket
(`$XDG_RUNTIME_DIR/eix.sock`, `~/Library/Caches/eix/eix.sock` on macOS, `~/.cache/eix/eix.sock`,
then `/tmp/eix-<user>.sock`), then `eix status --json`. For a remote daemon:

```lua
require("eix").setup({
  endpoint = "tcp://127.0.0.1:7420",
  token = "<token from `eix pair`>",
})
```

The token from configuration or `EIX_TCP_TOKEN` is also forwarded to the spawned TUI. After a reconnect
the plugin re-runs `hello` and `session.subscribe`; it never retries after a manual close. Older
configurations with `chat = { auto_open = … }` or `window = { … }` are migrated: `chat.auto_open` becomes
`auto_open` and the rest is dropped.

## 13. Health and tests

```sh
:checkhealth eix
tests/run.sh                 # EIX_BIN=/path/to/eix tests/run.sh
```

`checkhealth` covers the Neovim version, the `eix` binary, the resolved endpoint, the chosen
terminal, whether `:Eix` can close a window (tmux or `wmctrl`), `eix status --json` (daemon endpoint,
pid, version, protocol), a live `hello` handshake and the plugin's own connection state.
`tests/run.sh` runs headless unit tests and an integration test that boots an isolated daemon
(`EIX_SOCKET`, `EIX_DATA_DIR`, `EIX_CONFIG` in a temp dir), connects, creates a session, builds and
spawns the TUI launcher with a stand-in terminal, then deletes the session.

## 14. Writing another client

Everything below is the daemon contract for editors other than Neovim. `eix.nvim` is the reference:
`lua/eix/rpc.lua` (transport), `lua/eix/discovery.lua` (endpoint), `lua/eix/client.lua` (connection
state), `lua/eix/queue.lua` (busy fallback).

### 14.1 Endpoint and transport

One connection per editor process. Newline-delimited JSON, UTF-8, one object per line; never send
multi-line JSON. Unix sockets are authenticated by filesystem permissions; TCP needs a token.

The default socket is `eix_core::config::socket_path()`: `$EIX_SOCKET`, then
`$XDG_RUNTIME_DIR/eix.sock`, then the platform cache dir (`~/Library/Caches/eix/eix.sock` on macOS),
then `$TMPDIR/eix-<user>.sock`. `eix status --json` connects to (starting it if needed) and reports
the live value as `daemon.endpoint` — a path or `tcp://<addr>` — so that command alone is enough for
discovery. `EIX_TCP` / `EIX_TCP_TOKEN` mirror `eix --tcp <addr> --token <token>`.

```toml
[server]
tcp = "127.0.0.1:7420"   # or: http = "127.0.0.1:7421" for HTTP/SSE
token = "<shared secret>"
```

```json
{"id":0,"method":"auth","params":{"token":"<shared secret>"}}
```

`auth` must be the first request on a TCP connection. Success returns
`{"id":0,"result":{"authenticated":true}}`; failure returns `unauthorized` and closes the connection.
The token is `server.token` or a per-client token minted by exchanging an `eix pair` code (the
daemon stores only its SHA-256; `eix pair list`, `eix pair revoke <id>`). HTTP/SSE is the other
transport; see [DESIGN.md](../DESIGN.md) §19.4.

### 14.2 Message format

```json
{"id":1,"method":"session.list","params":{}}
{"id":1,"result":{"sessions":[]}}
{"id":1,"error":{"code":"invalid_params","message":"unknown session"}}
```

Notifications carry no `id`:

```json
{"method":"turn.completed","params":{"session_id":"s-1","turn_id":"t-1","cancelled":false,"error":null,"usage":{},"cost":0.0,"duration_ms":4200,"rounds":2}}
```

Ids only increase within one connection. Ignore unknown notifications. `stream.lagged`
(`{"skipped":N}`) means the broadcast overflowed: refetch the missing `seq` values with
`session.events` before trusting a local transcript.

### 14.3 Call sequence

```text
connect
  -> auth                      (TCP only, first request, then wait for the response)
  -> hello                     check `protocol`, cache version/model
  -> session.list | session.create | session.attach
  -> session.subscribe         {session_ids:[...]}, or {} for every session
  -> prompt.submit
  -> session.event / message.delta / tool.* / turn.completed
  -> approval.respond / input.respond / prompt.cancel as needed
```

`session.subscribe` replaces the previous filter: an id list narrows it, an omitted field restores
every session, `[]` silences the connection. Subscribe to all sessions if you forward approvals or
want the statusline to react to others. A session has one turn at a time: `prompt.submit` during a
turn does not fail but returns `{"queued":true,"turn_id":""}` and emits `prompt.queued`
(`position`, `steering:true`). The running turn folds queued text in at its next step
(`prompt.steered`) or starts it when finished. `prompt.cancel` cancels the turn and drops the queue
(`prompt.cancelled`, with `dropped`). A prompt that cannot start emits `prompt.failed` with `error`.
`busy` still occurs when something other than a turn owns the session (an integration, for example),
which is why the plugin keeps a small fallback queue.

### 14.4 Requests

| Method                                             | Params                                                                      | Purpose                                                                                     |
| ---                                                | ---                                                                         | ---                                                                                         |
| `hello`                                            | `null`                                                                      | `protocol`, `version`, `pid`, `model`, `base_url`, `sessions`, `max_parallel_subagents`     |
| `ping`                                             | `null`                                                                      | `{"pong":true,"ts":...}`                                                                    |
| `session.list`                                     | `{include_archived?}`                                                       | `{"sessions":[...]}`                                                                        |
| `session.get`                                      | `{session_id}`                                                              | `{"session":{...}}`                                                                         |
| `session.create`                                   | `{name?, cwd?, model?, worktree?, mode?, agent?}`                           | `{"session":{...}}`                                                                         |
| `session.attach`                                   | `{session_id, tail?}`                                                       | `{"session":…,"events":[…],"has_more":bool,"queued":[str]}`                                 |
| `session.events`                                   | `{session_id, after_seq?, before_seq?, limit?}`                             | `{"events":[...],"has_more":bool}`                                                          |
| `session.subscribe`                                | `{session_ids?}`                                                            | Apply the broadcast filter                                                                  |
| `session.mode`                                     | `{session_id, mode, temporary?}`                                            | `chat` / `plan` / `build` / `auto` / `full`                                                 |
| `session.rename`                                   | `{session_id, name}`                                                        | Rename                                                                                      |
| `draft.get` / `draft.set`                          | `{session_id}` / `{session_id, text?}`                                      | Daemon-side unsent input                                                                    |
| `prompt.submit`                                    | `{session_id, text, images?}`                                               | Start a turn, or queue behind the running one                                               |
| `prompt.cancel`                                    | `{session_id}`                                                              | Cancel the turn and drop its queue                                                          |
| `approval.list`                                    | `{session_id?}`                                                             | `{"approvals":[…]}`                                                                         |
| `approval.respond`                                 | `{session_id, approval_id, decision, reason?, hunks?, scope?}`              | `decision`: `approve` / `deny` / `always`; `scope`: `once` / `session` / `project` / `user` |
| `input.respond`                                    | `{session_id, input_id?, answers?, option_index?}`                          | `answers` maps question id to values; empty `input_id` targets the current request          |
| `patch.apply` / `patch.reject`                     | `{session_id, patch_id, hunks?}` / `{session_id, patch_id, reason?}`        | Decide a proposed patch                                                                     |
| `process.list` / `process.output` / `process.kill` | `{session_id?}` / `{process_id, max_bytes?}` / `{process_id}`               | Background processes                                                                        |
| `picker.query` / `picker.preview`                  | `{kind, session_id, query?, limit?}` / `{kind, session_id?, value, limit?}` | `files`, `grep`, `images`, `worktrees`, `branches`, `git`                                   |
| `mcp.list` / `mcp.set_enabled`                     | `null` / `{name, enabled}`                                                  | MCP servers                                                                                 |

Parameter structs are authoritative in
[`crates/eix-core/src/protocol.rs`](../crates/eix-core/src/protocol.rs), together with
`PROTOCOL_VERSION`; never depend on rendered text. Remote connections may not call `shell.run`,
create a `full`-mode session, or switch a session to `full` (they get `forbidden`).

### 14.5 Notifications

| Method                                                                    | Meaning                                                                     |
| ---                                                                       | ---                                                                         |
| `turn.started`                                                            | Turn began (`session_id`, `turn_id`, `model`)                               |
| `message.delta`                                                           | Streaming body text (`delta`)                                               |
| `reasoning.delta`                                                         | Streaming reasoning; display only, never replay into context                |
| `message.reset`                                                           | Clear the streamed body and replay from events                              |
| `tool.started` / `tool.completed`                                         | Tool lifecycle                                                              |
| `tool.approval_required`                                                  | Approval needed (`approval_id`, `tool`, `summary`, `diff`, `hunks`, `risk`) |
| `patch.proposed`                                                          | A patch is staged (`patch_id`, `path`, `diff`, `hunks`)                     |
| `input.required`                                                          | The model asked a question (`input_id`, `questions`)                        |
| `turn.completed`                                                          | Turn ended (`cancelled`, `error`, `usage`, `cost`, `duration_ms`, `rounds`) |
| `prompt.queued` / `prompt.steered` / `prompt.failed` / `prompt.cancelled` | Queue lifecycle                                                             |
| `session.updated`                                                         | The session object changed (`id`, `status`, `mode`, …)                      |
| `session.attention`                                                       | A session needs attention (`session_id`, `status`)                          |
| `session.deleted`                                                         | Session removed                                                             |
| `session.event`                                                           | Persisted event: `session_id`, `seq`, `ts`, `kind`, `payload`               |
| `process.output` / `process.exited`                                       | Background process output and exit                                          |
| `integration.updated` / `integration.attention`                           | Worktree integration changed / needs a human                                |
| `stream.lagged` / `config.error`                                          | Dropped broadcast / failed config reload                                    |

`session.event.kind` (snake_case): `user_message`, `assistant_message`, `tool_call`, `tool_result`,
`patch_proposed`, `patch_applied`, `patch_rejected`, `patch_conflict`, `approval_required`,
`input_required`, `input_answered`, `snapshot`, `process_started`, `process_exited`,
`status_changed`, `context_compacted`, `context_pinned`, `context_dropped`, `context_cleared`,
`mode`, `permission_evaluated`, `integration`, `error`. Payload structs live in
[`crates/eix-core/src/event.rs`](../crates/eix-core/src/event.rs). Session status values: `idle`,
`running`, `awaiting_approval`, `awaiting_input`, `error`, `paused`.

### 14.6 Building a transcript

1. `session.attach` for history, or page with `session.events` and `before_seq`.
2. Append `session.event` as it arrives; `seq` is per session and gap-free, so a gap means refetch.
3. Use `message.delta` for the live tail only, and reset on `message.reset`.
4. After a reconnect: `hello`, `session.subscribe`, then backfill with `session.events`
   (`after_seq` = last known `seq`). Deltas alone lose everything that happened while disconnected.

### 14.7 Pitfalls

- **One turn per session.** The daemon serializes turns and queues extras, so do not assume
  `prompt.submit` fails while a turn runs. Keep a fallback queue for `busy`.
- **Several clients, one daemon.** Never assume you are the only writer; react to `session.updated`
  and `session.attention` instead of caching forever.
- **No `vim.api` from libuv callbacks.** Switch to the main loop with `vim.schedule`.
- **Close the transport on exit** and cancel timers, or shutdown hangs on a pending request.
- **Do not replay reasoning.** `reasoning.delta` is UI-only.
- **`params` must be an object:** pass `vim.empty_dict()` for `{}`.

### 14.8 Minimal Lua transport

Same shape as `lua/eix/rpc.lua`, transport only:

```lua
local uv = vim.uv or vim.loop

local Client = {}
Client.__index = Client

function Client.new(path, on_notification)
  local self = setmetatable({
    next_id = 0, pending = {}, queue = {}, buffer = "", connected = false,
    on_notification = on_notification,
  }, Client)
  self.pipe = uv.new_pipe(false)
  self.pipe:connect(path, function(err)
    if err then
      vim.schedule(function() vim.notify("eix: " .. tostring(err), vim.log.levels.ERROR) end)
      return
    end
    -- Requests made before the socket was ready are replayed in order.
    self.connected = true
    for _, line in ipairs(self.queue) do self.pipe:write(line) end
    self.queue = {}
    self.pipe:read_start(function(read_err, chunk)
      if read_err or not chunk then return end
      self.buffer = self.buffer .. chunk
      while true do
        local newline = self.buffer:find("\n", 1, true)
        if not newline then break end
        local line = self.buffer:sub(1, newline - 1)
        self.buffer = self.buffer:sub(newline + 1)
        if line ~= "" then
          -- Handlers touch buffers and windows, so run them on the main loop.
          vim.schedule(function()
            local message = vim.json.decode(line)
            local callback = message.id and self.pending[message.id]
            if callback then
              self.pending[message.id] = nil
              callback(message.error and tostring(message.error.message) or nil, message.result)
            else
              self.on_notification(message)
            end
          end)
        end
      end
    end)
  end)
  return self
end

function Client:request(method, params, callback)
  self.next_id = self.next_id + 1
  local id = self.next_id
  self.pending[id] = callback or function() end
  local line = vim.json.encode({
    id = id,
    method = method,
    params = params == nil and vim.empty_dict() or params,
  }) .. "\n"
  if self.connected then self.pipe:write(line) else self.queue[#self.queue + 1] = line end
  return id
end

return Client
```

```lua
local Client = require("eix.rpc")
local rpc = Client.new(socket_path, function(message)
  if message.method == "session.event" then
    -- message.params.seq / message.params.kind / message.params.payload
  elseif message.method == "message.delta" then
    -- message.params.session_id / message.params.delta
  end
end)

rpc:request("hello", nil, function(err, hello)
  assert(not err, err)
  rpc:request("session.create", { name = "nvim", cwd = vim.fn.getcwd() }, function(create_err, created)
    assert(not create_err, create_err)
    local session_id = created.session.id
    rpc:request("session.subscribe", { session_ids = { session_id } })
    rpc:request("prompt.submit", { session_id = session_id, text = "hello" })
  end)
end)
```

For TCP, use `uv.new_tcp`, connect to host and port, send `auth` first, and wait for its response
before flushing the queue, as `lua/eix/rpc.lua` does.
