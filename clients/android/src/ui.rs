//! egui front end for the Android build.
//!
//! Presentation and request lifecycle live here; the blocking transport lives
//! in [`crate::remote`] and the state rules in [`state`]. One worker thread owns the
//! [`RemoteClient`], so the render thread never blocks on I/O.

pub mod layout;
pub mod preferences;
pub mod profiles;
pub mod state;
pub mod theme;

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::Duration;
use std::time::Instant;

use eframe::egui;

use crate::math::Block;
use crate::media::{Key, Loader, Prepared};
use crate::remote::{Message, RemoteClient, Session};
use layout::{Area, Insets, Mode};
use state::{AppState, Connection, MessageRow, SessionRow};

/// Safe-area insets in points, published by the integration when Android
/// reports them. `to_bits` keeps four `f32`s in four atomics without a lock.
static INSETS: [AtomicU32; 4] = [
    AtomicU32::new(0),
    AtomicU32::new(0),
    AtomicU32::new(0),
    AtomicU32::new(0),
];

/// Called from the Android side once per inset change.
pub fn set_safe_insets(insets: Insets) {
    INSETS[0].store(insets.left.to_bits(), Ordering::Relaxed);
    INSETS[1].store(insets.top.to_bits(), Ordering::Relaxed);
    INSETS[2].store(insets.right.to_bits(), Ordering::Relaxed);
    INSETS[3].store(insets.bottom.to_bits(), Ordering::Relaxed);
}

/// Stable widget ids so a test can measure the rect a field actually received.
const ADDRESS_FIELD: &str = "eix-address";
const TOKEN_FIELD: &str = "eix-token";
const SEARCH_FIELD: &str = "eix-search";
const COMPOSER_FIELD: &str = "eix-composer";

/// Last address connected to, for a window that is recreated in this process
/// (rotation, backgrounding). Memory only: this crate has no JNI handle on the
/// app's private directory, so it cannot be written to settings. Only the
/// address is kept — never the credential, which is scoped to one endpoint.
static LAST_ENDPOINT: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

fn remember_endpoint(endpoint: &str) {
    if let Ok(mut slot) = LAST_ENDPOINT.lock() {
        *slot = Some(endpoint.to_string());
    }
}

/// The address a recreated window should start with.
fn remembered_endpoint() -> Option<String> {
    LAST_ENDPOINT.lock().ok().and_then(|slot| slot.clone())
}

/// Which address a new window shows: the last one this process connected to,
/// otherwise nothing.
///
/// There is deliberately no fallback address. A handheld reachable only over a
/// cable is not the model any more: the host list is where a computer is named,
/// and filling in a guess would invite a token to be typed against the wrong one.
fn initial_endpoint(remembered: Option<String>) -> String {
    remembered.unwrap_or_default()
}

/// Where a system CJK font may live, with the face index to use.
///
/// Android always ships Noto Sans CJK as a collection, where face 0 is the
/// Japanese glyph set, 1 Korean, **2 Simplified Chinese**, 3 Traditional
/// Chinese, 4 Hong Kong. Loading face 2 gives the mainland forms a Chinese
/// transcript should use. The second entry is the same package on a Linux
/// development host, so a test exercises the identical code path.
const CJK_FONTS: &[(&str, u32)] = &[
    ("/system/fonts/NotoSansCJK-Regular.ttc", 2),
    ("/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc", 2),
];

/// Append a system CJK face to both families so Chinese text renders.
///
/// egui's bundled fonts are Latin-only, so a Chinese session name or body drew
/// as missing-glyph boxes. Nothing is bundled: the face is read from the
/// platform, which keeps the APK small and the glyph set complete. Returns
/// whether a font was found and installed.
pub fn install_cjk_font(ctx: &egui::Context) -> bool {
    for (path, index) in CJK_FONTS {
        let Ok(bytes) = std::fs::read(path) else {
            continue;
        };
        let mut fonts = egui::FontDefinitions::default();
        fonts.font_data.insert(
            "cjk".to_string(),
            std::sync::Arc::new(egui::FontData {
                font: bytes.into(),
                index: *index,
                tweak: egui::FontTweak::default(),
            }),
        );
        // Appended, so ASCII keeps the tighter built-in metrics and only
        // characters it lacks fall through to this face.
        for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
            fonts
                .families
                .entry(family)
                .or_default()
                .push("cjk".to_string());
        }
        ctx.set_fonts(fonts);
        return true;
    }
    false
}

fn safe_insets() -> Insets {
    Insets {
        left: f32::from_bits(INSETS[0].load(Ordering::Relaxed)),
        top: f32::from_bits(INSETS[1].load(Ordering::Relaxed)),
        right: f32::from_bits(INSETS[2].load(Ordering::Relaxed)),
        bottom: f32::from_bits(INSETS[3].load(Ordering::Relaxed)),
    }
}

/// Build the app the integration hands to `eframe::run_native` or to the
/// Android native-activity wrapper.
pub fn create_app(cc: &eframe::CreationContext<'_>) -> Box<dyn eframe::App> {
    // egui's bundled fonts are Latin-only, so Chinese drew as boxes.
    install_cjk_font(&cc.egui_ctx);
    // One read: the saved appearance decides the very first frame, so a user
    // who picked a larger text size does not see it snap on a frame later.
    let prefs = preferences::Preferences::load();
    apply_appearance(&cc.egui_ctx, prefs.text_scale(), prefs.compact());
    Box::new(AndroidApp::with_preferences(prefs))
}

/// Tell the appearance settings where the app may persist them.
///
/// The path is the activity's private data directory, which only the entry
/// point can ask Android for; `preferences` keeps its setter private to `ui`, so
/// this is the one door the integration uses.
pub fn set_preferences_dir(dir: Option<PathBuf>) {
    preferences::set_storage_dir(dir);
}

/// Tell the saved-server list where the app may keep it.
///
/// Same door, same directory: the entry point hands Android's private data path
/// to both settings modules before the window starts.
pub fn set_profiles_dir(dir: Option<PathBuf>) {
    profiles::set_storage_dir(dir);
}

/// Body text at scale 1.0, before the user's multiplier.
const BODY_POINT_SIZE: f32 = 15.0;

/// The daemon's owner-authenticated image route, as `RemoteClient::blob_bytes`
/// interpolates it. It exists in `crates/eixd/src/http.rs` and answers only a
/// blob that the named session's own events reference, so the session stays
/// part of the request instead of being a client-side filter.
pub const BLOB_ROUTE: &str = "/api/v1/blob/{session}/{blob}";

/// Uploaded image textures, bounded by the same item count the decode cache
/// uses.
///
/// The decode cache was already capped (24 items / 128 MB), but the textures
/// built from it were not: a long session with many pictures kept every
/// `TextureHandle` alive for the whole run, and each one is resident GPU
/// memory. A plain `HashMap` also made `draw_attachment` scan the table for
/// every image of every frame. This keeps insertion order and evicts the least
/// recently *used* entry, releasing its handle on the way out.
struct TextureLru {
    map: std::collections::HashMap<Key, egui::TextureHandle>,
    /// Usage order, oldest first. `RefCell` so a read-only lookup can still
    /// mark the entry as used without making the whole render path `&mut`.
    order: std::cell::RefCell<std::collections::VecDeque<Key>>,
    cap: usize,
}

impl TextureLru {
    fn new(cap: usize) -> Self {
        Self {
            map: std::collections::HashMap::new(),
            order: std::cell::RefCell::new(std::collections::VecDeque::new()),
            // A cap of zero would drop every texture the moment it arrived.
            cap: cap.max(1),
        }
    }

    fn clear(&mut self) {
        self.map.clear();
        self.order.borrow_mut().clear();
    }

    /// Match the cap to the decode cache's `cache_items`. A rebuilt loader may
    /// carry different limits, and the texture table must not keep an older cap
    /// that either pins more textures than the cache holds or evicts ones the
    /// cache still has.
    fn set_cap(&mut self, cap: usize) {
        self.cap = cap.max(1);
        let mut order = self.order.borrow_mut();
        while order.len() > self.cap {
            if let Some(oldest) = order.pop_front() {
                self.map.remove(&oldest);
            }
        }
    }

    fn len(&self) -> usize {
        self.map.len()
    }

    fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    /// Insert, replacing an existing key, and evict the oldest entry past the
    /// cap. Dropping the handle here is what frees the texture.
    fn put(&mut self, key: Key, handle: egui::TextureHandle) {
        let replaced = self.map.insert(key.clone(), handle).is_some();
        let mut order = self.order.borrow_mut();
        if replaced {
            order.retain(|seen| seen != &key);
        }
        order.push_back(key);
        while order.len() > self.cap {
            if let Some(oldest) = order.pop_front() {
                self.map.remove(&oldest);
            }
        }
    }

    /// The texture for `key`, marked as the most recently used.
    fn get(&self, key: &Key) -> Option<&egui::TextureHandle> {
        let handle = self.map.get(key)?;
        let mut order = self.order.borrow_mut();
        order.retain(|seen| seen != key);
        order.push_back(key.clone());
        Some(handle)
    }
}

/// Install the text size and density the settings page asked for.
///
/// The style is rebuilt from [`egui::Style::default`] every time rather than
/// from the style currently installed: scaling the installed style would
/// compound each call, so 1.2 would become 1.44 on the next frame.
fn apply_appearance(ctx: &egui::Context, scale: f32, compact: bool) {
    theme::apply(ctx, scale, compact);
}

enum Command {
    Connect {
        ticket: u64,
        endpoint: String,
        credential: String,
    },
    List {
        ticket: u64,
    },
    Load {
        ticket: u64,
        id: String,
    },
    Send {
        id: String,
        text: String,
    },
    /// Incremental read of everything past `after_seq`.
    Poll {
        id: String,
        after_seq: u64,
        baseline: bool,
    },
    Approve {
        id: String,
        approval_id: String,
        decision: String,
    },
    Answer {
        id: String,
        input_id: String,
        answers: serde_json::Value,
    },
    /// Stop the running turn.
    Cancel {
        ticket: u64,
        id: String,
    },
    /// Create a thread and open it.
    Create {
        ticket: u64,
        name: String,
    },
    /// Fetch the model picker's candidates.
    Models {
        ticket: u64,
    },
    /// Pin the open session to a model; an empty string restores the default.
    SetModel {
        id: String,
        model: String,
    },
    Disconnect,
}

enum Reply {
    Connected {
        ticket: u64,
        result: Result<(), String>,
    },
    Sessions {
        ticket: u64,
        result: Result<Vec<Session>, String>,
    },
    Thread {
        ticket: u64,
        result: Result<Vec<Message>, String>,
    },
    Sent {
        result: Result<crate::remote::SubmitOutcome, String>,
    },
    Tail {
        id: String,
        baseline: bool,
        result: Result<crate::remote::Tail, String>,
    },
    Approved {
        approval_id: String,
        result: Result<bool, String>,
    },
    Answered {
        input_id: String,
        result: Result<bool, String>,
    },
    Cancelled {
        ticket: u64,
        result: Result<bool, String>,
    },
    Created {
        ticket: u64,
        result: Result<Session, String>,
    },
    Models {
        ticket: u64,
        result: Result<Vec<crate::remote::ModelOption>, String>,
    },
    ModelSet {
        result: Result<Session, String>,
    },
}

pub struct AndroidApp {
    state: AppState,
    commands: Option<Sender<Command>>,
    replies: Receiver<Reply>,
    /// Held only to keep the worker alive; the channel closes it.
    _worker: Option<std::thread::JoinHandle<()>>,
    // Connection form. The credential buffer is cleared as soon as the worker
    // is handed the secret, so it never lingers on screen.
    endpoint_field: String,
    credential_field: String,
    reveal_credential: bool,
    rail_open: bool,
    last_mode: Option<Mode>,
    pending: usize,
    /// Background decode queue plus the resident pixel cache.
    media: Loader,
    /// Uploaded textures, keyed by the media cache key, bounded by the same
    /// item count the decode cache uses. Cleared on a session switch, because a
    /// texture belongs to the transcript that decoded it.
    textures: TextureLru,
    /// Laid-out math per message, rebuilt only when the thread changes: a grid
    /// is measured once per thread, not once per frame.
    math_blocks: Vec<Vec<Block>>,
    /// How many `math::transcript` calls the current thread has needed. A test
    /// reads it to prove an append re-parses only the new rows.
    math_parsed: usize,
    /// Attachment jobs for the open thread, one list per message.
    prepared: Vec<Vec<Prepared>>,
    /// Thread these caches describe: `(session id, replacement epoch)`. The
    /// epoch changes only when the list is replaced or cleared, so an append
    /// can extend the caches instead of rebuilding them.
    cached: Option<(String, u64)>,
    /// Rows already folded into `math_blocks`/`prepared`.
    cached_len: usize,
    /// Which page the shell shows. Settings owns the connection form; the
    /// thread list and chat keep their own page so the form is never a drawer
    /// squeezed beside the conversation.
    screen: Screen,
    /// Local thread filter. Typing here narrows the list only; the selection
    /// keeps pointing at the same row even while the query hides it.
    search: String,
    /// Where the last frame drew the Settings and Back affordances. A pointer
    /// test aims at these instead of guessing widget ids, and a future D-pad
    /// focus walk can target the same rects.
    settings_hit: egui::Rect,
    connections_hit: egui::Rect,
    sessions_hit: egui::Rect,
    back_hit: egui::Rect,
    /// The context of the last frame. A test drives `draw` offscreen and then
    /// reads a widget's rect from this context; a pointer test must press
    /// inside the context that laid the widget out.
    ctx: egui::Context,
    /// Text size and compact density, loaded once at startup.
    prefs: preferences::Preferences,
    /// Saved computers, ordered by recent use. No preset: a fresh install has none.
    profiles: profiles::Profiles,
    /// The appearance the installed egui style was built for, so a frame that
    /// changes nothing does not re-apply it.
    applied_appearance: Option<(f32, bool)>,
    /// Follow the newest turn only while the reader is already at the bottom.
    /// Scroll up to read history and a streaming reply must not drag the view
    /// back down; scrolling to the bottom re-arms it.
    follow_tail: bool,
    /// Where the transcript sat in the last frame, so a test can prove that a
    /// refresh did not yank a reader who had scrolled up.
    last_offset: f32,
    last_max_offset: f32,
    /// The transcript viewport of the last frame; a scroll gesture is aimed at
    /// its centre.
    transcript_hit: egui::Rect,
    /// Next incremental read, or `None` when realtime is off (another page, no
    /// open thread, not connected).
    poll_at: Option<Instant>,
    /// Highest sequence already folded into the transcript for the open thread.
    poll_after_seq: u64,
    /// Consecutive failed reads, used for the backoff and to stop the status
    /// line from repeating one error forever.
    poll_failures: u32,
    /// Approval ids with a response in flight, so a double tap answers once.
    approvals_in_flight: std::collections::HashSet<String>,
    /// Input ids with a response in flight.
    inputs_in_flight: std::collections::HashSet<String>,
    /// One incremental read at a time; a second would only duplicate work.
    poll_in_flight: bool,
    /// Owner-authenticated blob route for the media loader, when the daemon
    /// exposes one. Empty keeps blob-only attachments as placeholders.
    blob_route: Option<String>,
    /// Answers picked so far for the open question, keyed by question id.
    input_answers: std::collections::BTreeMap<String, Vec<String>>,
    /// The next read is a seed (`latest_tail`), not an increment.
    poll_baseline: bool,
    /// Answers actually enqueued for the daemon. A card tapped twice must not
    /// move this twice.
    answers_sent: usize,
    /// Where the last frame drew each card action, so a pointer test presses the
    /// real rect instead of guessing.
    card_hits: Vec<(String, egui::Rect)>,
    /// The composer field's rect from the last frame. Used to prove a card sits
    /// *above* the composer instead of pushing it off the bottom edge.
    composer_hit: egui::Rect,
    /// The model chooser is open. Its candidates came from `model.list`.
    model_picker: bool,
    /// A `session.create` is in flight, so the New thread entry cannot be
    /// pressed twice.
    creating: bool,
    /// Where the last frame drew the New thread entry, so a test presses the
    /// real rect instead of guessing.
    new_thread_hit: egui::Rect,
    /// Where the last frame drew the model button.
    model_button_hit: egui::Rect,
    /// Where the last frame drew Stop, when it drew one.
    stop_hit: egui::Rect,
    /// Where the last frame drew each model option, by model id.
    model_option_hits: Vec<(String, egui::Rect)>,
    /// The token field should take focus on the next frame: a host was just
    /// tapped and its token is the only thing left to type.
    focus_token: bool,
    /// Where the last frame drew Connect, so a test presses the real rect.
    connect_hit: egui::Rect,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Screen {
    Connections,
    Sessions,
    Settings,
}

impl Screen {
    fn label(self) -> &'static str {
        match self {
            Self::Connections => "Connections",
            Self::Sessions => "Sessions",
            Self::Settings => "Settings",
        }
    }

    fn glyph(self) -> &'static str {
        match self {
            Self::Connections => "⇄",
            Self::Sessions => "☰",
            Self::Settings => "⚙",
        }
    }
}

impl AndroidApp {
    fn new() -> Self {
        Self::with_preferences(preferences::Preferences::load())
    }

    /// Same as [`Self::new`] with the preferences already loaded, so
    /// `create_app` can build the style from them without reading twice.
    fn with_preferences(prefs: preferences::Preferences) -> Self {
        let (command_tx, command_rx) = mpsc::channel::<Command>();
        let (reply_tx, reply_rx) = mpsc::channel::<Reply>();
        let worker = std::thread::Builder::new()
            .name("eix-remote".to_string())
            .spawn(move || worker_loop(command_rx, reply_tx))
            .ok();
        Self {
            state: AppState::default(),
            commands: worker.as_ref().map(|_| command_tx),
            replies: reply_rx,
            _worker: worker,
            // The address is not a secret, so remembering it for this process
            // is safe; it is not written to disk because this crate has no
            // handle on the app's private directory. Nothing is filled in for a
            // fresh run: the host list is where a computer gets named.
            endpoint_field: initial_endpoint(remembered_endpoint()),
            credential_field: String::new(),
            reveal_credential: false,
            rail_open: false,
            last_mode: None,
            pending: 0,
            media: Loader::new(crate::media::Limits::default()),
            textures: TextureLru::new(crate::media::Limits::default().cache_items),
            math_blocks: Vec::new(),
            math_parsed: 0,
            prepared: Vec::new(),
            cached: None,
            cached_len: 0,
            screen: Screen::Sessions,
            search: String::new(),
            settings_hit: egui::Rect::NOTHING,
            connections_hit: egui::Rect::NOTHING,
            sessions_hit: egui::Rect::NOTHING,
            back_hit: egui::Rect::NOTHING,
            ctx: egui::Context::default(),
            applied_appearance: None,
            prefs,
            profiles: profiles::Profiles::load(),
            follow_tail: true,
            last_offset: 0.0,
            last_max_offset: 0.0,
            transcript_hit: egui::Rect::NOTHING,
            poll_at: None,
            poll_after_seq: 0,
            poll_failures: 0,
            approvals_in_flight: std::collections::HashSet::new(),
            inputs_in_flight: std::collections::HashSet::new(),
            poll_in_flight: false,
            // Set at the one place every app goes through, so a connect can
            // build the media loader with a real fetch. `set_blob_route` exists
            // only to retarget it (another daemon layout) or turn it off.
            blob_route: Some(BLOB_ROUTE.to_string()),
            input_answers: std::collections::BTreeMap::new(),
            poll_baseline: true,
            answers_sent: 0,
            card_hits: Vec::new(),
            composer_hit: egui::Rect::NOTHING,
            model_picker: false,
            creating: false,
            new_thread_hit: egui::Rect::NOTHING,
            model_button_hit: egui::Rect::NOTHING,
            stop_hit: egui::Rect::NOTHING,
            model_option_hits: Vec::new(),
            focus_token: false,
            connect_hit: egui::Rect::NOTHING,
        }
    }

    fn open_settings(&mut self) {
        self.screen = Screen::Settings;
    }

    fn close_settings(&mut self) {
        self.screen = Screen::Sessions;
    }

    fn goto(&mut self, screen: Screen) {
        if self.screen == screen {
            return;
        }
        self.screen = screen;
        // Realtime belongs to the Sessions page only: another destination stops
        // the read instead of leaving a background loop running.
        if screen != Screen::Sessions {
            self.poll_at = None;
        }
        // A destination is a fresh read: re-arm tail-following and let the list
        // page show its own title instead of the chat's.
        if screen == Screen::Sessions {
            self.follow_tail = true;
            self.poll_at = Some(Instant::now());
        }
    }

    /// One destination row: 40 pt tall so a thumb or a D-pad lands on it.
    fn nav_item(&mut self, ui: &mut egui::Ui, screen: Screen, width: f32) -> egui::Rect {
        let selected = self.screen == screen;
        let label = egui::RichText::new(format!("{}  {}", screen.glyph(), screen.label()))
            .size(13.0)
            .color(if selected { theme::TEXT } else { theme::MUTED });
        let response = ui.add(
            egui::Button::new(label)
                .fill(if selected {
                    theme::ACCENT_SOFT
                } else {
                    egui::Color32::TRANSPARENT
                })
                .min_size(egui::vec2(width, 40.0)),
        );
        if response.clicked() {
            self.goto(screen);
        }
        response.rect
    }

    /// Wide screens: a permanent thin rail across every page.
    fn nav_rail(&mut self, ui: &mut egui::Ui) {
        ui.add_space(2.0);
        ui.label(
            egui::RichText::new("eix")
                .strong()
                .size(18.0)
                .color(theme::TEXT),
        );
        ui.add_space(12.0);
        let width = ui.available_width();
        self.connections_hit = self.nav_item(ui, Screen::Connections, width);
        self.sessions_hit = self.nav_item(ui, Screen::Sessions, width);
        self.settings_hit = self.nav_item(ui, Screen::Settings, width);
        ui.with_layout(egui::Layout::bottom_up(egui::Align::Min), |ui| {
            self.connection_state(ui);
        });
    }

    /// Compact screens: the same three destinations along the bottom edge.
    fn nav_bar(&mut self, ui: &mut egui::Ui) {
        let width = (ui.available_width() - 8.0) / 3.0;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            self.connections_hit = self.nav_item(ui, Screen::Connections, width);
            self.sessions_hit = self.nav_item(ui, Screen::Sessions, width);
            self.settings_hit = self.nav_item(ui, Screen::Settings, width);
        });
    }

    /// Page title: where the user is, one back affordance when a page is
    /// stacked, and the live connection state.
    fn title_bar(&mut self, ui: &mut egui::Ui, wide: bool) {
        ui.horizontal(|ui| {
            // A compact reader inside a thread gets an explicit way back to the
            // list; wide screens already show it beside the transcript.
            let stacked = !wide && self.screen == Screen::Sessions && !self.rail_open;
            let needs_back = stacked || self.screen == Screen::Settings;
            if needs_back {
                let back = ui.add(
                    egui::Button::new(egui::RichText::new("‹").size(18.0))
                        .min_size(egui::vec2(40.0, 36.0)),
                );
                self.back_hit = back.rect;
                if back.clicked() {
                    if stacked {
                        self.rail_open = true;
                    } else {
                        self.close_settings();
                    }
                }
                ui.add_space(4.0);
            }
            ui.label(
                egui::RichText::new(self.screen.label())
                    .size(15.0)
                    .strong()
                    .color(theme::TEXT),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                self.connection_state(ui);
            });
        });
    }

    /// Connections: saved servers, then the existing working form. This is the
    /// integration point for the profile panel — nothing else owns an address.
    fn connections(&mut self, ui: &mut egui::Ui) {
        // The row badge follows the live connection: the address the socket
        // belongs to, and the daemon's own state word for it.
        let state = match self.state.connection() {
            Connection::Ready => "connected",
            Connection::Connecting => "connecting",
            Connection::Failed => "failed",
            Connection::Disconnected => "",
        };
        let linked = (!state.is_empty()).then(|| self.state.endpoint().to_string());
        self.profiles.set_link(linked, state);
        ui.add_space(2.0);
        theme::card(ui, theme::CARD, |ui| {
            ui.set_width(ui.available_width());
            ui.label(egui::RichText::new("SERVERS").size(10.5).color(theme::DIM));
            ui.add_space(4.0);
            // Bounded: a long server list must not push the address and
            // credential fields below the fold on a 553 pt handheld.
            let changed = egui::ScrollArea::vertical()
                .id_salt("servers")
                .max_height(150.0)
                .show(ui, |ui| self.profiles.draw(ui))
                .inner;
            if changed {
                if let Err(err) = self.profiles.save() {
                    self.profiles
                        .note_failure(format!("servers are not saved: {err}"));
                }
            }
            if let Some((name, address)) = self.profiles.take_selected() {
                self.open_host(&name, address);
            }
        });
        ui.add_space(8.0);
        theme::card(ui, theme::CARD, |ui| {
            ui.set_width(ui.available_width());
            self.connection_form(ui);
        });
    }

    fn send_command(&self, command: Command) {
        if let Some(commands) = self.commands.as_ref() {
            let _ = commands.send(command);
        }
    }

    fn connect(&mut self) {
        let previous = self.state.endpoint().to_string();
        let Some((endpoint, credential)) = self
            .state
            .begin_connect(&self.endpoint_field, &self.credential_field)
        else {
            return;
        };
        // A different host is a different set of pending cards. `begin_connect`
        // cleared the cards; the marks that gate their buttons live here.
        if previous != endpoint {
            self.clear_card_in_flight();
        }
        // Remembered for this process only, and only the address: a token is
        // scoped to the endpoint it was typed for and is never carried over.
        remember_endpoint(&endpoint);
        self.credential_field.clear();
        self.reveal_credential = false;
        // Blob images ride the same bearer secret. The media worker owns its own client
        // so a slow image cannot share a connection with the UI's calls, and an
        // absent route leaves blob-only attachments as placeholders.
        self.rebuild_media(&endpoint, &credential);
        let ticket = self.state.issue();
        self.pending += 1;
        self.send_command(Command::Connect {
            ticket,
            endpoint,
            credential,
        });
    }

    /// Rebuild the image loader with a blob fetcher for this endpoint.
    ///
    /// Only when an owner-authenticated route was configured: the daemon has no
    /// such route today, so the default stays `None` and a blob-only image keeps
    /// its visible placeholder rather than pretending to load.
    fn rebuild_media(&mut self, endpoint: &str, credential: &str) {
        let limits = self.media.limits();
        let fetch = self.blob_route.as_ref().and_then(|route| {
            let client = RemoteClient::new(endpoint, credential)
                .ok()?
                .with_blob_route(route.clone());
            Some(
                Box::new(move |session: &str, blob: &str| client.blob_bytes(session, blob))
                    as crate::media::BlobFetch,
            )
        });
        self.media = Loader::with_blob_fetch(limits, fetch);
        // The table tracks the decode cache's item budget, so a loader rebuilt
        // with different limits does not leave an older cap behind.
        self.textures.set_cap(limits.cache_items);
        self.textures.clear();
        self.cached = None;
    }

    /// Point blob images at the daemon's owner-authenticated route:
    /// `/api/v1/blob/{session}/{blob}`. Called by the integration; `None` (the
    /// default) keeps placeholders. The next connect applies it to the loader.
    pub fn set_blob_route(&mut self, route: Option<String>) {
        self.blob_route = route.filter(|route| !route.trim().is_empty());
    }

    /// Feed a card the way a polled event would, without a daemon.
    #[cfg(test)]
    pub(crate) fn push_approval_for_test(&mut self, card: crate::remote::ApprovalCard) {
        self.state.push_approval(card);
    }

    #[cfg(test)]
    pub(crate) fn push_input_for_test(&mut self, card: crate::remote::InputCard) {
        self.state.push_input(card);
    }

    /// A saved host was tapped: fill the form and get out of the user's way.
    ///
    /// One tap is the whole point, so when this process already holds the token
    /// for *this* endpoint the connect starts immediately; otherwise the token
    /// field takes focus, because that is the only thing left to type. A token
    /// from another host is never reused: `buffered_token` matches the address
    /// exactly.
    fn open_host(&mut self, name: &str, address: String) {
        let switched = self.endpoint_field.trim() != address.as_str();
        if switched {
            // Moving to another computer: its cards, transcript and pixels
            // belong to the old connection and must not be shown as if they
            // came from the new one.
            self.textures.clear();
            self.cached = None;
            self.media.clear();
            self.poll_at = None;
            self.poll_after_seq = 0;
            self.poll_baseline = true;
            self.poll_failures = 0;
            self.clear_card_in_flight();
        }
        self.endpoint_field = address.clone();
        self.credential_field.clear();
        self.reveal_credential = false;

        if let Some(token) = self.state.buffered_token(&address) {
            self.credential_field = token;
            self.connect();
            return;
        }
        // Focus is requested on the next frame, once the field exists.
        self.focus_token = true;
        self.state
            .set_status(format!("{name} · enter its token to connect"));
    }

    fn disconnect(&mut self) {
        self.send_command(Command::Disconnect);
        self.state.disconnected();
        self.pending = 0;
        self.poll_at = None;
        self.poll_in_flight = false;
        // The cards are gone with the socket, so their in-flight marks are too:
        // leaving one behind would make the next card with the same id render
        // disabled, waiting on a reply that will never arrive.
        self.clear_card_in_flight();
    }

    /// Drop every in-flight card mark. The cards themselves belong to
    /// `AppState`, which clears them on disconnect and on an endpoint switch.
    fn clear_card_in_flight(&mut self) {
        self.approvals_in_flight.clear();
        self.inputs_in_flight.clear();
    }

    /// Ask for the list. Only the visible screen calls this, and only when
    /// nothing else is in flight; an automatic refresh is rate limited.
    fn refresh(&mut self, user_initiated: bool) {
        if self.state.connection() != Connection::Ready {
            return;
        }
        if !user_initiated {
            let now = now_ms();
            if !self.state.try_auto_refresh(now) {
                return;
            }
        }
        let ticket = self.state.issue();
        self.state.begin_refresh();
        self.pending += 1;
        self.send_command(Command::List { ticket });
    }

    fn open(&mut self, index: usize) {
        // Selecting the row that is already open must still re-read it: a
        // refresh or a finished send asks for the latest transcript, and
        // `select` reports "no change" for the same row.
        self.state.select(index);
        let Some(id) = self.state.selected().map(|row| row.id.clone()) else {
            return;
        };
        let ticket = self.state.issue();
        self.state.begin_load();
        // A fresh thread seeds its watermark from the newest page, then follows
        // the tail. Clearing the old watermark is what makes that a seed rather
        // than an increment into the previous thread's sequence space.
        self.poll_after_seq = 0;
        self.poll_baseline = true;
        self.poll_failures = 0;
        self.poll_at = Some(Instant::now());
        self.pending += 1;
        self.send_command(Command::Load { ticket, id });
    }

    fn submit(&mut self) {
        let Some((id, text)) = self.state.begin_send() else {
            return;
        };
        self.pending += 1;
        // No ticket: the outcome must always reach the composer. A ticket would
        // be invalidated by an unrelated selection change, leaving `sending`
        // stuck and the Send button dead.
        self.send_command(Command::Send { id, text });
    }

    /// Apply finished work. A reply for a superseded ticket is dropped.
    fn drain(&mut self, ctx: &egui::Context) {
        while let Ok(reply) = self.replies.try_recv() {
            self.pending = self.pending.saturating_sub(1);
            match reply {
                Reply::Connected { ticket, result } => {
                    // A connect superseded by Disconnect, or by a newer connect
                    // attempt, must not promote the state of the socket it
                    // replaced.
                    if self.state.is_current(ticket) {
                        match result {
                            Ok(()) => {
                                self.state.connected();
                                self.refresh(true);
                            }
                            Err(message) => self.state.failed(message),
                        }
                    }
                }
                Reply::Sessions { ticket, result } => match result {
                    Ok(rows) => {
                        // The list reply carries the daemon's own status and
                        // pinned model; dropping them here would leave every
                        // badge at "unknown" and Stop permanently hidden.
                        let rows: Vec<SessionRow> = rows
                            .into_iter()
                            .map(|row| {
                                SessionRow::new(row.id, row.title).with_state(row.status, row.model)
                            })
                            .collect();
                        self.state.apply_sessions(ticket, rows);
                        if self.state.messages().is_empty() {
                            if let Some(index) = self.state.selected_index() {
                                self.open(index);
                            }
                        }
                    }
                    Err(message) => self.state.sessions_failed(ticket, message),
                },
                Reply::Thread { ticket, result } => match result {
                    Ok(messages) => {
                        let rows: Vec<MessageRow> = messages
                            .into_iter()
                            .map(|message| {
                                MessageRow::new(message.role, message.text)
                                    .with_images(message.images)
                            })
                            .collect();
                        self.state.apply_thread(ticket, rows);
                    }
                    Err(message) => self.state.thread_failed(ticket, message),
                },
                Reply::Sent { result } => match result {
                    Ok(outcome) => {
                        self.state.sent(outcome);
                        // One follow-up read so the new turn appears; not a poll.
                        if let Some(index) = self.state.selected_index() {
                            self.open(index);
                        }
                    }
                    Err(message) => self.state.send_failed(message),
                },
                Reply::Tail {
                    id,
                    baseline,
                    result,
                } => match result {
                    Ok(tail) => {
                        self.poll_in_flight = false;
                        // A reply for a session the user already left must not
                        // paint onto the thread now open.
                        let open = self.state.session_id().is_some_and(|open| open == id);
                        if open {
                            self.apply_tail(&id, tail, baseline);
                        }
                    }
                    Err(message) => {
                        self.poll_in_flight = false;
                        // A failed poll is not fatal: the timer backs off and
                        // the next tick retries. It is surfaced once, quietly.
                        self.poll_failures = self.poll_failures.saturating_add(1);
                        if self.poll_failures <= 3 {
                            self.state.set_status(message);
                        }
                        self.poll_at = Some(Instant::now() + self.poll_interval());
                    }
                },
                Reply::Approved {
                    approval_id,
                    result,
                } => {
                    self.approvals_in_flight.remove(&approval_id);
                    match result {
                        Ok(true) => self.state.retire_approval(&approval_id),
                        Ok(false) => self.state.retire_approval_stale(&approval_id),
                        Err(message) => self.state.approval_failed(&approval_id, message),
                    }
                }
                Reply::Answered { input_id, result } => {
                    self.inputs_in_flight.remove(&input_id);
                    match result {
                        Ok(true) => self.state.retire_input(&input_id),
                        Ok(false) => self.state.retire_input_stale(&input_id),
                        Err(message) => self.state.input_failed(&input_id, message),
                    }
                }
                Reply::Cancelled { ticket, result } => {
                    if self.state.is_current(ticket) {
                        match result {
                            Ok(stopped) => {
                                self.state.cancelled(stopped);
                                // The turn's last events land after the cancel
                                // returns; one read picks them up without a poll
                                // interval of silence.
                                if let Some(index) = self.state.selected_index() {
                                    let _ = index;
                                    self.poll_at = Some(Instant::now());
                                }
                            }
                            Err(message) => self.state.cancel_failed(message),
                        }
                    }
                }
                Reply::Created { ticket, result } => {
                    // The entry is re-enabled whatever the outcome: leaving it
                    // latched would make New thread dead for the rest of the
                    // run after a single failure.
                    self.creating = false;
                    if self.state.is_current(ticket) {
                        match result {
                            Ok(session) => {
                                let row = SessionRow::new(session.id, session.title)
                                    .with_state(session.status, session.model);
                                self.state.created(row);
                                // Open it: a created thread nobody looks at is
                                // the same as no thread at all.
                                self.open(0);
                            }
                            Err(message) => self.state.create_failed(message),
                        }
                    }
                }
                Reply::Models { ticket, result } => {
                    if self.state.is_current(ticket) {
                        match result {
                            Ok(models) => self.state.set_models(models),
                            Err(message) => self.state.model_failed(message),
                        }
                    }
                }
                Reply::ModelSet { result } => match result {
                    Ok(session) => {
                        self.state.model_set(session.model);
                        self.model_picker = false;
                    }
                    Err(message) => self.state.model_failed(message),
                },
            }
        }
        if self.pending > 0 {
            ctx.request_repaint_after(Duration::from_millis(50));
        }
    }

    /// Fold one incremental read into the open thread.
    ///
    /// `baseline` is the seed read taken right after a full load: it fills the
    /// card slots and sets the sequence watermark, but its messages are already
    /// in the transcript, so they are not appended a second time.
    fn apply_tail(&mut self, _id: &str, tail: crate::remote::Tail, baseline: bool) {
        use crate::remote::TailEvent;
        self.poll_failures = 0;
        self.poll_after_seq = self.poll_after_seq.max(tail.max_seq);
        self.poll_baseline = false;

        let mut fresh = Vec::new();
        for event in tail.events {
            match event {
                TailEvent::Message(message) => {
                    if !baseline {
                        fresh.push(
                            MessageRow::new(message.role, message.text).with_images(message.images),
                        );
                    }
                }
                TailEvent::Approval(card) => self.state.push_approval(card),
                TailEvent::ApprovalResolved { approval_id, .. } => {
                    self.state.resolve_approval(&approval_id)
                }
                TailEvent::Input(card) => {
                    // A new question replaces any half-typed answer to the old one.
                    if self.state.input().map(|held| &held.input_id) != Some(&card.input_id) {
                        self.input_answers.clear();
                    }
                    self.state.push_input(card);
                }
                TailEvent::InputAnswered { input_id } => {
                    self.state.resolve_input(&input_id);
                    self.input_answers.clear();
                }
                TailEvent::Status { status } => {
                    // The daemon's own word for this thread; the row badge and
                    // the title follow it without another list request.
                    self.state.apply_status(status);
                }
            }
        }
        if !baseline && !fresh.is_empty() {
            // Append rather than replace: the scroll offset the reader holds
            // must survive, which a full reload would reset.
            self.state.push_messages(fresh);
        }
        // Ask again immediately when the daemon had more than one page.
        let delay = if tail.has_more {
            Duration::from_millis(50)
        } else {
            self.poll_interval()
        };
        self.poll_at = Some(Instant::now() + delay);
    }

    /// Realtime cadence: quick while a turn is running, slow when idle.
    fn poll_interval(&self) -> Duration {
        if self.state.sending() || self.poll_failures > 0 {
            // Back off on failure: 400 ms doubling to 8 s.
            let steps = self.poll_failures.min(5) as u32;
            return Duration::from_millis(400 * (1 << steps)).min(Duration::from_secs(8));
        }
        Duration::from_millis(900)
    }

    /// Start a read when one is due and the Sessions page owns the screen with
    /// an open thread. Leaving the page or closing the thread stops it because
    /// `poll_at` is cleared there.
    fn poll_tick(&mut self, ctx: &egui::Context) {
        if self.poll_in_flight || self.state.connection() != Connection::Ready {
            return;
        }
        let Some(due) = self.poll_at else {
            return;
        };
        if Instant::now() < due {
            ctx.request_repaint_after(due - Instant::now());
            return;
        }
        let Some(id) = self.state.session_id() else {
            return;
        };
        self.poll_in_flight = true;
        let baseline = self.poll_baseline;
        self.send_command(Command::Poll {
            id,
            after_seq: self.poll_after_seq,
            baseline,
        });
        self.poll_at = None;
    }

    /// One line of connection state, sharing the title row.
    fn connection_state(&mut self, ui: &mut egui::Ui) {
        // One chip instead of a sentence: the colour carries the state, so the
        // top bar stays quiet and the eye goes to the threads.
        let (colour, label) = match self.state.connection() {
            Connection::Ready => (theme::SUCCESS, "connected"),
            Connection::Connecting => (theme::WARNING, "connecting"),
            Connection::Failed => (theme::DANGER, "failed"),
            Connection::Disconnected => (theme::DIM, "offline"),
        };
        theme::chip(ui, colour, label);
        let masked = self.state.masked_token();
        if !masked.is_empty() && ui.available_width() > 120.0 {
            ui.label(egui::RichText::new(masked).size(11.0).color(theme::DIM));
        }
    }

    /// The connection controls, on their own full-width rows.
    ///
    /// This must not live inside the title's `ui.horizontal`: the address field
    /// asks for `INFINITY` width there, which pushed the token field and
    /// Connect past the right edge — the token box was off-screen, not hidden.
    fn connection_form(&mut self, ui: &mut egui::Ui) {
        if self.state.connection() == Connection::Ready {
            ui.horizontal(|ui| {
                if ui.button("Refresh").clicked() {
                    self.refresh(true);
                }
                if ui.button("Disconnect").clicked() {
                    self.disconnect();
                }
            });
            ui.separator();
        }
        // The fields stay visible even while connected: this is also where a
        // user moves to another machine, and hiding the address would make that
        // impossible without disconnecting first.
        ui.label("address");
        ui.add(
            egui::TextEdit::singleline(&mut self.endpoint_field)
                .id(egui::Id::new(ADDRESS_FIELD))
                .hint_text(profiles::LAN_HINT)
                .desired_width(f32::INFINITY),
        );
        ui.label("credential");
        ui.horizontal(|ui| {
            // Leave room for the reveal box so the field never overflows.
            let width = (ui.available_width() - 64.0).max(120.0);
            let token = ui.add(
                egui::TextEdit::singleline(&mut self.credential_field)
                    .id(egui::Id::new(TOKEN_FIELD))
                    .hint_text(if self.state.connection() == Connection::Ready {
                        "re-enter to switch server"
                    } else {
                        ""
                    })
                    .password(!self.reveal_credential)
                    .desired_width(width),
            );
            // One tap on a host leaves exactly one thing to do; the keyboard
            // should already be aimed at it instead of asking for another tap.
            if self.focus_token {
                token.request_focus();
                self.focus_token = false;
            }
            ui.checkbox(&mut self.reveal_credential, "show");
        });
        let connect = if self.state.connection() == Connection::Ready {
            "Switch server"
        } else {
            "Connect"
        };
        let connect_button = ui.button(connect);
        self.connect_hit = connect_button.rect;
        if connect_button.clicked() {
            self.connect();
        }
        if let Some(problem) = self.state.error() {
            ui.colored_label(egui::Color32::from_rgb(220, 120, 120), problem);
        }
        if self.state.busy() {
            ui.spinner();
        }
    }

    fn rail(&mut self, ui: &mut egui::Ui) {
        ui.add_space(2.0);
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("THREADS").size(10.5).color(theme::DIM));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                // One entry, and it cannot be pressed twice while a create is in
                // flight: a second tap would make two threads nobody named.
                let enabled = self.state.connection() == Connection::Ready && !self.creating;
                let entry = ui
                    .add_enabled(
                        enabled,
                        egui::Button::new("＋ New thread").min_size(egui::vec2(110.0, 30.0)),
                    )
                    .on_disabled_hover_text("connect first");
                self.new_thread_hit = entry.rect;
                if entry.clicked() {
                    self.creating = true;
                    self.state.begin_create();
                    let ticket = self.state.issue();
                    self.pending += 1;
                    self.send_command(Command::Create {
                        ticket,
                        name: "New thread".to_string(),
                    });
                }
            });
        });
        ui.add_space(2.0);
        // Local filter: it hides rows only. The selection keeps its index, so a
        // query that hides the open thread does not move the conversation.
        ui.add(
            egui::TextEdit::singleline(&mut self.search)
                .id(egui::Id::new(SEARCH_FIELD))
                .hint_text("⌕  search")
                .desired_width(f32::INFINITY),
        );
        ui.add_space(6.0);
        let query = self.search.trim().to_lowercase();
        let selected = self.state.selected_index();
        let mut picked = None;
        egui::ScrollArea::vertical()
            .id_salt("rail")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for (index, row) in self.state.sessions().iter().enumerate() {
                    if !query.is_empty() && !row.title.to_lowercase().contains(&query) {
                        continue;
                    }
                    if theme::session_row(
                        ui,
                        row.title.as_str(),
                        row.state_label(),
                        selected == Some(index),
                    )
                    .clicked()
                    {
                        picked = Some(index);
                    }
                    ui.add_space(4.0);
                }
            });
        if let Some(index) = picked {
            self.open(index);
        }
    }

    /// Settings carries appearance and usability only. Connection lives on its
    /// own destination, so a user never hunts for an address here.
    fn settings(&mut self, ui: &mut egui::Ui) {
        ui.add_space(2.0);
        let width = ui.available_width().min(620.0);
        ui.horizontal(|ui| {
            ui.add_space(((ui.available_width() - width) / 2.0).max(0.0));
            ui.vertical(|ui| {
                ui.set_width(width);
                theme::card(ui, theme::CARD, |ui| self.settings_appearance(ui));
                ui.add_space(8.0);
                theme::card(ui, theme::CARD, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(egui::RichText::new("ABOUT").size(10.5).color(theme::DIM));
                    ui.add_space(2.0);
                    ui.label(
                        egui::RichText::new(format!(
                            "eix {} · protocol 1",
                            env!("CARGO_PKG_VERSION")
                        ))
                        .size(12.0)
                        .color(theme::MUTED),
                    );
                });
            });
        });
    }

    /// Appearance card. Writes through to disk on every change: a slider that
    /// only lived in memory would be lost the moment Android recreated the
    /// activity, which it does on rotation and on backgrounding.
    fn settings_appearance(&mut self, ui: &mut egui::Ui) {
        ui.set_width(ui.available_width());
        if self.prefs.draw(ui) {
            if let Err(err) = self.prefs.save() {
                self.prefs
                    .note_failure(format!("appearance is not saved: {err}"));
            }
        }
    }

    /// Keep the per-thread caches in step with the message list.
    ///
    /// A *replacement* (session switch, reload, endpoint change) rebuilds them:
    /// the math grids were measured from another list, and the pixels belong to
    /// the old transcript. An *append* only measures the new rows and pushes
    /// them, so a 900 ms streaming poll costs one formula parse instead of the
    /// whole thread's worth.
    fn ensure_thread_caches(&mut self) {
        let session = self.state.session_id().unwrap_or_default();
        let epoch = self.state.thread_epoch();
        let replaced = self
            .cached
            .as_ref()
            .is_none_or(|(at, seen)| at != &session || *seen != epoch);
        if replaced {
            // A texture belongs to the transcript that decoded it; a switch must
            // not show the previous thread's pixels while the new list arrives.
            self.textures.clear();
            self.media.clear();
            self.math_blocks.clear();
            self.prepared.clear();
            self.math_parsed = 0;
            self.cached_len = 0;
            self.cached = Some((session.clone(), epoch));
        } else if self.cached_len >= self.state.messages().len() {
            // Same list, nothing new (or rows were dropped by a reload that did
            // not bump the epoch): a shorter list cannot extend the caches.
            if self.cached_len != self.state.messages().len() {
                self.rebuild_thread_caches(&session, epoch);
            }
            return;
        }
        let messages = self.state.messages();
        for index in self.cached_len..messages.len() {
            let message = &messages[index];
            self.math_blocks
                .push(crate::math::transcript(&message.text));
            self.math_parsed += 1;
            let mut row = Vec::with_capacity(message.images.len());
            for attachment in &message.images {
                row.push(self.media.prepare(&session, attachment));
            }
            self.prepared.push(row);
        }
        self.cached_len = messages.len();
    }

    /// Throw the caches away and rebuild from the current list.
    fn rebuild_thread_caches(&mut self, session: &str, epoch: u64) {
        self.textures.clear();
        self.media.clear();
        self.math_blocks.clear();
        self.prepared.clear();
        self.math_parsed = 0;
        self.cached_len = 0;
        self.cached = Some((session.to_string(), epoch));
        self.ensure_thread_caches();
    }

    /// Upload any pixels that finished since the last frame.
    fn harvest_media(&mut self, ctx: &egui::Context) {
        for (key, outcome) in self.media.poll() {
            let Ok(decoded) = outcome else {
                continue;
            };
            let image = egui::ColorImage::from_rgba_unmultiplied(
                [decoded.width as usize, decoded.height as usize],
                &decoded.rgba,
            );
            let handle = ctx.load_texture(
                format!("eix-image-{:x}", key.digest),
                image,
                egui::TextureOptions::LINEAR,
            );
            self.textures.put(key, handle);
        }
    }

    /// The transcript: prose, formulas and image thumbnails.
    fn transcript_ui(&mut self, ui: &mut egui::Ui) {
        self.ensure_thread_caches();
        if self.state.messages().is_empty() {
            ui.label(self.state.status());
            return;
        }
        // Borrowed, never cloned: a long thread carries base64 image bytes on every
        // row, and copying them once per frame was the biggest allocation in
        // the render loop. `self` is only borrowed immutably for the whole walk.
        let messages: &[crate::ui::state::MessageRow] = self.state.messages();
        let math_blocks = &self.math_blocks;
        let prepared_all = &self.prepared;
        let textures = &self.textures;
        let limits = self.media.limits();
        // Follow the newest turn only while the reader is already there. A
        // streaming reply must not yank someone who scrolled up to read, and
        // scrolling back to the bottom re-arms following.
        let mut area = egui::ScrollArea::vertical()
            .id_salt("transcript")
            .auto_shrink([false, false]);
        if self.follow_tail {
            area = area.stick_to_bottom(true);
        }
        let out = area.show(ui, |ui| {
            // A reading measure: full width on a compact screen, capped on a
            // wide one so prose does not stretch to 900 pt lines.
            let width = ui.available_width();
            let wrap = width.min(760.0);
            ui.horizontal(|ui| {
                ui.add_space(((width - wrap) / 2.0).max(0.0));
                ui.vertical(|ui| {
                    ui.set_width(wrap);
                    for (index, message) in messages.iter().enumerate() {
                        Self::message_block(ui, message, math_blocks.get(index));
                        if let Some(row) = prepared_all.get(index) {
                            for (attachment, prepared) in message.images.iter().zip(row) {
                                Self::draw_attachment(ui, limits, textures, attachment, prepared);
                            }
                        }
                        ui.add_space(10.0);
                    }
                });
            });
        });

        let max = (out.content_size.y - out.inner_rect.height()).max(0.0);
        self.last_offset = out.state.offset.y;
        self.last_max_offset = max;
        self.transcript_hit = out.inner_rect;
        let (wheel, hovered) = ui.input(|input| {
            (
                input.raw_scroll_delta.y,
                input
                    .pointer
                    .hover_pos()
                    .is_some_and(|pos| out.inner_rect.contains(pos)),
            )
        });
        // Scrolling up (positive delta moves content down) is the reader taking
        // over; reaching the bottom hands control back to the stream. A
        // transcript with no overflow has nothing to scroll away from, so a
        // wheel gesture there must not silently stop following.
        if hovered && wheel > 0.5 && max > 4.0 {
            self.follow_tail = false;
        } else if max <= 0.0 || self.last_offset >= max - 4.0 {
            self.follow_tail = true;
        }
    }

    /// One turn, with a role hierarchy a reader can scan: the author line is
    /// small and dim, a user turn sits in an accent-tinted bubble, and the
    /// assistant's prose keeps the reading width and full contrast.
    fn message_block(ui: &mut egui::Ui, message: &MessageRow, blocks: Option<&Vec<Block>>) {
        let user = message.from_user();
        ui.label(
            egui::RichText::new(if user { "YOU" } else { "EIX" })
                .size(10.0)
                .strong()
                .color(if user { theme::ACCENT } else { theme::DIM }),
        );
        ui.add_space(2.0);
        if user {
            egui::Frame::new()
                .fill(theme::ACCENT_SOFT)
                .corner_radius(egui::CornerRadius::same(theme::RADIUS))
                .inner_margin(egui::Margin::symmetric(10, 8))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    Self::blocks_ui(ui, message, blocks, theme::TEXT);
                });
            return;
        }
        Self::blocks_ui(ui, message, blocks, theme::TEXT);
    }

    fn blocks_ui(
        ui: &mut egui::Ui,
        message: &MessageRow,
        blocks: Option<&Vec<Block>>,
        colour: egui::Color32,
    ) {
        match blocks {
            Some(blocks) if !blocks.is_empty() => {
                for block in blocks {
                    match block {
                        Block::Text(prose) => {
                            ui.label(egui::RichText::new(prose).size(14.5).color(colour));
                        }
                        Block::Inline(rows) => {
                            for row in rows {
                                ui.monospace(row.as_str());
                            }
                        }
                        Block::Display(rows) => {
                            ui.vertical_centered(|ui| {
                                for row in rows {
                                    ui.monospace(row.as_str());
                                }
                            });
                        }
                    }
                }
            }
            // No cached split yet: show the text rather than a gap.
            _ => {
                ui.label(
                    egui::RichText::new(message.text.as_str())
                        .size(14.5)
                        .color(colour),
                );
            }
        }
    }

    /// One attachment: thumbnail when decoded, a one-line reason otherwise.
    fn draw_attachment(
        ui: &mut egui::Ui,
        limits: crate::media::Limits,
        textures: &TextureLru,
        attachment: &crate::media::Attachment,
        prepared: &Prepared,
    ) {
        if let Some(handle) = prepared.key().and_then(|key| textures.get(key)) {
            let max = (ui.available_width().min(limits.max_edge as f32), 220.0);
            let (w, h) = crate::media::fit((handle.size()[0] as u32, handle.size()[1] as u32), max);
            ui.add(egui::Image::new(handle).fit_to_exact_size(egui::vec2(w, h)));
            return;
        }
        match prepared.placeholder() {
            Some(placeholder) => {
                ui.label(egui::RichText::new(placeholder.label()).small().weak());
            }
            None => {
                ui.label(
                    egui::RichText::new(format!("loading image {}…", attachment_label(attachment)))
                        .small()
                        .weak(),
                );
            }
        }
    }

    fn chat(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        if self.state.selected().is_none() {
            ui.vertical_centered(|ui| {
                ui.add_space(40.0);
                ui.label(egui::RichText::new("◇").size(26.0).color(theme::DIM));
                ui.add_space(6.0);
                if self.state.connection() != Connection::Ready {
                    ui.label(
                        egui::RichText::new("not connected")
                            .size(15.0)
                            .color(theme::MUTED),
                    );
                    ui.add_space(2.0);
                    ui.label(
                        egui::RichText::new("open Settings to enter the address and credential")
                            .size(11.5)
                            .color(theme::DIM),
                    );
                } else {
                    ui.label(
                        egui::RichText::new("pick a thread")
                            .size(15.0)
                            .color(theme::MUTED),
                    );
                }
            });
            return;
        }

        // Title row for the open thread: what the eye lands on first.
        let title = self
            .state
            .selected()
            .map(|row| row.title.clone())
            .unwrap_or_default();
        let state_label = self.state.open_state_label().to_string();
        let model = self.state.open_model().map(str::to_string);
        ui.add_space(2.0);
        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new(title)
                    .size(16.5)
                    .strong()
                    .color(theme::TEXT),
            );
            // The daemon's own word for this thread: "running", "queued",
            // "idle", or "unknown" when it did not say. Never guessed.
            ui.label(
                egui::RichText::new(state_label)
                    .size(10.5)
                    .color(theme::DIM),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("⟳").on_hover_text("refresh").clicked() {
                    self.refresh(true);
                }
                let chooser = ui
                    .button(format!("model: {}", model.as_deref().unwrap_or("default")))
                    .on_hover_text("pick the model this thread runs on");
                self.model_button_hit = chooser.rect;
                if chooser.clicked() {
                    self.model_picker = !self.model_picker;
                    if self.model_picker {
                        let ticket = self.state.issue();
                        self.pending += 1;
                        self.send_command(Command::Models { ticket });
                    } else {
                        // A closed picker must not keep last frame's rects: a
                        // hidden row that can still be clicked is a trap.
                        self.model_option_hits.clear();
                    }
                }
            });
        });
        if self.model_picker {
            let models = self.state.models().to_vec();
            let current = model.clone();
            let mut chosen: Option<String> = None;
            let mut close = false;
            let mut option_hits: Vec<(String, egui::Rect)> = Vec::new();
            ui.horizontal_wrapped(|ui| {
                for option in &models {
                    let picked = current.as_deref() == Some(option.id.as_str());
                    let label = if option.name.trim().is_empty() {
                        option.id.clone()
                    } else {
                        option.name.clone()
                    };
                    let response = ui.selectable_label(picked, label);
                    option_hits.push((option.id.clone(), response.rect));
                    if response.clicked() {
                        chosen = Some(option.id.clone());
                    }
                }
                if models.is_empty() {
                    ui.label(
                        egui::RichText::new("no models reported")
                            .size(11.0)
                            .color(theme::DIM),
                    );
                }
                if ui.small_button("default").clicked() {
                    chosen = Some(String::new());
                }
                if ui.small_button("close").clicked() {
                    close = true;
                }
            });
            self.model_option_hits = option_hits;
            // One request per pick: the picker chooses a value, it does not
            // apply one per frame.
            if let Some(model) = chosen {
                if let Some(id) = self.state.session_id() {
                    self.pending += 1;
                    self.send_command(Command::SetModel { id, model });
                }
            }
            if close {
                self.model_picker = false;
                self.model_option_hits.clear();
            }
            ui.add_space(4.0);
        }
        ui.add_space(6.0);

        let mut send_now = false;
        let mut stop_now = false;
        let mut draft = self.state.draft().to_string();
        // A bottom panel, not a widget after the transcript: a fixed reserve
        // (`height - 104`) was larger than the composer once the soft keyboard
        // shrank the window, and the field ended up past the bottom edge. A
        // panel is laid out first and the transcript takes whatever is left.
        let mut composer_response = None;
        egui::TopBottomPanel::bottom("composer")
            .frame(
                egui::Frame::new()
                    .fill(theme::RAISED)
                    .stroke(egui::Stroke::new(1.0, theme::BORDER))
                    .corner_radius(egui::CornerRadius::same(theme::RADIUS))
                    .inner_margin(egui::Margin::symmetric(theme::CARD_PAD, 8))
                    .outer_margin(egui::Margin::symmetric(0, 6)),
            )
            .show_inside(ui, |ui| {
                ui.set_width(ui.available_width());
                // On a window shrunk by the soft keyboard, a two-row composer
                // would leave the transcript no room at all; one row keeps at
                // least the last exchange visible.
                let rows = if ui.available_height() < 300.0 { 1 } else { 2 };
                ui.horizontal(|ui| {
                    let width = (ui.available_width() - 96.0).max(120.0);
                    let response = ui.add(
                        egui::TextEdit::multiline(&mut draft)
                            .id(egui::Id::new(COMPOSER_FIELD))
                            .hint_text("message eix…")
                            .desired_rows(rows)
                            .desired_width(width),
                    );
                    let enabled = !self.state.sending();
                    // Stop sits beside Send and exists only while the daemon
                    // says a turn is running: a button that can be pressed with
                    // nothing to stop is a trap.
                    let running = self.state.open_is_running();
                    self.stop_hit = egui::Rect::NOTHING;
                    if running {
                        let stop = ui
                            .add_enabled(
                                !self.state.cancelling(),
                                egui::Button::new("Stop").fill(theme::DANGER),
                            )
                            .on_hover_text("stop the running turn");
                        self.stop_hit = stop.rect;
                        if stop.clicked() {
                            stop_now = true;
                        }
                    }
                    if ui
                        .add_enabled(enabled, egui::Button::new("Send").fill(theme::ACCENT))
                        .clicked()
                    {
                        send_now = true;
                    }
                    self.composer_hit = response.rect;
                    composer_response = Some(response);
                });
            });

        // The composer claims the very bottom edge first; the card then takes
        // the strip above it. Adding the card first would park it *under* the
        // input field, which is why the order matters. Only a click answers it,
        // and it never scrolls away with the transcript.
        if !self.state.approvals().is_empty() || self.state.input().is_some() {
            egui::TopBottomPanel::bottom("cards")
                .frame(egui::Frame::NONE.inner_margin(egui::Margin::symmetric(0, 6)))
                .show_inside(ui, |ui| self.cards_ui(ui));
        }

        egui::CentralPanel::default()
            .frame(egui::Frame::NONE)
            .show_inside(ui, |ui| self.transcript_ui(ui));

        self.state.set_draft(draft);
        // Enter sends on a hardware keyboard, Shift+Enter keeps a newline; the
        // on-screen keyboard inserts a newline, so the button stays the path.
        let enter = composer_response.is_some_and(|response| response.has_focus())
            && ctx.input(|input| input.key_pressed(egui::Key::Enter) && !input.modifiers.shift);
        if send_now || enter {
            self.submit();
        }
        if stop_now {
            if let Some(id) = self.state.begin_cancel() {
                let ticket = self.state.issue();
                self.pending += 1;
                self.send_command(Command::Cancel { ticket, id });
            }
        }
    }

    /// Arrow keys move the selection when no text field has focus, which is
    /// A pending answer request: one card per approval, one for the question.
    ///
    /// Nothing here answers on its own. A card disappears only when the daemon
    /// reports it resolved, or when this user's own click succeeded, and an id
    /// already settled never comes back.
    fn cards_ui(&mut self, ui: &mut egui::Ui) {
        let width = ui.available_width().min(760.0);
        let mut hits: Vec<(String, egui::Rect)> = Vec::new();
        ui.horizontal(|ui| {
            ui.add_space(((ui.available_width() - width) / 2.0).max(0.0));
            ui.vertical(|ui| {
                ui.set_width(width);
                if let Some(note) = self.state.card_note() {
                    ui.label(egui::RichText::new(note).size(11.5).color(theme::WARNING));
                }

                let approvals = self.state.approvals().to_vec();
                for card in approvals {
                    let busy = self.approvals_in_flight.contains(&card.approval_id);
                    let mut decision = None;
                    theme::card(ui, theme::DANGER.gamma_multiply(0.18), |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            ui.label(
                                egui::RichText::new("APPROVAL")
                                    .size(10.0)
                                    .strong()
                                    .color(theme::DANGER),
                            );
                            if !card.risk.is_empty() {
                                theme::chip(ui, theme::DANGER, &card.risk);
                            }
                            ui.label(
                                egui::RichText::new(&card.tool)
                                    .size(11.0)
                                    .color(theme::MUTED),
                            );
                        });
                        ui.label(
                            egui::RichText::new(&card.summary)
                                .size(13.0)
                                .color(theme::TEXT),
                        );
                        if let Some(diff) = card.diff.as_deref() {
                            ui.add(
                                egui::Label::new(egui::RichText::new(diff).monospace().size(11.0))
                                    .wrap(),
                            );
                        }
                        ui.horizontal(|ui| {
                            for (label, choice) in [
                                ("Approve", "approve"),
                                ("Deny", "deny"),
                                ("Always", "always"),
                            ] {
                                let response = ui.add_enabled(
                                    !busy,
                                    egui::Button::new(label).min_size(egui::vec2(96.0, 36.0)),
                                );
                                hits.push((
                                    format!("{choice}:{}", card.approval_id),
                                    response.rect,
                                ));
                                if response.clicked() {
                                    decision = Some(choice);
                                }
                            }
                        });
                    });
                    if let Some(choice) = decision {
                        self.answer_approval(&card.approval_id, choice);
                    }
                    ui.add_space(6.0);
                }

                if let Some(card) = self.state.input().cloned() {
                    let busy = self.inputs_in_flight.contains(&card.input_id);
                    let mut send = false;
                    let mut answer_hits: Vec<(String, egui::Rect)> = Vec::new();
                    theme::card(ui, theme::ACCENT_SOFT, |ui| {
                        ui.set_width(ui.available_width());
                        ui.label(
                            egui::RichText::new("QUESTION")
                                .size(10.0)
                                .strong()
                                .color(theme::ACCENT),
                        );
                        for question in &card.questions {
                            if !question.header.is_empty() {
                                ui.label(
                                    egui::RichText::new(&question.header)
                                        .size(12.0)
                                        .strong()
                                        .color(theme::TEXT),
                                );
                            }
                            ui.label(
                                egui::RichText::new(&question.text)
                                    .size(13.0)
                                    .color(theme::TEXT),
                            );
                            let picked = self
                                .input_answers
                                .get(&question.id)
                                .and_then(|values| values.first())
                                .cloned();
                            for option in &question.options {
                                let chosen = picked.as_deref() == Some(option.label.as_str());
                                let response = ui.selectable_label(
                                    chosen,
                                    egui::RichText::new(&option.label).size(13.0),
                                );
                                answer_hits.push((
                                    format!("option:{}:{}", question.id, option.label),
                                    response.rect,
                                ));
                                if response.clicked() {
                                    self.input_answers
                                        .insert(question.id.clone(), vec![option.label.clone()]);
                                    send = true;
                                }
                            }
                        }
                        ui.horizontal(|ui| {
                            let response = ui.add_enabled(
                                !busy,
                                egui::Button::new("Send answer").min_size(egui::vec2(120.0, 36.0)),
                            );
                            answer_hits
                                .push((format!("send-answer:{}", card.input_id), response.rect));
                            if response.clicked() {
                                send = true;
                            }
                        });
                    });
                    hits.extend(answer_hits);
                    // A choice answers immediately: the model is blocked, so
                    // waiting for a second tap would only confuse.
                    if send && !busy {
                        let answers: serde_json::Value = self
                            .input_answers
                            .iter()
                            .map(|(id, values)| (id.clone(), serde_json::json!(values)))
                            .collect::<serde_json::Map<_, _>>()
                            .into();
                        self.answer_input(&card.input_id, answers);
                    }
                }
            });
        });
        self.card_hits = hits;
    }

    fn answer_approval(&mut self, approval_id: &str, decision: &str) {
        // One answer per card: a double tap while the first is in flight must
        // not send a second, which the daemon would treat as a stale retry.
        if !self.approvals_in_flight.insert(approval_id.to_string()) {
            return;
        }
        let Some(id) = self.state.session_id() else {
            self.approvals_in_flight.remove(approval_id);
            return;
        };
        self.pending += 1;
        self.answers_sent += 1;
        self.send_command(Command::Approve {
            id,
            approval_id: approval_id.to_string(),
            decision: decision.to_string(),
        });
    }

    fn answer_input(&mut self, input_id: &str, answers: serde_json::Value) {
        if !self.inputs_in_flight.insert(input_id.to_string()) {
            return;
        }
        let Some(id) = self.state.session_id() else {
            self.inputs_in_flight.remove(input_id);
            return;
        };
        self.pending += 1;
        self.answers_sent += 1;
        self.send_command(Command::Answer {
            id,
            input_id: input_id.to_string(),
            answers,
        });
    }

    /// exactly what a handheld D-pad emits.
    fn handle_dpad(&mut self, ctx: &egui::Context) {
        if self.state.sessions().is_empty() {
            return;
        }
        let focused_text = ctx.memory(|memory| memory.focused().is_some());
        if focused_text {
            return;
        }
        let step = ctx.input(|input| {
            if input.key_pressed(egui::Key::ArrowDown) {
                1
            } else if input.key_pressed(egui::Key::ArrowUp) {
                -1
            } else {
                0
            }
        });
        if step != 0 && self.state.step_selection(step) {
            if let Some(index) = self.state.selected_index() {
                self.open(index);
            }
        }
    }
}

impl eframe::App for AndroidApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.draw(ctx);
    }
}

impl AndroidApp {
    /// The whole frame. Kept separate from [`eframe::App::update`] so a test can
    /// drive a real layout with a plain [`egui::Context`] and inspect the rects
    /// the form controls actually received.
    pub fn draw(&mut self, ctx: &egui::Context) {
        self.ctx = ctx.clone();
        self.drain(ctx);
        // Realtime reads run only while the Sessions page shows an open thread;
        // the tick itself re-checks both and does nothing otherwise.
        if self.screen == Screen::Sessions {
            self.poll_tick(ctx);
        }
        self.handle_dpad(ctx);
        // The settings page can change text size or density; the style is only
        // rebuilt when that pair actually differs, so a steady frame stays free.
        let appearance = (self.prefs.text_scale(), self.prefs.compact());
        // Re-applied when the pair changes *or* when the installed style no
        // longer matches it: a replaced `Context` starts from the default style,
        // so trusting the cached pair alone would leave the window at 11 pt.
        let installed = ctx
            .style()
            .text_styles
            .get(&egui::TextStyle::Body)
            .map(|font| font.size)
            .unwrap_or_default();
        let wanted = BODY_POINT_SIZE * appearance.0;
        if self.applied_appearance != Some(appearance) || (installed - wanted).abs() > 0.01 {
            apply_appearance(ctx, appearance.0, appearance.1);
            self.applied_appearance = Some(appearance);
        }
        // Pixels decoded since the last frame become textures here: this is the
        // only place with a `Context`, and the upload must be on the render
        // thread. Without it a finished image could never reach the transcript.
        self.harvest_media(ctx);
        if self.media.in_flight_len() > 0 {
            // A decode is still running; one more frame picks it up.
            ctx.request_repaint_after(Duration::from_millis(50));
        }

        let screen = ctx.screen_rect();
        let usable = layout::apply_insets(
            Area::new(screen.min.x, screen.min.y, screen.width(), screen.height()),
            safe_insets(),
        );
        let want = layout::for_viewport(usable.w, usable.h);
        if self.last_mode != Some(want.mode) {
            self.last_mode = Some(want.mode);
            self.rail_open = want.rail_on_start;
        }

        // One thin rail carries the three destinations on a wide screen; a
        // compact screen puts the same three at the bottom, where a thumb can
        // reach them, and every page keeps its own title and back affordance.
        let wide = want.mode == Mode::TwoPane;
        if wide {
            egui::SidePanel::left("nav")
                .resizable(false)
                .exact_width(164.0)
                .frame(
                    egui::Frame::new()
                        .fill(theme::SURFACE)
                        .inner_margin(egui::Margin::symmetric(10, 12)),
                )
                .show(ctx, |ui| self.nav_rail(ui));
        }

        // Page title row: the destination name, the live connection chip and the
        // one action that page offers. The Sessions page adds the thread's own
        // title in its content pane, so a reader never has to guess context.
        egui::TopBottomPanel::top("title")
            .frame(
                egui::Frame::NONE
                    .fill(theme::BG)
                    .inner_margin(egui::Margin::symmetric(14, 10)),
            )
            .show(ctx, |ui| self.title_bar(ui, wide));

        if !wide {
            egui::TopBottomPanel::bottom("nav")
                .frame(
                    egui::Frame::new()
                        .fill(theme::SURFACE)
                        .inner_margin(egui::Margin::symmetric(8, 6)),
                )
                .show(ctx, |ui| self.nav_bar(ui));
        }

        match self.screen {
            Screen::Connections => {
                egui::CentralPanel::default().show(ctx, |ui| {
                    egui::ScrollArea::vertical()
                        .id_salt("connections")
                        .auto_shrink([false, false])
                        .show(ui, |ui| self.connections(ui));
                });
            }
            Screen::Settings => {
                egui::CentralPanel::default().show(ctx, |ui| {
                    egui::ScrollArea::vertical()
                        .id_salt("settings")
                        .auto_shrink([false, false])
                        .show(ui, |ui| self.settings(ui));
                });
            }
            Screen::Sessions => match want.mode {
                Mode::TwoPane => {
                    egui::SidePanel::left("threads")
                        .resizable(true)
                        .default_width((usable.w * 0.26).clamp(200.0, 300.0))
                        .frame(
                            egui::Frame::NONE
                                .fill(theme::SURFACE)
                                .inner_margin(egui::Margin::symmetric(10, 10)),
                        )
                        .show(ctx, |ui| self.rail(ui));
                    egui::CentralPanel::default().show(ctx, |ui| self.chat(ui, ctx));
                }
                Mode::Compact => {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        if self.rail_open {
                            self.rail(ui);
                        } else {
                            self.chat(ui, ctx);
                        }
                    });
                }
            },
        }

        // Idle frames do no work: a repaint is only requested while a reply is
        // expected, never on a timer.
    }
}

/// Whether the thread list is drawn at all.
///
/// Before the first connect it holds nothing, so it is not created: the connect
/// form then owns the full width, which is what keeps the token field on
/// screen. `rail_open` only decides between rail and chat in compact mode.
fn rail_visible(connection: Connection, mode: Mode, rail_open: bool) -> bool {
    connection == Connection::Ready && (mode == Mode::TwoPane || rail_open)
}

fn worker_loop(commands: Receiver<Command>, replies: Sender<Reply>) {
    let mut client: Option<RemoteClient> = None;
    while let Ok(command) = commands.recv() {
        match command {
            Command::Connect {
                ticket,
                endpoint,
                credential,
            } => {
                let result = match RemoteClient::new(&endpoint, &credential) {
                    Ok(built) => {
                        client = Some(built);
                        Ok(())
                    }
                    Err(error) => Err(error.to_string()),
                };
                if replies.send(Reply::Connected { ticket, result }).is_err() {
                    return;
                }
            }
            Command::List { ticket } => {
                let result = match client.as_ref() {
                    Some(client) => client.list_sessions().map_err(|error| error.to_string()),
                    None => Err("not connected".to_string()),
                };
                if replies.send(Reply::Sessions { ticket, result }).is_err() {
                    return;
                }
            }
            Command::Load { ticket, id } => {
                let result = match client.as_ref() {
                    Some(client) => client.load_session(&id).map_err(|error| error.to_string()),
                    None => Err("not connected".to_string()),
                };
                if replies.send(Reply::Thread { ticket, result }).is_err() {
                    return;
                }
            }
            Command::Send { id, text } => {
                let result = match client.as_ref() {
                    Some(client) => client
                        .send_prompt(&id, &text)
                        .map_err(|error| error.to_string()),
                    None => Err("not connected".to_string()),
                };
                if replies.send(Reply::Sent { result }).is_err() {
                    return;
                }
            }
            Command::Poll {
                id,
                after_seq,
                baseline,
            } => {
                let result = match client.as_ref() {
                    Some(client) => {
                        let seeded = if baseline {
                            // Seed from the newest page: the transcript itself
                            // just came from a full load, so only the card slots
                            // and the sequence watermark are missing.
                            client.latest_tail(&id).map(|mut tail| {
                                // A card raised before the newest page is not in
                                // it, so ask for the pending list as well. A
                                // daemon without the method leaves the seed as
                                // it is.
                                if let Ok(pending) = client.pending_approvals(&id) {
                                    for card in pending {
                                        let seen = tail.events.iter().any(|held| {
                                            matches!(
                                                held,
                                                crate::remote::TailEvent::Approval(existing)
                                                    if existing.approval_id == card.approval_id
                                            )
                                        });
                                        if !seen {
                                            tail.events
                                                .push(crate::remote::TailEvent::Approval(card));
                                        }
                                    }
                                }
                                tail
                            })
                        } else {
                            client.poll_tail(&id, after_seq)
                        };
                        seeded.map_err(|error| error.to_string())
                    }
                    None => Err("not connected".to_string()),
                };
                if replies
                    .send(Reply::Tail {
                        id,
                        baseline,
                        result,
                    })
                    .is_err()
                {
                    return;
                }
            }
            Command::Approve {
                id,
                approval_id,
                decision,
            } => {
                let result = match client.as_ref() {
                    Some(client) => client
                        .approve(&id, &approval_id, &decision)
                        .map_err(|error| error.to_string()),
                    None => Err("not connected".to_string()),
                };
                if replies
                    .send(Reply::Approved {
                        approval_id,
                        result,
                    })
                    .is_err()
                {
                    return;
                }
            }
            Command::Answer {
                id,
                input_id,
                answers,
            } => {
                let result = match client.as_ref() {
                    Some(client) => client
                        .answer(&id, &input_id, answers)
                        .map_err(|error| error.to_string()),
                    None => Err("not connected".to_string()),
                };
                if replies.send(Reply::Answered { input_id, result }).is_err() {
                    return;
                }
            }
            Command::Cancel { ticket, id } => {
                let result = match client.as_ref() {
                    Some(client) => client.cancel_turn(&id).map_err(|error| error.to_string()),
                    None => Err("not connected".to_string()),
                };
                if replies.send(Reply::Cancelled { ticket, result }).is_err() {
                    return;
                }
            }
            Command::Create { ticket, name } => {
                let result = match client.as_ref() {
                    Some(client) => client
                        .create_session(&name)
                        .map_err(|error| error.to_string()),
                    None => Err("not connected".to_string()),
                };
                if replies.send(Reply::Created { ticket, result }).is_err() {
                    return;
                }
            }
            Command::Models { ticket } => {
                let result = match client.as_ref() {
                    Some(client) => client.models().map_err(|error| error.to_string()),
                    None => Err("not connected".to_string()),
                };
                if replies.send(Reply::Models { ticket, result }).is_err() {
                    return;
                }
            }
            Command::SetModel { id, model } => {
                let result = match client.as_ref() {
                    Some(client) => client
                        .set_model(&id, &model)
                        .map_err(|error| error.to_string()),
                    None => Err("not connected".to_string()),
                };
                if replies.send(Reply::ModelSet { result }).is_err() {
                    return;
                }
            }
            Command::Disconnect => client = None,
        }
    }
}

/// A short name for an attachment that is still decoding.
///
/// The path is the user's own text and can be long or private, so only the
/// file name is shown; a blob has no name and says so.
fn attachment_label(attachment: &crate::media::Attachment) -> String {
    if let Some(blob) = attachment.blob.as_deref().filter(|blob| !blob.is_empty()) {
        return format!("blob {}", &blob[..blob.len().min(8)]);
    }
    let name = std::path::Path::new(&attachment.path)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned());
    match name {
        Some(name) if !name.is_empty() => name,
        _ if !attachment.mime.is_empty() => attachment.mime.clone(),
        _ => "image".to_string(),
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wide_landscape_handheld_starts_with_the_rail_open() {
        let want = layout::for_viewport(800.0, 400.0);
        assert_eq!(want.mode, Mode::TwoPane);
        assert!(want.rail_on_start);
    }

    #[test]
    fn a_portrait_phone_starts_on_the_chat() {
        let want = layout::for_viewport(400.0, 800.0);
        assert_eq!(want.mode, Mode::Compact);
        assert!(!want.rail_on_start);
    }

    #[test]
    fn the_app_starts_disconnected_with_no_secret_on_screen() {
        let mut app = AndroidApp::new();
        assert_eq!(app.state.connection(), Connection::Disconnected);
        assert!(app.state.masked_token().is_empty());
        assert!(app.credential_field.is_empty());
        // The worker thread must not outlive the app: taking the sender away
        // ends `worker_loop`, which returns when the channel closes.
        assert!(app.commands.take().is_some(), "the worker is running");
    }

    /// Lay out one real frame at `w`×`h` egui points with Settings open, and
    /// return the rect each connect-form control received.
    ///
    /// The form lives on the Settings page now, so the page is opened the way a
    /// user opens it — through `open_settings` — rather than by faking state the
    /// shell would never reach.
    fn form_rects(app: &mut AndroidApp, w: f32, h: f32) -> (egui::Rect, egui::Rect) {
        // The connection form lives on the Connections destination now.
        app.goto(Screen::Connections);
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(w, h),
            )),
            ..Default::default()
        };
        // Two passes: the first measures, the second re-lays out with the sizes
        // the widgets reported, which is what the real loop does.
        for _ in 0..2 {
            let _ = ctx.run(input.clone(), |ctx| app.draw(ctx));
        }
        let address = ctx
            .read_response(egui::Id::new(ADDRESS_FIELD))
            .map(|response| response.rect)
            .expect("the address field is laid out");
        let token = ctx
            .read_response(egui::Id::new(TOKEN_FIELD))
            .map(|response| response.rect)
            .expect("the token field is laid out");
        (address, token)
    }

    /// The handheld's main panel: 1920×1080 at 312 dpi is 984×553 points. Both
    /// fields must be fully inside that, on their own rows.
    #[test]
    fn both_connect_fields_stay_inside_a_landscape_handheld_screen() {
        let mut app = AndroidApp::new();
        let (w, h) = (984.0, 553.0);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(w, h));
        let (address, token) = form_rects(&mut app, w, h);
        for (name, rect) in [("address", address), ("token", token)] {
            assert!(rect.width() > 40.0, "{name} is {rect:?}");
            assert!(rect.height() > 8.0, "{name} is {rect:?}");
            assert!(
                rect.left() >= screen.left() && rect.right() <= screen.right(),
                "{name} runs off the screen horizontally: {rect:?} in {screen:?}"
            );
            assert!(
                rect.top() >= screen.top() && rect.bottom() <= screen.bottom(),
                "{name} runs off the screen vertically: {rect:?} in {screen:?}"
            );
        }
        // Separate rows: the token must sit below the address, never beside it.
        assert!(
            token.top() >= address.bottom(),
            "fields share a row: address {address:?}, token {token:?}"
        );
    }

    /// A soft keyboard can leave a few hundred points of height; the form has to
    /// stay reachable there instead of being clipped away.
    #[test]
    fn the_connect_form_survives_a_soft_keyboard_sized_window() {
        let mut app = AndroidApp::new();
        let (address, token) = form_rects(&mut app, 984.0, 260.0);
        assert!(address.width() > 40.0, "{address:?}");
        assert!(token.width() > 40.0, "{token:?}");
        assert!(address.right() <= 984.0, "{address:?}");
        assert!(token.right() <= 984.0, "{token:?}");
    }

    /// The rail holds threads, so before the first connect it must not be drawn:
    /// on the connect screen it only costs width and hides the token field.
    #[test]
    fn the_rail_is_only_drawn_after_connecting() {
        assert!(!rail_visible(Connection::Disconnected, Mode::TwoPane, true));
        assert!(!rail_visible(Connection::Connecting, Mode::TwoPane, true));
        assert!(!rail_visible(Connection::Failed, Mode::TwoPane, true));
        assert!(rail_visible(Connection::Ready, Mode::TwoPane, false));
        // Compact keeps the toggle: the rail is a layer over the chat.
        assert!(rail_visible(Connection::Ready, Mode::Compact, true));
        assert!(!rail_visible(Connection::Ready, Mode::Compact, false));
    }

    /// The token is masked in the field itself, and never persisted.
    #[test]
    fn the_token_field_is_masked_and_not_persisted() {
        let mut app = AndroidApp::new();
        app.credential_field = "secret-value".to_string();
        assert!(!app.reveal_credential, "masked by default");
        let _ = form_rects(&mut app, 984.0, 553.0);

        // A first run shows no address at all; a remembered address wins
        // because it is not a secret. Either way no token is prefilled — that
        // is the rule this test exists for.
        let fresh = AndroidApp::new();
        assert_eq!(
            fresh.endpoint_field,
            initial_endpoint(remembered_endpoint())
        );
        // The remembered address is a process global that another test may have
        // set, so this only checks the rule that no *credential* is carried —
        // "a fresh run has no address" is the pure-function test below.
        assert!(fresh.credential_field.is_empty(), "no prefilled secret");
        assert!(fresh.state.masked_token().is_empty());
    }

    /// A fresh install starts with an **empty** address: there is no default
    /// host to guess at, and the wired endpoint is gone.
    #[test]
    fn a_fresh_install_has_no_default_endpoint() {
        assert_eq!(initial_endpoint(None), "");
        // A remembered address is still honoured; it is not a secret.
        assert_eq!(
            initial_endpoint(Some("https://pc.example".to_string())),
            "https://pc.example"
        );
    }

    /// `main.rs` hands the window builder this exact signature; a change to it
    /// would break the Android entry point at link time only.
    #[test]
    fn the_entry_point_keeps_the_expected_signature() {
        let creator: fn(&eframe::CreationContext<'_>) -> Box<dyn eframe::App> = create_app;
        let _ = creator;
    }

    /// Every string a frame drew, walking the shape list including groups.
    fn drawn_text(shapes: &[egui::epaint::ClippedShape]) -> String {
        fn walk(shape: &egui::epaint::Shape, out: &mut String) {
            match shape {
                egui::epaint::Shape::Text(text) => {
                    out.push_str(&text.galley.job.text);
                    out.push('\n');
                }
                egui::epaint::Shape::Vec(items) => {
                    for item in items {
                        walk(item, out);
                    }
                }
                _ => {}
            }
        }
        let mut out = String::new();
        for clipped in shapes {
            walk(&clipped.shape, &mut out);
        }
        out
    }

    /// Rects painted with a texture. egui draws an `Image` as a textured
    /// rectangle; the mesh only exists after tessellation, so counting meshes in
    /// the shape list finds nothing even when the picture is on screen.
    fn textured_rects(shapes: &[egui::epaint::ClippedShape]) -> usize {
        fn walk(shape: &egui::epaint::Shape) -> usize {
            match shape {
                egui::epaint::Shape::Rect(rect)
                    if rect.brush.as_ref().is_some_and(|brush| {
                        brush.fill_texture_id != egui::TextureId::default()
                    }) =>
                {
                    1
                }
                egui::epaint::Shape::Vec(items) => items.iter().map(walk).sum(),
                _ => 0,
            }
        }
        shapes.iter().map(|clipped| walk(&clipped.shape)).sum()
    }

    /// The real draw path, offscreen: a Chinese row with inline math and one
    /// protocol-shaped image must reach the screen as text, math rows and an
    /// uploaded texture. Parsing the module alone would pass while nothing drew.
    #[test]
    fn the_transcript_draws_math_and_a_fixture_image_offscreen() {
        const PNG_3X2: &str = "iVBORw0KGgoAAAANSUhEUgAAAAMAAAACCAIAAAASFvFNAAAAHElEQVR4nGP4z8DA8J+BgeE/4///DNyicvsCRABB8QZdRox9gAAAAABJRU5ErkJggg==";
        let mut app = AndroidApp::new();
        app.state
            .begin_connect("http://127.0.0.1:7421", "fake-token")
            .expect("the form accepts an address and a token");
        app.state.connected();
        let ticket = app.state.issue();
        app.state.apply_sessions(
            ticket,
            vec![
                SessionRow::new("s1", "会话一"),
                SessionRow::new("s2", "会话二"),
            ],
        );
        let ticket = app.state.issue();
        app.state.apply_thread(
            ticket,
            vec![
                MessageRow::new("user", "设 $x^2$ 为平方。").with_images(vec![
                    crate::media::Attachment {
                        path: "shot.png".into(),
                        mime: "image/png".into(),
                        data: PNG_3X2.into(),
                        blob: None,
                        bytes: None,
                    },
                ]),
                MessageRow::new("assistant", "好的，中文回复。"),
            ],
        );

        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(984.0, 553.0),
            )),
            ..Default::default()
        };
        // The decode runs on a worker thread: draw until the texture lands.
        let mut output = None;
        for _ in 0..200 {
            output = Some(ctx.run(input.clone(), |ctx| app.draw(ctx)));
            if !app.textures.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let output = output.expect("at least one frame");

        // 1. The math split exists and kept the prose around it.
        let blocks = &app.math_blocks[0];
        assert!(
            blocks.iter().any(|block| matches!(block, Block::Inline(_))),
            "inline math was not laid out: {blocks:?}"
        );
        assert!(
            blocks
                .iter()
                .any(|block| matches!(block, Block::Text(text) if text.contains("为平方"))),
            "the prose around the formula was dropped: {blocks:?}"
        );

        // 2. The image decoded and was uploaded.
        assert_eq!(app.textures.len(), 1, "one attachment, one texture");

        // 3. The frame itself carried the Chinese text and a mesh.
        let text = drawn_text(&output.shapes);
        assert!(
            text.contains("为平方"),
            "prose missing from the frame: {text}"
        );
        assert!(text.contains("中文回复"), "Chinese reply missing: {text}");
        assert!(
            textured_rects(&output.shapes) >= 1,
            "no textured rectangle was painted for the image"
        );
        assert!(
            !output.textures_delta.set.is_empty(),
            "the decoded image never reached the renderer"
        );

        // 4. A session switch drops the previous transcript's caches.
        assert!(app.state.select(1), "the second session is selectable");
        let _ = ctx.run(input, |ctx| app.draw(ctx));
        assert!(
            app.textures.is_empty(),
            "a texture from the old thread survived the switch"
        );
        assert_eq!(
            app.cached.as_ref().map(|(session, _)| session.as_str()),
            Some("s2")
        );
    }

    /// The bundled fonts are Latin-only, so this proves the platform face is
    /// really installed and covers the characters a Chinese transcript needs —
    /// not merely that the installer returned `true`.
    #[test]
    fn the_cjk_font_covers_chinese_transcript_text() {
        // The bug this fixes: egui's bundled faces are Latin-only. Proving that
        // keeps the test meaningful even on a host with no CJK font installed.
        let stock = egui::Context::default();
        let _ = stock.run(egui::RawInput::default(), |_| {});
        let body = egui::FontId::proportional(15.0);
        assert!(
            !stock.fonts(|fonts| fonts.has_glyphs(&body, "修复中文")),
            "the bundled fonts suddenly cover Chinese; check whether a CJK face is now bundled"
        );

        let ctx = egui::Context::default();
        if !install_cjk_font(&ctx) {
            eprintln!("no system CJK font on this host; coverage not asserted");
            return;
        }
        // Fonts are built during the first pass, so lay out one frame first.
        let _ = ctx.run(egui::RawInput::default(), |_| {});
        for sample in [
            "修复中文显示",
            "会话名与正文",
            "，。：；！？】",
            "ASCII mixed 中文 42",
        ] {
            let covered = ctx.fonts(|fonts| fonts.has_glyphs(&body, sample));
            assert!(covered, "the CJK face does not cover {sample:?}");
        }
    }

    /// A Chinese transcript must also *lay out* inside a handheld pane: a font
    /// that resolves every glyph but measures too wide pushes the text off the
    /// edge just as badly as a missing one.
    #[test]
    fn a_chinese_transcript_wraps_inside_the_handheld_pane() {
        let ctx = egui::Context::default();
        if !install_cjk_font(&ctx) {
            return;
        }
        let _ = ctx.run(egui::RawInput::default(), |_| {});
        // 984 pt wide pane, minus the 10 pt inset on each side.
        let wrap = 964.0;
        let body = egui::FontId::proportional(15.0);
        let text = "修复掌机上的中文显示：会话名与正文都需要可读，标点也要正常，\
                    ASCII 与 中文 mixed 42 不能互相挤坏。";
        let galley =
            ctx.fonts(|fonts| fonts.layout(text.to_string(), body, egui::Color32::WHITE, wrap));
        assert!(galley.rows.len() >= 1, "the text produced no rows");
        assert!(
            galley.rect.width() <= wrap + 0.5,
            "the wrapped galley is {} wide, over the {wrap} pt pane",
            galley.rect.width()
        );
        assert!(
            galley.rect.height() > 0.0,
            "a laid-out Chinese paragraph must have height"
        );
        // Every character must be accounted for, so no glyph silently dropped.
        let laid_out: usize = galley.rows.iter().map(|row| row.glyphs.len()).sum();
        assert_eq!(
            laid_out,
            text.chars().filter(|c| *c != '\n').count(),
            "some characters were dropped during layout"
        );
    }

    #[test]
    fn insets_published_by_the_integration_shrink_the_usable_area() {
        set_safe_insets(Insets {
            left: 12.0,
            top: 24.0,
            right: 12.0,
            bottom: 48.0,
        });
        let narrowed = layout::apply_insets(Area::new(0.0, 0.0, 800.0, 400.0), safe_insets());
        assert_eq!(narrowed.w, 776.0);
        assert_eq!(narrowed.h, 328.0);
    }

    /// Drain replies until nothing is in flight, including the follow-up
    /// requests that a reply can trigger (list → open, send → refresh).
    fn settle(app: &mut AndroidApp, ctx: &egui::Context) {
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        loop {
            app.drain(ctx);
            if app.pending == 0 {
                // Give a reply that landed right after the counter hit zero a
                // chance to arrive before declaring the flow finished.
                std::thread::sleep(Duration::from_millis(25));
                app.drain(ctx);
                if app.pending == 0 {
                    return;
                }
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the mock daemon did not settle"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// The whole first-run path against a loopback mock: address and token,
    /// pick a session, read its transcript, send a prompt, refresh. The fake
    /// token exists only in this process and nothing here touches a real daemon.
    #[test]
    fn the_app_connects_lists_opens_sends_and_refreshes_against_a_mock_daemon() {
        use std::io::{BufRead, BufReader, Read, Write as _};
        use std::net::TcpListener;
        use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
        use std::sync::{Arc, Mutex};

        let listener = TcpListener::bind("127.0.0.1:0").expect("loopback bind");
        let port = listener.local_addr().expect("addr").port();
        listener.set_nonblocking(true).expect("nonblocking accept");
        let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let seen_server = Arc::clone(&seen);
        let stop_server = Arc::clone(&stop);
        let mock = std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + Duration::from_secs(20);
            while !stop_server.load(AtomicOrdering::Relaxed) && std::time::Instant::now() < deadline
            {
                let stream = match listener.accept() {
                    Ok((stream, _)) => stream,
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    Err(_) => break,
                };
                let mut reader = BufReader::new(stream.try_clone().expect("clone"));
                let mut head = String::new();
                let mut length = 0usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    if let Some(rest) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = rest.trim().parse().unwrap_or(0);
                    }
                    head.push_str(&line);
                    if line == "\r\n" {
                        break;
                    }
                }
                let mut body = vec![0u8; length];
                let _ = reader.read_exact(&mut body);
                let request: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
                let method = request
                    .get("method")
                    .and_then(|value| value.as_str())
                    .unwrap_or_default()
                    .to_string();
                seen_server
                    .lock()
                    .expect("seen")
                    .push(format!("{method}\n{}", head.to_ascii_lowercase()));
                let result = match method.as_str() {
                    "session.list" => serde_json::json!({
                        "sessions": [
                            {"id": "s1", "name": "first"},
                            {"id": "s2", "name": "second"}
                        ]
                    }),
                    "session.attach" => serde_json::json!({
                        "events": [
                            {"seq": 1, "kind": "user_message", "payload": {"text": "hi"}},
                            {"seq": 2, "kind": "assistant_message", "payload": {"text": "hello"}}
                        ]
                    }),
                    "prompt.submit" => serde_json::json!({"turn_id": "t1", "queued": false}),
                    _ => serde_json::json!({}),
                };
                let reply =
                    serde_json::json!({"jsonrpc": "2.0", "id": 1, "result": result}).to_string();
                let mut stream = stream;
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                    reply.len(),
                    reply
                );
            }
        });

        let mut app = AndroidApp::new();
        app.endpoint_field = format!("http://127.0.0.1:{port}");
        app.credential_field = "fake-token-for-tests".to_string();
        let ctx = egui::Context::default();

        // Address plus token, then the automatic list and the first transcript.
        app.connect();
        assert_eq!(app.state.connection(), Connection::Connecting);
        assert!(
            app.credential_field.is_empty(),
            "the field is cleared at send"
        );
        settle(&mut app, &ctx);
        assert_eq!(app.state.connection(), Connection::Ready);
        assert_eq!(app.state.sessions().len(), 2);
        assert_eq!(
            app.state.selected().map(|row| row.title.as_str()),
            Some("first")
        );
        assert_eq!(app.state.messages().len(), 2);
        assert!(app.state.messages()[1].from_user() == false);

        // Pick the other session and read it.
        app.open(1);
        settle(&mut app, &ctx);
        assert_eq!(app.state.selected().map(|row| row.id.as_str()), Some("s2"));
        assert_eq!(app.state.messages().len(), 2);

        // Send, then the follow-up refresh that shows the new turn.
        app.state.set_draft("ship it");
        app.submit();
        settle(&mut app, &ctx);
        assert!(!app.state.sending());
        assert_eq!(app.state.status(), "sent");

        // A manual refresh keeps the selection and reloads without duplicating.
        app.refresh(true);
        settle(&mut app, &ctx);
        assert_eq!(app.state.sessions().len(), 2);
        assert_eq!(app.state.selected().map(|row| row.id.as_str()), Some("s2"));

        stop.store(true, AtomicOrdering::Relaxed);
        let _ = mock.join();
        let seen = seen.lock().expect("seen").clone();
        let calls: Vec<&str> = seen
            .iter()
            .map(|entry| entry.split('\n').next().unwrap_or_default())
            .collect();
        assert!(calls.contains(&"session.list"), "{calls:?}");
        assert!(calls.contains(&"session.attach"), "{calls:?}");
        assert!(calls.contains(&"prompt.submit"), "{calls:?}");
        assert!(
            seen.iter()
                .all(|entry| entry.contains("authorization: bearer fake-token-for-tests")),
            "every request must carry the token: {seen:?}"
        );
    }

    /// Lay out `frames` real frames at `w`×`h` and return the last one.
    fn frame(app: &mut AndroidApp, w: f32, h: f32, frames: usize) -> egui::FullOutput {
        let ctx = egui::Context::default();
        app.ctx = ctx.clone();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(w, h),
            )),
            ..Default::default()
        };
        let mut last = None;
        for _ in 0..frames {
            last = Some(ctx.run(input.clone(), |ctx| app.draw(ctx)));
        }
        last.expect("at least one frame")
    }

    /// Press at the centre of the last frame's rect for that widget.
    fn click(app: &mut AndroidApp, rect: egui::Rect, w: f32, h: f32) {
        let pos = rect.center();
        let ctx = app.ctx.clone();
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
        let _ = ctx.run(input, |ctx| app.draw(ctx));
    }

    /// One wheel gesture over a point, laid out as a real frame.
    fn wheel(app: &mut AndroidApp, at: egui::Pos2, dy: f32, w: f32, h: f32) {
        let ctx = app.ctx.clone();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(w, h),
            )),
            events: vec![
                egui::Event::PointerMoved(at),
                egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: egui::vec2(0.0, dy),
                    modifiers: egui::Modifiers::default(),
                },
            ],
            ..Default::default()
        };
        let _ = ctx.run(input, |ctx| app.draw(ctx));
    }

    /// A thread long enough to overflow a 553 pt transcript.
    fn long_thread_app(w: f32, h: f32) -> AndroidApp {
        let mut app = AndroidApp::new();
        app.state
            .begin_connect("http://127.0.0.1:7421", "fake-token")
            .expect("credentials");
        app.state.connected();
        let ticket = app.state.issue();
        app.state
            .apply_sessions(ticket, vec![SessionRow::new("s1", "Release checklist")]);
        let ticket = app.state.issue();
        let mut rows = Vec::new();
        for index in 0..30 {
            rows.push(MessageRow::new(
                "user",
                format!("step {index}: check the build"),
            ));
            rows.push(MessageRow::new(
                "assistant",
                format!("step {index} looks fine; the diff is small and the tests pass."),
            ));
        }
        app.state.apply_thread(ticket, rows);
        let _ = frame(&mut app, w, h, 3);
        app
    }

    /// Reading history must survive a refresh. This is the failure the follow
    /// rule exists for: a reader who scrolled up is not dragged back to the
    /// bottom when new turns arrive, and reaching the bottom re-arms following.
    #[test]
    fn scrolling_up_keeps_the_reader_while_new_turns_arrive() {
        let (w, h) = (984.0, 553.0);
        let mut app = long_thread_app(w, h);
        assert!(app.follow_tail, "a fresh thread follows the newest turn");
        assert!(
            app.last_max_offset > 200.0,
            "the fixture must overflow: {}",
            app.last_max_offset
        );

        // Scroll up over the transcript, the way a thumb drag does.
        let at = app.transcript_hit.center();
        for _ in 0..4 {
            wheel(&mut app, at, 260.0, w, h);
            let _ = frame(&mut app, w, h, 1);
        }
        assert!(
            app.last_offset < app.last_max_offset - 50.0,
            "the wheel did not move the reader: {} / {}",
            app.last_offset,
            app.last_max_offset
        );
        assert!(!app.follow_tail, "scrolling up must take over following");
        let reading_at = app.last_offset;

        // A turn lands while the reader is up in the history.
        let ticket = app.state.issue();
        let mut rows: Vec<MessageRow> = (0..30)
            .flat_map(|index| {
                [
                    MessageRow::new("user", format!("step {index}: check the build")),
                    MessageRow::new(
                        "assistant",
                        format!("step {index} looks fine; the diff is small and the tests pass."),
                    ),
                ]
            })
            .collect();
        rows.push(MessageRow::new(
            "assistant",
            "final answer: the release is ready.",
        ));
        app.state.apply_thread(ticket, rows);
        let output = frame(&mut app, w, h, 3);

        assert!(!app.follow_tail, "the new turn re-armed following");
        assert!(
            (app.last_offset - reading_at).abs() < 40.0,
            "the view jumped from {reading_at} to {}",
            app.last_offset
        );
        let text = drawn_text(&output.shapes);
        assert!(
            !text.contains("final answer"),
            "the newest turn was forced into view: {text}"
        );
    }

    /// A thread that fits entirely keeps following: nothing to scroll to.
    #[test]
    fn a_short_thread_stays_at_the_bottom() {
        let (w, h) = (984.0, 553.0);
        let mut app = connected_app(w, h);
        assert!(app.follow_tail);
        let at = app.transcript_hit.center();
        wheel(&mut app, at, 300.0, w, h);
        assert!(
            app.follow_tail,
            "a transcript with no overflow has nothing to scroll away from"
        );
    }

    /// A handheld-shaped app with one thread and two messages, already drawing.
    fn connected_app(w: f32, h: f32) -> AndroidApp {
        let mut app = AndroidApp::new();
        app.state
            .begin_connect("http://127.0.0.1:7421", "fake-token")
            .expect("the form accepts an address and a credential");
        app.state.connected();
        let ticket = app.state.issue();
        app.state.apply_sessions(
            ticket,
            vec![
                SessionRow::new("s1", "会话一"),
                SessionRow::new("s2", "会话二"),
            ],
        );
        let ticket = app.state.issue();
        app.state.apply_thread(
            ticket,
            vec![
                MessageRow::new("user", "帮我看看这段代码"),
                MessageRow::new("assistant", "好的，先看入口。"),
            ],
        );
        let _ = frame(&mut app, w, h, 2);
        app
    }

    /// The workbench: the top bar names the product and offers one Settings
    /// entry, and pressing it opens the page where the connection form lives.
    #[test]
    fn the_settings_entry_opens_the_connection_page_and_returns() {
        let (w, h) = (984.0, 553.0);
        let mut app = connected_app(w, h);
        assert_eq!(app.screen, Screen::Sessions);

        let settings = app.settings_hit;
        assert!(
            settings.width() > 10.0,
            "no Settings affordance: {settings:?}"
        );
        assert!(
            settings.right() <= w && settings.bottom() <= h,
            "Settings sits off screen: {settings:?}"
        );
        click(&mut app, settings, w, h);
        assert_eq!(app.screen, Screen::Settings);
        // The click was handled after this frame's top bar was already laid
        // out, so the Settings chrome (and its Back rect) appears one frame
        // later, exactly as it does on the device.
        let _ = frame(&mut app, w, h, 1);

        // Settings carries appearance, not the connection form: the address
        // field belongs to the Connections destination.
        let text = drawn_text(&frame(&mut app, w, h, 1).shapes);
        assert!(text.contains("text size"), "{text}");
        assert!(
            !text.contains("credential"),
            "the connection form is still duplicated on Settings: {text}"
        );

        // Back returns to the threads, and the transcript is drawn again.
        let back = app.back_hit;
        assert!(back.width() > 10.0, "no back affordance: {back:?}");
        click(&mut app, back, w, h);
        assert_eq!(app.screen, Screen::Sessions);
        let output = frame(&mut app, w, h, 2);
        let text = drawn_text(&output.shapes);
        assert!(text.contains("帮我看看这段代码"), "{text}");
        assert!(text.contains("会话一"), "{text}");
    }

    /// Landscape splits into the rail and the conversation; both are drawn and
    /// neither control runs off the screen.
    #[test]
    fn landscape_shows_the_rail_beside_the_conversation() {
        let (w, h) = (984.0, 553.0);
        let mut app = connected_app(w, h);
        assert_eq!(app.last_mode, Some(Mode::TwoPane));

        let output = frame(&mut app, w, h, 2);
        let text = drawn_text(&output.shapes);
        assert!(text.contains("会话一"), "the rail is missing: {text}");
        assert!(
            text.contains("好的，先看入口"),
            "the chat is missing: {text}"
        );
        let search = app
            .ctx
            .read_response(egui::Id::new(SEARCH_FIELD))
            .map(|response| response.rect)
            .expect("the search field is laid out");
        assert!(
            search.right() <= w,
            "the search field overflows: {search:?}"
        );
        assert!(search.width() > 40.0, "{search:?}");
    }

    /// A soft keyboard leaves a few hundred points: the chat still fits, the
    /// composer stays reachable, and nothing is clipped horizontally.
    #[test]
    fn a_keyboard_sized_window_keeps_the_conversation_usable() {
        let (w, h) = (984.0, 260.0);
        let mut app = connected_app(w, h);
        let output = frame(&mut app, w, h, 2);
        let text = drawn_text(&output.shapes);
        assert!(text.contains("好的，先看入口"), "{text}");

        let panes = app.last_mode;
        assert_eq!(panes, Some(Mode::TwoPane));
        let back = app.settings_hit;
        assert!(
            back.right() <= w && back.bottom() <= h,
            "the top bar overflows at this height: {back:?}"
        );
        // The composer has a stable id now, so "reachable" is measurable: it
        // must be on screen, wide enough to type in, and above the bottom edge.
        let composer = app
            .ctx
            .read_response(egui::Id::new(COMPOSER_FIELD))
            .map(|response| response.rect)
            .expect("the composer is laid out");
        assert!(composer.width() > 120.0, "composer is {composer:?}");
        assert!(composer.height() > 20.0, "composer is {composer:?}");
        assert!(
            composer.right() <= w && composer.bottom() <= h,
            "the composer runs off a keyboard-sized window: {composer:?}"
        );
    }

    /// Compact (portrait) navigation: the chat is the landing page, the rail is
    /// a layer the ☰ toggle opens, and both keep the composer on screen.
    #[test]
    fn compact_mode_switches_between_list_and_chat() {
        let (w, h) = (420.0, 820.0);
        let mut app = connected_app(w, h);
        assert_eq!(app.last_mode, Some(Mode::Compact));

        let chat_only = frame(&mut app, w, h, 2);
        let text = drawn_text(&chat_only.shapes);
        assert!(text.contains("好的，先看入口"), "chat missing: {text}");
        assert!(
            !text.contains("THREADS"),
            "the rail starts closed in compact mode: {text}"
        );
        let composer = app
            .ctx
            .read_response(egui::Id::new(COMPOSER_FIELD))
            .map(|response| response.rect)
            .expect("composer");
        assert!(
            composer.right() <= w && composer.bottom() <= h,
            "{composer:?}"
        );

        // Opening the layer shows the list, still inside the same window.
        app.rail_open = true;
        let list = frame(&mut app, w, h, 2);
        let text = drawn_text(&list.shapes);
        assert!(text.contains("THREADS"), "{text}");
        assert!(text.contains("会话一") && text.contains("会话二"), "{text}");
        let search = app
            .ctx
            .read_response(egui::Id::new(SEARCH_FIELD))
            .map(|response| response.rect)
            .expect("search");
        assert!(search.right() <= w, "{search:?}");
    }

    /// Settings holds appearance and about; Connections holds the server list
    /// and the one address/credential form. Neither duplicates the other.
    #[test]
    fn the_settings_page_groups_connection_and_appearance() {
        let (w, h) = (984.0, 553.0);
        let mut app = connected_app(w, h);
        app.open_settings();
        let output = frame(&mut app, w, h, 2);
        let text = drawn_text(&output.shapes);
        assert!(text.contains("appearance"), "{text}");
        for needle in ["text size", "compact density", "Restore defaults"] {
            assert!(text.contains(needle), "missing {needle}: {text}");
        }

        // The connection form is one destination away, and it is complete.
        app.goto(Screen::Connections);
        let output = frame(&mut app, w, h, 2);
        let text = drawn_text(&output.shapes);
        assert!(text.contains("SERVERS"), "{text}");
        for needle in ["address", "credential", "Connect"] {
            assert!(text.contains(needle), "missing {needle}: {text}");
        }
        for id in [ADDRESS_FIELD, TOKEN_FIELD] {
            let rect = app
                .ctx
                .read_response(egui::Id::new(id))
                .map(|response| response.rect)
                .expect("field is laid out on Connections");
            assert!(rect.width() > 100.0, "{id} is {rect:?}");
            assert!(rect.right() <= w, "{id} runs off: {rect:?}");
            assert!(rect.bottom() <= h, "{id} runs off the bottom: {rect:?}");
        }
    }

    /// Rasterise the app's own tessellated meshes into an RGBA image: no
    /// screenshot tool, no device, and no separate crate. Text comes from the
    /// egui font atlas, so the picture shows the real glyphs and layout.
    fn rasterise(
        ctx: &egui::Context,
        output: &egui::FullOutput,
        w: usize,
        h: usize,
    ) -> image::RgbaImage {
        let mut canvas =
            image::RgbaImage::from_pixel(w as u32, h as u32, image::Rgba([14, 16, 20, 255]));
        let atlas = ctx.fonts(|fonts| fonts.image());
        let atlas_px: Vec<egui::Color32> = atlas.srgba_pixels(None).collect();
        let aw = atlas.size[0];
        let sample = |uv: egui::Pos2| -> egui::Color32 {
            let x = (uv.x * aw as f32).floor().clamp(0.0, (aw - 1) as f32) as usize;
            let y = (uv.y * atlas.size[1] as f32)
                .floor()
                .clamp(0.0, (atlas.size[1] - 1) as f32) as usize;
            atlas_px
                .get(y * aw + x)
                .copied()
                .unwrap_or(egui::Color32::TRANSPARENT)
        };
        for clipped in ctx.tessellate(output.shapes.clone(), 1.0) {
            let egui::epaint::Primitive::Mesh(mesh) = clipped.primitive else {
                continue;
            };
            // Only the font atlas exists in this offscreen frame; any other
            // texture would be a decoded image, which the fixture does not load.
            if mesh.texture_id != egui::TextureId::Managed(0) {
                continue;
            }
            let clip = clipped.clip_rect;
            let clip_x0 = (clip.min.x * 1.0).floor().max(0.0) as i64;
            let clip_y0 = (clip.min.y * 1.0).floor().max(0.0) as i64;
            let clip_x1 = (clip.max.x * 1.0).ceil().min(w as f32) as i64;
            let clip_y1 = (clip.max.y * 1.0).ceil().min(h as f32) as i64;
            for tri in mesh.indices.chunks_exact(3) {
                let v = [
                    mesh.vertices[tri[0] as usize],
                    mesh.vertices[tri[1] as usize],
                    mesh.vertices[tri[2] as usize],
                ];
                let min_x = v
                    .iter()
                    .map(|p| p.pos.x)
                    .fold(f32::INFINITY, f32::min)
                    .floor() as i64;
                let max_x = v
                    .iter()
                    .map(|p| p.pos.x)
                    .fold(f32::NEG_INFINITY, f32::max)
                    .ceil() as i64;
                let min_y = v
                    .iter()
                    .map(|p| p.pos.y)
                    .fold(f32::INFINITY, f32::min)
                    .floor() as i64;
                let max_y = v
                    .iter()
                    .map(|p| p.pos.y)
                    .fold(f32::NEG_INFINITY, f32::max)
                    .ceil() as i64;
                let area = (v[1].pos - v[0].pos).x * (v[2].pos - v[0].pos).y
                    - (v[2].pos - v[0].pos).x * (v[1].pos - v[0].pos).y;
                if area.abs() < 1e-6 {
                    continue;
                }
                for py in min_y.max(clip_y0)..=max_y.min(clip_y1 - 1) {
                    for px in min_x.max(clip_x0)..=max_x.min(clip_x1 - 1) {
                        let p = egui::pos2(px as f32 + 0.5, py as f32 + 0.5);
                        let w0 = ((v[1].pos - p).x * (v[2].pos - p).y
                            - (v[2].pos - p).x * (v[1].pos - p).y)
                            / area;
                        let w1 = ((v[2].pos - p).x * (v[0].pos - p).y
                            - (v[0].pos - p).x * (v[2].pos - p).y)
                            / area;
                        let w2 = 1.0 - w0 - w1;
                        if w0 < -0.001 || w1 < -0.001 || w2 < -0.001 {
                            continue;
                        }
                        let uv = egui::pos2(
                            v[0].uv.x * w0 + v[1].uv.x * w1 + v[2].uv.x * w2,
                            v[0].uv.y * w0 + v[1].uv.y * w1 + v[2].uv.y * w2,
                        );
                        let texel = sample(uv);
                        let colour = egui::Color32::from_rgba_premultiplied(
                            (v[0].color.r() as f32 * w0
                                + v[1].color.r() as f32 * w1
                                + v[2].color.r() as f32 * w2) as u8,
                            (v[0].color.g() as f32 * w0
                                + v[1].color.g() as f32 * w1
                                + v[2].color.g() as f32 * w2) as u8,
                            (v[0].color.b() as f32 * w0
                                + v[1].color.b() as f32 * w1
                                + v[2].color.b() as f32 * w2) as u8,
                            (v[0].color.a() as f32 * w0
                                + v[1].color.a() as f32 * w1
                                + v[2].color.a() as f32 * w2) as u8,
                        );
                        let src = egui::Color32::from_rgba_premultiplied(
                            (texel.r() as u16 * colour.r() as u16 / 255) as u8,
                            (texel.g() as u16 * colour.g() as u16 / 255) as u8,
                            (texel.b() as u16 * colour.b() as u16 / 255) as u8,
                            (texel.a() as u16 * colour.a() as u16 / 255) as u8,
                        );
                        let dst = canvas.get_pixel_mut(px as u32, py as u32);
                        let a = src.a() as u32;
                        for (channel, value) in dst.0.iter_mut().zip([src.r(), src.g(), src.b()]) {
                            *channel =
                                (value as u32 + (*channel as u32 * (255 - a) / 255)).min(255) as u8;
                        }
                        dst.0[3] = 255;
                    }
                }
            }
        }
        canvas
    }

    /// The actual workbench frame — the same `draw` the device runs — rendered
    /// offscreen with fake sessions into the repository preview. This is not a
    /// mockup: every pixel comes from the app's own layout and font atlas.
    #[test]
    fn the_workspace_frame_renders_to_a_decodable_png() {
        let (w, h) = (984.0, 553.0);
        let mut app = connected_app(w, h);
        app.state.set_draft("先看这张图的公式 $x^2$");
        let output = frame(&mut app, w, h, 3);
        let image = rasterise(&app.ctx, &output, w as usize, h as usize);
        assert_eq!(image.dimensions(), (984, 553));

        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join(".eix")
            .join("figures");
        std::fs::create_dir_all(&dir).expect("figures dir");
        let path = dir.join("eix-android-workspace.png");
        image.save(&path).expect("save png");

        let decoded = image::open(&path).expect("the preview decodes");
        assert_eq!(decoded.width(), 984);
        assert_eq!(decoded.height(), 553);
        // Real UI, not a flat fill: count distinct colours.
        let distinct: std::collections::HashSet<[u8; 4]> =
            decoded.to_rgba8().pixels().map(|p| p.0).collect();
        assert!(distinct.len() > 24, "only {} colours drew", distinct.len());
    }

    /// The v3 chat destination exactly as the device draws it: navigation rail,
    /// thread list, titled transcript, fixed composer. English fixture data so
    /// the structure reads at a glance; rendered from the app's own layout and
    /// font atlas, not a mockup.
    #[test]
    fn the_v3_chat_frame_renders_to_a_decodable_png() {
        let (w, h) = (984.0, 553.0);
        let mut app = AndroidApp::new();
        app.state
            .begin_connect("http://127.0.0.1:7421", "fake-token")
            .expect("credentials");
        app.state.connected();
        let ticket = app.state.issue();
        app.state.apply_sessions(
            ticket,
            vec![
                SessionRow::new("s1", "Refactor the auth flow"),
                SessionRow::new("s2", "Deploy the staging cluster"),
                SessionRow::new("s3", "Audit dependency licences"),
            ],
        );
        let ticket = app.state.issue();
        app.state.apply_thread(
            ticket,
            vec![
                MessageRow::new("user", "Where does the refresh token get rotated?"),
                MessageRow::new(
                    "assistant",
                    "In `auth::rotate`, right after the exchange succeeds.\n\n\
                     The old token is revoked in the same transaction, so a \
                     crash cannot leave both of them valid.",
                ),
            ],
        );
        app.state.set_draft("Show the retry path");
        let output = frame(&mut app, w, h, 3);
        assert_eq!(app.last_mode, Some(Mode::TwoPane));

        let image = rasterise(&app.ctx, &output, w as usize, h as usize);
        assert_eq!(image.dimensions(), (984, 553));
        let figures = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join(".eix")
            .join("figures");
        std::fs::create_dir_all(&figures).expect("figures dir");
        let path = figures.join("eix-android-v3-chat.png");
        image.save(&path).expect("save png");

        let decoded = image::open(&path).expect("the preview decodes");
        assert_eq!((decoded.width(), decoded.height()), (984, 553));
        let distinct: std::collections::HashSet<[u8; 4]> =
            decoded.to_rgba8().pixels().map(|p| p.0).collect();
        assert!(distinct.len() > 24, "only {} colours drew", distinct.len());

        // The frame carries the three destinations, the list and the thread.
        let text = drawn_text(&output.shapes);
        for needle in [
            "Connections",
            "Sessions",
            "Settings",
            "Refactor the auth flow",
            "Deploy the staging cluster",
            "rotate",
        ] {
            assert!(text.contains(needle), "missing {needle:?}: {text}");
        }
    }

    /// Typing in the rail's search narrows the list without moving the open
    /// thread: the selection is an index, and filtering never reorders.
    #[test]
    fn the_local_search_filters_without_changing_the_selection() {
        let (w, h) = (984.0, 553.0);
        let mut app = connected_app(w, h);
        app.open(1);
        assert_eq!(app.state.selected().map(|row| row.id.as_str()), Some("s2"));

        app.search = "会话一".to_string();
        let output = frame(&mut app, w, h, 2);
        assert_eq!(
            app.state.selected().map(|row| row.id.as_str()),
            Some("s2"),
            "filtering must not move the selection"
        );
        let text = drawn_text(&output.shapes);
        assert!(text.contains("会话一"), "{text}");
        // The open thread's name still appears once, in the chat title; the
        // *rail* must not draw it as a row, so the filtered-out row would make
        // it appear twice.
        assert_eq!(
            text.matches("会话二").count(),
            1,
            "the filtered row is still drawn in the rail: {text}"
        );
    }
    /// The settings page shows the appearance controls, and a choice reaches the
    /// *installed* egui style on the next frame. Storing the value while the
    /// window kept its old font would look like the slider did nothing.
    #[test]
    fn the_appearance_settings_reach_the_style_and_survive_a_restart() {
        let (w, h) = (984.0, 553.0);
        let dir = std::env::temp_dir().join(format!(
            "eix-appearance-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let mut app = connected_app(w, h);
        app.prefs = preferences::Preferences::load_from(&dir);

        // The controls exist on the settings page.
        app.open_settings();
        let output = frame(&mut app, w, h, 2);
        let text = drawn_text(&output.shapes);
        assert!(text.contains("appearance"), "{text}");
        assert!(text.contains("text size"), "{text}");
        assert!(text.contains("compact density"), "{text}");
        assert!(text.contains("Restore defaults"), "{text}");

        // A change lands in the real style on the next frame, not just in the
        // preferences struct.
        assert!(app.prefs.set_text_scale(1.4));
        assert!(app.prefs.set_compact(true));
        let _ = frame(&mut app, w, h, 1);
        let body = app.ctx.style().text_styles[&egui::TextStyle::Body].size;
        assert!((body - 15.0 * 1.4).abs() < 0.01, "body {body}");
        assert_eq!(
            app.ctx.style().spacing.item_spacing,
            egui::vec2(6.0, 5.0),
            "compact density did not tighten spacing"
        );

        // Restoring defaults moves both fields and the style back.
        assert!(app.prefs.restore_defaults());
        let _ = frame(&mut app, w, h, 1);
        let style = app.ctx.style();
        assert_eq!(style.text_styles[&egui::TextStyle::Body].size, 15.0);
        assert_eq!(style.spacing.item_spacing, egui::vec2(8.0, 8.0));
        assert!(!app.prefs.compact());

        // And a saved choice survives a cold start.
        app.prefs.set_text_scale(1.25);
        app.prefs.set_compact(true);
        app.prefs.save().expect("save");
        let reloaded = preferences::Preferences::load_from(&dir);
        assert_eq!(reloaded.text_scale(), 1.25);
        assert!(reloaded.compact());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Picking a saved server fills the address field and drops the previous
    /// server's secret: one endpoint's token must never travel to another.
    #[test]
    fn choosing_a_saved_server_fills_the_address_and_drops_the_old_secret() {
        let (w, h) = (984.0, 553.0);
        let dir = std::env::temp_dir().join(format!(
            "eix-profiles-ui-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch dir");

        let mut app = connected_app(w, h);
        app.profiles = profiles::Profiles::load_from(&dir);
        let id = app
            .profiles
            .add("desk", "https://pc.example")
            .expect("a profile is accepted");
        // A secret typed for the server that is currently connected must never
        // survive the switch to another one.
        app.credential_field = "typed-for-the-old-server".to_string();
        // The server list lives on Connections now.
        app.goto(Screen::Connections);
        let _ = frame(&mut app, w, h, 2);

        let rect = app
            .profiles
            .use_hits()
            .iter()
            .find(|(row, _)| row == &id)
            .map(|(_, rect)| *rect)
            .expect("the row drew a use button");
        assert!(rect.width() > 4.0 && rect.height() > 4.0, "{rect:?}");
        assert!(
            rect.right() <= w && rect.bottom() <= h,
            "the use button sits off the page: {rect:?}"
        );

        click(&mut app, rect, w, h);
        assert_eq!(app.endpoint_field, "https://pc.example");
        assert!(
            app.credential_field.is_empty(),
            "the previous endpoint's secret was carried over"
        );
        assert!(
            app.state.status().contains("desk"),
            "{}",
            app.state.status()
        );

        // The chosen row sorts first, and the choice outlives the process.
        assert_eq!(app.profiles.ordered()[0].id, id);
        app.profiles.save().expect("save");
        let reloaded = profiles::Profiles::load_from(&dir);
        assert_eq!(reloaded.ordered()[0].id, id);
        assert_eq!(
            reloaded.get(&id).map(|row| row.address.as_str()),
            Some("https://pc.example")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The connections page — saved servers, the form, appearance — rendered by
    /// the same `draw` the device runs, with fake profiles. Actual UI, not a
    /// mockup: every pixel comes from the app's own layout and font atlas.
    #[test]
    fn the_connections_page_renders_to_a_decodable_png() {
        let (w, h) = (984.0, 553.0);
        let dir = std::env::temp_dir().join(format!(
            "eix-connections-png-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch dir");

        let mut app = connected_app(w, h);
        app.profiles = profiles::Profiles::load_from(&dir);
        let id = app
            .profiles
            .add("desk (https)", "https://pc.example")
            .expect("a profile is accepted");
        app.profiles.select(&id);
        // The server list lives on Connections, not Settings.
        app.goto(Screen::Connections);
        let output = frame(&mut app, w, h, 3);

        let image = rasterise(&app.ctx, &output, w as usize, h as usize);
        assert_eq!(image.dimensions(), (984, 553));

        let figures = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join(".eix")
            .join("figures");
        std::fs::create_dir_all(&figures).expect("figures dir");
        let path = figures.join("eix-android-v3-connections.png");
        image.save(&path).expect("save png");

        let decoded = image::open(&path).expect("the preview decodes");
        assert_eq!(decoded.width(), 984);
        assert_eq!(decoded.height(), 553);
        let distinct: std::collections::HashSet<[u8; 4]> =
            decoded.to_rgba8().pixels().map(|p| p.0).collect();
        assert!(distinct.len() > 24, "only {} colours drew", distinct.len());

        // The frame really is the Connections page: the destination label, the
        // fake profile and its address, and both ways in.
        let text = drawn_text(&output.shapes);
        for needle in ["Connections", "desk (https)", "pc.example", "Add server"] {
            assert!(text.contains(needle), "missing {needle:?}: {text}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// One approval card: text and options render, one tap answers once, a
    /// replayed event cannot ask again, and a resolved card leaves the screen.
    #[test]
    fn an_approval_card_answers_exactly_once() {
        use crate::remote::ApprovalCard;
        let (w, h) = (984.0, 553.0);
        let mut app = connected_app(w, h);
        let card = ApprovalCard {
            approval_id: "a1".to_string(),
            tool: "exec_command".to_string(),
            summary: "run the test suite".to_string(),
            risk: "high".to_string(),
            diff: None,
            seq: 5,
        };
        app.push_approval_for_test(card.clone());
        let output = frame(&mut app, w, h, 2);
        let text = drawn_text(&output.shapes);
        assert!(text.contains("run the test suite"), "{text}");
        assert!(text.contains("Approve") && text.contains("Deny"), "{text}");

        // The card sits above the composer and both stay inside the window: a
        // card that pushed the input field off the bottom would block the very
        // turn it is waiting on.
        let approve = app
            .card_hits
            .iter()
            .find(|(key, _)| key == "approve:a1")
            .map(|(_, rect)| *rect)
            .expect("the approve button is laid out");
        assert!(approve.bottom() <= h, "{approve:?}");
        assert!(
            approve.bottom() <= app.composer_hit.top(),
            "the card ate the composer: card {approve:?}, composer {:?}",
            app.composer_hit
        );
        assert!(app.composer_hit.bottom() <= h, "{:?}", app.composer_hit);

        // A second tap while the first is in flight must not send again.
        app.answer_approval("a1", "approve");
        app.answer_approval("a1", "approve");
        assert_eq!(app.answers_sent, 1, "the card answered more than once");

        // The daemon settles it: the card goes, and a replay stays gone.
        app.state.resolve_approval("a1");
        app.push_approval_for_test(card);
        let output = frame(&mut app, w, h, 2);
        let text = drawn_text(&output.shapes);
        assert!(
            !text.contains("run the test suite"),
            "a settled card came back: {text}"
        );
    }

    /// A turn that arrives without any refresh appears, and a reader who
    /// scrolled up is not dragged to the bottom by it.
    #[test]
    fn realtime_turns_append_without_moving_a_rolled_up_reader() {
        use crate::remote::{Message, Tail, TailEvent};
        let (w, h) = (984.0, 553.0);
        let mut app = long_thread_app(w, h);
        let at = app.transcript_hit.center();
        for _ in 0..4 {
            wheel(&mut app, at, 260.0, w, h);
            let _ = frame(&mut app, w, h, 1);
        }
        assert!(!app.follow_tail);
        let reading_at = app.last_offset;

        app.apply_tail(
            "s1",
            Tail {
                events: vec![TailEvent::Message(Message {
                    role: "assistant".to_string(),
                    text: "streamed answer lands now".to_string(),
                    images: Vec::new(),
                })],
                max_seq: 999,
                has_more: false,
            },
            false,
        );
        let output = frame(&mut app, w, h, 2);
        assert_eq!(app.poll_after_seq, 999, "the watermark must advance");
        assert!(
            (app.last_offset - reading_at).abs() < 40.0,
            "the view jumped from {reading_at} to {}",
            app.last_offset
        );

        // At the bottom, the same arrival is shown without a refresh.
        app.follow_tail = true;
        app.apply_tail(
            "s1",
            Tail {
                events: vec![TailEvent::Message(Message {
                    role: "assistant".to_string(),
                    text: "visible at the tail".to_string(),
                    images: Vec::new(),
                })],
                max_seq: 1000,
                has_more: false,
            },
            false,
        );
        let output = frame(&mut app, w, h, 2);
        let text = drawn_text(&output.shapes);
        assert!(text.contains("visible at the tail"), "{text}");
    }

    /// A card belongs to the thread that raised it: switching clears it, so a
    /// tap can never answer another session's request.
    #[test]
    fn switching_threads_clears_the_card_and_the_caches() {
        use crate::remote::{ApprovalCard, InputCard, Question};
        let (w, h) = (984.0, 553.0);
        let mut app = connected_app(w, h);
        app.push_approval_for_test(ApprovalCard {
            approval_id: "a2".to_string(),
            tool: "write".to_string(),
            summary: "edit a file".to_string(),
            risk: String::new(),
            diff: None,
            seq: 7,
        });
        app.push_input_for_test(InputCard {
            input_id: "q1".to_string(),
            questions: vec![Question {
                id: "q".to_string(),
                header: "pick".to_string(),
                text: "which branch?".to_string(),
                options: Vec::new(),
            }],
            seq: 8,
        });
        app.open(1);
        assert!(app.state.approvals().is_empty());
        assert!(app.state.input().is_none());
        // The per-thread caches are rebuilt by the next frame, not by the click.
        let _ = frame(&mut app, w, h, 2);
        assert!(
            app.cached.is_none() || app.cached.as_ref().map(|(id, _)| id.as_str()) == Some("s2")
        );
    }

    /// One incremental read against a real socket: the baseline page, then a
    /// newer page the daemon pushes. The new turn must reach the screen with no
    /// manual refresh at all.
    #[test]
    fn a_daemon_push_reaches_the_transcript_without_a_refresh() {
        use std::io::{BufRead, BufReader, Read, Write as _};
        use std::net::TcpListener;
        use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
        use std::sync::Arc;

        let listener = TcpListener::bind("127.0.0.1:0").expect("loopback bind");
        let port = listener.local_addr().expect("addr").port();
        listener.set_nonblocking(true).expect("nonblocking accept");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_server = Arc::clone(&stop);
        let mock = std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + Duration::from_secs(20);
            while !stop_server.load(AtomicOrdering::Relaxed) && std::time::Instant::now() < deadline
            {
                let stream = match listener.accept() {
                    Ok((stream, _)) => stream,
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    Err(_) => break,
                };
                let mut reader = BufReader::new(stream.try_clone().expect("clone"));
                let mut length = 0usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    if let Some(rest) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = rest.trim().parse().unwrap_or(0);
                    }
                    if line == "\r\n" {
                        break;
                    }
                }
                let mut body = vec![0u8; length];
                let _ = reader.read_exact(&mut body);
                let request: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
                let method = request
                    .get("method")
                    .and_then(|value| value.as_str())
                    .unwrap_or_default()
                    .to_string();
                let params = request.get("params").cloned().unwrap_or_default();
                let result = match method.as_str() {
                    "session.list" => serde_json::json!({
                        "sessions": [{"id": "s1", "name": "live"}]
                    }),
                    "session.attach" => serde_json::json!({
                        "events": [
                            {"seq": 1, "kind": "user_message", "payload": {"text": "hi"}},
                            {"seq": 2, "kind": "assistant_message", "payload": {"text": "hello"}}
                        ]
                    }),
                    // The seed asks for the newest page; the increment asks for
                    // everything past the watermark and gets the pushed turn.
                    "session.events" => {
                        if params.get("before_seq").is_some() {
                            serde_json::json!({
                                "events": [
                                    {"seq": 1, "kind": "user_message", "payload": {"text": "hi"}},
                                    {"seq": 2, "kind": "assistant_message", "payload": {"text": "hello"}}
                                ],
                                "has_more": false
                            })
                        } else {
                            serde_json::json!({
                                "events": [
                                    {"seq": 3, "kind": "assistant_message",
                                     "payload": {"text": "pushed without a refresh"}}
                                ],
                                "has_more": false
                            })
                        }
                    }
                    "approval.list" => serde_json::json!({"approvals": []}),
                    _ => serde_json::json!({}),
                };
                let reply =
                    serde_json::json!({"jsonrpc": "2.0", "id": 1, "result": result}).to_string();
                let mut stream = stream;
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                    reply.len(),
                    reply
                );
            }
        });

        let (w, h) = (984.0, 553.0);
        let mut app = AndroidApp::new();
        app.endpoint_field = format!("http://127.0.0.1:{port}");
        app.credential_field = "fake-token-for-tests".to_string();
        let ctx = egui::Context::default();
        app.connect();
        settle(&mut app, &ctx);
        assert_eq!(app.state.messages().len(), 2);

        // Seed the watermark from the newest page.
        app.poll_at = Some(Instant::now());
        app.poll_tick(&ctx);
        settle(&mut app, &ctx);
        assert_eq!(app.poll_after_seq, 2, "the seed read set the watermark");

        // The daemon's next page arrives; nothing here calls `refresh`.
        app.poll_at = Some(Instant::now());
        app.poll_tick(&ctx);
        settle(&mut app, &ctx);
        assert_eq!(app.poll_after_seq, 3);
        let output = frame(&mut app, w, h, 2);
        let text = drawn_text(&output.shapes);
        assert!(
            text.contains("pushed without a refresh"),
            "the pushed turn never reached the screen: {text}"
        );

        stop.store(true, AtomicOrdering::Relaxed);
        let _ = mock.join();
    }

    /// The approval card page, rendered by the same `draw` the device runs, with
    /// fake cards. Actual UI, not a mockup: every pixel comes from the app's own
    /// layout and font atlas.
    #[test]
    fn the_approval_card_renders_to_a_decodable_png() {
        use crate::remote::ApprovalCard;
        let (w, h) = (984.0, 553.0);
        let mut app = connected_app(w, h);
        app.push_approval_for_test(ApprovalCard {
            approval_id: "a1".to_string(),
            tool: "apply_patch".to_string(),
            summary: "write the retry helper into crates/eixd/src/http.rs".to_string(),
            risk: "high".to_string(),
            diff: Some(
                "--- a/crates/eixd/src/http.rs\n+++ b/crates/eixd/src/http.rs\n@@ -1,2 +1,3 @@\n use std::io;\n+use std::time::Duration;".to_string(),
            ),
            seq: 5,
        });
        let output = frame(&mut app, w, h, 3);
        let image = rasterise(&app.ctx, &output, w as usize, h as usize);
        assert_eq!(image.dimensions(), (984, 553));

        let figures = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join(".eix")
            .join("figures");
        std::fs::create_dir_all(&figures).expect("figures dir");
        let path = figures.join("eix-android-v4-approvals.png");
        image.save(&path).expect("save png");

        let decoded = image::open(&path).expect("the preview decodes");
        assert_eq!((decoded.width(), decoded.height()), (984, 553));
        let distinct: std::collections::HashSet<[u8; 4]> =
            decoded.to_rgba8().pixels().map(|p| p.0).collect();
        assert!(distinct.len() > 24, "only {} colours drew", distinct.len());

        // The frame really carries the card and all three decisions.
        let text = drawn_text(&output.shapes);
        for needle in [
            "APPROVAL",
            "apply_patch",
            "write the retry helper",
            "Approve",
            "Deny",
            "Always",
        ] {
            assert!(text.contains(needle), "missing {needle:?}: {text}");
        }
        // A frame that drew the card never answered it on its own.
        assert_eq!(app.answers_sent, 0, "drawing the card answered it");
    }

    /// A loopback JSON-RPC stub that answers by method and records what it saw.
    ///
    /// The fake token lives only in this process; nothing here reaches a real daemon.
    fn spawn_mock<F>(
        answer: F,
    ) -> (
        String,
        std::sync::Arc<std::sync::Mutex<Vec<(String, serde_json::Value, String)>>>,
        std::sync::Arc<std::sync::atomic::AtomicBool>,
        std::thread::JoinHandle<()>,
    )
    where
        F: Fn(&str, &serde_json::Value) -> serde_json::Value + Send + 'static,
    {
        use std::io::{BufRead, BufReader, Read, Write as _};
        use std::net::TcpListener;
        use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
        use std::sync::{Arc, Mutex};

        let listener = TcpListener::bind("127.0.0.1:0").expect("loopback bind");
        let port = listener.local_addr().expect("addr").port();
        listener.set_nonblocking(true).expect("nonblocking accept");
        let seen = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let seen_server = Arc::clone(&seen);
        let stop_server = Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + Duration::from_secs(20);
            while !stop_server.load(AtomicOrdering::Relaxed) && std::time::Instant::now() < deadline
            {
                let stream = match listener.accept() {
                    Ok((stream, _)) => stream,
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    Err(_) => break,
                };
                let mut reader = BufReader::new(stream.try_clone().expect("clone"));
                let mut head = String::new();
                let mut length = 0usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    if let Some(rest) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = rest.trim().parse().unwrap_or(0);
                    }
                    head.push_str(&line);
                    if line == "\r\n" {
                        break;
                    }
                }
                let mut body = vec![0u8; length];
                let _ = reader.read_exact(&mut body);
                let request: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
                let method = request
                    .get("method")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let params = request
                    .get("params")
                    .cloned()
                    .unwrap_or(serde_json::Value::Null);
                seen_server
                    .lock()
                    .expect("seen")
                    // The lower-cased head is kept so a test can assert that an
                    // `authorization` header was sent without printing its value.
                    .push((method.clone(), params.clone(), head.to_ascii_lowercase()));
                let result = answer(&method, &params);
                let reply =
                    serde_json::json!({"jsonrpc": "2.0", "id": 1, "result": result}).to_string();
                let mut stream = stream;
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                    reply.len(),
                    reply
                );
            }
        });
        (format!("http://127.0.0.1:{port}"), seen, stop, handle)
    }

    fn connect_to(app: &mut AndroidApp, base: &str, ctx: &egui::Context) {
        app.endpoint_field = base.to_string();
        app.credential_field = "fake-token-for-tests".to_string();
        app.connect();
        settle(app, ctx);
        assert_eq!(app.state.connection(), Connection::Ready);
        // Realtime polling is not what these cases exercise.
        app.poll_at = None;
    }

    fn calls(
        seen: &std::sync::Arc<std::sync::Mutex<Vec<(String, serde_json::Value, String)>>>,
        method: &str,
    ) -> Vec<serde_json::Value> {
        seen.lock()
            .expect("seen")
            .iter()
            .filter(|(seen_method, _, _)| seen_method == method)
            .map(|(_, params, _)| params.clone())
            .collect()
    }

    /// Whether every recorded request carried a bearer `authorization` header.
    fn all_requests_authorized(
        seen: &std::sync::Arc<std::sync::Mutex<Vec<(String, serde_json::Value, String)>>>,
    ) -> bool {
        let seen = seen.lock().expect("seen");
        !seen.is_empty()
            && seen
                .iter()
                .all(|(_, _, head)| head.contains("authorization: bearer "))
    }

    /// A running row shows Stop; pressing it sends exactly one `prompt.cancel`,
    /// and the button goes away once the daemon says the turn is idle.
    #[test]
    fn stop_shows_only_while_running_and_cancels_once() {
        let (base, seen, stop, handle) = spawn_mock(|method, _params| match method {
            "session.list" => serde_json::json!({
                "sessions": [{"id": "s1", "name": "run", "status": "running"}]
            }),
            "session.attach" | "session.events" => serde_json::json!({
                "events": [{"seq": 1, "kind": "user_message", "payload": {"text": "hi"}}]
            }),
            "approval.list" => serde_json::json!({"approvals": []}),
            "prompt.cancel" => serde_json::json!({"cancelled": true}),
            _ => serde_json::json!({}),
        });
        let ctx = egui::Context::default();
        let (w, h) = (984.0, 553.0);
        let mut app = AndroidApp::new();
        connect_to(&mut app, &base, &ctx);
        let _ = frame(&mut app, w, h, 2);
        assert!(
            app.state.open_is_running(),
            "the fixture session is running"
        );
        let rect = app.stop_hit;
        assert!(rect.width() > 4.0 && rect.height() > 4.0, "{rect:?}");

        click(&mut app, rect, w, h);
        settle(&mut app, &ctx);
        assert_eq!(
            calls(&seen, "prompt.cancel").len(),
            1,
            "one click, one cancel"
        );
        assert_eq!(
            calls(&seen, "prompt.cancel")[0]["session_id"],
            serde_json::json!("s1")
        );

        // The daemon answered idle, so the next frame has no Stop at all.
        let _ = frame(&mut app, w, h, 2);
        assert_eq!(app.stop_hit, egui::Rect::NOTHING, "Stop survived the stop");

        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = handle.join();
    }

    /// An idle row never offers Stop: a button with nothing to stop is a trap.
    #[test]
    fn an_idle_row_has_no_stop_button() {
        let (base, _seen, stop, handle) = spawn_mock(|method, _params| match method {
            "session.list" => serde_json::json!({
                "sessions": [{"id": "s1", "name": "idle", "status": "idle"}]
            }),
            "session.attach" | "session.events" => serde_json::json!({"events": []}),
            "approval.list" => serde_json::json!({"approvals": []}),
            _ => serde_json::json!({}),
        });
        let ctx = egui::Context::default();
        let (w, h) = (984.0, 553.0);
        let mut app = AndroidApp::new();
        connect_to(&mut app, &base, &ctx);
        let _ = frame(&mut app, w, h, 2);
        assert!(!app.state.open_is_running());
        assert_eq!(app.stop_hit, egui::Rect::NOTHING);

        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = handle.join();
    }

    /// New thread sends the name the daemon expects and opens what came back.
    #[test]
    fn a_new_thread_is_created_and_opened() {
        let (base, seen, stop, handle) = spawn_mock(|method, _params| match method {
            "session.list" => serde_json::json!({
                "sessions": [{"id": "s1", "name": "one", "status": "idle"}]
            }),
            "session.attach" | "session.events" => serde_json::json!({"events": []}),
            "approval.list" => serde_json::json!({"approvals": []}),
            "session.create" => serde_json::json!({
                "session": {"id": "s9", "name": "New thread", "status": "idle"}
            }),
            _ => serde_json::json!({}),
        });
        let ctx = egui::Context::default();
        let (w, h) = (984.0, 553.0);
        let mut app = AndroidApp::new();
        connect_to(&mut app, &base, &ctx);
        let _ = frame(&mut app, w, h, 2);
        let rect = app.new_thread_hit;
        assert!(rect.width() > 10.0, "{rect:?}");

        click(&mut app, rect, w, h);
        settle(&mut app, &ctx);
        let created = calls(&seen, "session.create");
        assert_eq!(created.len(), 1, "one create");
        assert_eq!(created[0]["name"], serde_json::json!("New thread"));
        assert_eq!(
            app.state.selected().map(|row| row.id.as_str()),
            Some("s9"),
            "the created thread must be opened"
        );

        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = handle.join();
    }

    /// A queued submit says so, and a row without a status says "unknown"
    /// rather than pretending to be idle.
    #[test]
    fn status_labels_are_the_daemons_words_or_unknown() {
        let (base, _seen, stop, handle) = spawn_mock(|method, _params| match method {
            "session.list" => serde_json::json!({
                "sessions": [
                    {"id": "s1", "name": "queued one", "status": "queued"},
                    {"id": "s2", "name": "silent one"}
                ]
            }),
            "session.attach" | "session.events" => serde_json::json!({"events": []}),
            "approval.list" => serde_json::json!({"approvals": []}),
            "prompt.submit" => serde_json::json!({"turn_id": "t1", "queued": true}),
            _ => serde_json::json!({}),
        });
        let ctx = egui::Context::default();
        let (w, h) = (984.0, 553.0);
        let mut app = AndroidApp::new();
        connect_to(&mut app, &base, &ctx);
        let output = frame(&mut app, w, h, 2);
        let text = drawn_text(&output.shapes);
        assert!(text.contains("queued"), "{text}");
        assert!(
            text.contains("unknown"),
            "a silent row must say unknown: {text}"
        );

        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = handle.join();
    }

    /// The model picker sends `session.model` for the open thread and the title
    /// shows the new value without waiting for a poll.
    #[test]
    fn a_model_switch_updates_the_title() {
        let (base, seen, stop, handle) = spawn_mock(|method, params| match method {
            "session.list" => serde_json::json!({
                "sessions": [{"id": "s1", "name": "one", "status": "idle"}]
            }),
            "session.attach" | "session.events" => serde_json::json!({"events": []}),
            "approval.list" => serde_json::json!({"approvals": []}),
            "model.list" => serde_json::json!({
                "models": [{"id": "m1", "name": "M One"}]
            }),
            "session.model" => serde_json::json!({
                "session": {
                    "id": params.get("session_id").cloned().unwrap_or(serde_json::json!("")),
                    "name": "one",
                    "status": "idle",
                    "model": params.get("model").cloned().unwrap_or(serde_json::json!("")),
                }
            }),
            _ => serde_json::json!({}),
        });
        let ctx = egui::Context::default();
        let (w, h) = (984.0, 553.0);
        let mut app = AndroidApp::new();
        connect_to(&mut app, &base, &ctx);
        let _ = frame(&mut app, w, h, 2);

        let button = app.model_button_hit;
        assert!(button.width() > 10.0, "{button:?}");
        click(&mut app, button, w, h);
        settle(&mut app, &ctx);
        let _ = frame(&mut app, w, h, 2);
        let option = app
            .model_option_hits
            .iter()
            .find(|(id, _)| id == "m1")
            .map(|(_, rect)| *rect)
            .expect("the candidate is laid out");
        click(&mut app, option, w, h);
        settle(&mut app, &ctx);

        let picked = calls(&seen, "session.model");
        assert_eq!(picked.len(), 1, "one set");
        assert_eq!(picked[0]["session_id"], serde_json::json!("s1"));
        assert_eq!(picked[0]["model"], serde_json::json!("m1"));
        assert_eq!(app.state.open_model(), Some("m1"));

        let output = frame(&mut app, w, h, 2);
        let text = drawn_text(&output.shapes);
        assert!(
            text.contains("model: m1"),
            "the title did not update: {text}"
        );

        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = handle.join();
    }
    /// A fresh install shows no wired connection: no USB entry, no adb reverse
    /// wording, and no loopback address offered as a default.
    #[test]
    fn a_fresh_install_offers_no_wired_connection() {
        let (w, h) = (984.0, 553.0);
        let dir = std::env::temp_dir().join(format!(
            "eix-lan-fresh-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch dir");

        let mut app = AndroidApp::new();
        app.profiles = profiles::Profiles::load_from(&dir);
        assert_eq!(app.profiles.len(), 0, "no host is invented");
        app.goto(Screen::Connections);
        let output = frame(&mut app, w, h, 2);
        let text = drawn_text(&output.shapes);
        for banned in ["USB", "adb reverse", "127.0.0.1:7421"] {
            assert!(
                !text.contains(banned),
                "{banned:?} is still offered: {text}"
            );
        }
        assert!(
            text.contains("No hosts yet"),
            "the empty state must say what to do: {text}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Tapping a host fills its address, leaves the token empty, and Connect then
    /// reaches *that* address with a bearer  header.
    ///
    /// The stored row here is a plaintext loopback address: the file reader
    /// still accepts one (only *new* LAN rows must be https), which lets the
    /// request land on the local mock.
    #[test]
    fn tapping_a_host_fills_the_address_and_connects_to_it() {
        let (base, seen, stop, handle) = spawn_mock(|method, _params| match method {
            "session.list" => serde_json::json!({"sessions": []}),
            "session.attach" | "session.events" => serde_json::json!({"events": []}),
            "approval.list" => serde_json::json!({"approvals": []}),
            _ => serde_json::json!({}),
        });
        let ctx = egui::Context::default();
        let (w, h) = (984.0, 553.0);
        let dir = std::env::temp_dir().join(format!(
            "eix-lan-tap-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch dir");
        std::fs::write(
            dir.join("servers.json"),
            serde_json::json!({
                "format": 2,
                "next_id": 2,
                "entries": [{"id": "p1", "name": "desk", "address": base}],
                "recent": []
            })
            .to_string(),
        )
        .expect("write");

        let mut app = AndroidApp::new();
        app.profiles = profiles::Profiles::load_from(&dir);
        assert_eq!(app.profiles.len(), 1, "the loopback row still loads");
        app.goto(Screen::Connections);
        let _ = frame(&mut app, w, h, 2);
        let row = app
            .profiles
            .hits()
            .iter()
            .find(|(key, _)| key.starts_with(profiles::HIT_ROW))
            .map(|(_, rect)| *rect)
            .expect("the host row is laid out");
        click(&mut app, row, w, h);
        // Focus lives in the context the click ran in, so it is read before any
        // later frame builds a fresh one.
        assert_eq!(
            app.ctx.memory(|memory| memory.focused()),
            Some(egui::Id::new(TOKEN_FIELD)),
            "the token field takes focus after a host is tapped"
        );
        let _ = frame(&mut app, w, h, 2);

        // The row's own address is filled in, and no token came with it.
        assert_eq!(app.endpoint_field, base, "the row address is filled in");
        assert!(
            app.credential_field.is_empty(),
            "no token is carried over along with the address"
        );

        // Type a token and press Connect: the request must carry it.
        app.credential_field = "fake-token-for-tests".to_string();
        let connect = app.connect_hit;
        assert!(connect.width() > 10.0, "{connect:?}");
        click(&mut app, connect, w, h);
        settle(&mut app, &ctx);
        assert_eq!(app.state.connection(), Connection::Ready);
        assert!(
            all_requests_authorized(&seen),
            "a connect must present the token"
        );
        assert!(
            !calls(&seen, "session.list").is_empty(),
            "the connect reached the tapped host"
        );

        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = handle.join();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The in-memory token belongs to one address: the same address may reuse
    /// it, any other address gets nothing.
    #[test]
    fn a_buffered_token_is_reused_only_for_the_same_host() {
        use crate::ui::state::AppState;
        let mut state = AppState::default();
        state.begin_connect("https://pc.example", "typed-for-pc");
        state.failed("boom");
        assert_eq!(
            state.buffered_token("https://pc.example").as_deref(),
            Some("typed-for-pc")
        );
        assert_eq!(state.buffered_token("https://other.example"), None);
        assert_eq!(state.buffered_token("http://127.0.0.1:7421"), None);
    }

    /// A host this process already holds a token for connects on the first tap:
    /// the point of a saved host is not having to type anything twice.
    #[test]
    fn tapping_a_known_host_connects_without_asking_for_the_token() {
        let (base, seen, stop, handle) = spawn_mock(|method, _params| match method {
            "session.list" => serde_json::json!({"sessions": []}),
            "session.attach" | "session.events" => serde_json::json!({"events": []}),
            "approval.list" => serde_json::json!({"approvals": []}),
            _ => serde_json::json!({}),
        });
        let ctx = egui::Context::default();
        let (w, h) = (984.0, 553.0);
        let dir = std::env::temp_dir().join(format!(
            "eix-lan-known-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch dir");
        std::fs::write(
            dir.join("servers.json"),
            serde_json::json!({
                "format": 2,
                "next_id": 2,
                "entries": [{"id": "p1", "name": "desk", "address": base}],
                "recent": []
            })
            .to_string(),
        )
        .expect("write");

        let mut app = AndroidApp::new();
        app.profiles = profiles::Profiles::load_from(&dir);
        // This process already used this endpoint once, so its token is buffered.
        app.state
            .begin_connect(&base, "fake-token-for-tests")
            .expect("credentials");
        app.state.failed("went away");

        app.goto(Screen::Connections);
        let _ = frame(&mut app, w, h, 2);
        let row = app
            .profiles
            .hits()
            .iter()
            .find(|(key, _)| key.starts_with(profiles::HIT_ROW))
            .map(|(_, rect)| *rect)
            .expect("the host row is laid out");
        click(&mut app, row, w, h);
        settle(&mut app, &ctx);

        assert_eq!(
            app.state.connection(),
            Connection::Ready,
            "a known host connects on the tap alone"
        );
        assert!(
            all_requests_authorized(&seen),
            "the reuse still presents the token"
        );
        assert!(!app.focus_token, "nothing was left to type");

        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = handle.join();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The texture table is bounded at the decode cache's item count: the
    /// oldest upload is dropped (and its handle released) once the cap is
    /// reached, instead of every image of a long session staying resident.
    #[test]
    fn the_texture_table_is_a_bounded_lru() {
        let ctx = egui::Context::default();
        let mut lru = TextureLru::new(3);
        let key = |digest: u64| Key {
            session: "s1".to_string(),
            digest,
            label: format!("inline:{digest}"),
        };
        for digest in 1..=3 {
            let handle = ctx.load_texture(
                format!("t{digest}"),
                egui::ColorImage::new([2, 2], egui::Color32::WHITE),
                egui::TextureOptions::LINEAR,
            );
            lru.put(key(digest), handle);
        }
        assert_eq!(lru.len(), 3, "the cap is not exceeded");

        // A fourth upload evicts the oldest key, and only that one.
        let handle = ctx.load_texture(
            "t4",
            egui::ColorImage::new([2, 2], egui::Color32::WHITE),
            egui::TextureOptions::LINEAR,
        );
        lru.put(key(4), handle);
        assert_eq!(lru.len(), 3, "still bounded after the eviction");
        assert!(lru.get(&key(1)).is_none(), "the oldest key was evicted");
        assert!(lru.get(&key(2)).is_some(), "a newer key survives");
        assert!(lru.get(&key(4)).is_some());

        // Touch-not-insert also participates: putting the cap back to 1 keeps
        // only the last put.
        let mut one = TextureLru::new(1);
        for digest in 10..=11 {
            let handle = ctx.load_texture(
                format!("t{digest}"),
                egui::ColorImage::new([2, 2], egui::Color32::WHITE),
                egui::TextureOptions::LINEAR,
            );
            one.put(key(digest), handle);
        }
        assert_eq!(one.len(), 1);
        assert!(one.get(&key(10)).is_none());
        assert!(one.get(&key(11)).is_some());
    }

    /// Rendering borrows the message list: a hundred rows carrying base64
    /// payloads must not be copied once per frame.
    #[test]
    fn rendering_a_long_thread_does_not_clone_its_messages() {
        let (w, h) = (984.0, 553.0);
        let mut app = AndroidApp::new();
        app.state
            .begin_connect("https://pc.example", "fake-token")
            .expect("credentials");
        app.state.connected();
        let ticket = app.state.issue();
        app.state
            .apply_sessions(ticket, vec![SessionRow::new("s1", "long")]);
        let payload = "A".repeat(4096);
        let rows: Vec<MessageRow> = (0..100)
            .map(|index| {
                MessageRow::new("user", format!("row {index}")).with_images(vec![
                    crate::media::Attachment {
                        path: "shot.png".to_string(),
                        mime: "image/png".to_string(),
                        data: payload.clone(),
                        blob: None,
                        bytes: None,
                    },
                ])
            })
            .collect();
        let ticket = app.state.issue();
        app.state.apply_thread(ticket, rows);

        crate::ui::state::reset_message_clone_count();
        let _ = frame(&mut app, w, h, 2);
        assert_eq!(
            crate::ui::state::message_clone_count(),
            0,
            "the render path copied the message list"
        );
    }

    /// A streamed append re-measures only the new row: the old grids are kept.
    #[test]
    fn appending_a_message_parses_only_the_new_formula() {
        let (w, h) = (984.0, 553.0);
        let mut app = connected_app(w, h);
        assert_eq!(app.state.messages().len(), 2);
        assert_eq!(app.math_parsed, 2, "the first frame parsed both rows");
        let before = app.math_blocks.clone();
        assert_eq!(before.len(), 2);

        app.state
            .push_messages(vec![MessageRow::new("assistant", "新增 $y^2$ 一行")]);
        let _ = frame(&mut app, w, h, 1);

        assert_eq!(
            app.math_parsed, 3,
            "an append must parse exactly one new row"
        );
        assert_eq!(app.math_blocks.len(), 3);
        assert_eq!(
            &app.math_blocks[..2],
            before.as_slice(),
            "the earlier grids were re-measured"
        );
        assert!(
            app.math_blocks[2]
                .iter()
                .any(|block| matches!(block, Block::Inline(_))),
            "the new row was not parsed at all"
        );
    }

    /// A card belongs to the socket that raised it: disconnecting and switching
    /// hosts both drop the cards *and* their in-flight marks.
    #[test]
    fn disconnecting_and_switching_hosts_clear_cards_and_in_flight_marks() {
        use crate::remote::{ApprovalCard, InputCard, Question};
        let (w, h) = (984.0, 553.0);
        let mut app = connected_app(w, h);
        let card = ApprovalCard {
            approval_id: "a1".to_string(),
            tool: "exec_command".to_string(),
            summary: "run it".to_string(),
            risk: "high".to_string(),
            diff: None,
            seq: 5,
        };
        app.push_approval_for_test(card);
        app.push_input_for_test(InputCard {
            input_id: "i1".to_string(),
            questions: vec![Question {
                id: "q1".to_string(),
                header: "pick".to_string(),
                text: "which?".to_string(),
                options: Vec::new(),
            }],
            seq: 6,
        });
        app.answer_approval("a1", "approve");
        assert_eq!(app.approvals_in_flight.len(), 1, "a mark was taken");

        app.disconnect();
        assert!(
            app.state.approvals().is_empty(),
            "the card outlived the socket"
        );
        assert!(
            app.state.input().is_none(),
            "the question outlived the socket"
        );
        assert!(app.approvals_in_flight.is_empty(), "a stale mark survived");
        assert!(app.inputs_in_flight.is_empty());

        // A different host must not inherit the previous one's cards either.
        app.push_approval_for_test(ApprovalCard {
            approval_id: "a2".to_string(),
            tool: "exec_command".to_string(),
            summary: "second".to_string(),
            risk: "high".to_string(),
            diff: None,
            seq: 7,
        });
        app.answer_approval("a2", "deny");
        app.endpoint_field = "https://other.example".to_string();
        app.credential_field = "fake-token-for-tests".to_string();
        app.connect();
        assert!(app.state.approvals().is_empty(), "a card crossed hosts");
        assert!(app.approvals_in_flight.is_empty(), "a mark crossed hosts");
    }
}
