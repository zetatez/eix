//! Small persisted window settings.
//!
//! Only the choices that are annoying to lose live here. Session drafts belong
//! to the daemon, not to this file.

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
    /// Global UI scale. 1.0 is the layout as designed; the settings page keeps
    /// this between 0.8 and 1.4 so the window never becomes unusable.
    #[serde(default = "default_font_scale")]
    pub font_scale: f32,
    /// Extra scale for the conversation transcript only, so the rail and
    /// composer keep their compact size while history can grow.
    #[serde(default = "default_transcript_scale")]
    pub transcript_scale: f32,
    /// Model prefilled in the new-session dialog. Empty means daemon default.
    #[serde(default)]
    pub default_model: Option<String>,
    /// Render ```mermaid fences with `mmdc` instead of plain code.
    #[serde(default = "default_true")]
    pub mermaid: bool,
    /// Project keys collapsed in the rail. Kept here so the layout survives a
    /// restart without teaching the daemon about local view state.
    #[serde(default)]
    pub collapsed_projects: Vec<String>,
}

fn default_theme() -> String {
    "dark".into()
}

fn default_true() -> bool {
    true
}

fn default_font_scale() -> f32 {
    1.0
}

fn default_transcript_scale() -> f32 {
    1.0
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            theme: default_theme(),
            sidebar: true,
            show_archived: false,
            font_scale: default_font_scale(),
            transcript_scale: default_transcript_scale(),
            default_model: None,
            mermaid: true,
            collapsed_projects: Vec::new(),
        }
    }
}

impl Settings {
    /// Clamp values that come from a file edited by hand or an older release.
    pub fn normalize(&mut self) {
        if !self.font_scale.is_finite() {
            self.font_scale = default_font_scale();
        }
        self.font_scale = self.font_scale.clamp(0.8, 1.4);
        if !self.transcript_scale.is_finite() {
            self.transcript_scale = default_transcript_scale();
        }
        self.transcript_scale = self.transcript_scale.clamp(0.8, 1.8);
        self.default_model = self
            .default_model
            .take()
            .map(|model| model.trim().to_string())
            .filter(|model| !model.is_empty());
    }
}

fn path(data_dir: &Path) -> std::path::PathBuf {
    data_dir.join("desktop.json")
}

pub fn load(data_dir: &Path) -> Settings {
    let Ok(text) = std::fs::read_to_string(path(data_dir)) else {
        return Settings::default();
    };
    let mut settings: Settings = serde_json::from_str(&text).unwrap_or_default();
    settings.normalize();
    settings
}

pub fn save(data_dir: &Path, settings: &Settings) {
    let _ = std::fs::create_dir_all(data_dir);
    let Ok(text) = serde_json::to_string_pretty(settings) else {
        return;
    };
    // Write through a sibling and rename: a crash mid-save would otherwise
    // truncate desktop.json and reset the theme, sizes and rail layout.
    let target = path(data_dir);
    let temp = target.with_extension("json.tmp");
    if std::fs::write(&temp, text).is_ok() {
        let _ = std::fs::rename(&temp, &target);
    }
}

#[cfg(test)]
mod tests {
    use super::Settings;

    #[test]
    fn normalize_clamps_scale_and_clears_blank_model() {
        let mut settings = Settings {
            font_scale: 9.0,
            default_model: Some("  ".into()),
            ..Settings::default()
        };
        settings.normalize();
        assert_eq!(settings.font_scale, 1.4);
        assert!(settings.default_model.is_none());

        settings.font_scale = f32::NAN;
        settings.default_model = Some(" openai/gpt ".into());
        settings.normalize();
        assert_eq!(settings.font_scale, 1.0);
        assert_eq!(settings.default_model.as_deref(), Some("openai/gpt"));
    }
}
