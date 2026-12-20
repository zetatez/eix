//! Build identity and client/daemon handshake diagnosis.
//!
//! `env!("CARGO_PKG_VERSION")` alone cannot tell two installs apart: the
//! workspace version is a fixed placeholder and every `make install` of the
//! same commit produces the same string. Crates that need to identify their
//! own binary call [`crate::build_version!`], which reads the
//! `EIX_BUILD_SHA` / `EIX_BUILD_DIRTY` / `EIX_BUILD_DATE` variables written by
//! their `build.rs`. Everything here is pure so the format and the handshake
//! rules are unit-tested without a daemon.

use crate::protocol::HelloResult;

/// Compose `<package>+<sha>[-dirty] <date>`.
///
/// The date is separated by a space on purpose: the part before it is valid
/// semver build metadata (`0.0.0+347ca84-dirty`), so tools that parse the
/// version keep working, while the date stays available to humans and to
/// `eix doctor`. A missing sha becomes `unknown`; a missing date is omitted.
pub fn compose(package: &str, sha: &str, dirty: &str, date: &str) -> String {
    let sha = sha.trim();
    let sha = if sha.is_empty() { "unknown" } else { sha };
    let dirty = matches!(dirty.trim(), "1" | "true" | "dirty");
    let date = date.trim();
    let mut out = format!("{package}+{sha}");
    if dirty {
        out.push_str("-dirty");
    }
    if !date.is_empty() {
        out.push(' ');
        out.push_str(date);
    }
    out
}

/// The version without the build date, for equality checks.
pub fn short(build: &str) -> &str {
    build.split_whitespace().next().unwrap_or(build)
}

/// The git short sha inside a build string, when it is not `unknown`.
pub fn sha(build: &str) -> Option<&str> {
    let rest = short(build).split_once('+')?.1;
    let sha = rest.split('-').next().unwrap_or(rest);
    (!sha.is_empty() && sha != "unknown").then_some(sha)
}

/// Whether the working tree was dirty when this binary was built.
pub fn is_dirty(build: &str) -> bool {
    short(build).split_once('+').is_some_and(|(_, rest)| {
        rest.split_once('-')
            .is_some_and(|(_, suffix)| suffix.starts_with("dirty"))
    })
}

/// The build date, when the binary was built by a crate with `build.rs`.
pub fn date(build: &str) -> Option<&str> {
    build.split_whitespace().nth(1)
}

/// Compatibility of one client with one daemon, from the `hello` reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Handshake {
    /// Same protocol and the same build identity.
    Match,
    /// The daemon answered, but its reply carries no build string because it
    /// was built before this field existed. The protocol still has to match.
    DaemonBuildUnknown,
    /// The wire protocol differs; a missing field cannot explain that.
    Protocol {
        client: u32,
        daemon: u32,
        daemon_newer: bool,
    },
    /// Both sides speak the protocol but were built from different code.
    Build { client: String, daemon: String },
}

/// Compare the local client with the daemon's `hello` reply.
///
/// A missing `build` field on the daemon is not an error: older daemons omit
/// it, and the protocol comparison still runs. Anything that does differ is
/// returned so the caller can print an actionable line instead of degrading
/// silently.
pub fn handshake(client_protocol: u32, client_build: &str, hello: &HelloResult) -> Handshake {
    if hello.protocol != client_protocol {
        return Handshake::Protocol {
            client: client_protocol,
            daemon: hello.protocol,
            daemon_newer: hello.protocol > client_protocol,
        };
    }
    if hello.build.trim().is_empty() {
        return Handshake::DaemonBuildUnknown;
    }
    if short(client_build) != short(&hello.build) {
        return Handshake::Build {
            client: short(client_build).to_string(),
            daemon: short(&hello.build).to_string(),
        };
    }
    Handshake::Match
}

/// A handshake result turned into what the user should do about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnosis {
    pub headline: String,
    pub action: Option<String>,
    /// True when only a restart of the daemon is involved, not a reinstall.
    pub restart_daemon: bool,
}

impl Diagnosis {
    fn healthy() -> Self {
        Self {
            headline: "client and daemon builds match".to_string(),
            action: None,
            restart_daemon: false,
        }
    }
}

/// Describe a mismatch and the command that fixes it.
///
/// `config_stale` is `Some(true)` when the daemon loaded its configuration
/// before the config file was last written. That case is checked even when the
/// builds match: it is the "UI shows blocked until the daemon is restarted"
/// situation, where an old process still runs the old policy.
pub fn diagnose(
    client_protocol: u32,
    client_build: &str,
    hello: &HelloResult,
    config_stale: Option<bool>,
) -> Diagnosis {
    match handshake(client_protocol, client_build, hello) {
        Handshake::Protocol {
            client,
            daemon,
            daemon_newer,
        } => {
            let (headline, action) = if daemon_newer {
                (
                    format!(
                        "the daemon speaks protocol {daemon} but this client speaks {client}; the daemon is newer"
                    ),
                    "upgrade the client (`make install`) or run `eix --version` to check the binary on PATH",
                )
            } else {
                (
                    format!(
                        "this client speaks protocol {client} but the daemon speaks {daemon}; the client is newer"
                    ),
                    "restart the daemon so it picks up the new binary (`systemctl --user restart eixd` if you run one, otherwise kill it and reconnect)",
                )
            };
            Diagnosis {
                headline,
                action: Some(action.to_string()),
                restart_daemon: !daemon_newer,
            }
        }
        Handshake::Build { client, daemon } => Diagnosis {
            headline: format!("client {client} and daemon {daemon} are different builds"),
            action: Some(
                "restart the daemon (it is still running the binary it started with); if that does not help, reinstall both with `make install`"
                    .to_string(),
            ),
            restart_daemon: true,
        },
        Handshake::DaemonBuildUnknown => {
            let restart = config_stale == Some(true);
            Diagnosis {
                headline: "the daemon did not report a build id (older eixd)".to_string(),
                action: Some(if restart {
                    "restart the daemon; it also loaded the configuration before the file changed"
                        .to_string()
                } else {
                    "restart the daemon after upgrading so build ids can be compared".to_string()
                }),
                restart_daemon: true,
            }
        }
        Handshake::Match if config_stale == Some(true) => Diagnosis {
            headline: "client and daemon match, but the daemon loaded an older configuration".to_string(),
            action: Some(
                "restart the daemon to apply the current config; `eix doctor` prints the file and timestamps"
                    .to_string(),
            ),
            restart_daemon: true,
        },
        Handshake::Match => Diagnosis::healthy(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hello(protocol: u32, build: &str) -> HelloResult {
        HelloResult {
            protocol,
            version: "0.0.0".to_string(),
            pid: 1,
            model: "test".to_string(),
            base_url: "http://127.0.0.1:9/v1".to_string(),
            sessions: 0,
            max_parallel_subagents: crate::DEFAULT_MAX_PARALLEL_SUBAGENTS,
            build: build.to_string(),
            config_path: String::new(),
            config_loaded_at_ms: 0,
            started_at_ms: 0,
            exe: String::new(),
            sha256: String::new(),
        }
    }

    #[test]
    fn build_version_carries_the_commit_and_the_date() {
        assert_eq!(
            compose("0.0.0", "347ca84", "0", "2026-11-24"),
            "0.0.0+347ca84 2026-11-24"
        );
        assert_eq!(
            compose("0.0.0", "347ca84", "1", "2026-11-24"),
            "0.0.0+347ca84-dirty 2026-11-24"
        );
        // A tarball build without git still produces a usable string.
        assert_eq!(compose("1.2.3", "", "0", ""), "1.2.3+unknown");
        assert_eq!(sha("0.0.0+347ca84-dirty 2026-11-24"), Some("347ca84"));
        assert_eq!(sha("0.0.0+unknown"), None);
        assert!(is_dirty("0.0.0+347ca84-dirty 2026-11-24"));
        assert!(!is_dirty("0.0.0+347ca84 2026-11-24"));
        assert_eq!(date("0.0.0+347ca84 2026-11-24"), Some("2026-11-24"));
        assert_eq!(
            short("0.0.0+347ca84-dirty 2026-11-24"),
            "0.0.0+347ca84-dirty"
        );
    }

    #[test]
    fn matching_builds_and_protocol_are_healthy() {
        let reply = hello(1, "0.0.0+347ca84 2026-11-24");
        assert_eq!(
            handshake(1, "0.0.0+347ca84 2026-11-24", &reply),
            Handshake::Match
        );
        // A dirty tree contains code the daemon does not have, so it is a
        // different build even though the commit sha matches.
        assert_eq!(
            handshake(1, "0.0.0+347ca84-dirty 2026-11-24", &reply),
            Handshake::Build {
                client: "0.0.0+347ca84-dirty".to_string(),
                daemon: "0.0.0+347ca84".to_string()
            }
        );
        let diagnosis = diagnose(1, "0.0.0+347ca84 2026-11-24", &reply, Some(false));
        assert!(diagnosis.action.is_none(), "{diagnosis:?}");
        assert!(diagnosis.headline.contains("match"));
    }

    #[test]
    fn newer_daemon_names_the_client_upgrade() {
        let reply = hello(2, "0.0.0+aaaaaaa 2026-11-24");
        let diagnosis = diagnose(1, "0.0.0+bbbbbbb 2026-11-24", &reply, None);
        assert!(!diagnosis.restart_daemon);
        assert!(
            diagnosis.headline.contains("daemon is newer"),
            "{diagnosis:?}"
        );
        assert!(
            diagnosis
                .action
                .as_deref()
                .unwrap()
                .contains("upgrade the client"),
            "{diagnosis:?}"
        );
    }

    #[test]
    fn newer_client_asks_for_a_daemon_restart() {
        let reply = hello(1, "0.0.0+aaaaaaa 2026-11-24");
        let diagnosis = diagnose(2, "0.0.0+bbbbbbb 2026-11-24", &reply, None);
        assert!(diagnosis.restart_daemon);
        assert!(
            diagnosis.headline.contains("client is newer"),
            "{diagnosis:?}"
        );
        assert!(
            diagnosis
                .action
                .as_deref()
                .unwrap()
                .contains("restart the daemon"),
            "{diagnosis:?}"
        );
    }

    #[test]
    fn different_builds_on_one_protocol_are_called_out() {
        let reply = hello(1, "0.0.0+aaaaaaa 2026-11-24");
        assert_eq!(
            handshake(1, "0.0.0+bbbbbbb 2026-11-24", &reply),
            Handshake::Build {
                client: "0.0.0+bbbbbbb".to_string(),
                daemon: "0.0.0+aaaaaaa".to_string()
            }
        );
        let diagnosis = diagnose(1, "0.0.0+bbbbbbb 2026-11-24", &reply, None);
        assert!(diagnosis.restart_daemon);
        assert!(diagnosis.headline.contains("different builds"));
    }

    #[test]
    fn an_old_daemon_without_a_build_field_is_not_a_mismatch() {
        let mut reply = hello(1, "");
        reply.version = "0.0.0".to_string();
        assert_eq!(
            handshake(1, "0.0.0+bbbbbbb", &reply),
            Handshake::DaemonBuildUnknown
        );
        let diagnosis = diagnose(1, "0.0.0+bbbbbbb", &reply, None);
        assert!(diagnosis.action.is_some());
        assert!(diagnosis.headline.contains("older eixd"));
    }

    #[test]
    fn a_stale_config_is_reported_even_when_builds_match() {
        let reply = hello(1, "0.0.0+347ca84 2026-11-24");
        let diagnosis = diagnose(1, "0.0.0+347ca84 2026-11-24", &reply, Some(true));
        assert!(diagnosis.restart_daemon);
        assert!(
            diagnosis.headline.contains("older configuration"),
            "{diagnosis:?}"
        );
        assert!(
            diagnosis
                .action
                .as_deref()
                .unwrap()
                .contains("restart the daemon"),
            "{diagnosis:?}"
        );
    }

    #[test]
    fn protocol_mismatch_does_not_depend_on_build_ids() {
        let reply = hello(3, "");
        let diagnosis = diagnose(1, "0.0.0+bbbbbbb", &reply, None);
        assert!(
            diagnosis.headline.contains("daemon is newer"),
            "{diagnosis:?}"
        );
    }
}
