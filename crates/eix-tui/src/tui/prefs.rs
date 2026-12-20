//! Global UI preferences that survive a TUI restart.
//!
//! The colorscheme picked with `/colorscheme` is stored here instead of in the
//! config file: the TUI only overrides `[theme] preset`, and rewriting a
//! hand-written `config.toml` would drop the user's comments. The file is
//! written on exit (Ctrl-C and Ctrl-D included) and applied on the next launch.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

const FILE_NAME: &str = "prefs.json";

/// Picker value that means "no preset": the terminal palette stays untouched.
/// It doubles as a `[theme] preset` value, so the stored choice is the name a
/// user would write in their config.
pub const INHERIT_THEME: &str = eix_core::THEME_INHERIT;

/// Picker value from before the rename. Older `prefs.json` files still carry
/// it, and the stored choice must keep meaning "inherit".
const LEGACY_DEFAULT_THEME: &str = "@default";

/// Prompt editor flavours. `vim` is the modal editor; `plain` types directly
/// with the arrow keys and the usual Ctrl chords, for people who do not want
/// modes at all.
pub const EDITOR_VIM: &str = "vim";
pub const EDITOR_PLAIN: &str = "plain";

/// Parse a stored or typed editor flavour. `None` is an unknown name, so a typo
/// cannot silently switch the prompt to a different editor.
pub fn parse_editor(value: &str) -> Option<&'static str> {
    match value.trim().to_ascii_lowercase().as_str() {
        "vim" | "modal" => Some(EDITOR_VIM),
        "plain" | "normal" | "standard" | "emacs" => Some(EDITOR_PLAIN),
        _ => None,
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Prefs {
    /// Colorscheme preset picked in the TUI. `None` means the user never
    /// picked one, so `[theme] preset` from config still decides.
    #[serde(default)]
    pub theme: Option<String>,
    /// Prompt editor picked with `/editor`. `None` keeps the Vim default.
    #[serde(default)]
    pub editor: Option<String>,
    /// Colorscheme per workspace, keyed by the canonical launch directory.
    /// A workspace entry outranks `theme`, so two directories can keep their
    /// own palettes; `theme` stays as the fallback for a new directory and for
    /// files written before this map existed.
    #[serde(default)]
    pub workspaces: BTreeMap<String, String>,
}

impl Prefs {
    /// Colorscheme saved for `cwd`, if a previous run picked one there.
    pub fn workspace_theme(&self, cwd: &Path) -> Option<&str> {
        self.workspaces
            .get(&super::workspace::key(cwd))
            .map(String::as_str)
    }

    /// Remember the colorscheme for `cwd`; the value is the same `inherit`
    /// sentinel `theme_pref` writes.
    pub fn set_workspace_theme(&mut self, cwd: &Path, theme: &str) {
        self.workspaces
            .insert(super::workspace::key(cwd), theme.to_string());
    }

    /// Override for `[theme] preset`: `None` keeps the config value, while
    /// `Some(None)` clears it because the user picked `inherit`.
    pub fn preset_override(&self) -> Option<Option<String>> {
        preset_override(self.theme.as_deref())
    }

    /// Whether the prompt should use plain editing. Anything unset or unknown
    /// keeps the modal editor, so an old or corrupt value cannot change the
    /// prompt's key map behind the user's back.
    pub fn plain_editor(&self) -> bool {
        self.editor
            .as_deref()
            .and_then(parse_editor)
            .is_some_and(|flavour| flavour == EDITOR_PLAIN)
    }
}

/// Interpret a stored theme value. `None` means config still decides;
/// `Some(None)` means the stored value explicitly asked for the inherited
/// terminal palette.
pub fn preset_override(theme: Option<&str>) -> Option<Option<String>> {
    theme.map(|theme| {
        let inherited = theme == INHERIT_THEME || theme == LEGACY_DEFAULT_THEME;
        (!inherited).then(|| theme.to_string())
    })
}

/// Load the saved preferences. A missing or corrupt file falls back to
/// defaults: UI state must never block startup.
pub fn load(data_dir: &Path) -> Prefs {
    std::fs::read(state_path(data_dir))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

/// Replace the saved preferences atomically, so a crash mid-write cannot leave
/// a truncated file behind.
pub fn save(data_dir: &Path, prefs: &Prefs) -> Result<()> {
    std::fs::create_dir_all(data_dir)
        .with_context(|| format!("cannot create {}", data_dir.display()))?;
    let path = state_path(data_dir);
    let temp = data_dir.join(format!(".{FILE_NAME}.{}.tmp", std::process::id()));
    let bytes = serde_json::to_vec_pretty(prefs).context("cannot encode UI preferences")?;
    std::fs::write(&temp, bytes).with_context(|| format!("cannot write {}", temp.display()))?;
    std::fs::rename(&temp, &path).with_context(|| format!("cannot replace {}", path.display()))
}

fn state_path(data_dir: &Path) -> PathBuf {
    data_dir.join(FILE_NAME)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir() -> PathBuf {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "eix-prefs-{}-{}-{}",
            std::process::id(),
            eix_core::now_ms(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&path).expect("temp dir");
        path
    }

    #[test]
    fn round_trips_the_theme_and_remembers_a_cleared_preset() {
        let data = temp_dir();
        assert_eq!(load(&data), Prefs::default());
        assert_eq!(load(&data).preset_override(), None, "config still decides");

        save(
            &data,
            &Prefs {
                theme: Some("dark-github".into()),
                ..Prefs::default()
            },
        )
        .unwrap();
        assert_eq!(
            load(&data).preset_override(),
            Some(Some("dark-github".into()))
        );
        // Picking `inherit` must override a preset that config still has.
        save(
            &data,
            &Prefs {
                theme: Some(INHERIT_THEME.into()),
                ..Prefs::default()
            },
        )
        .unwrap();
        assert_eq!(load(&data).preset_override(), Some(None));

        std::fs::remove_dir_all(&data).ok();
    }

    #[test]
    fn the_retired_at_default_value_still_clears_the_preset() {
        let data = temp_dir();
        save(
            &data,
            &Prefs {
                theme: Some(LEGACY_DEFAULT_THEME.into()),
                ..Prefs::default()
            },
        )
        .unwrap();
        assert_eq!(load(&data).preset_override(), Some(None));
        std::fs::remove_dir_all(&data).ok();
    }

    #[test]
    fn corrupt_files_fall_back_to_defaults() {
        let data = temp_dir();
        std::fs::write(state_path(&data), b"{not json").unwrap();
        assert_eq!(load(&data), Prefs::default());
        std::fs::remove_dir_all(&data).ok();
    }

    /// An older `prefs.json` still carries `git_changes` / `sidebar`. The field
    /// is gone because the window always opens closed, and an unknown key must
    /// not stop the rest of the file from loading.
    #[test]
    fn the_retired_window_state_key_is_ignored() {
        let data = temp_dir();
        std::fs::write(
            state_path(&data),
            br#"{"theme":"dark-github","sidebar":true,"git_changes":true}"#,
        )
        .unwrap();
        assert_eq!(
            load(&data).preset_override(),
            Some(Some("dark-github".into())),
            "the theme beside the retired key still loads"
        );
        std::fs::remove_dir_all(&data).ok();
    }

    #[test]
    fn remembers_the_plain_editor_and_ignores_unknown_flavours() {
        let data = temp_dir();
        assert!(!load(&data).plain_editor(), "the Vim editor is the default");

        save(
            &data,
            &Prefs {
                editor: Some(EDITOR_PLAIN.into()),
                ..Prefs::default()
            },
        )
        .unwrap();
        assert!(load(&data).plain_editor(), "plain survives a restart");

        save(
            &data,
            &Prefs {
                editor: Some("emacs".into()),
                ..Prefs::default()
            },
        )
        .unwrap();
        assert!(load(&data).plain_editor(), "aliases resolve to plain");

        // A hand-edited or corrupt value must not change the key map.
        save(
            &data,
            &Prefs {
                editor: Some("vi-ultra".into()),
                ..Prefs::default()
            },
        )
        .unwrap();
        assert!(!load(&data).plain_editor(), "unknown flavours fall back");
        std::fs::remove_dir_all(&data).ok();
    }

    #[test]
    fn keeps_a_different_theme_per_workspace() {
        let data = temp_dir();
        let first = Path::new("/tmp/eix-theme-workspace-a");
        let second = Path::new("/tmp/eix-theme-workspace-b");

        let mut prefs = Prefs {
            theme: Some("dark-github".into()),
            ..Prefs::default()
        };
        prefs.set_workspace_theme(first, "light-github");
        prefs.set_workspace_theme(second, "inherit");
        save(&data, &prefs).unwrap();

        let loaded = load(&data);
        assert_eq!(loaded.workspace_theme(first), Some("light-github"));
        assert_eq!(loaded.workspace_theme(second), Some("inherit"));
        // A directory without its own entry falls back to the global choice.
        assert_eq!(
            loaded.workspace_theme(Path::new("/tmp/eix-theme-workspace-c")),
            None
        );
        assert_eq!(loaded.preset_override(), Some(Some("dark-github".into())));

        // Overwriting one workspace leaves the other alone.
        let mut prefs = loaded;
        prefs.set_workspace_theme(first, "dark-github");
        save(&data, &prefs).unwrap();
        let loaded = load(&data);
        assert_eq!(loaded.workspace_theme(first), Some("dark-github"));
        assert_eq!(loaded.workspace_theme(second), Some("inherit"));
        std::fs::remove_dir_all(&data).ok();
    }
}
