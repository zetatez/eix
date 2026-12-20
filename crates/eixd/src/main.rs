// No console window for the daemon when it is started by the Service Control
// Manager or a shortcut: the log already writes to a file. Debug builds keep
// the console so a developer can read panics.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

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
    // Service management runs before the config is validated: an operator
    // fixing an install should not be blocked by a config the daemon has not
    // read yet.
    if args.install_service || args.uninstall_service {
        let exe = std::env::current_exe()?;
        if args.install_service {
            eixd::winservice::install(&exe)?;
            println!(
                "installed {} as an auto-start service ({}); \
                 stop it with `sc stop eixd` or --uninstall-service",
                exe.display(),
                eixd::winservice::SERVICE_NAME
            );
        } else {
            eixd::winservice::uninstall()?;
            println!("removed the {} service", eixd::winservice::SERVICE_NAME);
        }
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
    // Ctrl-C already reaches the accept loop through Tokio; this adds the
    // console-close and logoff events it does not report.
    eixd::winservice::install_console_hook();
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
    install_service: bool,
    uninstall_service: bool,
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
                "--install-service" => args.install_service = true,
                "--uninstall-service" => args.uninstall_service = true,
                other => bail!("unknown argument {other:?} (try --help)"),
            }
        }
        if args.install_service && args.uninstall_service {
            bail!("--install-service and --uninstall-service are mutually exclusive");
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

    --install-service   Windows: register eixd as an auto-start service
                        (needs an elevated shell; uses sc.exe)
    --uninstall-service Windows: stop and remove that service

ENVIRONMENT:
    EIX_BASE_URL, EIX_MODEL, EIX_API_KEY, EIX_SOCKET, EIX_DATA_DIR,
    EIX_CONFIG, EIX_CONFIG_DIR, EIX_TCP, EIX_TCP_TOKEN, EIX_HTTP

The daemon runs in the foreground. `eix` starts it automatically."
    );
}
