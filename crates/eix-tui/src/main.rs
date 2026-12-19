//! `eix`: CLI frontend and the first user-facing slice of the eix agent.
//!
//! It talks to `eixd` over the Unix socket and starts the daemon on demand.
//! Phase 0 commands are intentionally small: create/list sessions, send a
//! prompt, stream the answer, inspect the persisted transcript, abort.

// The library owns these modules; the binary is a thin CLI over it.
use eix_tui::{acp, tui};

use std::io::{self, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use base64::Engine as _;
use eix_core::config as core_config;
use eix_core::sandbox as core_sandbox;
use eix_core::{
    ApprovalListResult, ApprovalRequiredPayload, ApprovalResult, AssistantMessagePayload,
    AttachResult, CancelResult, Config, ContextCompactedPayload, ContextDropPayload,
    ContextPinPayload, Endpoint, Event, EventKind, HelloResult, InputAnsweredPayload,
    InputRequiredPayload, InputResult, IntegrationListResult, IntegrationState, ModePayload,
    PatchProposedPayload, PatchResultPayload, ProcessExitedPayload, ProcessKillResult, ProcessList,
    ProcessOutput, ProcessStartedPayload, RewindResult, Session, SessionList, SessionResult,
    SessionStatus, SnapshotPayload, SubmitResult, ToolCallPayload, ToolResultPayload,
    UserMessagePayload, WorktreeRemoveResult,
};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

use eix_tui::client::Client;

#[tokio::main]
async fn main() -> std::process::ExitCode {
    match run().await {
        Ok(()) => std::process::ExitCode::SUCCESS,
        // `eix exec` reports stable exit codes; other failures are usage or
        // runtime errors, which share code 1.
        Err(err) => match err.downcast_ref::<eix_tui::exec::ExecExit>() {
            Some(exit) => {
                if !exit.message.is_empty() {
                    eprintln!("error: {}", exit.message);
                }
                std::process::ExitCode::from(exit.code)
            }
            None => {
                eprintln!("error: {err:#}");
                std::process::ExitCode::from(1)
            }
        },
    }
}

async fn run() -> Result<()> {
    let cli = Cli::parse()?;
    match cli.command.clone() {
        Command::Help => {
            print_help();
            Ok(())
        }
        Command::Daemon => daemon(&cli).await,
        Command::Doctor { json } => doctor(&cli, json).await,
        Command::SandboxCheck { json } => sandbox_check(&cli, json).await,
        Command::Completion { shell } => completion(&shell),
        Command::Mcp(cmd) => mcp_command(&cli, cmd).await,
        Command::Plugin(cmd) => plugin_command(&cli, cmd).await,
        Command::Auth(cmd) => auth_command(&cli, cmd).await,
        Command::Model(cmd) => model_command(&cli, cmd).await,
        Command::Provider(cmd) => provider_command(&cli, cmd).await,
        Command::Pair(cmd) => pair_command(&cli, cmd).await,
        Command::Client(cmd) => client_command(&cli, cmd).await,
        Command::Acp => {
            acp::run(
                cli.endpoint.clone(),
                cli.data_dir.clone(),
                cli.config_path.clone(),
            )
            .await
        }
        Command::Sessions { archived } => sessions(&cli, archived).await,
        Command::New {
            name,
            cwd,
            model,
            worktree,
            mode,
        } => new_session(&cli, name, cwd, model, worktree, mode).await,
        Command::Mode {
            session,
            mode,
            temporary,
        } => set_mode(&cli, session, mode, temporary).await,
        Command::Send {
            session,
            text,
            images,
        } => send(&cli, session, text, images).await,
        Command::Exec {
            prompt,
            session,
            last,
            mode,
            model,
            cwd,
            ephemeral,
            ask,
            json,
            output,
            timeout,
            schema,
            images,
        } => {
            eix_tui::exec::run(eix_tui::exec::ExecOptions {
                endpoint: cli.endpoint.clone(),
                data_dir: cli.data_dir.clone(),
                config: cli.config_path.clone(),
                prompt,
                session,
                last,
                mode,
                model,
                cwd,
                ephemeral,
                ask,
                json,
                output,
                images,
                timeout,
                schema,
                overrides: cli.overrides.clone(),
            })
            .await
        }
        Command::Tui { session } => {
            let config = Config::load_with_overrides(cli.config_path.as_deref(), &cli.overrides)
                .unwrap_or_default();
            tui::run(
                cli.endpoint.clone(),
                cli.data_dir.clone(),
                cli.config_path.clone(),
                session,
                config.notifications.bell,
            )
            .await
        }
        Command::Chat { session } => chat(&cli, session).await,
        Command::Log { session } => log(&cli, session).await,
        Command::Rename { session, name } => rename(&cli, session, name).await,
        Command::Abort { session } => abort(&cli, session).await,
        Command::Approve {
            session,
            hunks,
            reason,
        } => approval(&cli, session, true, hunks, reason).await,
        Command::Deny { session, reason } => approval(&cli, session, false, None, reason).await,
        Command::Answer {
            session,
            option,
            answers,
        } => answer(&cli, session, option, answers).await,
        Command::Approvals { json } => approvals(&cli, json).await,
        Command::Status { json } => status(&cli, json).await,
        Command::Pick { query, limit, json } => pick(&cli, query, limit, json).await,
        Command::Fork {
            session,
            at,
            name,
            worktree,
        } => fork(&cli, session, at, name, worktree).await,
        Command::Rewind { session, at, name } => rewind(&cli, session, at, name).await,
        Command::Delete { session } => delete_session(&cli, session).await,
        Command::Archive { session, undo } => archive_session(&cli, session, undo).await,
        Command::Export { session, output } => export_session(&cli, session, output).await,
        Command::Import { file, name, cwd } => import_session(&cli, file, name, cwd).await,
        Command::Timeline {
            session,
            limit,
            json,
        } => timeline(&cli, session, limit, json).await,
        Command::Undo { session, redo } => undo(&cli, session, redo).await,
        Command::Worktree(cmd) => worktree(&cli, cmd).await,
        Command::Ready { session } => ready(&cli, session).await,
        Command::Integrate { action, session } => integrate(&cli, action, session).await,
        Command::Processes { session } => processes(&cli, session).await,
        Command::Tail { process } => tail(&cli, &process).await,
        Command::Kill { process } => kill(&cli, &process).await,
    }
}

struct Cli {
    socket: PathBuf,
    data_dir: PathBuf,
    config_path: Option<PathBuf>,
    /// `-c key=value` overrides, forwarded to the daemon and applied locally.
    overrides: Vec<String>,
    /// Resolved transport: Unix socket or TCP remote.
    endpoint: Endpoint,
    command: Command,
}

#[derive(Clone)]
enum Command {
    Tui {
        session: Option<String>,
    },
    Chat {
        session: Option<String>,
    },
    Sessions {
        /// Include archived sessions.
        archived: bool,
    },
    New {
        name: Option<String>,
        cwd: Option<PathBuf>,
        model: Option<String>,
        /// `Some(true)` creates a worktree now, `Some(false)` opts out, and
        /// `None` creates one lazily from the first prompt.
        worktree: Option<bool>,
        /// Initial session execution mode.
        mode: Option<String>,
    },
    Mode {
        session: Option<String>,
        /// `chat` / `plan` / `build` / `auto` / `full`.
        mode: String,
        /// Do not persist the change (lost on daemon restart).
        temporary: bool,
    },
    Send {
        session: Option<String>,
        text: String,
        images: Vec<String>,
    },
    Exec {
        prompt: Option<String>,
        session: Option<String>,
        last: bool,
        mode: Option<String>,
        model: Option<String>,
        cwd: Option<PathBuf>,
        ephemeral: bool,
        ask: eix_tui::exec::AskPolicy,
        json: bool,
        output: Option<PathBuf>,
        timeout: Option<u64>,
        schema: Option<PathBuf>,
        images: Vec<String>,
    },
    Log {
        session: Option<String>,
    },
    Rename {
        session: Option<String>,
        name: String,
    },
    Abort {
        session: Option<String>,
    },
    Approve {
        session: Option<String>,
        /// Hunk indices to apply; `None` applies the whole change.
        hunks: Option<Vec<usize>>,
        reason: Option<String>,
    },
    Deny {
        session: Option<String>,
        reason: Option<String>,
    },
    Answer {
        session: Option<String>,
        /// Legacy 1-based option number for a single-question request.
        option: Option<usize>,
        /// `id=value` answers for one or more questions.
        answers: std::collections::BTreeMap<String, Vec<String>>,
    },
    Approvals {
        json: bool,
    },
    Status {
        json: bool,
    },
    Pick {
        query: Option<String>,
        limit: Option<usize>,
        json: bool,
    },
    Fork {
        session: Option<String>,
        /// Copy history before this sequence; `None` copies everything.
        at: Option<u64>,
        name: Option<String>,
        /// `Some(true)` gives the fork its own worktree; `Some(false)` and
        /// `None` share the source workspace.
        worktree: Option<bool>,
    },
    Rewind {
        session: Option<String>,
        /// Restore the workspace to just before this sequence.
        at: Option<u64>,
        name: Option<String>,
    },
    Delete {
        session: Option<String>,
    },
    Archive {
        session: Option<String>,
        /// Restore an archived session instead.
        undo: bool,
    },
    Export {
        session: Option<String>,
        /// Write to this path instead of stdout.
        output: Option<PathBuf>,
    },
    Import {
        file: PathBuf,
        name: Option<String>,
        cwd: Option<PathBuf>,
    },
    Timeline {
        session: Option<String>,
        limit: Option<usize>,
        json: bool,
    },
    Undo {
        session: Option<String>,
        redo: bool,
    },
    Worktree(WorktreeCmd),
    Ready {
        session: Option<String>,
    },
    Integrate {
        action: String,
        session: Option<String>,
    },
    Processes {
        session: Option<String>,
    },
    Tail {
        process: String,
    },
    Kill {
        process: String,
    },
    Mcp(McpCmd),
    Plugin(PluginCmd),
    Auth(AuthCmd),
    Model(ModelCmd),
    Provider(ProviderCmd),
    Pair(PairCmd),
    Client(ClientCmd),
    Acp,
    Doctor {
        json: bool,
    },
    SandboxCheck {
        json: bool,
    },
    Completion {
        shell: String,
    },
    Daemon,
    Help,
}

#[derive(Clone)]
enum McpCmd {
    /// Run the OAuth browser flow for a remote server.
    Auth { server: String, no_browser: bool },
    /// Forget a stored OAuth token.
    Logout { server: String },
}

#[derive(Clone)]
enum PluginCmd {
    /// Scaffold a new plugin package.
    New { name: String, dylib: bool },
    /// Run a process plugin in the foreground (prints its stderr).
    Run { directory: PathBuf },
    /// Smoke-test the handshake of a process plugin.
    Test { directory: PathBuf },
    /// Write `eix-plugin.sums` for a package directory.
    Pack { directory: PathBuf },
    /// Verify checksums and the detached signature.
    Verify {
        directory: PathBuf,
        allow_unsigned: bool,
    },
    /// Verify and copy a package under the plugin root.
    Install {
        directory: PathBuf,
        allow_unsigned: bool,
        force: bool,
    },
    /// Reinstall and re-register an existing package.
    Update {
        directory: PathBuf,
        allow_unsigned: bool,
    },
    /// Remove an installed package and its config entry.
    Uninstall { name: String },
    /// Compare installed files against `plugins.lock`.
    VerifyLock,
    /// Add or replace a trusted publisher key.
    Trust {
        publisher: String,
        public_key: String,
    },
    /// Remove a trusted publisher key.
    Untrust { publisher: String },
}

#[derive(Clone)]
enum AuthCmd {
    /// Store an API key, or start the provider's OAuth flow.
    Login {
        provider: String,
        api_key: Option<String>,
        stdin: bool,
        no_browser: bool,
    },
    /// Show configured providers and whether a credential is available.
    List { json: bool },
    /// Remove the stored credential for a provider.
    Logout { provider: String },
}

#[derive(Clone)]
enum ModelCmd {
    /// Show the daemon's current default model and provider auth state.
    /// `refresh` bypasses the daemon's catalog cache for this call.
    Show {
        json: bool,
        all: bool,
        refresh: bool,
    },
    /// Switch the daemon's runtime default model.
    Use { model: Option<String> },
}

/// Add, inspect or remove a `[providers.*]` table without hand-editing TOML.
#[derive(Clone)]
enum ProviderCmd {
    /// Write a provider table (and optionally store its key).
    Add {
        /// Table key. Defaults to the preset key or a slug of the base URL.
        name: Option<String>,
        /// Preset to start from, e.g. `anthropic`, `moonshot`, `ollama`.
        preset: Option<String>,
        base_url: Option<String>,
        model: Option<String>,
        kind: Option<String>,
        api_key: Option<String>,
        /// Read the key from stdin instead of the terminal.
        stdin: bool,
        /// Make this provider the default one.
        default: bool,
    },
    /// Every configured provider with its protocol and credential source.
    List { json: bool },
    /// Remove a provider table. The stored credential is left alone.
    Remove { name: String },
    /// Built-in presets: endpoint, protocol and a suggested model.
    Presets { json: bool },
}

#[derive(Clone)]
enum PairCmd {
    /// Mint a short-lived one-time code for a new client.
    Create { name: Option<String> },
    /// Show paired clients.
    List { json: bool },
    /// Revoke a client token by id.
    Revoke { id: String },
}

/// Actions for a remote client: redeem a pairing code and store the token.
#[derive(Clone)]
enum ClientCmd {
    Claim {
        code: String,
        server: Option<String>,
        name: Option<String>,
    },
    /// Remove the stored remote token.
    Forget,
}

#[derive(Clone)]
enum WorktreeCmd {
    List,
    Remove {
        session: Option<String>,
        force: bool,
    },
}

impl Cli {
    fn parse() -> Result<Self> {
        let mut args: Vec<String> = std::env::args().skip(1).collect();
        let mut socket = None;
        let mut data_dir = None;
        let mut config_path = None;
        let mut overrides: Vec<String> = Vec::new();
        let mut tcp: Option<String> = std::env::var("EIX_TCP").ok();
        let mut token: Option<String> = std::env::var("EIX_TCP_TOKEN").ok();

        // Global flags may appear anywhere (before or after the subcommand).
        // `--` stops flag scanning so prompt text can contain flag-like words.
        let mut i = 0;
        while i < args.len() {
            match args[i].as_str() {
                "--" => {
                    args.remove(i);
                    break;
                }
                "--socket" => {
                    socket = Some(PathBuf::from(take_value(&mut args, i, "--socket")?));
                }
                "--data-dir" => {
                    data_dir = Some(PathBuf::from(take_value(&mut args, i, "--data-dir")?));
                }
                "--config" => {
                    config_path = Some(PathBuf::from(take_value(&mut args, i, "--config")?));
                }
                "-c" | "--set" => {
                    overrides.push(take_value(&mut args, i, "--set")?);
                }
                "--tcp" => {
                    tcp = Some(take_value(&mut args, i, "--tcp")?);
                }
                "--token" => {
                    token = Some(take_value(&mut args, i, "--token")?);
                }
                "-h" | "--help" => {
                    return Ok(Self::help(socket, data_dir, config_path, tcp, token))
                }
                "-V" | "--version" => {
                    println!("eix {}", eix_core::build_version!());
                    std::process::exit(0);
                }
                _ => i += 1,
            }
        }

        let command = if args.is_empty() || args.first().is_some_and(|arg| arg == "--session") {
            // Bare `eix` (or `eix --session ID`) opens the TUI. When stdout is
            // piped, keep the non-interactive `chat` behavior.
            let name = if io::stdout().is_terminal() {
                "tui"
            } else {
                "chat"
            };
            parse_command(name.to_string(), args)?
        } else {
            let name = args.remove(0);
            parse_command(name, args)?
        };

        let socket = socket.unwrap_or_else(core_config::socket_path);
        let data_dir = data_dir.unwrap_or_else(core_config::data_dir);
        // A claimed remote token is a fallback, never an override: an explicit
        // `--token` or EIX_TCP_TOKEN still wins.
        let token = token.or_else(|| match tcp.as_deref() {
            Some(_) => read_remote_token(&data_dir),
            None => None,
        });
        let endpoint = Endpoint::new(socket.clone(), tcp, token);
        Ok(Self {
            socket,
            data_dir,
            config_path,
            overrides,
            endpoint,
            command,
        })
    }

    fn help(
        socket: Option<PathBuf>,
        data_dir: Option<PathBuf>,
        config_path: Option<PathBuf>,
        tcp: Option<String>,
        token: Option<String>,
    ) -> Self {
        let socket = socket.unwrap_or_else(core_config::socket_path);
        let endpoint = Endpoint::new(socket.clone(), tcp, token);
        Self {
            socket,
            data_dir: data_dir.unwrap_or_else(core_config::data_dir),
            config_path,
            overrides: Vec::new(),
            endpoint,
            command: Command::Help,
        }
    }

    async fn connect(&self) -> Result<Client> {
        let mut client = eix_tui::client::ensure_daemon_with_overrides(
            &self.endpoint,
            &self.data_dir,
            self.config_path.as_deref(),
            &self.overrides,
        )
        .await?;
        if let Some(note) = self.handshake_note(&mut client).await {
            eprintln!("{note}");
        }
        Ok(client)
    }

    /// Compare this binary with the daemon's `hello` and describe a mismatch.
    ///
    /// Never a hard failure: a stale daemon is the normal state right after
    /// `make install`, and most commands still work against it. Staying quiet
    /// is what is not allowed, because the UI then shows the old policy.
    async fn handshake_note(&self, client: &mut Client) -> Option<String> {
        let value = client.request("hello", Value::Null).await.ok()?;
        let hello: HelloResult = serde_json::from_value(value).ok()?;
        let config_path = self
            .config_path
            .clone()
            .unwrap_or_else(core_config::default_config_path);
        // A daemon from before the build/config fields cannot report when it
        // loaded the file, so fall back to its process start: a config written
        // after that point was never read. With no evidence either way, stay
        // quiet rather than refuse an older daemon mid-upgrade.
        let loaded_at = if hello.config_loaded_at_ms > 0 {
            hello.config_loaded_at_ms
        } else {
            eix_core::doctor::process_start_ms(hello.pid).unwrap_or(0)
        };
        let stale =
            eix_core::doctor::config_is_stale(eix_core::doctor::mtime_ms(&config_path), loaded_at);
        if hello.build.is_empty() && !stale {
            return None;
        }
        let diagnosis = eix_core::version::diagnose(
            eix_core::PROTOCOL_VERSION,
            &eix_core::build_version!(),
            &hello,
            Some(stale),
        );
        diagnosis.action.map(|action| {
            format!(
                "warning: {}\n         {action}\n         run `eix doctor` for details",
                diagnosis.headline
            )
        })
    }
}

fn parse_command(name: String, mut args: Vec<String>) -> Result<Command> {
    match name.as_str() {
        "tui" => {
            let session = take_flag(&mut args, "--session")?;
            let session = session.or_else(|| args.first().cloned());
            Ok(Command::Tui { session })
        }
        "acp" => Ok(Command::Acp),
        "chat" => {
            let session = take_flag(&mut args, "--session")?;
            let session = session.or_else(|| args.first().cloned());
            Ok(Command::Chat { session })
        }
        "ls" | "list" | "sessions" => {
            let archived = take_switch(&mut args, "--archived") || take_switch(&mut args, "-a");
            Ok(Command::Sessions { archived })
        }
        "new" => {
            let name = take_flag(&mut args, "--name")?;
            let cwd = take_flag(&mut args, "--cwd")?.map(PathBuf::from);
            let model = take_flag(&mut args, "--model")?;
            let explicit_worktree = take_switch(&mut args, "--worktree");
            let shared = take_switch(&mut args, "--shared");
            if explicit_worktree && shared {
                bail!("--worktree and --shared are mutually exclusive");
            }
            let worktree = if explicit_worktree {
                Some(true)
            } else if shared {
                Some(false)
            } else {
                None
            };
            let mode = take_flag(&mut args, "--mode")?;
            let name = name.or_else(|| {
                let joined = args.join(" ").trim().to_string();
                (!joined.is_empty()).then_some(joined)
            });
            Ok(Command::New {
                name,
                cwd,
                model,
                worktree,
                mode,
            })
        }
        "mode" => {
            let session = take_flag(&mut args, "--session")?;
            let temporary = take_switch(&mut args, "--temporary") || take_switch(&mut args, "-t");
            let mode = args.first().cloned().ok_or_else(|| {
                anyhow::anyhow!(
                    "usage: eix mode <chat|plan|build|auto|full> [--session ID] [--temporary]"
                )
            })?;
            Ok(Command::Mode {
                session,
                mode,
                temporary,
            })
        }
        "send" => {
            let session = take_flag(&mut args, "--session")?;
            let mut images = Vec::new();
            while let Some(image) = take_flag(&mut args, "--image")? {
                images.push(image);
            }
            Ok(Command::Send {
                session,
                text: args.join(" "),
                images,
            })
        }
        "exec" => {
            let json = take_switch(&mut args, "--json");
            let ephemeral = take_switch(&mut args, "--ephemeral");
            let last = take_switch(&mut args, "--last");
            let output = take_flag(&mut args, "--output")?
                .or(take_flag(&mut args, "-o")?)
                .map(PathBuf::from);
            let ask = match take_flag(&mut args, "--ask")? {
                Some(value) => eix_tui::exec::AskPolicy::parse(&value)
                    .ok_or_else(|| anyhow::anyhow!("--ask must be one of deny, allow, never"))?,
                None => eix_tui::exec::AskPolicy::Deny,
            };
            let mode = take_flag(&mut args, "--mode")?;
            let model = take_flag(&mut args, "--model")?;
            let cwd = take_flag(&mut args, "--cwd")?.map(PathBuf::from);
            let session = take_flag(&mut args, "--session")?;
            let timeout = match take_flag(&mut args, "--timeout")? {
                Some(value) => Some(
                    value
                        .parse::<u64>()
                        .with_context(|| format!("--timeout expects seconds, got {value:?}"))?,
                ),
                None => None,
            };
            let schema = take_flag(&mut args, "--schema")?.map(PathBuf::from);
            let mut images = Vec::new();
            while let Some(image) = take_flag(&mut args, "--image")? {
                images.push(image);
            }
            let prompt = if args.is_empty() {
                None
            } else {
                Some(args.join(" "))
            };
            Ok(Command::Exec {
                prompt,
                session,
                last,
                mode,
                model,
                cwd,
                ephemeral,
                ask,
                json,
                output,
                timeout,
                schema,
                images,
            })
        }
        "log" => {
            let session = take_flag(&mut args, "--session")?;
            let session = session.or_else(|| args.first().cloned());
            Ok(Command::Log { session })
        }
        "rename" => {
            let session = take_flag(&mut args, "--session")?;
            let name = args.join(" ").trim().to_string();
            if name.is_empty() {
                bail!("usage: eix rename [--session ID] <name>");
            }
            Ok(Command::Rename { session, name })
        }
        "abort" | "cancel" => {
            let session = take_flag(&mut args, "--session")?;
            let session = session.or_else(|| args.first().cloned());
            Ok(Command::Abort { session })
        }
        "approve" => {
            let session = take_flag(&mut args, "--session")?;
            let hunks = take_flag(&mut args, "--hunks")?
                .map(|value| parse_hunks(&value))
                .transpose()?;
            let reason = take_flag(&mut args, "--reason")?;
            let session = session.or_else(|| args.first().cloned());
            Ok(Command::Approve {
                session,
                hunks,
                reason,
            })
        }
        "deny" => {
            let session = take_flag(&mut args, "--session")?;
            let reason = take_flag(&mut args, "--reason")?;
            let session = session.or_else(|| args.first().cloned());
            Ok(Command::Deny { session, reason })
        }
        "answer" | "reply" => {
            let session = take_flag(&mut args, "--session")?;
            if args.is_empty() {
                bail!("usage: eix answer [--session ID] <option> | <id>=<value>...");
            }
            let mut option = None;
            let mut answers = std::collections::BTreeMap::new();
            if args.len() == 1 {
                if let Ok(number) = args[0].parse::<usize>() {
                    if number == 0 {
                        bail!("option numbers start at 1");
                    }
                    option = Some(number);
                }
            }
            if option.is_none() {
                for argument in &args {
                    let (id, value) = argument
                        .split_once('=')
                        .with_context(|| format!("expected id=value, got {argument:?}"))?;
                    if id.trim().is_empty() || value.trim().is_empty() {
                        bail!("answers need a non-empty id and value");
                    }
                    answers
                        .entry(id.trim().to_string())
                        .or_insert_with(Vec::new)
                        .push(value.to_string());
                }
            }
            Ok(Command::Answer {
                session,
                option,
                answers,
            })
        }
        "approvals" | "inbox" => {
            let json = take_switch(&mut args, "--json");
            Ok(Command::Approvals { json })
        }
        "status" => {
            let json = take_switch(&mut args, "--json");
            Ok(Command::Status { json })
        }
        "pick" => {
            let query = take_flag(&mut args, "--query")?;
            let query = query.or_else(|| {
                let joined = args.join(" ").trim().to_string();
                (!joined.is_empty()).then_some(joined)
            });
            let limit = take_flag(&mut args, "--limit")?
                .map(|value| value.parse::<usize>().context("invalid --limit"))
                .transpose()?;
            let json = take_switch(&mut args, "--json");
            Ok(Command::Pick { query, limit, json })
        }
        "fork" => {
            let session = take_flag(&mut args, "--session")?;
            let at = take_flag(&mut args, "--at")?
                .map(|value| value.parse::<u64>().context("invalid --at"))
                .transpose()?;
            let name = take_flag(&mut args, "--name")?;
            let explicit_worktree = take_switch(&mut args, "--worktree");
            let shared = take_switch(&mut args, "--shared");
            if explicit_worktree && shared {
                bail!("--worktree and --shared are mutually exclusive");
            }
            Ok(Command::Fork {
                session,
                at,
                name,
                worktree: explicit_worktree
                    .then_some(true)
                    .or(shared.then_some(false)),
            })
        }
        "rewind" => {
            let session = take_flag(&mut args, "--session")?;
            let at = take_flag(&mut args, "--at")?
                .map(|value| value.parse::<u64>().context("invalid --at"))
                .transpose()?;
            let name = take_flag(&mut args, "--name")?;
            Ok(Command::Rewind { session, at, name })
        }
        "delete" | "rm" => {
            let session = take_flag(&mut args, "--session")?;
            let session = session.or_else(|| args.first().cloned());
            if session.is_none() {
                bail!("usage: eix delete <session>");
            }
            Ok(Command::Delete { session })
        }
        "archive" => {
            let session = take_flag(&mut args, "--session")?;
            let undo = take_switch(&mut args, "--undo");
            let session = session.or_else(|| args.first().cloned());
            if session.is_none() {
                bail!("usage: eix archive <session> [--undo]");
            }
            Ok(Command::Archive { session, undo })
        }
        "export" => {
            let session = take_flag(&mut args, "--session")?;
            let output = take_flag(&mut args, "--output")?.map(PathBuf::from);
            Ok(Command::Export { session, output })
        }
        "import" => {
            let name = take_flag(&mut args, "--name")?;
            let cwd = take_flag(&mut args, "--cwd")?.map(PathBuf::from);
            let file =
                args.first().cloned().map(PathBuf::from).ok_or_else(|| {
                    anyhow::anyhow!("usage: eix import <file> [--name N] [--cwd P]")
                })?;
            Ok(Command::Import { file, name, cwd })
        }
        "undo" | "redo" => {
            let session = take_flag(&mut args, "--session")?;
            Ok(Command::Undo {
                session,
                redo: name == "redo",
            })
        }
        "timeline" | "tl" => {
            let session = take_flag(&mut args, "--session")?;
            let limit = take_flag(&mut args, "--limit")?
                .map(|value| value.parse::<usize>().context("invalid --limit"))
                .transpose()?;
            let json = take_switch(&mut args, "--json");
            Ok(Command::Timeline {
                session,
                limit,
                json,
            })
        }
        "worktree" | "wt" => {
            let sub = args.first().cloned().unwrap_or_else(|| "list".to_string());
            args.remove(0);
            match sub.as_str() {
                "list" | "ls" => {
                    take_flag(&mut args, "--session")?;
                    Ok(Command::Worktree(WorktreeCmd::List))
                }
                "remove" | "rm" => {
                    let session = take_flag(&mut args, "--session")?;
                    let force = take_switch(&mut args, "--force");
                    let session = session.or_else(|| args.first().cloned());
                    Ok(Command::Worktree(WorktreeCmd::Remove { session, force }))
                }
                other => {
                    bail!("usage: eix worktree [list | remove SESSION [--force]] (got {other:?})")
                }
            }
        }
        "ready" => {
            let session = take_flag(&mut args, "--session")?;
            let session = session.or_else(|| args.first().cloned());
            Ok(Command::Ready { session })
        }
        "integrate" | "integration" => {
            let session = take_flag(&mut args, "--session")?;
            let action = args.first().cloned().unwrap_or_else(|| "status".into());
            if !args.is_empty() {
                args.remove(0);
            }
            let session = session.or_else(|| args.first().cloned());
            if !matches!(action.as_str(), "status" | "continue" | "retry") {
                bail!("usage: eix integrate [status | continue SESSION] (got {action:?})");
            }
            Ok(Command::Integrate { action, session })
        }
        "ps" | "processes" => {
            let session = take_flag(&mut args, "--session")?;
            Ok(Command::Processes { session })
        }
        "tail" | "output" => {
            let process = args
                .first()
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("usage: eix tail <process>"))?;
            Ok(Command::Tail { process })
        }
        "kill" => {
            let process = args
                .first()
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("usage: eix kill <process>"))?;
            Ok(Command::Kill { process })
        }
        "doctor" => {
            let json = take_switch(&mut args, "--json");
            Ok(Command::Doctor { json })
        }
        "sandbox" => {
            let sub = args
                .first()
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("usage: eix sandbox check [--json]"))?;
            if sub != "check" {
                bail!("usage: eix sandbox check [--json]");
            }
            args.remove(0);
            let json = take_switch(&mut args, "--json");
            Ok(Command::SandboxCheck { json })
        }
        "completion" => {
            let shell = args
                .first()
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("usage: eix completion <bash|zsh|fish>"))?;
            if !matches!(shell.as_str(), "bash" | "zsh" | "fish") {
                bail!("usage: eix completion <bash|zsh|fish>");
            }
            Ok(Command::Completion { shell })
        }
        "auth" => {
            let sub = if args.first().is_some_and(|arg| !arg.starts_with('-')) {
                args.remove(0)
            } else {
                "list".to_string()
            };
            let api_key = take_flag(&mut args, "--api-key")?;
            let stdin = take_switch(&mut args, "--stdin");
            let no_browser = take_switch(&mut args, "--no-browser");
            match sub.as_str() {
                "login" | "add" => {
                    let provider = args
                        .first()
                        .cloned()
                        .ok_or_else(|| anyhow::anyhow!("usage: eix auth login <provider>"))?;
                    Ok(Command::Auth(AuthCmd::Login {
                        provider,
                        api_key,
                        stdin,
                        no_browser,
                    }))
                }
                "list" | "ls" | "status" => {
                    let json = take_switch(&mut args, "--json");
                    Ok(Command::Auth(AuthCmd::List { json }))
                }
                "logout" | "remove" | "rm" => {
                    let provider = args
                        .first()
                        .cloned()
                        .ok_or_else(|| anyhow::anyhow!("usage: eix auth logout <provider>"))?;
                    Ok(Command::Auth(AuthCmd::Logout { provider }))
                }
                // `eix auth openai` is shorthand for `eix auth login openai`.
                other => Ok(Command::Auth(AuthCmd::Login {
                    provider: other.to_string(),
                    api_key,
                    stdin,
                    no_browser,
                })),
            }
        }
        "model" => {
            let json = take_switch(&mut args, "--json");
            let all = take_switch(&mut args, "--all");
            let refresh = take_switch(&mut args, "--refresh");
            let first = args.first().cloned();
            match first.as_deref() {
                None | Some("show") | Some("list") | Some("ls") => {
                    if !args.is_empty() {
                        args.remove(0);
                    }
                    Ok(Command::Model(ModelCmd::Show { json, all, refresh }))
                }
                Some("default") | Some("reset") => {
                    Ok(Command::Model(ModelCmd::Use { model: None }))
                }
                Some("use") | Some("set") => {
                    args.remove(0);
                    let model = args.first().cloned();
                    Ok(Command::Model(ModelCmd::Use { model }))
                }
                Some(other) if !other.starts_with('-') => Ok(Command::Model(ModelCmd::Use {
                    model: Some(other.to_string()),
                })),
                Some(other) => bail!(
                    "usage: eix model [show | list | use <provider/model> | default] (got {other:?})"
                ),
            }
        }
        "provider" => {
            let sub = args
                .first()
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("usage: eix provider <add|list|remove|presets>"))?;
            args.remove(0);
            match sub.as_str() {
                "add" | "new" => {
                    let preset = take_flag(&mut args, "--preset")?;
                    let base_url = take_flag(&mut args, "--base-url")?;
                    let model = take_flag(&mut args, "--model")?;
                    let kind = take_flag(&mut args, "--kind")?;
                    let api_key = take_flag(&mut args, "--api-key")?;
                    let stdin = take_switch(&mut args, "--stdin");
                    let default = take_switch(&mut args, "--default");
                    let name = args.first().cloned();
                    Ok(Command::Provider(ProviderCmd::Add {
                        name,
                        preset,
                        base_url,
                        model,
                        kind,
                        api_key,
                        stdin,
                        default,
                    }))
                }
                "list" | "ls" | "status" => {
                    let json = take_switch(&mut args, "--json");
                    Ok(Command::Provider(ProviderCmd::List { json }))
                }
                "remove" | "rm" | "delete" => {
                    let name = args
                        .first()
                        .cloned()
                        .ok_or_else(|| anyhow::anyhow!("usage: eix provider remove <name>"))?;
                    Ok(Command::Provider(ProviderCmd::Remove { name }))
                }
                "presets" | "templates" => {
                    let json = take_switch(&mut args, "--json");
                    Ok(Command::Provider(ProviderCmd::Presets { json }))
                }
                other => bail!("usage: eix provider <add|list|remove|presets> (got {other:?})"),
            }
        }
        "mcp" => {
            let sub = args
                .first()
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("usage: eix mcp auth <server> [--no-browser]"))?;
            args.remove(0);
            match sub.as_str() {
                "auth" | "login" => {
                    let no_browser = take_switch(&mut args, "--no-browser");
                    let server = args.first().cloned().ok_or_else(|| {
                        anyhow::anyhow!("usage: eix mcp auth <server> [--no-browser]")
                    })?;
                    Ok(Command::Mcp(McpCmd::Auth { server, no_browser }))
                }
                "logout" => {
                    let server = args
                        .first()
                        .cloned()
                        .ok_or_else(|| anyhow::anyhow!("usage: eix mcp logout <server>"))?;
                    Ok(Command::Mcp(McpCmd::Logout { server }))
                }
                other => bail!("usage: eix mcp auth <server> | logout <server> (got {other:?})"),
            }
        }
        "plugin" => {
            let sub = args.first().cloned().ok_or_else(|| {
                anyhow::anyhow!(
                    "usage: eix plugin <new|run|test|pack|verify|install|update|uninstall|verify-lock|trust|untrust>"
                )
            })?;
            args.remove(0);
            match sub.as_str() {
                "new" => {
                    let dylib = take_switch(&mut args, "--dylib");
                    let python = take_switch(&mut args, "--python");
                    if dylib && python {
                        bail!("--dylib and --python are mutually exclusive");
                    }
                    let name = args.first().cloned().ok_or_else(|| {
                        anyhow::anyhow!("usage: eix plugin new <name> [--dylib|--python]")
                    })?;
                    Ok(Command::Plugin(PluginCmd::New { name, dylib }))
                }
                "run" | "test" => {
                    let directory = args
                        .first()
                        .map(PathBuf::from)
                        .unwrap_or_else(|| PathBuf::from("."));
                    Ok(Command::Plugin(if sub == "run" {
                        PluginCmd::Run { directory }
                    } else {
                        PluginCmd::Test { directory }
                    }))
                }
                "pack" => {
                    let directory = args
                        .first()
                        .map(PathBuf::from)
                        .unwrap_or_else(|| PathBuf::from("."));
                    Ok(Command::Plugin(PluginCmd::Pack { directory }))
                }
                "verify" => {
                    let allow_unsigned = take_switch(&mut args, "--allow-unsigned");
                    let directory = args
                        .first()
                        .map(PathBuf::from)
                        .unwrap_or_else(|| PathBuf::from("."));
                    Ok(Command::Plugin(PluginCmd::Verify {
                        directory,
                        allow_unsigned,
                    }))
                }
                "install" => {
                    let allow_unsigned = take_switch(&mut args, "--allow-unsigned");
                    let force = take_switch(&mut args, "--force");
                    let directory = args.first().map(PathBuf::from).ok_or_else(|| {
                        anyhow::anyhow!(
                            "usage: eix plugin install <directory> [--force] [--allow-unsigned]"
                        )
                    })?;
                    Ok(Command::Plugin(PluginCmd::Install {
                        directory,
                        allow_unsigned,
                        force,
                    }))
                }
                "update" => {
                    let allow_unsigned = take_switch(&mut args, "--allow-unsigned");
                    let directory = args.first().map(PathBuf::from).ok_or_else(|| {
                        anyhow::anyhow!(
                            "usage: eix plugin update <directory> [--allow-unsigned]"
                        )
                    })?;
                    Ok(Command::Plugin(PluginCmd::Update {
                        directory,
                        allow_unsigned,
                    }))
                }
                "uninstall" | "remove" => {
                    let name = args
                        .first()
                        .cloned()
                        .ok_or_else(|| anyhow::anyhow!("usage: eix plugin uninstall <name>"))?;
                    Ok(Command::Plugin(PluginCmd::Uninstall { name }))
                }
                "verify-lock" | "check-lock" => Ok(Command::Plugin(PluginCmd::VerifyLock)),
                "trust" => {
                    let publisher = args.first().cloned().ok_or_else(|| {
                        anyhow::anyhow!("usage: eix plugin trust <publisher> <base64-public-key>")
                    })?;
                    let public_key = args.get(1).cloned().ok_or_else(|| {
                        anyhow::anyhow!("usage: eix plugin trust <publisher> <base64-public-key>")
                    })?;
                    Ok(Command::Plugin(PluginCmd::Trust {
                        publisher,
                        public_key,
                    }))
                }
                "untrust" => {
                    let publisher = args
                        .first()
                        .cloned()
                        .ok_or_else(|| anyhow::anyhow!("usage: eix plugin untrust <publisher>"))?;
                    Ok(Command::Plugin(PluginCmd::Untrust { publisher }))
                }
                other => bail!(
                    "unknown plugin command {other:?}; use new, run, test, pack, verify, install, update, uninstall, verify-lock, trust or untrust"
                ),
            }
        }
        "daemon" | "up" => Ok(Command::Daemon),
        "pair" => {
            let sub = if args.first().is_some_and(|arg| !arg.starts_with('-')) {
                args.remove(0)
            } else {
                "create".to_string()
            };
            match sub.as_str() {
                "create" | "new" | "code" => {
                    let name = take_flag(&mut args, "--name")?;
                    Ok(Command::Pair(PairCmd::Create { name }))
                }
                "list" | "ls" => {
                    let json = take_switch(&mut args, "--json");
                    Ok(Command::Pair(PairCmd::List { json }))
                }
                "revoke" | "rm" => {
                    let id = args
                        .first()
                        .cloned()
                        .ok_or_else(|| anyhow::anyhow!("usage: eix pair revoke <client-id>"))?;
                    Ok(Command::Pair(PairCmd::Revoke { id }))
                }
                other => {
                    bail!("usage: eix pair [--name LABEL] | list | revoke <id> (got {other:?})")
                }
            }
        }
        "client" => {
            let sub = if args.first().is_some_and(|arg| !arg.starts_with('-')) {
                args.remove(0)
            } else {
                "claim".to_string()
            };
            match sub.as_str() {
                "claim" => {
                    let code = args
                        .first()
                        .cloned()
                        .ok_or_else(|| anyhow::anyhow!("usage: eix client claim <CODE>"))?;
                    args.remove(0);
                    let server = take_flag(&mut args, "--server")?;
                    let name = take_flag(&mut args, "--name")?;
                    Ok(Command::Client(ClientCmd::Claim { code, server, name }))
                }
                "forget" | "logout" => Ok(Command::Client(ClientCmd::Forget)),
                other => bail!("usage: eix client claim <CODE> | forget (got {other:?})"),
            }
        }
        "help" => Ok(Command::Help),
        other => bail!("unknown command {other:?} (try `eix help`)"),
    }
}

fn take_value(args: &mut Vec<String>, index: usize, flag: &str) -> Result<String> {
    let value = args
        .get(index + 1)
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("{flag} requires a value"))?;
    args.drain(index..=index + 1);
    Ok(value)
}

fn take_flag(args: &mut Vec<String>, flag: &str) -> Result<Option<String>> {
    let Some(index) = args.iter().position(|arg| arg == flag) else {
        return Ok(None);
    };
    Ok(Some(take_value(args, index, flag)?))
}

/// Remove a boolean `--flag` and report whether it was present.
fn take_switch(args: &mut Vec<String>, flag: &str) -> bool {
    match args.iter().position(|arg| arg == flag) {
        Some(index) => {
            args.remove(index);
            true
        }
        None => false,
    }
}

/// Parse the comma-separated hunk selection for `eix approve --hunks`.
fn parse_hunks(value: &str) -> Result<Vec<usize>> {
    let mut hunks = Vec::new();
    for part in value.split(',') {
        let part = part.trim();
        if part.is_empty() {
            bail!("--hunks expects comma-separated indices, e.g. 0,2");
        }
        let index = part
            .parse()
            .with_context(|| format!("invalid hunk index {part:?}"))?;
        hunks.push(index);
    }
    hunks.sort_unstable();
    hunks.dedup();
    Ok(hunks)
}

async fn sessions(cli: &Cli, archived: bool) -> Result<()> {
    let mut client = cli.connect().await?;
    let list = list_sessions_including(&mut client, archived).await?;
    if list.is_empty() {
        println!("no sessions yet — start one with `eix new` or just `eix`");
        return Ok(());
    }
    for session in list {
        let model = session.model.as_deref().unwrap_or("-");
        println!(
            "{} {:<28} {:<8} {:<15} {:<10} {}  {}",
            session.status.symbol(),
            truncate(&session.name, 28),
            short_id(&session.id),
            session.mode.as_str(),
            model,
            session.cwd.display(),
            format_ts(session.updated_at),
        );
    }
    Ok(())
}

async fn new_session(
    cli: &Cli,
    name: Option<String>,
    cwd: Option<PathBuf>,
    model: Option<String>,
    worktree: Option<bool>,
    mode: Option<String>,
) -> Result<()> {
    let defaults_cwd = cwd
        .clone()
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_default();
    let defaults = eix_core::load_cli_config(&defaults_cwd)
        .ok()
        .flatten()
        .unwrap_or_default();
    let model = model.or(defaults.model);
    let mode = mode.or(defaults.mode);
    let mut client = cli.connect().await?;
    let session = create_session(&mut client, name, cwd, model, worktree, mode).await?;
    println!(
        "{} {}  {}  [{}]",
        session.status.symbol(),
        session.name,
        short_id(&session.id),
        session.mode.as_str()
    );
    if session.has_worktree() {
        println!("worktree {}", session.cwd.display());
    }
    Ok(())
}

async fn send(
    cli: &Cli,
    session: Option<String>,
    mut text: String,
    images: Vec<String>,
) -> Result<()> {
    let mut client = cli.connect().await?;
    if text.trim().is_empty() && !io::stdin().is_terminal() {
        io::stdin()
            .read_to_string(&mut text)
            .context("cannot read prompt from stdin")?;
    }
    if text.trim().is_empty() && images.is_empty() {
        bail!("usage: eix send [--session ID] [--image PATH]... <text>");
    }
    let session = resolve_session(&mut client, session.as_deref(), true).await?;
    let submit = submit_prompt(&mut client, &session.id, text.trim(), &images).await?;
    let outcome = stream_turn(&mut client, &session.id, &submit.turn_id, Display::Raw).await?;
    match outcome.error {
        Some(error) => bail!("{error}"),
        None => Ok(()),
    }
}

async fn chat(cli: &Cli, session: Option<String>) -> Result<()> {
    let mut client = cli.connect().await?;
    let mut session = resolve_session(&mut client, session.as_deref(), true).await?;

    println!("eix chat — {} ({})", session.name, short_id(&session.id));
    println!("type /help for commands, /exit or Ctrl-D to quit\n");
    let events = attach_events(&mut client, &session.id).await?;
    render_events(&events);
    if !events.is_empty() {
        println!();
    }

    let stdin = tokio::io::stdin();
    let mut lines = tokio::io::BufReader::new(stdin).lines();
    loop {
        print!("> ");
        io::stdout().flush().ok();
        let line = match lines.next_line().await? {
            Some(line) => line,
            None => break,
        };
        let text = line.trim();
        if text.is_empty() {
            continue;
        }
        match text {
            "/exit" | "/q" | "/quit" => break,
            "/help" => print_chat_help(),
            "/abort" | "/cancel" => {
                let result: CancelResult = serde_json::from_value(
                    client
                        .request("prompt.cancel", json!({"session_id": session.id}))
                        .await?,
                )?;
                if !result.cancelled {
                    println!("nothing running");
                }
            }
            "/new" => {
                session = create_session(&mut client, None, None, None, None, None).await?;
                println!("new session {} ({})", session.name, short_id(&session.id));
            }
            "/log" => {
                let events = attach_events(&mut client, &session.id).await?;
                render_events(&events);
            }
            other if other.starts_with('/') => {
                println!("unknown command {other:?} (try /help)");
            }
            _ => {
                let submit = match submit_prompt(&mut client, &session.id, text, &[]).await {
                    Ok(submit) => submit,
                    Err(err) => {
                        eprintln!("error: {err:#}");
                        continue;
                    }
                };
                let outcome =
                    stream_turn(&mut client, &session.id, &submit.turn_id, Display::Prefixed)
                        .await?;
                if outcome.cancelled {
                    println!("[cancelled]");
                }
                if let Some(error) = outcome.error {
                    eprintln!("error: {error}");
                }
            }
        }
    }
    Ok(())
}

async fn log(cli: &Cli, session: Option<String>) -> Result<()> {
    let mut client = cli.connect().await?;
    let session = resolve_session(&mut client, session.as_deref(), false).await?;
    let events = attach_events(&mut client, &session.id).await?;
    render_events(&events);
    Ok(())
}

async fn rename(cli: &Cli, session: Option<String>, name: String) -> Result<()> {
    let mut client = cli.connect().await?;
    let session = resolve_session(&mut client, session.as_deref(), false).await?;
    let result: SessionResult = serde_json::from_value(
        client
            .request(
                "session.rename",
                json!({"session_id": session.id, "name": name}),
            )
            .await?,
    )?;
    println!("renamed to {}", result.session.name);
    Ok(())
}

async fn set_mode(cli: &Cli, session: Option<String>, mode: String, temporary: bool) -> Result<()> {
    let mut client = cli.connect().await?;
    let session = resolve_session(&mut client, session.as_deref(), false).await?;
    let result: SessionResult = serde_json::from_value(
        client
            .request(
                "session.mode",
                json!({
                    "session_id": session.id,
                    "mode": mode,
                    "temporary": temporary,
                }),
            )
            .await?,
    )?;
    println!(
        "{} is now {} ({})",
        result.session.name,
        result.session.mode.as_str(),
        if temporary { "temporary" } else { "persisted" }
    );
    Ok(())
}

async fn abort(cli: &Cli, session: Option<String>) -> Result<()> {
    let mut client = cli.connect().await?;
    let session = resolve_session(&mut client, session.as_deref(), false).await?;
    let result: CancelResult = serde_json::from_value(
        client
            .request("prompt.cancel", json!({"session_id": session.id}))
            .await?,
    )?;
    if result.cancelled {
        println!("aborting {}", session.name);
    } else {
        println!("{} is not running", session.name);
    }
    Ok(())
}

async fn approval(
    cli: &Cli,
    session: Option<String>,
    approve: bool,
    hunks: Option<Vec<usize>>,
    reason: Option<String>,
) -> Result<()> {
    let mut client = cli.connect().await?;
    let session = resolve_session(&mut client, session.as_deref(), false).await?;
    let result: ApprovalResult = serde_json::from_value(
        client
            .request(
                "approval.respond",
                json!({
                    "session_id": session.id,
                    "approval_id": "",
                    "decision": if approve { "approve" } else { "deny" },
                    "reason": reason,
                    "hunks": hunks,
                }),
            )
            .await?,
    )?;
    if result.accepted {
        println!(
            "{} {}",
            if approve { "approved" } else { "denied" },
            session.name
        );
    } else {
        println!("{} has no pending approval", session.name);
    }
    Ok(())
}

async fn answer(
    cli: &Cli,
    session: Option<String>,
    option: Option<usize>,
    answers: std::collections::BTreeMap<String, Vec<String>>,
) -> Result<()> {
    let mut client = cli.connect().await?;
    let session = resolve_session(&mut client, session.as_deref(), false).await?;
    let result: InputResult = serde_json::from_value(
        client
            .request(
                "input.respond",
                json!({
                    "session_id": session.id,
                    "input_id": "",
                    "answers": answers,
                    "option_index": option.map(|option| option - 1),
                }),
            )
            .await?,
    )?;
    if result.accepted {
        match option {
            Some(option) => println!("answered {} (option {option})", session.name),
            None => println!("answered {}", session.name),
        }
    } else {
        println!("{} has no pending question", session.name);
    }
    Ok(())
}

async fn approvals(cli: &Cli, json: bool) -> Result<()> {
    let mut client = cli.connect().await?;
    let result: ApprovalListResult = serde_json::from_value(
        client
            .request("approval.list", json!({"session_id": null}))
            .await?,
    )?;
    if json {
        println!("{}", serde_json::to_string_pretty(&result)?);
        return Ok(());
    }
    if result.approvals.is_empty() {
        println!("no pending approvals");
        return Ok(());
    }
    for item in &result.approvals {
        println!(
            "⚠ {:<24} {:<6} {:<12} {:<40} {}",
            truncate(&item.session_name, 24),
            item.kind,
            item.tool,
            truncate(&item.summary, 40),
            short_id(&item.approval_id),
        );
    }
    Ok(())
}

async fn status(cli: &Cli, json: bool) -> Result<()> {
    let mut client = cli.connect().await?;
    let hello: HelloResult = serde_json::from_value(client.request("hello", Value::Null).await?)?;
    let sessions = list_sessions(&mut client).await?;
    let running = sessions
        .iter()
        .filter(|session| session.status == SessionStatus::Running)
        .count();
    let approval = sessions
        .iter()
        .filter(|session| session.status == SessionStatus::AwaitingApproval)
        .count();
    let input = sessions
        .iter()
        .filter(|session| session.status == SessionStatus::AwaitingInput)
        .count();
    let error = sessions
        .iter()
        .filter(|session| session.status == SessionStatus::Error)
        .count();
    let attention: Vec<&Session> = sessions
        .iter()
        .filter(|session| session.status.needs_attention())
        .collect();

    if json {
        let value = json!({
            // The first three keys are the documented dwmblocks contract.
            "running": running > 0,
            "approval": approval,
            "error": error,
            "input": input,
            "sessions": sessions.len(),
            "attention": attention.iter().map(|session| json!({
                "id": session.id,
                "name": session.name,
                "status": session.status.as_str(),
                "mode": session.mode.as_str(),
                "cwd": session.cwd,
            })).collect::<Vec<_>>(),
            "daemon": {
                "version": hello.version,
                "pid": hello.pid,
                "endpoint": cli.endpoint.to_string(),
                "model": hello.model,
                "base_url": hello.base_url,
            },
        });
        println!("{}", serde_json::to_string_pretty(&value)?);
        return Ok(());
    }

    println!(
        "eixd {} pid {} on {}",
        hello.version, hello.pid, cli.endpoint
    );
    println!(
        "{} session(s): {} running, {} awaiting approval, {} awaiting input, {} error",
        sessions.len(),
        running,
        approval,
        input,
        error
    );
    for session in attention {
        println!(
            "{} {:<28} {}  {}",
            session.status.symbol(),
            truncate(&session.name, 28),
            short_id(&session.id),
            session.cwd.display()
        );
    }
    Ok(())
}

async fn pick(cli: &Cli, query: Option<String>, limit: Option<usize>, json: bool) -> Result<()> {
    let mut client = cli.connect().await?;
    let mut sessions = list_sessions(&mut client).await?;
    if let Some(query) = query.as_deref().filter(|query| !query.trim().is_empty()) {
        sessions.retain(|session| pick_matches(query, session));
    }
    // Attention first, then most recently used.
    sessions.sort_by_key(|session| {
        (
            !session.status.needs_attention(),
            std::cmp::Reverse(session.updated_at),
        )
    });
    if let Some(limit) = limit {
        sessions.truncate(limit);
    }
    if json {
        let rows: Vec<Value> = sessions
            .iter()
            .map(|session| {
                json!({
                    "id": session.id,
                    "name": session.name,
                    "status": session.status.as_str(),
                    "mode": session.mode.as_str(),
                    "cwd": session.cwd,
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&rows)?);
        return Ok(());
    }
    // Tab-separated so rofi/dmenu/fzf can split on the first field.
    for session in sessions {
        println!(
            "{}\t{}\t{}\t{}",
            session.id,
            session.name,
            session.status.as_str(),
            session.cwd.display()
        );
    }
    Ok(())
}

/// Case-insensitive subsequence match across the id, name, status and cwd.
fn pick_matches(query: &str, session: &Session) -> bool {
    let haystack = format!(
        "{} {} {} {}",
        session.id,
        session.name,
        session.status.as_str(),
        session.cwd.display()
    )
    .to_lowercase();
    let mut chars = haystack.chars();
    query
        .to_lowercase()
        .chars()
        .filter(|ch| !ch.is_whitespace())
        .all(|needle| chars.any(|ch| ch == needle))
}

/// Fork a session: copy the (optionally truncated) history into a new
/// session. The workspace is shared unless `worktree` is `Some(true)`, so
/// files are *not* rolled back.
async fn fork(
    cli: &Cli,
    session: Option<String>,
    at: Option<u64>,
    name: Option<String>,
    worktree: Option<bool>,
) -> Result<()> {
    let mut client = cli.connect().await?;
    let source = resolve_session(&mut client, session.as_deref(), false).await?;
    let result: SessionResult = serde_json::from_value(
        client
            .request(
                "session.fork",
                json!({
                    "session_id": source.id,
                    "at_seq": at,
                    "name": name,
                    "worktree": worktree,
                }),
            )
            .await?,
    )?;
    let fork = result.session;
    match at {
        Some(seq) => println!(
            "forked {} ({}) from {} before e{seq}",
            fork.name,
            short_id(&fork.id),
            source.name
        ),
        None => println!(
            "forked {} ({}) from {} (full history)",
            fork.name,
            short_id(&fork.id),
            source.name
        ),
    }
    if let Some(worktree) = &fork.worktree {
        println!("worktree {}", worktree.display());
        println!("note: files are shared through git only; use `eix rewind` to roll back");
    } else {
        println!("note: the workspace is shared; files were not rolled back");
    }
    Ok(())
}

async fn rewind(
    cli: &Cli,
    session: Option<String>,
    at: Option<u64>,
    name: Option<String>,
) -> Result<()> {
    let mut client = cli.connect().await?;
    let source = resolve_session(&mut client, session.as_deref(), false).await?;
    let result: RewindResult = serde_json::from_value(
        client
            .request(
                "session.rewind",
                json!({ "session_id": source.id, "at_seq": at, "name": name }),
            )
            .await?,
    )?;
    let fork = &result.session;
    match at {
        Some(seq) => println!(
            "rewound {} ({}) from {} before e{seq}",
            fork.name,
            short_id(&fork.id),
            source.name
        ),
        None => println!(
            "rewound {} ({}) from {} (full history; nothing to roll back)",
            fork.name,
            short_id(&fork.id),
            source.name
        ),
    }
    println!(
        "workspace: {} snapshot(s), {} file(s) restored, {} removed{}",
        result.snapshots,
        result.files_restored,
        result.files_removed,
        if result.files_missing > 0 {
            format!(", {} missing", result.files_missing)
        } else {
            String::new()
        }
    );
    if !result.restored {
        println!("warning: the workspace rollback is incomplete");
    }
    for warning in &result.warnings {
        println!("note: {warning}");
    }
    if let Some(worktree) = &fork.worktree {
        println!("worktree {}", worktree.display());
    }
    Ok(())
}

async fn delete_session(cli: &Cli, session: Option<String>) -> Result<()> {
    let mut client = cli.connect().await?;
    let session = resolve_session(&mut client, session.as_deref(), false).await?;
    client
        .request("session.delete", json!({ "session_id": session.id }))
        .await?;
    println!("deleted {} ({})", session.name, short_id(&session.id));
    Ok(())
}

async fn archive_session(cli: &Cli, session: Option<String>, undo: bool) -> Result<()> {
    let mut client = cli.connect().await?;
    let session = resolve_session(&mut client, session.as_deref(), false).await?;
    let result: SessionResult = serde_json::from_value(
        client
            .request(
                "session.archive",
                json!({ "session_id": session.id, "archived": !undo }),
            )
            .await?,
    )?;
    println!(
        "{} {} ({})",
        if undo { "unarchived" } else { "archived" },
        result.session.name,
        short_id(&result.session.id)
    );
    Ok(())
}

async fn export_session(cli: &Cli, session: Option<String>, output: Option<PathBuf>) -> Result<()> {
    let mut client = cli.connect().await?;
    let session = resolve_session(&mut client, session.as_deref(), false).await?;
    let result: eix_core::SessionExportResult = serde_json::from_value(
        client
            .request("session.export", json!({ "session_id": session.id }))
            .await?,
    )?;
    match output {
        Some(path) => {
            std::fs::write(&path, &result.json)
                .with_context(|| format!("cannot write {}", path.display()))?;
            println!("exported {} to {}", session.name, path.display());
        }
        None => println!("{}", result.json),
    }
    Ok(())
}

async fn import_session(
    cli: &Cli,
    file: PathBuf,
    name: Option<String>,
    cwd: Option<PathBuf>,
) -> Result<()> {
    let json = std::fs::read_to_string(&file)
        .with_context(|| format!("cannot read {}", file.display()))?;
    let mut client = cli.connect().await?;
    let result: SessionResult = serde_json::from_value(
        client
            .request(
                "session.import",
                json!({ "json": json, "name": name, "cwd": cwd }),
            )
            .await?,
    )?;
    let session = result.session;
    println!(
        "imported {} ({}) cwd {}",
        session.name,
        short_id(&session.id),
        session.cwd.display()
    );
    Ok(())
}

async fn undo(cli: &Cli, session: Option<String>, redo: bool) -> Result<()> {
    let mut client = cli.connect().await?;
    let session = resolve_session(&mut client, session.as_deref(), false).await?;
    let result = client
        .request(
            if redo { "session.redo" } else { "session.undo" },
            json!({ "session_id": session.id }),
        )
        .await?;
    println!(
        "{} {} event(s) in {}",
        if redo { "restored" } else { "hid" },
        result["changed"].as_u64().unwrap_or(0),
        session.name
    );
    Ok(())
}

async fn timeline(
    cli: &Cli,
    session: Option<String>,
    limit: Option<usize>,
    json_out: bool,
) -> Result<()> {
    let mut client = cli.connect().await?;
    let session = resolve_session(&mut client, session.as_deref(), false).await?;
    let result: eix_core::TimelineResult = serde_json::from_value(
        client
            .request(
                "session.timeline",
                json!({ "session_id": session.id, "limit": limit }),
            )
            .await?,
    )?;
    if json_out {
        println!("{}", serde_json::to_string_pretty(&result)?);
        return Ok(());
    }
    if result.items.is_empty() {
        println!("timeline is empty");
        return Ok(());
    }
    for item in result.items {
        let preview = item.preview.replace('\n', " ");
        println!("{}  {}", format_ts(item.ts), preview);
    }
    Ok(())
}

async fn ready(cli: &Cli, session: Option<String>) -> Result<()> {
    let mut client = cli.connect().await?;
    let target = match session {
        Some(needle) => resolve_session(&mut client, Some(&needle), false).await?,
        None => current_worktree_session(&mut client).await?,
    };
    let state: IntegrationState = serde_json::from_value(
        client
            .request("session.ready", json!({ "session_id": target.id }))
            .await?,
    )?;
    println!(
        "{} ready · {} · base {}",
        state.status.symbol(),
        truncate(&target.name, 28),
        state.base_branch.as_deref().unwrap_or("auto")
    );
    Ok(())
}

/// Resolve the session that owns the current directory. An explicit session id
/// is handled by the caller; this never falls back to an unrelated session.
async fn current_worktree_session(client: &mut Client) -> Result<Session> {
    let sessions = list_sessions(client).await?;
    let cwd = std::env::current_dir()
        .context("cannot determine current directory")?
        .canonicalize()
        .unwrap_or_else(|_| std::env::current_dir().unwrap_or_default());
    // Prefer the deepest session workspace containing the caller, so running
    // from a subdirectory of a worktree still finds that worktree.
    if let Some(session) = sessions
        .iter()
        .filter(|session| {
            !session.is_agent() && session.has_worktree() && cwd.starts_with(&session.cwd)
        })
        .max_by_key(|session| session.cwd.components().count())
    {
        return Ok(session.clone());
    }
    bail!(
        "no session is bound to {}; run `eix ready --session ID`",
        cwd.display()
    )
}

async fn integrate(cli: &Cli, action: String, session: Option<String>) -> Result<()> {
    let mut client = cli.connect().await?;
    match action.as_str() {
        "status" => {
            let filter = match session {
                Some(needle) => Some(resolve_session(&mut client, Some(&needle), false).await?.id),
                None => None,
            };
            let result: IntegrationListResult =
                serde_json::from_value(client.request("integration.list", json!({})).await?)?;
            let integrations: Vec<_> = result
                .integrations
                .into_iter()
                .filter(|state| {
                    filter
                        .as_deref()
                        .is_none_or(|session_id| state.session_id == session_id)
                })
                .collect();
            if integrations.is_empty() {
                println!("no worktree integrations");
                return Ok(());
            }
            let sessions = list_sessions(&mut client).await?;
            for state in integrations {
                let name = sessions
                    .iter()
                    .find(|session| session.id == state.session_id)
                    .map(|session| session.name.as_str())
                    .unwrap_or("-");
                let detail = state
                    .error
                    .as_deref()
                    .map(|error| format!(" · {}", truncate(&error.replace('\n', " "), 80)))
                    .unwrap_or_default();
                println!(
                    "{} {:<28} {:<8} {:<9}{}",
                    state.status.symbol(),
                    truncate(name, 28),
                    short_id(&state.session_id),
                    state.status.as_str(),
                    detail
                );
            }
            Ok(())
        }
        "continue" | "retry" => {
            let target = match session {
                Some(needle) => resolve_session(&mut client, Some(&needle), false).await?,
                None => current_worktree_session(&mut client).await?,
            };
            let state: IntegrationState = serde_json::from_value(
                client
                    .request("integration.continue", json!({ "session_id": target.id }))
                    .await?,
            )?;
            println!(
                "{} requeued · {}",
                state.status.symbol(),
                state.status.as_str()
            );
            Ok(())
        }
        _ => unreachable!(),
    }
}

async fn worktree(cli: &Cli, cmd: WorktreeCmd) -> Result<()> {
    let mut client = cli.connect().await?;
    match cmd {
        WorktreeCmd::List => {
            let sessions = list_sessions(&mut client).await?;
            let mut any = false;
            for session in sessions.iter().filter(|session| session.has_worktree()) {
                any = true;
                let path = session.worktree.as_deref().unwrap_or(session.cwd.as_path());
                let state = if path.is_dir() { "ok" } else { "missing" };
                println!(
                    "{} {:<28} {:<10} {:<8} {}",
                    session.status.symbol(),
                    truncate(&session.name, 28),
                    short_id(&session.id),
                    state,
                    path.display()
                );
            }
            if !any {
                println!(
                    "no session worktrees — `eix new --worktree` or fork a session inside a git repo"
                );
            }
            Ok(())
        }
        WorktreeCmd::Remove { session, force } => {
            let target = resolve_session(&mut client, session.as_deref(), false).await?;
            let result: WorktreeRemoveResult = serde_json::from_value(
                client
                    .request(
                        "session.worktree.remove",
                        json!({ "session_id": target.id, "force": force }),
                    )
                    .await?,
            )?;
            if !result.removed {
                bail!("{}", result.message);
            }
            println!("{}", result.message);
            Ok(())
        }
    }
}

async fn processes(cli: &Cli, session: Option<String>) -> Result<()> {
    let mut client = cli.connect().await?;
    let session_id = match session {
        Some(needle) => Some(resolve_session(&mut client, Some(&needle), false).await?.id),
        None => None,
    };
    let list: ProcessList = serde_json::from_value(
        client
            .request("process.list", json!({ "session_id": session_id }))
            .await?,
    )?;
    if list.processes.is_empty() {
        println!("no background processes");
        return Ok(());
    }
    for process in &list.processes {
        let code = process
            .exit_code
            .map(|code| format!("{code}"))
            .unwrap_or_else(|| "-".to_string());
        println!(
            "{}  {:<7} {:<4} {}  {}",
            process.short_id(),
            process.status.as_str(),
            code,
            process.command,
            process.log
        );
    }
    Ok(())
}

async fn tail(cli: &Cli, process: &str) -> Result<()> {
    let mut client = cli.connect().await?;
    let output: ProcessOutput = serde_json::from_value(
        client
            .request("process.output", json!({ "process_id": process }))
            .await?,
    )?;
    let code = output
        .exit_code
        .map(|code| format!(" · exit {code}"))
        .unwrap_or_default();
    println!(
        "process {} · {}{} · {} bytes{}",
        output.process_id,
        output.status.as_str(),
        code,
        output.bytes,
        if output.truncated { " · tail" } else { "" }
    );
    print!("{}", output.text);
    if !output.text.is_empty() && !output.text.ends_with('\n') {
        println!();
    }
    Ok(())
}

async fn kill(cli: &Cli, process: &str) -> Result<()> {
    let mut client = cli.connect().await?;
    let result: ProcessKillResult = serde_json::from_value(
        client
            .request("process.kill", json!({ "process_id": process }))
            .await?,
    )?;
    if result.killed {
        println!("killing {process}");
    } else {
        println!("process {process} is not running");
    }
    Ok(())
}

/// Package, verify, install and trust plugins. `install` and `update` register
/// the package under `[plugins.<name>]`; the daemon still needs a reload.
async fn plugin_command(_cli: &Cli, cmd: PluginCmd) -> Result<()> {
    let config_dir = core_config::config_dir();
    let plugins_root = config_dir.join("plugins");
    let trust_path = config_dir.join("plugin-trust.toml");
    match cmd {
        PluginCmd::New { name, dylib } => {
            if !eix_core::plugin::valid_plugin_name(&name) {
                bail!(
                    "invalid plugin name {name:?}: use letters, digits, '.', '_' or '-', without '__'"
                );
            }
            let directory = std::env::current_dir()?.join(&name);
            if directory.exists() {
                bail!("{} already exists", directory.display());
            }
            std::fs::create_dir_all(&directory)
                .with_context(|| format!("cannot create {}", directory.display()))?;
            let manifest = if dylib {
                format!(
                    "schema = 1\nname = {name:?}\nversion = \"0.1.0\"\ndescription = \"\"\n\
                     api_version = {}\nabi = {}\ncapabilities = [\"tools\"]\n\n\
                     [components.dylib]\npath = \"lib{name}.so\"\n",
                    eix_core::plugin::PLUGIN_API_VERSION,
                    eix_core::plugin::PLUGIN_DYLIB_ABI_VERSION,
                )
            } else {
                format!(
                    "schema = 1\nname = {name:?}\nversion = \"0.1.0\"\ndescription = \"\"\n\
                     api_version = {}\ncapabilities = [\"tools\"]\n\n\
                     [components.server]\ncommand = \"python3\"\nentry = \"plugin.py\"\n",
                    eix_core::plugin::PLUGIN_API_VERSION,
                )
            };
            std::fs::write(directory.join("eix-plugin.toml"), manifest)
                .with_context(|| format!("cannot write {}/eix-plugin.toml", name))?;
            if dylib {
                std::fs::write(
                    directory.join("README.md"),
                    format!(
                        "# {name}\n\nBuild a cdylib that exports the eix plugin ABI and copy it to \
                         `lib{name}.so`.\n"
                    ),
                )?;
            } else {
                std::fs::write(directory.join("plugin.py"), python_plugin_template(&name))
                    .with_context(|| format!("cannot write {name}/plugin.py"))?;
            }
            println!("created {}", directory.display());
            println!();
            println!("Next:");
            if dylib {
                println!("  build lib{name}.so, then `eix plugin install {name} --allow-unsigned`");
            } else {
                println!("  eix plugin test {name}");
                println!("  eix plugin install {name} --allow-unsigned");
            }
            Ok(())
        }
        PluginCmd::Run { directory } => {
            let directory = directory
                .canonicalize()
                .with_context(|| format!("cannot read {}", directory.display()))?;
            let manifest = eix_core::PluginManifest::load(&directory.join("eix-plugin.toml"))?;
            let Some((program, args)) = manifest.server_command(&directory) else {
                bail!(
                    "{} is not a process plugin; it has no [components.server]",
                    directory.display()
                );
            };
            println!("running {} ({}) in the foreground", manifest.name, program);
            let status = tokio::process::Command::new(&program)
                .args(&args)
                .current_dir(&directory)
                .stdin(std::process::Stdio::inherit())
                .stdout(std::process::Stdio::inherit())
                .stderr(std::process::Stdio::inherit())
                .status()
                .await
                .with_context(|| format!("cannot run {program}"))?;
            if !status.success() {
                bail!("{program} exited with {status}");
            }
            Ok(())
        }
        PluginCmd::Test { directory } => {
            let directory = directory
                .canonicalize()
                .with_context(|| format!("cannot read {}", directory.display()))?;
            let manifest = eix_core::PluginManifest::load(&directory.join("eix-plugin.toml"))?;
            let Some((program, args)) = manifest.server_command(&directory) else {
                bail!(
                    "{} is not a process plugin; test a dylib by loading it in the daemon",
                    directory.display()
                );
            };
            let mut child = tokio::process::Command::new(&program)
                .args(&args)
                .current_dir(&directory)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::inherit())
                .kill_on_drop(true)
                .spawn()
                .with_context(|| format!("cannot run {program}"))?;
            let mut stdin = child.stdin.take().context("plugin stdin was not piped")?;
            let stdout = child.stdout.take().context("plugin stdout was not piped")?;
            let mut stdout = tokio::io::BufReader::new(stdout);
            let params = json!({
                "protocol_version": eix_core::plugin::PLUGIN_API_VERSION,
                "api_version": eix_core::plugin::PLUGIN_API_VERSION,
                "plugin": {"name": manifest.name, "version": manifest.version},
                "host": {"name": "eix", "version": eix_core::plugin::PLUGIN_HOST_VERSION},
                "features": [],
                "capabilities": manifest.capabilities,
                "workspace": directory,
                "config": {"settings": {}},
            });
            let request =
                json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": params});
            let mut line = serde_json::to_string(&request)?;
            line.push('\n');
            stdin.write_all(line.as_bytes()).await?;
            stdin.flush().await?;
            let mut reply = String::new();
            let read = tokio::time::timeout(
                std::time::Duration::from_secs(10),
                stdout.read_line(&mut reply),
            )
            .await
            .context("plugin did not answer initialize within 10s")??;
            if read == 0 {
                bail!("plugin closed stdout before answering initialize");
            }
            let response: eix_core::plugin::RpcResponse = serde_json::from_str(reply.trim())
                .context("plugin sent a non-JSON-RPC line on stdout")?;
            if let Some(error) = response.error {
                bail!("initialize failed ({}): {}", error.code, error.message);
            }
            let init: eix_core::plugin::PluginInitializeResult =
                serde_json::from_value(response.result.unwrap_or(Value::Null))
                    .context("invalid initialize result")?;
            if init.api_version != eix_core::plugin::PLUGIN_API_VERSION {
                bail!(
                    "plugin speaks API version {}, host expects {}",
                    init.api_version,
                    eix_core::plugin::PLUGIN_API_VERSION
                );
            }
            println!(
                "ok: {} {} (API {})",
                init.name, init.version, init.api_version
            );
            println!(
                "  tools {} · commands {} · hooks {} · ui {} · rpc {} · events {}",
                init.tools.len(),
                init.commands.len(),
                init.hooks.len(),
                init.ui.len(),
                init.rpc.len(),
                init.events.len()
            );
            for tool in &init.tools {
                println!("  tool {}", tool.name);
            }
            let shutdown = json!({"jsonrpc": "2.0", "method": "shutdown"});
            let _ = stdin.write_all(format!("{shutdown}\n").as_bytes()).await;
            let _ = stdin.flush().await;
            let _ = tokio::time::timeout(std::time::Duration::from_secs(2), child.wait()).await;
            Ok(())
        }
        PluginCmd::Pack { directory } => {
            let entries = eix_core::pack_plugin(&directory)
                .with_context(|| format!("cannot pack {}", directory.display()))?;
            println!(
                "packed {} file(s); wrote {}",
                entries.len(),
                directory
                    .join(eix_core::plugin_package::DEFAULT_CHECKSUMS)
                    .display()
            );
            println!("sign the checksum file and write the base64 signature to eix-plugin.sig");
            Ok(())
        }
        PluginCmd::Verify {
            directory,
            allow_unsigned,
        } => {
            let manifest = eix_core::PluginManifest::load(&directory.join("eix-plugin.toml"))?;
            let trust = eix_core::PluginTrustStore::load(&trust_path)?;
            eix_core::verify_plugin(&directory, &manifest, &trust, allow_unsigned)?;
            println!("verified {} ({})", manifest.name, manifest.version);
            Ok(())
        }
        PluginCmd::Install {
            directory,
            allow_unsigned,
            force,
        } => {
            if allow_unsigned {
                prepare_local_package(&directory)?;
            }
            let trust = eix_core::PluginTrustStore::load(&trust_path)?;
            let installed =
                eix_core::install_plugin(&directory, &plugins_root, &trust, allow_unsigned, force)?;
            println!(
                "installed {} ({}) to {}",
                installed.name,
                installed.manifest.version,
                installed.path.display()
            );
            let manifest_path = installed.path.join("eix-plugin.toml");
            let config_path = Config::default().register_plugin(&installed.name, &manifest_path)?;
            println!(
                "registered [plugins.{}] in {}",
                installed.name,
                config_path.display()
            );
            println!(
                "lockfile: {}",
                eix_core::lockfile_path(&plugins_root).display()
            );
            println!("Run `eix daemon reload` (or /reload in the TUI) to start it.");
            Ok(())
        }
        PluginCmd::Update {
            directory,
            allow_unsigned,
        } => {
            if allow_unsigned {
                prepare_local_package(&directory)?;
            }
            let trust = eix_core::PluginTrustStore::load(&trust_path)?;
            let installed =
                eix_core::install_plugin(&directory, &plugins_root, &trust, allow_unsigned, true)?;
            println!(
                "updated {} to {} in {}",
                installed.name,
                installed.manifest.version,
                installed.path.display()
            );
            let manifest_path = installed.path.join("eix-plugin.toml");
            let config_path = Config::default().register_plugin(&installed.name, &manifest_path)?;
            println!("config: {}", config_path.display());
            println!(
                "lockfile: {}",
                eix_core::lockfile_path(&plugins_root).display()
            );
            println!("Reload the daemon to pick up the new version.");
            Ok(())
        }
        PluginCmd::Uninstall { name } => {
            if !eix_core::plugin::valid_plugin_name(&name)
                || name.contains(['/', '\\'])
                || name == "."
                || name == ".."
            {
                bail!("invalid plugin name {name:?}");
            }
            let config_path = Config::default().remove_plugin_config(&name)?;
            println!("removed [plugins.{name}] from {}", config_path.display());
            let directory = plugins_root.join(&name);
            let mut removed_files = false;
            if let (Ok(root), Ok(dir)) = (plugins_root.canonicalize(), directory.canonicalize()) {
                if dir.starts_with(&root) && dir.is_dir() {
                    std::fs::remove_dir_all(&dir)
                        .with_context(|| format!("cannot remove {}", dir.display()))?;
                    removed_files = true;
                }
            }
            if removed_files {
                println!("removed {}", directory.display());
            } else {
                println!("no managed install directory for {name}; files were left alone");
            }
            if eix_core::forget_locked_plugin(&plugins_root, &name)? {
                println!(
                    "removed {name} from {}",
                    eix_core::lockfile_path(&plugins_root).display()
                );
            }
            println!("Reload the daemon to unload it.");
            Ok(())
        }
        PluginCmd::VerifyLock => {
            let lock_path = eix_core::lockfile_path(&plugins_root);
            if !lock_path.exists() {
                bail!(
                    "no lockfile at {}; install a plugin first",
                    lock_path.display()
                );
            }
            let names = eix_core::verify_lock(&plugins_root)?;
            println!("{} plugin(s) match {}", names.len(), lock_path.display());
            for name in names {
                println!("  {name}");
            }
            Ok(())
        }
        PluginCmd::Trust {
            publisher,
            public_key,
        } => {
            let decoded = base64::engine::general_purpose::STANDARD
                .decode(public_key.trim())
                .context("public key must be base64")?;
            if decoded.len() != 32 {
                bail!("an Ed25519 public key is 32 bytes, got {}", decoded.len());
            }
            let mut trust = eix_core::PluginTrustStore::load(&trust_path)?;
            trust.insert(publisher.clone(), public_key.trim().to_string());
            trust.save(&trust_path)?;
            println!("trusted publisher {publisher} ({})", trust_path.display());
            Ok(())
        }
        PluginCmd::Untrust { publisher } => {
            let mut trust = eix_core::PluginTrustStore::load(&trust_path)?;
            let removed = trust.keys.remove(&publisher).is_some();
            trust.save(&trust_path)?;
            println!(
                "{} publisher {publisher}",
                if removed { "removed" } else { "unknown" }
            );
            Ok(())
        }
    }
}

/// Prepare a local package for `install --allow-unsigned`: a manifest with no
/// `[package]` table gets one, then checksums are regenerated. Signed or
/// already-packaged directories are left untouched.
fn prepare_local_package(directory: &Path) -> Result<()> {
    let manifest_path = directory.join("eix-plugin.toml");
    let manifest = eix_core::PluginManifest::load(&manifest_path)?;
    if manifest.package.is_some() {
        return Ok(());
    }
    let mut text = std::fs::read_to_string(&manifest_path)
        .with_context(|| format!("cannot read {}", manifest_path.display()))?;
    if !text.trim_end().ends_with("[package]") {
        text.push_str("\n[package]\n");
    }
    std::fs::write(&manifest_path, text)
        .with_context(|| format!("cannot write {}", manifest_path.display()))?;
    let entries = eix_core::pack_plugin(directory)
        .with_context(|| format!("cannot pack {}", directory.display()))?;
    println!(
        "packed {} file(s) for the unsigned install (add a signature for distribution)",
        entries.len()
    );
    Ok(())
}

/// Starter server plugin written by `eix plugin new`. It implements the
/// minimum handshake plus one tool so `eix plugin test` succeeds immediately.
fn python_plugin_template(name: &str) -> String {
    PYTHON_PLUGIN_TEMPLATE.replace("__PLUGIN_NAME__", name)
}

const PYTHON_PLUGIN_TEMPLATE: &str = r#"#!/usr/bin/env python3
"""Minimal eix server plugin (plugin API v1).

Wire format: JSON-RPC 2.0, one object per line on stdin/stdout. Responses must
carry the request ``id``; notifications such as ``shutdown`` have no id.
"""

import json
import sys

NAME = "__PLUGIN_NAME__"
API_VERSION = 1

TOOLS = [
    {
        "name": "hello",
        "description": "Return a greeting.",
        "input_schema": {
            "type": "object",
            "properties": {"name": {"type": "string"}},
        },
    }
]


def send(value):
    sys.stdout.write(json.dumps(value, separators=(",", ":")) + "\n")
    sys.stdout.flush()


def reply(request_id, result=None, error=None):
    message = {"jsonrpc": "2.0", "id": request_id}
    if error is not None:
        message["error"] = error
    else:
        message["result"] = result if result is not None else {}
    send(message)


def handle(request):
    method = request.get("method")
    request_id = request.get("id")
    if method == "initialize":
        reply(
            request_id,
            {
                "name": NAME,
                "version": "0.1.0",
                "api_version": API_VERSION,
                "features": [],
                "tools": TOOLS,
            },
        )
    elif method == "tools/call":
        arguments = (request.get("params") or {}).get("arguments") or {}
        who = arguments.get("name") or "world"
        reply(
            request_id,
            {"ok": True, "content": [{"type": "text", "text": f"hello, {who}"}]},
        )
    elif method in ("shutdown", "exit"):
        sys.exit(0)
    elif request_id is not None:
        reply(request_id, error={"code": -32601, "message": f"unknown method {method}"})


def main():
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        try:
            request = json.loads(line)
        except json.JSONDecodeError:
            continue
        handle(request)


if __name__ == "__main__":
    main()
"#;

async fn mcp_command(cli: &Cli, cmd: McpCmd) -> Result<()> {
    let store = eix_core::oauth::Store::new(cli.data_dir.join("oauth").join("mcp"));
    match cmd {
        McpCmd::Auth { server, no_browser } => {
            let config = Config::load(cli.config_path.as_deref())?;
            let spec = config.mcp.servers.get(&server).with_context(|| {
                format!("mcp server {server:?} is not configured under mcp.servers")
            })?;
            if !spec.is_remote() {
                bail!(
                    "mcp server {server:?} uses stdio; OAuth applies to remote servers with `url`"
                );
            }
            let token = store
                .authorize(&server, spec, eix_core::oauth::AuthOptions { no_browser })
                .await?;
            println!(
                "authorized {server}; token saved to {}",
                store.token_path(&server).display()
            );
            if token.refresh_token.is_none() {
                println!(
                    "note: no refresh token was issued; rerun `eix mcp auth {server}` when it expires"
                );
            }
            reload_mcp(cli).await;
            Ok(())
        }
        McpCmd::Logout { server } => {
            store.remove(&server)?;
            println!("removed the stored OAuth token for {server}");
            reload_mcp(cli).await;
            Ok(())
        }
    }
}

/// Store an API key or run OAuth for one provider, and inspect credentials.
/// The daemon reads the credential files on demand, so no reload is required.
async fn auth_command(cli: &Cli, cmd: AuthCmd) -> Result<()> {
    let store = eix_core::auth::Store::under_data_dir(&cli.data_dir);
    let config = Config::load(cli.config_path.as_deref())?;
    match cmd {
        AuthCmd::Login {
            provider,
            api_key,
            stdin,
            no_browser,
        } => {
            let spec = config.providers.get(&provider).with_context(|| {
                format!("provider {provider:?} is not configured under [providers]")
            })?;
            let key = match api_key {
                Some(key) => Some(key),
                None if stdin || !io::stdin().is_terminal() => Some(read_stdin_secret()?),
                None if spec.oauth.is_some() => None,
                None => Some(prompt_secret(&format!("API key for {provider}: "))?),
            };
            if let Some(key) = key {
                store.save_api_key(&provider, &key)?;
                println!(
                    "saved the API key for {provider} to {}",
                    store.token_path(&provider).display()
                );
                return Ok(());
            }
            let oauth = spec.oauth.as_ref().with_context(|| {
                format!(
                    "provider {provider:?} has no [providers.{provider}.oauth] block; \
                     pass --api-key or --stdin"
                )
            })?;
            let credential = store.authorize_oauth(&provider, oauth, no_browser).await?;
            println!(
                "authorized {provider} ({}); saved to {}",
                credential.summary(),
                store.token_path(&provider).display()
            );
            if credential.refresh_token.is_none() {
                println!(
                    "note: no refresh token was issued; run `eix auth login {provider}` again \
                     when it expires"
                );
            }
            Ok(())
        }
        AuthCmd::List { json } => {
            let mut rows = Vec::new();
            for (key, spec) in &config.providers {
                let (authenticated, source) = credential_source(&store, key, spec);
                rows.push(json!({
                    "provider": key,
                    "name": spec.name.as_deref().unwrap_or(key),
                    "kind": spec.kind().label(),
                    "model": spec.model.clone(),
                    "default": spec.default,
                    "authenticated": authenticated,
                    "source": source,
                }));
            }
            if json {
                println!("{}", serde_json::to_string_pretty(&rows)?);
                return Ok(());
            }
            println!(
                "{:<16} {:<10} {:<9} {:<28} AUTH",
                "PROVIDER", "KIND", "DEFAULT", "MODEL"
            );
            for row in &rows {
                println!(
                    "{:<16} {:<10} {:<9} {:<28} {}",
                    row["provider"].as_str().unwrap_or_default(),
                    row["kind"].as_str().unwrap_or_default(),
                    if row["default"].as_bool().unwrap_or(false) {
                        "yes"
                    } else {
                        "-"
                    },
                    truncate(row["model"].as_str().unwrap_or_default(), 28),
                    row["source"].as_str().unwrap_or_default(),
                );
            }
            Ok(())
        }
        AuthCmd::Logout { provider } => {
            if store.remove(&provider)? {
                println!("removed the stored credential for {provider}");
            } else {
                println!("no stored credential for {provider}");
            }
            Ok(())
        }
    }
}

/// Same precedence as the daemon: inline key, environment, then the store.
fn credential_source(
    store: &eix_core::auth::Store,
    key: &str,
    spec: &eix_core::ProviderConfig,
) -> (bool, String) {
    if spec
        .api_key
        .as_deref()
        .is_some_and(|key| !key.trim().is_empty())
    {
        return (true, "config".to_string());
    }
    if !spec.api_key_env.trim().is_empty()
        && std::env::var(spec.api_key_env.trim())
            .ok()
            .is_some_and(|value| !value.trim().is_empty())
    {
        return (true, format!("env:{}", spec.api_key_env.trim()));
    }
    match store.load(key) {
        Ok(Some(credential)) if credential.available() => (
            true,
            match credential.kind {
                eix_core::auth::CredentialKind::ApiKey => "store:api-key",
                eix_core::auth::CredentialKind::OAuth => "store:oauth",
            }
            .to_string(),
        ),
        Ok(Some(credential)) => (false, format!("store:{} (unusable)", credential.summary())),
        Ok(None) => (false, "missing".to_string()),
        Err(err) => (false, format!("store error: {err}")),
    }
}

fn read_stdin_secret() -> Result<String> {
    let mut text = String::new();
    io::stdin()
        .read_to_string(&mut text)
        .context("cannot read the credential from stdin")?;
    let text = text.trim().to_string();
    if text.is_empty() {
        bail!("no credential was provided on stdin");
    }
    Ok(text)
}

fn prompt_secret(prompt: &str) -> Result<String> {
    print!("{prompt}");
    io::stdout().flush().ok();
    let read = read_secret_line();
    println!();
    let line = read.context("cannot read the credential")?;
    let line = line.trim().to_string();
    if line.is_empty() {
        bail!("no credential was provided");
    }
    Ok(line)
}

/// Read one line with echo off, restoring the terminal on every exit path.
///
/// Raw mode (cross-platform, via crossterm) is what hides the keystrokes; the
/// line still ends on Enter, so the credential is read exactly as before.
fn read_secret_line() -> io::Result<String> {
    // Raw mode hides the keystrokes, but it also turns off the kernel's line
    // editing, so Backspace and the line terminator are handled here to keep
    // the prompt usable exactly as it was with echo merely disabled.
    let mut guard = EchoGuard::disable();
    let mut line: Vec<u8> = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        if io::stdin().read(&mut byte)? == 0 {
            break;
        }
        match byte[0] {
            b'\n' | b'\r' => break,
            // Ctrl-C ends the prompt without echoing a control character.
            3 => break,
            0x7f | 0x08 => {
                line.pop();
            }
            // Other control bytes are terminal noise, not credential text.
            b if b < 0x20 => {}
            b => line.push(b),
        }
    }
    guard.restore();
    Ok(String::from_utf8_lossy(&line).into_owned())
}

/// Restore terminal echo when `eix auth login` reads an API key interactively.
struct EchoGuard {
    restore: RestoreOnce,
}

impl EchoGuard {
    fn disable() -> Self {
        let enabled = crossterm::terminal::enable_raw_mode().is_ok();
        Self {
            restore: RestoreOnce::new(enabled),
        }
    }

    fn restore(&mut self) {
        self.restore
            .run(|| drop(crossterm::terminal::disable_raw_mode()));
    }
}

impl Drop for EchoGuard {
    fn drop(&mut self) {
        self.restore();
    }
}

/// Run one restore action at most once, so `Drop` and an explicit restore
/// cannot both write the terminal.
struct RestoreOnce {
    pending: bool,
}

impl RestoreOnce {
    fn new(pending: bool) -> Self {
        Self { pending }
    }

    fn run(&mut self, restore: impl FnOnce()) {
        if self.pending {
            self.pending = false;
            restore();
        }
    }
}

/// Inspect or switch the daemon's runtime default model. Switching does not
/// persist to config; sessions with a pinned model keep their choice.
async fn model_command(cli: &Cli, cmd: ModelCmd) -> Result<()> {
    let mut client = cli.connect().await?;
    match cmd {
        ModelCmd::Show { json, all, refresh } => {
            let value = client
                .request("model.list", json!({ "refresh": refresh }))
                .await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&value)?);
                return Ok(());
            }
            let result: eix_core::ModelListResult = serde_json::from_value(value)?;
            println!("default  {}", result.default_model);
            if result.stale {
                println!("catalog  stale (refreshing in the background; rerun with --refresh)");
            }
            for warning in &result.warnings {
                println!("warning  {warning}");
            }
            if !result.providers.is_empty() {
                println!();
                println!("{:<16} {:<10} AUTH", "PROVIDER", "KIND");
                for provider in &result.providers {
                    // `source` already says whether a credential exists
                    // (`missing`, `store:api-key`, `config`, `env:NAME`), so
                    // prefixing it with "missing · " would print it twice.
                    println!(
                        "{:<16} {:<10} {}",
                        provider.key, provider.kind, provider.source,
                    );
                }
            }
            if all {
                println!();
                println!("{:<44} {:<16} CONTEXT", "MODEL", "PROVIDER");
                for model in &result.models {
                    println!(
                        "{:<44} {:<16} {}",
                        truncate(&model.id, 44),
                        truncate(&model.provider, 16),
                        model
                            .context_tokens
                            .map(|tokens| tokens.to_string())
                            .unwrap_or_else(|| "-".to_string()),
                    );
                }
            }
            Ok(())
        }
        ModelCmd::Use { model } => {
            let value = client
                .request("model.use", json!({ "model": model }))
                .await?;
            let result: eix_core::ModelUseResult = serde_json::from_value(value)?;
            println!("default model: {}", result.model);
            Ok(())
        }
    }
}

/// Add, list or remove a provider without hand-editing TOML.
///
/// Adding a provider is the one step that used to require reading the docs:
/// `eix auth login` refuses a provider that is not already in `[providers]`.
/// A preset supplies the endpoint, protocol and a suggested model, so the
/// common case is one command plus the key.
async fn provider_command(cli: &Cli, cmd: ProviderCmd) -> Result<()> {
    let store = eix_core::auth::Store::under_data_dir(&cli.data_dir);
    let config = Config::load(cli.config_path.as_deref())?;
    match cmd {
        ProviderCmd::Presets { json } => {
            let rows: Vec<Value> = eix_core::provider_presets()
                .iter()
                .map(|preset| {
                    json!({
                        "key": preset.key,
                        "name": preset.name,
                        "base_url": preset.base_url,
                        "kind": preset.kind,
                        "model": preset.model,
                        "api_key_env": preset.api_key_env,
                    })
                })
                .collect();
            if json {
                println!("{}", serde_json::to_string_pretty(&rows)?);
                return Ok(());
            }
            println!(
                "{:<16} {:<24} {:<9} {:<28} MODEL",
                "KEY", "NAME", "KIND", "BASE URL"
            );
            for preset in eix_core::provider_presets() {
                println!(
                    "{:<16} {:<24} {:<9} {:<28} {}",
                    preset.key,
                    truncate(preset.name, 24),
                    preset.kind,
                    truncate(preset.base_url, 28),
                    preset.model,
                );
            }
            Ok(())
        }
        ProviderCmd::List { json } => {
            let mut rows = Vec::new();
            for (key, spec) in &config.providers {
                let (authenticated, source) = credential_source(&store, key, spec);
                rows.push(json!({
                    "provider": key,
                    "name": spec.name.as_deref().unwrap_or(key),
                    "kind": spec.kind().label(),
                    "base_url": spec.base_url,
                    "model": spec.model,
                    "default": spec.default,
                    "authenticated": authenticated,
                    "source": source,
                }));
            }
            if json {
                println!("{}", serde_json::to_string_pretty(&rows)?);
                return Ok(());
            }
            println!(
                "{:<16} {:<9} {:<8} {:<30} AUTH",
                "PROVIDER", "KIND", "DEFAULT", "BASE URL"
            );
            for row in &rows {
                // Same as `model show`: the source label is the answer, and a
                // second "missing" prefix only repeats it.
                println!(
                    "{:<16} {:<9} {:<8} {:<30} {}",
                    row["provider"].as_str().unwrap_or_default(),
                    row["kind"].as_str().unwrap_or_default(),
                    if row["default"].as_bool().unwrap_or(false) {
                        "yes"
                    } else {
                        "-"
                    },
                    truncate(row["base_url"].as_str().unwrap_or_default(), 30),
                    row["source"].as_str().unwrap_or_default(),
                );
            }
            Ok(())
        }
        ProviderCmd::Remove { name } => {
            let path = config.remove_provider(&name)?;
            println!("removed providers.{name} from {}", path.display());
            if store.load(&name)?.is_some() {
                println!(
                    "note: the stored credential is kept; run `eix auth logout {name}` to drop it"
                );
            }
            Ok(())
        }
        ProviderCmd::Add {
            name,
            preset,
            base_url,
            model,
            kind,
            api_key,
            stdin,
            default,
        } => {
            // A preset fills every field the user did not pass explicitly.
            let preset = match preset.as_deref() {
                Some(name) => Some(eix_core::provider_preset(name).with_context(|| {
                    let known: Vec<&str> = eix_core::provider_presets()
                        .iter()
                        .map(|preset| preset.key)
                        .collect();
                    format!("unknown preset {name:?} (available: {})", known.join(", "))
                })?),
                // `eix provider add anthropic` uses the positional name as a
                // preset too, so the short form keeps working.
                None => name.as_deref().and_then(eix_core::provider_preset),
            };
            let key = name
                .clone()
                .or_else(|| preset.map(|preset| preset.key.to_string()))
                .or_else(|| base_url.as_deref().map(slug_from_url))
                .context(
                    "usage: eix provider add <name> [--preset P] [--base-url URL] [--model M]",
                )?;
            if config.providers.contains_key(&key) && !default {
                // Re-running `add` is how a user edits an endpoint, so this is
                // not an error; only say so instead of silently overwriting.
                println!("updating the existing provider {key:?}");
            }
            let base_url = base_url
                .or_else(|| preset.map(|preset| preset.base_url.to_string()))
                .with_context(|| {
                    format!("providers.{key}.base_url is required (no preset supplies one)")
                })?;
            if !(base_url.starts_with("http://") || base_url.starts_with("https://")) {
                bail!("--base-url must start with http:// or https:// (got {base_url:?})");
            }
            let kind = match kind.as_deref() {
                Some(label) => Some(parse_provider_kind(label)?),
                None => preset
                    .map(|preset| parse_provider_kind(preset.kind))
                    .transpose()?,
            };
            let mut provider = config.providers.get(&key).cloned().unwrap_or_default();
            provider.base_url = base_url;
            if let Some(model) = model {
                provider.model = model;
            } else if provider.model.trim().is_empty() {
                if let Some(preset) = preset {
                    provider.model = preset.model.to_string();
                }
            }
            if provider.name.is_none() {
                provider.name =
                    Some(preset.map_or_else(|| key.clone(), |preset| preset.name.to_string()));
            }
            if let Some(kind) = kind {
                provider.kind = Some(kind);
            }
            if provider.api_key_env.trim().is_empty() {
                if let Some(preset) = preset {
                    provider.api_key_env = preset.api_key_env.to_string();
                }
            }
            let path = config.write_provider(&key, &provider)?;
            println!("wrote providers.{key} to {}", path.display());
            if default {
                let path = config.set_default_provider(&key)?;
                println!("providers.{key} is now the default ({})", path.display());
            }

            // Store the key when it was supplied, so `eix provider add` is the
            // whole setup instead of a second `eix auth login` step.
            let key_value = match api_key {
                Some(key) => Some(key),
                None if stdin => Some(read_stdin_secret()?),
                None if io::stdin().is_terminal() && !provider.api_key_env.is_empty() => {
                    let prompt = format!("API key for {key} (empty to skip): ");
                    match prompt_secret(&prompt) {
                        Ok(value) if !value.is_empty() => Some(value),
                        _ => None,
                    }
                }
                None => None,
            };
            if let Some(value) = key_value {
                store.save_api_key(&key, &value)?;
                println!(
                    "saved the API key for {key} to {}",
                    store.token_path(&key).display()
                );
            } else if provider.api_key_env.trim().is_empty() {
                println!(
                    "no credential needed; set api_key_env or run `eix auth login {key}` later"
                );
            } else {
                println!(
                    "no key stored; run `eix auth login {key}` or set ${}",
                    provider.api_key_env.trim()
                );
            }
            Ok(())
        }
    }
}

/// Provider table key derived from an endpoint: the host's first label.
fn slug_from_url(base_url: &str) -> String {
    let host = base_url
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(base_url)
        .split('/')
        .next()
        .unwrap_or(base_url);
    let slug: String = host
        .chars()
        .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '-' })
        .collect();
    let slug = slug.trim_matches('-').replace("--", "-");
    if slug.is_empty() {
        "custom".to_string()
    } else {
        slug
    }
}

fn parse_provider_kind(label: &str) -> Result<eix_core::ProviderKind> {
    match label.trim().to_ascii_lowercase().as_str() {
        "openai" | "openai-compatible" | "compatible" => Ok(eix_core::ProviderKind::OpenAi),
        "anthropic" | "claude" => Ok(eix_core::ProviderKind::Anthropic),
        "gemini" | "google" => Ok(eix_core::ProviderKind::Gemini),
        "deepseek" | "deepseek-messages" => Ok(eix_core::ProviderKind::DeepSeek),
        other => bail!("unknown provider kind {other:?} (openai, anthropic, gemini, deepseek)"),
    }
}

/// Ask an already-running daemon to reconnect MCP servers. Auth works without
/// a daemon, so a missing daemon is not an error.
async fn reload_mcp(cli: &Cli) {
    if let Ok(mut client) = Client::connect(&cli.endpoint).await {
        let _ = client.request("mcp.reload", json!({})).await;
    }
}

fn remote_token_path(data_dir: &Path) -> PathBuf {
    data_dir.join("remote-token")
}

fn read_remote_token(data_dir: &Path) -> Option<String> {
    std::fs::read_to_string(remote_token_path(data_dir))
        .ok()
        .map(|token| token.trim().to_string())
        .filter(|token| !token.is_empty())
}

fn write_remote_token(data_dir: &Path, token: &str) -> Result<()> {
    std::fs::create_dir_all(data_dir)
        .with_context(|| format!("cannot create data dir {}", data_dir.display()))?;
    let path = remote_token_path(data_dir);
    std::fs::write(&path, token).with_context(|| format!("cannot write {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).ok();
    }
    Ok(())
}

/// Redeem a one-time pairing code over HTTP and keep the token for later
/// `--tcp` connections. `forget` removes it without touching the daemon.
async fn client_command(cli: &Cli, cmd: ClientCmd) -> Result<()> {
    match cmd {
        ClientCmd::Claim { code, server, name } => {
            let server = server
                .or_else(|| match &cli.endpoint {
                    Endpoint::Tcp { addr, .. } => Some(format!("http://{addr}")),
                    Endpoint::Unix(_) => None,
                    // A local named pipe is not reachable from a one-shot claim
                    // either; the caller has to name an HTTP server.
                    #[cfg(windows)]
                    Endpoint::Pipe(_) => None,
                })
                .context("eix client claim needs --server http://host:port (or --tcp)")?;
            let server = if server.contains("://") {
                server
            } else {
                format!("http://{server}")
            };
            let url = format!("{}/pair", server.trim_end_matches('/'));
            let label = name.unwrap_or_else(|| "paired client".to_string());
            let response = reqwest::Client::new()
                .post(&url)
                .json(&json!({ "code": code, "name": label }))
                .send()
                .await
                .with_context(|| format!("cannot reach {url}"))?;
            let status = response.status();
            let body: Value = response.json().await.unwrap_or_else(|_| json!({}));
            if !status.is_success() {
                bail!("pairing failed (HTTP {status}): {body}");
            }
            let token = body
                .get("token")
                .and_then(Value::as_str)
                .context("pairing response did not include a token")?;
            write_remote_token(&cli.data_dir, token)?;
            let client = body
                .get("client")
                .and_then(|client| client.get("id"))
                .and_then(Value::as_str)
                .unwrap_or("client");
            println!(
                "paired {client} · token stored in {} · reconnect with --tcp {}",
                remote_token_path(&cli.data_dir).display(),
                server
                    .trim_start_matches("http://")
                    .trim_start_matches("https://")
            );
            Ok(())
        }
        ClientCmd::Forget => {
            let path = remote_token_path(&cli.data_dir);
            match std::fs::remove_file(&path) {
                Ok(()) => println!("removed {}", path.display()),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    println!("no stored remote token")
                }
                Err(err) => bail!("cannot remove {}: {err}", path.display()),
            }
            Ok(())
        }
    }
}

/// Create, list and revoke paired remote clients. Pairing codes are minted by
/// the local daemon and redeemed over HTTP (or another transport) for a durable
/// token; only the token's hash is stored.
async fn pair_command(cli: &Cli, cmd: PairCmd) -> Result<()> {
    let mut client = cli.connect().await?;
    match cmd {
        PairCmd::Create { name } => {
            let params = match name {
                Some(name) => json!({ "name": name }),
                None => json!({}),
            };
            let result = client.request("pair.create", params).await?;
            let code = result["code"].as_str().unwrap_or_default();
            let expires_at = result["expires_at"].as_i64().unwrap_or_default();
            let expires = chrono::DateTime::from_timestamp_millis(expires_at)
                .map(|dt| {
                    dt.with_timezone(&chrono::Local)
                        .format("%Y-%m-%d %H:%M:%S")
                        .to_string()
                })
                .unwrap_or_else(|| expires_at.to_string());
            println!("pairing code: {code}");
            println!("expires: {expires} (5 minutes, single use)");
            match result["http"].as_str() {
                Some(url) => println!(
                    "redeem:\n  curl -s {url} -H 'content-type: application/json' \\\n    -d '{{\"code\":\"{code}\"}}'"
                ),
                None => println!(
                    "enable `server.http` to redeem this code over HTTP; the code can also be \
                     submitted to POST /pair on any HTTP listener"
                ),
            }
            Ok(())
        }
        PairCmd::List { json } => {
            let result = client.request("pair.list", json!({})).await?;
            let clients = result["clients"].as_array().cloned().unwrap_or_default();
            if json {
                println!("{}", serde_json::to_string_pretty(&clients)?);
                return Ok(());
            }
            if clients.is_empty() {
                println!("no paired clients");
                return Ok(());
            }
            println!(
                "{:<16} {:<24} {:<11} {:<11} STATUS",
                "ID", "NAME", "CREATED", "LAST USED"
            );
            for entry in clients {
                let last_used = entry["last_used_at"]
                    .as_i64()
                    .map(format_ts)
                    .unwrap_or_else(|| "-".to_string());
                println!(
                    "{:<16} {:<24} {:<11} {:<11} {}",
                    entry["id"].as_str().unwrap_or_default(),
                    truncate(entry["name"].as_str().unwrap_or_default(), 24),
                    format_ts(entry["created_at"].as_i64().unwrap_or_default()),
                    last_used,
                    if entry["revoked"].as_bool().unwrap_or(false) {
                        "revoked"
                    } else {
                        "active"
                    },
                );
            }
            Ok(())
        }
        PairCmd::Revoke { id } => {
            let result = client.request("pair.revoke", json!({ "id": id })).await?;
            if result["revoked"].as_bool().unwrap_or(false) {
                println!("revoked {id}");
            } else {
                bail!("no active paired client with id {id}");
            }
            Ok(())
        }
    }
}

async fn daemon(cli: &Cli) -> Result<()> {
    let mut client = cli.connect().await?;
    let hello: HelloResult = serde_json::from_value(client.request("hello", Value::Null).await?)?;
    println!(
        "eixd {} pid {} on {}",
        hello.version,
        hello.pid,
        cli.socket.display()
    );
    println!("model {} via {}", hello.model, hello.base_url);
    println!("{} session(s)", hello.sessions);
    Ok(())
}

fn probe_writable_dir(dir: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|err| format!("cannot create: {err}"))?;
    let path = dir.join(format!(".eix-doctor-{}", std::process::id()));
    std::fs::write(&path, b"ok").map_err(|err| format!("cannot write: {err}"))?;
    std::fs::remove_file(&path).map_err(|err| format!("cannot remove probe file: {err}"))?;
    Ok(())
}

async fn doctor(cli: &Cli, json: bool) -> Result<()> {
    let mut lines: Vec<String> = Vec::new();
    let mut report = serde_json::Map::new();
    lines.push(format!("socket   {}", cli.socket.display()));
    lines.push(format!("data     {}", cli.data_dir.display()));
    report.insert("socket".into(), json!(cli.socket.display().to_string()));
    report.insert("data_dir".into(), json!(cli.data_dir.display().to_string()));
    let config_path = cli
        .config_path
        .clone()
        .unwrap_or_else(core_config::default_config_path);
    report.insert(
        "config_path".into(),
        json!(config_path.display().to_string()),
    );
    report.insert("config_exists".into(), json!(config_path.exists()));
    lines.push(format!(
        "config   {}{}",
        config_path.display(),
        if config_path.exists() {
            ""
        } else {
            " (missing, defaults)"
        }
    ));
    if let Ok(exe) = std::env::current_exe() {
        let eixd = exe.with_file_name("eixd");
        report.insert("eixd_path".into(), json!(eixd.display().to_string()));
        report.insert("eixd_exists".into(), json!(eixd.exists()));
        lines.push(format!(
            "eixd     {}{}",
            eixd.display(),
            if eixd.exists() {
                ""
            } else {
                " (missing; run `cargo build`)"
            }
        ));
    }

    // Probes that would otherwise surface mid-turn: can the state directory
    // be written, and does a real sandboxed command start?
    let data_probe = probe_writable_dir(&cli.data_dir);
    lines.push(match &data_probe {
        Ok(()) => format!("data ok  {}", cli.data_dir.display()),
        Err(err) => format!("data bad {}: {err}", cli.data_dir.display()),
    });
    report.insert("data_dir_writable".into(), json!(data_probe.is_ok()));
    if let Err(err) = &data_probe {
        report.insert("data_dir_error".into(), json!(err));
    }
    let sandbox_probe = if core_sandbox::bwrap_available() {
        std::env::current_dir()
            .map_err(|err| err.to_string())
            .and_then(|cwd| core_sandbox::probe(&cwd))
    } else {
        Err(core_sandbox::unavailable_reason().to_string())
    };
    lines.push(match &sandbox_probe {
        Ok(()) => "sandbox  probe ok".to_string(),
        Err(err) => format!("sandbox  probe unavailable: {err}"),
    });
    report.insert("sandbox_probe_ok".into(), json!(sandbox_probe.is_ok()));
    if let Err(err) = &sandbox_probe {
        report.insert("sandbox_probe_error".into(), json!(err));
    }

    let config = Config::load_relaxed(cli.config_path.as_deref());

    // Ask the daemon first: its model and endpoint are what sessions actually
    // use. A missing daemon is a diagnostic, not a reason to fail the command.
    // Connect without the handshake note: doctor prints its own verdicts, and
    // a second copy of the mismatch would break the one-conclusion-per-line
    // report.
    let hello = match eix_tui::client::ensure_daemon_with_overrides(
        &cli.endpoint,
        &cli.data_dir,
        cli.config_path.as_deref(),
        &cli.overrides,
    )
    .await
    {
        Ok(mut client) => match client.request("hello", Value::Null).await {
            Ok(value) => match serde_json::from_value::<HelloResult>(value) {
                Ok(hello) => Some(hello),
                Err(err) => {
                    lines.push(format!("warning  cannot decode daemon hello: {err}"));
                    None
                }
            },
            Err(err) => {
                lines.push(format!("warning  daemon request failed: {err:#}"));
                None
            }
        },
        Err(err) => {
            lines.push("daemon   unreachable".to_string());
            lines.push(format!("warning  cannot start or reach eixd: {err:#}"));
            None
        }
    };

    report.insert(
        "daemon".into(),
        match &hello {
            Some(hello) => json!({
                "reachable": true,
                "version": hello.version,
                "pid": hello.pid,
                "protocol": hello.protocol,
                "sessions": hello.sessions,
                "model": hello.model,
                "base_url": hello.base_url,
            }),
            None => json!({ "reachable": false }),
        },
    );

    match &config {
        Ok((config, warnings)) => {
            // Settings that named something absent fell back to a default;
            // say which ones so the typo is easy to find.
            for warning in warnings {
                lines.push(format!("warning  {warning}"));
            }
            lines.push(format!(
                "model    {}",
                hello
                    .as_ref()
                    .map(|hello| hello.model.clone())
                    .unwrap_or_else(|| config.default_model().to_string())
            ));
            lines.push(format!(
                "api      {}",
                hello
                    .as_ref()
                    .map(|hello| hello.base_url.clone())
                    .unwrap_or_else(|| config.chat_endpoint())
            ));
            lines.push(format!(
                "key      {}",
                if config.api_key().is_some() {
                    "present"
                } else {
                    "absent (set EIX_API_KEY or the configured env var)"
                }
            ));
            lines.push(format!(
                "sandbox  {} ({})",
                config.tools.sandbox.as_str(),
                core_sandbox::status()
            ));
            lines.push("input    native (built-in Vim editor)".to_string());
            lines.push(format!(
                "snapshot {}",
                if config.tools.snapshots {
                    "on (before apply_patch/exec_command)"
                } else {
                    "off"
                }
            ));
            lines.push(format!(
                "rules    {} · network {}",
                config.tools.rules.len(),
                if config.tools.sandbox_network {
                    "allowed"
                } else {
                    "blocked"
                }
            ));
            lines.push("classify auto in auto mode · session model".to_string());
            let mut compat = Vec::new();
            if config.compations.claude_code {
                compat.push("claude");
            }
            if config.compations.opencode {
                compat.push("opencode");
            }
            if config.compations.codex_cli {
                compat.push("codex");
            }
            if config.compations.gemini_cli {
                compat.push("gemini");
            }
            if config.compations.pi {
                compat.push("pi");
            }
            lines.push(format!(
                "compations {}",
                if compat.is_empty() {
                    "off (native .eix only)".to_string()
                } else {
                    compat.join(", ")
                }
            ));
            let agents = std::env::current_dir()
                .ok()
                .map(|cwd| cwd.join("AGENTS.md"))
                .is_some_and(|path| path.exists());
            let model = hello
                .as_ref()
                .map(|hello| hello.model.clone())
                .unwrap_or_else(|| config.default_model().to_string());
            let route = config.route(&model);
            let budget = config.context.effective_budget_tokens(
                route.context_tokens,
                config.provider_runtime.max_output_tokens as usize,
            );
            lines.push(format!(
                "context  {} tokens{} · AGENTS.md {} · workspace summary {}",
                budget,
                if config.context.budget_tokens == 0 {
                    " (auto)"
                } else {
                    ""
                },
                if agents { "found" } else { "missing" },
                if config.context.workspace_summary {
                    "on"
                } else {
                    "off"
                }
            ));
            report.insert(
                "config".into(),
                json!({
                    "loaded": true,
                    "warnings": warnings,
                    "security_warnings": config.security_warnings,
                    "model": model,
                    "api": config.chat_endpoint(),
                    "api_key_present": config.api_key().is_some(),
                    "sandbox": {
                        "mode": config.tools.sandbox.as_str(),
                        "bwrap_available": core_sandbox::bwrap_available(),
                        "status": core_sandbox::status(),
                        "network": config.tools.sandbox_network,
                        "protected_paths": config.tools.sandbox_protected_paths,
                    },
                    "snapshots": config.tools.snapshots,
                    "auto_apply_workspace_edits": config.tools.auto_apply_workspace_edits,
                    "rules": config.tools.rules.len(),
                    "context_budget": budget,
                    "agents_md": agents,
                    "workspace_summary": config.context.workspace_summary,
                }),
            );
            for warning in &config.security_warnings {
                lines.push(format!("warning  {warning}"));
            }
        }
        Err(err) => {
            report.insert(
                "config".into(),
                json!({ "loaded": false, "error": format!("{err:#}") }),
            );
            lines.push(format!("warning  cannot load config: {err:#}"));
        }
    }

    // Drift checks: one `ok`/`warn`/`fail` conclusion each. They answer the
    // questions a stale client/daemon pair raises (which binary runs, which
    // protocol, did the daemon ever see the current config) before the longer
    // config report below.
    let loaded = match &config {
        Ok((config, _)) => Some(config.clone()),
        Err(_) => None,
    };
    let config_for_checks = loaded.unwrap_or_default();
    let disk_daemon = std::env::current_exe()
        .ok()
        .map(|exe| exe.with_file_name("eixd"))
        .filter(|path| path.exists())
        .or_else(|| {
            hello
                .as_ref()
                .map(|hello| PathBuf::from(&hello.exe))
                .filter(|path| path.exists())
        });
    let mut facts = eix_core::doctor::facts_from_config(
        &config_for_checks,
        &config_path,
        &cli.data_dir,
        eix_core::build_version!().to_string(),
        eix_core::PROTOCOL_VERSION,
    );
    facts.socket = cli.socket.display().to_string();
    facts.hello = hello.clone();
    if let Some(path) = disk_daemon {
        facts.disk_daemon_path = path.display().to_string();
        facts.disk_daemon_sha = eix_core::doctor::sha256_file(&path);
    }
    let checks = eix_core::doctor::checks(&facts);
    for check in &checks {
        lines.push(check.line());
        // A check with sizes prints them as `label value` rows so the TUI groups
        // them under `storage` and a script can grep one line per tree.
        lines.extend(check.detail_lines());
    }
    report.insert(
        "checks".into(),
        json!(checks
            .iter()
            .map(|check| json!({
                "level": check.level.as_str(),
                "label": check.label,
                "message": check.message,
                "details": check.details,
            }))
            .collect::<Vec<_>>()),
    );

    if let Some(hello) = hello {
        lines.push(format!(
            "daemon   eixd {} pid {} protocol {}",
            hello.version, hello.pid, hello.protocol
        ));
        lines.push(format!("sessions {}", hello.sessions));
    }

    if json {
        report.insert(
            "warnings".into(),
            json!(lines
                .iter()
                .filter_map(|line| line.strip_prefix("warning  "))
                .collect::<Vec<_>>()),
        );
        println!("{}", serde_json::to_string_pretty(&Value::Object(report))?);
        // The JSON is the report; the exit code is the verdict.
        if eix_core::doctor::exit_code(&checks) != 0 {
            return Err(anyhow::Error::from(eix_tui::exec::ExecExit {
                code: 1,
                message: format!("{} check(s) need attention", attention(&checks)),
            }));
        }
        return Ok(());
    }
    let colors = io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none();
    print!("{}", tui::doctor::DoctorReport::parse(&lines).ansi(colors));
    let exit = eix_core::doctor::exit_code(&checks);
    // A green report must exit 0 so `eix doctor && ...` stays meaningful.
    if exit != 0 {
        return Err(anyhow::Error::from(eix_tui::exec::ExecExit {
            code: exit,
            message: format!("{} check(s) need attention", attention(&checks)),
        }));
    }
    Ok(())
}

/// How many checks are not `ok`. Warnings count: a stale config means the
/// daemon is enforcing a policy the user already changed.
fn attention(checks: &[eix_core::doctor::Check]) -> usize {
    checks
        .iter()
        .filter(|check| check.level != eix_core::doctor::Level::Ok)
        .count()
}

/// Report the effective sandbox policy without starting the daemon. This is
/// the same local config surface `doctor` reads, so it is safe in CI and works
/// before the first daemon start.
async fn sandbox_check(cli: &Cli, json: bool) -> Result<()> {
    let config = match Config::load_relaxed(cli.config_path.as_deref()) {
        Ok((config, _)) => config,
        Err(err) => bail!("cannot load config: {err:#}"),
    };
    let available = core_sandbox::bwrap_available();
    let mode = config.tools.sandbox;
    let enabled = match mode {
        eix_core::SandboxMode::Off => false,
        eix_core::SandboxMode::Auto | eix_core::SandboxMode::Required => available,
    };
    // `bwrap_available()` is only a binary check; actually start the jail so
    // a disabled user namespace or a bad mount shows up here, not mid-turn.
    let probe = if available {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        core_sandbox::probe(&cwd)
    } else {
        Err(core_sandbox::unavailable_reason().to_string())
    };
    let ok = probe.is_ok() && (mode != eix_core::SandboxMode::Required || available);
    let report = json!({
        "ok": ok,
        "platform": std::env::consts::OS,
        "mode": mode.as_str(),
        "bwrap_available": available,
        "status": core_sandbox::status(),
        "enabled": enabled,
        "probe_ok": probe.is_ok(),
        "probe_error": match &probe { Ok(()) => Value::Null, Err(err) => json!(err) },
        "unavailable_reason": if available { Value::Null } else { json!(core_sandbox::unavailable_reason()) },
        "network": config.tools.sandbox_network,
        "read_paths": config.tools.sandbox_read_paths,
        "writable_roots": config.tools.sandbox_writable_roots,
        "protected_paths": config.tools.sandbox_protected_paths,
        "env_deny": config.tools.env_deny,
        "home": core_sandbox::home_dir().map(|path| path.display().to_string()),
        "spill_dir": eix_core::config::spill_dir().display().to_string(),
        "cwd": std::env::current_dir().ok().map(|path| path.display().to_string()),
    });
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!("sandbox  {} ({})", mode.as_str(), core_sandbox::status());
        println!(
            "enabled  {}",
            if enabled {
                "yes"
            } else {
                "no (commands run on the host)"
            }
        );
        if !available {
            println!("reason   {}", core_sandbox::unavailable_reason());
        } else {
            match &probe {
                Ok(()) => println!("probe    ok (a command runs inside the jail)"),
                Err(err) => println!("probe    failed: {err}"),
            }
        }
        println!(
            "network  {}",
            if config.tools.sandbox_network {
                "allowed"
            } else {
                "blocked"
            }
        );
        println!(
            "protect  {}",
            if config.tools.sandbox_protected_paths.is_empty() {
                "(none)".to_string()
            } else {
                config.tools.sandbox_protected_paths.join(", ")
            }
        );
        println!("env      remove {} pattern(s)", config.tools.env_deny.len());
    }
    if !ok {
        if let Err(err) = &probe {
            bail!("sandbox probe failed: {err}");
        }
        bail!(
            "tools.sandbox = \"required\" but {}",
            core_sandbox::unavailable_reason()
        );
    }
    Ok(())
}

/// Print a completion script. The command list mirrors `print_help`; flags are
/// intentionally only the global ones, so the script stays correct when a
/// subcommand grows an option.
fn completion(shell: &str) -> Result<()> {
    let commands = [
        "tui",
        "chat",
        "send",
        "ls",
        "new",
        "mode",
        "log",
        "rename",
        "abort",
        "approve",
        "deny",
        "answer",
        "approvals",
        "status",
        "pick",
        "ps",
        "tail",
        "kill",
        "fork",
        "rewind",
        "delete",
        "archive",
        "export",
        "import",
        "timeline",
        "undo",
        "redo",
        "worktree",
        "ready",
        "integrate",
        "mcp",
        "plugin",
        "auth",
        "provider",
        "model",
        "pair",
        "client",
        "acp",
        "exec",
        "sandbox",
        "doctor",
        "completion",
        "daemon",
        "help",
    ];
    let words = commands.join(" ");
    match shell {
        "bash" => println!(
            r#"_eix() {{
    local cur="${{COMP_WORDS[COMP_CWORD]}}"
    COMPREPLY=( $(compgen -W "{words} --socket --data-dir --config --set --tcp --token --json --session --timeout --schema --image --help" -- "$cur") )
}}
complete -F _eix eix"#
        ),
        "zsh" => println!(
            r#"#compdef eix
_eix() {{
    local -a commands
    commands=({words})
    _arguments \
        '--socket[daemon socket]:path:_files' \
        '--data-dir[state directory]:path:_files' \
        '--config[config file]:path:_files' \
        '--set[config override]:key=value:' \
        '--json[json output]' \
        '--session[session id prefix]:id:' \
        '--timeout[exec wall clock limit]:secs:' \
        '--schema[exec output schema]:path:_files' \
        '--image[exec image attachment]:path:_files'
    _describe 'command' commands
}}
_eix "$@""#
        ),
        "fish" => {
            println!("complete -c eix -f -n '__fish_use_subcommand' -a '{words}'");
            println!("complete -c eix -l socket -r -d 'daemon socket'");
            println!("complete -c eix -l data-dir -r -d 'state directory'");
            println!("complete -c eix -l config -r -d 'config file'");
            println!("complete -c eix -l session -r -d 'session id prefix'");
            println!("complete -c eix -l json -d 'json output'");
        }
        _ => bail!("usage: eix completion <bash|zsh|fish>"),
    }
    Ok(())
}

async fn list_sessions(client: &mut Client) -> Result<Vec<Session>> {
    list_sessions_including(client, false).await
}

async fn list_sessions_including(client: &mut Client, archived: bool) -> Result<Vec<Session>> {
    let list: SessionList = serde_json::from_value(
        client
            .request("session.list", json!({ "include_archived": archived }))
            .await?,
    )?;
    Ok(list.sessions)
}

async fn create_session(
    client: &mut Client,
    name: Option<String>,
    cwd: Option<PathBuf>,
    model: Option<String>,
    worktree: Option<bool>,
    mode: Option<String>,
) -> Result<Session> {
    let cwd = match cwd {
        Some(cwd) => cwd,
        None => std::env::current_dir().context("cannot determine current directory")?,
    };
    let result: SessionResult = serde_json::from_value(
        client
            .request(
                "session.create",
                json!({
                    "name": name,
                    "cwd": cwd,
                    "model": model,
                    "worktree": worktree,
                    "mode": mode,
                }),
            )
            .await?,
    )?;
    Ok(result.session)
}

async fn resolve_session(
    client: &mut Client,
    needle: Option<&str>,
    create: bool,
) -> Result<Session> {
    let sessions = list_sessions(client).await?;
    if let Some(needle) = needle {
        let matches: Vec<&Session> = sessions
            .iter()
            .filter(|session| session.id == needle || session.id.starts_with(needle))
            .collect();
        return match matches.as_slice() {
            [session] => Ok((*session).clone()),
            [] => bail!("unknown session {needle:?}"),
            _ => bail!("session id {needle:?} is ambiguous"),
        };
    }
    if let Ok(cwd) = std::env::current_dir() {
        if let Some(session) = session_for_cwd(&sessions, &cwd) {
            return Ok(session.clone());
        }
    }
    if create {
        return create_session(client, None, None, None, None, None).await;
    }
    if let Some(session) = sessions
        .iter()
        .find(|session| !session.is_agent() && !session.is_coordinator())
    {
        return Ok(session.clone());
    }
    bail!("no sessions yet — run `eix new` first")
}

/// Prefer the most recently updated worker session bound to this workspace.
///
/// A coordinator is an ordinary session and can be opened like any other, but
/// it must not be what a bare `eix` starts on: its report loop keeps bumping its
/// `updated_at`, and its turn routes work instead of doing it. Exclude it even
/// when it is the only session here, so the caller creates a fresh session; the
/// user reaches the coordinator explicitly with `/project`.
fn session_for_cwd<'a>(sessions: &'a [Session], cwd: &Path) -> Option<&'a Session> {
    sessions.iter().find(|session| {
        !session.is_agent() && !session.is_coordinator() && session.cwd_matches(cwd)
    })
}

async fn attach_events(client: &mut Client, session_id: &str) -> Result<Vec<Event>> {
    let attach: AttachResult = serde_json::from_value(
        client
            .request("session.attach", json!({"session_id": session_id}))
            .await?,
    )?;
    Ok(attach.events)
}

async fn submit_prompt(
    client: &mut Client,
    session_id: &str,
    text: &str,
    images: &[String],
) -> Result<SubmitResult> {
    Ok(serde_json::from_value(
        client
            .request(
                "prompt.submit",
                json!({"session_id": session_id, "text": text, "images": images}),
            )
            .await?,
    )?)
}

#[derive(Deserialize)]
struct DeltaParams {
    session_id: String,
    turn_id: String,
    delta: String,
}

#[derive(Deserialize)]
struct TurnCompleted {
    session_id: String,
    turn_id: String,
    #[serde(default)]
    cancelled: bool,
    #[serde(default)]
    error: Option<String>,
}

struct TurnOutcome {
    cancelled: bool,
    error: Option<String>,
}

#[derive(Clone, Copy)]
enum Display {
    Raw,
    Prefixed,
}

async fn stream_turn(
    client: &mut Client,
    session_id: &str,
    turn_id: &str,
    display: Display,
) -> Result<TurnOutcome> {
    let mut wrote = false;
    loop {
        let notification = client.next_notification().await?;
        match notification.method.as_str() {
            "message.delta" => {
                let params: DeltaParams = serde_json::from_value(notification.params)?;
                if params.session_id != session_id || params.turn_id != turn_id {
                    continue;
                }
                if !wrote && matches!(display, Display::Prefixed) {
                    print!("eix> ");
                }
                print!("{}", params.delta);
                io::stdout().flush().ok();
                wrote = true;
            }
            "turn.completed" => {
                let params: TurnCompleted = serde_json::from_value(notification.params)?;
                if params.session_id != session_id || params.turn_id != turn_id {
                    continue;
                }
                if wrote {
                    println!();
                }
                return Ok(TurnOutcome {
                    cancelled: params.cancelled,
                    error: params.error,
                });
            }
            "tool.approval_required" => {
                if notification.params["session_id"] == session_id {
                    if wrote {
                        println!();
                        wrote = false;
                    }
                    let summary = notification.params["summary"]
                        .as_str()
                        .unwrap_or("tool call");
                    eprintln!("approval needed: {summary}");
                    if let Some(diff) = notification.params["diff"]
                        .as_str()
                        .filter(|diff| !diff.is_empty())
                    {
                        eprintln!("{diff}");
                    }
                    eprintln!("  run `eix approve` or `eix deny`");
                }
            }
            "input.required" => {
                if notification.params["session_id"] == session_id {
                    if wrote {
                        println!();
                        wrote = false;
                    }
                    let question = notification.params["question"]
                        .as_str()
                        .unwrap_or("the model has a question");
                    eprintln!("question: {question}");
                    if let Some(options) = notification.params["options"].as_array() {
                        for (index, option) in options.iter().enumerate() {
                            let label = option["label"].as_str().unwrap_or("");
                            let description = option["description"].as_str().unwrap_or("");
                            let recommended = if index == 0 { " (recommended)" } else { "" };
                            if description.is_empty() {
                                eprintln!("  {}. {label}{recommended}", index + 1);
                            } else {
                                eprintln!("  {}. {label} — {description}{recommended}", index + 1);
                            }
                        }
                    }
                    eprintln!("  run `eix answer <n>` with the option number");
                }
            }
            "patch.proposed" => {
                if notification.params["session_id"] == session_id {
                    if wrote {
                        println!();
                        wrote = false;
                    }
                    let summary = notification.params["summary"]
                        .as_str()
                        .unwrap_or("file change");
                    eprintln!("patch staged: {summary}");
                    if let Some(diff) = notification.params["diff"]
                        .as_str()
                        .filter(|diff| !diff.is_empty())
                    {
                        eprintln!("{diff}");
                    }
                    eprintln!("  run `eix approve` to apply or `eix deny` to reject");
                }
            }
            "patch.applied" | "patch.rejected" | "patch.conflict" => {
                if notification.params["session_id"] == session_id {
                    if wrote {
                        println!();
                        wrote = false;
                    }
                    let path = notification.params["path"].as_str().unwrap_or("file");
                    let label = match notification.method.as_str() {
                        "patch.applied" => "patch applied",
                        "patch.rejected" => "patch rejected",
                        _ => "patch conflict",
                    };
                    eprintln!("{label}: {path}");
                }
            }
            "stream.lagged" => {
                if let Some(skipped) = notification.params.get("skipped") {
                    eprintln!("warning: dropped {skipped} notifications (client is too slow)");
                }
            }
            _ => {}
        }
    }
}

fn render_events(events: &[Event]) {
    for event in events {
        match event.kind {
            EventKind::UserMessage => {
                if let Ok(payload) =
                    serde_json::from_value::<UserMessagePayload>(event.payload.clone())
                {
                    print_message("you", &payload.text, "");
                }
            }
            EventKind::AssistantMessage => {
                if let Ok(payload) =
                    serde_json::from_value::<AssistantMessagePayload>(event.payload.clone())
                {
                    if payload.text.is_empty() {
                        continue;
                    }
                    let suffix = if payload.cancelled {
                        " [cancelled]"
                    } else {
                        ""
                    };
                    print_message("eix", &payload.text, suffix);
                }
            }
            EventKind::ToolCall => {
                if let Ok(payload) =
                    serde_json::from_value::<ToolCallPayload>(event.payload.clone())
                {
                    println!(
                        "tool> {}",
                        tool_call_summary(&payload.tool, &payload.arguments)
                    );
                }
            }
            EventKind::ApprovalRequired => {
                if let Ok(payload) =
                    serde_json::from_value::<ApprovalRequiredPayload>(event.payload.clone())
                {
                    println!(
                        "need> {} (y/n in the TUI, or `eix approve/deny`)",
                        payload.summary
                    );
                    if let Some(justification) = payload.justification.as_deref() {
                        println!("why> {justification}");
                    }
                    if let Some(diff) = payload.diff.as_deref().filter(|diff| !diff.is_empty()) {
                        print!("{diff}");
                    }
                }
            }
            EventKind::ApprovalResolved => {
                if let Ok(payload) = serde_json::from_value::<eix_core::ApprovalResolvedPayload>(
                    event.payload.clone(),
                ) {
                    println!("approval> {}", payload.decision);
                }
            }
            EventKind::PatchProposed => {
                if let Ok(payload) =
                    serde_json::from_value::<PatchProposedPayload>(event.payload.clone())
                {
                    println!(
                        "patch> {} [{}] (y/n in the TUI, or `eix approve/deny`)",
                        payload.summary, payload.patch_id
                    );
                    if let Some(diff) = payload.diff.as_deref().filter(|diff| !diff.is_empty()) {
                        print!("{diff}");
                    }
                }
            }
            EventKind::PatchApplied => {
                if let Ok(payload) =
                    serde_json::from_value::<PatchResultPayload>(event.payload.clone())
                {
                    let hunks = if payload.hunks.is_empty() {
                        String::new()
                    } else {
                        format!(" (hunks {:?})", payload.hunks)
                    };
                    println!("patch> applied {}{hunks}", payload.path);
                }
            }
            EventKind::PatchRejected => {
                if let Ok(payload) =
                    serde_json::from_value::<PatchResultPayload>(event.payload.clone())
                {
                    println!(
                        "patch> rejected {}{}",
                        payload.path,
                        payload
                            .message
                            .as_deref()
                            .map(|message| format!(" — {message}"))
                            .unwrap_or_default()
                    );
                }
            }
            EventKind::PatchConflict => {
                if let Ok(payload) =
                    serde_json::from_value::<PatchResultPayload>(event.payload.clone())
                {
                    println!(
                        "patch> conflict on {} — {}",
                        payload.path,
                        payload.message.as_deref().unwrap_or("file changed")
                    );
                }
            }
            EventKind::ToolResult => {
                if let Ok(payload) =
                    serde_json::from_value::<ToolResultPayload>(event.payload.clone())
                {
                    let status = if payload.denied {
                        "denied"
                    } else if payload.ok {
                        "ok"
                    } else {
                        "failed"
                    };
                    println!("tool> {} → {status}", payload.tool);
                    for line in payload.output.trim_end().lines() {
                        println!("      {line}");
                    }
                }
            }
            EventKind::Error => {
                let message = event
                    .payload
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown error");
                println!("error: {message}");
            }
            EventKind::Integration => {
                if let Some(text) = event.payload.get("text").and_then(Value::as_str) {
                    println!("integration> {text}");
                }
            }
            EventKind::Revert => {
                if let Some(text) = event.payload.get("text").and_then(Value::as_str) {
                    println!("revert> {text}");
                }
            }
            EventKind::Snapshot => {
                if let Ok(payload) =
                    serde_json::from_value::<SnapshotPayload>(event.payload.clone())
                {
                    if payload.ok {
                        println!(
                            "snap> {} before {} — {} file(s), {} skipped",
                            payload.scope, payload.call_id, payload.files, payload.skipped
                        );
                    } else {
                        println!(
                            "snap> {} before {} failed: {}",
                            payload.scope,
                            payload.call_id,
                            payload.error.as_deref().unwrap_or("unknown error")
                        );
                    }
                }
            }
            EventKind::StatusChanged => {
                let from = event
                    .payload
                    .get("from")
                    .and_then(Value::as_str)
                    .unwrap_or("?");
                let to = event
                    .payload
                    .get("to")
                    .and_then(Value::as_str)
                    .unwrap_or("?");
                println!("-- {from} -> {to}");
            }
            EventKind::ContextPinned => {
                if let Ok(payload) =
                    serde_json::from_value::<ContextPinPayload>(event.payload.clone())
                {
                    println!(
                        "ctx> {} {}",
                        if payload.pinned { "pin" } else { "unpin" },
                        payload.entry
                    );
                }
            }
            EventKind::ContextDropped => {
                if let Ok(payload) =
                    serde_json::from_value::<ContextDropPayload>(event.payload.clone())
                {
                    println!(
                        "ctx> {} {}",
                        if payload.dropped { "drop" } else { "restore" },
                        payload.entry
                    );
                }
            }
            EventKind::PermissionEvaluated => {
                if let Ok(payload) = serde_json::from_value::<eix_core::PermissionEvaluatedPayload>(
                    event.payload.clone(),
                ) {
                    let classifier = payload
                        .classifier
                        .as_ref()
                        .map(|item| {
                            format!(
                                " · review {} {:.2}{}{}{}",
                                item.decision,
                                item.confidence,
                                if item.shadow { " shadow" } else { "" },
                                if item.cached { " cached" } else { "" },
                                if item.reason.is_empty() {
                                    String::new()
                                } else {
                                    format!(" ({})", item.reason)
                                }
                            )
                        })
                        .unwrap_or_default();
                    println!(
                        "perm> {} {} · risk {} · {}{}{}{}",
                        payload.tool,
                        payload.action,
                        payload.risk,
                        payload.rule_source,
                        payload
                            .rule
                            .as_deref()
                            .map(|rule| format!(" · rule {rule}"))
                            .unwrap_or_default(),
                        payload
                            .justification
                            .as_deref()
                            .map(|justification| format!(" · why {justification}"))
                            .unwrap_or_default(),
                        classifier
                    );
                }
            }
            EventKind::Mode => {
                if let Ok(payload) = serde_json::from_value::<ModePayload>(event.payload.clone()) {
                    println!(
                        "mode> {} -> {}{}",
                        payload.from.as_str(),
                        payload.to.as_str(),
                        if payload.temporary {
                            " (temporary)"
                        } else {
                            ""
                        }
                    );
                }
            }
            EventKind::ContextCompacted => {
                if let Ok(payload) =
                    serde_json::from_value::<ContextCompactedPayload>(event.payload.clone())
                {
                    println!(
                        "ctx> compact {}..={} ({} messages, ~{}t) {}",
                        payload.from_seq,
                        payload.to_seq,
                        payload.messages,
                        payload.tokens,
                        payload.summary
                    );
                }
            }
            EventKind::ContextCleared => {
                println!("ctx> cleared (e{} and earlier stay in the log)", event.seq);
            }
            EventKind::ProcessStarted => {
                if let Ok(payload) =
                    serde_json::from_value::<ProcessStartedPayload>(event.payload.clone())
                {
                    println!(
                        "proc> started {} (pid {}) {}",
                        payload.process_id, payload.pid, payload.command
                    );
                }
            }
            EventKind::ProcessExited => {
                if let Ok(payload) =
                    serde_json::from_value::<ProcessExitedPayload>(event.payload.clone())
                {
                    let code = payload
                        .exit_code
                        .map(|code| format!(" ({code})"))
                        .unwrap_or_default();
                    println!(
                        "proc> {} {}{} in {}ms",
                        payload.process_id, payload.status, code, payload.duration_ms
                    );
                }
            }
            EventKind::InputRequired => {
                if let Ok(payload) =
                    serde_json::from_value::<InputRequiredPayload>(event.payload.clone())
                {
                    println!(
                        "ask> {} question(s) (answer in the TUI, or `eix answer <id>=<value>`)",
                        payload.questions.len()
                    );
                    for question in &payload.questions {
                        println!("  [{}] {}", question.id, question.header);
                        println!("    {}", question.question);
                        for (index, option) in question.options.iter().enumerate() {
                            let recommended = if index == 0 { " (recommended)" } else { "" };
                            match option.description.as_deref() {
                                Some(description) if !description.is_empty() => println!(
                                    "    {}. {} — {}{recommended}",
                                    index + 1,
                                    option.label,
                                    description
                                ),
                                _ => {
                                    println!("    {}. {}{recommended}", index + 1, option.label)
                                }
                            }
                        }
                    }
                }
            }
            EventKind::InputAnswered => {
                if let Ok(payload) =
                    serde_json::from_value::<InputAnsweredPayload>(event.payload.clone())
                {
                    let answers = payload
                        .answers
                        .iter()
                        .map(|(id, values)| format!("{id}={}", values.join(", ")))
                        .collect::<Vec<_>>()
                        .join(" ");
                    println!("ask> answered: {answers}");
                }
            }
            EventKind::HookRun => {
                if let Ok(payload) =
                    serde_json::from_value::<eix_core::HookRunPayload>(event.payload.clone())
                {
                    if payload.ok {
                        if let Some(output) = payload.output.as_deref() {
                            println!("hook> {}.{}: {output}", payload.plugin, payload.point);
                        }
                    } else {
                        let error = payload.error.as_deref().unwrap_or("hook failed");
                        println!("hook> {}.{} failed: {error}", payload.plugin, payload.point);
                    }
                }
            }
        }
    }
}

fn tool_call_summary(tool: &str, arguments: &Value) -> String {
    let string = |key: &str| {
        arguments
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
    };
    match tool {
        "apply_patch" => {
            let patch = string("patchText");
            let target = patch
                .lines()
                .find_map(|line| {
                    line.strip_prefix("*** Add File: ")
                        .or_else(|| line.strip_prefix("*** Update File: "))
                        .or_else(|| line.strip_prefix("*** Delete File: "))
                        .map(str::trim)
                })
                .unwrap_or_default();
            if target.is_empty() {
                "apply_patch".to_string()
            } else {
                format!("apply_patch {target}")
            }
        }
        "exec_command" => {
            let command = arguments
                .get("cmd")
                .and_then(Value::as_str)
                .unwrap_or_else(|| string("command"));
            format!("{tool}: {command}")
        }
        "write_stdin" => format!("write_stdin {}", string("session_id")),
        "view_image" => format!("view_image {}", string("path")),
        "web_fetch" | "web_search" => {
            let detail = string("url");
            format!("{tool} {}", if detail.is_empty() { "." } else { detail })
        }
        _ => {
            let compact = serde_json::to_string(arguments).unwrap_or_default();
            format!("{tool} {}", truncate(&compact, 80))
        }
    }
}

fn print_message(role: &str, text: &str, suffix: &str) {
    let mut lines = text.lines();
    match lines.next() {
        Some(first) => println!("{role}> {first}{suffix}"),
        None => {
            println!("{role}> {suffix}");
            return;
        }
    }
    for line in lines {
        println!("     {line}");
    }
}

fn short_id(id: &str) -> &str {
    id.get(..8).unwrap_or(id)
}

fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn format_ts(ts: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ts)
        .map(|dt| {
            dt.with_timezone(&chrono::Local)
                .format("%m-%d %H:%M")
                .to_string()
        })
        .unwrap_or_default()
}

fn print_chat_help() {
    println!(
        "\
/help            this help
/abort           abort the running turn
/new             start a new session
/log             reprint this session's transcript
/exit, /q        leave
anything else    send as a prompt"
    );
}

fn print_help() {
    println!(
        "\
eix — coding agent with persistent, attachable sessions

USAGE:
    eix [OPTIONS] [COMMAND]

COMMANDS:
    tui [--session ID]         full-screen terminal UI (default)
    chat [--session ID]        interactive chat (non-TUI)
    send [--session ID] [--image PATH]... TEXT
                              send one prompt and stream the answer
    ls [--archived]            list sessions (--archived includes hidden ones)
    new [--name N] [--cwd P] [--model M] [--worktree | --shared] [--mode MODE]
                               create a session (default: share the current workspace;
                               --worktree creates .worktrees/<name> immediately)
    mode MODE [--session ID] [--temporary]
                               set chat / plan / build / auto / full for a session
    log [--session ID]         print the persisted transcript
    rename [--session ID] NAME
    abort [--session ID]       abort the running turn
    approve [--session ID] [--hunks 0,2] [--reason TEXT]
                               approve the pending tool call (all or selected hunks)
    deny [--session ID] [--reason TEXT]
                               deny the pending tool call, optionally with a reason
    answer [--session ID] <option> | <id>=<value>...
                               answer pending question(s); a bare number picks
                               an option for a single-question request
    approvals [--json]         list pending approvals across sessions
    status [--json]            daemon and session summary (`--json` for dwmblocks)
    pick [--query Q] [--limit N] [--json]
                               print sessions for rofi/dmenu/fzf (id<TAB>name<TAB>status<TAB>cwd)
    ps [--session ID]          list background processes
    tail PROCESS               print a process's log tail
    kill PROCESS               stop a background process
    fork [--session ID] [--at SEQ] [--name NAME] [--worktree]
                               copy history into a new session (default: same files;
                               --worktree gives it its own branch and checkout)
    rewind [--session ID] [--at SEQ] [--name NAME]
                               fork and roll the workspace back to before SEQ
    delete <session>           delete a session and its event log
    archive <session> [--undo] hide a session from the default list (events kept)
    export [--session ID] [--output FILE]
                               export a session as JSON
    import <file> [--name N] [--cwd P]
                               import an exported session as a new session
    timeline [--session ID] [--limit N] [--json]
                               show user/assistant/tool events for navigation
    undo [--session ID]        hide the newest turn (redo restores it)
    redo [--session ID]        restore the most recent undo
    worktree [list | remove SESSION [--force]]
                               inspect or delete session worktrees
    ready [--session ID]       mark the current worktree ready for rebase/test/merge
    integrate [status | continue SESSION]
                               show the integration queue or resume a paused session
    mcp auth <server> [--no-browser]
                               authorize a remote MCP server with OAuth (PKCE)
    mcp logout <server>        forget a remote MCP server's OAuth token
    plugin new NAME [--dylib|--python]
                               scaffold a plugin package in ./NAME
    plugin run [DIR]           run a process plugin in the foreground
    plugin test [DIR]          check a process plugin's initialize handshake
    plugin pack [DIR]          write eix-plugin.sums for a plugin directory
    plugin verify [DIR] [--allow-unsigned]
                               verify checksums and the detached signature
    plugin install DIR [--force] [--allow-unsigned]
                               verify, install and register a plugin
    plugin update DIR [--allow-unsigned]
                               reinstall and re-register a plugin
    plugin uninstall NAME      remove a plugin and its config entry
    plugin verify-lock         compare installed files with plugins.lock
    plugin trust PUBLISHER KEY trust a base64 Ed25519 publisher key
    plugin untrust PUBLISHER   remove a trusted publisher key
    auth login PROVIDER [--api-key KEY | --stdin] [--no-browser]
                               store an API key or run the provider's OAuth flow
    auth list [--json]         show providers and where each credential comes from
    auth logout PROVIDER       remove a stored provider credential
    provider add NAME [--preset P] [--base-url URL] [--model M] [--kind K]
                   [--api-key KEY | --stdin] [--default]
                               add or update a [providers.*] table and its key
    provider list [--json]     endpoint, protocol and credential source per provider
    provider presets [--json]  built-in endpoints and suggested models
    provider remove NAME       drop a provider table (the key stays stored)
    model [show] [--all] [--json] [--refresh]
                               show the daemon default and provider auth state
    model use PROVIDER/MODEL   switch the daemon default at runtime
    model default              restore the configured default model
    pair [--name LABEL]        mint a one-time code for a new remote client
    pair list [--json]         list paired clients
    pair revoke <id>           revoke a paired client
    client claim CODE [--server URL] [--name LABEL]
                               redeem a pairing code and store the remote token
    client forget              remove the stored remote token
    acp                        run the Agent Client Protocol adapter on stdio
    exec [--json] [-o FILE] [--ephemeral] [--session ID | --last]
         [--ask deny|allow|never] [--mode M] [--model M] [--cwd DIR]
         [--timeout SECS] [--schema FILE] [--image PATH]... PROMPT
                               one-shot non-interactive run: final answer on stdout,
                               progress on stderr (JSONL with --json). PROMPT may be
                               `-` to read stdin. Exit: 0 ok, 1 usage/config,
                               2 denied, 3 turn failed, 4 timeout, 5 schema mismatch
    sandbox check [--json]     show the effective sandbox policy without a daemon
    doctor [--json]            diagnose config, paths and daemon
    completion <bash|zsh|fish>
                               print a shell completion script
    daemon                     start/attach the daemon and print its status
    help                       show this help

OPTIONS:
    --socket <path>     daemon socket (default: $XDG_RUNTIME_DIR/eix.sock;
                        macOS: ~/Library/Caches/eix/eix.sock)
    --data-dir <path>   state directory (default: ~/.local/share/eix)
    --config <path>     config file (default: ~/.config/eix/config.toml)
    -c, --set KEY=VALUE override one config value (repeatable; dotted keys,
                        e.g. -c model=qwen3 -c server.tcp=127.0.0.1:7777)
    --tcp <host:port>   connect to a remote daemon instead of the socket
    --token <token>     remote token (or EIX_TCP / EIX_TCP_TOKEN)

The daemon starts automatically. With no command, `eix` opens the TUI; when stdout
is piped it falls back to `eix chat`. Prompt text after `--` is never parsed as a flag.

EXAMPLES:
    eix send 'explain the session model in docs/DESIGN.md'
    echo 'review the diff' | eix send
    EIX_MODEL=qwen2.5-coder eix chat
    eix new --name auth --cwd ~/src/app --worktree
    eix mode plan --session 4f2a9c11
    eix ps
    eix tail 4f2a9c11
    eix fork --at 12
    eix rewind --at 12
    eix worktree list
    eix worktree remove 4f2a9c11 --force
    eix ready --session 4f2a9c11
    eix integrate status
    eix integrate continue 4f2a9c11
    eix plugin pack examples/plugins/echo
    eix plugin install examples/plugins/echo --allow-unsigned
    eix --tcp 127.0.0.1:7777 --token \"$EIX_TOKEN\" ls
    eix exec --json -o answer.txt 'summarize this repository'
    eix sandbox check --json
    eval \"$(eix completion bash)\""
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hunk_selection() {
        assert_eq!(parse_hunks("0,2").unwrap(), vec![0, 2]);
        assert_eq!(parse_hunks("2, 0, 2").unwrap(), vec![0, 2]);
        assert_eq!(parse_hunks("1").unwrap(), vec![1]);
    }

    #[test]
    fn rejects_bad_hunk_selections() {
        assert!(parse_hunks("").is_err());
        assert!(parse_hunks("0,,1").is_err());
        assert!(parse_hunks("x").is_err());
        assert!(parse_hunks("-1").is_err());
    }

    #[test]
    fn mcp_auth_takes_a_server_and_never_defaults_it() {
        match parse_command(
            "mcp".to_string(),
            vec![
                "auth".to_string(),
                "docs".to_string(),
                "--no-browser".to_string(),
            ],
        )
        .unwrap()
        {
            Command::Mcp(McpCmd::Auth { server, no_browser }) => {
                assert_eq!(server, "docs");
                assert!(no_browser);
            }
            _ => panic!("expected mcp auth"),
        }
        assert!(parse_command("mcp".to_string(), vec!["auth".to_string()]).is_err());
        assert!(parse_command("mcp".to_string(), Vec::new()).is_err());
        match parse_command(
            "mcp".to_string(),
            vec!["logout".to_string(), "docs".to_string()],
        )
        .unwrap()
        {
            Command::Mcp(McpCmd::Logout { server }) => assert_eq!(server, "docs"),
            _ => panic!("expected mcp logout"),
        }
    }

    #[test]
    fn auth_parses_login_list_and_logout() {
        match parse_command(
            "auth".to_string(),
            vec![
                "login".to_string(),
                "openai".to_string(),
                "--stdin".to_string(),
            ],
        )
        .unwrap()
        {
            Command::Auth(AuthCmd::Login {
                provider,
                api_key,
                stdin,
                no_browser,
            }) => {
                assert_eq!(provider, "openai");
                assert!(api_key.is_none());
                assert!(stdin);
                assert!(!no_browser);
            }
            _ => panic!("expected auth login"),
        }
        match parse_command(
            "auth".to_string(),
            vec![
                "login".to_string(),
                "claude".to_string(),
                "--api-key".to_string(),
                "sk-test".to_string(),
                "--no-browser".to_string(),
            ],
        )
        .unwrap()
        {
            Command::Auth(AuthCmd::Login {
                provider, api_key, ..
            }) => {
                assert_eq!(provider, "claude");
                assert_eq!(api_key.as_deref(), Some("sk-test"));
            }
            _ => panic!("expected auth login --api-key"),
        }
        // Bare `eix auth openai` is shorthand for login.
        match parse_command("auth".to_string(), vec!["openai".to_string()]).unwrap() {
            Command::Auth(AuthCmd::Login { provider, .. }) => assert_eq!(provider, "openai"),
            _ => panic!("expected auth login shorthand"),
        }
        match parse_command(
            "auth".to_string(),
            vec!["list".to_string(), "--json".to_string()],
        )
        .unwrap()
        {
            Command::Auth(AuthCmd::List { json }) => assert!(json),
            _ => panic!("expected auth list"),
        }
        match parse_command(
            "auth".to_string(),
            vec!["logout".to_string(), "openai".to_string()],
        )
        .unwrap()
        {
            Command::Auth(AuthCmd::Logout { provider }) => assert_eq!(provider, "openai"),
            _ => panic!("expected auth logout"),
        }
        assert!(parse_command("auth".to_string(), vec!["login".to_string()]).is_err());
    }

    #[test]
    fn model_parses_show_and_runtime_switch() {
        match parse_command("model".to_string(), Vec::new()).unwrap() {
            Command::Model(ModelCmd::Show { json, all, refresh }) => {
                assert!(!json);
                assert!(!all);
                assert!(!refresh);
            }
            _ => panic!("expected model show"),
        }
        match parse_command(
            "model".to_string(),
            vec![
                "show".to_string(),
                "--all".to_string(),
                "--json".to_string(),
            ],
        )
        .unwrap()
        {
            Command::Model(ModelCmd::Show { json, all, .. }) => {
                assert!(json);
                assert!(all);
            }
            _ => panic!("expected model show --all"),
        }
        match parse_command(
            "model".to_string(),
            vec!["use".to_string(), "openai/gpt-5".to_string()],
        )
        .unwrap()
        {
            Command::Model(ModelCmd::Use { model }) => {
                assert_eq!(model.as_deref(), Some("openai/gpt-5"))
            }
            _ => panic!("expected model use"),
        }
        match parse_command("model".to_string(), vec!["openai/gpt-5".to_string()]).unwrap() {
            Command::Model(ModelCmd::Use { model }) => {
                assert_eq!(model.as_deref(), Some("openai/gpt-5"))
            }
            _ => panic!("expected model shorthand"),
        }
        match parse_command("model".to_string(), vec!["default".to_string()]).unwrap() {
            Command::Model(ModelCmd::Use { model }) => assert!(model.is_none()),
            _ => panic!("expected model default"),
        }
    }

    #[test]
    fn pair_defaults_to_create_and_parses_management_subcommands() {
        match parse_command("pair".to_string(), Vec::new()).unwrap() {
            Command::Pair(PairCmd::Create { name }) => assert!(name.is_none()),
            _ => panic!("expected pair create"),
        }
        match parse_command(
            "pair".to_string(),
            vec!["--name".to_string(), "laptop".to_string()],
        )
        .unwrap()
        {
            Command::Pair(PairCmd::Create { name }) => assert_eq!(name.as_deref(), Some("laptop")),
            _ => panic!("expected pair create with a name"),
        }
        match parse_command("pair".to_string(), vec!["list".to_string()]).unwrap() {
            Command::Pair(PairCmd::List { json }) => assert!(!json),
            _ => panic!("expected pair list"),
        }
        match parse_command(
            "pair".to_string(),
            vec!["list".to_string(), "--json".to_string()],
        )
        .unwrap()
        {
            Command::Pair(PairCmd::List { json }) => assert!(json),
            _ => panic!("expected pair list --json"),
        }
        match parse_command(
            "pair".to_string(),
            vec!["revoke".to_string(), "ct_123".to_string()],
        )
        .unwrap()
        {
            Command::Pair(PairCmd::Revoke { id }) => assert_eq!(id, "ct_123"),
            _ => panic!("expected pair revoke"),
        }
        assert!(parse_command("pair".to_string(), vec!["revoke".to_string()]).is_err());
        assert!(parse_command("pair".to_string(), vec!["nope".to_string()]).is_err());
    }

    #[test]
    fn client_claim_parses_code_server_and_name() {
        match parse_command(
            "client".to_string(),
            vec![
                "claim".to_string(),
                "ABCD-1234".to_string(),
                "--server".to_string(),
                "http://127.0.0.1:7777".to_string(),
                "--name".to_string(),
                "laptop".to_string(),
            ],
        )
        .unwrap()
        {
            Command::Client(ClientCmd::Claim { code, server, name }) => {
                assert_eq!(code, "ABCD-1234");
                assert_eq!(server.as_deref(), Some("http://127.0.0.1:7777"));
                assert_eq!(name.as_deref(), Some("laptop"));
            }
            _ => panic!("expected client claim"),
        }
        match parse_command("client".to_string(), vec!["forget".to_string()]).unwrap() {
            Command::Client(ClientCmd::Forget) => {}
            _ => panic!("expected client forget"),
        }
        assert!(parse_command("client".to_string(), Vec::new()).is_err());
    }

    #[test]
    fn default_tui_command_takes_an_optional_session() {
        match parse_command("tui".to_string(), Vec::new()).unwrap() {
            Command::Tui { session } => assert!(session.is_none()),
            _ => panic!("expected tui"),
        }
        match parse_command(
            "tui".to_string(),
            vec!["--session".to_string(), "abc".to_string()],
        )
        .unwrap()
        {
            Command::Tui { session } => assert_eq!(session.as_deref(), Some("abc")),
            _ => panic!("expected tui"),
        }
    }
    #[test]
    fn resolves_a_session_for_the_current_workspace() {
        let cwd = std::env::current_dir().expect("cwd");
        let other = Session::new("other", "other", "/tmp/eix-other-workspace");
        let mut child = Session::new("child", "child", cwd.clone());
        child.origin = eix_core::SessionOrigin::Agent;
        let user = Session::new("user", "user", cwd.clone());
        let sessions = vec![other, child, user];
        assert_eq!(
            session_for_cwd(&sessions, &cwd).map(|session| session.id.as_str()),
            Some("user")
        );
        assert!(session_for_cwd(&sessions, Path::new("/tmp/eix-no-session")).is_none());
    }

    #[test]
    fn a_bare_launch_never_lands_on_the_coordinator() {
        let cwd = std::env::current_dir().expect("cwd");
        // The report loop keeps bumping the coordinator, so it is listed first
        // and would win a plain "newest session" rule. A bare `eix` must still
        // land on the work the user was last doing.
        let mut coordinator = Session::new("coord", "coordinator", cwd.clone());
        coordinator.role = eix_core::ProjectRole::Coordinator;
        let user = Session::new("user", "user", cwd.clone());
        let sessions = vec![coordinator, user];
        assert_eq!(
            session_for_cwd(&sessions, &cwd).map(|session| session.id.as_str()),
            Some("user")
        );

        // A coordinator is opened by the user, not by the fallback: with
        // nothing else in the directory the launch creates a new session
        // instead of entering the coordinator's conversation.
        let mut coordinator = Session::new("coord", "coordinator", cwd.clone());
        coordinator.role = eix_core::ProjectRole::Coordinator;
        let sessions = vec![coordinator];
        assert!(session_for_cwd(&sessions, &cwd).is_none());
    }
}
