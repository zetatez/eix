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
    // Same contract as `eix` and `eixd`: a caller can identify the binary it
    // installed without starting a window or touching the daemon. The build
    // identity comes from `build.rs`, which this crate does not have, so the
    // sha and date degrade to `unknown` instead of breaking the build.
    if cli.version {
        println!("eix-desktop {}", build_version());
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
    version: bool,
}

impl Cli {
    fn parse() -> Result<Self> {
        Self::parse_args(std::env::args().skip(1).collect())
    }

    /// Parsing without touching `std::env::args`, so the flags can be tested.
    fn parse_args(mut args: Vec<String>) -> Result<Self> {
        let mut socket: Option<PathBuf> = None;
        let mut data_dir: Option<PathBuf> = None;
        let mut config: Option<PathBuf> = None;
        let mut tcp: Option<String> = std::env::var("EIX_TCP").ok();
        let mut token: Option<String> = std::env::var("EIX_TCP_TOKEN").ok();
        let mut session: Option<String> = None;
        let mut help = false;
        let mut version = false;

        let mut i = 0;
        while i < args.len() {
            match args[i].as_str() {
                "--" => break,
                "--help" | "-h" => help = true,
                "--version" | "-V" => version = true,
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
            version,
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

/// `<version>+<sha>[-dirty] <date>`, or `+unknown` where `build.rs` is absent.
fn build_version() -> String {
    eix_core::version::compose(
        env!("CARGO_PKG_VERSION"),
        option_env!("EIX_BUILD_SHA").unwrap_or(""),
        option_env!("EIX_BUILD_DIRTY").unwrap_or(""),
        option_env!("EIX_BUILD_DATE").unwrap_or(""),
    )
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
           -V, --version       show version\n\
         \n\
         Environment: EIX_SOCKET, EIX_DATA_DIR, EIX_CONFIG, EIX_TCP, EIX_TCP_TOKEN\n",
        core_config::data_dir().display(),
        config.display()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `-V` and `--version` are accepted without opening a window; the binary
    /// has to be identifiable by an installer and by `eix doctor`.
    #[test]
    fn version_flags_are_accepted() {
        for flag in ["--version", "-V"] {
            let cli = Cli::parse_args(vec![flag.into()]).expect("version flag parses");
            assert!(cli.version, "{flag} sets the flag");
            assert!(!cli.help, "{flag} is not help");
        }
    }

    /// The other flags keep their meaning next to `--version`.
    #[test]
    fn version_does_not_swallow_the_other_flags() {
        let cli = Cli::parse_args(vec![
            "--version".into(),
            "--socket".into(),
            "/tmp/x.sock".into(),
            "--data-dir".into(),
            "/tmp/data".into(),
        ])
        .expect("flags parse");
        assert!(cli.version);
        // `--socket` names the local transport, not necessarily a Unix socket:
        // Windows derives a named pipe from the same path. Compare against the
        // platform's own resolution instead of assuming Unix.
        assert_eq!(
            cli.endpoint,
            Endpoint::new(PathBuf::from("/tmp/x.sock"), None, None)
        );
        assert_eq!(cli.data_dir, PathBuf::from("/tmp/data"));
    }

    /// An unknown flag is still an error, not a silent start.
    #[test]
    fn unknown_flags_still_fail() {
        match Cli::parse_args(vec!["--nope".into()]) {
            Ok(_) => panic!("an unknown flag must not start the window"),
            Err(err) => assert!(err.to_string().contains("--nope"), "{err}"),
        }
    }

    /// The build identity degrades to `unknown` instead of failing the build
    /// when `build.rs` has not filled the environment.
    #[test]
    fn the_build_identity_is_always_a_version_string() {
        let version = build_version();
        assert!(version.starts_with("0.0.0+"), "{version}");
        assert!(
            !version.contains(' '),
            "no trailing date when it is unknown: {version}"
        );
    }
}
