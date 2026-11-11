//! Small persisted window settings.
//!
//! Only the choices that are annoying to lose live here: the theme and the
//! sidebar state. Session drafts belong to the daemon, not to this file.

use std::path::Path;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Settings {
    #[serde(default = "default_theme")]
    pub theme: String,
    #[serde(default = "default_true")]
    pub sidebar: bool,
    #[serde(default = "default_true")]
    pub show_archived: bool,
}

fn default_theme() -> String {
    "light".into()
}

fn default_true() -> bool {
    true
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            theme: default_theme(),
            sidebar: true,
            show_archived: false,
        }
    }
}

fn path(data_dir: &Path) -> std::path::PathBuf {
    data_dir.join("desktop.json")
}

pub fn load(data_dir: &Path) -> Settings {
    let Ok(text) = std::fs::read_to_string(path(data_dir)) else {
        return Settings::default();
    };
    serde_json::from_str(&text).unwrap_or_default()
}

pub fn save(data_dir: &Path, settings: &Settings) {
    let _ = std::fs::create_dir_all(data_dir);
    if let Ok(text) = serde_json::to_string_pretty(settings) {
        let _ = std::fs::write(path(data_dir), text);
    }
}
