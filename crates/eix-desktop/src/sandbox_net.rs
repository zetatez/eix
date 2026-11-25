//! What the sandbox's network switch *actually* does right now, and why.
//!
//! The daemon does not report `tools.sandbox_network` in `hello`, so the window
//! runs the same merge the daemon runs (`Config::load_for`) and says the value
//! came from the config on disk. When it started, `hello` does report, so the
//! "would a restart change anything" test uses the daemon's own number rather
//! than guessing from `/proc`. Every decision here is a pure function of
//! already-read inputs, so the three displays can be tested without touching
//! the filesystem.

use std::path::PathBuf;
use std::time::{Duration, SystemTime};

/// Which layer produced the effective `tools.sandbox_network`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// No file sets the key; the crate default (`true`) applies.
    Builtin,
    /// A config file sets it at this 1-based line.
    File {
        path: PathBuf,
        line: usize,
        /// A project `.eix/config.toml` rather than the global file.
        project: bool,
    },
}

/// One already-read config layer, in the order they merge.
pub struct Layer {
    pub path: PathBuf,
    pub text: String,
    /// Project layers may only tighten: a `true` there is stripped by the
    /// loader, so it cannot be the reason the switch is on.
    pub project: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxNet {
    pub effective: bool,
    pub source: Source,
    /// The config file is newer than the daemon process, so the running daemon
    /// may still be using the old value.
    pub config_is_newer: bool,
}

/// The nearest layer that sets the key wins, mirroring the loader's merge:
/// global first, then ancestor project files outermost to nearest.
///
/// A project layer's `true` is ignored because the loader strips it.
pub fn locate(layers: &[Layer]) -> Option<Source> {
    let mut found = None;
    for layer in layers {
        let Some((line, value)) = scan_key(&layer.text) else {
            continue;
        };
        if layer.project && value {
            continue;
        }
        found = Some(Source::File {
            path: layer.path.clone(),
            line,
            project: layer.project,
        });
    }
    found
}

/// Find `tools.sandbox_network` and its boolean value.
///
/// This locates a line; it does not merge layers — the effective value still
/// comes from `Config::load_for`, so there is only one parser.
fn scan_key(text: &str) -> Option<(usize, bool)> {
    let mut table = String::new();
    for (index, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.starts_with('[') && line.ends_with(']') {
            table = line
                .trim_matches(|c| c == '[' || c == ']')
                .trim()
                .to_string();
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let dotted = key == "tools.sandbox_network";
        let bare = key == "sandbox_network" && table == "tools";
        if !dotted && !bare {
            continue;
        }
        let value = value.split('#').next().unwrap_or("").trim();
        let value = value.trim_matches('"').trim_matches('\'').trim();
        return Some((index + 1, value == "true"));
    }
    None
}

pub fn state(
    effective: bool,
    source: Source,
    config_mtime: Option<SystemTime>,
    daemon_start: Option<SystemTime>,
) -> SandboxNet {
    let config_is_newer = match (config_mtime, daemon_start) {
        (Some(config), Some(daemon)) => config > daemon,
        _ => false,
    };
    SandboxNet {
        effective,
        source,
        config_is_newer,
    }
}

/// One line for the footer; the full explanation lives in its tooltip.
pub fn headline(state: &SandboxNet) -> &'static str {
    if state.effective {
        "net ●"
    } else {
        "net ×"
    }
}

/// The actionable sentence, naming the exact line that disabled the switch.
pub fn describe(state: &SandboxNet) -> String {
    if state.effective {
        return "sandbox network: allowed (from the config on disk)".to_string();
    }
    let where_ = match &state.source {
        Source::Builtin => "built-in default".to_string(),
        Source::File {
            path,
            line,
            project,
        } => {
            let kind = if *project {
                "project config"
            } else {
                "global config"
            };
            format!("the {kind} {}:{line} = false", path.display())
        }
    };
    if state.config_is_newer {
        format!(
            "sandbox network: blocked — disabled at {where_} (config on disk); this file changed \
             after eixd started, so restart eixd to apply"
        )
    } else {
        format!(
            "sandbox network: blocked — disabled at {where_} (config on disk); \
             set tools.sandbox_network = true in that file"
        )
    }
}

/// Read the config once and describe what the sandbox network switch does now.
///
/// Call this on connect/reconnect and on an explicit refresh only: it stats the
/// config and the daemon process, which must not happen per frame.
pub fn observe(
    config: Option<&std::path::Path>,
    cwd: &std::path::Path,
    daemon_started_ms: Option<u64>,
) -> SandboxNet {
    // The loader's own merge decides the value; this only names the line.
    let effective = eix_core::Config::load_for(config, cwd)
        .map(|config| config.tools.sandbox_network)
        .unwrap_or(true);

    let mut layers: Vec<Layer> = Vec::new();
    let global = match config {
        Some(path) => path.to_path_buf(),
        None => eix_core::config::default_config_path(),
    };
    if let Ok(text) = std::fs::read_to_string(&global) {
        layers.push(Layer {
            path: global.clone(),
            text,
            project: false,
        });
    }
    // Only an implicit config picks up project layers.
    if config.is_none() {
        let mut dirs: Vec<&std::path::Path> = cwd.ancestors().collect();
        dirs.reverse();
        for dir in dirs {
            let candidate = dir.join(".eix").join("config.toml");
            if let Ok(text) = std::fs::read_to_string(&candidate) {
                layers.push(Layer {
                    path: candidate,
                    text,
                    project: true,
                });
            }
        }
    }

    let source = locate(&layers).unwrap_or(Source::Builtin);
    let config_mtime = match &source {
        Source::File { path, .. } => std::fs::metadata(path).and_then(|m| m.modified()).ok(),
        Source::Builtin => None,
    };
    state(
        effective,
        source,
        config_mtime,
        daemon_started_ms.map(from_unix_ms),
    )
}

/// Convert Unix milliseconds to `SystemTime`.
fn from_unix_ms(ms: u64) -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_millis(ms)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn at(secs: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(secs)
    }

    fn layer(path: &str, text: &str, project: bool) -> Layer {
        Layer {
            path: PathBuf::from(path),
            text: text.to_string(),
            project,
        }
    }

    /// A switched-on sandbox says so and cites nothing.
    #[test]
    fn allowed_renders_allowed() {
        let state = state(true, Source::Builtin, Some(at(100)), Some(at(50)));
        assert_eq!(
            describe(&state),
            "sandbox network: allowed (from the config on disk)"
        );
        assert_eq!(headline(&state), "net ●");
    }

    /// Disabled in a file newer than the daemon: name the line, ask for a restart.
    #[test]
    fn newer_config_asks_for_a_restart_and_names_the_path() {
        let source = Source::File {
            path: PathBuf::from("/home/me/.config/eix/config.toml"),
            line: 181,
            project: false,
        };
        let state = state(false, source, Some(at(200)), Some(at(100)));
        let text = describe(&state);
        assert!(text.contains("restart eixd to apply"), "{text}");
        assert!(text.contains("the global config"), "{text}");
        assert!(
            text.contains("/home/me/.config/eix/config.toml:181 = false"),
            "{text}"
        );
        assert!(text.contains("config on disk"), "{text}");
        assert_eq!(headline(&state), "net ×");
    }

    /// Disabled and already in effect: the line is the fix, with no restart hint.
    #[test]
    fn stale_config_points_at_the_key_without_restart() {
        let source = Source::File {
            path: PathBuf::from("/home/me/.config/eix/config.toml"),
            line: 181,
            project: false,
        };
        let state = state(false, source, Some(at(50)), Some(at(100)));
        let text = describe(&state);
        assert!(
            text.contains("/home/me/.config/eix/config.toml:181 = false"),
            "{text}"
        );
        assert!(text.contains("set tools.sandbox_network = true"), "{text}");
        assert!(text.contains("config on disk"), "{text}");
        assert!(!text.contains("restart"), "{text}");
    }

    /// A project layer is named as such, so the fix lands in the right file.
    #[test]
    fn a_project_layer_is_labelled_as_the_project_config() {
        let source = Source::File {
            path: PathBuf::from("/work/app/.eix/config.toml"),
            line: 7,
            project: true,
        };
        let state = state(false, source, Some(at(50)), Some(at(100)));
        let text = describe(&state);
        assert!(text.contains("the project config"), "{text}");
        assert!(
            text.contains("/work/app/.eix/config.toml:7 = false"),
            "{text}"
        );
        assert!(!text.contains("restart"), "{text}");
    }

    /// The nearest layer wins, and a project's `true` cannot switch it on
    /// because the loader strips that widening.
    #[test]
    fn nearest_layer_wins_and_project_true_is_ignored() {
        let layers = vec![
            layer(
                "/g/config.toml",
                "[tools]\nsandbox_network = false\n",
                false,
            ),
            layer(
                "/w/.eix/config.toml",
                "[tools]\nsandbox_network = true\n",
                true,
            ),
        ];
        assert_eq!(
            locate(&layers),
            Some(Source::File {
                path: PathBuf::from("/g/config.toml"),
                line: 2,
                project: false,
            })
        );

        let tighter = vec![
            layer("/g/config.toml", "[tools]\nsandbox_network = true\n", false),
            layer(
                "/w/.eix/config.toml",
                "[tools]\nsandbox_network = false\n",
                true,
            ),
        ];
        assert_eq!(
            locate(&tighter),
            Some(Source::File {
                path: PathBuf::from("/w/.eix/config.toml"),
                line: 2,
                project: true,
            })
        );
    }

    /// A dotted key and a commented value are both located correctly.
    #[test]
    fn locates_dotted_keys_and_ignores_comments_after_the_value() {
        let layers = vec![layer(
            "/g/config.toml",
            "tools.sandbox_network = false  # off on purpose\n",
            false,
        )];
        assert_eq!(
            locate(&layers),
            Some(Source::File {
                path: PathBuf::from("/g/config.toml"),
                line: 1,
                project: false,
            })
        );
        // A key under the wrong table is not this key.
        let wrong = vec![layer(
            "/g/config.toml",
            "[web]\nsandbox_network = false\n",
            false,
        )];
        assert_eq!(locate(&wrong), None);
    }
}
