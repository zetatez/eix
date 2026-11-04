//! Open the eix configuration in the user's editor.
//!
//! eix is a full-screen program on the terminal it was started from, so
//! `/config` has to put the editor somewhere that terminal can host: in place
//! on a plain TTY, and as a fresh window when eix runs inside tmux or a
//! terminal emulator whose CLI can open one. Detection trusts only the
//! variables those programs set themselves, so an SSH session reporting
//! `TERM=xterm-256color` still hands over the current terminal instead of
//! launching a stray xterm.

use std::path::{Path, PathBuf};
use std::process::Command;

/// Body of a config file eix creates on demand. Every option has a default, so
/// an empty file is already valid; the header only says where to look.
const STARTER: &str = "\
# eix configuration. Every option has a default, so uncomment what you change.
# Full reference: https://github.com/zetatez/eix/blob/master/config.tmpl.toml

";

/// `$VISUAL`, `$EDITOR`, or `nvim`, split into a program and its flags.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Editor {
    program: String,
    args: Vec<String>,
}

impl Editor {
    pub(super) fn from_env(get: impl Fn(&str) -> Option<String>) -> Self {
        // A blank `$VISUAL` is not a choice, so trim before falling back:
        // otherwise an exported-but-empty variable would mask `$EDITOR`.
        let raw = ["VISUAL", "EDITOR"]
            .iter()
            .filter_map(|key| get(key))
            .map(|value| value.trim().to_string())
            .find(|value| !value.is_empty())
            .unwrap_or_else(|| "nvim".to_string());
        Self::parse(&raw)
    }

    fn parse(raw: &str) -> Self {
        let mut parts = raw.split_whitespace();
        Self {
            program: parts.next().unwrap_or("nvim").to_string(),
            args: parts.map(str::to_string).collect(),
        }
    }

    /// The editor as an argv tail: program, its flags, then the file.
    fn command_line(&self, path: &Path) -> Vec<String> {
        let mut line = Vec::with_capacity(self.args.len() + 2);
        line.push(self.program.clone());
        line.extend(self.args.iter().cloned());
        line.push(path.display().to_string());
        line
    }
}

/// The terminal eix can host an editor window in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum HostTerminal {
    /// No window to open: the editor takes over the terminal eix draws on.
    InPlace,
    Tmux,
    Kitty,
    WezTerm,
    Ghostty,
    Alacritty,
    Foot,
    Konsole,
    GnomeTerminal,
}

impl HostTerminal {
    pub(super) fn detect() -> Self {
        Self::from_env(|key| std::env::var(key).ok())
    }

    fn from_env(get: impl Fn(&str) -> Option<String>) -> Self {
        let has = |key: &str| get(key).is_some_and(|value| !value.is_empty());
        let program = get("TERM_PROGRAM").unwrap_or_default().to_ascii_lowercase();
        let term = get("TERM").unwrap_or_default().to_ascii_lowercase();
        // A multiplexer runs inside an emulator, so it wins: a new tmux window
        // lands in the session eix is already in, next to the running eix.
        if has("TMUX") {
            return Self::Tmux;
        }
        if has("KITTY_WINDOW_ID") || program == "kitty" {
            return Self::Kitty;
        }
        if has("WEZTERM_PANE") || program == "wezterm" {
            return Self::WezTerm;
        }
        if has("GHOSTTY_RESOURCES_DIR") || program == "ghostty" {
            return Self::Ghostty;
        }
        if has("ALACRITTY_WINDOW_ID") || program == "alacritty" {
            return Self::Alacritty;
        }
        if has("KONSOLE_VERSION") {
            return Self::Konsole;
        }
        if has("GNOME_TERMINAL_SCREEN") {
            return Self::GnomeTerminal;
        }
        if term.starts_with("foot") {
            return Self::Foot;
        }
        Self::InPlace
    }

    /// Where the editor will appear, for the status line.
    fn label(self) -> &'static str {
        match self {
            Self::InPlace => "this terminal",
            Self::Tmux => "a new tmux window",
            Self::Kitty => "a new kitty window",
            Self::WezTerm => "a new WezTerm window",
            Self::Ghostty => "a new Ghostty window",
            Self::Alacritty => "a new Alacritty window",
            Self::Foot => "a new foot window",
            Self::Konsole => "a new Konsole window",
            Self::GnomeTerminal => "a new GNOME Terminal window",
        }
    }

    /// The argv that opens `path` in a fresh window of this terminal, or
    /// `None` when the editor should take over the current terminal instead.
    fn window_command(self, editor: &Editor, path: &Path, cwd: &Path) -> Option<Command> {
        let line = editor.command_line(path);
        let mut command = match self {
            Self::InPlace => return None,
            // `new-window` takes one shell command rather than an argv, so the
            // editor line is quoted back into a single word.
            Self::Tmux => {
                let quoted = line
                    .iter()
                    .map(|arg| shell_quote(arg))
                    .collect::<Vec<_>>()
                    .join(" ");
                let mut command = Command::new("tmux");
                command.arg("new-window").arg("-c").arg(cwd).arg(quoted);
                command
            }
            Self::Kitty => {
                let mut command = Command::new("kitty");
                command.arg("--directory").arg(cwd).args(&line);
                command
            }
            Self::WezTerm => {
                let mut command = Command::new("wezterm");
                command.arg("start").arg("--cwd").arg(cwd).args(&line);
                command
            }
            Self::Ghostty => {
                let mut command = Command::new("ghostty");
                command.arg("-e").args(&line);
                command
            }
            Self::Alacritty => {
                let mut command = Command::new("alacritty");
                command
                    .arg("--working-directory")
                    .arg(cwd)
                    .arg("-e")
                    .args(&line);
                command
            }
            Self::Foot => {
                let mut command = Command::new("foot");
                command
                    .arg(format!("--working-directory={}", cwd.display()))
                    .args(&line);
                command
            }
            Self::Konsole => {
                let mut command = Command::new("konsole");
                command.arg("--workdir").arg(cwd).arg("-e").args(&line);
                command
            }
            Self::GnomeTerminal => {
                let mut command = Command::new("gnome-terminal");
                command
                    .arg(format!("--working-directory={}", cwd.display()))
                    .arg("--")
                    .args(&line);
                command
            }
        };
        command.current_dir(cwd);
        Some(command)
    }
}

/// How the editor was launched, so the caller can word the status line.
pub(super) struct Opened {
    /// Where the editor runs, for example "a new tmux window".
    pub target: &'static str,
    /// The editor held the terminal, so it already exited and the edited file
    /// can be re-read now.
    pub finished: bool,
}

/// Open `path` in the user's editor, hosted by the terminal eix runs in.
pub(super) fn open(path: &Path, cwd: &Path) -> anyhow::Result<Opened> {
    let editor = Editor::from_env(|key| std::env::var(key).ok());
    let host = HostTerminal::detect();
    if let Some(mut command) = host.window_command(&editor, path, cwd) {
        if let Ok(mut child) = command.spawn() {
            // The window outlives this call; reap it so eix does not leave a
            // zombie behind once the editor exits.
            std::thread::spawn(move || {
                let _ = child.wait();
            });
            return Ok(Opened {
                target: host.label(),
                finished: false,
            });
        }
        // No usable window: the emulator's CLI is missing from PATH or it is
        // gone. Fall through to the terminal eix already holds.
    }
    super::run_editor(path)?;
    Ok(Opened {
        target: HostTerminal::InPlace.label(),
        finished: true,
    })
}

/// Quote one argv element for a shell command line. Plain words stay bare so
/// the common case reads like the command the user would type.
fn shell_quote(arg: &str) -> String {
    let plain = !arg.is_empty()
        && arg
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./=:@+,".contains(c));
    if plain {
        return arg.to_string();
    }
    format!("'{}'", arg.replace('\'', r"'\''"))
}

/// The `.eix/config.toml` that applies to `cwd`: the nearest ancestor file, or
/// the one eix would create right here when no project config exists yet.
pub(super) fn project_config_file(cwd: &Path) -> PathBuf {
    for dir in cwd.ancestors() {
        let candidate = dir.join(".eix").join("config.toml");
        if candidate.is_file() {
            return candidate;
        }
    }
    cwd.join(".eix").join("config.toml")
}

/// Create `path` (and its parents) with a starter header when it is missing.
/// An existing file is left untouched: this runs before every edit.
pub(super) fn ensure_file(path: &Path) -> std::io::Result<()> {
    if path.is_file() {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, STARTER)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect();
        move |key: &str| map.get(key).cloned()
    }

    fn args(command: &Command) -> Vec<String> {
        command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn visual_wins_over_editor_and_nvim_is_the_default() {
        let both = Editor::from_env(env(&[("VISUAL", "nvim"), ("EDITOR", "vi")]));
        assert_eq!(both.program, "nvim");
        let only = Editor::from_env(env(&[("EDITOR", "  helix  ")]));
        assert_eq!(only.program, "helix");
        assert_eq!(Editor::from_env(env(&[])).program, "nvim");
        // An empty variable is not a choice.
        assert_eq!(
            Editor::from_env(env(&[("VISUAL", "  "), ("EDITOR", "hx")])).program,
            "hx"
        );
    }

    #[test]
    fn the_editor_line_keeps_its_flags_and_ends_with_the_file() {
        let editor = Editor::parse("nvim -u NONE");
        assert_eq!(
            editor.command_line(Path::new("/tmp/config.toml")),
            ["nvim", "-u", "NONE", "/tmp/config.toml"]
        );
    }

    #[test]
    fn a_multiplexer_wins_over_the_emulator_it_runs_inside() {
        assert_eq!(
            HostTerminal::from_env(env(&[
                ("TMUX", "/tmp/tmux-1000/default,42,0"),
                ("KITTY_WINDOW_ID", "3"),
            ])),
            HostTerminal::Tmux
        );
    }

    #[test]
    fn emulators_are_detected_from_their_own_variables() {
        for (pairs, expected) in [
            (&[("KITTY_WINDOW_ID", "3")][..], HostTerminal::Kitty),
            (&[("TERM_PROGRAM", "WezTerm")][..], HostTerminal::WezTerm),
            (
                &[("GHOSTTY_RESOURCES_DIR", "/usr/share/ghostty")][..],
                HostTerminal::Ghostty,
            ),
            (&[("ALACRITTY_WINDOW_ID", "1")][..], HostTerminal::Alacritty),
            (&[("KONSOLE_VERSION", "230801")][..], HostTerminal::Konsole),
            (
                &[("GNOME_TERMINAL_SCREEN", "/org/gnome/terminal")][..],
                HostTerminal::GnomeTerminal,
            ),
            (&[("TERM", "foot-extra")][..], HostTerminal::Foot),
        ] {
            assert_eq!(HostTerminal::from_env(env(pairs)), expected, "{pairs:?}");
        }
    }

    #[test]
    fn a_plain_terminal_hands_over_the_current_one() {
        // SSH and bare consoles report xterm without an emulator to spawn.
        assert_eq!(
            HostTerminal::from_env(env(&[("TERM", "xterm-256color")])),
            HostTerminal::InPlace
        );
        assert_eq!(HostTerminal::from_env(env(&[])), HostTerminal::InPlace);
    }

    #[test]
    fn tmux_gets_one_quoted_shell_word() {
        let editor = Editor::parse("nvim -u NONE");
        let command = HostTerminal::Tmux
            .window_command(
                &editor,
                Path::new("/tmp/my config.toml"),
                Path::new("/work"),
            )
            .expect("tmux window");
        assert_eq!(command.get_program().to_string_lossy(), "tmux");
        assert_eq!(
            args(&command),
            [
                "new-window",
                "-c",
                "/work",
                "nvim -u NONE '/tmp/my config.toml'"
            ]
        );
    }

    #[test]
    fn emulator_windows_get_the_editor_argv_and_the_working_directory() {
        let editor = Editor::parse("nvim");
        let command = HostTerminal::Kitty
            .window_command(&editor, Path::new("/tmp/c.toml"), Path::new("/work"))
            .expect("kitty window");
        assert_eq!(command.get_program().to_string_lossy(), "kitty");
        assert_eq!(
            args(&command),
            ["--directory", "/work", "nvim", "/tmp/c.toml"]
        );
        assert_eq!(command.get_current_dir(), Some(Path::new("/work")));
    }

    #[test]
    fn the_working_terminal_has_no_window_command() {
        assert!(HostTerminal::InPlace
            .window_command(
                &Editor::parse("nvim"),
                Path::new("/tmp/c.toml"),
                Path::new("/w")
            )
            .is_none());
    }

    #[test]
    fn shell_quoting_keeps_plain_words_and_escapes_the_rest() {
        assert_eq!(shell_quote("nvim"), "nvim");
        assert_eq!(shell_quote("/usr/bin/nvim"), "/usr/bin/nvim");
        assert_eq!(shell_quote("/tmp/a b.toml"), "'/tmp/a b.toml'");
        assert_eq!(shell_quote("it's"), r"'it'\''s'");
        assert_eq!(shell_quote(""), "''");
    }

    #[test]
    fn project_config_prefers_the_nearest_ancestor_file() {
        let root = std::env::temp_dir().join(format!("eix-cfg-{}", std::process::id()));
        let nested = root.join("a/b/c");
        std::fs::create_dir_all(&nested).expect("mkdir");
        // Nothing on disk yet: the file eix would create next to the session.
        assert_eq!(
            project_config_file(&nested),
            nested.join(".eix/config.toml")
        );
        std::fs::create_dir_all(root.join("a/.eix")).expect("mkdir");
        std::fs::write(root.join("a/.eix/config.toml"), "").expect("write");
        assert_eq!(
            project_config_file(&nested),
            root.join("a/.eix/config.toml")
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn ensure_file_creates_the_parents_once_and_keeps_edits() {
        let root = std::env::temp_dir().join(format!("eix-cfg-new-{}", std::process::id()));
        let path = root.join("eix/config.toml");
        ensure_file(&path).expect("create");
        assert!(std::fs::read_to_string(&path)
            .expect("read")
            .starts_with("# eix configuration"));
        std::fs::write(&path, "theme = \"x\"\n").expect("edit");
        ensure_file(&path).expect("second call");
        assert_eq!(
            std::fs::read_to_string(&path).expect("read"),
            "theme = \"x\"\n"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
