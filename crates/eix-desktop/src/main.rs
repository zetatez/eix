//! `eix-desktop`: a minimal native window over the same daemon as the TUI.
//!
//! The window holds no agent logic. It connects to `eixd` over the Unix socket
//! (or opt-in TCP), renders the event log, and sends JSON-RPC calls. Flags
//! mirror the TUI so both clients can be pointed at the same daemon.

mod app;
mod backend;
mod client;
mod commands;
mod images;
mod math;
mod md;
mod mermaid;
mod sandbox_net;
mod settings;
mod syntax;
mod terminal;
mod theme;
mod transcript;
mod ui;

use std::path::PathBuf;

use anyhow::{bail, Result};
use eix_core::{config as core_config, Endpoint};

fn main() -> Result<()> {
    let cli = Cli::parse()?;
    if cli.help {
        print!("{}", help_text());
        return Ok(());
    }

    // Windows identifies the window by an app id so taskbar grouping and a
    // shortcut (.lnk) resolve to this binary; the id matches the shortcut's.
    let viewport = egui::ViewportBuilder::default()
        .with_title("eix")
        .with_inner_size([1240.0, 820.0])
        .with_min_inner_size([720.0, 480.0]);
    #[cfg(windows)]
    let viewport = viewport.with_app_id("eix-desktop");
    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };

    let endpoint = cli.endpoint;
    let data_dir = cli.data_dir;
    let config = cli.config;
    let session = cli.session;

    // First run on a fresh profile: settings, pastes and the daemon log all
    // live here, and several writers assume the directory exists.
    if !data_dir.exists() {
        std::fs::create_dir_all(&data_dir)
            .map_err(|err| anyhow::anyhow!("cannot create {}: {err}", data_dir.display()))?;
    }

    eframe::run_native(
        "eix",
        options,
        Box::new(move |cc| {
            Ok(Box::new(app::App::new(
                cc, endpoint, data_dir, config, session,
            )))
        }),
    )
    .map_err(|err| anyhow::anyhow!("cannot start the desktop window: {err}"))
}

struct Cli {
    endpoint: Endpoint,
    data_dir: PathBuf,
    config: Option<PathBuf>,
    session: Option<String>,
    help: bool,
}

impl Cli {
    fn parse() -> Result<Self> {
        let mut args: Vec<String> = std::env::args().skip(1).collect();
        let mut socket: Option<PathBuf> = None;
        let mut data_dir: Option<PathBuf> = None;
        let mut config: Option<PathBuf> = None;
        let mut tcp: Option<String> = std::env::var("EIX_TCP").ok();
        let mut token: Option<String> = std::env::var("EIX_TCP_TOKEN").ok();
        let mut session: Option<String> = None;
        let mut help = false;

        let mut i = 0;
        while i < args.len() {
            match args[i].as_str() {
                "--" => break,
                "--help" | "-h" => help = true,
                "--socket" => socket = Some(PathBuf::from(take_value(&mut args, i, "--socket")?)),
                "--data-dir" => {
                    data_dir = Some(PathBuf::from(take_value(&mut args, i, "--data-dir")?))
                }
                "--config" => config = Some(PathBuf::from(take_value(&mut args, i, "--config")?)),
                "--tcp" => tcp = Some(take_value(&mut args, i, "--tcp")?),
                "--token" => token = Some(take_value(&mut args, i, "--token")?),
                "--session" => session = Some(take_value(&mut args, i, "--session")?),
                other if other.starts_with("--socket=") => {
                    socket = Some(PathBuf::from(other.trim_start_matches("--socket=")));
                }
                other if other.starts_with("--data-dir=") => {
                    data_dir = Some(PathBuf::from(other.trim_start_matches("--data-dir=")));
                }
                other if other.starts_with("--config=") => {
                    config = Some(PathBuf::from(other.trim_start_matches("--config=")));
                }
                other if other.starts_with("--tcp=") => {
                    tcp = Some(other.trim_start_matches("--tcp=").to_string());
                }
                other if other.starts_with("--token=") => {
                    token = Some(other.trim_start_matches("--token=").to_string());
                }
                other if other.starts_with("--session=") => {
                    session = Some(other.trim_start_matches("--session=").to_string());
                }
                other => bail!("unknown argument `{other}`; try --help"),
            }
            i += 1;
        }

        let endpoint = Endpoint::new(socket.unwrap_or_else(core_config::socket_path), tcp, token);
        Ok(Self {
            endpoint,
            data_dir: data_dir.unwrap_or_else(core_config::data_dir),
            config,
            // The TUI resolves relative paths against the current directory;
            // the daemon does the same for `session.create`.
            session: session.filter(|id| !id.trim().is_empty()),
            help,
        })
    }
}

fn take_value(args: &mut Vec<String>, index: usize, flag: &str) -> Result<String> {
    let Some(value) = args.get(index + 1).cloned() else {
        bail!("{flag} needs a value");
    };
    if value.starts_with("--") {
        bail!("{flag} needs a value");
    }
    args.remove(index + 1);
    Ok(value)
}

fn help_text() -> String {
    let config = core_config::default_config_path();
    format!(
        "eix-desktop — a minimal desktop client for eixd\n\
         \n\
         Usage: eix-desktop [options]\n\
         \n\
         Options:\n\
           --socket <path>     daemon socket (default: $XDG_RUNTIME_DIR/eix.sock)\n\
           --data-dir <path>   daemon data directory (default: {})\n\
           --config <path>     config file (default: {})\n\
           --tcp <addr>        connect over TCP instead of the Unix socket\n\
           --token <token>     bearer token for the TCP endpoint\n\
           --session <id>      open this session instead of the most recent one\n\
           -h, --help          show this help\n\
         \n\
         Environment: EIX_SOCKET, EIX_DATA_DIR, EIX_CONFIG, EIX_TCP, EIX_TCP_TOKEN\n",
        core_config::data_dir().display(),
        config.display()
    )
}

/// The `anyhow` context is only used to keep error messages actionable when
/// the window cannot be created (usually a missing display server).
#[allow(dead_code)]
fn window_error(err: eframe::Error) -> anyhow::Error {
    anyhow::anyhow!("cannot start the desktop window: {err}")
        .context("is DISPLAY or WAYLAND_DISPLAY set?")
}
