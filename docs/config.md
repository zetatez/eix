# Configuration

eix reads TOML. One file is enough to get started; everything else has a default. This page covers
how layers merge, what a project may change, and which keys belong to which module. Each module
also has a deep-dive page, linked from its section.

The annotated reference is [`config.tmpl.toml`](../config.tmpl.toml). Copy it to
`~/.config/eix/config.toml` and edit; every key in it is commented with its default.

## 1. Where the config is read from

Precedence, highest first:

| Layer    | Path                                                           | Notes                                                                                     |
| ---      | ---                                                            | ---                                                                                       |
| Explicit | `--config PATH` or `EIX_CONFIG`                                | Highest priority, and the project layer is **not merged**. Use it for reproducible setups |
| Global   | `~/.config/eix/config.toml` (or `$EIX_CONFIG_DIR/config.toml`) | Your defaults; the only layer allowed to hold executable policy                           |
| Project  | `.eix/config.toml` in each ancestor directory                  | Nearest directory wins; tighten-only                                                      |

Tables merge and arrays replace. Scalar values from a nearer layer win outright.

`{env:NAME}` and `{file:path}` placeholders are expanded in the global and explicit layers only.
A project file cannot read host files or the environment through them.

Root keys that are not tables (`formatter_defaults`) must appear **above** the first `[table]`,
otherwise TOML parses them into that table.

## 2. What a project layer may not do

A cloned repository is untrusted input, so the project layer is sanitized before merging. Each
rejected key produces a warning, visible through `eix doctor`.

Dropped entirely:

| Key                                                                                   | Why                                            |
| ---                                                                                   | ---                                            |
| `provider`, `providers`, `provider_runtime`                                           | Chooses where prompts and keys go              |
| `models`, `model_roles`                                                               | Same                                           |
| `server`                                                                              | Opens network listeners                        |
| `mcp`, `lsp`, `formatter`, `formatter_defaults`                                       | Spawn processes                                |
| `notifications`                                                                       | Runs an arbitrary command                      |
| `plugins`                                                                             | Executes code                                  |
| `integration`, `worktree`                                                             | Commits, rebases, merges, and pushes           |
| `context.instructions_files`                                                          | Would let a repo point at arbitrary host files |
| `math.preamble`                                                                       | Raw LaTeX injected into TeX input              |
| `tools.sandbox`                                                                       | Picks the isolation mode                       |
| `tools.sandbox_network`                                                               | Lets sandboxed commands reach the network      |
| `tools.max_output_bytes`, `tools.command_timeout_secs`                                | Raises resource limits                         |
| `external_directory`, `sandbox_read_paths`, `sandbox_writable_roots`, `sandbox_protected_paths`, `env_deny`, `network_allow` | Widens filesystem or network reach |

Three keys are conditional rather than dropped outright, because tightening is always allowed:

| Key                                | Dropped when   | Warning                                                                  |
| ---                                | ---            | ---                                                                      |
| `tools.snapshots`                  | set to `false` | `project config cannot disable snapshots; ignored`                       |
| `tools.auto_apply_workspace_edits` | set to `true`  | `project config cannot enable tools.auto_apply_workspace_edits; ignored` |
| `compations.<key>`                 | set to `true`  | `project config cannot enable compations.<key>; forced false`            |

A project may therefore turn snapshots on, turn auto-apply off, and turn a compatibility source
off, but never the reverse.

Permission rules from a project layer can only tighten. A permissive rule is downgraded to `ask`,
and rejected entries are listed in `security_warnings`, which `eix doctor` prints.

## 3. Providers

Prompt traffic goes to one provider: exactly one table sets `default = true`. The table key is the
prefix used in model ids, so `[providers.openai]` plus model `gpt-4o` is `openai/gpt-4o`.

```toml
[providers.openai]
default = true
name = "OpenAI"
base_url = "https://api.openai.com/v1"
model = "gpt-4o-mini"
api_key_env = "OPENAI_API_KEY"
```

| Key           | Meaning                                               |
| ---           | ---                                                   |
| `default`     | Marks the single default provider                     |
| `name`        | Display name                                          |
| `base_url`    | Endpoint root                                         |
| `model`       | Default model for this provider                       |
| `kind`        | `openai`, `anthropic`, `gemini`, `deepseek`; inferred from `base_url` when omitted |
| `api_key`     | Literal key; keep it out of a shared config           |
| `api_key_env` | Name of the environment variable holding the key      |
| `include_models` / `exclude_models` | Catalogue filters for `/model` (see below) |
| `variants`    | Reasoning levels offered as `model#variant`           |

`eix provider add <name>` writes the table for you, so the common setup is one command:

```sh
eix provider presets                  # key, endpoint, protocol and a suggested model
eix provider add anthropic            # or --preset moonshot, --base-url, --model, --kind
eix auth login anthropic              # or --api-key / --stdin
eix provider list                     # endpoint, protocol and where each key comes from
```

Prefer `eix auth login <name>` over writing keys: the credential then lives in the data directory,
not the config. `api_key_env` is for CI and containers.

Native protocols (`anthropic`, `gemini`, `deepseek`) speak each vendor's own API and need
`max_output_tokens` in `[provider_runtime]`. The protocol is inferred from a well-known `base_url`
(`api.anthropic.com`, `generativelanguage.googleapis.com`, a DeepSeek `/anthropic` endpoint); set
`kind` explicitly when a proxy hides the vendor host. The OpenAI-compatible `kind` covers OpenAI,
OpenRouter, Groq, xAI, Mistral, Moonshot, Zhipu, DashScope, Together, Ollama, and anything else
exposing `/v1`.

### Model catalog

`/model` lists the default model, every `[[models]]` entry, and each provider's own `GET /models`
result. Catalog behaviour:

- Credentials follow the protocol: `x-api-key` for Anthropic/DeepSeek, `x-goog-api-key` for Gemini
  (plus `anthropic-version` on every native Messages request, OAuth included), `Bearer` otherwise.
  A stored OAuth token is refreshed before the catalog request, like on the chat path.
- Anthropic and Gemini catalogs are paginated and followed to the last page; OpenAI-compatible
  servers return the whole list in one response.
- A remote provider that names `api_key_env` but has no key is skipped with a warning instead of
  spending a request on a guaranteed 401. Loopback endpoints (Ollama, vLLM) are always probed.
- Non-chat entries (embedding, speech, image, moderation) are filtered out. `include_models`
  overrides that filter when non-empty; `exclude_models` always wins. Patterns are
  case-insensitive substrings, and `*` matches any run of characters:

```toml
[providers.openrouter]
include_models = ["anthropic/*", "openai/gpt-5*"]
exclude_models = ["embed"]
variants = ["low", "medium", "high"]
```

- Prices and context windows from the provider win. When a provider reports neither (OpenAI) or
  only the window (Gemini), a built-in table fills the gap for well-known families; an explicit
  `[[models]]` entry still overrides both. Reasoning `variants` come from `supported_parameters`
  when a provider advertises them, otherwise from the `variants` key.
- The merged catalog is cached for five minutes (thirty seconds when a provider failed). A stale
  cache is served immediately while a background crawl runs, so opening `/model` never waits on a
  slow provider. `Ctrl-R` inside the picker forces a refresh; `eix model list --refresh` does the
  same from the CLI.

### OAuth providers

`[providers.<name>.oauth]` enables the browser flow used by `eix auth login <name>`:

| Key                                             | Meaning                                                       |
| ---                                             | ---                                                           |
| `authorization_endpoint` / `token_endpoint`     | OAuth endpoints                                               |
| `client_id` / `client_secret`                   | Client credentials; the secret is optional for public clients |
| `scopes`                                        | Requested scopes                                              |
| `redirect_uri`                                  | Loopback callback; optional                                   |
| `extra_authorize_params` / `extra_token_params` | Extra query or form fields                                    |

## 4. Runtime knobs

`[provider_runtime]` applies to every provider; it is not per-provider state.

| Key                 | Default   | Meaning                                                       |
| ---                 | ---       | ---                                                           |
| `timeout_secs`      | `300`     | Per-request wall clock                                        |
| `retry_attempts`    | `8`       | Attempts for transient failures                               |
| `retry_base_ms`     | `250`     | Base backoff                                                  |
| `retry_max_secs`    | `20`      | Backoff ceiling                                               |
| `retry_window_secs` | `180`     | Keep auto-recovering for this long before surfacing the error |
| `max_output_tokens` | `8192`    | Required by Anthropic and Gemini                              |
| `context_tokens`    | unset     | Default window when the model does not declare one            |
| `system_prompt`     | unset     | Replaces the built-in system prompt                           |
| `prompt_profile`    | `default` | `default` or `concise`                                        |
| `persistent_mode`   | unset     | Schedules and heartbeats only                                 |

Every provider failure is classified, and each class has its own retry budget, so no failure ends
the turn by accident and none is retried without a bound. `retry_attempts`, `retry_base_ms`,
`retry_max_secs` and `retry_window_secs` scale the table below.

| Class | Retries | First delay | Long-outage window | Examples |
| --- | --- | --- | --- | --- |
| `transient` | `retry_attempts` + 3 | `retry_base_ms` | `retry_window_secs` | dropped connection, timeout, 5xx, truncated stream, gateway with no healthy channel |
| `rate_limited` | `retry_attempts` | at least 500 ms, or `Retry-After` | `retry_window_secs` | 429, provider overload markers inside a 200 stream |
| `quota` | 1 | at least 3 s | none | 402, `insufficient_quota`, out of credits |
| `auth` | 1 | at least 2 s | none | 401/403, `invalid api key`, `authentication_error` |
| `context_length` | 2 | none (compacts first) | none | 413, `maximum context length`, prompt too long |
| `fatal` | 0 | - | none | malformed request, unknown model, daemon config error |

`transient` and `rate_limited` may keep retrying past their attempt budget inside
`retry_window_secs`, up to 64 attempts. `quota` and `auth` stop at their single probe: the same key
or account cannot start working just because time passed, so the error is surfaced instead of being
hidden behind a loop. A rejected key still gets one retry because a gateway that fronts several keys
may rotate to a healthy one.

While a retry is waiting out its backoff, the TUI draws a two-row notice at the foot of the
session's pane: the failure class, which attempt is next, a progress bar with the remaining seconds
(and the full delay the daemon picked), then the provider's own reason. It is UI state, not an
event: nothing is appended to the transcript, nothing appears in `eix log`, and there is nothing to
confirm. The notice disappears as soon as the next attempt streams or the turn ends.

## 5. Models and roles

`[[models]]` adds entries to the `/model` picker. The default provider's model is always present
and listed first.

| Key                          | Meaning                                          |
| ---                          | ---                                              |
| `id`                         | Selection id, `provider/model`                   |
| `provider`                   | Reuses that provider's endpoint and credential   |
| `kind`                       | Overrides the provider's protocol for this entry |
| `model` / `name`             | Wire name and display name                       |
| `variants`                   | Reasoning efforts offered in the picker          |
| `input_cost` / `output_cost` | USD per 1M tokens, for cost reporting            |
| `context_tokens`             | Window size for budgeting                        |

`[model_roles]` pins a model per task:

| Key       | Used by                                                                |
| ---       | ---                                                                    |
| `execute` | Normal turns and exploration sub-agents                                |
| `plan`    | Plan mode; falls back to the session's `/model` pin, then to `execute` |
| `review`  | Review sub-agents (names containing `review`); falls back to the session model, then `execute` |

When the `plan` role (or a session's `/model-plan` pin) names a different model from the
executor, eix also uses it for an automatic read-only planning pass on complex prompts. The pass
runs once at the start of the turn, may inspect the workspace with read-only commands, and hands
a plan to the normal executor; simple prompts skip it entirely. Removing the `plan` role or
pointing it at the same model as `execute` disables the pass.

## 6. Tools, permissions, and the sandbox

`[tools]` holds both the execution knobs and the rule table. Full semantics (deny-first precedence,
specificity scoring, argv-prefix matching) are in
[Approvals, sandboxing, and permission rules](./permissions.md).

```toml
[tools]
auto_apply_workspace_edits = true
command_timeout_secs = 60
max_parallel_subagents = 32
sandbox = "auto"
sandbox_network = true
snapshots = true

[[tools.rules]]
id = "deny-rm"
tool = "exec_command"
command_regex = "^rm "
action = "deny"
```

| Key                          | Default      | Meaning                                                    |
| ---                          | ---          | ---                                                        |
| `auto_apply_workspace_edits` | `true`       | Apply low and medium-risk writes without a per-edit prompt |
| `max_output_bytes`           | see template | Cap on a single tool result                                |
| `command_timeout_secs`       | `60`         | Wall clock for one `exec_command`                          |
| `max_parallel_subagents`     | `32`         | One of 2, 4, 8, 16, 32, 64, 128, 256                       |
| `sandbox`                    | `auto`       | `auto` (bwrap when present), `required`, `off`             |
| `approval`                   | `auto`       | `auto` (the mode decides), `ask` (always card), `deny`     |
| `review`                     | `enforce`     | `off`, `shadow` (record only), `enforce` (apply a confident allow)      |
| `review_model`               | execute model | Model for the approval reviewer                                         |
| `review_timeout_secs`        | `8`           | Wall clock for one review; a timeout keeps the card                     |
| `review_min_confidence`      | `0.8`         | Minimum confidence before an `allow` is applied                         |
| `review_max_context_chars`   | `12000`       | Intent/evidence budget; larger calls stay manual                        |
| `sandbox_network`            | `true`       | Let sandboxed commands reach the network; `false` jails them |
| `snapshots`                  | `true`       | Rollback snapshots before mutating tools                   |
| `snapshot_keep`              | `16`         | Snapshots kept per session; older ones are pruned first    |
| `snapshot_max_mb`            | `128`        | Byte cap on one capture; past it the snapshot is incomplete |
| `snapshot_store_mb`          | `8192`       | Whole-store budget; oldest snapshots go once it is exceeded |
| `sandbox_read_paths`         | tool caches  | Read-only mounts, `~` supported; add toolchain caches here |
| `sandbox_writable_roots`     | empty        | Extra writable paths                                       |
| `sandbox_protected_paths`    | agent dirs   | Workspace paths kept read-only even when the workspace is writable |
| `sandbox_deny_globs`         | empty        | Globs (e.g. `**/.env`, `secrets/**`) masked and made unreadable inside the sandbox; applied last so they win over binds |
| `env_deny`                   | secret globs | Inherited env vars removed from `exec_command` (case-insensitive globs) |
| `external_directory`         | empty        | Paths outside the workspace that tools may touch           |
| `network_allow`              | empty        | Allowed hosts for web tools; empty means unrestricted      |

Each `[[tools.rules]]` entry takes `id`, `tool`, and optionally `path`, `command`,
`command_regex`, `signature`, `executable_paths`, `justification`, `match`, `not_match`, and
`action` (`allow`, `ask`, `deny`, `sandbox`; default `ask`). `executable_paths` tightens
path-qualified invocations without changing bare-name matching, `justification` is shown in
approval cards and audit events, and `match` / `not_match` are load-time self-test examples for
command rules. See [Approvals, sandboxing, and permission rules](./permissions.md).

On Linux the sandbox also installs a minimal seccomp filter (`no_new_privs`, rejects io_uring and
`AF_VSOCK` with `EPERM`). Missing protected paths, protected symlink targets, and deny-glob matches
are masked even when they do not yet exist, so a sandboxed command cannot create and then read
them. Project layers may tighten `sandbox_deny_globs` but cannot remove global entries.

### Permission mode

A new session or task that names no mode runs in `full`: unruled asks run without prompting,
external writes are permitted (secret paths and catastrophic denies still apply), and build
commands fall back to unsandboxed execution. This is the built-in default, so there is no config
key to enable it; there is also no key to change it globally. Override it per session with
`eix mode <chat|plan|build|auto|full>` (or `/mode` in the TUI), which persists on the session row,
or per task by passing `mode` to `spawn_task` / `task.create`.

A task dispatched from a project coordinator inherits the coordinator's effective mode, and its
board entry shows that mode together with its source (`default`, `explicit` or `inherited`). A
dispatch may narrow the mode but never widen it: asking for a wider mode than the coordinator runs
in is refused with a message naming both modes. The mode is resolved once, when the task is
created, so changing the coordinator afterwards does not alter a queued or running task. Existing
sessions keep the mode already stored on them.

### Restart recovery

A task that was `running` when the daemon died is recovered at startup instead of being lost.
The default is to re-queue it for a fresh worker turn; the attempt counter and a `resumed after
restart` note on the board keep the second run honest.

```toml
[projects]
resume_on_restart = true   # false: mark interrupted tasks failed instead
max_resume_attempts = 1    # restarts may re-queue the same task this many times
```

| Key                   | Default | Meaning                                                            |
| ---                   | ---     | ---                                                                |
| `task_timeout_secs`   | `0`     | Cancel a task whose worker turn runs longer than this; `0` is off   |
| `resume_on_restart`   | `true`  | Re-queue tasks that were running when the daemon died              |
| `max_resume_attempts` | `1`     | Restart re-queues allowed per task before it is marked failed      |

Work that already landed is never re-run: when the integration queue merged the session's branch,
the task is marked done with a `recovered after restart` note carrying the commit. A card the dead
turn raised is resolved as unanswered so it cannot block the resumed run, and stale leases are
cleared before dispatch resumes. One summary listing every recovered task goes to the coordinator
through the normal wake gate.

### Session naming

The first conversation always names a session: an unnamed row is useless in the picker, so that
rename ignores the config below. What this section controls is the periodic **re**-name, which
stops a title going stale as the work moves on.

```toml
[session]
auto_rename = true   # false: keep the first-turn name and never re-name
every_turns = 5      # re-name on turns 5, 10, 15, ...; 0 disables it
```

| Key           | Default | Meaning                                                        |
| ---           | ---     | ---                                                            |
| `auto_rename` | `true`  | Re-generate the session name as the work moves on              |
| `every_turns` | `5`     | Completed turns between re-names; `0` disables the periodic one |

The counter is per session and persisted, so a daemon restart does not reset the interval, and the
re-names land on fixed turn numbers rather than shifting when an attempt fails. A failure to
generate a name leaves the turn successful and keeps the old title. Titles are English ASCII with
`-` between words, at most 32 characters, truncated at a word boundary.

**Manual names win.** Renaming a session yourself (`/rename`, or `session.rename`) records the name
as `manual` and stops the automatic renamer for that session. To hand the name back, rename once
more with `source = "auto"`:

```json
{"method": "session.rename",
 "params": {"session_id": "s1", "name": "auth work", "source": "auto"}}
```

## 7. Context and compaction

`[context]` sizes the request package: budget, compaction thresholds, tool-output and image
estimates, and the instruction files. Keys and the trimming order are documented in
[Context and context management](./context.md).

The one key that matters for layering: `instructions_files` is global-only, because it names files
outside the repository.

Cross-session notes written by the `memory` tool are capped by `[memory] max_chars` (default 6000).
The file lives at `<data>/memory/<hash>.md`, one per **repository**: the key is the git root, so a
subdirectory and a linked worktree share the notes of the main checkout, and a directory outside git
keeps its own. Raising the cap buys room for accumulated conventions at the cost of conversation
space.

## 8. Worktrees and integration

`[worktree]` sets the base branch for an isolated checkout you request explicitly (`--worktree`,
`/new-worktree`, or `session.worktree.create`); eix never creates one on its own. `[integration]`
runs the merge queue. Both are executable policy and therefore global-only.

```toml
[worktree]
base = "auto"

[integration]
enabled = true
auto_commit = true
test = "auto"
```

Key meanings, the queue steps, and per-repository overrides under
`[integration.repos."<abs path>"]` are in [Worktrees](./worktree.md).

## 9. Language servers and formatters

`[lsp]` configures diagnostics. The 14 built-in servers need no configuration at all; a user entry
with the same name replaces the built-in one wholesale. Field-by-field detail, including the trap
of forgetting `extensions`, is in [LSP and language servers](./lsp.md).

Formatting runs after a write, at most one formatter per file:

```toml
formatter_defaults = true

[[formatter]]
command = "rustfmt --edition 2021"
extensions = ["rs"]

[[formatter]]
extensions = ["md"]
```

| Item                 | Meaning                                                                 |
| ---                  | ---                                                                     |
| `formatter_defaults` | Root key. When `true`, the built-in table fills in unmatched extensions |
| `command`            | Shell command; the file path is appended                                |
| `extensions`         | Extensions this entry owns, without the dot                             |
| empty `command`      | Disables that extension, e.g. to stop formatting Markdown               |

## 10. MCP servers

`[mcp.servers.<name>]` adds tools, resources, and prompts from local or remote MCP servers. stdio
servers spawn lazily. Fields, transports, tool-name filters, and OAuth are covered in
[MCP](./mcp.md).

## 11. Plugins

`[plugins.<name>]` registers an out-of-process JSON-RPC plugin or an in-process dylib. Only the
global config may add plugins, and every capability is requested by the manifest and granted here.
See [Plugins](./plugins.md) and [dylib plugins](./plugin-dylib.md).

### Config-declared command hooks

`[[hooks]]` adds a small executable hook without writing a plugin. Only the global config may add
them; a project layer that declares one is refused with a warning. Each entry takes `point`,
`command`, optional `args`, `priority` (lower runs first), `timeout_ms` (0 uses the default), and
`on_error` (`allow`, `deny`, `ignore`). The command gets one JSON line on stdin with the event
payload (`{"method":"hooks/run","params":{...}}`) and may print one JSON object on stdout; empty
output means "no opinion". Supported points are `tool.before`, `tool.after`, `prompt.build`,
`turn.start`, `turn.stop`, `turn.end`, `compact.before`, `compact.after`, `session.start`,
`agent.spawn`, `agent.complete`, and `goal.complete`.

Hook runs are shown live in the TUI only when they take longer than a short delay. A silent
success leaves no record; a failed hook or one that returns non-empty output appends a persistent
`hook.run` transcript event (and appears in the CLI/desktop transcript as well).

## 12. Voice

`[voice]` is enabled by default and only records when asked. Engine selection, capture thresholds,
model placement, and the cloud credential path are in [Voice setup](./voice-setup.md); the RPC and
event contract is in [Voice input](./voice.md).

## 13. Interface: theme, layout and keys

`[theme] preset` picks a built-in palette or one you define yourself:

```toml
[theme]
preset = "dark-github"

[theme.custom.paper]
background = "#f4f2ec"
normal = "#23231f"
comment = "#7d7a70"
string = "#46574a"
function = "#2c4657"
error = "#8a3a30"
diff_add = "#46574a"
diff_delete = "#8a3a30"
panel = "#e9e6dc"
stripe = "#efece2"
```

Slots: `background`, `normal`, `comment`, `string`, `function`, `error`, `diff_add`, `diff_delete`,
`panel`, `stripe`. Each takes a color name, `#rrggbb`, or a 0-255 ANSI index. A slot you leave out keeps the
colour that element uses without a theme, so a partial palette still works. `preset` matches
case-insensitively and treats `_` and spaces as `-`; it looks at the built-in table first, then at
`custom`. Names that collide with a built-in preset, two custom names that differ only in case or
separators, and any unparsable color are configuration errors. Custom palettes also appear at the
end of the `/colorscheme` picker.

`stripe` tints every other row of the pane area, so a palette can stand for ruled paper. It needs a
`background` to sit on, only recolours cells still showing that background, and leaves the prompt,
status bar and dialogs flat. No built-in preset sets it; only a `[theme.custom]` palette can, and
every other palette leaves the page a flat fill.

The authoritative list of built-in presets is the comment block above `[theme]` in
[`config.tmpl.toml`](../config.tmpl.toml); each one is named `<light|dark>-<scheme>`.
Modus uses the standard [Operandi / Vivendi palettes](https://github.com/protesilaos/modus-themes).
Everforest uses the [Medium backgrounds](https://github.com/sainnhe/everforest), and
Ayu uses [Light / Dark, not Mirage](https://github.com/ayu-theme/ayu-colors).
PaperColor uses the [default light palette](https://github.com/NLKNguyen/papercolor-theme).
[Vesper](https://github.com/raunofreiberg/vesper) uses a neutral black background with warm peach
and mint accents. [Zenwritten Dark](https://github.com/mcchrish/zenbones.nvim) keeps syntax
monochrome and reserves red/green for errors and diffs.
Every built-in preset is tuned for readability on its own page: all seven text slots
(`normal`, `comment`, `string`, `function`, `error`, `diff_add`, `diff_delete`) clear 4.5:1
contrast against `background`, and body text (`normal`) clears 7:1. A preset's `panel` is a
visible step away from the page, and every `light-*` preset has a light page while every `dark-*`
preset has a dark one. The two Ocean presets are the other way round: the light page is sea foam
with deep-water ink, the dark page is deep water with foam-bright ink, so the pair reads as the
same swell under sun and at night.
`preset = "inherit"` is the built-in default: no palette is applied, so every element keeps the
terminal's own foreground and background and the prompt has no fill. The name is reserved and cannot
be used for a `[theme.custom]` entry.

`[theme] glyphs` picks the decorative rune set: `"auto"` (default), `"ascii"` or `"unicode"`.
Auto uses Unicode when the locale is UTF-8 (`LC_ALL`, then `LC_CTYPE`, then `LANG`) and `TERM` is
not `dumb`, and ASCII otherwise; `EIX_GLYPHS=ascii|unicode` overrides the key. Unicode is restricted
to characters a plain monospace font carries (box drawing, `·`, `•`, `▸`, `…`), never Nerd Font
private-use scalars or emoji, so a missing font no longer paints empty boxes. ASCII keeps every
decorative rune under 0x7f (`| - + * > ...`).

`[theme] ambiguous_wide` (default `false`) reads east-asian-ambiguous characters such as `─`, `●`
and `▸` as two cells. Set it when a CJK font renders them double-wide and the UI's rules, bullets
and borders look a cell too narrow; the TUI measures and truncates with the same table in either
mode.

### Color depth and terminal background

Every semantic color is downgraded to what the terminal can show. The depth is resolved from the
environment once, in this order:

1. `NO_COLOR` set (to any value, even empty) → **plain**: no hue at all, so status is carried by
   glyphs and words (the spinner, `ok`/`warn`/`fail` in `eix doctor`) rather than color.
2. `COLORTERM` is `truecolor` or `24bit` → **truecolor**: the preset's RGB values are sent as-is.
3. `TERM` contains `256color` → **256 colors**: backgrounds and foregrounds are quantized to the
   nearest xterm-256 index, with neutral greys on the 24-step grey ramp and everything else in the
   6×6×6 cube.
4. otherwise → **16 colors**: colors collapse to the nearest of the 16 base ANSI entries, so
   several semantic slots (panels, selection backgrounds, diff inks) end up sharing a hue and are
   told apart by glyphs and layout instead.

The depth is read once at startup and cached for the whole run, so changing `NO_COLOR`,
`COLORTERM` or `TERM` in another shell (or inside tmux) after `eix` started has no effect until
`eix` is restarted. Over SSH and inside tmux `COLORTERM` is often dropped, which keeps a truecolor
terminal at 256 or 16 colors. Check what eix sees with:

```sh
echo "$TERM $COLORTERM"
```

If `COLORTERM` is empty on a terminal you know is truecolor (kitty, Ghostty, WezTerm, Alacritty,
foot, iTerm2), export it before starting eix:

```sh
export COLORTERM=truecolor
```

`COLORTERM` is not the only way eix recognises truecolor: when it is empty, `TERM` is checked
against a known-truecolor table — `xterm-kitty`, `xterm-ghostty`, `xterm-direct`, `alacritty` and
`wezterm`, plus any name ending in `-direct` or `-truecolor` — and those terminals are judged
truecolor anyway. The full order is `NO_COLOR` → `COLORTERM` → the known terminal table → `TERM`
containing `256color` → 16 colors, so only a terminal in none of those tables that also lacks
both variables falls back to the 16-color palette, where every slot is quantized to one of the 16
base ANSI entries.

A preset sets **both** the page background and the foreground (and the panel, diff and
inline-code colors derived from them), so pick one that matches the terminal's own light or dark
setting: `light-*` presets (for example `light-eix`) paint a light page and assume a light
terminal, `dark-*` presets (for example `dark-eix`) paint a dark page. `preset = "inherit"`
applies no palette at all: every element keeps the terminal's own foreground and background, the
prompt has no fill, and the page is transparent. A config that omits `[theme]` or the `preset`
key resolves to the same `inherit` default, so a fresh config leaves the terminal background
alone. Both the code default and the shipped `config.tmpl.toml` set `preset = "inherit"`;
`light-*` and `dark-*` presets are opt-in. If the UI shows a large filled background that clashes
with your terminal, check `[theme] preset` first and switch to a `dark-*` preset or to `inherit`.

`[layout] enabled` chooses which pane layouts are available and the order `Space l` cycles
through them. The list is both the enabled set and the walk order; names are matched
case-insensitively and `_` works in place of `-`. All ten layouts are enabled by default, in
this order; the first entry is also the layout a fresh launch starts in:

```toml
[layout]
enabled = ["buttom", "fibonacci", "fibonacci-diagonal", "grid", "stack-hori", "stack-vert", "hacker", "tabby", "horizontal", "columns"]
```

`fibonacci` and `fibonacci-diagonal` are the two tilings: the first spirals the panes inward,
the second gives every pane the top-left half of what remains. `grid` lays panes out as a centred
grid, `stack-hori` and `stack-vert` put one master pane across the top and split the rest of the
body into rows or columns, `buttom` flips that stack so the master stays pane 1 but sits below
a single row of the other sessions, `hacker` cascades overlapping cards, `tabby` shows one session
below a tab strip, `horizontal` is a single column, and `columns` (also `/layout-columns`) puts
every pane in one row of columns filling the full height, with widths shrinking geometrically
from left to right (2 columns split the width, 3 columns share it 4:2:1, 4 columns 8:4:2:1).

Remove entries to disable those layouts. For example, this keeps only tabby and horizontal:

```toml
[layout]
enabled = ["tabby", "horizontal"]
```

The direct leader keys (`Space v` / `t` / `r` / `d`) only switch to an enabled layout; selecting a
disabled one shows a message instead. The other layouts (`fibonacci-diagonal`, `grid`,
`stack-hori`, `stack-vert`, `buttom`) have no direct key and are reached with `Space l` or by
configuring the list. Leaving the list out, or giving an empty or all-unknown list, keeps every
layout in the default order `buttom, fibonacci, fibonacci-diagonal, grid, stack-hori, stack-vert,
hacker, tabby, horizontal, columns`. The first enabled entry is the startup default; a saved workspace
layout wins over it, and a saved layout that is disabled falls back to the first enabled entry.
Unknown names are ignored with a warning.

`[keys]` overrides bindings. A comma-separated value binds several keys, and leader chords are
written as `leader X`:

```toml
[keys]
leader = "Space"
# Hold-to-talk is opt-in; `voice_toggle` (Ctrl-m) is the default dictation key.
voice = "leader m"
new_session = "leader n"
```

Changing `leader` only changes the prefix; existing `leader X` bindings follow it. The accepted key
names are the ones shown under `[keys]` in [`config.tmpl.toml`](../config.tmpl.toml), which lists
every action the default keymap binds, grouped as global keys, session tabs, and `leader` chords.
A misspelled name is skipped without an error and the action keeps its default binding, so verify a
rebind by pressing the new key.

The git window has its own table: `git_<action>` moves a key shared by every panel, and
`git_<panel>_<action>` moves one inside that panel only (`git_files_commit`, `git_branches_rebase`,
`git_commits_rebase_todo`). An entry replaces the built-in key, so the old key stops running that
action. The panel is one of `files`, `worktrees`, `submodules`, `branches`, `remote` (remote
branches), `tags`, `commits`, `reflog` or `stash`; the action names are the ones listed in
`config.tmpl.toml`.

`voice` is unbound by default: dictation is `Ctrl-m` only. Set `voice` to add a hold-to-dictate key,
which is press-to-start and release-to-stop and needs a terminal that reports key releases; a leader
chord such as `voice = "leader m"` only reaches the microphone from normal mode, while a global key
such as `voice = "Ctrl-o"` also works from insert mode at the cost of that control byte being
reserved. `voice_toggle` defaults to `Ctrl-m` and starts or stops dictation on alternate presses
from every mode, so insert-mode dictation needs no rebind at all.

`[git_changes]` configures the git changes window opened by `Ctrl-g`: which edge it docks to and how
much of the frame it takes. Docked, the window takes 25% of the terminal's columns, and `Ctrl-g`
keeps that same 25/75 edge when it opens the bands over the whole frame, so the preview never
reflows behind it. `percent` moves that share (10-60); the share keeps the window reading as a
sidebar instead of a second pane at any terminal width. The window is otherwise
read-only; it lists the staged, unstaged and untracked files of the focused session's workspace,
with the branch, its ahead/behind position and the linked worktree name in the title.

```toml
[git_changes]
position = "left"   # or "right"
percent = 30        # optional: share of the frame (10-60), defaults to 25
width = 50          # optional: pin a column count (16-80), which wins over percent
```

Leave `width` out to follow the terminal. A `width` or `percent` outside its bounds is a
configuration error rather than a silent clamp. The window also hides itself when its width would
leave the panes under 36 columns.

`o` on a file row hands the path to an external tool instead of drawing a popup. `O` still opens
the read-only diff overlay, `e` hands the file to `$EDITOR` on the terminal, and the right-hand pane
keeps previewing whatever the cursor is on.

`[[git_changes.open]]` decides which tool opens which file. Rules are tried in declaration order
and the first matching `pattern` wins; a rule without a pattern is the `default`. Without any rule,
`o` uses `$VISUAL`, then `$EDITOR`, then `xdg-open`.

```toml
[[git_changes.open]]
name = "code"
pattern = "*.rs"
command = "code --goto {file}:{line}"

[[git_changes.open]]
name = "docs"
pattern = "*.md"
command = "typora {file}"

[[git_changes.open]]
pattern = "src/**"
command = "code {file}"

[[git_changes.open]]
command = "xdg-open {file}"
```

A pattern without `*` or `?` is an extension, so `pattern = "rs"` (or `".rs"`) claims `src/lib.rs`,
while `pattern = "Makefile"` claims the file name. A pattern containing `/` matches the relative
path. Character classes such as `*.[ch]` are refused rather than silently matching nothing.

Placeholders: `{file}` is the path as the window lists it, `{dir}` its directory, `{name}` the file
name and `{line}` the line under the line cursor (`1` when no line is known). The command is split
into arguments here, not by a shell, so `{file}` is exactly one argument and a path containing
spaces, quotes, `$` or `;` cannot be re-split or expanded. An empty command, an unknown
placeholder, an unbalanced quote or a rule naming a shell (`sh`, `bash`, `zsh`, `dash`, `cmd`) is a
configuration error naming the rule, so `o` never silently stops working.

The tool is started detached from the TUI's terminal and session: eix does not wait for it, and
quitting eix leaves it running. A failure to start is reported in the status line and leaves the
window as it was. A directory row is only opened when a rule's pattern claims it; otherwise `o`
reports that the row is a directory.

## 14. Notifications

`[notifications]` fires when a session needs attention:

```toml
[notifications]
bell = false
command = 'notify-send eix "$EIX_SESSION_NAME: $EIX_STATUS"'
cooldown_secs = 10
```

`command` runs with `EIX_SESSION_NAME` and `EIX_STATUS` in the environment and is rate-limited by
`cooldown_secs`. Because it executes a command, the project layer cannot set this table.

## 15. Server and remote access

`[server]` opens the TCP and HTTP listeners. Both are off when unset, and `token` becomes required
as soon as either address is set.

```toml
[server]
tcp = "127.0.0.1:7420"
http = "127.0.0.1:7421"
token = "$EIX_TCP_TOKEN"
public_url = "https://eix.example.com"
```

`public_url` is optional and only used by `/share`: it is the base URL guests should open, for
example a TLS reverse proxy in front of the HTTP listener. Without it, links reuse `http` and warn
when the address is loopback or a wildcard bind. `/share` requires `http` to be set.

`remote_full` is `false` unless set. A shared token proves a caller may talk to the daemon; it does
not decide whether `full` — external writes and unsandboxed commands — is reachable from another
machine. Setting `remote_full = true` lets an authenticated remote client use `full`; a project
layer cannot set it and no RPC can turn it on. It never widens what a session may do, and an
unauthenticated or wrong-token client still cannot reach any method. The daemon reads this key on
every request, so a config reload applies it without a restart; `tcp`/`http`/`token` changes still
need one.

Endpoints, pairing, and the SDK are documented in [HTTP API and SDK](./http-api.md). Keep the
listeners on loopback and reach them through an SSH tunnel.

## 16. Images and math

`[images]` bounds what a prompt may carry and how long blobs live:

| Key                     | Meaning                                                                                                         |
| ---                     | ---                                                                                                             |
| `max_prompt_images`     | Images per prompt (default `4`)                                                                                 |
| `max_image_bytes`       | Size cap per image                                                                                              |
| `retention_days`        | Delete unreferenced blobs after this many days; `0` disables                                                    |
| `max_store_bytes`       | Cap for the blob directory; `0` means no cap                                                                    |
| `thumbnail_width_ratio` | Share of the pane width a thumbnail may take, `0 < r <= 1` (default `0.62`); thumbnails keep their aspect ratio |

Referenced blobs are never removed by retention.

`[math]` is TUI-side rendering of display math; the daemon ignores it:

| Key                      | Meaning                                         |
| ---                      | ---                                             |
| `images`                 | Render through the terminal graphics protocol   |
| `dpi`                    | Rasterisation DPI passed to `dvipng` or poppler |
| `max_source_bytes`       | Reject longer formulas before invoking TeX      |
| `min_scale` / `max_rows` | Fall back to ASCII instead of shrinking further |
| `inline_scale`           | Inline font size relative to the text row       |
| `preamble`               | Extra LaTeX preamble; global-only               |

`[mermaid]` renders `mermaid` fenced blocks through mermaid-cli. The TUI shells
out to `mmdc`, so it needs Node and a headless Chromium
(`npm install -g @mermaid-js/mermaid-cli`). Without the executable, or when a
chart fails to render, the block keeps its syntax-highlighted source, and the
reason is logged to the `math.log` in the data directory:

`mmdc` looks for the Chromium that puppeteer downloaded. When it reports
`Could not find Chrome`, point it at any installed browser by exporting
`PUPPETEER_EXECUTABLE_PATH=/usr/bin/chromium` (or wherever Chrome lives) in the
environment that starts `eix`; the renderer inherits it. Charts are rendered
only when they scroll into view, because each one launches a browser.

| Key            | Meaning                                                               |
| ---            | ---                                                                   |
| `images`       | Render `mermaid` fences through `mmdc` (default `true`)               |
| `command`      | Executable name or path, resolved through `PATH` (default `mmdc`)     |
| `max_pixels`   | Refuse charts wider or taller than this (default `4096`)              |
| `timeout_secs` | Wall-clock limit per chart; Chromium startup dominates (default `60`) |

## 17. Compatibility with other harnesses

`[compations]` opts in to reading another agent tool's global and project resources. All switches
default to `false`, and native `.eix` sources always load.

| Key           | Reads                                |
| ---           | ---                                  |
| `claude_code` | `~/.claude` and `.claude`            |
| `opencode`    | `~/.config/opencode` and `.opencode` |
| `codex_cli`   | `$CODEX_HOME` and `.codex`           |
| `gemini_cli`  | `~/.gemini` and `.gemini`            |
| `pi`          | `$PI_CODING_AGENT_DIR` and `.pi`     |

The mapping per source is described in [Skills, commands, and agents](./skills.md). The layer is
read-only and never writes to those directories.

## 18. Checking a config

```console
$ eix doctor
```

`eix doctor` loads the merged config and prints the effective value of each module, which is how you
confirm an edit actually took effect:

```text
ok    client      0.1.0+347ca84 2026-11-24 protocol 1 /usr/local/bin/eix
ok    daemon      eixd 0.1.0+347ca84 2026-11-24 pid 139980 on /run/user/1000/eix.sock
ok    protocol    both speak protocol 1
ok    binary      /usr/local/bin/eixd matches the running daemon
warn  config      ~/.config/eix/config.toml is newer than the daemon's config load (…); restart the daemon to apply it
ok    network     sandbox network on from global config or default
ok    sandbox     bwrap and python3 available

provider <name> · model <id>
api      <base_url>
key      present | absent
sandbox  auto (bwrap available) · snapshot on · rules 4 · network blocked
compations off (native .eix only)
context  <budget> tokens · AGENTS.md found · workspace summary on
daemon   eixd <version> pid <pid> protocol <n>
```

The first block is the verdict list: one `ok` / `warn` / `fail` conclusion per check. `client`,
`daemon`, `protocol` and `binary` compare the two binaries (build id, protocol, path and sha256);
`config` compares the file's mtime with the moment the daemon loaded it, falling back to the
process start time from `/proc` for a daemon that does not report one; `network` names the layer
the effective `sandbox_network` comes from; `sandbox` checks `bwrap` and `python3`. The command
exits `1` when any check is not `ok`, so it can gate a script.

The last field of `key` is the useful one: `absent` usually means `api_key_env` names a variable
that is not exported in the environment the daemon inherited.

Every warning collected while loading is printed below those lines, prefixed with `warning`:
syntax errors, keys stripped from a project layer, permission rules downgraded to `ask`, and
`cannot load config` if a layer failed to parse.

The command reads the config from disk each time, so rerun it after editing instead of restarting
the daemon.

To try a config without touching your files:

```console
$ eix --config ./scratch.toml doctor
```

An explicit config replaces the whole merge chain: the global file and every project layer are
ignored, which makes it the right tool for reproducing a report.

## 19. Editing the config from the TUI

`/config` edits the global file, or the explicit `--config` / `EIX_CONFIG` file when one is set. It
takes no arguments: a trailing word is a usage error, so a typo never opens the wrong file.

`/config` hands the file to `$VISUAL`, then `$EDITOR`, and finally `nvim`. A missing file is created
with a comment header first, so the editor never opens a nonexistent path or a directory that does
not exist yet.

The editor gets a window of the kind eix itself is running in, detected from the variables that
terminal sets rather than from `$TERM` alone:

| Host                                                              | Opens                                                             |
| ---                                                               | ---                                                               |
| tmux (`$TMUX`)                                                    | `tmux new-window`, next to the running eix                        |
| kitty, WezTerm, Ghostty, Alacritty, foot, Konsole, GNOME Terminal | a new window, or a new tab, of that terminal                      |
| anything else (a plain TTY, SSH, an unknown emulator)             | the current terminal, which eix hands over until the editor exits |

A multiplexer wins over the emulator it runs inside, so `/config` inside tmux lands in the session
you are already in. If the emulator's CLI cannot be spawned, eix falls back to handing over the
current terminal instead of failing.

When the editor held the current terminal, `/config` returns only after the editor exits and then
asks the daemon to reload, so the edit takes effect without `/reload`. A window opened elsewhere
outlives the command; run `/reload` once you have saved. Either way `eix doctor` remains the way to
confirm what the merged config actually is.
