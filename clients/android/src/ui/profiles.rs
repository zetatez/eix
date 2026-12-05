//! Saved server connection profiles.
//!
//! A profile is a name and a base address — nothing else. No token, no session,
//! no transcript history, no query string. The file lives in the app's private
//! directory, which Android does not share with other apps.
//!
//! ## Address policy
//!
//! A profile stores the address of a computer on the local network. New ones
//! must be `https://`: a LAN host is never the local machine, so a plaintext token
//! would cross the wire in the clear. The transport keeps its own rule (HTTPS,
//! or plaintext on an exact loopback host) and this module reads old files with
//! that same rule, so a stored loopback row still loads; only the add path is
//! stricter. Anything with credentials, a query or a fragment is refused here
//! rather than silently stored and then rejected later by the transport.
//!
//! ## Where the file goes
//!
//! Like [`super::preferences`], this module cannot find the directory itself:
//! the integration calls [`set_storage_dir`] with
//! `AndroidApp::internal_data_path()`, or uses [`Profiles::load_from`]. With no
//! directory, the host list still works for this run and [`Profiles::save`]
//! reports [`std::io::ErrorKind::NotFound`].
//!
//! ## Wiring
//!
//! ```ignore
//! // once, beside `set_preferences_dir`
//! ui::set_profiles_dir(app.internal_data_path());
//! // on the settings page
//! if self.profiles.draw(ui) { let _ = self.profiles.save(); }
//! // on "Connect": pick the profile, then hand its address to the existing form
//! self.endpoint_field = profiles.get(id).unwrap().address.clone();
//! ```
//!
//! Switching profiles only changes the address field; the token buffer in
//! `AndroidApp` is already cleared by a session switch, so a credential typed for one
//! endpoint is never carried to another. This module holds no token of its own.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use eframe::egui;
use serde::{Deserialize, Serialize};

/// Id the old wired preset used. A saved file may still carry it; the row is
/// dropped on load and never rebuilt, so the wired entry cannot come back.
pub(super) const LEGACY_WIRED_ID: &str = "usb";
/// Address the old wired preset held. Recognised so a renamed copy is dropped
/// too, not only the exact id.
pub(super) const LEGACY_WIRED_ADDRESS: &str = "http://127.0.0.1:7421";

/// Newest profiles first; a scan budget, not a security limit.
pub(super) const MAX_PROFILES: usize = 32;
/// Recently-used ids kept for ordering. Long enough for a screen of rows.
pub(super) const MAX_RECENT: usize = MAX_PROFILES;
/// Tallest the row list may grow before it scrolls instead of pushing the
/// connection form off a handheld screen.
pub(super) const LIST_MAX_HEIGHT: f32 = 132.0;

const FILE_NAME: &str = "servers.json";
/// Bumped only when the on-disk meaning changes.
///
/// 2 dropped the builtin wired preset: a file written by 1 is still readable,
/// its preset row is skipped, and the next save writes 2.
const FORMAT: u32 = 2;
/// Oldest format this build still reads.
const MIN_FORMAT: u32 = 1;

/// Directory the integration handed to [`set_storage_dir`].
static STORAGE_DIR: Mutex<Option<PathBuf>> = Mutex::new(None);

/// Tell [`Profiles::load`] where the app may keep its profiles.
pub(super) fn set_storage_dir(dir: Option<PathBuf>) {
    if let Ok(mut slot) = STORAGE_DIR.lock() {
        *slot = dir;
    }
}

/// The directory [`Profiles::load`] will use, if any.
pub(super) fn storage_dir() -> Option<PathBuf> {
    STORAGE_DIR.lock().ok().and_then(|slot| slot.clone())
}

/// One saved server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Profile {
    /// Stable across renames and reorders; persisted, never derived from the
    /// name, so renaming cannot orphan the recent list.
    pub id: String,
    pub name: String,
    pub address: String,
}

/// Which page the panel is showing. One page at a time keeps each of them short
/// enough for a handheld, and each has one primary action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Page {
    /// The saved servers. Tapping a row chooses it.
    List,
    /// One row's secondary actions: rename, change address, delete.
    Menu,
    /// The add form.
    Add,
    /// The edit form.
    Edit,
    /// A delete confirmation.
    ConfirmDelete,
}

/// The persisted document.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Stored {
    format: u32,
    /// Next id number, so a deleted id is never handed out again.
    next_id: u64,
    entries: Vec<Profile>,
    #[serde(default)]
    recent: Vec<String>,
}

/// Saved connections, ordered by recent use.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Profiles {
    entries: Vec<Profile>,
    recent: Vec<String>,
    next_id: u64,
    dir: Option<PathBuf>,
    last_error: Option<String>,
    /// The new-profile form. Not persisted: it is input in progress.
    draft_name: String,
    draft_address: String,
    /// The profile a click just chose. Drawn by this panel, consumed by the
    /// connection card, which is the only place that knows how to open a socket.
    selected: Option<String>,
    /// The row being edited in place, with its drafts. Not persisted.
    editing: Option<String>,
    edit_name: String,
    edit_address: String,
    /// Where the last frame drew each row's "use" button. A pointer test aims at
    /// these instead of guessing widget ids.
    use_hits: Vec<(String, egui::Rect)>,
    /// The add page is open. One page at a time: the list is hidden while it is.
    adding: bool,
    /// The row whose "⋯" menu is open.
    menu: Option<String>,
    /// The row awaiting a delete confirmation.
    confirm_delete: Option<String>,
    /// Every clickable this panel drew last frame, keyed by role. A pointer test
    /// aims at these instead of guessing auto-generated widget ids.
    hits: Vec<(String, egui::Rect)>,
    /// The address currently being connected (or connected), and the word for
    /// its state. Set by the host page each frame; drawn as a badge on the row.
    link: Option<(String, &'static str)>,
}

impl Default for Profiles {
    fn default() -> Self {
        Self {
            // A fresh install starts with nothing: the host list is the only
            // way to name a machine, and there is no address to guess.
            entries: Vec::new(),
            recent: Vec::new(),
            next_id: 1,
            dir: None,
            last_error: None,
            draft_name: String::new(),
            draft_address: String::new(),
            selected: None,
            editing: None,
            edit_name: String::new(),
            edit_address: String::new(),
            use_hits: Vec::new(),
            adding: false,
            menu: None,
            confirm_delete: None,
            hits: Vec::new(),
            link: None,
        }
    }
}

impl Profiles {
    /// Load from the configured directory. A fresh install has no hosts.
    pub(super) fn load() -> Self {
        match storage_dir() {
            Some(dir) => Self::load_from(&dir),
            None => Self {
                last_error: Some(
                    "no private storage directory; profiles are not saved this run".to_string(),
                ),
                ..Self::default()
            },
        }
    }

    /// Load from an explicit directory. A missing file is a first run.
    pub(super) fn load_from(dir: &Path) -> Self {
        let mut loaded = Self {
            dir: Some(dir.to_path_buf()),
            ..Self::default()
        };
        let text = match fs::read_to_string(dir.join(FILE_NAME)) {
            Ok(text) => text,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return loaded,
            Err(err) => {
                loaded.last_error = Some(format!("cannot read saved profiles: {err}"));
                return loaded;
            }
        };
        let stored: Stored = match serde_json::from_str(&text) {
            Ok(stored) => stored,
            Err(err) => {
                loaded.last_error = Some(format!("saved profiles were unreadable: {err}"));
                return loaded;
            }
        };
        // A newer format than this build understands is refused rather than
        // misread; an older one (1, which had the wired preset) still loads.
        if stored.format > FORMAT || stored.format < MIN_FORMAT {
            loaded.last_error = Some(format!(
                "saved profiles are format {} but this build reads {}..={FORMAT}",
                stored.format, MIN_FORMAT
            ));
            return loaded;
        }
        // Re-validate every stored address: a file edited by hand, or written by
        // a build with a looser policy, must not become a saved credential URL.
        let mut entries: Vec<Profile> = Vec::new();
        let mut dropped = 0usize;
        let mut skipped_wired = 0usize;
        for row in stored.entries {
            // The old wired preset is dropped and never rebuilt. Its id is the
            // certain marker; the address catches a copy that was renamed under
            // another id.
            if row.id == LEGACY_WIRED_ID || row.address.trim() == LEGACY_WIRED_ADDRESS {
                skipped_wired += 1;
                continue;
            }
            match validate_address(&row.address) {
                Ok(address) => entries.push(Profile { address, ..row }),
                Err(_) => dropped += 1,
            }
        }
        if skipped_wired > 0 {
            loaded.last_error = Some(format!(
                "dropped {skipped_wired} old wired connection(s); add the computer with its LAN address"
            ));
        }
        if dropped > 0 {
            loaded.last_error = Some(format!(
                "{dropped} saved profile(s) had an unusable address and were skipped"
            ));
        }
        loaded.entries = entries;
        loaded.recent = stored
            .recent
            .into_iter()
            .filter(|id| loaded.entries.iter().any(|row| &row.id == id))
            .take(MAX_RECENT)
            .collect();
        loaded.next_id = stored.next_id.max(1);
        loaded
    }

    /// Write atomically: a temp file beside the target, then a rename over it.
    pub(super) fn save(&self) -> io::Result<()> {
        let Some(dir) = self.dir.as_ref() else {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "no private storage directory was configured",
            ));
        };
        let stored = Stored {
            format: FORMAT,
            next_id: self.next_id,
            entries: self.entries.clone(),
            recent: self.recent.clone(),
        };
        let json = serde_json::to_string_pretty(&stored)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        fs::create_dir_all(dir)?;
        let temp = dir.join(format!("{FILE_NAME}.tmp"));
        fs::write(&temp, json.as_bytes())?;
        match fs::rename(&temp, dir.join(FILE_NAME)) {
            Ok(()) => Ok(()),
            Err(err) => {
                let _ = fs::remove_file(&temp);
                Err(err)
            }
        }
    }

    /// Every profile, most recently used first, then the rest in creation order.
    pub(super) fn ordered(&self) -> Vec<&Profile> {
        let mut rows: Vec<&Profile> = self
            .recent
            .iter()
            .filter_map(|id| self.entries.iter().find(|row| &row.id == id))
            .collect();
        for row in &self.entries {
            if !rows.iter().any(|seen| seen.id == row.id) {
                rows.push(row);
            }
        }
        rows
    }

    pub(super) fn get(&self, id: &str) -> Option<&Profile> {
        self.entries.iter().find(|row| row.id == id)
    }

    pub(super) fn len(&self) -> usize {
        self.entries.len()
    }

    /// The profile the last click chose, if any. Taking it clears the mark, so a
    /// caller cannot apply the same choice twice.
    pub(super) fn take_selected(&mut self) -> Option<(String, String)> {
        let id = self.selected.take()?;
        self.get(&id)
            .map(|row| (row.name.clone(), row.address.clone()))
    }

    /// Where the last frame drew each row's "use" button, in draw order.
    pub(super) fn use_hits(&self) -> &[(String, egui::Rect)] {
        &self.use_hits
    }

    /// Every clickable the panel drew on the page currently showing.
    pub(super) fn hits(&self) -> &[(String, egui::Rect)] {
        &self.hits
    }

    /// Which page the panel is showing, for a test and for a caller that wants
    /// to know whether the list is on screen.
    pub(super) fn page(&self) -> Page {
        if self.adding {
            Page::Add
        } else if self.editing.is_some() {
            Page::Edit
        } else if self.confirm_delete.is_some() {
            Page::ConfirmDelete
        } else if self.menu.is_some() {
            Page::Menu
        } else {
            Page::List
        }
    }

    /// Choose a profile the way a click on "use" does: mark it and move it to
    /// the front of the recent order. Returns false for an unknown id.
    pub(super) fn select(&mut self, id: &str) -> bool {
        if self.get(id).is_none() {
            return false;
        }
        self.touch(id);
        self.selected = Some(id.to_string());
        true
    }

    pub(super) fn error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    pub(super) fn note_failure(&mut self, message: impl Into<String>) {
        self.last_error = Some(message.into());
    }

    /// Tell the list which host the connection currently belongs to, so its row
    /// can carry the state. `None` clears every badge.
    pub(super) fn set_link(&mut self, endpoint: Option<String>, state: &'static str) {
        self.link = endpoint
            .filter(|value| !value.trim().is_empty())
            .map(|value| (value, state));
    }

    /// Add a user profile. Returns the new id.
    pub(super) fn add(&mut self, name: &str, address: &str) -> Result<String, String> {
        let name = clean_name(name)?;
        let address = validate_new_address(address)?;
        if self.entries.len() >= MAX_PROFILES {
            return Err(format!("at most {MAX_PROFILES} profiles are kept"));
        }
        let id = format!("p{}", self.next_id);
        self.next_id = self.next_id.saturating_add(1);
        self.entries.push(Profile {
            id: id.clone(),
            name,
            address,
        });
        Ok(id)
    }

    /// Rename a host.
    pub(super) fn rename(&mut self, id: &str, name: &str) -> Result<(), String> {
        let name = clean_name(name)?;
        let row = self
            .entries
            .iter_mut()
            .find(|row| row.id == id)
            .ok_or_else(|| "no such profile".to_string())?;
        row.name = name;
        Ok(())
    }

    /// Change a host's address. New addresses keep the same HTTPS requirement as
    /// [`Self::add`]; an old plaintext loopback row may keep its own address.
    pub(super) fn set_address(&mut self, id: &str, address: &str) -> Result<(), String> {
        let address = validate_new_address(address)?;
        let row = self
            .entries
            .iter_mut()
            .find(|row| row.id == id)
            .ok_or_else(|| "no such profile".to_string())?;
        row.address = address;
        Ok(())
    }

    /// Delete a host.
    pub(super) fn remove(&mut self, id: &str) -> Result<(), String> {
        let index = self
            .entries
            .iter()
            .position(|row| row.id == id)
            .ok_or_else(|| "no such profile".to_string())?;
        self.entries.remove(index);
        self.recent.retain(|seen| seen != id);
        Ok(())
    }

    /// Mark a profile as just used, so it sorts first next time.
    pub(super) fn touch(&mut self, id: &str) {
        if !self.entries.iter().any(|row| row.id == id) {
            return;
        }
        self.recent.retain(|seen| seen != id);
        self.recent.insert(0, id.to_string());
        self.recent.truncate(MAX_RECENT);
    }

    /// The panel. Tapping a row picks that server; the row itself is the hit
    /// target, not a small "use" label, because a handheld is used with a thumb.
    ///
    /// Editing lives behind one "⋯" per row and opens a page of its own, so the
    /// list stays three calm lines and no address field is squeezed into a row.
    /// Deletion always asks first: a mis-tap must not lose a saved server.
    ///
    /// Returns whether anything changed, so the caller knows to re-save.
    pub(super) fn draw(&mut self, ui: &mut egui::Ui) -> bool {
        let mut changed = false;
        let mut select: Option<String> = None;
        let mut open_menu: Option<String> = None;

        // No "SERVERS" heading: the page that hosts this panel already prints
        // one, and duplicating it costs a row of the little height there is.
        let mut hits: Vec<(String, egui::Rect)> = Vec::new();
        if !self.adding && self.editing.is_none() && self.entries.len() < MAX_PROFILES {
            let add = ui.add(egui::Button::new("＋ Add server").min_size(egui::vec2(122.0, 32.0)));
            hits.push((HIT_ADD.to_string(), add.rect));
            if add.clicked() {
                self.begin_add();
                changed = true;
            }
        }

        // Opening a page hides the list: one thing at a time on a small screen.
        if self.adding {
            changed |= self.draw_add_page(ui);
        } else if let Some(id) = self.editing.clone() {
            changed |= self.draw_edit_page(ui, &id);
        } else if let Some(id) = self.confirm_delete.clone() {
            changed |= self.draw_delete_confirm(ui, &id);
        } else if let Some(id) = self.menu.clone() {
            changed |= self.draw_row_menu(ui, &id);
        } else {
            let rows: Vec<(String, String, String)> = self
                .ordered()
                .into_iter()
                .map(|row| (row.id.clone(), row.name.clone(), row.address.clone()))
                .collect();
            let selected = self.selected.clone();
            let link = self.link.clone();
            let mut use_hits: Vec<(String, egui::Rect)> = Vec::new();
            // Read before the loop consumes `rows`: the empty-state hint below
            // needs the count, and `rows` has been moved by then.
            let row_count = rows.len();
            egui::ScrollArea::vertical()
                // Not "servers": the host page may scroll the panel itself, and
                // two nested scroll areas sharing an id corrupt each other's
                // state — the inner one then lays nothing out.
                .id_salt("servers-list")
                .auto_shrink([false, false])
                // Bounded so a long list can never push the address field and
                // Connect below the screen; the list scrolls, the form does not
                // move. Two rows plus a sliver is what a short window affords.
                .max_height(LIST_MAX_HEIGHT)
                .show(ui, |ui| {
                    for (id, name, address) in rows {
                        ui.add_space(4.0);
                        let state = link
                            .as_ref()
                            .filter(|(at, _)| {
                                at.trim_end_matches('/') == address.trim_end_matches('/')
                            })
                            .map(|(_, state)| *state)
                            .unwrap_or("");
                        let (row, menu) = row_widget(
                            ui,
                            &id,
                            &name,
                            &address,
                            state,
                            selected.as_deref() == Some(id.as_str()),
                        );
                        // The whole row selects; the "⋯" sits on top of it and
                        // is checked first so a thumb aiming at the menu does
                        // not switch server by accident.
                        if menu.clicked() {
                            open_menu = Some(id.clone());
                        } else if row.clicked() {
                            select = Some(id.clone());
                        }
                        hits.push((format!("{HIT_ROW}{id}"), row.rect));
                        hits.push((format!("{HIT_MENU}{id}"), menu.rect));
                        use_hits.push((id, row.rect));
                    }
                    if row_count == 0 {
                        ui.add_space(6.0);
                        ui.label(
                            egui::RichText::new(
                                "No hosts yet — add your computer's LAN address to connect.",
                            )
                            .small()
                            .color(super::theme::DIM),
                        );
                    }
                });
            self.use_hits = use_hits;
        }
        // Only the list page publishes here; a sub-page sets its own while it
        // draws, and that is the page on screen when this runs.
        if self.page() == Page::List {
            self.hits = hits;
        }

        if let Some(problem) = self.last_error.as_deref() {
            ui.add_space(4.0);
            ui.colored_label(egui::Color32::from_rgb(220, 120, 120), problem);
        }
        if let Some(id) = open_menu {
            self.menu = Some(id);
            self.selected = None;
            changed = true;
        }
        if let Some(id) = select {
            self.touch(&id);
            self.selected = Some(id);
            changed = true;
        }
        changed
    }

    /// Start the add page with empty drafts.
    pub(super) fn begin_add(&mut self) {
        self.adding = true;
        self.draft_name.clear();
        self.draft_address.clear();
        self.menu = None;
        self.confirm_delete = None;
        self.last_error = None;
    }

    /// Open the edit page for `id`, seeded with its current values.
    pub(super) fn begin_edit(&mut self, id: &str) {
        let seeded = self
            .get(id)
            .map(|row| (row.name.clone(), row.address.clone()));
        if let Some((name, address)) = seeded {
            self.edit_name = name;
            self.edit_address = address;
            self.editing = Some(id.to_string());
            self.menu = None;
            self.last_error = None;
        }
    }

    /// Ask before deleting.
    pub(super) fn begin_delete(&mut self, id: &str) {
        if self.get(id).is_some() {
            self.confirm_delete = Some(id.to_string());
            self.menu = None;
        }
    }

    fn draw_row_menu(&mut self, ui: &mut egui::Ui, id: &str) -> bool {
        let mut changed = false;
        let Some((name, address)) = self
            .get(id)
            .map(|row| (row.name.clone(), row.address.clone()))
        else {
            self.menu = None;
            return changed;
        };
        ui.label(egui::RichText::new(&name).strong());
        ui.label(
            egui::RichText::new(address_summary(&address))
                .small()
                .color(super::theme::DIM),
        );
        ui.add_space(6.0);
        if ui
            .add(egui::Button::new("Rename").min_size(egui::vec2(ui.available_width(), 40.0)))
            .clicked()
        {
            self.begin_edit(id);
            changed = true;
        }
        if ui
            .add(
                egui::Button::new("Change address")
                    .min_size(egui::vec2(ui.available_width(), 40.0)),
            )
            .clicked()
        {
            self.begin_edit(id);
            changed = true;
        }
        if ui
            .add(egui::Button::new("Delete host…").min_size(egui::vec2(ui.available_width(), 40.0)))
            .clicked()
        {
            self.begin_delete(id);
            changed = true;
        }
        if ui
            .add(egui::Button::new("Close").min_size(egui::vec2(ui.available_width(), 40.0)))
            .clicked()
        {
            self.menu = None;
            changed = true;
        }
        changed
    }

    fn draw_edit_page(&mut self, ui: &mut egui::Ui, id: &str) -> bool {
        let mut changed = false;
        ui.label(egui::RichText::new("Edit host").strong());
        ui.add_space(4.0);
        ui.label(egui::RichText::new("name").small().color(super::theme::DIM));
        ui.add(
            egui::TextEdit::singleline(&mut self.edit_name)
                .id(egui::Id::new(EDIT_NAME))
                .desired_width(f32::INFINITY),
        );
        ui.add_space(4.0);
        ui.label(
            egui::RichText::new("address")
                .small()
                .color(super::theme::DIM),
        );
        // The address field always gets the full width; the list above it is
        // what got shorter, never the field the keyboard types into.
        ui.add(
            egui::TextEdit::singleline(&mut self.edit_address)
                .id(egui::Id::new(EDIT_ADDRESS))
                .hint_text(LAN_HINT)
                .desired_width(f32::INFINITY),
        );
        ui.add_space(8.0);
        let mut hits: Vec<(String, egui::Rect)> = Vec::new();
        ui.horizontal(|ui| {
            let save = ui.add(egui::Button::new("Save").min_size(egui::vec2(110.0, 40.0)));
            hits.push((HIT_SAVE.to_string(), save.rect));
            if save.clicked() {
                let name = self.edit_name.clone();
                let address = self.edit_address.clone();
                // Address first: a rejected address must not leave a renamed row
                // pointing at the old server, which would look half-applied.
                match self
                    .set_address(id, &address)
                    .and_then(|()| self.rename(id, &name))
                {
                    Ok(()) => {
                        self.editing = None;
                        self.last_error = None;
                        changed = true;
                    }
                    Err(problem) => self.last_error = Some(problem),
                }
            }
            let cancel = ui.add(egui::Button::new("Cancel").min_size(egui::vec2(110.0, 40.0)));
            hits.push((HIT_CANCEL.to_string(), cancel.rect));
            if cancel.clicked() {
                self.editing = None;
                self.last_error = None;
                changed = true;
            }
        });
        self.hits = hits;
        changed
    }

    fn draw_delete_confirm(&mut self, ui: &mut egui::Ui, id: &str) -> bool {
        let mut changed = false;
        let Some(name) = self.get(id).map(|row| row.name.clone()) else {
            self.confirm_delete = None;
            return changed;
        };
        ui.label(
            egui::RichText::new(format!("Delete “{name}”?"))
                .strong()
                .size(15.0),
        );
        ui.label(
            egui::RichText::new("Only the saved name and address go away.")
                .small()
                .color(super::theme::DIM),
        );
        ui.add_space(8.0);
        let mut hits: Vec<(String, egui::Rect)> = Vec::new();
        ui.horizontal(|ui| {
            let delete = ui.add(
                egui::Button::new(egui::RichText::new("Delete").color(egui::Color32::WHITE))
                    .fill(egui::Color32::from_rgb(170, 60, 60))
                    .min_size(egui::vec2(110.0, 40.0)),
            );
            hits.push((HIT_DELETE.to_string(), delete.rect));
            if delete.clicked() {
                match self.remove(id) {
                    Ok(()) => {
                        self.confirm_delete = None;
                        self.last_error = None;
                        changed = true;
                    }
                    Err(problem) => self.last_error = Some(problem),
                }
            }
            // Cancel is the same size and the same distance from a thumb's rest
            // position: the destructive button must not be the easier target.
            let cancel = ui.add(egui::Button::new("Cancel").min_size(egui::vec2(110.0, 40.0)));
            hits.push((HIT_CANCEL.to_string(), cancel.rect));
            if cancel.clicked() {
                self.confirm_delete = None;
                changed = true;
            }
        });
        self.hits = hits;
        changed
    }

    fn draw_add_page(&mut self, ui: &mut egui::Ui) -> bool {
        let mut changed = false;
        ui.label(egui::RichText::new("Add server").strong());
        ui.add_space(4.0);
        ui.label(egui::RichText::new("name").small().color(super::theme::DIM));
        ui.add(
            egui::TextEdit::singleline(&mut self.draft_name)
                .id(egui::Id::new(NEW_NAME))
                .hint_text("e.g. desk")
                .desired_width(f32::INFINITY),
        );
        ui.add_space(4.0);
        ui.label(
            egui::RichText::new("address")
                .small()
                .color(super::theme::DIM),
        );
        ui.add(
            egui::TextEdit::singleline(&mut self.draft_address)
                .id(egui::Id::new(NEW_ADDRESS))
                .hint_text(LAN_HINT)
                .desired_width(f32::INFINITY),
        );
        ui.add_space(8.0);
        let mut hits: Vec<(String, egui::Rect)> = Vec::new();
        ui.horizontal(|ui| {
            let save = ui.add(egui::Button::new("Save").min_size(egui::vec2(110.0, 40.0)));
            hits.push((HIT_SAVE.to_string(), save.rect));
            if save.clicked() {
                // `add` takes `&mut self`, so the fields are copied out first.
                let name = self.draft_name.clone();
                let address = self.draft_address.clone();
                match self.add(&name, &address) {
                    Ok(id) => {
                        self.adding = false;
                        self.draft_name.clear();
                        self.draft_address.clear();
                        self.touch(&id);
                        self.selected = Some(id);
                        self.last_error = None;
                        changed = true;
                    }
                    Err(problem) => self.last_error = Some(problem),
                }
            }
            let cancel = ui.add(egui::Button::new("Cancel").min_size(egui::vec2(110.0, 40.0)));
            hits.push((HIT_CANCEL.to_string(), cancel.rect));
            if cancel.clicked() {
                self.adding = false;
                self.last_error = None;
                changed = true;
            }
        });
        self.hits = hits;
        changed
    }
}

/// One server row: the whole box is the target, so a thumb cannot miss.
///
/// Three lines of information and nothing else — name, transport kind, address
/// summary. Editing lives behind the "⋯", which is a second target rather than
/// the only way in; a selected row is filled and outlined, and a focused row
/// (D-pad or Tab) gets a brighter outline so the pad can see where it is.
fn row_widget(
    ui: &mut egui::Ui,
    _id: &str,
    name: &str,
    address: &str,
    link_state: &str,
    selected: bool,
) -> (egui::Response, egui::Response) {
    let menu_width = 54.0;
    let width = (ui.available_width() - menu_width - 8.0).max(140.0);
    // The transport kind the row will use. A plaintext row can only be a
    // loopback leftover; a LAN host is HTTPS.
    let kind = if address.starts_with("https://") {
        "HTTPS"
    } else {
        "HTTP"
    };
    let mut job = egui::text::LayoutJob::default();
    job.append(
        name,
        0.0,
        egui::TextFormat {
            font_id: egui::FontId::proportional(15.0),
            color: super::theme::TEXT,
            ..Default::default()
        },
    );
    job.append(
        // The connection state trails the address, so a row says "this is the
        // one I am talking to" without a second badge widget.
        &format!(
            "\n{kind} · {}{}",
            address_summary(address),
            if link_state.is_empty() {
                String::new()
            } else {
                format!(" · {link_state}")
            }
        ),
        0.0,
        egui::TextFormat {
            font_id: egui::FontId::proportional(11.0),
            color: super::theme::DIM,
            ..Default::default()
        },
    );
    let fill = if selected {
        super::theme::ACCENT_SOFT
    } else {
        super::theme::SURFACE
    };
    let stroke = if selected {
        egui::Stroke::new(1.5, super::theme::ACCENT)
    } else {
        egui::Stroke::new(1.0, super::theme::BORDER)
    };
    let (row, menu) = ui
        .horizontal(|ui| {
            let row = ui.add_sized(
                [width, 58.0],
                egui::Button::new(job)
                    .fill(fill)
                    .stroke(stroke)
                    .corner_radius(10),
            );
            ui.add_space(8.0);
            let menu = ui.add_sized(
                [menu_width - 8.0, 58.0],
                egui::Button::new(
                    egui::RichText::new("⋯")
                        .size(18.0)
                        .color(super::theme::MUTED),
                )
                .fill(super::theme::SURFACE)
                .stroke(egui::Stroke::new(1.0, super::theme::BORDER))
                .corner_radius(10),
            );
            (row, menu)
        })
        .inner;
    if row.has_focus() || menu.has_focus() {
        let aimed = if row.has_focus() { row.rect } else { menu.rect };
        ui.painter().rect_stroke(
            aimed,
            10,
            egui::Stroke::new(2.0, super::theme::ACCENT),
            egui::StrokeKind::Inside,
        );
    }
    (row, menu)
}

/// The address without its scheme, bounded so one long host cannot push the
/// row wider than the screen.
fn address_summary(address: &str) -> String {
    let trimmed = address.trim().trim_end_matches('/');
    let rest = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .unwrap_or(trimmed);
    const MAX: usize = 48;
    if rest.chars().count() <= MAX {
        return rest.to_string();
    }
    let mut out: String = rest.chars().take(MAX - 1).collect();
    out.push('…');
    out
}

/// Stable widget ids so a test can find the new-profile fields.
pub(super) const NEW_NAME: &str = "eix-profile-name";
pub(super) const NEW_ADDRESS: &str = "eix-profile-address";
pub(super) const EDIT_NAME: &str = "eix-profile-edit-name";
pub(super) const EDIT_ADDRESS: &str = "eix-profile-edit-address";

/// Placeholder for every address field: a LAN host is HTTPS.
pub(super) const LAN_HINT: &str = "LAN uses https://, e.g. https://pc.example:8443";

/// Hit keys for the list page. A pointer test reads `hits()` and presses the
/// rect; the robot-style name keeps them apart from a profile id.
pub(super) const HIT_ADD: &str = "hit:add";
pub(super) const HIT_ROW: &str = "hit:row:";
pub(super) const HIT_MENU: &str = "hit:menu:";
pub(super) const HIT_SAVE: &str = "hit:save";
pub(super) const HIT_CANCEL: &str = "hit:cancel";
pub(super) const HIT_DELETE: &str = "hit:delete";

/// Trim and bound a display name.
fn clean_name(name: &str) -> Result<String, String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("a profile needs a name".to_string());
    }
    if name.chars().count() > 60 {
        return Err("a profile name is at most 60 characters".to_string());
    }
    Ok(name.to_string())
}

/// The address policy [`crate::remote::RemoteClient`] enforces, applied before
/// anything is stored.
///
/// Returns the canonical base (no trailing slash) that the form will hold. A
/// query is refused along with credentials and a fragment: a query can carry a
/// credential-shaped token, and the transport strips it anyway, so storing it would keep
/// a secret that is never sent.
fn validate_address(raw: &str) -> Result<String, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err("a profile needs an address".to_string());
    }
    let url = reqwest::Url::parse(raw).map_err(|_| "the address is not a URL".to_string())?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err("the address must not contain a username or password".to_string());
    }
    match url.scheme() {
        "https" => {}
        "http" => {
            let host = url.host_str().unwrap_or_default();
            if !matches!(host, "127.0.0.1" | "::1" | "[::1]" | "localhost") {
                return Err("plaintext http is only allowed for loopback".to_string());
            }
        }
        _ => return Err("only http and https addresses are supported".to_string()),
    }
    if url.query().is_some() {
        return Err("the address must not contain a query string".to_string());
    }
    if url.fragment().is_some() {
        return Err("the address must not contain a fragment".to_string());
    }
    Ok(url.as_str().trim_end_matches('/').to_string())
}

/// The stricter rule for an address the user is adding or changing: a computer
/// on the LAN must be `https://`, because a plaintext token would cross the
/// network in the clear. Only reading an existing file stays lenient, so a
/// loopback row saved by an older build still loads.
fn validate_new_address(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("a profile needs an address".to_string());
    }
    // The scheme is checked before the transport rule: a plaintext LAN host has
    // to be told to use https, not told that plaintext is loopback-only — the
    // second sentence would leave the user guessing what to type.
    if let Ok(url) = reqwest::Url::parse(trimmed) {
        if url.scheme() != "https" {
            return Err(format!(
                "a network host needs https:// — plaintext is loopback-only; {LAN_HINT}"
            ));
        }
    }
    validate_address(raw)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "eix-profiles-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("scratch dir");
        dir
    }

    /// A fresh install has no hosts at all: nothing is guessed, and no wired
    /// preset exists any more.
    #[test]
    fn a_first_run_has_no_hosts_and_no_error() {
        let dir = temp_dir("first");
        let profiles = Profiles::load_from(&dir);
        assert_eq!(profiles.len(), 0);
        assert!(profiles.ordered().is_empty());
        assert_eq!(profiles.error(), None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn add_rename_edit_and_delete_a_user_profile() {
        let mut profiles = Profiles::default();
        let id = profiles.add("desk", "https://pc.example").expect("added");
        assert_eq!(profiles.get(&id).map(|row| row.name.as_str()), Some("desk"));

        profiles.rename(&id, "  office  ").expect("renamed");
        assert_eq!(
            profiles.get(&id).map(|row| row.name.as_str()),
            Some("office")
        );
        assert_eq!(
            profiles.get(&id).map(|row| row.id.as_str()),
            Some(id.as_str()),
            "renaming keeps the id stable"
        );

        profiles
            .set_address(&id, "https://office.example")
            .expect("edited");
        assert_eq!(
            profiles.get(&id).map(|row| row.address.as_str()),
            Some("https://office.example")
        );

        profiles.remove(&id).expect("deleted");
        assert_eq!(profiles.len(), 0, "the list is empty again");
        assert_eq!(profiles.get(&id), None);
        assert!(profiles.recent.is_empty(), "the recent list is cleaned");
    }

    /// A file written before this change still holds the wired preset. It is
    /// dropped on load and never written back, even when renamed under another id.
    #[test]
    fn a_legacy_wired_row_is_dropped_and_never_comes_back() {
        let dir = temp_dir("legacy-wired");
        fs::write(
            dir.join(FILE_NAME),
            r#"{"format":1,"next_id":4,"entries":[
                {"id":"usb","name":"USB (adb reverse)","address":"http://127.0.0.1:7421","builtin":true},
                {"id":"p3","name":"renamed tunnel","address":"http://127.0.0.1:7421"},
                {"id":"p2","name":"desk","address":"https://pc.example"}
            ],"recent":["usb","p2"]}"#,
        )
        .expect("write");
        let mut loaded = Profiles::load_from(&dir);
        assert_eq!(loaded.len(), 1, "only the real host survives");
        assert!(loaded.get("usb").is_none());
        assert!(loaded.get("p3").is_none(), "a renamed wired copy goes too");
        assert_eq!(
            loaded.get("p2").map(|row| row.address.as_str()),
            Some("https://pc.example")
        );
        assert!(
            loaded.error().expect("reason").contains("old wired"),
            "the drop is explained"
        );

        // Saving and reloading must never bring it back.
        loaded.save().expect("save");
        let again = Profiles::load_from(&dir);
        assert_eq!(again.len(), 1);
        assert!(again.get("usb").is_none());
        assert_eq!(again.error(), None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unsafe_addresses_are_refused_before_they_reach_the_disk() {
        let mut profiles = Profiles::default();
        for bad in [
            "https://user:pass@host.example",
            "http://192.168.1.4:7421",
            "https://host.example/?token=abc",
            "https://host.example/#frag",
            "ftp://host.example",
            "not a url",
            "   ",
        ] {
            let err = profiles.add("bad", bad).expect_err(bad);
            assert!(
                !profiles.entries.iter().any(|row| row.address == bad),
                "{bad}"
            );
            let _ = err;
        }
        assert_eq!(profiles.len(), 0, "nothing was added");
        assert!(profiles
            .set_address("p1", "https://user:pass@host.example")
            .is_err());
    }

    /// A LAN address must be `https://`; the refusal names the rule so the user
    /// knows what to type instead.
    #[test]
    fn a_plaintext_lan_address_is_refused_with_a_https_hint() {
        let mut profiles = Profiles::default();
        for bad in [
            "http://192.168.1.4:7421",
            "http://pc.example:8443",
            "http://eix.lan",
        ] {
            let err = profiles.add("desk", bad).expect_err(bad);
            assert!(
                err.contains("https://") && err.contains("loopback-only"),
                "{bad}: {err}"
            );
        }
        assert_eq!(profiles.len(), 0);

        // The same rule applies when an existing host is re-addressed.
        let id = profiles
            .add("desk", "https://pc.example:8443")
            .expect("https");
        let err = profiles
            .set_address(&id, "http://192.168.1.4:7421")
            .expect_err("plaintext LAN");
        assert!(err.contains("https://"), "{err}");
        assert_eq!(
            profiles.get(&id).map(|row| row.address.as_str()),
            Some("https://pc.example:8443"),
            "the old address is untouched"
        );
    }

    #[test]
    fn names_are_bounded_and_required() {
        let mut profiles = Profiles::default();
        assert!(profiles.add("   ", "https://host.example").is_err());
        assert!(profiles
            .add(&"x".repeat(61), "https://host.example")
            .is_err());
        assert!(profiles
            .add(&"x".repeat(60), "https://host.example")
            .is_ok());
    }

    #[test]
    fn the_row_count_is_bounded() {
        let mut profiles = Profiles::default();
        for index in 0..MAX_PROFILES {
            profiles
                .add(&format!("row {index}"), "https://host.example")
                .expect("within the cap");
        }
        assert_eq!(profiles.len(), MAX_PROFILES);
        let err = profiles
            .add("one too many", "https://host.example")
            .expect_err("bounded");
        assert!(err.contains("at most"), "{err}");
    }

    #[test]
    fn recent_use_orders_the_list_and_survives_a_reload() {
        let dir = temp_dir("recent");
        let mut profiles = Profiles::load_from(&dir);
        let first = profiles.add("first", "https://first.example").expect("a");
        let second = profiles.add("second", "https://second.example").expect("b");
        profiles.touch(&first);
        assert_eq!(profiles.ordered()[0].id, first);
        profiles.touch(&second);
        assert_eq!(profiles.ordered()[0].id, second);
        profiles.save().expect("save");

        let reloaded = Profiles::load_from(&dir);
        assert_eq!(reloaded.ordered()[0].id, second, "recent order persisted");
        assert_eq!(reloaded.len(), 2);
        assert_eq!(reloaded.error(), None);
        assert!(!dir.join(format!("{FILE_NAME}.tmp")).exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ids_are_never_reused_after_a_delete() {
        let dir = temp_dir("ids");
        let mut profiles = Profiles::load_from(&dir);
        let first = profiles.add("a", "https://a.example").expect("a");
        profiles.remove(&first).expect("removed");
        let second = profiles.add("b", "https://b.example").expect("b");
        assert_ne!(
            first, second,
            "a stale recent entry cannot point at a new row"
        );
        profiles.save().expect("save");
        let reloaded = Profiles::load_from(&dir);
        let next = {
            let mut reloaded = reloaded;
            reloaded.add("c", "https://c.example").expect("c")
        };
        assert_ne!(next, first);
        assert_ne!(next, second);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_corrupt_or_old_file_falls_back_to_the_preset_and_says_so() {
        let dir = temp_dir("corrupt");
        fs::write(dir.join(FILE_NAME), b"{nope").expect("write");
        let broken = Profiles::load_from(&dir);
        assert_eq!(broken.len(), 0, "a corrupt file leaves no hosts");
        assert!(broken.error().expect("reason").contains("unreadable"));

        fs::write(
            dir.join(FILE_NAME),
            r#"{"format":7,"next_id":1,"entries":[],"recent":[]}"#,
        )
        .expect("write");
        let old = Profiles::load_from(&dir);
        assert_eq!(old.len(), 0, "a future format is refused, not guessed");
        assert!(old.error().expect("reason").contains("format 7"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_hand_edited_file_with_a_credential_url_is_skipped() {
        let dir = temp_dir("poisoned");
        fs::write(
            dir.join(FILE_NAME),
            r#"{"format":1,"next_id":9,"entries":[
                {"id":"usb","name":"USB","address":"http://127.0.0.1:7421","builtin":true},
                {"id":"p1","name":"leak","address":"https://user:pw@host.example"},
                {"id":"p2","name":"ok","address":"https://ok.example"}
            ],"recent":[]}"#,
        )
        .expect("write");
        let loaded = Profiles::load_from(&dir);
        assert_eq!(loaded.len(), 1, "only the clean host survives");
        assert!(loaded.get("p1").is_none());
        assert_eq!(
            loaded.get("p2").map(|row| row.address.as_str()),
            Some("https://ok.example")
        );
        assert!(loaded.error().expect("reason").contains("1 saved profile"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn without_a_directory_changes_stay_in_memory_and_saving_explains_why() {
        let mut profiles = Profiles::default();
        profiles.add("local", "https://local.example").expect("add");
        let err = profiles.save().expect_err("no dir");
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        assert!(profiles.error().is_none(), "adding alone is not an error");
    }

    #[test]
    fn the_saved_file_holds_only_profiles_and_order() {
        let dir = temp_dir("schema");
        let mut profiles = Profiles::load_from(&dir);
        let id = profiles.add("home", "https://home.example").expect("add");
        profiles.touch(&id);
        profiles.save().expect("save");
        let text = fs::read_to_string(dir.join(FILE_NAME)).expect("read");
        for forbidden in ["token", "session", "secret", "password", "cookie"] {
            assert!(!text.contains(forbidden), "{forbidden} persisted: {text}");
        }
        let value: serde_json::Value = serde_json::from_str(&text).expect("json");
        let mut keys: Vec<&str> = value
            .as_object()
            .expect("object")
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(keys, ["entries", "format", "next_id", "recent"]);
        let _ = fs::remove_dir_all(&dir);
    }

    /// Draw one frame of the panel inside a handheld-sized window.
    fn draw_panel(
        profiles: &mut Profiles,
        ctx: &egui::Context,
        w: f32,
        h: f32,
    ) -> egui::FullOutput {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(w, h),
            )),
            ..Default::default()
        };
        // Two passes: the first measures, the second re-lays out from what the
        // widgets reported, which is what the real loop does.
        let mut out = None;
        for _ in 0..2 {
            out = Some(ctx.run(input.clone(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    profiles.draw(ui);
                });
            }));
        }
        out.expect("a frame")
    }

    /// Press the centre of the rect drawn for `key`, the way a thumb would.
    ///
    /// The lookup happens here, not at the call site: `hit(&profiles, ..)` and
    /// `&mut profiles` in one expression would be a double borrow.
    fn press(profiles: &mut Profiles, ctx: &egui::Context, key: &str, w: f32, h: f32) {
        let pos = hit(profiles, key).center();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(w, h),
            )),
            events: vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::default(),
                },
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::default(),
                },
            ],
            ..Default::default()
        };
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                profiles.draw(ui);
            });
        });
    }

    fn hit(profiles: &Profiles, key: &str) -> egui::Rect {
        profiles
            .hits()
            .iter()
            .find(|(seen, _)| seen == key)
            .map(|(_, rect)| *rect)
            .unwrap_or_else(|| panic!("no hit `{key}`; have {:?}", profiles.hits()))
    }

    /// The list is calm and the add form is a page: no permanent form row, and
    /// the only way in is a real button.
    #[test]
    fn the_list_has_no_permanent_form_and_add_opens_a_page() {
        let dir = temp_dir("draw");
        let mut profiles = Profiles::load_from(&dir);
        profiles.add("desk", "https://desk.example").expect("add");
        let ctx = egui::Context::default();
        let (w, h) = (984.0, 553.0);
        let _ = draw_panel(&mut profiles, &ctx, w, h);
        assert_eq!(profiles.page(), Page::List);
        assert!(
            ctx.read_response(egui::Id::new(NEW_NAME)).is_none(),
            "the add form must never be a permanent row"
        );
        // Both rows are whole-row targets, plus one menu button each.
        let rows = profiles
            .hits()
            .iter()
            .filter(|(key, _)| key.starts_with(HIT_ROW))
            .count();
        assert_eq!(rows, 1, "{:?}", profiles.hits());
        let add = hit(&profiles, HIT_ADD);
        assert!(add.height() >= 30.0, "the add target is too small: {add:?}");
        assert!(add.right() <= w && add.bottom() <= h, "{add:?}");

        press(&mut profiles, &ctx, HIT_ADD, w, h);
        assert_eq!(profiles.page(), Page::Add);
        let _ = draw_panel(&mut profiles, &ctx, w, h);
        assert!(
            ctx.read_response(egui::Id::new(NEW_NAME)).is_some()
                && ctx.read_response(egui::Id::new(NEW_ADDRESS)).is_some(),
            "the add page lays out both fields"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// Tapping the row itself chooses that server; the "⋯" opens the menu
    /// instead, so a thumb aiming at one does not fire the other.
    #[test]
    fn tapping_a_row_selects_it_and_the_menu_button_does_not() {
        let dir = temp_dir("select");
        let mut profiles = Profiles::load_from(&dir);
        let id = profiles.add("desk", "https://desk.example").expect("add");
        let ctx = egui::Context::default();
        let (w, h) = (984.0, 553.0);
        let _ = draw_panel(&mut profiles, &ctx, w, h);

        press(&mut profiles, &ctx, &format!("{HIT_MENU}{id}"), w, h);
        assert_eq!(profiles.page(), Page::Menu);
        assert_eq!(profiles.take_selected(), None, "the menu is not a choice");

        // Back to the list, then pick the row itself.
        profiles.menu = None;
        let _ = draw_panel(&mut profiles, &ctx, w, h);
        press(&mut profiles, &ctx, &format!("{HIT_ROW}{id}"), w, h);
        assert_eq!(
            profiles.take_selected().map(|(_, address)| address),
            Some("https://desk.example".to_string())
        );
        assert_eq!(
            profiles.ordered()[0].id,
            id,
            "the choice moves to the front"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// Delete asks first, and Cancel keeps the row.
    #[test]
    fn delete_asks_first_and_cancel_keeps_the_row() {
        let dir = temp_dir("delete");
        let mut profiles = Profiles::load_from(&dir);
        let id = profiles.add("desk", "https://desk.example").expect("add");
        let ctx = egui::Context::default();
        let (w, h) = (984.0, 553.0);

        profiles.begin_delete(&id);
        assert_eq!(profiles.page(), Page::ConfirmDelete);
        assert_eq!(profiles.len(), 1, "asking deletes nothing");
        let _ = draw_panel(&mut profiles, &ctx, w, h);
        press(&mut profiles, &ctx, HIT_CANCEL, w, h);
        assert_eq!(profiles.page(), Page::List);
        assert_eq!(profiles.len(), 1, "cancel kept the row");

        profiles.begin_delete(&id);
        let _ = draw_panel(&mut profiles, &ctx, w, h);
        press(&mut profiles, &ctx, HIT_DELETE, w, h);
        assert_eq!(profiles.len(), 0, "confirming removed it");
        assert_eq!(profiles.page(), Page::List);
        let _ = fs::remove_dir_all(&dir);
    }

    /// The edit page saves and cancels; the USB preset's address stays fixed.
    #[test]
    fn the_edit_page_saves_and_cancels() {
        let dir = temp_dir("edit");
        let mut profiles = Profiles::load_from(&dir);
        let id = profiles.add("desk", "https://desk.example").expect("add");
        let ctx = egui::Context::default();
        let (w, h) = (984.0, 553.0);

        profiles.begin_edit(&id);
        profiles.edit_name = "office".to_string();
        profiles.edit_address = "https://office.example".to_string();
        let _ = draw_panel(&mut profiles, &ctx, w, h);
        press(&mut profiles, &ctx, HIT_SAVE, w, h);
        assert_eq!(profiles.page(), Page::List);
        assert_eq!(
            profiles.get(&id).map(|row| row.name.as_str()),
            Some("office")
        );
        assert_eq!(
            profiles.get(&id).map(|row| row.address.as_str()),
            Some("https://office.example")
        );

        // The edit is on disk, not only in memory: a reload keeps both fields.
        profiles.save().expect("save");
        let reloaded = Profiles::load_from(&dir);
        let stored = reloaded.get(&id).expect("the row survives a reload");
        assert_eq!(stored.name, "office", "the new name survives a reload");
        assert_eq!(
            stored.address, "https://office.example",
            "the new address survives a reload"
        );

        // Cancel leaves the stored row alone.
        profiles.begin_edit(&id);
        profiles.edit_name = "discarded".to_string();
        let _ = draw_panel(&mut profiles, &ctx, w, h);
        press(&mut profiles, &ctx, HIT_CANCEL, w, h);
        assert_eq!(
            profiles.get(&id).map(|row| row.name.as_str()),
            Some("office")
        );

        // A plaintext LAN address is refused on the edit page too, and the row
        // keeps what it had.
        profiles.begin_edit(&id);
        profiles.edit_address = "http://192.168.1.4:7421".to_string();
        let _ = draw_panel(&mut profiles, &ctx, w, h);
        press(&mut profiles, &ctx, HIT_SAVE, w, h);
        assert_eq!(
            profiles.get(&id).map(|row| row.address.as_str()),
            Some("https://office.example"),
            "a refused address must never replace the stored one"
        );
        assert!(
            profiles.error().is_some_and(|err| err.contains("https://")),
            "the refusal is shown: {:?}",
            profiles.error()
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
