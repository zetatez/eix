# eix

A local coding agent with persistent sessions.

The agent runs in a long-lived daemon, so a turn keeps going after you close the terminal. The
terminal UI, the desktop window and other frontends attach to that same state.

<p align="center"><img src="assets/eix-two-panes-math.png" alt="eix TUI with two panes and rendered math" width="70%"></p>

## Why eix

- Local first: sessions, transcripts, approvals and context live in `eixd` on your machine.
- Approvable execution: shell commands can run in a `bubblewrap` sandbox gated by
`allow`/`ask`/`deny`/`sandbox` rules ([docs/permissions.md](docs/permissions.md)).
- One daemon, several frontends: `eix`, `eix-desktop`, HTTP/TCP, the Rust SDK and Neovim all
attach to the same state, so a turn survives switching clients.
- Many sessions at once: a coordinator dispatches worker sessions while you keep working
([docs/subagents.md](docs/subagents.md)).
- Any OpenAI-compatible endpoint, or a native Anthropic, Gemini or DeepSeek protocol.

## Install

```sh
make install   # incremental build; installs eix, eixd and eix-desktop to ~/.local/bin
```

Also from this repo: `make package-deb`, `make package-rpm`, or the `PKGBUILD`. Prebuilt binaries
need glibc 2.35+ on Linux, macOS 11+; Rust 1.90+ to build. Optional: `bwrap`, and `git` for worktrees.

## Quick start

```sh
eix             # terminal UI
eix-desktop     # native window on the same daemon
eix doctor      # build, handshake and sandbox diagnostics
```

The config file is `~/.config/eix/config.toml`; with no file, the built-in defaults apply. Set
exactly one provider as `default = true` with its `base_url`, `model` and `api_key_env`. With no
provider configured, eix falls back to the OpenAI-compatible `https://api.openai.com/v1` with
`gpt-4o-mini` and `OPENAI_API_KEY`. The daemon starts on demand in its own process group.

## Commands

| Command                   | Purpose                                           |
| ---                       | ---                                               |
| `eix`                     | full-screen TUI (default)                         |
| `eix send TEXT`           | one prompt, streamed answer                       |
| `eix ls`                  | list sessions (`--archived` includes hidden ones) |
| `eix new --worktree`      | new session in `.worktrees/<name>`                |
| `eix mode MODE`           | chat / plan / build / auto / full                 |
| `eix approve`, `eix deny` | answer the pending tool call                      |
| `eix log`                 | print the persisted transcript                    |
| `eix doctor`              | exits non-zero when a check needs attention       |

In the TUI, `Ctrl-p` opens the command palette and `F1` the searchable help.

## Configuration

| Platform | Path                                    |
| ---      | ---                                     |
| Linux    | `~/.config/eix/config.toml`             |
| macOS    | `~/.config/eix/config.toml`             |
| Windows  | `%USERPROFILE%\.config\eix\config.toml` |

`EIX_CONFIG` overrides the path. Layers merge in order: the global file, then `.eix/config.toml`
from the workspace root downwards, nearer files winning. `[tools] sandbox_network` defaults to
`true`; every key is in [config.tmpl.toml](config.tmpl.toml) and [docs/config.md](docs/config.md).

## Platforms

|                  | TUI                    | Desktop       | Daemon       | Sandbox isolation                                      |
| ---              | ---                    | ---           | ---          | ---                                                    |
| Linux            | supported              | supported     | supported    | `bwrap`: files and network                             |
| macOS            | supported              | supported     | supported    | none, `bwrap` is Linux-only                            |
| Windows          | experimental           | experimental  | experimental | none: no file or network isolation, `eix doctor` warns |
| Android (Termux) | supported, no graphics | not buildable | supported    | none, `bwrap` is Linux-only                            |

Service install, named-pipe transport and the remaining limits: [docs/platform.md](docs/platform.md).

Termux reports Linux but has no X11/Wayland session, so `make install` skips
`eix-desktop`: its `winit` dependency resolves to `android-activity`, which
needs the Android NDK and a native activity to run in. The TUI builds without
`ratatui-image` for the same platform (its shared-memory path uses
`rustix::shm`, absent on Android), which leaves display math, `mermaid`
diagrams and image attachments on the character-grid fallback. `/math status`
reports `ASCII fallback`; `make package` and `make dist` refuse to run there
rather than ship a package that claims a desktop binary it could not build.

## Documentation

| Document                                                | Contents                          |
| ---                                                     | ---                               |
| [usage.md](docs/usage.md)                               | install, first run, TUI keys, CLI |
| [config.md](docs/config.md)                             | every config key and default      |
| [permissions.md](docs/permissions.md)                   | approvals, sandbox, rules         |
| [platform.md](docs/platform.md)                         | per-platform support and limits   |
| [context.md](docs/context.md)                           | context and context management    |
| [skills.md](docs/skills.md)                             | skills, commands, agents          |
| [subagents.md](docs/subagents.md)                       | sub-agents                        |
| [mcp.md](docs/mcp.md)                                   | MCP servers                       |
| [lsp.md](docs/lsp.md)                                   | language servers                  |
| [worktree.md](docs/worktree.md)                         | worktrees                         |
| [nvim.md](docs/nvim.md)                                 | Neovim frontend                   |
| [voice.md](docs/voice.md)                               | voice input                       |
| [voice-setup.md](docs/voice-setup.md)                   | recording and recognition setup   |
| [plugins-guide.md](docs/plugins-guide.md)               | plugin use and development        |
| [plugins.md](docs/plugins.md)                           | plugin system design              |
| [plugin-composability.md](docs/plugin-composability.md) | plugin composition notes          |
| [plugin-dylib.md](docs/plugin-dylib.md)                 | dylib plugin ABI                  |
| [http-api.md](docs/http-api.md)                         | HTTP API and SDK                  |
| [api-reference.md](docs/api-reference.md)               | JSON-RPC method reference         |
| [DESIGN.md](docs/DESIGN.md)                             | interaction design                |
| [DESIGN-projects.md](docs/DESIGN-projects.md)           | projects design proposal          |
| [codex-comparison.md](docs/codex-comparison.md)         | comparison with Codex CLI         |

The Rust SDK is in [crates/eix-sdk](crates/eix-sdk). Resources written for Claude Code,
OpenCode, Codex CLI, Gemini CLI or Pi load only when compatibility is switched on.

## Build and test

```sh
make build                     # eix, eixd, eix-desktop
cargo test --offline           # no network once dependencies are cached
cargo fmt --check && cargo clippy --workspace --all-targets
```

## License

Proprietary, all rights reserved. Copyright (c) 2026 shiyi <zetatez@icloud.com>. See [LICENSE](LICENSE).
