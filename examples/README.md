# eix examples

Ready-to-use agents, skills, commands, a plugin, and an MCP server. Every file here is verified
against the loader in `crates/eix-*`: the test `crates/eix-core/tests/examples.rs` copies these
directories into a scratch config tree, loads them through the real functions, and runs the plugin
and MCP server over their real wire protocols.

## Install

```sh
./examples/install.py --dry-run   # show the plan
./examples/install.py             # copy into ${EIX_CONFIG_DIR:-~/.config/eix}
```

`install.py` never overwrites an existing file unless you pass `--force`. It copies into
`${EIX_CONFIG_DIR:-${XDG_CONFIG_HOME:-~/.config}/eix}`, the same directory the daemon reads.

Append the two config fragments the script prints, then `eix doctor` and `/reload` in the TUI.

## Agents (`agents/` → `~/.config/eix/agents/`)

 | File                    | Role     | Use it for                                                                    |
 | ---                     | ---      | ---                                                                           |
 | `reviewer.md`           | both     | Bug-focused review of a diff or branch, P0-P3 with `path:line`                |
 | `test-writer.md`        | subagent | Add or repair tests for one module without touching production code           |
 | `security-auditor.md`   | subagent | Injection, authz, secret, and data-exposure audit                             |
 | `docs-writer.md`        | both     | Write user docs from the code, verified against the source                    |
 | `debugger.md`           | subagent | Find a root cause and prove the fix with a failing-first test                 |
 | `migration-writer.md`   | subagent | Schema change that is safe to deploy on live data and to roll back            |
 | `perf-hunter.md`        | subagent | Measure, name the bottleneck, and prove the gain                              |
 | `verifier.md`           | subagent | Re-run the checks behind a "done" claim and report what actually holds        |
 | `api-designer.md`       | both     | Design an API or wire format, with its compatibility class and migration path |
 | `architect.md`          | both     | Module boundaries and dependency direction, down to the shape of one module   |
 | `product-manager.md`    | both     | Scope a request into a spec with acceptance criteria and explicit non-goals   |
 | `backend-developer.md`  | both     | Implement a server-side change across data, domain, and request boundary      |
 | `frontend-developer.md` | both     | Implement a UI change in the app's own components, tokens, and states         |

Select a `both` agent in the TUI with `/agents`. A `subagent` agent is reachable only through the
model's `spawn_agent` tool. The name comes from the filename; `role`, `description`, and `model` are
the only frontmatter keys read.

Add your own: copy a file, rename it, rewrite the body. Agents append to the built-in system prompt
instead of replacing it, so keep the body focused on one way of working.

## Skills (`skills/<name>/SKILL.md` → `~/.config/eix/skills/`)

 | Skill                   | Use it for                                                                                |
 | ---                     | ---                                                                                       |
 | `db-migration`          | Zero-downtime schema changes, backfills, reversible down migrations                       |
 | `incident-response`     | Triage a production incident, stabilise, write the timeline                               |
 | `performance-profiling` | Measure first, find the real bottleneck, prove the gain                                   |
 | `release-checklist`     | Cut a versioned release, verify the artifact, roll out                                    |
 | `api-contract`          | Change a public API or wire format without breaking callers                               |
 | `debugging`             | Frame, reproduce, isolate, and prove a fix for a wrong-behaviour bug                      |
 | `test-design`           | Choose the layer and cases for a test, and keep it deterministic                          |
 | `sql-performance`       | Read the plan, then index or rewrite, and pay for the index                               |
 | `container-image`       | Multi-stage Dockerfile: small runtime, cached layers, no secrets in history               |
 | `eix-config-voice`      | Install the local speech engine and model so `/voice` works offline                       |
 | `eix-config-latex`      | Install TeX and converters so display math renders as terminal images                     |
 | `eix-doctor`            | Audit environment, config, daemon and feature dependencies without changing settings      |
 | `project-onboarding`    | Map entry points, build/test commands and safe change boundaries in an unfamiliar project |
 | `git-conflict`          | Resolve merge/rebase conflicts while preserving both sides' intent                        |
 | `docs-sync`             | Align docs and examples with verified commands, configuration and API changes             |
 | `dependency-upgrade`    | Upgrade scoped dependencies, migrate compatibility changes and verify the resolved graph  |

Skills stay out of the prompt until the model loads one with `use_skill`, so a large library costs
nothing per request. `description` is what the model sees in the catalog: keep it to one line that
names the trigger.

## Commands (`commands/` → `~/.config/eix/commands/`)

 | Command                     | Use it for                                                               |
 | ---                         | ---                                                                      |
 | `/commit`                   | Stage the intended paths and commit in the repo's style                  |
 | `/fix-tests`                | Reproduce a failing test, fix the cause, prove it                        |
 | `/explain [topic]`          | Trace a subsystem, or orient in an unfamiliar repository when given none |
 | `/pr`                       | Draft a pull-request description from the branch diff                    |
 | `/refactor-safely <target>` | Refactor behind a test net without behaviour change                      |
 | `/implement <feature>`      | Implement a feature end to end in the codebase's own shape               |
 | `/add-tests <target>`       | Cover existing code with tests, without reshaping it                     |
 | `/fix-lint`                 | Clear lint and type errors without silencing the rules                   |
 | `/audit <scope>`            | Audit a path, service, or diff for exploitable issues                    |
 | `/resolve-the-conflicts`    | Resolve a merge or rebase by intent rather than by side                  |
 | `/clean-dead-code <target>` | Delete code after proving nothing reaches it                             |

The body is the prompt template. `$ARGUMENTS` expands to everything typed after the command, and
`$1`, `$2`, ... expand positionally; frontmatter can pin `agent` and `model`.

## Plugin (`plugins/repo-guard/` → `~/.config/eix/plugins/repo-guard/`)

Standard-library Python, plugin API v1:

- tool `secret_scan`: read-only credential scan that reports `path:line` and the rule, never the
  matched value.
- command `/plugin/repo-guard/guard-scan`: the same scan as text output, no model call.
- command `/plugin/repo-guard/guard`: asks the model to run `secret_scan` and explain each finding.
- hook `tool.before`: vetoes an `apply_patch` that adds `.env`, `*.pem`, `id_*` keys, or
  `credentials.json`.

Plugin commands are namespaced as `plugin/<plugin>/<command>`, so they can never shadow a built-in
or a Markdown command.

Verify without the daemon:

```sh
eix plugin test examples/plugins/repo-guard
```

Plugin tools need approval by default and are hidden from sub-agents and plan mode. The hook can
only veto; it can never approve a call.

## MCP (`mcp/workspace-notes/` → `~/.config/eix/mcp/workspace-notes/`)

A stdio MCP server (newline-delimited JSON-RPC 2.0) that stores notes in a local JSON file and
exposes `search_notes` and `add_note`, one resource per note, and a `summarize` prompt. It declares
`readOnlyHint` / `idempotentHint` per tool, which eix shows in the tool description as an untrusted
hint: `add_note` is never retried automatically.

Tool names reach the model as `mcp__workspace-notes__search_notes`. `allowed_tools` in the config
fragment keeps anything else invisible, and only the parent agent can call MCP tools; sub-agents
cannot.

Check it directly, without eix:

```sh
printf '%s\n' \
  '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}' \
  '{"jsonrpc":"2.0","id":2,"method":"tools/list"}' \
  | python3 examples/mcp/workspace-notes/server.py
```

## Layout reference

 | Kind     | Global                                       | Project                                     |
 | ---      | ---                                          | ---                                         |
 | Agents   | `~/.config/eix/agents/*.md`                  | `<repo>/.eix/agents/*.md`                   |
 | Skills   | `~/.config/eix/skills/<name>/SKILL.md`       | `<repo>/.eix/skills/<name>/SKILL.md`        |
 | Commands | `~/.config/eix/commands/*.md`                | `<repo>/.eix/commands/*.md`                 |
 | Plugins  | `[plugins.<name>]` in the global config only | not available                               |
 | MCP      | `[mcp.servers.<name>]` in the global config  | not available (project layers are stripped) |

Project files override global files with the same name, and a user file overrides the built-in
`explore` agent or `review` skill. Nested directories are allowed for all three kinds. Agents and
commands keep the relative path with `/` separators (`agents/review/api.md` is `review/api`), while a
skill is named by its frontmatter `name`, falling back to the directory that holds `SKILL.md`
(`skills/db/migration/SKILL.md` is `migration`), so set `name` explicitly in nested skill trees.
