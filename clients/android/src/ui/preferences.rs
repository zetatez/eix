//! Appearance preferences that survive a restart.
//!
//! Only two things live here, both non-sensitive: how large the transcript text
//! is, and whether the layout uses compact density. Nothing else may be added —
//! no token, no session id, no last-used thread. The file is written to the
//! app's private directory, which Android does not share with other apps.
//!
//! ## Where the file goes
//!
//! This module cannot discover that directory by itself: it is a plain Rust
//! module, and the path comes from `android-activity`'s
//! `AndroidApp::internal_data_path`, which only the integration holder of the
//! activity can ask for. So the contract is explicit:
//!
//! * the integration calls [`set_storage_dir`] once, or
//! * it calls [`Preferences::load_from`] with its own directory.
//!
//! With no directory set, [`Preferences::load`] still returns usable defaults and
//! [`Preferences::save`] reports [`std::io::ErrorKind::NotFound`] instead of
//! guessing `$HOME` (meaningless on Android) or writing shared storage. The
//! reason is kept in [`Preferences::error`] and shown in the panel.
//!
//! ## Compact density
//!
//! [`Preferences::compact`] is a switch the integration applies: it should shrink
//! item spacing, tighten the transcript gap and narrow the rail. This module
//! stores and reports the choice; only the caller has the widgets to change.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use eframe::egui;
use serde::{Deserialize, Serialize};

/// Smallest and largest transcript scale a user may pick.
pub(super) const MIN_TEXT_SCALE: f32 = 0.8;
pub(super) const MAX_TEXT_SCALE: f32 = 1.6;
/// The scale a new install starts from.
pub(super) const DEFAULT_TEXT_SCALE: f32 = 1.0;

/// File name inside the app's private directory.
const FILE_NAME: &str = "appearance.json";
/// Bumped only when the on-disk meaning changes, so an older file is recognised
/// instead of silently misread.
const FORMAT: u32 = 1;

/// Directory the integration handed to [`set_storage_dir`].
static STORAGE_DIR: Mutex<Option<PathBuf>> = Mutex::new(None);

/// Tell [`Preferences::load`] where the app may keep its preferences.
///
/// The integration passes `AndroidApp::internal_data_path()` once the activity
/// exists. `None` reverts to in-process-only behaviour.
pub(super) fn set_storage_dir(dir: Option<PathBuf>) {
    if let Ok(mut slot) = STORAGE_DIR.lock() {
        *slot = dir;
    }
}

/// The directory [`Preferences::load`] will use, if any.
pub(super) fn storage_dir() -> Option<PathBuf> {
    STORAGE_DIR.lock().ok().and_then(|slot| slot.clone())
}

/// The persisted half of the preferences.
///
/// Field names are the on-disk schema: renaming one silently discards a user's
/// choice, so they are deliberately plain.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
struct Stored {
    /// Schema version, see [`FORMAT`].
    format: u32,
    text_scale: f32,
    compact: bool,
}

/// Appearance preferences: text scale and compact density.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Preferences {
    text_scale: f32,
    compact: bool,
    /// Where [`Self::save`] writes. `None` means in-process only.
    dir: Option<PathBuf>,
    /// Why the last load or save did not do what the caller asked. Shown in the
    /// panel; never persisted.
    last_error: Option<String>,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            text_scale: DEFAULT_TEXT_SCALE,
            compact: false,
            dir: None,
            last_error: None,
        }
    }
}

impl Preferences {
    /// Load from the directory the integration configured.
    ///
    /// A missing file is a first run, not an error. A corrupt or out-of-range
    /// file falls back to defaults and records why, so the panel can say the
    /// choice was reset instead of quietly ignoring it.
    pub(super) fn load() -> Self {
        match storage_dir() {
            Some(dir) => Self::load_from(&dir),
            None => Self {
                last_error: Some(
                    "no private storage directory; this run's settings are not saved".to_string(),
                ),
                ..Self::default()
            },
        }
    }

    /// Load from an explicit directory. Used by the integration and by tests.
    pub(super) fn load_from(dir: &Path) -> Self {
        let mut prefs = Self {
            dir: Some(dir.to_path_buf()),
            ..Self::default()
        };
        let text = match fs::read_to_string(dir.join(FILE_NAME)) {
            Ok(text) => text,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return prefs,
            Err(err) => {
                prefs.last_error = Some(format!("cannot read saved settings: {err}"));
                return prefs;
            }
        };
        let stored: Stored = match serde_json::from_str(&text) {
            Ok(stored) => stored,
            Err(err) => {
                prefs.last_error = Some(format!("saved settings were unreadable: {err}"));
                return prefs;
            }
        };
        if stored.format != FORMAT {
            prefs.last_error = Some(format!(
                "saved settings are format {} but this build writes {}; using defaults",
                stored.format, FORMAT
            ));
            return prefs;
        }
        let clamped = clamp_scale(stored.text_scale);
        if clamped != stored.text_scale {
            prefs.last_error = Some(format!(
                "text size {} was outside {}–{}; clamped",
                stored.text_scale, MIN_TEXT_SCALE, MAX_TEXT_SCALE
            ));
        }
        prefs.text_scale = clamped;
        prefs.compact = stored.compact;
        prefs
    }

    /// Write the preferences atomically.
    ///
    /// The temp file is created beside the target and renamed over it, so a
    /// crash mid-write leaves either the old file or the new one, never a
    /// truncated one.
    pub(super) fn save(&self) -> io::Result<()> {
        let Some(dir) = self.dir.as_ref() else {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "no private storage directory was configured",
            ));
        };
        let stored = Stored {
            format: FORMAT,
            text_scale: clamp_scale(self.text_scale),
            compact: self.compact,
        };
        let json = serde_json::to_string_pretty(&stored)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        fs::create_dir_all(dir)?;
        let target = dir.join(FILE_NAME);
        let temp = dir.join(format!("{FILE_NAME}.tmp"));
        fs::write(&temp, json.as_bytes())?;
        match fs::rename(&temp, &target) {
            Ok(()) => Ok(()),
            Err(err) => {
                // Leave no half-written temp file behind on a failed rename.
                let _ = fs::remove_file(&temp);
                Err(err)
            }
        }
    }

    /// The scale the integration applies to the transcript: `0.8 ..= 1.6`.
    pub(super) fn text_scale(&self) -> f32 {
        clamp_scale(self.text_scale)
    }

    /// Whether the integration should use compact density.
    pub(super) fn compact(&self) -> bool {
        self.compact
    }

    /// Turn compact density on or off. Returns whether the value moved.
    pub(super) fn set_compact(&mut self, compact: bool) -> bool {
        if self.compact == compact {
            return false;
        }
        self.compact = compact;
        true
    }

    /// Put both fields back to the shipped baseline. Returns whether anything
    /// moved, so the caller knows to re-apply and re-save.
    pub(super) fn restore_defaults(&mut self) -> bool {
        let defaults = Self::default();
        if defaults.text_scale == self.text_scale && defaults.compact == self.compact {
            return false;
        }
        self.text_scale = defaults.text_scale;
        self.compact = defaults.compact;
        true
    }

    /// Why the last load or save failed, if it did.
    pub(super) fn error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    /// Record a failure for the panel to show.
    ///
    /// `save` returns its `io::Error` so a caller can branch on it; this keeps
    /// the same sentence visible on screen, next to the controls that caused it.
    pub(super) fn note_failure(&mut self, message: impl Into<String>) {
        self.last_error = Some(message.into());
    }

    /// Set the scale, clamped. Returns whether the value actually moved.
    pub(super) fn set_text_scale(&mut self, scale: f32) -> bool {
        let next = clamp_scale(scale);
        if next == self.text_scale {
            return false;
        }
        self.text_scale = next;
        true
    }

    /// Draw the appearance section. Returns whether anything changed.
    pub(super) fn draw(&mut self, ui: &mut eframe::egui::Ui) -> bool {
        let mut changed = false;
        ui.heading("appearance");
        ui.horizontal(|ui| {
            ui.label("text size");
            let mut scale = self.text_scale;
            let response = ui.add(
                egui::Slider::new(&mut scale, MIN_TEXT_SCALE..=MAX_TEXT_SCALE)
                    .step_by(0.05)
                    .suffix("×"),
            );
            if response.changed() {
                changed |= self.set_text_scale(scale);
            }
        });
        if ui
            .checkbox(&mut self.compact, "compact density")
            .on_hover_text("tighter spacing and a narrower thread rail")
            .changed()
        {
            changed = true;
        }
        if ui.button("Restore defaults").clicked() {
            changed |= self.restore_defaults();
        }
        if let Some(problem) = self.last_error.as_deref() {
            ui.colored_label(egui::Color32::from_rgb(220, 120, 120), problem);
        }
        changed
    }
}

/// Keep a scale finite and inside the documented range.
///
/// A `NaN` would propagate into every font id and blank the transcript. It maps
/// to the default instead of being clamped, because comparisons against `NaN`
/// are all false and `f32::clamp` would keep it.
fn clamp_scale(scale: f32) -> f32 {
    if !scale.is_finite() {
        return DEFAULT_TEXT_SCALE;
    }
    scale.clamp(MIN_TEXT_SCALE, MAX_TEXT_SCALE)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "eix-prefs-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("scratch dir");
        dir
    }

    #[test]
    fn a_missing_file_is_a_clean_first_run() {
        let dir = temp_dir("missing");
        let prefs = Preferences::load_from(&dir);
        assert_eq!(prefs.text_scale(), DEFAULT_TEXT_SCALE);
        assert!(!prefs.compact());
        assert_eq!(prefs.error(), None, "a first run is not an error");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_corrupt_file_falls_back_and_says_so() {
        let dir = temp_dir("corrupt");
        fs::write(dir.join(FILE_NAME), b"{not json").expect("write");
        let prefs = Preferences::load_from(&dir);
        assert_eq!(prefs.text_scale(), DEFAULT_TEXT_SCALE);
        assert!(!prefs.compact());
        let error = prefs.error().expect("the reason is reported");
        assert!(error.contains("unreadable"), "{error}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_unknown_format_is_refused_instead_of_misread() {
        let dir = temp_dir("format");
        fs::write(
            dir.join(FILE_NAME),
            r#"{"format":9,"text_scale":1.4,"compact":true}"#,
        )
        .expect("write");
        let prefs = Preferences::load_from(&dir);
        assert_eq!(prefs.text_scale(), DEFAULT_TEXT_SCALE);
        assert!(!prefs.compact());
        assert!(prefs.error().expect("reason").contains("format 9"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn out_of_range_scales_are_clamped_and_reported() {
        let dir = temp_dir("clamp");
        fs::write(
            dir.join(FILE_NAME),
            r#"{"format":1,"text_scale":9.0,"compact":true}"#,
        )
        .expect("write");
        let prefs = Preferences::load_from(&dir);
        assert_eq!(prefs.text_scale(), MAX_TEXT_SCALE);
        assert!(prefs.compact(), "a clamp keeps the other field");
        assert!(prefs.error().expect("reason").contains("clamped"));

        fs::write(
            dir.join(FILE_NAME),
            r#"{"format":1,"text_scale":0.1,"compact":false}"#,
        )
        .expect("write");
        assert_eq!(Preferences::load_from(&dir).text_scale(), MIN_TEXT_SCALE);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_value_inside_the_range_loads_without_a_warning() {
        let dir = temp_dir("inrange");
        fs::write(
            dir.join(FILE_NAME),
            r#"{"format":1,"text_scale":1.25,"compact":true}"#,
        )
        .expect("write");
        let prefs = Preferences::load_from(&dir);
        assert_eq!(prefs.text_scale(), 1.25);
        assert!(prefs.compact());
        assert_eq!(prefs.error(), None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_non_finite_scale_never_reaches_a_font() {
        let mut prefs = Preferences::default();
        // From a non-default scale, so "reverted to the default" is observable
        // as a change; `NaN` against the default would compare equal to itself
        // only because it is replaced, not because it became the default.
        prefs.set_text_scale(1.3);
        assert!(prefs.set_text_scale(f32::NAN));
        assert_eq!(prefs.text_scale(), DEFAULT_TEXT_SCALE);
        // Not finite either, so it falls back to the default, not to the cap:
        // an infinity has no meaningful position inside the range.
        assert!(!prefs.set_text_scale(f32::INFINITY));
        assert_eq!(prefs.text_scale(), DEFAULT_TEXT_SCALE);
        prefs.set_text_scale(-4.0);
        assert_eq!(prefs.text_scale(), MIN_TEXT_SCALE);
        prefs.set_text_scale(99.0);
        assert_eq!(prefs.text_scale(), MAX_TEXT_SCALE);
        assert!(
            !prefs.set_text_scale(MAX_TEXT_SCALE),
            "an unchanged value is not a change"
        );
    }

    #[test]
    fn a_save_then_load_round_trips_and_leaves_no_temp_file() {
        let dir = temp_dir("roundtrip");
        let mut prefs = Preferences::load_from(&dir);
        assert!(prefs.set_text_scale(1.3));
        prefs.compact = true;
        prefs.save().expect("save");

        let again = Preferences::load_from(&dir);
        assert_eq!(again.text_scale(), 1.3);
        assert!(again.compact());
        assert_eq!(again.error(), None);
        assert!(
            !dir.join(format!("{FILE_NAME}.tmp")).exists(),
            "the atomic write left a temp file"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_file_holds_only_appearance_fields() {
        let dir = temp_dir("schema");
        let mut prefs = Preferences::load_from(&dir);
        prefs.set_text_scale(1.1);
        prefs.save().expect("save");
        let text = fs::read_to_string(dir.join(FILE_NAME)).expect("read");
        let value: serde_json::Value = serde_json::from_str(&text).expect("json");
        let mut keys: Vec<&str> = value
            .as_object()
            .expect("object")
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(keys, ["compact", "format", "text_scale"]);
        for forbidden in ["token", "session", "secret", "password", "endpoint"] {
            assert!(
                !text.contains(forbidden),
                "{forbidden} was persisted: {text}"
            );
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn without_a_directory_saving_reports_instead_of_guessing() {
        let prefs = Preferences::default();
        assert_eq!(prefs.text_scale(), DEFAULT_TEXT_SCALE);
        let err = prefs.save().expect_err("no directory");
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        assert!(err.to_string().contains("private storage directory"));
    }

    #[test]
    fn the_panel_draws_and_reports_no_change_on_its_first_frame() {
        let dir = temp_dir("draw");
        let mut prefs = Preferences::load_from(&dir);
        let ctx = egui::Context::default();
        let mut changed = None;
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                changed = Some(prefs.draw(ui));
            });
        });
        assert_eq!(changed, Some(false), "an untouched panel changes nothing");
        assert_eq!(prefs.text_scale(), DEFAULT_TEXT_SCALE);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_configured_directory_is_the_one_used_by_load() {
        let dir = temp_dir("configured");
        let mut prefs = Preferences::load_from(&dir);
        prefs.set_text_scale(1.45);
        prefs.save().expect("save");

        set_storage_dir(Some(dir.clone()));
        let loaded = Preferences::load();
        set_storage_dir(None);
        assert_eq!(loaded.text_scale(), 1.45, "load() used the configured dir");
        assert_eq!(loaded.error(), None);
        let _ = fs::remove_dir_all(&dir);
    }
}
