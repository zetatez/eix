# Context and context management

Every request has to fit the system prompt, the instruction files, the tool definitions, the skill
catalog, the conversation history, and tool output. `[context]` decides how that package is
trimmed and when compaction fires.

## 1. What a request is made of

Ordered from most to least stable:

1. **System prompt**: the built-in text plus the agent's `prompt`.
2. **Instruction files**: `AGENTS.md` and friends, see section 3.
3. **Tool definitions**: built-in tools, MCP tools, plugin tools.
4. **Skill catalog**: `<available_skills>`, one description line each; bodies are read on demand.
5. **Workspace summary**: cwd and top-level entries (`workspace_summary`); git status lives in the
   separate environment section.
6. **Conversation history**: user messages, assistant messages, tool calls and results.

The first few items form a stable prefix; only the last one keeps growing. Compaction touches the
history and nothing else.

## 2. Settings

```toml
[context]
budget_tokens = 0                 # 0 = use the model window
reserve_tokens = 16384            # fixed headroom for the completion
auto_compact = true
auto_compact_threshold = 0.85     # compact before the budget is reached
auto_compact_keep_tokens = 0      # 0 = an eighth of the budget, 16000-24000
tool_output_tokens = 0            # 0 = a sixty-fourth of the budget
image_tokens = 1500
instructions_files = ["AGENTS.md"]
workspace_summary = true
```

`budget_tokens = 0` is the factory default (auto). The other numbers are **illustrative, not
factory defaults**. Before changing anything, read the `[context]` comment block in
`config.tmpl.toml`.

A configured `budget_tokens` below 128,000 is raised to 128,000 on load: a smaller request cannot
hold the system prompt, the instruction files and one tool round, so it would spend the session
compacting and re-reading instead of working.

Cross-session memory has its own table:

```toml
[memory]
max_chars = 6000                  # hard cap on one repository's notes
```

The `memory` tool refuses a write past the cap, so the injected note is normally complete. Raising
it buys room for accumulated conventions at the cost of conversation space; the memory sector caps
at `clamp(budget/32, 4096, 16384)` tokens.

| Field | Effect |
| --- | --- |
| `budget_tokens` | Soft ceiling for one request; `0` (default) uses the model window minus `reserve_tokens`, falling back to 32k when the window is unknown. A configured value below 128,000 is raised to 128,000 |
| `reserve_tokens` | Fixed headroom for the completion and estimate error (default 16,384); raised when the output budget needs more, capped at half of tiny windows |
| `auto_compact` | Whether to summarise old history automatically before the window overflows |
| `auto_compact_threshold` | Trigger ratio in (0, 1]; `0.85` (default) compacts before the untrimmed request reaches the budget, i.e. `window - reserve_tokens`; lower it to compact earlier |
| `auto_compact_keep_tokens` | Budget of recent conversation kept **verbatim** outside the summary. `0` (default) follows the window: an eighth of the budget, floored at 16,000 and capped at 24,000 (close to Codex's ~20k recent retention). This is the primary retention control |
| `tool_output_tokens` | Cap on a single tool result entering the request. `0` (default) follows the window: a sixty-fourth of the budget, between 4,000 and 16,000. The full output stays in the event log |
| `image_tokens` | Conservative per-image estimate, since vision pricing varies by model; overridable |

The cut point is token-based: eix walks backwards until it has kept roughly
the retention window of the newest conversation, and always keeps the newest user turn. There is no
separate minimum-turn setting. When the whole conversation is one turn that outgrew the budget, the
middle of that turn is summarized instead and the instruction plus the newest steps are kept, so a
long tool loop can still be reclaimed.

### Sector caps

Sector caps come from `BudgetPlan::for_budget`. The fixed sectors are absolute token caps that grow
much slower than the window, because the system prompt, an `AGENTS.md` and a directory listing do
not get longer just because the model does. History keeps 30% of the budget, and tools take the
rest. Only `tools` and `history` are trimmed to their cap, and only when the whole request is over
budget; the others are protected and dropped only when the request cannot fit at all.

| Sector | Cap |
| --- | --- |
| system | `clamp(budget/48, 4,096, 8,192)` — a warning threshold, see below |
| instructions | `clamp(budget/16, 8,192, 32,768)` — a warning threshold, see below |
| workspace | `clamp(budget/64, 1,024, 8,192)` |
| environment | `clamp(budget/128, 512, 4,096)` |
| history | `0.30 × budget` |
| tools | remainder, at least `budget/4` |
| memory | `clamp(budget/32, 4,096, 16,384)` |

Two rows are exceptions to "cap": the `system` and `instructions` sectors are **never truncated**.
The system prompt states how the agent works, and instruction files state the user's own policy;
cutting either silently drops part of what the model is meant to follow, and it cannot tell which
part went missing. When either exceeds its row's value, `eix doctor` reports the measured size and
the threshold, and the text still goes out whole. Shorten `provider_runtime.system_prompt`, the
`AGENTS.md` chain, or the installed skills instead.

The system ceiling matches what comparable harnesses ship (codex's main prompt is ~5.4-6k tokens,
opencode's variants 0.6-2.2k); eix's own base plus directives plus a 25-skill catalog measures ~3.5k.

## 3. Instruction files

`instructions_files` is a list of workspace-relative paths; missing files are skipped. In
addition, `AGENTS.md` is read once from the eix config directory (`~/.config/eix/AGENTS.md`).

Precedence matches the usual agent convention: the closer a file is to the current directory, the
later it is appended, and on conflict the later file wins. Put general preferences in the global
file and repository conventions in the project file.

This content lands in the "instructions" sector and is preserved ahead of conversation history.

## 4. Manual control

| Command | Effect |
| --- | --- |
| `/context` | Show current usage: per-sector estimates, budget, headroom |
| `/compact` | Compress the conversation into a summary once, now; takes no arguments |
| `/effort` | Change the reasoning-effort level, which shifts output length per turn |

The model can also call the `context action=new` tool. It takes effect at the start of the next turn: the
daemon writes a `ContextCleared` boundary before that turn's prompt, so earlier messages stay in the
transcript and are simply no longer sent. The current turn keeps its history, which means the model
does not lose the record of the call it just made. Use it when the next step needs only a
self-contained summary; nothing is summarized automatically.

Automatic compaction is checked before each turn and after every tool batch. It folds older history
into a summary and keeps the most recent `auto_compact_keep_tokens` verbatim, with the newest user
turn always retained.

Rolling compaction is **incremental and segmented**: once a summary exists, the next automatic
summary sends only the messages added since that compaction plus the previous summary, instead of
replaying the whole session. Each automatic attempt also folds at most about a quarter of the budget
(clamped to 32k-128k), so early pressure produces several smaller summaries instead of one huge
call. The first compaction still sends the live conversation. Automatic attempts are not time
limited: if a summary frees little or fails, it is retried as soon as new messages or tool results
arrive; `/compact` and context-length recovery run immediately regardless. When the provider cannot
produce a usable summary, eix writes a deterministic rollover note instead, so the request shrinks
without another failing summary call on every round; the full text stays in the event log.

Both automatic and manual compaction are **asynchronous**. The turn keeps running while the summary
model works; the `ContextCompacted` event is appended when it finishes, and the next ledger rebuild
(the next tool round or the next turn) loads it. `/compact` returns as soon as the request is
accepted, even while a turn is running. Repeated requests while a summary is in flight are merged
into one pending job.

Compaction is lossy: detail behind the summary exists only in the event log, not in the model's
context. Restate important facts in the conversation, or put them in `AGENTS.md`.

The summary is structured so another agent can resume from it: Objective, Requirements, Decisions,
Work State (Completed / Active / Blocked), Next Move, Relevant Files, and Important Context. Terse
bullets keep it small; exact paths, commands, errors, and user constraints survive. The transcript
streams the summary while it is written and keeps it beside `◇ context compacted` afterwards.

By default `budget_tokens` is `0`, which means "use the model window": the request budget grows
with a 128k or 1M model instead of compacting at a fixed 32k ceiling. The effective budget is the
window minus a fixed `reserve_tokens` (16,384 by default), so a 200k model gets 183,616 tokens and
a 1M model gets 983,616. The window comes from the model entry,
`[provider_runtime].context_tokens`, or a provider catalog entry that has already been fetched, so
the budget adapts to each model's maximum. When the window is unknown, eix starts from a
conservative 32k fallback and learns the route's real budget from the task's own traffic: a
successful request whose prompt approaches the current budget raises it by 1.5x (one step per
request, never a jump to the untrimmed backlog), and a context-length error lowers it (using a limit
named in the error when present). The result is stored
in `<data>/model_limits.json`, keyed by endpoint and model, so later turns, sessions, and restarts
reuse it. A small task never approaches the budget, so it neither grows the budget nor pays for a
separate probe request. Set an explicit `budget_tokens` to cap spending or to compact earlier; a
value above the window is clamped automatically. An explicit budget or a reported window still wins
over the learned value, but a budget learned from a real context-length failure is always applied as
a ceiling: a provider that reports a window it does not actually accept therefore cannot make eix
repeat the same overflow every turn.

Auto-compaction compares the **untrimmed** request size with the effective budget. With the default
`auto_compact_threshold = 0.85`, it starts while the request still has about 15% of the budget free,
so the summary runs before last-minute trimming and the newest 16k-24k tokens (roughly Codex's
recent-message retention) stay verbatim. Lower the threshold to compact earlier, or raise
`reserve_tokens` to leave more generation headroom.
Summaries reuse the session model and the conversation prefix, which keeps provider prompt-cache
hits high when the provider supports them.

A short pressure note is added only **after** the compaction trigger (2% past it, capped at 98% of
the budget) and only when the model window is known. It is compared against the
trimmed request, which trimming always brings to at most the budget, so the threshold has to stay
below 100% or it could never fire. The note means asynchronous compaction has not relieved the
request yet; it is never sent while compaction still has room to work, because a "near the limit"
nudge at that point makes the model wrap up instead of letting the summary run. The 32k fallback for
unknown windows never triggers the note.

Neither the note nor a compaction is a signal to stop. The note tells the model that compaction has
not caught up yet and to keep working, and the summary is prefixed with an instruction to continue
the task rather than restart or wrap it up. Compaction is bounded per turn only to break a provider
loop, not to force a hand-off: a long turn may summarize several times and then finish normally.

## 5. What gets sacrificed first

Roughly in this order:

1. The part of any tool output beyond `tool_output_tokens`, oldest first.
2. Older history folded into the summary.
3. The skill catalog: descriptions are truncated, then dropped, then trailing entries are lost.

When the request is still over budget, the normally-fixed sectors give way in this order:
`instructions`, `workspace`, `environment`, then `memory`. Environment is rebuilt on the next
round, so it goes before memory: a dropped `instructions`/`workspace` entry can be recovered by
reading the file, while memory facts cannot be rediscovered. Memory is first **halved** with an
explicit truncation marker, and only dropped when it is already down to 400 chars. A file edited
past `[memory] max_chars` by hand is injected truncated, also with a marker, so the model never
mistakes the head of a note for the whole of it.

Tool definitions and the system prompt are never trimmed, so **installing many MCP servers eats
conversation space** instead of being automatically shrunk. When the tool set grows, narrow it with
`allowed_tools`/`denied_tools` or disable servers you are not using.

## 6. Troubleshooting

**Every turn is slow and expensive.** Use `/context` to see whether tool definitions or
instruction files consume most of the budget; an oversized tool-output cap also inflates history.

**The model "forgot" earlier decisions after compaction.** A summary keeps only the essentials.
Put hard constraints in `AGENTS.md`, which compaction leaves untouched.

**Compaction fires after a few messages.** Check whether the model declares `context_tokens`,
whether an explicit `budget_tokens` is set below the real window, and whether
`auto_compact_threshold` is too small. With an unknown window eix stays at 32k until a real request
needs more, then caches the learned budget in `<data>/model_limits.json`; opening `/model` once
fetches the provider catalog, which can supply the window for listed models directly.

**Some skills are missing from the catalog.** The catalog is capped at 2% of the context window
and at most 8 KiB; entries at the end are dropped in order once the cap is hit.
