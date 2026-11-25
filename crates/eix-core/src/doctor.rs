//! Pure health checks behind `eix doctor`.
//!
//! The daemon and the client are separate binaries that can drift apart: a
//! `make install` replaces the client while the old daemon keeps running, and
//! the old process still answers `hello` with its old protocol, build id and
//! config timestamp. This module turns those facts into one `ok` / `warn` /
//! `fail` line each, so the CLI only has to print them and map the exit code.
//! Keeping it here makes every verdict testable without a daemon.

use std::path::Path;

use crate::config::Config;
use crate::protocol::HelloResult;

/// Severity of one check. `Warn` still means "the user has something to do".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Ok,
    Warn,
    Fail,
}

impl Level {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Warn => "warn",
            Self::Fail => "fail",
        }
    }
}

/// One conclusion: a severity, a short subject and the evidence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    pub level: Level,
    pub label: String,
    pub message: String,
}

impl Check {
    pub fn new(level: Level, label: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            level,
            label: label.into(),
            message: message.into(),
        }
    }

    /// The canonical one-line form: `ok  daemon  eixd ...`.
    pub fn line(&self) -> String {
        format!(
            "{:<4}  {:<10} {}",
            self.level.as_str(),
            self.label,
            self.message
        )
    }
}

/// Everything the checks need, gathered by the CLI (or by a test).
#[derive(Debug, Clone)]
pub struct Facts {
    pub client_build: String,
    pub client_protocol: u32,
    pub client_exe: String,
    pub client_sha: Option<String>,
    pub socket: String,
    pub config_path: String,
    pub config_mtime_ms: Option<u64>,
    pub sandbox_network: bool,
    pub network_source: String,
    pub bwrap: bool,
    pub python3: bool,
    /// The sibling `eixd` binary on disk, and its digest.
    pub disk_daemon_path: String,
    pub disk_daemon_sha: Option<String>,
    /// `None` when the socket could not be reached or `hello` failed.
    pub hello: Option<HelloResult>,
}

/// Whether the config file is newer than the copy the daemon loaded.
///
/// Strict `>` is enough because both timestamps come from the same host clock;
/// the awkward case (equal) means the daemon loaded the file it is running.
pub fn config_is_stale(config_mtime_ms: Option<u64>, loaded_at_ms: u64) -> bool {
    match (config_mtime_ms, loaded_at_ms) {
        (Some(mtime), loaded) => loaded != 0 && mtime > loaded,
        _ => false,
    }
}

/// When process `pid` started, in Unix ms, from `/proc` on Linux.
///
/// A daemon built before this feature reports neither its start time nor when
/// it loaded config, and that is exactly the daemon a stale client talks to.
/// Reading `/proc/<pid>/stat` lets `eix doctor` still answer "was the config
/// written after this process started?" without the daemon cooperating.
pub fn process_start_ms(pid: u32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The command name may contain spaces and parentheses; fields after the
    // final ')' are whitespace separated and field 22 overall is `starttime`.
    let tail = stat.rsplit_once(')')?.1;
    let start_ticks: u64 = tail.split_whitespace().nth(19)?.parse().ok()?;
    let boot: u64 = std::fs::read_to_string("/proc/stat")
        .ok()?
        .lines()
        .find_map(|line| line.strip_prefix("btime "))?
        .trim()
        .parse()
        .ok()?;
    // USER_HZ is 100 on every mainstream Linux configuration.
    Some(boot * 1000 + start_ticks * 10)
}

/// Where the effective `tools.sandbox_network` came from.
///
/// Project layers may only tighten, so a `sandbox_network = false` there is
/// what wins; anything else is the global/default value from the daemon's own
/// config. `explicit --config` replaces the layers entirely.
pub fn network_source(explicit: Option<&Path>, project: Option<&Path>) -> &'static str {
    if explicit.is_some() {
        return "explicit --config";
    }
    if let Some(project) = project {
        if std::fs::read_to_string(project)
            .ok()
            .and_then(|text| text.parse::<toml::Value>().ok())
            .and_then(|doc| doc.get("tools").cloned())
            .and_then(|tools| tools.get("sandbox_network").cloned())
            .is_some()
        {
            return "project file";
        }
    }
    "global config or default"
}

/// `mtime` of `path` in Unix milliseconds.
pub fn mtime_ms(path: &Path) -> Option<u64> {
    std::fs::metadata(path)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|elapsed| elapsed.as_millis() as u64)
}

/// SHA-256 of a file, lowercase hex. `eix doctor` uses it to prove whether the
/// `eixd` on disk is still the process that is running.
pub fn sha256_file(path: &Path) -> Option<String> {
    use sha2::{Digest, Sha256};
    let bytes = std::fs::read(path).ok()?;
    Some(
        Sha256::digest(&bytes)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect(),
    )
}

/// True when `name` is an executable file on `PATH`.
pub fn on_path(name: &str) -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path).any(|dir| {
        let candidate = dir.join(name);
        candidate.metadata().is_ok_and(|meta| meta.is_file()) && is_executable(&candidate)
    })
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.metadata()
        .map(|meta| meta.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

/// Every check, in the order `eix doctor` prints them.
pub fn checks(facts: &Facts) -> Vec<Check> {
    let mut checks = Vec::new();
    checks.push(client_check(facts));
    let (daemon, protocol) = daemon_checks(facts);
    checks.push(daemon);
    checks.push(protocol);
    checks.push(binary_check(facts));
    checks.push(config_check(facts));
    checks.push(network_check(facts));
    checks.push(tools_check(facts));
    checks
}

fn client_check(facts: &Facts) -> Check {
    Check::new(
        Level::Ok,
        "client",
        format!(
            "{} protocol {} {}",
            facts.client_build, facts.client_protocol, facts.client_exe
        ),
    )
}

fn daemon_checks(facts: &Facts) -> (Check, Check) {
    let Some(hello) = facts.hello.as_ref() else {
        return (
            Check::new(
                Level::Fail,
                "daemon",
                format!(
                    "not reachable on {}; start it with any `eix` command",
                    facts.socket
                ),
            ),
            Check::new(Level::Warn, "protocol", "unknown until the daemon answers"),
        );
    };
    let daemon = Check::new(
        Level::Ok,
        "daemon",
        format!(
            "eixd {} pid {} on {}",
            if hello.build.is_empty() {
                hello.version.as_str()
            } else {
                hello.build.as_str()
            },
            hello.pid,
            facts.socket
        ),
    );
    let protocol = if hello.protocol == facts.client_protocol {
        Check::new(
            Level::Ok,
            "protocol",
            format!("both speak protocol {}", hello.protocol),
        )
    } else {
        Check::new(
            Level::Fail,
            "protocol",
            format!(
                "client speaks {} but the daemon speaks {}; {}",
                facts.client_protocol,
                hello.protocol,
                if hello.protocol > facts.client_protocol {
                    "upgrade the client"
                } else {
                    "restart the daemon"
                }
            ),
        )
    };
    (daemon, protocol)
}

/// Does the `eixd` file on disk still match the process that is running?
fn binary_check(facts: &Facts) -> Check {
    let Some(hello) = facts.hello.as_ref() else {
        return Check::new(
            Level::Warn,
            "binary",
            format!(
                "cannot compare while the daemon is down ({})",
                facts.disk_daemon_path
            ),
        );
    };
    let mut mismatches = Vec::new();
    if hello.build.is_empty() {
        // Not fatal for the handshake (older daemons omit the field), but
        // `doctor` cannot prove which binary is running and has to say so.
        mismatches.push("the daemon reports no build id (older eixd)".to_string());
    }
    if !hello.build.is_empty()
        && crate::version::short(&hello.build) != crate::version::short(&facts.client_build)
    {
        mismatches.push(format!(
            "daemon build {} differs from client {}",
            crate::version::short(&hello.build),
            crate::version::short(&facts.client_build)
        ));
    }
    let daemon_exe = if hello.exe.is_empty() {
        facts.disk_daemon_path.as_str()
    } else {
        hello.exe.as_str()
    };
    if !hello.sha256.is_empty() {
        match facts.disk_daemon_sha.as_deref() {
            Some(sha) if sha != hello.sha256 => mismatches.push(format!(
                "{daemon_exe} on disk changed since the daemon started; restart it"
            )),
            None => mismatches.push(format!("cannot read {daemon_exe} to compare")),
            _ => {}
        }
    }
    if mismatches.is_empty() {
        Check::new(
            Level::Ok,
            "binary",
            format!("{daemon_exe} matches the running daemon"),
        )
    } else {
        Check::new(Level::Warn, "binary", mismatches.join("; "))
    }
}

fn config_check(facts: &Facts) -> Check {
    let Some(hello) = facts.hello.as_ref() else {
        return Check::new(
            Level::Warn,
            "config",
            format!("{} (daemon not running)", facts.config_path),
        );
    };
    // Prefer the daemon's own load timestamp; fall back to the process start
    // time from /proc so a daemon from before this field is still checked.
    let (reference, source) = if hello.config_loaded_at_ms > 0 {
        (Some(hello.config_loaded_at_ms), "config load")
    } else {
        (process_start_ms(hello.pid), "process start")
    };
    let Some(reference) = reference else {
        return Check::new(
            Level::Warn,
            "config",
            format!(
                "the daemon does not report when it loaded config and /proc/{} is unreadable; restart it to verify {}",
                hello.pid, facts.config_path
            ),
        );
    };
    if config_is_stale(facts.config_mtime_ms, reference) {
        return Check::new(
            Level::Warn,
            "config",
            format!(
                "{} is newer than the daemon's {source} (mtime {} > {}); restart the daemon to apply it",
                facts.config_path,
                facts.config_mtime_ms.unwrap_or(0),
                reference
            ),
        );
    }
    Check::new(
        Level::Ok,
        "config",
        format!("{} written before the daemon's {source}", facts.config_path),
    )
}

fn network_check(facts: &Facts) -> Check {
    let value = if facts.sandbox_network { "on" } else { "off" };
    Check::new(
        Level::Ok,
        "network",
        format!("sandbox network {value} from {}", facts.network_source),
    )
}

fn tools_check(facts: &Facts) -> Check {
    let mut missing = Vec::new();
    if !facts.bwrap {
        missing.push("bwrap");
    }
    if !facts.python3 {
        missing.push("python3");
    }
    if missing.is_empty() {
        Check::new(Level::Ok, "sandbox", "bwrap and python3 available")
    } else {
        Check::new(
            Level::Warn,
            "sandbox",
            format!(
                "missing {}; sandboxed commands may be limited",
                missing.join(", ")
            ),
        )
    }
}

/// Non-zero when anything needs attention. Warnings are problems too: a stale
/// config means the running policy is not the one on disk.
pub fn exit_code(checks: &[Check]) -> u8 {
    if checks.iter().any(|check| check.level != Level::Ok) {
        1
    } else {
        0
    }
}

/// Build checks from a loaded config plus the paths it was assembled from.
pub fn facts_from_config(
    config: &Config,
    config_path: &Path,
    client_build: String,
    client_protocol: u32,
) -> Facts {
    let project = config
        .watch_paths
        .iter()
        .find(|path| path.ends_with(".eix/config.toml"))
        .cloned();
    Facts {
        client_build,
        client_protocol,
        client_exe: std::env::current_exe()
            .map(|exe| exe.display().to_string())
            .unwrap_or_default(),
        client_sha: std::env::current_exe()
            .ok()
            .and_then(|exe| sha256_file(&exe)),
        socket: String::new(),
        config_path: config_path.display().to_string(),
        config_mtime_ms: mtime_ms(config_path),
        sandbox_network: config.tools.sandbox_network,
        network_source: network_source(config.explicit_path.as_deref(), project.as_deref())
            .to_string(),
        bwrap: crate::sandbox::bwrap_available(),
        python3: on_path("python3"),
        disk_daemon_path: String::new(),
        disk_daemon_sha: None,
        hello: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PROTOCOL_VERSION;
    use serde_json::json;

    fn hello(build: &str, protocol: u32, loaded_at_ms: u64) -> HelloResult {
        serde_json::from_value(json!({
            "protocol": protocol,
            "version": build,
            "pid": 139980,
            "model": "test",
            "base_url": "http://127.0.0.1:9/v1",
            "sessions": 2,
            "build": build,
            "config_path": "/home/me/.config/eix/config.toml",
            "config_loaded_at_ms": loaded_at_ms,
            "started_at_ms": loaded_at_ms,
            "exe": "/usr/local/bin/eixd",
            "sha256": "aaaa",
        }))
        .unwrap()
    }

    fn facts() -> Facts {
        Facts {
            client_build: "0.0.0+347ca84 2026-11-24".to_string(),
            client_protocol: PROTOCOL_VERSION,
            client_exe: "/usr/local/bin/eix".to_string(),
            client_sha: Some("cccc".to_string()),
            socket: "/run/user/1000/eix.sock".to_string(),
            config_path: "/home/me/.config/eix/config.toml".to_string(),
            config_mtime_ms: Some(1_000),
            sandbox_network: false,
            network_source: "global config or default".to_string(),
            bwrap: true,
            python3: true,
            disk_daemon_path: "/usr/local/bin/eixd".to_string(),
            disk_daemon_sha: Some("aaaa".to_string()),
            hello: Some(hello("0.0.0+347ca84 2026-11-24", PROTOCOL_VERSION, 2_000)),
        }
    }

    #[test]
    fn a_healthy_daemon_passes_every_check_and_exits_zero() {
        let facts = facts();
        let checks = checks(&facts);
        assert_eq!(exit_code(&checks), 0, "{checks:#?}");
        assert!(
            checks.iter().all(|check| check.level == Level::Ok),
            "{checks:#?}"
        );
        let text: Vec<String> = checks.iter().map(Check::line).collect();
        assert!(text[0].starts_with("ok    client"), "{text:#?}");
        assert!(
            text.iter()
                .any(|line| line.starts_with("ok") && line.contains("both speak protocol 1")),
            "{text:#?}"
        );
        assert!(
            text.iter()
                .any(|line| line.contains("sandbox network off from global")),
            "{text:#?}"
        );
    }

    #[test]
    fn a_missing_daemon_fails_the_run() {
        let mut facts = facts();
        facts.hello = None;
        let checks = checks(&facts);
        assert_eq!(exit_code(&checks), 1);
        let daemon = checks.iter().find(|check| check.label == "daemon").unwrap();
        assert_eq!(daemon.level, Level::Fail);
        assert!(daemon.message.contains("not reachable"), "{daemon:?}");
        assert!(daemon.line().starts_with("fail"), "{}", daemon.line());
    }

    #[test]
    fn a_config_written_after_the_reload_warns() {
        let mut facts = facts();
        facts.config_mtime_ms = Some(3_000);
        facts.hello = Some(hello("0.0.0+347ca84 2026-11-24", PROTOCOL_VERSION, 2_000));
        let checks = checks(&facts);
        assert_eq!(exit_code(&checks), 1);
        let config = checks.iter().find(|check| check.label == "config").unwrap();
        assert_eq!(config.level, Level::Warn);
        assert!(config.message.contains("restart the daemon"), "{config:?}");
        assert!(
            config.message.contains("config load (mtime 3000 > 2000)"),
            "{config:?}"
        );
    }

    #[test]
    fn an_old_daemon_binary_is_reported() {
        let mut facts = facts();
        facts.disk_daemon_sha = Some("bbbb".to_string());
        let checks = checks(&facts);
        let binary = checks.iter().find(|check| check.label == "binary").unwrap();
        assert_eq!(binary.level, Level::Warn);
        assert!(binary.message.contains("changed since the daemon started"));
    }

    #[test]
    fn a_newer_client_protocol_fails_with_a_restart_hint() {
        let mut facts = facts();
        facts.client_protocol = PROTOCOL_VERSION + 1;
        let checks = checks(&facts);
        assert_eq!(exit_code(&checks), 1);
        let protocol = checks
            .iter()
            .find(|check| check.label == "protocol")
            .unwrap();
        assert_eq!(protocol.level, Level::Fail);
        assert!(
            protocol.message.contains("restart the daemon"),
            "{protocol:?}"
        );
    }

    #[test]
    fn missing_sandbox_tools_are_a_warning() {
        let mut facts = facts();
        facts.python3 = false;
        facts.bwrap = false;
        let checks = checks(&facts);
        let tools = checks
            .iter()
            .find(|check| check.label == "sandbox")
            .unwrap();
        assert_eq!(tools.level, Level::Warn);
        assert!(tools.message.contains("bwrap, python3"), "{tools:?}");
    }

    #[test]
    fn network_source_names_the_layer_that_wins() {
        let dir = std::env::temp_dir().join(format!("eix-doctor-net-{}", std::process::id()));
        let project = dir.join(".eix/config.toml");
        std::fs::create_dir_all(project.parent().unwrap()).unwrap();
        assert_eq!(
            network_source(None, Some(&project)),
            "global config or default"
        );
        std::fs::write(&project, "[tools]\nsandbox_network = false\n").unwrap();
        assert_eq!(network_source(None, Some(&project)), "project file");
        assert_eq!(
            network_source(Some(&project), Some(&project)),
            "explicit --config"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn config_staleness_needs_a_loaded_timestamp() {
        assert!(config_is_stale(Some(10), 5));
        assert!(!config_is_stale(Some(5), 5));
        assert!(!config_is_stale(None, 5));
        assert!(
            !config_is_stale(Some(10), 0),
            "unset timestamp is not evidence"
        );
    }
}
