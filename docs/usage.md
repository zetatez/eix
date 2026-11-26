# eix usage overview

eix is a **session-resident** coding agent: a long-lived daemon (`eixd`) owns every session, event
log, tool execution, and approval, and each frontend (TUI, CLI, HTTP/SDK, Neovim, ACP) is merely a
client of it. Closing the terminal does not interrupt a running turn, and another machine can
attach to the same session.

```sh
eix  # open the TUI (the default subcommand)
eix doctor  # environment check: config, paths, daemon state
```

This page is the entry-level overview; each topic has its own document:
[Configuration](./config.md) · [Worktrees](./worktree.md) · [Voice](./voice.md) ·
[Voice setup](./voice-setup.md) · [Plugins](./plugins.md) ·
[dylib plugins](./plugin-dylib.md) · [Neovim](./nvim.md) ·
[LSP](./lsp.md) · [Design](DESIGN.md)
[Plugins](./plugins.md) · [dylib plugins](./plugin-dylib.md) · [Neovim](./nvim.md) ·
[LSP](./lsp.md) · [Design](DESIGN.md)

## 1. Installation and first run

**Requirements**: Rust stable 1.89+, Cargo, Linux or macOS (Windows is unsupported). `bwrap` is
optional and used for the command sandbox.

```sh
git clone https://github.com/zetatez/eix.git
cd eix
cargo build --release
./target/release/eix doctor
```

Or run `make install` to build incrementally and install `eix`, `eixd` and `eix-desktop` to
`~/.local/bin`.

The build produces three binaries:

| Binary    | Purpose                                                                     |
| ---       | ---                                                                         |
| `eix`     | TUI plus CLI, the only entry point you need day to day                      |
| `eixd`    | The daemon, started automatically on first connect in its own process group |
| `eix-asr` | Optional speech helper; without it there is no local transcription          |

`make install` also stages the desktop launcher, so **`eix` appears in the application menu**
afterwards (on some desktops only after the next login). The entry lands at
`~/.local/share/applications/eix.desktop` (`Exec=eix-desktop`, `Icon=eix`) and the icon set at
`~/.local/share/icons/hicolor/` (`256x256/apps/eix.png` plus the other sizes and the SVG). Both
come from `assets/eix.desktop` and `assets/icon/`; regenerate the PNGs with
`python3 assets/icon/make_icon.py`. A missing source now fails the install instead of quietly
skipping the entry. To remove it: `rm ~/.local/share/applications/eix.desktop` and
`~/.local/share/icons/hicolor/*/apps/eix.png`.

## 2. Configuring a provider

The config file lives at `~/.config/eix/config.toml` by default. Exactly one provider sets
`default = true`; if no provider is configured at all, eix falls back to the OpenAI-compatible
`https://api.openai.com/v1` endpoint with model `gpt-4o-mini` and `OPENAI_API_KEY`.

```toml
[providers.openai]
default = true
base_url = "https://api.openai.com/v1"
model = "gpt-4o-mini"
api_key_env = "OPENAI_API_KEY"
```

```sh
export OPENAI_API_KEY=$OPENAI_API_KEY
eix
```

Common variations:

- **Local models**: `base_url = "http://localhost:11434/v1"` with a local `model`.
- **Native protocols**: `kind = "anthropic"` / `"gemini"` / `"deepseek"`; it is inferred from a
  well-known `base_url`, and everything else is OpenAI-compatible.
- **OAuth**: `eix auth login anthropic`; the token is stored daemon-side, never in the config.
- **Separate planning and execution models**: set `plan` and `execute` under `[model_roles]`. When
  they differ, complex prompts get one automatic read-only planning pass on the `plan` model before
  the `execute` model takes over; simple prompts skip it. A session's `/model-plan` pin overrides
  the role for both Plan mode and this pass.

To manage credentials without hand-editing config:

```sh
eix provider presets                  # built-in endpoints and suggested models
eix provider add anthropic            # or --preset moonshot, --base-url, --model
eix auth login openai --api-key $OPENAI_API_KEY   # or --stdin / --no-browser for OAuth
eix auth list                         # where each provider's credential comes from
eix provider list                     # endpoint, protocol and credential source
eix model show                           # daemon default model and auth status
eix model list --all --refresh         # every discovered model; re-crawl the catalogs
eix model use openai/gpt-4o              # switch the default at runtime
eix model default                      # revert to the configured default
```

`/model` in the TUI shows the same catalog; `Ctrl-R` inside the picker forces a re-crawl.

Every setting is documented in [`config.tmpl.toml`](../config.tmpl.toml).

## 3. Core concepts

**Session**: one conversation plus one event log, with its own `cwd`, model, execution mode, and
permission policy. Many can run in parallel without interfering.

**Event log**: an append-only SQLite log. Each request rebuilds context from the log, which is why
fork, rewind, export, and multi-client sync are all just log reads.

**Pane**: one viewport in the TUI; a pane attaches to one session. The same session can be attached
by several panes (or several clients) at once.

**Execution mode**: `chat` / `plan` / `build` / `auto` / `full`, deciding what tools may do and when
approval is needed. `full` is the default. `chat` answers from general knowledge and the web without
reading or writing the workspace. `auto` keeps the `build` capabilities and adds a static risk
screen: only asks the analyzer flags as risky go to the intent model for review, so statically
low-risk asks still reach you and secrets, destructive effects, plugins and privilege escalation
never do. `full` lifts workspace path restrictions and allows "always allow" questions, but **hard
denials and explicit rules still apply**. Switch with `Tab` / `Shift-Tab` in the TUI, or
`eix mode build`.

**Context**: `AGENTS.md`, the workspace summary, the per-sector token budget, automatic compaction, and
cross-session memory are all assembled daemon-side. `/context` shows usage, `/stats` (or `/status`, and
`Space w` from normal mode) toggles a sidebar on the right fifth of the screen that plots
pressure, cache reuse, tool latency and patch size, and `/effort` changes the reasoning level.

The `/stats` sidebar never takes the keyboard: panes keep focus, the prompt keeps typing, and running `/stats`
again hides it. It follows the focused pane, so switching sessions shows that session's numbers, and it
refreshes while a turn runs.

## 4. TUI

```sh
eix [--session ID]
```

### Keys

| Key | Action |
| --- | --- |
| `F1` | Toggle searchable help |
| `Ctrl-m` | Toggle dictation: first press starts, second stops |
| `Space m` (opt-in) | Hold to talk; bind `voice = "leader m"` first |
| `Ctrl-p` | Command palette (normal or insert mode) |
| `Ctrl-t` | Cycle reasoning level |
| `Ctrl-/` / `Ctrl-_` / `Ctrl-7` | Model picker |
| `Space o` / `Space h` | Session picker / input timeline |
| `Space f` / `Space s` / `Space w` | File picker / content search / stats sidebar |
| `Space n` / `Space W` | New session / move into a new worktree |
| `Space a` / `Space b` | Approval inbox / background processes |
| `Space v` / `Space t` / `Space r` | Horizontal / tabbed / Fibonacci layout |
| `Space l` / `Space x` | Cycle layout (including fibonacci-diagonal / grid / stack-hori / stack-vert / main-bottom) / abort the current turn |
| `Ctrl-g` | Toggle the git changes window: the whole frame becomes the panel plus the diff preview, with no prompt box. `Esc`/`q` hands the frame back to the sessions, and so does `i` except on a commit, where it starts an interactive rebase: no chord reaches inside the window except `Ctrl-g`, which closes it. Five bands are always on screen, each showing one of its panels; `1` files / `2` worktrees / `3` branches / `4` commits / `5` stash focus a band and restore the panel it last showed, `h`/`l` step to the band above/below and wrap around, `]`/`[` cycle inside the focused band. Top: files (branch, ahead/behind and linked worktree in the title; one tree for the whole worktree, with no per-stage grouping - a path that changed on both sides lists once, and the row's status letter and directory name are green while it sits in the index and red while it is only in the worktree; `j/k` move, `Ctrl-e`/`Ctrl-y` half-page, `Ctrl-f`/`Ctrl-b` (or `.`/`,`) page, `v` starts a range that `j/k` extends (`Esc` cancels the range before it can close the window, and `x` then acts on every row it covers), `Space` stages, `u` unstages, `d` opens the discard menu (the whole selection, or only its unstaged half), `a` toggles every change into the index, `D` opens lazygit's reset menu for the whole working tree (nuke it, discard the unstaged half, discard the untracked files, discard the staged half, then soft / mixed / hard reset), `c` commits the index in a dialog, `C` commits with the editor (same dialog), `A` amends the last commit, `s` stashes everything, `S` opens lazygit's stash menu (all / keep the index / include untracked / staged / unstaged), each asking for an optional message, `?` opens the key list as a searchable picker, one row per key with its explanation as the detail and a full copy in the preview, `Tab` folds a directory, `-`/`=` fold and unfold everything, `/` filters, `y` copies the path, `e` opens it in `$EDITOR`, `f` fetches, `x` discards the selection after confirming), submodules. Worktrees: their own band, one row per checkout. Each row says whether that checkout is `dirty` or `clean` and how far it sits from the base branch (`main`, else `master`) as `vs main ↑n ↓n`, which is what tells you a checkout still holds unmerged work: an `eix/<slug>` branch has no upstream, so counting against one would always read zero. `Space`/`Enter` moves this session to the row's checkout through the same `SetCwd` path `/cd` takes, `N` opens a second session in it instead, `o` opens it in `$EDITOR`, `y` copies its path, `n` adds one prefilled with eix's own `.worktrees/<slug>` and branch `eix/<slug>`, `d` removes it, and `p` prunes the entries whose directory is gone (a `d` on those fails, since `git worktree remove` needs the checkout to exist). Middle: branches (`Space`/`Enter` checks out, `R` renames it (the dialog opens pre-filled), `c` copies its name, `-` checks out the previous branch, `T` tags it, `M` merges it into the checked-out branch, `n` creates one from a typed name, `d` deletes, `r` rebases the checked-out branch onto it, `F` force-checks it out after confirming, `c` checks out a typed branch name (offering to create it when it is missing), `f` fetches and then fast-forwards it to its upstream without a merge commit, `u` opens the upstream menu — set, unset, rebase onto — with the remote branch pre-filled), remote branches and tags (`Space` checks out — tracking it, or detached for a tag — `Enter` previews, `c` copies its name, `d` deletes a tag, `P` pushes the tag to a typed remote, pre-filled with `origin`). Bottom: commits (`Space` checks it out detached, `C` copies the commit, `V` cherry-picks the copy onto the checked-out branch, `p` cherry-picks the commit under the cursor, `s`/`f` squash/fixup it into the one below after a `y/n` prompt, `d` drops it the same way, `A` amends the top commit with the staged changes, `T` tags it, `t` reverts it with a new commit, `r` rewords the subject in a dialog, `R` rewords the whole message in `$EDITOR`, `g` opens the reset menu (mixed / soft / hard, the hard one asks first), `i` starts an interactive rebase from that commit in the terminal, `e` stops the rebase on it so it can be amended, `c` opens the fixup-message menu mid-rebase — keep the fixup's message or drop it), and reflog. `Enter` on a file opens a line cursor over its diff in the right pane (`j`/`k` move, `g`/`G` jump, `Space`/`s`/`u` stage or unstage the line or the `v` range, `Esc` returns to the files), `o` opens the full text, `F` fetches, `p` pulls (outside the commit list), `P` pushes after a `y/n` prompt (`P` in the tag list pushes that tag instead) (a push git rejects because the remote moved on offers `--force-with-lease`), The stash has its own band at the very bottom (`Space` applies, `g` pops, `d` drops), the bands split the height 40 / 15 / 10 / 30 / 5 percent, worktrees holding a share of their own because a task per checkout is the common case, `+` gives the panes the bottom half and `H`/`L` scroll a wide diff sideways, and a commit row shows the branches and tags pointing at it. `R` rescans (except in branches — rename, force checkout — and commits, which rewords). Inside a menu `j`/`k` move, `Enter` or the item's own key picks, `Esc` closes. `z` resets HEAD back to where the last write found it and `Ctrl-z` replays that write; both refuse while the worktree has uncommitted changes, since `reset --hard` would take them along. In the commit list a commit the upstream already has dims, while one still to push keeps the accent colour. The commit list draws `git log --graph` lanes in front of each row, `W` swaps the diff between one column and old/new side by side, `w` commits the index without running the hooks, `S` squashes the row and every commit above it into one (`reset --soft` then `commit -C`), `F` parks the staged changes in a `--fixup` commit for the row, and `N` on a branch moves the row and everything above it onto a new branch, rewinding the current one, and `i` opens the rebase todo in the window itself: `j`/`k` move, `p`/`r`/`e`/`s`/`f`/`d` set pick / reword / edit / squash / fixup / drop, `Ctrl-j`/`Ctrl-k` move a line and `Enter` runs the rebase. |
| `Tab` / `Shift-Tab` | Switch execution mode |
| `Ctrl-1…9` | Focus the Nth session (requires the kitty keyboard protocol) |
| `Enter` / `Esc Esc Esc` | Send or queue the prompt / abort and return to the transcript |
| `q` / `Z` / `Ctrl-c` / `Ctrl-d` | Close the pane / quit from normal mode / quit from any mode |

The prompt is a native Vim modal editor with motions, operators, counts, undo, and leader chords,
and it needs no subprocess. `[keys]` rebinds global, normal, and leader bindings (navigation inside
overlays is fixed). A binding may list several comma-separated keys, and a leader chord is written
as `new_session = "leader n"`.

Typing `@` at the start of a line or after whitespace opens the file picker; `\@` inserts a
literal `@` instead. In the file, image, grep, skills, and session pickers, `Tab` marks rows so
`Enter` inserts several `@path` mentions at once or opens one pane per marked session (panes that
are already open are not duplicated). Prefixing a picker query with `#` (for example `#main`)
filters with the rest of the query and shows each row's fuzzy match score; the grep and plugin
pickers keep `#` literal because the daemon owns their matching.

`/editor` opens a picker for the prompt key map, with `plain` for people who do not want Vim modes:
every printable key types, arrows/Home/End move the caret, and Backspace/Delete/Ctrl-W/Ctrl-U/
Ctrl-K edit like a shell prompt. Esc leaves the prompt instead of switching modes, Enter sends and
Shift/Alt-Enter adds a line, and the status badge shows `T` (typing) rather than a mode letter.
`vim` restores the modal editor. The picker preselects the flavour in use, and
`/editor vim` / `/editor plain` set it directly; either way the choice is remembered in
`prefs.json` across restarts.

A pasted screenshot is attached to the next prompt instead of its path being typed. The strip under
the draft names the attachment and previews it on terminals with a graphics protocol. Press
`Backspace` with the cursor at the start of the draft to drop the image the strip shows, or use
`/image clear` for all of them. The files stay in the spill directory, so a queued turn that already
references one still resolves.

### Slash commands

| Command                                                    | Action                                                                |
| ---                                                        | ---                                                                   |
| `/help`  `/abort`  `/exit`  `/q`                           | Help / abort the turn / quit (`/quit` still works)                    |
| `/new`  `/log`                                             | New session / reprint the transcript                                  |
| `/model`  `/model-plan`                                    | Pin this session's execution / planning model (also used for auto-planning) |
| `/rewind`  `/undo`  `/redo`                                | Checkpoint rollback for files and conversation                        |
| `/revert`                                                  | Remove one request, undo only its file changes, keep later turns      |
| `/context`  `/stats`  `/effort`                            | Context usage / toggle the charts sidebar / reasoning level           |
| `/interrupt`                                               | How eagerly the agent may ask or interrupt you                        |
| `/branch`  `/diff`  `/goal`  `/loop`  `/schedule`          | Branch, show the diff, long-running goals, loops, schedules           |
| `/ready`  `/integrate`                                     | Queue for integration / show integration status                       |
| `/new-worktree`                                            | Move the current session into a new worktree                          |
| `/projects`  `/project`                                    | Projects overview / open this project's coordinator pane               |
| `/tasks`                                                   | Routed tasks of this project · `r` dispatches, `x` cancels             |
| `/doctor`  `/voice`                                        | Self-check / voice input                                              |
| `/config`                                                  | Edit the config in `$EDITOR`, in a window of the terminal eix runs in |
| `/share`  `/share stop`                                    | Create a password-protected web link for this session / revoke it     |
| `/code-review`  `/security-review`  `/simplify`  `/verify` | Built-in prompt templates                                             |

`/share` needs `[server] http` and prints a URL plus a generated password. Guests see user and
assistant messages and attached images, and can send prompts; tool calls, reasoning and system
context stay private.
Set `[server] public_url` when guests reach the daemon through a hostname or TLS proxy.

The complete list is in the `F1` help panel or in `DESIGN.md` (section 19).

A project coordinator is an ordinary session: it appears in `/sessions` (and `Space o`), it can be
found by name, and it opens in a pane like any other. The only difference is a `◆` badge in its
list row and its pane title. `/project` is a shortcut that opens that coordinator pane for the
project of the session you are looking at — it is not a separate page. A new session or a bare
`eix` launch never starts on the coordinator: even when it is the only session in the directory,
the client opens a normal session and leaves the coordinator to `/project` (or `Space p`). `/tasks`
is the routed task board: `r` dispatches the selected task, `x` cancels it. Which sessions and
tasks belong to a project is decided by its root directory — a git repository's main work tree, or
the directory itself when it is not a repository. `DESIGN-projects.md` explains the model.

### Approvals and diffs

High-risk patches open a **per-hunk** diff, and both approve and deny accept a reason. `Space a`
opens the cross-session approval inbox. Without the TUI, use the CLI:

When a language server handles the file, the card also lists the errors the patch would *introduce*,
read from the post-patch buffer before anything is written: the server is handed the new text, asked
for diagnostics, and then put back on the bytes on disk. Only errors are counted, and only ones the
file did not already have (matched by message, so an edit that shifts later lines does not make every
error look new). The line is advice, not a veto: Approve stays the first action. No server, no new
error, or a check that takes longer than four seconds simply leaves the line out.

`/diff` opens the working-tree diff as a picker, one row per file followed by one row per hunk.
`Space` picks hunks (a check mark stays on the row across scrolling and filtering), and `Enter`
stages every picked hunk in one `git apply --cached`; `Enter` on a hunk with nothing picked stages
just that hunk. `/diff staged` reads the index instead, so the same rows unstage. Picks cannot mix
directions in one apply, and a pick whose row disappeared (the diff changed underneath) is refused
rather than silently applying a partial selection.

`/interrupt` is the single control for how much the session may interrupt you and how much the
agent may ask. The policy is stored on the session (`session.interrupt` over RPC,
`PATCH /api/v1/sessions/{id}` over HTTP), so every client attached to it agrees.

 | Value     | Behavior                                                                                                                                 |
 | ---       | ---                                                                                                                                      |
 | `always`  | The agent may ask; a card from any pane takes the keyboard and scrolls its pane to itself.                                               |
 | `focused` | The agent may ask; only the pane you are reading interrupts, while a background pane's card waits silently (the default).                |
 | `never`   | The agent never asks and never waits for approval. No cards are raised or moved; it picks the best feasible option, states the assumption, verifies the result itself and continues until a real blocker remains. |

`never` is for unattended runs: the turn keeps going instead of blocking on a card nobody will
answer. Explicit deny rules, secret paths and catastrophic commands still stop the turn, and
auto-approved calls are recorded as permission events, so the decision stays auditable.

Run `/interrupt` with no argument for a picker, or pass the value directly (`/interrupt never`).
The interrupt policy has no keyboard shortcut. The same choices are available outside the TUI:

```sh
curl -s -X PATCH "$EIX/api/v1/sessions/$SESSION_ID" \
  -H "X-Eix-Token: $EIX_TOKEN" -H 'content-type: application/json' \
  -d '{"interrupt":"never"}'
```

```sh
eix approvals            # list every pending approval
eix approve --hunks 0,2   # approve only hunks 0 and 2
eix deny --reason "try another approach"
eix answer 1         # answer a question from the agent
```

## 5. CLI

The CLI and the TUI operate on the same sessions, which suits scripts, status bars, and remote
shells.

### Sessions

```sh
eix ls [--archived]      # list
eix new [--name N] [--cwd P] [--model M] [--worktree|--shared] [--mode M]
eix chat [--session ID]     # plain-text interaction (no TUI)
eix send [--session ID] "..."  # send once and stream the reply
eix exec [OPTIONS] PROMPT     # one-shot run: answer on stdout, progress on stderr
eix log [--session ID]    # print the persisted transcript
eix rename [--session ID] NAME
eix abort [--session ID]
eix delete <session>
eix archive <session> [--undo]   # hide but keep the events
```

### History and branching

```sh
eix fork [--at SEQ] [--name N] [--worktree|--shared] # copy history into a new session
eix rewind [--at SEQ] [--name N]   # fork and roll the workspace back before SEQ
eix undo / eix redo                     # hide / restore the most recent turn
eix timeline [--limit N] [--json]   # turn list for navigation
eix export [--output FILE]     # export JSON
eix import <file> [--name N] [--cwd P] # import as a new session
```

`fork` shares files by default; only `rewind` touches the workspace. Both preserve the complete
event history.

### Background processes

```sh
eix ps [--session ID] # list background processes
eix tail PROCESS     # follow the tail of the log
eix kill PROCESS     # stop it
```

### Worktrees and integration

```sh
eix worktree list
eix worktree rm <SESSION_ID> [--force]
eix ready [--session ID]
eix integrate [status | continue | retry]
```

Mechanics (directory conventions, rebase-conflict backups, base branch resolution) are in
[worktree.md](./worktree.md).

### Status and external tooling

```sh
eix status [--json]       # daemon and session summary; --json feeds status bars
eix pick [--query Q] [--limit N] # id<TAB>name<TAB>status<TAB>cwd, for rofi or fzf
eix doctor             # build/handshake/config diagnostics; exits non-zero on warn/fail
eix doctor --json      # the same diagnostics as structured JSON
eix sandbox check [--json] # effective sandbox policy, without starting a daemon
eix completion bash|zsh|fish # print a shell completion script
eix daemon             # start or attach and print status
```

`eix --version` and `eixd --version` print `<version>+<git sha>[-dirty] <build date>`, so two
installs of the same commit can be told apart. `eix doctor` compares that build id, the protocol
version and the daemon's config load time with the client, printing one `ok` / `warn` / `fail`
line per check and exiting `1` when anything needs attention. A `warn config` line means the
daemon started before the current `config.toml` was written: restart it to apply the file.

### Non-interactive runs (`eix exec`)

`eix exec` is the script-friendly form: exactly one turn runs, the final assistant text is written
to stdout (or `-o FILE`), and progress goes to stderr.

```sh
eix exec "summarize the error in build.log"
eix exec --json -o answer.txt "review this diff"   # JSONL events; answer also in the final line
eix exec --session 3f9 "what changed?"             # continue a specific session
eix exec --last "what changed?"                    # continue the most recently used session
eix exec --ephemeral --ask allow "run the tests"   # throwaway session, auto-approve tools
eix exec --timeout 120 "run the full test suite"   # give up after two minutes
eix exec --schema answer.json "list the touched crates"  # require a JSON answer
eix exec --image screenshot.png "what is wrong here?"
echo "explain this patch" | eix exec -              # read the prompt from stdin
```

`--timeout SECS` bounds the whole run (the turn is cancelled and the command exits 4).
`--schema FILE` asks the model for JSON matching the schema, makes one corrective round when
the answer does not validate, and exits 5 if it still fails. Supported keywords: `type`,
`required`, `properties`, `items`, and `enum`; Markdown fences around the JSON are stripped.
`--image PATH` (repeatable) attaches an image, and a prompt of `-` reads stdin.

A new `build` session in the current directory is created unless `--session ID` or `--last` is
given. `--ask` controls tool approvals:

| value | behaviour |
| ----- | --------- |
| `deny` (default) | every approval is denied; the model is told why |
| `allow` | approvals are granted once, without asking |
| `never` | `session.interrupt = never`; the daemon does not ask at all |

Questions from the model are answered with the recommended (first) option. `--json` emits one
object per line (`session`, `event`, `tool`, `approval`, `usage`, `final`). `--ephemeral` deletes
the session after the turn (and only works with a new session). `--mode`, `--model`, and `--cwd`
apply when the session is created.

Exit codes are stable for scripts: `0` success, `1` usage/config error, `2` a tool approval was
denied, `3` the turn failed, `4` the timeout expired, and `5` the final answer did not satisfy
`--schema`.

## 6. Remote access and multiple clients

The daemon exposes both HTTP and TCP entry points, authenticated by pairing tokens.

```sh
eix pair --name laptop         # mint a one-time pairing code
eix --tcp 127.0.0.1:7777 --token <TOKEN> tui

# On the new machine: redeem the code and store the token for later runs.
eix client claim 4F2A-9C11 --server http://127.0.0.1:7777 --name desktop
eix --tcp 127.0.0.1:7777 tui   # picks up the stored token automatically
eix client forget              # remove the stored token
```

`--tcp` / `--token` also work through the environment variables `EIX_TCP` / `EIX_TCP_TOKEN`.

HTTP endpoints are `/health`, `/openapi.json`, `/stats`, `POST /rpc`, and the SSE stream at `/events`. A new
client first exchanges its pairing code for a token with `POST /pair`. Rust clients use
[`eix-sdk`](../crates/eix-sdk), TypeScript clients use [`clients/ts`](../clients/ts).

Editor side:

- **Neovim**: the plugin is an independent daemon client and does not take over buffers or
  keymaps; see [nvim.md](./nvim.md).
- **ACP**: `eix acp` runs an Agent Client Protocol adapter over stdio.

```json
{ "agent_servers": { "eix": { "command": "eix", "args": ["acp"], "env": {} } } }
```

## 7. Voice input

`[voice]` is enabled by default, but audio is **only captured when you ask for it**:

- `Ctrl-m` starts dictation and the next press stops it, the same gesture as `/voice`. It works
  from insert mode too, which makes it the key to use while typing.
- Hold-to-talk is opt-in: set `[keys] voice = "leader m"` and that chord holds to talk, stopping
  and transcribing on release (this needs key-release reporting, that is, the kitty keyboard
  protocol; terminals without it degrade to press-once-to-toggle, with a 60-second ceiling as a
  backstop). A waveform popup above the prompt shows the last two seconds while capture is open.
- `/voice` starts and stops manually, which suits long passages.

The engine is chosen automatically: `sherpa` when SenseVoice is installed, otherwise `whisper`.
Model placement, download verification, `args` semantics, and troubleshooting are covered in
[voice-setup.md](./voice-setup.md) and [voice.md](./voice.md).

## 8. Configuration

### File precedence

1. `--config PATH` or `EIX_CONFIG`: **highest priority, and the project layer is no longer merged**
(reproducible config).
2. `~/.config/eix/config.toml`: global.
3. `.eix/config.toml` in each ancestor directory: the nearer to the current directory, the
higher the priority.

`-c key=value` (alias `--set`) applies after every file layer, is repeatable, and accepts dotted
paths: `-c model=qwen3 -c server.tcp=127.0.0.1:7777`. The value is parsed as TOML when possible,
otherwise as a plain string. When `eix` starts the daemon itself, the overrides are forwarded to it.

Tables merge and arrays replace. The project layer is treated as untrusted: `{env:}` / `{file:}`
expansion does not apply, and executable-policy tables (`plugins`, `integration`, `worktree`, and
`lsp`) are stripped with a warning, since those belong in the global config only.

### Main sections

| Section                                | Contents                                                                                                                                         |
| ---                                    | ---                                                                                                                                              |
| `[providers.*]` / `[provider_runtime]` | Model endpoints, credentials, timeouts, retries                                                                                                  |
| `[models]` / `[model_roles]`           | Model catalog; which model `plan` / `execute` / `review` use                                                                                     |
| `[tools]`                              | Sandbox, network allowlist, snapshots, parallel sub-agent count, allow/ask/deny rules                                                            |
| `[context]`                            | Token budget, compaction threshold, `AGENTS.md` and other instruction files                                                                      |
| `[integration]` / `[worktree]`         | Integration queue and worktree policy                                                                                                            |
| `[keys]` / `[theme]`                   | Key bindings and colors                                                                                                                          |
| `[git_changes]`                        | Git changes window edge (`left`/`right`), optional share of the frame (`percent`, defaults to 25) and fixed width (`width`, wins over `percent`) |
| `[notifications]`                      | Bell or external command when attention is needed                                                                                                |
| `[voice]` / `[voice.*]`                | Voice toggle, capture thresholds, engine, models                                                                                                 |
| `[mcp.servers.*]` / `[plugins.*]`      | MCP servers; out-of-process plugins                                                                                                              |
| `[images]` / `[math]` / `[formatter]`  | Image and formula rendering, formatting                                                                                                          |
| `[lsp]`                                | Language servers and diagnostics, see [LSP and language servers](./lsp.md)                                                                       |
| `[server]`                             | HTTP / TCP listeners and token                                                                                                                   |
| `[compations]`                         | Compatibility layer for other harnesses' global and project resources                                                                            |

`~` is **not expanded** in paths; write an absolute or relative path instead.

Permission rules live under `[tools]`, with the semantics **deny first, then the most specific
ask/allow/sandbox**. Project-level rules may only tighten (a permissive rule is downgraded to
`ask`), and rejected entries show up in `security_warnings` (visible through `eix doctor`).

## 9. Extending

- **Skills**: directories holding `SKILL.md`, loaded by name, discoverable on demand through `tool_search`.
- **Commands**: store frequently used prompts as slash commands.
- **Agents**: custom prompts and tool sets for main agents and sub-agents.
- **MCP**: `[mcp.servers.*]`; remote servers support OAuth through `eix mcp auth` / `eix mcp logout`.
- **Plugins**: out-of-process JSON-RPC or in-process dylib. From scaffold to release:

```sh
eix plugin new my-plugin --python  # or --dylib
eix plugin run my-plugin   # run in the foreground and watch the handshake
eix plugin test my-plugin
eix plugin pack my-plugin  # generate eix-plugin.sums
eix plugin verify my-plugin
eix plugin install my-plugin
eix plugin verify-lock  # compare installed files against plugins.lock
```

Publisher signatures use `eix plugin trust <publisher> <base64-ed25519-key>`. Protocol details are
in [plugins.md](./plugins.md) and [plugin-dylib.md](./plugin-dylib.md).

## 10. Security model

| Layer           | Mechanism                                                                                                                                                                     |
| ---             | ---                                                                                                                                                                           |
| Mode            | `chat` has no file or shell access; `plan` is read-only; `full` is the default; `auto` adds a static risk screen plus a model review for flagged asks; `full` is the loosest |
| Sandbox         | `bwrap` restricts filesystem and network; `[tools] sandbox = "required"` enforces it                                                                                          |
| Risk assessment | Judged per call; low and medium-risk workspace patches apply directly                                                                                                         |
| Approval        | Per-hunk for high-risk patches; a snapshot precedes `exec_command`                                                                                                            |
| Audit           | Every tool decision is recorded                                                                                                                                               |
| Rollback        | `rewind` rolls back both conversation and files                                                                                                                               |

## 11. Development and troubleshooting

```sh
cargo build --release
cargo test --offline -p eix-core --lib
cargo test --offline -p eix-tui --bin eix  # note --bin eix, otherwise the tests do not compile
cargo test --offline -p eixd --lib
```

Sessions, tools, worktrees, MCP, and approvals all live in the daemon, so a TUI crash loses no
sessions; just reconnect. After an upgrade, a running daemon still holds the old binary, so exit
`eix` and reopen it (or restart with `eix daemon`) for the new build to take effect.

`eix doctor` is the first command to run: it checks config parsing, path reachability, and daemon
state together.
