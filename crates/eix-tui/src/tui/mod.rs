//! Full-screen terminal frontend (`eix tui`).
//!
//! The event loop is deliberately thin: terminal input, daemon events and a
//! slow tick all funnel into [`App`], which owns every piece of UI state.

mod app;
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod clipboard;
mod controller;
mod diff;
pub mod doctor;
mod editor;
mod glyphs;
mod keys;
mod markdown;
mod math;
#[cfg(not(target_os = "android"))]
mod math_image;
#[cfg(target_os = "android")]
#[path = "math_image_android.rs"]
mod math_image;
mod math_image_shared;
pub(crate) mod net;
mod prefs;
mod syntax;
mod theme;
mod transcript;
pub(crate) mod voice;
pub(crate) mod widgets;
mod workspace;

use std::collections::{BTreeMap, HashSet};
use std::io::{self, IsTerminal, Write};
use std::path::PathBuf;
use std::process::{Command as ProcessCommand, Stdio};
use std::sync::Once;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use base64::Engine as _;
use crossterm::cursor::{Hide, Show};
use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event as TermEvent, EventStream, KeyboardEnhancementFlags, PopKeyboardEnhancementFlags,
    PushKeyboardEnhancementFlags,
};
use crossterm::queue;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use eix_core::Endpoint;
use futures_util::StreamExt;
use ratatui::backend::CrosstermBackend;
use ratatui::Terminal;

use app::App;
use controller::Command;
use keys::Keybinds;
use theme::Theme;

type Backend = CrosstermBackend<io::Stdout>;

/// How long an exit may wait for an in-flight `session.create` to hand back
/// its id before the unused shell is cleaned up.
const CREATE_DRAIN_TIMEOUT: Duration = Duration::from_millis(1500);

/// How often housekeeping (fold expiry, draft sync, git probe) runs.
///
/// This is a check interval, not a repaint beat: a check that changes nothing
/// on screen must not cost a frame, so an idle TUI wakes but draws nothing.
const HOUSEKEEPING_INTERVAL: Duration = Duration::from_millis(200);

/// Repaint rate while a spinner, waveform or retry countdown is moving.
const ANIMATION_INTERVAL: Duration = Duration::from_millis(100);

/// How long a notice may still be on screen after the event that raised it.
///
/// Toasts are painted and expired inside `App::draw`, so the loop cannot see
/// their individual deadlines without reaching into the app module. The
/// longest-lived toast is 3 s; this window arms one repaint at its end, which
/// paints the notice away, and keeps activity-spawned auto-folds in sync.
const NOTICE_SETTLE: Duration = Duration::from_millis(3200);

/// Everything [`next_repaint`] needs, so the decision stays a pure function.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RepaintState {
    /// A spinner, waveform or countdown is moving on screen.
    animating: bool,
    /// Time left in the notice settle window, if one is armed.
    notice_left: Option<Duration>,
    /// Housekeeping is due right now.
    housekeeping_due: bool,
}

/// When a repaint is required, or `None` when nothing on screen is changing.
///
/// `None` is what lets the loop block on input: an idle TUI then draws zero
/// frames until a real event arrives. A streaming turn is deliberately not
/// driven from here — each delta is an event and arms its own frame — while a
/// spinner does need the short animation interval so it keeps rotating.
fn next_repaint(state: RepaintState) -> Option<Duration> {
    if let Some(left) = state.notice_left.filter(|left| !left.is_zero()) {
        return Some(left);
    }
    if state.animating {
        return Some(ANIMATION_INTERVAL);
    }
    // Zero asks the caller to run the check now; whether that repaints is
    // decided afterwards from what the check changed.
    if state.housekeeping_due {
        return Some(Duration::ZERO);
    }
    None
}

/// Whether the periodic branch must end with a frame.
///
/// Only an expired settle window draws; a spinner draws every animation
/// interval. Anything else is a check, and a check that changes nothing on
/// screen must not cost a repaint.
fn repaint_after_check(state: RepaintState) -> bool {
    state.animating || next_repaint(state) == Some(Duration::ZERO)
}

/// The settle window after which one frame paints expired toasts away.
///
/// Separate from the loop so a test can drive ticks on a fake clock and assert
/// exactly which of them owe a frame, without a real terminal.
struct RepaintClock {
    settle_at: tokio::time::Instant,
}

impl RepaintClock {
    fn new(now: tokio::time::Instant) -> Self {
        Self {
            settle_at: now + NOTICE_SETTLE,
        }
    }

    /// An incoming event may have raised a toast, so restart the window.
    fn arm(&mut self, now: tokio::time::Instant) {
        self.settle_at = now + NOTICE_SETTLE;
    }

    /// One housekeeping tick. Returns whether this tick owes a frame.
    fn on_tick(&mut self, now: tokio::time::Instant, animating: bool) -> bool {
        let expired = now >= self.settle_at;
        let state = RepaintState {
            animating,
            notice_left: (!expired).then(|| self.settle_at.saturating_duration_since(now)),
            housekeeping_due: expired,
        };
        let draw = repaint_after_check(state);
        if expired {
            self.settle_at = now + NOTICE_SETTLE;
        }
        draw
    }
}

pub async fn run(
    endpoint: Endpoint,
    data_dir: PathBuf,
    config: Option<PathBuf>,
    initial_session: Option<String>,
    bell: bool,
) -> Result<()> {
    if !io::stdout().is_terminal() {
        bail!("`eix tui` needs a terminal (stdout is not a tty)");
    }

    let mut terminal = init_terminal()?;
    // A config the user can fix must not look like the TUI refusing to start.
    // Keep the reason (or the settings that were ignored) for the first frame;
    // the daemon logs the same warnings, and `eix doctor` repeats them.
    let mut config_error = None;
    let mut config_warning = None;
    let mut loaded = match eix_core::Config::load_relaxed(config.as_deref()) {
        Ok((config, warnings)) => {
            if !warnings.is_empty() {
                config_warning = Some(warnings.join("\n\n"));
            }
            config
        }
        Err(err) => {
            config_error = Some(format!("{err:#}"));
            eix_core::Config::default()
        }
    };
    // A colorscheme picked in a previous run outranks `[theme] preset`, so the
    // TUI reopens with the palette the user last saw. The workspace entry wins
    // over the global value so each launch directory keeps its own palette.
    let cli_cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    let saved_prefs = prefs::load(&data_dir);
    let theme_override = saved_prefs
        .workspace_theme(&cli_cwd)
        .and_then(|theme| prefs::preset_override(Some(theme)))
        .or_else(|| saved_prefs.preset_override());
    if let Some(preset) = theme_override {
        loaded.theme.preset = preset;
    }
    // Probe for Kitty/Sixel/iTerm2 before the event stream starts reading
    // stdin. Without a graphics protocol display math stays on the
    // character grid.
    math_image::init(&loaded.math, &loaded.images, &loaded.mermaid);
    // Glyph set and ambiguous-cell width are fixed for the whole run: every
    // width that a draw call computes later must agree with this choice.
    glyphs::init(&loaded.theme);
    let explicit_session = initial_session.is_some();
    let mut app = App::new(initial_session);
    app.set_data_dir(&data_dir);
    if let Some(message) = config_warning {
        app.report_config_problem(message, false);
    }
    if let Some(message) = config_error.clone() {
        app.report_config_problem(message, true);
    }
    app.bell = bell;
    app.math_config = loaded.math.clone();
    app.images_config = loaded.images.clone();
    app.mermaid_config = loaded.mermaid.clone();
    app.config_path = config.clone();
    app.set_compat(loaded.compations.clone());
    app.theme = Theme::from_config(&loaded.theme);
    app.theme_config = loaded.theme.clone();
    app.keybinds = Keybinds::from_config(&loaded.keys);
    app.open_rules = loaded.git_changes.open.clone();
    app.set_git_changes_layout(
        loaded.git_changes.position,
        loaded.git_changes.width,
        loaded.git_changes.percent,
    );
    // The git window always starts closed: a launch lands in the transcript,
    // which is where a session is read. Reopening it from the last run turned
    // the first frame into a git view nobody had asked for yet. `Ctrl-g` (or
    // the configured chord) is one keystroke away when it is wanted.
    app.set_git_changes_enabled(false);
    // A user who picked plain editing keeps it across restarts, and the prompt
    // starts in that key map before the first frame is drawn.
    app.set_plain_editor(saved_prefs.plain_editor());
    app.set_layout_order(&loaded.layout.enabled);
    app.set_launch_cwd(&cli_cwd);
    let saved_workspace = workspace::load(&data_dir, &cli_cwd);
    let mut saved_workspaces = BTreeMap::new();
    saved_workspaces.insert(workspace::key(&cli_cwd), saved_workspace.clone());
    app.restore_workspace(saved_workspace);
    if let Ok(Some(defaults)) = eix_core::load_cli_config(&cli_cwd) {
        app.default_model = defaults.model;
        app.default_agent = defaults.agent;
        app.default_mode = defaults.mode;
    }
    let (cmd_tx, mut ev_rx, controller) = controller::spawn(endpoint, data_dir.clone(), config);
    let _ = cmd_tx.send(Command::Hello);
    // Before listing sessions, resolve (and create when needed) the coordinator
    // for the launch directory. Commands run in order, so the first session
    // list already carries the project and its coordinator.
    if !explicit_session {
        app.expect_startup_coordinator();
        let _ = cmd_tx.send(Command::EnsureCoordinatorForCwd {
            cwd: cli_cwd.clone(),
        });
    }
    let _ = cmd_tx.send(Command::List);
    let _ = cmd_tx.send(Command::ListPluginCommands);
    let _ = cmd_tx.send(Command::PluginHealth);

    // Probe replies that the terminal sent after the probe windows closed are
    // still in the input queue. Drain them before the event stream starts
    // parsing stdin, or they would arrive as key presses in the prompt.
    math_image::settle_probe();
    let mut events = EventStream::new();
    let housekeeping = HOUSEKEEPING_INTERVAL;
    // A running session must repaint faster than the 200 ms housekeeping tick,
    // otherwise the braille spinner stutters instead of rotating.
    let mut next_tick = tokio::time::Instant::now() + housekeeping;
    // A toast, or a fold that auto-collapses on its linger, expires without an
    // incoming event. One frame at the end of this window paints that away;
    // it is the only periodic repaint an idle TUI keeps.
    let mut clock = RepaintClock::new(tokio::time::Instant::now());
    // The first frame must always paint; after that only a reason does.
    let mut redraw = true;
    let mut outcome = Ok(());
    let mut daemon_gone = false;
    loop {
        if redraw {
            redraw = false;
            if app.take_force_clear() {
                terminal.clear().ok();
            }
            if let Err(err) = terminal.draw(|frame| app.draw(frame)) {
                outcome = Err(err).context("cannot draw the tui");
                break;
            }
            // The first frame already showed ASCII fallbacks for every formula,
            // so the rest compile in the background without delaying startup.
            // Later frames only add formulas discovered since the last one.
            math_image::prewarm();
        }
        if let Some((session_id, before_seq)) = app.take_history_request() {
            let _ = cmd_tx.send(Command::LoadHistory {
                session_id,
                before_seq,
            });
        }
        if let Some((kind, session_id, value)) = app.take_picker_preview_request() {
            let _ = cmd_tx.send(Command::PickerPreview {
                kind,
                session_id,
                value,
            });
        }
        if app.should_quit {
            break;
        }

        tokio::select! {
            maybe = events.next() => match maybe {
                Some(Ok(TermEvent::Key(key))) => {
                    redraw = true;
                    // Local input can raise a toast too (a copy that
                    // succeeded), so it arms the same settle window.
                    clock.arm(tokio::time::Instant::now());
                    app.handle_key(key, &cmd_tx);
                    if let Some(text) = app.take_clipboard() {
                        copy_to_clipboard(&text);
                    }
                }
                Some(Ok(TermEvent::Paste(text))) => {
                    redraw = true;
                    clock.arm(tokio::time::Instant::now());
                    app.handle_paste(&text);
                }
                Some(Ok(TermEvent::Mouse(mouse))) => {
                    redraw = true;
                    clock.arm(tokio::time::Instant::now());
                    app.handle_mouse(mouse, &cmd_tx);
                    if let Some(text) = app.take_clipboard() {
                        copy_to_clipboard(&text);
                    }
                }
                Some(Ok(_)) => redraw = true,
                Some(Err(err)) => {
                    outcome = Err(err).context("terminal input error");
                    break;
                }
                None => break,
            },
            maybe = ev_rx.recv() => match maybe {
                Some(event) => {
                    // Any daemon event can change what is on screen, and a
                    // toast it raises needs one frame after it expires.
                    redraw = true;
                    clock.arm(tokio::time::Instant::now());
                    app.handle_event(event, &cmd_tx);
                    // A streaming turn produces a notification per delta.
                    // Draining the queue renders one frame for the whole burst
                    // instead of one frame per token.
                    let mut drained = 0;
                    while drained < 512 {
                        match ev_rx.try_recv() {
                            Ok(event) => {
                                app.handle_event(event, &cmd_tx);
                                drained += 1;
                            }
                            Err(_) => break,
                        }
                    }
                    // Attention alerts render as top-right toasts; no desktop
                    // notification popups or terminal-title changes.
                    if app.take_ring() {
                        let mut stdout = io::stdout();
                        let _ = stdout.write_all(b"\x07");
                        let _ = stdout.flush();
                    }
                }
                None => {
                    // A reconnecting app normally keeps its controller alive;
                    // if the controller is gone while it was reconnecting the
                    // outage is final, so report it instead of the startup
                    // "daemon gone" dialog.
                    if app.is_reconnecting() {
                        app.exit_message = Some(
                            app.reconnect_reason()
                                .map(str::to_string)
                                .unwrap_or_else(|| "daemon connection lost".to_string()),
                        );
                        break;
                    }
                    daemon_gone = true;
                    break;
                }
            },
            _ = tokio::time::sleep_until(next_tick) => {
                app.tick(&cmd_tx);
                // Persist the open panes as they change under each session's
                // own workspace. A clean quit writes the same state again, but
                // a crash, power loss or forced shutdown otherwise leaves a
                // stale file and the next launch cannot reopen (and resume)
                // the sessions that were running.
                let snapshots = app.workspace_snapshots();
                let current: BTreeMap<String, workspace::ActiveWorkspace> = snapshots
                    .iter()
                    .map(|(dir, active)| (workspace::key(dir), active.clone()))
                    .collect();
                let has_sessions = snapshots
                    .iter()
                    .any(|(_, active)| !active.sessions.is_empty());
                if has_sessions && current != saved_workspaces {
                    let mut saved = true;
                    for (dir, active) in &snapshots {
                        if let Err(err) = workspace::save(&data_dir, dir, active) {
                            eprintln!("eix: cannot save active sessions: {err:#}");
                            saved = false;
                        }
                    }
                    if saved {
                        saved_workspaces = current;
                    }
                }
                let now = tokio::time::Instant::now();
                let animating = app.animating();
                // A toast or an auto-fold expires without an incoming event, so
                // one frame is owed at the end of the settle window. Everything
                // else in this branch is a check: a check that changes nothing
                // on screen draws nothing.
                if clock.on_tick(now, animating) {
                    redraw = true;
                }
                next_tick = now
                    + if animating {
                        app::SPINNER_FRAME
                    } else {
                        housekeeping
                    };
            }
        }
    }

    // The daemon is gone. Restoring the terminal right away would erase the one
    // frame that explains why, which reads as "eix refuses to start". Keep the
    // failure visible until the user dismisses it, then exit with the reason on
    // stderr so it survives in the scrollback.
    if daemon_gone {
        if let Some(message) = app.error_message().map(str::to_string) {
            let message = match &config_error {
                Some(config) if !message.contains(config.as_str()) => {
                    format!("{config}\n\n{message}")
                }
                _ => message,
            };
            app.report_disconnect(message.clone());
            wait_for_ack(&mut terminal, &mut app, &mut events).await?;
            if outcome.is_ok() {
                outcome = Err(anyhow::anyhow!("{message}"));
            }
        }
    }

    // A quit that lands while `session.create` is in flight must wait for the
    // daemon to hand back the id. Otherwise the shell is created after this
    // client stopped listening and nothing ever discards it.
    let create_deadline = tokio::time::Instant::now() + CREATE_DRAIN_TIMEOUT;
    while app.is_creating() {
        match tokio::time::timeout_at(create_deadline, ev_rx.recv()).await {
            Ok(Some(event)) => app.handle_event(event, &cmd_tx),
            _ => break,
        }
    }
    // A pane opened for a brand-new session should not leave an empty row in
    // history when the user quits without sending anything. This runs on every
    // exit path (quit key, terminal EOF, draw or input error), not only on
    // `should_quit`, and the workspace snapshot below skips these shells.
    app.cleanup_empty_sessions(&cmd_tx);

    let snapshots = app.workspace_snapshots();
    let has_sessions = snapshots
        .iter()
        .any(|(_, active)| !active.sessions.is_empty());
    let mut workspace_result: Result<()> = Ok(());
    if app.should_clear_active_workspace() {
        let mut cleared = HashSet::new();
        let launch = workspace::key(&cli_cwd);
        cleared.insert(launch);
        for (dir, _) in &snapshots {
            cleared.insert(workspace::key(dir));
        }
        for (dir, _) in &snapshots {
            if !cleared.remove(&workspace::key(dir)) {
                continue;
            }
            if let Err(err) = workspace::clear(&data_dir, dir) {
                if workspace_result.is_ok() {
                    workspace_result = Err(err);
                }
            }
        }
        if cleared.contains(&workspace::key(&cli_cwd)) {
            if let Err(err) = workspace::clear(&data_dir, &cli_cwd) {
                if workspace_result.is_ok() {
                    workspace_result = Err(err);
                }
            }
        }
    } else if !has_sessions {
        // An interrupted startup that never attached a pane, or one whose only
        // pane was an unused shell, must not erase the state saved by the
        // previous run.
    } else {
        for (dir, active) in &snapshots {
            if let Err(err) = workspace::save(&data_dir, dir, active) {
                if workspace_result.is_ok() {
                    workspace_result = Err(err);
                }
            }
        }
    }

    // Persist the colorscheme on every exit path, so Ctrl-C / Ctrl-D reopen
    // with the same palette even when the palette came from the picker rather
    // than from config. Record it under this launch directory as well, so a
    // different workspace keeps a different palette.
    let theme = app.theme_pref();
    let mut saved_prefs = prefs::load(&data_dir);
    saved_prefs.theme = Some(theme.clone());
    saved_prefs.editor = Some(if app.plain_editor_pref() {
        prefs::EDITOR_PLAIN.to_string()
    } else {
        prefs::EDITOR_VIM.to_string()
    });
    saved_prefs.set_workspace_theme(&cli_cwd, &theme);
    let theme_result = prefs::save(&data_dir, &saved_prefs);

    // Give queued commands (in particular the final draft save) a chance to
    // reach the daemon before the runtime is torn down.
    drop(cmd_tx);
    let _ = tokio::time::timeout(Duration::from_millis(500), controller).await;

    restore_terminal(&mut terminal)?;
    if let Err(err) = workspace_result {
        eprintln!("eix: cannot save active sessions: {err:#}");
    }
    if let Err(err) = theme_result {
        eprintln!("eix: cannot save colorscheme: {err:#}");
    }
    if let Some(message) = app.exit_message.take() {
        eprintln!("eix: {message}");
    }
    outcome
}

/// Copy selected transcript text with the desktop's native helper, falling
/// back to OSC 52 (which also works over SSH when the terminal supports it).
fn copy_to_clipboard(text: &str) {
    let mut copied = false;
    if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        copied |= pipe_to_clipboard("wl-copy", &[], text);
    }
    if !copied && std::env::var_os("DISPLAY").is_some() {
        copied |= pipe_to_clipboard("xclip", &["-selection", "clipboard"], text)
            || pipe_to_clipboard("xsel", &["--clipboard", "--input"], text);
    }
    if !copied && cfg!(target_os = "macos") {
        copied |= pipe_to_clipboard("pbcopy", &[], text);
    }
    if !copied && cfg!(target_os = "windows") {
        copied |= pipe_to_clipboard("clip", &[], text);
    }
    if !copied {
        let encoded = base64::engine::general_purpose::STANDARD.encode(text.as_bytes());
        let mut stdout = io::stdout();
        let _ = write!(stdout, "\x1b]52;c;{encoded}\x07");
        let _ = stdout.flush();
    }
}

/// Read the desktop clipboard for normal-mode `p` when the editor's own
/// register is empty. OSC 52 is write-only in practice, so this mirrors the
/// native helpers used by [`copy_to_clipboard`].
fn read_clipboard() -> Option<String> {
    if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        if let Some(text) = read_clipboard_command("wl-paste", &["--no-newline"]) {
            return Some(text);
        }
    }
    if std::env::var_os("DISPLAY").is_some() {
        if let Some(text) = read_clipboard_command("xclip", &["-selection", "clipboard", "-o"]) {
            return Some(text);
        }
        if let Some(text) = read_clipboard_command("xsel", &["--clipboard", "--output"]) {
            return Some(text);
        }
    }
    if cfg!(target_os = "macos") {
        return read_clipboard_command("pbpaste", &[]);
    }
    if cfg!(target_os = "windows") {
        return read_clipboard_command("powershell", &["-NoProfile", "-Command", "Get-Clipboard"]);
    }
    None
}

fn read_clipboard_command(program: &str, args: &[&str]) -> Option<String> {
    let output = ProcessCommand::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?;
    (!text.is_empty()).then_some(text)
}

/// Image bytes from the desktop clipboard. Text paste wins in
/// `App::paste_clipboard`, so this only runs when the clipboard holds an image
/// and no text (for example a copied screenshot). Type listings only select
/// which data to request; the format is sniffed from the bytes afterwards, so
/// a mislabelled clipboard entry cannot become a mislabelled attachment.
fn read_clipboard_image() -> Option<Vec<u8>> {
    if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        if let Some(bytes) = wayland_clipboard_image() {
            return Some(bytes);
        }
    }
    if std::env::var_os("DISPLAY").is_some() {
        if let Some(bytes) = x11_clipboard_image() {
            return Some(bytes);
        }
    }
    if cfg!(target_os = "macos") {
        #[cfg(target_os = "macos")]
        {
            return clipboard::read_macos_clipboard_image();
        }
        #[cfg(not(target_os = "macos"))]
        {
            return clipboard_image_command("pngpaste", &["-"]);
        }
    }
    if cfg!(target_os = "windows") {
        let path = windows_clipboard_image()?;
        let bytes = std::fs::read(&path).ok();
        let _ = std::fs::remove_file(&path);
        return bytes.filter(|bytes| !bytes.is_empty());
    }
    None
}

fn wayland_clipboard_image() -> Option<Vec<u8>> {
    let types = read_clipboard_command("wl-paste", &["--list-types"])?;
    let mime = clipboard_image_mime(&types)?;
    clipboard_image_command("wl-paste", &["--type", mime])
}

fn x11_clipboard_image() -> Option<Vec<u8>> {
    let targets =
        read_clipboard_command("xclip", &["-selection", "clipboard", "-t", "TARGETS", "-o"])?;
    let mime = clipboard_image_mime(&targets)?;
    clipboard_image_command("xclip", &["-selection", "clipboard", "-t", mime, "-o"])
}

fn clipboard_image_command(program: &str, args: &[&str]) -> Option<Vec<u8>> {
    let output = ProcessCommand::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    (output.status.success() && !output.stdout.is_empty()).then_some(output.stdout)
}

/// Windows has no image helper on `PATH`; GDI+ saves every clipboard format
/// as PNG, which the daemon and providers all accept.
fn windows_clipboard_image() -> Option<PathBuf> {
    let path = std::env::temp_dir().join(format!("eix-clipboard-{}.png", std::process::id()));
    let target = path.to_string_lossy().replace('\'', "''");
    let script = format!(
        "Add-Type -AssemblyName System.Windows.Forms; \
         Add-Type -AssemblyName System.Drawing; \
         $img = [System.Windows.Forms.Clipboard]::GetImage(); \
         if ($img -ne $null) {{ $img.Save('{target}', [System.Drawing.Imaging.ImageFormat]::Png) }}"
    );
    let status = ProcessCommand::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .ok()?;
    (status.success() && path.is_file()).then_some(path)
}

/// Pick a type both the daemon and most providers accept, preferring PNG
/// because the clipboard usually offers it losslessly.
fn clipboard_image_mime(listed: &str) -> Option<&'static str> {
    ["image/png", "image/jpeg", "image/webp", "image/gif"]
        .into_iter()
        .find(|mime| {
            listed
                .lines()
                .any(|line| line.trim().eq_ignore_ascii_case(mime))
        })
}

/// Image format from magic bytes. Only formats the daemon accepts are
/// recognised, so a text placeholder or a mislabelled clipboard entry is
/// rejected instead of attached as a broken image.
pub(crate) fn image_extension(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some("png");
    }
    if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        return Some("jpg");
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Some("gif");
    }
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("webp");
    }
    None
}

fn pipe_to_clipboard(program: &str, args: &[&str], text: &str) -> bool {
    let mut child = match ProcessCommand::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(_) => return false,
    };
    if let Some(mut stdin) = child.stdin.take() {
        if stdin.write_all(text.as_bytes()).is_err() {
            let _ = child.kill();
            return false;
        }
    }
    matches!(child.wait(), Ok(status) if status.success())
}

/// Keep the last frame on screen until the user acknowledges it. Used when the
/// daemon ends the session: the terminal is about to be restored, and a silent
/// exit would hide the only explanation of what went wrong.
async fn wait_for_ack(
    terminal: &mut Terminal<Backend>,
    app: &mut App,
    events: &mut EventStream,
) -> Result<()> {
    loop {
        terminal
            .draw(|frame| app.draw(frame))
            .context("cannot draw the tui")?;
        match events.next().await {
            Some(Ok(TermEvent::Key(_))) => return Ok(()),
            Some(Ok(_)) => {}
            // A closed stdin or a read error should not trap the user here.
            Some(Err(_)) | None => return Ok(()),
        }
    }
}

/// Modes the TUI runs in: alternate screen, mouse reporting, bracketed paste
/// and the kitty keyboard flags.
///
/// One definition, used at startup and again whenever a child process hands the
/// terminal back. Sharing it is the point: a child that turns mouse reporting
/// off on exit — nvim does — must not leave the wheel dead until the next
/// launch.
pub(crate) fn enter_screen(w: &mut impl Write) -> io::Result<()> {
    queue!(
        w,
        EnterAlternateScreen,
        // Wheel and drag reporting. Without it the transcript cannot scroll.
        EnableMouseCapture,
        // Without bracketed paste the terminal replays a paste as plain key
        // events, so every newline in the pasted text arrives as Enter and
        // submits a prompt. The mode lets the terminal wrap a paste in one
        // `Event::Paste`, which the prompt inserts as text.
        EnableBracketedPaste,
        Hide
    )?;
    // The alternate screen has its own keyboard-mode stack, so push only
    // after switching screens. Flags ask the terminal to disambiguate
    // modified keys (Ctrl-1..9 would otherwise be NUL/Esc) and to report
    // key events: hold-to-dictate needs the release, not just the press.
    // The legacy Windows console has no such mode; the screen and mouse
    // modes above must survive that refusal.
    keyboard_flags(
        w,
        PushKeyboardEnhancementFlags(
            KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
                | KeyboardEnhancementFlags::REPORT_EVENT_TYPES,
        ),
    )
}

/// Undo [`enter_screen`]. Safe to run when only some modes were set.
pub(crate) fn leave_screen(w: &mut impl Write) -> io::Result<()> {
    // The push may have been refused (legacy Windows console), so popping is
    // best-effort in exactly the same way.
    keyboard_flags(w, PopKeyboardEnhancementFlags)?;
    queue!(
        w,
        LeaveAlternateScreen,
        DisableMouseCapture,
        DisableBracketedPaste,
        Show
    )
}

/// Run a keyboard-enhancement command, ignoring a terminal that does not
/// support the mode. Other write errors still surface.
fn keyboard_flags(w: &mut impl Write, command: impl crossterm::Command) -> io::Result<()> {
    match queue!(w, command) {
        Err(err) if err.kind() == io::ErrorKind::Unsupported => Ok(()),
        other => other,
    }
}

fn init_terminal() -> Result<Terminal<Backend>> {
    install_panic_hook();
    enable_raw_mode().context("cannot enable raw mode")?;
    let mut stdout = io::stdout();
    enter_screen(&mut stdout).context("cannot enter alternate screen")?;
    stdout.flush().ok();
    let mut terminal = Terminal::new(CrosstermBackend::new(stdout))?;
    terminal.clear().ok();
    Ok(terminal)
}

fn restore_terminal(terminal: &mut Terminal<Backend>) -> Result<()> {
    disable_raw_mode().ok();
    leave_screen(terminal.backend_mut()).ok();
    terminal.show_cursor().ok();
    Ok(())
}

fn install_panic_hook() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let _ = disable_raw_mode();
            let _ = leave_screen(&mut io::stdout());
            previous(info);
        }));
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Everything the TUI asks the terminal for, as the bytes it writes.
    fn screen_bytes(enter: bool) -> String {
        let mut out = Vec::new();
        if enter {
            enter_screen(&mut out).expect("write enter_screen");
        } else {
            leave_screen(&mut out).expect("write leave_screen");
        }
        String::from_utf8(out).expect("ansi is utf-8")
    }

    #[test]
    fn entering_the_screen_enables_mouse_reporting() {
        let bytes = screen_bytes(true);
        // SGR mouse tracking (`?1006h`) is the one the event stream needs; a
        // terminal left on plain X10 mode reports drags as garbage keys. The
        // legacy Windows console switches mouse input through the console
        // API instead, so the writer sees no bytes for it.
        if cfg!(not(windows)) {
            assert!(bytes.contains("\u{1b}[?1006h"), "{bytes:?}");
            assert!(bytes.contains("\u{1b}[?1000h"), "{bytes:?}");
        }
        // Bracketed paste keeps a pasted newline from submitting the prompt.
        assert!(bytes.contains("\u{1b}[?2004h"), "{bytes:?}");
        // Event types carry key releases, which hold-to-dictate needs. The
        // legacy Windows console has no keyboard-enhancement mode at all, so
        // there is no byte to look for there.
        if cfg!(not(windows)) {
            assert!(bytes.contains("\u{1b}[>3u"), "{bytes:?}");
        }
    }

    #[test]
    fn leaving_the_screen_turns_every_mode_back_off() {
        let bytes = screen_bytes(false);
        if cfg!(not(windows)) {
            assert!(bytes.contains("\u{1b}[?1006l"), "{bytes:?}");
        }
        assert!(bytes.contains("\u{1b}[?2004l"), "{bytes:?}");
        assert!(bytes.contains("\u{1b}[?1049l"), "{bytes:?}");
    }

    #[test]
    fn probe_leftovers_are_drained_before_the_event_stream() {
        let source = include_str!("mod.rs");
        let probe = source.find("math_image::init(").expect("probe");
        let drain = source
            .find("math_image::settle_probe()")
            .expect("probe drain");
        let stream = source.find("EventStream::new()").expect("event stream");
        assert!(
            probe < drain && drain < stream,
            "settle terminal probe replies before the event stream reads stdin"
        );
    }

    /// A child process (nvim, `git mergetool`) turns off the modes it does not
    /// understand on exit. Coming back has to re-assert all of them, or the
    /// wheel stays dead until the next launch — which is exactly how it broke.
    #[test]
    fn handing_the_terminal_back_restores_mouse_reporting() {
        let source = include_str!("app/mod.rs");
        let start = source
            .find("fn run_with_terminal")
            .expect("run_with_terminal");
        let body = &source[start..];
        let body = &body[..body.find("\n}\n").unwrap_or(body.len())];
        assert!(
            body.contains("enter_screen"),
            "the handback must reuse the startup modes, not a subset"
        );
        assert!(
            !body.contains("EnterAlternateScreen"),
            "a hand-written subset drifts from enter_screen"
        );
    }

    /// The four states the loop distinguishes: idle, an armed settle window, a
    /// moving animation, and a due housekeeping check.
    #[test]
    fn the_repaint_demand_matches_what_is_pending() {
        let idle = RepaintState {
            animating: false,
            notice_left: None,
            housekeeping_due: false,
        };
        assert_eq!(next_repaint(idle), None, "an idle loop blocks on input");
        assert!(!repaint_after_check(idle));

        let notice = RepaintState {
            notice_left: Some(Duration::from_millis(300)),
            ..idle
        };
        // An armed window schedules its wake; it does not draw now.
        assert_eq!(next_repaint(notice), Some(Duration::from_millis(300)));
        assert!(!repaint_after_check(notice));

        let animating = RepaintState {
            animating: true,
            ..idle
        };
        assert_eq!(next_repaint(animating), Some(ANIMATION_INTERVAL));
        assert!(repaint_after_check(animating));

        let due = RepaintState {
            housekeeping_due: true,
            ..idle
        };
        assert_eq!(next_repaint(due), Some(Duration::ZERO));
        assert!(repaint_after_check(due));
    }

    /// Three idle seconds with no event: the loop wakes for every housekeeping
    /// tick and draws none of them, because nothing on screen changes until the
    /// settle window ends.
    #[test]
    fn an_idle_three_seconds_draws_no_frame() {
        let start = tokio::time::Instant::now();
        let mut clock = RepaintClock::new(start);
        let mut draws = 0;
        for step in 1..=15 {
            let now = start + Duration::from_millis(200 * step);
            if clock.on_tick(now, false) {
                draws += 1;
            }
        }
        assert_eq!(draws, 0, "idle ticks must not repaint");

        // `NOTICE_SETTLE` is 3.2 s, so the first tick at/after it owes exactly
        // one frame, and the next tick re-arms instead of drawing again.
        let after = start + NOTICE_SETTLE;
        assert!(clock.on_tick(after, false));
        assert!(!clock.on_tick(after + Duration::from_millis(200), false));
    }
}
