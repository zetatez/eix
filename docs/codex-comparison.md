# eix vs Codex CLI: tradeoffs and what to borrow

## Provenance

Compared **eix** (`master`) with **codex-cli 0.167.0** (`codex --version`, installed at
`~/.npm-global/lib/node_modules/@openai/codex`). That package ships only `bin/codex.js`,
`package.json` and a platform binary — **no Rust source, no vendored tree** — so no Codex claim
below comes from its implementation. Codex statements are tagged:

- `[verified locally]` — backed by `codex --help`, `codex exec --help`, `~/.codex/config.toml`,
  a `rollout-*.jsonl` session file, or the shipped package contents.
- `[unverified]` — general knowledge; no local evidence. Each names what would settle it.

Every eix claim is primary-source from this repository. eix is verified here; Codex is not.

## Dimension table

| Dimension | eix (`file:line`) | Codex (evidence) | Tradeoff | Verdict |
|---|---|---|---|---|
| Permission shape | One axis: `SessionMode` (`crates/eix-core/src/session.rs:216`), default `Full` (`:236`) | `approval_policy = "on-request"` in `~/.codex/config.toml` [verified]; separate sandbox mode via `-s/--sandbox` (`codex exec --help`) [verified] | Two axes let "full access, still ask"; eix conflates capability with interruption (`crates/eixd/src/permissions.rs:541`) | codex better |
| Enforcement depth | `SandboxMode` at `crates/eix-core/src/config.rs:377`; `auto` = bubblewrap namespaces when present, **silently unsandboxed when absent** (`crates/eixd/src/tools.rs:3136-3148`, `crates/eix-core/src/sandbox.rs:22`) | Linux/macOS kernel sandboxes (Landlock/seccomp, seatbelt) [unverified; a `codex sandbox` subcommand exists — `codex --help`] | eix has real OS isolation (namespaces), but a missing `bwrap` degrades silently instead of failing | codex better |
| Patch application | Codex-compatible `*** Begin Patch` grammar (`crates/eixd/src/tools.rs:2320`); three match tiers exact → rstrip → trim (`:2637`) | Four tiers incl. escape/Unicode normalisation [unverified; needs the `seek` implementation] | Whitespace/CRLF covered; escape- or NFKC-mangled output is not | equivalent (after `346ceda`) |
| Approval ergonomics | "Always" rules are **in-memory per session** (`crates/eixd/src/permissions.rs:364-365`); card `Esc` dismisses nothing (`crates/eix-tui/src/tui/app/approval.rs:85-87`) | `-c` overrides and project `trust_level` persist on disk [verified]; durable per-command approvals [unverified] | eix re-asks after a daemon restart, which hurts long autonomous runs | codex better |
| Durability | SQLite, transactional, with restart recovery (`aa99d13`) | Append-only JSONL rollouts, `~/.codex/sessions/YYYY/MM/DD/rollout-*.jsonl`, `session_meta` record [verified]; ships `migrate-rollouts`, `migrate-nfs-db` [verified] | eix trades trivial diffability for transactions and queryability — the right trade for a task board | eix better |
| Context management | Explicit `budget_tokens` (`crates/eix-core/src/config.rs:1197`), `auto_compact_threshold` default **0.85** (`:1217`, `:1246`), keep-tail 16k–24k (`:1222`), trigger at `crates/eixd/src/server/prompts.rs:378` | Token budget + threshold compaction [unverified] | eix is explicit, tunable and tested; not a gap | eix better |
| Instruction files | global → `.eix/PROJECT.md` → root..cwd, later file wins (`crates/eixd/src/context.rs:1974-1994`) | `AGENTS.md` up-tree merge [unverified] | Both layer; eix's stated "more specific comes later" is explicit for monorepos | equivalent |
| Scripting surface | 110 catalog methods (`crates/eixd/src/api_catalog.rs`), generated `docs/api-reference.md`; `--json` on many CLI verbs (`crates/eix-tui/src/main.rs:639`); `acp` mode (`:501`) | `codex exec` non-interactive with `--json`, `-o/--output-last-message`, `--output-schema`, stdin prompt [verified] | eix is stronger for long-lived clients, thinner for one-shot shell pipelines | different, not a defect |
| Config surface | 166 template keys, one flat TOML namespace (`config.tmpl.toml`) | Dotted per-run override `-c foo.bar=value` [verified]; per-project `trust_level` [verified] | eix cannot express a per-run knob set without editing files | codex better |
| Multi-agent | Coordinator + worker, task board, per-file locks, restart recovery (`crates/eix-core/src/projects.rs` `Task`) | Single-agent loop only; `resume`/`fork`/`queue` switch sessions [verified] | eix pays distributed-state cost and gains parallel dispatch; Codex buys predictability | eix better |
| Testing | 261 `eix-core` tests, 854 `eix-tui`; prompt test bounds **size** (`crates/eixd/src/server/tests.rs:1425`, <1230 tokens); no `insta` in `Cargo.toml` | Golden/snapshot prompt tests [unverified] | eix never locks prompt *text*, so a wording regression is silent | codex better |

Dropped: **tool surface shape** (eix's 14 dispatch arms vs Codex's shell+patch pair could not be
grounded on the Codex side without source) and **CLI subcommand breadth** (`codex --help` lists
~25 verbs, but comparing them to `eix`'s verbs needs behaviour, not names).

## Worth adopting, ranked

1. **Split approval policy from capability mode.**  eix auto-allows every unruled ask once a mode
   grants it (`crates/eixd/src/permissions.rs:541`), so "full writes, but ask me first" is
   inexpressible. Smallest: a `tools.approval` enum consulted before `:541` in the same file;
   ~100 lines plus a template and docs row. Risk: one new key, and the default must reproduce
   today's behaviour exactly.
2. **Persist "Always" rules.**  They vanish on restart because `session_rules` is held in memory
   (`crates/eixd/src/permissions.rs:364-365`). Smallest: a `session_rules` table in
   `crates/eixd/src/store.rs`, loaded when a session attaches; ~150 lines. Risk: stale grants —
   key them by session + tool + argument prefix.
3. **Golden prompt test.**  The only prompt test bounds length
   (`crates/eixd/src/server/tests.rs:1425`), not wording. Smallest: assert `BASE_SYSTEM_PROMPT`
   against a checked-in `.golden` file in `crates/eixd/src/server/tests.rs`; ~80 lines, no new
   dependency. Risk: churn — snapshot the base prompt only, not the per-tool fragments.
4. **A machine-readable one-shot run.**  `send` prints prose and takes no `--json`
   (`crates/eix-tui/src/main.rs:554`); scripted use must go through ACP or the socket. Smallest:
   `eix send --json` emitting the existing `session.event` JSONL; ~60 lines. Risk: a second
   output contract to keep in sync with the event kinds.
5. **Per-run config overrides.**  166 flat keys (`config.tmpl.toml`) with no way to vary a single
   knob for one run, unlike Codex's `-c key=value` [verified]. Smallest: accept repeated `-c` in
   `crates/eix-tui/src/main.rs` and layer it over the loaded `Config` before use; ~80 lines.
   Risk: the override path must keep the project-layer sanitisation in `docs/config.md` §2, or it
   becomes a way to smuggle executable policy into an untrusted repository.

Patch matching is **not** on this list: ambiguity and multi-file atomicity were closed in
`346ceda`.

## Deliberately not adopting

- **Flattening the permission model into one ceiling.**  Per-file write locks and overlap-aware
  dispatch key off a task's declared write set; collapsing capability, sandbox and approval into
  a single enum would make the scope guard in `crates/eixd/src/server/sessions.rs` unenforceable.
- **A `--dangerously-bypass-*` posture.**  `SandboxMode::Auto` already degrades silently to
  unsandboxed when `bwrap` is missing (`crates/eixd/src/tools.rs:3147`); adding a bypass flag
  removes the last backstop rather than trading one cost for another.
- **JSONL as the primary session store.**  The board needs transactions, leases and rewind;
  Codex itself ships migration tooling for this (`migrate-rollouts`) [verified].

## Already ahead — do not re-open

- Context budgeting: explicit budget, 0.85 compaction threshold, 16k–24k verbatim tail
  (`crates/eix-core/src/config.rs:1197-1246`).
- Instruction precedence root→cwd with later-wins semantics (`crates/eixd/src/context.rs:1974-1976`).
- Prompt discipline: hard 1230-token ceiling enforced by test (`crates/eixd/src/server/tests.rs:1425`).
- Patch grammar and CRLF tolerance (`crates/eixd/src/tools.rs:2320`, `:2637`, plus `346ceda`).
- Durable multi-agent orchestration: coordinator, task board, per-file locks, restart recovery.
- Config docs parity is enforced by test since `634caa0`.
