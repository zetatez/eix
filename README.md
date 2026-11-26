# eix

> A coding agent for vim, dwm, and Arch-style workflows.

<p align="center">
  <img src="assets/eix-two-panes-math.png" alt="eix TUI with two panes and rendered math" width="70%">
</p>

`eix` is a TUI and CLI frontend to a long-lived daemon (`eixd`). Sessions, tools, approvals, and
context live in the daemon, so closing the terminal does not stop a running turn. Over HTTP, TCP,
the Rust SDK, and Neovim, other frontends can attach to the same state.

## Install

Prebuilt Linux binaries require **glibc 2.35+** (Ubuntu 22.04+, Debian 12+, Fedora 39+, Arch).
macOS 11+ is supported; Windows support is experimental, see [docs/platform.md](docs/platform.md).

From source:

```sh
git clone https://github.com/zetatez/eix.git
cd eix
cargo build --release
./target/release/eix doctor
```

Optional: `bwrap` for sandboxing, `git` for worktrees, Rust 1.90+ to build. Native packages are
built with `make package` / `make dist`.

## Quick start

Set one provider as the default in `~/.config/eix/config.toml`:

```toml
[providers.openai]
default = true
base_url = "https://api.openai.com/v1"
model = "gpt-4o-mini"
api_key_env = "OPENAI_API_KEY"
```

```sh
eix                      # TUI
eix chat                 # plain chat
eix send 'review the diff'
```

Any OpenAI-compatible endpoint works (`base_url`); `kind = "anthropic"`, `"gemini"`, or
`"deepseek"` selects a native protocol. See [config.tmpl.toml](./config.tmpl.toml) for every option.

## Layout

Global config lives in `~/.config/eix/` (`config.toml`, `AGENTS.md`, `skills/`, `commands/`,
`agents/`); project config in `.eix/config.toml`. Skills, commands, agents, MCP servers, and
plugins share the tree. Compatibility with Claude Code, OpenCode, Codex, Gemini CLI, and Pi is
opt-in.

## Documentation

- [Usage](./docs/usage.md)
- [Configuration](./docs/config.md)
- [Design](./docs/DESIGN.md)
- [Permissions](./docs/permissions.md)
- [Context](./docs/context.md)
- [MCP](./docs/mcp.md)
- [Skills, commands, agents](./docs/skills.md)
- [Sub-agents](./docs/subagents.md)
- [HTTP API](./docs/http-api.md)
- [SDK](./crates/eix-sdk)
- [Plugins](./docs/plugins-guide.md)
- [LSP](./docs/lsp.md)
- [Worktrees](./docs/worktree.md)
- [Neovim](./docs/nvim.md)
- [Voice](./docs/voice.md)

## Development

```sh
make release
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

## License

Proprietary. All rights reserved. Copyright (c) 2026 shiyi <zetatez@icloud.com>.