---
name: eix-doctor
description: Diagnose eix environment, config, daemon, LSP dependencies, MCP, permissions, voice and math without changing settings.
---

# eix health check

Use when the user asks for an overall eix check, configuration audit, missing dependencies, or
help finding why a feature does not work. Run the available checks and produce an evidence-based
report, not a generic installation checklist. This skill supplements the built-in `eix doctor`
command; it is not a new CLI command.

## Boundaries

- Diagnose by default. Do not install packages, edit config, reload settings, restart services,
  change models, delete caches, repair databases, or relax permissions without a separate request.
- Start with static local checks. `eix doctor` and `eix status --json` can start a daemon, which may
  connect to configured services or launch configured child processes. Explain that side effect
  and obtain permission before using them when a daemon is not already known to be running.
- Do not make provider requests, fetch remote models/packages, authorize MCP, open the microphone,
  execute plugins, or trigger LSP auto-install as part of a passive check. Offer active tests
  separately and explain their network, recording, process and possible billing effects.
- Never dump config files, environment variables, auth stores, headers, socket tokens, or raw logs
  into the conversation. Parse locally and report only necessary paths, key names, presence states
  and sanitized errors. Remove credentials from URLs and messages before displaying them.
- Mark unavailable checks as `UNKNOWN`, not `PASS`. A disabled or irrelevant optional feature is
  `SKIP`, not a broken installation. Missing all 14 language servers is not an overall failure.

## 1. Locate the installation and scope

Record OS/architecture, current workspace, terminal and relevant executable locations. Use bounded
commands such as `command -v eix eixd git` and the installed `eix help` to establish supported
commands before using them. Multiple eix installations or shell/daemon PATH differences can explain
why an installed dependency is invisible. Do not assume the workspace source matches the installed
binary. Identify whether the client uses a local or remote daemon; keep client capture/terminal
checks separate from server-side LSP, models and tools. Do not SSH to another host automatically.

Resolve paths without exposing arbitrary environment values:

- Config: explicit `--config` or `EIX_CONFIG`, otherwise `EIX_CONFIG_DIR/config.toml`, otherwise
  `${XDG_CONFIG_HOME:-$HOME/.config}/eix/config.toml`.
- Project layers: `.eix/config.toml` in workspace ancestors. Explicit config bypasses project
  merging; otherwise nearer project layers win, tables merge and arrays replace.
- Data: `EIX_DATA_DIR`, otherwise platform local data directory plus `eix` (Linux normally
  `${XDG_DATA_HOME:-$HOME/.local/share}/eix`, macOS `~/Library/Application Support/eix`).
- Socket: the active CLI override/environment setting and installed help/doctor output. Do not
  invent a universal socket path or treat local files as evidence about a remote daemon.

Check existence, readable config, directory permissions, available disk space and dependency PATH.
Use metadata/access checks; do not create write probes. Missing config can legitimately mean
defaults, and a missing optional `AGENTS.md` is not an error. Do not open the SQLite database or
modify its journal to test health.

## 2. Validate configuration

Parse the selected TOML files locally with an available TOML parser, without adding a dependency
just for this check. Report syntax errors with file and location, but sanitize echoed source.
Check duplicate tables, unexpected key placement, types and executable paths. TOML syntax alone
does not validate eix semantics: compare against documentation/source matching the installed
version, and state when strict semantic validation is unavailable. Do not invent `eix config check`.

Inspect configured provider selection, model routing, credential source presence, valid URL scheme,
timeouts and bounded resource settings. Distinguish a local file setting from the daemon's loaded
state. Never print or measure secret values, and do not verify credentials through paid requests.

Flag settings in project layers that eix ignores for safety: providers/models, server, MCP, LSP,
formatters, plugins, executable policy, `math.preamble`, or isolation settings that widen access.
Project permission rules may tighten but not broaden permission. Explain the effective outcome
rather than moving these settings to global config automatically. Use the existing config docs
and native warnings, not an invented schema or assumptions about precedence.

When permitted, run `eix doctor` from the relevant workspace with the intended config/socket
options. Read its warning lines, not just its exit code: it uses relaxed loading and can return
success even after a config or daemon warning. It reports config/path/model/key presence, sandbox,
context and daemon details; it does not prove every dependency works. `eix status --json` can
supplement daemon/session status when supported. Avoid exposing session content. Do not use an
unsupported `eix doctor --json` flag.

## 3. Check LSP and formatter dependencies

Identify languages from project manifests and a bounded file listing, excluding generated trees,
dependency directories and hidden unrelated workspaces. Check relevant enabled servers first,
then summarize optional unused ones. Include custom server entries; do not inspect only built-ins.

For each relevant LSP server record:

1. Enabled state, owning extensions, language ID, configured executable and arguments. LSP commands
   run directly, without a shell; pipes, `&&`, and arguments embedded in `command` will not work.
   An entry without the right extensions cannot produce the expected diagnostics.
2. Whether the executable is visible to the daemon, not just the interactive shell. Check absolute
   paths and managed `<data>/lsp/bin` (Windows uses `<data>/lsp`) as well as PATH. An entry's own
   `env.PATH` can replace the managed PATH. For remote daemons, mark server filesystem checks
   unknown unless existing server diagnostics provide evidence.
3. Auto-install state and prerequisites. Built-in npm recipes cover bash, CSS, HTML, JSON, Python,
   TypeScript and YAML; clangd uses pip, Go/SQL use Go, Rust uses rustup, Markdown/TOML use official
   release downloads. Lua has no built-in install recipe. Custom executable overrides are not
   replaced by automatic installation. Check actual supported recipes for the installed version.
4. Project prerequisites such as Rust toolchain, Go version, Python environment or TypeScript
   project dependencies. A server on PATH is not proof that it can analyse the project.

Do not invoke `npx`, package managers or a custom server merely to check its version: that can
download packages or execute untrusted code. Prefer metadata and known safe version commands only
for trusted local executables. Do not write a deliberately broken source file as a test.

If the user requests active diagnostics, use the available `lsp_diagnostics` tool on an existing
relevant source file. Warn first that it may launch a server or install missing dependencies when
auto-install is on. Separate executable availability, server startup and actual diagnostic results;
an empty result is not proof of a healthy server. eix supports diagnostics, not IDE completion,
hover or rename. Check configured formatter executables similarly, without formatting files.

## 4. Check integrations and isolation

- MCP: validate enabled local stdio versus remote HTTP entries, executable/argument layout,
  referenced environment/file presence and tool filters. Local commands run without a shell.
  Discovery/authentication are active checks; without them report connectivity as unknown, not
  healthy. Do not run `npx -y` or launch every MCP server during this audit.
- Plugins: inspect registration, manifest/file existence and available integrity metadata. Do not
  load a dylib or run a plugin to inspect it. Existing native plugin diagnostics may be used if
  already available; distinguish static integrity from runtime health.
- Sandbox: compare configured `auto`, `required` or `off` with native availability. On Linux,
  executable presence (`bwrap`) is only a prerequisite, not proof user namespaces/isolation work.
  `auto` can run directly without an available sandbox; call out that protection gap. Report
  writable roots, network policy, snapshots and broad permission rules without widening them.
- Optional editor/worktree integrations: check only when configured or requested. Neovim requires
  a compatible version, plugin and usable terminal; worktrees require Git and suitable repository
  state. No test commit, branch creation, rebase, push or automatic editor configuration.

## 5. Check voice and image rendering

Voice runs capture in the client and recognition in the daemon's helper. Check enabled/backend,
helper resolution, selected engine runtime, model and tokens, and recorder availability in their
correct environments. `eix-asr --list-engines` lists supported names, not installed engines.
SenseVoice discovery needs tokens and a model of at least 10 MiB, but that threshold does not prove
integrity. Check known checksums only for the identified model version. Local recognition with
refinement enabled may still send transcript text to a chat model. No microphone test by default.
Refer actual setup to `eix-config-voice` after the user requests repair.

Math requires `latex`/`dvipng`, or `xelatex` plus `pdftocairo`/`pdftoppm` for Unicode/CJK. Check
`standalone.cls`, `varwidth.sty`, core math/color packages and CJK macro/font availability as needed.
Query each TeX file separately. Check `math.images`, relevant overrides and terminal image support;
`/math status` can supply runtime evidence when TUI access exists. A non-graphics terminal's ASCII
fallback is expected. Tool presence does not prove PNG generation or terminal display; keep these
as distinct checks. Do not clear the cache or create scratch documents during the passive audit.
Refer actual setup to `eix-config-latex` after the user requests repair.

## Report and stop

Use a compact table: `Area | PASS/WARN/FAIL/SKIP/UNKNOWN | Evidence | Next action`.

- `FAIL`: confirmed blocker to core operation or a requested/enabled feature.
- `WARN`: degraded operation, unsafe fallback or suspicious configuration.
- `PASS`: the named check was actually verified, with its scope stated.
- `SKIP`: disabled, unused or explicitly excluded.
- `UNKNOWN`: missing access, active-test permission or validation capability.

Lead with core blockers, then security warnings, relevant dependencies and optional features.
Give precise sanitized paths, missing executable/package candidates and minimal next steps, not
whole config dumps. Identify which commands ran and which interactive/network checks remain.
Do not declare the installation healthy solely because `eix doctor` exited zero. If the user asks
to repair findings, confirm the scope and use the appropriate setup skill; an audit is not blanket
authorization to install everything or change permissions.
