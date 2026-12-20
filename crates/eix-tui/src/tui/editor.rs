//! A small, self-contained Vim-style modal editor for the prompt.
//!
//! The prompt used to be a real Neovim process rendered into the TUI. That
//! bought complete Vim semantics but paid for it with a second process, a full
//! config load and a visible round-trip on every keystroke. This module keeps
//! the parts that matter for writing a prompt — normal/visual editing, motions,
//! operators, counts, undo — and implements them directly on the buffer.
//!
//! Supported commands (normal mode):
//!
//! * motions: `h j k l w W b B e E 0 ^ $ gg G f F t T ; ,`
//! * operators: `d c y` with the motions above, doubled (`dd cc yy`) and text
//!   objects (`iw aw`)
//! * edits: `i a I A o O x X D C s S r ~ J p P u Ctrl-r`, plus `.` (repeat
//!   the last change), `Ctrl-a`/`Ctrl-x` (increment/decrement a number) and
//!   `zz` (center the cursor row)
//! * visual: `v V Ctrl-v` + motions, then `d x y c p ~ o J` and `>`/`<`
//!   (indent/outdent whole lines and keep the selection for repeated shifts);
//!   in a block, `I`/`A` replay the typed text on every row
//! * `Ctrl-j`/`Ctrl-k` browse the prompt's submitted history; `j`/`k` stay
//!   Vim line motions in normal mode
//! * `<Space>` is the leader for TUI actions, so plain letters stay native.

use super::glyphs;
use std::cell::Cell;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

/// Minimum visible editor rows. Long drafts may grow the prompt up to the
/// host's cap and then scroll.
pub const PROMPT_ROWS: u16 = 3;

type Pos = (usize, usize);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Normal,
    Insert,
    Visual,
    VisualLine,
    VisualBlock,
}

impl Mode {
    /// Compact badge for the prompt's bottom border.
    pub fn short_label(self) -> &'static str {
        match self {
            Self::Normal => "N",
            Self::Insert => "I",
            Self::Visual => "V",
            Self::VisualLine => "VL",
            Self::VisualBlock => "VB",
        }
    }
}

/// Something the host needs to act on after a key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Ignored,
    Submit,
    FilePicker,
    Action(&'static str),
    /// Browse previously submitted prompts (negative = older, positive =
    /// newer). The host owns the history list; the editor only reports intent.
    History(isize),
    /// Paste the desktop clipboard. The host owns the platform helper.
    PasteClipboard,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Selection {
    /// Inclusive start and end, in buffer order. For a block selection these
    /// are the top-left and bottom-right corners.
    pub start: Pos,
    pub end: Pos,
    pub linewise: bool,
    /// Rectangular selection (`Ctrl-v`): both rows and columns are bounded.
    pub block: bool,
}

/// One rendered row: a slice of a buffer line, since long lines wrap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Segment {
    pub text: String,
    pub row: usize,
    /// Char index (not byte) in `row` where this segment starts.
    pub start_col: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Layout {
    pub segments: Vec<Segment>,
    pub cursor_line: usize,
    pub cursor_col: usize,
    pub offset: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Op {
    Delete,
    Change,
    Yank,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FindKind {
    To,
    Fill,
    ToBack,
    FillBack,
}

impl FindKind {
    fn reversed(self) -> Self {
        match self {
            Self::To => Self::ToBack,
            Self::Fill => Self::FillBack,
            Self::ToBack => Self::To,
            Self::FillBack => Self::Fill,
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum Range {
    Chars {
        start: Pos,
        end: Pos,
        inclusive: bool,
    },
    Lines {
        start: usize,
        end: usize,
    },
    /// Rectangular selection: inclusive rows and columns. Rows shorter than
    /// `left` contribute nothing; `right` past the end stops at the line end.
    Block {
        top: usize,
        bottom: usize,
        left: usize,
        right: usize,
    },
}

#[derive(Debug, Clone, Copy)]
enum Motion {
    Chars { target: Pos, inclusive: bool },
}

#[derive(Debug, Clone, Default)]
struct Register {
    lines: Vec<String>,
    linewise: bool,
    /// True when the text came from a rectangular selection, so a later paste
    /// can put each line back at the same column.
    block: bool,
}

impl Register {
    fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }
}

/// State for a Vim-style block insert (`I`/`A` in visual-block mode). The text
/// typed into the first line is replayed at the same column on the rows below
/// when insert mode ends.
#[derive(Debug, Clone)]
struct BlockInsert {
    top: usize,
    bottom: usize,
    before: Vec<char>,
}

fn register_from_text(text: &str) -> Option<Register> {
    if text.is_empty() {
        return None;
    }
    let normalized = normalize_pasted(text);
    let linewise = normalized.ends_with('\n');
    let body = normalized.strip_suffix('\n').unwrap_or(normalized.as_str());
    let mut lines: Vec<String> = body.split('\n').map(str::to_string).collect();
    if lines.is_empty() {
        lines.push(String::new());
    }
    Some(Register {
        lines,
        linewise,
        block: false,
    })
}

/// Newline and tab normalization shared by every paste entry point.
///
/// A typed Tab is expanded to four spaces by `insert_char`, and the wrapping
/// and rendering code measures a literal `\t` as zero cells, so a pasted tab
/// would drop its indentation on screen. Expanding at the door keeps the
/// buffer, the composer and a later re-paste in agreement.
fn normalize_pasted(text: &str) -> String {
    text.replace("\r\n", "\n")
        .replace('\r', "\n")
        .replace('\t', "    ")
}

#[derive(Debug, Clone)]
struct Snapshot {
    lines: Vec<String>,
    row: usize,
    col: usize,
}

/// Key sequence of an in-progress change, plus the buffer text before it so
/// motions that never edit anything are discarded instead of becoming `.`
/// repeats.
#[derive(Debug, Clone)]
struct Record {
    keys: Vec<KeyEvent>,
    before: String,
}

#[derive(Debug, Clone)]
pub struct Editor {
    lines: Vec<String>,
    row: usize,
    col: usize,
    mode: Mode,
    /// Plain editing: no modal states. Every printable key types, arrows and
    /// the usual Ctrl chords move or delete, and Esc belongs to the host
    /// instead of switching modes. Stored on the editor so every host call site
    /// that already asks `mode()` keeps working unchanged.
    plain: bool,
    /// First visible rendered row. Kept across redraws so moving the cursor
    /// inside the viewport does not scroll the draft under it.
    scroll: Cell<usize>,
    /// Column remembered across `j`/`k`.
    preferred: Option<usize>,
    /// Digits typed before a command.
    count: Option<usize>,
    op: Option<Op>,
    pending_g: bool,
    pending_z: bool,
    pending_find: Option<FindKind>,
    pending_replace: bool,
    pending_object: Option<bool>,
    leader: bool,
    anchor: Option<Pos>,
    last_find: Option<(FindKind, char)>,
    register: Register,
    /// Active block insert (`Ctrl-v` then `I`/`A`), replayed on insert exit.
    block_insert: Option<BlockInsert>,
    /// Last completed change, replayed by `.`.
    last_change: Option<Vec<KeyEvent>>,
    /// Change currently being typed, finalized once normal mode is idle again.
    recording: Option<Record>,
    /// True while `.` replays a recording, so the replay is not recorded again.
    replaying: bool,
    /// Set by `zz`, consumed by the next real `fit` to center the cursor row.
    center_next: Cell<bool>,
    /// Text yanked by the latest key, waiting for the host to copy it to the
    /// system clipboard. Cleared on every key so a stale yank is never copied
    /// twice.
    yanked: Option<String>,
    undo: Vec<Snapshot>,
    redo: Vec<Snapshot>,
}

impl Default for Editor {
    fn default() -> Self {
        Self::new()
    }
}

impl Editor {
    pub fn new() -> Self {
        Self {
            lines: vec![String::new()],
            row: 0,
            col: 0,
            mode: Mode::Insert,
            plain: false,
            scroll: Cell::new(0),
            preferred: None,
            count: None,
            op: None,
            pending_g: false,
            pending_z: false,
            pending_find: None,
            pending_replace: false,
            pending_object: None,
            leader: false,
            anchor: None,
            last_find: None,
            register: Register::default(),
            block_insert: None,
            last_change: None,
            recording: None,
            replaying: false,
            center_next: Cell::new(false),
            yanked: None,
            undo: Vec::new(),
            redo: Vec::new(),
        }
    }

    pub fn mode(&self) -> Mode {
        self.mode
    }

    /// Plain editing is always insert: there is no normal mode to return to.
    pub fn is_plain(&self) -> bool {
        self.plain
    }

    /// Switch between the Vim modal editor and plain editing. Plain mode leaves
    /// the buffer and cursor where they are, so toggling never loses a draft.
    pub fn set_plain(&mut self, plain: bool) {
        self.plain = plain;
        if plain {
            self.mode = Mode::Insert;
        }
    }

    /// True when the unnamed register holds text for `p`/`P`.
    pub fn has_register_text(&self) -> bool {
        !self.register.is_empty()
    }

    /// True when normal mode has no half-typed count, operator or prefix, so
    /// the host may dispatch pane-level TUI actions before the editor.
    pub fn normal_idle(&self) -> bool {
        self.mode == Mode::Normal
            && self.op.is_none()
            && self.count.is_none()
            && !self.pending_g
            && !self.pending_z
            && self.pending_find.is_none()
            && !self.pending_replace
            && self.pending_object.is_none()
            && !self.leader
    }

    /// True when `p`/`P` is a plain normal-mode paste with no pending
    /// operator, count or leader. The host uses this to substitute the system
    /// clipboard for the editor's internal register.
    pub fn normal_paste_ready(&self) -> bool {
        self.normal_idle()
    }

    /// Seed the unnamed register from externally copied text. Used after a
    /// mouse selection so normal-mode `p` can paste it like a yank.
    pub fn set_register_text(&mut self, text: &str) {
        if let Some(register) = register_from_text(text) {
            self.register = register;
        }
    }

    /// Take the text yanked or deleted by the last key so the host can mirror
    /// it to the system clipboard. `y`/`yy`/`Y`, visual `y`, and the delete
    /// operators (`dd`, `dw`, `D`, visual `d`) report here; `change` and the
    /// character-level deletes (`x`, `X`, Backspace) only fill the register.
    pub fn take_yanked(&mut self) -> Option<String> {
        self.yanked.take()
    }

    /// Paste external text (the system clipboard) at the cursor without
    /// leaving normal mode. The unnamed register is left untouched so repeated
    /// `p`/`P` presses read the clipboard again.
    pub fn paste_external(&mut self, text: &str, after: bool) {
        let Some(register) = register_from_text(text) else {
            return;
        };
        self.paste_lines(&register.lines, register.linewise, register.block, after, 1);
    }

    pub fn text(&self) -> String {
        self.lines.join("\n")
    }

    pub fn is_empty(&self) -> bool {
        self.lines.iter().all(|line| line.is_empty())
    }

    /// True when the cursor sits before the first character, so a Backspace here
    /// would delete nothing. The host uses it to take back an attachment, which
    /// is drawn before the draft and has no text of its own to delete.
    pub fn at_start(&self) -> bool {
        self.row == 0 && self.col == 0
    }

    pub fn clear(&mut self) {
        let plain = self.plain;
        *self = Self::new();
        self.plain = plain;
        self.mode = Mode::Insert;
    }

    /// Replace the buffer (draft load, failed submit) and edit at the end.
    pub fn set_text(&mut self, text: &str) {
        let plain = self.plain;
        *self = Self::new();
        self.plain = plain;
        self.lines = text.split('\n').map(str::to_string).collect();
        if self.lines.is_empty() {
            self.lines.push(String::new());
        }
        self.row = self.lines.len() - 1;
        self.col = self.line_len();
        self.mode = Mode::Insert;
    }

    /// Focus the prompt without changing the buffer.
    pub fn enter_insert(&mut self) {
        self.mode = Mode::Insert;
        self.col = self.col.min(self.line_len());
    }

    /// Leave insert/visual mode without touching the text. Used after the host
    /// replaces the buffer (history recall) and wants to stay in normal mode.
    pub fn enter_normal(&mut self) {
        if self.plain {
            // Plain editing has no normal mode: keep typing available so a host
            // call after history recall cannot strand the user in a mode whose
            // keys are unbound.
            self.mode = Mode::Insert;
            return;
        }
        self.mode = Mode::Normal;
        self.clamp_normal();
    }

    /// Insert host-provided text (pickers) at the cursor.
    pub fn insert_text(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.begin_change();
        self.mode = Mode::Insert;
        let end = self.insert_at((self.row, self.col), text);
        self.row = end.0;
        self.col = end.1;
    }

    /// Paste a (possibly multi-line) block at the cursor.
    pub fn paste(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.begin_change();
        self.mode = Mode::Insert;
        let normalized = normalize_pasted(text);
        let end = self.insert_at((self.row, self.col), &normalized);
        self.row = end.0;
        self.col = end.1;
    }

    pub fn selection(&self) -> Option<Selection> {
        if !matches!(
            self.mode,
            Mode::Visual | Mode::VisualLine | Mode::VisualBlock
        ) {
            return None;
        }
        let anchor = self.anchor?;
        let cursor = (self.row, self.col);
        let block = self.mode == Mode::VisualBlock;
        let (start, end) = if block {
            (
                (anchor.0.min(cursor.0), anchor.1.min(cursor.1)),
                (anchor.0.max(cursor.0), anchor.1.max(cursor.1)),
            )
        } else if anchor <= cursor {
            (anchor, cursor)
        } else {
            (cursor, anchor)
        };
        Some(Selection {
            start,
            end,
            linewise: self.mode == Mode::VisualLine,
            block,
        })
    }

    pub fn is_selected(&self, row: usize, col: usize) -> bool {
        let Some(selection) = self.selection() else {
            return false;
        };
        if selection.block {
            row >= selection.start.0
                && row <= selection.end.0
                && col >= selection.start.1
                && col <= selection.end.1
        } else if selection.linewise {
            row >= selection.start.0 && row <= selection.end.0
        } else {
            (row, col) >= selection.start && (row, col) <= selection.end
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> Outcome {
        if self.plain {
            // No modes to record: `.` cannot replay across a plain edit and the
            // per-key text snapshot would only cost allocations.
            return self.handle_key_inner(key);
        }
        if self.replaying {
            return self.handle_key_inner(key);
        }
        let was_normal = self.mode == Mode::Normal;
        let dot = was_normal && key.code == KeyCode::Char('.');
        let undo_redo = was_normal && is_undo_redo(&key);
        if dot || undo_redo {
            // `.` is never part of a recording, and undo/redo are not changes
            // themselves. Drop any count prefix captured before them.
            self.recording = None;
        }
        let start = self.recording.is_none()
            && !dot
            && !undo_redo
            && key.code != KeyCode::Esc
            && matches!(self.mode, Mode::Normal | Mode::Insert);
        // Insert mode can be entered by the host (focus, history recall) with
        // no `i`/`a` key to record. Replay it as `i` so `.` still works.
        let implicit_insert = self.mode == Mode::Insert;
        let before = start.then(|| self.text());
        let outcome = self.handle_key_inner(key);
        if let Some(before) = before {
            let mut keys = Vec::with_capacity(2);
            if implicit_insert {
                keys.push(KeyEvent::new(KeyCode::Char('i'), KeyModifiers::NONE));
            }
            keys.push(key);
            self.recording = Some(Record { keys, before });
        } else if let Some(record) = self.recording.as_mut() {
            if !dot && !undo_redo {
                record.keys.push(key);
            }
        }
        if outcome == Outcome::PasteClipboard {
            // The host performs the paste outside the editor, so the recorded
            // keys would not reproduce it. Drop the partial recording rather
            // than replay a change that silently loses the pasted text.
            self.recording = None;
        }
        self.finalize_record();
        outcome
    }

    /// Finish a recording once the change is over: normal mode, no pending
    /// count/operator/prefix, and the buffer actually changed.
    fn finalize_record(&mut self) {
        let Some(record) = self.recording.as_ref() else {
            return;
        };
        if self.mode != Mode::Normal || !self.normal_idle() {
            return;
        }
        let copy = Record {
            keys: record.keys.clone(),
            before: record.before.clone(),
        };
        self.recording = None;
        if self.text() != copy.before {
            self.last_change = Some(copy.keys);
        }
    }

    /// `.`: replay the last completed change. A count before `.` replaces the
    /// original count instead of stacking with it.
    fn repeat_last_change(&mut self, count: Option<usize>) {
        let Some(keys) = self.last_change.clone() else {
            return;
        };
        let keys = replace_repeat_count(keys, count);
        self.replaying = true;
        for key in keys {
            self.handle_key_inner(key);
        }
        self.replaying = false;
    }

    fn handle_key_inner(&mut self, key: KeyEvent) -> Outcome {
        self.yanked = None;
        if key.code == KeyCode::Esc {
            // Plain editing has no mode to leave, so Esc stays with the host:
            // it steps out to the transcript or aborts a running turn there.
            if self.plain {
                return Outcome::Ignored;
            }
            self.finish_block_insert();
            self.cancel();
            return Outcome::Ignored;
        }
        if self.leader {
            self.leader = false;
            return match key.code {
                KeyCode::Char(c) => leader_action(c).map_or(Outcome::Ignored, Outcome::Action),
                _ => Outcome::Ignored,
            };
        }
        if let Some(inner) = self.pending_object.take() {
            let op = self.op.take();
            if matches!(key.code, KeyCode::Char('w')) {
                if let (Some(op), Some(range)) = (op, self.word_object(inner)) {
                    self.apply_operator(op, range);
                }
            } else {
                self.count = None;
            }
            return Outcome::Ignored;
        }
        if let Some(kind) = self.pending_find.take() {
            if let KeyCode::Char(c) = key.code {
                self.resolve_find(kind, c);
            } else {
                self.count = None;
            }
            return Outcome::Ignored;
        }
        if self.pending_replace {
            self.pending_replace = false;
            if let KeyCode::Char(c) = key.code {
                self.replace_chars(c);
            } else {
                self.count = None;
            }
            return Outcome::Ignored;
        }
        if self.pending_g {
            self.pending_g = false;
            if matches!(key.code, KeyCode::Char('g')) {
                let target = self.count.take().map(|n| n.saturating_sub(1)).unwrap_or(0);
                self.goto_row(target);
            } else {
                self.count = None;
            }
            return Outcome::Ignored;
        }
        if self.pending_z {
            self.pending_z = false;
            if matches!(key.code, KeyCode::Char('z')) {
                self.center_next.set(true);
            }
            self.count = None;
            return Outcome::Ignored;
        }

        match self.mode {
            Mode::Insert => self.insert_key(key),
            Mode::Normal => self.normal_key(key),
            Mode::Visual | Mode::VisualLine | Mode::VisualBlock => self.visual_key(key),
        }
    }

    #[cfg(test)]
    pub fn layout(&self, width: usize, height: usize) -> Layout {
        let mut layout = self.wrap(width);
        self.fit(&mut layout, height);
        layout
    }

    /// Wrap the buffer without deciding a viewport. The host measures the
    /// prompt with this and reuses the result for the actual draw.
    pub fn wrap(&self, width: usize) -> Layout {
        let width = width.max(1);
        let mut segments: Vec<Segment> = Vec::new();
        let mut cursor_line = 0;
        let mut cursor_col = 0;

        for (row, line) in self.lines.iter().enumerate() {
            let chars: Vec<char> = line.chars().collect();
            let mut text = String::new();
            let mut segment_width = 0usize;
            let mut start_col = 0usize;

            if row == self.row && self.col == 0 {
                cursor_line = segments.len();
                cursor_col = 0;
            }

            for (index, &ch) in chars.iter().enumerate() {
                let ch_width = glyphs::char_width(ch);
                if segment_width + ch_width > width && !text.is_empty() {
                    segments.push(Segment {
                        text: std::mem::take(&mut text),
                        row,
                        start_col,
                    });
                    start_col = index;
                    segment_width = 0;
                }
                if row == self.row && self.col == index {
                    cursor_line = segments.len();
                    cursor_col = segment_width;
                }
                text.push(ch);
                segment_width += ch_width;
            }

            if row == self.row && self.col >= chars.len() {
                if segment_width >= width {
                    segments.push(Segment {
                        text: std::mem::take(&mut text),
                        row,
                        start_col,
                    });
                    start_col = chars.len();
                    segment_width = 0;
                }
                cursor_line = segments.len();
                cursor_col = segment_width;
            }

            segments.push(Segment {
                text,
                row,
                start_col,
            });
        }

        if segments.is_empty() {
            segments.push(Segment {
                text: String::new(),
                row: 0,
                start_col: 0,
            });
        }

        Layout {
            segments,
            cursor_line,
            cursor_col,
            offset: 0,
        }
    }

    /// Fit an already wrapped layout into `height` rows, keeping the cursor in
    /// view and remembering the scroll position across frames.
    pub fn fit(&self, layout: &mut Layout, height: usize) {
        let height = height.max(1);
        let max_offset = layout.segments.len().saturating_sub(height);
        if height > 1 && self.center_next.replace(false) {
            // `zz`: put the cursor row in the middle of the viewport.
            let offset = layout
                .cursor_line
                .saturating_sub(height / 2)
                .min(max_offset);
            layout.offset = offset;
            self.scroll.set(offset);
            return;
        }
        layout.offset = if height <= 1 {
            // The host probes with height 1 to measure the draft; don't let
            // that probe move the real viewport.
            layout.cursor_line.min(max_offset)
        } else {
            let mut offset = self.scroll.get().min(max_offset);
            if layout.cursor_line < offset {
                offset = layout.cursor_line;
            } else if layout.cursor_line >= offset + height {
                offset = layout.cursor_line + 1 - height;
            }
            let offset = offset.min(max_offset);
            self.scroll.set(offset);
            offset
        };
    }

    // ----------------------------------------------------------------- modes

    fn insert_key(&mut self, key: KeyEvent) -> Outcome {
        // Ctrl-V pastes the desktop clipboard. Most terminals cannot report
        // Shift with a control chord, so they deliver Ctrl-Shift-V as plain
        // Ctrl-V; accepting both is the only way the shortcut reaches us.
        // Terminals that do report the shift send `v`+SHIFT or `V`.
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && !key.modifiers.contains(KeyModifiers::ALT)
            && matches!(key.code, KeyCode::Char('v') | KeyCode::Char('V'))
        {
            return Outcome::PasteClipboard;
        }
        // A wrapped line needs Shift or Alt: bare Enter still submits. Kitty
        // protocol terminals (and tmux with `extended-keys on`) report
        // Shift-Enter as its own key; Alt-Enter is the legacy fallback, since
        // the terminal sends it as ESC CR and no keyboard enhancement is
        // needed to tell it from a plain Enter. Ctrl-Enter is deliberately not
        // a newline key.
        if key.code == KeyCode::Enter
            && key
                .modifiers
                .intersects(KeyModifiers::SHIFT | KeyModifiers::ALT)
        {
            self.newline();
            return Outcome::Ignored;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            match key.code {
                // Ctrl-Enter sends like a plain Enter instead of wrapping.
                KeyCode::Enter => return Outcome::Submit,
                KeyCode::Char('j') => self.newline(),
                KeyCode::Char('w') => self.delete_word(),
                KeyCode::Char('u') => self.delete_to_start(),
                KeyCode::Char('k') => self.delete_to_end(),
                KeyCode::Char('a') => self.home(),
                KeyCode::Char('e') => self.end(),
                KeyCode::Char('h') => self.backspace(),
                // A chord is never text, so consuming it here would only drop
                // the key. The host's git-window toggle opens from insert mode
                // too; the window records the prompt's mode when it opens and
                // restores it on close, so the editor need not change mode.
                KeyCode::Char('g') => return Outcome::Action("git_changes"),
                _ => {}
            }
            return Outcome::Ignored;
        }
        match key.code {
            KeyCode::Enter => return Outcome::Submit,
            // `\@` is the escape for a literal `@` at a place the picker
            // would otherwise claim: drop the backslash and keep the sign.
            KeyCode::Char('@') if self.escaped_at_sign() => {
                self.backspace();
                self.insert_char('@');
            }
            KeyCode::Char('@') if self.at_word_start() => return Outcome::FilePicker,
            KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::ALT) => self.insert_char(c),
            KeyCode::Backspace => self.backspace(),
            KeyCode::Delete => self.delete(),
            KeyCode::Left => self.left(),
            KeyCode::Right => self.right(),
            KeyCode::Up => self.up(),
            KeyCode::Down => self.down(),
            KeyCode::Home => self.home(),
            KeyCode::End => self.end(),
            KeyCode::Tab => self.insert_str_raw("    "),
            _ => {}
        }
        Outcome::Ignored
    }

    fn normal_key(&mut self, key: KeyEvent) -> Outcome {
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            // Ctrl-Shift-V pastes the desktop clipboard here too; a bare
            // Ctrl-V stays Vim's block-visual entry.
            if key.modifiers.contains(KeyModifiers::SHIFT)
                && matches!(key.code, KeyCode::Char('v') | KeyCode::Char('V'))
            {
                return Outcome::PasteClipboard;
            }
            match key.code {
                KeyCode::Char('r') => self.redo(),
                KeyCode::Char('k') => return Outcome::History(-1),
                KeyCode::Char('j') => return Outcome::History(1),
                KeyCode::Char('v') | KeyCode::Char('V') => self.enter_visual_block(),
                KeyCode::Char('a') => {
                    let n = self.take_count();
                    self.adjust_number(n as isize);
                }
                KeyCode::Char('x') => {
                    let n = self.take_count();
                    self.adjust_number(-(n as isize));
                }
                _ => {}
            }
            return Outcome::Ignored;
        }
        match key.code {
            KeyCode::Esc => self.cancel(),
            KeyCode::Enter => {
                let n = self.take_count();
                self.move_rows(n as isize);
                self.col = self.first_non_blank(self.row);
            }
            KeyCode::Left => self.motion_char('h'),
            KeyCode::Right => self.motion_char('l'),
            KeyCode::Up => self.motion_char('k'),
            KeyCode::Down => self.motion_char('j'),
            KeyCode::Home => self.motion_char('0'),
            KeyCode::End => self.motion_char('$'),
            KeyCode::Delete => {
                let n = self.take_count();
                self.delete_chars(n);
            }
            KeyCode::Backspace => self.motion_char('h'),
            // Tab cycles the focused session's mode forward. A pending
            // count/operator must not leak into the next motion. Shift-Tab
            // cycles backward in the host, so the editor must not treat it as
            // a plain Tab.
            KeyCode::Tab if !key.modifiers.contains(KeyModifiers::SHIFT) => {
                self.reset_pending();
                return Outcome::Action("toggle-mode");
            }
            KeyCode::Char(c) => return self.normal_char(c),
            _ => {}
        }
        Outcome::Ignored
    }

    fn normal_char(&mut self, c: char) -> Outcome {
        match c {
            '<' if self.op.is_none() && self.count.is_none() => {
                return Outcome::Action("pane-prev");
            }
            '>' if self.op.is_none() && self.count.is_none() => {
                return Outcome::Action("pane-next");
            }
            ' ' if self.op.is_none() && self.count.is_none() => {
                self.leader = true;
                return Outcome::Ignored;
            }
            // Vim-adjacent `Z` (Shift+z) quits the TUI from normal mode.
            'Z' if self.op.is_none() && self.count.is_none() => {
                return Outcome::Action("quit");
            }
            // `q` closes the focused pane, but never the last one.
            'q' if self.op.is_none() && self.count.is_none() => {
                return Outcome::Action("close-pane");
            }
            '1'..='9' => {
                self.push_count(c);
                return Outcome::Ignored;
            }
            '0' if self.count.is_some() => {
                self.push_count(c);
                return Outcome::Ignored;
            }
            _ => {}
        }

        // `j`/`k` stay Vim line motions; prompt history is on Ctrl-J/Ctrl-K.
        if let Some(op) = self.op {
            let doubled = matches!(
                (op, c),
                (Op::Delete, 'd') | (Op::Change, 'c') | (Op::Yank, 'y')
            );
            if doubled {
                let n = self.take_count();
                self.op = None;
                let end = (self.row + n.saturating_sub(1)).min(self.lines.len() - 1);
                self.apply_operator(
                    op,
                    Range::Lines {
                        start: self.row,
                        end,
                    },
                );
                return Outcome::Ignored;
            }
            if c == 'i' || c == 'a' {
                self.pending_object = Some(c == 'i');
                return Outcome::Ignored;
            }
            self.motion_char(c);
            return Outcome::Ignored;
        }

        match c {
            '.' => {
                let count = self.count.take();
                self.repeat_last_change(count);
            }
            'z' => self.pending_z = true,
            'h' | 'l' | 'j' | 'k' | 'w' | 'W' | 'b' | 'B' | 'e' | 'E' | '0' | '^' | '$' | 'f'
            | 'F' | 't' | 'T' | ';' | ',' => self.motion_char(c),
            'g' => self.pending_g = true,
            'G' => {
                let target = self
                    .count
                    .take()
                    .map(|n| n.saturating_sub(1))
                    .unwrap_or(self.lines.len() - 1);
                self.goto_row(target);
            }
            'i' => self.start_insert(InsertAt::Cursor),
            'a' => self.start_insert(InsertAt::After),
            'I' => {
                self.col = self.first_non_blank(self.row);
                self.start_insert(InsertAt::Cursor);
            }
            'A' => {
                self.col = self.line_len();
                self.start_insert(InsertAt::Cursor);
            }
            'o' => self.open_line(true),
            'O' => self.open_line(false),
            'x' => {
                let n = self.take_count();
                self.delete_chars(n);
            }
            'X' => {
                let n = self.take_count();
                self.backspace_chars(n);
            }
            'D' => {
                self.op = Some(Op::Delete);
                self.motion_char('$');
            }
            'C' => {
                self.op = Some(Op::Change);
                self.motion_char('$');
            }
            'Y' => {
                let n = self.take_count();
                let end = (self.row + n.saturating_sub(1)).min(self.lines.len() - 1);
                self.apply_operator(
                    Op::Yank,
                    Range::Lines {
                        start: self.row,
                        end,
                    },
                );
            }
            's' => {
                self.op = Some(Op::Change);
                self.motion_char('l');
            }
            'S' => {
                let n = self.take_count();
                let end = (self.row + n.saturating_sub(1)).min(self.lines.len() - 1);
                self.apply_operator(
                    Op::Change,
                    Range::Lines {
                        start: self.row,
                        end,
                    },
                );
            }
            'r' => self.pending_replace = true,
            '~' => {
                let n = self.take_count();
                self.toggle_case(n);
            }
            'J' => {
                let n = self.take_count();
                self.join_lines(n);
            }
            'u' => self.undo(),
            'p' => {
                let n = self.take_count();
                self.paste_register(true, n);
            }
            'P' => {
                let n = self.take_count();
                self.paste_register(false, n);
            }
            'v' => self.enter_visual(false),
            'V' => self.enter_visual(true),
            'd' => self.op = Some(Op::Delete),
            'c' => self.op = Some(Op::Change),
            'y' => self.op = Some(Op::Yank),
            _ => self.reset_pending(),
        }
        Outcome::Ignored
    }

    fn visual_key(&mut self, key: KeyEvent) -> Outcome {
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            if matches!(key.code, KeyCode::Char('v') | KeyCode::Char('V')) {
                self.enter_visual_block();
            }
            return Outcome::Ignored;
        }
        match key.code {
            KeyCode::Esc => self.cancel(),
            KeyCode::Char('v') => {
                if self.mode == Mode::Visual {
                    self.cancel();
                } else {
                    self.mode = Mode::Visual;
                }
            }
            KeyCode::Char('V') => {
                self.mode = if self.mode == Mode::VisualLine {
                    Mode::Visual
                } else {
                    Mode::VisualLine
                };
            }
            KeyCode::Char('o') => {
                if let Some(anchor) = self.anchor {
                    self.anchor = Some((self.row, self.col));
                    self.set_pos(anchor);
                }
            }
            KeyCode::Char('d') | KeyCode::Char('x') => self.visual_operator(Op::Delete),
            KeyCode::Char('y') => self.visual_operator(Op::Yank),
            KeyCode::Char('c') => self.visual_operator(Op::Change),
            KeyCode::Char('p') | KeyCode::Char('P') => self.visual_paste(),
            KeyCode::Char('~') => self.visual_toggle_case(),
            KeyCode::Char('J') => self.visual_join(),
            KeyCode::Char('>') => self.visual_indent(false),
            KeyCode::Char('<') => self.visual_indent(true),
            KeyCode::Char('I') if self.mode == Mode::VisualBlock => self.block_insert(false),
            KeyCode::Char('A') if self.mode == Mode::VisualBlock => self.block_insert(true),
            KeyCode::Left => self.motion_char('h'),
            KeyCode::Right => self.motion_char('l'),
            KeyCode::Up => self.motion_char('k'),
            KeyCode::Down => self.motion_char('j'),
            KeyCode::Home => self.motion_char('0'),
            KeyCode::End => self.motion_char('$'),
            KeyCode::Char('G') => {
                let target = self
                    .count
                    .take()
                    .map(|n| n.saturating_sub(1))
                    .unwrap_or(self.lines.len() - 1);
                self.goto_row(target);
            }
            KeyCode::Char('g') => self.pending_g = true,
            KeyCode::Char(c @ '1'..='9') => self.push_count(c),
            KeyCode::Char('0') if self.count.is_some() => self.push_count('0'),
            KeyCode::Char(c) => self.motion_char(c),
            _ => {}
        }
        Outcome::Ignored
    }

    // -------------------------------------------------------------- motions

    fn motion_char(&mut self, c: char) {
        match c {
            'j' | 'k' => {
                let n = self.take_count();
                let target = if c == 'j' {
                    (self.row + n).min(self.lines.len() - 1)
                } else {
                    self.row.saturating_sub(n)
                };
                if let Some(op) = self.op.take() {
                    self.apply_operator(
                        op,
                        Range::Lines {
                            start: self.row.min(target),
                            end: self.row.max(target),
                        },
                    );
                } else {
                    let preferred = self.preferred.unwrap_or(self.col);
                    self.preferred = Some(preferred);
                    self.row = target;
                    self.col = preferred.min(self.line_len().saturating_sub(1));
                }
                return;
            }
            'g' => {
                self.pending_g = true;
                return;
            }
            'f' | 'F' | 't' | 'T' => {
                self.pending_find = Some(match c {
                    'f' => FindKind::To,
                    'F' => FindKind::ToBack,
                    't' => FindKind::Fill,
                    _ => FindKind::FillBack,
                });
                return;
            }
            ';' | ',' => {
                let Some((kind, target)) = self.last_find else {
                    return;
                };
                let kind = if c == ',' { kind.reversed() } else { kind };
                self.resolve_find(kind, target);
                return;
            }
            _ => {}
        }

        let op = self.op.take();
        let n = self.take_count();
        let motion = match c {
            'h' => Motion::Chars {
                target: (self.row, self.col.saturating_sub(n)),
                inclusive: false,
            },
            'l' => Motion::Chars {
                target: (self.row, (self.col + n).min(self.line_len())),
                inclusive: false,
            },
            'w' => Motion::Chars {
                target: self.word_motion('w', n),
                inclusive: false,
            },
            'W' => Motion::Chars {
                target: self.word_motion('W', n),
                inclusive: false,
            },
            'b' => Motion::Chars {
                target: self.word_motion('b', n),
                inclusive: false,
            },
            'B' => Motion::Chars {
                target: self.word_motion('B', n),
                inclusive: false,
            },
            'e' => Motion::Chars {
                target: self.word_motion('e', n),
                inclusive: true,
            },
            'E' => Motion::Chars {
                target: self.word_motion('E', n),
                inclusive: true,
            },
            '0' => Motion::Chars {
                target: (self.row, 0),
                inclusive: false,
            },
            '^' => Motion::Chars {
                target: (self.row, self.first_non_blank(self.row)),
                inclusive: false,
            },
            '$' => Motion::Chars {
                target: (self.row, self.line_len().saturating_sub(1)),
                inclusive: true,
            },
            _ => return,
        };
        self.commit_motion(motion, op);
    }

    fn commit_motion(&mut self, motion: Motion, op: Option<Op>) {
        match motion {
            Motion::Chars { target, inclusive } => {
                if let Some(op) = op {
                    self.apply_operator(
                        op,
                        Range::Chars {
                            start: (self.row, self.col),
                            end: target,
                            inclusive,
                        },
                    );
                } else {
                    self.preferred = None;
                    self.move_to(target);
                }
            }
        }
    }

    fn goto_row(&mut self, target: usize) {
        let target = target.min(self.lines.len() - 1);
        if let Some(op) = self.op.take() {
            self.apply_operator(
                op,
                Range::Lines {
                    start: self.row.min(target),
                    end: self.row.max(target),
                },
            );
        } else {
            self.row = target;
            self.col = self.first_non_blank(self.row);
            self.preferred = None;
        }
    }

    fn resolve_find(&mut self, kind: FindKind, target: char) {
        let n = self.take_count();
        let Some(col) = self.find_target(kind, target, n) else {
            return;
        };
        self.last_find = Some((kind, target));
        let pos = (self.row, col);
        if let Some(op) = self.op.take() {
            self.apply_operator(
                op,
                Range::Chars {
                    start: (self.row, self.col),
                    end: pos,
                    inclusive: matches!(kind, FindKind::To | FindKind::Fill),
                },
            );
        } else {
            self.move_to(pos);
        }
    }

    fn find_target(&self, kind: FindKind, target: char, count: usize) -> Option<usize> {
        let chars: Vec<char> = self.line().chars().collect();
        let mut col = self.col;
        for _ in 0..count.max(1) {
            match kind {
                FindKind::To | FindKind::Fill => {
                    let mut index = col + 1;
                    while index < chars.len() && chars[index] != target {
                        index += 1;
                    }
                    if index >= chars.len() {
                        return None;
                    }
                    if kind == FindKind::Fill {
                        if index == col + 1 {
                            return None;
                        }
                        col = index - 1;
                    } else {
                        col = index;
                    }
                }
                FindKind::ToBack | FindKind::FillBack => {
                    if col == 0 {
                        return None;
                    }
                    let mut index = col - 1;
                    loop {
                        if chars[index] == target {
                            break;
                        }
                        if index == 0 {
                            return None;
                        }
                        index -= 1;
                    }
                    if kind == FindKind::FillBack {
                        if index + 1 == col {
                            return None;
                        }
                        col = index + 1;
                    } else {
                        col = index;
                    }
                }
            }
        }
        Some(col)
    }

    fn word_motion(&self, kind: char, count: usize) -> Pos {
        let big = kind.is_uppercase();
        let flat: Vec<char> = self.flat_buffer();
        let len = flat.len();
        let mut index = self.to_flat((self.row, self.col));

        for _ in 0..count.max(1) {
            match kind.to_ascii_lowercase() {
                'w' => {
                    if index >= len {
                        break;
                    }
                    let class = class_of(flat[index], big);
                    if class != 0 {
                        while index < len && class_of(flat[index], big) == class {
                            index += 1;
                        }
                    }
                    while index < len && class_of(flat[index], big) == 0 {
                        index += 1;
                    }
                }
                'b' => {
                    if index == 0 {
                        break;
                    }
                    index -= 1;
                    while index > 0 && class_of(flat[index], big) == 0 {
                        index -= 1;
                    }
                    if class_of(flat[index], big) == 0 {
                        break;
                    }
                    let class = class_of(flat[index], big);
                    while index > 0 && class_of(flat[index - 1], big) == class {
                        index -= 1;
                    }
                }
                'e' => {
                    if index + 1 >= len {
                        break;
                    }
                    index += 1;
                    while index < len && class_of(flat[index], big) == 0 {
                        index += 1;
                    }
                    if index >= len {
                        break;
                    }
                    let class = class_of(flat[index], big);
                    while index + 1 < len && class_of(flat[index + 1], big) == class {
                        index += 1;
                    }
                }
                _ => break,
            }
        }

        self.pos_from_flat(index)
    }

    // -------------------------------------------------------------- operators

    fn apply_operator(&mut self, op: Op, range: Range) {
        let (text, linewise, start) = self.range_snapshot(range);
        let block = matches!(range, Range::Block { .. });
        // Deletes are as likely to be pasted elsewhere as yanks are, so both
        // offer their text to the system clipboard. `change` stays out: the
        // text it removes is usually an intermediate step, not the result.
        if matches!(op, Op::Yank | Op::Delete) {
            let mut yanked = text.join("\n");
            // Vim's linewise yank ends with a newline, so pasting it into the
            // system clipboard keeps whole-line semantics.
            if linewise {
                yanked.push('\n');
            }
            self.yanked = Some(yanked);
        }
        self.register = Register {
            lines: text,
            linewise,
            block,
        };
        match op {
            Op::Yank => {
                self.set_pos(start);
                self.clamp_normal();
            }
            Op::Delete => {
                self.begin_change();
                self.delete_range(range);
                self.set_pos(start);
                self.clamp_normal();
            }
            Op::Change => {
                self.begin_change();
                if block {
                    let (top, bottom) = match range {
                        Range::Block { top, bottom, .. } => (top, bottom),
                        _ => unreachable!("block range"),
                    };
                    self.delete_range(range);
                    self.set_pos(start);
                    self.col = self.col.min(self.line_len());
                    self.block_insert = Some(BlockInsert {
                        top,
                        bottom,
                        before: self.lines[top].chars().collect(),
                    });
                    self.mode = Mode::Insert;
                } else if linewise {
                    let (start_row, end_row) = match range {
                        Range::Lines { start, end } => (start.min(end), start.max(end)),
                        Range::Chars { .. } | Range::Block { .. } => unreachable!("linewise range"),
                    };
                    self.change_lines(start_row, end_row);
                } else {
                    self.delete_range(range);
                    self.set_pos(start);
                    self.col = self.col.min(self.line_len());
                    self.mode = Mode::Insert;
                }
            }
        }
    }

    fn range_snapshot(&self, range: Range) -> (Vec<String>, bool, Pos) {
        match range {
            Range::Chars {
                start,
                end,
                inclusive,
            } => {
                let (start, end) = self.normalize_chars(start, end, inclusive);
                (self.extract_chars(start, end), false, start)
            }
            Range::Lines { start, end } => {
                let start = start.min(end).min(self.lines.len() - 1);
                let end = start.max(end.min(self.lines.len() - 1));
                (
                    self.lines[start..=end].to_vec(),
                    true,
                    (start, self.first_non_blank(start)),
                )
            }
            Range::Block {
                top,
                bottom,
                left,
                right,
            } => {
                let top = top.min(self.lines.len() - 1);
                let bottom = bottom.max(top).min(self.lines.len() - 1);
                let mut lines = Vec::new();
                for line in &self.lines[top..=bottom] {
                    let chars: Vec<char> = line.chars().collect();
                    let from = left.min(chars.len());
                    let to = (right + 1).min(chars.len()).max(from);
                    lines.push(chars[from..to].iter().collect());
                }
                (lines, false, (top, left))
            }
        }
    }

    fn delete_range(&mut self, range: Range) {
        match range {
            Range::Chars {
                start,
                end,
                inclusive,
            } => {
                let (start, end) = self.normalize_chars(start, end, inclusive);
                self.delete_chars_between(start, end);
            }
            Range::Lines { start, end } => self.delete_lines(start, end),
            Range::Block {
                top,
                bottom,
                left,
                right,
            } => self.delete_block(top, bottom, left, right),
        }
    }

    /// Remove the selected columns from each row, leaving rows shorter than
    /// `left` alone. Block deletes never join lines.
    fn delete_block(&mut self, top: usize, bottom: usize, left: usize, right: usize) {
        let bottom = bottom.min(self.lines.len().saturating_sub(1));
        for row in top.min(bottom)..=bottom {
            let len = self.line_len_at(row);
            if left >= len {
                continue;
            }
            let end = (right + 1).min(len);
            let from = char_to_byte(&self.lines[row], left);
            let to = char_to_byte(&self.lines[row], end);
            self.lines[row].replace_range(from..to, "");
        }
    }

    fn normalize_chars(&self, a: Pos, b: Pos, inclusive: bool) -> (Pos, Pos) {
        let (start, end, inclusive) = if a <= b {
            (a, b, inclusive)
        } else {
            (b, a, false)
        };
        let end = if inclusive {
            if end.1 < self.line_len_at(end.0) {
                (end.0, end.1 + 1)
            } else {
                end
            }
        } else {
            end
        };
        (start, end)
    }

    fn extract_chars(&self, start: Pos, end: Pos) -> Vec<String> {
        let (start_row, start_col) = start;
        let (end_row, end_col) = end;
        if start_row == end_row {
            let text: String = self.lines[start_row]
                .chars()
                .skip(start_col)
                .take(end_col.saturating_sub(start_col))
                .collect();
            return vec![text];
        }
        let mut lines = Vec::new();
        lines.push(self.lines[start_row].chars().skip(start_col).collect());
        lines.extend(self.lines[start_row + 1..end_row].iter().cloned());
        lines.push(self.lines[end_row].chars().take(end_col).collect());
        lines
    }

    fn delete_chars_between(&mut self, start: Pos, end: Pos) {
        if start == end {
            return;
        }
        let (start_row, start_col) = start;
        let (end_row, end_col) = end;
        if start_row == end_row {
            let from = char_to_byte(&self.lines[start_row], start_col);
            let to = char_to_byte(&self.lines[start_row], end_col);
            self.lines[start_row].replace_range(from..to, "");
        } else {
            let from = char_to_byte(&self.lines[start_row], start_col);
            let to = char_to_byte(&self.lines[end_row], end_col);
            let head = self.lines[start_row][..from].to_string();
            let tail = self.lines[end_row][to..].to_string();
            self.lines[start_row] = head + &tail;
            self.lines.drain(start_row + 1..=end_row);
        }
    }

    fn delete_lines(&mut self, start: usize, end: usize) {
        let start = start.min(self.lines.len() - 1);
        let end = end.min(self.lines.len() - 1).max(start);
        self.lines.drain(start..=end);
        if self.lines.is_empty() {
            self.lines.push(String::new());
        }
        self.row = start.min(self.lines.len() - 1);
        self.col = self.first_non_blank(self.row);
    }

    fn change_lines(&mut self, start: usize, end: usize) {
        self.delete_lines(start, end);
        if !(self.lines.len() == 1 && self.lines[0].is_empty()) {
            let at = start.min(self.lines.len());
            self.lines.insert(at, String::new());
            self.row = at;
        } else {
            self.row = 0;
        }
        self.col = 0;
        self.mode = Mode::Insert;
    }

    fn word_object(&self, inner: bool) -> Option<Range> {
        let chars: Vec<char> = self.line().chars().collect();
        if chars.is_empty() {
            return None;
        }
        let col = self.col.min(chars.len() - 1);
        let class = class_of(chars[col], false);
        let mut start = col;
        while start > 0 && class_of(chars[start - 1], false) == class {
            start -= 1;
        }
        let mut end = col;
        while end + 1 < chars.len() && class_of(chars[end + 1], false) == class {
            end += 1;
        }
        if inner || class == 0 {
            return Some(Range::Chars {
                start: (self.row, start),
                end: (self.row, end),
                inclusive: true,
            });
        }
        while end + 1 < chars.len() && chars[end + 1].is_whitespace() {
            end += 1;
        }
        Some(Range::Chars {
            start: (self.row, start),
            end: (self.row, end),
            inclusive: true,
        })
    }

    // ---------------------------------------------------------------- visual

    fn enter_visual(&mut self, linewise: bool) {
        self.anchor = Some((self.row, self.col));
        self.mode = if linewise {
            Mode::VisualLine
        } else {
            Mode::Visual
        };
        self.reset_pending();
    }

    fn enter_visual_block(&mut self) {
        // From normal mode start a rectangle at the cursor; from another
        // visual mode convert the existing selection in place.
        if !matches!(
            self.mode,
            Mode::Visual | Mode::VisualLine | Mode::VisualBlock
        ) {
            self.anchor = Some((self.row, self.col));
        }
        self.mode = Mode::VisualBlock;
        self.reset_pending();
        // `reset_pending` clears counts but not the anchor.
    }

    fn selection_range(&self, selection: Selection) -> Range {
        if selection.block {
            Range::Block {
                top: selection.start.0,
                bottom: selection.end.0,
                left: selection.start.1,
                right: selection.end.1,
            }
        } else if selection.linewise {
            Range::Lines {
                start: selection.start.0,
                end: selection.end.0,
            }
        } else {
            Range::Chars {
                start: selection.start,
                end: selection.end,
                inclusive: true,
            }
        }
    }

    fn visual_operator(&mut self, op: Op) {
        let Some(selection) = self.selection() else {
            self.cancel();
            return;
        };
        let range = self.selection_range(selection);
        self.apply_operator(op, range);
        self.anchor = None;
        if op != Op::Change {
            self.mode = Mode::Normal;
            self.clamp_normal();
        }
    }

    fn visual_paste(&mut self) {
        let Some(selection) = self.selection() else {
            return;
        };
        let range = self.selection_range(selection);
        let register = self.register.clone();
        self.apply_operator(Op::Delete, range);
        self.register = register;
        self.paste_register(false, 1);
        self.mode = Mode::Normal;
        self.anchor = None;
        self.clamp_normal();
    }

    fn visual_toggle_case(&mut self) {
        let Some(selection) = self.selection() else {
            return;
        };
        self.begin_change();
        for row in selection.start.0..=selection.end.0 {
            let chars_len = self.line_len_at(row);
            let from = if selection.block {
                selection.start.1
            } else if selection.linewise {
                0
            } else if row == selection.start.0 {
                selection.start.1
            } else {
                0
            };
            let to = if selection.block {
                (selection.end.1 + 1).min(chars_len)
            } else if selection.linewise {
                chars_len
            } else if row == selection.end.0 {
                (selection.end.1 + 1).min(chars_len)
            } else {
                chars_len
            };
            let mut chars: Vec<char> = self.lines[row].chars().collect();
            for ch in chars.iter_mut().take(to).skip(from.min(to)) {
                *ch = toggle_case(*ch);
            }
            self.lines[row] = chars.into_iter().collect();
        }
        self.mode = Mode::Normal;
        self.anchor = None;
        self.set_pos(selection.start);
        self.clamp_normal();
    }

    // ----------------------------------------------------------- insert-side

    fn insert_char(&mut self, ch: char) {
        if ch == '\t' {
            for _ in 0..4 {
                self.insert_char(' ');
            }
            return;
        }
        if ch == '\n' {
            self.newline();
            return;
        }
        let index = char_to_byte(self.line(), self.col);
        self.lines[self.row].insert(index, ch);
        self.col += 1;
    }

    fn insert_str_raw(&mut self, text: &str) {
        for ch in text.chars() {
            self.insert_char(ch);
        }
    }

    fn newline(&mut self) {
        let index = char_to_byte(self.line(), self.col);
        let tail = self.lines[self.row].split_off(index);
        self.row += 1;
        self.col = 0;
        self.lines.insert(self.row, tail);
    }

    fn backspace(&mut self) {
        if self.col > 0 {
            let end = char_to_byte(self.line(), self.col);
            let start = char_to_byte(self.line(), self.col - 1);
            self.lines[self.row].replace_range(start..end, "");
            self.col -= 1;
        } else if self.row > 0 {
            let current = self.lines.remove(self.row);
            self.row -= 1;
            self.col = self.line_len();
            self.lines[self.row].push_str(&current);
        }
    }

    fn delete(&mut self) {
        if self.col < self.line_len() {
            let start = char_to_byte(self.line(), self.col);
            let end = char_to_byte(self.line(), self.col + 1);
            self.lines[self.row].replace_range(start..end, "");
        } else if self.row + 1 < self.lines.len() {
            let next = self.lines.remove(self.row + 1);
            self.lines[self.row].push_str(&next);
        }
    }

    fn left(&mut self) {
        if self.col > 0 {
            self.col -= 1;
        } else if self.row > 0 {
            self.row -= 1;
            self.col = self.line_len();
        }
        self.preferred = None;
    }

    fn right(&mut self) {
        if self.col < self.line_len() {
            self.col += 1;
        } else if self.row + 1 < self.lines.len() {
            self.row += 1;
            self.col = 0;
        }
        self.preferred = None;
    }

    fn up(&mut self) {
        let preferred = self.preferred.unwrap_or(self.col);
        if self.row > 0 {
            self.row -= 1;
            self.col = preferred.min(self.line_len());
        }
        self.preferred = Some(preferred);
    }

    fn down(&mut self) {
        let preferred = self.preferred.unwrap_or(self.col);
        if self.row + 1 < self.lines.len() {
            self.row += 1;
            self.col = preferred.min(self.line_len());
        }
        self.preferred = Some(preferred);
    }

    fn home(&mut self) {
        self.col = 0;
        self.preferred = None;
    }

    fn end(&mut self) {
        self.col = self.line_len();
        self.preferred = None;
    }

    fn delete_to_start(&mut self) {
        let end = char_to_byte(self.line(), self.col);
        self.lines[self.row].replace_range(..end, "");
        self.col = 0;
    }

    fn delete_to_end(&mut self) {
        let start = char_to_byte(self.line(), self.col);
        self.lines[self.row].truncate(start);
    }

    fn delete_word(&mut self) {
        if self.col == 0 {
            self.backspace();
            return;
        }
        let chars: Vec<char> = self.line().chars().collect();
        let mut start = self.col;
        while start > 0 && chars[start - 1].is_whitespace() {
            start -= 1;
        }
        while start > 0 && !chars[start - 1].is_whitespace() {
            start -= 1;
        }
        let from = char_to_byte(self.line(), start);
        let to = char_to_byte(self.line(), self.col);
        self.lines[self.row].replace_range(from..to, "");
        self.col = start;
    }

    fn start_insert(&mut self, at: InsertAt) {
        self.begin_change();
        let len = self.line_len();
        self.col = match at {
            InsertAt::Cursor => self.col.min(len),
            InsertAt::After => (self.col + 1).min(len),
        };
        self.mode = Mode::Insert;
    }

    fn open_line(&mut self, below: bool) {
        self.begin_change();
        if below {
            if self.row + 1 == self.lines.len() {
                self.lines.push(String::new());
            } else {
                self.lines.insert(self.row + 1, String::new());
            }
            self.row += 1;
        } else {
            self.lines.insert(self.row, String::new());
        }
        self.col = 0;
        self.mode = Mode::Insert;
    }

    fn delete_chars(&mut self, count: usize) {
        let len = self.line_len();
        if self.col >= len {
            return;
        }
        self.begin_change();
        let end = (self.col + count).min(len);
        self.delete_chars_between((self.row, self.col), (self.row, end));
        self.clamp_normal();
    }

    fn backspace_chars(&mut self, count: usize) {
        if self.col == 0 {
            return;
        }
        self.begin_change();
        let start = self.col.saturating_sub(count);
        self.delete_chars_between((self.row, start), (self.row, self.col));
        self.clamp_normal();
    }

    fn replace_chars(&mut self, replacement: char) {
        let count = self.take_count();
        let len = self.line_len();
        if self.col + count > len {
            return;
        }
        self.begin_change();
        let mut chars: Vec<char> = self.lines[self.row].chars().collect();
        for ch in chars.iter_mut().skip(self.col).take(count) {
            *ch = replacement;
        }
        self.lines[self.row] = chars.into_iter().collect();
        self.col = (self.col + count - 1).min(len.saturating_sub(1));
    }

    fn toggle_case(&mut self, count: usize) {
        let len = self.line_len();
        if len == 0 {
            return;
        }
        self.begin_change();
        let start = self.col;
        let end = (self.col + count).min(len);
        let mut chars: Vec<char> = self.lines[self.row].chars().collect();
        for ch in chars.iter_mut().take(end).skip(start) {
            *ch = toggle_case(*ch);
        }
        self.lines[self.row] = chars.into_iter().collect();
        self.col = end.saturating_sub(1);
    }

    /// `Ctrl-a`/`Ctrl-x`: add `delta` to the number at or after the cursor on
    /// the current line. Leading zeros keep their width and an explicit sign is
    /// preserved, so `007` → `008` and `-5` → `-4`.
    fn adjust_number(&mut self, delta: isize) {
        if delta == 0 {
            return;
        }
        let chars: Vec<char> = self.line().chars().collect();
        let Some(digit_start) = (self.col..chars.len()).find(|&i| chars[i].is_ascii_digit()) else {
            return;
        };
        let mut begin = digit_start;
        while begin > 0 && chars[begin - 1].is_ascii_digit() {
            begin -= 1;
        }
        let mut end = digit_start;
        while end < chars.len() && chars[end].is_ascii_digit() {
            end += 1;
        }
        let (sign, explicit_plus) = match begin.checked_sub(1).map(|i| chars[i]) {
            Some('-') => {
                begin -= 1;
                (-1i128, false)
            }
            Some('+') => {
                begin -= 1;
                (1i128, true)
            }
            _ => (1i128, false),
        };
        let digits: String = chars[digit_start..end].iter().collect();
        let Ok(value) = digits.parse::<u128>() else {
            return;
        };
        let signed = sign * value as i128 + delta as i128;
        let pad = digits.len() > 1 && digits.starts_with('0');
        let mut body = signed.unsigned_abs().to_string();
        if pad && body.len() < digits.len() {
            body = format!("{}{body}", "0".repeat(digits.len() - body.len()));
        }
        let mut replacement = String::new();
        if signed < 0 {
            replacement.push('-');
        } else if explicit_plus {
            replacement.push('+');
        }
        replacement.push_str(&body);

        self.begin_change();
        let from = char_to_byte(&self.lines[self.row], begin);
        let to = char_to_byte(&self.lines[self.row], end);
        self.lines[self.row].replace_range(from..to, &replacement);
        // Keep the cursor on the first digit of the updated number.
        self.col = begin + usize::from(signed < 0 || explicit_plus);
        self.clamp_normal();
    }

    /// `>`/`<` in visual mode: shift every covered line by four spaces and
    /// keep the selection, so `>`/`<` can be pressed again until `Esc`. Only
    /// reachable from visual mode; normal `>`/`<` stay pane actions.
    fn visual_indent(&mut self, outdent: bool) {
        let Some(selection) = self.selection() else {
            return;
        };
        let start = selection.start.0;
        let end = selection.end.0.min(self.lines.len() - 1);
        // Shift per row, so both ends of the selection can follow the text.
        let shifts: Vec<isize> = (start..=end)
            .map(|row| {
                if outdent {
                    let leading = self.lines[row]
                        .chars()
                        .take_while(|ch| *ch == ' ')
                        .count()
                        .min(4);
                    -(leading as isize)
                } else if self.lines[row].is_empty() {
                    0
                } else {
                    4
                }
            })
            .collect();
        self.begin_change();
        for (row, shift) in (start..=end).zip(shifts.iter()) {
            if *shift > 0 {
                self.lines[row].insert_str(0, "    ");
            } else if *shift < 0 {
                let to = char_to_byte(&self.lines[row], (-*shift) as usize);
                self.lines[row].replace_range(..to, "");
            }
        }
        let adjust = |(row, col): Pos, shifts: &[isize]| {
            if row < start || row > end {
                return (row, col);
            }
            let max = self.line_len_at(row).saturating_sub(1);
            let col = (col as isize + shifts[row - start]).clamp(0, max as isize);
            (row, col as usize)
        };
        let anchor = self.anchor.map(|anchor| adjust(anchor, &shifts));
        let cursor = adjust((self.row, self.col), &shifts);
        self.anchor = anchor;
        self.row = cursor.0;
        self.col = cursor.1;
        self.preferred = None;
        self.reset_pending();
    }

    fn join_lines(&mut self, count: usize) {
        let count = count.max(2);
        let end = (self.row + count - 1).min(self.lines.len() - 1);
        if self.row >= end {
            return;
        }
        self.begin_change();
        let start = self.row;
        self.join_from(start, end);
        self.col = self.first_non_blank(self.row);
    }

    /// Join `start..=end` into one line with single spaces, as Vim's `J` does.
    fn join_from(&mut self, start: usize, end: usize) {
        let end = end.min(self.lines.len() - 1);
        if start >= end {
            return;
        }
        let mut joined = self.lines[start].trim_end().to_string();
        for line in &self.lines[start + 1..=end] {
            let next = line.trim_start();
            if !joined.is_empty() && !joined.ends_with(' ') && !next.is_empty() {
                joined.push(' ');
            }
            joined.push_str(next);
        }
        self.lines[start] = joined;
        self.lines.drain(start + 1..=end);
    }

    /// `J` in visual mode joins every line the selection touches.
    fn visual_join(&mut self) {
        let Some(selection) = self.selection() else {
            return;
        };
        let start = selection.start.0;
        let end = selection.end.0;
        if start >= end {
            self.mode = Mode::Normal;
            self.anchor = None;
            self.clamp_normal();
            return;
        }
        self.begin_change();
        self.join_from(start, end);
        self.row = start;
        self.col = self.first_non_blank(start);
        self.mode = Mode::Normal;
        self.anchor = None;
        self.clamp_normal();
    }

    /// `I`/`A` in visual-block mode: type once, replay the insertion on every
    /// row of the rectangle when insert mode ends.
    fn block_insert(&mut self, after: bool) {
        let Some(selection) = self.selection() else {
            return;
        };
        let top = selection.start.0;
        let bottom = selection.end.0;
        let at = if after {
            selection.end.1 + 1
        } else {
            selection.start.1
        };
        self.begin_change();
        self.row = top;
        let len = self.line_len();
        if at > len {
            let pad = " ".repeat(at - len);
            self.lines[top].push_str(&pad);
        }
        self.col = at.min(self.line_len());
        self.block_insert = Some(BlockInsert {
            top,
            bottom,
            before: self.lines[top].chars().collect(),
        });
        self.anchor = None;
        self.mode = Mode::Insert;
        self.reset_pending();
    }

    fn finish_block_insert(&mut self) {
        let Some(state) = self.block_insert.take() else {
            return;
        };
        if self.mode != Mode::Insert {
            return;
        }
        let after: Vec<char> = self.lines[state.top].chars().collect();
        let (at, inserted) = inserted_segment(&state.before, &after);
        if inserted.is_empty() {
            return;
        }
        let bottom = state.bottom.min(self.lines.len().saturating_sub(1));
        for row in state.top + 1..=bottom {
            let len = self.line_len_at(row);
            let pad = at.saturating_sub(len);
            let text = format!("{}{inserted}", " ".repeat(pad));
            let col = at.min(len);
            let index = char_to_byte(&self.lines[row], col);
            self.lines[row].insert_str(index, &text);
        }
    }

    fn paste_register(&mut self, after: bool, count: usize) {
        if self.register.is_empty() || count == 0 {
            return;
        }
        let lines = self.register.lines.clone();
        self.paste_lines(
            &lines,
            self.register.linewise,
            self.register.block,
            after,
            count,
        );
    }

    fn paste_lines(
        &mut self,
        lines: &[String],
        linewise: bool,
        block: bool,
        after: bool,
        count: usize,
    ) {
        if lines.is_empty() || count == 0 {
            return;
        }
        self.begin_change();
        if block {
            let start = if after && self.line_len() > 0 {
                self.col + 1
            } else {
                self.col
            };
            let mut row = self.row;
            for _ in 0..count.max(1) {
                for line in lines {
                    while row >= self.lines.len() {
                        self.lines.push(String::new());
                    }
                    let len = self.line_len_at(row);
                    let col = start.min(len);
                    let pad = start.saturating_sub(len);
                    let text = format!("{}{line}", " ".repeat(pad));
                    let index = char_to_byte(&self.lines[row], col);
                    self.lines[row].insert_str(index, &text);
                    row += 1;
                }
            }
            self.row = row.saturating_sub(1).min(self.lines.len() - 1);
            self.col = start.min(self.line_len());
            self.clamp_normal();
        } else if linewise {
            let at = if after { self.row + 1 } else { self.row };
            for repeat in 0..count {
                for (offset, line) in lines.iter().enumerate() {
                    let index = at + repeat * lines.len() + offset;
                    self.lines.insert(index.min(self.lines.len()), line.clone());
                }
            }
            self.row = at.min(self.lines.len() - 1);
            self.col = self.first_non_blank(self.row);
        } else {
            let text = lines.join("\n").repeat(count);
            let mut pos = (self.row, self.col);
            if after && self.line_len() > 0 {
                pos.1 += 1;
            }
            let end = self.insert_at(pos, &text);
            self.row = end.0;
            self.col = end.1.saturating_sub(1);
            self.clamp_normal();
        }
    }

    fn insert_at(&mut self, (row, col): Pos, text: &str) -> Pos {
        let parts: Vec<&str> = text.split('\n').collect();
        if parts.len() == 1 {
            let index = char_to_byte(&self.lines[row], col);
            self.lines[row].insert_str(index, parts[0]);
            return (row, col + parts[0].chars().count());
        }
        let index = char_to_byte(&self.lines[row], col);
        let tail = self.lines[row].split_off(index);
        self.lines[row].push_str(parts[0]);
        let last = parts.len() - 1;
        for (offset, part) in parts.iter().enumerate().skip(1) {
            if offset == last {
                self.lines.insert(row + offset, format!("{part}{tail}"));
            } else {
                self.lines.insert(row + offset, (*part).to_string());
            }
        }
        (row + last, parts[last].chars().count())
    }

    // ------------------------------------------------------------- utilities

    fn line(&self) -> &str {
        &self.lines[self.row]
    }

    fn line_len(&self) -> usize {
        self.line().chars().count()
    }

    fn line_len_at(&self, row: usize) -> usize {
        self.lines[row].chars().count()
    }

    fn first_non_blank(&self, row: usize) -> usize {
        self.lines[row]
            .chars()
            .position(|ch| !ch.is_whitespace())
            .unwrap_or(0)
    }

    fn at_word_start(&self) -> bool {
        self.col == 0
            || self
                .line()
                .chars()
                .nth(self.col.saturating_sub(1))
                .is_some_and(|ch| ch.is_whitespace())
    }

    /// A `\` right before the cursor, itself at a word start, escapes the
    /// `@` so it lands as text instead of opening the file picker. Requiring
    /// the word start keeps Windows-style paths such as `a\@b` untouched.
    fn escaped_at_sign(&self) -> bool {
        if self.col == 0 {
            return false;
        }
        let chars: Vec<char> = self.line().chars().collect();
        if chars.get(self.col - 1) != Some(&'\\') {
            return false;
        }
        self.col == 1 || chars.get(self.col - 2).is_some_and(|ch| ch.is_whitespace())
    }

    fn push_count(&mut self, ch: char) {
        let digit = ch.to_digit(10).unwrap_or(0) as usize;
        self.count = Some(
            self.count
                .unwrap_or(0)
                .saturating_mul(10)
                .saturating_add(digit),
        );
    }

    fn take_count(&mut self) -> usize {
        self.count.take().unwrap_or(1).max(1)
    }

    fn reset_pending(&mut self) {
        self.count = None;
        self.op = None;
        self.pending_g = false;
        self.pending_z = false;
        self.pending_find = None;
        self.pending_replace = false;
        self.pending_object = None;
        self.leader = false;
    }

    fn cancel(&mut self) {
        self.reset_pending();
        self.anchor = None;
        self.block_insert = None;
        if self.plain {
            self.mode = Mode::Insert;
            return;
        }
        if matches!(
            self.mode,
            Mode::Insert | Mode::Visual | Mode::VisualLine | Mode::VisualBlock
        ) {
            self.mode = Mode::Normal;
        }
        self.clamp_normal();
        self.preferred = None;
    }

    fn move_to(&mut self, (row, col): Pos) {
        self.row = row.min(self.lines.len() - 1);
        let len = self.line_len();
        self.col = if self.mode == Mode::Insert {
            col.min(len)
        } else {
            col.min(len.saturating_sub(1))
        };
    }

    fn move_rows(&mut self, delta: isize) {
        let row = self.row as isize + delta;
        self.row = row.clamp(0, self.lines.len() as isize - 1) as usize;
        self.col = self.col.min(self.line_len().saturating_sub(1));
    }

    fn set_pos(&mut self, (row, col): Pos) {
        self.row = row.min(self.lines.len().saturating_sub(1));
        self.col = col;
    }

    fn clamp_normal(&mut self) {
        self.col = self.col.min(self.line_len().saturating_sub(1));
    }

    fn snapshot(&self) -> Snapshot {
        Snapshot {
            lines: self.lines.clone(),
            row: self.row,
            col: self.col,
        }
    }

    fn begin_change(&mut self) {
        self.undo.push(self.snapshot());
        self.redo.clear();
    }

    fn undo(&mut self) {
        let Some(snapshot) = self.undo.pop() else {
            return;
        };
        self.redo.push(self.snapshot());
        self.restore(snapshot);
    }

    fn redo(&mut self) {
        let Some(snapshot) = self.redo.pop() else {
            return;
        };
        self.undo.push(self.snapshot());
        self.restore(snapshot);
    }

    fn restore(&mut self, snapshot: Snapshot) {
        self.lines = snapshot.lines;
        if self.lines.is_empty() {
            self.lines.push(String::new());
        }
        self.block_insert = None;
        self.row = snapshot.row.min(self.lines.len() - 1);
        self.col = snapshot.col;
        self.mode = Mode::Normal;
        self.reset_pending();
        self.preferred = None;
        self.clamp_normal();
    }

    fn flat_buffer(&self) -> Vec<char> {
        let mut flat = Vec::new();
        for (row, line) in self.lines.iter().enumerate() {
            if row > 0 {
                flat.push('\n');
            }
            flat.extend(line.chars());
        }
        flat
    }

    fn to_flat(&self, (row, col): Pos) -> usize {
        let mut index = 0;
        for line in &self.lines[..row] {
            index += line.chars().count() + 1;
        }
        index + col
    }

    fn pos_from_flat(&self, index: usize) -> Pos {
        let mut remaining = index;
        for (row, line) in self.lines.iter().enumerate() {
            let len = line.chars().count();
            if remaining <= len {
                return (row, remaining);
            }
            remaining -= len + 1;
        }
        let row = self.lines.len() - 1;
        (row, self.lines[row].chars().count())
    }
}

#[derive(Debug, Clone, Copy)]
enum InsertAt {
    Cursor,
    After,
}

fn class_of(ch: char, big_word: bool) -> u8 {
    if ch.is_whitespace() {
        0
    } else if big_word || ch.is_alphanumeric() || ch == '_' {
        1
    } else {
        2
    }
}

fn toggle_case(ch: char) -> char {
    if ch.is_uppercase() {
        ch.to_lowercase().next().unwrap_or(ch)
    } else {
        ch.to_uppercase().next().unwrap_or(ch)
    }
}

/// Keys that walk the undo tree rather than editing: they never start or join
/// a `.` recording.
fn is_undo_redo(key: &KeyEvent) -> bool {
    match key.code {
        KeyCode::Char('u') => !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT),
        KeyCode::Char('r') => key.modifiers.contains(KeyModifiers::CONTROL),
        _ => false,
    }
}

/// Replace a recorded leading count with the count typed before `.`. Vim
/// applies the new count to the whole change, so `3x` followed by `2.`
/// deletes two characters, not five.
fn replace_repeat_count(mut keys: Vec<KeyEvent>, count: Option<usize>) -> Vec<KeyEvent> {
    let Some(count) = count else {
        return keys;
    };
    let starts_with_count = keys
        .first()
        .is_some_and(|key| matches!(key.code, KeyCode::Char('1'..='9')));
    if starts_with_count {
        while keys
            .first()
            .is_some_and(|key| matches!(key.code, KeyCode::Char('0'..='9')))
        {
            keys.remove(0);
        }
    }
    let mut prefix: Vec<KeyEvent> = count
        .to_string()
        .chars()
        .map(|ch| KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE))
        .collect();
    prefix.extend(keys);
    prefix
}

/// The insertion between `before` and `after`, as (char column, text).
/// Used to replay a block insert: the prefix/suffix are unchanged edits.
fn inserted_segment(before: &[char], after: &[char]) -> (usize, String) {
    let mut prefix = 0;
    while prefix < before.len() && prefix < after.len() && before[prefix] == after[prefix] {
        prefix += 1;
    }
    let mut suffix = 0;
    while suffix < before.len() - prefix
        && suffix < after.len() - prefix
        && before[before.len() - 1 - suffix] == after[after.len() - 1 - suffix]
    {
        suffix += 1;
    }
    let inserted = after[prefix..after.len() - suffix].iter().collect();
    (prefix, inserted)
}

fn char_to_byte(text: &str, char_index: usize) -> usize {
    text.char_indices()
        .nth(char_index)
        .map(|(byte, _)| byte)
        .unwrap_or(text.len())
}

/// Leader (`<Space>xx`) actions. These mirror the mappings the embedded editor
/// used to install: plain letters stay native, TUI features live behind Space.
pub(super) fn leader_action(ch: char) -> Option<&'static str> {
    Some(match ch {
        'o' => "sessions",
        'f' => "fzf",
        's' => "grep",
        'w' => "stats",
        'g' => "git_changes",
        'h' => "timeline",
        'c' => "colorscheme",
        'b' => "processes",
        'a' => "approvals",
        'n' => "new-session",
        'W' => "new-worktree",
        'v' => "layout-horizontal",
        't' => "layout-tabby",
        'r' => "layout-fibonacci",
        'd' => "layout-hacker",
        'l' => "layout-cycle",
        'x' => "abort",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn editor_with(text: &str) -> Editor {
        let mut editor = Editor::new();
        editor.set_text(text);
        // Tests start in normal mode at the first line, so motions are explicit.
        editor.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        press(&mut editor, "gg");
        editor
    }

    fn key(editor: &mut Editor, code: KeyCode) -> Outcome {
        editor.handle_key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn press(editor: &mut Editor, text: &str) {
        for ch in text.chars() {
            key(editor, KeyCode::Char(ch));
        }
    }

    fn ctrl(editor: &mut Editor, ch: char) -> Outcome {
        editor.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL))
    }

    #[test]
    fn ctrl_g_opens_the_git_window_from_insert_mode_without_typing() {
        // The chord is never text: it must reach the host action instead of
        // landing a BEL in the draft, and the editor must stay in insert mode
        // so the user can keep typing when the window is dismissed.
        let mut editor = Editor::new();
        assert_eq!(editor.mode(), Mode::Insert);
        assert_eq!(ctrl(&mut editor, 'g'), Outcome::Action("git_changes"));
        assert_eq!(editor.text(), "", "the chord must not insert a character");
        assert_eq!(editor.mode(), Mode::Insert);
    }

    #[test]
    fn ctrl_g_is_the_same_action_from_normal_mode() {
        // Guard: the normal-mode path keeps its meaning. The host binding is
        // checked separately; here the editor must not invent a different one.
        let mut editor = editor_with("kept");
        let _ = ctrl(&mut editor, 'g');
        assert_eq!(editor.text(), "kept", "no character may be inserted");
        assert_eq!(editor.mode(), Mode::Normal);
    }

    #[test]
    fn other_insert_mode_keys_keep_their_meaning() {
        // Only `Ctrl-g` became an action: plain text and the other control
        // chords must still edit the draft.
        let mut editor = Editor::new();
        key(&mut editor, KeyCode::Char('g'));
        assert_eq!(editor.text(), "g", "a plain `g` is text");
        assert_eq!(ctrl(&mut editor, 'h'), Outcome::Ignored);
        assert_eq!(editor.text(), "", "`Ctrl-h` still deletes back");
        key(&mut editor, KeyCode::Char('x'));
        key(&mut editor, KeyCode::Char('y'));
        assert_eq!(ctrl(&mut editor, 'w'), Outcome::Ignored);
        assert_eq!(editor.text(), "", "`Ctrl-w` still deletes a word");
    }

    #[test]
    fn mode_badges_are_compact() {
        assert_eq!(Mode::Normal.short_label(), "N");
        assert_eq!(Mode::Insert.short_label(), "I");
        assert_eq!(Mode::Visual.short_label(), "V");
        assert_eq!(Mode::VisualLine.short_label(), "VL");
    }

    #[test]
    fn insert_mode_types_and_submits() {
        let mut editor = Editor::new();
        for ch in "hello".chars() {
            key(&mut editor, KeyCode::Char(ch));
        }
        assert_eq!(editor.text(), "hello");
        assert_eq!(editor.mode(), Mode::Insert);
        assert_eq!(key(&mut editor, KeyCode::Enter), Outcome::Submit);
    }

    #[test]
    fn plain_mode_types_any_letter_without_a_mode_switch() {
        let mut editor = Editor::new();
        editor.set_plain(true);
        // Letters that are Vim commands in normal mode must be typed verbatim.
        for ch in "dw gx0i".chars() {
            key(&mut editor, KeyCode::Char(ch));
        }
        assert_eq!(editor.text(), "dw gx0i");
        assert_eq!(editor.mode(), Mode::Insert);
        assert_eq!(key(&mut editor, KeyCode::Enter), Outcome::Submit);
    }

    #[test]
    fn plain_mode_keeps_esc_for_the_host() {
        let mut editor = Editor::new();
        editor.set_plain(true);
        press(&mut editor, "hi");
        // No normal mode to fall into: the host uses Esc to leave the prompt.
        assert_eq!(key(&mut editor, KeyCode::Esc), Outcome::Ignored);
        assert_eq!(editor.mode(), Mode::Insert);
        assert_eq!(editor.text(), "hi");
        // Typing continues immediately afterwards.
        press(&mut editor, "!");
        assert_eq!(editor.text(), "hi!");
    }

    #[test]
    fn plain_mode_keeps_arrow_keys_and_ctrl_chords() {
        let mut editor = Editor::new();
        editor.set_plain(true);
        press(&mut editor, "alpha beta");
        // Ctrl-W drops the word before the cursor, like a shell prompt, and
        // leaves the separating space behind.
        ctrl(&mut editor, 'w');
        assert_eq!(editor.text(), "alpha ");
        // Arrows move the caret and Backspace deletes behind it: one step left
        // puts the caret after `a`, so Backspace removes that `a`.
        key(&mut editor, KeyCode::Left);
        key(&mut editor, KeyCode::Backspace);
        assert_eq!(editor.text(), "alph ");
        // Home and End are ordinary motions in plain mode too.
        key(&mut editor, KeyCode::Home);
        press(&mut editor, ">");
        assert_eq!(editor.text(), ">alph ");
        key(&mut editor, KeyCode::End);
        press(&mut editor, "!");
        assert_eq!(editor.text(), ">alph !");
    }

    #[test]
    fn switching_to_plain_and_back_keeps_the_draft_and_cursor() {
        let mut editor = Editor::new();
        editor.set_text("draft §text");
        editor.set_plain(true);
        assert!(editor.is_plain());
        assert_eq!(editor.text(), "draft §text");

        editor.set_plain(false);
        assert!(!editor.is_plain());
        assert_eq!(
            editor.text(),
            "draft §text",
            "the draft survives the switch"
        );
    }

    #[test]
    fn host_calls_cannot_strand_plain_mode_in_normal() {
        let mut editor = Editor::new();
        editor.set_plain(true);
        // History recall and focus both call `enter_normal`; plain editing must
        // stay typable after it instead of leaving a mode whose keys are Vim.
        editor.enter_normal();
        assert_eq!(editor.mode(), Mode::Insert);
        press(&mut editor, "x");
        assert_eq!(editor.text(), "x");
    }

    #[test]
    fn plain_mode_survives_buffer_reset() {
        let mut editor = Editor::new();
        editor.set_plain(true);
        editor.clear();
        assert!(editor.is_plain(), "clear keeps the chosen editor");
        editor.set_text("again");
        assert!(editor.is_plain(), "set_text keeps the chosen editor");
        assert_eq!(editor.mode(), Mode::Insert);
    }

    #[test]
    fn colon_no_longer_opens_the_command_palette() {
        let mut editor = editor_with("draft");
        assert_eq!(key(&mut editor, KeyCode::Char(':')), Outcome::Ignored);

        let mut editor = editor_with("draft");
        assert_eq!(key(&mut editor, KeyCode::Char(' ')), Outcome::Ignored);
        assert_eq!(key(&mut editor, KeyCode::Char(':')), Outcome::Ignored);
    }

    #[test]
    fn esc_enters_normal_mode_and_motions_work() {
        let mut editor = editor_with("one two");
        assert_eq!(editor.mode(), Mode::Normal);
        press(&mut editor, "0");
        assert_eq!(editor.col, 0);
        press(&mut editor, "w");
        assert_eq!(editor.col, 4);
        press(&mut editor, "$");
        assert_eq!(editor.col, 6);
        press(&mut editor, "b");
        assert_eq!(editor.col, 4);
    }

    #[test]
    fn dw_dd_and_p_edit_the_buffer() {
        let mut editor = editor_with("one two three");
        press(&mut editor, "dw");
        assert_eq!(editor.text(), "two three");

        let mut editor = editor_with("one two three\nfour");
        press(&mut editor, "dd");
        assert_eq!(editor.text(), "four");
        press(&mut editor, "p");
        assert_eq!(editor.text(), "four\none two three");
    }

    #[test]
    fn counts_repeat_motions_and_operators() {
        let mut editor = editor_with("a b c d");
        press(&mut editor, "3w");
        assert_eq!(editor.col, 6);
        press(&mut editor, "0");
        press(&mut editor, "2dw");
        assert_eq!(editor.text(), "c d");
    }

    #[test]
    fn x_and_undo_restore_text() {
        let mut editor = editor_with("abc");
        press(&mut editor, "x");
        assert_eq!(editor.text(), "bc");
        press(&mut editor, "u");
        assert_eq!(editor.text(), "abc");
        ctrl(&mut editor, 'r');
        assert_eq!(editor.text(), "bc");
    }

    #[test]
    fn visual_mode_selects_and_deletes() {
        let mut editor = editor_with("hello world");
        press(&mut editor, "v");
        press(&mut editor, "ll");
        assert_eq!(editor.mode(), Mode::Visual);
        assert!(editor.is_selected(0, 0));
        assert!(editor.is_selected(0, 2));
        assert!(!editor.is_selected(0, 3));
        press(&mut editor, "d");
        assert_eq!(editor.text(), "lo world");
        assert_eq!(editor.mode(), Mode::Normal);
    }

    #[test]
    fn visual_line_mode_deletes_whole_lines() {
        let mut editor = editor_with("one\ntwo\nthree");
        press(&mut editor, "V");
        press(&mut editor, "d");
        assert_eq!(editor.text(), "two\nthree");
    }

    #[test]
    fn visual_line_g_extends_the_selection_to_the_last_line() {
        let mut editor = editor_with("one\ntwo\nthree");
        press(&mut editor, "V");
        press(&mut editor, "G");

        let selection = editor.selection().expect("visual-line selection");
        assert!(selection.linewise);
        assert_eq!(selection.start, (0, 0));
        assert_eq!(selection.end.0, 2);
        assert!(editor.is_selected(0, 0));
        assert!(editor.is_selected(1, 0));
        assert!(editor.is_selected(2, 0));
    }

    #[test]
    fn find_and_till_move_within_the_line() {
        let mut editor = editor_with("alpha beta");
        press(&mut editor, "fb");
        assert_eq!(editor.col, 6); // the `b` in "beta"
        press(&mut editor, "0");
        press(&mut editor, "dt ");
        assert_eq!(editor.text(), " beta");
    }

    #[test]
    fn paste_before_and_after_the_cursor() {
        let mut editor = editor_with("ab");
        press(&mut editor, "yl");
        press(&mut editor, "p");
        assert_eq!(editor.text(), "aab");
        press(&mut editor, "u");
        assert_eq!(editor.text(), "ab");
    }

    #[test]
    fn pasted_tabs_expand_so_indentation_survives() {
        let mut editor = Editor::new();
        editor.paste("def f():\n\tif x:\n\t\treturn 1\n");
        assert_eq!(editor.text(), "def f():\n    if x:\n        return 1\n");

        // Normal-mode `p` reads the clipboard through the register path.
        let mut editor = Editor::new();
        editor.paste_external("a\n\tb", true);
        assert_eq!(editor.text(), "a\n    b");
    }

    #[test]
    fn yanks_are_offered_for_the_system_clipboard() {
        let mut editor = editor_with("one\ntwo");
        press(&mut editor, "yy");
        assert_eq!(editor.take_yanked().as_deref(), Some("one\n"));
        assert_eq!(editor.take_yanked(), None);

        press(&mut editor, "j");
        press(&mut editor, "Vy");
        assert_eq!(editor.take_yanked().as_deref(), Some("two\n"));

        let mut editor = editor_with("hello");
        press(&mut editor, "vll");
        press(&mut editor, "y");
        assert_eq!(editor.take_yanked().as_deref(), Some("hel"));
    }

    #[test]
    fn deletes_are_offered_for_the_system_clipboard() {
        // `dd` on a linewise range keeps Vim's trailing newline, so the
        // clipboard gets a whole line rather than a fragment.
        let mut editor = editor_with("one\ntwo");
        press(&mut editor, "dd");
        assert_eq!(editor.take_yanked().as_deref(), Some("one\n"));
        assert_eq!(editor.text(), "two");
        assert_eq!(editor.take_yanked(), None);

        // The same line, deleted linewise from visual mode.
        let mut editor = editor_with("one\ntwo");
        press(&mut editor, "Vd");
        assert_eq!(editor.take_yanked().as_deref(), Some("one\n"));

        // Visual `d` over a partial selection is characterwise.
        let mut editor = editor_with("hello");
        press(&mut editor, "vll");
        press(&mut editor, "d");
        assert_eq!(editor.take_yanked().as_deref(), Some("hel"));
        assert_eq!(editor.text(), "lo");

        // `D` deletes to the end of the line.
        let mut editor = editor_with("hello");
        press(&mut editor, "llD");
        assert_eq!(editor.take_yanked().as_deref(), Some("llo"));

        // `c` still only fills the register: the removed text is a step on the
        // way to the edit, not the result the user meant to copy.
        let mut editor = editor_with("abc");
        press(&mut editor, "cw");
        assert_eq!(editor.take_yanked(), None);
        assert!(editor.has_register_text());

        // Character-level deletes are excluded too.
        let mut editor = editor_with("abc");
        press(&mut editor, "x");
        assert_eq!(editor.take_yanked(), None);
    }

    #[test]
    fn ctrl_shift_v_requests_a_clipboard_paste_in_insert_mode() {
        let mut editor = Editor::new();
        assert_eq!(
            editor.handle_key(KeyEvent::new(
                KeyCode::Char('v'),
                KeyModifiers::CONTROL | KeyModifiers::SHIFT
            )),
            Outcome::PasteClipboard
        );
        // Terminals that apply Shift to the character and drop the modifier.
        assert_eq!(
            editor.handle_key(KeyEvent::new(KeyCode::Char('V'), KeyModifiers::CONTROL)),
            Outcome::PasteClipboard
        );
        // A terminal that cannot report Shift sends Ctrl-Shift-V as Ctrl-V, so
        // the unmodified chord pastes too. Ctrl-V was a no-op here before, so
        // nothing else loses a binding.
        assert_eq!(ctrl(&mut editor, 'v'), Outcome::PasteClipboard);

        // In normal mode `v` still enters visual mode.
        let mut editor = editor_with("abc");
        press(&mut editor, "v");
        assert_eq!(editor.mode(), Mode::Visual);

        // Shift keeps the clipboard shortcut in normal mode while a bare
        // Ctrl-V still opens block visual.
        let mut editor = editor_with("abc");
        assert_eq!(
            editor.handle_key(KeyEvent::new(
                KeyCode::Char('v'),
                KeyModifiers::CONTROL | KeyModifiers::SHIFT
            )),
            Outcome::PasteClipboard
        );
        assert_eq!(
            editor.handle_key(KeyEvent::new(KeyCode::Char('v'), KeyModifiers::CONTROL)),
            Outcome::Ignored
        );
        assert_eq!(editor.mode(), Mode::VisualBlock);
    }

    #[test]
    fn ctrl_v_selects_a_rectangle_and_deletes_columns() {
        let mut editor = editor_with("abc\ndef\nghi");
        press(&mut editor, "l");
        editor.handle_key(KeyEvent::new(KeyCode::Char('v'), KeyModifiers::CONTROL));
        assert_eq!(editor.mode(), Mode::VisualBlock);
        // Rows 0-1, columns 1-2.
        press(&mut editor, "jl");
        let selection = editor.selection().expect("block selection");
        assert!(selection.block);
        assert!(editor.is_selected(0, 1));
        assert!(editor.is_selected(1, 2));
        assert!(!editor.is_selected(0, 0));
        assert!(!editor.is_selected(2, 1));

        press(&mut editor, "d");
        assert_eq!(editor.mode(), Mode::Normal);
        assert_eq!(editor.text(), "a\nd\nghi");
    }

    #[test]
    fn block_yank_feeds_the_clipboard_as_columns() {
        let mut editor = editor_with("abc\ndef");
        editor.handle_key(KeyEvent::new(KeyCode::Char('v'), KeyModifiers::CONTROL));
        press(&mut editor, "jl");
        press(&mut editor, "y");
        assert_eq!(editor.take_yanked().as_deref(), Some("ab\nde"));
        assert_eq!(editor.mode(), Mode::Normal);
    }

    #[test]
    fn block_insert_replays_the_text_on_every_row() {
        let mut editor = editor_with("aa\nbb\ncc");
        editor.handle_key(KeyEvent::new(KeyCode::Char('v'), KeyModifiers::CONTROL));
        press(&mut editor, "j");
        press(&mut editor, "I");
        assert_eq!(editor.mode(), Mode::Insert);
        press(&mut editor, "//");
        editor.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(editor.mode(), Mode::Normal);
        assert_eq!(editor.text(), "//aa\n//bb\ncc");
    }

    #[test]
    fn visual_join_joins_every_selected_line() {
        let mut editor = editor_with("one\ntwo\nthree\nfour");
        press(&mut editor, "vjj");
        press(&mut editor, "J");
        assert_eq!(editor.mode(), Mode::Normal);
        assert_eq!(editor.text(), "one two three\nfour");

        let mut editor = editor_with("a\nb\nc");
        press(&mut editor, "Vj");
        press(&mut editor, "J");
        assert_eq!(editor.text(), "a b\nc");
    }

    #[test]
    fn dot_repeats_the_last_change() {
        let mut editor = editor_with("abcdefgh");
        press(&mut editor, "3x");
        assert_eq!(editor.text(), "defgh");
        // The count before `.` replaces the recorded count.
        press(&mut editor, "2.");
        assert_eq!(editor.text(), "fgh");

        // Insert-mode text is part of the change and is replayed.
        let mut editor = editor_with("one\ntwo");
        press(&mut editor, "iX");
        key(&mut editor, KeyCode::Esc);
        assert_eq!(editor.text(), "Xone\ntwo");
        press(&mut editor, "j0.");
        assert_eq!(editor.text(), "Xone\nXtwo");
    }

    #[test]
    fn dot_repeats_an_implicit_insert_session() {
        // The prompt starts in insert mode; there is no `i` key to record, but
        // `.` should still replay what was typed.
        let mut editor = Editor::new();
        press(&mut editor, "ab");
        key(&mut editor, KeyCode::Esc);
        press(&mut editor, ".");
        assert_eq!(editor.text(), "aabb");
    }

    #[test]
    fn motions_do_not_become_dot_repeats() {
        let mut editor = editor_with("abc");
        press(&mut editor, "x");
        assert_eq!(editor.text(), "bc");
        press(&mut editor, "w");
        press(&mut editor, ".");
        // The repeat still deletes a character, not the motion.
        assert_eq!(editor.text(), "b");
    }

    #[test]
    fn ctrl_a_and_ctrl_x_adjust_numbers() {
        let mut editor = editor_with("n = 41");
        press(&mut editor, "ww");
        assert_eq!(editor.col, 4);
        assert_eq!(ctrl(&mut editor, 'a'), Outcome::Ignored);
        assert_eq!(editor.text(), "n = 42");
        ctrl(&mut editor, 'x');
        assert_eq!(editor.text(), "n = 41");
        press(&mut editor, "3");
        ctrl(&mut editor, 'a');
        assert_eq!(editor.text(), "n = 44");

        let mut editor = editor_with("007");
        ctrl(&mut editor, 'a');
        assert_eq!(editor.text(), "008");

        let mut editor = editor_with("-5");
        ctrl(&mut editor, 'a');
        assert_eq!(editor.text(), "-4");
    }

    #[test]
    fn zz_centers_the_cursor_row() {
        let text = (0..40)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut editor = editor_with(&text);
        press(&mut editor, "10G");
        press(&mut editor, "zz");
        let layout = editor.layout(80, 5);
        assert_eq!(layout.cursor_line, 9);
        assert_eq!(layout.offset, 7);
    }

    #[test]
    fn visual_shift_indents_and_outdents_lines() {
        let mut editor = editor_with("a\nb\nc");
        press(&mut editor, "Vj>");
        assert_eq!(editor.mode(), Mode::VisualLine);
        assert_eq!(editor.text(), "    a\n    b\nc");
        let selection = editor.selection().expect("selection kept");
        assert!(selection.linewise);
        assert_eq!((selection.start.0, selection.end.0), (0, 1));

        // Repeating the shift keeps the same rows selected.
        press(&mut editor, ">");
        assert_eq!(editor.mode(), Mode::VisualLine);
        assert_eq!(editor.text(), "        a\n        b\nc");
        press(&mut editor, "<");
        assert_eq!(editor.mode(), Mode::VisualLine);
        assert_eq!(editor.text(), "    a\n    b\nc");

        // Extending the selection still works before another outdent.
        press(&mut editor, "j<");
        assert_eq!(editor.mode(), Mode::VisualLine);
        assert_eq!(editor.text(), "a\nb\nc");
        key(&mut editor, KeyCode::Esc);
        assert_eq!(editor.mode(), Mode::Normal);

        // Visual block shifts whole lines and keeps the rectangle.
        let mut editor = editor_with("aa\nbb");
        ctrl(&mut editor, 'v');
        press(&mut editor, "j>");
        assert_eq!(editor.mode(), Mode::VisualBlock);
        assert_eq!(editor.text(), "    aa\n    bb");
        let selection = editor.selection().expect("block selection kept");
        assert!(selection.block);
        assert!(editor.is_selected(0, 4));
        assert!(editor.is_selected(1, 4));
        press(&mut editor, ">");
        assert_eq!(editor.text(), "        aa\n        bb");
        assert!(editor.is_selected(0, 8));
    }

    #[test]
    fn visual_shift_moves_the_columns_with_the_text() {
        let mut editor = editor_with("abc");
        press(&mut editor, "vl");
        assert!(editor.is_selected(0, 0));
        assert!(editor.is_selected(0, 1));

        press(&mut editor, ">");
        assert_eq!(editor.mode(), Mode::Visual);
        assert_eq!(editor.text(), "    abc");
        assert!(editor.is_selected(0, 4));
        assert!(editor.is_selected(0, 5));
        assert!(!editor.is_selected(0, 0));

        press(&mut editor, ">");
        assert_eq!(editor.text(), "        abc");
        assert!(editor.is_selected(0, 8));
        assert!(editor.is_selected(0, 9));

        press(&mut editor, "<");
        assert_eq!(editor.text(), "    abc");
        assert!(editor.is_selected(0, 4));
        assert!(editor.is_selected(0, 5));
    }

    #[test]
    fn normal_shift_keys_still_switch_panes() {
        let mut editor = editor_with("x");
        assert_eq!(
            key(&mut editor, KeyCode::Char('>')),
            Outcome::Action("pane-next")
        );
        assert_eq!(
            key(&mut editor, KeyCode::Char('<')),
            Outcome::Action("pane-prev")
        );
    }

    #[test]
    fn external_paste_stays_in_normal_mode() {
        let mut editor = editor_with("ab");
        assert!(editor.normal_paste_ready());
        assert!(!editor.has_register_text());
        editor.paste_external("XY", true);
        assert_eq!(editor.mode(), Mode::Normal);
        assert_eq!(editor.text(), "aXYb");
        assert!(!editor.has_register_text());

        let mut editor = editor_with("one\ntwo");
        editor.paste_external("A\nB\n", true);
        assert_eq!(editor.mode(), Mode::Normal);
        assert_eq!(editor.text(), "one\nA\nB\ntwo");
    }

    #[test]
    fn pending_operator_blocks_external_paste() {
        let mut editor = editor_with("ab");
        press(&mut editor, "d");
        assert!(!editor.normal_paste_ready());
    }

    #[test]
    fn enter_inserts_a_newline_on_ctrl_j() {
        let mut editor = Editor::new();
        press(&mut editor, "ab");
        editor.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL));
        press(&mut editor, "cd");
        assert_eq!(editor.text(), "ab\ncd");
    }

    #[test]
    fn a_modified_enter_wraps_the_line_instead_of_submitting() {
        // Kitty protocol terminals report Shift-Enter; Alt-Enter arrives as
        // ESC CR on every terminal, so it wraps without keyboard support.
        for modifiers in [
            KeyModifiers::SHIFT,
            KeyModifiers::ALT,
            KeyModifiers::SHIFT | KeyModifiers::ALT,
        ] {
            let mut editor = Editor::new();
            press(&mut editor, "ab");
            assert_eq!(
                editor.handle_key(KeyEvent::new(KeyCode::Enter, modifiers)),
                Outcome::Ignored,
                "{modifiers:?} must not submit"
            );
            press(&mut editor, "cd");
            assert_eq!(editor.text(), "ab\ncd", "{modifiers:?}");
        }

        // Ctrl-Enter is not a newline key: it sends, like a plain Enter.
        let mut editor = Editor::new();
        press(&mut editor, "ab");
        assert_eq!(
            editor.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL)),
            Outcome::Submit
        );
        assert_eq!(editor.text(), "ab");

        // A bare Enter is still the submit key.
        let mut editor = Editor::new();
        press(&mut editor, "ab");
        assert_eq!(key(&mut editor, KeyCode::Enter), Outcome::Submit);
    }

    #[test]
    fn at_word_start_opens_the_file_picker() {
        let mut editor = Editor::new();
        assert_eq!(key(&mut editor, KeyCode::Char('@')), Outcome::FilePicker);
        assert_eq!(editor.text(), "");
        press(&mut editor, "a");
        assert_eq!(key(&mut editor, KeyCode::Char('@')), Outcome::Ignored);
        assert_eq!(editor.text(), "a@");
    }

    #[test]
    fn backslash_escapes_a_literal_at_sign() {
        // At the very start only `@` would open the picker, so `\@` must
        // consume the guard and leave a plain sign behind.
        let mut editor = Editor::new();
        press(&mut editor, "\\");
        assert_eq!(key(&mut editor, KeyCode::Char('@')), Outcome::Ignored);
        assert_eq!(editor.text(), "@");

        // After whitespace the same escape works and keeps the other text.
        let mut editor = Editor::new();
        press(&mut editor, "say ");
        press(&mut editor, "\\");
        assert_eq!(editor.text(), "say \\");
        assert_eq!(key(&mut editor, KeyCode::Char('@')), Outcome::Ignored);
        assert_eq!(editor.text(), "say @");

        // A backslash inside a word is just a character, so it stays.
        let mut editor = Editor::new();
        press(&mut editor, "a\\");
        assert_eq!(key(&mut editor, KeyCode::Char('@')), Outcome::Ignored);
        assert_eq!(editor.text(), "a\\@");
    }

    #[test]
    fn space_is_the_leader_in_normal_mode() {
        let mut editor = editor_with("");
        let _ = key(&mut editor, KeyCode::Char(' '));
        assert_eq!(
            key(&mut editor, KeyCode::Char('o')),
            Outcome::Action("sessions")
        );
        // Unknown leader chords are ignored.
        let _ = key(&mut editor, KeyCode::Char(' '));
        assert_eq!(key(&mut editor, KeyCode::Char('z')), Outcome::Ignored);
        // In insert mode space is a literal.
        let mut editor = Editor::new();
        key(&mut editor, KeyCode::Char(' '));
        assert_eq!(editor.text(), " ");
    }

    #[test]
    fn normal_shift_z_quits_but_insert_shift_z_types() {
        let mut editor = editor_with("");
        assert_eq!(
            key(&mut editor, KeyCode::Char('Z')),
            Outcome::Action("quit")
        );

        let mut editor = Editor::new();
        key(&mut editor, KeyCode::Char('Z'));
        assert_eq!(editor.text(), "Z");
    }

    #[test]
    fn normal_q_closes_the_pane_but_insert_q_types() {
        let mut editor = editor_with("");
        assert_eq!(
            key(&mut editor, KeyCode::Char('q')),
            Outcome::Action("close-pane")
        );

        // A pending vim prefix keeps `q` for the editor.
        let mut editor = editor_with("one");
        press(&mut editor, "2");
        assert_eq!(key(&mut editor, KeyCode::Char('q')), Outcome::Ignored);

        let mut editor = Editor::new();
        key(&mut editor, KeyCode::Char('q'));
        assert_eq!(editor.text(), "q");
    }

    #[test]
    fn leader_letters_select_layouts() {
        let mut editor = editor_with("");
        for (letter, action) in [
            ('v', "layout-horizontal"),
            ('t', "layout-tabby"),
            ('r', "layout-fibonacci"),
            ('d', "layout-hacker"),
            ('l', "layout-cycle"),
        ] {
            let _ = key(&mut editor, KeyCode::Char(' '));
            assert_eq!(
                key(&mut editor, KeyCode::Char(letter)),
                Outcome::Action(action)
            );
        }
    }

    #[test]
    fn shift_tab_is_not_a_plain_mode_toggle() {
        let mut editor = editor_with("one two");
        press(&mut editor, "2d");
        let outcome = editor.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::SHIFT));
        assert_eq!(outcome, Outcome::Ignored);
        // The editor leaves the key to the host instead of consuming the
        // pending count/operator.
        assert_eq!(editor.count, Some(2));
        assert!(editor.op.is_some());
    }

    #[test]
    fn leader_a_opens_approvals() {
        let mut editor = editor_with("");
        let _ = key(&mut editor, KeyCode::Char(' '));
        assert_eq!(
            key(&mut editor, KeyCode::Char('a')),
            Outcome::Action("approvals")
        );
    }

    #[test]
    fn leader_g_opens_the_git_window() {
        let mut editor = editor_with("");
        let _ = key(&mut editor, KeyCode::Char(' '));
        assert_eq!(
            key(&mut editor, KeyCode::Char('g')),
            Outcome::Action("git_changes")
        );
    }

    #[test]
    fn leader_s_opens_grep_picker() {
        let mut editor = editor_with("");
        let _ = key(&mut editor, KeyCode::Char(' '));
        assert_eq!(
            key(&mut editor, KeyCode::Char('s')),
            Outcome::Action("grep")
        );
    }

    #[test]
    fn leader_w_toggles_the_stats_sidebar() {
        let mut editor = editor_with("");
        let _ = key(&mut editor, KeyCode::Char(' '));
        assert_eq!(
            key(&mut editor, KeyCode::Char('w')),
            Outcome::Action("stats")
        );
    }

    #[test]
    fn normal_angle_brackets_cycle_panes() {
        let mut editor = editor_with("one");
        assert_eq!(
            key(&mut editor, KeyCode::Char('<')),
            Outcome::Action("pane-prev")
        );
        assert_eq!(
            key(&mut editor, KeyCode::Char('>')),
            Outcome::Action("pane-next")
        );

        let mut editor = Editor::new();
        assert_eq!(key(&mut editor, KeyCode::Char('<')), Outcome::Ignored);
        assert_eq!(editor.text(), "<");
    }

    #[test]
    fn normal_tab_cycles_mode_forward() {
        let mut editor = editor_with("one two");
        press(&mut editor, "2d");
        assert_eq!(
            key(&mut editor, KeyCode::Tab),
            Outcome::Action("toggle-mode")
        );
        // A half-typed count or operator is cancelled, not carried over.
        assert_eq!(editor.count, None);
        assert!(editor.op.is_none());
    }

    #[test]
    fn ctrl_j_and_k_browse_history_while_plain_j_k_move_lines() {
        let mut editor = editor_with("one\ntwo\nthree");
        assert_eq!(key(&mut editor, KeyCode::Char('j')), Outcome::Ignored);
        assert_eq!(editor.row, 1);
        assert_eq!(key(&mut editor, KeyCode::Char('k')), Outcome::Ignored);
        assert_eq!(editor.row, 0);
        assert_eq!(ctrl(&mut editor, 'k'), Outcome::History(-1));
        assert_eq!(ctrl(&mut editor, 'j'), Outcome::History(1));
        // A count keeps `j`/`k` as vim line motions.
        press(&mut editor, "2");
        assert_eq!(key(&mut editor, KeyCode::Char('j')), Outcome::Ignored);
        assert_eq!(editor.row, 2);
        // An operator keeps `j` as a linewise motion (`dj`).
        press(&mut editor, "d");
        assert_eq!(key(&mut editor, KeyCode::Char('j')), Outcome::Ignored);
    }

    #[test]
    fn k_moves_up_from_the_last_line() {
        let mut editor = editor_with("one\ntwo\nthree");
        press(&mut editor, "G");
        assert_eq!(editor.row, 2);
        assert_eq!(key(&mut editor, KeyCode::Char('k')), Outcome::Ignored);
        assert_eq!(editor.row, 1);
        assert_eq!(key(&mut editor, KeyCode::Char('k')), Outcome::Ignored);
        assert_eq!(editor.row, 0);
    }

    #[test]
    fn k_from_the_last_line_moves_up_inside_a_scrolled_viewport() {
        let mut editor = editor_with("0\n1\n2\n3\n4\n5\n6\n7");
        press(&mut editor, "G");
        let before = editor.layout(20, 4);
        assert_eq!(before.cursor_line, 7);
        assert_eq!(before.cursor_line - before.offset, 3);
        // The host measures the draft with a one-row probe before every draw.
        let _ = editor.layout(20, 1);
        assert_eq!(key(&mut editor, KeyCode::Char('k')), Outcome::Ignored);
        let after = editor.layout(20, 4);
        assert_eq!(after.cursor_line, 6);
        assert_eq!(after.offset, before.offset);
        assert_eq!(after.cursor_line - after.offset, 2);
    }

    #[test]
    fn layout_wraps_and_tracks_the_cursor() {
        let mut editor = Editor::new();
        type_text(&mut editor, "abcdef");
        let layout = editor.layout(3, 4);
        assert!(layout.segments.len() >= 2);
        assert_eq!(layout.segments[0].text, "abc");
        assert_eq!(layout.segments[1].row, 0);
        assert_eq!(layout.segments[1].start_col, 3);
    }

    fn type_text(editor: &mut Editor, text: &str) {
        for ch in text.chars() {
            key(editor, KeyCode::Char(ch));
        }
    }
}
