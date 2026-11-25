use std::path::PathBuf;

use anyhow::{bail, Result};
use eix_core::{config, Config};

#[tokio::main]
async fn main() -> Result<()> {
    eixd::log::init_from_env();
    let args = Args::parse()?;
    if args.help {
        print_help();
        return Ok(());
    }
    if args.version {
        println!("eixd {}", eix_core::build_version!());
        return Ok(());
    }

    // A misspelled name in the config must not keep the daemon (and with it
    // every client) from starting: names with a safe default fall back, and
    // what was ignored lands in the log for `eix doctor` to repeat.
    let (config, warnings) =
        Config::load_relaxed_with_overrides(args.config.as_deref(), &args.overrides)?;
    for warning in &warnings {
        eixd::log_info!("eixd: {warning}");
    }
    let socket = args.socket.unwrap_or_else(config::socket_path);
    let data_dir = args.data_dir.unwrap_or_else(config::data_dir);
    eixd::run(config, socket, data_dir).await
}

#[derive(Default)]
struct Args {
    socket: Option<PathBuf>,
    data_dir: Option<PathBuf>,
    config: Option<PathBuf>,
    /// `-c key=value` overrides, applied after the config files.
    overrides: Vec<String>,
    help: bool,
    version: bool,
}

impl Args {
    fn parse() -> Result<Self> {
        let mut args = Args::default();
        let mut it = std::env::args().skip(1);
        while let Some(arg) = it.next() {
            match arg.as_str() {
                "--socket" => args.socket = Some(next_path(&mut it, "--socket")?),
                "--data-dir" => args.data_dir = Some(next_path(&mut it, "--data-dir")?),
                "--config" => args.config = Some(next_path(&mut it, "--config")?),
                "--set" => args.overrides.push(next_value(&mut it, "--set")?),
                "-h" | "--help" => args.help = true,
                "-V" | "--version" => args.version = true,
                other => bail!("unknown argument {other:?} (try --help)"),
            }
        }
        Ok(args)
    }
}

fn next_value(it: &mut impl Iterator<Item = String>, flag: &str) -> Result<String> {
    it.next()
        .ok_or_else(|| anyhow::anyhow!("{flag} requires a value"))
}

fn next_path(it: &mut impl Iterator<Item = String>, flag: &str) -> Result<PathBuf> {
    let value = it
        .next()
        .ok_or_else(|| anyhow::anyhow!("{flag} requires a path"))?;
    Ok(PathBuf::from(value))
}

fn print_help() {
    println!(
        "\
eixd — eix daemon

USAGE:
    eixd [OPTIONS]

OPTIONS:
    --socket <path>     Unix socket path (default: $XDG_RUNTIME_DIR/eix.sock;
                        macOS: ~/Library/Caches/eix/eix.sock)
    --data-dir <path>   state directory (default: ~/.local/share/eix)
    --config <path>     config file (default: ~/.config/eix/config.toml)
    --set key=value     override one config value (repeatable; dotted keys)
    -h, --help          show this help
    -V, --version       show version

ENVIRONMENT:
    EIX_BASE_URL, EIX_MODEL, EIX_API_KEY, EIX_SOCKET, EIX_DATA_DIR,
    EIX_CONFIG, EIX_CONFIG_DIR, EIX_TCP, EIX_TCP_TOKEN, EIX_HTTP

The daemon runs in the foreground. `eix` starts it automatically."
    );
}
