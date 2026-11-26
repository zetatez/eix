//! egui panels, composer, cards and overlays.
//!
//! The layout is a single conversation surface: a slim header, an optional
//! session rail, a centred transcript, one composer card, and a quiet status
//! line. Blocking cards sit directly above the composer so they never cover the
//! conversation they are about.

use std::collections::HashSet;
use std::time::Duration;

use egui::{
    text::LayoutJob, Align, Align2, Button, Color32, CornerRadius, FontId, Frame, Key, Label,
    Layout, Margin, Modifiers, RichText, ScrollArea, Shadow, Stroke, StrokeKind, TextEdit,
    TextStyle, Ui, Vec2,
};
use eix_core::{ContextLedgerResult, SessionMode, SessionStatus};

use crate::app::{App, Connection, Overlay, TextAction, View};
use crate::backend::Command;
use crate::commands;
use crate::theme::Theme;

/// Rows the slash menu shows at once. Navigation must use the same count, or
/// the selection can land on a command that is never drawn.
const SLASH_ROWS: usize = 7;

#[derive(Default)]
struct Shortcuts {
    palette: bool,
    help: bool,
    models: bool,
    new_session: bool,
    sidebar: bool,
    abort: bool,
    escape: bool,
    search: bool,
    details: bool,
    settings: bool,
    terminal: bool,
    focus_tab: Option<usize>,
}

impl App {
    pub fn draw(&mut self, ctx: &egui::Context) {
        self.draw_header(ctx);
        if self.sidebar {
            self.draw_sidebar(ctx);
        }
        self.draw_composer(ctx);
        self.draw_terminal(ctx);
        self.draw_transcript_panel(ctx);
        self.draw_overlays(ctx);
        self.draw_latest_pill(ctx);
        self.draw_toast(ctx);
    }

    pub fn handle_shortcuts(&mut self, ctx: &egui::Context) {
        let keys = ctx.input_mut(|input| {
            let mut keys = Shortcuts {
                palette: input.consume_key(Modifiers::CTRL, Key::P),
                help: input.consume_key(Modifiers::NONE, Key::F1),
                models: input.consume_key(Modifiers::CTRL, Key::Slash),
                new_session: input.consume_key(Modifiers::CTRL, Key::N),
                sidebar: input.consume_key(Modifiers::CTRL, Key::B),
                abort: input.consume_key(Modifiers::CTRL, Key::Period),
                escape: input.consume_key(Modifiers::NONE, Key::Escape),
                search: input.consume_key(Modifiers::CTRL, Key::F),
                details: input.consume_key(Modifiers::CTRL, Key::I),
                settings: input.consume_key(Modifiers::CTRL, Key::Comma),
                terminal: input.consume_key(Modifiers::CTRL, Key::Backtick),
                focus_tab: None,
            };
            for (index, key) in [
                Key::Num1,
                Key::Num2,
                Key::Num3,
                Key::Num4,
                Key::Num5,
                Key::Num6,
                Key::Num7,
                Key::Num8,
                Key::Num9,
            ]
            .into_iter()
            .enumerate()
            {
                if input.consume_key(Modifiers::CTRL, key) {
                    keys.focus_tab = Some(index);
                }
            }
            keys
        });

        if keys.escape {
            if self.overlay.is_some() {
                self.overlay = None;
            } else if self.search_open && !self.search.is_empty() {
                self.search.clear();
            } else if self.search_open {
                self.search_open = false;
            } else {
                self.focus_composer = false;
                ctx.memory_mut(|memory| memory.surrender_focus(Self::composer_id()));
            }
        }
        if keys.help {
            self.overlay = Some(Overlay::Help);
        }
        if keys.palette {
            if matches!(self.overlay, Some(Overlay::Palette(_))) {
                self.overlay = None;
            } else {
                self.open_palette(false);
            }
        }
        if keys.models {
            self.open_models();
        }
        if keys.new_session {
            self.open_new_thread();
        }
        if keys.sidebar {
            self.toggle_sidebar();
        }
        if keys.abort {
            self.abort();
        }
        if keys.search {
            self.search_open = true;
            self.overlay = None;
            self.overlay_focus = true;
        }
        if keys.details {
            self.overlay = Some(Overlay::Details);
        }
        if keys.settings {
            self.open_settings();
        }
        if keys.terminal {
            self.terminal.toggle();
        }
        if let Some(index) = keys.focus_tab {
            let sessions: Vec<String> = self
                .sessions
                .iter()
                .filter(|session| self.show_archived || !session.archived)
                .map(|session| session.id.clone())
                .collect();
            if let Some(id) = sessions.get(index) {
                self.select_session(id);
            }
        }
    }

    fn draw_header(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::top("eix-header")
            .show_separator_line(false)
            .exact_height(46.0)
            .frame(
                Frame::new()
                    .fill(self.theme.panel)
                    .inner_margin(Margin::symmetric(14, 5)),
            )
            .show(ctx, |ui| {
                ui.horizontal_centered(|ui| {
                    if icon_button(ui, &self.theme, "☰", "Toggle threads (Ctrl+B)").clicked() {
                        self.toggle_sidebar();
                    }
                    ui.add_space(4.0);

                    if let Some(view) = self.current.as_ref() {
                        // The rail already names the project. The header keeps
                        // one line: the thread, then its state.
                        let title_width = (ui.available_width() - 300.0).max(80.0);
                        let where_ = self
                            .project_for(&view.session)
                            .map(|project| format!("{}\n{}", project.name, project.root))
                            .unwrap_or_else(|| short_cwd(&view.session.cwd));
                        ui.scope(|ui| {
                            ui.set_max_width(title_width);
                            ui.add(
                                Label::new(
                                    RichText::new(&view.session.name)
                                        .size(13.5)
                                        .strong()
                                        .color(self.theme.text),
                                )
                                .truncate(),
                            )
                            .on_hover_text(&where_);
                        });
                        ui.add_space(6.0);
                        let pill = status_pill(ui, &self.theme, view.session.status);
                        if let Some(note) = status_note(view) {
                            pill.on_hover_text(note);
                        }
                    } else {
                        ui.label(
                            RichText::new("eix")
                                .size(14.0)
                                .strong()
                                .color(self.theme.text),
                        );
                        ui.add_space(2.0);
                        ui.label(
                            RichText::new(connection_label(self.connection))
                                .size(11.0)
                                .color(self.theme.muted),
                        );
                    }

                    let header_model = self
                        .current
                        .as_ref()
                        .map(|view| {
                            view.session
                                .model
                                .clone()
                                .or_else(|| self.hello.as_ref().map(|hello| hello.model.clone()))
                                .unwrap_or_default()
                        })
                        .unwrap_or_default();
                    // Copy the two numbers instead of cloning the whole ledger
                    // (which carries per-entry rows) on every frame.
                    let header_context = self
                        .current
                        .as_ref()
                        .and_then(|view| view.context.as_ref())
                        .map(|context| (context.total_tokens, context.budget_tokens));
                    let mut open_models = false;

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        // Overflow menu keeps destructive and less-frequent
                        // actions out of the primary chrome.
                        let mut action: Option<&str> = None;
                        egui::menu::menu_custom_button(
                            ui,
                            Button::new(RichText::new("⋯").size(17.0).color(self.theme.muted))
                                .frame(false),
                            |ui| {
                                ui.set_min_width(190.0);
                                if ui.button("Thread details").clicked() {
                                    action = Some("details");
                                    ui.close_menu();
                                }
                                if ui.button("Workspace diff").clicked() {
                                    action = Some("diff");
                                    ui.close_menu();
                                }
                                if ui.button("Search transcript").clicked() {
                                    action = Some("search");
                                    ui.close_menu();
                                }
                                ui.separator();
                                if ui.button("Undo last turn").clicked() {
                                    action = Some("undo");
                                    ui.close_menu();
                                }
                                if ui.button("Redo undo").clicked() {
                                    action = Some("redo");
                                    ui.close_menu();
                                }
                                ui.separator();
                                if ui.button("Fork thread").clicked() {
                                    action = Some("fork");
                                    ui.close_menu();
                                }
                                if ui.button("Export thread").clicked() {
                                    action = Some("export");
                                    ui.close_menu();
                                }
                                if ui.button("Context ledger").clicked() {
                                    action = Some("context");
                                    ui.close_menu();
                                }
                                ui.separator();
                                if ui.button("Terminal panel").clicked() {
                                    action = Some("terminal");
                                    ui.close_menu();
                                }
                                if self
                                    .current
                                    .as_ref()
                                    .is_some_and(|view| view.session.worktree.is_some())
                                {
                                    if ui.button("Remove worktree").clicked() {
                                        action = Some("worktree");
                                        ui.close_menu();
                                    }
                                } else if ui.button("Create worktree").clicked() {
                                    action = Some("worktree");
                                    ui.close_menu();
                                }
                                if ui.button("Settings").clicked() {
                                    action = Some("settings");
                                    ui.close_menu();
                                }
                                ui.separator();
                                if ui.button("Delete thread").clicked() {
                                    action = Some("delete");
                                    ui.close_menu();
                                }
                            },
                        );
                        if let Some(id) = action {
                            self.run_command(id, "");
                        }

                        let mut mode = self
                            .current
                            .as_ref()
                            .map(|view| view.session.mode)
                            .unwrap_or(SessionMode::Build);
                        let previous = mode;
                        // Flat text controls: the chrome stays quiet until it is
                        // hovered, so the conversation keeps the contrast.
                        egui::menu::menu_custom_button(
                            ui,
                            Button::new(
                                RichText::new(mode.label())
                                    .size(11.0)
                                    .color(self.theme.muted),
                            )
                            .frame(false),
                            |ui| {
                                ui.set_min_width(120.0);
                                for option in [
                                    SessionMode::Chat,
                                    SessionMode::Plan,
                                    SessionMode::Build,
                                    SessionMode::Auto,
                                    SessionMode::Full,
                                ] {
                                    ui.selectable_value(&mut mode, option, option.label());
                                }
                            },
                        )
                        .response
                        .on_hover_text("session mode");
                        if mode != previous {
                            self.set_mode(mode);
                        }

                        context_chip(ui, &self.theme, header_context);

                        if !header_model.is_empty()
                            && ui
                                .add(
                                    Button::new(
                                        RichText::new(short_model(&header_model))
                                            .size(11.0)
                                            .color(self.theme.muted),
                                    )
                                    .frame(false),
                                )
                                .on_hover_text(format!("model: {header_model}"))
                                .clicked()
                        {
                            open_models = true;
                        }
                        if open_models {
                            self.open_models();
                        }
                    });
                });
                let rect = ui.max_rect();
                ui.painter().hline(
                    rect.x_range(),
                    rect.bottom() - 0.5,
                    Stroke::new(1.0_f32, self.theme.border),
                );
            });
    }

    fn draw_sidebar(&mut self, ctx: &egui::Context) {
        egui::SidePanel::left("eix-sessions")
            .show_separator_line(false)
            .resizable(true)
            .default_width(288.0)
            .width_range(232.0..=420.0)
            .frame(
                Frame::new()
                    .fill(self.theme.panel)
                    .inner_margin(Margin::symmetric(14, 12)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("eix")
                            .size(13.0)
                            .strong()
                            .color(self.theme.text),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if icon_button(ui, &self.theme, "⇤", "Hide sidebar (Ctrl+B)").clicked() {
                            self.toggle_sidebar();
                        }
                    });
                });
                ui.add_space(10.0);

                Frame::new()
                    .fill(self.theme.raised)
                    .corner_radius(9)
                    .inner_margin(Margin::symmetric(10, 6))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.add(
                                TextEdit::singleline(&mut self.sidebar_filter)
                                    .hint_text("Search threads")
                                    .desired_width(f32::INFINITY)
                                    .frame(false),
                            );
                        });
                    });
                ui.add_space(10.0);

                ui.horizontal(|ui| {
                    let width = (ui.available_width() - 30.0).max(80.0);
                    let new = ui.add_sized(
                        [width, 30.0],
                        Button::new(
                            RichText::new("+   New thread")
                                .size(12.5)
                                .color(self.theme.text),
                        )
                        .frame(false),
                    );
                    if new.clicked() {
                        self.open_new_thread();
                    }
                    if ui
                        .add_sized(
                            [ui.available_width(), 30.0],
                            Button::new(RichText::new("⊞").size(13.0).color(self.theme.muted))
                                .frame(false),
                        )
                        .on_hover_text("Open a project folder")
                        .clicked()
                    {
                        self.open_project_picker();
                    }
                });
                ui.add_space(14.0);

                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("PROJECTS")
                            .size(9.5)
                            .strong()
                            .color(self.theme.dim),
                    );
                    ui.label(
                        RichText::new(self.projects.len().to_string())
                            .size(9.5)
                            .color(self.theme.dim),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui
                            .add(
                                Button::new(
                                    RichText::new(if self.show_archived {
                                        "active only"
                                    } else {
                                        "archived"
                                    })
                                    .size(9.5)
                                    .color(self.theme.dim),
                                )
                                .frame(false),
                            )
                            .on_hover_text("Toggle archived threads")
                            .clicked()
                        {
                            self.show_archived = !self.show_archived;
                            self.persist_settings();
                        }
                    });
                });
                ui.add_space(2.0);

                let groups = self.sidebar_groups();
                if groups.is_empty() {
                    ui.add_space(20.0);
                    ui.vertical_centered(|ui| {
                        ui.label(
                            RichText::new("No threads yet")
                                .size(11.5)
                                .color(self.theme.muted),
                        );
                        ui.add_space(3.0);
                        ui.label(
                            RichText::new("Open a folder to start a project")
                                .size(10.0)
                                .color(self.theme.dim),
                        );
                        ui.add_space(8.0);
                        if ui
                            .add(
                                Button::new(
                                    RichText::new("⊞  Open folder…")
                                        .size(11.0)
                                        .color(self.theme.muted),
                                )
                                .frame(false),
                            )
                            .clicked()
                        {
                            self.open_project_picker();
                        }
                    });
                }

                let todo_room = if self
                    .current
                    .as_ref()
                    .is_some_and(|view| !view.todos.is_empty())
                {
                    150.0
                } else {
                    0.0
                };
                let list_height = (ui.available_height() - todo_room - 34.0).max(120.0);

                let mut picked: Option<String> = None;
                let mut new_thread: Option<String> = None;
                let mut new_worktree: Option<String> = None;
                let mut remove_worktree: Option<(String, String)> = None;
                let mut toggle_collapse: Option<String> = None;
                let mut delete_project: Option<String> = None;
                let mut delete_session: Option<String> = None;
                let mut archive_session: Option<(String, bool)> = None;

                ScrollArea::vertical()
                    .id_salt("eix-session-list")
                    .auto_shrink([false, false])
                    .max_height(list_height)
                    .show(ui, |ui| {
                        let width = ui.available_width();
                        for group in &groups {
                            let collapsed = self.collapsed_projects.contains(&group.key);
                            let (rect, response) = ui
                                .allocate_exact_size(Vec2::new(width, 38.0), egui::Sense::click());
                            let hover = ui.ctx().animate_bool(response.id, response.hovered());
                            if hover > 0.0 {
                                ui.painter().rect_filled(
                                    rect,
                                    CornerRadius::same(7),
                                    self.theme.raised.gamma_multiply(0.5 * hover),
                                );
                            }
                            ui.painter().text(
                                egui::pos2(rect.left() + 7.0, rect.center().y),
                                Align2::LEFT_CENTER,
                                if collapsed { "▸" } else { "▾" },
                                FontId::proportional(10.0),
                                self.theme.dim,
                            );
                            let mut job = LayoutJob::simple(
                                group.name.clone(),
                                FontId::proportional(12.5),
                                self.theme.text,
                                (width - 44.0).max(40.0),
                            );
                            job.wrap.max_rows = 1;
                            job.wrap.break_anywhere = true;
                            job.wrap.overflow_character = Some('…');
                            let name = ui.painter().layout_job(job);
                            ui.painter().galley(
                                egui::pos2(rect.left() + 21.0, rect.top() + 6.0),
                                name,
                                self.theme.text,
                            );
                            let mut path_job = LayoutJob::simple(
                                tilde_path(&group.root),
                                FontId::proportional(9.5),
                                self.theme.dim,
                                (width - 74.0).max(40.0),
                            );
                            path_job.wrap.max_rows = 1;
                            path_job.wrap.break_anywhere = true;
                            path_job.wrap.overflow_character = Some('…');
                            let path = ui.painter().layout_job(path_job);
                            ui.painter().galley(
                                egui::pos2(rect.left() + 21.0, rect.top() + 23.0),
                                path,
                                self.theme.dim,
                            );
                            ui.painter().text(
                                egui::pos2(rect.right() - 8.0, rect.center().y),
                                Align2::RIGHT_CENTER,
                                if collapsed {
                                    group.sessions.len().to_string()
                                } else {
                                    String::new()
                                },
                                FontId::proportional(9.5),
                                self.theme.dim,
                            );

                            if response.clicked() {
                                toggle_collapse = Some(group.key.clone());
                            }
                            response.context_menu(|ui| {
                                if ui.button("New thread here").clicked() {
                                    new_thread = Some(group.root.clone());
                                    ui.close_menu();
                                }
                                if ui.button("New worktree thread").clicked() {
                                    new_worktree = Some(group.root.clone());
                                    ui.close_menu();
                                }
                                ui.separator();
                                if ui.button("Copy folder path").clicked() {
                                    ui.ctx().copy_text(group.root.clone());
                                    ui.close_menu();
                                }
                                if ui
                                    .button(if collapsed { "Expand" } else { "Collapse" })
                                    .clicked()
                                {
                                    toggle_collapse = Some(group.key.clone());
                                    ui.close_menu();
                                }
                                if group.is_project {
                                    ui.separator();
                                    if ui
                                        .button(
                                            RichText::new("Delete project…")
                                                .color(self.theme.danger),
                                        )
                                        .on_hover_text(
                                            "Forget this project; threads and files stay",
                                        )
                                        .clicked()
                                    {
                                        delete_project = Some(group.key.clone());
                                        ui.close_menu();
                                    }
                                }
                            });

                            if collapsed {
                                ui.add_space(2.0);
                                continue;
                            }
                            for index in &group.sessions {
                                let session = &self.sessions[*index];
                                let selected = self.current_id() == Some(session.id.as_str());
                                ui.horizontal(|ui| {
                                    ui.add_space(16.0);
                                    let row = thread_row(ui, &self.theme, session, selected);
                                    if row.clicked() {
                                        picked = Some(session.id.clone());
                                    }
                                    row.on_hover_text(format!(
                                        "{}\n{}\n{} · {}",
                                        session.name,
                                        session.cwd.display(),
                                        session.status.as_str(),
                                        short_model(session.model.as_deref().unwrap_or("")),
                                    ))
                                    .context_menu(|ui| {
                                        if ui.button("Open").clicked() {
                                            picked = Some(session.id.clone());
                                            ui.close_menu();
                                        }
                                        if ui
                                            .button(if session.archived {
                                                "Unarchive"
                                            } else {
                                                "Archive"
                                            })
                                            .clicked()
                                        {
                                            archive_session =
                                                Some((session.id.clone(), !session.archived));
                                            ui.close_menu();
                                        }
                                        if session.worktree.is_some()
                                            && ui.button("Remove worktree").clicked()
                                        {
                                            remove_worktree =
                                                Some((session.id.clone(), worktree_name(session)));
                                            ui.close_menu();
                                        }
                                        ui.separator();
                                        if ui
                                            .button(
                                                RichText::new("Delete thread…")
                                                    .color(self.theme.danger),
                                            )
                                            .on_hover_text("Remove the log, keep every file")
                                            .clicked()
                                        {
                                            delete_session = Some(session.id.clone());
                                            ui.close_menu();
                                        }
                                    });
                                });
                            }
                            ui.add_space(2.0);
                        }
                    });

                if let Some(cwd) = new_thread {
                    self.open_new_session_in(cwd, false);
                }
                if let Some(cwd) = new_worktree {
                    self.open_new_session_in(cwd, true);
                }
                if let Some((session_id, name)) = remove_worktree {
                    self.overlay = Some(Overlay::WorktreeRemove(crate::app::WorktreeRemoveState {
                        session_id,
                        name,
                        force: false,
                    }));
                }
                if let Some(key) = toggle_collapse {
                    if !self.collapsed_projects.remove(&key) {
                        self.collapsed_projects.insert(key);
                    }
                    self.persist_settings();
                }
                if let Some(project_id) = delete_project {
                    self.overlay = Some(Overlay::DeleteProject(project_id));
                }
                if let Some(session_id) = delete_session {
                    self.overlay = Some(Overlay::Delete(session_id));
                }
                if let Some((session_id, archived)) = archive_session {
                    self.backend.send(Command::Archive {
                        session_id,
                        archived,
                    });
                }
                if let Some(id) = picked {
                    self.select_session(&id);
                }

                if let Some(view) = self.current.as_ref() {
                    if !view.todos.is_empty() {
                        ui.add_space(6.0);
                        todo_card(ui, &self.theme, &view.todos);
                    }
                }

                ui.with_layout(Layout::bottom_up(Align::Min), |ui| {
                    ui.add_space(2.0);
                    ui.horizontal(|ui| {
                        let (dot, color) = match self.connection {
                            Connection::Ready => ("●", self.theme.success),
                            Connection::Connecting => ("◌", self.theme.warning),
                            Connection::Failed | Connection::Closed => ("×", self.theme.danger),
                        };
                        ui.label(RichText::new(dot).size(8.0).color(color));
                        let version = self
                            .hello
                            .as_ref()
                            .map(|hello| format!("eixd {}", hello.version))
                            .unwrap_or_else(|| "connecting…".into());
                        ui.label(RichText::new(version).size(9.5).color(self.theme.dim));
                        if let Some(net) = self.sandbox_net.as_ref() {
                            let color = if net.effective {
                                self.theme.success
                            } else {
                                self.theme.danger
                            };
                            ui.label(
                                RichText::new(crate::sandbox_net::headline(net))
                                    .size(9.5)
                                    .color(color),
                            )
                            .on_hover_text(crate::sandbox_net::describe(net));
                            // What the backend can confine, which is independent
                            // of the config switch above: on a platform without
                            // isolation "net ●" only means the config allows it.
                            let iso = self.sandbox_iso;
                            let iso_color = if iso.fs && iso.net {
                                self.theme.success
                            } else if iso.fs || iso.net {
                                self.theme.warning
                            } else {
                                self.theme.danger
                            };
                            ui.label(
                                RichText::new(crate::sandbox_net::isolation_headline(iso))
                                    .size(9.5)
                                    .color(iso_color),
                            )
                            .on_hover_text(
                                crate::sandbox_net::isolation_describe(
                                    iso,
                                    std::env::consts::OS,
                                    eix_core::sandbox::unavailable_reason(),
                                ),
                            );
                        }
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui
                                .add(
                                    Button::new(
                                        RichText::new(
                                            if self.theme.mode == crate::theme::Mode::Dark {
                                                "☀"
                                            } else {
                                                "🌙"
                                            },
                                        )
                                        .size(12.0)
                                        .color(self.theme.muted),
                                    )
                                    .frame(false),
                                )
                                .on_hover_text("Toggle theme")
                                .clicked()
                            {
                                self.toggle_theme();
                            }
                            if ui
                                .add(
                                    Button::new(
                                        RichText::new("⚙").size(12.0).color(self.theme.muted),
                                    )
                                    .frame(false),
                                )
                                .on_hover_text("Settings (Ctrl+,)")
                                .clicked()
                            {
                                self.open_settings();
                            }
                        });
                    });
                });
            });
    }

    /// Group visible sessions by daemon project, falling back to the working
    /// directory for daemons that predate projects.
    fn sidebar_groups(&self) -> Vec<SidebarGroup> {
        let filter = self.sidebar_filter.trim().to_ascii_lowercase();
        let visible = |session: &eix_core::Session| {
            (self.show_archived || !session.archived) && sidebar_matches(session, &filter)
        };
        let mut groups: Vec<SidebarGroup> = Vec::new();
        for project in &self.projects {
            let sessions: Vec<usize> = self
                .sessions
                .iter()
                .enumerate()
                .filter(|(_, session)| {
                    session.project_id.as_deref() == Some(project.id.as_str()) && visible(session)
                })
                .map(|(index, _)| index)
                .collect();
            if sessions.is_empty() {
                continue;
            }
            groups.push(SidebarGroup {
                key: project.id.clone(),
                name: project.name.clone(),
                root: project.root.clone(),
                sessions,
                is_project: true,
            });
        }
        let known: HashSet<&str> = self
            .projects
            .iter()
            .map(|project| project.id.as_str())
            .collect();
        let mut loose: Vec<(String, Vec<usize>)> = Vec::new();
        for (index, session) in self.sessions.iter().enumerate() {
            if !visible(session) {
                continue;
            }
            if let Some(id) = session.project_id.as_deref() {
                if known.contains(id) {
                    continue;
                }
            }
            let key = group_key(session);
            match loose.iter_mut().find(|(existing, _)| existing == &key) {
                Some((_, list)) => list.push(index),
                None => loose.push((key.clone(), vec![index])),
            }
        }
        for (key, sessions) in loose {
            groups.push(SidebarGroup {
                name: project_name(&key),
                root: key.clone(),
                key,
                sessions,
                is_project: false,
            });
        }
        groups.sort_by_key(|group| {
            std::cmp::Reverse(
                group
                    .sessions
                    .first()
                    .map(|index| self.sessions[*index].updated_at)
                    .unwrap_or(0),
            )
        });
        groups
    }

    fn draw_latest_pill(&mut self, ctx: &egui::Context) {
        if !self.current.as_ref().is_some_and(|view| !view.follow) {
            return;
        }
        egui::Area::new(egui::Id::new("eix-latest"))
            .anchor(Align2::CENTER_BOTTOM, Vec2::new(0.0, -104.0))
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                Frame::new()
                    .fill(self.theme.raised)
                    .stroke(Stroke::new(1.0_f32, self.theme.border_strong))
                    .corner_radius(10)
                    .shadow(Shadow {
                        offset: [0, 4],
                        blur: 14,
                        spread: 0,
                        color: self.theme.shadow,
                    })
                    .inner_margin(Margin::symmetric(6, 2))
                    .show(ui, |ui| {
                        if ui
                            .add(
                                Button::new(
                                    RichText::new("↓  Jump to latest")
                                        .size(11.0)
                                        .color(self.theme.text),
                                )
                                .frame(false),
                            )
                            .clicked()
                        {
                            if let Some(view) = self.current.as_mut() {
                                view.follow = true;
                                view.scroll_bottom = true;
                            }
                        }
                    });
            });
    }

    fn draw_composer(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::bottom("eix-composer")
            .show_separator_line(false)
            .frame(
                Frame::new()
                    .fill(self.theme.bg)
                    .inner_margin(Margin::symmetric(16, 8)),
            )
            .show(ctx, |ui| {
                let total = ui.available_width();
                // Match the transcript column so the composer aligns edge to edge.
                let width = (total - 72.0).clamp(360.0, 1280.0);
                let gutter = ((total - width) / 2.0).max(0.0);
                ui.horizontal_top(|ui| {
                    ui.add_space(gutter);
                    ui.vertical(|ui| {
                        ui.set_width(width);
                        self.draw_pending_actions(ui);
                        if let Some(retry) =
                            self.current.as_ref().and_then(|view| view.retry.clone())
                        {
                            Frame::new()
                                .fill(self.theme.warning.gamma_multiply(0.10))
                                .stroke(Stroke::new(
                                    1.0_f32,
                                    self.theme.warning.gamma_multiply(0.35),
                                ))
                                .corner_radius(9)
                                .inner_margin(Margin::symmetric(12, 6))
                                .show(ui, |ui| {
                                    ui.horizontal(|ui| {
                                        ui.spinner();
                                        ui.label(
                                            RichText::new(retry)
                                                .size(11.5)
                                                .color(self.theme.warning),
                                        );
                                    });
                                });
                            ui.add_space(6.0);
                        }
                        self.draw_slash_menu(ui);
                        self.draw_input(ui, ctx);
                    });
                    ui.add_space(gutter);
                });
            });
    }

    fn draw_terminal(&mut self, ctx: &egui::Context) {
        if !self.terminal.visible {
            return;
        }
        egui::TopBottomPanel::bottom("eix-terminal")
            .show_separator_line(false)
            .resizable(true)
            .default_height(220.0)
            .height_range(120.0..=560.0)
            .frame(
                Frame::new()
                    .fill(self.theme.panel)
                    .inner_margin(Margin::symmetric(12, 7)),
            )
            .show(ctx, |ui| {
                let rect = ui.max_rect();
                ui.painter().hline(
                    rect.x_range(),
                    rect.top() - 4.0,
                    Stroke::new(1.0_f32, self.theme.border),
                );
                let mut quick: Option<&str> = None;
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("TERMINAL")
                            .size(10.0)
                            .strong()
                            .color(self.theme.muted),
                    );
                    ui.label(
                        RichText::new(short_cwd(&self.terminal.cwd))
                            .size(10.5)
                            .monospace()
                            .color(self.theme.dim),
                    );
                    if self.terminal.running {
                        ui.spinner();
                        ui.label(
                            RichText::new("running")
                                .size(10.5)
                                .color(self.theme.warning),
                        );
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui
                            .add(
                                Button::new(
                                    RichText::new("×").size(12.0).color(self.theme.dim),
                                )
                                .frame(false),
                            )
                            .on_hover_text("Close terminal (Ctrl+`)")
                            .clicked()
                        {
                            self.terminal.visible = false;
                        }
                        if ui
                            .add(
                                Button::new(
                                    RichText::new("clear").size(10.5).color(self.theme.dim),
                                )
                                .frame(false),
                            )
                            .clicked()
                        {
                            self.terminal.clear();
                        }
                        if self.terminal.running
                            && ui
                                .add(
                                    Button::new(
                                        RichText::new("stop")
                                            .size(10.5)
                                            .color(self.theme.danger),
                                    )
                                    .frame(false),
                                )
                                .clicked()
                        {
                            self.terminal.stop();
                        }
                        ui.menu_button(
                            RichText::new("quick").size(10.5).color(self.theme.dim),
                            |ui| {
                                for command in [
                                    "git status --short",
                                    "git diff",
                                    "git log --oneline -12",
                                    "cargo test",
                                    "cargo check",
                                ] {
                                    if ui.button(command).clicked() {
                                        quick = Some(command);
                                        ui.close_menu();
                                    }
                                }
                            },
                        );
                    });
                });
                ui.add_space(2.0);
                let input_height = 30.0;
                let output_height = (ui.available_height() - input_height - 8.0).max(40.0);
                ScrollArea::vertical()
                    .id_salt("eix-terminal-output")
                    .stick_to_bottom(true)
                    .auto_shrink([false, false])
                    .max_height(output_height)
                    .show(ui, |ui| {
                        if self.terminal.lines.is_empty() {
                            ui.label(
                                RichText::new(
                                    "Run build, test or git commands here. Ctrl+` toggles the panel.",
                                )
                                .size(11.0)
                                .color(self.theme.dim),
                            );
                        }
                        for line in &self.terminal.lines {
                            let color = match line.kind {
                                crate::terminal::Kind::Command => self.theme.accent,
                                crate::terminal::Kind::Stdout => self.theme.text,
                                crate::terminal::Kind::Stderr => self.theme.danger,
                                crate::terminal::Kind::Exit => self.theme.dim,
                            };
                            ui.add(
                                Label::new(
                                    RichText::new(&line.text)
                                        .size(11.5)
                                        .monospace()
                                        .color(color),
                                )
                                .wrap(),
                            );
                        }
                    });
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("$")
                            .size(12.0)
                            .monospace()
                            .color(self.theme.accent),
                    );
                    let response = ui.add(
                        TextEdit::singleline(&mut self.terminal.input)
                            .id(egui::Id::new("eix-terminal-input"))
                            .hint_text("command")
                            .font(TextStyle::Monospace)
                            .desired_width(ui.available_width() - 54.0),
                    );
                    // Only the terminal input may submit a command with Enter.
                    // Consuming Enter globally ran a stale command whenever the
                    // panel was open but nothing had focus.
                    let enter = (response.has_focus() || response.lost_focus())
                        && ui.input_mut(|input| {
                            input.consume_key(Modifiers::NONE, Key::Enter)
                        });
                    if enter && !self.terminal.running {
                        self.terminal.run();
                        response.request_focus();
                    } else if response.has_focus() {
                        let up = ui.input_mut(|input| {
                            input.consume_key(Modifiers::NONE, Key::ArrowUp)
                        });
                        let down = ui.input_mut(|input| {
                            input.consume_key(Modifiers::NONE, Key::ArrowDown)
                        });
                        if up {
                            self.terminal.history_prev();
                        }
                        if down {
                            self.terminal.history_next();
                        }
                    }
                    if ui
                        .add(
                            Button::new(
                                RichText::new(if self.terminal.running {
                                    "running…"
                                } else {
                                    "run"
                                })
                                .size(11.0)
                                .color(self.theme.accent_text),
                            )
                            .fill(self.theme.accent)
                            .corner_radius(6),
                        )
                        .clicked()
                        && !self.terminal.running
                    {
                        self.terminal.run();
                    }
                });
                if let Some(command) = quick {
                    self.terminal.input = command.to_string();
                    self.terminal.run();
                }
            });
    }

    fn draw_slash_menu(&mut self, ui: &mut Ui) {
        let Some(query) = self.composer.strip_prefix('/') else {
            return;
        };
        if query.contains(char::is_whitespace) {
            return;
        }
        let matches = commands::filtered(query);
        if matches.is_empty() {
            return;
        }
        let rows = matches.len().min(SLASH_ROWS);
        let selected = self.palette_selected.min(rows.saturating_sub(1));
        Frame::new()
            .fill(self.theme.card)
            .stroke(Stroke::new(1.0_f32, self.theme.border))
            .corner_radius(11)
            .shadow(Shadow {
                offset: [0, 5],
                blur: 18,
                spread: 0,
                color: self.theme.shadow,
            })
            .inner_margin(Margin::symmetric(8, 6))
            .show(ui, |ui| {
                for (index, command) in matches.iter().enumerate().take(rows) {
                    let active = index == selected;
                    let label = LayoutJob::simple(
                        format!("/{}    {}", command.slash, command.hint),
                        FontId::proportional(12.5),
                        if active {
                            self.theme.accent
                        } else {
                            self.theme.muted
                        },
                        f32::INFINITY,
                    );
                    if ui
                        .add(
                            Button::new(label)
                                .frame(false)
                                .corner_radius(7)
                                .fill(if active {
                                    self.theme.accent_soft
                                } else {
                                    Color32::TRANSPARENT
                                })
                                .min_size(Vec2::new(ui.available_width(), 26.0)),
                        )
                        .clicked()
                    {
                        self.accept_slash(matches[index]);
                    }
                }
            });
        ui.add_space(6.0);
    }

    fn accept_slash(&mut self, command: &commands::CommandDef) {
        if command.needs_arg {
            self.composer = format!("/{} ", command.slash);
            self.focus_composer = true;
        } else {
            self.run_command(command.id, "");
            self.composer.clear();
        }
    }

    fn draw_input(&mut self, ui: &mut Ui, ctx: &egui::Context) {
        let overlay_open = self.overlay.is_some();
        let menu_open = !overlay_open
            && self
                .composer
                .strip_prefix('/')
                .is_some_and(|query| !query.contains(char::is_whitespace));
        let active_matches = if menu_open {
            commands::filtered(self.composer.strip_prefix('/').unwrap_or_default())
        } else {
            Vec::new()
        };
        if !overlay_open && !active_matches.is_empty() {
            // Only the drawn rows are reachable: wrapping past the visible
            // window used to run commands the user could not see.
            let rows = active_matches.len().min(SLASH_ROWS);
            self.palette_selected = self.palette_selected.min(rows.saturating_sub(1));
            let up = ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::ArrowUp));
            let down = ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::ArrowDown));
            if up {
                self.palette_selected = self.palette_selected.checked_sub(1).unwrap_or(rows - 1);
            }
            if down {
                self.palette_selected = (self.palette_selected + 1) % rows;
            }
            let pick = ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Tab));
            if pick {
                let command = active_matches[self.palette_selected];
                self.accept_slash(command);
                return;
            }
        }

        let ime = ctx.input(|input| {
            input
                .events
                .iter()
                .any(|event| matches!(event, egui::Event::Ime(_)))
        });
        let focused = ctx.memory(|memory| memory.has_focus(Self::composer_id()));
        if !overlay_open
            && focused
            && ctx.input(|input| input.modifiers.ctrl && input.key_pressed(Key::V))
            && self.paste_clipboard_image()
        {
            ctx.input_mut(|input| {
                input.consume_key(Modifiers::CTRL, Key::V);
            });
        }
        // Shift+Enter always means "newline", including while the slash menu
        // is open; otherwise it would run the highlighted command.
        let shift = ctx.input(|input| input.modifiers.shift);
        let enter = !shift
            && !ime
            && focused
            && !active_matches.is_empty()
            && ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Enter));
        if enter {
            let command = active_matches[self.palette_selected];
            self.accept_slash(command);
            return;
        }
        // `consume_key` with `Modifiers::NONE` also matches Shift+Enter, so
        // leave the key for the text editor to insert the newline.
        let enter = !overlay_open
            && !ime
            && !enter
            && !shift
            && focused
            && ctx.input_mut(|input| {
                input.consume_key(Modifiers::NONE, Key::Enter)
                    || input.consume_key(Modifiers::CTRL, Key::Enter)
            });
        if enter && focused {
            self.submit(self.composer.clone());
            return;
        }
        let newline =
            !overlay_open && ctx.input_mut(|input| input.consume_key(Modifiers::CTRL, Key::J));
        if newline {
            self.composer.push('\n');
        }
        if !overlay_open && self.composer.is_empty() && focused {
            let up = ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::ArrowUp));
            let down = ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::ArrowDown));
            if up {
                self.history_prev();
            }
            if down {
                self.history_next();
            }
        }

        if !self.attachments.is_empty() {
            ui.horizontal_wrapped(|ui| {
                let mut remove = None;
                for (index, path) in self.attachments.iter().enumerate() {
                    let short = std::path::Path::new(path)
                        .file_name()
                        .map(|name| name.to_string_lossy().to_string())
                        .unwrap_or_else(|| path.clone());
                    Frame::new()
                        .fill(self.theme.raised)
                        .corner_radius(7)
                        .inner_margin(Margin::symmetric(8, 3))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                if let Some(loaded) =
                                    crate::images::file(ui.ctx(), std::path::Path::new(path))
                                {
                                    let size = crate::images::fit(loaded.size, 64.0, 48.0);
                                    ui.add(
                                        egui::Image::new((loaded.id, size))
                                            .corner_radius(egui::CornerRadius::same(5)),
                                    );
                                }
                                ui.label(
                                    RichText::new(format!("🖼 {short}"))
                                        .size(11.0)
                                        .color(self.theme.muted),
                                );
                                if ui
                                    .add(
                                        Button::new(
                                            RichText::new("×").size(11.0).color(self.theme.dim),
                                        )
                                        .frame(false),
                                    )
                                    .clicked()
                                {
                                    remove = Some(index);
                                }
                            });
                        });
                }
                if let Some(index) = remove {
                    self.remove_attachment(index);
                }
            });
            ui.add_space(4.0);
        }

        let border = if focused {
            self.theme.accent.gamma_multiply(0.34)
        } else {
            self.theme.border
        };
        // No halo: a slightly stronger border is enough to show focus.
        let shadow = Shadow {
            offset: [0, 1],
            blur: 6,
            spread: 0,
            color: self.theme.shadow,
        };
        Frame::new()
            .fill(self.theme.card)
            .stroke(Stroke::new(1.0_f32, border))
            .corner_radius(14)
            .shadow(shadow)
            .inner_margin(Margin::symmetric(16, 12))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                let rows = self.composer.lines().count().clamp(1, 8);
                let response = ui.add(
                    TextEdit::multiline(&mut self.composer)
                        .id(Self::composer_id())
                        .hint_text(RichText::new("Message eix…").color(self.theme.dim))
                        .desired_rows(rows)
                        .desired_width(f32::INFINITY)
                        .lock_focus(true)
                        .frame(false)
                        .interactive(!overlay_open)
                        .font(TextStyle::Body),
                );
                if self.focus_composer {
                    response.request_focus();
                    self.focus_composer = false;
                }
                if response.changed() {
                    if let Some(id) = self.current_id().map(str::to_string) {
                        self.draft_dirty = Some((id, std::time::Instant::now()));
                    }
                }

                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    let running = self.current.as_ref().is_some_and(|view| view.is_running());
                    // One quiet footer: state and actions on the trailing edge.
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if running {
                            if ui
                                .add(
                                    Button::new(
                                        RichText::new("■  Stop")
                                            .size(12.5)
                                            .color(self.theme.danger),
                                    )
                                    .fill(self.theme.danger.gamma_multiply(0.10))
                                    .corner_radius(8),
                                )
                                .on_hover_text("Abort the running turn (Ctrl+.)")
                                .clicked()
                            {
                                self.abort();
                            }
                        } else {
                            let enabled =
                                !self.composer.trim().is_empty() || !self.attachments.is_empty();
                            let send = ui.add_enabled(
                                enabled,
                                Button::new(
                                    RichText::new("↑  Send")
                                        .size(12.5)
                                        .color(self.theme.accent_text),
                                )
                                .fill(self.theme.accent)
                                .corner_radius(8),
                            );
                            if send.clicked() {
                                self.submit(self.composer.clone());
                            }
                        }
                    });
                });
            });

        self.accept_dropped_files(ctx);
    }

    fn accept_dropped_files(&mut self, ctx: &egui::Context) {
        let dropped: Vec<String> = ctx.input(|input| {
            input
                .raw
                .dropped_files
                .iter()
                .filter_map(|file| file.path.as_ref())
                .map(|path| path.display().to_string())
                .collect()
        });
        if !dropped.is_empty() {
            self.attachments.extend(dropped);
        }
    }

    fn history_prev(&mut self) {
        if self.history.is_empty() {
            return;
        }
        let index = self
            .history_index
            .map(|index| index.saturating_sub(1))
            .unwrap_or(self.history.len() - 1);
        self.history_index = Some(index);
        self.composer = self.history[index].clone();
    }

    fn history_next(&mut self) {
        let Some(index) = self.history_index else {
            return;
        };
        if index + 1 >= self.history.len() {
            self.history_index = None;
            self.composer.clear();
        } else {
            self.history_index = Some(index + 1);
            self.composer = self.history[index + 1].clone();
        }
    }

    fn draw_pending_actions(&mut self, ui: &mut Ui) {
        let mut commands: Vec<Command> = Vec::new();
        let mut clear_approval = false;
        let mut clear_input = false;
        let Some(view) = self.current.as_mut() else {
            return;
        };
        if let Some(card) = view.approval.as_mut() {
            Frame::new()
                .fill(self.theme.card)
                .stroke(Stroke::new(
                    1.0_f32,
                    self.theme.warning.gamma_multiply(0.55),
                ))
                .corner_radius(12)
                .shadow(Shadow {
                    offset: [0, 4],
                    blur: 16,
                    spread: 0,
                    color: self.theme.shadow,
                })
                .inner_margin(Margin::symmetric(14, 10))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("APPROVAL")
                                .size(10.5)
                                .strong()
                                .color(self.theme.warning),
                        );
                        ui.label(
                            RichText::new(&card.tool)
                                .monospace()
                                .size(12.0)
                                .color(self.theme.text),
                        );
                        if !card.risk.is_empty() {
                            risk_chip(ui, &self.theme, &card.risk);
                        }
                        if card.metadata_only {
                            ui.label(
                                RichText::new("details unavailable; reload the thread")
                                    .size(10.5)
                                    .color(self.theme.dim),
                            );
                        }
                    });
                    Frame::new()
                        .fill(self.theme.code_bg)
                        .corner_radius(8)
                        .inner_margin(Margin::symmetric(10, 7))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.add(
                                Label::new(
                                    RichText::new(&card.summary)
                                        .monospace()
                                        .size(12.0)
                                        .color(self.theme.text),
                                )
                                .wrap()
                                .selectable(true),
                            );
                        });
                    if !card.reasons.is_empty() {
                        ui.label(
                            RichText::new(card.reasons.join(" · "))
                                .size(10.5)
                                .color(self.theme.muted),
                        );
                    }
                    let mut provenance = Vec::new();
                    if let Some(rule) = card.rule.as_deref() {
                        provenance.push(format!("rule {rule}"));
                    }
                    if !card.sandbox.is_empty() {
                        provenance.push(format!("sandbox {}", card.sandbox));
                    }
                    if !provenance.is_empty() {
                        ui.label(
                            RichText::new(provenance.join(" · "))
                                .size(10.5)
                                .color(self.theme.dim),
                        );
                    }
                    if !card.hunks.is_empty() {
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new("Apply hunks")
                                .size(10.5)
                                .strong()
                                .color(self.theme.muted),
                        );
                        for (index, hunk) in card.hunks.iter().enumerate() {
                            let label = match hunk.path.as_deref() {
                                Some(path) if !path.is_empty() => {
                                    format!("{path} · {}", hunk.header)
                                }
                                _ => hunk.header.clone(),
                            };
                            ui.checkbox(&mut card.selected[index], RichText::new(label).size(11.5));
                        }
                    }
                    if card.diff.is_some() && !card.metadata_only {
                        let open = self
                            .expanded
                            .contains(&format!("approval-diff:{}", card.approval_id));
                        if ui
                            .add(
                                Button::new(
                                    RichText::new(if open { "hide diff" } else { "show diff" })
                                        .size(10.5)
                                        .color(self.theme.dim),
                                )
                                .frame(false),
                            )
                            .clicked()
                        {
                            let key = format!("approval-diff:{}", card.approval_id);
                            if open {
                                self.expanded.remove(&key);
                            } else {
                                self.expanded.insert(key);
                            }
                        }
                        if open {
                            if let Some(diff) = card.diff.as_deref() {
                                ScrollArea::both()
                                    .id_salt(("approval-diff", card.approval_id.as_str()))
                                    .max_height(180.0)
                                    .show(ui, |ui| {
                                        draw_diff(ui, diff, &self.theme);
                                    });
                            }
                        }
                    }
                    ui.add_space(2.0);
                    ui.horizontal(|ui| {
                        let hunks = card.selected_hunks();
                        let no_hunks = !card.hunks.is_empty()
                            && card.selected.iter().all(|selected| !selected);
                        if no_hunks {
                            ui.label(
                                RichText::new("select at least one hunk")
                                    .size(10.5)
                                    .color(self.theme.warning),
                            );
                        }
                        if ui
                            .add_enabled(
                                !no_hunks,
                                Button::new(
                                    RichText::new("Allow once")
                                        .size(12.0)
                                        .color(self.theme.accent_text),
                                )
                                .fill(self.theme.accent)
                                .corner_radius(8),
                            )
                            .clicked()
                        {
                            commands.push(Command::Approval {
                                session_id: view.session.id.clone(),
                                approval_id: card.approval_id.clone(),
                                decision: eix_core::ApprovalDecision::Approve,
                                reason: None,
                                hunks: hunks.clone(),
                                scope: eix_core::ApprovalScope::Once,
                            });
                            clear_approval = true;
                        }
                        if ui
                            .add_enabled(
                                !no_hunks,
                                Button::new(RichText::new("Always").size(12.0)).corner_radius(8),
                            )
                            .on_hover_text("remember this tool for this thread")
                            .clicked()
                        {
                            commands.push(Command::Approval {
                                session_id: view.session.id.clone(),
                                approval_id: card.approval_id.clone(),
                                decision: eix_core::ApprovalDecision::Always,
                                reason: None,
                                hunks: hunks.clone(),
                                scope: eix_core::ApprovalScope::Session,
                            });
                            clear_approval = true;
                        }
                        ui.add(
                            TextEdit::singleline(&mut card.reason)
                                .hint_text("deny reason (optional)")
                                .desired_width(220.0)
                                .font(TextStyle::Small),
                        );
                        if ui
                            .add(
                                Button::new(
                                    RichText::new("Deny").size(12.0).color(self.theme.danger),
                                )
                                .fill(self.theme.danger.gamma_multiply(0.08))
                                .corner_radius(8),
                            )
                            .clicked()
                        {
                            commands.push(Command::Approval {
                                session_id: view.session.id.clone(),
                                approval_id: card.approval_id.clone(),
                                decision: eix_core::ApprovalDecision::Deny,
                                reason: Some(card.reason.trim().to_string())
                                    .filter(|reason| !reason.is_empty()),
                                hunks: None,
                                scope: eix_core::ApprovalScope::Once,
                            });
                            clear_approval = true;
                        }
                        if card.hunks.is_empty() {
                            ui.label(
                                RichText::new("whole change")
                                    .size(10.5)
                                    .color(self.theme.dim),
                            );
                        }
                    });
                });
            ui.add_space(6.0);
        }

        if let Some(card) = view.input.as_mut() {
            Frame::new()
                .fill(self.theme.card)
                .stroke(Stroke::new(1.0_f32, self.theme.accent.gamma_multiply(0.55)))
                .corner_radius(12)
                .shadow(Shadow {
                    offset: [0, 4],
                    blur: 16,
                    spread: 0,
                    color: self.theme.shadow,
                })
                .inner_margin(Margin::symmetric(14, 10))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(
                        RichText::new("QUESTION")
                            .size(10.5)
                            .strong()
                            .color(self.theme.accent),
                    );
                    ScrollArea::vertical()
                        .id_salt(("question-card", card.input_id.as_str()))
                        .max_height(260.0)
                        .show(ui, |ui| {
                            for (index, question) in card.questions.iter().enumerate() {
                                ui.label(
                                    RichText::new(&question.header)
                                        .strong()
                                        .color(self.theme.text),
                                );
                                ui.label(
                                    RichText::new(&question.question)
                                        .size(11.5)
                                        .color(self.theme.muted),
                                );
                                for (option_index, option) in question.options.iter().enumerate() {
                                    let recommended = option_index == 0;
                                    let label = if recommended {
                                        format!("{}  · recommended", option.label)
                                    } else {
                                        option.label.clone()
                                    };
                                    let selected = card.selected[index] == Some(option_index)
                                        && !card.use_other[index];
                                    if ui.selectable_label(selected, label).clicked() {
                                        card.selected[index] = Some(option_index);
                                        card.use_other[index] = false;
                                    }
                                    if let Some(description) = option.description.as_deref() {
                                        ui.label(
                                            RichText::new(description)
                                                .size(10.5)
                                                .color(self.theme.dim),
                                        );
                                    }
                                }
                                ui.checkbox(
                                    &mut card.use_other[index],
                                    RichText::new("Other…").small(),
                                );
                                if card.use_other[index] {
                                    ui.add(
                                        TextEdit::singleline(&mut card.other[index])
                                            .hint_text("type an answer")
                                            .desired_width(f32::INFINITY),
                                    );
                                }
                                if index + 1 < card.questions.len() {
                                    ui.separator();
                                }
                            }
                        });
                    ui.horizontal(|ui| {
                        let ready = card.ready();
                        if ui
                            .add_enabled(
                                ready,
                                Button::new(
                                    RichText::new("Answer")
                                        .size(12.0)
                                        .color(self.theme.accent_text),
                                )
                                .fill(self.theme.accent)
                                .corner_radius(8),
                            )
                            .clicked()
                        {
                            commands.push(Command::Answer {
                                session_id: view.session.id.clone(),
                                input_id: card.input_id.clone(),
                                answers: card.answers(),
                                option_index: card.selected.first().copied().flatten(),
                            });
                            clear_input = true;
                        }
                        ui.label(
                            RichText::new("Answer every question to continue")
                                .size(10.5)
                                .color(self.theme.dim),
                        );
                    });
                });
            ui.add_space(6.0);
        }

        if clear_approval {
            view.approval = None;
        }
        if clear_input {
            view.input = None;
        }
        for command in commands {
            self.backend.send(command);
        }
    }

    fn draw_transcript_panel(&mut self, ctx: &egui::Context) {
        egui::CentralPanel::default()
            .frame(Frame::new().fill(self.theme.bg))
            .show(ctx, |ui| {
                if self.connection == Connection::Failed || self.connection == Connection::Closed {
                    self.draw_connection_error(ui);
                    return;
                }
                if self.current.is_none() {
                    self.draw_welcome(ui);
                    return;
                }
                if self.search_open {
                    self.draw_search_bar(ui);
                }
                self.draw_transcript(ui);
            });
    }

    fn draw_search_bar(&mut self, ui: &mut Ui) {
        let mut close = false;
        Frame::new()
            .fill(self.theme.card)
            .stroke(Stroke::new(1.0_f32, self.theme.border))
            .corner_radius(10)
            .inner_margin(Margin::symmetric(12, 5))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    let response = ui.add(
                        TextEdit::singleline(&mut self.search)
                            .hint_text("Search the transcript…")
                            .desired_width(f32::INFINITY)
                            .frame(false),
                    );
                    if self.overlay_focus && self.overlay.is_none() {
                        response.request_focus();
                        self.overlay_focus = false;
                    }
                    if ui
                        .add(
                            Button::new(RichText::new("×").size(12.0).color(self.theme.dim))
                                .frame(false),
                        )
                        .clicked()
                    {
                        close = true;
                    }
                });
            });
        ui.add_space(6.0);
        if close {
            self.search_open = false;
            self.search.clear();
        }
    }

    fn draw_connection_error(&mut self, ui: &mut Ui) {
        ui.vertical_centered(|ui| {
            ui.add_space(90.0);
            ui.label(
                RichText::new("eixd is not reachable")
                    .size(19.0)
                    .strong()
                    .color(self.theme.danger),
            );
            ui.add_space(4.0);
            if let Some(error) = self.error.as_deref() {
                ui.label(RichText::new(error).size(12.0).color(self.theme.muted));
            }
            ui.add_space(10.0);
            if ui
                .add(
                    Button::new(
                        RichText::new("Reconnect")
                            .size(13.0)
                            .color(self.theme.accent_text),
                    )
                    .fill(self.theme.accent),
                )
                .clicked()
            {
                self.reconnect();
            }
        });
    }

    fn draw_welcome(&mut self, ui: &mut Ui) {
        let recent: Vec<(String, String, usize)> = self
            .sidebar_groups()
            .into_iter()
            .take(4)
            .map(|group| (group.name, group.root, group.sessions.len()))
            .collect();
        let mut open_root: Option<String> = None;
        ui.vertical_centered(|ui| {
            ui.add_space(84.0);
            // A wordmark, not a card: the welcome screen is already quiet.
            ui.label(
                RichText::new("eix")
                    .size(24.0)
                    .strong()
                    .color(self.theme.accent),
            );
            ui.add_space(18.0);
            ui.label(
                RichText::new("What should we build?")
                    .size(19.0)
                    .strong()
                    .color(self.theme.text),
            );
            ui.add_space(5.0);
            ui.label(
                RichText::new("Start a thread in a project, or pick one up below")
                    .size(12.0)
                    .color(self.theme.muted),
            );
            ui.add_space(20.0);
            ui.horizontal(|ui| {
                // The horizontal ui spans the full width, so reserve the
                // leftover on the left to centre the button pair.
                let row = 152.0 + ui.spacing().item_spacing.x + 174.0;
                ui.add_space(((ui.available_width() - row) / 2.0).max(0.0));
                if ui
                    .add(
                        Button::new(
                            RichText::new("+  New thread")
                                .size(13.0)
                                .color(self.theme.accent_text),
                        )
                        .fill(self.theme.accent)
                        .corner_radius(9)
                        .min_size(Vec2::new(152.0, 38.0)),
                    )
                    .clicked()
                {
                    self.open_new_thread();
                }
                if ui
                    .add(
                        Button::new(
                            RichText::new("⊞  Open folder…")
                                .size(12.5)
                                .color(self.theme.muted),
                        )
                        .fill(self.theme.card)
                        .stroke(Stroke::new(1.0_f32, self.theme.border))
                        .corner_radius(9)
                        .min_size(Vec2::new(174.0, 38.0)),
                    )
                    .clicked()
                {
                    self.open_project_picker();
                }
            });

            if !recent.is_empty() {
                ui.add_space(34.0);
                ui.label(
                    RichText::new("RECENT PROJECTS")
                        .size(9.5)
                        .strong()
                        .color(self.theme.dim),
                );
                ui.add_space(7.0);
                for (name, root, count) in &recent {
                    if project_card(ui, &self.theme, name, root, *count).clicked() {
                        open_root = Some(root.clone());
                    }
                    ui.add_space(4.0);
                }
            }

            ui.add_space(24.0);
            ui.label(
                RichText::new("F1 for shortcuts")
                    .size(10.5)
                    .color(self.theme.dim),
            );
        });
        if let Some(root) = open_root {
            self.open_new_session_in(root, false);
        }
    }

    fn draw_overlays(&mut self, ctx: &egui::Context) {
        match self.overlay.take() {
            None => (),
            Some(Overlay::Palette(mut state)) => {
                let mut chosen = None;
                let mut keep = true;
                egui::Window::new("Commands")
                    .id(egui::Id::new("eix-palette"))
                    .anchor(Align2::CENTER_CENTER, Vec2::new(0.0, -60.0))
                    .min_width(580.0)
                    .max_height(470.0)
                    .collapsible(false)
                    .resizable(false)
                    .show(ctx, |ui| {
                        let response = ui.add(
                            TextEdit::singleline(&mut state.query)
                                .hint_text("Type a command…")
                                .desired_width(f32::INFINITY),
                        );
                        if self.overlay_focus {
                            response.request_focus();
                            self.overlay_focus = false;
                        }
                        let matches = commands::filtered(&state.query);
                        state.selected = state.selected.min(matches.len().saturating_sub(1));
                        let up =
                            ui.input_mut(|input| input.consume_key(Modifiers::NONE, Key::ArrowUp));
                        let down = ui
                            .input_mut(|input| input.consume_key(Modifiers::NONE, Key::ArrowDown));
                        if up {
                            state.selected = state
                                .selected
                                .checked_sub(1)
                                .unwrap_or(matches.len().saturating_sub(1));
                        }
                        if down && !matches.is_empty() {
                            state.selected = (state.selected + 1) % matches.len();
                        }
                        let enter =
                            ui.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Enter));
                        ui.add_space(4.0);
                        ScrollArea::vertical()
                            .id_salt("eix-palette-list")
                            .max_height(370.0)
                            .show(ui, |ui| {
                                for (index, command) in matches.iter().enumerate() {
                                    let active = index == state.selected;
                                    let mut job = LayoutJob::default();
                                    job.wrap.max_width = 520.0;
                                    job.append(
                                        command.label,
                                        0.0,
                                        egui::TextFormat {
                                            font_id: FontId::proportional(13.5),
                                            color: self.theme.text,
                                            ..Default::default()
                                        },
                                    );
                                    job.append(
                                        &format!("\n{}", command.hint),
                                        0.0,
                                        egui::TextFormat {
                                            font_id: FontId::proportional(11.5),
                                            color: self.theme.muted,
                                            ..Default::default()
                                        },
                                    );
                                    if ui
                                        .add(
                                            Button::new(job)
                                                .frame(false)
                                                .corner_radius(8)
                                                .fill(if active {
                                                    self.theme.accent_soft
                                                } else {
                                                    Color32::TRANSPARENT
                                                })
                                                .min_size(Vec2::new(ui.available_width(), 40.0)),
                                        )
                                        .clicked()
                                    {
                                        chosen = Some(command.id);
                                    }
                                }
                            });
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            kbd(ui, &self.theme, "↑ ↓", "navigate");
                            kbd(ui, &self.theme, "Enter", "run");
                            kbd(ui, &self.theme, "Esc", "close");
                        });
                        if enter && !matches.is_empty() {
                            chosen = Some(matches[state.selected].id);
                        }
                        if ui.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Escape)) {
                            keep = false;
                        }
                    });
                if let Some(id) = chosen {
                    keep = false;
                    self.run_command(id, "");
                }
                if keep {
                    self.overlay = Some(Overlay::Palette(state));
                }
            }
            Some(Overlay::Models(mut state)) => {
                let mut chosen: Option<Option<String>> = None;
                let mut keep = true;
                egui::Window::new("Models")
                    .id(egui::Id::new("eix-models"))
                    .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
                    .min_width(640.0)
                    .max_height(540.0)
                    .collapsible(false)
                    .resizable(false)
                    .show(ctx, |ui| {
                        let response = ui.add(
                            TextEdit::singleline(&mut state.query)
                                .hint_text("Filter models…")
                                .desired_width(f32::INFINITY),
                        );
                        if self.overlay_focus {
                            response.request_focus();
                            self.overlay_focus = false;
                        }
                        ui.horizontal(|ui| {
                            if ui.button("Refresh catalog").clicked() {
                                self.backend.send(Command::ListModels { refresh: true });
                                self.set_notice("refreshing model catalog…");
                            }
                            if state.stale {
                                ui.label(
                                    RichText::new("cached · refreshing")
                                        .small()
                                        .color(self.theme.warning),
                                );
                            }
                            if !state.default_model.is_empty() {
                                ui.label(
                                    RichText::new(format!(
                                        "daemon default: {}",
                                        state.default_model
                                    ))
                                    .small()
                                    .color(self.theme.dim),
                                );
                            }
                        });
                        if !state.warnings.is_empty() {
                            for warning in &state.warnings {
                                ui.label(RichText::new(warning).small().color(self.theme.warning));
                            }
                        }
                        ui.add_space(4.0);
                        let filter = state.query.trim().to_ascii_lowercase();
                        let models: Vec<_> = state
                            .models
                            .iter()
                            .filter(|model| {
                                filter.is_empty()
                                    || model.id.to_ascii_lowercase().contains(&filter)
                                    || model.provider.to_ascii_lowercase().contains(&filter)
                                    || model.name.to_ascii_lowercase().contains(&filter)
                            })
                            .collect();
                        state.selected = state.selected.min(models.len().saturating_sub(1));
                        let up =
                            ui.input_mut(|input| input.consume_key(Modifiers::NONE, Key::ArrowUp));
                        let down = ui
                            .input_mut(|input| input.consume_key(Modifiers::NONE, Key::ArrowDown));
                        if up {
                            state.selected = state
                                .selected
                                .checked_sub(1)
                                .unwrap_or(models.len().saturating_sub(1));
                        }
                        if down && !models.is_empty() {
                            state.selected = (state.selected + 1) % models.len();
                        }
                        let enter =
                            ui.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Enter));
                        ScrollArea::vertical()
                            .id_salt("eix-model-list")
                            .max_height(400.0)
                            .show(ui, |ui| {
                                if ui
                                    .add(
                                        Button::new(
                                            RichText::new("Use daemon default")
                                                .color(self.theme.muted),
                                        )
                                        .frame(false)
                                        .min_size(Vec2::new(ui.available_width(), 28.0)),
                                    )
                                    .clicked()
                                {
                                    chosen = Some(None);
                                }
                                for (index, model) in models.iter().enumerate() {
                                    let active = index == state.selected;
                                    let current = self.current.as_ref().is_some_and(|view| {
                                        view.session.model.as_deref() == Some(model.id.as_str())
                                    });
                                    let mut job = LayoutJob::default();
                                    job.wrap.max_width = 590.0;
                                    job.append(
                                        &format!(
                                            "{}{}",
                                            if current { "✓ " } else { "" },
                                            model.display_id()
                                        ),
                                        0.0,
                                        egui::TextFormat {
                                            font_id: FontId::monospace(12.5),
                                            color: if current {
                                                self.theme.accent
                                            } else {
                                                self.theme.text
                                            },
                                            ..Default::default()
                                        },
                                    );
                                    let mut meta = format!("{} · {}", model.provider, model.name);
                                    if let Some(tokens) = model.context_tokens {
                                        meta.push_str(&format!(" · {}", compact_tokens(tokens)));
                                    }
                                    if let Some(cost) = model.input_cost {
                                        meta.push_str(&format!(" · ${cost:.2}/M in"));
                                    }
                                    job.append(
                                        &format!("\n{meta}"),
                                        0.0,
                                        egui::TextFormat {
                                            font_id: FontId::proportional(11.5),
                                            color: self.theme.muted,
                                            ..Default::default()
                                        },
                                    );
                                    if ui
                                        .add(
                                            Button::new(job)
                                                .frame(false)
                                                .corner_radius(8)
                                                .fill(if active {
                                                    self.theme.accent_soft
                                                } else {
                                                    Color32::TRANSPARENT
                                                })
                                                .min_size(Vec2::new(ui.available_width(), 40.0)),
                                        )
                                        .clicked()
                                    {
                                        chosen = Some(Some(model.id.clone()));
                                    }
                                }
                            });
                        if enter && !models.is_empty() {
                            chosen = Some(Some(models[state.selected].id.clone()));
                        }
                        if ui.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Escape)) {
                            keep = false;
                        }
                    });
                if let Some(model) = chosen {
                    keep = false;
                    if let Some(view) = self.current.as_ref() {
                        self.backend.send(Command::SetModel {
                            session_id: view.session.id.clone(),
                            model: model.clone(),
                        });
                        self.set_notice(match model {
                            Some(model) => format!("model → {model}"),
                            None => "model → daemon default".into(),
                        });
                    }
                }
                if keep {
                    self.overlay = Some(Overlay::Models(state));
                }
            }
            Some(Overlay::Image(state)) => {
                let mut keep = true;
                egui::Window::new("Image")
                    .id(egui::Id::new("eix-image-view"))
                    .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
                    .collapsible(false)
                    .resizable(false)
                    .show(ctx, |ui| {
                        let available = ui.ctx().screen_rect().size() * 0.82;
                        let size = crate::images::fit(state.size, available.x, available.y);
                        ui.add(egui::Image::new((state.id, size)));
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(format!(
                                    "{} × {}",
                                    state.size.x.round() as u32,
                                    state.size.y.round() as u32
                                ))
                                .size(10.0)
                                .color(self.theme.dim),
                            );
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if ui.button("Close").clicked() {
                                    keep = false;
                                }
                            });
                        });
                        if ui.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Escape)) {
                            keep = false;
                        }
                    });
                if keep {
                    self.overlay = Some(Overlay::Image(state));
                }
            }
            Some(Overlay::Help) => {
                let mut keep = true;
                egui::Window::new("Help")
                    .id(egui::Id::new("eix-help"))
                    .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
                    .min_width(660.0)
                    .max_height(580.0)
                    .collapsible(false)
                    .resizable(false)
                    .show(ctx, |ui| {
                        ScrollArea::vertical()
                            .id_salt("eix-help-scroll")
                            .max_height(520.0)
                            .show(ui, |ui| {
                                help_section(
                                    ui,
                                    &self.theme,
                                    "Global keys",
                                    &[
                                        ("Ctrl+P", "command palette"),
                                        ("F1", "this help"),
                                        ("Ctrl+N", "new thread"),
                                        ("Ctrl+B", "toggle thread sidebar"),
                                        ("Ctrl+/", "model picker"),
                                        ("Ctrl+F", "search the transcript"),
                                        ("Ctrl+I", "thread details"),
                                        ("Ctrl+`", "terminal panel"),
                                        ("Ctrl+,", "settings"),
                                        ("Ctrl+1…9", "switch thread"),
                                        ("Ctrl+.", "abort the running turn"),
                                        ("Esc", "close overlay / leave the composer"),
                                    ],
                                );
                                help_section(
                                    ui,
                                    &self.theme,
                                    "Composer",
                                    &[
                                        ("Enter", "send"),
                                        ("Shift+Enter", "newline"),
                                        ("Ctrl+J", "newline"),
                                        ("↑ / ↓", "previous prompt when empty"),
                                        ("/", "command menu"),
                                        ("drag & drop", "attach images"),
                                        ("Ctrl+V", "attach an image from the clipboard"),
                                    ],
                                );
                                help_section(
                                    ui,
                                    &self.theme,
                                    "Thread actions",
                                    &[
                                        ("details", "workspace, worktree, todos and origin"),
                                        ("diff", "uncommitted changes in the workspace"),
                                        ("undo / redo", "roll turns and files back and forward"),
                                        ("fork", "copy the conversation into a new thread"),
                                        ("export", "portable JSON, saved under the data dir"),
                                        ("worktree", "create or remove a git worktree"),
                                        ("terminal", "run build, test and git commands"),
                                        ("settings", "theme, text size and defaults"),
                                    ],
                                );
                                help_section(
                                    ui,
                                    &self.theme,
                                    "Cards",
                                    &[
                                        ("Allow once", "run the tool with selected hunks"),
                                        ("Always", "remember the tool for this thread"),
                                        ("Deny", "reject; an optional reason is sent"),
                                        ("Answer", "answer every model question"),
                                    ],
                                );
                            });
                        ui.separator();
                        ui.label(
                            RichText::new("Same daemon, same threads, same events as the TUI.")
                                .small()
                                .color(self.theme.dim),
                        );
                        if ui.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Escape)) {
                            keep = false;
                        }
                    });
                if keep {
                    self.overlay = Some(Overlay::Help);
                }
            }
            Some(Overlay::Context) => {
                let mut keep = true;
                egui::Window::new("Context")
                    .id(egui::Id::new("eix-context"))
                    .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
                    .min_width(580.0)
                    .max_height(500.0)
                    .collapsible(false)
                    .resizable(false)
                    .show(ctx, |ui| {
                        if let Some(context) =
                            self.current.as_ref().and_then(|view| view.context.as_ref())
                        {
                            context_panel(ui, &self.theme, context);
                        } else {
                            ui.spinner();
                            ui.label(
                                RichText::new("loading ledger…")
                                    .small()
                                    .color(self.theme.muted),
                            );
                        }
                        ui.separator();
                        ui.horizontal(|ui| {
                            if ui.button("Compact now").clicked() {
                                if let Some(view) = self.current.as_ref() {
                                    self.backend
                                        .send(Command::CompactContext(view.session.id.clone()));
                                    self.set_notice("compacting context…");
                                }
                                keep = false;
                            }
                            if ui.button("Clear context").clicked() {
                                if let Some(view) = self.current.as_ref() {
                                    self.backend
                                        .send(Command::ClearContext(view.session.id.clone()));
                                    self.set_notice("context cleared for the next request");
                                }
                                keep = false;
                            }
                        });
                        if ui.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Escape)) {
                            keep = false;
                        }
                    });
                if keep {
                    self.overlay = Some(Overlay::Context);
                }
            }
            Some(Overlay::Details) => {
                let mut keep = true;
                egui::Window::new("Thread details")
                    .id(egui::Id::new("eix-details"))
                    .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
                    .min_width(620.0)
                    .max_height(540.0)
                    .collapsible(false)
                    .resizable(false)
                    .show(ctx, |ui| {
                        ScrollArea::vertical()
                            .id_salt("eix-details-scroll")
                            .max_height(430.0)
                            .show(ui, |ui| {
                                self.details_body(ui);
                            });
                        ui.add_space(4.0);
                        ui.separator();
                        ui.horizontal(|ui| {
                            if ui.button("Workspace diff").clicked() {
                                keep = false;
                                self.run_command("diff", "");
                            }
                            if ui.button("Export").clicked() {
                                keep = false;
                                self.run_command("export", "");
                            }
                            if ui.button("Close").clicked()
                                || ui.input_mut(|input| {
                                    input.consume_key(Modifiers::NONE, Key::Escape)
                                })
                            {
                                keep = false;
                            }
                        });
                    });
                if keep {
                    self.overlay = Some(Overlay::Details);
                }
            }
            Some(Overlay::Diff(mut state)) => {
                let mut keep = true;
                let mut reload = false;
                egui::Window::new("Workspace diff")
                    .id(egui::Id::new("eix-diff"))
                    .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
                    .min_width(780.0)
                    .max_height(660.0)
                    .collapsible(false)
                    .resizable(true)
                    .show(ctx, |ui| {
                        ui.horizontal(|ui| {
                            if ui.selectable_label(!state.staged, "working tree").clicked() {
                                state.staged = false;
                                reload = true;
                            }
                            if ui.selectable_label(state.staged, "staged").clicked() {
                                state.staged = true;
                                reload = true;
                            }
                            if ui.button("Refresh").clicked() {
                                reload = true;
                            }
                            if let Some(result) = state.result.as_ref() {
                                ui.label(
                                    RichText::new(format!(
                                        "{} file(s){}",
                                        result.files,
                                        if result.truncated {
                                            " · truncated"
                                        } else {
                                            ""
                                        }
                                    ))
                                    .size(11.0)
                                    .color(self.theme.muted),
                                );
                                if ui
                                    .add(
                                        Button::new(
                                            RichText::new("copy").size(11.0).color(self.theme.dim),
                                        )
                                        .frame(false),
                                    )
                                    .clicked()
                                {
                                    ui.ctx().copy_text(result.diff.clone());
                                }
                            }
                        });
                        ui.separator();
                        match state.result.as_ref() {
                            Some(result) if !result.diff.trim().is_empty() => {
                                ScrollArea::both()
                                    .id_salt("eix-diff-scroll")
                                    .max_height(430.0)
                                    .show(ui, |ui| {
                                        draw_diff(ui, &result.diff, &self.theme);
                                        for note in &result.notes {
                                            ui.label(
                                                RichText::new(note)
                                                    .size(10.5)
                                                    .color(self.theme.warning),
                                            );
                                        }
                                    });
                            }
                            Some(_) => {
                                ui.label(
                                    RichText::new("the workspace is clean")
                                        .size(12.5)
                                        .color(self.theme.muted),
                                );
                            }
                            None => {
                                ui.horizontal(|ui| {
                                    ui.spinner();
                                    ui.label(
                                        RichText::new("loading diff…")
                                            .size(12.0)
                                            .color(self.theme.muted),
                                    );
                                });
                            }
                        }
                        if ui.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Escape)) {
                            keep = false;
                        }
                    });
                if reload {
                    if let Some(view) = self.current.as_ref() {
                        self.backend.send(Command::Diff {
                            session_id: view.session.id.clone(),
                            staged: state.staged,
                        });
                        state.result = None;
                    }
                }
                if keep {
                    self.overlay = Some(Overlay::Diff(state));
                }
            }
            Some(Overlay::Export(state)) => {
                let mut keep = true;
                egui::Window::new("Export thread")
                    .id(egui::Id::new("eix-export"))
                    .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
                    .min_width(760.0)
                    .max_height(580.0)
                    .collapsible(false)
                    .resizable(true)
                    .show(ctx, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(format!(
                                    "{} · {} bytes",
                                    state.session_name,
                                    state.json.len()
                                ))
                                .size(11.5)
                                .color(self.theme.muted),
                            );
                            if ui
                                .add(
                                    Button::new(
                                        RichText::new("copy JSON")
                                            .size(11.5)
                                            .color(self.theme.accent),
                                    )
                                    .frame(false),
                                )
                                .clicked()
                            {
                                ui.ctx().copy_text(state.json.clone());
                                self.set_notice("export copied to the clipboard");
                            }
                        });
                        if let Some(saved) = state.saved.as_deref() {
                            ui.label(
                                RichText::new(format!("saved to {saved}"))
                                    .size(10.5)
                                    .color(self.theme.dim),
                            );
                        }
                        ui.separator();
                        ScrollArea::both()
                            .id_salt("eix-export-scroll")
                            .max_height(430.0)
                            .show(ui, |ui| {
                                Frame::new()
                                    .fill(self.theme.code_bg)
                                    .corner_radius(8)
                                    .inner_margin(Margin::same(10))
                                    .show(ui, |ui| {
                                        ui.add(
                                            Label::new(
                                                RichText::new(&state.json)
                                                    .monospace()
                                                    .size(11.0)
                                                    .color(self.theme.text),
                                            )
                                            .selectable(true)
                                            .wrap_mode(egui::TextWrapMode::Extend),
                                        );
                                    });
                            });
                        ui.separator();
                        if ui.button("Close").clicked()
                            || ui.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Escape))
                        {
                            keep = false;
                        }
                    });
                if keep {
                    self.overlay = Some(Overlay::Export(state));
                }
            }
            Some(Overlay::Fork(mut state)) => {
                let mut create = false;
                let mut keep = true;
                egui::Window::new("Fork thread")
                    .id(egui::Id::new("eix-fork"))
                    .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
                    .min_width(520.0)
                    .collapsible(false)
                    .resizable(false)
                    .show(ctx, |ui| {
                        ui.label(
                            RichText::new(
                                "Copy this conversation into a new thread. The workspace is shared unless you ask for a worktree.",
                            )
                            .size(12.0)
                            .color(self.theme.muted),
                        );
                        ui.add_space(6.0);
                        ui.label(RichText::new("Name").small().color(self.theme.muted));
                        let response = ui.add(
                            TextEdit::singleline(&mut state.name)
                                .hint_text("empty = auto-name")
                                .desired_width(f32::INFINITY),
                        );
                        if self.overlay_focus {
                            response.request_focus();
                            self.overlay_focus = false;
                        }
                        ui.checkbox(&mut state.worktree, "create a git worktree for the fork");
                        ui.add_space(8.0);
                        ui.horizontal(|ui| {
                            if ui
                                .add(
                                    Button::new(
                                        RichText::new("Create fork")
                                            .color(self.theme.accent_text),
                                    )
                                    .fill(self.theme.accent),
                                )
                                .clicked()
                            {
                                create = true;
                            }
                            if ui.button("Cancel").clicked() {
                                keep = false;
                            }
                        });
                        let enter =
                            ui.input_mut(|input| input.consume_key(Modifiers::CTRL, Key::Enter));
                        if enter {
                            create = true;
                        }
                        if ui.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Escape)) {
                            keep = false;
                        }
                    });
                if create {
                    if let Some(view) = self.current.as_ref() {
                        let name = state.name.trim();
                        self.backend.send(Command::Fork {
                            session_id: view.session.id.clone(),
                            at_seq: None,
                            name: Some(name.to_string()).filter(|name| !name.is_empty()),
                            worktree: state.worktree,
                        });
                        self.set_notice("forking thread…");
                    }
                } else if keep {
                    self.overlay = Some(Overlay::Fork(state));
                }
            }
            Some(Overlay::Delete(session_id)) => {
                let mut keep = true;
                let mut confirm = false;
                egui::Window::new("Delete thread")
                    .id(egui::Id::new("eix-delete"))
                    .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
                    .min_width(430.0)
                    .collapsible(false)
                    .resizable(false)
                    .show(ctx, |ui| {
                        let name = self
                            .sessions
                            .iter()
                            .find(|session| session.id == session_id)
                            .map(|session| session.name.clone())
                            .unwrap_or_else(|| session_id.clone());
                        ui.label(
                            RichText::new(format!("Delete “{name}”?"))
                                .size(14.0)
                                .color(self.theme.text),
                        );
                        ui.label(
                            RichText::new(
                                "Removes this thread and its event log from the daemon. Files in the workspace are untouched.",
                            )
                            .size(11.5)
                            .color(self.theme.muted),
                        );
                        ui.add_space(8.0);
                        ui.horizontal(|ui| {
                            if ui
                                .add(
                                    Button::new(
                                        RichText::new("Delete")
                                            .color(Color32::WHITE),
                                    )
                                    .fill(self.theme.danger),
                                )
                                .clicked()
                            {
                                confirm = true;
                            }
                            if ui.button("Cancel").clicked() {
                                keep = false;
                            }
                        });
                        if ui.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Escape)) {
                            keep = false;
                        }
                    });
                if confirm {
                    self.backend.send(Command::Delete(session_id.clone()));
                    self.sessions.retain(|session| session.id != session_id);
                    // Drop the deleted thread's draft and attachments too: the
                    // next thread is selected automatically, and a leftover
                    // composer would send them to the wrong one.
                    self.forget_session_draft(&session_id);
                    self.set_notice("thread deleted");
                } else if keep {
                    self.overlay = Some(Overlay::Delete(session_id));
                }
            }
            Some(Overlay::DeleteProject(project_id)) => {
                let mut keep = true;
                let mut confirm = false;
                egui::Window::new("Delete project")
                    .id(egui::Id::new("eix-delete-project"))
                    .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
                    .min_width(460.0)
                    .collapsible(false)
                    .resizable(false)
                    .show(ctx, |ui| {
                        let name = self
                            .projects
                            .iter()
                            .find(|project| project.id == project_id)
                            .map(|project| project.name.clone())
                            .unwrap_or_else(|| project_id.clone());
                        ui.label(
                            RichText::new(format!("Forget project “{name}”?"))
                                .size(14.0)
                                .color(self.theme.text),
                        );
                        ui.add_space(2.0);
                        ui.label(
                            RichText::new(
                                "Only the project grouping and its routing metadata are removed. \
                                 Threads, event logs and every file in the workspace stay; the \
                                 threads simply fall back to their folder.",
                            )
                            .size(11.5)
                            .color(self.theme.muted),
                        );
                        ui.add_space(10.0);
                        ui.horizontal(|ui| {
                            if ui
                                .add(
                                    Button::new(
                                        RichText::new("Forget project").color(Color32::WHITE),
                                    )
                                    .fill(self.theme.danger),
                                )
                                .clicked()
                            {
                                confirm = true;
                            }
                            if ui.button("Cancel").clicked() {
                                keep = false;
                            }
                        });
                        if ui.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Escape)) {
                            keep = false;
                        }
                    });
                if confirm {
                    self.projects.retain(|project| project.id != project_id);
                    self.collapsed_projects.remove(&project_id);
                    self.backend
                        .send(Command::DeleteProject(project_id.clone()));
                    self.set_notice("removing project…");
                } else if keep {
                    self.overlay = Some(Overlay::DeleteProject(project_id));
                }
            }
            Some(Overlay::NewSession(mut state)) => {
                let mut create = false;
                let mut keep = true;
                egui::Window::new("New thread")
                    .id(egui::Id::new("eix-new-session"))
                    .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
                    .min_width(520.0)
                    .collapsible(false)
                    .resizable(false)
                    .show(ctx, |ui| {
                        ui.label(RichText::new("Name").small().color(self.theme.muted));
                        let response = ui.add(
                            TextEdit::singleline(&mut state.name)
                                .hint_text("leave empty to auto-name")
                                .desired_width(f32::INFINITY),
                        );
                        if self.overlay_focus {
                            response.request_focus();
                            self.overlay_focus = false;
                        }
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new("Working directory")
                                .small()
                                .color(self.theme.muted),
                        );
                        ui.add(TextEdit::singleline(&mut state.cwd).desired_width(f32::INFINITY));
                        ui.add_space(4.0);
                        ui.label(RichText::new("Model").small().color(self.theme.muted));
                        ui.add(
                            TextEdit::singleline(&mut state.model)
                                .hint_text("empty = daemon default")
                                .desired_width(f32::INFINITY),
                        );
                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("Mode").small().color(self.theme.muted));
                            egui::ComboBox::from_id_salt("new-session-mode")
                                .selected_text(state.mode.label())
                                .show_ui(ui, |ui| {
                                    for option in [
                                        SessionMode::Chat,
                                        SessionMode::Plan,
                                        SessionMode::Build,
                                        SessionMode::Auto,
                                        SessionMode::Full,
                                    ] {
                                        ui.selectable_value(
                                            &mut state.mode,
                                            option,
                                            option.label(),
                                        );
                                    }
                                });
                            ui.checkbox(&mut state.worktree, "new worktree");
                        });
                        ui.add_space(8.0);
                        ui.horizontal(|ui| {
                            if ui
                                .add(
                                    Button::new(
                                        RichText::new("Create").color(self.theme.accent_text),
                                    )
                                    .fill(self.theme.accent),
                                )
                                .clicked()
                            {
                                create = true;
                            }
                            if ui.button("Cancel").clicked() {
                                keep = false;
                            }
                            ui.label(
                                RichText::new("Worktree requires a git repository")
                                    .small()
                                    .color(self.theme.dim),
                            );
                        });
                        let enter =
                            ui.input_mut(|input| input.consume_key(Modifiers::CTRL, Key::Enter));
                        if enter {
                            create = true;
                        }
                        if ui.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Escape)) {
                            keep = false;
                        }
                    });
                if create {
                    let cwd = std::path::PathBuf::from(state.cwd.trim());
                    if !cwd.is_dir() {
                        self.set_error(format!("not a directory: {}", cwd.display()));
                        self.overlay = Some(Overlay::NewSession(state));
                    } else {
                        self.new_cwd = cwd.clone();
                        self.pending_create = true;
                        self.backend.send(Command::Create {
                            name: Some(state.name.trim().to_string())
                                .filter(|name| !name.is_empty()),
                            cwd,
                            model: Some(state.model.trim().to_string())
                                .filter(|model| !model.is_empty()),
                            worktree: state.worktree,
                            mode: Some(state.mode),
                        });
                        self.set_notice("creating thread…");
                    }
                } else if keep {
                    self.overlay = Some(Overlay::NewSession(state));
                }
            }
            Some(Overlay::OpenProject(mut state)) => {
                let mut keep = true;
                let mut navigate: Option<std::path::PathBuf> = None;
                let mut start_thread = false;
                egui::Window::new("Open project folder")
                    .id(egui::Id::new("eix-open-project"))
                    .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
                    .min_width(560.0)
                    .max_height(540.0)
                    .collapsible(false)
                    .resizable(false)
                    .show(ctx, |ui| {
                        ui.horizontal(|ui| {
                            if ui
                                .add(Button::new(RichText::new("↑").size(13.0)).frame(false))
                                .on_hover_text("Parent folder")
                                .clicked()
                            {
                                if let Some(parent) = state.path.parent() {
                                    navigate = Some(parent.to_path_buf());
                                }
                            }
                            Frame::new()
                                .fill(self.theme.raised)
                                .corner_radius(7)
                                .inner_margin(Margin::symmetric(9, 4))
                                .show(ui, |ui| {
                                    ui.label(
                                        RichText::new(tilde_path(
                                            &state.path.display().to_string(),
                                        ))
                                        .size(11.5)
                                        .color(self.theme.muted),
                                    );
                                });
                        });
                        ui.add_space(6.0);

                        ScrollArea::vertical()
                            .id_salt("eix-project-browser")
                            .auto_shrink([false, false])
                            .max_height(300.0)
                            .show(ui, |ui| {
                                let width = ui.available_width();
                                if state.entries.is_empty() {
                                    ui.add_space(16.0);
                                    ui.vertical_centered(|ui| {
                                        ui.label(
                                            RichText::new("No sub-folders here")
                                                .size(11.5)
                                                .color(self.theme.muted),
                                        );
                                    });
                                    ui.add_space(16.0);
                                }
                                for entry in &state.entries {
                                    let name = entry
                                        .file_name()
                                        .map(|name| name.to_string_lossy().to_string())
                                        .unwrap_or_default();
                                    let hidden = name.starts_with('.');
                                    let (rect, response) = ui.allocate_exact_size(
                                        Vec2::new(width, 28.0),
                                        egui::Sense::click(),
                                    );
                                    if response.hovered() {
                                        ui.painter().rect_filled(
                                            rect,
                                            CornerRadius::same(7),
                                            self.theme.raised.gamma_multiply(0.6),
                                        );
                                    }
                                    let color = if hidden {
                                        self.theme.dim
                                    } else {
                                        self.theme.text
                                    };
                                    ui.painter().text(
                                        egui::pos2(rect.left() + 9.0, rect.center().y),
                                        Align2::LEFT_CENTER,
                                        "▸",
                                        FontId::proportional(9.5),
                                        self.theme.dim,
                                    );
                                    ui.painter().text(
                                        egui::pos2(rect.left() + 26.0, rect.center().y),
                                        Align2::LEFT_CENTER,
                                        &name,
                                        FontId::proportional(12.5),
                                        color,
                                    );
                                    if response.clicked() {
                                        navigate = Some(entry.clone());
                                    }
                                }
                            });
                        if let Some(error) = &state.error {
                            ui.add_space(4.0);
                            ui.label(RichText::new(error).size(11.0).color(self.theme.danger));
                        }
                        ui.add_space(8.0);
                        ui.horizontal(|ui| {
                            if ui
                                .add(
                                    Button::new(
                                        RichText::new("Start thread here")
                                            .color(self.theme.accent_text),
                                    )
                                    .fill(self.theme.accent),
                                )
                                .clicked()
                            {
                                start_thread = true;
                            }
                            if ui.button("Cancel").clicked() {
                                keep = false;
                            }
                            ui.label(
                                RichText::new("Choose a folder, then name the thread")
                                    .small()
                                    .color(self.theme.dim),
                            );
                        });
                        if ui.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Escape)) {
                            keep = false;
                        }
                    });
                if start_thread {
                    self.open_new_session_in(state.path.display().to_string(), false);
                } else if let Some(path) = navigate {
                    // The overlay was taken out of `self` for this match, so
                    // `picker_enter` sees nothing to navigate; update the
                    // state in hand instead.
                    state.path = path;
                    state.refresh();
                    self.overlay = Some(Overlay::OpenProject(state));
                } else if keep {
                    self.overlay = Some(Overlay::OpenProject(state));
                }
            }
            Some(Overlay::WorktreeRemove(mut state)) => {
                let mut remove = false;
                let mut keep = true;
                egui::Window::new("Remove worktree")
                    .id(egui::Id::new("eix-worktree-remove"))
                    .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
                    .min_width(500.0)
                    .collapsible(false)
                    .resizable(false)
                    .show(ctx, |ui| {
                        ui.label(
                            RichText::new(format!("Remove worktree {}?", state.name))
                                .size(14.0)
                                .strong()
                                .color(self.theme.text),
                        );
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new(
                                "The session and its history stay. Uncommitted files in the \
                                 worktree are only discarded when force is enabled.",
                            )
                            .size(11.5)
                            .color(self.theme.muted),
                        );
                        ui.add_space(6.0);
                        ui.checkbox(
                            &mut state.force,
                            "Force removal (discard uncommitted files)",
                        );
                        ui.add_space(8.0);
                        ui.horizontal(|ui| {
                            if ui
                                .add(
                                    Button::new(
                                        RichText::new("Remove").color(self.theme.accent_text),
                                    )
                                    .fill(self.theme.danger),
                                )
                                .clicked()
                            {
                                remove = true;
                            }
                            if ui.button("Cancel").clicked() {
                                keep = false;
                            }
                        });
                        if ui.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Escape)) {
                            keep = false;
                        }
                    });
                if remove {
                    self.backend.send(Command::WorktreeRemove {
                        session_id: state.session_id,
                        force: state.force,
                    });
                    self.set_notice("removing worktree…");
                } else if keep {
                    self.overlay = Some(Overlay::WorktreeRemove(state));
                }
            }
            Some(Overlay::Settings(mut state)) => {
                let mut keep = true;
                let mut dirty = false;
                let mut zoom = state.zoom;
                let mut transcript = state.transcript_scale;
                egui::Window::new("Settings")
                    .id(egui::Id::new("eix-settings"))
                    .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
                    .min_width(620.0)
                    .max_height(620.0)
                    .collapsible(false)
                    .resizable(false)
                    .show(ctx, |ui| {
                        ScrollArea::vertical()
                            .id_salt("eix-settings-scroll")
                            .max_height(540.0)
                            .show(ui, |ui| {
                                settings_heading(ui, &self.theme, "Appearance");
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new("Theme").size(12.0).color(self.theme.muted),
                                    );
                                    for name in ["light", "dark"] {
                                        let active = self.theme.name() == name;
                                        if ui
                                            .selectable_label(
                                                active,
                                                RichText::new(name).size(12.0),
                                            )
                                            .clicked()
                                            && !active
                                        {
                                            if let Some(theme) = Theme::from_name(name) {
                                                self.theme = theme;
                                                dirty = true;
                                            }
                                        }
                                    }
                                });
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new("Text size")
                                            .size(12.0)
                                            .color(self.theme.muted),
                                    );
                                    ui.add(
                                        egui::Slider::new(&mut zoom, 0.8..=1.4)
                                            .step_by(0.05)
                                            .suffix("×"),
                                    );
                                    if ui.button("Reset").clicked() {
                                        zoom = 1.0;
                                    }
                                });
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new("Conversation size")
                                            .size(12.0)
                                            .color(self.theme.muted),
                                    );
                                    ui.add(
                                        egui::Slider::new(&mut transcript, 0.8..=1.8)
                                            .step_by(0.05)
                                            .suffix("×"),
                                    );
                                    if ui.button("Reset").clicked() {
                                        transcript = 1.0;
                                    }
                                    ui.label(
                                        RichText::new("transcript text only")
                                            .size(10.0)
                                            .color(self.theme.dim),
                                    );
                                });
                                if ui
                                    .checkbox(&mut self.sidebar, "Show the thread sidebar")
                                    .changed()
                                {
                                    dirty = true;
                                }
                                if ui
                                    .checkbox(&mut self.show_archived, "Show archived threads")
                                    .changed()
                                {
                                    dirty = true;
                                }
                                if ui
                                    .checkbox(
                                        &mut self.settings.mermaid,
                                        "Render mermaid diagrams (requires `mmdc`)",
                                    )
                                    .changed()
                                {
                                    crate::mermaid::set_enabled(self.settings.mermaid);
                                    dirty = true;
                                }

                                ui.add_space(6.0);
                                settings_heading(ui, &self.theme, "Defaults");
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new("Model for new threads")
                                            .size(12.0)
                                            .color(self.theme.muted),
                                    );
                                    ui.add(
                                        TextEdit::singleline(&mut state.default_model)
                                            .hint_text("daemon default")
                                            .desired_width(300.0),
                                    );
                                    if ui
                                        .add(
                                            Button::new(
                                                RichText::new("use current")
                                                    .size(10.5)
                                                    .color(self.theme.dim),
                                            )
                                            .frame(false),
                                        )
                                        .clicked()
                                    {
                                        if let Some(model) = self
                                            .current
                                            .as_ref()
                                            .and_then(|view| view.session.model.clone())
                                        {
                                            state.default_model = model;
                                        }
                                    }
                                });
                                if let Some(models) = self.model_cache.as_ref() {
                                    let mut pick: Option<String> = None;
                                    ui.horizontal_wrapped(|ui| {
                                        ui.label(
                                            RichText::new("known:")
                                                .size(10.5)
                                                .color(self.theme.dim),
                                        );
                                        for model in models.models.iter().take(10) {
                                            if ui
                                                .add(
                                                    Button::new(
                                                        RichText::new(short_model(&model.id))
                                                            .size(10.0)
                                                            .color(self.theme.muted),
                                                    )
                                                    .frame(false),
                                                )
                                                .clicked()
                                            {
                                                pick = Some(model.id.clone());
                                            }
                                        }
                                    });
                                    if let Some(model) = pick {
                                        state.default_model = model;
                                    }
                                }

                                ui.add_space(6.0);
                                settings_heading(ui, &self.theme, "Data");
                                settings_row(
                                    ui,
                                    &self.theme,
                                    "data dir",
                                    &self.data_dir.display().to_string(),
                                );
                                settings_row(
                                    ui,
                                    &self.theme,
                                    "config",
                                    &self
                                        .config
                                        .as_ref()
                                        .map(|path| path.display().to_string())
                                        .unwrap_or_else(|| "daemon default".into()),
                                );
                                settings_row(ui, &self.theme, "settings file", "desktop.json");

                                ui.add_space(6.0);
                                settings_heading(ui, &self.theme, "Keyboard");
                                for (key, action) in [
                                    ("Ctrl+P", "command palette"),
                                    ("Ctrl+N", "new thread"),
                                    ("Ctrl+B", "thread sidebar"),
                                    ("Ctrl+`", "terminal panel"),
                                    ("Ctrl+,", "settings"),
                                    ("Ctrl+F", "search transcript"),
                                    ("Ctrl+/", "model picker"),
                                    ("Ctrl+.", "abort turn"),
                                    ("Esc", "close overlay"),
                                ] {
                                    ui.horizontal(|ui| {
                                        ui.add_sized(
                                            [120.0, 16.0],
                                            Label::new(
                                                RichText::new(key)
                                                    .size(11.0)
                                                    .monospace()
                                                    .color(self.theme.text),
                                            ),
                                        );
                                        ui.label(
                                            RichText::new(action)
                                                .size(11.0)
                                                .color(self.theme.muted),
                                        );
                                    });
                                }
                            });
                        ui.separator();
                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            if ui
                                .add(
                                    Button::new(
                                        RichText::new("Done").color(self.theme.accent_text),
                                    )
                                    .fill(self.theme.accent),
                                )
                                .clicked()
                            {
                                keep = false;
                            }
                            if ui.button("Reset appearance").clicked() {
                                self.theme = Theme::light();
                                zoom = 1.0;
                                self.sidebar = true;
                                self.show_archived = false;
                                self.settings.mermaid = true;
                                dirty = true;
                            }
                            ui.label(
                                RichText::new("changes are saved to desktop.json")
                                    .size(10.5)
                                    .color(self.theme.dim),
                            );
                        });
                        if ui.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Escape)) {
                            keep = false;
                        }
                    });
                if (zoom - self.zoom).abs() > f32::EPSILON {
                    self.set_zoom(zoom, ctx);
                    state.zoom = zoom;
                    dirty = true;
                }
                if (transcript - self.transcript_scale).abs() > f32::EPSILON {
                    self.transcript_scale = transcript;
                    state.transcript_scale = transcript;
                    if let Some(view) = self.current.as_mut() {
                        // Measured event heights depend on the font size.
                        view.heights.clear();
                    }
                    dirty = true;
                }
                let model = state.default_model.trim().to_string();
                let model = (!model.is_empty()).then_some(model);
                if model != self.settings.default_model {
                    self.settings.default_model = model;
                    dirty = true;
                }
                if dirty {
                    self.persist_settings();
                }
                if keep {
                    self.overlay = Some(Overlay::Settings(state));
                }
            }
            Some(Overlay::TextPrompt(mut state)) => {
                let mut accept = false;
                let mut keep = true;
                egui::Window::new(&state.title)
                    .id(egui::Id::new("eix-text-prompt"))
                    .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
                    .min_width(500.0)
                    .collapsible(false)
                    .resizable(false)
                    .show(ctx, |ui| {
                        let response = ui.add(
                            TextEdit::singleline(&mut state.value).desired_width(f32::INFINITY),
                        );
                        if self.overlay_focus {
                            response.request_focus();
                            self.overlay_focus = false;
                        }
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            if ui
                                .add(
                                    Button::new(RichText::new("OK").color(self.theme.accent_text))
                                        .fill(self.theme.accent),
                                )
                                .clicked()
                            {
                                accept = true;
                            }
                            if ui.button("Cancel").clicked() {
                                keep = false;
                            }
                        });
                        if ui.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Enter)) {
                            accept = true;
                        }
                        if ui.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Escape)) {
                            keep = false;
                        }
                    });
                if accept {
                    keep = false;
                    let value = state.value.trim().to_string();
                    if !value.is_empty() {
                        if let Some(view) = self.current.as_ref() {
                            let command = match state.action {
                                TextAction::Rename => Command::Rename {
                                    session_id: view.session.id.clone(),
                                    name: value,
                                },
                                TextAction::Cwd => Command::SetCwd {
                                    session_id: view.session.id.clone(),
                                    path: value,
                                },
                                TextAction::Worktree => Command::WorktreeCreate {
                                    session_id: view.session.id.clone(),
                                    name: Some(value),
                                },
                            };
                            self.backend.send(command);
                        }
                    }
                }
                if keep {
                    self.overlay = Some(Overlay::TextPrompt(state));
                }
            }
        }
    }

    fn details_body(&mut self, ui: &mut Ui) {
        let Some(view) = self.current.as_ref() else {
            ui.label(RichText::new("no thread open").color(self.theme.muted));
            return;
        };
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(&view.session.name)
                    .size(18.0)
                    .strong()
                    .color(self.theme.text),
            );
            status_pill(ui, &self.theme, view.session.status);
        });
        ui.label(
            RichText::new(view.session.id.clone())
                .monospace()
                .size(11.0)
                .color(self.theme.dim),
        );
        ui.add_space(8.0);
        egui::Grid::new("eix-details-grid")
            .num_columns(2)
            .spacing([18.0, 6.0])
            .show(ui, |ui| {
                detail_row(
                    ui,
                    &self.theme,
                    "workspace",
                    &view.session.cwd.display().to_string(),
                );
                detail_row(ui, &self.theme, "mode", view.session.mode.label());
                detail_row(
                    ui,
                    &self.theme,
                    "interrupt",
                    view.session.interrupt.as_str(),
                );
                detail_row(
                    ui,
                    &self.theme,
                    "model",
                    view.session.model.as_deref().unwrap_or("daemon default"),
                );
                if let Some(plan) = view.session.plan_model.as_deref() {
                    detail_row(ui, &self.theme, "plan model", plan);
                }
                detail_row(
                    ui,
                    &self.theme,
                    "origin",
                    &format!("{:?}", view.session.origin).to_ascii_lowercase(),
                );
                if let Some(parent) = view.session.parent_id.as_deref() {
                    detail_row(ui, &self.theme, "forked from", parent);
                }
                if let Some(worktree) = view.session.worktree.as_deref() {
                    detail_row(ui, &self.theme, "worktree", &worktree.display().to_string());
                }
                detail_row(
                    ui,
                    &self.theme,
                    "events",
                    &format!("{} loaded", view.events.len()),
                );
                if let Some(goal) = view.goal.as_ref() {
                    detail_row(ui, &self.theme, "goal", &goal.text);
                }
            });
        ui.add_space(10.0);
        ui.label(
            RichText::new("TODOS")
                .size(10.5)
                .strong()
                .color(self.theme.muted),
        );
        if view.todos.is_empty() {
            ui.label(
                RichText::new("the model has not created a todo list")
                    .size(11.5)
                    .color(self.theme.dim),
            );
        } else {
            for todo in &view.todos {
                let (icon, color) = todo_style(&self.theme, &todo.status);
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new(icon).size(12.0).color(color));
                    ui.label(
                        RichText::new(&todo.content)
                            .size(12.5)
                            .color(self.theme.text),
                    );
                    ui.label(RichText::new(&todo.status).size(10.0).color(self.theme.dim));
                });
            }
        }
    }

    fn draw_toast(&mut self, ctx: &egui::Context) {
        let Some((message, at)) = self.notice.clone() else {
            return;
        };
        if at.elapsed() > Duration::from_secs(5) {
            self.notice = None;
            return;
        }
        egui::Area::new(egui::Id::new("eix-toast"))
            .anchor(Align2::RIGHT_BOTTOM, Vec2::new(-18.0, -38.0))
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                Frame::new()
                    .fill(self.theme.card)
                    .stroke(Stroke::new(1.0_f32, self.theme.border))
                    .corner_radius(10)
                    .shadow(Shadow {
                        offset: [0, 6],
                        blur: 20,
                        spread: 0,
                        color: self.theme.shadow,
                    })
                    .inner_margin(Margin::symmetric(12, 8))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(message).size(11.5).color(self.theme.text));
                            if ui
                                .add(
                                    Button::new(
                                        RichText::new("×").size(11.0).color(self.theme.dim),
                                    )
                                    .frame(false),
                                )
                                .clicked()
                            {
                                self.notice = None;
                            }
                        });
                    });
            });
        ctx.request_repaint_after(Duration::from_millis(250));
    }
}

struct SidebarGroup {
    key: String,
    name: String,
    root: String,
    sessions: Vec<usize>,
    /// True only for rows backed by a daemon project; loose cwd groups have no
    /// project row to delete.
    is_project: bool,
}

fn sidebar_matches(session: &eix_core::Session, filter: &str) -> bool {
    if filter.is_empty() {
        return true;
    }
    session.name.to_ascii_lowercase().contains(filter)
        || session
            .cwd
            .display()
            .to_string()
            .to_ascii_lowercase()
            .contains(filter)
        || session
            .model
            .as_deref()
            .unwrap_or_default()
            .to_ascii_lowercase()
            .contains(filter)
}

fn thread_row(
    ui: &mut Ui,
    theme: &Theme,
    session: &eix_core::Session,
    selected: bool,
) -> egui::Response {
    let width = ui.available_width();
    let height = 30.0;
    let (rect, response) = ui.allocate_exact_size(Vec2::new(width, height), egui::Sense::click());
    let painter = ui.painter();
    if selected {
        painter.rect_filled(rect, CornerRadius::same(7), theme.raised);
    } else {
        // Ease the hover tint in instead of popping a hard block.
        let hover = ui.ctx().animate_bool(response.id, response.hovered());
        if hover > 0.0 {
            painter.rect_filled(
                rect,
                CornerRadius::same(7),
                theme.raised.gamma_multiply(0.55 * hover),
            );
        }
    }
    let center_y = rect.center().y;
    let mut title_x = rect.left() + 10.0;
    if session.status != SessionStatus::Idle {
        painter.circle_filled(
            egui::pos2(title_x + 2.0, center_y),
            3.0,
            status_color(theme, session.status),
        );
        title_x += 11.0;
    }
    if session.worktree.is_some() {
        painter.text(
            egui::pos2(title_x, center_y),
            Align2::LEFT_CENTER,
            "🌿",
            FontId::proportional(10.0),
            theme.dim,
        );
        title_x += 11.0;
    }

    let time = relative_time(session.updated_at);
    let time_galley = painter.layout_no_wrap(time, FontId::proportional(9.5), theme.dim);
    let time_width = time_galley.size().x;
    painter.galley(
        egui::pos2(
            rect.right() - 8.0 - time_width,
            center_y - time_galley.size().y / 2.0,
        ),
        time_galley,
        theme.dim,
    );

    let color = if session.archived {
        theme.dim
    } else if selected {
        theme.text
    } else {
        theme.muted
    };
    let max_width = (rect.right() - 8.0 - time_width - 8.0 - title_x).max(24.0);
    let mut job = LayoutJob::simple(
        session.name.clone(),
        FontId::proportional(12.5),
        color,
        max_width,
    );
    job.wrap.max_rows = 1;
    job.wrap.break_anywhere = true;
    job.wrap.overflow_character = Some('…');
    let galley = painter.layout_job(job);
    painter.galley(
        egui::pos2(title_x, center_y - galley.size().y / 2.0),
        galley,
        color,
    );
    response
}

fn relative_time(ms: i64) -> String {
    let seconds = ((eix_core::now_ms() - ms).max(0) / 1000) as u64;
    match seconds {
        0..=59 => "now".to_string(),
        60..=3599 => format!("{}m", seconds / 60),
        3600..=86399 => format!("{}h", seconds / 3600),
        86400..=604_799 => format!("{}d", seconds / 86400),
        _ => format!("{}w", seconds / 604_800),
    }
}

fn tilde_path(path: &str) -> String {
    let Some(home) = std::env::var_os("HOME") else {
        return path.to_string();
    };
    let home = std::path::PathBuf::from(home);
    match std::path::Path::new(path).strip_prefix(&home) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".to_string(),
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => path.to_string(),
    }
}

fn project_card(
    ui: &mut Ui,
    theme: &Theme,
    name: &str,
    root: &str,
    count: usize,
) -> egui::Response {
    let width = ui.available_width().min(420.0);
    let (rect, response) = ui.allocate_exact_size(Vec2::new(width, 46.0), egui::Sense::click());
    let hover = ui.ctx().animate_bool(response.id, response.hovered());
    let painter = ui.painter();
    painter.rect(
        rect,
        CornerRadius::same(10),
        theme.raised.gamma_multiply(0.55 + 0.45 * hover),
        Stroke::new(1.0_f32, theme.border),
        StrokeKind::Inside,
    );
    painter.text(
        egui::pos2(rect.left() + 13.0, rect.top() + 15.0),
        Align2::LEFT_CENTER,
        name,
        FontId::proportional(12.5),
        theme.text,
    );
    painter.text(
        egui::pos2(rect.left() + 13.0, rect.top() + 32.0),
        Align2::LEFT_CENTER,
        tilde_path(root),
        FontId::proportional(9.5),
        theme.dim,
    );
    painter.text(
        egui::pos2(rect.right() - 13.0, rect.center().y),
        Align2::RIGHT_CENTER,
        format!("{count}"),
        FontId::proportional(10.0),
        theme.dim,
    );
    response
}

fn kbd(ui: &mut Ui, theme: &Theme, keys: &str, action: &str) {
    Frame::new()
        .fill(theme.raised)
        .stroke(Stroke::new(1.0_f32, theme.border))
        .corner_radius(4)
        .inner_margin(Margin::symmetric(4, 1))
        .show(ui, |ui| {
            ui.label(RichText::new(keys).size(9.0).monospace().color(theme.muted));
        });
    ui.label(RichText::new(action).size(10.0).color(theme.dim));
    ui.add_space(2.0);
}

fn icon_button(ui: &mut Ui, theme: &Theme, icon: &str, hint: &str) -> egui::Response {
    ui.add(
        Button::new(RichText::new(icon).size(15.0).color(theme.muted))
            .frame(false)
            .corner_radius(8),
    )
    .on_hover_text(hint)
}

fn status_color(theme: &Theme, status: SessionStatus) -> Color32 {
    match status {
        SessionStatus::Idle => theme.dim,
        SessionStatus::Running => theme.accent,
        SessionStatus::AwaitingApproval | SessionStatus::AwaitingInput => theme.warning,
        SessionStatus::Error => theme.danger,
        SessionStatus::Paused => theme.muted,
    }
}

fn status_pill(ui: &mut Ui, theme: &Theme, status: SessionStatus) -> egui::Response {
    let color = status_color(theme, status);
    Frame::new()
        .fill(color.gamma_multiply(0.12))
        .corner_radius(9)
        .inner_margin(Margin::symmetric(7, 1))
        .show(ui, |ui| {
            ui.label(
                RichText::new(format!("{} {}", status.symbol(), status.as_str()))
                    .size(10.0)
                    .color(color),
            );
        })
        .response
}

fn status_note(view: &View) -> Option<String> {
    if let Some(retry) = &view.retry {
        return Some(retry.clone());
    }
    if !view.status_note.is_empty() {
        return Some(view.status_note.clone());
    }
    None
}

fn connection_label(connection: Connection) -> &'static str {
    match connection {
        Connection::Connecting => "connecting…",
        Connection::Ready => "ready",
        Connection::Failed => "connection failed",
        Connection::Closed => "disconnected",
    }
}

fn project_name(cwd: &str) -> String {
    let trimmed = cwd.trim_end_matches('/');
    std::path::Path::new(trimmed)
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| {
            if cwd.is_empty() {
                "workspace".to_string()
            } else {
                cwd.to_string()
            }
        })
}

fn group_key(session: &eix_core::Session) -> String {
    if let Some(worktree) = session.worktree.as_ref() {
        if worktree
            .parent()
            .and_then(|parent| parent.file_name())
            .is_some_and(|name| name == ".worktrees")
        {
            if let Some(root) = worktree.parent().and_then(|parent| parent.parent()) {
                return root.display().to_string();
            }
        }
    }
    session.cwd.display().to_string()
}

fn worktree_name(session: &eix_core::Session) -> String {
    session
        .worktree
        .as_ref()
        .and_then(|path| path.file_name())
        .map(|name| name.to_string_lossy().to_string())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| session.name.clone())
}

fn todo_style(theme: &Theme, status: &str) -> (&'static str, Color32) {
    match status {
        "completed" => ("☑", theme.success),
        "in_progress" => ("◐", theme.accent),
        "cancelled" => ("×", theme.dim),
        _ => ("☐", theme.muted),
    }
}

fn todo_card(ui: &mut Ui, theme: &Theme, todos: &[eix_core::TodoItem]) {
    let done = todos
        .iter()
        .filter(|todo| todo.status == "completed")
        .count();
    Frame::new()
        .fill(theme.card)
        .stroke(Stroke::new(1.0_f32, theme.border))
        .corner_radius(10)
        .inner_margin(Margin::symmetric(10, 8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("TODOS")
                        .size(10.0)
                        .strong()
                        .color(theme.muted),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(
                        RichText::new(format!("{done}/{}", todos.len()))
                            .size(10.0)
                            .color(theme.dim),
                    );
                });
            });
            let fraction = done as f32 / todos.len() as f32;
            ui.add(
                egui::ProgressBar::new(fraction)
                    .desired_width(ui.available_width())
                    .fill(theme.accent),
            );
            for todo in todos.iter().take(4) {
                let (icon, color) = todo_style(theme, &todo.status);
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new(icon).size(11.0).color(color));
                    ui.add(
                        Label::new(RichText::new(&todo.content).size(11.0).color(
                            if todo.status == "completed" {
                                theme.dim
                            } else {
                                theme.text
                            },
                        ))
                        .wrap(),
                    );
                });
            }
            if todos.len() > 4 {
                ui.label(
                    RichText::new(format!("+{} more", todos.len() - 4))
                        .size(10.0)
                        .color(theme.dim),
                );
            }
        });
}

fn context_chip(ui: &mut Ui, theme: &Theme, ledger: Option<(usize, usize)>) {
    let Some((used, budget)) = ledger else {
        return;
    };
    let fraction = if budget == 0 {
        0.0
    } else {
        (used as f32 / budget as f32).clamp(0.0, 1.0)
    };
    let color = if fraction > 0.9 {
        theme.danger
    } else if fraction > 0.75 {
        theme.warning
    } else {
        theme.muted
    };
    ui.label(
        RichText::new(format!(
            "{} / {}",
            compact_tokens(used),
            compact_tokens(budget)
        ))
        .size(10.5)
        .color(color),
    )
    .on_hover_text(format!("context: {fraction:.0}% of the budget"));
}

fn risk_chip(ui: &mut Ui, theme: &Theme, risk: &str) {
    let color = match risk.to_ascii_lowercase().as_str() {
        "critical" | "high" => theme.danger,
        "medium" => theme.warning,
        _ => theme.muted,
    };
    Frame::new()
        .fill(color.gamma_multiply(0.12))
        .corner_radius(8)
        .inner_margin(Margin::symmetric(6, 1))
        .show(ui, |ui| {
            ui.label(
                RichText::new(risk.to_ascii_uppercase())
                    .size(9.5)
                    .color(color),
            );
        });
}

pub fn draw_diff(ui: &mut Ui, diff: &str, theme: &Theme) {
    Frame::new()
        .fill(theme.code_bg)
        .stroke(Stroke::new(1.0_f32, theme.border))
        .corner_radius(8)
        .inner_margin(Margin::same(10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            for line in diff.lines() {
                let color = if line.starts_with("+++") || line.starts_with("---") {
                    theme.muted
                } else if line.starts_with('+') {
                    theme.success
                } else if line.starts_with('-') {
                    theme.danger
                } else if line.starts_with("@@") {
                    theme.accent
                } else {
                    theme.text
                };
                ui.add(
                    Label::new(RichText::new(line).monospace().size(11.5).color(color))
                        .selectable(true)
                        .wrap_mode(egui::TextWrapMode::Extend),
                );
            }
        });
}

fn detail_row(ui: &mut Ui, theme: &Theme, label: &str, value: &str) {
    ui.label(RichText::new(label).size(11.5).color(theme.muted));
    ui.add(
        Label::new(
            RichText::new(value)
                .monospace()
                .size(11.5)
                .color(theme.text),
        )
        .wrap()
        .selectable(true),
    );
    ui.end_row();
}

fn context_panel(ui: &mut Ui, theme: &Theme, context: &ContextLedgerResult) {
    ui.horizontal(|ui| {
        ui.label(
            RichText::new(format!(
                "{} / {} tokens",
                context.total_tokens, context.budget_tokens
            ))
            .size(15.0)
            .color(theme.text),
        );
        if context.untrimmed_tokens > context.total_tokens {
            ui.label(
                RichText::new(format!(
                    "untrimmed {}",
                    compact_tokens(context.untrimmed_tokens)
                ))
                .small()
                .color(theme.warning),
            );
        }
        if context.trimmed > 0 {
            ui.label(
                RichText::new(format!("{} trimmed", context.trimmed))
                    .small()
                    .color(theme.muted),
            );
        }
    });
    let fraction = if context.budget_tokens == 0 {
        0.0
    } else {
        (context.total_tokens as f32 / context.budget_tokens as f32).clamp(0.0, 1.0)
    };
    ui.add(
        egui::ProgressBar::new(fraction)
            .desired_width(440.0)
            .fill(if fraction > 0.85 {
                theme.warning
            } else {
                theme.accent
            }),
    );
    if context.cache.prompt_tokens > 0 {
        let ratio =
            context.cache.cache_read_tokens as f64 / context.cache.prompt_tokens.max(1) as f64;
        ui.label(
            RichText::new(format!(
                "cache read {:.0}% · {} steps",
                ratio * 100.0,
                context.cache.steps
            ))
            .small()
            .color(theme.muted),
        );
    }
    ui.add_space(4.0);
    egui::Grid::new("eix-context-sectors")
        .num_columns(4)
        .striped(true)
        .show(ui, |ui| {
            ui.label(RichText::new("sector").small().color(theme.muted));
            ui.label(RichText::new("tokens").small().color(theme.muted));
            ui.label(RichText::new("budget").small().color(theme.muted));
            ui.label(RichText::new("entries").small().color(theme.muted));
            ui.end_row();
            for sector in &context.sectors {
                ui.label(RichText::new(sector.sector.as_str()).small());
                ui.label(RichText::new(compact_tokens(sector.tokens)).small().color(
                    if sector.tokens > sector.budget_tokens {
                        theme.warning
                    } else {
                        theme.text
                    },
                ));
                ui.label(
                    RichText::new(compact_tokens(sector.budget_tokens))
                        .small()
                        .color(theme.muted),
                );
                ui.label(
                    RichText::new(format!(
                        "{}{}",
                        sector.entries,
                        if sector.dropped > 0 {
                            format!(" ({} dropped)", sector.dropped)
                        } else {
                            String::new()
                        }
                    ))
                    .small()
                    .color(theme.muted),
                );
                ui.end_row();
            }
        });
}

fn settings_heading(ui: &mut Ui, theme: &Theme, title: &str) {
    ui.label(
        RichText::new(title.to_ascii_uppercase())
            .size(10.0)
            .strong()
            .color(theme.accent),
    );
    ui.add_space(2.0);
}

fn settings_row(ui: &mut Ui, theme: &Theme, label: &str, value: &str) {
    ui.horizontal(|ui| {
        ui.add_sized(
            [120.0, 16.0],
            Label::new(RichText::new(label).size(11.0).color(theme.dim)),
        );
        ui.add(
            Label::new(
                RichText::new(value)
                    .size(11.0)
                    .monospace()
                    .color(theme.muted),
            )
            .wrap(),
        );
    });
}

fn help_section(ui: &mut Ui, theme: &Theme, title: &str, rows: &[(&str, &str)]) {
    ui.label(RichText::new(title).strong().color(theme.accent));
    egui::Grid::new(("eix-help", title))
        .num_columns(2)
        .spacing([16.0, 2.0])
        .show(ui, |ui| {
            for (key, description) in rows {
                ui.label(RichText::new(*key).monospace().small().color(theme.text));
                ui.label(RichText::new(*description).small().color(theme.muted));
                ui.end_row();
            }
        });
    ui.add_space(8.0);
}

pub fn compact_tokens(tokens: usize) -> String {
    if tokens >= 1_000_000 {
        format!("{:.1}M", tokens as f64 / 1_000_000.0)
    } else if tokens >= 1_000 {
        format!("{:.0}k", tokens as f64 / 1_000.0)
    } else {
        tokens.to_string()
    }
}

pub fn short_model(model: &str) -> String {
    let name = model.rsplit('/').next().unwrap_or(model);
    if name.chars().count() > 26 {
        let short: String = name.chars().take(25).collect();
        format!("{short}…")
    } else {
        name.to_string()
    }
}

pub fn short_cwd(cwd: &std::path::Path) -> String {
    let text = cwd.display().to_string();
    if let Some(home) = std::env::var_os("HOME") {
        let home = home.to_string_lossy();
        if let Some(rest) = text.strip_prefix(home.as_ref()) {
            return format!("~{}", rest);
        }
    }
    if text.chars().count() > 30 {
        let tail: String = text
            .chars()
            .rev()
            .take(29)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        format!("…{tail}")
    } else {
        text
    }
}
