//! The transcript: a projection of the daemon event log plus the live stream.
//!
//! Everything here is read-only except fold toggles, "load older", copy and the
//! follow pill. Approval and question cards live above the composer because
//! they block the turn; their history is rendered here as compact markers.

use std::cell::RefCell;
use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

use egui::{
    Align, Color32, CursorIcon, Frame, Key, Label, Layout, Margin, Rect, RichText, ScrollArea,
    Sense, Stroke, Ui, Vec2,
};
use eix_core::{
    ApprovalRequiredPayload, AssistantMessagePayload, ContextCompactedPayload, ErrorPayload, Event,
    EventKind, HunkInfo, ImageAttachment, InputAnsweredPayload, InputRequiredPayload, ModePayload,
    PatchProposedPayload, PatchResultPayload, ProcessExitedPayload, ProcessStartedPayload,
    RevertPayload, SnapshotPayload, ToolCallPayload, ToolResultPayload, UserMessagePayload,
};
use serde_json::Value;

use crate::app::{App, ImageState, View, TRANSCRIPT_WINDOW_STEP};
use crate::backend::Command;
use crate::md;
use crate::theme::Theme;
use crate::ui::{compact_tokens, draw_diff, short_model};

impl App {
    pub fn draw_transcript(&mut self, ui: &mut Ui) {
        let Some(mut view) = self.current.take() else {
            return;
        };
        let theme = self.theme.scaled(self.transcript_scale);
        let expanded = &mut self.expanded;
        let mut load_older = false;
        let mut open_image = None;

        if ui.ui_contains_pointer() {
            // Positive y moves the content down, i.e. towards older events.
            let scrolling_back = ui.input(|input| input.raw_scroll_delta.y > 0.5);
            if scrolling_back {
                view.follow = false;
            }
        }

        let total_width = ui.available_width();
        // Use nearly the full pane on wide windows: the previous 780px cap left
        // large empty gutters. Long lines are still easy to scan up to ~1280px.
        let column = (total_width - 72.0).clamp(360.0, 1280.0);
        let gutter = ((total_width - column) / 2.0).max(0.0);
        let search = self.search.trim();
        let search = if search.is_empty() {
            String::new()
        } else {
            search.to_ascii_lowercase()
        };
        // Fold state is keyed by session as well as event: two open threads
        // share sequence numbers. Own the id because the scroll closure below
        // mutates `view`.
        let session = view.session.id.clone();
        // Matching the whole log is O(events) and would run on every repaint
        // (250 ms idle, 50 ms while streaming). It is recomputed only when the
        // query, the session or the log changes.
        let hits = search_hits(&session, &search, &view);

        ui.horizontal_top(|ui| {
            ui.add_space(gutter);
            let height = ui.available_height();
            ui.allocate_ui_with_layout(
                Vec2::new(column, height),
                Layout::top_down(Align::Min),
                |ui| {
                    ui.set_width(column);
                    // A breath under the header instead of pasting the first
                    // card onto it.
                    ui.add_space(10.0);
                    if let Some(goal) = view.goal.as_ref() {
                        Frame::new()
                            .fill(theme.accent_soft)
                            .corner_radius(10)
                            .inner_margin(Margin::symmetric(12, 7))
                            .show(ui, |ui| {
                                ui.horizontal_wrapped(|ui| {
                                    ui.label(
                                        RichText::new(if goal.done { "GOAL ✓" } else { "GOAL" })
                                            .size(theme.size(10.5))
                                            .strong()
                                            .color(if goal.done {
                                                theme.success
                                            } else {
                                                theme.accent
                                            }),
                                    );
                                    ui.label(
                                        RichText::new(&goal.text)
                                            .size(theme.size(12.0))
                                            .color(theme.text),
                                    );
                                });
                            });
                        ui.add_space(8.0);
                    }

                    if !search.is_empty() {
                        let matches = hits.len();
                        ui.label(
                            RichText::new(format!("{matches} matching event(s) · Esc clears"))
                                .size(theme.size(10.5))
                                .color(theme.dim),
                        );
                        ui.add_space(4.0);
                    }

                    // The rolling window applies to the match list too, so a
                    // query with thousands of hits still lays out `window`
                    // blocks; the counter above always reports every match.
                    let total_events = view.events.len();
                    let start = if search.is_empty() {
                        total_events.saturating_sub(view.window)
                    } else {
                        search_window_start(hits.len(), view.window)
                    };

                    let scroll = ScrollArea::vertical()
                        .id_salt("eix-transcript")
                        .auto_shrink([false, false])
                        .stick_to_bottom(view.follow);
                    // `stick_to_bottom` alone does not re-stick after the user
                    // scrolled away, so "Jump to latest" moved nothing. Ask
                    // for the end offset once; the clamp re-enters sticky mode.
                    let scroll = if view.scroll_bottom {
                        scroll.vertical_scroll_offset(f32::MAX)
                    } else {
                        scroll
                    };
                    let scroll = scroll.show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.add_space(8.0);
                        if view.has_more && search.is_empty() {
                            ui.vertical_centered(|ui| {
                                if ui
                                    .add(
                                        egui::Button::new(
                                            RichText::new("↑  Load older")
                                                .size(theme.size(10.5))
                                                .color(theme.muted),
                                        )
                                        .fill(theme.raised.gamma_multiply(0.6))
                                        .corner_radius(7),
                                    )
                                    .clicked()
                                {
                                    load_older = true;
                                }
                            });
                            ui.add_space(4.0);
                        }
                        // The window applies in both modes, so the reveal
                        // affordance must too; otherwise earlier matches
                        // become unreachable.
                        if start > 0 {
                            let hidden = start;
                            let label = if search.is_empty() {
                                format!("↑  Show {hidden} earlier")
                            } else {
                                format!("↑  Show {hidden} earlier match(es)")
                            };
                            ui.vertical_centered(|ui| {
                                if ui
                                    .add(
                                        egui::Button::new(
                                            RichText::new(label)
                                                .size(theme.size(10.5))
                                                .color(theme.muted),
                                        )
                                        .fill(theme.raised.gamma_multiply(0.6))
                                        .corner_radius(7),
                                    )
                                    .clicked()
                                {
                                    view.window =
                                        view.window.saturating_add(TRANSCRIPT_WINDOW_STEP);
                                }
                            });
                            ui.add_space(4.0);
                        }
                        if view.events.is_empty() {
                            ui.add_space(56.0);
                            ui.vertical_centered(|ui| {
                                ui.label(
                                    RichText::new("◇").size(theme.size(24.0)).color(theme.dim),
                                );
                                ui.add_space(6.0);
                                ui.label(
                                    RichText::new("Ready when you are")
                                        .size(theme.size(13.0))
                                        .color(theme.muted),
                                );
                                ui.add_space(3.0);
                                ui.label(
                                    RichText::new("Send a prompt below to begin this thread")
                                        .size(theme.size(11.0))
                                        .color(theme.dim),
                                );
                            });
                            ui.add_space(56.0);
                        }

                        // Virtualize on measured heights: off-screen blocks
                        // keep their space but skip widget construction and
                        // text layout, which is where the frame time goes.
                        if (view.heights_width - ui.available_width()).abs() > 0.5 {
                            view.heights.clear();
                            view.heights_width = ui.available_width();
                        }
                        let clip = ui.clip_rect();
                        let overscan = 720.0;
                        let width = ui.available_width();
                        // A measured block includes the trailing item spacing
                        // that the vertical layout already added, so a skipped
                        // block must reserve that much less to keep the total
                        // height (and therefore the scrollbar) exact.
                        let spacing = ui.spacing().item_spacing.y;
                        // Drive the frame from the cached match indices, or
                        // from the log tail when no search is active. Both are
                        // computed without touching the whole history.
                        let shown = if search.is_empty() {
                            total_events - start
                        } else {
                            hits.len() - start
                        };
                        for offset in 0..shown {
                            let index = if search.is_empty() {
                                start + offset
                            } else {
                                hits[start + offset]
                            };
                            let event = &view.events[index];
                            let seq = event.seq;
                            let top = ui.cursor().top();
                            if let Some(height) = view.heights.get(&seq).copied() {
                                if top + height < clip.top() - overscan
                                    || top > clip.bottom() + overscan
                                {
                                    ui.allocate_space(Vec2::new(
                                        width,
                                        (height - spacing).max(0.0),
                                    ));
                                    continue;
                                }
                            }
                            let before = ui.cursor().top();
                            draw_event(
                                ui,
                                expanded,
                                &theme,
                                event,
                                &self.data_dir,
                                &view.session.cwd,
                                &mut open_image,
                                &session,
                            );
                            let height = (ui.cursor().top() - before).max(0.0);
                            if view
                                .heights
                                .get(&seq)
                                .is_none_or(|old| (old - height).abs() > 0.5)
                            {
                                view.heights.insert(seq, height);
                            }
                        }
                        if !view.queued.is_empty() {
                            ui.add_space(4.0);
                            for prompt in &view.queued {
                                meta_line(
                                    ui,
                                    &theme,
                                    theme.warning,
                                    "queued",
                                    &one_line(prompt, 140),
                                );
                            }
                        }
                        if let Some(stream) = view.stream.as_ref() {
                            ui.add_space(8.0);
                            ui.horizontal(|ui| {
                                ui.spinner();
                                ui.label(
                                    RichText::new("eix is writing…")
                                        .size(theme.size(11.5))
                                        .color(theme.muted),
                                );
                            });
                            if !stream.reasoning.trim().is_empty() {
                                let key = format!("{session}:stream-thinking:{}", stream.turn_id);
                                let open = expanded.contains(&key);
                                let hint = one_line(&stream.reasoning, 90);
                                if fold_header(
                                    ui,
                                    &theme,
                                    open,
                                    &key,
                                    "✻",
                                    RichText::new("thinking")
                                        .size(theme.size(11.0))
                                        .color(theme.muted),
                                    Some(&hint),
                                ) {
                                    toggle(expanded, &key);
                                }
                                if open {
                                    md::plain(ui, &stream.reasoning, &theme, theme.muted);
                                }
                            }
                            if !stream.text.trim().is_empty() {
                                let media = md::Media {
                                    cwd: &view.session.cwd,
                                    data_dir: &self.data_dir,
                                };
                                if let Some(state) = md::markdown(
                                    ui,
                                    &stream.text,
                                    &theme,
                                    md::salt(&stream.turn_id),
                                    Some(media),
                                ) {
                                    open_image = open_image.or(Some(state));
                                }
                            } else {
                                ui.label(RichText::new("▍").color(theme.accent));
                            }
                        }
                        ui.add_space(12.0);
                    });

                    view.scroll_bottom = false;
                    // Re-arm following only when the user scrolls; otherwise a
                    // first frame with a stale content size would silently
                    // disable it before the transcript has settled.
                    let user_scrolled = ui.input(|input| input.raw_scroll_delta.y.abs() > 0.5);
                    if user_scrolled {
                        let max_offset =
                            (scroll.content_size.y - scroll.inner_rect.height()).max(0.0);
                        view.follow = scroll.state.offset.y >= max_offset - 6.0;
                        // Back at the bottom: drop the extra history the window
                        // accumulated while the user was reading above.
                        if view.follow && view.window > crate::app::DEFAULT_TRANSCRIPT_WINDOW {
                            view.window = crate::app::DEFAULT_TRANSCRIPT_WINDOW;
                        }
                    }
                },
            );
            ui.add_space(gutter);
        });

        if load_older {
            let before = view.events.first().map(|event| event.seq).unwrap_or(0);
            if before > 0 {
                self.backend.send(Command::LoadHistory {
                    session_id: view.session.id.clone(),
                    before_seq: before,
                });
            }
        }
        if let Some(state) = open_image {
            self.overlay = Some(crate::app::Overlay::Image(state));
        }
        self.current = Some(view);
    }
}

fn draw_images(
    ui: &mut Ui,
    images: &[ImageAttachment],
    theme: &Theme,
    data_dir: &Path,
    open_image: &mut Option<ImageState>,
    max_width: f32,
    max_height: f32,
) {
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);
        for image in images {
            match crate::images::attachment(ui.ctx(), data_dir, image) {
                Some(loaded) => {
                    let size = crate::images::fit(loaded.size, max_width, max_height);
                    let response = ui
                        .add(
                            egui::Image::new((loaded.id, size))
                                .corner_radius(egui::CornerRadius::same(8))
                                .sense(egui::Sense::click()),
                        )
                        .on_hover_cursor(egui::CursorIcon::ZoomIn);
                    if response.clicked() {
                        *open_image = Some(ImageState {
                            id: loaded.id,
                            size: loaded.size,
                        });
                    }
                }
                None => {
                    let name = std::path::Path::new(&image.path)
                        .file_name()
                        .map(|name| name.to_string_lossy().to_string())
                        .filter(|name| !name.is_empty())
                        .unwrap_or_else(|| "image".to_string());
                    Frame::new()
                        .fill(theme.raised)
                        .stroke(Stroke::new(1.0_f32, theme.border))
                        .corner_radius(7)
                        .inner_margin(Margin::symmetric(9, 5))
                        .show(ui, |ui| {
                            ui.label(
                                RichText::new(format!("▧ {name}"))
                                    .size(theme.size(10.5))
                                    .color(theme.muted),
                            );
                        });
                }
            }
        }
    });
}

fn event_matches(view: &View, event: &Event, needle: &str) -> bool {
    match view.search_text.get(&event.seq) {
        Some(text) => text.contains(needle),
        None => event
            .payload
            .to_string()
            .to_ascii_lowercase()
            .contains(needle),
    }
}

/// Matched seqs for one query, memoised across frames.
///
/// Keyed by session, query, newest seq and event count: a streamed append moves
/// the seq, and loading older history moves the count without touching it, so
/// both invalidate. The idle 250 ms repaint and the streaming 50 ms repaint
/// then reuse the scan instead of walking the whole log.
struct SearchHits {
    session: String,
    query: String,
    newest_seq: u64,
    events: usize,
    /// Positions in `view.events`, so the frame indexes the log directly.
    matched: Arc<Vec<usize>>,
}

thread_local! {
    static SEARCH: RefCell<Option<SearchHits>> = const { RefCell::new(None) };
    /// Full scans run so far. Test-only observable; a cache hit leaves it alone.
    static SEARCH_SCANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn search_hits(session: &str, query: &str, view: &View) -> Arc<Vec<usize>> {
    if query.is_empty() {
        return Arc::new(Vec::new());
    }
    let newest = view.last_seq;
    let count = view.events.len();
    SEARCH.with(|slot| {
        let mut slot = slot.borrow_mut();
        if let Some(hits) = slot.as_ref() {
            if hits.session == session
                && hits.query == query
                && hits.newest_seq == newest
                && hits.events == count
            {
                // A hit must not allocate the match list again.
                return hits.matched.clone();
            }
        }
        let matched = Arc::new(
            view.events
                .iter()
                .enumerate()
                .filter(|(_, event)| event_matches(view, event, query))
                .map(|(index, _)| index)
                .collect::<Vec<_>>(),
        );
        *slot = Some(SearchHits {
            session: session.to_string(),
            query: query.to_string(),
            newest_seq: newest,
            events: count,
            matched: matched.clone(),
        });
        SEARCH_SCANS.with(|scans| scans.set(scans.get() + 1));
        matched
    })
}

/// Number of full scans the cache has run. Test-only observable.
#[cfg(test)]
fn search_scans() -> usize {
    SEARCH_SCANS.with(|scans| scans.get())
}

#[cfg(test)]
fn reset_search_cache() {
    SEARCH.with(|slot| *slot.borrow_mut() = None);
    SEARCH_SCANS.with(|scans| scans.set(0));
}

/// First match index a frame lays out: the tail of `window` matches, mirroring
/// the rolling window used when no search is active. The counter above still
/// reports every match.
fn search_window_start(matched: usize, window: usize) -> usize {
    matched.saturating_sub(window)
}

// One widget needs a wide slice of the frame state (theme, media roots, the
// open-image slot and the session label); splitting it would only shuffle the
// same arguments into a struct built at every call site.
#[allow(clippy::too_many_arguments)]
fn draw_event(
    ui: &mut Ui,
    expanded: &mut HashSet<String>,
    theme: &Theme,
    event: &Event,
    data_dir: &Path,
    cwd: &Path,
    open_image: &mut Option<ImageState>,
    session: &str,
) {
    let key = format!("event:{}", event.seq);
    let media = md::Media { cwd, data_dir };
    match event.kind {
        EventKind::UserMessage => {
            let Some(payload) = decode::<UserMessagePayload>(&event.payload) else {
                return;
            };
            ui.add_space(22.0);
            // Right-aligned bubble, like a chat client: the user's voice sits
            // apart from the assistant's prose without a second border. The
            // bubble hugs its text up to a comfortable reading measure instead
            // of stretching across the whole column.
            let pad = 16.0;
            let max_width = (ui.available_width() * 0.78).clamp(280.0, 920.0);
            let font = theme.proportional(14.5);
            // Standalone image lines render as figures, not text: measure only
            // the prose, and give an image-only prompt a readable base width.
            let mut has_image = false;
            let text_width = payload
                .text
                .lines()
                .map(|line| {
                    let line = line.trim();
                    if md::image_line(line).is_some() {
                        has_image = true;
                        return 0.0_f32;
                    }
                    ui.fonts(|fonts| {
                        fonts
                            .layout_no_wrap(line.to_owned(), font.clone(), theme.text)
                            .size()
                            .x
                    })
                })
                .fold(
                    if payload.images.is_empty() {
                        0.0
                    } else {
                        620.0
                    },
                    f32::max,
                );
            let base = if has_image { 620.0 } else { 0.0 };
            let content_width = (text_width.max(base) + 12.0).clamp(120.0, max_width - pad * 2.0);
            let bubble_width = content_width + pad * 2.0;
            // Anchor the bubble to the right edge with an explicit rect. The
            // right-to-left layout helper makes any nested frame inherit the
            // reversed cursor, which stretches it across the whole column.
            let avail = ui.available_rect_before_wrap();
            let anchor = Rect::from_min_size(
                egui::pos2(avail.right() - bubble_width, avail.top()),
                Vec2::new(bubble_width, avail.height()),
            );
            ui.allocate_new_ui(
                egui::UiBuilder::new()
                    .max_rect(anchor)
                    .layout(egui::Layout::top_down(egui::Align::Min)),
                |ui| {
                    // One squared corner points back at the composer, the way
                    // a chat tail would, while the other three stay soft.
                    Frame::new()
                        .fill(theme.accent_soft)
                        .stroke(Stroke::new(1.0_f32, theme.accent.gamma_multiply(0.18)))
                        .corner_radius(egui::CornerRadius {
                            nw: 14,
                            ne: 14,
                            sw: 14,
                            se: 4,
                        })
                        .shadow(egui::epaint::Shadow {
                            offset: [0, 1],
                            blur: 5,
                            spread: 0,
                            color: theme.shadow,
                        })
                        .inner_margin(Margin::symmetric(pad as i8, 11))
                        .show(ui, |ui| {
                            ui.set_width(content_width);
                            if let Some(state) =
                                md::markdown(ui, &payload.text, theme, event.seq, Some(media))
                            {
                                *open_image = open_image.take().or(Some(state));
                            }
                            if !payload.images.is_empty() {
                                ui.add_space(4.0);
                                draw_images(
                                    ui,
                                    &payload.images,
                                    theme,
                                    data_dir,
                                    open_image,
                                    230.0,
                                    180.0,
                                );
                            }
                            ui.add_space(3.0);
                            // Align::TOP keeps the row the height of the
                            // button; centering would stretch the bubble.
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::TOP), |ui| {
                                if ui
                                    .add(
                                        egui::Button::new(
                                            RichText::new("copy")
                                                .size(theme.size(9.5))
                                                .color(theme.dim),
                                        )
                                        .frame(false),
                                    )
                                    .on_hover_text("copy this prompt")
                                    .clicked()
                                {
                                    ui.ctx().copy_text(payload.text.clone());
                                }
                            });
                        });
                },
            );
            ui.add_space(12.0);
        }
        EventKind::AssistantMessage => {
            let Some(payload) = decode::<AssistantMessagePayload>(&event.payload) else {
                return;
            };
            ui.add_space(12.0);
            if let Some(reasoning) = payload
                .reasoning
                .as_deref()
                .filter(|r| !r.trim().is_empty())
            {
                let slot = fold_slot(session, event.seq, None, "thinking");
                let want = expanded.contains(&slot);
                if fold_header(
                    ui,
                    theme,
                    want,
                    &slot,
                    "✻",
                    RichText::new("thinking")
                        .size(theme.size(11.0))
                        .color(theme.muted),
                    Some(&one_line(reasoning, 90)),
                ) {
                    toggle(expanded, &slot);
                }
                if want {
                    md::plain(ui, reasoning, theme, theme.muted);
                }
            }
            if !payload.text.trim().is_empty() {
                if let Some(state) = md::markdown(ui, &payload.text, theme, event.seq, Some(media))
                {
                    *open_image = open_image.take().or(Some(state));
                }
            }
            let mut meta = String::new();
            if !payload.model.is_empty() {
                meta.push_str(&short_model(&payload.model));
            }
            if payload.cancelled {
                meta.push_str(" · cancelled");
            }
            if let Some(usage) = payload.usage.as_ref() {
                meta.push_str(&format!(
                    " · {} in / {} out",
                    compact_tokens(usage.prompt_tokens as usize),
                    compact_tokens(usage.completion_tokens as usize)
                ));
            }
            ui.horizontal(|ui| {
                if !meta.is_empty() {
                    ui.label(RichText::new(meta).size(theme.size(10.0)).color(theme.dim));
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if !payload.text.trim().is_empty()
                        && ui
                            .add(
                                egui::Button::new(
                                    RichText::new("copy").size(theme.size(9.5)).color(theme.dim),
                                )
                                .frame(false),
                            )
                            .on_hover_text("copy this message")
                            .clicked()
                    {
                        ui.ctx().copy_text(payload.text.clone());
                    }
                });
            });
            ui.add_space(10.0);
            if !payload.images.is_empty() {
                draw_images(
                    ui,
                    &payload.images,
                    theme,
                    data_dir,
                    open_image,
                    520.0,
                    380.0,
                );
            }
        }
        EventKind::ToolCall => {
            let Some(payload) = decode::<ToolCallPayload>(&event.payload) else {
                return;
            };
            let slot = fold_slot(session, event.seq, Some(&payload.call_id), "call");
            let want = expanded.contains(&slot);
            let hint = argument_hint(&payload.arguments);
            Frame::new()
                .fill(theme.card)
                .stroke(Stroke::new(1.0_f32, theme.border))
                .corner_radius(10)
                .inner_margin(Margin::symmetric(12, 8))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    if fold_header(
                        ui,
                        theme,
                        want,
                        &slot,
                        fold_icon(&payload.tool),
                        RichText::new(&payload.tool)
                            .monospace()
                            .size(theme.size(12.0))
                            .color(theme.accent),
                        Some(&hint),
                    ) {
                        toggle(expanded, &slot);
                    }
                    if want {
                        md::plain(
                            ui,
                            &serde_json::to_string_pretty(&payload.arguments)
                                .unwrap_or_else(|_| payload.arguments.to_string()),
                            theme,
                            theme.text,
                        );
                    }
                });
            ui.add_space(5.0);
        }
        EventKind::ToolResult => {
            let Some(payload) = decode::<ToolResultPayload>(&event.payload) else {
                return;
            };
            tool_result(ui, expanded, theme, session, event.seq, &payload);
        }
        EventKind::PatchProposed => {
            let Some(payload) = decode::<PatchProposedPayload>(&event.payload) else {
                return;
            };
            let want = expanded.contains(&format!("{key}:patch"));
            Frame::new()
                .fill(theme.card)
                .stroke(Stroke::new(1.0_f32, theme.warning.gamma_multiply(0.45)))
                .corner_radius(9)
                .inner_margin(Margin::symmetric(11, 7))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("PATCH")
                                .size(theme.size(10.0))
                                .strong()
                                .color(theme.warning),
                        );
                        ui.label(
                            RichText::new(&payload.path)
                                .monospace()
                                .size(theme.size(11.5))
                                .color(theme.text),
                        );
                        ui.label(
                            RichText::new(&payload.summary)
                                .size(theme.size(10.5))
                                .color(theme.muted),
                        );
                        if payload.diff.is_some()
                            && ui
                                .add(
                                    egui::Button::new(
                                        RichText::new(if want { "hide diff" } else { "show diff" })
                                            .size(theme.size(10.0))
                                            .color(theme.dim),
                                    )
                                    .frame(false),
                                )
                                .clicked()
                        {
                            toggle(expanded, &format!("{key}:patch"));
                        }
                    });
                    if want {
                        if let Some(diff) = payload.diff.as_deref() {
                            ScrollArea::vertical()
                                .id_salt((&key, "diff"))
                                .max_height(320.0)
                                .show(ui, |ui| draw_diff(ui, diff, theme));
                        }
                    }
                    hunk_summary(ui, theme, &payload.hunks);
                });
            ui.add_space(5.0);
        }
        EventKind::PatchApplied | EventKind::PatchRejected | EventKind::PatchConflict => {
            let Some(payload) = decode::<PatchResultPayload>(&event.payload) else {
                return;
            };
            let (label, color) = match event.kind {
                EventKind::PatchApplied => ("applied", theme.success),
                EventKind::PatchRejected => ("rejected", theme.danger),
                _ => ("conflict", theme.warning),
            };
            let want = expanded.contains(&format!("{key}:patch-result"));
            Frame::new()
                .fill(theme.card)
                .stroke(Stroke::new(1.0_f32, color.gamma_multiply(0.45)))
                .corner_radius(9)
                .inner_margin(Margin::symmetric(11, 6))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(label)
                                .size(theme.size(10.0))
                                .strong()
                                .color(color),
                        );
                        ui.label(
                            RichText::new(&payload.path)
                                .monospace()
                                .size(theme.size(11.5))
                                .color(theme.text),
                        );
                        if payload.diff.is_some()
                            && ui
                                .add(
                                    egui::Button::new(
                                        RichText::new(if want { "hide diff" } else { "diff" })
                                            .size(theme.size(10.0))
                                            .color(theme.dim),
                                    )
                                    .frame(false),
                                )
                                .clicked()
                        {
                            toggle(expanded, &format!("{key}:patch-result"));
                        }
                    });
                    if let Some(message) = payload.message.as_deref() {
                        ui.label(
                            RichText::new(message)
                                .size(theme.size(10.5))
                                .color(theme.muted),
                        );
                    }
                    if want {
                        if let Some(diff) = payload.diff.as_deref() {
                            ScrollArea::vertical()
                                .id_salt((&key, "result-diff"))
                                .max_height(320.0)
                                .show(ui, |ui| draw_diff(ui, diff, theme));
                        }
                    }
                });
            ui.add_space(5.0);
        }
        EventKind::ApprovalRequired => {
            let Some(payload) = decode::<ApprovalRequiredPayload>(&event.payload) else {
                return;
            };
            meta_line(
                ui,
                theme,
                theme.warning,
                "approval requested",
                &format!("{} · {}", payload.tool, one_line(&payload.summary, 120)),
            );
        }
        EventKind::ApprovalResolved => {
            let decision = event
                .payload
                .get("decision")
                .and_then(Value::as_str)
                .unwrap_or("resolved");
            let color = if decision == "approve" {
                theme.success
            } else {
                theme.danger
            };
            meta_line(ui, theme, color, "approval", decision);
        }
        EventKind::InputRequired => {
            let Some(payload) = decode::<InputRequiredPayload>(&event.payload) else {
                return;
            };
            let summary = payload
                .questions
                .first()
                .map(|question| question.question.clone())
                .unwrap_or_default();
            meta_line(
                ui,
                theme,
                theme.accent,
                "question",
                &one_line(&summary, 120),
            );
        }
        EventKind::InputAnswered => {
            let Some(payload) = decode::<InputAnsweredPayload>(&event.payload) else {
                return;
            };
            let answer = payload
                .answers
                .values()
                .flat_map(|values| values.iter())
                .cloned()
                .collect::<Vec<_>>()
                .join(", ");
            meta_line(
                ui,
                theme,
                theme.success,
                "answered",
                &one_line(&answer, 120),
            );
        }
        EventKind::ContextCompacted => {
            let Some(payload) = decode::<ContextCompactedPayload>(&event.payload) else {
                return;
            };
            let summary = payload
                .summary
                .strip_prefix(eix_core::event::COMPACTION_PREFIX)
                .unwrap_or(&payload.summary)
                .trim();
            let want = expanded.contains(&format!("{key}:summary"));
            Frame::new()
                .fill(theme.raised)
                .stroke(Stroke::new(1.0_f32, theme.border))
                .corner_radius(9)
                .inner_margin(Margin::symmetric(11, 7))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("CONTEXT COMPACTED")
                                .size(theme.size(9.5))
                                .strong()
                                .color(theme.accent),
                        );
                        ui.label(
                            RichText::new(format!(
                                "{} messages · {} tokens",
                                payload.messages,
                                compact_tokens(payload.tokens)
                            ))
                            .size(theme.size(10.5))
                            .color(theme.muted),
                        );
                        if ui
                            .add(
                                egui::Button::new(
                                    RichText::new(if want { "hide" } else { "summary" })
                                        .size(theme.size(10.0))
                                        .color(theme.dim),
                                )
                                .frame(false),
                            )
                            .clicked()
                        {
                            toggle(expanded, &format!("{key}:summary"));
                        }
                    });
                    if want {
                        if let Some(state) = md::markdown(ui, summary, theme, event.seq, None) {
                            *open_image = open_image.take().or(Some(state));
                        }
                    }
                });
            ui.add_space(5.0);
        }
        EventKind::ContextCleared => {
            meta_line(
                ui,
                theme,
                theme.muted,
                "context",
                "cleared for the next request",
            );
        }
        EventKind::ContextPinned => {
            let entry = event
                .payload
                .get("entry")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let pinned = event
                .payload
                .get("pinned")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            meta_line(
                ui,
                theme,
                theme.dim,
                "context",
                &format!("{entry} {}", if pinned { "pinned" } else { "unpinned" }),
            );
        }
        EventKind::ContextDropped => {
            let entry = event
                .payload
                .get("entry")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let dropped = event
                .payload
                .get("dropped")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            meta_line(
                ui,
                theme,
                theme.dim,
                "context",
                &format!("{entry} {}", if dropped { "dropped" } else { "restored" }),
            );
        }
        EventKind::Mode => {
            let Some(payload) = decode::<ModePayload>(&event.payload) else {
                return;
            };
            meta_line(
                ui,
                theme,
                theme.dim,
                "mode",
                &format!(
                    "{} → {}{}",
                    payload.from.label(),
                    payload.to.label(),
                    if payload.temporary {
                        " (temporary)"
                    } else {
                        ""
                    }
                ),
            );
        }
        EventKind::StatusChanged => {
            // The header already shows the live status; replaying every
            // transition would only add noise between turns.
        }
        EventKind::Snapshot => {
            let Some(payload) = decode::<SnapshotPayload>(&event.payload) else {
                return;
            };
            let text = if payload.ok {
                format!(
                    "{} snapshot · {} files · {}",
                    payload.scope,
                    payload.files,
                    compact_bytes(payload.bytes)
                )
            } else {
                format!(
                    "{} snapshot failed · {}",
                    payload.scope,
                    payload.error.as_deref().unwrap_or("unknown error")
                )
            };
            meta_line(
                ui,
                theme,
                if payload.ok { theme.dim } else { theme.warning },
                "snapshot",
                &text,
            );
        }
        EventKind::ProcessStarted => {
            let Some(payload) = decode::<ProcessStartedPayload>(&event.payload) else {
                return;
            };
            meta_line(
                ui,
                theme,
                theme.dim,
                "process",
                &format!(
                    "{} started · {}",
                    payload.process_id,
                    one_line(&payload.command, 100)
                ),
            );
        }
        EventKind::ProcessExited => {
            let Some(payload) = decode::<ProcessExitedPayload>(&event.payload) else {
                return;
            };
            meta_line(
                ui,
                theme,
                if payload.exit_code == Some(0) || payload.exit_code.is_none() {
                    theme.dim
                } else {
                    theme.warning
                },
                "process",
                &format!(
                    "{} {} · {} ms",
                    payload.process_id, payload.status, payload.duration_ms
                ),
            );
        }
        EventKind::PermissionEvaluated => {
            // Audit only; it is not conversation. Keep the transcript quiet,
            // like the TUI does outside the permission inspector.
        }
        EventKind::Error => {
            let Some(payload) = decode::<ErrorPayload>(&event.payload) else {
                return;
            };
            Frame::new()
                .fill(theme.danger.gamma_multiply(0.08))
                .stroke(Stroke::new(1.0_f32, theme.danger.gamma_multiply(0.45)))
                .corner_radius(9)
                .inner_margin(Margin::symmetric(11, 7))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(
                        RichText::new("ERROR")
                            .size(theme.size(10.0))
                            .strong()
                            .color(theme.danger),
                    );
                    ui.add(
                        Label::new(
                            RichText::new(&payload.message)
                                .size(theme.size(12.5))
                                .color(theme.text),
                        )
                        .wrap()
                        .selectable(true),
                    );
                    if payload.interrupted {
                        ui.label(
                            RichText::new("the turn was interrupted by a daemon restart")
                                .size(theme.size(10.5))
                                .color(theme.muted),
                        );
                    }
                });
            ui.add_space(5.0);
        }
        EventKind::Integration => {
            let status = event
                .payload
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("updated");
            let stage = event.payload.get("stage").and_then(Value::as_str);
            let mut text = status.to_string();
            if let Some(stage) = stage {
                text.push_str(&format!(" · {stage}"));
            }
            meta_line(ui, theme, theme.dim, "integration", &text);
        }
        EventKind::Revert => {
            let Some(payload) = decode::<RevertPayload>(&event.payload) else {
                return;
            };
            meta_line(
                ui,
                theme,
                theme.warning,
                "revert",
                &format!(
                    "{} · {} reverted, {} skipped",
                    payload.text, payload.files_reverted, payload.files_skipped
                ),
            );
        }
        EventKind::HookRun => {
            let Some(payload) = decode::<eix_core::HookRunPayload>(&event.payload) else {
                return;
            };
            let (color, text) = if payload.ok {
                (
                    theme.dim,
                    format!(
                        "{} · {}: {}",
                        payload.plugin,
                        payload.point,
                        payload.output.as_deref().unwrap_or_default()
                    ),
                )
            } else {
                (
                    theme.danger,
                    format!(
                        "{} · {} failed: {}",
                        payload.plugin,
                        payload.point,
                        payload.error.as_deref().unwrap_or("hook failed")
                    ),
                )
            };
            meta_line(ui, theme, color, "hook", &text);
        }
    }
}

fn tool_result(
    ui: &mut Ui,
    expanded: &mut HashSet<String>,
    theme: &Theme,
    session: &str,
    seq: u64,
    payload: &ToolResultPayload,
) {
    let color = if payload.denied {
        theme.warning
    } else if payload.ok {
        theme.success
    } else {
        theme.danger
    };
    let open_key = fold_slot(session, seq, Some(&payload.call_id), "result");
    let want = expanded.contains(&open_key);
    let line_count = payload.output.lines().count();
    let long = line_count > 12 || payload.output.len() > 1200;
    let preview: String = if want || !long {
        payload.output.clone()
    } else {
        let lines: Vec<&str> = payload.output.lines().take(12).collect();
        let mut text = lines.join("\n");
        if line_count > 12 {
            text.push_str(&format!("\n… {} more lines", line_count - 12));
        }
        text
    };
    Frame::new()
        .fill(theme.code_bg)
        .stroke(Stroke::new(1.0_f32, color.gamma_multiply(0.30)))
        .corner_radius(9)
        .inner_margin(Margin::symmetric(11, 7))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(RichText::new("●").size(theme.size(7.0)).color(color));
                ui.label(
                    RichText::new(if payload.denied {
                        "denied"
                    } else if payload.ok {
                        "done"
                    } else {
                        "failed"
                    })
                    .size(theme.size(10.5))
                    .strong()
                    .color(color),
                );
                ui.label(
                    RichText::new(&payload.tool)
                        .monospace()
                        .size(theme.size(11.0))
                        .color(theme.muted),
                );
                if let Some(duration) = payload.duration_ms {
                    ui.label(
                        RichText::new(format!("{duration} ms"))
                            .size(theme.size(10.0))
                            .color(theme.dim),
                    );
                }
                if payload.truncated {
                    ui.label(
                        RichText::new("· truncated")
                            .size(theme.size(10.0))
                            .color(theme.dim),
                    );
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if !payload.output.is_empty()
                        && ui
                            .add(
                                egui::Button::new(
                                    RichText::new("copy").size(theme.size(9.5)).color(theme.dim),
                                )
                                .frame(false),
                            )
                            .clicked()
                    {
                        ui.ctx().copy_text(payload.output.clone());
                    }
                    if long
                        && ui
                            .add(
                                egui::Button::new(
                                    RichText::new(if want { "collapse" } else { "expand" })
                                        .size(theme.size(9.5))
                                        .color(theme.dim),
                                )
                                .frame(false),
                            )
                            .clicked()
                    {
                        toggle(expanded, &open_key);
                    }
                });
            });
            if !preview.trim().is_empty() {
                ui.add(
                    Label::new(
                        RichText::new(&preview)
                            .monospace()
                            .size(theme.size(11.0))
                            .color(theme.text),
                    )
                    .wrap()
                    .selectable(true),
                );
            }
            if let Some(spill) = payload.spill.as_deref() {
                ui.label(
                    RichText::new(format!("full output: {spill}"))
                        .size(theme.size(10.0))
                        .color(theme.dim),
                );
            }
        });
    ui.add_space(5.0);
}

fn hunk_summary(ui: &mut Ui, theme: &Theme, hunks: &[HunkInfo]) {
    if hunks.is_empty() {
        return;
    }
    ui.label(
        RichText::new(format!("{} hunk(s)", hunks.len()))
            .size(theme.size(10.0))
            .color(theme.dim),
    );
}

fn meta_line(ui: &mut Ui, theme: &Theme, color: Color32, tag: &str, text: &str) {
    ui.add_space(7.0);
    ui.horizontal_wrapped(|ui| {
        ui.label(RichText::new("•").size(theme.size(8.0)).color(color));
        ui.label(
            RichText::new(tag)
                .size(theme.size(10.5))
                .strong()
                .color(color),
        );
        ui.label(
            RichText::new(text)
                .size(theme.size(10.5))
                .color(theme.muted),
        );
    });
}

/// Stable fold identity for one block inside one session.
///
/// The event id comes first so history replay, streaming appends and inserted
/// events all resolve to the same slot; the call id disambiguates two blocks
/// that share an event id in a malformed log. Nothing here is positional.
fn fold_slot(session: &str, seq: u64, call_id: Option<&str>, kind: &str) -> String {
    match call_id.filter(|id| !id.is_empty()) {
        Some(call) => format!("{session}:{seq}:{call}:{kind}"),
        None => format!("{session}:{seq}:{kind}"),
    }
}

/// Glyph in front of a tool block. Sub-agent fan-out is the expensive, noisy
/// call, so it gets its own mark instead of blending into the `exec_command`
/// herd.
fn fold_icon(tool: &str) -> &'static str {
    match tool {
        "spawn_task" | "delegate" | "task" => "⌘",
        _ => "⚙",
    }
}

/// One clickable header row: icon, title, dim summary and a fold caret.
///
/// The whole row is a hit target, not just the caret. `Sense::click` keeps the
/// row selectable-free (body text stays the only selectable part) and the
/// pointer cursor plus hover highlight make the affordance visible. Enter and
/// Space are consumed through the row's own focus so the keyboard path toggles
/// exactly the same state as the mouse.
fn fold_header(
    ui: &mut Ui,
    theme: &Theme,
    open: bool,
    key: &str,
    icon: &str,
    title: RichText,
    summary: Option<&str>,
) -> bool {
    let row = ui.horizontal(|ui| {
        ui.label(RichText::new(icon).size(theme.size(10.0)).color(theme.dim));
        ui.label(title);
        if let Some(summary) = summary.filter(|text| !text.is_empty()) {
            ui.label(
                RichText::new(one_line(summary, 110))
                    .size(theme.size(10.0))
                    .color(theme.muted),
            );
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.label(
                RichText::new(if open { "⏷" } else { "⏵" })
                    .size(theme.size(10.0))
                    .color(theme.dim),
            );
        });
    });
    // The row is only as tall as its labels but as wide as the column, so a
    // click anywhere on the header line lands while the body below keeps its
    // own rect, and therefore its text selection.
    let rect = Rect::from_x_y_ranges(ui.max_rect().x_range(), row.response.rect.y_range());
    // Keyed explicitly: the `Ui` inside a `Frame` has a positional id, and a
    // streamed insert above this block would move focus to another row.
    let id = egui::Id::new(("eix-fold-head", key));
    let response = ui
        .interact(rect, id, Sense::click())
        .on_hover_cursor(CursorIcon::PointingHand)
        .on_hover_text(if open { "collapse" } else { "expand" });
    let clicked = response.clicked();
    let (enter, space) =
        ui.input(|input| (input.key_pressed(Key::Enter), input.key_pressed(Key::Space)));
    fold_activated(clicked, response.has_focus(), enter, space)
}

/// Mouse and keyboard share one rule: a click, or Enter/Space while the row
/// holds focus. Tab is deliberately absent so it keeps moving focus.
fn fold_activated(clicked: bool, focused: bool, enter: bool, space: bool) -> bool {
    clicked || (focused && (enter || space))
}

fn toggle(expanded: &mut HashSet<String>, key: &str) {
    if expanded.contains(key) {
        expanded.remove(key);
    } else {
        expanded.insert(key.to_string());
    }
}

/// Decode a stored payload without cloning the JSON tree first.
///
/// Every visible event is decoded on each frame; `from_value` needs an owned
/// `Value`, so the old call copied whole tool outputs before parsing them.
/// `&Value` is already a `Deserializer`, so borrowing the payload avoids that
/// copy while producing the same values.
fn decode<'de, T: serde::Deserialize<'de>>(value: &'de Value) -> Option<T> {
    T::deserialize(value).ok()
}

fn argument_hint(arguments: &Value) -> String {
    for key in ["cmd", "command", "path", "file_path", "query", "pattern"] {
        if let Some(value) = arguments.get(key).and_then(Value::as_str) {
            return one_line(value, 110);
        }
    }
    let text = arguments.to_string();
    one_line(&text, 110)
}

fn one_line(text: &str, limit: usize) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() > limit {
        let short: String = collapsed.chars().take(limit.saturating_sub(1)).collect();
        format!("{short}…")
    } else {
        collapsed
    }
}

fn compact_bytes(bytes: u64) -> String {
    if bytes >= 1 << 20 {
        format!("{:.1} MiB", bytes as f64 / (1u64 << 20) as f64)
    } else if bytes >= 1 << 10 {
        format!("{:.0} KiB", bytes as f64 / (1u64 << 10) as f64)
    } else {
        format!("{bytes} B")
    }
}

// Keep the import list honest: these types are part of the rendered surface
// even though only a subset of fields is read today.
#[allow(dead_code)]
fn _surface(_: &View) {}

#[cfg(test)]
mod tests {
    use super::*;

    fn search_view(count: u64, needle: &str) -> View {
        let events = (1..=count)
            .map(|seq| {
                Event::new(
                    "s1",
                    seq,
                    EventKind::UserMessage,
                    serde_json::json!({ "text": needle, "images": [] }),
                )
            })
            .collect();
        View::new(eix_core::AttachResult {
            session: eix_core::Session::new("s1", "session", "/tmp"),
            events,
            has_more: false,
            queued: Vec::new(),
            goal: None,
        })
    }

    /// A repaint must not rescan: the idle tick is 250 ms and streaming is
    /// 50 ms, so this is the per-frame cost the cache exists to remove.
    #[test]
    fn a_repeated_search_frame_reuses_the_match_list() {
        reset_search_cache();
        let view = search_view(3, "alpha");
        let first = search_hits("s1", "alpha", &view);
        assert_eq!(first.len(), 3);
        assert_eq!(search_scans(), 1, "the first frame scans once");

        let second = search_hits("s1", "alpha", &view);
        assert_eq!(second.len(), 3);
        assert_eq!(search_scans(), 1, "a second frame must not rescan");
        assert!(Arc::ptr_eq(&first, &second), "a hit shares the match list");
    }

    #[test]
    fn a_new_event_invalidates_the_match_list() {
        reset_search_cache();
        let mut view = search_view(2, "alpha");
        assert_eq!(search_hits("s1", "alpha", &view).len(), 2);

        view.push_event(Event::new(
            "s1",
            3,
            EventKind::UserMessage,
            serde_json::json!({ "text": "alpha", "images": [] }),
        ));

        assert_eq!(search_hits("s1", "alpha", &view).len(), 3);
        assert_eq!(search_scans(), 2, "appending an event rescans");
    }

    #[test]
    fn changing_the_query_rescans_immediately() {
        reset_search_cache();
        let view = search_view(1, "alpha");
        assert_eq!(search_hits("s1", "alpha", &view).len(), 1);
        assert_eq!(search_hits("s1", "beta", &view).len(), 0);
        assert_eq!(search_scans(), 2);
    }

    #[test]
    fn match_lists_are_isolated_between_sessions() {
        reset_search_cache();
        let view = search_view(1, "alpha");
        assert_eq!(search_hits("s1", "alpha", &view).len(), 1);
        assert_eq!(search_hits("s2", "alpha", &view).len(), 1);
        assert_eq!(search_scans(), 2, "a session switch must not reuse");
    }

    /// The count still reports every hit, but only the tail is laid out, so a
    /// large result set starts at a non-zero match index.
    #[test]
    fn a_search_window_starts_at_the_oldest_visible_match() {
        assert_eq!(search_window_start(5, 200), 0, "everything fits");
        assert_eq!(search_window_start(1000, 200), 800);
        assert_ne!(search_window_start(1000, 200), 0);
    }

    #[test]
    fn toggle_twice_restores_the_original_state() {
        let mut expanded = HashSet::new();
        let key = fold_slot("session-a", 7, Some("call-1"), "thinking");
        assert!(!expanded.contains(&key));
        toggle(&mut expanded, &key);
        assert!(expanded.contains(&key));
        toggle(&mut expanded, &key);
        assert!(!expanded.contains(&key));
    }

    /// The bug this guards against: addressing fold state by row index. After
    /// an event is inserted in front of the toggled one, every index shifts and
    /// the open block becomes a different block.
    #[test]
    fn fold_state_follows_a_stable_key_when_an_earlier_event_is_inserted() {
        let mut events: Vec<(u64, &str)> = vec![(1, "first"), (2, "spawn_task"), (3, "third")];
        let mut expanded = HashSet::new();

        let target = fold_slot("session-a", events[1].0, Some("call-2"), "call");
        toggle(&mut expanded, &target);

        // A streamed event lands before the toggled one.
        events.insert(0, (0, "new"));

        let reopened = events
            .iter()
            .position(|(_, name)| *name == "spawn_task")
            .expect("the toggled block is still in the log");
        let same = fold_slot("session-a", events[reopened].0, Some("call-2"), "call");
        assert_eq!(same, target);
        assert!(expanded.contains(&same));

        // What an index-addressed store would have done instead: index 1 is now
        // a different event, so it would read as "the click did nothing".
        assert_eq!(reopened, 2, "the block moved from index 1 to index 2");
        assert_eq!(events[0].1, "new", "the insert landed at index 0");
        assert_eq!(
            events[1].1, "first",
            "index 1 is now the event that used to be index 0"
        );
    }

    #[test]
    fn fold_state_is_isolated_between_sessions() {
        let mut expanded = HashSet::new();
        let left = fold_slot("session-a", 4, Some("call-9"), "call");
        let right = fold_slot("session-b", 4, Some("call-9"), "call");
        assert_ne!(left, right);

        toggle(&mut expanded, &left);
        assert!(expanded.contains(&left));
        assert!(!expanded.contains(&right));
    }

    #[test]
    fn keys_only_toggle_the_focused_row() {
        assert!(
            fold_activated(true, false, false, false),
            "a click activates"
        );
        assert!(fold_activated(false, true, true, false), "Enter on focus");
        assert!(fold_activated(false, true, false, true), "Space on focus");
        assert!(
            !fold_activated(false, false, true, true),
            "keys typed into the composer must not fold anything"
        );
        assert!(!fold_activated(false, true, false, false));
    }

    /// Headless egui: the whole header row is a hit target, the body below it is
    /// not, and a focused row answers Enter.
    struct Harness {
        ctx: egui::Context,
        theme: Theme,
        key: String,
        expanded: HashSet<String>,
        header_id: Option<egui::Id>,
        header: Rect,
        body: Rect,
    }

    impl Harness {
        fn new() -> Self {
            Self {
                ctx: egui::Context::default(),
                theme: Theme::default(),
                key: fold_slot("session-a", 3, None, "thinking"),
                expanded: HashSet::new(),
                header_id: None,
                header: Rect::NOTHING,
                body: Rect::NOTHING,
            }
        }

        fn frame(&mut self, events: Vec<egui::Event>) {
            let Self {
                ctx,
                theme,
                key,
                expanded,
                header_id,
                header,
                body,
            } = self;
            let theme = *theme;
            let key = key.as_str();
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(
                    egui::Pos2::ZERO,
                    Vec2::new(520.0, 320.0),
                )),
                events,
                ..Default::default()
            };
            let _ = ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let open = expanded.contains(key);
                    if fold_header(
                        ui,
                        &theme,
                        open,
                        key,
                        "✻",
                        RichText::new("thinking"),
                        Some("some reasoning"),
                    ) {
                        toggle(expanded, key);
                    }
                    let id = egui::Id::new(("eix-fold-head", key));
                    *header_id = Some(id);
                    if let Some(response) = ctx.read_response(id) {
                        *header = response.rect;
                    }
                    *body = ui.add(Label::new("body text").selectable(true)).rect;
                });
            });
        }
    }

    #[test]
    fn header_click_toggles_and_body_click_does_not() {
        let mut harness = Harness::new();

        let click = |pos: egui::Pos2, pressed: bool| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::default(),
        };

        harness.frame(vec![]);
        assert!(
            harness.header.height() > 0.0,
            "the header row must be laid out"
        );
        assert!(
            harness.body.top() >= harness.header.bottom() - 0.5,
            "the body starts below the header"
        );

        let header_pos = harness.header.center();
        harness.frame(vec![
            egui::Event::PointerMoved(header_pos),
            click(header_pos, true),
        ]);
        harness.frame(vec![click(header_pos, false)]);
        assert!(
            harness.expanded.contains(&harness.key),
            "a click anywhere on the header row expands the block"
        );

        let body_pos = harness.body.center();
        harness.frame(vec![
            egui::Event::PointerMoved(body_pos),
            click(body_pos, true),
        ]);
        harness.frame(vec![click(body_pos, false)]);
        assert!(
            harness.expanded.contains(&harness.key),
            "a click in the body leaves the fold alone so text stays selectable"
        );

        let id = harness.header_id.expect("the header registered its id");
        harness.ctx.memory_mut(|memory| memory.request_focus(id));
        harness.frame(vec![egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::default(),
        }]);
        assert!(
            !harness.expanded.contains(&harness.key),
            "Enter on the focused row toggles it back"
        );
    }
}
