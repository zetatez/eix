//! Top-level event loop: bus events, key/mouse/paste input dispatch and pane routing.

use super::*;
use crate::tui::glyphs;

/// Every 1-based image index named by an `[image N]` placeholder in `text`,
/// in first-seen order and without duplicates.
pub(super) fn image_placeholders(text: &str) -> Vec<usize> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("[image ") {
        let after = &rest[start + "[image ".len()..];
        let Some(end) = after.find(']') else {
            break;
        };
        if let Ok(index) = after[..end].trim().parse::<usize>() {
            if index > 0 && !out.contains(&index) {
                out.push(index);
            }
        }
        rest = &after[end..];
    }
    out
}

/// Keep the attachments a draft still references by `[image N]`, in index
/// order. A draft with no placeholder keeps every attachment: images attached
/// before placeholders existed must still send.
pub(super) fn referenced_images(text: &str, images: Vec<String>) -> Vec<String> {
    let mut indices = image_placeholders(text);
    if indices.is_empty() {
        return images;
    }
    indices.sort_unstable();
    indices
        .into_iter()
        .filter_map(|index| images.get(index - 1).cloned())
        .collect()
}

/// Pasted screenshots are copies, not documents: drop stale ones so the spill
/// directory tracks recent work instead of growing forever. Anything still
/// attached to a prompt survives, however old it is: deleting a file a queued
/// prompt names would turn a valid submit into `cannot read image`.
pub(super) fn prune_pasted_images(
    dir: &std::path::Path,
    keep: &std::path::Path,
    referenced: &[String],
) {
    const MAX_AGE: Duration = Duration::from_secs(30 * 24 * 60 * 60);
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path == keep
            || referenced
                .iter()
                .any(|kept| kept == &path.to_string_lossy())
        {
            continue;
        }
        let recent = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age < MAX_AGE);
        if !recent {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Two clicks on the same cell within this window count as a double click.
const DOUBLE_CLICK: Duration = Duration::from_millis(400);

impl App {
    /// Replace the cached catalog and, when the picker is open, its rows.
    ///
    /// Both the `model.list` reply and the daemon's background
    /// `model.catalog` notification land here, so a stale list that was shown
    /// immediately is replaced in place instead of restarting the picker.
    pub(super) fn apply_model_catalog(
        &mut self,
        models: Vec<ModelInfo>,
        warnings: Vec<String>,
        stale: bool,
    ) {
        let count = models.len();
        self.models = models;
        self.model_warnings = warnings.clone();
        let plan_kind = self
            .picker
            .as_ref()
            .is_some_and(|picker| picker.kind == PickerKind::PlanModels);
        let command = if plan_kind { "model-plan" } else { "model" };
        let current = self.focused_view().and_then(|view| {
            if plan_kind {
                view.session.plan_model.clone()
            } else {
                view.session.model.clone()
            }
        });
        let items = model_picker_items(&self.models, command, &self.model_warnings);
        let selected = current
            .as_deref()
            .and_then(|model| {
                let (base, variant) = split_model_variant(model);
                items
                    .iter()
                    .position(|item| item.value == model)
                    .or_else(|| {
                        (variant == Some("none"))
                            .then(|| items.iter().position(|item| item.value == base))
                            .flatten()
                    })
            })
            .unwrap_or(0);
        if let Some(picker) = &mut self.picker {
            if matches!(picker.kind, PickerKind::Models | PickerKind::PlanModels) {
                picker.set_items(items);
                picker.selected = selected;
                picker.loading = false;
            }
        }
        // The status line still records the outcome while the picker is open:
        // a provider that failed is the reason a model is missing, and the
        // overlay suppresses the rendered status unless it is about a warning
        // the user needs. `stale` says the rows on screen are being replaced.
        self.status = format!("{count} model(s)");
        if stale {
            self.status.push_str(" · refreshing catalog");
        }
        if let Some(warning) = warnings.first() {
            self.status.push_str(&format!(" · {warning}"));
        }
        if warnings.len() > 1 {
            self.status
                .push_str(&format!(" (+{} more)", warnings.len() - 1));
        }
    }

    pub fn handle_paste(&mut self, text: &str) {
        // Some terminals swallow Ctrl-V themselves and forward only the paste
        // event. A clipboard holding nothing but an image reaches us as an
        // empty paste, so attach the image instead of dropping the keystroke.
        if text.is_empty() {
            if let Some(bytes) = crate::tui::read_clipboard_image() {
                if let Err(err) = self.attach_clipboard_image(&bytes) {
                    self.status = err;
                }
            }
            return;
        }
        if self.cmdline.is_some() {
            if let Some(cmdline) = self.cmdline.as_mut() {
                cmdline.insert_str(text);
            }
            self.reset_cmdline_menu_selection();
            return;
        }
        self.focus = Focus::Input;
        // Terminal drag-and-drop usually arrives as a bracketed paste of one
        // or more paths. Attach them instead of dumping quoted paths into the
        // prompt. Normal text pastes unchanged.
        let cwd = self
            .focused_view()
            .map(|view| view.session.cwd.clone())
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
        if let Some(paths) = parse_image_paths(text, &cwd) {
            let mut added = 0;
            for path in paths {
                if !self.pending_images.contains(&path) {
                    self.pending_images.push(path);
                    added += 1;
                }
            }
            self.insert_image_placeholders(added);
            self.status = format!(
                "attached {} image(s) for the next prompt · Backspace removes",
                self.pending_images.len()
            );
            return;
        }
        self.input.paste(text);
    }

    /// Paste from the desktop clipboard through the same path as a terminal
    /// paste, so a copied image path attaches instead of becoming text.
    fn paste_clipboard(&mut self) {
        // Read text only when there is no image: each read spawns a native
        // helper, and on Windows that is a PowerShell process.
        let image = crate::tui::read_clipboard_image();
        let text = if image.is_none() {
            crate::tui::read_clipboard()
        } else {
            None
        };
        self.apply_clipboard(image, text);
    }

    /// Decide what a clipboard read becomes. Kept free of OS calls so the
    /// priority rules are testable without a desktop session.
    pub(super) fn apply_clipboard(&mut self, image: Option<Vec<u8>>, text: Option<String>) {
        // Images win over text: a screenshot copied from a browser or an image
        // editor often also offers `text/html`, and pasting that markup as
        // prompt text is never what the user meant.
        if let Some(bytes) = image {
            if let Err(err) = self.attach_clipboard_image(&bytes) {
                self.status = err;
            }
            return;
        }
        if let Some(text) = text {
            // `handle_paste` overwrites this for image paths; for plain text it
            // leaves the status alone.
            self.status = format!("pasted {} chars", text.chars().count());
            self.handle_paste(&text);
            return;
        }
        self.status =
            "clipboard is empty (images need wl-paste, xclip, pngpaste or PowerShell)".into();
    }

    /// Normal-mode `p`/`P` with an empty register: a clipboard image becomes an
    /// attachment, text pastes like a yank. Returns whether the clipboard held
    /// anything, so an empty one leaves the key to Vim.
    pub(super) fn apply_clipboard_normal(
        &mut self,
        image: Option<Vec<u8>>,
        text: Option<String>,
        forward: bool,
    ) -> bool {
        if let Some(bytes) = image {
            if let Err(err) = self.attach_clipboard_image(&bytes) {
                self.status = err;
            }
            return true;
        }
        let Some(text) = text else {
            return false;
        };
        let chars = text.chars().count();
        self.input.paste_external(&text, forward);
        self.status = format!("pasted {chars} chars");
        true
    }

    /// Save clipboard bytes in the daemon's spill directory and attach them to
    /// the next prompt. Attachments travel as paths, so the file has to live
    /// where the daemon's path guard allows (the workspace or its spill root).
    /// The extension follows the bytes, never the clipboard's own label.
    pub(super) fn attach_clipboard_image(&mut self, bytes: &[u8]) -> Result<(), String> {
        let Some(extension) = crate::tui::image_extension(bytes) else {
            return Err("clipboard does not hold a PNG, JPEG, GIF or WebP image".into());
        };
        std::fs::create_dir_all(&self.pasted_dir)
            .map_err(|err| format!("cannot create {}: {err}", self.pasted_dir.display()))?;
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or_default();
        let path = self.pasted_dir.join(format!("paste-{stamp}.{extension}"));
        std::fs::write(&path, bytes).map_err(|err| format!("cannot save pasted image: {err}"))?;
        let path = path.to_string_lossy().into_owned();
        let mut referenced = self.pending_images.clone();
        referenced.extend(self.inflight_images.iter().cloned());
        prune_pasted_images(&self.pasted_dir, std::path::Path::new(&path), &referenced);
        let mut added = false;
        if !self.pending_images.contains(&path) {
            self.pending_images.push(path);
            added = true;
        }
        if added {
            self.insert_image_placeholders(1);
        }
        self.status = format!(
            "pasted image · {} image(s) for the next prompt · Backspace removes",
            self.pending_images.len()
        );
        Ok(())
    }

    /// The next free `[image N]` number: one past the largest placeholder the
    /// draft already contains, or 1 for an empty draft.
    pub(super) fn next_image_index(&self) -> usize {
        image_placeholders(&self.input.text())
            .into_iter()
            .max()
            .unwrap_or(0)
            + 1
    }

    /// Insert one placeholder per newly attached image at the prompt cursor,
    /// space-separated so several pasted images read as one run.
    pub(super) fn insert_image_placeholders(&mut self, count: usize) {
        if count == 0 {
            return;
        }
        let start = self.next_image_index();
        let placeholders: Vec<String> = (0..count)
            .map(|offset| format!("[image {}]", start + offset))
            .collect();
        self.input.insert_text(&placeholders.join(" "));
    }

    /// Drop the image the attachment strip is showing, so the thumbnail and the
    /// `[image i/n]` counter both change on the same keystroke. The file stays
    /// on disk: a queued prompt or an earlier turn may still point at it, and
    /// the spill directory prunes unreferenced files on its own schedule.
    pub(super) fn detach_image(&mut self) -> bool {
        if self.pending_images.is_empty() {
            return false;
        }
        let path = self.pending_images.remove(0);
        let name = std::path::Path::new(&path)
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.clone());
        let remaining = self.pending_images.len();
        self.status = if remaining == 0 {
            format!("removed image · {name}")
        } else {
            format!("removed image · {remaining} image(s) for the next prompt")
        };
        true
    }

    /// Mouse clicks focus a pane; dragging selects transcript text and copies
    /// it on release. A click without a drag still toggles the block under the
    /// cursor, except that clicking a subagent card opens its session. The
    /// wheel scrolls the pane under the cursor.
    pub fn handle_mouse(&mut self, mouse: MouseEvent, tx: &UnboundedSender<Command>) {
        self.ctrl_w_at = None;
        self.restore_leader_status();
        self.pending_leader = false;
        let (x, y) = (mouse.column, mouse.row);
        // An open picker owns the mouse: its rows are directly clickable and
        // the wheel moves the selection. Clicks behind the dialog must not
        // start a selection or open another menu.
        if self.picker.is_some() {
            self.picker_mouse(mouse, tx);
            return;
        }
        // The magnified image viewer is modal: a left click outside its frame
        // dismisses it, a click inside leaves it alone, and nothing reaches
        // the transcript behind it.
        if self.image_view.is_some() {
            if let MouseEventKind::Up(MouseButton::Left) = mouse.kind {
                let inside = self.image_view.as_ref().is_some_and(|view| {
                    let rect = view.rect;
                    !rect.is_empty()
                        && x >= rect.x
                        && x < rect.x.saturating_add(rect.width)
                        && y >= rect.y
                        && y < rect.y.saturating_add(rect.height)
                });
                if !inside {
                    self.image_view = None;
                }
            }
            return;
        }
        // The git window owns clicks and scrolls inside its own columns, so they
        // never reach the transcript selection or pane focus below. An open
        // overlay draws over it, so it keeps the mouse to itself.
        if self.overlay_closed() && self.git_changes_mouse(mouse) {
            return;
        }
        // The worker strip slides horizontally when the pane cannot show every
        // worker. The wheel over the strip reaches hidden tiles without opening
        // a pane; a strip that fits has no nonzero offset to move.
        if matches!(
            mouse.kind,
            MouseEventKind::ScrollUp
                | MouseEventKind::ScrollDown
                | MouseEventKind::ScrollLeft
                | MouseEventKind::ScrollRight
        ) {
            let strip = self.worker_strip_areas.iter().find(|(rect, _)| {
                x >= rect.x
                    && x < rect.x.saturating_add(rect.width)
                    && y >= rect.y
                    && y < rect.y.saturating_add(rect.height)
            });
            if let Some((_, coordinator)) = strip {
                let entry = self
                    .worker_strip_scroll
                    .entry(coordinator.clone())
                    .or_insert(0);
                *entry = match mouse.kind {
                    MouseEventKind::ScrollUp | MouseEventKind::ScrollLeft => {
                        (*entry).saturating_sub(1)
                    }
                    _ => (*entry).saturating_add(1),
                };
                return;
            }
        }
        // Hover marks the tile a click would open. Terminals that do not report
        // motion simply leave the border quiet.
        if matches!(mouse.kind, MouseEventKind::Moved) {
            self.worker_tile_hover = self.worker_tile_at(x, y);
        }
        // A click on a coordinator's worker tile toggles that worker: an open
        // pane closes, so the same control both opens and dismisses the live
        // transcript. The coordinator pane stays, so no click can empty the
        // layout.
        if let MouseEventKind::Down(MouseButton::Left) = mouse.kind {
            if let Some(session_id) = self.worker_tile_at(x, y) {
                if let Some(index) = self.open_session(&session_id) {
                    if self.close_pane(index).is_some() {
                        self.status = "worker pane closed".into();
                    } else {
                        self.focus_pane(index);
                    }
                } else {
                    self.open_or_focus_session_id(session_id, tx);
                }
                return;
            }
        }
        let pane = self.pane_at(x, y).filter(|index| *index < self.views.len());
        if let Some(index) = pane {
            match mouse.kind {
                MouseEventKind::ScrollUp => {
                    self.focused = index;
                    self.scroll_focused(-3);
                    return;
                }
                MouseEventKind::ScrollDown => {
                    self.focused = index;
                    self.scroll_focused(3);
                    return;
                }
                _ => {}
            }
        }

        // A right-click on one of the user's own bubbles opens the same
        // revert / fork / rewind menu as a left click, without starting a text
        // selection.
        if let MouseEventKind::Down(MouseButton::Right) = mouse.kind {
            let Some(index) = pane else {
                return;
            };
            self.focused = index;
            self.focus = Focus::Transcript;
            let rect = self.pane_areas.get(index).copied().unwrap_or_default();
            if rect.width < 3 || rect.height < 3 {
                return;
            }
            if let Some((line, column)) = self.selection_position(index, rect, x, y, false) {
                if let Some(seq) = self.views[index].user_at(line, column) {
                    self.views[index].selection = None;
                    self.pending_message_seq = Some(seq);
                    self.open_picker(PickerKind::MessageActions, tx);
                }
            }
            return;
        }

        // A click on the tab strip switches panes without moving the text
        // cursor away from the prompt, mirroring `Ctrl-N`/`Ctrl-1..9`.
        if let MouseEventKind::Down(MouseButton::Left) = mouse.kind {
            let tab = self
                .tab_areas
                .iter()
                .find(|(rect, index)| {
                    *index < self.views.len()
                        && x >= rect.x
                        && x < rect.x.saturating_add(rect.width)
                        && y >= rect.y
                        && y < rect.y.saturating_add(rect.height)
                })
                .map(|(_, index)| *index);
            if let Some(index) = tab {
                for view in &mut self.views {
                    view.selection = None;
                }
                self.focus_pane(index);
                return;
            }
        }

        let active = self
            .views
            .iter()
            .position(|view| view.selection.is_some_and(|selection| selection.dragging));
        let index = match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                let Some(index) = pane else {
                    self.focus = Focus::Input;
                    for view in &mut self.views {
                        view.selection = None;
                    }
                    return;
                };
                self.focused = index;
                self.focus = Focus::Transcript;
                for view in &mut self.views {
                    view.selection = None;
                }
                index
            }
            MouseEventKind::Drag(MouseButton::Left) | MouseEventKind::Up(MouseButton::Left) => {
                // Keep tracking the pane where the drag started, even when the
                // pointer crosses into another pane or leaves the transcript.
                let Some(index) = active else {
                    return;
                };
                index
            }
            _ => return,
        };
        let rect = self.pane_areas.get(index).copied().unwrap_or_default();
        if rect.width < 3 || rect.height < 3 {
            return;
        }

        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                let position = self.selection_position(index, rect, x, y, false);
                self.views[index].selection = position.map(|(line, column)| TextSelection {
                    anchor: (line, column),
                    cursor: (line, column),
                    dragging: true,
                    moved: false,
                });
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                let Some(selection) = self.views[index].selection else {
                    return;
                };
                if !selection.dragging {
                    return;
                }
                let Some(position) = self.selection_position(index, rect, x, y, true) else {
                    return;
                };
                let view = &mut self.views[index];
                if let Some(selection) = view.selection.as_mut() {
                    if position != selection.cursor {
                        selection.moved = true;
                        selection.cursor = position;
                    }
                }
            }
            MouseEventKind::Up(MouseButton::Left) => {
                let mut copied = None;
                let mut fold = None;
                let mut jump = None;
                let mut clicked = None;
                {
                    let view = &mut self.views[index];
                    view.ensure_text_lines();
                    let Some(selection) = view.selection.as_mut() else {
                        return;
                    };
                    selection.dragging = false;
                    if selection.moved {
                        let text =
                            selection_text(&view.text_lines, &view.copy_overrides, selection);
                        if !text.is_empty() {
                            copied = Some(text);
                        }
                    } else {
                        clicked = Some(selection.anchor);
                    }
                }
                if let Some((line, column)) = clicked {
                    let now = Instant::now();
                    let double = self.last_click.is_some_and(|(at, view, l, c)| {
                        view == index
                            && l == line
                            && c == column
                            && now.duration_since(at) <= DOUBLE_CLICK
                    });
                    self.last_click = (!double).then_some((now, index, line, column));
                    if double {
                        if let Some(queue_index) = self.views[index].queued_at(line) {
                            self.views[index].selection = None;
                            let session_id = self.views[index].session.id.clone();
                            if let Some((text, cancelled)) =
                                self.take_queued(&session_id, queue_index)
                            {
                                // Keep anything the user was already typing; the
                                // recalled prompt joins it as an editable block.
                                let recalled = if self.input.is_empty() {
                                    text
                                } else {
                                    format!("{}\n{}", self.input.text(), text)
                                };
                                self.replace_prompt_text(&recalled);
                                self.focus = Focus::Input;
                                self.status = if cancelled {
                                    "cancelled prompt restored to the input · edit and send again"
                                        .into()
                                } else {
                                    "queued prompt moved to the input · edit and send again".into()
                                };
                                let _ = tx.send(Command::DraftSet {
                                    session_id,
                                    text: recalled.clone(),
                                });
                                self.last_saved_draft = recalled;
                            }
                            return;
                        }
                    }
                    if let Some(url) = self.views[index].link_at(line, column).map(str::to_string) {
                        self.views[index].selection = None;
                        self.open_link(&url);
                        return;
                    }
                    if let Some(code) = self.views[index]
                        .code_copy_at(line, column)
                        .map(str::to_string)
                    {
                        self.views[index].selection = None;
                        self.push_toast(
                            format!(
                                "Copied {} line{}",
                                code.lines().count().max(1),
                                if code.lines().count() == 1 { "" } else { "s" }
                            ),
                            ToastTone::Success,
                            COPY_TOAST_DISPLAY,
                        );
                        self.input.set_register_text(&code);
                        self.pending_clipboard = Some(code);
                        return;
                    }
                    // A click on a transcript image opens the magnified viewer
                    // for it; the hit box comes from the same `placement_rect`
                    // the draw path paints into.
                    if self.image_view.is_none() {
                        if let Some(view) = self.image_at(index, x, y) {
                            self.views[index].selection = None;
                            self.image_view = Some(view);
                            return;
                        }
                    }
                    let parent_link = self.views[index]
                        .text_lines
                        .get(line)
                        .is_some_and(|text| is_parent_link(text));
                    if parent_link {
                        self.views[index].selection = None;
                        self.back_to_parent(tx);
                        return;
                    }
                    // Clicking anywhere in one of the user's own bubbles opens
                    // the revert / fork / rewind menu for that turn.
                    if self.overlay_closed() {
                        if let Some(seq) = self.views[index].user_at(line, column) {
                            self.views[index].selection = None;
                            self.pending_message_seq = Some(seq);
                            self.open_picker(PickerKind::MessageActions, tx);
                            return;
                        }
                    }
                    let view = &self.views[index];
                    let candidate = view.slots.get(line).and_then(|slot| *slot);
                    if let Some(candidate) = candidate {
                        let text = view
                            .text_lines
                            .get(line)
                            .map(String::as_str)
                            .unwrap_or_default();
                        // A subagent header folds from its status dot and
                        // opens the child session from the `↳ name` part.
                        let is_subagent_header = text.starts_with("  ") && text.contains(" ↳ ");
                        if is_subagent_header && column > 3 {
                            jump = view
                                .subagent_session_for_fold(candidate.id)
                                .map(str::to_string);
                        }
                        if jump.is_none() {
                            fold = Some(candidate);
                        }
                    }
                }
                if let Some(session_id) = jump {
                    self.views[index].selection = None;
                    self.open_or_focus_session_id(session_id, tx);
                } else if let Some(fold) = fold {
                    let view = &mut self.views[index];
                    view.folds.insert(fold.id, !fold.open);
                    // The user now owns this fold.
                    view.selection = None;
                } else if let Some(text) = copied {
                    self.push_toast(
                        format!("Copied {} chars", text.chars().count()),
                        ToastTone::Success,
                        COPY_TOAST_DISPLAY,
                    );
                    // Seed the prompt's unnamed register too: normal-mode `p`
                    // can then paste the same text even if the native
                    // clipboard helper is unavailable.
                    self.input.set_register_text(&text);
                    self.pending_clipboard = Some(text);
                } else {
                    // A plain click, or a drag over nothing, leaves no
                    // zero-width selection behind.
                    self.views[index].selection = None;
                }
            }
            _ => {}
        }
    }

    /// Session id of the worker tile under the cursor, if any.
    fn worker_tile_at(&self, x: u16, y: u16) -> Option<String> {
        self.worker_tile_areas
            .iter()
            .find(|(rect, _)| {
                x >= rect.x
                    && x < rect.x.saturating_add(rect.width)
                    && y >= rect.y
                    && y < rect.y.saturating_add(rect.height)
            })
            .map(|(_, session_id)| session_id.clone())
    }

    /// Open a transcript link with the desktop handler. Only the schemes
    /// accepted by [`is_openable_url`] reach the opener, and the URL is passed
    /// as a single argument so it can never be interpreted as shell syntax.
    /// Spawn failures surface as a warning toast; a detached waiter reaps the
    /// opener without blocking the UI.
    fn open_link(&mut self, url: &str) {
        let url = url.trim();
        if !is_openable_url(url) {
            return;
        }
        let mut command = if cfg!(target_os = "macos") {
            let mut command = std::process::Command::new("open");
            command.arg(url);
            command
        } else if cfg!(target_os = "windows") {
            let mut command = std::process::Command::new("cmd");
            command.args(["/C", "start", "", url]);
            command
        } else {
            let mut command = std::process::Command::new("xdg-open");
            command.arg(url);
            command
        };
        match command
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
        {
            Ok(mut child) => {
                std::thread::spawn(move || {
                    let _ = child.wait();
                });
            }
            Err(err) => self.push_toast(
                format!("cannot open link: {err}"),
                ToastTone::Warning,
                WARNING_TOAST_DISPLAY,
            ),
        }
    }

    /// Map a screen cell to a transcript line/column, clamping drags to the
    /// pane and auto-scrolling when the pointer crosses its top or bottom.
    pub(super) fn selection_position(
        &mut self,
        index: usize,
        rect: Rect,
        x: u16,
        y: u16,
        dragging: bool,
    ) -> Option<(usize, usize)> {
        let borders = pane_borders(&self.pane_areas, index);
        let left = rect
            .x
            .saturating_add(u16::from(borders.contains(Borders::LEFT)));
        let right = rect
            .x
            .saturating_add(rect.width)
            .saturating_sub(u16::from(borders.contains(Borders::RIGHT)));
        // A coordinating pane pads its transcript down by the worker strip, so
        // the first transcript row sits below the border by that many rows.
        // Without this the whole line calculation is off by the strip and a
        // click lands on a different block than the one under the cursor.
        let strip_rows = self.pane_strip_rows(index);
        let top = rect
            .y
            .saturating_add(u16::from(borders.contains(Borders::TOP)))
            .saturating_add(strip_rows);
        let bottom = rect
            .y
            .saturating_add(rect.height)
            .saturating_sub(u16::from(borders.contains(Borders::BOTTOM)));
        if right <= left || bottom <= top {
            return None;
        }
        if !dragging && (x < left || x >= right || y < top || y >= bottom) {
            return None;
        }

        // A pane pinned by an open approval or question card stays on its
        // tail while the card waits; dragging never scrolls it off.
        let card_open = dragging
            && self
                .views
                .get(index)
                .is_some_and(|view| self.card_open_for(&view.session.id));
        let view = &mut self.views[index];
        view.ensure_text_lines();
        if dragging {
            let inner_height = rect
                .height
                .saturating_sub(u16::from(borders.contains(Borders::TOP)))
                .saturating_sub(u16::from(borders.contains(Borders::BOTTOM)))
                .saturating_sub(strip_rows) as usize;
            if y < top {
                view.history_armed = true;
                if view.scroll > 0 {
                    view.scroll -= 1;
                    if !card_open {
                        view.follow = false;
                    }
                }
            } else if y >= bottom {
                let max_scroll = view.line_count.saturating_sub(inner_height);
                if view.scroll < max_scroll {
                    view.scroll += 1;
                    if !card_open {
                        view.follow = false;
                    }
                }
            }
        }
        let x = x.clamp(left, right.saturating_sub(1));
        let y = y.clamp(top, bottom.saturating_sub(1));
        let line = view.scroll.saturating_add(y.saturating_sub(top) as usize);
        if view.text_lines.is_empty() {
            return Some((line, 0));
        }
        let line = line.min(view.text_lines.len() - 1);
        let width = glyphs::width(view.text_lines[line].as_str());
        Some((line, ((x - left) as usize).min(width)))
    }

    pub fn handle_event(&mut self, event: Event, tx: &UnboundedSender<Command>) {
        match event {
            Event::Hello(hello) => {
                self.connected = true;
                if hello.protocol != eix_core::PROTOCOL_VERSION {
                    self.error = Some(format!(
                        "daemon speaks protocol {}, client expects {}",
                        hello.protocol,
                        eix_core::PROTOCOL_VERSION
                    ));
                }
                // A build mismatch is not fatal, but it must be visible: the
                // daemon keeps its old config until it is restarted.
                let diagnosis = eix_core::version::diagnose(
                    eix_core::PROTOCOL_VERSION,
                    &eix_core::build_version!(),
                    &hello,
                    None,
                );
                if let Some(action) = &diagnosis.action {
                    // An older daemon that omits `build` keeps working, so it
                    // stays a status line instead of an error.
                    if hello.protocol == eix_core::PROTOCOL_VERSION && !hello.build.is_empty() {
                        self.error = Some(format!("{}: {action}", diagnosis.headline));
                    }
                }
                self.status = format!(
                    "connected to eixd {}",
                    if hello.build.is_empty() {
                        hello.version.as_str()
                    } else {
                        hello.build.as_str()
                    }
                );
                self.subagent_concurrency = hello.max_parallel_subagents;
                self.hello = Some(hello);
                // Fetch the catalog once so the prompt header can show the
                // raw model id and provider before `/model` is opened.
                let _ = tx.send(Command::ListModels { refresh: false });
                let _ = tx.send(Command::ListIntegrations);
            }
            Event::Integrations(integrations) => {
                for state in integrations {
                    self.integrations.insert(state.session_id.clone(), state);
                }
            }
            Event::Sessions(sessions, projects, counts) => {
                self.sessions = sessions;
                self.projects = projects;
                self.project_counts = counts;
                if !self.initialized {
                    self.initialized = true;
                    self.startup_coordinator_pending = false;
                    let index = if let Some(needle) = self.initial_session.as_deref() {
                        self.restore_sessions.clear();
                        self.restore_queue.clear();
                        self.restore_focused = None;
                        match self.find_session(needle) {
                            Some(index) => Some(index),
                            None => {
                                self.error = Some(format!("unknown session {needle:?}"));
                                (!self.sessions.is_empty())
                                    .then(|| self.selected.min(self.sessions.len() - 1))
                            }
                        }
                    } else {
                        let restored = self.take_restore_sessions();
                        match restored.split_first() {
                            Some((first, rest)) => {
                                self.restore_queue = rest.to_vec();
                                self.sessions
                                    .iter()
                                    .position(|session| session.id == *first)
                            }
                            // No saved panes for this directory: open its
                            // workspace coordinator, else the newest ordinary
                            // session here, else fall through to a fresh one.
                            None => self
                                .startup_coordinator()
                                .or_else(|| self.workspace_coordinator())
                                .or_else(|| self.last_session_for_cwd()),
                        }
                    };
                    match index {
                        Some(index) => self.select_session(index, tx),
                        // A launch from a new directory gets its own session
                        // instead of attaching to an unrelated one.
                        None => self.create_session(tx, None),
                    }
                    // Startup recovery leaves a turn that was running across a
                    // daemon restart as `paused`. Resume every such user
                    // session, not only the panes restored from the previous
                    // workspace, so a reboot does not strand work in a session
                    // that was closed (or on another cwd) at shutdown.
                    let interrupted: Vec<String> = self
                        .sessions
                        .iter()
                        .filter(|session| {
                            !session.is_agent() && session.status == SessionStatus::Paused
                        })
                        .map(|session| session.id.clone())
                        .collect();
                    for session_id in interrupted {
                        self.queue_resume(&session_id);
                    }
                } else {
                    self.reselect_current();
                }
            }
            Event::Attached(attached) => self.attached(attached, tx),
            Event::InputHistory { session_id, events } => {
                if self.focused_session_id().as_deref() == Some(session_id.as_str()) {
                    if let Some(picker) = self
                        .picker
                        .as_mut()
                        .filter(|picker| picker.kind == PickerKind::Timeline)
                    {
                        picker.set_items(timeline_picker_items(&events));
                        self.status = format!(
                            "timeline: {} user message(s) · last 3 days",
                            picker.items.len()
                        );
                    }
                }
            }
            Event::Resynced { session_id, events } => {
                if let Some(index) = self
                    .views
                    .iter()
                    .position(|view| view.session.id == session_id)
                {
                    let added = self.views[index].merge_events(events);
                    self.status = if added == 0 {
                        "resynced: no missed events".into()
                    } else {
                        format!("resynced: {added} missed event(s)")
                    };
                }
            }
            Event::HistoryPage {
                session_id,
                events,
                has_more,
            } => self.history_page(session_id, events, has_more),
            Event::Peeked {
                session_id,
                events,
                has_more,
                error,
            } => {
                let status = {
                    let Some(side) = self
                        .side
                        .as_mut()
                        .filter(|side| side.session_id == session_id)
                    else {
                        return;
                    };
                    side.loading = false;
                    side.has_more = has_more;
                    match error {
                        Some(error) => format!("side view failed: {error}"),
                        None => {
                            side.events = events;
                            side.scroll = 0;
                            format!("side view · {}", side.title)
                        }
                    }
                };
                self.status = status;
            }
            Event::Created(session) => {
                self.creating = false;
                let id = session.id.clone();
                if session.worktree.is_none() {
                    self.created_sessions.insert(id.clone());
                }
                self.upsert_session(session, true);
                self.selected = self
                    .sessions
                    .iter()
                    .position(|session| session.id == id)
                    .unwrap_or(0);
                self.pending_attach = Some(PendingAttach {
                    session_id: id.clone(),
                    slot: AttachSlot::New,
                });
                self.error = None;
                self.status = "session created".into();
                let _ = tx.send(Command::Attach(id));
            }
            Event::Forked(session) => {
                let id = session.id.clone();
                let name = session.name.clone();
                let worktree = session.worktree.clone();
                self.upsert_session(session, true);
                self.selected = self
                    .sessions
                    .iter()
                    .position(|session| session.id == id)
                    .unwrap_or(0);
                self.pending_attach = Some(PendingAttach {
                    session_id: id.clone(),
                    slot: AttachSlot::New,
                });
                self.error = None;
                self.status = match worktree {
                    Some(path) => format!("forked {name} · worktree {}", path.display()),
                    None => format!("forked {name} · shared workspace"),
                };
                let _ = tx.send(Command::Attach(id));
            }
            Event::Branched(session) => {
                let id = session.id.clone();
                let name = session.name.clone();
                self.upsert_session(session, true);
                self.selected = self
                    .sessions
                    .iter()
                    .position(|session| session.id == id)
                    .unwrap_or(0);
                self.pending_attach = Some(PendingAttach {
                    session_id: id.clone(),
                    slot: AttachSlot::Existing(self.focused),
                });
                self.error = None;
                self.status = format!("branched {name} · original kept in sessions");
                let _ = tx.send(Command::Attach(id));
            }
            Event::ContextInfo {
                session_id,
                all,
                info,
            } => {
                let text = render_context_ledger(&info, all);
                let title = if all {
                    format!("context · {} · all entries", short_id(&session_id))
                } else {
                    format!(
                        "context · {} · /context all for entries",
                        short_id(&session_id)
                    )
                };
                self.open_text_view(title, &text);
                self.status = format!(
                    "{} / {} tokens · Esc close",
                    info.total_tokens, info.budget_tokens
                );
            }
            Event::Stats { session_id, info } => {
                // The sidebar never steals focus or keys, so a reply is only
                // useful if it answers for the pane the charts are showing. A
                // stale reply (the user switched panes while it was in flight)
                // is dropped rather than moving the selection under them.
                self.update_stats(&session_id, info);
            }
            Event::PickerData { kind, items, query } => {
                let Some(picker) = &mut self.picker else {
                    return;
                };
                if picker.kind.data_kind() != Some(kind.as_str()) {
                    return;
                }
                // A grep response can arrive after the user typed more; keep
                // the newer query's rows instead of flashing stale matches.
                if kind == eix_core::KIND_GREP
                    && query.as_deref().unwrap_or_default() != picker.query.trim()
                {
                    return;
                }
                let count = items.len();
                let grep = kind == eix_core::KIND_GREP;
                picker.set_items(items);
                picker.selected = 0;
                picker.loading = false;
                if grep {
                    self.status = if count == 0 {
                        "grep: no matches".into()
                    } else {
                        format!("grep: {count} match(es)")
                    };
                } else if count == 0 {
                    self.status = format!("no {kind} matched");
                } else {
                    self.status = format!("{count} {kind} row(s)");
                }
            }
            Event::PickerPreview {
                kind,
                value,
                text,
                error,
            } => {
                if let Some(picker) = &mut self.picker {
                    if picker.preview.key.as_deref() == Some(value.as_str())
                        && picker.kind.preview_kind() == Some(kind.as_str())
                    {
                        picker.preview.text = text;
                        picker.preview.rendered = None;
                        picker.preview.rendered_width = 0;
                        picker.preview.error = error;
                        picker.preview.loading = false;
                    }
                }
            }
            Event::DefaultModel(model) => {
                if let Some(hello) = self.hello.as_mut() {
                    hello.model = model.clone();
                }
                let message = format!("default model → {model}");
                self.status = message.clone();
                self.push_toast(message, ToastTone::Success, RELOAD_TOAST_DISPLAY);
            }
            Event::Models {
                models,
                warnings,
                default_model,
                stale,
            } => {
                if !default_model.is_empty() {
                    if let Some(hello) = self.hello.as_mut() {
                        hello.model = default_model;
                    }
                }
                self.apply_model_catalog(models, warnings, stale);
            }
            Event::Agents(agents) => {
                if let Some(picker) = &mut self.picker {
                    if picker.kind == PickerKind::Agents {
                        picker.set_items(agent_picker_items(&agents));
                        picker.selected = 0;
                        picker.loading = false;
                    }
                }
                self.status = format!("{} agent(s)", agents.len());
            }
            Event::Mcp(servers) => {
                // Keep the highlighted server across the post-toggle re-list;
                // the query and the row positions may otherwise change.
                let highlighted =
                    if self.picker.as_ref().map(|picker| picker.kind) == Some(PickerKind::Mcp) {
                        self.selected_picker_value()
                    } else {
                        None
                    };
                self.mcp_servers.clone_from(&servers);
                // The daemon's full list carries each enabled server's real
                // tool count, so nothing listed here is still "connecting".
                self.mcp_connecting.clear();
                // The full list carries the daemon's truth for every server;
                // remember it so a later failed optimistic toggle can roll
                // back to what the daemon last confirmed.
                for server in &servers {
                    self.mcp_confirmed
                        .insert(server.name.clone(), server.enabled);
                }
                if self.picker.as_ref().map(|picker| picker.kind) == Some(PickerKind::Mcp) {
                    if let Some(picker) = &mut self.picker {
                        picker.set_items(mcp_picker_items(&servers, &self.mcp_connecting));
                        picker.loading = false;
                    }
                    let filtered = self.filtered_items();
                    let selected = highlighted
                        .and_then(|name| {
                            filtered.iter().position(|index| {
                                self.picker
                                    .as_ref()
                                    .and_then(|picker| picker.items.get(*index))
                                    .is_some_and(|item| item.value == name)
                            })
                        })
                        .unwrap_or(0);
                    if let Some(picker) = &mut self.picker {
                        picker.selected = selected.min(filtered.len().saturating_sub(1));
                    }
                }
                if servers.is_empty() {
                    self.status = "no MCP servers configured (see [mcp.servers])".into();
                } else {
                    let parts: Vec<String> = servers
                        .iter()
                        .map(|server| {
                            if !server.enabled {
                                format!("{}: disabled", server.name)
                            } else if let Some(error) = &server.error {
                                format!("{}: error — {}", server.name, truncate(error, 60))
                            } else {
                                format!("{}: {} tool(s)", server.name, server.tools)
                            }
                        })
                        .collect();
                    self.status = parts.join(" · ");
                }
            }
            Event::McpToggled {
                name,
                enabled,
                error,
            } => {
                let highlighted =
                    if self.picker.as_ref().map(|picker| picker.kind) == Some(PickerKind::Mcp) {
                        self.selected_picker_value()
                    } else {
                        None
                    };
                match error {
                    None => {
                        // The daemon accepted the toggle and reported the new
                        // state; only this server's row changes.
                        self.mcp_confirmed.insert(name.clone(), enabled);
                        if let Some(row) = self
                            .mcp_servers
                            .iter_mut()
                            .find(|server| server.name == name)
                        {
                            row.enabled = enabled;
                        }
                        // Enabling is only the config flag; the connection is
                        // confirmed by the next `mcp.list`, so the row keeps
                        // showing `connect`. Disabling needs no connection.
                        if !enabled {
                            self.mcp_connecting.remove(&name);
                        }
                        self.status = format!(
                            "mcp: {name} {}",
                            if enabled { "enabled" } else { "disabled" }
                        );
                    }
                    Some(err) => {
                        // Roll the optimistic row back to the last confirmed
                        // state (or the opposite of the failed target).
                        let previous = self.mcp_confirmed.get(&name).copied().unwrap_or(!enabled);
                        if let Some(row) = self
                            .mcp_servers
                            .iter_mut()
                            .find(|server| server.name == name)
                        {
                            row.enabled = previous;
                        }
                        self.mcp_connecting.remove(&name);
                        self.status = format!("mcp: {name} toggle failed: {err}");
                    }
                }
                if self.picker.as_ref().map(|picker| picker.kind) == Some(PickerKind::Mcp) {
                    if let Some(picker) = &mut self.picker {
                        picker.set_items(mcp_picker_items(&self.mcp_servers, &self.mcp_connecting));
                    }
                    let filtered = self.filtered_items();
                    let selected = highlighted
                        .and_then(|name| {
                            filtered.iter().position(|index| {
                                self.picker
                                    .as_ref()
                                    .and_then(|picker| picker.items.get(*index))
                                    .is_some_and(|item| item.value == name)
                            })
                        })
                        .unwrap_or(0);
                    if let Some(picker) = &mut self.picker {
                        picker.selected = selected.min(filtered.len().saturating_sub(1));
                    }
                }
            }
            Event::PluginCommands(commands) => {
                self.set_plugin_commands(commands);
            }
            Event::Plugins {
                list,
                settings,
                surfaces,
            } => {
                self.plugin_failed = list
                    .plugins
                    .iter()
                    .filter(|plugin| plugin.state == eix_core::PluginState::Failed)
                    .map(|plugin| plugin.name.clone())
                    .collect();
                self.plugin_degraded = list
                    .plugins
                    .iter()
                    .filter(|plugin| plugin.state == eix_core::PluginState::Degraded)
                    .map(|plugin| plugin.name.clone())
                    .collect();
                let (title, text, status) = match &settings {
                    Some(settings) => (
                        format!("plugin · {}", settings.plugin),
                        render_plugin_settings(settings, &surfaces),
                        "plugin settings · Esc closes".to_string(),
                    ),
                    None => (
                        "plugins".to_string(),
                        render_plugin_list(&list, &surfaces),
                        format!("{} plugin(s)", list.plugins.len()),
                    ),
                };
                self.open_text_view(title, &text);
                self.status = status;
            }
            Event::PluginHealth {
                total,
                failed,
                degraded,
            } => {
                self.plugin_failed = failed;
                self.plugin_degraded = degraded;
                let unhealthy = self.plugin_failed.len() + self.plugin_degraded.len();
                if unhealthy > 0 {
                    self.status = format!(
                        "plugin health: {unhealthy}/{total} need attention (/plugins doctor)"
                    );
                }
            }
            Event::PluginDoctor(doctor) => {
                let text = render_plugin_doctor(&doctor);
                self.open_text_view("plugin doctor".to_string(), &text);
                self.status = format!("plugin doctor · {} plugin(s)", doctor.plugins.len());
            }
            Event::PluginLogs(logs) => {
                let text = render_plugin_logs(&logs);
                self.open_text_view("plugin logs".to_string(), &text);
                self.status = format!("plugin logs · {} line(s)", logs.entries.len());
            }
            Event::PluginActionDone {
                action,
                name,
                ok,
                message,
            } => {
                if ok {
                    self.status = format!("plugin {name}: {action} ok");
                    self.push_toast(
                        format!("plugin {name}: {action}"),
                        ToastTone::Success,
                        WARNING_TOAST_DISPLAY,
                    );
                } else {
                    self.status = format!("plugin {name}: {action} failed");
                    self.error = Some(message.clone());
                    self.push_toast(
                        format!("plugin {name}: {action} failed"),
                        ToastTone::Warning,
                        WARNING_TOAST_DISPLAY,
                    );
                }
                let _ = tx.send(Command::PluginHealth);
            }
            Event::PluginUiPanel {
                plugin,
                id,
                surface,
                title,
                result,
            } => {
                self.show_plugin_panel(&plugin, &id, &surface, &title, &result);
            }
            Event::PluginUiActionDone {
                plugin,
                id,
                action,
                result,
            } => {
                if !result.ok {
                    let message = result
                        .error
                        .clone()
                        .unwrap_or_else(|| "plugin rejected the action".into());
                    self.status = format!("plugin {plugin}: {action} failed");
                    self.error = Some(message);
                }
                if let Some(prompt) = result.prompt.filter(|prompt| !prompt.trim().is_empty()) {
                    if let Some(session_id) = self.focused_session_id() {
                        if self.session_busy(&session_id) {
                            self.enqueue(session_id, &prompt, tx);
                        } else {
                            self.send_prompt(&session_id, &prompt, tx, false, Vec::new());
                        }
                    } else {
                        self.error = Some("attach a session to run a plugin prompt".into());
                    }
                }
                if result.close {
                    if self
                        .plugin_panel
                        .as_ref()
                        .is_some_and(|panel| panel.plugin == plugin && panel.id == id)
                    {
                        self.plugin_panel = None;
                        self.text_view = None;
                    }
                    self.status = format!("plugin {plugin}: {action} closed the panel");
                } else if result.ok && (result.node.is_some() || result.body.is_some()) {
                    let (surface, title) = self
                        .plugin_panel
                        .as_ref()
                        .filter(|panel| panel.plugin == plugin && panel.id == id)
                        .map(|panel| (panel.surface.clone(), panel.title.clone()))
                        .unwrap_or_else(|| ("panel".to_string(), id.clone()));
                    let rendered = eix_core::PluginUiRenderResult {
                        title: title.clone(),
                        node: result.node,
                        body: result.body.unwrap_or_default(),
                    };
                    self.show_plugin_panel(&plugin, &id, &surface, &title, &rendered);
                } else if result.ok {
                    self.status = format!("plugin {plugin}: {action} ok");
                }
                let _ = tx.send(Command::PluginHealth);
            }
            Event::PluginPicked {
                plugin,
                id,
                query,
                items,
            } => {
                let matches = self.picker.as_ref().is_some_and(|picker| {
                    picker.kind == PickerKind::Plugin
                        && picker.provider.as_ref().is_some_and(|provider| {
                            provider.plugin == plugin
                                && provider.id == id
                                && picker.query.trim() == query.trim()
                        })
                });
                if !matches {
                    return;
                }
                let rows: Vec<PickerItem> = items
                    .into_iter()
                    .map(|item| {
                        let mut row = PickerItem::new(item.id);
                        row.label = if item.title.is_empty() {
                            row.value.clone()
                        } else {
                            item.title
                        };
                        if !item.subtitle.is_empty() {
                            row.detail = Some(item.subtitle);
                        }
                        row
                    })
                    .collect();
                let count = rows.len();
                if let Some(picker) = &mut self.picker {
                    picker.set_items(rows);
                    picker.selected = 0;
                    picker.loading = false;
                }
                self.status = format!("{count} item(s)");
            }
            Event::PluginCommandResult { session_id, result } => {
                if !result.ok {
                    self.error = Some("plugin command failed".into());
                    self.status = "plugin command failed".into();
                }
                if let Some(prompt) = result.prompt.filter(|prompt| !prompt.trim().is_empty()) {
                    if self.session_busy(&session_id) {
                        self.enqueue(session_id, &prompt, tx);
                    } else {
                        self.send_prompt(&session_id, &prompt, tx, false, Vec::new());
                    }
                } else if let Some(output) = result.output {
                    if !output.trim().is_empty() {
                        self.status = truncate(&output.replace('\n', " "), 100);
                        self.open_text_view("plugin command", &output);
                    }
                }
            }
            Event::SubagentConcurrency { value } => {
                self.subagent_concurrency = value;
                self.status = format!("subagents → {value} (runtime)");
            }
            Event::ConfigReloaded {
                paths,
                max_parallel_subagents,
            } => {
                self.subagent_concurrency = max_parallel_subagents;
                // Command files are intentionally read at startup and on an
                // explicit reload, not every time the menu opens.
                self.reload_commands();
                let message = format!("config reloaded ({} layer(s))", paths.len());
                self.status = message.clone();
                self.push_toast(message, ToastTone::Success, RELOAD_TOAST_DISPLAY);
            }
            Event::Archived(session) => {
                let id = session.id.clone();
                self.created_sessions.remove(&id);
                self.sessions.retain(|existing| existing.id != id);
                self.views.retain(|view| view.session.id != id);
                if self.focused >= self.views.len() {
                    self.focused = self.views.len().saturating_sub(1);
                }
                self.selected = self.selected.min(self.sessions.len().saturating_sub(1));
                self.status = format!("archived {}", session.name);
            }
            Event::Deleted(id) => {
                self.created_sessions.remove(&id);
                self.sessions.retain(|existing| existing.id != id);
                self.views.retain(|view| view.session.id != id);
                if self.focused >= self.views.len() {
                    self.focused = self.views.len().saturating_sub(1);
                }
                self.selected = self.selected.min(self.sessions.len().saturating_sub(1));
                self.status = "session deleted".into();
            }
            Event::ShellRan {
                ok,
                output,
                insert_output,
            } => {
                if insert_output {
                    let text = output.trim_end_matches(['\r', '\n']);
                    if text.is_empty() {
                        self.status = if ok {
                            "shell output empty".into()
                        } else {
                            "shell failed with no output".into()
                        };
                    } else {
                        self.focus = Focus::Input;
                        self.pending_leader = false;
                        self.error = None;
                        let prefix = if self.input.is_empty() { "" } else { "\n" };
                        self.input.insert_text(&format!("{prefix}{text}"));
                        self.status = format!(
                            "read {} line(s) from shell{}",
                            text.lines().count(),
                            if ok { "" } else { " (failed)" }
                        );
                    }
                    return;
                }
                let first = output.lines().next().unwrap_or_default();
                self.status = if first.is_empty() {
                    if ok {
                        "shell ok".into()
                    } else {
                        "shell failed".into()
                    }
                } else {
                    format!(
                        "shell {} · {}",
                        if ok { "ok" } else { "failed" },
                        truncate(first, 80)
                    )
                };
            }
            Event::Todos(items) => {
                if let Some(picker) = &mut self.picker {
                    if picker.kind == PickerKind::Todos {
                        picker.set_items(todo_picker_items(&items));
                        picker.selected = 0;
                        picker.loading = false;
                    }
                }
                if items.is_empty() {
                    self.status = "no tasks".into();
                } else {
                    let done = items
                        .iter()
                        .filter(|item| item.status == "completed")
                        .count();
                    let active = items
                        .iter()
                        .find(|item| item.status == "in_progress")
                        .or_else(|| items.iter().find(|item| item.status == "pending"));
                    self.status = match active {
                        Some(item) => format!(
                            "todos {done}/{} · in progress: {}",
                            items.len(),
                            item.content
                        ),
                        None => format!("todos {done}/{} · all done", items.len()),
                    };
                }
            }
            Event::Tasks(board) => {
                // Keep the last board per project: the coordinator picker
                // previews several projects from this cache instead of asking
                // the daemon again for every highlighted row.
                if !board.project_id.is_empty() {
                    self.project_boards
                        .insert(board.project_id.clone(), board.clone());
                }
                if self
                    .picker
                    .as_ref()
                    .is_some_and(|picker| picker.kind == PickerKind::Coordinators)
                {
                    // A board that arrives after the picker opened fills in its
                    // row's preview without touching the query or the
                    // highlighted row.
                    let items = self.coordinator_picker_items();
                    if let Some(picker) = &mut self.picker {
                        let selected = picker.selected;
                        picker.set_items(items);
                        picker.selected = selected;
                        picker.loading = false;
                    }
                } else if let Some(picker) = &mut self.picker {
                    if picker.kind == PickerKind::Tasks {
                        picker.set_items(task_picker_items(&board));
                        picker.selected = 0;
                        picker.loading = false;
                    }
                }
                if board.tasks.is_empty() {
                    self.status = "tasks: the project has no tasks yet".into();
                } else {
                    let running = board
                        .tasks
                        .iter()
                        .filter(|task| task.state == eix_core::TaskState::Running)
                        .count();
                    let queued = board
                        .tasks
                        .iter()
                        .filter(|task| task.state == eix_core::TaskState::Queued)
                        .count();
                    self.status = format!(
                        "tasks: {} total · {running} running · {queued} queued · {} path(s) leased",
                        board.tasks.len(),
                        board.leases.len()
                    );
                }
            }
            Event::Rewritten { session_id, note } => {
                if let Some(index) = self
                    .views
                    .iter()
                    .position(|view| view.session.id == session_id)
                {
                    self.pending_attach = Some(PendingAttach {
                        session_id: session_id.clone(),
                        slot: AttachSlot::Existing(index),
                    });
                    let _ = tx.send(Command::Attach(session_id));
                    self.status = format!("{note} · history updated");
                }
            }
            Event::Coordinator(result) => {
                // `project.coordinator` is idempotent: an existing coordinator
                // comes back unchanged, a missing one was just created by the
                // daemon's worker-spawn path. Either way the picker opens it.
                let project = result.project.clone();
                match self
                    .projects
                    .iter_mut()
                    .find(|known| known.id == project.id)
                {
                    Some(known) => {
                        known.coordinator_id = project.coordinator_id.clone();
                        known.updated_at = project.updated_at;
                    }
                    None => self.projects.push(project.clone()),
                }
                if !self
                    .sessions
                    .iter()
                    .any(|session| session.id == result.session.id)
                {
                    self.sessions.push(result.session.clone());
                }
                if self.startup_coordinator_pending {
                    // Startup resolves the launch directory's coordinator
                    // before `session.list` arrives. Hold it for the first list
                    // so it competes with a saved layout in one place instead
                    // of opening an extra pane beforehand.
                    self.startup_coordinator_pending = false;
                    self.startup_coordinator = Some(result.session.id);
                } else {
                    self.open_or_focus_session_id(result.session.id, tx);
                }
            }
            Event::Reverted {
                session_id,
                note,
                message,
            } => {
                // The turn was removed from the store, so reattach to show the
                // shorter history, and put the removed message back in the
                // prompt (cursor at the end, insert mode) for editing.
                if let Some(index) = self
                    .views
                    .iter()
                    .position(|view| view.session.id == session_id)
                {
                    self.focus_pane(index);
                    if !message.is_empty() {
                        self.replace_prompt_text(&message);
                        self.status = format!("{note} · input restored");
                    } else {
                        self.status = note;
                    }
                    self.pending_attach = Some(PendingAttach {
                        session_id: session_id.clone(),
                        slot: AttachSlot::Existing(index),
                    });
                    let _ = tx.send(Command::Attach(session_id));
                }
            }
            Event::WorkspaceDiff { result, staged } => {
                // `/diff` opens the loading picker before the request. If the
                // user already closed or replaced it, leave their overlay alone.
                if self.picker.as_ref().map(|picker| picker.kind) != Some(PickerKind::Diff) {
                    return;
                }
                if let Some(picker) = &mut self.picker {
                    picker.set_items(diff_picker_items(&result.diff, &result.notes, staged));
                    picker.marks.clear();
                    picker.loading = false;
                }
                let mut status = if staged {
                    format!("diff (staged): {} file(s)", result.files)
                } else {
                    format!("diff: {} file(s)", result.files)
                };
                if result.truncated {
                    status.push_str(" · truncated");
                }
                if !result.notes.is_empty() {
                    status.push_str(" · notes at the end");
                }
                self.status = status;
            }
            Event::Doctor(lines) => {
                self.open_doctor_view(&lines);
                self.status = "doctor · j/k scroll · Esc close".into();
            }
            Event::ShareCreated(created) => {
                let title = self
                    .views
                    .iter()
                    .find(|view| view.session.id == created.session_id)
                    .map(|view| format!("share · {}", view.session.name))
                    .unwrap_or_else(|| "share".to_string());
                let mut text = format!(
                    "URL\n  {}\n\nPassword\n  {}\n\n\
                     Anyone with this link and password can read user and assistant\n\
                     messages and send prompts into this session. Tool calls, reasoning\n\
                     and system context stay private; the session's mode and permission\n\
                     rules still apply.\n\nStop sharing with /share stop.",
                    created.url, created.password
                );
                if let Some(warning) = created.warning.as_deref() {
                    text.push_str("\n\nWarning\n  ");
                    text.push_str(warning);
                }
                self.open_text_view(title, &text);
                crate::tui::copy_to_clipboard(&text);
                self.status = "share created · details copied · Esc closes".into();
            }
            Event::ShareStopped { revoked } => {
                self.status = if revoked == 0 {
                    "share: no active link".to_string()
                } else {
                    format!("share: revoked {revoked} link(s)")
                };
            }
            Event::Goal { session_id, goal } => {
                // The daemon owns the goal; this map only mirrors it so the
                // statusline can show the focused session's goal without a poll.
                let had_goal = match &goal {
                    Some(goal) => {
                        self.goals.insert(session_id.clone(), goal.clone());
                        true
                    }
                    None => self.goals.remove(&session_id).is_some(),
                };
                self.status = match goal {
                    Some(goal) if goal.status == eix_core::GoalStatus::Complete => {
                        format!("goal completed · {}", truncate(&goal.text, 80))
                    }
                    Some(goal) => {
                        let reason = goal
                            .reason
                            .as_deref()
                            .filter(|reason| !reason.trim().is_empty())
                            .map(|reason| format!(" · {}", truncate(reason, 60)))
                            .unwrap_or_default();
                        format!(
                            "goal {} · {}{reason}",
                            goal.status.as_str(),
                            truncate(&goal.text, 80)
                        )
                    }
                    // `/goal` with no argument is a query, so an empty answer
                    // means "none set", not "just cleared".
                    None if had_goal => "goal cleared".into(),
                    None => "no goal set".into(),
                };
            }
            Event::Schedules {
                session_id,
                schedules,
            } => {
                let now = eix_core::now_ms();
                let mut lines = Vec::new();
                for schedule in &schedules {
                    let due = ((schedule.next_at - now).max(0) / 1_000) as u64;
                    let when = if schedule.kind == "loop" {
                        format!("every {}s · next in {}s", schedule.interval_secs, due)
                    } else {
                        format!("once · in {}s", due)
                    };
                    lines.push(format!(
                        "{}  {}  {}  {}",
                        short_id(&schedule.id),
                        short_id(&schedule.session_id),
                        when,
                        truncate(&schedule.prompt, 120)
                    ));
                }
                if lines.is_empty() {
                    lines.push("no scheduled prompts".to_string());
                }
                let title = match session_id {
                    Some(id) => format!("schedules · {}", short_id(&id)),
                    None => "schedules".to_string(),
                };
                self.open_text_view(title, &lines.join("\n"));
                self.status = format!("{} schedule(s)", schedules.len());
            }
            Event::ScheduleAdded(schedule) => {
                self.status = if schedule.kind == "loop" {
                    format!(
                        "loop every {}s · {}",
                        schedule.interval_secs, schedule.prompt
                    )
                } else {
                    format!("scheduled · {}", schedule.prompt)
                };
            }
            Event::SchedulesRemoved { removed } => {
                self.status = format!("removed {removed} schedule(s)");
            }
            Event::Draft { session_id, text } => {
                if self.input_session.as_deref() != Some(session_id.as_str()) {
                    return;
                }
                // The prompt was cleared on switch; load the daemon draft, but
                // never clobber text typed while the request was in flight.
                // Keep normal mode: a late draft load must not turn the
                // prompt back into insert mode under the user.
                if self.input.is_empty() {
                    if !text.is_empty() {
                        self.replace_prompt_text(&text);
                    }
                    self.last_saved_draft = self.input.text();
                }
                self.draft_loading = None;
            }
            Event::PatchEdit {
                session_id,
                patch_id,
                text,
            } => self.edit_patch(&session_id, &patch_id, &text, tx),
            Event::Submitted(submitted) => {
                self.submitted(submitted);
                // A prompt buffered behind this submit no longer has to wait
                // for the next tick: hand it to the daemon right away so it
                // joins the running turn at the same step boundary if possible.
                self.flush_queues(tx);
            }
            Event::Updated(session) => {
                let id = session.id.clone();
                let previous = self
                    .views
                    .iter()
                    .find(|view| view.session.id == id)
                    .map(|view| (view.session.cwd.clone(), view.session.mode));
                if let Some(view) = self.views.iter_mut().find(|view| view.session.id == id) {
                    view.session = session.clone();
                }
                if let Some((cwd, mode)) = previous {
                    if cwd != session.cwd {
                        self.status = format!("cwd: {}", session.cwd.display());
                    } else if mode != session.mode {
                        self.status = format!("mode: {}", session.mode.label());
                    }
                }
                self.upsert_session(session, false);
                self.error = None;
            }
            Event::Reset { session_id } => {
                self.session_reset(&session_id);
            }
            Event::CompactionStarted { session_id, merged } => {
                if let Some(view) = self
                    .views
                    .iter_mut()
                    .find(|view| view.session.id == session_id)
                {
                    view.follow = true;
                }
                self.status = if merged {
                    "compaction queued behind the running summary…".into()
                } else {
                    "compacting the conversation…".into()
                };
                self.error = None;
            }
            Event::BtwStarted { session_id, btw_id } => {
                if let Some(btw) = self.btw.as_mut() {
                    if btw.session_id == session_id {
                        btw.btw_id = btw_id;
                    }
                }
            }
            Event::BtwCancelled { session_id } => {
                if self
                    .btw
                    .as_ref()
                    .is_some_and(|btw| btw.session_id == session_id)
                {
                    self.btw = None;
                    self.status = "side question cancelled".into();
                }
            }
            Event::Aborted(cancelled) => {
                self.status = if cancelled {
                    "abort requested".into()
                } else {
                    "nothing is running".into()
                };
            }
            Event::Approval {
                approval_id,
                accepted,
            } => {
                if accepted {
                    let sessions: Vec<String> = self
                        .approvals
                        .iter()
                        .filter(|(_, pending)| pending.approval_id == approval_id)
                        .map(|(session_id, _)| session_id.clone())
                        .collect();
                    for session_id in sessions {
                        self.reload_pending(&session_id);
                    }
                    self.status = "approval sent".into();
                } else {
                    // The daemon rejected this id (another client answered
                    // first, or the card was already superseded). Rebuild it
                    // from the log so the next Enter/y targets the live
                    // request instead of a dead id that never resolves.
                    self.reload_stale_approval(&approval_id);
                    self.status = "approval was stale; showing the current request".into();
                }
            }
            Event::InputResponded { accepted } => {
                if accepted {
                    self.status = "answer sent".into();
                } else {
                    self.status = "answer was stale; the daemon is still waiting".into();
                    if let Some(session_id) =
                        self.focused_view().map(|view| view.session.id.clone())
                    {
                        self.reload_input(&session_id);
                    }
                }
            }
            Event::Inbox(result) => {
                self.set_inbox_rows(result.items);
            }
            Event::Processes { session_id, result } => {
                if let Some(view) = &mut self.process_view {
                    if view.session_id == session_id {
                        let selected = view.selected().map(|process| process.id.clone());
                        view.set_list(result);
                        self.status = format!("processes: {}", view.processes.len());
                        // Load the tail of the (possibly new) selection.
                        let next = view.selected().map(|process| process.id.clone());
                        if next != selected {
                            if let Some(process_id) = next {
                                let _ = tx.send(Command::ProcessOutput { process_id });
                            }
                        }
                    }
                }
            }
            Event::ProcessOutput { result } => {
                if let Some(view) = &mut self.process_view {
                    if view.selected().map(|process| process.id.as_str())
                        == Some(result.process_id.as_str())
                    {
                        view.set_tail(result);
                    }
                }
            }
            Event::ProcessKilled { process_id, killed } => {
                self.status = if killed {
                    format!("killing process {}", short_id(&process_id))
                } else {
                    format!("process {} is not running", short_id(&process_id))
                };
            }
            Event::Notification(notification) => self.notification(notification, tx),
            Event::Voice(event) => self.voice_event(event, tx),
            // The one rewrite for a finished dictation. Only the text this
            // dictation inserted is replaced, so a draft typed around it survives.
            Event::VoiceRefined { text, refined } => {
                if let Some(raw) = self.voice_refining.take() {
                    if refined && !text.is_empty() {
                        let mut buffer = self.input.text();
                        if let Some(rest) = buffer.strip_suffix(&raw) {
                            buffer.truncate(rest.trim_end().len());
                            buffer.push_str(&text);
                            self.input.set_text(&buffer);
                        }
                    }
                    self.status = if refined {
                        "voice: transcript refined".into()
                    } else {
                        "voice: stopped".into()
                    };
                }
            }
            Event::Error { context, message } => {
                self.error = Some(message.clone());
                self.status = format!("{context} failed");
                match context.as_str() {
                    "submit" => {
                        self.submitting = false;
                        self.submitting_session = None;
                        self.submitting_seq = None;
                        self.pending_prompt = None;
                        self.pending_images = std::mem::take(&mut self.inflight_images);
                        if let Some((session_id, text)) = self.queued_inflight.take() {
                            // The daemon still considered the turn busy (the
                            // completion notification and the turns map race).
                            // Put it back at the head and retry on the next tick.
                            self.queues.entry(session_id).or_default().insert(
                                0,
                                transcript::QueuedPrompt {
                                    text,
                                    cancelled: false,
                                    accepted: false,
                                },
                            );
                        } else if let Some((session_id, draft)) = self.pending_draft.take() {
                            if message.contains("already running") {
                                // The local status was stale: queue the prompt
                                // instead of losing the "submit while busy"
                                // intent. The tick retries it when the daemon
                                // reports the session idle.
                                self.enqueue(session_id, &draft, tx);
                                self.error = None;
                            } else {
                                // The prompt was cleared when the request was
                                // sent; put the draft back so it can be edited
                                // or retried without changing the mode.
                                self.replace_prompt_text(&draft);
                            }
                        }
                    }
                    "create" => self.creating = false,
                    "attach" => {
                        self.pending_attach = None;
                        self.attach_queue.clear();
                    }
                    "history" => {
                        for view in &mut self.views {
                            view.history_loading = false;
                            // Re-arm only after the user scrolls down again,
                            // so a persistent error cannot spam requests.
                            view.history_armed = false;
                        }
                    }
                    "connect" => {
                        self.connected = false;
                        self.initialized = true;
                    }
                    "list" if !self.initialized => self.initialized = true,
                    "draft" => self.draft_loading = None,
                    "btw" => {
                        if let Some(btw) = self.btw.as_mut() {
                            btw.error = Some(message.clone());
                            btw.done = true;
                        }
                    }
                    _ => {}
                }
            }
            Event::Closed(reason) => {
                self.connected = false;
                self.reconnecting = true;
                self.last_reconnect_reason = Some(reason);
                self.status = "reconnecting…".into();
            }
            Event::Disconnected {
                attempt,
                reconnect_for_ms,
            } => {
                self.connected = false;
                self.reconnecting = true;
                self.status = if reconnect_for_ms >= crate::tui::controller::RECONNECT_NOTICE_MS {
                    format!("reconnecting… ({attempt} attempts)")
                } else {
                    "reconnecting…".into()
                };
            }
            Event::Reconnected => {
                self.connected = true;
                self.reconnecting = false;
                self.last_reconnect_reason = None;
                self.error = None;
                self.status = "reconnected".into();
                // Re-read the catalog and the pane sessions; a pane with
                // stored events only needs the tail after its newest seq.
                let _ = tx.send(Command::Hello);
                let _ = tx.send(Command::List);
                for view in &self.views {
                    let session_id = view.session.id.clone();
                    match view.events.iter().map(|event| event.seq).max() {
                        Some(after_seq) if after_seq > 0 => {
                            let _ = tx.send(Command::Resync {
                                session_id,
                                after_seq,
                            });
                        }
                        // A pane attached before any event was stored: rebuild
                        // its transcript instead of resyncing from zero.
                        _ => {
                            self.pending_attach = Some(PendingAttach {
                                session_id: session_id.clone(),
                                slot: AttachSlot::Existing(0),
                            });
                            let _ = tx.send(Command::Attach(session_id));
                        }
                    }
                }
            }
            Event::RpcSlow(slow) => {
                self.rpc_slow = slow;
            }
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent, tx: &UnboundedSender<Command>) {
        if key.kind == KeyEventKind::Release {
            // Hold-to-dictate ends on key-up. Terminals that do not report
            // release events never reach this branch; there the second press
            // stops instead, and the utterance cap bounds it either way.
            if self.voice_hold && self.keybinds.dictation_key(key) {
                self.voice_stop(tx);
            }
            return;
        }
        // Holding the key auto-repeats; only the first press may start, or the
        // second press may stop. Repeats would otherwise toggle capture off
        // immediately. The toggle key repeats the same way, so both are filtered.
        if key.kind == KeyEventKind::Repeat
            && (self.keybinds.dictation_key(key) || self.keybinds.dictation_toggle_key(key))
        {
            return;
        }
        // A terminal that reports no release events never reaches the branch
        // above, so the second press has to close the utterance. This runs
        // before any dispatch: after the leader prefix opened the microphone it
        // is gone, and the bare chord key would otherwise fall through to the
        // editor instead of toggling capture off.
        if self.voice_hold && self.keybinds.dictation_key(key) {
            self.voice_stop(tx);
            return;
        }
        // Any other key breaks the double-Ctrl-W gesture, so a later Ctrl-W
        // cannot accidentally pair with one pressed earlier.
        if !(key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('w') | KeyCode::Char('W')))
        {
            self.ctrl_w_at = None;
        }
        if self.pending_leader {
            self.restore_leader_status();
            // A blocking card may appear while a leader prefix is still
            // pending. The card owns Enter/y/n, and another leader cannot start
            // under it, so the stale prefix must not swallow the answer.
            if self.focused_approval().is_some() || self.focused_input().is_some() {
                self.pending_leader = false;
            }
        }
        // Quit works from every mode, including insert and any open overlay.
        // Save the draft first so quitting never loses it.
        if self.keybinds.global_action(key) == Some(KeyAction::Quit) {
            self.pending_leader = false;
            self.sync_draft(tx);
            self.should_quit = true;
            return;
        }
        // Errors float above everything else and keep the keyboard until
        // dismissed, so a failed action cannot silently disappear.
        if self.error.is_some() {
            if matches!(
                key.code,
                KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q') | KeyCode::Char('Q')
            ) {
                self.error = None;
            }
            return;
        }
        // A config problem waits here too: it is the only record of a setting
        // that was ignored, so the keyboard goes to it until it is read.
        if self.config_problem.is_some() {
            if matches!(
                key.code,
                KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q') | KeyCode::Char('Q')
            ) {
                self.config_problem = None;
            }
            return;
        }
        // A staged sub-agent note is an approval-style card: keep it or drop
        // it before the next keystroke reaches the prompt.
        if let Some(suggestion) = self.memory_suggestion.take() {
            match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => {
                    let _ = tx.send(Command::MemoryAccept {
                        session_id: suggestion.session_id,
                        text: suggestion.text,
                    });
                    self.status = "memory note kept".into();
                }
                KeyCode::Esc
                | KeyCode::Char('n')
                | KeyCode::Char('N')
                | KeyCode::Char('q')
                | KeyCode::Char('Q') => {
                    self.status = "memory note discarded".into();
                }
                _ => {
                    // Any other key dismisses the card instead of typing into
                    // the prompt behind it.
                    self.status = "memory note discarded".into();
                }
            }
            return;
        }
        // The `:` command line is modal: every key edits it or submits/cancels
        // it until it closes.
        if self.cmdline.is_some() {
            self.handle_cmdline_key(key, tx);
            return;
        }
        if self.keybinds.global_action(key) == Some(KeyAction::Help) {
            self.pending_leader = false;
            self.toggle_help();
            return;
        }

        // The `/btw` answer floats above the prompt and owns the keyboard until
        // it is dismissed.
        if self.btw.is_some() {
            match key.code {
                KeyCode::Esc | KeyCode::Char('q') | KeyCode::Enter => {
                    let session_id = self.btw.as_ref().map(|btw| btw.session_id.clone());
                    self.btw = None;
                    if let Some(session_id) = session_id {
                        let _ = tx.send(Command::BtwCancel { session_id });
                    }
                    self.status = "side question closed".into();
                }
                KeyCode::Char('j') | KeyCode::Down => {
                    if let Some(btw) = self.btw.as_mut() {
                        btw.scroll = btw.scroll.saturating_add(1);
                    }
                }
                KeyCode::Char('n') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    if let Some(btw) = self.btw.as_mut() {
                        btw.scroll = btw.scroll.saturating_add(1);
                    }
                }
                KeyCode::Char('k') | KeyCode::Up => {
                    if let Some(btw) = self.btw.as_mut() {
                        btw.scroll = btw.scroll.saturating_sub(1);
                    }
                }
                KeyCode::Char('p') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    if let Some(btw) = self.btw.as_mut() {
                        btw.scroll = btw.scroll.saturating_sub(1);
                    }
                }
                KeyCode::PageDown => {
                    if let Some(btw) = self.btw.as_mut() {
                        btw.scroll = btw.scroll.saturating_add(8);
                    }
                }
                KeyCode::PageUp => {
                    if let Some(btw) = self.btw.as_mut() {
                        btw.scroll = btw.scroll.saturating_sub(8);
                    }
                }
                KeyCode::Char('b') | KeyCode::Char('B')
                    if key.modifiers.contains(KeyModifiers::CONTROL) =>
                {
                    if let Some(btw) = self.btw.as_mut() {
                        btw.scroll = btw.scroll.saturating_sub(8);
                    }
                }
                KeyCode::Char('f') | KeyCode::Char('F')
                    if key.modifiers.contains(KeyModifiers::CONTROL) =>
                {
                    if let Some(btw) = self.btw.as_mut() {
                        btw.scroll = btw.scroll.saturating_add(8);
                    }
                }
                _ => {}
            }
            return;
        }

        // The side view is read-only and owns the keyboard while open.
        if self.side.is_some() {
            match key.code {
                KeyCode::Esc | KeyCode::Char('q') => {
                    self.side = None;
                    self.status = "side view closed".into();
                }
                KeyCode::Char('j') | KeyCode::Down => {
                    if let Some(side) = self.side.as_mut() {
                        side.scroll = side.scroll.saturating_add(1);
                    }
                }
                KeyCode::Char('k') | KeyCode::Up => {
                    if let Some(side) = self.side.as_mut() {
                        side.scroll = side.scroll.saturating_sub(1);
                    }
                }
                KeyCode::PageDown => {
                    if let Some(side) = self.side.as_mut() {
                        side.scroll = side.scroll.saturating_add(8);
                    }
                }
                KeyCode::PageUp => {
                    if let Some(side) = self.side.as_mut() {
                        side.scroll = side.scroll.saturating_sub(8);
                    }
                }
                KeyCode::Char('g') => {
                    if let Some(side) = self.side.as_mut() {
                        side.scroll = 0;
                    }
                }
                KeyCode::Char('G') => {
                    if let Some(side) = self.side.as_mut() {
                        side.scroll = usize::MAX;
                    }
                }
                KeyCode::Char('r') | KeyCode::Char('R') => {
                    if let Some(side) = self.side.as_mut() {
                        side.loading = true;
                        let _ = tx.send(Command::Peek {
                            session_id: side.session_id.clone(),
                        });
                        self.status = "refreshing side view…".into();
                    }
                }
                KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    if let Some(side) = self.side.as_ref() {
                        let text = side
                            .events
                            .iter()
                            .rev()
                            .find(|event| event.kind == EventKind::AssistantMessage)
                            .and_then(|event| {
                                event
                                    .payload
                                    .get("text")
                                    .and_then(Value::as_str)
                                    .map(str::to_string)
                            });
                        if let Some(text) = text.filter(|text| !text.trim().is_empty()) {
                            self.pending_clipboard = Some(text);
                            self.status = "copied side view answer".into();
                        }
                    }
                }
                _ => {}
            }
            return;
        }

        if self.help {
            self.handle_help_key(key);
            return;
        }

        // An opened transcript image owns the keyboard until it is closed:
        // `Esc` or `q` dismisses it, every other key is swallowed so it cannot
        // leak into the prompt or a pane behind the overlay.
        if self.image_view.is_some() {
            if matches!(key.code, KeyCode::Esc | KeyCode::Char('q')) {
                self.image_view = None;
            }
            return;
        }

        if self.text_view.is_some() {
            self.handle_text_view_key(key);
            return;
        }

        if self.reason_prompt.is_some() {
            self.handle_reason_key(key, tx);
            return;
        }

        if self.process_view.is_some() {
            self.handle_process_key(key, tx);
            return;
        }

        // Real overlays sit above the project page: its composer is the session's
        // own editor, so `/tasks`, `/help` or the approval inbox opened from it
        // are the thing the next key belongs to.
        if self.inbox.is_some() {
            self.handle_inbox_key(key, tx);
            return;
        }

        if self.picker.is_some() {
            self.handle_picker_key(key, tx);
            return;
        }

        // A blocking approval/question card owns its navigation keys no matter
        // whether the prompt or the transcript has focus. Other overlays above
        // keep priority.
        if self.diff_view.is_none() && !self.pending_leader && self.handle_card_key(key, tx) {
            return;
        }

        // Global/TUI actions that work from both the prompt and the
        // transcript. Ctrl-1..9 needs a terminal with keyboard disambiguation
        // (kitty protocol); Ctrl-7 is the legacy encoding of Ctrl-/ on some
        // terminals and is therefore a model-picker alias by default.
        if let Some(action) = self.keybinds.global_action(key) {
            self.pending_leader = false;
            self.run_key_action(action, tx);
            return;
        }

        // Vim-style command line: `:` in normal mode, or from the transcript.
        // Insert/visual modes keep typing a literal colon.
        if key.code == KeyCode::Char(':')
            && !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
            && self.overlay_closed()
            && !self.pending_leader
            && self.focused_approval().is_none()
            && self.focused_input().is_none()
            && (self.focus == Focus::Transcript
                || (self.input.mode() == Mode::Normal && self.input.normal_idle()))
        {
            self.open_cmdline();
            return;
        }

        match self.focus {
            Focus::Input => self.handle_input_key(key, tx),
            Focus::Transcript => self.handle_transcript_key(key, tx),
            Focus::GitChanges => self.handle_git_changes_key(key, tx),
        }
    }

    /// Arm the leader chord. Shared so the prompt, the transcript and the file
    /// tree all offer the same hint.
    pub(super) fn begin_leader(&mut self) {
        self.pending_leader = true;
        self.leader_status_backup = Some(std::mem::take(&mut self.status));
        self.status = "leader: f/g/s · n new · o sessions · p coordinators · v/t/r/l layout · a approvals · c colorscheme · Esc cancel"
            .into();
    }

    /// TUI actions shared by transcript focus and the prompt's normal mode.
    /// The prompt keeps its vim editing keys (`j`/`k`, ...); this handler owns
    /// the configurable normal/transcript keymap, leader, and session promotion.
    pub(super) fn handle_shared_normal_key(
        &mut self,
        key: KeyEvent,
        tx: &UnboundedSender<Command>,
    ) -> bool {
        let available = self.focused_approval().is_none() && self.focused_input().is_none();
        if self.pending_leader {
            self.pending_leader = false;
            if available {
                if let Some(action) = self.keybinds.leader_action(key) {
                    self.run_key_action(action, tx);
                }
            }
            return true;
        }
        if self.keybinds.is_leader(key) {
            // A blocking card owns the keyboard; never start a hidden leader
            // under it, and never let the editor start a second one either.
            if available {
                self.begin_leader();
            }
            return true;
        }
        if available {
            if let Some(action) = self.keybinds.normal_action(key) {
                self.run_key_action(action, tx);
                return true;
            }
        }
        // Normal-mode Enter promotes the focused pane's session to the front.
        // Keep it after `normal_action` so an explicit `[keys]` binding wins.
        if available
            && self.pending_attach.is_none()
            && key.code == KeyCode::Enter
            && !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SHIFT)
        {
            self.promote_focused_session();
            return true;
        }
        // The editor has its own legacy Space leader for direct tests. In the
        // app, consume Space when the user moved the leader elsewhere so that
        // old chords cannot stay active behind the config.
        if key.code == KeyCode::Char(' ')
            && !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return true;
        }
        // Ctrl-W stays a Vim-style gesture (and deletes a word in insert).
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('w') | KeyCode::Char('W'))
        {
            let now = Instant::now();
            let double = self
                .ctrl_w_at
                .is_some_and(|last| now.duration_since(last) < CTRL_W_WINDOW);
            self.ctrl_w_at = (!double).then_some(now);
            if double {
                self.cycle_pane(1);
            }
            return true;
        }
        if matches!(key.code, KeyCode::Char('n') | KeyCode::Char('N'))
            && !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
            && self.transcript_search.is_some()
        {
            self.search_transcript_next(matches!(key.code, KeyCode::Char('N')));
            return true;
        }
        match key.code {
            KeyCode::Char(ch @ ('/' | '?' | '#')) => {
                self.open_cmdline_with(ch);
                true
            }
            _ => false,
        }
    }

    pub(super) fn handle_input_key(&mut self, key: KeyEvent, tx: &UnboundedSender<Command>) {
        // The diff overlay owns the keyboard regardless of which pane was
        // focused when it opened, matching the transcript path.
        if self.diff_view.is_some() {
            self.handle_diff_key(key, tx);
            return;
        }
        // macOS terminals that report modifier keys (kitty with keyboard
        // enhancement) deliver Cmd+V as `v` + SUPER rather than a bracketed
        // paste. Without this the chord falls through to the editor as a
        // plain ignored key and a clipboard screenshot can never be attached.
        if cfg!(target_os = "macos")
            && matches!(
                key.code,
                KeyCode::Char(code)
                    if crate::tui::clipboard::is_macos_paste_chord(
                        code,
                        key.modifiers.contains(KeyModifiers::SUPER),
                        key.modifiers.contains(KeyModifiers::CONTROL),
                        key.modifiers.contains(KeyModifiers::ALT),
                    )
            )
        {
            self.paste_clipboard();
            return;
        }
        // Insert/visual keys belong to the editor, so a pane leader must not
        // leak into typed input. Normal mode shares the transcript leader.
        if self.input.mode() != Mode::Normal {
            self.pending_leader = false;
        }
        // In normal mode the prompt behaves like a focused pane for the TUI
        // actions the editor does not own. A half-typed vim prefix keeps the
        // key for the editor instead. This runs before the clipboard paste
        // path so leader+`p` still opens processes instead of pasting.
        if self.input.mode() == Mode::Normal
            && self.input.normal_idle()
            && self.handle_shared_normal_key(key, tx)
        {
            return;
        }
        // A half-typed vim prefix keeps the key for the editor, but Space must
        // not revive the editor's legacy leader map behind `[keys].leader`.
        if self.input.mode() == Mode::Normal
            && key.code == KeyCode::Char(' ')
            && !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return;
        }
        // Normal-mode `p`/`P` can paste the desktop clipboard as well as the
        // editor's own register. Prefer the register when it already holds a
        // yank/delete so Vim editing keeps working; otherwise read the system
        // clipboard (e.g. text selected with the mouse in the transcript).
        if matches!(key.code, KeyCode::Char('p') | KeyCode::Char('P'))
            && !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
            && self.input.normal_paste_ready()
            && !self.input.has_register_text()
        {
            // A clipboard image is an attachment, not text: `p` should not
            // silently do nothing when the clipboard holds a screenshot. Only
            // read text when there is no image, so a screenshot's `text/html`
            // never lands in the prompt as markup.
            let image = crate::tui::read_clipboard_image();
            let text = if image.is_none() {
                crate::tui::read_clipboard()
            } else {
                None
            };
            if self.apply_clipboard_normal(image, text, matches!(key.code, KeyCode::Char('p'))) {
                self.reset_esc();
                return;
            }
        }

        // Reset the shared suggestion cursor when the typed path changes, so a
        // stale command-menu row cannot make Enter pick the wrong directory.
        let cd_prefix = self.cd_menu_prefix();
        if cd_prefix != self.cd_prefix_snapshot {
            self.cd_prefix_snapshot = cd_prefix;
            self.command_cursor = 0;
        }

        // `/cd <prefix>` lists matching directories. Tab completes the row so
        // the next level can be typed; Enter switches immediately.
        if self.cd_menu_open() {
            if key.modifiers.contains(KeyModifiers::CONTROL) {
                match key.code {
                    KeyCode::Char('n') | KeyCode::Char('j') => {
                        self.move_cd_cursor(1);
                        return;
                    }
                    KeyCode::Char('p') | KeyCode::Char('k') => {
                        self.move_cd_cursor(-1);
                        return;
                    }
                    _ => {}
                }
            }
            match key.code {
                KeyCode::Down => {
                    self.move_cd_cursor(1);
                    return;
                }
                KeyCode::Up => {
                    self.move_cd_cursor(-1);
                    return;
                }
                KeyCode::Tab => {
                    self.complete_cd_path();
                    return;
                }
                KeyCode::Enter => {
                    // A complete path switches as typed; a partial one accepts
                    // the highlighted completion. An explicit Down/Up selection
                    // still wins over the typed path.
                    if self.cd_prefix_is_directory() && self.command_cursor == 0 {
                        self.input.enter_normal();
                        self.submit(tx);
                        return;
                    }
                    if self.complete_cd_path() {
                        self.input.enter_normal();
                        self.submit(tx);
                        return;
                    }
                }
                _ => {}
            }
        }

        // While typing a bare `/command`, the suggestion menu owns vertical
        // navigation, Enter and Tab. Other keys fall through to the editor so
        // the prefix keeps filtering the list.
        if self.command_menu_open() {
            if key.modifiers.contains(KeyModifiers::CONTROL) {
                match key.code {
                    KeyCode::Char('n') | KeyCode::Char('j') => {
                        self.move_command_cursor(1);
                        return;
                    }
                    KeyCode::Char('p') | KeyCode::Char('k') => {
                        self.move_command_cursor(-1);
                        return;
                    }
                    _ => {}
                }
            }
            match key.code {
                KeyCode::Down => {
                    self.move_command_cursor(1);
                    return;
                }
                KeyCode::Up => {
                    self.move_command_cursor(-1);
                    return;
                }
                KeyCode::Tab => {
                    self.complete_command();
                    return;
                }
                // Shift/Alt-Enter wraps the draft instead of picking the
                // highlighted command. Ctrl-Enter still picks, like Enter.
                KeyCode::Enter
                    if !key
                        .modifiers
                        .intersects(KeyModifiers::ALT | KeyModifiers::SHIFT) =>
                {
                    if let Some(spec) = self.selected_command() {
                        let line = format!(
                            "/{}{}",
                            spec.name,
                            if spec.args.is_empty() { "" } else { " " }
                        );
                        self.input.set_text(&line);
                        self.input.enter_normal();
                        self.submit(tx);
                        return;
                    }
                }
                _ => {}
            }
        }

        // A single Esc returns to normal mode and keeps the prompt focused.
        // In normal mode, three Esc presses within the window abort a
        // running turn; when nothing is running they hand the keyboard back to
        // the transcript.
        if matches!(key.code, KeyCode::Esc) {
            // A running `/` or `?` search owns a single Esc: drop its
            // highlights before the Esc gesture can fire.
            if self.input.mode() == Mode::Normal && self.transcript_search.is_some() {
                self.transcript_search = None;
                self.reset_esc();
                self.status = "search cleared".into();
                return;
            }
            // Plain editing has no mode to leave, so a single Esc does what a
            // non-modal user expects: it hands the keyboard back to the
            // transcript. The turn keeps running; aborting stays the triple-Esc
            // gesture, which the transcript handler still offers.
            if self.input.is_plain() && self.focus == Focus::Input {
                self.reset_esc();
                self.command_dismissed = true;
                self.focus = Focus::Transcript;
                return;
            }
            let editing = self.input.mode() != Mode::Normal;
            let _ = self.input.handle_key(key);
            if editing {
                // Do not arm the Esc timer: after leaving insert the user must
                // still tap Esc three times to abort.
                self.reset_esc();
                self.command_dismissed = true;
                return;
            }
            if self.note_esc() {
                if self.focused_session_busy() {
                    self.abort(tx);
                } else {
                    self.focus = Focus::Transcript;
                }
            }
            self.command_dismissed = true;
            return;
        }

        self.reset_esc();
        self.command_dismissed = false;
        // A pasted screenshot has no text of its own, so Backspace with the
        // cursor before the first character takes the attachment back instead
        // of deleting nothing. Anywhere else in the draft the key keeps editing
        // text, so typing can never drop an image by accident.
        if matches!(key.code, KeyCode::Backspace)
            && !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
            // A half-typed normal-mode count or operator still owns the key.
            && (self.input.mode() == Mode::Insert || self.input.normal_idle())
            && self.input.at_start()
            && self.detach_image()
        {
            return;
        }
        match self.input.handle_key(key) {
            Outcome::Submit => self.submit(tx),
            Outcome::FilePicker => self.open_picker(PickerKind::Files, tx),
            Outcome::History(delta) => self.navigate_history(delta),
            Outcome::PasteClipboard => self.paste_clipboard(),
            Outcome::Action(id) if self.overlay_closed() => {
                // The editor still knows the old Vim-adjacent TUI shortcuts
                // (`q`, `Z`, `<`, `>`, Tab). They are only allowed when the
                // current keymap still binds that action to this key; after a
                // `[keys]` override the legacy key becomes inert.
                if let Some(action) = KeyAction::parse(id) {
                    if self.keybinds.normal_action(key) == Some(action) {
                        self.run_key_action(action, tx);
                    }
                } else {
                    self.run_action(id, tx);
                }
            }
            Outcome::Ignored | Outcome::Action(_) => {}
        }

        // A prompt yank or delete (`y`, `yy`, `Y`, visual `y`, `dd`, `dw`,
        // `D`, visual `d`) fills the Vim register and also mirrors to the
        // desktop clipboard, like a transcript selection; the event loop
        // drains `pending_clipboard`.
        if let Some(text) = self.input.take_yanked() {
            self.push_toast(
                format!("Copied {} chars", text.chars().count()),
                ToastTone::Success,
                COPY_TOAST_DISPLAY,
            );
            self.pending_clipboard = Some(text);
        }
    }

    pub(super) fn focus_input(&mut self) {
        self.focus = Focus::Input;
        self.pending_leader = false;
        self.reset_esc();
        self.input.enter_insert();
    }

    pub(super) fn handle_transcript_key(&mut self, key: KeyEvent, tx: &UnboundedSender<Command>) {
        if self.diff_view.is_some() {
            self.handle_diff_key(key, tx);
            return;
        }
        // Direct test callers may reach the transcript handler without going
        // through `handle_key`; keep card navigation working there too.
        if self.handle_card_key(key, tx) {
            return;
        }
        if self.handle_shared_normal_key(key, tx) {
            return;
        }
        if key.code == KeyCode::Esc && self.transcript_search.is_some() {
            self.transcript_search = None;
            self.reset_esc();
            self.status = "search cleared".into();
            return;
        }
        if key.code == KeyCode::Esc {
            // The transcript is also a valid start point: after `:` closes
            // (which may have been opened from here), three Esc presses should
            // abort the focused turn just like they do in the prompt.
            if self.note_esc() && self.focused_session_busy() {
                self.abort(tx);
            }
            return;
        }
        // Vim navigation stays in the transcript. Global/TUI actions (including
        // q/Z/< >/Tab) are handled by the shared keymap above so `[keys]` can
        // rebind or remove them.
        match key.code {
            // `i` is the one bare letter that stays: focusing the prompt is
            // the normal way out of the transcript, like vim insert mode.
            KeyCode::Char('i') => self.focus_input(),
            KeyCode::Char('j') | KeyCode::Down => self.scroll_focused(1),
            KeyCode::Char('k') | KeyCode::Up => self.scroll_focused(-1),
            KeyCode::Char('g') => {
                let card_open = self
                    .focused_view()
                    .is_some_and(|view| self.card_open_for(&view.session.id));
                if let Some(view) = self.focused_view_mut() {
                    view.scroll = 0;
                    if !card_open {
                        view.follow = false;
                    }
                    view.history_armed = true;
                }
            }
            KeyCode::Char('G') => {
                if let Some(view) = self.focused_view_mut() {
                    view.follow = true;
                }
            }
            KeyCode::Esc => {}
            _ => {}
        }
    }

    pub(super) fn run_key_action(&mut self, action: KeyAction, tx: &UnboundedSender<Command>) {
        match action {
            KeyAction::Quit => self.run_action("quit", tx),
            KeyAction::Help => self.open_help(),
            KeyAction::NewSession => self.run_action("new-session", tx),
            KeyAction::NewWorktree => self.run_action("new-worktree", tx),
            KeyAction::Sessions => self.open_picker(PickerKind::Sessions, tx),
            KeyAction::Palette => self.run_action("commands", tx),
            KeyAction::Files => self.run_action("fzf", tx),
            KeyAction::Grep => self.run_action("grep", tx),
            // `Space w` opens the same sidebar `/stats` toggles.
            KeyAction::Stats => self.toggle_stats(tx),
            KeyAction::Models => self.run_action("model", tx),
            KeyAction::Git => self.run_action("git", tx),
            KeyAction::Processes => self.run_action("processes", tx),
            KeyAction::Inbox => self.run_action("approvals", tx),
            KeyAction::Fork => self.run_action("fork", tx),
            KeyAction::Attention => self.run_action("attention", tx),
            KeyAction::Abort => self.run_action("abort", tx),
            KeyAction::NextSession => self.cycle_session(1, tx),
            KeyAction::PrevSession => self.cycle_session(-1, tx),
            KeyAction::PaneNext => self.run_action("pane-next", tx),
            KeyAction::PanePrev => self.run_action("pane-prev", tx),
            KeyAction::WorkersNext => self.run_action("workers-next", tx),
            KeyAction::WorkersPrev => self.run_action("workers-prev", tx),
            KeyAction::ScrollDown => self.scroll_focused(1),
            KeyAction::ScrollUp => self.scroll_focused(-1),
            KeyAction::PageDown => self.scroll_focused(10),
            KeyAction::PageUp => self.scroll_focused(-10),
            KeyAction::Timeline => self.open_picker(PickerKind::Timeline, tx),
            KeyAction::Todos => {
                if let Some(session_id) = self.focused_session_id() {
                    let _ = tx.send(Command::ListTodos { session_id });
                    self.status = "todos: loading…".into();
                }
            }
            KeyAction::Undo | KeyAction::Redo => {
                if let Some(session_id) = self.focused_session_id() {
                    let redo = action == KeyAction::Redo;
                    let _ = tx.send(Command::Undo { session_id, redo });
                    self.status = if redo { "redoing…" } else { "undoing…" }.into();
                }
            }
            KeyAction::ClosePane => self.run_action("close-pane", tx),
            KeyAction::ModePicker => self.run_action("mode", tx),
            KeyAction::Colorscheme => self.run_action("colorscheme", tx),
            KeyAction::LayoutHorizontal => self.run_action("layout-horizontal", tx),
            KeyAction::LayoutTabby => self.run_action("layout-tabby", tx),
            KeyAction::LayoutFibonacci => self.run_action("layout-fibonacci", tx),
            KeyAction::LayoutHacker => self.run_action("layout-hacker", tx),
            KeyAction::LayoutCycle => self.run_action("layout-cycle", tx),
            KeyAction::Coordinators => self.open_picker(PickerKind::Coordinators, tx),
            KeyAction::GitChanges => self.toggle_git_changes(),
            KeyAction::CycleMode => self.toggle_mode(tx),
            KeyAction::CycleModeBack => self.cycle_mode(-1, tx),
            KeyAction::CycleReasoning => self.cycle_reasoning(tx),
            // Press opens the microphone, the release (handled in
            // `handle_key`) closes the utterance.
            KeyAction::Voice => {
                if self.voice_hold {
                    self.voice_stop(tx);
                } else {
                    self.voice_start(tx);
                }
            }
            // `Ctrl-m` needs no release: one press opens the microphone, the
            // next one closes it, and a stray key-up is ignored above.
            KeyAction::VoiceToggle => self.voice_toggle(tx),
            KeyAction::FocusTab(index) => self.focus_tab(index as usize - 1),
        }
    }

    /// Record one `Esc` and return true once three arrived inside the window.
    /// The streak restarts after the third press, so a fourth press is a new
    /// gesture instead of keeping the trigger armed.
    fn note_esc(&mut self) -> bool {
        let now = Instant::now();
        let continued = self
            .esc_at
            .is_some_and(|last| now.duration_since(last) < ESC_WINDOW);
        self.esc_count = if continued {
            self.esc_count.saturating_add(1)
        } else {
            1
        };
        self.esc_at = Some(now);
        if self.esc_count >= 3 {
            self.reset_esc();
            true
        } else {
            false
        }
    }

    pub(super) fn reset_esc(&mut self) {
        self.esc_at = None;
        self.esc_count = 0;
    }

    pub(super) fn abort(&mut self, tx: &UnboundedSender<Command>) {
        let Some(view) = self.focused_view() else {
            self.status = "no session".into();
            return;
        };
        let session_id = view.session.id.clone();
        // Aborting the turn also discards everything parked behind it: those
        // prompts never reach a turn, so the next question is not polluted by
        // them. The pane keeps the texts struck through to show the drop.
        let dropped = self.discard_queue(&session_id);
        self.status = if dropped > 0 {
            format!("aborting · {dropped} queued prompt(s) dropped")
        } else {
            "aborting…".into()
        };
        let _ = tx.send(Command::Abort(session_id));
    }
}

fn render_plugin_list(
    list: &eix_core::PluginListResult,
    surfaces: &[eix_core::PluginUiSurface],
) -> String {
    if list.plugins.is_empty() {
        return "no plugins configured\n\nAdd [plugins.<name>] to the global config.".into();
    }
    let mut lines = Vec::new();
    for plugin in &list.plugins {
        lines.push(format!(
            "{}  {}  [{}]{}",
            plugin.name,
            plugin.version,
            match plugin.state {
                eix_core::PluginState::Disabled => "disabled",
                eix_core::PluginState::Starting => "starting",
                eix_core::PluginState::Ready => "ready",
                eix_core::PluginState::Degraded => "degraded",
                eix_core::PluginState::Failed => "failed",
                eix_core::PluginState::Stopped => "stopped",
            },
            if plugin.error.is_some() { "  !" } else { "" }
        ));
        if !plugin.description.is_empty() {
            lines.push(format!("  {}", plugin.description));
        }
        lines.push(format!(
            "  tools {} · commands {} · hooks {} · ui {} · rpc {}",
            plugin.tools, plugin.commands, plugin.hooks, plugin.ui, plugin.rpc
        ));
        if !plugin.events.is_empty() {
            lines.push(format!("  events: {}", plugin.events.join(", ")));
        }
        if plugin.failures > 0 {
            lines.push(format!("  consecutive failures: {}", plugin.failures));
        }
        let declared: Vec<_> = surfaces
            .iter()
            .filter(|surface| surface.plugin == plugin.name)
            .collect();
        if !declared.is_empty() {
            lines.push(format!(
                "  surfaces: {}",
                declared
                    .iter()
                    .map(|surface| format!(
                        "{} {} ({})",
                        surface.surface, surface.id, surface.title
                    ))
                    .collect::<Vec<_>>()
                    .join(" · ")
            ));
        }
        if let Some(error) = &plugin.error {
            lines.push(format!("  error: {error}"));
        }
        lines.push(String::new());
    }
    lines.push("Run /plugins <name> to inspect one plugin's settings form.".into());
    lines.join("\n")
}

fn render_plugin_settings(
    settings: &eix_core::PluginSettingsResult,
    surfaces: &[eix_core::PluginUiSurface],
) -> String {
    let mut lines = vec![format!("plugin: {}", settings.plugin), String::new()];
    let values = settings.values.as_object().cloned().unwrap_or_default();
    match settings
        .schema
        .as_ref()
        .and_then(|schema| schema.get("properties"))
        .and_then(|properties| properties.as_object())
    {
        Some(properties) if !properties.is_empty() => {
            lines.push("settings".into());
            for (key, schema) in properties {
                let kind = schema
                    .get("type")
                    .and_then(|kind| kind.as_str())
                    .unwrap_or("string");
                let title = schema
                    .get("title")
                    .and_then(|title| title.as_str())
                    .unwrap_or(key);
                let required = settings
                    .schema
                    .as_ref()
                    .and_then(|schema| schema.get("required"))
                    .and_then(|required| required.as_array())
                    .is_some_and(|required| required.iter().any(|item| item.as_str() == Some(key)));
                let value = values
                    .get(key)
                    .map(|value| value.to_string())
                    .unwrap_or_else(|| "<unset>".into());
                lines.push(format!(
                    "  {key} ({kind}{}) = {value}",
                    if required { ", required" } else { "" }
                ));
                if title != key {
                    lines.push(format!("    {title}"));
                }
                if let Some(description) = schema.get("description").and_then(|text| text.as_str())
                {
                    lines.push(format!("    {description}"));
                }
                if let Some(options) = schema.get("enum").and_then(|options| options.as_array()) {
                    let options = options
                        .iter()
                        .map(|option| option.to_string())
                        .collect::<Vec<_>>()
                        .join(" | ");
                    lines.push(format!("    options: {options}"));
                }
            }
        }
        _ => {
            lines.push("This plugin does not ship a settings schema.".into());
            if !values.is_empty() {
                lines.push(String::new());
                lines.push(serde_json::to_string_pretty(&settings.values).unwrap_or_default());
            }
        }
    }
    let declared: Vec<_> = surfaces
        .iter()
        .filter(|surface| surface.plugin == settings.plugin)
        .collect();
    if !declared.is_empty() {
        lines.push(String::new());
        lines.push("surfaces".into());
        for surface in declared {
            let hint = match surface.surface.as_str() {
                "picker" => "picker (opens when the plugin submits it)",
                _ => "text panel",
            };
            lines.push(format!(
                "  {} {} · {} — {}",
                surface.surface, surface.id, surface.title, hint
            ));
        }
    }
    lines.push(String::new());
    lines.push(
        "Edit with /plugins set <name> <key>=<json>, or under [plugins.<name>.settings].".into(),
    );
    lines.push("Inspect this plugin with /plugins doctor <name> or /plugins logs <name>.".into());
    lines.join("\n")
}

fn render_plugin_doctor(doctor: &eix_core::PluginDoctorResult) -> String {
    if doctor.plugins.is_empty() {
        return "no plugins configured".into();
    }
    let mut lines = Vec::new();
    for entry in &doctor.plugins {
        let state = match entry.state {
            eix_core::PluginState::Disabled => "disabled",
            eix_core::PluginState::Starting => "starting",
            eix_core::PluginState::Ready => "ready",
            eix_core::PluginState::Degraded => "degraded",
            eix_core::PluginState::Failed => "failed",
            eix_core::PluginState::Stopped => "stopped",
        };
        lines.push(format!(
            "{} {} · {} · [{}]",
            entry.name, entry.version, entry.backend, state
        ));
        lines.push(format!(
            "  tools {} · commands {} · hooks {} · ui {} · rpc {} · failures {} · logs {}",
            entry.tools,
            entry.commands,
            entry.hooks,
            entry.ui,
            entry.rpc,
            entry.failures,
            entry.log_lines
        ));
        if !entry.events.is_empty() {
            lines.push(format!("  events: {}", entry.events.join(", ")));
        }
        for check in &entry.checks {
            lines.push(format!(
                "  {} {} — {}",
                if check.ok { "ok  " } else { "FAIL" },
                check.name,
                check.detail
            ));
        }
        if let Some(error) = &entry.error {
            lines.push(format!("  error: {error}"));
        }
        if let Some(last) = &entry.last_log {
            lines.push(format!("  last log: {last}"));
        }
        lines.push(String::new());
    }
    lines.push("Fix: /plugins restart <name>, /plugins enable|disable <name>.".into());
    lines.join("\n")
}

fn render_plugin_logs(logs: &eix_core::PluginLogsResult) -> String {
    if logs.entries.is_empty() {
        return "no log lines buffered".into();
    }
    let mut lines = Vec::with_capacity(logs.entries.len() + 2);
    for entry in &logs.entries {
        lines.push(format!(
            "{} {:<5} {:<16} {}",
            entry.timestamp_ms, entry.level, entry.plugin, entry.message
        ));
    }
    lines.push(String::new());
    lines.push(format!(
        "{} line(s) · next {}",
        logs.entries.len(),
        logs.next
    ));
    lines.join("\n")
}

/// Human-readable `/context` report. The bar uses a fixed 20-cell width so
/// sector rows line up in a monospace font without depending on the terminal.
fn render_context_ledger(info: &eix_core::ContextLedgerResult, all: bool) -> String {
    const BAR_WIDTH: usize = 20;
    let percent = info
        .total_tokens
        .saturating_mul(100)
        .checked_div(info.budget_tokens)
        .unwrap_or(0);
    let mut lines = vec![format!(
        "total  {:>8} / {} tokens  ({percent}%)",
        info.total_tokens, info.budget_tokens
    )];
    if let Some(rate) = info.cache.hit_rate() {
        lines.push(format!(
            "cache  {:>5.1}% reused · {} read / {} written / {} prompt over {} step(s)",
            rate * 100.0,
            info.cache.cache_read_tokens,
            info.cache.cache_creation_tokens,
            info.cache.prompt_tokens,
            info.cache.steps
        ));
    }
    if info.trimmed > 0 {
        lines.push(format!(
            "       {} entr(ies) dropped automatically to fit the budget",
            info.trimmed
        ));
    }
    lines.push(String::new());
    lines.push(format!(
        "{:<14} {:>8} {:>8}  {:<20} {:>7}",
        "sector", "used", "budget", "usage", "entries"
    ));
    for sector in &info.sectors {
        let filled = sector
            .tokens
            .saturating_mul(BAR_WIDTH)
            .checked_div(sector.budget_tokens)
            .unwrap_or(0)
            .min(BAR_WIDTH);
        let mut flags = String::new();
        if sector.pinned > 0 {
            flags.push_str(&format!(" · {} pinned", sector.pinned));
        }
        if sector.dropped > 0 {
            flags.push_str(&format!(" · {} dropped", sector.dropped));
        }
        lines.push(format!(
            "{:<14} {:>8} {:>8}  {}{:<width$} {:>7}{flags}",
            sector.sector.as_str(),
            sector.tokens,
            sector.budget_tokens,
            "#".repeat(filled),
            "",
            sector.entries,
            width = BAR_WIDTH.saturating_sub(filled)
        ));
    }
    if all {
        lines.push(String::new());
        lines.push(format!("entries ({})", info.entries.len()));
        for entry in &info.entries {
            let mut flags = Vec::new();
            if entry.pinned {
                flags.push("pinned");
            }
            if entry.dropped {
                flags.push("dropped");
            }
            if entry.compacted {
                flags.push("compacted");
            }
            if entry.auto {
                flags.push("auto");
            }
            if entry.editable {
                flags.push("editable");
            }
            let suffix = if flags.is_empty() {
                String::new()
            } else {
                format!(" · {}", flags.join(", "))
            };
            lines.push(format!(
                "[{}] {:<12} {:>7} tok  {}{suffix}",
                entry.sector.as_str(),
                entry.kind,
                entry.tokens,
                entry.preview
            ));
            lines.push(format!("    id: {}", entry.id));
        }
    }
    lines.join("\n")
}
