//! Workspace git changes window: a lazygit-style git panel for the focused
//! session's cwd.
//!
//! Three panels share the frame: `Files` (the working tree, grouped staged,
//! unstaged and untracked and nested into directories), `Branches` (local
//! branches with their upstream position) and `Commits` (recent history). The
//! panes beside the panel preview whatever the cursor is on, so a change, a
//! branch or a commit can be read without leaving the panel.
//!
//! `git` runs on scratch threads: reads are polled from `tick`, writes report
//! back on their own channel and then force a rescan, so a slow repository
//! never stalls the spinner.

use super::*;
use crate::tui::glyphs;

use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::sync::mpsc::Receiver;

/// Columns the panes must keep before the panel is worth showing.
const GIT_CHANGES_MIN_PANE_WIDTH: u16 = 36;
/// How long a scan result is trusted before the next background refresh.
const SCAN_INTERVAL: Duration = Duration::from_secs(2);
/// Quiet time after the cursor stops before its preview is built. Without it
/// every `j`/`k` shelled out to `git diff` between frames, which is what made
/// scrolling a large working tree stutter.
const PREVIEW_DEBOUNCE: Duration = Duration::from_millis(120);
/// Ceiling so a repository with a huge untracked tree cannot flood the panel.
const MAX_FILES: usize = 2000;
/// Commits the `Commits` panel keeps in memory.
const COMMIT_LIMIT: usize = 200;
/// Read at most this much of an untracked file for its diff view.
const MAX_UNTRACKED_BYTES: u64 = 256 * 1024;

/// Where the checkout stands: the branch it is on and how it relates to its
/// upstream, read from the `--branch` header of `git status`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct BranchInfo {
    /// Branch name, or `(detached)` for a detached HEAD.
    pub head: Option<String>,
    pub upstream: Option<String>,
    pub ahead: u32,
    pub behind: u32,
}

/// Slice selected diff lines into a patch `git apply --unidiff-zero` can stage
/// on its own. Context lines are kept so every hunk has an unambiguous start;
/// an unselected change splits the run, because including it would stage a line
/// the cursor did not pick. Returns the count of changed lines and the patch.
fn line_patch(lines: &[String], range: std::ops::RangeInclusive<usize>) -> Option<(usize, String)> {
    let header_end = lines.iter().position(|line| line.starts_with("@@"))?;
    let mut patch: String = lines[..header_end].join("\n");
    patch.push('\n');
    let mut body: Vec<String> = Vec::new();
    let mut selected = 0usize;
    let mut old_no = 0usize;
    let mut new_no = 0usize;
    let mut segment: Option<(usize, usize)> = None;
    let mut in_hunk = false;
    // The first hunk header carries the line numbers everything after it is
    // relative to, so it is parsed like any other instead of being skipped.
    for (index, line) in lines.iter().enumerate().skip(header_end) {
        if line.starts_with("@@") {
            flush_segment(&mut patch, &mut body, &mut segment);
            let (old_start, new_start) = parse_hunk_start(line)?;
            old_no = old_start;
            new_no = new_start;
            in_hunk = true;
            continue;
        }
        if !in_hunk {
            continue;
        }
        let sign = line.chars().next();
        let picked = range.contains(&index);
        match sign {
            Some(' ') | Some('\\') => {
                segment.get_or_insert((old_no, new_no));
                body.push(line.clone());
                if sign == Some(' ') {
                    old_no += 1;
                    new_no += 1;
                }
            }
            Some('-') if picked => {
                segment.get_or_insert((old_no, new_no));
                body.push(line.clone());
                old_no += 1;
                selected += 1;
            }
            Some('+') if picked => {
                segment.get_or_insert((old_no, new_no));
                body.push(line.clone());
                new_no += 1;
                selected += 1;
            }
            Some('-') => {
                flush_segment(&mut patch, &mut body, &mut segment);
                old_no += 1;
            }
            Some('+') => {
                flush_segment(&mut patch, &mut body, &mut segment);
                new_no += 1;
            }
            _ => {}
        }
    }

    flush_segment(&mut patch, &mut body, &mut segment);
    if selected == 0 {
        return None;
    }
    Some((selected, patch))
}

/// Close the run being collected into its own hunk header and body.
fn flush_segment(patch: &mut String, body: &mut Vec<String>, segment: &mut Option<(usize, usize)>) {
    let Some((old_start, new_start)) = segment.take() else {
        return;
    };
    // Context alone carries no change: `git apply` rejects a hunk with nothing
    // to add or remove, and the user did not pick one anyway.
    if !body
        .iter()
        .any(|line| line.starts_with('+') || line.starts_with('-'))
    {
        body.clear();
        return;
    }
    let old_count = body
        .iter()
        .filter(|line| line.starts_with(' ') || line.starts_with('-'))
        .count();
    let new_count = body
        .iter()
        .filter(|line| line.starts_with(' ') || line.starts_with('+'))
        .count();
    // A run that only adds (or only removes) consumes no line on the other
    // side, so `git diff -U0` names the line the change follows (`@@ -1,0 +2 @@`
    // inserts after old line 1). `git apply --unidiff-zero` is strict about it.
    let old_start = if old_count == 0 {
        old_start.saturating_sub(1)
    } else {
        old_start
    };
    let new_start = if new_count == 0 {
        new_start.saturating_sub(1)
    } else {
        new_start
    };
    let header = format!("@@ -{old_start},{old_count} +{new_start},{new_count} @@\n");
    patch.push_str(&header);
    for line in body.drain(..) {
        patch.push_str(&line);
        patch.push('\n');
    }
}

/// `@@ -a,b +c,d @@` → the first line number on each side.
fn parse_hunk_start(header: &str) -> Option<(usize, usize)> {
    let mut parts = header.split_whitespace();
    parts.next()?;
    let old = parts.next()?.strip_prefix('-')?;
    let new = parts.next()?.strip_prefix('+')?;
    let start = |range: &str| -> Option<usize> {
        range.split(',').next().and_then(|value| value.parse().ok())
    };
    Some((start(old)?, start(new)?))
}

/// The cursor row's background: tinted harder while the window owns the keys
/// than while it waits in the background, so the window's focus is visible at a
/// glance instead of only on the border.
/// Every key the window answers, in the order the summary has always listed
/// them. `?` renders one picker row per entry, so search and the written guide
/// cannot drift apart.
fn git_changes_help_rows(panel: Panel) -> Vec<(String, String)> {
    let mut rows: Vec<(String, String)> = vec![
        (panel.label().to_string(), panel.hint().to_string()),
        ("j k".into(), "down / up".into()),
        ("Ctrl-e/y".into(), "half a page down / up".into()),
        ("Ctrl-f/b".into(), "a page down / up · . , too".into()),
        ("< >".into(), "first / last row · Home End too".into()),
        ("h l".into(), "band above / below".into()),
        ("1 2 3 4 5".into(), "focus a band".into()),
        ("] [".into(), "next / previous panel in the band".into()),
        ("Tab".into(), "fold a directory".into()),
        ("- =".into(), "fold / unfold everything (files)".into()),
        (
            "/".into(),
            "filter the working tree: one tree, a staged path reads green and an unstaged one plain".into(),
        ),
        (
            "R".into(),
            "rescan (except in branches, which renames, and commits, which rewords)".into(),
        ),
        (
            "Enter".into(),
            "on a file: a line cursor over its diff · on a branch: check it out · elsewhere: open the text".into(),
        ),
        ("o".into(), "open the full text".into()),
        (
            "in the line cursor j k".into(),
            "move a line · g G first / last".into(),
        ),
        (
            "in the line cursor h l".into(),
            "previous / next hunk".into(),
        ),
        ("in the line cursor a".into(), "select the whole hunk".into()),
        (
            "in the line cursor Space s".into(),
            "stage · u unstage the line or the v range".into(),
        ),
        (
            "in the line cursor Esc q".into(),
            "back to the file list".into(),
        ),
        (
            "Space".into(),
            "select: stage (files) · check out a branch, commit or tag · apply a stash".into(),
        ),
        ("u".into(), "unstage · upstream menu (branches)".into()),
        (
            "x".into(),
            "discard the selection, after confirming".into(),
        ),
        (
            "d".into(),
            "discard menu (files) · drop a commit · delete a branch, tag or stash row".into(),
        ),
        (
            "a".into(),
            "stage everything, or unstage it all again".into(),
        ),
        (
            "D".into(),
            "reset menu: nuke the tree, discard either half, or soft / mixed / hard reset".into(),
        ),
        ("v".into(), "range select (files)".into()),
        ("c".into(), "commit (files) · copy a ref name · checkout by name (branches) · fixup message (commits)".into()),
        (
            "C".into(),
            "commit with the editor (files) · copy a commit".into(),
        ),
        (
            "V".into(),
            "paste a copied commit (commits, reflog)".into(),
        ),
        (
            "r".into(),
            "reword a commit · rebase onto a branch · refetch (files)".into(),
        ),
        (
            "R".into(),
            "rename a branch · reword a commit in $EDITOR".into(),
        ),
        ("M n".into(), "merge / create a branch".into()),
        (
            "T".into(),
            "tag the branch or commit under the cursor".into(),
        ),
        (
            "t".into(),
            "revert a commit with a new commit (commits)".into(),
        ),
        (
            "s f".into(),
            "squash / fixup a commit into the one below it".into(),
        ),
        (
            "p".into(),
            "cherry-pick the commit · prune missing worktrees · pull --ff-only".into(),
        ),
        (
            "A".into(),
            "amend the top commit with the staged changes".into(),
        ),
        (
            "g".into(),
            "reset menu: mixed / soft / hard (commits)".into(),
        ),
        (
            "i".into(),
            "interactive rebase from the commit · ignore the file (files)".into(),
        ),
        (
            "e".into(),
            "stop the rebase on the commit · open the file in $EDITOR".into(),
        ),
        (
            "f".into(),
            "fetch (files) · fast-forward a branch (branches)".into(),
        ),
        ("F".into(), "fetch · force checkout (branches)".into()),
        (
            "P".into(),
            "push the tag under the cursor (tags) · else the branch".into(),
        ),
        (
            "N".into(),
            "move the row to a new branch · open the worktree in a new session".into(),
        ),
        (
            "+".into(),
            "half screen: give the panes the bottom half".into(),
        ),
        (
            "W".into(),
            "split the diff into old and new columns".into(),
        ),
        (
            "w".into(),
            "commit the index without running the hooks".into(),
        ),
        (
            "S".into(),
            "stash options (files) · squash the commit and everything above it".into(),
        ),
        ("H L".into(), "scroll the diff sideways".into()),
        (
            "z Ctrl-z".into(),
            "undo / redo the last write by moving HEAD back".into(),
        ),
        (
            "Ctrl-g".into(),
            "toggle the window, from here or the session".into(),
        ),
        (
            "Esc q i".into(),
            "back to the session · no leader chords in here".into(),
        ),
    ];
    // Panel-specific rows lead, because that is what the cursor is acting on.
    rows.retain(|(key, _)| !key.is_empty());
    rows
}

fn git_changes_selection(theme: Theme, focused: bool) -> Color {
    if !focused {
        return composer_selection(theme);
    }
    let Some(base) = theme.panel.or(theme.background) else {
        // No preset: brighten the fixed slate toward the body text.
        return blend_color(COMPOSER_SELECTION, composer_text(theme), 0.20);
    };
    // Transparent accents fall back to reset, which cannot be blended.
    let tint = match composer_accent(theme) {
        accent @ Color::Rgb(..) => accent,
        _ => composer_text(theme),
    };
    blend_color(base, tint, 0.34)
}

/// Paint the cursor's row with the selection background. The focused window
/// also bolds the row, so the cursor stays apart from a `v` range's wash.
fn highlight_line(line: &mut Line<'static>, theme: Theme, focused: bool) {
    let mut style = Style::default().bg(git_changes_selection(theme, focused));
    if focused {
        style = style.add_modifier(Modifier::BOLD);
    }
    for span in &mut line.spans {
        span.style = span.style.patch(style);
    }
}

/// Rows covered by a range select but not under the cursor get a dimmer wash
/// than the cursor's own row, so the cursor stays findable inside the range.
fn range_line(line: &mut Line<'static>, theme: Theme) {
    let style = Style::default().bg(match theme.panel.or(theme.background) {
        Some(base) => blend_color(base, composer_accent(theme), 0.10),
        None => COMPOSER_SELECTION,
    });
    for span in &mut line.spans {
        span.style = span.style.patch(style);
    }
}

/// One row of a flat panel that carries a single preformatted label.
fn line_row_line(row: &LineRow, width: usize, theme: Theme) -> Line<'static> {
    let label = if row.detail.is_empty() {
        row.text.clone()
    } else {
        format!("{}  {}", row.text, row.detail)
    };
    Line::from(Span::styled(
        truncate(&label, width),
        Style::default().fg(composer_text(theme)),
    ))
}

/// A band's top border: `╭1 files · submodules ────╮`. The rule fills the rest of
/// the border, so the tab row is set into it rather than sitting on a blank row.
/// The shown panel is bold while the window has the keys; the cursor below marks
/// the selection, so the tab itself is never reversed.
fn band_header(
    section: Section,
    shown: Panel,
    focused: bool,
    width: usize,
    theme: Theme,
) -> (Line<'static>, Vec<(u16, u16, Panel)>) {
    let mut spans = Vec::new();
    let mut tabs = Vec::new();
    let mut column = 0u16;
    spans.push(Span::styled(
        format!("{} ", section.index() + 1),
        Style::default().fg(if focused {
            composer_accent(theme)
        } else {
            composer_muted(theme)
        }),
    ));
    column += 2;
    for (index, panel) in section.panels().iter().enumerate() {
        if index > 0 {
            spans.push(Span::styled(
                glyphs::sep(),
                Style::default().fg(composer_muted(theme)),
            ));
            column += 3;
        }
        // Where this label starts and how wide it is, so a click on it can focus
        // the panel without the caller re-deriving the spacing.
        let label_width = glyphs::width(panel.label()) as u16;
        tabs.push((column, label_width, *panel));
        // The tab row names the panel; the cursor below is what has the focus.
        // Reversing the shown label made the header read as the selection.
        let style = if *panel == shown {
            let style = Style::default().fg(composer_text(theme));
            if focused {
                style.add_modifier(Modifier::BOLD)
            } else {
                style
            }
        } else {
            Style::default().fg(composer_muted(theme))
        };
        spans.push(Span::styled(panel.label(), style));
        column += label_width;
    }
    let used: usize = spans
        .iter()
        .map(|span| glyphs::width(span.content.as_ref()))
        .sum();
    if used < width {
        // A trailing space keeps the last label off the rule.
        spans.push(Span::styled(
            glyphs::repeat_to(glyphs::current().rule, width - used),
            Style::default().fg(composer_inactive_border(theme)),
        ));
    }
    (Line::from(spans), tabs)
}

/// The share of the body each band asks for, in percent. The working tree and
/// history keep the most room; worktrees get their own band because a parallel
/// agent task almost always means one of them, so reaching it should not cost a
/// tab stop. Fixed, so the cursor never resizes a band.
const BAND_SHARES: [usize; 5] = [40, 15, 10, 30, 5];
/// A band is a box: a top border carrying its tabs, one row of content and a
/// bottom border. Two of those rows are the frame, so three is the floor.
const BAND_MIN_HEIGHT: usize = 3;

/// Split the body over the five bands by `BAND_SHARES`. Rows the percentages
/// leave over go to the largest remainders; on a body too short for every band
/// to keep `BAND_MIN_HEIGHT` the taller bands lend a row rather than leave one
/// band a bare header. The result always sums back to `available`.
///
/// `stash_focused` hands the stash band a much larger share: when the user is
/// working on the stash, the other bands only need a glance, so the stash gets
/// the room to show its entries.
fn band_heights(available: usize, stash_focused: bool) -> [usize; 5] {
    let shares = if stash_focused {
        [20, 10, 10, 20, 40]
    } else {
        BAND_SHARES
    };
    let mut heights = [0; 5];
    let mut remainder = [0; 5];
    for (index, share) in shares.iter().enumerate() {
        heights[index] = available * share / 100;
        remainder[index] = available * share % 100;
    }
    for _ in heights.iter().sum::<usize>()..available {
        let pick = (0..5).max_by_key(|index| remainder[*index]).unwrap_or(0);
        heights[pick] += 1;
        remainder[pick] = 0;
    }
    let floor = BAND_MIN_HEIGHT.min(available / 5);
    while let Some(short) = (0..5).find(|index| heights[*index] < floor) {
        let Some(donor) = (0..5)
            .filter(|index| heights[*index] >= BAND_MIN_HEIGHT)
            .max_by_key(|index| heights[*index])
        else {
            break;
        };
        heights[donor] -= 1;
        heights[short] += 1;
    }
    heights
}

/// The bands the window stacks, the stash last. Each one keeps its own tabs,
/// and only the focused band follows the cursor, so the others stay put.
///
/// `Worktrees` is a band of its own rather than a tab under `Files`: an agent
/// that runs a task per checkout reaches for it constantly, and a tab stop is
/// a keystroke between it and the panel above.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Section {
    #[default]
    Top,
    Worktrees,
    Middle,
    Bottom,
    Stash,
}

impl Section {
    const ALL: [Section; 5] = [
        Section::Top,
        Section::Worktrees,
        Section::Middle,
        Section::Bottom,
        Section::Stash,
    ];

    fn index(self) -> usize {
        match self {
            Self::Top => 0,
            Self::Worktrees => 1,
            Self::Middle => 2,
            Self::Bottom => 3,
            Self::Stash => 4,
        }
    }

    /// Panels this band can show, in tab order.
    fn panels(self) -> &'static [Panel] {
        match self {
            Self::Top => &[Panel::Files, Panel::Submodules],
            Self::Worktrees => &[Panel::Worktrees],
            Self::Middle => &[Panel::Branches, Panel::RemoteBranches, Panel::Tags],
            Self::Bottom => &[Panel::Commits, Panel::Reflog],
            // `stash` gets its own band at the bottom, the way lazygit's side
            // panels end with it.
            Self::Stash => &[Panel::Stash],
        }
    }
}

/// One panel of the window. The bands are always on screen together, and
/// each band shows one of its panels at a time.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Panel {
    #[default]
    Files,
    Worktrees,
    Submodules,
    Branches,
    RemoteBranches,
    Tags,
    Commits,
    Reflog,
    Stash,
}

impl Panel {
    const ALL: [Panel; 9] = [
        Panel::Files,
        Panel::Worktrees,
        Panel::Submodules,
        Panel::Branches,
        Panel::RemoteBranches,
        Panel::Tags,
        Panel::Commits,
        Panel::Reflog,
        Panel::Stash,
    ];

    fn index(self) -> usize {
        Self::ALL
            .iter()
            .position(|panel| *panel == self)
            .unwrap_or(0)
    }

    fn section(self) -> Section {
        match self {
            Self::Files | Self::Submodules => Section::Top,
            Self::Worktrees => Section::Worktrees,
            Self::Branches | Self::RemoteBranches | Self::Tags => Section::Middle,
            Self::Commits | Self::Reflog => Section::Bottom,
            // The stash has a band of its own at the very bottom.
            Self::Stash => Section::Stash,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Files => "files",
            Self::Worktrees => "worktrees",
            Self::Submodules => "submodules",
            Self::Branches => "branches",
            Self::RemoteBranches => "remote branches",
            Self::Tags => "tags",
            Self::Commits => "commits",
            Self::Reflog => "reflog",
            Self::Stash => "stash",
        }
    }

    /// What the keys do in this panel, shown in the status line.
    fn hint(self) -> &'static str {
        match self {
            Self::Files => {
                "Space stage · u unstage · x discard · d menu · c commit · A amend · s stash · a toggle all · e edit · v range · -/= fold · green = staged"
            }
            Self::Worktrees => {
                "Space/Enter move this session · N new session · o open · y copy · n new · d remove · p prune"
            }
            Self::Submodules => "Enter previews the submodule",
            Self::Branches => {
                "Space/Enter checkout · r rebase · F force · c by name · f ff · u upstream · R rename · M merge · n new · d delete · T tag"
            }
            Self::RemoteBranches => "Space checks it out · c copies its name · F fetches",
            Self::Tags => {
                "Space checks it out · Enter previews · P pushes · c copies its name · d deletes"
            }
            Self::Commits => {
                "Space checkout · C copy · V paste · s/f squash/fixup · r/R reword · g reset · i rebase · e edit · c fixup msg · d drop · p pick · A amend · T tag · t revert"
            }
            Self::Reflog => "C copies a hash · V cherry-picks it · T tag",
            Self::Stash => "Space apply · g pop · d drop",
        }
    }

    /// Next panel inside the same band: `]`/`[` never leave the band.
    fn next(self, step: isize) -> Self {
        let panels = self.section().panels();
        let index = panels.iter().position(|panel| *panel == self).unwrap_or(0) as isize;
        let len = panels.len() as isize;
        panels[(index + step).rem_euclid(len) as usize]
    }
}

/// Cursor and scroll of one flat panel.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct FlatCursor {
    selected: usize,
    scroll: usize,
}

impl GitChanges {
    fn cursor(&self, panel: Panel) -> FlatCursor {
        self.flat[panel.index()]
    }

    fn cursor_mut(&mut self, panel: Panel) -> &mut FlatCursor {
        &mut self.flat[panel.index()]
    }

    /// Rows the panel lists, which is also the bound of its cursor.
    fn len(&self, panel: Panel) -> usize {
        match panel {
            Panel::Files => self.entries.len(),
            Panel::Worktrees => self.worktree_rows.len(),
            Panel::Submodules => self.submodule_rows.len(),
            Panel::Branches => self.branch_rows.len(),
            Panel::RemoteBranches => self.remote_branch_rows.len(),
            Panel::Tags => self.tag_rows.len(),
            Panel::Commits => self.commit_rows.len(),
            Panel::Reflog => self.reflog_rows.len(),
            Panel::Stash => self.stash_rows.len(),
        }
    }

    /// Keep every cursor inside its own list after a scan.
    fn clamp_cursors(&mut self) {
        for panel in Panel::ALL {
            let len = self.len(panel);
            let cursor = self.cursor_mut(panel);
            if len == 0 {
                cursor.selected = 0;
                cursor.scroll = 0;
            } else {
                cursor.selected = cursor.selected.min(len - 1);
                // The window is clamped too: a jump to the end shrinks the list
                // under it, and a stale offset would draw blank rows.
                cursor.scroll = cursor.scroll.min(len - 1);
            }
        }
    }

    /// The panel a band displays: the focused one for its own band, otherwise
    /// whatever that band was last switched to.
    fn shown(&self, section: Section) -> Panel {
        if self.panel.section() == section {
            self.panel
        } else {
            self.band[section.index()]
        }
    }

    /// Start every band on its first tab, with the keys on the top one. Where a
    /// band was left is where the last command happened, not a preference, so a
    /// fresh window always opens on `files` / `branches` / `commits`.
    fn reset_tabs(&mut self) {
        self.panel = Panel::Files;
        self.band = Section::ALL.map(|section| section.panels()[0]);
    }
}

/// One local branch as `Branches` lists it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct BranchRow {
    pub name: String,
    /// True for the checked-out branch.
    pub current: bool,
    pub upstream: Option<String>,
    pub ahead: u32,
    pub behind: u32,
}

/// One commit as `Commits` lists it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct CommitRow {
    pub hash: String,
    pub short: String,
    pub subject: String,
    pub author: String,
    pub date: String,
    /// True when the commit is already on the branch's upstream. A branch with
    /// no upstream has pushed nothing, so all of its commits stay unpushed.
    pub pushed: bool,
    /// Branch and tag names pointing at this commit, space separated, the way
    /// lazygit decorates a row with its refs.
    pub refs: String,
    /// `git log --graph` lanes for this row, drawn before the hash.
    pub graph: String,
}

/// One stash entry as the `Stash` panel lists it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct StashRow {
    /// `stash@{n}`, the ref the panel acts on.
    pub reference: String,
    /// The message after `On <branch>: `, when git recorded one.
    pub message: String,
}

/// Title, body and syntax hint for the change under a row: one file, or every
/// file below a directory. `None` for a stage header, which owns no diff of its
/// own. The pane preview and the `Enter` overlay both read from here so the two
/// can never drift apart.
fn change_preview(
    cwd: Option<&Path>,
    row: Option<&ChangeRow>,
    changes: &[FileChange],
) -> Option<(String, String, Option<String>)> {
    let cwd = cwd?;
    match row? {
        ChangeRow::File { index, .. } => {
            let change = changes.get(*index)?;
            let title = match &change.orig_path {
                Some(orig) => format!("{} · {orig} → {}", change.code, change.path),
                None => format!("{} · {}", change.code, change.path),
            };
            // A tracked diff names its file in its own headers; an untracked
            // one is bare contents, so the path selects the syntax.
            Some((title, diff_text(cwd, change), Some(change.path.clone())))
        }
        ChangeRow::Dir { path, files, .. } => {
            let count = if *files == 1 {
                "1 file".to_string()
            } else {
                format!("{files} files")
            };
            // One stage's diff is what a directory preview has always shown;
            // pick the half the first change under it belongs to.
            let stage = changes
                .iter()
                .find(|change| change.path == *path || change.path.starts_with(&format!("{path}/")))
                .map(|change| change.stage)
                .unwrap_or(Stage::Unstaged);
            Some((
                format!("{path}/ · {count}"),
                directory_diff_text(cwd, path, stage, changes),
                None,
            ))
        }
    }
}

/// Preview of one branch: its commits against the base, or against upstream
/// when it has one. `(title, body, syntax hint)`.
fn branch_preview(cwd: &Path, row: &BranchRow) -> (String, String, Option<String>) {
    let mut parts = Vec::new();
    let position = match (row.ahead, row.behind) {
        (0, 0) => "up to date".to_string(),
        (ahead, 0) => format!("{ahead} ahead"),
        (0, behind) => format!("{behind} behind"),
        (ahead, behind) => format!("{ahead} ahead, {behind} behind"),
    };
    let arrow = glyphs::current().arrow;
    let header = glyphs::file_header();
    match &row.upstream {
        Some(upstream) => parts.push(format!(
            "{header}{} {arrow} {upstream} ({position})",
            row.name
        )),
        None => parts.push(format!("{header}{} (no upstream)", row.name)),
    }
    // The log is what makes a branch worth looking at: show what it adds over
    // its upstream, or over the current branch when it has none.
    let range = match &row.upstream {
        Some(upstream) if row.ahead > 0 => format!("{upstream}..{}", row.name),
        _ if !row.current => format!("HEAD..{}", row.name),
        _ => row.name.clone(),
    };
    match git_capture(
        cwd,
        &[
            "log",
            "-n",
            &COMMIT_LIMIT.to_string(),
            "--format=%h %s (%an, %ar)",
            &range,
        ],
    ) {
        Some(text) if !text.trim().is_empty() => parts.push(text),
        _ => parts.push("no commits of its own".into()),
    }
    (format!("branch · {}", row.name), parts.join("\n"), None)
}

/// Preview of one commit: its stat followed by the patch.
fn commit_preview(cwd: &Path, row: &CommitRow) -> (String, String, Option<String>) {
    let stat = git_capture(
        cwd,
        &[
            "show",
            "--stat",
            "--format=%H%n%an <%ae>%n%ar%n%n%s",
            &row.hash,
        ],
    )
    .unwrap_or_else(|| format!("{}\n\n{}", row.hash, row.subject));
    let patch = git_capture(
        cwd,
        &["show", "--patch", "--format=", "--no-color", &row.hash],
    )
    .unwrap_or_default();
    let text = if patch.trim().is_empty() {
        stat
    } else {
        format!("{stat}\n{patch}")
    };
    (format!("commit · {}", row.short), text, Some("diff".into()))
}

/// Preview of one stash entry: its patch against the commit it was made on.
fn stash_preview(cwd: &Path, row: &StashRow) -> (String, String, Option<String>) {
    let text = git_capture(
        cwd,
        &[
            "stash",
            "show",
            "--patch",
            "--stat",
            "--include-untracked",
            &row.reference,
        ],
    )
    .unwrap_or_else(|| format!("could not read {}", row.reference));
    (
        format!("stash · {}", row.reference),
        text,
        Some("diff".into()),
    )
}

/// Which half of `git status` a change belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(super) enum Stage {
    Staged,
    Unstaged,
    Untracked,
}

/// One changed file in one stage. A file whose index and worktree halves both
/// changed (`MM`) appears twice, once per group.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct FileChange {
    pub path: String,
    /// Source path of a rename or copy, when `git status` reported one.
    pub orig_path: Option<String>,
    pub stage: Stage,
    /// Porcelain status letter (`M`, `A`, `D`, `R`, `C`, `T`, `U`, `?`).
    pub code: char,
    pub added: u32,
    pub removed: u32,
    /// False when `--numstat` reported `-` (binary) or nothing at all.
    pub counted: bool,
}

impl FileChange {
    fn new(path: String, orig_path: Option<String>, stage: Stage, code: char) -> Self {
        Self {
            path,
            orig_path,
            stage,
            code,
            added: 0,
            removed: 0,
            counted: false,
        }
    }
}

/// A visible row: a directory or one file. The staged and unstaged halves are
/// told apart by colour, the way lazygit does, not by a header row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum ChangeRow {
    /// A directory with at least one changed file beneath it. `path` is the
    /// full directory path without a trailing slash and `files` counts every
    /// changed file under it, folded or not. `staged` says at least one of
    /// them sits in the index, which is what colours the row.
    Dir {
        path: String,
        depth: usize,
        files: usize,
        added: u32,
        removed: u32,
        staged: bool,
    },
    /// Index into `GitChanges::changes`. A path that is both staged and
    /// unstaged lists one row: `index` points at the staged half, `alt` at the
    /// worktree half, and `staged` colours the row.
    File {
        index: usize,
        alt: Option<usize>,
        depth: usize,
        staged: bool,
    },
}

/// What the cursor was on, in a form that survives a rebuilt row list. Files
/// are keyed by path rather than index, because a refresh renumbers `changes`.
#[derive(Clone, Debug, PartialEq, Eq)]
enum RowKey {
    Dir(String),
    File(String),
}

/// The identity of a row, or `None` for a row that points past the end of the
/// change list (which a stale row list can produce between a refresh and a
/// rebuild).
fn row_key(row: &ChangeRow, changes: &[FileChange]) -> Option<RowKey> {
    match row {
        ChangeRow::Dir { path, .. } => Some(RowKey::Dir(path.clone())),
        ChangeRow::File { index, .. } => changes
            .get(*index)
            .map(|change| RowKey::File(change.path.clone())),
    }
}

/// What `Tab` acts on: a whole stage, a directory, or the directory holding
/// the file under the cursor.
#[derive(Clone, Debug, PartialEq, Eq)]
enum FoldTarget {
    Dir(String),
}

/// Changed files nested by path. Building it per stage keeps a file that is
/// both staged and unstaged in two separate trees instead of merging them.
#[derive(Default)]
struct DirTree {
    entries: BTreeMap<String, Node>,
}

enum Node {
    Dir(DirTree),
    /// Every change for that path, staged half first.
    File(Vec<usize>),
}

impl DirTree {
    fn insert(&mut self, parts: &[&str], index: usize) {
        let Some((head, rest)) = parts.split_first() else {
            return;
        };
        if rest.is_empty() {
            match self.entries.entry((*head).to_string()) {
                std::collections::btree_map::Entry::Occupied(mut slot) => {
                    if let Node::File(indices) = slot.get_mut() {
                        indices.push(index);
                    }
                }
                std::collections::btree_map::Entry::Vacant(slot) => {
                    slot.insert(Node::File(vec![index]));
                }
            }
            return;
        }
        let node = self
            .entries
            .entry((*head).to_string())
            .or_insert_with(|| Node::Dir(DirTree::default()));
        if let Node::Dir(tree) = node {
            tree.insert(rest, index);
        }
    }
}

/// Flatten one directory level into rows: its entries sorted by name, each
/// directory followed by its own contents unless it is folded.
fn push_tree_rows(
    tree: &DirTree,
    prefix: &str,
    depth: usize,
    folded: &HashSet<String>,
    changes: &[FileChange],
    rows: &mut Vec<ChangeRow>,
) {
    for (name, node) in &tree.entries {
        let path = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}/{name}")
        };
        match node {
            Node::File(indices) => {
                // One row per path: the staged half carries the colour and the
                // index the keys act on, the worktree half hangs off it.
                let staged_index = indices.iter().copied().find(|index| {
                    changes
                        .get(*index)
                        .is_some_and(|c| c.stage == Stage::Staged)
                });
                let primary = staged_index
                    .or_else(|| indices.first().copied())
                    .unwrap_or(0);
                let alt = indices.iter().copied().find(|index| *index != primary);
                rows.push(ChangeRow::File {
                    index: primary,
                    alt,
                    depth,
                    staged: staged_index.is_some(),
                });
            }
            Node::Dir(sub) => {
                let (files, added, removed, staged) = subtree_stats(sub, changes);
                let is_folded = folded.contains(&path);
                rows.push(ChangeRow::Dir {
                    path: path.clone(),
                    depth,
                    files,
                    added,
                    removed,
                    staged,
                });
                if !is_folded {
                    push_tree_rows(sub, &path, depth + 1, folded, changes, rows);
                }
            }
        }
    }
}

/// Files and line counts under a directory, folded or not, so a folded
/// directory still reports what it hides. `staged` says at least one of them
/// sits in the index.
fn subtree_stats(node: &DirTree, changes: &[FileChange]) -> (usize, u32, u32, bool) {
    let mut files = 0;
    let mut added = 0;
    let mut removed = 0;
    let mut staged = false;
    for node in node.entries.values() {
        match node {
            Node::File(indices) => {
                files += 1;
                // The staged half is the one that counts: it is what the row
                // shows before the change lands.
                if let Some(change) = indices
                    .iter()
                    .filter_map(|index| changes.get(*index))
                    .find(|change| change.stage == Stage::Staged)
                    .or_else(|| {
                        indices
                            .iter()
                            .filter_map(|index| changes.get(*index))
                            .next()
                    })
                {
                    if change.stage == Stage::Staged {
                        staged = true;
                    }
                    if change.counted {
                        added += change.added;
                        removed += change.removed;
                    }
                }
            }
            Node::Dir(sub) => {
                let (nested_files, nested_added, nested_removed, nested_staged) =
                    subtree_stats(sub, changes);
                files += nested_files;
                added += nested_added;
                removed += nested_removed;
                staged |= nested_staged;
            }
        }
    }
    (files, added, removed, staged)
}

pub(super) struct GitChanges {
    pub enabled: bool,
    /// True while the panel takes the whole frame.
    pub fullscreen: bool,
    /// Body edge the panel docks to.
    pub position: GitChangesPosition,
    /// Columns the panel takes from the panes; `None` takes the default share
    /// of the body (`GitChangesConfig::DEFAULT_WIDTH_PERCENT`).
    pub width: Option<u16>,
    /// Share of the body in percent. `None` takes the default share; `width`
    /// wins over it when both are set.
    pub percent: Option<u16>,
    /// Rows currently visible: every group header, plus the files of groups
    /// that are not folded.
    entries: Vec<ChangeRow>,
    changes: Vec<FileChange>,
    /// Panel the cursor acts in. Every band stays on screen; this one is
    /// highlighted and owns the keys.
    pub panel: Panel,
    /// Panel displayed in each band, indexed by `Section::index`. A band keeps
    /// showing the panel it was last switched to while another band has focus;
    /// opening the window puts them all back on their first tab.
    band: [Panel; 5],
    /// Local branches, as the last scan reported them.
    branch_rows: Vec<BranchRow>,
    /// Linked worktrees, main worktree first.
    worktree_rows: Vec<LineRow>,
    /// Submodules registered in `.gitmodules`.
    submodule_rows: Vec<LineRow>,
    /// Remote-tracking branches.
    remote_branch_rows: Vec<LineRow>,
    /// Tags, newest first.
    tag_rows: Vec<LineRow>,
    /// Recent history, newest first.
    commit_rows: Vec<CommitRow>,
    /// `git reflog`, newest first.
    reflog_rows: Vec<LineRow>,
    /// `git stash list`, newest first.
    stash_rows: Vec<StashRow>,
    /// Cursor and scroll of every flat panel, indexed by `Panel::index`.
    flat: [FlatCursor; Panel::ALL.len()],
    /// Commit yanked with `c` in the Commits panel, waiting for `v` to be
    /// cherry-picked onto the checked-out branch.
    cherry_pick: Option<CommitRow>,
    /// Destructive action waiting for `y`/`n`.
    confirm: Option<GitChangesConfirm>,
    /// Commit message or branch name being typed at the bottom of the panel.
    input: Option<GitChangesInput>,
    /// Background `git` write in flight.
    op: Option<GitChangesOp>,
    /// Folded stage groups, indexed by `Stage::index`.
    /// Folded directories, keyed by stage and directory path. A directory only
    /// ever appears under one stage, but keying on both keeps the staged and
    /// unstaged halves of the same tree independent.
    folded: HashSet<String>,
    /// Case-insensitive path filter from `/`.
    query: String,
    /// True while `/` is being typed into.
    filtering: bool,
    /// lazygit-style range select in `files`: the row `v` started on. The
    /// selection is that anchor together with the cursor, so moving extends it.
    /// Stored as a row key rather than an index: a rescan renumbers every row.
    range_anchor: Option<RowKey>,
    /// Old name of the branch being renamed in the dialog.
    rename_base: Option<String>,
    /// The commit or branch a typed tag name will point at. Kept while the
    /// dialog is open so the name is all the user has to supply.
    tag_target: Option<String>,
    /// Writes waiting behind the running one: a mixed discard needs both a
    /// `checkout` for tracked files and a `clean` for untracked ones.
    queued_ops: Vec<Vec<String>>,
    /// The `--force-with-lease` form of the push that is in flight, kept so a
    /// rejection can offer it without asking for the keypress twice.
    force_push_retry: Option<Vec<String>>,
    /// True when the window was opened while the prompt sat in normal mode, so
    /// closing it hands the prompt back in normal mode instead of insert.
    return_normal: bool,
    selected: usize,
    scroll: usize,
    /// cwd the changes belong to, kept to reset the selection when the pane
    /// changes.
    cwd: Option<std::path::PathBuf>,
    loading: bool,
    /// True when `git status` had more files than `MAX_FILES`.
    truncated: bool,
    /// Branch and upstream position of the scanned checkout.
    branch: BranchInfo,
    /// Path of the linked worktree this checkout belongs to, when it is one.
    worktree: Option<String>,
    /// Drawn body of the window; empty while the window is hidden.
    area: Rect,
    /// One hit box per visible row, for click hit testing.
    rows: Vec<GitChangesHit>,
    /// One hit box per band tab, so a click on `2 branches` focuses that panel.
    tabs: Vec<GitChangesTab>,
    /// Drawn rect of each band, indexed by `Section::index`, for paging and
    /// mouse routing.
    section_areas: [Rect; 5],
    /// Change shown in the panes while the panel has focus, cached so `git`
    /// runs once per cursor move instead of once per frame.
    preview: Option<GitChangesPreview>,
    /// When the cursor last landed on a row with no preview yet. The preview is
    /// built from `tick` once this is older than `PREVIEW_DEBOUNCE`, so a burst
    /// of `j`/`k` costs one `git` run, not one per key.
    preview_due: Option<Instant>,
    /// Set when a scan or a write may have changed what the preview shows. The
    /// old body stays on screen until the rebuild, so a periodic rescan cannot blink
    /// the panes blank.
    preview_stale: bool,
    /// Set while `Enter` on a change has handed the panes a line cursor over its
    /// diff, so a stage acts on one line instead of the whole file.
    stage_view: Option<StageView>,
    /// Open action menu, lazygit's `g`/`c`/`u`.
    menu: Option<GitChangesMenu>,
    /// Commit whose message the reword dialog is editing.
    reword_target: Option<String>,
    /// Ref the next typed name acts on: the branch for `u`, the tag for `P`.
    pending_target: Option<String>,
    /// Which stashing form the open dialog will run, set by `S`.
    stash_kind: Option<StashKind>,
    /// lazygit's tree/flat toggle: flat lists the files with no directories.
    flat_list: bool,
    /// Half-screen mode: the window owns the top half of the body and the
    /// panes keep the bottom, lazygit's `+` between normal and full.
    half: bool,
    /// First column of the diff drawn, for `H`/`L`.
    hscroll: usize,
    /// `W`: old and new lines side by side instead of one column.
    split_diff: bool,
    /// The interactive rebase being edited in the window.
    todo: Option<TodoEdit>,
    /// `w`: the commit dialog that is open skips the pre-commit hooks.
    skip_hooks: bool,
    /// HEAD before each write that can move it, newest last. `z` resets back.
    undo: Vec<String>,
    /// Points `z` left behind, for `Ctrl-z` to replay.
    redo: Vec<String>,
    /// True while a restore runs, so it records no point of its own.
    restoring: bool,
}

/// One clickable row: where it was drawn, the panel that owns it, and the
/// index the cursor should take.
#[derive(Clone, Copy)]
struct GitChangesHit {
    rect: Rect,
    panel: Panel,
    index: usize,
}

/// One clickable band tab: the label `2 branches` drawn in the tab row.
#[derive(Clone, Copy)]
struct GitChangesTab {
    rect: Rect,
    panel: Panel,
}

/// The pane preview: the row it was built for, the checkout it came from, and
/// the text to draw.
struct GitChangesPreview {
    key: Option<PreviewKey>,
    cwd: Option<std::path::PathBuf>,
    view: TextView,
}

/// Line cursor over the diff of one change: the file it belongs to, the half of
/// the tree it was read from, and where the cursor sits in the preview's lines.
struct StageView {
    path: String,
    stage: Stage,
    /// Index into the preview's lines, so `s` knows which line it acts on.
    cursor: usize,
    /// First line drawn. Follows the cursor rather than being scrolled by hand.
    scroll: usize,
    /// Other end of a `v` range, like the file list's range select.
    anchor: Option<usize>,
}

/// What the preview was built for. Panel-scoped so switching panels always
/// rebuilds instead of showing the other panel's diff.
#[derive(Clone, Debug, PartialEq, Eq)]
enum PreviewKey {
    Files(RowKey),
    Branch(String),
    Commit(String),
    Stash(String),
    /// Worktree, submodule, remote branch, tag or reflog: panel plus the ref
    /// the preview was built for.
    Generic(Panel, String),
}

impl Default for GitChanges {
    fn default() -> Self {
        Self {
            enabled: false,
            fullscreen: false,
            position: GitChangesPosition::Left,
            width: None,
            percent: None,
            entries: Vec::new(),
            changes: Vec::new(),
            panel: Panel::Files,
            band: [
                Panel::Files,
                Panel::Worktrees,
                Panel::Branches,
                Panel::Commits,
                Panel::Stash,
            ],
            branch_rows: Vec::new(),
            worktree_rows: Vec::new(),
            submodule_rows: Vec::new(),
            remote_branch_rows: Vec::new(),
            tag_rows: Vec::new(),
            commit_rows: Vec::new(),
            reflog_rows: Vec::new(),
            stash_rows: Vec::new(),
            flat: [FlatCursor::default(); Panel::ALL.len()],
            cherry_pick: None,
            confirm: None,
            input: None,
            op: None,
            folded: HashSet::new(),
            query: String::new(),
            filtering: false,
            range_anchor: None,
            rename_base: None,
            tag_target: None,
            queued_ops: Vec::new(),
            force_push_retry: None,
            return_normal: false,
            selected: 0,
            scroll: 0,
            cwd: None,
            loading: false,
            truncated: false,
            branch: BranchInfo::default(),
            worktree: None,
            area: Rect::new(0, 0, 0, 0),
            rows: Vec::new(),
            tabs: Vec::new(),
            section_areas: [Rect::new(0, 0, 0, 0); 5],
            preview: None,
            preview_due: None,
            preview_stale: false,
            stage_view: None,
            menu: None,
            reword_target: None,
            pending_target: None,
            stash_kind: None,
            flat_list: false,
            half: false,
            hscroll: 0,
            split_diff: false,
            todo: None,
            skip_hooks: false,
            undo: Vec::new(),
            redo: Vec::new(),
            restoring: false,
        }
    }
}

pub(super) struct Scan {
    rx: Receiver<ScanResult>,
}

struct ScanResult {
    cwd: std::path::PathBuf,
    changes: Vec<FileChange>,
    truncated: bool,
    branch: BranchInfo,
    worktree: Option<String>,
    branches: Vec<BranchRow>,
    worktrees: Vec<LineRow>,
    submodules: Vec<LineRow>,
    remote_branches: Vec<LineRow>,
    tags: Vec<LineRow>,
    commits: Vec<CommitRow>,
    reflog: Vec<LineRow>,
    stashes: Vec<StashRow>,
}

/// One row of the worktree, submodule, remote-branch, tag or reflog panel.
/// `key` is what git acts on, `text` is what the panel shows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct LineRow {
    pub key: String,
    pub text: String,
    pub detail: String,
}

impl GitChanges {
    /// Rows of a flat panel that does not need a typed row.
    fn rows_of(&self, panel: Panel) -> &[LineRow] {
        match panel {
            Panel::Worktrees => &self.worktree_rows,
            Panel::Submodules => &self.submodule_rows,
            Panel::RemoteBranches => &self.remote_branch_rows,
            Panel::Tags => &self.tag_rows,
            Panel::Reflog => &self.reflog_rows,
            _ => &[],
        }
    }
}

/// Row under the cursor of a flat panel.
fn row_of(git_changes: &GitChanges, panel: Panel) -> Option<&LineRow> {
    git_changes
        .rows_of(panel)
        .get(git_changes.flat[panel.index()].selected)
}

fn empty_panel_text(panel: Panel) -> &'static str {
    match panel {
        Panel::Files => "no uncommitted changes",
        Panel::Worktrees => "no linked worktrees",
        Panel::Submodules => "no submodules",
        Panel::Branches => "no local branches",
        Panel::RemoteBranches => "no remote branches",
        Panel::Tags => "no tags",
        Panel::Commits => "no commits yet",
        Panel::Reflog => "no reflog entries",
        Panel::Stash => "nothing stashed",
    }
}

/// Preview of a worktree, submodule, remote branch, tag or reflog entry.
fn row_preview(cwd: &Path, panel: Panel, row: &LineRow) -> (String, String, Option<String>) {
    let key = row.key.as_str();
    let (title, args): (String, Vec<String>) = match panel {
        Panel::Worktrees => (
            format!("worktree · {key}"),
            vec!["worktree".into(), "list".into(), "--porcelain".into()],
        ),
        Panel::Submodules => (
            format!("submodule · {key}"),
            vec!["submodule".into(), "status".into(), "--recursive".into()],
        ),
        Panel::RemoteBranches => (
            format!("remote · {key}"),
            vec![
                "log".into(),
                "-n".into(),
                COMMIT_LIMIT.to_string(),
                "--format=%h %s (%an, %ar)".into(),
                key.into(),
            ],
        ),
        Panel::Tags => (
            format!("tag · {key}"),
            vec![
                "show".into(),
                "--stat".into(),
                "--format=%H%n%an%n%ar%n%n%s".into(),
                key.into(),
            ],
        ),
        Panel::Reflog => (
            format!("reflog · {}", row.text),
            vec![
                "show".into(),
                "--stat".into(),
                "--format=%H%n%an%n%ar%n%n%s".into(),
                key.into(),
            ],
        ),
        _ => (
            panel.label().into(),
            vec!["log".into(), "-n".into(), "1".into()],
        ),
    };
    let borrowed: Vec<&str> = args.iter().map(String::as_str).collect();
    let text = git_capture(cwd, &borrowed).unwrap_or_else(|| row.detail.clone());
    let hint = matches!(panel, Panel::Tags | Panel::Reflog).then(|| "diff".to_string());
    (title, text, hint)
}

/// A destructive action the panel asks about before running it.
#[derive(Default)]
struct GitChangesConfirm {
    summary: String,
    args: Vec<String>,
    /// Commands run in order once `args` succeeds. A discard needs two (`git
    /// checkout` for tracked files, `git clean` for untracked ones).
    then: Vec<Vec<String>>,
}

/// What the bottom-of-panel editor is collecting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GitChangesInputKind {
    Commit,
    Amend,
    NewBranch,
    RenameBranch,
    NewWorktree,
    Stash,
    NewTag,
    Reword,
    CheckoutByName,
    SetUpstream,
    PushTag,
    MoveToNewBranch,
}

struct GitChangesInput {
    kind: GitChangesInputKind,
    /// Subject line. Every dialog has one.
    input: CmdLine,
    /// Description under the subject; only a commit message collects one.
    body: Option<CmdLine>,
    /// Line the keys edit.
    focus: InputFocus,
}

/// The line a dialog's keys act on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InputFocus {
    Summary,
    Body,
}

impl GitChangesInput {
    fn new(kind: GitChangesInputKind, input: CmdLine) -> Self {
        let multiline = matches!(
            kind,
            GitChangesInputKind::Commit | GitChangesInputKind::Amend
        );
        Self {
            kind,
            input,
            body: multiline.then(|| CmdLine::new('>')),
            focus: InputFocus::Summary,
        }
    }

    /// The line the keys edit. A dialog without a body always edits the subject.
    fn active(&mut self) -> &mut CmdLine {
        if !matches!(self.focus, InputFocus::Body) {
            return &mut self.input;
        }
        self.body.get_or_insert_with(|| CmdLine::new('>'))
    }
}

/// One line of the rebase todo being edited in the window.
struct TodoLine {
    action: String,
    hash: String,
    subject: String,
}

/// lazygit's interactive rebase: `i` fills this from the commits above the
/// selected one, the keys rewrite the actions, `Enter` hands the file to git.
struct TodoEdit {
    /// `None` means `--root`: the whole history is up for rewriting.
    base: Option<String>,
    lines: Vec<TodoLine>,
    cursor: usize,
}

/// What one keypress asked the todo editor to do, so the borrow ends before the
/// action runs.
enum TodoAct {
    Set(&'static str),
    Move(isize),
    Run,
    Cancel,
}

/// A key that offers a few related actions, lazygit's menu: `j`/`k` move,
/// `Enter` or a digit picks, `Esc` closes.
struct GitChangesMenu {
    title: String,
    items: Vec<GitChangesMenuItem>,
    selected: usize,
    /// First item drawn. A window shorter than the menu scrolls instead of
    /// dropping the popup: the keys are already owned by the menu, so a menu
    /// that is on screen is the only way to see what they will pick.
    offset: usize,
}

struct GitChangesMenuItem {
    /// The key that picks the item without moving to it.
    key: char,
    label: String,
    action: GitChangesMenuAction,
    /// Why the entry cannot run. lazygit greys the row and reports this on
    /// Enter instead of hiding the entry, so the menu still says the action
    /// exists and what would have to change first.
    disabled: Option<String>,
}

enum GitChangesMenuAction {
    /// Run `git`, either straight away or behind a `y/n` prompt.
    Run {
        summary: Option<String>,
        args: Vec<String>,
        then: Vec<Vec<String>>,
    },
    /// Ask before throwing the selected changes away.
    DiscardSelection { unstaged_only: bool },
    /// Rewrite the running rebase's todo for one fixup commit.
    FixupMessage { keep: bool },
    /// Collect a name in the dialog before acting.
    Input(GitChangesInputKind),
    /// Ask for a stash message, then run the stashing form this picks.
    Stash(StashKind),
    /// Resolve the conflicted file under the cursor.
    MergeConflict(MergeResolution),
}

/// lazygit's merge-conflict menu: three ways to settle one file, or hand it to
/// `git mergetool`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MergeResolution {
    /// Keep this branch's side (`git checkout --ours`).
    Ours,
    /// Keep the incoming side (`git checkout --theirs`).
    Theirs,
    /// Keep both, in file order (`git merge-file --union`).
    Union,
    /// Open `git mergetool` in the terminal.
    Tool,
}

/// The stashing forms lazygit's `S` menu offers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StashKind {
    /// Everything, worktree and index alike.
    All,
    /// Everything, but leave the index staged.
    KeepIndex,
    /// Everything including untracked files.
    IncludeUntracked,
    /// Only what is staged.
    Staged,
    /// Only what is not staged, keeping the index as it is.
    Unstaged,
}

impl StashKind {
    /// What the dialog's title line says it will do.
    fn label(self) -> &'static str {
        match self {
            Self::All => "stash all changes",
            Self::KeepIndex => "stash all changes, keep the index staged",
            Self::IncludeUntracked => "stash all changes, untracked files included",
            Self::Staged => "stash the staged changes",
            Self::Unstaged => "stash the unstaged changes",
        }
    }

    /// The `git stash push` form this stands for. `--keep-index` stashes
    /// everything and then restores the index into the worktree, which is what
    /// "unstaged only" means to git; with nothing staged there is nothing to
    /// keep, so it falls back to the plain form the way lazygit does.
    fn args(self, message: &str, anything_staged: bool) -> Vec<String> {
        let mut args = vec!["stash".to_string(), "push".to_string()];
        match self {
            Self::All => {}
            Self::KeepIndex => args.push("--keep-index".into()),
            Self::IncludeUntracked => args.push("--include-untracked".into()),
            Self::Staged => args.push("--staged".into()),
            Self::Unstaged => {
                if anything_staged {
                    args.push("--keep-index".into());
                }
            }
        }
        if !message.is_empty() {
            args.push("-m".into());
            args.push(message.to_string());
        }
        args
    }
}

struct GitChangesOp {
    rx: Receiver<OpResult>,
}

struct OpResult {
    ok: bool,
    summary: String,
    detail: String,
}

impl App {
    /// Apply `[git_changes]` from config: which edge the panel docks to and how
    /// many columns it takes, if the config pins them.
    pub(crate) fn set_git_changes_layout(
        &mut self,
        position: GitChangesPosition,
        width: Option<u16>,
        percent: Option<u16>,
    ) {
        self.git_changes.position = position;
        self.git_changes.width = width.map(|width| {
            width.clamp(
                eix_core::GitChangesConfig::MIN_WIDTH,
                eix_core::GitChangesConfig::MAX_WIDTH,
            )
        });
        self.git_changes.percent = percent.map(|percent| {
            percent.clamp(
                eix_core::GitChangesConfig::MIN_PERCENT,
                eix_core::GitChangesConfig::MAX_PERCENT,
            )
        });
    }

    /// Columns the docked window takes from a body `area.width` wide: the
    /// configured width, else `percent` of the frame, else
    /// `DEFAULT_WIDTH_PERCENT`. The share is what makes the window feel like a
    /// sidebar instead of a second pane, and it keeps that ratio on very wide
    /// terminals instead of stopping at the fixed-width ceiling.
    pub(super) fn git_changes_width(&self, area: Rect) -> u16 {
        match self.git_changes.width {
            Some(width) => width.min(area.width),
            None => {
                let percent = self
                    .git_changes
                    .percent
                    .unwrap_or(eix_core::GitChangesConfig::DEFAULT_WIDTH_PERCENT);
                let share = u32::from(area.width) * u32::from(percent) / 100;
                (share as u16)
                    .max(eix_core::GitChangesConfig::MIN_WIDTH)
                    .min(area.width)
            }
        }
    }

    pub(crate) fn set_git_changes_enabled(&mut self, enabled: bool) {
        if self.git_changes.enabled == enabled {
            return;
        }
        self.git_changes.enabled = enabled;
        if enabled {
            self.git_changes_scanned_at = None;
            // A window always opens on its first tabs; where the bands were left
            // is where the last command happened, not a setting.
            self.git_changes.reset_tabs();
        } else {
            // Closing is deliberate, so prompts left open go with the panel: the
            // next window starts clean instead of resuming a half-typed name.
            // A terminal that is merely too narrow keeps them (see
            // `clear_git_changes_geometry`), so nothing typed is lost by resizing.
            self.git_changes.input = None;
            self.git_changes.confirm = None;
            self.git_changes.menu = None;
            self.git_changes.pending_target = None;
            self.git_changes.reword_target = None;
            self.git_changes.query.clear();
            self.git_changes.range_anchor = None;
            self.git_changes.rename_base = None;
            self.git_changes.tag_target = None;
            self.git_changes.queued_ops.clear();
            self.git_changes.force_push_retry = None;
            self.git_changes.stage_view = None;
            self.clear_git_changes_geometry();
        }
    }

    pub(super) fn toggle_git_changes(&mut self) {
        // One toggle owns both directions: the prompt binding opens the window,
        // and `handle_git_changes_key` routes the same chord back here to close
        // it. `Esc`/`i`/`q` stay as the vim-style way out.
        if self.git_changes.enabled
            && (self.git_changes.fullscreen || self.focus == Focus::GitChanges)
        {
            // Closing hands the frame back to the panes; the binding opens it
            // again once the prompt has the keys.
            self.git_changes.fullscreen = false;
            self.set_git_changes_enabled(false);
            self.return_from_git_changes();
            self.status = "git window closed".into();
            return;
        }
        self.set_git_changes_enabled(true);
        // This is a git window, not a strip: the three bands take the
        // whole frame and the prompt box stays out of the way.
        self.git_changes.fullscreen = true;
        // Opening a docked window as a full-frame one is still an open, so the
        // bands start over from their first tabs either way.
        self.git_changes.reset_tabs();
        // Opening from normal mode must close back into normal mode, or the
        // next keystroke would land in the draft as text.
        self.git_changes.return_normal = self.input.mode() == Mode::Normal;
        self.focus_git_changes();
        self.status = "git changes · j/k move · Esc closes · Tab folds · h/l bands".into();
    }

    /// Leave the full-frame git window (Esc/i/q). A docked panel
    /// keeps its columns; only the window gives the whole frame back.
    fn close_git_window(&mut self) {
        if self.git_changes.fullscreen {
            self.git_changes.fullscreen = false;
            self.set_git_changes_enabled(false);
        }
        self.return_from_git_changes();
    }

    /// Hand the keyboard back to the prompt, restoring the mode it was in when
    /// the window opened so a leader chord from normal mode does not drop the
    /// user into insert mode.
    fn return_from_git_changes(&mut self) {
        let back_to_normal = std::mem::take(&mut self.git_changes.return_normal);
        self.focus_input();
        if back_to_normal {
            self.input.enter_normal();
        }
    }

    /// The window only takes columns it can spare: the panes keep a readable
    /// width on narrow terminals.
    pub(super) fn git_changes_visible(&self, area: Rect) -> bool {
        self.git_changes.enabled
            && (self.git_changes.half || area.height >= 3)
            // The full-frame window is asked for explicitly, so it does not have
            // to leave the panes a readable width.
            && (self.git_changes.fullscreen
                || area.width >= self.git_changes_width(area) + GIT_CHANGES_MIN_PANE_WIDTH)
    }

    /// True while the panel owns the keyboard: the panes then show the change
    /// under its cursor instead of the sessions. Losing focus (`Esc`, `i` or
    /// `q`) brings the sessions back, so nothing has to be unwound.
    pub(super) fn git_changes_preview_active(&self) -> bool {
        self.git_changes.enabled && self.focus == Focus::GitChanges
    }

    /// True while a git write is in flight. Exposed so callers (and tests) can
    /// tell "the command was issued" from "it finished" without reaching into
    /// the private op channel.
    #[cfg(test)]
    pub(super) fn git_changes_busy(&self) -> bool {
        self.git_changes.op.is_some()
    }

    /// Rebuild the pane preview when the cursor moved to another row, or the
    /// panel re-rooted to another checkout. Caching matters: building a file's
    /// diff shells out to `git`, which must not happen on every frame.
    pub(super) fn refresh_git_changes_preview(&mut self) {
        let (key, cwd) = self.git_changes_preview_key();
        let panel = self.git_changes.panel;
        if !self.git_changes.preview_stale
            && self
                .git_changes
                .preview
                .as_ref()
                .is_some_and(|preview| preview.key == key && preview.cwd == cwd)
        {
            return;
        }
        let view = match (cwd.as_deref(), panel) {
            (Some(cwd), Panel::Files) => {
                let row = self
                    .git_changes
                    .entries
                    .get(self.git_changes.selected)
                    .cloned();
                match change_preview(Some(cwd), row.as_ref(), &self.git_changes.changes) {
                    Some((title, text, hint)) => TextView::new(title, &text).with_diff(hint),
                    // A stage header owns no diff of its own; say so instead of
                    // leaving the panes blank.
                    None => TextView::new(
                        "git changes",
                        "j/k to a file or a directory to preview its diff",
                    ),
                }
            }
            (Some(cwd), Panel::Branches) => {
                match self
                    .git_changes
                    .branch_rows
                    .get(self.git_changes.cursor(Panel::Branches).selected)
                {
                    Some(row) => {
                        let (title, text, hint) = branch_preview(cwd, row);
                        TextView::new(title, &text).with_diff(hint)
                    }
                    None => TextView::new("branches", "no local branches"),
                }
            }
            (Some(cwd), Panel::Commits) => {
                match self
                    .git_changes
                    .commit_rows
                    .get(self.git_changes.cursor(Panel::Commits).selected)
                {
                    Some(row) => {
                        let (title, text, hint) = commit_preview(cwd, row);
                        TextView::new(title, &text).with_diff(hint)
                    }
                    None => TextView::new("commits", "no commits yet"),
                }
            }
            (Some(cwd), Panel::Stash) => {
                match self
                    .git_changes
                    .stash_rows
                    .get(self.git_changes.cursor(Panel::Stash).selected)
                {
                    Some(row) => {
                        let (title, text, hint) = stash_preview(cwd, row);
                        TextView::new(title, &text).with_diff(hint)
                    }
                    None => TextView::new("stash", "nothing stashed"),
                }
            }
            (Some(cwd), _) => match row_of(&self.git_changes, panel) {
                Some(row) => {
                    let (title, text, hint) = row_preview(cwd, panel, row);
                    TextView::new(title, &text).with_diff(hint)
                }
                None => TextView::new(panel.label(), empty_panel_text(panel)),
            },
            _ => TextView::new(panel.label(), "j/k to preview an entry"),
        };
        self.git_changes.preview = Some(GitChangesPreview { key, cwd, view });
        self.git_changes.preview_stale = false;
    }

    /// What the panes are about to preview: the row under the cursor and the
    /// checkout it was read from. Compared against the cached preview so a
    /// cursor that did not move costs nothing.
    fn git_changes_preview_key(&self) -> (Option<PreviewKey>, Option<std::path::PathBuf>) {
        let cwd = self.git_changes.cwd.clone();
        let panel = self.git_changes.panel;
        let key = match panel {
            Panel::Files => self
                .git_changes
                .entries
                .get(self.git_changes.selected)
                .and_then(|row| row_key(row, &self.git_changes.changes))
                .map(PreviewKey::Files),
            Panel::Branches => self
                .git_changes
                .branch_rows
                .get(self.git_changes.cursor(Panel::Branches).selected)
                .map(|row| PreviewKey::Branch(row.name.clone())),
            Panel::Commits => self
                .git_changes
                .commit_rows
                .get(self.git_changes.cursor(Panel::Commits).selected)
                .map(|row| PreviewKey::Commit(row.hash.clone())),
            Panel::Stash => self
                .git_changes
                .stash_rows
                .get(self.git_changes.cursor(Panel::Stash).selected)
                .map(|row| PreviewKey::Stash(row.reference.clone())),
            _ => row_of(&self.git_changes, panel)
                .map(|row| PreviewKey::Generic(panel, row.key.clone())),
        };
        (key, cwd)
    }

    /// Build the preview once the cursor settles. A held `j`/`k` moves the
    /// cursor faster than `git diff` answers, so each move only starts the
    /// timer; the diff is built after `PREVIEW_DEBOUNCE` of quiet, and the
    /// previous diff stays on screen meanwhile instead of flashing empty.
    pub(super) fn poll_git_changes_preview(&mut self) {
        let (key, cwd) = self.git_changes_preview_key();
        if !self.git_changes.preview_stale
            && self
                .git_changes
                .preview
                .as_ref()
                .is_some_and(|preview| preview.key == key && preview.cwd == cwd)
        {
            self.git_changes.preview_due = None;
            return;
        }
        // Opening the window has nothing to show yet, so the first diff is
        // built at once; waiting would leave the panes blank for a frame. A
        // stale diff is rebuilt at once too: it is already the wrong text.
        if self.git_changes.preview.is_none() || self.git_changes.preview_stale {
            self.git_changes.preview_due = None;
            self.refresh_git_changes_preview();
            return;
        }
        let due = *self
            .git_changes
            .preview_due
            .get_or_insert_with(Instant::now);
        if due.elapsed() < PREVIEW_DEBOUNCE {
            return;
        }
        self.git_changes.preview_due = None;
        self.refresh_git_changes_preview();
    }

    /// The branch/worktree/commit prompt, centred over the panel. Rendering it
    /// as a dialog keeps the three bands still while a name is typed, which an
    /// inline row at the bottom of the panel could not do.
    pub(super) fn draw_git_changes_input_popup(&mut self, frame: &mut Frame, area: Rect) {
        let Some(input) = self.git_changes.input.as_ref() else {
            return;
        };
        let theme = self.theme;
        let (title, hint) = match input.kind {
            GitChangesInputKind::Commit => ("commit", "Enter commits the index · Esc cancels"),
            GitChangesInputKind::Amend => ("amend", "Enter rewrites the last commit · Esc cancels"),
            GitChangesInputKind::NewBranch => (
                "new branch",
                "Enter creates and checks it out · Esc cancels",
            ),
            GitChangesInputKind::RenameBranch => (
                "rename branch",
                "Enter renames it · Ctrl-u clears the line · Esc cancels",
            ),
            GitChangesInputKind::NewWorktree => {
                ("new worktree", "Enter adds the worktree · Esc cancels")
            }
            GitChangesInputKind::Stash => ("stash", "Enter stashes · Esc cancels"),
            GitChangesInputKind::NewTag => ("new tag", "Enter creates the tag · Esc cancels"),
            GitChangesInputKind::Reword => ("reword", "Enter rewrites the message · Esc cancels"),
            GitChangesInputKind::CheckoutByName => (
                "checkout by name",
                "Enter switches · a missing branch is offered for creation",
            ),
            GitChangesInputKind::SetUpstream => ("set upstream", "Enter sets it · Esc cancels"),
            GitChangesInputKind::PushTag => ("push tag", "Enter pushes · Esc cancels"),
            GitChangesInputKind::MoveToNewBranch => (
                "move to a new branch",
                "Enter creates it and rewinds this one · Esc cancels",
            ),
        };
        let width = area.width.saturating_sub(8).clamp(24, 72).min(area.width);
        if width < 8 || area.height < 3 {
            return;
        }
        // A commit message gets a subject, a blank line and a description.
        let height = if input.body.is_some() { 6 } else { 3 };
        let rect = centered(area, width, height);
        let block = Block::default()
            .borders(Borders::ALL)
            .border_set(glyphs::border_set())
            .border_style(Style::default().fg(composer_focus(theme)))
            .style(Style::default().bg(dialog_background(theme)))
            .title(Span::styled(
                format!(" {title} "),
                Style::default().fg(composer_accent(theme)),
            ))
            .title_bottom(Span::styled(
                format!(" {hint} "),
                Style::default().fg(composer_muted(theme)),
            ));
        let inner = block.inner(rect);
        frame.render_widget(Clear, rect);
        frame.render_widget(block, rect);
        if inner.width == 0 || inner.height == 0 {
            return;
        }
        // A dialog is already a dialog: the text stands on its own, with no
        // prompt glyph in front of it.
        let subject = input.input.text.clone();
        let body = input
            .body
            .as_ref()
            .map(|line| line.text.clone())
            .unwrap_or_default();
        let style = Style::default().fg(composer_text(theme));
        frame.render_widget(
            Paragraph::new(truncate(&subject, inner.width as usize)).style(style),
            Rect::new(inner.x, inner.y, inner.width, 1),
        );
        // The description sits a blank line below the subject.
        let body_row = inner.y + 2;
        if inner.height > 2 && !body.is_empty() {
            frame.render_widget(
                Paragraph::new(truncate(&body, inner.width as usize)).style(style),
                Rect::new(inner.x, body_row, inner.width, 1),
            );
        }
        // Only the focused line shows the cursor.
        let on_body = input.focus == InputFocus::Body && inner.height > 2;
        let (text, byte, row) = if on_body {
            let byte = input.body.as_ref().map_or(0, |line| line.cursor_byte());
            (body.as_str(), byte, body_row)
        } else {
            (subject.as_str(), input.input.cursor_byte(), inner.y)
        };
        let cursor = glyphs::width(&text[..byte]) as u16;
        frame.set_cursor_position((inner.x + cursor.min(inner.width.saturating_sub(1)), row));
    }

    /// Draw the cursor's change into the pane area, with the same syntax
    /// highlighting the `Enter` overlay uses.
    /// The `y/n` question a write asks, as a dialog over the window. It used to
    /// be a line at the bottom of the panel, which read as another row of the
    /// list rather than a question waiting for an answer.
    pub(super) fn draw_git_changes_confirm_popup(&mut self, frame: &mut Frame, area: Rect) {
        let Some(confirm) = self.git_changes.confirm.as_ref() else {
            return;
        };
        let theme = self.theme;
        let width = area.width.saturating_sub(8).clamp(24, 72).min(area.width);
        if width < 8 || area.height < 3 {
            return;
        }
        let rect = centered(area, width, 3);
        let block = Block::default()
            .borders(Borders::ALL)
            .border_set(glyphs::border_set())
            .border_style(Style::default().fg(composer_warn(theme)))
            .style(Style::default().bg(dialog_background(theme)))
            .title(Span::styled(
                " confirm ",
                Style::default().fg(composer_warn(theme)),
            ))
            .title_bottom(Span::styled(
                " Enter confirms · Esc cancels ",
                Style::default().fg(composer_muted(theme)),
            ));
        let inner = block.inner(rect);
        frame.render_widget(Clear, rect);
        frame.render_widget(block, rect);
        if inner.width == 0 || inner.height == 0 {
            return;
        }
        frame.render_widget(
            Paragraph::new(truncate(&confirm.summary, inner.width as usize)).style(
                Style::default()
                    .fg(composer_text(theme))
                    .bg(dialog_background(theme)),
            ),
            Rect::new(inner.x, inner.y, inner.width, 1),
        );
    }

    /// The `/` filter, typed in a dialog so the files tree keeps its height and
    /// the typed text is not mistaken for a path in the list.
    pub(super) fn draw_git_changes_filter_popup(&mut self, frame: &mut Frame, area: Rect) {
        if !self.git_changes.filtering {
            return;
        }
        let theme = self.theme;
        let width = area.width.saturating_sub(8).clamp(24, 72).min(area.width);
        if width < 8 || area.height < 3 {
            return;
        }
        let rect = centered(area, width, 3);
        let block = Block::default()
            .borders(Borders::ALL)
            .border_set(glyphs::border_set())
            .border_style(Style::default().fg(composer_focus(theme)))
            .style(Style::default().bg(dialog_background(theme)))
            .title(Span::styled(
                " filter ",
                Style::default().fg(composer_accent(theme)),
            ))
            .title_bottom(Span::styled(
                " Enter keeps it · Esc clears it ",
                Style::default().fg(composer_muted(theme)),
            ));
        let inner = block.inner(rect);
        frame.render_widget(Clear, rect);
        frame.render_widget(block, rect);
        if inner.width == 0 || inner.height == 0 {
            return;
        }
        // No prompt glyph in front of the text: the dialog title says what is
        // being typed.
        let text = self.git_changes.query.clone();
        frame.render_widget(
            Paragraph::new(truncate(&text, inner.width as usize)).style(
                Style::default()
                    .fg(composer_text(theme))
                    .bg(dialog_background(theme)),
            ),
            Rect::new(inner.x, inner.y, inner.width, 1),
        );
        let cursor = glyphs::width(text.as_str()) as u16;
        frame.set_cursor_position((inner.x + cursor.min(inner.width.saturating_sub(1)), inner.y));
    }

    /// lazygit's action menus, drawn over the window the way its own pop up.
    pub(super) fn draw_git_changes_menu(&mut self, frame: &mut Frame, area: Rect) {
        let theme = self.theme;
        let width = area.width.saturating_sub(8).clamp(24, 72).min(area.width);
        if width < 8 || area.height < 3 {
            return;
        }
        // The window decides how tall the popup may be. A menu taller than the
        // window scrolls instead of vanishing: the keys already belong to it, so
        // a menu that is off screen would swallow input with nothing to see.
        let room = area.height.saturating_sub(2) as usize;
        let Some(menu) = self.git_changes.menu.as_mut() else {
            return;
        };
        let rows = room.min(menu.items.len()).max(1);
        if menu.selected < menu.offset {
            menu.offset = menu.selected;
        }
        if menu.selected >= menu.offset + rows {
            menu.offset = menu.selected + 1 - rows;
        }
        let offset = menu.offset;
        let height = menu.items.len().min(rows) as u16 + 2;
        let rect = centered(area, width, height);
        let block = Block::default()
            .borders(Borders::ALL)
            .border_set(glyphs::border_set())
            .border_style(Style::default().fg(composer_focus(theme)))
            .style(Style::default().bg(dialog_background(theme)))
            .title(Span::styled(
                format!(" {} ", menu.title),
                Style::default().fg(composer_accent(theme)),
            ))
            .title_bottom(Span::styled(
                " j/k move · the item's key or Enter picks · Esc closes ",
                Style::default().fg(composer_muted(theme)),
            ));
        let inner = block.inner(rect);
        frame.render_widget(Clear, rect);
        frame.render_widget(block, rect);
        let drawn = inner.height as usize;
        for (row, index) in (offset..).take(drawn).enumerate() {
            let Some(item) = menu.items.get(index) else {
                break;
            };
            // lazygit greys an unavailable entry instead of hiding it: the
            // menu still tells the user the action exists.
            let mut style = if item.disabled.is_some() {
                Style::default().fg(composer_muted(theme))
            } else {
                Style::default().fg(composer_text(theme))
            };
            if index == menu.selected {
                style = style.bg(git_changes_selection(theme, true));
            }
            let text = truncate(
                &format!(" {} {}", item.key, item.label),
                inner.width as usize,
            );
            frame.render_widget(
                Paragraph::new(text).style(style),
                Rect::new(inner.x, inner.y + row as u16, inner.width, 1),
            );
        }
    }

    pub(super) fn draw_git_changes_preview(&mut self, frame: &mut Frame, area: Rect) {
        // The rebase todo stands in for the diff: it is what the keys act on
        // while it is open.
        if self.git_changes.todo.is_some() {
            self.draw_todo_view(frame, area);
            return;
        }
        // The panes are not drawn in this mode, so their hit boxes would go
        // stale and keep answering clicks.
        self.pane_areas.clear();
        if area.width == 0 || area.height == 0 {
            return;
        }
        let theme = self.theme;
        // The preview stands in for the panes, so it borrows their background
        // rather than the dialog one it would get as an overlay.
        let background = theme.background.unwrap_or_else(|| dialog_background(theme));
        let muted = Style::default().fg(composer_muted(theme)).bg(background);
        let title = self
            .git_changes
            .preview
            .as_ref()
            .map(|preview| preview.view.title.clone())
            .unwrap_or_default();
        let block = Block::default()
            .borders(Borders::ALL)
            .border_set(glyphs::border_set())
            .border_style(Style::default().fg(composer_focus(theme)).bg(background))
            .style(Style::default().bg(background))
            .title(Span::styled(format!(" {title} "), muted))
            .title_bottom(Span::styled(
                if self.git_changes.stage_view.is_some() {
                    " Space/s stage · u unstage · h/l hunk · a hunk select · v range · Esc back "
                } else {
                    " Enter lines · o opens · Esc back to the session "
                },
                muted,
            ));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if inner.width == 0 || inner.height == 0 {
            return;
        }
        let height = inner.height as usize;
        // The line cursor scrolls the diff under itself; without one the body
        // starts at the top as before.
        let (offset, cursor) = match self.git_changes.stage_view.as_mut() {
            Some(view) => {
                view.scroll = view.scroll.min(view.cursor);
                if view.cursor >= view.scroll + height {
                    view.scroll = view.cursor + 1 - height;
                }
                (view.scroll, Some(view.cursor))
            }
            None => (0, None),
        };
        // `H`/`L` slide every line left by this many cells, so the part of a
        // long diff line the pane cannot show is still reachable.
        let hscroll = self.git_changes.hscroll;
        let split = self.git_changes.split_diff;
        let mut body: Vec<Line> = {
            let Some(preview) = self.git_changes.preview.as_mut() else {
                return;
            };
            if split {
                // `W`: old on the left, new on the right, so a rewrite reads as
                // one row instead of two distant ones.
                split_diff_rows(&preview.view.lines, inner.width as usize, theme)
                    .into_iter()
                    .skip(offset)
                    .take(height)
                    .map(|line| shift_left(line, hscroll))
                    .collect()
            } else if preview.view.diff.is_some() {
                preview
                    .view
                    .highlighted(theme, background)
                    .iter()
                    .skip(offset)
                    .take(height)
                    .cloned()
                    .map(|line| shift_left(line, hscroll))
                    .collect()
            } else {
                preview
                    .view
                    .lines
                    .iter()
                    .skip(offset)
                    .take(height)
                    .map(|line| shift_left(Line::from(line.clone()), hscroll))
                    .collect()
            }
        };
        // The cursor line is reversed rather than prefixed, so a staged line and
        // the line it lands on never look alike.
        if let Some(cursor) = cursor {
            if let Some(row) = body.get_mut(cursor.saturating_sub(offset)) {
                let styled = row
                    .clone()
                    .style(Style::default().add_modifier(Modifier::REVERSED));
                *row = styled;
            }
        }
        frame.render_widget(
            Paragraph::new(body).style(Style::default().fg(composer_text(theme)).bg(background)),
            inner,
        );
    }

    /// The rebase todo, drawn where the diff usually sits.
    fn draw_todo_view(&mut self, frame: &mut Frame, area: Rect) {
        let theme = self.theme;
        let background = theme.background.unwrap_or_else(|| dialog_background(theme));
        let Some(todo) = self.git_changes.todo.as_ref() else {
            return;
        };
        let block = Block::default()
            .borders(Borders::ALL)
            .border_set(glyphs::border_set())
            .border_style(Style::default().fg(composer_focus(theme)).bg(background))
            .style(Style::default().bg(background))
            .title(Span::styled(
                " interactive rebase ",
                Style::default().fg(composer_accent(theme)),
            ))
            .title_bottom(Span::styled(
                " j/k move · p pick · r reword · e edit · s squash · f fixup · d drop · J/K move line · Enter runs ",
                Style::default().fg(composer_muted(theme)),
            ));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if inner.width == 0 || inner.height == 0 {
            return;
        }
        let width = inner.width as usize;
        let height = inner.height as usize;
        // Keep the cursor in view without a scroll field of its own.
        let start = todo.cursor.saturating_sub(height.saturating_sub(1));
        let mut lines = Vec::new();
        for (index, line) in todo.lines.iter().enumerate().skip(start).take(height) {
            let color = match line.action.as_str() {
                "drop" => composer_danger(theme),
                "squash" | "fixup" => composer_warn(theme),
                "reword" | "edit" => composer_accent(theme),
                _ => composer_text(theme),
            };
            let text = format!(
                "{:<6} {} {}",
                line.action,
                &line.hash[..line.hash.len().min(7)],
                line.subject
            );
            let mut row = Line::from(Span::styled(
                truncate(&text, width),
                Style::default().fg(color),
            ));
            if index == todo.cursor {
                row = row.style(Style::default().add_modifier(Modifier::REVERSED));
            }
            lines.push(row);
        }
        frame.render_widget(
            Paragraph::new(lines).style(Style::default().fg(composer_text(theme)).bg(background)),
            inner,
        );
    }

    /// Keys of the open todo editor. It owns the keyboard until `Enter` runs it
    /// or `Esc` drops it.
    fn handle_todo_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let mut act = None;
        {
            let Some(todo) = self.git_changes.todo.as_mut() else {
                return;
            };
            let last = todo.lines.len().saturating_sub(1);
            match key.code {
                KeyCode::Esc | KeyCode::Char('q') => act = Some(TodoAct::Cancel),
                KeyCode::Enter => act = Some(TodoAct::Run),
                KeyCode::Char('j') | KeyCode::Down if !ctrl => {
                    todo.cursor = (todo.cursor + 1).min(last)
                }
                KeyCode::Char('k') | KeyCode::Up if !ctrl => {
                    todo.cursor = todo.cursor.saturating_sub(1)
                }
                // lazygit moves a line with Ctrl-j/Ctrl-k.
                KeyCode::Char('J') if ctrl => act = Some(TodoAct::Move(1)),
                KeyCode::Char('K') if ctrl => act = Some(TodoAct::Move(-1)),
                KeyCode::Char('p') => act = Some(TodoAct::Set("pick")),
                KeyCode::Char('r') => act = Some(TodoAct::Set("reword")),
                KeyCode::Char('e') => act = Some(TodoAct::Set("edit")),
                KeyCode::Char('s') => act = Some(TodoAct::Set("squash")),
                KeyCode::Char('f') => act = Some(TodoAct::Set("fixup")),
                KeyCode::Char('d') => act = Some(TodoAct::Set("drop")),
                _ => {}
            }
        }
        match act {
            Some(TodoAct::Set(action)) => {
                if let Some(todo) = self.git_changes.todo.as_mut() {
                    if let Some(line) = todo.lines.get_mut(todo.cursor) {
                        line.action = action.to_string();
                    }
                }
                self.status = format!("{action} · Enter runs the rebase");
            }
            Some(TodoAct::Move(delta)) => {
                if let Some(todo) = self.git_changes.todo.as_mut() {
                    let from = todo.cursor;
                    let to =
                        (from as isize + delta).clamp(0, todo.lines.len() as isize - 1) as usize;
                    todo.lines.swap(from, to);
                    todo.cursor = to;
                }
            }
            Some(TodoAct::Run) => self.run_todo_rebase(),
            Some(TodoAct::Cancel) => {
                self.git_changes.todo = None;
                self.status = "rebase cancelled".into();
            }
            None => {}
        }
    }

    /// Write the edited todo and let git run it. The sequence editor is `cp`,
    /// so git takes our file verbatim, and the terminal is handed over because
    /// a reword or a conflict needs the editor and the prompt.
    fn run_todo_rebase(&mut self) {
        let Some(todo) = self.git_changes.todo.take() else {
            return;
        };
        if !todo.lines.iter().any(|line| line.action != "drop") {
            self.status = "every line is dropped: nothing to rebase".into();
            return;
        }
        let Some(cwd) = self.git_changes.cwd.clone() else {
            return;
        };
        let path = std::env::temp_dir().join(format!("eix-rebase-todo-{}", std::process::id()));
        let body = todo
            .lines
            .iter()
            .map(|line| format!("{} {} {}\n", line.action, line.hash, line.subject))
            .collect::<String>();
        if let Err(err) = std::fs::write(&path, body) {
            self.status = format!("cannot write the todo: {err}");
            return;
        }
        let editor = std::env::var("VISUAL")
            .or_else(|_| std::env::var("EDITOR"))
            .unwrap_or_else(|_| "nvim".to_string());
        let mut command = std::process::Command::new("git");
        command.current_dir(&cwd).args(["rebase", "--interactive"]);
        match &todo.base {
            Some(base) => {
                command.arg(base);
            }
            None => {
                command.arg("--root");
            }
        }
        command
            .env("GIT_SEQUENCE_EDITOR", format!("cp {}", path.display()))
            .env("GIT_EDITOR", &editor);
        let outcome = super::run_with_terminal(&mut command);
        let _ = std::fs::remove_file(&path);
        self.force_clear = true;
        self.git_changes_scanned_at = None;
        self.status = match outcome {
            Ok(()) => "rebase finished".into(),
            Err(err) => format!("rebase: {err:#}"),
        };
    }

    /// `i`'s body: collect the commits above the selected one for the todo.
    fn open_todo_rebase(&mut self) {
        if self.git_changes.op.is_some() {
            self.status = "git is still running".into();
            return;
        }
        let Some(row) = self.selected_commit() else {
            self.status = "pick a commit to rebase from".into();
            return;
        };
        let Some(cwd) = self.git_changes.cwd.clone() else {
            return;
        };
        let base = git_capture(&cwd, &["rev-parse", "--verify", &format!("{}^", row.hash)])
            .map(|hash| hash.trim().to_string());
        let mut args = vec!["rev-list".to_string(), "--reverse".to_string()];
        match &base {
            Some(base) => args.push(format!("{base}..HEAD")),
            None => args.push("HEAD".to_string()),
        }
        let Some(list) = git_capture(&cwd, &args.iter().map(String::as_str).collect::<Vec<_>>())
        else {
            self.status = "could not list the commits to rebase".into();
            return;
        };
        let lines: Vec<TodoLine> = list
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|hash| {
                let hash = hash.trim().to_string();
                let subject = git_capture(&cwd, &["log", "-1", "--format=%s", &hash])
                    .unwrap_or_default()
                    .trim()
                    .to_string();
                TodoLine {
                    action: "pick".to_string(),
                    hash,
                    subject,
                }
            })
            .collect();
        if lines.is_empty() {
            self.status = "nothing to rebase".into();
            return;
        }
        let count = lines.len();
        self.git_changes.todo = Some(TodoEdit {
            base,
            lines,
            cursor: 0,
        });
        self.status = format!("{count} commits · edit the todo, Enter runs it");
    }

    /// Split the body into `(window, panes)` according to `[git_changes]
    /// position`. `None` means the body stays whole: the window is off or the
    /// panes would be squeezed below a readable width.
    pub(super) fn git_changes_body_split(&self, area: Rect) -> Option<(Rect, Rect)> {
        if !self.git_changes_visible(area) {
            return None;
        }
        // Half screen: the window takes the top half and the panes keep the
        // bottom, so the sessions stay readable while git has room to work.
        if self.git_changes.half && self.git_changes.enabled {
            let top = (area.height / 2).max(3);
            let chunks =
                Layout::vertical([Constraint::Length(top), Constraint::Min(1)]).split(area);
            return Some((chunks[0], chunks[1]));
        }
        // One width for both shapes: the window keeps the sidebar's 25% edge
        // (or the pinned `width`) instead of re-splitting the frame.
        let panel = Constraint::Length(self.git_changes_width(area));
        let panes = Constraint::Min(20);
        let chunks = match self.git_changes.position {
            GitChangesPosition::Left => Layout::horizontal([panel, panes]).split(area),
            GitChangesPosition::Right => Layout::horizontal([panes, panel]).split(area),
        };
        Some(match self.git_changes.position {
            GitChangesPosition::Left => (chunks[0], chunks[1]),
            GitChangesPosition::Right => (chunks[1], chunks[0]),
        })
    }

    pub(super) fn clear_git_changes_geometry(&mut self) {
        self.git_changes.area = Rect::new(0, 0, 0, 0);
        self.git_changes.rows.clear();
        self.git_changes.filtering = false;
        self.git_changes.preview_due = None;
        // A hidden panel cannot own the keyboard; hand focus back to the prompt
        // so keys keep going somewhere the user can see.
        if self.focus == Focus::GitChanges {
            self.focus = Focus::Input;
        }
    }

    pub(super) fn git_changes_cwd(&self) -> Option<std::path::PathBuf> {
        self.focused_view()
            .map(|view| view.session.cwd.clone())
            .or_else(|| {
                self.sessions
                    .get(self.selected)
                    .map(|session| session.cwd.clone())
            })
    }

    /// Poll the background scan and start the next one when the result goes
    /// stale. Called from `tick`.
    pub(super) fn refresh_git_changes(&mut self) {
        // A finished write reports once, then forces an immediate rescan so the
        // panels show the repository as it is now.
        let finished = self
            .git_changes
            .op
            .as_ref()
            .and_then(|op| op.rx.try_recv().ok());
        if let Some(result) = finished {
            self.git_changes.op = None;
            // A push that git rejected because the remote moved on gets the
            // lease-checked form offered instead of only reporting the reject.
            let retry = self.git_changes.force_push_retry.take();
            let rejected = !result.ok
                && retry.is_some()
                && ["rejected", "non-fast-forward", "fetch first"]
                    .iter()
                    .any(|reason| result.detail.contains(reason));
            self.status = if result.ok {
                result.summary
            } else {
                format!("{}: {}", result.summary, result.detail.trim())
            };
            if let (true, Some(args)) = (rejected, retry) {
                let summary = "push was rejected · force push with lease?".to_string();
                self.status = format!("{summary} · Enter confirms · Esc cancels");
                self.git_changes.confirm = Some(GitChangesConfirm {
                    summary,
                    args,
                    then: Vec::new(),
                });
            }
            // A mixed discard queues its `clean` behind its `checkout`; the
            // second half only runs once the first one succeeded.
            if result.ok && !self.git_changes.queued_ops.is_empty() {
                let next = self.git_changes.queued_ops.remove(0);
                if let Some(cwd) = self.git_changes.cwd.clone() {
                    self.run_git_changes_op(cwd, next);
                }
            } else {
                self.git_changes.queued_ops.clear();
            }
            self.git_changes_scanned_at = None;
            // A write can change a file's contents without moving its row
            // (discarding a change, for one), so the cached diff is never
            // trusted once git has written anything.
            self.git_changes.preview_stale = true;
        }
        let result = self
            .git_changes_scan
            .as_ref()
            .and_then(|scan| scan.rx.try_recv().ok());
        if let Some(result) = result {
            // Staging a change moves its row to another section, so the old
            // index points at a different file afterwards. Remember the path
            // and put the cursor back on it once the tree is rebuilt.
            let re_rooted = self.git_changes.cwd.as_ref() != Some(&result.cwd);
            let anchor = if re_rooted {
                None
            } else {
                self.files_row_path(self.git_changes.selected)
            };
            // A content-only edit keeps every path, so the cached diff is still
            // the right one: rebuilding it on each 2 s scan would fork `git`
            // forever while the user reads.
            let tree_changed = self.git_changes.changes.len() != result.changes.len()
                || self
                    .git_changes
                    .changes
                    .iter()
                    .zip(&result.changes)
                    .any(|(old, new)| {
                        old.path != new.path
                            || old.stage != new.stage
                            || old.code != new.code
                            || old.added != new.added
                            || old.removed != new.removed
                    });
            self.git_changes_scan = None;
            self.git_changes_scanned_at = Some(Instant::now());
            self.git_changes.loading = false;
            if self.git_changes.cwd.as_ref() != Some(&result.cwd) {
                self.git_changes.cwd = Some(result.cwd);
                self.git_changes.selected = 0;
                self.git_changes.scroll = 0;
                self.git_changes.flat = [FlatCursor::default(); Panel::ALL.len()];
                // A filter typed for the old checkout would hide everything in
                // the new one, which reads as an empty repository.
                self.git_changes.query.clear();
                self.git_changes.filtering = false;
            }
            self.git_changes.changes = result.changes;
            self.git_changes.truncated = result.truncated;
            self.git_changes.branch = result.branch;
            self.git_changes.worktree = result.worktree;
            self.git_changes.branch_rows = result.branches;
            self.git_changes.worktree_rows = result.worktrees;
            self.git_changes.submodule_rows = result.submodules;
            self.git_changes.remote_branch_rows = result.remote_branches;
            self.git_changes.tag_rows = result.tags;
            self.git_changes.commit_rows = result.commits;
            self.git_changes.reflog_rows = result.reflog;
            self.git_changes.stash_rows = result.stashes;
            self.rebuild_git_changes_rows();
            self.git_changes.clamp_cursors();
            if let Some(path) = anchor {
                self.select_git_changes_path(&path);
            }
            // Sticky: a write reports stale before its forced rescan lands, and
            // that rescan must not clear it just because the rows look the same.
            self.git_changes.preview_stale |= tree_changed;
        }
        if !self.git_changes.enabled || self.git_changes_scan.is_some() {
            return;
        }
        // Focusing a pane in another directory re-roots the panel right away
        // instead of waiting for the periodic refresh.
        if self
            .git_changes_cwd()
            .is_some_and(|cwd| self.git_changes.cwd.as_ref() != Some(&cwd))
        {
            self.git_changes_scanned_at = None;
        }
        // Building a preview shells out to git, so it waits for the cursor to
        // settle instead of running between every keystroke.
        if self.git_changes_preview_active() && !self.git_changes.loading {
            self.poll_git_changes_preview();
        }
        let stale = self
            .git_changes_scanned_at
            .is_none_or(|at| at.elapsed() >= SCAN_INTERVAL);
        if stale {
            self.start_git_changes_scan();
        }
    }

    fn start_git_changes_scan(&mut self) {
        let Some(cwd) = self.git_changes_cwd() else {
            self.git_changes.changes.clear();
            self.rebuild_git_changes_rows();
            return;
        };
        let (tx, rx) = std::sync::mpsc::channel();
        let scanned = cwd.clone();
        // A failed spawn leaves the panel showing the previous result; the next
        // tick retries, so the UI never blocks on git.
        if std::thread::Builder::new()
            .name("eix-git-changes".into())
            .spawn(move || {
                let scan = scan_changes(&scanned);
                let _ = tx.send(ScanResult {
                    cwd: scanned,
                    changes: scan.changes,
                    truncated: scan.truncated,
                    branch: scan.branch,
                    worktree: scan.worktree,
                    branches: scan.branches,
                    worktrees: scan.worktrees,
                    submodules: scan.submodules,
                    remote_branches: scan.remote_branches,
                    tags: scan.tags,
                    commits: scan.commits,
                    reflog: scan.reflog,
                    stashes: scan.stashes,
                });
            })
            .is_err()
        {
            return;
        }
        self.git_changes_scan = Some(Scan { rx });
        self.git_changes.loading = true;
    }

    /// Rebuild the visible rows from the changes, the folded groups and
    /// directories, and the filter, keeping the cursor on the same row when it
    /// is still listed.
    fn rebuild_git_changes_rows(&mut self) {
        let focused = self
            .git_changes
            .entries
            .get(self.git_changes.selected)
            .and_then(|row| row_key(row, &self.git_changes.changes));
        let needle = self.git_changes.query.to_lowercase();
        let mut rows = Vec::new();
        // One tree for the whole worktree: a path that is both staged and
        // unstaged is a single row, coloured by whether it sits in the index.
        let matching: Vec<usize> = self
            .git_changes
            .changes
            .iter()
            .enumerate()
            .filter(|(_, change)| needle.is_empty() || change.path.to_lowercase().contains(&needle))
            .map(|(index, _)| index)
            .collect();
        if self.git_changes.flat_list {
            // `` ` ``: the full path on one row and no directories to fold.
            let mut seen = HashSet::new();
            for index in matching {
                let change = &self.git_changes.changes[index];
                if !seen.insert(change.path.clone()) {
                    continue;
                }
                let alt = self
                    .git_changes
                    .changes
                    .iter()
                    .position(|other| other.path == change.path && other.stage != change.stage);
                let staged = change.stage == Stage::Staged;
                let primary = if staged {
                    index
                } else {
                    alt.filter(|other| self.git_changes.changes[*other].stage == Stage::Staged)
                        .unwrap_or(index)
                };
                rows.push(ChangeRow::File {
                    index: primary,
                    alt: (primary != index).then_some(index),
                    depth: 0,
                    staged: primary != index,
                });
            }
        } else if !matching.is_empty() {
            let mut tree = DirTree::default();
            for index in matching {
                let parts: Vec<&str> = self.git_changes.changes[index].path.split('/').collect();
                tree.insert(&parts, index);
            }
            push_tree_rows(
                &tree,
                "",
                0,
                &self.git_changes.folded,
                &self.git_changes.changes,
                &mut rows,
            );
        }
        self.git_changes.entries = rows;
        if let Some(key) = focused {
            if let Some(index) = self
                .git_changes
                .entries
                .iter()
                .position(|row| row_key(row, &self.git_changes.changes).as_ref() == Some(&key))
            {
                self.git_changes.selected = index;
            }
        }
        self.clamp_git_changes_selection();
    }

    fn clamp_git_changes_selection(&mut self) {
        if self.git_changes.entries.is_empty() {
            self.git_changes.selected = 0;
            self.git_changes.scroll = 0;
            return;
        }
        self.git_changes.selected = self
            .git_changes
            .selected
            .min(self.git_changes.entries.len() - 1);
    }

    /// Keep the cursor on a row `j`/`k` could have stopped on. Expanded stage
    /// headers are context, so the cursor prefers the directory or file under
    /// them; a folded stage's header is a stop in its own right.
    /// The path the files cursor is on, as a rebuild can still find it. A stage
    /// header has no path of its own, so it anchors nothing.
    fn files_row_path(&self, index: usize) -> Option<String> {
        match row_key(
            self.git_changes.entries.get(index)?,
            &self.git_changes.changes,
        )? {
            RowKey::Dir(path) | RowKey::File(path) => Some(path),
        }
    }

    /// Put the files cursor back on `path` after a rescan. Staging moves a file
    /// from one stage to another, which renumbers every row: the path, not the
    /// index, is what the user was looking at. A file that disappeared (staged
    /// and committed, discarded) falls back to the nearest directory holding it.
    fn select_git_changes_path(&mut self, path: &str) {
        let mut file = None;
        let mut dir = None;
        for (index, row) in self.git_changes.entries.iter().enumerate() {
            match row_key(row, &self.git_changes.changes) {
                Some(RowKey::File(candidate)) if candidate == path => {
                    file = Some(index);
                    break;
                }
                Some(RowKey::Dir(candidate))
                    if path
                        .strip_prefix(candidate.as_str())
                        .is_some_and(|rest| rest.starts_with('/')) =>
                {
                    // Deeper directories come later in the walk, so the last
                    // match is the closest one to the file that vanished.
                    dir = Some(index);
                }
                _ => {}
            }
        }
        if let Some(index) = file.or(dir) {
            self.git_changes.selected = index;
        }
    }

    fn focus_git_changes(&mut self) {
        self.focus = Focus::GitChanges;
        self.pending_leader = false;
        self.esc_at = None;
    }

    /// Move the cursor by `delta` rows. Every visible row is a target now that
    /// no header row sits between the stages, so a plain clamp is enough.
    fn move_git_changes(&mut self, delta: isize) {
        if delta == 0 || self.git_changes.entries.is_empty() {
            return;
        }
        let last = self.git_changes.entries.len() as isize - 1;
        self.git_changes.selected =
            (self.git_changes.selected as isize + delta).clamp(0, last) as usize;
        // Restart the preview timer: the row under the cursor changed, and the
        // old deadline must not fire a diff for a row the user already left.
        self.git_changes.preview_due = None;
    }

    /// Fold or unfold whatever the cursor is in: a directory folds itself, a
    /// file folds the directory holding it. A folded directory keeps its own
    /// row, so the cursor stays on it and `Tab` immediately unfolds it again.
    fn toggle_git_changes_fold(&mut self) {
        let target = match self.git_changes.entries.get(self.git_changes.selected) {
            Some(ChangeRow::Dir { path, .. }) => FoldTarget::Dir(path.clone()),
            Some(ChangeRow::File { index, .. }) => match self.git_changes.changes.get(*index) {
                Some(change) => match change.path.rsplit_once('/') {
                    Some((dir, _)) => FoldTarget::Dir(dir.to_string()),
                    // A file at the repository root has no directory of its
                    // own, so there is nothing to fold.
                    None => {
                        self.status = format!("{} has no directory to fold", change.path);
                        return;
                    }
                },
                None => return,
            },
            None => return,
        };
        match target {
            FoldTarget::Dir(path) => {
                if !self.git_changes.folded.remove(&path) {
                    self.git_changes.folded.insert(path.clone());
                }
                self.rebuild_git_changes_rows();
                // Folding from a file removes that file's row, so move the
                // cursor onto the directory that swallowed it.
                if let Some(index) = self.git_changes.entries.iter().position(
                    |row| matches!(row, ChangeRow::Dir { path: row_path, .. } if *row_path == path),
                ) {
                    self.git_changes.selected = index;
                }
            }
        }
    }

    /// Open the cursor's entry in the scrollable overlay: a change, a branch's
    /// log, a commit's patch or a stash's contents.
    fn open_git_changes_diff(&mut self) {
        let Some(cwd) = self.git_changes.cwd.clone() else {
            return;
        };
        let (title, text, hint) = match self.git_changes.panel {
            Panel::Files => {
                let row = self
                    .git_changes
                    .entries
                    .get(self.git_changes.selected)
                    .cloned();
                match change_preview(Some(&cwd), row.as_ref(), &self.git_changes.changes) {
                    Some(preview) => preview,
                    None => return,
                }
            }
            Panel::Branches => {
                match self
                    .git_changes
                    .branch_rows
                    .get(self.git_changes.cursor(Panel::Branches).selected)
                {
                    Some(row) => branch_preview(&cwd, row),
                    None => return,
                }
            }
            Panel::Commits => {
                match self
                    .git_changes
                    .commit_rows
                    .get(self.git_changes.cursor(Panel::Commits).selected)
                {
                    Some(row) => commit_preview(&cwd, row),
                    None => return,
                }
            }
            Panel::Stash => {
                match self
                    .git_changes
                    .stash_rows
                    .get(self.git_changes.cursor(Panel::Stash).selected)
                {
                    Some(row) => stash_preview(&cwd, row),
                    None => return,
                }
            }
            _ => match row_of(&self.git_changes, self.git_changes.panel) {
                Some(row) => row_preview(&cwd, self.git_changes.panel, row),
                None => return,
            },
        };
        self.open_highlighted_diff(title, &text, hint);
    }

    /// `Enter` on a change: turn the panes from a preview into a line cursor
    /// over its diff, so a stage can act on one line. Returns false when the
    /// cursor is not on a file, leaving `Enter` to open the full text.
    fn enter_stage_view(&mut self) -> bool {
        let Some(row) = self.git_changes.entries.get(self.git_changes.selected) else {
            return false;
        };
        let index = match row {
            ChangeRow::File { index, .. } => *index,
            _ => return false,
        };
        let Some((path, stage)) = self
            .git_changes
            .changes
            .get(index)
            .map(|change| (change.path.clone(), change.stage))
        else {
            return false;
        };
        self.git_changes.stage_view = Some(StageView {
            path,
            stage,
            cursor: 0,
            scroll: 0,
            anchor: None,
        });
        self.git_changes.preview_due = None;
        self.git_changes.preview_stale = true;
        self.refresh_git_changes_preview();
        self.status =
            "line staging · j/k move · Space/s stage · u unstage · v range · Esc back".into();
        true
    }

    /// Keys of the line cursor. It is modal: everything that is not navigation
    /// stays here instead of reaching the file list behind it.
    fn handle_stage_view_key(&mut self, key: KeyEvent) -> bool {
        // Ctrl chords still page the file list; everything else, `Space`
        // included, stays with the line cursor.
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            return false;
        }
        // The lines the cursor moves over: the preview of the open change.
        let lines = self
            .git_changes
            .preview
            .as_ref()
            .map(|preview| preview.view.lines.clone())
            .unwrap_or_default();
        let last = lines.len().saturating_sub(1);
        // Hunk boundaries: lazygit lets `h`/`l` hop between them and `a` take
        // the whole one, so the same rows are computed once per keypress.
        let hunks: Vec<(usize, usize)> = lines
            .iter()
            .enumerate()
            .filter(|(_, line)| line.starts_with("@@"))
            .map(|(start, _)| {
                let end = lines[start + 1..]
                    .iter()
                    .position(|line| line.starts_with("@@"))
                    .map(|offset| start + offset)
                    .unwrap_or(last);
                (start, end)
            })
            .collect();
        enum Act {
            Stage,
            Unstage,
            Back,
        }
        let mut act = None;
        let Some(view) = self.git_changes.stage_view.as_mut() else {
            return false;
        };
        match key.code {
            KeyCode::Char('j') | KeyCode::Down => view.cursor = (view.cursor + 1).min(last),
            KeyCode::Char('k') | KeyCode::Up => view.cursor = view.cursor.saturating_sub(1),
            KeyCode::Char('g') => view.cursor = 0,
            KeyCode::Char('G') => view.cursor = last,
            // lazygit's hunk keys: `h`/`l` step to the previous/next hunk.
            KeyCode::Char('h') | KeyCode::Left => {
                view.cursor = hunks
                    .iter()
                    .map(|(start, _)| *start)
                    .take_while(|start| *start < view.cursor)
                    .last()
                    .unwrap_or(0);
            }
            KeyCode::Char('l') | KeyCode::Right => {
                view.cursor = hunks
                    .iter()
                    .map(|(start, _)| *start)
                    .find(|start| *start > view.cursor)
                    .unwrap_or(last);
            }
            // `a` selects the whole hunk, or drops that selection again, so the
            // stage key acts on it as one unit.
            KeyCode::Char('a') => {
                let hunk = hunks
                    .iter()
                    .find(|(start, end)| view.cursor >= *start && view.cursor <= *end);
                match hunk {
                    Some(&(start, end)) if view.anchor == Some(start) && view.cursor == end => {
                        view.anchor = None;
                    }
                    Some(&(start, end)) => {
                        view.anchor = Some(start);
                        view.cursor = end;
                    }
                    None => {}
                }
            }
            KeyCode::Char('v') => {
                view.anchor = if view.anchor.take().is_some() {
                    None
                } else {
                    Some(view.cursor)
                }
            }
            // `Space` is the lazygit stage key, now that the leader does not
            // hold it inside this window.
            KeyCode::Char('s') | KeyCode::Char(' ') => act = Some(Act::Stage),
            KeyCode::Char('u') => act = Some(Act::Unstage),
            // Esc and `q` return to the file list; they never close the window
            // from here, so one keystroke cannot lose the cursor altogether.
            KeyCode::Esc | KeyCode::Char('q') => act = Some(Act::Back),
            // Everything else is swallowed: the line cursor is modal, so no key
            // reaches the file list behind it by accident.
            _ => {}
        }
        match act {
            Some(Act::Stage) => self.stage_lines(false),
            Some(Act::Unstage) => self.stage_lines(true),
            Some(Act::Back) => {
                self.git_changes.stage_view = None;
                self.status = "back to the file list".into();
            }
            None => {}
        }
        true
    }

    /// `s`/`u` inside the line cursor: hand `git apply` a zero-context patch
    /// for just the selected lines instead of adding the whole file.
    fn stage_lines(&mut self, unstage: bool) {
        let Some(view) = self.git_changes.stage_view.as_ref() else {
            return;
        };
        let (cursor, anchor, path, stage) =
            (view.cursor, view.anchor, view.path.clone(), view.stage);
        if self.git_changes.op.is_some() {
            self.status = "git is still running: wait for it, then retry".into();
            return;
        }
        let Some(cwd) = self.git_changes.cwd.clone() else {
            return;
        };
        let lines = match self.git_changes.preview.as_ref() {
            Some(preview) => preview.view.lines.clone(),
            None => return,
        };
        // An untracked file has no diff of its own to slice: staging it is the
        // whole file, out of the index is meaningless.
        if stage == Stage::Untracked {
            if unstage {
                self.status = "an untracked file has nothing staged".into();
                return;
            }
            self.run_git_changes_op(cwd, vec!["add".into(), "--".into(), path]);
            return;
        }
        if unstage && stage != Stage::Staged {
            self.status = "only staged lines can be unstaged".into();
            return;
        }
        if !unstage && stage == Stage::Staged {
            self.status = "already staged: u unstages the line".into();
            return;
        }
        let range = match anchor {
            Some(anchor) => anchor.min(cursor)..=anchor.max(cursor),
            None => cursor..=cursor,
        };
        let Some((count, patch)) = line_patch(&lines, range) else {
            self.status = "no changed line in the selection: context lines carry no change".into();
            return;
        };
        let mut args = vec![
            "apply".to_string(),
            "--cached".to_string(),
            "--unidiff-zero".to_string(),
        ];
        if unstage {
            args.push("--reverse".into());
        }
        args.push("-".into());
        let line_word = if count == 1 {
            "line".to_string()
        } else {
            format!("{count} lines")
        };
        self.status = if unstage {
            format!("unstaging {line_word}…")
        } else {
            format!("staging {line_word}…")
        };
        self.run_git_changes_op_with_stdin(cwd, args, Some(patch));
    }

    /// Path the cursor acts on: the file itself, or the directory row.
    fn selected_path(&self) -> Option<(String, Stage)> {
        match self.git_changes.entries.get(self.git_changes.selected) {
            Some(ChangeRow::File { index, .. }) => {
                let change = self.git_changes.changes.get(*index)?;
                Some((change.path.clone(), change.stage))
            }
            Some(ChangeRow::Dir { staged, path, .. }) => Some((
                path.clone(),
                if *staged {
                    Stage::Staged
                } else {
                    Stage::Unstaged
                },
            )),
            _ => None,
        }
    }

    /// Rows a `v` range covers, cursor included. `None` when no range is
    /// active; a one-row range is the plain cursor and behaves like it.
    fn range_bounds(&self) -> Option<(usize, usize)> {
        let anchor_key = self.git_changes.range_anchor.as_ref()?;
        // Resolve the anchor through its row key: a rescan can move the rows
        // under the range (staging rewrites the list) without the user's
        // selection following the wrong file.
        let anchor =
            self.git_changes.entries.iter().position(|row| {
                row_key(row, &self.git_changes.changes).as_ref() == Some(anchor_key)
            })?;
        let last = self.git_changes.entries.len().saturating_sub(1);
        let anchor = anchor.min(last);
        let cursor = self.git_changes.selected.min(last);
        Some((anchor.min(cursor), anchor.max(cursor)))
    }

    /// `v`: start a range on the cursor, or drop the one already open.
    fn toggle_range_select(&mut self) {
        if self.git_changes.range_anchor.take().is_some() {
            self.status = "range off".into();
            return;
        }
        if self.git_changes.entries.is_empty() {
            return;
        }
        let anchor = row_key(
            &self.git_changes.entries[self
                .git_changes
                .selected
                .min(self.git_changes.entries.len() - 1)],
            &self.git_changes.changes,
        );
        let Some(anchor) = anchor else {
            self.status = "start the range on a file or a directory".into();
            return;
        };
        self.git_changes.range_anchor = Some(anchor);
        self.status =
            "range on · j/k extends · Space/s stage · u unstage · d discard · Esc off".into();
    }

    fn clear_range_select(&mut self) {
        self.git_changes.range_anchor = None;
    }

    /// Every change one row stands for. A merged row carries both halves, so
    /// `Space` finds the worktree side to stage and `u` the index side to take
    /// back out; a directory row stands for everything below it, which is what
    /// `git add`/`checkout` accept.
    fn row_targets(&self, index: usize) -> Vec<(String, Stage)> {
        match self.git_changes.entries.get(index) {
            Some(ChangeRow::File { index, alt, .. }) => {
                let mut targets = Vec::with_capacity(2);
                for candidate in [Some(*index), *alt].into_iter().flatten() {
                    if let Some(change) = self.git_changes.changes.get(candidate) {
                        targets.push((change.path.clone(), change.stage));
                    }
                }
                targets
            }
            Some(ChangeRow::Dir { staged, path, .. }) => vec![(
                path.clone(),
                if *staged {
                    Stage::Staged
                } else {
                    Stage::Unstaged
                },
            )],
            _ => Vec::new(),
        }
    }

    /// Paths the cursor acts on: the rows under the cursor, or every file and
    /// directory a `v` range covers.
    fn target_paths(&self) -> Vec<(String, Stage)> {
        match self.range_bounds() {
            Some((first, last)) => (first..=last)
                .flat_map(|index| self.row_targets(index))
                .collect(),
            None => self.row_targets(self.git_changes.selected),
        }
    }

    fn range_label(count: usize) -> String {
        if count == 1 {
            "1 change".into()
        } else {
            format!("{count} changes")
        }
    }

    /// `c` on a ref: put its name on the clipboard.
    fn copy_selected_name(&mut self) {
        let name = match self.git_changes.panel {
            Panel::Branches => self
                .git_changes
                .branch_rows
                .get(self.git_changes.cursor(Panel::Branches).selected)
                .map(|row| row.name.clone()),
            panel => row_of(&self.git_changes, panel).map(|row| row.key.clone()),
        };
        let Some(name) = name else {
            return;
        };
        crate::tui::copy_to_clipboard(&name);
        self.status = format!("copied {name}");
    }

    /// `y` in the working tree: put the path on the clipboard so it can be
    /// pasted into a command or another window.
    fn copy_selected_path(&mut self) {
        let Some((path, _)) = self.selected_path() else {
            self.status = "pick a file or a directory to copy".into();
            return;
        };
        crate::tui::copy_to_clipboard(&path);
        self.status = format!("copied {path}");
    }

    /// `e` in the working tree: hand the file under the cursor to
    /// `$VISUAL`/`$EDITOR`, the way lazygit's edit key does.
    fn edit_selected_path(&mut self) {
        let Some((path, _)) = self.selected_path() else {
            self.status = "pick a file to edit".into();
            return;
        };
        let Some(cwd) = self.git_changes.cwd.clone() else {
            self.status = "no repository: nothing to edit".into();
            return;
        };
        let full = cwd.join(&path);
        if full.is_dir() {
            self.status = format!("{path} is a directory: pick a file inside it");
            return;
        }
        // A deletion or a file that only lives in the index has nothing on disk
        // to open; say so instead of handing the editor a path it will create.
        if !full.exists() {
            self.status = format!("{} does not exist yet", full.display());
            return;
        }
        // The terminal is handed to the editor and taken back afterwards; the
        // next draw repaints the frame from scratch.
        match super::run_editor(&full) {
            Ok(()) => self.status = format!("edited {path}"),
            Err(err) => self.status = format!("editor: {err:#}"),
        }
        self.force_clear = true;
        self.git_changes_scanned_at = None;
    }

    /// `?`: the keys of the focused panel and the shared ones, as searchable
    /// rows. The preview repeats the row in full, so a narrow pane never hides
    /// half a sentence behind the label.
    fn open_git_changes_help(&mut self, tx: &UnboundedSender<Command>) {
        let panel = self.git_changes.panel;
        let mut picker = Picker::new(PickerKind::GitHelp);
        picker.set_items(
            git_changes_help_rows(panel)
                .into_iter()
                .map(|(key, what)| {
                    PickerItem::new(key.clone())
                        .with_label(key.clone())
                        .with_detail(what.clone())
                        .with_preview(format!("{key}\n\n{what}"))
                })
                .collect(),
        );
        self.picker = Some(picker);
        let _ = tx;
        self.status = format!("{} keys · type to search · Esc closes", panel.label());
    }

    /// Cursor movement, paging and jumps, routed to the visible panel.
    fn move_panel(&mut self, delta: isize) {
        let panel = self.git_changes.panel;
        if panel == Panel::Files {
            self.move_git_changes(delta);
            return;
        }
        let len = self.git_changes.len(panel);
        let cursor = self.git_changes.cursor_mut(panel);
        cursor.selected = step_index(cursor.selected, delta, len);
        // The old diff stays on screen until the cursor settles: blanking it
        // here would blank the panes on every step of a held `j`.
        self.git_changes.preview_due = None;
    }

    fn jump_panel(&mut self, last: bool) {
        let panel = self.git_changes.panel;
        if panel == Panel::Files {
            self.git_changes.selected = if last {
                self.git_changes.entries.len().saturating_sub(1)
            } else {
                0
            };
        } else {
            let len = self.git_changes.len(panel);
            self.git_changes.cursor_mut(panel).selected =
                if last { len.saturating_sub(1) } else { 0 };
        }
        self.git_changes.preview_due = None;
    }

    /// Bring the panel's own cursor back inside its list.
    ///
    /// Every panel keeps its cursor in `flat`, so a band remembers where it was
    /// left and switching back lands there. A rescan can shorten a list under a
    /// saved position, though, and a cursor past the end highlights nothing, so
    /// the row is clamped and the scroll follows it.
    fn restore_git_changes_row(&mut self) {
        let panel = self.git_changes.panel;
        if panel == Panel::Files {
            let last = self.git_changes.entries.len().saturating_sub(1);
            self.git_changes.selected = self.git_changes.selected.min(last);
            self.git_changes.scroll = self.git_changes.scroll.min(self.git_changes.selected);
            return;
        }
        let last = self.git_changes.len(panel).saturating_sub(1);
        let cursor = self.git_changes.cursor_mut(panel);
        cursor.selected = cursor.selected.min(last);
        cursor.scroll = cursor.scroll.min(cursor.selected);
    }

    fn select_panel(&mut self, panel: Panel) {
        if self.git_changes.panel == panel {
            return;
        }
        self.git_changes.panel = panel;
        self.git_changes.range_anchor = None;
        // A line cursor belongs to one file's diff; another panel has none.
        self.git_changes.stage_view = None;
        self.git_changes.band[panel.section().index()] = panel;
        self.git_changes.preview_due = None;
        self.restore_git_changes_row();
        self.status = format!(
            "{} · j/k move · Enter opens · {}",
            panel.label(),
            panel.hint()
        );
    }

    /// `1`–`5`: focus a band, showing whichever panel it last had.
    fn select_section(&mut self, section: Section) {
        let panel = self.git_changes.band[section.index()];
        self.git_changes.panel = panel;
        self.git_changes.range_anchor = None;
        self.git_changes.preview_due = None;
        self.restore_git_changes_row();
        self.status = format!(
            "{} · j/k move · Enter opens · {}",
            panel.label(),
            panel.hint()
        );
    }

    /// `h`/`l`: move the focus to the band above/below, wrapping around, and
    /// restore the panel that band was showing.
    /// `H`/`L`: scroll the diff sideways by `delta` columns, lazygit's pair for
    /// the part of a long line the pane cannot show.
    fn hscroll_preview(&mut self, delta: isize) {
        let next = self.git_changes.hscroll as isize + delta;
        self.git_changes.hscroll = next.max(0) as usize;
        if self.git_changes.hscroll == 0 {
            self.status = "diff columns · left edge".into();
        } else {
            self.status = format!("diff columns · from {}", self.git_changes.hscroll);
        }
    }

    fn step_section(&mut self, delta: isize) {
        let len = Section::ALL.len() as isize;
        let index = self.git_changes.panel.section().index() as isize;
        let section = Section::ALL[(index + delta).rem_euclid(len) as usize];
        self.select_section(section);
    }

    fn page_panel(&mut self, direction: isize) {
        let area = self.git_changes.section_areas[self.git_changes.panel.section().index()];
        let page = (area.height.saturating_sub(2) as isize).max(1);
        self.move_panel(page * direction);
    }

    /// `Ctrl-e`/`Ctrl-y`: half a screen, the page size lazygit scrolls by.
    fn half_page_panel(&mut self, direction: isize) {
        let area = self.git_changes.section_areas[self.git_changes.panel.section().index()];
        let page = (area.height.saturating_sub(2) as isize).max(1);
        self.move_panel((page / 2).max(1) * direction);
    }

    /// Stage every path the range covers. Already-staged rows are skipped, so a
    /// range that straddles both halves does the useful thing instead of
    /// failing on the first row.
    fn stage_selected(&mut self) {
        let Some(cwd) = self.git_changes.cwd.clone() else {
            return;
        };
        let targets = self.target_paths();
        if targets.is_empty() {
            self.status = "pick a file or a directory to stage".into();
            return;
        }
        let paths: Vec<String> = targets
            .into_iter()
            .filter(|(_, stage)| *stage != Stage::Staged)
            .map(|(path, _)| path)
            .collect();
        if paths.is_empty() {
            self.status = "already staged (u unstages it)".into();
            return;
        }
        let label = Self::range_label(paths.len());
        let mut args = vec!["add".into(), "--".into()];
        args.extend(paths);
        self.status = format!("staging {label}…");
        self.clear_range_select();
        self.run_git_changes_op(cwd, args);
    }

    /// Take every staged path the range covers back out of the index.
    fn unstage_selected(&mut self) {
        let Some(cwd) = self.git_changes.cwd.clone() else {
            return;
        };
        let targets = self.target_paths();
        if targets.is_empty() {
            self.status = "pick a file or a directory to unstage".into();
            return;
        }
        let paths: Vec<String> = targets
            .into_iter()
            .filter(|(_, stage)| *stage == Stage::Staged)
            .map(|(path, _)| path)
            .collect();
        if paths.is_empty() {
            self.status = "only staged changes can be unstaged".into();
            return;
        }
        let label = Self::range_label(paths.len());
        // A repository without commits has no HEAD to reset against.
        let mut args = if git_capture(&cwd, &["rev-parse", "--verify", "HEAD"]).is_some() {
            vec!["reset".into(), "HEAD".into(), "--".into()]
        } else {
            vec!["rm".into(), "--cached".into(), "--".into()]
        };
        args.extend(paths);
        self.status = format!("unstaging {label}…");
        self.clear_range_select();
        self.run_git_changes_op(cwd, args);
    }

    /// Ask before throwing away worktree changes. A range can mix tracked and
    /// untracked rows, which need two different commands, so the confirmation
    /// queues the second one behind the first.
    fn discard_selected(&mut self, unstaged_only: bool) {
        let targets = self.target_paths();
        if targets.is_empty() {
            self.status = "pick a file or a directory to discard".into();
            return;
        }
        let mut tracked = Vec::new();
        let mut untracked = Vec::new();
        for (path, stage) in targets {
            match stage {
                Stage::Untracked => untracked.push(path),
                // One row stands for both halves now. Discarding the worktree
                // half leaves the index alone; discarding everything still
                // starts by asking for the change to be unstaged first, which
                // is what this key has always said.
                Stage::Staged if unstaged_only => {}
                Stage::Staged => {
                    self.status = "unstage that change first (u), then discard it".into();
                    return;
                }
                _ => tracked.push(path),
            }
        }
        if tracked.is_empty() && untracked.is_empty() {
            self.status = "that change is staged: u unstages it first".into();
            return;
        }
        let count = tracked.len() + untracked.len();
        let summary = if count == 1 {
            let path = tracked
                .first()
                .or_else(|| untracked.first())
                .cloned()
                .unwrap_or_default();
            format!("discard changes in {path}? this cannot be undone")
        } else {
            format!(
                "discard {}? this cannot be undone",
                Self::range_label(count)
            )
        };
        let mut then = Vec::new();
        let args = if tracked.is_empty() {
            let mut args = vec!["clean".into(), "-fd".into(), "--".into()];
            args.extend(untracked);
            args
        } else {
            // `checkout --` restores from the index, so a staged half survives
            // the discard, which is what "unstaged half only" promises.
            let mut args = vec!["checkout".into(), "--".into()];
            args.extend(tracked);
            if !untracked.is_empty() {
                let mut clean = vec!["clean".into(), "-fd".into(), "--".into()];
                clean.extend(untracked);
                then.push(clean);
            }
            args
        };
        self.clear_range_select();
        self.git_changes.confirm = Some(GitChangesConfirm {
            summary,
            args,
            then,
        });
    }

    /// `a`: stage everything, like lazygit's stage-all. One `git add -A` is
    /// both faster and atomic compared to adding each row in turn.
    fn stage_all(&mut self) {
        let Some(cwd) = self.git_changes.cwd.clone() else {
            return;
        };
        self.clear_range_select();
        self.run_git_changes_op(cwd, vec!["add".into(), "-A".into()]);
    }

    /// `a`: lazygit's toggle-staged-all. Anything left unstaged means "stage
    /// everything"; a fully staged index means "take it all back out".
    fn toggle_stage_all(&mut self) {
        let anything_unstaged = self
            .git_changes
            .changes
            .iter()
            .any(|change| change.stage != Stage::Staged);
        if anything_unstaged {
            self.stage_all();
        } else {
            self.unstage_all();
        }
    }

    /// The inverse of [`App::stage_all`]: empty the index, or fall back to
    /// `rm --cached` in a repository that has no commit to reset against.
    fn unstage_all(&mut self) {
        let Some(cwd) = self.git_changes.cwd.clone() else {
            return;
        };
        if !self
            .git_changes
            .changes
            .iter()
            .any(|change| change.stage == Stage::Staged)
        {
            self.status = "nothing staged".into();
            return;
        }
        self.clear_range_select();
        let args = if git_capture(&cwd, &["rev-parse", "--verify", "HEAD"]).is_some() {
            vec!["reset".into(), "HEAD".into()]
        } else {
            vec!["rm".into(), "--cached".into(), "-r".into(), ".".into()]
        };
        self.run_git_changes_op(cwd, args);
    }

    /// `D`: lazygit's reset menu. Every entry acts on the whole working tree
    /// rather than the row under the cursor, so the panel never has to guess
    /// which change a reset meant.
    fn reset_menu(&mut self) {
        if self.git_changes.changes.is_empty() {
            self.status = "nothing to reset".into();
            return;
        }
        let run = |args: &[&str], then: Vec<Vec<String>>| GitChangesMenuAction::Run {
            summary: None,
            args: args.iter().map(|arg| arg.to_string()).collect(),
            then,
        };
        let asked =
            |summary: &str, args: &[&str], then: Vec<Vec<String>>| GitChangesMenuAction::Run {
                summary: Some(summary.to_string()),
                args: args.iter().map(|arg| arg.to_string()).collect(),
                then,
            };
        self.open_git_changes_menu(
            "reset".into(),
            vec![
                (
                    'x',
                    "nuke working tree · reset --hard HEAD && clean -fd".into(),
                    asked(
                        "nuke the working tree? staged, unstaged and untracked changes are lost",
                        &["reset", "--hard", "HEAD"],
                        vec![vec!["clean".into(), "-fd".into()]],
                    ),
                ),
                (
                    'u',
                    "discard unstaged changes · checkout -- .".into(),
                    run(&["checkout", "--", "."], Vec::new()),
                ),
                (
                    'c',
                    "discard untracked files · clean -fd".into(),
                    run(&["clean", "-fd"], Vec::new()),
                ),
                (
                    'S',
                    "discard staged changes · stash the index, then drop it".into(),
                    asked(
                        "discard the staged changes? they are stashed and the stash is dropped",
                        &["stash", "push", "--staged"],
                        vec![vec!["stash".into(), "drop".into()]],
                    ),
                ),
                (
                    's',
                    "soft reset · reset --soft HEAD".into(),
                    run(&["reset", "--soft", "HEAD"], Vec::new()),
                ),
                (
                    'm',
                    "mixed reset · reset --mixed HEAD".into(),
                    run(&["reset", "--mixed", "HEAD"], Vec::new()),
                ),
                (
                    'h',
                    "hard reset · reset --hard HEAD".into(),
                    asked(
                        "hard reset? unstaged changes are lost",
                        &["reset", "--hard", "HEAD"],
                        Vec::new(),
                    ),
                ),
            ],
        );
    }

    fn start_commit_input(&mut self, amend: bool) {
        if self.git_changes.op.is_some() {
            self.status = "git is still running".into();
            return;
        }
        let staged = self
            .git_changes
            .changes
            .iter()
            .any(|change| change.stage == Stage::Staged);
        if !staged && !amend {
            self.status = "nothing staged: press s on a change first".into();
            return;
        }
        // A commit message collects a description too, so it goes through
        // `new`, which gives Commit/Amend a second line.
        self.git_changes.input = Some(GitChangesInput::new(
            if amend {
                GitChangesInputKind::Amend
            } else {
                GitChangesInputKind::Commit
            },
            CmdLine::new('>'),
        ));
        self.status = if amend {
            "amend the last commit · Enter confirms · Esc cancels".into()
        } else {
            "commit message · Enter commits · Esc cancels".into()
        };
    }

    fn start_branch_input(&mut self) {
        if self.git_changes.op.is_some() {
            self.status = "git is still running".into();
            return;
        }
        self.git_changes.input = Some(GitChangesInput {
            body: None,
            focus: InputFocus::Summary,
            kind: GitChangesInputKind::NewBranch,
            input: CmdLine::new('>'),
        });
        self.status = "new branch from HEAD · Enter creates and checks it out".into();
    }

    /// `R` on a branch: type a new name, pre-filled with the old one so a typo
    /// can be fixed instead of retyped.
    fn start_rename_branch(&mut self) {
        if self.git_changes.op.is_some() {
            self.status = "git is still running".into();
            return;
        }
        let Some(row) = self
            .git_changes
            .branch_rows
            .get(self.git_changes.flat[Panel::Branches.index()].selected)
            .cloned()
        else {
            self.status = "pick a branch to rename".into();
            return;
        };
        let mut input = CmdLine::new('>');
        input.insert_str(&row.name);
        self.git_changes.rename_base = Some(row.name.clone());
        self.git_changes.input = Some(GitChangesInput {
            body: None,
            focus: InputFocus::Summary,
            kind: GitChangesInputKind::RenameBranch,
            input,
        });
        self.status = format!("rename {} · Enter renames it · Esc cancels", row.name);
    }

    /// Ask for the stash message, remembering which form `S` picked.
    fn start_stash_input(&mut self, kind: StashKind) {
        if self.git_changes.op.is_some() {
            self.status = "git is still running".into();
            return;
        }
        self.git_changes.stash_kind = Some(kind);
        self.git_changes.input = Some(GitChangesInput {
            body: None,
            focus: InputFocus::Summary,
            kind: GitChangesInputKind::Stash,
            input: CmdLine::new('>'),
        });
        self.status = format!("{} · message optional · Enter stashes", kind.label());
    }

    /// `S`: lazygit's stash menu. `s` is the plain "stash everything" shortcut,
    /// so `S` is where the four other forms live.
    fn stash_menu(&mut self) {
        let staged = self
            .git_changes
            .changes
            .iter()
            .any(|change| change.stage == Stage::Staged);
        if self.git_changes.changes.is_empty() {
            self.status = "nothing to stash".into();
            return;
        }
        let item = |key: char, kind: StashKind, disabled: Option<&str>| GitChangesMenuItem {
            key,
            label: kind.label().to_string(),
            action: GitChangesMenuAction::Stash(kind),
            disabled: disabled.map(str::to_string),
        };
        // lazygit greys the staged form out when the index is empty, because git
        // refuses to stash nothing. The unstaged form stays enabled: with nothing
        // staged it is just an ordinary stash.
        let staged_reason = (!staged).then_some("nothing staged: stage a change first");
        self.open_git_changes_menu_with(
            "stash options".into(),
            vec![
                item('a', StashKind::All, None),
                item('i', StashKind::KeepIndex, None),
                item('U', StashKind::IncludeUntracked, None),
                item('s', StashKind::Staged, staged_reason),
                item('u', StashKind::Unstaged, None),
            ],
        );
    }

    /// `M` in the working tree: lazygit's merge-conflict menu. Only a path git
    /// reports as conflicted has anything to settle.
    fn conflict_menu(&mut self) {
        let Some((path, _)) = self.selected_path() else {
            self.status = "pick a conflicted file".into();
            return;
        };
        let conflicted = self
            .git_changes
            .changes
            .iter()
            .any(|change| change.path == path && change.code == 'U');
        if !conflicted {
            self.status = format!("{path} has no conflict to resolve");
            return;
        }
        let item = |key: char, label: &str, resolution: MergeResolution| GitChangesMenuItem {
            key,
            label: label.to_string(),
            action: GitChangesMenuAction::MergeConflict(resolution),
            disabled: None,
        };
        self.open_git_changes_menu_with(
            format!("resolve {path}"),
            vec![
                item(
                    'c',
                    "keep this branch · checkout --ours",
                    MergeResolution::Ours,
                ),
                item(
                    'i',
                    "take the incoming side · checkout --theirs",
                    MergeResolution::Theirs,
                ),
                item(
                    'b',
                    "keep both, in file order · merge-file --union",
                    MergeResolution::Union,
                ),
                item(
                    'm',
                    "open git mergetool in the terminal",
                    MergeResolution::Tool,
                ),
            ],
        );
    }

    /// Settle the conflicted file under the cursor, then stage it: git counts a
    /// conflict as resolved only once the repaired file is in the index.
    fn resolve_selected_conflict(&mut self, resolution: MergeResolution) {
        if self.git_changes.op.is_some() {
            self.status = "git is still running".into();
            return;
        }
        let Some((path, _)) = self.selected_path() else {
            self.status = "pick a conflicted file".into();
            return;
        };
        let Some(cwd) = self.git_changes.cwd.clone() else {
            return;
        };
        match resolution {
            MergeResolution::Ours | MergeResolution::Theirs => {
                let side = if resolution == MergeResolution::Ours {
                    "--ours"
                } else {
                    "--theirs"
                };
                // The checkout picks the side; the queued add marks it resolved.
                self.git_changes.queued_ops = vec![vec!["add".into(), "--".into(), path.clone()]];
                self.run_git_changes_op(
                    cwd,
                    vec!["checkout".into(), side.into(), "--".into(), path],
                );
            }
            MergeResolution::Union => match union_merge(&cwd, &path) {
                Ok(bytes) => {
                    if let Err(err) = std::fs::write(cwd.join(&path), bytes) {
                        self.status = format!("cannot write {path}: {err}");
                        return;
                    }
                    self.git_changes.queued_ops.clear();
                    self.run_git_changes_op(cwd, vec!["add".into(), "--".into(), path]);
                }
                Err(err) => self.status = format!("cannot merge {path}: {err}"),
            },
            MergeResolution::Tool => {
                let mut command = std::process::Command::new("git");
                command
                    .args(["mergetool", "--"])
                    .arg(&path)
                    .current_dir(&cwd);
                let outcome = super::run_with_terminal(&mut command);
                self.force_clear = true;
                self.git_changes_scanned_at = None;
                self.status = match outcome {
                    Ok(()) => format!("mergetool closed · stage {path} once it reads right"),
                    Err(err) => format!("mergetool: {err:#}"),
                };
            }
        }
    }

    /// `T`: tag the branch or commit under the cursor. The target is resolved
    /// when the dialog opens, so only the name has to be typed.
    fn start_tag_input(&mut self) {
        if self.git_changes.op.is_some() {
            self.status = "git is still running".into();
            return;
        }
        let target = match self.git_changes.panel {
            Panel::Branches => self
                .git_changes
                .branch_rows
                .get(self.git_changes.cursor(Panel::Branches).selected)
                .map(|row| row.name.clone()),
            // Commits carry their hash in a typed row, so `row_of` (which only
            // reads the flat panels) would report an empty list here.
            Panel::Commits => self
                .git_changes
                .commit_rows
                .get(self.git_changes.cursor(Panel::Commits).selected)
                .map(|row| row.hash.clone()),
            Panel::Reflog => row_of(&self.git_changes, Panel::Reflog).map(|row| row.key.clone()),
            _ => None,
        };
        let Some(target) = target else {
            self.status = "pick a branch or a commit to tag".into();
            return;
        };
        self.git_changes.tag_target = Some(target.clone());
        self.git_changes.input = Some(GitChangesInput {
            body: None,
            focus: InputFocus::Summary,
            kind: GitChangesInputKind::NewTag,
            input: CmdLine::new('>'),
        });
        self.status = format!("tag {target} · type a name · Enter creates it");
    }

    /// `-` in the working tree: fold every stage and every directory, lazygit's
    /// collapse-all, so a long change list fits on one screen.
    fn collapse_all_folds(&mut self) {
        // Ancestors of every changed path, derived before the borrow ends so the
        // new set can be assigned in one go.
        let dirs: HashSet<String> = self
            .git_changes
            .changes
            .iter()
            .flat_map(|change| {
                change
                    .path
                    .match_indices('/')
                    .map(move |(index, _)| change.path[..index].to_string())
            })
            .collect();
        self.git_changes.folded = dirs;
        self.rebuild_git_changes_rows();
        self.status = "folded everything".into();
    }

    /// `=`: the inverse of collapse-all.
    fn expand_all_folds(&mut self) {
        self.git_changes.folded.clear();
        self.rebuild_git_changes_rows();
        self.status = "unfolded everything".into();
    }

    /// `-` on a branch: jump back to the branch checked out before this one,
    /// lazygit's checkout-previous.
    fn checkout_previous_branch(&mut self) {
        let Some(cwd) = self.git_changes.cwd.clone() else {
            return;
        };
        self.run_git_changes_op(cwd, vec!["switch".into(), "-".into()]);
    }

    /// `t` on a commit: undo it with a new commit, leaving history append-only.
    fn revert_selected_commit(&mut self) {
        let row = match self.git_changes.panel {
            Panel::Commits => self
                .git_changes
                .commit_rows
                .get(self.git_changes.cursor(Panel::Commits).selected)
                .map(|row| (row.hash.clone(), row.short.clone())),
            Panel::Reflog => row_of(&self.git_changes, Panel::Reflog)
                .map(|row| (row.key.clone(), row.text.clone())),
            _ => None,
        };
        let Some((hash, label)) = row else {
            self.status = "pick a commit to revert".into();
            return;
        };
        self.ask_confirm(
            format!("revert {label}? this adds a commit that undoes it"),
            vec!["revert".into(), "--no-edit".into(), hash],
        );
    }

    /// The commit under the cursor plus how many commits sit above it, which is
    /// also the number of `pick` lines `git rebase -i` will list before it.
    fn selected_commit_for_rebase(&self) -> Option<(CommitRow, usize)> {
        let row = self
            .git_changes
            .commit_rows
            .get(self.git_changes.cursor(Panel::Commits).selected)?
            .clone();
        let cwd = self.git_changes.cwd.clone()?;
        let above = git_capture(
            &cwd,
            &["rev-list", "--count", &format!("{}..HEAD", row.hash)],
        )
        .and_then(|count| count.trim().parse::<usize>().ok())?;
        Some((row, above))
    }

    /// `s`/`f`: fold the selected commit into the one below it. The combined
    /// commit is built with `commit-tree` and the commits above it are replayed
    /// onto it, so no interactive todo editor is needed.
    fn squash_selected_commit(&mut self, fixup: bool) {
        if self.git_changes.op.is_some() {
            self.status = "git is still running".into();
            return;
        }
        let Some((row, _above)) = self.selected_commit_for_rebase() else {
            self.status = "pick a commit to squash".into();
            return;
        };
        let Some(cwd) = self.git_changes.cwd.clone() else {
            return;
        };
        // The first commit of the branch has nothing below it to fold into.
        if git_capture(&cwd, &["rev-parse", "--verify", &format!("{}^", row.hash)]).is_none() {
            self.status = format!("{} is the first commit: nothing below it", row.short);
            return;
        }
        // The commit below keeps its identity; only its tree and message grow.
        let parent = format!("{}^", row.hash);
        let grandparent = format!("{parent}^");
        let tree = format!("{}^{{tree}}", row.hash);
        let below = git_capture(&cwd, &["log", "-1", "--format=%B", &parent])
            .unwrap_or_default()
            .trim_end()
            .to_string();
        let message = if fixup {
            below
        } else {
            let own =
                git_capture(&cwd, &["log", "-1", "--format=%B", &row.hash]).unwrap_or_default();
            format!("{below}\n\n{}", own.trim_end())
        };
        let author_field = |field: &str| {
            git_capture(&cwd, &["log", "-1", &format!("--format=%{field}"), &parent])
                .unwrap_or_default()
                .trim_end()
                .to_string()
        };
        // Folding into the branch's first commit drops the parent line: the
        // combined commit becomes a root, the way `rebase --root` treats it.
        let base = git_capture(&cwd, &["rev-parse", "--verify", &grandparent])
            .map(|hash| hash.trim().to_string());
        let mut args = vec!["commit-tree".to_string(), tree];
        if let Some(base) = base {
            args.push("-p".into());
            args.push(base);
        }
        args.push("-F".into());
        args.push("-".into());
        let combined = std::process::Command::new("git")
            .args(&args)
            .current_dir(&cwd)
            .env("GIT_AUTHOR_NAME", author_field("an"))
            .env("GIT_AUTHOR_EMAIL", author_field("ae"))
            .env("GIT_AUTHOR_DATE", author_field("aI"))
            // A repository without a configured identity would otherwise reject
            // the new commit; reuse the author for the committer.
            .env("GIT_COMMITTER_NAME", author_field("an"))
            .env("GIT_COMMITTER_EMAIL", author_field("ae"))
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .and_then(|mut child| {
                use std::io::Write;
                child
                    .stdin
                    .take()
                    .ok_or_else(|| std::io::Error::other("no stdin"))?
                    .write_all(message.as_bytes())?;
                child.wait_with_output()
            })
            .ok();
        let combined = match combined {
            Some(output) if output.status.success() => {
                String::from_utf8_lossy(&output.stdout).trim().to_string()
            }
            Some(output) => {
                self.status = format!(
                    "could not combine the commits: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                );
                return;
            }
            None => {
                self.status = "could not combine the commits".into();
                return;
            }
        };
        self.ask_confirm(
            format!(
                "{} {} into the commit below? commits above it are rewritten",
                if fixup { "fixup" } else { "squash" },
                row.short
            ),
            vec!["rebase".into(), "--onto".into(), combined, row.hash.clone()],
        );
    }

    /// `d`: remove the commit from the branch by replaying everything after it
    /// onto its parent. Nothing is pushed, but the hashes after it change.
    fn drop_selected_commit(&mut self) {
        if self.git_changes.op.is_some() {
            self.status = "git is still running".into();
            return;
        }
        let Some(row) = self
            .git_changes
            .commit_rows
            .get(self.git_changes.cursor(Panel::Commits).selected)
            .map(|row| (row.hash.clone(), row.short.clone()))
        else {
            self.status = "pick a commit to drop".into();
            return;
        };
        self.ask_confirm(
            format!("drop {}? commits after it are rewritten", row.1),
            vec![
                "rebase".into(),
                "--onto".into(),
                format!("{}~", row.0),
                row.0.clone(),
            ],
        );
    }

    /// `p`: replay the commit under the cursor onto the checked-out branch.
    fn pick_selected_commit(&mut self) {
        if self.git_changes.op.is_some() {
            self.status = "git is still running".into();
            return;
        }
        let Some(row) = self
            .git_changes
            .commit_rows
            .get(self.git_changes.cursor(Panel::Commits).selected)
            .map(|row| row.hash.clone())
        else {
            self.status = "pick a commit to cherry-pick".into();
            return;
        };
        let Some(cwd) = self.git_changes.cwd.clone() else {
            return;
        };
        self.run_git_changes_op(cwd, vec!["cherry-pick".into(), row]);
    }

    /// `A`: fold the staged changes into the selected commit. Only the top
    /// commit can be amended without driving a multi-step rebase, so anything
    /// deeper says so instead of guessing.
    fn amend_selected_commit(&mut self) {
        if self.git_changes.op.is_some() {
            self.status = "git is still running".into();
            return;
        }
        let Some((row, above)) = self.selected_commit_for_rebase() else {
            self.status = "pick a commit to amend".into();
            return;
        };
        if above != 0 {
            self.status = format!(
                "{} is not the top commit: amend it by squashing the fix into it",
                row.short
            );
            return;
        }
        let staged = self
            .git_changes
            .changes
            .iter()
            .any(|change| change.stage == Stage::Staged);
        if !staged {
            self.status = "nothing staged: press s on a change first".into();
            return;
        }
        self.ask_confirm(
            format!("amend {} with the staged changes?", row.short),
            vec!["commit".into(), "--amend".into(), "--no-edit".into()],
        );
    }

    fn start_worktree_input(&mut self) {
        if self.git_changes.op.is_some() {
            self.status = "git is still running".into();
            return;
        }
        // eix's own layout is `<repo>/.worktrees/<slug>`, the same shape
        // `--worktree` creates, so the path is prefilled down to the slug.
        let slug = self
            .git_changes
            .branch
            .head
            .as_deref()
            .filter(|head| !head.starts_with('('))
            .unwrap_or("task");
        let mut input = CmdLine::new('>');
        input.insert_str(&format!(".worktrees/{slug}"));
        self.git_changes.input = Some(GitChangesInput {
            body: None,
            focus: InputFocus::Summary,
            kind: GitChangesInputKind::NewWorktree,
            input,
        });
        self.status = format!(".worktrees/{slug} · branch eix/{slug} · Enter adds it");
    }

    fn commit_input_done(&mut self) {
        let Some(input) = self.git_changes.input.take() else {
            return;
        };
        let body = input
            .body
            .as_ref()
            .map(|line| line.text.clone())
            .unwrap_or_default();
        let message = join_commit_message(&input.input.text, &body).unwrap_or_default();
        let args = match input.kind {
            GitChangesInputKind::Commit => {
                if message.is_empty() {
                    self.status = "empty message: commit cancelled".into();
                    return;
                }
                let mut args = vec!["commit".into()];
                if std::mem::take(&mut self.git_changes.skip_hooks) {
                    args.push("--no-verify".into());
                }
                args.push("-m".into());
                args.push(message);
                args
            }
            GitChangesInputKind::Amend => {
                let mut args = vec!["commit".into(), "--amend".into()];
                if !message.is_empty() {
                    args.push("-m".into());
                    args.push(message);
                } else {
                    args.push("--no-edit".into());
                }
                args
            }
            GitChangesInputKind::NewBranch => {
                if message.is_empty() {
                    self.status = "empty branch name: cancelled".into();
                    return;
                }
                vec!["switch".into(), "-c".into(), message]
            }
            GitChangesInputKind::RenameBranch => {
                let old = self.git_changes.rename_base.take().unwrap_or_default();
                if message.is_empty() {
                    self.status = "empty branch name: cancelled".into();
                    return;
                }
                if message == old {
                    self.status = "name unchanged: nothing to rename".into();
                    return;
                }
                vec!["branch".into(), "-m".into(), old, message]
            }
            GitChangesInputKind::NewWorktree => {
                if message.is_empty() {
                    self.status = "empty worktree path: cancelled".into();
                    return;
                }
                // `git worktree add <path>` names the new branch after the path's
                // basename, which collides as soon as the prefilled slug matches
                // a branch that exists. Name it `eix/<slug>` explicitly, the same
                // pairing `--worktree` creates.
                let slug = std::path::Path::new(&message)
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .filter(|name| !name.is_empty())
                    .unwrap_or_else(|| "task".to_string());
                vec![
                    "worktree".into(),
                    "add".into(),
                    "-b".into(),
                    format!("eix/{slug}"),
                    message,
                ]
            }
            GitChangesInputKind::Stash => {
                let kind = self.git_changes.stash_kind.take().unwrap_or(StashKind::All);
                let anything_staged = self
                    .git_changes
                    .changes
                    .iter()
                    .any(|change| change.stage == Stage::Staged);
                kind.args(&message, anything_staged)
            }
            GitChangesInputKind::NewTag => {
                let target = self.git_changes.tag_target.take().unwrap_or_default();
                if message.is_empty() {
                    self.status = "empty tag name: cancelled".into();
                    return;
                }
                if target.is_empty() {
                    self.status = "no target for the tag: cancelled".into();
                    return;
                }
                vec!["tag".into(), message, target]
            }
            // The four dialogs below act on a target captured when they opened,
            // so they resolve themselves instead of going through `args`.
            GitChangesInputKind::Reword => {
                let Some(hash) = self.git_changes.reword_target.take() else {
                    self.status = "no commit to reword".into();
                    return;
                };
                if message.is_empty() {
                    self.status = "empty message: reword cancelled".into();
                    return;
                }
                self.apply_reword(&hash, message);
                return;
            }
            GitChangesInputKind::CheckoutByName => {
                if message.is_empty() {
                    self.status = "empty branch name: cancelled".into();
                    return;
                }
                let Some(cwd) = self.git_changes.cwd.clone() else {
                    self.status = "no repository: nothing ran".into();
                    return;
                };
                if git_capture(
                    &cwd,
                    &["rev-parse", "--verify", &format!("refs/heads/{message}")],
                )
                .is_some()
                {
                    self.run_git_changes_op(cwd, vec!["switch".into(), message]);
                } else {
                    // lazygit asks before creating the missing branch; the
                    // confirmation carries the command, so `y` is the answer.
                    self.ask_confirm(
                        format!("{message} does not exist: create it and switch?"),
                        vec!["switch".into(), "-c".into(), message],
                    );
                }
                return;
            }
            GitChangesInputKind::SetUpstream => {
                let branch = self
                    .selected_branch()
                    .map(|row| row.name)
                    .unwrap_or_default();
                if message.is_empty() || branch.is_empty() {
                    self.status = "empty upstream: cancelled".into();
                    return;
                }
                vec![
                    "branch".into(),
                    format!("--set-upstream-to={message}"),
                    branch,
                ]
            }
            GitChangesInputKind::MoveToNewBranch => {
                if message.is_empty() {
                    self.status = "empty branch name: cancelled".into();
                    return;
                }
                let Some(parent) = self.git_changes.pending_target.take() else {
                    self.status = "nothing to move".into();
                    return;
                };
                let Some(cwd) = self.git_changes.cwd.clone() else {
                    return;
                };
                // The rewind is `reset --hard`, so uncommitted work would go
                // with it. Refusing beats destroying it.
                if !git_capture(&cwd, &["status", "--porcelain"])
                    .unwrap_or_default()
                    .trim()
                    .is_empty()
                {
                    self.git_changes.pending_target = Some(parent);
                    self.status =
                        "move would discard uncommitted changes: commit or stash first".into();
                    return;
                }
                // The branch keeps the commits, the current one steps back to
                // where they started, so a move is a branch plus a rewind.
                self.git_changes.queued_ops = vec![vec!["reset".into(), "--hard".into(), parent]];
                self.run_git_changes_op(cwd, vec!["branch".into(), message]);
                return;
            }
            GitChangesInputKind::PushTag => {
                let Some(tag) = row_of(&self.git_changes, Panel::Tags).map(|row| row.key.clone())
                else {
                    self.status = "no tag selected: cancelled".into();
                    return;
                };
                let remote = if message.is_empty() {
                    "origin".to_string()
                } else {
                    message
                };
                self.ask_confirm(
                    format!("push {tag} to {remote}?"),
                    vec!["push".into(), remote, tag],
                );
                return;
            }
        };
        // Resolved after the match so a refused name reports itself even when
        // no scan has found a repository yet.
        let Some(cwd) = self.git_changes.cwd.clone() else {
            self.status = "no repository: nothing ran".into();
            return;
        };
        self.run_git_changes_op(cwd, args);
    }

    fn handle_git_changes_input(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            // `Tab` walks to the description and back.
            KeyCode::Tab => {
                if let Some(input) = self.git_changes.input.as_mut() {
                    if input.body.is_some() {
                        input.focus = match input.focus {
                            InputFocus::Summary => InputFocus::Body,
                            InputFocus::Body => InputFocus::Summary,
                        };
                    }
                }
            }
            KeyCode::Enter => self.commit_input_done(),
            KeyCode::Esc => {
                self.git_changes.input = None;
                self.git_changes.rename_base = None;
                self.git_changes.tag_target = None;
                // A cancelled `w` must not make the next plain `c` skip the
                // hooks: the flag belongs to the dialog that asked for it.
                self.git_changes.skip_hooks = false;
                self.status = "cancelled".into();
            }
            KeyCode::Backspace => {
                if let Some(input) = self.git_changes.input.as_mut() {
                    input.active().backspace();
                }
            }
            KeyCode::Delete => {
                if let Some(input) = self.git_changes.input.as_mut() {
                    input.active().delete();
                }
            }
            KeyCode::Left => {
                if let Some(input) = self.git_changes.input.as_mut() {
                    input.active().left();
                }
            }
            KeyCode::Right => {
                if let Some(input) = self.git_changes.input.as_mut() {
                    input.active().right();
                }
            }
            KeyCode::Home => {
                if let Some(input) = self.git_changes.input.as_mut() {
                    input.active().home();
                }
            }
            KeyCode::End => {
                if let Some(input) = self.git_changes.input.as_mut() {
                    input.active().end();
                }
            }
            KeyCode::Char('u') if ctrl => {
                if let Some(input) = self.git_changes.input.as_mut() {
                    input.active().kill_to_start();
                }
            }
            KeyCode::Char('k') if ctrl => {
                if let Some(input) = self.git_changes.input.as_mut() {
                    input.active().kill_to_end();
                }
            }
            KeyCode::Char('w') if ctrl => {
                if let Some(input) = self.git_changes.input.as_mut() {
                    input.active().kill_word();
                }
            }
            KeyCode::Char(ch) if !ctrl => {
                if let Some(input) = self.git_changes.input.as_mut() {
                    input.active().insert_char(ch);
                }
            }
            _ => {}
        }
    }

    fn execute_git_changes_confirm(&mut self, yes: bool) {
        // Answering while another write runs used to drop the confirmation on
        // the floor. Keep it up so `y` can be pressed again once git is done.
        if yes && self.git_changes.op.is_some() {
            self.status = "git is still running: answer again once it finishes".into();
            return;
        }
        let Some(confirm) = self.git_changes.confirm.take() else {
            return;
        };
        if !yes {
            // A cancelled push must not leave its lease retry armed: a later,
            // unrelated rejection would otherwise offer to overwrite the remote.
            self.git_changes.force_push_retry = None;
            self.status = "cancelled".into();
            return;
        }
        let Some(cwd) = self.git_changes.cwd.clone() else {
            return;
        };
        self.git_changes.queued_ops = confirm.then;
        self.run_git_changes_op(cwd, confirm.args);
    }

    /// Run a git command on a scratch thread and report the result on the next
    /// tick, so the panel never blocks on the network or a big checkout.
    fn run_git_changes_op(&mut self, cwd: std::path::PathBuf, args: Vec<String>) {
        self.run_git_changes_op_with_stdin(cwd, args, None);
    }

    /// Same as [`App::run_git_changes_op`], with a patch on stdin: `git apply`
    /// reads the hunk to stage from there instead of a file on disk.
    pub(super) fn run_git_changes_op_with_stdin(
        &mut self,
        cwd: std::path::PathBuf,
        args: Vec<String>,
        input: Option<String>,
    ) {
        // One write at a time. Replacing `op` would drop the running receiver,
        // silently losing its result and any error it was about to report.
        if self.git_changes.op.is_some() {
            self.status = "git is still running: wait for it, then retry".into();
            return;
        }
        // Remember where HEAD sat before a write that may move it, so `z` can
        // put the branch back. A restore records nothing of its own.
        if !self.git_changes.restoring {
            if let Some(head) = git_capture(&cwd, &["rev-parse", "HEAD"]) {
                let head = head.trim().to_string();
                if self.git_changes.undo.last() != Some(&head) {
                    self.git_changes.undo.push(head);
                    // A fresh write drops the points `z` had walked back from.
                    self.git_changes.redo.clear();
                }
            }
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let shown = args.join(" ");
        let label = shown.clone();
        if std::thread::Builder::new()
            .name("eix-git-changes-op".into())
            .spawn(move || {
                let mut command = std::process::Command::new("git");
                command.args(&args).current_dir(&cwd);
                let output = match input {
                    Some(patch) => command
                        .stdin(std::process::Stdio::piped())
                        .stdout(std::process::Stdio::piped())
                        .stderr(std::process::Stdio::piped())
                        .spawn()
                        .and_then(|mut child| {
                            use std::io::Write;
                            child
                                .stdin
                                .take()
                                .ok_or_else(|| std::io::Error::other("no stdin"))?
                                .write_all(patch.as_bytes())?;
                            child.wait_with_output()
                        }),
                    None => command.stdin(std::process::Stdio::null()).output(),
                };
                let result = match output {
                    Ok(output) if output.status.success() => OpResult {
                        ok: true,
                        summary: format!("git {shown}"),
                        detail: String::new(),
                    },
                    Ok(output) => OpResult {
                        ok: false,
                        summary: format!("git {shown} failed"),
                        detail: String::from_utf8_lossy(&output.stderr).into_owned(),
                    },
                    Err(err) => OpResult {
                        ok: false,
                        summary: format!("git {shown} failed"),
                        detail: err.to_string(),
                    },
                };
                let _ = tx.send(result);
            })
            .is_err()
        {
            // Nothing will report back for this op, so a chained `clean` behind
            // it would otherwise run after some later, unrelated success.
            self.git_changes.queued_ops.clear();
            self.status = "could not start git".into();
            return;
        }
        self.git_changes.op = Some(GitChangesOp { rx });
        self.status = format!("git {label}…");
    }

    /// Network and history operations, available from every panel.
    fn git_changes_remote_op(&mut self, args: &[&str]) {
        let Some(cwd) = self.git_changes.cwd.clone() else {
            return;
        };
        self.run_git_changes_op(cwd, args.iter().map(|arg| arg.to_string()).collect());
    }

    fn checkout_selected_branch(&mut self) {
        let Some(cwd) = self.git_changes.cwd.clone() else {
            return;
        };
        let Some(row) = self
            .git_changes
            .branch_rows
            .get(self.git_changes.flat[Panel::Branches.index()].selected)
            .cloned()
        else {
            return;
        };
        if row.current {
            self.status = format!("already on {}", row.name);
            return;
        }
        self.run_git_changes_op(cwd, vec!["switch".into(), row.name]);
    }

    /// `Space` on a remote branch: check it out, tracking it. A local branch of
    /// the same name wins, so the key never fails just because the branch was
    /// already checked out once.
    fn checkout_selected_remote_branch(&mut self) {
        let Some(cwd) = self.git_changes.cwd.clone() else {
            return;
        };
        let Some(row) = row_of(&self.git_changes, Panel::RemoteBranches).cloned() else {
            return;
        };
        let remote = row.key.clone();
        let short = remote
            .split_once('/')
            .map(|(_, branch)| branch)
            .unwrap_or(remote.as_str())
            .to_string();
        let local = git_capture(
            &cwd,
            &["show-ref", "--verify", &format!("refs/heads/{short}")],
        )
        .is_some();
        let args = if local {
            vec!["switch".into(), short]
        } else {
            vec!["switch".into(), "--track".into(), remote]
        };
        self.run_git_changes_op(cwd, args);
    }

    /// `Space` on a commit: check it out detached, the way lazygit leaves HEAD
    /// on the row under the cursor.
    fn checkout_selected_commit(&mut self) {
        let Some(cwd) = self.git_changes.cwd.clone() else {
            return;
        };
        let Some(row) = self
            .git_changes
            .commit_rows
            .get(self.git_changes.cursor(Panel::Commits).selected)
            .cloned()
        else {
            return;
        };
        self.run_git_changes_op(cwd, vec!["switch".into(), "--detach".into(), row.hash]);
    }

    /// `Space` on a tag: check it out detached, like a commit.
    fn checkout_selected_tag(&mut self) {
        let Some(cwd) = self.git_changes.cwd.clone() else {
            return;
        };
        let Some(row) = row_of(&self.git_changes, Panel::Tags).cloned() else {
            return;
        };
        self.run_git_changes_op(cwd, vec!["switch".into(), "--detach".into(), row.key]);
    }

    /// `Space`/`a` on a stash: apply it and keep the entry, lazygit's select.
    fn apply_selected_stash(&mut self) {
        let Some(row) = self
            .git_changes
            .stash_rows
            .get(self.git_changes.flat[Panel::Stash.index()].selected)
            .cloned()
        else {
            return;
        };
        self.git_changes_remote_op(&["stash", "apply", &row.reference]);
    }

    fn delete_selected_branch(&mut self) {
        let Some(row) = self
            .git_changes
            .branch_rows
            .get(self.git_changes.flat[Panel::Branches.index()].selected)
            .cloned()
        else {
            return;
        };
        if row.current {
            self.status = "cannot delete the checked-out branch".into();
            return;
        }
        self.ask_confirm(
            format!("delete {}? only works once it is merged", row.name),
            vec!["branch".into(), "-d".into(), row.name],
        );
    }

    fn delete_selected_tag(&mut self) {
        let Some(row) = row_of(&self.git_changes, Panel::Tags).cloned() else {
            return;
        };
        self.ask_confirm(
            format!("delete tag {}?", row.key),
            vec!["tag".into(), "-d".into(), row.key],
        );
    }

    /// `m`: merge the branch under the cursor into the checked-out one. The
    /// checked-out branch itself is not a merge target, and a conflict is left
    /// for the user to resolve rather than guessed at.
    fn merge_selected_branch(&mut self) {
        // The checkout is resolved when the confirmed merge runs, so this works
        // even before the scan has reported a cwd.
        let Some(row) = self
            .git_changes
            .branch_rows
            .get(self.git_changes.flat[Panel::Branches.index()].selected)
            .cloned()
        else {
            return;
        };
        if row.current {
            self.status = "already on this branch: pick another one to merge".into();
            return;
        }
        self.ask_confirm(
            format!("merge {} into the checked-out branch?", row.name),
            vec!["merge".into(), row.name],
        );
    }

    /// `Space`/`Enter` in the worktrees panel: point this session at that
    /// `o` in the worktrees panel: hand the checkout under the cursor to
    /// `$EDITOR`, lazygit's open-in-editor. A directory opens as a file tree.
    fn open_selected_worktree(&mut self) {
        let Some(row) = row_of(&self.git_changes, Panel::Worktrees).cloned() else {
            self.status = "pick a worktree to open".into();
            return;
        };
        let path = std::path::PathBuf::from(&row.key);
        if !path.is_dir() {
            self.status = format!("{} is gone: prune it with d, then n", row.key);
            return;
        }
        match super::run_editor(&path) {
            Ok(()) => self.status = format!("opened {}", row.key),
            Err(err) => self.status = format!("editor: {err:#}"),
        }
        // The editor took the screen, so the next draw repaints from scratch.
        self.force_clear = true;
    }

    /// `Space`/`Enter` in the worktrees panel: point this session at that
    /// checkout. It takes the same `SetCwd` path `/cd` does, so the daemon moves
    /// the session the way it would for a typed path.
    fn switch_to_selected_worktree(&mut self, tx: &UnboundedSender<Command>) {
        let Some(row) = row_of(&self.git_changes, Panel::Worktrees).cloned() else {
            self.status = "pick a worktree".into();
            return;
        };
        if row.text.starts_with('*') {
            self.status = "already in this worktree".into();
            return;
        }
        let Some(session_id) = self.focused_session_id() else {
            self.status = "no session to move".into();
            return;
        };
        // `key` is the checkout's path, which is exactly what `SetCwd` wants.
        self.status = format!("switching to {}…", row.key);
        let _ = tx.send(Command::SetCwd {
            session_id,
            path: row.key,
        });
    }

    /// `d` in the worktrees panel. `git worktree remove` refuses a dirty
    /// worktree, so the confirmation here is about the checkout, not its
    /// contents.
    fn delete_selected_worktree(&mut self) {
        let Some(row) = row_of(&self.git_changes, Panel::Worktrees).cloned() else {
            return;
        };
        if row.text.starts_with('*') {
            self.status = "cannot remove the worktree this session is in".into();
            return;
        }
        self.ask_confirm(
            format!("remove worktree {}?", row.key),
            vec!["worktree".into(), "remove".into(), row.key],
        );
    }

    /// `p` in the worktrees panel: forget the entries whose directory is gone.
    ///
    /// `d` runs `git worktree remove`, which fails when the checkout was deleted
    /// by hand, so those rows would otherwise stay listed for ever. `prune` is
    /// the git command that exists for exactly this, and it touches no checkout
    /// that is still on disk.
    fn prune_worktrees(&mut self) {
        let Some(cwd) = self.git_changes.cwd.clone() else {
            return;
        };
        let missing = self
            .git_changes
            .worktree_rows
            .iter()
            .filter(|row| !std::path::Path::new(&row.key).is_dir())
            .count();
        if missing == 0 {
            self.status = "no missing worktrees to prune".into();
            return;
        }
        self.run_git_changes_op(cwd, vec!["worktree".into(), "prune".into(), "-v".into()]);
        self.status = format!("pruning {missing} missing worktree(s)…");
    }

    /// `N` in the worktrees panel: start a new session in that checkout instead
    /// of moving this one. A parallel task usually wants a second pane, not to
    /// leave the conversation it is already having.
    fn worktree_in_new_session(&mut self, tx: &UnboundedSender<Command>) {
        let Some(row) = row_of(&self.git_changes, Panel::Worktrees).cloned() else {
            self.status = "pick a worktree".into();
            return;
        };
        let path = std::path::PathBuf::from(&row.key);
        if !path.is_dir() {
            self.status = format!("{} is gone: p prunes it", row.key);
            return;
        }
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned());
        self.create_session_in(tx, Some(false), Some(path), name);
    }

    fn drop_selected_stash(&mut self) {
        let Some(row) = self
            .git_changes
            .stash_rows
            .get(self.git_changes.flat[Panel::Stash.index()].selected)
            .cloned()
        else {
            return;
        };
        self.ask_confirm(
            format!("drop {}? this cannot be undone", row.reference),
            vec!["stash".into(), "drop".into(), row.reference],
        );
    }

    /// `c` in the Commits panel: remember the commit so `v` can replay it,
    /// the same two-step lazygit uses.
    fn copy_selected_commit(&mut self) {
        let row = if self.git_changes.panel == Panel::Reflog {
            row_of(&self.git_changes, Panel::Reflog).map(|row| CommitRow {
                hash: row.key.clone(),
                short: row.text.split_whitespace().next().unwrap_or("").to_string(),
                subject: row.detail.clone(),
                ..CommitRow::default()
            })
        } else {
            self.git_changes
                .commit_rows
                .get(self.git_changes.cursor(Panel::Commits).selected)
                .cloned()
        };
        let Some(row) = row else {
            return;
        };
        let onto = self
            .git_changes
            .branch
            .head
            .clone()
            .unwrap_or_else(|| "HEAD".into());
        self.status = format!(
            "copied {} · v cherry-picks it onto {onto} · V aborts a conflicted pick",
            row.short
        );
        self.git_changes.cherry_pick = Some(row);
    }

    /// `v`: replay the copied commit onto the checked-out branch.
    fn paste_cherry_pick(&mut self) {
        if self.git_changes.op.is_some() {
            self.status = "git is still running".into();
            return;
        }
        let Some(row) = self.git_changes.cherry_pick.clone() else {
            self.status = "nothing copied: press c on a commit first".into();
            return;
        };
        let Some(cwd) = self.git_changes.cwd.clone() else {
            return;
        };
        self.run_git_changes_op(cwd, vec!["cherry-pick".into(), row.hash]);
    }

    fn push_current_branch(&mut self) {
        let Some(head) = self.git_changes.branch.head.clone() else {
            self.status = "detached HEAD: nothing to push".into();
            return;
        };
        // Pushing publishes commits, so it is asked about like a discard. The
        // lease-checked form rides along: if git rejects the push because the
        // remote moved on, the answer is offered instead of making the user
        // guess the flag.
        let (summary, args, retry) = if self.git_changes.branch.upstream.is_some() {
            (
                format!("push {head} to its upstream?"),
                vec!["push".into()],
                vec!["push".into(), "--force-with-lease".into()],
            )
        } else {
            (
                format!("push {head} to origin and track it?"),
                vec!["push".into(), "-u".into(), "origin".into(), head.clone()],
                vec![
                    "push".into(),
                    "--force-with-lease".into(),
                    "-u".into(),
                    "origin".into(),
                    head,
                ],
            )
        };
        self.git_changes.force_push_retry = Some(retry);
        self.ask_confirm(summary, args);
    }

    fn ask_confirm(&mut self, summary: String, args: Vec<String>) {
        self.status = format!("{summary} · Enter confirms · Esc cancels");
        self.git_changes.confirm = Some(GitChangesConfirm {
            summary,
            args,
            then: Vec::new(),
        });
    }

    /// `z`: put HEAD back where it sat before the last write that moved it.
    /// Nothing is lost: the commit left behind stays reachable through the
    /// reflog, and `Ctrl-z` walks forward again.
    /// True when the worktree has anything uncommitted, untracked files
    /// included: `reset --hard` would take it along.
    fn has_uncommitted_changes(&self) -> bool {
        let Some(cwd) = self.git_changes.cwd.as_ref() else {
            return false;
        };
        git_capture(cwd, &["status", "--porcelain"]).is_some_and(|text| !text.trim().is_empty())
    }

    fn undo_git_change(&mut self) {
        if self.git_changes.op.is_some() {
            self.status = "git is still running: wait for it, then undo".into();
            return;
        }
        let Some(cwd) = self.git_changes.cwd.clone() else {
            return;
        };
        // A write that did not move HEAD (`git add`, a fetch) still recorded a
        // point. Resetting to the commit already checked out would wipe the
        // index instead of undoing anything, so skip those.
        let current = git_capture(&cwd, &["rev-parse", "HEAD"])
            .map(|head| head.trim().to_string())
            .unwrap_or_default();
        let previous = loop {
            match self.git_changes.undo.pop() {
                Some(point) if point != current => break point,
                Some(_) => continue,
                None => {
                    self.status = "nothing to undo".into();
                    return;
                }
            }
        };
        // `reset --hard` would take uncommitted work with it, and that work is
        // not on the undo stack. Refusing beats destroying it.
        if self.has_uncommitted_changes() {
            self.git_changes.undo.push(previous);
            self.status =
                "undo would discard uncommitted changes: commit or stash them first".into();
            return;
        }
        self.git_changes.redo.push(current);
        self.git_changes.restoring = true;
        self.status = format!("undo · back to {}", &previous[..previous.len().min(7)]);
        self.run_git_changes_op(cwd, vec!["reset".into(), "--hard".into(), previous]);
        self.git_changes.restoring = false;
    }

    /// `Ctrl-z`: replay the write the last `z` stepped out of.
    fn redo_git_change(&mut self) {
        if self.git_changes.op.is_some() {
            self.status = "git is still running: wait for it, then redo".into();
            return;
        }
        let Some(cwd) = self.git_changes.cwd.clone() else {
            return;
        };
        let current = git_capture(&cwd, &["rev-parse", "HEAD"])
            .map(|head| head.trim().to_string())
            .unwrap_or_default();
        let next = loop {
            match self.git_changes.redo.pop() {
                Some(point) if point != current => break point,
                Some(_) => continue,
                None => {
                    self.status = "nothing to redo".into();
                    return;
                }
            }
        };
        if self.has_uncommitted_changes() {
            self.git_changes.redo.push(next);
            self.status =
                "redo would discard uncommitted changes: commit or stash them first".into();
            return;
        }
        self.git_changes.undo.push(current);
        self.git_changes.restoring = true;
        self.status = format!("redo · back to {}", &next[..next.len().min(7)]);
        self.run_git_changes_op(cwd, vec!["reset".into(), "--hard".into(), next]);
        self.git_changes.restoring = false;
    }

    /// Open one of lazygit's menus: `j`/`k` move, `Enter` or the item's own key
    /// picks, `Esc` closes. Every label carries the command it runs, so the
    /// menu also says what is about to happen.
    fn open_git_changes_menu(
        &mut self,
        title: String,
        items: Vec<(char, String, GitChangesMenuAction)>,
    ) {
        // The tuple form is the common case: no entry of it is disabled.
        let items = items
            .into_iter()
            .map(|(key, label, action)| GitChangesMenuItem {
                key,
                label,
                action,
                disabled: None,
            })
            .collect();
        self.open_git_changes_menu_with(title, items);
    }

    /// Same as [`App::open_git_changes_menu`] for a menu that greys entries out.
    fn open_git_changes_menu_with(&mut self, title: String, items: Vec<GitChangesMenuItem>) {
        self.git_changes.menu = Some(GitChangesMenu {
            title,
            items,
            selected: 0,
            offset: 0,
        });
        self.status = "j/k move · Enter picks · Esc closes".into();
    }

    /// Keys for the open menu. True when the menu owned the key, so nothing
    /// falls through to the row behind the popup.
    fn handle_git_changes_menu_key(&mut self, key: KeyEvent) -> bool {
        if self.git_changes.menu.is_none() {
            return false;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let Some(menu) = self.git_changes.menu.as_mut() else {
            return true;
        };
        let last = menu.items.len().saturating_sub(1);
        let mut pick = None;
        let mut close = false;
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => close = true,
            KeyCode::Char('j') | KeyCode::Down if !ctrl => {
                menu.selected = (menu.selected + 1).min(last)
            }
            KeyCode::Char('k') | KeyCode::Up if !ctrl => {
                menu.selected = menu.selected.saturating_sub(1)
            }
            KeyCode::Enter => pick = Some(menu.selected),
            KeyCode::Char(character) if !ctrl => {
                if let Some(index) = menu.items.iter().position(|item| item.key == character) {
                    pick = Some(index);
                }
            }
            _ => {}
        }
        if let Some(index) = pick {
            // A greyed entry reports why it cannot run and leaves the menu up,
            // the way lazygit toasts the disabled reason.
            if let Some(reason) = self
                .git_changes
                .menu
                .as_ref()
                .and_then(|menu| menu.items.get(index))
                .and_then(|item| item.disabled.clone())
            {
                self.status = reason;
                return true;
            }
            let Some(mut menu) = self.git_changes.menu.take() else {
                return true;
            };
            if index < menu.items.len() {
                let item = menu.items.swap_remove(index);
                self.run_git_changes_menu_action(item.action);
            }
        } else if close {
            self.git_changes.menu = None;
        }
        true
    }

    fn run_git_changes_menu_action(&mut self, action: GitChangesMenuAction) {
        match action {
            GitChangesMenuAction::Run {
                summary,
                args,
                then,
            } => {
                let Some(cwd) = self.git_changes.cwd.clone() else {
                    self.status = "no repository: nothing ran".into();
                    return;
                };
                self.git_changes.queued_ops = then;
                match summary {
                    Some(summary) => self.ask_confirm(summary, args),
                    None => self.run_git_changes_op(cwd, args),
                }
            }
            GitChangesMenuAction::DiscardSelection { unstaged_only } => {
                self.discard_selection(unstaged_only)
            }
            GitChangesMenuAction::FixupMessage { keep } => self.set_fixup_message(keep),
            GitChangesMenuAction::Input(kind) => self.start_dialog(kind),
            GitChangesMenuAction::Stash(kind) => self.start_stash_input(kind),
            GitChangesMenuAction::MergeConflict(resolution) => {
                self.resolve_selected_conflict(resolution)
            }
        }
    }

    /// Open the dialog `kind` collects a name or a message for, pre-filled with
    /// what Enter alone can accept.
    fn start_dialog(&mut self, kind: GitChangesInputKind) {
        if self.git_changes.op.is_some() {
            self.status = "git is still running".into();
            return;
        }
        let mut input = CmdLine::new('>');
        let hint = match kind {
            GitChangesInputKind::SetUpstream => {
                let branch = self
                    .selected_branch()
                    .map(|row| row.name)
                    .unwrap_or_default();
                input.insert_str(&format!("origin/{branch}"));
                format!("upstream for {branch} · Enter sets it · Esc cancels")
            }
            GitChangesInputKind::PushTag => {
                input.insert_str("origin");
                "remote to push the tag to · Enter pushes · Esc cancels".to_string()
            }
            GitChangesInputKind::CheckoutByName => {
                let name = self
                    .selected_branch()
                    .map(|row| row.name)
                    .unwrap_or_default();
                input.insert_str(&name);
                "checkout by name · Enter switches · Esc cancels".to_string()
            }
            _ => String::new(),
        };
        self.git_changes.input = Some(GitChangesInput::new(kind, input));
        if !hint.is_empty() {
            self.status = hint;
        }
    }

    fn selected_branch(&self) -> Option<BranchRow> {
        self.git_changes
            .branch_rows
            .get(self.git_changes.cursor(Panel::Branches).selected)
            .cloned()
    }

    fn selected_commit(&self) -> Option<CommitRow> {
        self.git_changes
            .commit_rows
            .get(self.git_changes.cursor(Panel::Commits).selected)
            .cloned()
    }

    /// `S`: fold the selected commit and every commit above it into one. The
    /// soft reset keeps their combined tree in the index, so one commit files
    /// it under the selected commit's message.
    fn squash_above_selected(&mut self) {
        if self.git_changes.op.is_some() {
            self.status = "git is still running".into();
            return;
        }
        let Some(row) = self.selected_commit() else {
            self.status = "pick the oldest commit to squash".into();
            return;
        };
        let Some(cwd) = self.git_changes.cwd.clone() else {
            return;
        };
        let Some(parent) = git_capture(&cwd, &["rev-parse", "--verify", &format!("{}^", row.hash)])
            .map(|hash| hash.trim().to_string())
        else {
            self.status = format!("{} is the first commit: nothing below it", row.short);
            return;
        };
        // Nothing above HEAD: a soft reset would empty the commit and the
        // follow-up would put it straight back, rewriting the hash for nothing.
        if git_capture(&cwd, &["rev-parse", "HEAD"]).is_some_and(|head| head.trim() == row.hash) {
            self.status = format!("{} is the top commit: nothing above it", row.short);
            return;
        }
        // The follow-up rides in `then`: answering the prompt installs it as
        // `queued_ops`, so the commit runs only once the reset succeeded.
        self.git_changes.confirm = Some(GitChangesConfirm {
            summary: format!("squash {} and every commit above it into one?", row.short),
            args: vec!["reset".into(), "--soft".into(), parent],
            then: vec![vec!["commit".into(), "-C".into(), row.hash]],
        });
        self.status = "squash above · Enter confirms · Esc cancels".into();
    }

    /// `F`: park the staged changes in a fixup commit for the selected one.
    fn create_fixup_commit(&mut self) {
        if self.git_changes.op.is_some() {
            self.status = "git is still running".into();
            return;
        }
        if !self
            .git_changes
            .changes
            .iter()
            .any(|change| change.stage == Stage::Staged)
        {
            self.status = "nothing staged: stage the fix first".into();
            return;
        }
        let Some(row) = self.selected_commit() else {
            self.status = "pick the commit this fixes".into();
            return;
        };
        let Some(cwd) = self.git_changes.cwd.clone() else {
            return;
        };
        self.run_git_changes_op(cwd, vec!["commit".into(), format!("--fixup={}", row.hash)]);
    }

    /// `N`: lift the selected commit and everything above it onto a new branch,
    /// rewinding the current one to where they started.
    fn move_commits_to_new_branch(&mut self) {
        let Some(row) = self.selected_commit() else {
            self.status = "pick the oldest commit to move".into();
            return;
        };
        let Some(cwd) = self.git_changes.cwd.clone() else {
            return;
        };
        let Some(parent) = git_capture(&cwd, &["rev-parse", "--verify", &format!("{}^", row.hash)])
            .map(|hash| hash.trim().to_string())
        else {
            self.status = "the first commit has nowhere to rewind to".into();
            return;
        };
        // The new branch is cut at HEAD, so the rewind point is all the dialog
        // has to remember.
        self.git_changes.pending_target = Some(parent);
        self.start_dialog(GitChangesInputKind::MoveToNewBranch);
    }

    /// `x`: lazygit's discard menu. Both entries act on the rows `v` selected;
    /// a merged row carries both halves, so the "unstaged only" entry drops the
    /// index half from its targets instead of refusing the row.
    fn discard_selection(&mut self, unstaged_only: bool) {
        self.discard_selected(unstaged_only);
    }

    /// `m` on a commit: lazygit's merge/rebase options. Mid-rebase this is the
    /// way out without leaving the TUI.
    fn rebase_options(&mut self) {
        let Some(cwd) = self.git_changes.cwd.clone() else {
            return;
        };
        if rebase_todo_path(&cwd).is_none() {
            self.status = "not mid-rebase: nothing to continue".into();
            return;
        }
        // A conflicted `pick` waits on the index; a stopped `edit` does not.
        let conflicts = !git_capture(&cwd, &["diff", "--name-only", "--diff-filter=U"])
            .unwrap_or_default()
            .trim()
            .is_empty();
        let run = |args: &[&str]| GitChangesMenuAction::Run {
            summary: None,
            args: args.iter().map(|arg| arg.to_string()).collect(),
            then: Vec::new(),
        };
        let mut items = vec![(
            'c',
            if conflicts {
                "continue · resolve the conflicts and stage them first".to_string()
            } else {
                "continue · replay the rest onto the stopped commit".to_string()
            },
            run(&["rebase", "--continue"]),
        )];
        items.push((
            's',
            "skip · drop this commit".to_string(),
            run(&["rebase", "--skip"]),
        ));
        items.push((
            'a',
            "abort · put the branch back".to_string(),
            GitChangesMenuAction::Run {
                summary: Some("abort the rebase? the branch goes back".into()),
                args: vec!["rebase".into(), "--abort".into()],
                then: Vec::new(),
            },
        ));
        self.open_git_changes_menu("rebase".into(), items);
    }

    /// `c` on a commit: pick whether the fixup keeps its message.
    fn fixup_message_choice(&mut self) {
        self.open_git_changes_menu(
            "fixup message".into(),
            vec![
                (
                    'f',
                    "discard the fixup's message".into(),
                    GitChangesMenuAction::FixupMessage { keep: false },
                ),
                (
                    'c',
                    "keep the fixup's message".into(),
                    GitChangesMenuAction::FixupMessage { keep: true },
                ),
            ],
        );
    }

    /// Relabel the fixup line in the running rebase's todo, so
    /// the commit either keeps its message (`fixup -C`) or drops it (`fixup`).
    fn set_fixup_message(&mut self, keep: bool) {
        let Some(row) = self.selected_commit() else {
            self.status = "pick a fixup commit".into();
            return;
        };
        let Some(cwd) = self.git_changes.cwd.clone() else {
            return;
        };
        let Some(todo) = rebase_todo_path(&cwd) else {
            self.status = "not mid-rebase: c only relabels a fixup commit".into();
            return;
        };
        let text = match std::fs::read_to_string(&todo) {
            Ok(text) => text,
            Err(err) => {
                self.status = format!("cannot read the rebase todo: {err}");
                return;
            }
        };
        let mut found = false;
        let mut rewritten = String::new();
        for line in text.lines() {
            let mut fields = line.split_whitespace();
            let action = fields.next().unwrap_or_default();
            let hash = fields.next().unwrap_or_default();
            if action == "fixup" && hash.starts_with(&row.short) {
                found = true;
                // `-C` keeps the fixup's message, `-c` opens it in the editor;
                // plain `fixup` drops it.
                rewritten.push_str(&format!(
                    "fixup {}{}\n",
                    if keep { "-C " } else { "" },
                    hash
                ));
            } else {
                rewritten.push_str(line);
                rewritten.push('\n');
            }
        }
        if !found {
            self.status = format!("{} is not a fixup line in this rebase", row.short);
            return;
        }
        match std::fs::write(&todo, rewritten) {
            Ok(()) => {
                self.status = format!(
                    "{} {} keep its message",
                    row.short,
                    if keep { "will" } else { "will not" }
                )
            }
            Err(err) => self.status = format!("cannot write the rebase todo: {err}"),
        }
    }

    /// `r` on a branch: replay the checked-out branch onto it.
    fn rebase_onto_selected_branch(&mut self) {
        let Some(row) = self.selected_branch() else {
            self.status = "pick a branch to rebase onto".into();
            return;
        };
        let current = self.git_changes.branch.head.clone().unwrap_or_default();
        if row.current || current == row.name {
            self.status = format!("already on {}", row.name);
            return;
        }
        self.ask_confirm(
            format!(
                "rebase {current} onto {}? its commits are rewritten",
                row.name
            ),
            vec!["rebase".into(), row.name],
        );
    }

    /// `F` on a branch: check it out even if local changes have to go.
    fn force_checkout_selected_branch(&mut self) {
        let Some(row) = self.selected_branch() else {
            self.status = "pick a branch to check out".into();
            return;
        };
        self.ask_confirm(
            format!("force checkout {}? local changes are thrown away", row.name),
            vec!["checkout".into(), "--force".into(), row.name],
        );
    }

    /// `f` on a branch: fetch, then update the branch to its upstream without a
    /// merge commit. A branch that is only ahead has nothing to fast-forward to.
    fn fast_forward_selected_branch(&mut self) {
        let Some(row) = self.selected_branch() else {
            self.status = "pick a branch to fast-forward".into();
            return;
        };
        let Some(upstream) = row.upstream.clone().filter(|up| !up.is_empty()) else {
            self.status = format!("{} has no upstream: set one with u", row.name);
            return;
        };
        if row.ahead > 0 && row.behind == 0 {
            self.status = format!(
                "{} is {} ahead of {upstream}: nothing to fast-forward",
                row.name, row.ahead
            );
            return;
        }
        let update = if row.current {
            vec!["merge".into(), "--ff-only".into(), upstream]
        } else {
            vec!["branch".into(), "-f".into(), row.name.clone(), upstream]
        };
        self.git_changes.queued_ops = vec![update];
        self.git_changes_remote_op(&["fetch", "--all", "--prune"]);
    }

    /// `u` on a branch: lazygit's upstream menu.
    fn upstream_menu(&mut self) {
        let Some(row) = self.selected_branch() else {
            self.status = "pick a branch to set an upstream for".into();
            return;
        };
        let mut items = vec![
            (
                's',
                format!("set the upstream of {}", row.name),
                GitChangesMenuAction::Input(GitChangesInputKind::SetUpstream),
            ),
            (
                'u',
                format!("unset the upstream of {}", row.name),
                GitChangesMenuAction::Run {
                    summary: None,
                    args: vec!["branch".into(), "--unset-upstream".into(), row.name.clone()],
                    then: Vec::new(),
                },
            ),
        ];
        if let Some(upstream) = row.upstream.clone().filter(|up| !up.is_empty()) {
            items.push((
                'r',
                format!("rebase {} onto {upstream}", row.name),
                GitChangesMenuAction::Run {
                    summary: Some(format!(
                        "rebase {} onto {upstream}? its commits are rewritten",
                        row.name
                    )),
                    args: vec!["rebase".into(), upstream],
                    then: Vec::new(),
                },
            ));
        }
        self.open_git_changes_menu(format!("upstream · {}", row.name), items);
    }

    /// `P` on a tag: ask for the remote, defaulting to origin.
    fn push_selected_tag(&mut self) {
        let Some(row) = row_of(&self.git_changes, Panel::Tags) else {
            self.status = "pick a tag to push".into();
            return;
        };
        self.git_changes.pending_target = Some(row.key.clone());
        self.start_dialog(GitChangesInputKind::PushTag);
    }

    /// `g` on a commit: lazygit's reset menu.
    fn reset_commit_menu(&mut self) {
        let Some(row) = self.selected_commit() else {
            self.status = "pick a commit to reset to".into();
            return;
        };
        let hash = row.hash.clone();
        let short = row.short.clone();
        let reset = |strength: &str, summary: Option<String>| GitChangesMenuAction::Run {
            summary,
            args: vec!["reset".into(), format!("--{strength}"), hash.clone()],
            then: Vec::new(),
        };
        self.open_git_changes_menu(
            format!("reset to {short}"),
            vec![
                (
                    'm',
                    format!("mixed reset · reset --mixed {short}"),
                    reset("mixed", None),
                ),
                (
                    's',
                    format!("soft reset · reset --soft {short}"),
                    reset("soft", None),
                ),
                (
                    'h',
                    format!("hard reset · reset --hard {short}"),
                    reset(
                        "hard",
                        Some(format!(
                            "hard reset to {short}? working tree changes are thrown away"
                        )),
                    ),
                ),
            ],
        );
    }

    /// `r`/`R` on a commit: rewrite its message. `r` edits the subject in the
    /// dialog, `R` hands the whole message to `$EDITOR`.
    fn reword_selected_commit(&mut self, editor: bool) {
        if self.git_changes.op.is_some() {
            self.status = "git is still running".into();
            return;
        }
        let Some(row) = self.selected_commit() else {
            self.status = "pick a commit to reword".into();
            return;
        };
        let Some(cwd) = self.git_changes.cwd.clone() else {
            return;
        };
        let message = git_capture(&cwd, &["log", "-1", "--format=%B", &row.hash])
            .unwrap_or_default()
            .trim_end()
            .to_string();
        if !editor {
            let mut input = CmdLine::new('>');
            input.insert_str(message.lines().next().unwrap_or_default());
            self.git_changes.reword_target = Some(row.hash.clone());
            self.git_changes.input = Some(GitChangesInput {
                body: None,
                focus: InputFocus::Summary,
                kind: GitChangesInputKind::Reword,
                input,
            });
            self.status = format!("new subject for {} · Enter rewrites it", row.short);
            return;
        }
        let path = std::env::temp_dir().join(format!(
            "eix-reword-{}-{}.txt",
            std::process::id(),
            row.short
        ));
        if let Err(err) = std::fs::write(&path, format!("{message}\n")) {
            self.status = format!("could not write the message file: {err}");
            return;
        }
        let outcome = super::run_editor(&path);
        self.force_clear = true;
        let edited = std::fs::read_to_string(&path).unwrap_or_default();
        let _ = std::fs::remove_file(&path);
        if let Err(err) = outcome {
            self.status = format!("editor: {err:#}");
            return;
        }
        let edited = edited
            .lines()
            .map(str::trim_end)
            .filter(|line| !line.starts_with('#'))
            .collect::<Vec<_>>()
            .join("\n")
            .trim()
            .to_string();
        if edited.is_empty() {
            self.status = "empty message: reword cancelled".into();
            return;
        }
        if edited == message.trim() {
            self.status = "message unchanged: nothing to reword".into();
            return;
        }
        self.apply_reword(&row.hash, edited);
    }

    /// Rewrite `hash` with `message`: the top commit is amended in place, a
    /// deeper one is rebuilt and the commits above are replayed onto it.
    fn apply_reword(&mut self, hash: &str, message: String) {
        let Some(cwd) = self.git_changes.cwd.clone() else {
            return;
        };
        let head = git_capture(&cwd, &["rev-parse", "HEAD"]).unwrap_or_default();
        if head.trim() == hash {
            self.run_git_changes_op(
                cwd,
                vec!["commit".into(), "--amend".into(), "-m".into(), message],
            );
            return;
        }
        let Some(new) = rewrite_commit_message(&cwd, hash, &message) else {
            self.status = "could not rewrite the commit message".into();
            return;
        };
        self.ask_confirm(
            "reword the commit? commits after it are rewritten".into(),
            vec!["rebase".into(), "--onto".into(), new, hash.to_string()],
        );
    }

    /// `e` on a commit: stop at it so it can be amended. The todo is rewritten
    /// in place instead of opened, so the rebase halts exactly on that commit.
    fn edit_selected_commit(&mut self) {
        if self.git_changes.op.is_some() {
            self.status = "git is still running".into();
            return;
        }
        let Some(row) = self.selected_commit() else {
            self.status = "pick a commit to edit".into();
            return;
        };
        let Some(cwd) = self.git_changes.cwd.clone() else {
            return;
        };
        let mut command = std::process::Command::new("git");
        command.current_dir(&cwd).args(["rebase", "--interactive"]);
        match git_capture(&cwd, &["rev-parse", "--verify", &format!("{}^", row.hash)]) {
            Some(base) => command.arg(base.trim()),
            None => command.arg("--root"),
        };
        command
            .env(
                "GIT_SEQUENCE_EDITOR",
                format!("sed -i -e 's/^pick {} /edit {} /'", row.short, row.short),
            )
            .env("GIT_EDITOR", "true")
            .stdin(std::process::Stdio::null());
        let outcome = command.output();
        self.force_clear = true;
        self.git_changes_scanned_at = None;
        self.status = match outcome {
            Ok(output) if output.status.success() => {
                format!("stopped at {}: amend it, then rebase --continue", row.short)
            }
            Ok(output) => format!("rebase: {}", String::from_utf8_lossy(&output.stderr).trim()),
            Err(err) => format!("rebase: {err}"),
        };
    }

    // The window resolves its own keys: dropping `tx` here records that no
    // leader chord is routed out of the panel from this dispatch.
    pub(super) fn handle_git_changes_key(&mut self, key: KeyEvent, tx: &UnboundedSender<Command>) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        // A destructive action asks first, and owns the keyboard while it does.
        if self.git_changes.confirm.is_some() {
            match key.code {
                // Enter confirms, the way lazygit's own prompts do; `y`/`n`
                // stay because the panel has always shown `y/n` in its line.
                KeyCode::Enter | KeyCode::Char('y') | KeyCode::Char('Y') => {
                    self.execute_git_changes_confirm(true)
                }
                KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                    self.execute_git_changes_confirm(false)
                }
                _ => {}
            }
            return;
        }
        // The commit/branch/stash editor is modal too.
        if self.git_changes.input.is_some() {
            self.handle_git_changes_input(key);
            return;
        }
        // An open menu owns the keys: its `i`, `r` or `Esc` never reach the row
        // behind the popup.
        if self.handle_git_changes_menu_key(key) {
            return;
        }
        // The rebase todo owns the keyboard while it is open.
        if self.git_changes.todo.is_some() {
            self.handle_todo_key(key);
            return;
        }
        // The filter is modal: every key edits it until Enter or Esc.
        if self.git_changes.filtering {
            match key.code {
                KeyCode::Enter => {
                    self.git_changes.filtering = false;
                }
                KeyCode::Esc => {
                    self.git_changes.filtering = false;
                    self.git_changes.query.clear();
                    self.rebuild_git_changes_rows();
                }
                KeyCode::Backspace => {
                    self.git_changes.query.pop();
                    self.rebuild_git_changes_rows();
                }
                KeyCode::Char(character) if !ctrl => {
                    self.git_changes.query.push(character);
                    self.rebuild_git_changes_rows();
                }
                _ => {}
            }
            return;
        }
        // The line cursor sits in front of the file list: `j`/`k` move its line.
        if self.git_changes.stage_view.is_some() && self.handle_stage_view_key(key) {
            return;
        }
        // `Ctrl-g` is the window's own toggle: the binding that opened it has to
        // close it too, or a full-frame window traps the chord that got you in.
        // The modal blocks above own their keys while they are open, so this
        // cannot steal a key from a confirm, an input or a rebase todo.
        if self.keybinds.normal_action(key) == Some(crate::tui::keys::KeyAction::GitChanges) {
            self.toggle_git_changes();
            return;
        }
        // No leader chords in here. The window is a place to work on git, not to
        // reach the rest of the TUI: `Esc`/`i`/`q` hand the frame back and the
        // leader starts working again from the prompt. That is what frees the
        // space bar for lazygit's stage key instead of a chord prefix.
        if self.pending_leader {
            self.pending_leader = false;
        }
        // `[keys] git_<panel>_<action>` moves a key: map it back onto the one
        // this dispatch table reads, so the table itself stays the single list
        // of what each key does.
        let key = match self.keybinds.git_remap(key, self.git_changes.panel.label()) {
            crate::tui::keys::GitKey::Act(default) => default,
            // The action moved to another key, so this one no longer runs it.
            crate::tui::keys::GitKey::Blocked => return,
        };
        // `1`–`5` focus a band, the way lazygit numbers its left column.
        if let KeyCode::Char(character @ '1'..='5') = key.code {
            let section = Section::ALL[(character as u8 - b'1') as usize];
            self.select_section(section);
            return;
        }
        match key.code {
            // `i` is the vim-style way back into the draft; Esc and `q` keep
            // working so a stray keystroke never traps the cursor in the panel.
            // `i` is lazygit's interactive rebase on a commit and the way back
            // into the draft everywhere else; `q` and `Esc` still close.
            KeyCode::Char('i') if !ctrl && self.git_changes.panel == Panel::Commits => {
                self.open_todo_rebase()
            }
            // lazygit's ignore-file: append the path to `.gitignore` instead of
            // leaving the window, which `i` still does in the other panels.
            KeyCode::Char('i') if !ctrl && self.git_changes.panel == Panel::Files => {
                let Some((path, _)) = self.selected_path() else {
                    self.status = "pick a file to ignore".into();
                    return;
                };
                let Some(cwd) = self.git_changes.cwd.clone() else {
                    return;
                };
                let ignore = cwd.join(".gitignore");
                let mut text = std::fs::read_to_string(&ignore).unwrap_or_default();
                if text.lines().any(|line| line.trim() == path) {
                    self.status = format!("{path} is already in .gitignore");
                    return;
                }
                if !text.is_empty() && !text.ends_with('\n') {
                    text.push('\n');
                }
                text.push_str(&path);
                text.push('\n');
                match std::fs::write(&ignore, text) {
                    Ok(()) => {
                        self.git_changes_scanned_at = None;
                        self.status = format!("ignored {path}");
                    }
                    Err(err) => self.status = format!("cannot write .gitignore: {err}"),
                }
            }
            KeyCode::Char('i') | KeyCode::Char('q') if !ctrl => self.close_git_window(),
            KeyCode::Esc => {
                // Esc drops an open range before it drops the window, the way
                // lazygit cancels a selection first.
                if self.git_changes.range_anchor.is_some() {
                    self.clear_range_select();
                    self.status = "range off".into();
                } else {
                    self.close_git_window();
                }
            }
            KeyCode::Char('j') | KeyCode::Down if !ctrl => self.move_panel(1),
            KeyCode::Char('k') | KeyCode::Up if !ctrl => self.move_panel(-1),
            KeyCode::Char('f') if ctrl => self.page_panel(1),
            KeyCode::Char('b') if ctrl => self.page_panel(-1),
            KeyCode::PageDown => self.page_panel(1),
            KeyCode::PageUp => self.page_panel(-1),
            // Half a screen up/down, lazygit's scroll unit. `Ctrl-d` is the
            // global quit key here, so the pair sits on the neighbouring keys.
            KeyCode::Char('e') if ctrl => self.half_page_panel(1),
            KeyCode::Char('y') if ctrl => self.half_page_panel(-1),
            // lazygit's paging and first/last keys. `g`/`G` belong to lazygit's
            // commit actions, so the jumps only live on `<`/`>` and Home/End.
            KeyCode::Char(',') if !ctrl => self.page_panel(-1),
            KeyCode::Char('.') if !ctrl => self.page_panel(1),
            KeyCode::Char('<') | KeyCode::Home if !ctrl => self.jump_panel(false),
            KeyCode::Char('>') | KeyCode::End => self.jump_panel(true),
            KeyCode::Char(']') if !ctrl => {
                let panel = self.git_changes.panel.next(1);
                self.select_panel(panel);
            }
            KeyCode::Char('[') if !ctrl => {
                let panel = self.git_changes.panel.next(-1);
                self.select_panel(panel);
            }
            // `h`/`l` walk the bands themselves, wrapping around, so the
            // cursor can leave a band without going back to its tabs.
            KeyCode::Char('h') if !ctrl => self.step_section(-1),
            KeyCode::Char('l') if !ctrl => self.step_section(1),
            // lazygit scrolls a focused diff sideways when lines are wrapped
            // off; `H`/`L` are the columns the panes cannot show.
            KeyCode::Char('H') if !ctrl => self.hscroll_preview(-4),
            KeyCode::Char('L') if !ctrl => self.hscroll_preview(4),
            // lazygit's `W`: one column of diff, or old and new side by side.
            KeyCode::Char('W') if !ctrl => {
                self.git_changes.split_diff = !self.git_changes.split_diff;
                self.status = if self.git_changes.split_diff {
                    "split diff · W goes back to one column".into()
                } else {
                    "unified diff · W splits the columns".into()
                };
            }
            KeyCode::Char('/') if !ctrl && self.git_changes.panel == Panel::Files => {
                self.git_changes.filtering = true;
                self.git_changes.query.clear();
                self.rebuild_git_changes_rows();
            }
            // `?` lists the keys of the focused panel plus the shared ones, in
            // the same scrollable overlay as a diff, so it can be read without
            // leaving the panel.
            KeyCode::Char('?') => self.open_git_changes_help(tx),
            // The line cursor owns the keys while it is open: `j`/`k` move the
            // line, not the file list behind it.
            // `Enter` on a file hands the panes a line cursor over its diff;
            // anywhere else it opens the full text (a branch is checked out).
            KeyCode::Enter => match self.git_changes.panel {
                Panel::Branches => self.checkout_selected_branch(),
                Panel::Worktrees => self.switch_to_selected_worktree(tx),
                Panel::Files => {
                    if !self.enter_stage_view() {
                        self.open_git_changes_diff();
                    }
                }
                _ => self.open_git_changes_diff(),
            },
            // `Tab` folds; `Space` is the stage key here, the way lazygit uses
            // it, so folding needs a key of its own.
            KeyCode::Tab => {
                if self.git_changes.panel == Panel::Files {
                    self.toggle_git_changes_fold();
                }
            }
            // lazygit's worktree `o` opens the checkout in the editor rather than
            // showing the row's text: the row already says what it is.
            KeyCode::Char('o') if !ctrl && self.git_changes.panel == Panel::Worktrees => {
                self.open_selected_worktree()
            }
            KeyCode::Char('o') if !ctrl => self.open_git_changes_diff(),
            // lazygit's `Select` key, now that `Space` is not a chord prefix
            // here: stage a change, check out a branch/commit/tag, or apply a
            // stash, depending on the focused panel.
            KeyCode::Char(' ') if !ctrl => match self.git_changes.panel {
                Panel::Files => self.stage_selected(),
                Panel::Worktrees => self.switch_to_selected_worktree(tx),
                Panel::Branches => self.checkout_selected_branch(),
                Panel::RemoteBranches => self.checkout_selected_remote_branch(),
                Panel::Commits => self.checkout_selected_commit(),
                Panel::Tags => self.checkout_selected_tag(),
                Panel::Stash => self.apply_selected_stash(),
                _ => {}
            },
            // lazygit's working-tree keys: `s` stashes everything, `a` toggles
            // every change into the index, `A` amends the last commit and `C`
            // opens the commit editor. Staging is `Space`, as in lazygit.
            KeyCode::Char('s') if !ctrl && self.git_changes.panel == Panel::Files => {
                self.start_stash_input(StashKind::All)
            }
            KeyCode::Char('a') if !ctrl && self.git_changes.panel == Panel::Files => {
                self.toggle_stage_all()
            }
            KeyCode::Char('A') if !ctrl && self.git_changes.panel == Panel::Files => {
                self.start_commit_input(true)
            }
            // lazygit's `w`: commit the index without running the hooks.
            KeyCode::Char('w') if !ctrl && self.git_changes.panel == Panel::Files => {
                self.git_changes.skip_hooks = true;
                self.start_commit_input(false);
            }
            KeyCode::Char('u') if !ctrl && self.git_changes.panel == Panel::Files => {
                self.unstage_selected()
            }
            // lazygit's `x` is `confirmDiscard`: it discards the selection
            // straight away, behind the confirmation dialog.
            KeyCode::Char('x') if !ctrl && self.git_changes.panel == Panel::Files => {
                self.discard_selected(false)
            }
            KeyCode::Char('d') if !ctrl => match self.git_changes.panel {
                // `d` opens the discard menu, which offers the two choices by
                // their lazygit keys: `x` everything, `u` only the worktree half.
                Panel::Files => self.open_git_changes_menu(
                    "discard changes".into(),
                    vec![
                        (
                            'x',
                            "discard every selected change".into(),
                            GitChangesMenuAction::DiscardSelection {
                                unstaged_only: false,
                            },
                        ),
                        (
                            'u',
                            "discard only the unstaged half".into(),
                            GitChangesMenuAction::DiscardSelection {
                                unstaged_only: true,
                            },
                        ),
                    ],
                ),
                Panel::Branches => self.delete_selected_branch(),
                Panel::Worktrees => self.delete_selected_worktree(),
                Panel::Stash => self.drop_selected_stash(),
                Panel::Tags => self.delete_selected_tag(),
                Panel::Commits => self.drop_selected_commit(),
                _ => {}
            },
            KeyCode::Char('c') if !ctrl => match self.git_changes.panel {
                Panel::Files => self.start_commit_input(false),
                // lazygit checks a branch out by name with `c`; the commit
                // list uses `c` for the fixup-message menu.
                Panel::Branches => self.start_dialog(GitChangesInputKind::CheckoutByName),
                Panel::Commits => self.fixup_message_choice(),
                // lazygit copies a ref name with `c`; the commit copy sits on
                // `C` there, and `c` on a commit is only a mid-rebase key.
                Panel::RemoteBranches | Panel::Tags => self.copy_selected_name(),
                _ => {}
            },
            // lazygit's pair: `C` copies the commit, `V` pastes it.
            KeyCode::Char('C')
                if !ctrl
                    && matches!(
                        self.git_changes.panel,
                        Panel::Files | Panel::Commits | Panel::Reflog
                    ) =>
            {
                if self.git_changes.panel == Panel::Files {
                    // `C` is commit-with-editor in the working tree; the dialog
                    // stands in for the editor here.
                    self.start_commit_input(false);
                } else {
                    self.copy_selected_commit();
                }
            }
            KeyCode::Char('V') if !ctrl => match self.git_changes.panel {
                Panel::Commits | Panel::Reflog => self.paste_cherry_pick(),
                // Nowhere else is there a pick to paste: abort a conflicted one.
                _ => self.git_changes_remote_op(&["cherry-pick", "--abort"]),
            },
            // `v` stays lazygit's range select in the working tree.
            KeyCode::Char('v') if !ctrl && self.git_changes.panel == Panel::Files => {
                self.toggle_range_select()
            }
            KeyCode::Char('n') if !ctrl && self.git_changes.panel == Panel::Branches => {
                self.start_branch_input()
            }
            // Worktrees: `n` adds one, `d` removes it.
            KeyCode::Char('n') if !ctrl && self.git_changes.panel == Panel::Worktrees => {
                self.start_worktree_input()
            }
            // `N` starts a second session in that checkout; `Space`/`Enter`
            // move this one, which is not what a parallel task wants.
            KeyCode::Char('N') if !ctrl && self.git_changes.panel == Panel::Worktrees => {
                self.worktree_in_new_session(tx)
            }
            // `m` merges the branch under the cursor into the checked-out one.
            KeyCode::Char('M') if !ctrl && self.git_changes.panel == Panel::Branches => {
                self.merge_selected_branch()
            }
            // lazygit's `M` in the working tree settles a conflicted file.
            KeyCode::Char('M') if !ctrl && self.git_changes.panel == Panel::Files => {
                self.conflict_menu()
            }
            KeyCode::Char('R') if !ctrl && self.git_changes.panel == Panel::Branches => {
                self.start_rename_branch()
            }
            // `T` tags the branch or commit under the cursor, the way lazygit
            // hangs a tag off the row instead of asking for a target first.
            KeyCode::Char('T')
                if !ctrl
                    && matches!(
                        self.git_changes.panel,
                        Panel::Branches | Panel::Commits | Panel::Reflog
                    ) =>
            {
                self.start_tag_input()
            }
            // `t` on a commit undoes it with a new commit instead of rewriting
            // history, so nothing already pushed has to be forced.
            KeyCode::Char('t') if !ctrl && self.git_changes.panel == Panel::Commits => {
                self.revert_selected_commit()
            }
            // lazygit's commit-history writes: `s`/`f` fold a commit into the
            // one below it, `d` drops it, `p` cherry-picks it, `A` amends.
            // `r`/`R` rewrite its message, `g` resets to it, `e` stops on it.
            KeyCode::Char('r') if !ctrl && self.git_changes.panel == Panel::Commits => {
                self.reword_selected_commit(false)
            }
            KeyCode::Char('R') if !ctrl && self.git_changes.panel == Panel::Commits => {
                self.reword_selected_commit(true)
            }
            KeyCode::Char('g') if !ctrl && self.git_changes.panel == Panel::Commits => {
                self.reset_commit_menu()
            }
            KeyCode::Char('e') if !ctrl && self.git_changes.panel == Panel::Commits => {
                self.edit_selected_commit()
            }
            // `m` on a commit: continue / skip / abort the rebase that `i` or
            // `e` left running, without leaving the window.
            KeyCode::Char('m') if !ctrl && self.git_changes.panel == Panel::Commits => {
                self.rebase_options()
            }
            KeyCode::Char('s') if !ctrl && self.git_changes.panel == Panel::Commits => {
                self.squash_selected_commit(false)
            }
            // `S` folds everything above the row into one commit, `F` parks the
            // staged fix in a fixup commit for it, `N` lifts the row and
            // everything above onto a new branch.
            KeyCode::Char('S') if !ctrl && self.git_changes.panel == Panel::Commits => {
                self.squash_above_selected()
            }
            KeyCode::Char('F') if !ctrl && self.git_changes.panel == Panel::Commits => {
                self.create_fixup_commit()
            }
            KeyCode::Char('N') if !ctrl && self.git_changes.panel == Panel::Branches => {
                self.move_commits_to_new_branch()
            }
            KeyCode::Char('f') if !ctrl && self.git_changes.panel == Panel::Commits => {
                self.squash_selected_commit(true)
            }
            KeyCode::Char('p') if !ctrl && self.git_changes.panel == Panel::Commits => {
                self.pick_selected_commit()
            }
            KeyCode::Char('A') if !ctrl && self.git_changes.panel == Panel::Commits => {
                self.amend_selected_commit()
            }
            // `-`/`=` collapse and expand the working tree, lazygit's pair for
            // long change lists; on a branch `-` goes back to the previous one.
            KeyCode::Char('-') if !ctrl && self.git_changes.panel == Panel::Files => {
                self.collapse_all_folds()
            }
            KeyCode::Char('=') if !ctrl && self.git_changes.panel == Panel::Files => {
                self.expand_all_folds()
            }
            KeyCode::Char('-') if !ctrl && self.git_changes.panel == Panel::Branches => {
                self.checkout_previous_branch()
            }
            KeyCode::Char('D') if !ctrl && self.git_changes.panel == Panel::Files => {
                self.reset_menu()
            }
            // lazygit's `` ` ``: one flat list of paths instead of a tree.
            KeyCode::Char('`') if !ctrl && self.git_changes.panel == Panel::Files => {
                self.git_changes.flat_list = !self.git_changes.flat_list;
                self.rebuild_git_changes_rows();
                self.status = if self.git_changes.flat_list {
                    "flat list · ` goes back to the tree".into()
                } else {
                    "tree · ` lists the paths flat".into()
                };
            }
            // lazygit's stash options sit on `S` in the working tree.
            KeyCode::Char('S') if !ctrl && self.git_changes.panel == Panel::Files => {
                self.stash_menu()
            }
            // `p` prunes forgotten worktree entries; everywhere else it pulls
            // (and on a commit it picks).
            KeyCode::Char('p') if !ctrl && self.git_changes.panel == Panel::Worktrees => {
                self.prune_worktrees()
            }
            // `p` pulls outside the commit list; there it picks a commit.
            KeyCode::Char('p') if !ctrl && self.git_changes.panel != Panel::Commits => {
                self.git_changes_remote_op(&["pull", "--ff-only"])
            }
            // `y` copies the path (lazygit's copy-file-info) and `f` fetches,
            // the two working-tree keys the window was still missing.
            KeyCode::Char('y') if !ctrl && self.git_changes.panel == Panel::Files => {
                self.copy_selected_path()
            }
            // `y` on a worktree copies its path: the checkout is what the key
            // is asked for there, not a file inside it.
            KeyCode::Char('y') if !ctrl && self.git_changes.panel == Panel::Worktrees => {
                match row_of(&self.git_changes, Panel::Worktrees) {
                    Some(row) => {
                        crate::tui::copy_to_clipboard(&row.key);
                        self.status = format!("copied {}", row.key);
                    }
                    None => self.status = "pick a worktree to copy".into(),
                }
            }
            // `e` hands the file to `$EDITOR`, lazygit's edit key.
            KeyCode::Char('e') if !ctrl && self.git_changes.panel == Panel::Files => {
                self.edit_selected_path()
            }
            KeyCode::Char('f') if !ctrl && self.git_changes.panel == Panel::Files => {
                self.git_changes_remote_op(&["fetch", "--all", "--prune"])
            }
            // lazygit refreshes on `R`, except in the panels where it has an
            // action of its own (rename a branch, reword a commit).
            KeyCode::Char('R') if !ctrl && self.git_changes.panel != Panel::Branches => {
                self.git_changes_scanned_at = None;
                self.status = "refreshing…".into();
            }
            KeyCode::Char('r') if !ctrl && self.git_changes.panel == Panel::Files => {
                self.git_changes_scanned_at = None;
                self.status = "refreshing…".into();
            }
            KeyCode::Char('r') if !ctrl && self.git_changes.panel == Panel::Branches => {
                self.rebase_onto_selected_branch()
            }
            // `f` fast-forwards a branch to its upstream, so the fetch moves to
            // `F` there; everywhere else `F` stays the fetch key.
            KeyCode::Char('f') if !ctrl && self.git_changes.panel == Panel::Branches => {
                self.fast_forward_selected_branch()
            }
            KeyCode::Char('u') if !ctrl && self.git_changes.panel == Panel::Branches => {
                self.upstream_menu()
            }
            KeyCode::Char('F') if !ctrl && self.git_changes.panel == Panel::Branches => {
                self.force_checkout_selected_branch()
            }
            KeyCode::Char('F') => self.git_changes_remote_op(&["fetch", "--all", "--prune"]),
            // `P` pushes the tag under the cursor; outside the tag list it
            // pushes the checked-out branch.
            KeyCode::Char('P') if !ctrl && self.git_changes.panel == Panel::Tags => {
                self.push_selected_tag()
            }
            KeyCode::Char('P') => self.push_current_branch(),
            // lazygit pops a stash with `g`.
            KeyCode::Char('g') if !ctrl && self.git_changes.panel == Panel::Stash => {
                if let Some(row) = self
                    .git_changes
                    .stash_rows
                    .get(self.git_changes.flat[Panel::Stash.index()].selected)
                {
                    let reference = row.reference.clone();
                    self.git_changes_remote_op(&["stash", "pop", &reference]);
                }
            }
            // lazygit's undo pair: `z` steps HEAD back to where the last write
            // found it, `Ctrl-z` replays that write.
            // lazygit's `+`: the window gives half the body back to the panes.
            KeyCode::Char('+') if !ctrl => {
                self.git_changes.half = !self.git_changes.half;
                self.status = if self.git_changes.half {
                    "half screen · + goes back to the whole frame".into()
                } else {
                    "whole frame · + splits it with the panes".into()
                };
            }
            KeyCode::Char('z') if ctrl => self.redo_git_change(),
            KeyCode::Char('z') if !ctrl => self.undo_git_change(),
            _ => {}
        }
    }

    /// Return true when the mouse event landed in the window and was handled.
    pub(super) fn git_changes_mouse(&mut self, mouse: MouseEvent) -> bool {
        let area = self.git_changes.area;
        if area.width == 0 || area.height == 0 {
            return false;
        }
        let inside = mouse.column >= area.x
            && mouse.column < area.x + area.width
            && mouse.row >= area.y
            && mouse.row < area.y + area.height;
        if !inside {
            return false;
        }
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                // A band tab is hit before the row beneath it: the tab row is
                // not a row of the panel, and clicking `2 branches` switches the
                // band the way `Tab` and the `2` key do.
                let tab = self
                    .git_changes
                    .tabs
                    .iter()
                    .find(|tab| {
                        mouse.column >= tab.rect.x
                            && mouse.column < tab.rect.x + tab.rect.width
                            && mouse.row == tab.rect.y
                    })
                    .copied();
                let hit = self
                    .git_changes
                    .rows
                    .iter()
                    .find(|hit| {
                        mouse.column >= hit.rect.x
                            && mouse.column < hit.rect.x + hit.rect.width
                            && mouse.row == hit.rect.y
                    })
                    .copied();
                self.focus_git_changes();
                if let Some(tab) = tab {
                    self.select_panel(tab.panel);
                    return true;
                }
                if let Some(hit) = hit {
                    self.git_changes.panel = hit.panel;
                    self.git_changes.band[hit.panel.section().index()] = hit.panel;
                    if hit.panel == Panel::Files {
                        self.git_changes.selected = hit.index;
                        // A click moves the cursor just like `j`/`k`, so the
                        // diff follows on the same debounce instead of being
                        // thrown away and rebuilt inside the click handler.
                        self.git_changes.preview_due = None;
                        // A click on a header or a directory folds it, matching
                        // what `Tab` does on the same row.
                        let foldable = matches!(
                            self.git_changes.entries.get(hit.index),
                            Some(ChangeRow::Dir { .. })
                        );
                        if foldable {
                            self.toggle_git_changes_fold();
                        }
                    } else {
                        self.git_changes.cursor_mut(hit.panel).selected = hit.index;
                        self.git_changes.preview_due = None;
                    }
                }
                true
            }
            MouseEventKind::ScrollUp => {
                self.move_panel(-1);
                true
            }
            MouseEventKind::ScrollDown => {
                self.move_panel(1);
                true
            }
            // Drags and releases stay with the pane handling so a selection can
            // cross the panel.
            _ => false,
        }
    }

    pub(super) fn draw_git_changes(&mut self, frame: &mut Frame, area: Rect) {
        let theme = self.theme;
        self.git_changes.area = area;
        self.git_changes.rows.clear();
        self.git_changes.tabs.clear();
        if area.width == 0 || area.height == 0 {
            return;
        }
        let focused = self.focus == Focus::GitChanges;
        // The focused window borrows the panes' dashed focus ring: a weight and
        // rhythm change reads at a glance, where two border tones often do not.
        let (border, border_set) = if focused {
            (composer_focus(theme), Some(glyphs::focus_border_set()))
        } else {
            (composer_inactive_border(theme), None)
        };
        // The title carries only what the bands cannot say themselves: a
        // truncation mark and the live filter. The line counts used to sit here
        // too, but the file rows already carry their own +/- and the corner is
        // quieter without the grand total.
        let truncated = if self.git_changes.truncated {
            " ·"
        } else {
            ""
        };
        // A committed filter outlives the `/` editor, so the title keeps saying
        // it is on; otherwise a narrowed tree looks like the whole repository.
        let filter = if self.git_changes.query.is_empty() {
            String::new()
        } else {
            format!(" /{}", self.git_changes.query)
        };
        let mut block = Block::default()
            .borders(Borders::ALL)
            .border_set(glyphs::border_set())
            .border_style(Style::default().fg(border))
            .title(Span::styled(
                format!("{truncated}{filter} "),
                Style::default().fg(if focused {
                    composer_focus(theme)
                } else {
                    composer_muted(theme)
                }),
            ));
        if let Some(border_set) = border_set {
            block = block.border_set(border_set);
        }
        if let Some(background) = theme.background {
            block = block.style(Style::default().bg(background));
        }
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if inner.width == 0 || inner.height == 0 {
            return;
        }

        let width = inner.width as usize;
        let mut lines: Vec<Line> = Vec::with_capacity(inner.height as usize);
        // Every interaction is a dialog over the window (see
        // `draw_git_changes_confirm_popup`, `draw_git_changes_filter_popup` and
        // `draw_git_changes_input_popup`), so the bands keep their full height
        // no matter what is being answered or typed.
        let available = inner.height as usize;
        // Each band draws its own box, borders included, so the heights are the
        // boxes' full heights and the bands simply stack.
        let stash_focused =
            self.focus == Focus::GitChanges && self.git_changes.panel == Panel::Stash;
        let heights = band_heights(available, stash_focused);
        self.git_changes.section_areas = [Rect::new(0, 0, 0, 0); 5];
        let mut y = inner.y;
        for section in Section::ALL {
            let height = heights[section.index()];
            if height < 2 {
                continue;
            }
            let band = Rect::new(inner.x, y, inner.width, height as u16);
            self.git_changes.section_areas[section.index()] = band;
            self.draw_band(&mut lines, section, band, width, theme);
            y += height as u16;
        }
        frame.render_widget(
            Paragraph::new(lines),
            Rect::new(inner.x, inner.y, inner.width, available as u16),
        );
    }

    /// One row of a band's panel, cursor row already highlighted. Only the rows
    /// a band can actually show are built: a repository with thousands of
    /// changed files no longer costs a styled `Line` per file per frame.
    fn panel_row_line(
        &self,
        panel: Panel,
        index: usize,
        range: Option<(usize, usize)>,
        selected: usize,
        width: usize,
        theme: Theme,
    ) -> Line<'static> {
        let mut line = match panel {
            Panel::Files => match &self.git_changes.entries[index] {
                ChangeRow::Dir {
                    path,
                    depth,
                    files,
                    added,
                    removed,
                    staged,
                } => {
                    let folded = self.git_changes.folded.contains(path);
                    let stats = DirStats {
                        files: *files,
                        added: *added,
                        removed: *removed,
                    };
                    dir_line(path, *depth, folded, *staged, stats, width, theme)
                }
                ChangeRow::File {
                    index,
                    depth,
                    staged,
                    ..
                } => file_line(
                    &self.git_changes.changes[*index],
                    *depth,
                    *staged,
                    self.git_changes.flat_list,
                    width,
                    theme,
                ),
            },
            Panel::Branches => {
                let row = &self.git_changes.branch_rows[index];
                branch_line(row, index == selected, width, theme)
            }
            Panel::Commits => {
                let row = &self.git_changes.commit_rows[index];
                let yanked = self
                    .git_changes
                    .cherry_pick
                    .as_ref()
                    .is_some_and(|picked| picked.hash == row.hash);
                commit_line(row, index == selected, yanked, width, theme)
            }
            Panel::Stash => {
                let row = &self.git_changes.stash_rows[index];
                stash_line(row, index == selected, width, theme)
            }
            _ => line_row_line(&self.git_changes.rows_of(panel)[index], width, theme),
        };
        if index == selected {
            highlight_line(&mut line, theme, self.focus == Focus::GitChanges);
        } else if panel == Panel::Files
            && range.is_some_and(|(first, last)| index >= first && index <= last)
        {
            // The rest of a `v` range gets a lighter wash than the cursor row,
            // so the cursor stays findable inside its own selection.
            range_line(&mut line, theme);
        }
        line
    }

    /// One band: a box with the tab row set into its top border, then as many of
    /// the panel's rows as fit.
    ///
    /// Neighbouring bands share an edge: the row a band stops at is the one the
    /// next band's top border is drawn on, so the column reads as a stack of
    /// boxes instead of a list separated by loose rules.
    fn draw_band(
        &mut self,
        lines: &mut Vec<Line<'static>>,
        section: Section,
        band: Rect,
        width: usize,
        theme: Theme,
    ) {
        let panel = self.git_changes.shown(section);
        let focused =
            self.focus == Focus::GitChanges && self.git_changes.panel.section() == section;
        // The focused band's box takes the accent ring, so which band owns the
        // keys is visible from its edge as well as from the cursor row.
        let edge = Style::default().fg(if focused {
            composer_focus(theme)
        } else {
            composer_inactive_border(theme)
        });
        // The box spends a column on each side; the tabs and the rows live
        // inside it.
        let inner_width = width.saturating_sub(2);
        let (header, tabs) = band_header(section, panel, focused, inner_width, theme);
        for (column, label_width, panel) in tabs {
            self.git_changes.tabs.push(GitChangesTab {
                // The top border is the band's first line, and the corner takes
                // one column before the labels start.
                rect: Rect::new(band.x + 1 + column, band.y, label_width, 1),
                panel,
            });
        }
        let mut top = vec![Span::styled(glyphs::pick("╭", "+"), edge)];
        top.extend(header.spans);
        top.push(Span::styled(glyphs::pick("╮", "+"), edge));
        lines.push(Line::from(top));

        // The box spends its first and last row on the border, so the content
        // window is what is left between them.
        let height = band.height.saturating_sub(2) as usize;
        let mut rows: Vec<Line<'static>> = Vec::with_capacity(height);
        let total = self.git_changes.len(panel);
        if total == 0 {
            let text = if self.git_changes.loading {
                "reading git…"
            } else {
                empty_panel_text(panel)
            };
            rows.push(Line::from(Span::styled(
                text,
                Style::default().fg(composer_muted(theme)),
            )));
        } else {
            let selected = if panel == Panel::Files {
                self.git_changes.selected
            } else {
                self.git_changes.cursor(panel).selected
            };
            // Resolved once per band instead of once per row: `range_bounds`
            // walks the whole entry list to find the anchor.
            let range = (panel == Panel::Files)
                .then(|| self.range_bounds())
                .flatten();
            // Keep the cursor inside the window before drawing, so a jump to the
            // last row scrolls instead of disappearing. The window bounds are
            // settled here and the panel is borrowed immutably from then on.
            let (first, end) = {
                let scroll = if panel == Panel::Files {
                    &mut self.git_changes.scroll
                } else {
                    &mut self.git_changes.cursor_mut(panel).scroll
                };
                if selected < *scroll {
                    *scroll = selected;
                }
                if selected >= *scroll + height {
                    *scroll = selected + 1 - height;
                }
                // A rescan can shorten the list under the window.
                let first = (*scroll).min(total.saturating_sub(1));
                (first, (first + height).min(total))
            };
            for (offset, index) in (first..end).enumerate() {
                rows.push(self.panel_row_line(panel, index, range, selected, inner_width, theme));
                self.git_changes.rows.push(GitChangesHit {
                    rect: Rect::new(
                        band.x + 1,
                        band.y + 1 + offset as u16,
                        inner_width as u16,
                        1,
                    ),
                    panel,
                    index,
                });
            }
        }
        // Every inner row is framed by the box's own verticals, so a short panel
        // still draws a closed box instead of an open one.
        let drawn = rows.len();
        for line in rows {
            let mut spans = vec![Span::styled(glyphs::current().vrule, edge)];
            spans.extend(truncate_line(line, inner_width).spans);
            let used: usize = spans
                .iter()
                .map(|span| glyphs::width(span.content.as_ref()))
                .sum();
            if used < width - 1 {
                spans.push(Span::raw(" ".repeat(width - 1 - used)));
            }
            spans.push(Span::styled(glyphs::current().vrule, edge));
            lines.push(Line::from(spans));
        }
        // Pad to the band's full height: the next band's border must land on a
        // fixed row whatever this panel holds.
        for _ in drawn..height {
            let mut spans = vec![Span::styled(glyphs::current().vrule, edge)];
            spans.push(Span::raw(" ".repeat(inner_width)));
            spans.push(Span::styled(glyphs::current().vrule, edge));
            lines.push(Line::from(spans));
        }
        if band.height >= 2 {
            lines.push(Line::from(vec![
                Span::styled(glyphs::pick("╰", "+"), edge),
                Span::styled(glyphs::repeat_to(glyphs::current().rule, inner_width), edge),
                Span::styled(glyphs::pick("╯", "+"), edge),
            ]));
        }
    }
}

/// What a directory row reports about everything beneath it.
#[derive(Clone, Copy)]
struct DirStats {
    files: usize,
    added: u32,
    removed: u32,
}

/// One directory: indent, fold glyph, name, then how many files it holds and
/// their combined line counts.
fn dir_line(
    path: &str,
    depth: usize,
    folded: bool,
    staged: bool,
    stats: DirStats,
    width: usize,
    theme: Theme,
) -> Line<'static> {
    let DirStats {
        files,
        added,
        removed,
    } = stats;
    let counts = if added + removed > 0 {
        format!("+{added} -{removed}")
    } else {
        String::new()
    };
    let reserve = glyphs::width(counts.as_str());
    let indent = depth * 2;
    // indent + glyph + space, then the counts and the gap before them.
    let room = width
        .saturating_sub(indent + 2 + reserve + usize::from(reserve > 0))
        .max(1);
    let name = path.rsplit('/').next().unwrap_or(path);
    // A folded directory still says how many files it hides.
    let label = if folded {
        format!("{name}/ ({files})")
    } else {
        format!("{name}/")
    };
    let mut spans = vec![
        Span::raw("  ".repeat(depth)),
        Span::styled(
            if folded {
                glyphs::pick("▸ ", "> ")
            } else {
                "▾ "
            },
            Style::default().fg(composer_muted(theme)),
        ),
        // The directory takes the colour of the half it reports, so a staged
        // tree reads the same as the files inside it.
        Span::styled(
            truncate(&label, room),
            Style::default().fg(if staged {
                composer_success(theme)
            } else {
                composer_text(theme)
            }),
        ),
    ];
    if !counts.is_empty() {
        let shown = spans
            .iter()
            .map(|span| glyphs::width(span.content.as_ref()))
            .sum::<usize>();
        let pad = width.saturating_sub(shown + reserve);
        if pad > 0 {
            spans.push(Span::raw(" ".repeat(pad)));
        }
        spans.push(Span::styled(
            format!("+{added}"),
            Style::default().fg(composer_success(theme)),
        ));
        spans.push(Span::raw(" "));
        spans.push(Span::styled(
            format!("-{removed}"),
            Style::default().fg(composer_danger(theme)),
        ));
    }
    Line::from(spans)
}

/// One branch: a marker for the checked-out branch, its name, then how far it
/// sits from its upstream.
fn branch_line(row: &BranchRow, selected: bool, width: usize, theme: Theme) -> Line<'static> {
    let marker = if row.current { "* " } else { "  " };
    let track = match (row.ahead, row.behind) {
        (0, 0) => String::new(),
        (ahead, 0) => format!(" ↑{ahead}"),
        (0, behind) => format!(" ↓{behind}"),
        (ahead, behind) => format!(" ↑{ahead} ↓{behind}"),
    };
    let reserved = glyphs::width(marker) + glyphs::width(track.as_str());
    let room = width.saturating_sub(reserved).max(1);
    let mut spans = vec![
        Span::styled(
            marker,
            if row.current {
                Style::default().fg(composer_success(theme))
            } else {
                Style::default().fg(composer_muted(theme))
            },
        ),
        Span::styled(
            truncate(&row.name, room),
            Style::default().fg(composer_text(theme)),
        ),
    ];
    if !track.is_empty() {
        spans.push(Span::styled(
            track,
            Style::default().fg(composer_warn(theme)),
        ));
    }
    let mut line = Line::from(spans);
    if selected {
        let style = Style::default().bg(composer_selection(theme));
        for span in &mut line.spans {
            span.style = span.style.patch(style);
        }
    }
    line
}

/// One commit: a marker while it is the copied one, short hash, subject, then
/// the author's relative date.
fn commit_line(
    row: &CommitRow,
    selected: bool,
    yanked: bool,
    width: usize,
    theme: Theme,
) -> Line<'static> {
    // The date is the optional tail; drop it before the subject when narrow.
    let marker = if yanked {
        glyphs::pick("● ", "+ ")
    } else {
        "  "
    };
    let date = truncate(&row.date, width / 3);
    let hash_width = glyphs::width(marker) + row.short.chars().count() + 1;
    let date_width = glyphs::width(date.as_str()) + usize::from(!date.is_empty());
    let room = width.saturating_sub(hash_width + date_width).max(1);
    let mut spans = Vec::with_capacity(4);
    spans.push(if yanked {
        Span::styled(marker, Style::default().fg(composer_warn(theme)))
    } else {
        Span::raw(marker)
    });
    // The graph lanes frame the row, so they stay muted while the hash and
    // subject carry the colour that says pushed or unpushed.
    if !row.graph.is_empty() {
        spans.push(Span::styled(
            format!("{} ", truncate(&row.graph, 16)),
            Style::default().fg(composer_muted(theme)),
        ));
    }
    // Pushed commits are history the remote already has, so they dim; a commit
    // still waiting to be pushed keeps the bright accent. The split is per
    // commit, not per branch, so a rebased or partially pushed branch reads
    // correctly.
    let (hash_color, subject_color) = if row.pushed {
        (composer_muted(theme), composer_muted(theme))
    } else {
        (composer_accent(theme), composer_text(theme))
    };
    // The refs sit between the hash and the subject, the way lazygit marks
    // `HEAD -> main, tag: v1` on the row that carries them.
    let refs = if row.refs.is_empty() {
        String::new()
    } else {
        format!("({}) ", truncate(&row.refs, room / 2))
    };
    let refs_width = glyphs::width(refs.as_str());
    spans.extend([
        Span::styled(format!("{} ", row.short), Style::default().fg(hash_color)),
        Span::styled(refs, Style::default().fg(composer_success(theme))),
        Span::styled(
            truncate(&row.subject, room.saturating_sub(refs_width)),
            Style::default().fg(subject_color),
        ),
    ]);
    if !date.is_empty() && width > 24 {
        let shown = spans
            .iter()
            .map(|span| glyphs::width(span.content.as_ref()))
            .sum::<usize>();
        let pad = width.saturating_sub(shown + glyphs::width(date.as_str()));
        if pad > 0 {
            spans.push(Span::raw(" ".repeat(pad)));
        }
        spans.push(Span::styled(
            date,
            Style::default().fg(composer_muted(theme)),
        ));
    }
    let mut line = Line::from(spans);
    if selected {
        let style = Style::default().bg(composer_selection(theme));
        for span in &mut line.spans {
            span.style = span.style.patch(style);
        }
    }
    line
}

/// One stash entry: its ref, then the message git recorded with it.
fn stash_line(row: &StashRow, selected: bool, width: usize, theme: Theme) -> Line<'static> {
    let reference = format!("{} ", row.reference);
    let room = width
        .saturating_sub(glyphs::width(reference.as_str()))
        .max(1);
    let spans = vec![
        Span::styled(reference, Style::default().fg(composer_accent(theme))),
        Span::styled(
            truncate(&row.message, room),
            Style::default().fg(composer_text(theme)),
        ),
    ];
    let mut line = Line::from(spans);
    if selected {
        let style = Style::default().bg(composer_selection(theme));
        for span in &mut line.spans {
            span.style = span.style.patch(style);
        }
    }
    line
}

/// One changed file: indent, status letter, name, then the line counts.
fn file_line(
    change: &FileChange,
    depth: usize,
    staged: bool,
    flat: bool,
    width: usize,
    theme: Theme,
) -> Line<'static> {
    let counts = if change.counted {
        format!("+{} -{}", change.added, change.removed)
    } else {
        String::new()
    };
    let reserve = glyphs::width(counts.as_str());
    // indent + letter + space, then the counts and the gap before them.
    let room = width
        .saturating_sub(depth * 2 + 2 + reserve + usize::from(reserve > 0))
        .max(1);
    let mut spans = vec![Span::raw("  ".repeat(depth))];
    spans.extend([
        // One row per path, so the colour has to come from the merged row and
        // not from whichever half happens to be the primary index: a staged
        // change is green, one still in the worktree is red.
        Span::styled(
            change.code.to_string(),
            Style::default().fg(if staged {
                composer_success(theme)
            } else {
                composer_danger(theme)
            }),
        ),
        Span::raw(" "),
        Span::styled(
            // A flat list has no directory rows, so the path has to carry the
            // whole location itself.
            truncate(
                if flat {
                    &change.path
                } else {
                    change.path.rsplit('/').next().unwrap_or(&change.path)
                },
                room,
            ),
            Style::default().fg(composer_text(theme)),
        ),
    ]);
    if change.counted {
        let shown = spans
            .iter()
            .map(|span| glyphs::width(span.content.as_ref()))
            .sum::<usize>();
        let pad = width.saturating_sub(shown + reserve);
        if pad > 0 {
            spans.push(Span::raw(" ".repeat(pad)));
        }
        spans.push(Span::styled(
            format!("+{}", change.added),
            Style::default().fg(composer_success(theme)),
        ));
        spans.push(Span::raw(" "));
        spans.push(Span::styled(
            format!("-{}", change.removed),
            Style::default().fg(composer_danger(theme)),
        ));
    }
    Line::from(spans)
}

/// What one background scan found. Runs on the window's scratch thread.
struct ScanOutput {
    changes: Vec<FileChange>,
    truncated: bool,
    branch: BranchInfo,
    /// Linked worktree path, when this checkout is not the main one.
    worktree: Option<String>,
    branches: Vec<BranchRow>,
    worktrees: Vec<LineRow>,
    submodules: Vec<LineRow>,
    remote_branches: Vec<LineRow>,
    tags: Vec<LineRow>,
    commits: Vec<CommitRow>,
    reflog: Vec<LineRow>,
    stashes: Vec<StashRow>,
}

/// Scan the repository's uncommitted changes, its branch position and whether
/// the checkout is a linked worktree.
fn scan_changes(cwd: &Path) -> ScanOutput {
    let Some(status) = git_capture(
        cwd,
        &[
            "status",
            "--porcelain=v2",
            "-z",
            "--branch",
            "--untracked-files=all",
        ],
    ) else {
        return ScanOutput {
            changes: Vec::new(),
            truncated: false,
            branch: BranchInfo::default(),
            worktree: None,
            branches: Vec::new(),
            worktrees: Vec::new(),
            submodules: Vec::new(),
            remote_branches: Vec::new(),
            tags: Vec::new(),
            commits: Vec::new(),
            reflog: Vec::new(),
            stashes: Vec::new(),
        };
    };
    let branch = parse_branch_header(&status);
    let mut changes = parse_status_v2(&status);
    let truncated = changes.len() > MAX_FILES;
    changes.truncate(MAX_FILES);
    changes.sort_by(|a, b| a.stage.cmp(&b.stage).then_with(|| a.path.cmp(&b.path)));
    if changes.iter().any(|change| change.stage == Stage::Unstaged) {
        if let Some(text) = git_capture(cwd, &["diff", "--numstat", "-z", "--no-renames"]) {
            attach_counts(&mut changes, Stage::Unstaged, &parse_numstat(&text));
        }
    }
    if changes.iter().any(|change| change.stage == Stage::Staged) {
        if let Some(text) = git_capture(
            cwd,
            &["diff", "--cached", "--numstat", "-z", "--no-renames"],
        ) {
            attach_counts(&mut changes, Stage::Staged, &parse_numstat(&text));
        }
    }
    ScanOutput {
        changes,
        truncated,
        branch,
        worktree: linked_worktree(cwd),
        branches: scan_branches(cwd),
        worktrees: scan_worktrees(cwd),
        submodules: scan_submodules(cwd),
        remote_branches: scan_remote_branches(cwd),
        tags: scan_tags(cwd),
        commits: scan_commits(cwd),
        reflog: scan_reflog(cwd),
        stashes: scan_stashes(cwd),
    }
}

/// Local branches with their upstream position, current branch first.
fn scan_branches(cwd: &Path) -> Vec<BranchRow> {
    let Some(text) = git_capture(
        cwd,
        &[
            "for-each-ref",
            "--format=%(refname:short)\t%(HEAD)\t%(upstream:short)\t%(upstream:track)",
            "refs/heads",
        ],
    ) else {
        return Vec::new();
    };
    let mut rows: Vec<BranchRow> = text
        .lines()
        .filter_map(|line| {
            let mut fields = line.split('\t');
            let name = fields.next()?.trim();
            if name.is_empty() {
                return None;
            }
            let current = fields.next().is_some_and(|head| head.trim() == "*");
            let upstream = fields.next().map(str::trim).filter(|up| !up.is_empty());
            let track = fields.next().unwrap_or_default();
            let (ahead, behind) = parse_track(track);
            Some(BranchRow {
                name: name.to_string(),
                current,
                upstream: upstream.map(str::to_string),
                ahead,
                behind,
            })
        })
        .collect();
    // The checked-out branch leads; the rest keep git's name order.
    rows.sort_by_key(|row| !row.current);
    rows
}

/// Parse `%(upstream:track)`: `[ahead 2, behind 1]`, `[gone]`, or empty.
fn parse_track(track: &str) -> (u32, u32) {
    let mut ahead = 0;
    let mut behind = 0;
    for part in track.trim_matches(['[', ']']).split(',') {
        let part = part.trim();
        if let Some(count) = part.strip_prefix("ahead ") {
            ahead = count.parse().unwrap_or(0);
        } else if let Some(count) = part.strip_prefix("behind ") {
            behind = count.parse().unwrap_or(0);
        }
    }
    (ahead, behind)
}

/// Clamped cursor step for the flat panels.
fn step_index(index: usize, delta: isize, len: usize) -> usize {
    if len == 0 {
        return 0;
    }
    (index as isize + delta).clamp(0, len as isize - 1) as usize
}

/// The last few commits on HEAD: hash, subject, author and relative date.
fn scan_commits(cwd: &Path) -> Vec<CommitRow> {
    // One `rev-list` decides the colour of every row: without an upstream the
    // set is empty and every commit reads as unpushed.
    let unpushed: HashSet<String> = git_capture(cwd, &["rev-list", "@{u}..HEAD"])
        .unwrap_or_default()
        .lines()
        .map(|line| line.trim().to_string())
        .filter(|line| !line.is_empty())
        .collect();
    let Some(text) = git_capture(
        cwd,
        &[
            // `--graph` draws the lanes; the leading separator keeps them in
            // one field so the rest parses as before.
            "log",
            "--graph",
            "-n",
            &COMMIT_LIMIT.to_string(),
            // `%D` carries the refs pointing at the commit, so a row can show
            // which branch or tag it belongs to without another `git` run.
            "--format=%x1f%H%x1f%h%x1f%s%x1f%an%x1f%ar%x1f%D",
        ],
    ) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| {
            // A lane continuation carries no commit and so has no separator.
            let (graph, rest) = line.split_once('\u{1f}')?;
            let mut fields = rest.split('\u{1f}');
            let hash = fields.next()?.to_string();
            let short = fields.next()?.to_string();
            let subject = fields.next()?.to_string();
            let author = fields.next().unwrap_or_default().to_string();
            let date = fields.next().unwrap_or_default().to_string();
            // `%D` is `HEAD -> main, tag: v1`; lazygit draws the names alone.
            let refs = fields
                .next()
                .unwrap_or_default()
                .split(", ")
                .map(|name| name.trim().strip_prefix("HEAD -> ").unwrap_or(name.trim()))
                .map(|name| name.strip_prefix("tag: ").unwrap_or(name))
                .filter(|name| !name.is_empty())
                .collect::<Vec<_>>()
                .join(" ");
            let pushed = !unpushed.contains(&hash);
            (!hash.is_empty()).then_some(CommitRow {
                hash,
                short,
                subject,
                author,
                date,
                pushed,
                refs,
                graph: graph.trim().to_string(),
            })
        })
        .collect()
}

/// `git stash list`, newest first.
fn scan_stashes(cwd: &Path) -> Vec<StashRow> {
    let Some(text) = git_capture(cwd, &["stash", "list", "--format=%gd%x1f%gs"]) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| {
            let (reference, message) = line.split_once('\u{1f}')?;
            Some(StashRow {
                reference: reference.to_string(),
                message: message
                    .strip_prefix("On ")
                    .and_then(|rest| rest.split_once(": "))
                    .map(|(_, message)| message.to_string())
                    .unwrap_or_else(|| message.to_string()),
            })
        })
        .collect()
}

/// `git worktree list --porcelain`, main worktree first.
fn scan_worktrees(cwd: &Path) -> Vec<LineRow> {
    let Some(text) = git_capture(cwd, &["worktree", "list", "--porcelain"]) else {
        return Vec::new();
    };
    // A worktree is usually on its own `eix/<slug>` branch, which has no
    // upstream, so measuring against the base branch is what actually tells the
    // reader how far the checkout has got.
    let base = base_branch(cwd);
    let here = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let mut rows = Vec::new();
    for block in text.split("\n\n") {
        let mut path = None;
        let mut head = String::new();
        let mut branch = None;
        let mut bare = false;
        for line in block.lines() {
            if let Some(rest) = line.strip_prefix("worktree ") {
                path = Some(rest.to_string());
            } else if let Some(rest) = line.strip_prefix("HEAD ") {
                head = rest.chars().take(7).collect();
            } else if let Some(rest) = line.strip_prefix("branch ") {
                branch = Some(rest.trim_start_matches("refs/heads/").to_string());
            } else if line == "bare" {
                bare = true;
            }
        }
        let Some(path) = path else { continue };
        let current = std::fs::canonicalize(&path)
            .map(|resolved| resolved == here)
            .unwrap_or(false);
        let name = path.rsplit('/').next().unwrap_or(&path).to_string();
        let label = branch.clone().unwrap_or_else(|| {
            if bare {
                "bare".into()
            } else {
                format!("detached {head}")
            }
        });
        // Whether the checkout can be removed without losing work, and how far
        // it sits from the base branch, are the two things a cursor on this row
        // is usually asking. Reading them here saves a trip into the checkout.
        let state = worktree_state(Path::new(&path), base.as_deref());
        let track = match &state {
            Some((_, ahead, behind)) if *ahead > 0 || *behind > 0 => {
                let mut parts = Vec::new();
                if *ahead > 0 {
                    parts.push(format!("↑{ahead}"));
                }
                if *behind > 0 {
                    parts.push(format!("↓{behind}"));
                }
                format!(
                    " vs {} {}",
                    base.as_deref().unwrap_or("base"),
                    parts.join(" ")
                )
            }
            _ => String::new(),
        };
        let work = match &state {
            Some((true, _, _)) => " · dirty",
            Some((false, _, _)) => " · clean",
            // No git, a bare entry, or a checkout git refused to read.
            None => "",
        };
        rows.push(LineRow {
            key: path.clone(),
            text: format!(
                "{}{name}  {label}{track}{work}",
                if current { "* " } else { "  " }
            ),
            detail: block.to_string(),
        });
    }
    rows
}

/// `(dirty, ahead, behind)` for one checkout against `base`, or `None` when git
/// cannot read it (a bare worktree, a removed directory, a checkout we lack
/// permission for).
///
/// `ahead` counts the commits this checkout has that `base` does not, so a
/// non-zero value means the worktree holds unmerged work; `behind` counts the
/// other direction.
fn worktree_state(path: &Path, base: Option<&str>) -> Option<(bool, u32, u32)> {
    let output = std::process::Command::new("git")
        .args(["status", "--porcelain=v2"])
        .current_dir(path)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    // Every line `--porcelain=v2` prints without `--branch` is a change.
    let dirty = text.lines().any(|line| !line.trim().is_empty());
    let (ahead, behind) = base
        .map(|base| count_against_base(path, base))
        .unwrap_or((0, 0));
    Some((dirty, ahead, behind))
}

/// `git rev-list --left-right --count <base>...HEAD`: the left number is how many
/// commits `base` has that HEAD does not (behind), the right is the reverse
/// (ahead).
fn count_against_base(worktree: &Path, base: &str) -> (u32, u32) {
    let Some(text) = git_capture(
        worktree,
        &[
            "rev-list",
            "--left-right",
            "--count",
            &format!("{base}...HEAD"),
        ],
    ) else {
        return (0, 0);
    };
    let mut parts = text.split_whitespace();
    let behind = parts.next().and_then(|n| n.parse().ok()).unwrap_or(0);
    let ahead = parts.next().and_then(|n| n.parse().ok()).unwrap_or(0);
    (ahead, behind)
}

/// The branch a worktree is measured against: `main`, else `master`, else none.
fn base_branch(cwd: &Path) -> Option<String> {
    ["main", "master"].into_iter().find_map(|name| {
        git_capture(
            cwd,
            &["rev-parse", "--verify", &format!("refs/heads/{name}")],
        )
        .map(|_| name.to_string())
    })
}

/// `git submodule status --recursive`: one line per submodule.
fn scan_submodules(cwd: &Path) -> Vec<LineRow> {
    let Some(text) = git_capture(cwd, &["submodule", "status", "--recursive"]) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| {
            let state = line.chars().next()?;
            let rest = line[state.len_utf8()..].trim();
            let (hash, tail) = rest.split_once(' ')?;
            let (path, describe) = match tail.split_once(' ') {
                Some((path, describe)) => {
                    (path, Some(describe.trim_matches(['(', ')']).to_string()))
                }
                None => (tail, None),
            };
            let glyph = match state {
                '+' => "+",
                '-' => "−",
                'U' => "!",
                _ => " ",
            };
            Some(LineRow {
                key: path.to_string(),
                text: format!(
                    "{glyph} {path}  {}",
                    describe
                        .clone()
                        .unwrap_or_else(|| hash[..7.min(hash.len())].to_string())
                ),
                detail: line.to_string(),
            })
        })
        .collect()
}

/// Remote-tracking branches, without the `origin/HEAD` aliases.
fn scan_remote_branches(cwd: &Path) -> Vec<LineRow> {
    let Some(text) = git_capture(
        cwd,
        &[
            "for-each-ref",
            "--format=%(refname:short)\t%(subject)",
            "refs/remotes",
        ],
    ) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| {
            let (name, subject) = line.split_once('\t')?;
            if name.ends_with("/HEAD") {
                return None;
            }
            Some(LineRow {
                key: name.to_string(),
                text: name.to_string(),
                detail: subject.to_string(),
            })
        })
        .collect()
}

/// Tags, newest first.
fn scan_tags(cwd: &Path) -> Vec<LineRow> {
    let Some(text) = git_capture(
        cwd,
        &[
            "for-each-ref",
            "--sort=-creatordate",
            "--format=%(refname:short)\t%(subject)",
            "refs/tags",
        ],
    ) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| {
            let (name, subject) = line.split_once('\t')?;
            Some(LineRow {
                key: name.to_string(),
                text: name.to_string(),
                detail: subject.to_string(),
            })
        })
        .collect()
}

/// `HEAD` reflog, newest first: moving, resetting and rebasing all show up here.
fn scan_reflog(cwd: &Path) -> Vec<LineRow> {
    let Some(text) = git_capture(
        cwd,
        &[
            "reflog",
            "-n",
            &COMMIT_LIMIT.to_string(),
            "--format=%H%x1f%h%x1f%gs",
        ],
    ) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| {
            let mut fields = line.split('\u{1f}');
            let hash = fields.next()?.to_string();
            let short = fields.next()?.to_string();
            let subject = fields.next().unwrap_or_default().to_string();
            (!hash.is_empty()).then_some(LineRow {
                key: hash,
                text: format!("{short} {subject}"),
                detail: subject,
            })
        })
        .collect()
}

/// Read the `# branch.*` header records of `git status --branch`. They arrive
/// `\0`-separated like every other record, so the whole payload is split.
fn parse_branch_header(text: &str) -> BranchInfo {
    let mut info = BranchInfo::default();
    for record in text.split('\0') {
        let Some(rest) = record.strip_prefix("# branch.") else {
            continue;
        };
        let (key, value) = rest.split_once(' ').unwrap_or((rest, ""));
        match key {
            // `(detached)` is what git reports for a detached HEAD.
            "head" => info.head = Some(value.to_string()),
            "upstream" => info.upstream = Some(value.to_string()),
            "ab" => {
                // `+2 -1`: commits ahead, commits behind.
                let mut parts = value.split(' ');
                if let Some(ahead) = parts.next().and_then(|part| part.strip_prefix('+')) {
                    info.ahead = ahead.parse().unwrap_or(0);
                }
                if let Some(behind) = parts.next().and_then(|part| part.strip_prefix('-')) {
                    info.behind = behind.parse().unwrap_or(0);
                }
            }
            _ => {}
        }
    }
    info
}

/// Name of the linked worktree this checkout is, or `None` for the main one.
/// `--git-dir` differs from `--git-common-dir` only inside a linked worktree,
/// where it ends in `<common>/worktrees/<name>`.
///
/// The name, not the branch: the title already shows the branch, and two
/// worktrees on the same branch are exactly the case worth telling apart.
fn linked_worktree(cwd: &Path) -> Option<String> {
    let text = git_capture(
        cwd,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--git-dir",
            "--git-common-dir",
        ],
    )?;
    let mut lines = text.lines();
    let git_dir = lines.next()?;
    let common_dir = lines.next()?;
    if git_dir == common_dir {
        return None;
    }
    let name = git_dir.trim_end_matches('/').rsplit('/').next()?;
    (!name.is_empty()).then(|| name.to_string())
}

/// Run git and return its stdout, or `None` when it fails. The output is kept
/// raw: `-z` output is NUL-separated and must not be trimmed.
/// Pair a unified diff into two columns, lazygit's `W`: removed lines on the
/// left, added lines on the right, context repeated on both sides so a rewrite
/// reads as one row instead of two distant ones.
fn split_diff_rows(lines: &[String], width: usize, theme: Theme) -> Vec<Line<'static>> {
    let half = width.saturating_sub(3).max(8) / 2;
    let mut rows = Vec::with_capacity(lines.len());
    let mut index = 0;
    while index < lines.len() {
        let line = &lines[index];
        let header = line.starts_with("@@")
            || line.starts_with("diff ")
            || line.starts_with("index ")
            || line.starts_with("--- ")
            || line.starts_with("+++ ")
            || line.starts_with("new file")
            || line.starts_with("deleted file")
            || line.starts_with("similarity")
            || line.starts_with("rename ");
        if header {
            rows.push(Line::from(Span::styled(
                truncate(line, width),
                Style::default().fg(composer_muted(theme)),
            )));
            index += 1;
            continue;
        }
        let mut removed = Vec::new();
        while index < lines.len()
            && lines[index].starts_with('-')
            && !lines[index].starts_with("--- ")
        {
            removed.push(lines[index].clone());
            index += 1;
        }
        let mut added = Vec::new();
        while index < lines.len()
            && lines[index].starts_with('+')
            && !lines[index].starts_with("+++ ")
        {
            added.push(lines[index].clone());
            index += 1;
        }
        if removed.is_empty() && added.is_empty() {
            // Context: the same text on both sides, so the columns stay aligned.
            let text = &lines[index];
            let pad = " ".repeat(half.saturating_sub(glyphs::width(text.as_str())));
            rows.push(Line::from(vec![
                Span::styled(
                    truncate(text, half),
                    Style::default().fg(composer_text(theme)),
                ),
                Span::raw(pad),
                Span::styled(
                    glyphs::split_sep(),
                    Style::default().fg(composer_muted(theme)),
                ),
                Span::styled(
                    truncate(text, half),
                    Style::default().fg(composer_text(theme)),
                ),
            ]));
            index += 1;
            continue;
        }
        for row in 0..removed.len().max(added.len()) {
            let left = removed.get(row).map(String::as_str).unwrap_or_default();
            let right = added.get(row).map(String::as_str).unwrap_or_default();
            let pad = " ".repeat(half.saturating_sub(glyphs::width(left)));
            rows.push(Line::from(vec![
                Span::styled(
                    truncate(left, half),
                    Style::default().fg(composer_danger(theme)),
                ),
                Span::raw(pad),
                Span::styled(
                    glyphs::split_sep(),
                    Style::default().fg(composer_muted(theme)),
                ),
                Span::styled(
                    truncate(right, half),
                    Style::default().fg(composer_success(theme)),
                ),
            ]));
        }
    }
    rows
}

/// Drop the first `skip` display columns of a line, keeping each span's style,
/// so `H`/`L` can reveal the right half of a diff too wide for the pane.
fn shift_left(line: Line<'static>, skip: usize) -> Line<'static> {
    if skip == 0 {
        return line;
    }
    let base = line.style;
    let mut left = skip;
    let mut spans = Vec::new();
    for span in line.spans {
        let width = glyphs::width(span.content.as_ref());
        if left >= width {
            left -= width;
            continue;
        }
        let mut kept = String::new();
        for character in span.content.chars() {
            let cell = glyphs::width(character.to_string().as_str());
            if left > 0 {
                // A wide character the edge cuts through goes whole.
                left = left.saturating_sub(cell);
                continue;
            }
            kept.push(character);
        }
        spans.push(Span::styled(kept, span.style));
    }
    Line::from(spans).style(base)
}

/// The text handed to `git commit -m`: the subject, then the description as a
/// second paragraph. No subject means nothing to commit; an empty body adds no
/// blank paragraph.
fn join_commit_message(summary: &str, body: &str) -> Option<String> {
    let summary = summary.trim();
    if summary.is_empty() {
        return None;
    }
    let body = body.trim();
    Some(if body.is_empty() {
        summary.to_string()
    } else {
        format!("{summary}\n\n{body}")
    })
}

/// Merge the three stages of a conflicted file, keeping both sides in file order
/// (`git merge-file --union`), and return the merged bytes.
///
/// The stages go through temp files rather than `--object-id`, which only exists
/// from git 2.43; every git that can produce a conflict can write these files.
fn union_merge(cwd: &Path, path: &str) -> Result<Vec<u8>, String> {
    let mut stages = Vec::new();
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    for stage in [2u8, 1, 3] {
        let output = std::process::Command::new("git")
            .args(["cat-file", "blob", &format!(":{stage}:{path}")])
            .current_dir(cwd)
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
            .map_err(|err| err.to_string())?;
        if !output.status.success() {
            return Err(format!("stage {stage} of {path} is missing"));
        }
        let file =
            std::env::temp_dir().join(format!("eix-merge-{}-{stamp}-{stage}", std::process::id()));
        std::fs::write(&file, &output.stdout).map_err(|err| err.to_string())?;
        stages.push(file);
    }
    let merged = std::process::Command::new("git")
        .args(["merge-file", "--union", "--stdout"])
        .args(&stages)
        .current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .output();
    for file in &stages {
        let _ = std::fs::remove_file(file);
    }
    let merged = merged.map_err(|err| err.to_string())?;
    // `merge-file` reports the conflict count as its exit code; `--union`
    // settles every conflict, so anything above 1 is a real failure.
    if merged.status.code().unwrap_or(1) > 1 {
        return Err(String::from_utf8_lossy(&merged.stderr).trim().to_string());
    }
    Ok(merged.stdout)
}

fn git_capture(cwd: &Path, args: &[&str]) -> Option<String> {
    let output = std::process::Command::new("git")
        .args(args)
        .current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Rebuild `hash` with a new message, keeping its tree and parent, and return
/// the new commit. The caller replays the commits above it onto this one.
fn rewrite_commit_message(cwd: &Path, hash: &str, message: &str) -> Option<String> {
    let tree = git_capture(cwd, &["rev-parse", &format!("{hash}^{{tree}}")])?;
    let mut args = vec!["commit-tree".to_string(), tree.trim().to_string()];
    if let Some(parent) = git_capture(cwd, &["rev-parse", "--verify", &format!("{hash}^")]) {
        args.push("-p".into());
        args.push(parent.trim().to_string());
    }
    args.push("-F".into());
    args.push("-".into());
    let field = |field: &str| {
        git_capture(cwd, &["log", "-1", &format!("--format=%{field}"), hash])
            .unwrap_or_default()
            .trim_end()
            .to_string()
    };
    let author = field("an");
    let email = field("ae");
    let date = field("aI");
    let output = std::process::Command::new("git")
        .args(&args)
        .current_dir(cwd)
        .env("GIT_AUTHOR_NAME", &author)
        .env("GIT_AUTHOR_EMAIL", &email)
        .env("GIT_AUTHOR_DATE", &date)
        // A repository without a configured identity would reject the new
        // commit; reuse the author for the committer, as squashing does.
        .env("GIT_COMMITTER_NAME", &author)
        .env("GIT_COMMITTER_EMAIL", &email)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .and_then(|mut child| {
            use std::io::Write;
            child
                .stdin
                .take()
                .ok_or_else(|| std::io::Error::other("no stdin"))?
                .write_all(message.as_bytes())?;
            child.wait_with_output()
        })
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// The todo of the rebase that is running, when one is. Both the merge and the
/// apply backend are asked, since `rebase --root` may pick either.
fn rebase_todo_path(cwd: &Path) -> Option<std::path::PathBuf> {
    for name in [
        "rebase-merge/git-rebase-todo",
        "rebase-apply/git-rebase-todo",
    ] {
        let relative = git_capture(cwd, &["rev-parse", "--git-path", name])?;
        let path = cwd.join(relative.trim());
        if path.is_file() {
            return Some(path);
        }
    }
    None
}

/// Parse `git status --porcelain=v2 -z`. Each record is NUL-terminated; a
/// rename record is followed by one more record holding its source path.
fn parse_status_v2(text: &str) -> Vec<FileChange> {
    let mut changes = Vec::new();
    let mut records = text.split('\0').filter(|record| !record.is_empty());
    while let Some(record) = records.next() {
        match record.chars().next() {
            Some('1') => {
                // 1 <XY> <sub> <mH> <mI> <mW> <hH> <hI> <path>
                let fields: Vec<&str> = record.splitn(9, ' ').collect();
                let (Some(xy), Some(path)) = (fields.get(1), fields.get(8)) else {
                    continue;
                };
                push_stages(&mut changes, xy, path, None);
            }
            Some('2') => {
                // 2 <XY> <sub> <mH> <mI> <mW> <hH> <hI> <X><score> <path>
                let fields: Vec<&str> = record.splitn(10, ' ').collect();
                let (Some(xy), Some(path)) = (fields.get(1), fields.get(9)) else {
                    continue;
                };
                // The source path arrives as its own NUL-terminated record.
                let orig = records.next().map(str::to_string);
                push_stages(&mut changes, xy, path, orig);
            }
            Some('u') => {
                // u <XY> <sub> <m1> <m2> <m3> <mW> <h1> <h2> <h3> <path>
                let fields: Vec<&str> = record.splitn(11, ' ').collect();
                if let Some(path) = fields.get(10) {
                    changes.push(FileChange::new(
                        (*path).to_string(),
                        None,
                        Stage::Unstaged,
                        'U',
                    ));
                }
            }
            Some('?') => {
                let fields: Vec<&str> = record.splitn(2, ' ').collect();
                if let Some(path) = fields.get(1) {
                    changes.push(FileChange::new(
                        (*path).to_string(),
                        None,
                        Stage::Untracked,
                        '?',
                    ));
                }
            }
            // `!` marks ignored files, which `--untracked-files=all` can still
            // list; branch headers start with `#`. Neither is a change.
            _ => {}
        }
    }
    changes
}

/// Push the staged and worktree halves of an `XY` pair. A file changed on both
/// sides shows up in both groups, the way lazygit presents it.
fn push_stages(changes: &mut Vec<FileChange>, xy: &str, path: &str, orig: Option<String>) {
    let mut letters = xy.chars();
    let index = letters.next().unwrap_or('.');
    let worktree = letters.next().unwrap_or('.');
    if index != '.' && index != '?' {
        changes.push(FileChange::new(
            path.to_string(),
            orig.clone(),
            Stage::Staged,
            status_letter(index),
        ));
    }
    if worktree != '.' && worktree != '?' {
        changes.push(FileChange::new(
            path.to_string(),
            orig,
            Stage::Unstaged,
            status_letter(worktree),
        ));
    }
}

fn status_letter(letter: char) -> char {
    match letter {
        'M' | 'A' | 'D' | 'R' | 'C' | 'T' | 'U' => letter,
        _ => '?',
    }
}

/// Parse `git diff --numstat -z`. Binary files report `-` instead of a count,
/// which is why the result is optional per path.
fn parse_numstat(text: &str) -> HashMap<String, (u32, u32)> {
    let mut map = HashMap::new();
    for record in text.split('\0').filter(|record| !record.is_empty()) {
        let mut parts = record.splitn(3, '\t');
        let (Some(added), Some(removed), Some(path)) = (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        let (Ok(added), Ok(removed)) = (added.parse::<u32>(), removed.parse::<u32>()) else {
            continue;
        };
        map.insert(path.to_string(), (added, removed));
    }
    map
}

fn attach_counts(changes: &mut [FileChange], stage: Stage, counts: &HashMap<String, (u32, u32)>) {
    for change in changes.iter_mut().filter(|change| change.stage == stage) {
        if let Some((added, removed)) = counts.get(&change.path) {
            change.added = *added;
            change.removed = *removed;
            change.counted = true;
        }
    }
}

/// The text shown for one file: its diff in the right stage, or the whole file
/// when it is untracked (git has nothing to diff against).
fn diff_text(cwd: &Path, change: &FileChange) -> String {
    if change.stage == Stage::Untracked {
        return untracked_text(cwd, &change.path);
    }
    match run_diff(cwd, change.stage, &change.path) {
        Some(text) if !text.is_empty() => text,
        Some(_) => "no textual changes (the file may be binary)".into(),
        None => "git diff failed".into(),
    }
}

/// Every changed file under one directory, as a single diff. Tracked changes
/// come from one `git diff` over the directory; untracked files have no diff,
/// so their contents are listed the same way a single untracked file is.
fn directory_diff_text(cwd: &Path, path: &str, stage: Stage, changes: &[FileChange]) -> String {
    if stage != Stage::Untracked {
        return match run_diff(cwd, stage, path) {
            Some(text) if !text.is_empty() => text,
            Some(_) => "no textual changes in this directory".into(),
            None => "git diff failed".into(),
        };
    }
    let prefix = format!("{path}/");
    let mut parts = Vec::new();
    for change in changes
        .iter()
        .filter(|change| change.stage == stage && change.path.starts_with(&prefix))
    {
        parts.push(format!(
            "{}{} {}\n{}",
            glyphs::file_header(),
            change.code,
            change.path,
            untracked_text(cwd, &change.path)
        ));
    }
    if parts.is_empty() {
        "no files in this directory".into()
    } else {
        parts.join("\n\n")
    }
}

/// Run `git diff` for one path in one stage and return its stdout, or `None`
/// when git fails.
fn run_diff(cwd: &Path, stage: Stage, path: &str) -> Option<String> {
    let mut args = vec!["diff"];
    if stage == Stage::Staged {
        args.push("--cached");
    }
    args.push("--");
    args.push(path);
    let output = std::process::Command::new("git")
        .args(&args)
        .current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output();
    let output = output.ok()?;
    if !output.status.success() {
        return None;
    }
    Some(
        String::from_utf8_lossy(&output.stdout)
            .trim_end()
            .to_string(),
    )
}

/// An untracked file has no diff; show its contents as additions instead.
fn untracked_text(cwd: &Path, path: &str) -> String {
    let full = cwd.join(path);
    if full.is_dir() {
        return "untracked directory".into();
    }
    match std::fs::read(&full) {
        Ok(bytes) => {
            let bytes = &bytes[..bytes.len().min(MAX_UNTRACKED_BYTES as usize)];
            if bytes.contains(&0) {
                return "binary file".into();
            }
            let text = String::from_utf8_lossy(bytes);
            text.lines()
                .map(|line| format!("+{line}"))
                .collect::<Vec<_>>()
                .join("\n")
        }
        Err(error) => format!("cannot read file: {error}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn change(path: &str, stage: Stage, code: char) -> FileChange {
        FileChange::new(path.to_string(), None, stage, code)
    }

    fn app_with(changes: Vec<FileChange>) -> App {
        let mut app = App::new(None);
        app.git_changes.changes = changes;
        app.rebuild_git_changes_rows();
        app
    }

    fn tx() -> UnboundedSender<Command> {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        tx
    }

    /// Everything a test terminal has drawn, one line per row.
    fn screen_of(terminal: &ratatui::Terminal<ratatui::backend::TestBackend>) -> String {
        let buffer = terminal.backend().buffer();
        let mut screen = String::new();
        for y in 0..buffer.area.height {
            for x in 0..buffer.area.width {
                screen.push_str(buffer[(x, y)].symbol());
            }
            screen.push('\n');
        }
        screen
    }

    /// The row `offset` below the titled border of the dialog `title`. The git
    /// window is still drawn to its left, so the row is the dialog's line plus
    /// whatever the window behind it shows.
    fn dialog_row<'a>(screen: &'a str, title: &str, offset: usize) -> &'a str {
        let lines: Vec<&str> = screen.lines().collect();
        let index = lines
            .iter()
            .position(|line| line.contains(title))
            .unwrap_or_else(|| panic!("a dialog titled {title}: {screen}"));
        lines[index + offset]
    }

    /// Assert that `text` is drawn flush against the dialog's inner border,
    /// where a prompt glyph would otherwise sit in front of it.
    fn assert_no_glyph_before(row: &str, text: &str) {
        let index = row
            .find(text)
            .unwrap_or_else(|| panic!("{text:?} is drawn in the dialog: {row:?}"));
        assert!(
            row[..index].ends_with('│'),
            "{text:?} starts at the dialog's edge, with no glyph before it: {row:?}"
        );
    }

    #[test]
    fn ctrl_g_closes_the_window_it_opened() {
        let mut app = app_with(Vec::new());
        let tx = tx();
        app.input.enter_normal();

        app.handle_key(
            KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL),
            &tx,
        );
        assert!(
            app.git_changes.enabled,
            "the prompt binding opens the window"
        );
        assert_eq!(app.focus, Focus::GitChanges);

        // The window owns the keyboard, so the same chord has to reach it
        // there too: otherwise a full-frame window traps the key that opened
        // it and only Esc/i/q get out.
        app.handle_key(
            KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL),
            &tx,
        );
        assert!(!app.git_changes.enabled, "Ctrl-g closes the window");
        assert_ne!(app.focus, Focus::GitChanges);
    }

    #[test]
    fn status_v2_splits_the_index_and_worktree_halves() {
        let text = concat!(
            "# branch.head master\0",
            "1 .M N... 100644 100644 100644 a b crates/a.rs\0",
            "1 M. N... 100644 100644 100644 a b crates/b.rs\0",
            "1 MM N... 100644 100644 100644 a b crates/c.rs\0",
            "? notes.md\0",
        );
        let changes = parse_status_v2(text);
        let find = |path: &str, stage: Stage| {
            changes
                .iter()
                .find(|change| change.path == path && change.stage == stage)
                .map(|change| change.code)
        };
        assert_eq!(find("crates/a.rs", Stage::Unstaged), Some('M'));
        assert_eq!(find("crates/a.rs", Stage::Staged), None);
        assert_eq!(find("crates/b.rs", Stage::Staged), Some('M'));
        assert_eq!(find("crates/b.rs", Stage::Unstaged), None);
        // `MM` changed on both sides, so both groups list it.
        assert_eq!(find("crates/c.rs", Stage::Staged), Some('M'));
        assert_eq!(find("crates/c.rs", Stage::Unstaged), Some('M'));
        assert_eq!(find("notes.md", Stage::Untracked), Some('?'));
    }

    #[test]
    fn status_v2_reads_a_rename_source_from_its_own_record() {
        let text = concat!(
            "2 R. N... 100644 100644 100644 a b R100 new name.rs\0",
            "old name.rs\0",
        );
        let changes = parse_status_v2(text);
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].path, "new name.rs");
        assert_eq!(changes[0].orig_path.as_deref(), Some("old name.rs"));
        assert_eq!(changes[0].stage, Stage::Staged);
    }

    #[test]
    fn branch_header_reports_head_upstream_and_position() {
        let text = concat!(
            "# branch.oid 9cee80a3\0",
            "# branch.head feat/git_changes\0",
            "# branch.upstream origin/feat/git_changes\0",
            "# branch.ab +3 -2\0",
            "1 .M N... 100644 100644 100644 a b crates/a.rs\0",
        );
        let info = parse_branch_header(text);
        assert_eq!(info.head.as_deref(), Some("feat/git_changes"));
        assert_eq!(info.upstream.as_deref(), Some("origin/feat/git_changes"));
        assert_eq!((info.ahead, info.behind), (3, 2));
    }

    #[test]
    fn branch_header_handles_a_detached_head_without_an_upstream() {
        let text = concat!(
            "# branch.oid 9cee80a3\0",
            "# branch.head (detached)\0",
            "? notes.md\0",
        );
        let info = parse_branch_header(text);
        assert_eq!(info.head.as_deref(), Some("(detached)"));
        assert_eq!(info.upstream, None);
        assert_eq!((info.ahead, info.behind), (0, 0));
    }

    #[test]
    fn a_checkout_scans_its_own_branch_and_worktree() {
        // Runs against this repository, which is a real git checkout.
        let cwd = Path::new(env!("CARGO_MANIFEST_DIR"));
        let scan = scan_changes(cwd);
        assert!(
            scan.branch.head.is_some(),
            "a git checkout always reports a head"
        );
        // The main checkout has no linked worktree; the label is per-checkout.
        if let Some(worktree) = &scan.worktree {
            assert!(!worktree.is_empty());
        }
    }

    #[test]
    fn status_v2_keeps_paths_with_spaces_intact() {
        let text = "1 .M N... 100644 100644 100644 a b dir/a file.rs\0";
        let changes = parse_status_v2(text);
        assert_eq!(changes[0].path, "dir/a file.rs");
    }

    #[test]
    fn numstat_reports_counts_and_skips_binary_files() {
        let text = "12\t3\tsrc/a.rs\0-\t-\timg.png\0";
        let counts = parse_numstat(text);
        assert_eq!(counts.get("src/a.rs"), Some(&(12, 3)));
        assert!(!counts.contains_key("img.png"));
    }

    #[test]
    fn rows_group_by_stage_and_nest_files_under_directories() {
        let app = app_with(vec![
            change("src/b.rs", Stage::Unstaged, 'M'),
            change("src/a.rs", Stage::Staged, 'A'),
        ]);
        let rows = &app.git_changes.entries;
        // One tree for the whole worktree: `src/` holds both halves, so the
        // path lists once with its name sorted files below it.
        assert_eq!(rows.len(), 3, "src/, src/a.rs, src/b.rs");
        assert!(matches!(
            &rows[0],
            ChangeRow::Dir { path, depth: 0, files: 2, staged: true, .. } if path == "src"
        ));
        assert!(matches!(
            &rows[1],
            ChangeRow::File {
                depth: 1,
                staged: true,
                ..
            }
        ));
        assert!(matches!(
            &rows[2],
            ChangeRow::File {
                depth: 1,
                staged: false,
                ..
            }
        ));
        assert_eq!(app.git_changes.selected, 0);

        let mut app = app;
        app.move_git_changes(1);
        assert_eq!(app.git_changes.selected, 1);
        app.move_git_changes(1);
        assert_eq!(app.git_changes.selected, 2, "the unstaged file");
        app.move_git_changes(1);
        assert_eq!(app.git_changes.selected, 2, "clamped at the last row");
    }

    #[test]
    fn a_path_changed_on_both_sides_lists_once() {
        let mut app = app_with(vec![
            change("src/a.rs", Stage::Unstaged, 'M'),
            change("src/a.rs", Stage::Staged, 'M'),
        ]);
        let rows = &app.git_changes.entries;
        // One tree: the path lists once even though git reports both halves.
        assert_eq!(rows.len(), 2, "src/, src/a.rs");
        assert!(matches!(
            &rows[1],
            ChangeRow::File {
                index,
                alt: Some(_),
                staged: true,
                ..
            } if app.git_changes.changes[*index].stage == Stage::Staged
        ));

        // Both halves stay reachable from that one row: `Space` stages the
        // worktree side and `u` takes the index side back out.
        app.git_changes.selected = 1;
        let targets = app.target_paths();
        assert_eq!(targets.len(), 2, "{targets:?}");
        assert!(targets.iter().any(|(_, stage)| *stage == Stage::Staged));
        assert!(targets.iter().any(|(_, stage)| *stage == Stage::Unstaged));
    }

    #[test]
    fn tab_on_a_root_file_has_no_directory_to_fold() {
        let mut app = app_with(vec![
            change("src/a.rs", Stage::Unstaged, 'M'),
            change("notes.md", Stage::Untracked, '?'),
        ]);
        // One tree sorted by name: `notes.md`, `src/`, `src/a.rs`.
        assert_eq!(app.git_changes.entries.len(), 3);
        assert_eq!(app.git_changes.selected, 0, "the root file leads");
        app.toggle_git_changes_fold();
        assert_eq!(app.git_changes.entries.len(), 3, "nothing to fold");
        assert!(
            app.status.contains("no directory to fold"),
            "{}",
            app.status
        );
        app.move_git_changes(1);
        assert_eq!(app.git_changes.selected, 1, "the directory");
        app.move_git_changes(1);
        assert_eq!(app.git_changes.selected, 2, "the file under it");
    }

    #[test]
    fn tab_moves_the_cursor_between_the_subject_and_the_body() {
        let mut app = app_with(vec![change("a.txt", Stage::Staged, 'A')]);
        app.focus_git_changes();
        let tx = tx();
        let press = |app: &mut App, code: KeyCode| {
            app.handle_git_changes_key(KeyEvent::new(code, KeyModifiers::NONE), &tx);
        };
        press(&mut app, KeyCode::Char('c'));
        for ch in "subject".chars() {
            press(&mut app, KeyCode::Char(ch));
        }
        press(&mut app, KeyCode::Tab);
        assert_eq!(
            app.git_changes.input.as_ref().expect("dialog").focus,
            InputFocus::Body
        );
        for ch in "body".chars() {
            press(&mut app, KeyCode::Char(ch));
        }
        press(&mut app, KeyCode::Tab);
        press(&mut app, KeyCode::Char('!'));
        let input = app.git_changes.input.as_ref().expect("dialog");
        assert_eq!(input.input.text, "subject!");
        assert_eq!(input.body.as_ref().expect("body").text, "body");
    }

    #[test]
    fn a_commit_message_joins_the_subject_with_an_optional_body() {
        assert_eq!(
            join_commit_message("subject", "body").as_deref(),
            Some("subject\n\nbody")
        );
        assert_eq!(
            join_commit_message(" subject ", "  ").as_deref(),
            Some("subject"),
            "an empty body adds no blank paragraph"
        );
        assert_eq!(
            join_commit_message("   ", "body"),
            None,
            "no subject, nothing to commit"
        );
    }

    #[test]
    fn j_walks_the_merged_tree_in_path_order() {
        // One tree over every change: the rows follow their paths, not the
        // stage each file sits in.
        let mut app = app_with(vec![
            change("src/a.rs", Stage::Unstaged, 'M'),
            change("src/b.rs", Stage::Unstaged, 'M'),
            change("notes.md", Stage::Untracked, '?'),
        ]);
        app.focus_git_changes();
        let tx = tx();
        let press = |app: &mut App, code: char| {
            app.handle_git_changes_key(KeyEvent::new(KeyCode::Char(code), KeyModifiers::NONE), &tx);
        };

        // [0] `notes.md`, [1] `src/`, [2] `src/a.rs`, [3] `src/b.rs`.
        assert_eq!(app.git_changes.selected, 0, "the untracked file leads");
        press(&mut app, 'j');
        assert_eq!(app.git_changes.selected, 1, "the directory");
        press(&mut app, 'j');
        assert_eq!(app.git_changes.selected, 2, "the first unstaged file");
        press(&mut app, 'j');
        assert_eq!(app.git_changes.selected, 3, "the second unstaged file");
        let Some(ChangeRow::File { index, .. }) =
            app.git_changes.entries.get(app.git_changes.selected)
        else {
            panic!("j should land on a file");
        };
        assert_eq!(app.git_changes.changes[*index].stage, Stage::Unstaged);
        press(&mut app, 'j');
        assert_eq!(app.git_changes.selected, 3, "clamped at the last row");

        press(&mut app, 'k');
        assert_eq!(app.git_changes.selected, 2, "k walks back up the tree");
    }

    #[test]
    fn folding_a_directory_hides_its_files_and_keeps_the_cursor() {
        let mut app = app_with(vec![
            change("src/app/a.rs", Stage::Staged, 'A'),
            change("src/lib.rs", Stage::Staged, 'M'),
        ]);
        // `src/`, `app/`, `a.rs`, `lib.rs`
        assert_eq!(app.git_changes.entries.len(), 4);
        assert!(matches!(
            &app.git_changes.entries[0],
            ChangeRow::Dir { path, files: 2, .. } if path == "src"
        ));

        // Folding the nested `src/app` hides only its own file: `src/lib.rs`
        // sits beside it and stays visible.
        app.git_changes.selected = 1;
        app.toggle_git_changes_fold();
        // The folded directory keeps its own row: src/, app/, lib.rs.
        assert_eq!(app.git_changes.entries.len(), 3, "src/, app/, lib.rs");
        assert!(app.git_changes.folded.contains("src/app"));
        assert_eq!(
            app.git_changes.selected, 1,
            "the folded directory keeps the cursor"
        );

        app.toggle_git_changes_fold();
        assert_eq!(app.git_changes.entries.len(), 4, "unfolded again");
    }

    #[test]
    fn folding_a_top_directory_hides_everything_below_it() {
        let mut app = app_with(vec![
            change("src/app/a.rs", Stage::Staged, 'A'),
            change("src/lib.rs", Stage::Staged, 'M'),
        ]);
        app.git_changes.selected = 0;
        app.toggle_git_changes_fold();
        assert_eq!(app.git_changes.entries.len(), 1, "the folded src/ only");
        assert!(matches!(
            &app.git_changes.entries[0],
            ChangeRow::Dir { path, files: 2, .. } if path == "src"
        ));
    }

    #[test]
    fn folding_from_a_file_folds_the_directory_holding_it() {
        let mut app = app_with(vec![change("src/app/a.rs", Stage::Staged, 'A')]);
        app.git_changes.selected = 2;
        app.toggle_git_changes_fold();
        // `app/` folded, so `a.rs` is gone and the cursor sits on `app/`.
        assert_eq!(app.git_changes.entries.len(), 2);
        assert!(matches!(
            &app.git_changes.entries[1],
            ChangeRow::Dir { path, .. } if path == "src/app"
        ));
        assert_eq!(app.git_changes.selected, 1);
    }

    #[test]
    fn filter_keeps_only_matching_paths() {
        let mut app = app_with(vec![
            change("src/a.rs", Stage::Staged, 'A'),
            change("docs/b.md", Stage::Unstaged, 'M'),
        ]);
        app.git_changes.query = "b.md".into();
        app.rebuild_git_changes_rows();
        let paths: Vec<&str> = app
            .git_changes
            .entries
            .iter()
            .filter_map(|row| match row {
                ChangeRow::File { index, .. } => {
                    Some(app.git_changes.changes[*index].path.as_str())
                }
                _ => None,
            })
            .collect();
        assert_eq!(paths, vec!["docs/b.md"]);
        // The empty staged group is gone, not drawn as an empty header.
        assert_eq!(app.git_changes.entries.len(), 2, "docs/, b.md");
    }

    #[test]
    fn enter_opens_the_diff_and_i_returns_to_the_prompt() {
        let dir = std::env::temp_dir().join(format!(
            "eix-git-changes-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("notes.md"), "hello\nworld\n").unwrap();

        let mut app = app_with(vec![change("notes.md", Stage::Untracked, '?')]);
        app.git_changes.cwd = Some(dir.clone());
        app.focus_git_changes();
        let tx = tx();

        app.handle_git_changes_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
        // `Enter` on a file hands the panes a line cursor, lazygit's staging
        // view; `o` is what still opens the full text.
        assert!(app.git_changes.stage_view.is_some(), "line cursor opened");
        assert!(app.text_view.is_none(), "no overlay for a file");
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);
        assert!(app.git_changes.stage_view.is_none(), "Esc leaves the lines");
        assert!(app.focus == Focus::GitChanges, "Esc stays in the window");

        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::NONE), &tx);
        let view = app.text_view.as_ref().expect("diff overlay");
        assert_eq!(view.lines, vec!["+hello", "+world"]);

        // `i` in the working tree is lazygit's ignore-file, not the way out:
        // it writes the path into `.gitignore` and stays in the window.
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('i'), KeyModifiers::NONE), &tx);
        assert!(app.focus == Focus::GitChanges, "i no longer closes files");
        assert_eq!(
            std::fs::read_to_string(dir.join(".gitignore")).unwrap_or_default(),
            "notes.md\n"
        );
        assert!(app.status.contains("ignored notes.md"), "{}", app.status);

        // `q` is still the way back to the prompt.
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE), &tx);
        assert!(matches!(app.focus, Focus::Input));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tab_folds_inside_the_panel_and_space_never_starts_a_chord() {
        let mut app = app_with(vec![change("src/a.rs", Stage::Staged, 'A')]);
        app.git_changes.enabled = true;
        app.focus_git_changes();
        app.git_changes.selected = 1;
        let tx = tx();

        app.handle_git_changes_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE), &tx);
        assert!(!app.pending_leader, "Tab never starts a chord");
        assert!(app.git_changes.folded.contains("src"));

        app.handle_git_changes_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE), &tx);
        assert!(!app.git_changes.folded.contains("src"));

        // The window has no leader: `Space` does not arm a chord here, so it is
        // free to be the stage key instead of a prefix.
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
        assert!(
            !app.pending_leader,
            "the git window resolves every key itself"
        );
        assert!(!app.git_changes.folded.contains("src"));
    }

    #[test]
    fn esc_closes_the_panel_because_space_is_no_longer_a_chord() {
        let mut app = app_with(vec![change("src/a.rs", Stage::Staged, 'A')]);
        app.git_changes.enabled = true;
        app.focus_git_changes();
        let tx = tx();
        // A leftover leader chord must not close the window: the
        // leader belongs to the prompt, and Esc is the way out of here.
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE), &tx);
        assert!(app.git_changes.enabled, "no chord fires in here");
        assert!(!app.pending_leader);
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);
        assert!(
            matches!(app.focus, Focus::Input),
            "Esc hands the keys back, closing the window when it is full-frame"
        );
    }

    #[test]
    fn a_window_opened_from_normal_mode_closes_back_into_normal_mode() {
        let mut app = app_with(vec![change("src/a.rs", Stage::Staged, 'A')]);
        let tx = tx();
        app.input.enter_normal();

        app.toggle_git_changes();
        assert!(app.git_changes.enabled && app.git_changes.fullscreen);
        assert!(matches!(app.focus, Focus::GitChanges));

        // `Esc` closes the window; normal mode has to survive it, or the next
        // `j`/`dd` would be typed into the draft.
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);
        assert!(!app.git_changes.enabled, "the window closed");
        assert!(
            matches!(app.focus, Focus::Input),
            "the prompt takes the keys"
        );
        assert_eq!(app.input.mode(), Mode::Normal, "back in normal mode");

        // Opening from insert mode still lands in insert on the way back.
        app.input.enter_insert();
        app.toggle_git_changes();
        app.toggle_git_changes();
        assert_eq!(app.input.mode(), Mode::Insert);
    }

    #[test]
    fn a_pending_leader_is_dropped_inside_the_panel() {
        // A prefix armed outside must not fire a TUI action from in here.
        let mut app = App::new(None);
        app.git_changes.enabled = true;
        app.focus_git_changes();
        app.begin_leader();
        let tx = tx();
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE), &tx);
        assert!(app.git_changes.enabled, "the chord did not close the panel");
        assert!(!app.pending_leader);
    }

    #[test]
    fn tab_reaches_the_panel_through_the_global_key_dispatch() {
        // The panel is not exempt from global bindings: `Tab` has to survive
        // them and land on the fold, the way a real keypress does.
        let mut app = app_with(vec![change("src/a.rs", Stage::Staged, 'A')]);
        app.git_changes.enabled = true;
        app.focus_git_changes();
        app.git_changes.selected = 1;
        let tx = tx();

        app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE), &tx);
        assert!(app.git_changes.folded.contains("src"));
        assert!(matches!(app.focus, Focus::GitChanges), "focus stays put");
    }

    #[test]
    fn the_configured_position_decides_which_side_the_panel_takes() {
        let mut app = App::new(None);
        let area = Rect::new(0, 0, 120, 30);

        app.set_git_changes_layout(GitChangesPosition::Left, Some(40), None);
        app.set_git_changes_enabled(true);
        let (panel, panes) = app.git_changes_body_split(area).expect("left split");
        assert_eq!(panel.x, 0);
        assert_eq!(panel.width, 40);
        assert_eq!(panes.x, 40);

        app.set_git_changes_layout(GitChangesPosition::Right, Some(40), None);
        let (panel, panes) = app.git_changes_body_split(area).expect("right split");
        assert_eq!(panes.x, 0);
        assert_eq!(panel.x, 80);
        assert_eq!(panel.width, 40);
    }

    #[test]
    fn the_panel_hides_when_its_width_would_squeeze_the_panes() {
        let mut app = App::new(None);
        app.set_git_changes_layout(GitChangesPosition::Left, Some(40), None);
        app.set_git_changes_enabled(true);
        assert!(app
            .git_changes_body_split(Rect::new(0, 0, 76, 30))
            .is_some());
        assert!(app
            .git_changes_body_split(Rect::new(0, 0, 75, 30))
            .is_none());
        assert!(app
            .git_changes_body_split(Rect::new(0, 0, 120, 2))
            .is_none());
    }

    /// A scratch checkout with two untracked files, so the preview never has to
    /// shell out to `git`.
    fn preview_app() -> (App, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "eix-git-changes-preview-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/a.rs"), "fn a() {}\n").unwrap();
        std::fs::write(dir.join("notes.md"), "hello\n").unwrap();

        let mut app = app_with(vec![
            change("src/a.rs", Stage::Untracked, '?'),
            change("notes.md", Stage::Untracked, '?'),
        ]);
        app.git_changes.cwd = Some(dir.clone());
        // A disabled panel is not laid out at all, so the panes would never
        // hand their columns over.
        app.set_git_changes_enabled(true);
        app.git_changes.preview = None;
        app.focus_git_changes();
        (app, dir)
    }

    /// Lines the panes would draw for the current cursor.
    fn preview_lines(app: &mut App) -> Vec<String> {
        app.refresh_git_changes_preview();
        app.git_changes
            .preview
            .as_ref()
            .expect("preview")
            .view
            .lines
            .clone()
    }

    #[test]
    fn the_panes_preview_the_change_under_the_cursor() {
        let (mut app, dir) = preview_app();
        // The tree sorts by name: `notes.md`, `src/`, `src/a.rs`.
        assert_eq!(app.git_changes.entries.len(), 3);
        let tx = tx();

        // The cursor opens on `notes.md`, whose diff the panes show.
        app.refresh_git_changes_preview();
        assert_eq!(preview_lines(&mut app), vec!["+hello"]);

        // `j` onto `src/` splices every file under it into one diff.
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE), &tx);
        let lines = preview_lines(&mut app);
        assert_eq!(lines, vec!["── ? src/a.rs", "+fn a() {}"]);

        // And on into the file itself: the preview follows.
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE), &tx);
        assert_eq!(preview_lines(&mut app), vec!["+fn a() {}"]);

        // Coming back up restores the directory view.
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::NONE), &tx);
        let lines = preview_lines(&mut app);
        assert_eq!(lines, vec!["── ? src/a.rs", "+fn a() {}"]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_preview_is_only_drawn_while_the_panel_has_focus() {
        let mut app = App::new(None);
        app.set_git_changes_layout(GitChangesPosition::Left, Some(40), None);
        app.set_git_changes_enabled(true);
        assert!(
            !app.git_changes_preview_active(),
            "sessions while unfocused"
        );

        app.focus_git_changes();
        assert!(app.git_changes_preview_active(), "the panes preview git");

        let tx = tx();
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);
        assert!(matches!(app.focus, Focus::Input));
        assert!(
            !app.git_changes_preview_active(),
            "Esc brings sessions back"
        );
    }

    #[test]
    fn focusing_the_panel_replaces_the_panes_with_the_preview() {
        let (mut app, dir) = preview_app();
        app.views.push(SessionView::new(
            Session::new("s1", "session s1", "/tmp"),
            Vec::new(),
        ));
        app.connected = true;
        // Onto `src/a.rs`, the last row of the tree.
        app.git_changes.selected = 2;

        let backend = ratatui::backend::TestBackend::new(100, 20);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let buffer = terminal.backend().buffer();
        let mut screen = String::new();
        for y in 0..buffer.area.height {
            for x in 0..buffer.area.width {
                screen.push_str(buffer[(x, y)].symbol());
            }
            screen.push('\n');
        }
        assert!(screen.contains("+fn a() {}"), "preview body: {screen}");
        assert!(
            !screen.contains("session s1"),
            "the panes hand their columns to the preview: {screen}"
        );

        // `Esc` brings the session straight back, with no state to unwind.
        let tx = tx();
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let buffer = terminal.backend().buffer();
        let mut screen = String::new();
        for y in 0..buffer.area.height {
            for x in 0..buffer.area.width {
                screen.push_str(buffer[(x, y)].symbol());
            }
            screen.push('\n');
        }
        assert!(screen.contains("session s1"), "session restored: {screen}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_preview_is_built_once_per_cursor_move() {
        let (mut app, dir) = preview_app();
        // Onto `src/a.rs`.
        app.git_changes.selected = 2;
        assert_eq!(preview_lines(&mut app), vec!["+fn a() {}"]);

        // Editing the file between frames must not show up until the cursor
        // moves: a rebuild per frame would shell out to `git`/the filesystem
        // on every keystroke.
        std::fs::write(dir.join("src/a.rs"), "fn a() { changed }\n").unwrap();
        assert_eq!(
            preview_lines(&mut app),
            vec!["+fn a() {}"],
            "cached body is reused"
        );

        // Moving away and back rebuilds it.
        app.move_git_changes(-1);
        preview_lines(&mut app);
        app.move_git_changes(1);
        assert_eq!(
            preview_lines(&mut app),
            vec!["+fn a() { changed }"],
            "the cache is keyed by row"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn set_git_changes_layout_clamps_the_width() {
        let mut app = App::new(None);
        app.set_git_changes_layout(GitChangesPosition::Left, Some(4), None);
        assert_eq!(
            app.git_changes.width,
            Some(eix_core::GitChangesConfig::MIN_WIDTH)
        );
        app.set_git_changes_layout(GitChangesPosition::Left, Some(400), None);
        assert_eq!(
            app.git_changes.width,
            Some(eix_core::GitChangesConfig::MAX_WIDTH)
        );

        // The share is clamped to its own bounds, so a stale or hand-edited
        // value cannot squeeze the preview or starve the window.
        app.set_git_changes_layout(GitChangesPosition::Left, None, Some(1));
        assert_eq!(
            app.git_changes.percent,
            Some(eix_core::GitChangesConfig::MIN_PERCENT)
        );
        app.set_git_changes_layout(GitChangesPosition::Left, None, Some(99));
        assert_eq!(
            app.git_changes.percent,
            Some(eix_core::GitChangesConfig::MAX_PERCENT)
        );
    }

    #[test]
    fn the_configured_percent_replaces_the_default_share() {
        let mut app = App::new(None);
        app.set_git_changes_layout(GitChangesPosition::Left, None, Some(40));
        app.set_git_changes_enabled(true);

        let (panel, panes) = app
            .git_changes_body_split(Rect::new(0, 0, 200, 40))
            .expect("wide split");
        assert_eq!(panel.width, 80);
        assert_eq!(panes.width, 120);

        // The share follows the frame, and the full-frame window keeps it.
        app.git_changes.fullscreen = true;
        let (panel, panes) = app
            .git_changes_body_split(Rect::new(0, 0, 120, 40))
            .expect("full-frame split");
        assert_eq!(panel.width, 48);
        assert_eq!(panes.width, 72);

        // A pinned width still wins over the share.
        app.set_git_changes_layout(GitChangesPosition::Left, Some(30), Some(40));
        let (panel, _) = app
            .git_changes_body_split(Rect::new(0, 0, 200, 40))
            .expect("pinned split");
        assert_eq!(panel.width, 30);
    }

    #[test]
    fn the_unset_width_takes_25_percent_of_the_frame() {
        let mut app = App::new(None);
        app.set_git_changes_layout(GitChangesPosition::Left, None, None);
        app.set_git_changes_enabled(true);

        // 25% of the body, so the window reads as a sidebar on a wide terminal
        // instead of a second pane.
        let (panel, panes) = app
            .git_changes_body_split(Rect::new(0, 0, 200, 40))
            .expect("wide split");
        assert_eq!(panel.width, 50);
        assert_eq!(panes.width, 150);

        // The share scales with the frame instead of pinning one column count,
        // but never drops below the floor two segments need.
        let (panel, _) = app
            .git_changes_body_split(Rect::new(0, 0, 60, 40))
            .expect("narrow split");
        assert_eq!(panel.width, eix_core::GitChangesConfig::MIN_WIDTH);

        // The window opens the same split over the whole frame, so the edge
        // between the bands and the preview stays where the sidebar put it.
        app.git_changes.fullscreen = true;
        let (panel, panes) = app
            .git_changes_body_split(Rect::new(0, 0, 120, 40))
            .expect("full-frame split");
        assert_eq!(panel.width, 30);
        assert_eq!(panes.width, 90);
    }

    /// A scratch git checkout with one commit and one local branch.
    fn scratch_repo() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "eix-git-changes-panels-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let git = |args: &[&str]| {
            let ok = std::process::Command::new("git")
                .args(args)
                .current_dir(&dir)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@example.com")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@example.com")
                .output()
                .unwrap()
                .status
                .success();
            assert!(ok, "git {args:?} failed");
        };
        git(&["init", "-q", "-b", "main"]);
        std::fs::write(dir.join("a.txt"), "one\n").unwrap();
        git(&["add", "a.txt"]);
        git(&["commit", "-q", "-m", "first commit"]);
        dir
    }

    #[test]
    fn a_selected_diff_line_becomes_a_zero_context_patch() {
        let diff: Vec<String> = [
            "diff --git a/a.txt b/a.txt",
            "--- a/a.txt",
            "+++ b/a.txt",
            "@@ -1,3 +1,3 @@",
            " one",
            "-two",
            "+TWO",
            " three",
        ]
        .iter()
        .map(|line| line.to_string())
        .collect();

        // The `+TWO` line, picked on its own: the headers are kept and the hunk
        // starts where the remaining context starts, so the insertion lands in
        // front of ` three` without dragging the `-two` the cursor skipped.
        let (count, patch) = line_patch(&diff, 6..=6).expect("a patch");
        assert_eq!(count, 1);
        assert_eq!(
            patch,
            concat!(
                "diff --git a/a.txt b/a.txt\n",
                "--- a/a.txt\n",
                "+++ b/a.txt\n",
                "@@ -3,1 +2,2 @@\n",
                "+TWO\n",
                " three\n"
            )
        );

        // Both halves picked together stay one replacement; the context the
        // cursor did not need is kept because it still has to match.
        let (count, patch) = line_patch(&diff, 5..=6).expect("a patch");
        assert_eq!(count, 2);
        assert_eq!(
            patch,
            concat!(
                "diff --git a/a.txt b/a.txt\n",
                "--- a/a.txt\n",
                "+++ b/a.txt\n",
                "@@ -1,3 +1,3 @@\n",
                " one\n",
                "-two\n",
                "+TWO\n",
                " three\n"
            )
        );

        // A context line carries no change, so there is nothing to stage.
        assert!(line_patch(&diff, 4..=4).is_none());
        // Neither does a selection that never touches the hunk.
        assert!(line_patch(&diff, 0..=0).is_none());
    }

    #[test]
    fn s_in_the_line_cursor_stages_only_that_line() {
        let dir = scratch_repo();
        let base: String = (1..=40).map(|index| format!("line{index}\n")).collect();
        std::fs::write(dir.join("a.txt"), &base).unwrap();
        let git = |args: &[&str]| {
            let ok = std::process::Command::new("git")
                .args(args)
                .current_dir(&dir)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@example.com")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@example.com")
                .output()
                .unwrap()
                .status
                .success();
            assert!(ok, "git {args:?} failed");
        };
        git(&["commit", "-qam", "base"]);
        // Two changes far enough apart to land in two hunks.
        std::fs::write(
            dir.join("a.txt"),
            base.replace("line3\n", "line3 changed\n")
                .replace("line30\n", "line30 changed\n"),
        )
        .unwrap();

        let mut app = App::new(None);
        app.git_changes.cwd = Some(dir.clone());
        app.git_changes.changes = scan_changes(&dir).changes;
        app.rebuild_git_changes_rows();
        app.git_changes.enabled = true;
        app.focus_git_changes();
        let tx = tx();
        app.git_changes.selected = app
            .git_changes
            .entries
            .iter()
            .position(|row| matches!(row, ChangeRow::File { .. }))
            .expect("the changed file");

        app.handle_git_changes_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
        let mut view = app.git_changes.stage_view.take().expect("line cursor");
        view.cursor = app
            .git_changes
            .preview
            .as_ref()
            .expect("preview")
            .view
            .lines
            .iter()
            .position(|line| line == "+line3 changed")
            .expect("the first hunk's addition");
        app.git_changes.stage_view = Some(view);
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE), &tx);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while app.git_changes.op.is_some() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
            app.refresh_git_changes();
        }
        assert!(app.git_changes.op.is_none(), "the apply finished");

        let staged = git_capture(&dir, &["diff", "--cached", "--", "a.txt"]).expect("staged diff");
        assert!(staged.contains("+line3 changed"), "{staged}");
        assert!(
            !staged.contains("line30 changed"),
            "the other hunk stays unstaged: {staged}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn branches_and_commits_are_scanned_from_the_checkout() {
        let dir = scratch_repo();
        let scan = scan_changes(&dir);
        assert!(scan.changes.is_empty(), "a fresh commit leaves no changes");
        assert_eq!(scan.branches.len(), 1);
        assert!(scan.branches[0].current, "the checked-out branch leads");
        assert_eq!(scan.branches[0].name, "main");
        assert_eq!(scan.commits.len(), 1);
        assert_eq!(scan.commits[0].subject, "first commit");
        assert!(scan.commits[0].short.len() >= 7);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn track_reports_the_ahead_and_behind_counts() {
        assert_eq!(parse_track("[ahead 2, behind 1]"), (2, 1));
        assert_eq!(parse_track("[ahead 3]"), (3, 0));
        assert_eq!(parse_track("[gone]"), (0, 0));
        assert_eq!(parse_track(""), (0, 0));
    }

    #[test]
    fn number_keys_and_brackets_switch_panels() {
        let mut app = app_with(vec![change("a.txt", Stage::Unstaged, 'M')]);
        app.focus_git_changes();
        let tx = tx();
        let press = |app: &mut App, code: KeyCode| {
            app.handle_git_changes_key(KeyEvent::new(code, KeyModifiers::NONE), &tx);
        };
        // `2` is the worktrees band now that it stands on its own.
        press(&mut app, KeyCode::Char('2'));
        assert_eq!(app.git_changes.panel, Panel::Worktrees);
        press(&mut app, KeyCode::Char('3'));
        assert_eq!(app.git_changes.panel, Panel::Branches);
        // `]`/`[` stay inside the band they were pressed in.
        press(&mut app, KeyCode::Char(']'));
        assert_eq!(app.git_changes.panel, Panel::RemoteBranches);
        press(&mut app, KeyCode::Char(']'));
        assert_eq!(app.git_changes.panel, Panel::Tags);
        press(&mut app, KeyCode::Char('['));
        assert_eq!(app.git_changes.panel, Panel::RemoteBranches);
        press(&mut app, KeyCode::Char('['));
        assert_eq!(app.git_changes.panel, Panel::Branches);
        // `h`/`l` step between the bands themselves and wrap around, with the
        // stash band last now that it has one of its own.
        press(&mut app, KeyCode::Char('l'));
        assert_eq!(app.git_changes.panel, Panel::Commits);
        press(&mut app, KeyCode::Char('l'));
        assert_eq!(app.git_changes.panel, Panel::Stash);
        press(&mut app, KeyCode::Char('l'));
        assert_eq!(app.git_changes.panel, Panel::Files);
        press(&mut app, KeyCode::Char('h'));
        assert_eq!(app.git_changes.panel, Panel::Stash);
        press(&mut app, KeyCode::Char('h'));
        assert_eq!(app.git_changes.panel, Panel::Commits);
        press(&mut app, KeyCode::Char('h'));
        assert_eq!(app.git_changes.panel, Panel::Branches);
        // `4` returns to the bottom band with the panel it last showed.
        press(&mut app, KeyCode::Char('4'));
        assert_eq!(app.git_changes.panel, Panel::Commits);
        assert_eq!(
            app.git_changes.band[Section::Bottom.index()],
            Panel::Commits
        );
        press(&mut app, KeyCode::Char('1'));
        assert_eq!(app.git_changes.panel, Panel::Files);
    }

    #[test]
    fn bands_keep_the_panel_each_one_last_showed() {
        let mut app = app_with(Vec::new());
        app.focus_git_changes();
        app.select_panel(Panel::Reflog);
        assert_eq!(app.git_changes.band[Section::Bottom.index()], Panel::Reflog);
        app.select_section(Section::Top);
        assert_eq!(app.git_changes.panel, Panel::Files);
        // The bottom band still shows reflog while the top band has focus.
        assert_eq!(app.git_changes.shown(Section::Bottom), Panel::Reflog);
        app.select_section(Section::Bottom);
        assert_eq!(app.git_changes.panel, Panel::Reflog);
    }

    /// Each panel keeps its own cursor: leaving and coming back lands where the
    /// panel was left. A saved row can fall off the end of a list that shrank in
    /// the meantime, so it is clamped rather than trusted.
    #[test]
    fn switching_panels_remembers_where_each_one_was_left() {
        // Two files, so the files cursor has somewhere to move to.
        let mut app = app_with(vec![
            change("a.txt", Stage::Unstaged, 'M'),
            change("b.txt", Stage::Unstaged, 'M'),
        ]);
        app.git_changes.branch_rows = (0..5)
            .map(|index| BranchRow {
                name: format!("b{index}"),
                ..BranchRow::default()
            })
            .collect();
        app.git_changes.commit_rows = (0..9)
            .map(|index| CommitRow {
                hash: format!("h{index}"),
                short: format!("h{index}"),
                ..CommitRow::default()
            })
            .collect();
        app.focus_git_changes();

        // Walk two rows into the branches list, then away and back.
        app.select_panel(Panel::Branches);
        app.move_panel(2);
        let left_at = app.git_changes.cursor(Panel::Branches).selected;
        assert_eq!(left_at, 2);
        app.select_panel(Panel::Commits);
        app.jump_panel(true);
        assert!(app.git_changes.cursor(Panel::Commits).selected > 0);
        app.select_panel(Panel::Branches);
        assert_eq!(
            app.git_changes.cursor(Panel::Branches).selected,
            left_at,
            "the panel resumes where it was left"
        );

        // The commit list kept its own end-of-list cursor in the meantime.
        let commits_at = 8;
        app.select_panel(Panel::Commits);
        assert_eq!(app.git_changes.cursor(Panel::Commits).selected, commits_at);

        // `1`–`5` go through the same restore, so the files cursor survives a
        // trip to another band.
        app.select_panel(Panel::Files);
        app.move_panel(1);
        assert_eq!(app.git_changes.selected, 1);
        app.select_panel(Panel::Commits);
        app.select_section(Section::Top);
        assert_eq!(app.git_changes.panel, Panel::Files);
        assert_eq!(app.git_changes.selected, 1, "files resumed its own row");

        // A list that shrank under a saved cursor is clamped on the way back.
        app.select_panel(Panel::Branches);
        assert_eq!(app.git_changes.cursor(Panel::Branches).selected, 2);
        app.git_changes.branch_rows.truncate(1);
        app.select_panel(Panel::Commits);
        app.select_panel(Panel::Branches);
        assert_eq!(
            app.git_changes.cursor(Panel::Branches).selected,
            0,
            "a shortened list pulls the cursor back to its last row"
        );
    }

    #[test]
    fn reopening_the_window_puts_every_band_back_on_its_first_tab() {
        let mut app = app_with(vec![change("a.txt", Stage::Unstaged, 'M')]);
        app.toggle_git_changes();

        // Leave the bands on other tabs, the way a session of `]`, `h`/`l` and
        // `1`–`5` would.
        app.select_panel(Panel::Submodules);
        app.select_panel(Panel::Worktrees);
        app.select_panel(Panel::Tags);
        // Selecting the stash moves the focus there, so the bottom band keeps
        // `commits` and the stash band is the one that changes.
        app.select_panel(Panel::Stash);
        assert_eq!(
            app.git_changes.band,
            [
                Panel::Submodules,
                Panel::Worktrees,
                Panel::Tags,
                Panel::Commits,
                Panel::Stash
            ]
        );

        app.toggle_git_changes();
        assert!(!app.git_changes.enabled, "the window closed");
        app.toggle_git_changes();
        assert!(app.git_changes.enabled && app.git_changes.fullscreen);

        // A fresh window forgets where the last one was left: every band starts
        // on its first tab and the keys land on `files`.
        assert_eq!(
            app.git_changes.band,
            [
                Panel::Files,
                Panel::Worktrees,
                Panel::Branches,
                Panel::Commits,
                Panel::Stash
            ]
        );
        assert_eq!(app.git_changes.panel, Panel::Files);
        assert_eq!(app.git_changes.shown(Section::Middle), Panel::Branches);
        assert_eq!(app.git_changes.shown(Section::Bottom), Panel::Commits);
    }

    #[test]
    fn the_bands_keep_fixed_shares() {
        // 40 / 15 / 10 / 30 / 5, fixed: the shares never follow the cursor.
        // Worktrees own a band, so they hold a share instead of a tab slot.
        // Every band is a box now, so the floor is three rows and the tallest
        // band lends the stash one to clear it.
        assert_eq!(band_heights(40, false), [15, 6, 4, 12, 3]);
        assert_eq!(band_heights(100, false), [40, 15, 10, 30, 5]);
        // Too short for five usable bands: the taller ones give rows up, and a
        // body this small leaves the last band nothing.
        assert_eq!(band_heights(4, false), [2, 1, 0, 1, 0]);
        // Focusing the stash hands it the largest share, so its entries get
        // room while the other bands stay as a glance.
        let focused = band_heights(100, true);
        assert_eq!(focused, [20, 10, 10, 20, 40]);
        for available in 0..200 {
            assert_eq!(
                band_heights(available, false).iter().sum::<usize>(),
                available,
                "every row is used at {available}"
            );
        }
    }

    #[test]
    fn every_band_is_drawn_as_its_own_box() {
        let mut app = app_with(vec![change("a.txt", Stage::Unstaged, 'M')]);
        app.focus_git_changes();
        let backend = ratatui::backend::TestBackend::new(80, 30);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        let area = Rect::new(0, 0, 80, 30);
        terminal
            .draw(|frame| app.draw_git_changes(frame, area))
            .unwrap();
        let areas = app.git_changes.section_areas;

        // Each band owns its border rows, so neighbouring boxes touch: the last
        // row of one is the first row of the next, and no gap is reserved.
        for pair in areas.windows(2) {
            let (above, below) = (pair[0], pair[1]);
            assert!(above.height > 0 && below.height > 0, "{areas:?}");
            assert_eq!(
                below.y,
                above.y + above.height,
                "the boxes stack without a gap in {areas:?}"
            );
            assert!(below.height >= 3, "a box needs both borders: {areas:?}");
        }

        // The frame is really drawn: the band's own top and bottom rows carry a
        // corner and the side borders carry a vertical.
        let buffer = terminal.backend().buffer();
        for band in areas.iter().filter(|band| band.height > 0) {
            let top: String = (band.x..band.x + band.width)
                .map(|x| buffer[(x, band.y)].symbol())
                .collect();
            assert!(top.starts_with('╭'), "top-left corner drawn: {top:?}");
            assert!(top.ends_with('╮'), "top-right corner drawn: {top:?}");
            assert_eq!(
                buffer[(band.x, band.y + 1)].symbol(),
                glyphs::current().vrule
            );
            assert_eq!(
                buffer[(band.x + band.width - 1, band.y + 1)].symbol(),
                glyphs::current().vrule
            );
        }
    }

    #[test]
    fn confirm_and_filter_are_dialogs_that_never_move_the_bands() {
        let mut app = app_with(vec![change("a.txt", Stage::Unstaged, 'M')]);
        // `draw` only lays the window out when it is on screen, so the test has
        // to turn it on: otherwise the bands are never drawn and the assertion
        // below would hold no matter what the prompt did.
        app.git_changes.enabled = true;
        app.git_changes.fullscreen = true;
        app.focus_git_changes();
        let backend = ratatui::backend::TestBackend::new(60, 20);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let plain = app.git_changes.section_areas;
        assert!(plain[0].height > plain[1].height, "files get the most room");

        // The question is a dialog over the window, not a row of the panel, so
        // the bands keep every row they had.
        app.git_changes.confirm = Some(GitChangesConfirm {
            summary: "discard a.txt".into(),
            args: Vec::new(),
            then: Vec::new(),
        });
        terminal.draw(|frame| app.draw(frame)).unwrap();
        assert_eq!(
            app.git_changes.section_areas, plain,
            "confirm keeps the bands"
        );
        let screen = screen_of(&terminal);
        let lines: Vec<&str> = screen.lines().collect();
        let title = lines
            .iter()
            .position(|line| line.contains("╭ confirm"))
            .unwrap_or_else(|| panic!("a titled dialog: {screen}"));
        assert!(
            screen.contains("Enter confirms"),
            "the dialog carries its own hint: {screen}"
        );
        assert!(
            lines[title + 1].contains("discard a.txt"),
            "the question sits in the dialog body: {screen}"
        );

        app.git_changes.confirm = None;
        app.git_changes.filtering = true;
        app.git_changes.query = "src".into();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        assert_eq!(
            app.git_changes.section_areas, plain,
            "filter keeps the bands"
        );
        let screen = screen_of(&terminal);
        let lines: Vec<&str> = screen.lines().collect();
        let title = lines
            .iter()
            .position(|line| line.contains("╭ filter"))
            .unwrap_or_else(|| panic!("a titled dialog: {screen}"));
        // The dialog's title says what is being typed, so the input row itself
        // carries the text alone: no prompt glyph in front of it.
        let body = lines[title + 1];
        let index = body
            .find("src")
            .unwrap_or_else(|| panic!("the typed text is in the dialog: {body:?}"));
        assert!(!body[..index].ends_with('/'), "no prompt glyph: {body:?}");
    }

    /// Every dialog collects its text in the body, with the title and the hint
    /// saying what is being typed: no prompt glyph in front of the answer.
    #[test]
    fn git_input_dialogs_type_without_a_prompt_glyph() {
        let cases: [(GitChangesInputKind, &str, &str); 12] = [
            (GitChangesInputKind::Commit, "╭ commit", "a subject"),
            (GitChangesInputKind::Amend, "╭ amend", "a subject"),
            (GitChangesInputKind::NewBranch, "╭ new branch", "feat/x"),
            (
                GitChangesInputKind::RenameBranch,
                "╭ rename branch",
                "feat/y",
            ),
            (GitChangesInputKind::NewWorktree, "╭ new worktree", "../wt"),
            (GitChangesInputKind::Stash, "╭ stash", "a message"),
            (GitChangesInputKind::NewTag, "╭ new tag", "v1.0.0"),
            (GitChangesInputKind::Reword, "╭ reword", "a subject"),
            (
                GitChangesInputKind::CheckoutByName,
                "╭ checkout by name",
                "main",
            ),
            (
                GitChangesInputKind::SetUpstream,
                "╭ set upstream",
                "origin/main",
            ),
            (GitChangesInputKind::PushTag, "╭ push tag", "origin"),
            (
                GitChangesInputKind::MoveToNewBranch,
                "╭ move to a new branch",
                "feat/z",
            ),
        ];
        let mut app = app_with(vec![change("a.txt", Stage::Staged, 'A')]);
        app.git_changes.enabled = true;
        app.git_changes.fullscreen = true;
        app.focus_git_changes();
        let backend = ratatui::backend::TestBackend::new(80, 24);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        for (kind, title, text) in cases {
            // The dialogs are built with the prompt glyph the panel used to
            // draw; rendering is what drops it, so the test sets the same state.
            let mut input = CmdLine::new('>');
            input.insert_str(text);
            app.git_changes.input = Some(GitChangesInput::new(kind, input));
            terminal.draw(|frame| app.draw(frame)).unwrap();
            let screen = screen_of(&terminal);
            assert_no_glyph_before(dialog_row(&screen, title, 1), text);
        }
        // A commit message has a second line; it drops the glyph too.
        let mut commit = GitChangesInput::new(GitChangesInputKind::Commit, {
            let mut line = CmdLine::new('>');
            line.insert_str("subject");
            line
        });
        commit
            .body
            .as_mut()
            .expect("a commit message has a body line")
            .insert_str("a description");
        app.git_changes.input = Some(commit);
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let screen = screen_of(&terminal);
        assert_no_glyph_before(dialog_row(&screen, "╭ commit", 3), "a description");
    }

    #[test]
    fn a_short_panel_never_pulls_the_bands_below_it_up() {
        let mut app = app_with(vec![change("a.txt", Stage::Unstaged, 'M')]);
        app.focus_git_changes();
        let backend = ratatui::backend::TestBackend::new(60, 20);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        let area = Rect::new(0, 0, 40, 20);
        terminal
            .draw(|frame| app.draw_git_changes(frame, area))
            .unwrap();
        let plain = app.git_changes.section_areas;

        // Every panel owns the same band rectangle whether it has rows or not:
        // a one-row worktrees list must not lift branches/commits. The stash is
        // the one exception, because focusing it deliberately grows its band.
        for panel in Panel::ALL
            .into_iter()
            .filter(|panel| *panel != Panel::Stash)
        {
            app.select_panel(panel);
            terminal
                .draw(|frame| app.draw_git_changes(frame, area))
                .unwrap();
            assert_eq!(
                app.git_changes.section_areas, plain,
                "{panel:?} moved the bands"
            );
        }

        // Focusing the stash is the intended exception: its band grows and the
        // bands above it give rows up.
        app.select_panel(Panel::Stash);
        terminal
            .draw(|frame| app.draw_git_changes(frame, area))
            .unwrap();
        let grown = app.git_changes.section_areas[Section::Stash.index()].height;
        assert!(
            grown > plain[Section::Stash.index()].height,
            "the focused stash band grows: {grown} vs {}",
            plain[Section::Stash.index()].height
        );
    }

    #[test]
    fn j_and_k_move_within_the_visible_panel_only() {
        let mut app = app_with(vec![
            change("a.txt", Stage::Unstaged, 'M'),
            change("b.txt", Stage::Unstaged, 'M'),
        ]);
        app.git_changes.branch_rows = (0..3)
            .map(|index| BranchRow {
                name: format!("b{index}"),
                ..BranchRow::default()
            })
            .collect();
        app.focus_git_changes();
        app.select_panel(Panel::Branches);
        let tx = tx();
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE), &tx);
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE), &tx);
        let branch_cursor = |app: &App| app.git_changes.cursor(Panel::Branches).selected;
        assert_eq!(branch_cursor(&app), 2, "clamped at the last branch");
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('>'), KeyModifiers::NONE), &tx);
        assert_eq!(branch_cursor(&app), 2);
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('<'), KeyModifiers::NONE), &tx);
        assert_eq!(branch_cursor(&app), 0);
        assert_eq!(app.git_changes.selected, 0, "files kept their own cursor");
    }

    #[test]
    fn discard_asks_before_touching_the_worktree() {
        let mut app = app_with(vec![change("a.txt", Stage::Unstaged, 'M')]);
        app.focus_git_changes();
        let tx = tx();
        // `x` is lazygit's confirmDiscard: it asks, then acts on the selection.
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE), &tx);
        let confirm = app.git_changes.confirm.as_ref().expect("a prompt");
        assert_eq!(confirm.args, vec!["checkout", "--", "a.txt"]);
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE), &tx);
        assert!(app.git_changes.confirm.is_none(), "n cancels");
        assert!(app.git_changes.op.is_none(), "nothing ran");
    }

    /// `d` is the menu, and its `x` entry is the same discard `x` performs.
    #[test]
    fn d_opens_the_discard_menu_that_x_selects_from() {
        let mut app = app_with(vec![change("a.txt", Stage::Unstaged, 'M')]);
        app.focus_git_changes();
        let tx = tx();
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE), &tx);
        let menu = app.git_changes.menu.as_ref().expect("d opens a menu");
        assert_eq!(menu.title, "discard changes");
        let keys: Vec<char> = menu.items.iter().map(|item| item.key).collect();
        assert_eq!(keys, vec!['x', 'u'], "lazygit's two entries");
        assert!(
            app.git_changes.confirm.is_none(),
            "the menu asks before the dialog does"
        );

        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE), &tx);
        let confirm = app.git_changes.confirm.as_ref().expect("a prompt");
        assert_eq!(confirm.args, vec!["checkout", "--", "a.txt"]);
    }

    /// `S` is lazygit's stash menu: five forms, and `s` stays the plain
    /// stash-all shortcut. The staged form only appears when something is
    /// staged, since git refuses to stash an empty index.
    #[test]
    fn s_opens_the_stash_menu_and_each_entry_asks_for_a_message() {
        let mut app = app_with(vec![
            change("a.txt", Stage::Unstaged, 'M'),
            change("b.txt", Stage::Staged, 'M'),
        ]);
        app.focus_git_changes();
        let tx = tx();
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('S'), KeyModifiers::NONE), &tx);
        let menu = app.git_changes.menu.as_ref().expect("S opens a menu");
        assert_eq!(menu.title, "stash options");
        let keys: Vec<char> = menu.items.iter().map(|item| item.key).collect();
        assert_eq!(keys, vec!['a', 'i', 'U', 's', 'u'], "lazygit's five forms");

        // Picking one opens the message dialog, remembering the form so the
        // dialog's Enter runs that form and not a fixed one.
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('i'), KeyModifiers::NONE), &tx);
        let input = app.git_changes.input.as_ref().expect("a message dialog");
        assert_eq!(input.kind, GitChangesInputKind::Stash);
        assert_eq!(app.git_changes.stash_kind, Some(StashKind::KeepIndex));
        assert!(app.status.contains("keep the index"), "{}", app.status);
    }

    /// Without a staged change git would refuse the staged form, so that entry
    /// is greyed with a reason rather than hidden: the menu still lists every
    /// form, the way lazygit disables instead of dropping entries.
    #[test]
    fn the_stash_menu_greys_the_staged_form_when_nothing_is_staged() {
        let mut app = app_with(vec![change("a.txt", Stage::Unstaged, 'M')]);
        app.focus_git_changes();
        let tx = tx();
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('S'), KeyModifiers::NONE), &tx);
        let menu = app.git_changes.menu.as_ref().expect("S opens a menu");
        let keys: Vec<char> = menu.items.iter().map(|item| item.key).collect();
        assert_eq!(
            keys,
            vec!['a', 'i', 'U', 's', 'u'],
            "all five forms present"
        );
        assert!(menu.items[0].disabled.is_none(), "stash-all still works");
        assert!(
            menu.items[3].disabled.is_some(),
            "the staged form is greyed: git will not stash an empty index"
        );
        assert!(
            menu.items[4].disabled.is_none(),
            "the unstaged form degrades to a plain stash, so it stays usable"
        );

        // Picking a greyed one reports the reason and keeps the menu open.
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE), &tx);
        assert!(app.status.contains("nothing staged"), "{}", app.status);
        assert!(
            app.git_changes.menu.is_some(),
            "a disabled pick leaves the menu up"
        );
        assert!(
            app.git_changes.input.is_none(),
            "no dialog opened for a disabled entry"
        );
    }

    /// `M` in the working tree is lazygit's merge-conflict menu; a file git
    /// does not report as conflicted has nothing to settle.
    #[test]
    fn capital_m_offers_the_merge_menu_only_for_a_conflicted_file() {
        let mut app = app_with(vec![change("f.txt", Stage::Unstaged, 'U')]);
        app.focus_git_changes();
        let tx = tx();
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('M'), KeyModifiers::NONE), &tx);
        let menu = app.git_changes.menu.as_ref().expect("M opens the menu");
        assert_eq!(menu.title, "resolve f.txt");
        let keys: Vec<char> = menu.items.iter().map(|item| item.key).collect();
        assert_eq!(keys, vec!['c', 'i', 'b', 'm'], "lazygit's four entries");

        let mut app = app_with(vec![change("a.txt", Stage::Unstaged, 'M')]);
        app.focus_git_changes();
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('M'), KeyModifiers::NONE), &tx);
        assert!(app.git_changes.menu.is_none(), "no conflict, no menu");
        assert!(app.status.contains("no conflict"), "{}", app.status);
    }

    /// `--union` drops the conflict markers, keeps both sides in file order, and
    /// stages the result so git counts the file settled.
    #[test]
    fn resolving_a_conflict_keeps_both_sides_and_stages_the_file() {
        let dir = scratch_repo();
        let run = |args: &[&str]| {
            let ok = std::process::Command::new("git")
                .args(args)
                .current_dir(&dir)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@example.com")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@example.com")
                .output()
                .unwrap()
                .status
                .success();
            assert!(ok, "git {args:?} failed");
        };
        // Two branches that rewrite the same line, then a merge that conflicts.
        run(&["switch", "-q", "-c", "other"]);
        std::fs::write(dir.join("a.txt"), "other\n").unwrap();
        run(&["commit", "-qam", "other"]);
        run(&["switch", "-q", "main"]);
        std::fs::write(dir.join("a.txt"), "main\n").unwrap();
        run(&["commit", "-qam", "main"]);
        let _ = std::process::Command::new("git")
            .args(["merge", "other"])
            .current_dir(&dir)
            .output();
        assert!(
            git_capture(&dir, &["diff", "--name-only", "--diff-filter=U"])
                .is_some_and(|text| text.contains("a.txt")),
            "the fixture must be conflicted"
        );

        let mut app = app_with(vec![change("a.txt", Stage::Unstaged, 'U')]);
        app.git_changes.cwd = Some(dir.clone());
        app.focus_git_changes();
        let tx = tx();
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('M'), KeyModifiers::NONE), &tx);
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::NONE), &tx);
        // The add runs off-thread; wait for it the way `tick` would.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while app.git_changes.op.is_some() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
            app.refresh_git_changes();
        }

        let merged = std::fs::read_to_string(dir.join("a.txt")).unwrap();
        assert!(
            merged.contains("main") && merged.contains("other"),
            "both sides survive: {merged}"
        );
        assert!(!merged.contains("<<<<<<<"), "no markers: {merged}");
        assert!(
            git_capture(&dir, &["diff", "--name-only", "--diff-filter=U"])
                .is_some_and(|text| text.trim().is_empty()),
            "the file is staged, so nothing is left conflicted"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The dialog says `Enter confirms`, so `Enter` has to start the write the
    /// same way `y` does. Asserting the op started proves the key reached the
    /// confirmation instead of being swallowed earlier in `handle_key`.
    #[test]
    fn enter_confirms_the_dialog_like_y() {
        let mut app = app_with(vec![change("a.txt", Stage::Unstaged, 'M')]);
        app.git_changes.cwd = Some(std::path::PathBuf::from("/tmp/eix-enter-confirm"));
        app.focus_git_changes();
        let tx = tx();
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE), &tx);
        assert!(app.git_changes.confirm.is_some(), "x asks first");

        // Routed the way the event loop routes it, not straight into the git
        // window's handler: that is where a key can go missing.
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
        assert!(
            app.git_changes.op.is_some(),
            "Enter confirmed and started the write: {}",
            app.status
        );
    }

    /// A menu taller than the window scrolls instead of disappearing. It owns
    /// the keys either way, so a popup that drew nothing would swallow input
    /// with nothing on screen to explain it.
    #[test]
    fn a_menu_taller_than_the_window_scrolls_instead_of_vanishing() {
        let mut app = app_with(vec![change("a.txt", Stage::Unstaged, 'M')]);
        app.git_changes.enabled = true;
        app.git_changes.fullscreen = true;
        app.focus_git_changes();
        // `D` opens the seven-entry reset menu; eight rows cannot hold it.
        let tx = tx();
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('D'), KeyModifiers::NONE), &tx);
        assert_eq!(
            app.git_changes.menu.as_ref().map(|menu| menu.items.len()),
            Some(7)
        );

        let backend = ratatui::backend::TestBackend::new(80, 8);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let screen = screen_of(&terminal);
        assert!(screen.contains("nuke working tree"), "first row: {screen}");
        assert!(
            !screen.contains("hard reset"),
            "later rows wait below the fold: {screen}"
        );

        // Walking down scrolls the window rather than moving the cursor off it.
        for _ in 0..6 {
            app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE), &tx);
            terminal.draw(|frame| app.draw(frame)).unwrap();
        }
        let screen = screen_of(&terminal);
        assert!(
            screen.contains("hard reset"),
            "scrolled to the end: {screen}"
        );
        assert!(
            !screen.contains("nuke working tree"),
            "the first row has scrolled away: {screen}"
        );
    }

    #[test]
    fn commit_history_keys_rewrite_squash_drop_pick_and_amend() {
        let dir = scratch_repo();
        std::fs::write(dir.join("b.txt"), "two\n").unwrap();
        let git = |args: &[&str]| {
            assert!(
                std::process::Command::new("git")
                    .args(args)
                    .current_dir(&dir)
                    .env("GIT_AUTHOR_NAME", "t")
                    .env("GIT_AUTHOR_EMAIL", "t@example.com")
                    .env("GIT_COMMITTER_NAME", "t")
                    .env("GIT_COMMITTER_EMAIL", "t@example.com")
                    .output()
                    .unwrap()
                    .status
                    .success(),
                "git {args:?} failed"
            );
        };
        git(&["add", "b.txt"]);
        git(&["commit", "-q", "-m", "second commit"]);
        let top = git_capture(&dir, &["rev-parse", "HEAD"])
            .unwrap()
            .trim()
            .to_string();
        let below = git_capture(&dir, &["rev-parse", "HEAD~1"])
            .unwrap()
            .trim()
            .to_string();

        let mut app = app_with(Vec::new());
        app.git_changes.cwd = Some(dir.clone());
        app.git_changes.commit_rows = vec![
            CommitRow {
                hash: top.clone(),
                short: top[..7].to_string(),
                ..CommitRow::default()
            },
            CommitRow {
                hash: below.clone(),
                short: below[..7].to_string(),
                ..CommitRow::default()
            },
        ];
        app.focus_git_changes();
        app.select_panel(Panel::Commits);
        let tx = tx();

        // `s` builds the folded commit and asks before replaying the rest.
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE), &tx);
        let confirm = app
            .git_changes
            .confirm
            .as_ref()
            .unwrap_or_else(|| panic!("a squash prompt: {}", app.status));
        assert_eq!(
            confirm.args[0..2],
            ["rebase", "--onto"],
            "{:?}",
            confirm.args
        );
        assert_eq!(
            confirm.args[3], top,
            "everything above the folded commit is replayed"
        );
        assert!(confirm.summary.contains("squash"), "{}", confirm.summary);
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE), &tx);
        assert!(app.git_changes.op.is_none(), "n cancels the squash");

        // `f` folds the same way but keeps only the message below it.
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::NONE), &tx);
        let confirm = app.git_changes.confirm.as_ref().expect("a fixup prompt");
        assert!(confirm.summary.contains("fixup"), "{}", confirm.summary);
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE), &tx);

        // `d` replays the commits after it onto its parent.
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE), &tx);
        let confirm = app.git_changes.confirm.as_ref().expect("a drop prompt");
        assert_eq!(
            confirm.args,
            vec!["rebase", "--onto", &format!("{top}~"), &top],
            "the dropped commit is excluded by replaying onto its parent"
        );
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE), &tx);
        assert!(app.git_changes.op.is_none(), "n cancels the drop");

        // `A` needs staged changes, and says so instead of amending nothing.
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('A'), KeyModifiers::NONE), &tx);
        assert!(app.git_changes.confirm.is_none());
        assert!(app.status.contains("nothing staged"), "{}", app.status);

        // `p` cherry-picks without a prompt: it only adds a commit.
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::NONE), &tx);
        assert!(app.git_changes.op.is_some(), "the cherry-pick started");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn minus_and_equals_fold_and_unfold_the_whole_tree() {
        let mut app = app_with(vec![
            change("src/deep/a.rs", Stage::Unstaged, 'M'),
            change("notes.md", Stage::Untracked, '?'),
        ]);
        let expanded = app.git_changes.entries.len();
        app.focus_git_changes();
        let tx = tx();

        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('-'), KeyModifiers::NONE), &tx);
        // Only the two top directories remain; the files are hidden under them.
        assert_eq!(app.git_changes.entries.len(), 2, "src/ and notes.md");

        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('='), KeyModifiers::NONE), &tx);
        assert_eq!(app.git_changes.entries.len(), expanded);
        assert!(app.git_changes.folded.is_empty());
    }

    #[test]
    fn capital_t_tags_the_row_under_the_cursor() {
        let mut app = app_with(Vec::new());
        app.git_changes.branch_rows = vec![BranchRow {
            name: "feature".into(),
            ..BranchRow::default()
        }];
        app.focus_git_changes();
        app.select_panel(Panel::Branches);
        let tx = tx();

        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('T'), KeyModifiers::NONE), &tx);
        let input = app.git_changes.input.as_ref().expect("a tag dialog");
        assert_eq!(input.kind, GitChangesInputKind::NewTag);
        assert_eq!(app.git_changes.tag_target.as_deref(), Some("feature"));

        // An empty name must not spend a tag or reach git.
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
        assert!(app.git_changes.input.is_none());
        assert!(app.git_changes.op.is_none(), "nothing ran");
        assert!(app.status.contains("empty tag name"), "{}", app.status);
    }

    #[test]
    fn a_typed_tag_name_runs_git_tag_on_the_selected_commit() {
        let dir = scratch_repo();
        let head = git_capture(&dir, &["rev-parse", "HEAD"]).expect("HEAD");
        let head = head.trim().to_string();
        let mut app = app_with(Vec::new());
        app.git_changes.cwd = Some(dir.clone());
        app.git_changes.commit_rows = vec![CommitRow {
            hash: head.clone(),
            short: head[..7].to_string(),
            ..CommitRow::default()
        }];
        app.focus_git_changes();
        app.select_panel(Panel::Commits);
        let tx = tx();

        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('T'), KeyModifiers::NONE), &tx);
        assert_eq!(app.git_changes.tag_target.as_deref(), Some(head.as_str()));
        for character in "v1".chars() {
            app.handle_git_changes_key(
                KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE),
                &tx,
            );
        }
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
        assert!(app.git_changes.op.is_some(), "the tag command started");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn t_on_a_commit_asks_before_reverting_it() {
        let mut app = app_with(Vec::new());
        app.git_changes.commit_rows = vec![CommitRow {
            hash: "abcdef1234".into(),
            short: "abcdef1".into(),
            subject: "break it".into(),
            ..CommitRow::default()
        }];
        app.focus_git_changes();
        app.select_panel(Panel::Commits);
        let tx = tx();

        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::NONE), &tx);
        let confirm = app.git_changes.confirm.as_ref().expect("a prompt");
        assert_eq!(confirm.args, vec!["revert", "--no-edit", "abcdef1234"]);
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE), &tx);
        assert!(app.git_changes.op.is_none(), "nothing ran");
    }

    #[test]
    fn minus_on_a_branch_goes_back_to_the_previous_one() {
        let dir = scratch_repo();
        let mut app = app_with(Vec::new());
        app.git_changes.cwd = Some(dir.clone());
        app.focus_git_changes();
        app.select_panel(Panel::Branches);
        let tx = tx();

        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('-'), KeyModifiers::NONE), &tx);
        assert!(app.git_changes.op.is_some(), "git switch - started");
        assert!(
            app.git_changes.folded.is_empty(),
            "the branch panel does not fold"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn lazygits_paging_and_first_last_aliases_move_the_cursor() {
        let mut app = app_with(Vec::new());
        app.git_changes.branch_rows = (0..3)
            .map(|index| BranchRow {
                name: format!("b{index}"),
                ..BranchRow::default()
            })
            .collect();
        app.focus_git_changes();
        app.select_panel(Panel::Branches);
        let tx = tx();
        let cursor = |app: &App| app.git_changes.cursor(Panel::Branches).selected;

        // The bands have no drawn height in a headless test, so a page is one
        // step; the keys still have to be wired to paging and not to `j`.
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('.'), KeyModifiers::NONE), &tx);
        assert_eq!(cursor(&app), 1);
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char(','), KeyModifiers::NONE), &tx);
        assert_eq!(cursor(&app), 0);
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('>'), KeyModifiers::NONE), &tx);
        assert_eq!(cursor(&app), 2);
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('<'), KeyModifiers::NONE), &tx);
        assert_eq!(cursor(&app), 0);
        app.handle_git_changes_key(KeyEvent::new(KeyCode::End, KeyModifiers::NONE), &tx);
        assert_eq!(cursor(&app), 2);
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Home, KeyModifiers::NONE), &tx);
        assert_eq!(cursor(&app), 0);
    }

    #[test]
    fn capital_m_merges_the_branch_under_the_cursor() {
        let mut app = app_with(Vec::new());
        app.git_changes.branch_rows = vec![BranchRow {
            name: "feature".into(),
            ..BranchRow::default()
        }];
        app.focus_git_changes();
        app.select_panel(Panel::Branches);
        let tx = tx();

        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('M'), KeyModifiers::NONE), &tx);
        let confirm = app.git_changes.confirm.as_ref().expect("a prompt");
        assert_eq!(confirm.args, vec!["merge", "feature"]);
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE), &tx);
        assert!(app.git_changes.op.is_none(), "nothing ran");
    }

    #[test]
    fn y_copies_the_path_and_f_fetches_from_the_working_tree() {
        let dir = scratch_repo();
        let mut app = app_with(vec![change("a.txt", Stage::Unstaged, 'M')]);
        app.git_changes.cwd = Some(dir.clone());
        app.focus_git_changes();
        // Row 0 is the stage header, row 1 the file.
        app.move_git_changes(1);
        let tx = tx();

        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE), &tx);
        assert!(app.status.contains("copied a.txt"), "{}", app.status);
        assert!(app.git_changes.op.is_none(), "copying runs no git command");

        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::NONE), &tx);
        assert!(app.git_changes.op.is_some(), "git fetch started");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn commit_input_refuses_an_empty_index() {
        let mut app = app_with(vec![change("a.txt", Stage::Unstaged, 'M')]);
        app.focus_git_changes();
        let tx = tx();
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE), &tx);
        assert!(app.git_changes.input.is_none(), "nothing is staged");
        assert!(app.status.contains("nothing staged"));
    }

    #[test]
    fn e_refuses_a_path_that_is_not_on_disk() {
        let dir = scratch_repo();
        let mut app = app_with(vec![change("missing.txt", Stage::Unstaged, 'M')]);
        app.git_changes.cwd = Some(dir.clone());
        app.focus_git_changes();
        // Row 0 is the stage header, row 1 the file.
        app.move_git_changes(1);
        let tx = tx();
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE), &tx);
        assert!(app.status.contains("does not exist yet"), "{}", app.status);
        assert!(!app.force_clear, "no editor was launched");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn v_without_a_copied_commit_only_explains_itself() {
        let mut app = app_with(Vec::new());
        app.focus_git_changes();
        app.select_panel(Panel::Commits);
        let tx = tx();
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('V'), KeyModifiers::NONE), &tx);
        assert!(app.git_changes.op.is_none(), "nothing ran");
        assert!(app.status.contains("nothing copied"));
    }

    #[test]
    fn copied_commit_is_cherry_picked_onto_the_checkout() {
        let dir = scratch_repo();
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .args(args)
                .current_dir(&dir)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@example.com")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@example.com")
                .output()
                .unwrap();
            assert!(output.status.success(), "git {args:?} failed");
            String::from_utf8_lossy(&output.stdout).trim().to_string()
        };
        // A commit that lives on another branch, so picking it changes `main`.
        git(&["switch", "-q", "-c", "feature"]);
        std::fs::write(dir.join("c.txt"), "picked\n").unwrap();
        git(&["add", "c.txt"]);
        git(&["commit", "-q", "-m", "feature commit"]);
        let hash = git(&["rev-parse", "HEAD"]);
        git(&["switch", "-q", "main"]);
        // The replays run as a child of this process, which carries no author
        // identity of its own.
        git(&["config", "user.name", "t"]);
        git(&["config", "user.email", "t@example.com"]);

        let mut app = App::new(None);
        app.git_changes.cwd = Some(dir.clone());
        app.git_changes.commit_rows = vec![CommitRow {
            hash: hash.clone(),
            short: hash[..7].to_string(),
            subject: "feature commit".into(),
            author: "t".into(),
            date: "now".into(),
            pushed: false,
            refs: String::new(),
            graph: String::new(),
        }];
        app.focus_git_changes();
        app.select_panel(Panel::Commits);
        let tx = tx();
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('C'), KeyModifiers::NONE), &tx);
        assert_eq!(
            app.git_changes
                .cherry_pick
                .as_ref()
                .map(|row| row.hash.clone()),
            Some(hash.clone())
        );
        assert!(app.status.contains("copied"));

        let line = commit_line(
            &app.git_changes.commit_rows[0],
            false,
            true,
            60,
            Theme::default(),
        );
        assert!(
            line.spans[0].content.starts_with('●'),
            "the copied commit is marked in the list"
        );

        // A pushed commit dims; the same row unpushed keeps the bright accent.
        let theme = Theme::default();
        let row = &app.git_changes.commit_rows[0];
        let pushed = commit_line(
            &CommitRow {
                pushed: true,
                ..row.clone()
            },
            false,
            false,
            60,
            theme,
        );
        let unpushed = commit_line(
            &CommitRow {
                pushed: false,
                ..row.clone()
            },
            false,
            false,
            60,
            theme,
        );
        assert_eq!(
            pushed.spans[1].style.fg,
            Some(composer_muted(theme)),
            "a pushed commit dims"
        );
        assert_eq!(
            unpushed.spans[1].style.fg,
            Some(composer_accent(theme)),
            "a commit still to push keeps the accent"
        );

        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('V'), KeyModifiers::NONE), &tx);
        assert!(app.status.contains("cherry-pick"));
        // The write runs off-thread; wait for it the way `tick` would.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while app.git_changes.op.is_some() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
            app.refresh_git_changes();
        }
        assert!(app.git_changes.op.is_none(), "the pick finished");
        assert!(dir.join("c.txt").exists(), "the picked file landed");
        let picked = git(&["log", "-1", "--format=%s"]);
        assert_eq!(picked, "feature commit");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_git_window_opens_a_full_frame_with_no_prompt_box() {
        let mut app = app_with(vec![change("a.txt", Stage::Unstaged, 'M')]);
        let tx = tx();

        app.toggle_git_changes();
        assert!(app.git_changes.enabled);
        assert!(app.git_changes.fullscreen, "the window, not a strip");
        assert!(matches!(app.focus, Focus::GitChanges));
        // Narrow terminals still show it: the panes are not sharing the frame.
        assert!(app.git_changes_visible(Rect::new(0, 0, 40, 20)));
        assert!(app
            .git_changes_body_split(Rect::new(0, 0, 40, 20))
            .is_some());

        // The frame the prompt box used to own now belongs to the bands.
        let backend = ratatui::backend::TestBackend::new(80, 20);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let buffer = terminal.backend().buffer();
        let mut screen = String::new();
        for y in 0..buffer.area.height {
            for x in 0..buffer.area.width {
                screen.push_str(buffer[(x, y)].symbol());
            }
            screen.push('\n');
        }
        // The bands own the frame. The title itself no longer says `git` or
        // names the branch, so claim the tab row instead.
        assert!(
            screen.contains("files"),
            "the bands own the frame: {screen}"
        );
        assert!(
            !screen.contains("╭─ prompt"),
            "no prompt box in the git window: {screen}"
        );

        // The corner says what the bands cannot: nothing about the branch, which
        // the status bar already names.
        assert!(
            !screen.contains("git · master") && !screen.contains("git · "),
            "the title carries no branch header: {screen}"
        );

        // `Esc` hands the frame back; the leader starts working again from the
        // prompt.
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);
        assert!(!app.git_changes.enabled);
        assert!(!app.git_changes.fullscreen);
        assert!(matches!(app.focus, Focus::Input));
        app.toggle_git_changes();
        assert!(app.git_changes.enabled, "the window opens again outside");
    }

    #[test]
    fn a_new_branch_name_is_typed_in_a_dialog_over_the_bands() {
        let mut app = app_with(vec![change("a.txt", Stage::Unstaged, 'M')]);
        // The dialog is part of the whole frame, so it only shows up through
        // `draw`; the window also keeps the panel on a terminal this narrow.
        app.git_changes.enabled = true;
        app.git_changes.fullscreen = true;
        app.focus_git_changes();
        app.select_panel(Panel::Branches);
        let backend = ratatui::backend::TestBackend::new(80, 20);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let plain = app.git_changes.section_areas;
        let tx = tx();

        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE), &tx);
        assert!(matches!(
            app.git_changes.input.as_ref().map(|input| input.kind),
            Some(GitChangesInputKind::NewBranch)
        ));
        for ch in "feature".chars() {
            app.handle_git_changes_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE), &tx);
        }
        assert_eq!(
            app.git_changes
                .input
                .as_ref()
                .map(|input| input.input.text.clone()),
            Some("feature".into())
        );

        // Typing never reflows the panel, and the typed name is not inlined at
        // the bottom of it: the dialog owns the text instead.
        terminal.draw(|frame| app.draw(frame)).unwrap();
        assert_eq!(
            app.git_changes.section_areas, plain,
            "the dialog keeps the bands"
        );
        let buffer = terminal.backend().buffer();
        let mut screen = String::new();
        for y in 0..buffer.area.height {
            for x in 0..buffer.area.width {
                screen.push_str(buffer[(x, y)].symbol());
            }
            screen.push('\n');
        }
        // The typed name lives in the dialog, under its own title and hint,
        // instead of on the panel's last row.
        assert!(screen.contains("new branch"), "dialog title: {screen}");
        assert!(screen.contains("Enter creates"), "dialog hint: {screen}");
        assert!(
            screen.contains("╭ new branch"),
            "the dialog is a bordered popup: {screen}"
        );
    }

    #[test]
    fn m_merges_a_branch_only_after_confirming() {
        let mut app = app_with(vec![change("a.txt", Stage::Unstaged, 'M')]);
        app.git_changes.branch_rows = vec![
            BranchRow {
                name: "main".into(),
                current: true,
                ..BranchRow::default()
            },
            BranchRow {
                name: "feature".into(),
                ..BranchRow::default()
            },
        ];
        app.focus_git_changes();
        app.select_panel(Panel::Branches);
        let tx = tx();
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('M'), KeyModifiers::NONE), &tx);
        assert!(
            app.git_changes.confirm.is_none(),
            "the current branch is no target"
        );
        assert!(app.status.contains("pick another"));

        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE), &tx);
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('M'), KeyModifiers::NONE), &tx);
        let confirm = app.git_changes.confirm.as_ref().expect("a prompt");
        assert_eq!(confirm.args, vec!["merge", "feature"]);
    }

    #[test]
    fn enter_checks_out_the_branch_and_space_still_closes_the_window() {
        let dir = scratch_repo();
        let git = |args: &[&str]| {
            let ok = std::process::Command::new("git")
                .args(args)
                .current_dir(&dir)
                .output()
                .unwrap()
                .status
                .success();
            assert!(ok, "git {args:?} failed");
        };
        git(&["branch", "feature"]);

        let mut app = App::new(None);
        app.git_changes.cwd = Some(dir.clone());
        app.git_changes.branch_rows = vec![
            BranchRow {
                name: "main".into(),
                current: true,
                ..BranchRow::default()
            },
            BranchRow {
                name: "feature".into(),
                ..BranchRow::default()
            },
        ];
        app.git_changes.enabled = true;
        app.focus_git_changes();
        app.select_panel(Panel::Branches);
        let tx = tx();

        // `Space` is not a leader in here, so it cannot close the window from
        // the branch band either; it is lazygit's select key instead, which
        // only reports that the checked-out branch is already current.
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
        assert!(!app.pending_leader, "no chord starts inside the window");
        assert!(
            app.git_changes.op.is_none(),
            "Space on the current branch runs nothing"
        );
        assert!(app.status.contains("already on main"));
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE), &tx);
        assert!(app.git_changes.enabled, "no chord closed the window");

        // Enter on the checked-out branch only says so.
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
        assert!(
            app.git_changes.op.is_none(),
            "no checkout of the current branch"
        );
        assert!(app.status.contains("already on main"));

        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE), &tx);
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
        assert!(app.git_changes.op.is_some(), "the switch is running");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while app.git_changes.op.is_some() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
            app.refresh_git_changes();
        }
        assert!(app.git_changes.op.is_none(), "the switch finished");
        assert_eq!(
            scan_changes(&dir).branch.head.as_deref(),
            Some("feature"),
            "feature is checked out"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn space_selects_a_commit_a_tag_a_stash_and_a_remote_branch() {
        let dir = scratch_repo();
        let head = git_capture(&dir, &["rev-parse", "HEAD"])
            .expect("HEAD")
            .trim()
            .to_string();
        let mut app = App::new(None);
        app.git_changes.cwd = Some(dir.clone());
        app.git_changes.commit_rows = vec![CommitRow {
            hash: head,
            short: "abc1234".into(),
            ..CommitRow::default()
        }];
        app.git_changes.tag_rows = vec![LineRow {
            key: "v1".into(),
            text: "v1".into(),
            ..LineRow::default()
        }];
        app.git_changes.stash_rows = vec![StashRow {
            reference: "stash@{0}".into(),
            ..StashRow::default()
        }];
        app.git_changes.remote_branch_rows = vec![LineRow {
            key: "origin/feature".into(),
            text: "origin/feature".into(),
            ..LineRow::default()
        }];
        app.git_changes.enabled = true;
        app.focus_git_changes();
        let tx = tx();
        let select = |app: &mut App| {
            app.handle_git_changes_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
            let started = app.git_changes.op.is_some();
            // Detach the running write so the next panel gets a clean slate.
            app.git_changes.op = None;
            started
        };

        for panel in [
            Panel::Commits,
            Panel::Tags,
            Panel::Stash,
            Panel::RemoteBranches,
        ] {
            app.select_panel(panel);
            assert!(select(&mut app), "Space runs select in {panel:?}");
        }

        // Select applies a stash; it does not pop it.
        app.select_panel(Panel::Stash);
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
        assert!(app.status.contains("stash apply"), "{}", app.status);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn push_asks_first_and_offers_force_with_lease_when_rejected() {
        let mut app = app_with(Vec::new());
        app.git_changes.cwd = Some(std::env::temp_dir());
        app.git_changes.branch.head = Some("main".into());
        app.git_changes.branch.upstream = Some("origin/main".into());
        app.focus_git_changes();
        let tx = tx();

        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('P'), KeyModifiers::NONE), &tx);
        let confirm = app.git_changes.confirm.as_ref().expect("a prompt");
        assert_eq!(confirm.args, vec!["push"], "the plain push waits for y");
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE), &tx);
        assert!(app.git_changes.op.is_none(), "n cancels the push");

        // A branch without an upstream is pushed with `-u` instead.
        app.git_changes.branch.upstream = None;
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('P'), KeyModifiers::NONE), &tx);
        let confirm = app.git_changes.confirm.as_ref().expect("a prompt");
        assert_eq!(confirm.args, vec!["push", "-u", "origin", "main"]);
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE), &tx);

        // The word git uses for "the remote moved on" brings the lease form up
        // instead of only reporting the rejection.
        let (op_tx, rx) = std::sync::mpsc::channel();
        op_tx
            .send(OpResult {
                ok: false,
                summary: "git push failed".into(),
                detail: "! [rejected] main -> main (non-fast-forward)".into(),
            })
            .unwrap();
        app.git_changes.force_push_retry = Some(vec!["push".into(), "--force-with-lease".into()]);
        app.git_changes.op = Some(GitChangesOp { rx });
        app.refresh_git_changes();

        let confirm = app.git_changes.confirm.as_ref().expect("the retry prompt");
        assert_eq!(confirm.args, vec!["push", "--force-with-lease"]);
        assert!(app.status.contains("force push"), "{}", app.status);
    }

    #[test]
    fn n_adds_a_worktree_from_the_typed_path() {
        let dir = scratch_repo();
        let target = dir.join("linked");
        let mut app = App::new(None);
        app.git_changes.cwd = Some(dir.clone());
        // The prefill reads the branch the scan reported; without a scan it
        // falls back to `task`, so set it here to cover the real path.
        app.git_changes.branch.head = Some("main".into());
        app.git_changes.enabled = true;
        app.focus_git_changes();
        app.select_panel(Panel::Worktrees);
        let tx = tx();

        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE), &tx);
        assert!(matches!(
            app.git_changes.input.as_ref().map(|input| input.kind),
            Some(GitChangesInputKind::NewWorktree)
        ));
        // `n` prefills eix's own layout; a typed path replaces it.
        assert_eq!(
            app.git_changes
                .input
                .as_ref()
                .map(|input| input.input.text.clone()),
            Some(".worktrees/main".into())
        );
        app.handle_git_changes_key(
            KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL),
            &tx,
        );
        for ch in target.to_string_lossy().chars() {
            app.handle_git_changes_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE), &tx);
        }
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
        assert!(app.git_changes.input.is_none());

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while app.git_changes.op.is_some() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
            app.refresh_git_changes();
        }
        assert!(app.git_changes.op.is_none(), "the worktree add finished");
        assert!(target.join("a.txt").exists(), "the linked checkout landed");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A worktree row says whether the checkout is dirty, so a row can be judged
    /// safe to remove without entering it first.
    #[test]
    fn a_worktree_row_reports_whether_its_checkout_is_dirty() {
        let dir = scratch_repo();
        // Outside the repository: a checkout created inside it would leave the
        // main worktree dirty with the untracked directory, which is exactly why
        // eix's own layout uses the ignored `.worktrees/`.
        let linked = dir.with_file_name(format!(
            "{}-linked",
            dir.file_name().unwrap().to_string_lossy()
        ));
        let git = |args: &[&str]| {
            let ok = std::process::Command::new("git")
                .args(args)
                .current_dir(&dir)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@example.com")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@example.com")
                .output()
                .unwrap()
                .status
                .success();
            assert!(ok, "git {args:?} failed");
        };
        git(&[
            "worktree",
            "add",
            "-q",
            linked.to_str().unwrap(),
            "-b",
            "topic",
        ]);

        // Both checkouts start clean.
        let rows = scan_worktrees(&dir);
        assert_eq!(rows.len(), 2, "{rows:?}");
        assert!(
            rows.iter().all(|row| row.text.contains("· clean")),
            "fresh checkouts read clean: {rows:?}"
        );

        // Only the linked one is dirtied, so the two rows must differ.
        std::fs::write(linked.join("a.txt"), "changed\n").unwrap();
        let rows = scan_worktrees(&dir);
        let dirty = rows
            .iter()
            .find(|row| row.key.ends_with("linked"))
            .expect("the linked worktree");
        assert!(dirty.text.contains("· dirty"), "{}", dirty.text);
        let main = rows
            .iter()
            .find(|row| !row.key.ends_with("linked"))
            .expect("the main worktree");
        assert!(main.text.contains("· clean"), "{}", main.text);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `p` prunes only when a listed checkout is actually gone, and the git call
    /// is `worktree prune` rather than a `remove` that would fail.
    #[test]
    fn p_prunes_worktrees_whose_directory_is_gone() {
        let dir = scratch_repo();
        let mut app = app_with(Vec::new());
        app.git_changes.cwd = Some(dir.clone());
        app.git_changes.worktree_rows = vec![LineRow {
            key: dir.join("still-here").to_string_lossy().into_owned(),
            ..LineRow::default()
        }];
        std::fs::create_dir_all(dir.join("still-here")).unwrap();
        app.focus_git_changes();
        app.select_panel(Panel::Worktrees);
        let tx = tx();

        // Nothing missing: no command runs.
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::NONE), &tx);
        assert!(app.git_changes.op.is_none(), "no prune without a gap");
        assert!(app.status.contains("no missing"), "{}", app.status);

        // A row whose directory was deleted by hand is what `d` cannot clear.
        app.git_changes.worktree_rows.push(LineRow {
            key: dir.join("vanished").to_string_lossy().into_owned(),
            ..LineRow::default()
        });
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::NONE), &tx);
        assert!(app.git_changes.op.is_some(), "the prune started");
        assert!(app.status.contains("pruning 1"), "{}", app.status);

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while app.git_changes.op.is_some() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
            app.refresh_git_changes();
        }
        assert!(
            app.status.contains("worktree prune"),
            "git worktree prune ran: {}",
            app.status
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `N` opens a second session in the checkout; `Space`/`Enter` move this one.
    /// The command carries the path, which is what a parallel task needs.
    #[test]
    fn capital_n_starts_a_session_in_the_worktree() {
        let dir = scratch_repo();
        let linked = dir.join("linked");
        std::fs::create_dir_all(&linked).unwrap();
        let mut app = app_with(Vec::new());
        app.git_changes.cwd = Some(dir.clone());
        app.git_changes.worktree_rows = vec![LineRow {
            key: linked.to_string_lossy().into_owned(),
            ..LineRow::default()
        }];
        app.git_changes.flat[Panel::Worktrees.index()].selected = 0;
        app.focus_git_changes();
        app.select_panel(Panel::Worktrees);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();

        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('N'), KeyModifiers::NONE), &tx);
        match rx.try_recv() {
            Ok(Command::Create { cwd, name, .. }) => {
                assert_eq!(cwd.as_deref(), Some(linked.as_path()));
                assert_eq!(name.as_deref(), Some("linked"));
            }
            Ok(_) => panic!("expected a session create, got another command"),
            Err(err) => panic!("expected a session create, got {err}"),
        }

        // A checkout that no longer exists is refused, pointing at `p`.
        app.git_changes.worktree_rows[0].key = dir.join("gone").to_string_lossy().into_owned();
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('N'), KeyModifiers::NONE), &tx);
        assert!(rx.try_recv().is_err(), "no session for a missing checkout");
        assert!(app.status.contains("p prunes it"), "{}", app.status);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_the_rows_that_fit_are_built() {
        // A big working tree: building a styled line per file per frame is what
        // made browsing stall. One band must only pay for what it shows.
        let changes = (0..500)
            .map(|index| change(&format!("src/f{index}.rs"), Stage::Unstaged, 'M'))
            .collect();
        let mut app = app_with(changes);
        app.git_changes.enabled = true;
        app.focus_git_changes();
        let backend = ratatui::backend::TestBackend::new(40, 20);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| app.draw_git_changes(frame, Rect::new(0, 0, 40, 20)))
            .unwrap();
        let visible = app.git_changes.section_areas[0].height.saturating_sub(1) as usize;
        let hits = app
            .git_changes
            .rows
            .iter()
            .filter(|hit| hit.panel == Panel::Files)
            .count();
        assert!(visible > 0);
        assert!(
            hits <= visible,
            "{hits} rows built for a {visible}-row band"
        );
        assert!(hits > 0, "the visible rows are still drawn");
    }

    #[test]
    fn a_click_on_a_band_tab_switches_that_band() {
        let mut app = app_with(vec![change("a.txt", Stage::Unstaged, 'M')]);
        app.git_changes.branch_rows = vec![BranchRow {
            name: "main".into(),
            current: true,
            ..BranchRow::default()
        }];
        app.set_git_changes_enabled(true);
        app.focus_git_changes();
        let backend = ratatui::backend::TestBackend::new(60, 24);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| app.draw_git_changes(frame, Rect::new(0, 0, 40, 24)))
            .unwrap();

        let tab = app
            .git_changes
            .tabs
            .iter()
            .find(|tab| tab.panel == Panel::Branches)
            .copied()
            .expect("the branches tab is drawn");
        assert!(tab.rect.width > 0, "the tab has a hit box");
        assert!(
            app.git_changes_mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: tab.rect.x,
                row: tab.rect.y,
                modifiers: KeyModifiers::NONE,
            }),
            "the click landed in the panel"
        );
        assert_eq!(app.git_changes.panel, Panel::Branches);
        assert_eq!(
            app.git_changes.band[Section::Middle.index()],
            Panel::Branches,
            "the band remembers the panel the tab switched it to"
        );
    }

    #[test]
    fn the_focused_window_looks_different_from_the_background_one() {
        // The window hands the keys to the panel; that has to be visible on the
        // frame itself, not only in what `Tab` does next.
        let mut app = app_with(vec![change("a.txt", Stage::Unstaged, 'M')]);
        app.set_git_changes_enabled(true);
        let area = Rect::new(0, 0, 40, 20);
        let render = |app: &mut App| {
            let backend = ratatui::backend::TestBackend::new(60, 24);
            let mut terminal = ratatui::Terminal::new(backend).unwrap();
            terminal
                .draw(|frame| app.draw_git_changes(frame, area))
                .unwrap();
            let buffer = terminal.backend().buffer();
            let tab = app
                .git_changes
                .tabs
                .iter()
                .find(|tab| tab.panel == app.git_changes.panel)
                .expect("the shown panel has a tab");
            // Every painted background is collected, since a band's cursor row
            // is only as wide as its spans.
            let backgrounds = (0..buffer.area.height)
                .flat_map(|y| (0..buffer.area.width).map(move |x| (x, y)))
                .map(|(x, y)| buffer[(x, y)].bg)
                .collect::<Vec<_>>();
            (
                // The left border runs past the title row.
                buffer[(0, 1)].fg,
                buffer[(0, 1)].symbol().to_string(),
                buffer[(tab.rect.x, tab.rect.y)].modifier,
                backgrounds,
            )
        };

        app.focus = Focus::Transcript;
        let (quiet_border, quiet_edge, quiet_tab, quiet_backgrounds) = render(&mut app);
        app.focus_git_changes();
        let (live_border, live_edge, live_tab, live_backgrounds) = render(&mut app);

        assert_eq!(live_edge, "┊", "the focused window wears the dashed ring");
        assert_eq!(
            quiet_edge,
            glyphs::current().vrule,
            "the unfocused window keeps its quiet edge"
        );
        assert_ne!(
            live_border, quiet_border,
            "the border says which window is live"
        );
        assert!(
            live_tab.contains(Modifier::BOLD) && !quiet_tab.contains(Modifier::BOLD),
            "the active band's tab is emphasised only while the window is live"
        );
        assert!(
            !live_tab.contains(Modifier::REVERSED),
            "the tab is a label, not the cursor: the selected row below carries that"
        );
        assert!(
            live_backgrounds
                .iter()
                .any(|background| !quiet_backgrounds.contains(background)),
            "the cursor row says which window is live"
        );

        // Every band draws its own box now, and the focused band's box takes the
        // accent edge: which band owns the keys is readable from its outline, not
        // only from the cursor row inside it.
        let edge_of = |app: &mut App, section: Section| {
            let backend = ratatui::backend::TestBackend::new(60, 24);
            let mut terminal = ratatui::Terminal::new(backend).unwrap();
            terminal
                .draw(|frame| app.draw_git_changes(frame, area))
                .unwrap();
            let band = app.git_changes.section_areas[section.index()];
            let buffer = terminal.backend().buffer();
            (
                buffer[(band.x, band.y)].fg,
                buffer[(band.x, band.y)].symbol().to_string(),
            )
        };
        app.focus_git_changes();
        app.select_panel(Panel::Files);
        let (live_files_edge, corner) = edge_of(&mut app, Section::Top);
        assert_eq!(corner, "╭", "the band is a box with a rounded corner");
        let (quiet_branches_edge, _) = edge_of(&mut app, Section::Middle);
        assert_ne!(
            live_files_edge, quiet_branches_edge,
            "the focused band's box is highlighted, the others stay quiet"
        );

        // Moving the keys to another band moves the highlight with them.
        app.select_panel(Panel::Branches);
        let (moved_files_edge, _) = edge_of(&mut app, Section::Top);
        let (moved_branches_edge, _) = edge_of(&mut app, Section::Middle);
        assert_eq!(
            moved_files_edge, quiet_branches_edge,
            "the band that lost the keys goes quiet"
        );
        assert_eq!(
            moved_branches_edge, live_files_edge,
            "the band that took the keys lights up"
        );
    }

    /// A scan result the panel can be handed without running git.
    fn scan_result(cwd: &std::path::Path, changes: Vec<FileChange>) -> Scan {
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(ScanResult {
            cwd: cwd.to_path_buf(),
            changes,
            truncated: false,
            branch: BranchInfo::default(),
            worktree: None,
            branches: Vec::new(),
            worktrees: Vec::new(),
            submodules: Vec::new(),
            remote_branches: Vec::new(),
            tags: Vec::new(),
            commits: Vec::new(),
            reflog: Vec::new(),
            stashes: Vec::new(),
        })
        .unwrap();
        Scan { rx }
    }

    #[test]
    fn a_rescan_keeps_the_cursor_on_the_same_path() {
        let cwd = std::path::PathBuf::from("/tmp/eix-rescan-anchor");
        let mut app = app_with(vec![
            change("src/a.rs", Stage::Unstaged, 'M'),
            change("src/b.rs", Stage::Unstaged, 'M'),
        ]);
        app.git_changes.cwd = Some(cwd.clone());
        // Onto `src/b.rs`; staging it renumbers every row below `src/a.rs`.
        let index = app
            .git_changes
            .entries
            .iter()
            .position(|row| {
                row_key(row, &app.git_changes.changes) == Some(RowKey::File("src/b.rs".into()))
            })
            .expect("the file row");
        app.git_changes.selected = index;

        app.git_changes_scan = Some(scan_result(
            &cwd,
            vec![
                change("src/a.rs", Stage::Unstaged, 'M'),
                change("src/b.rs", Stage::Staged, 'M'),
            ],
        ));
        app.refresh_git_changes();

        assert_eq!(
            app.files_row_path(app.git_changes.selected).as_deref(),
            Some("src/b.rs"),
            "the cursor followed the path into its new stage"
        );
        assert!(
            app.git_changes.preview_stale,
            "a moved row invalidates the diff"
        );
    }

    #[test]
    fn a_rescan_with_unchanged_rows_keeps_the_cached_diff() {
        let cwd = std::path::PathBuf::from("/tmp/eix-rescan-cache");
        let mut app = app_with(vec![change("src/a.rs", Stage::Unstaged, 'M')]);
        app.git_changes.cwd = Some(cwd.clone());
        app.git_changes_scan = Some(scan_result(
            &cwd,
            vec![change("src/a.rs", Stage::Unstaged, 'M')],
        ));
        app.refresh_git_changes();
        assert!(
            !app.git_changes.preview_stale,
            "an unchanged tree keeps the diff already on screen"
        );

        // The same path with a new status code is a different row.
        app.git_changes_scan = Some(scan_result(
            &cwd,
            vec![change("src/a.rs", Stage::Staged, 'M')],
        ));
        app.refresh_git_changes();
        assert!(app.git_changes.preview_stale);
    }

    #[test]
    fn a_running_write_blocks_another_one_and_keeps_the_confirmation() {
        let mut app = app_with(vec![change("a.txt", Stage::Unstaged, 'M')]);
        app.git_changes.cwd = Some(std::path::PathBuf::from("/tmp/eix-op-in-flight"));
        app.git_changes.confirm = Some(GitChangesConfirm {
            summary: "discard a.txt".into(),
            args: vec!["checkout".into(), "a.txt".into()],
            then: Vec::new(),
        });
        // A write that has not answered yet: `refresh_git_changes` would report it
        // on the next tick, so the panel must not start a second one.
        let (_tx, rx) = std::sync::mpsc::channel();
        app.git_changes.op = Some(GitChangesOp { rx });
        app.focus_git_changes();

        let tx = tx();
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE), &tx);
        assert!(
            app.git_changes.confirm.is_some(),
            "the confirmation survives so `y` can be pressed again"
        );
        assert!(app.status.contains("still running"));

        app.git_changes.confirm = None;
        app.start_branch_input();
        assert!(app.git_changes.input.is_none(), "no dialog during a write");
        app.start_stash_input(StashKind::All);
        assert!(app.git_changes.input.is_none());
    }

    #[test]
    fn v_opens_a_range_and_escape_drops_it_before_the_window() {
        let mut app = app_with(vec![
            change("a.txt", Stage::Unstaged, 'M'),
            change("b.txt", Stage::Unstaged, 'M'),
        ]);
        app.focus_git_changes();
        let tx = tx();
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('v'), KeyModifiers::NONE), &tx);
        assert!(app.git_changes.range_anchor.is_some(), "v opens a range");
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE), &tx);
        assert!(app.git_changes.range_anchor.is_some(), "moving extends it");
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);
        assert!(
            app.git_changes.range_anchor.is_none(),
            "Esc cancels the range"
        );
        assert!(app.status.contains("range off"));
        assert!(
            matches!(app.focus, Focus::GitChanges),
            "the range closed, the window did not"
        );
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);
        assert!(
            matches!(app.focus, Focus::Input),
            "a second Esc closes the window"
        );
    }

    #[test]
    fn a_range_covers_every_row_between_the_anchor_and_the_cursor() {
        let mut app = app_with(vec![
            change("a.txt", Stage::Unstaged, 'M'),
            change("b.txt", Stage::Unstaged, 'M'),
            change("c.txt", Stage::Untracked, '?'),
        ]);
        app.focus_git_changes();
        let tx = tx();
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('v'), KeyModifiers::NONE), &tx);
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('>'), KeyModifiers::NONE), &tx);
        let mut paths: Vec<String> = app
            .target_paths()
            .into_iter()
            .map(|(path, _)| path)
            .collect();
        paths.sort();
        assert_eq!(paths, vec!["a.txt", "b.txt", "c.txt"]);
        // The range only spans rows between anchor and cursor, so a `k` back
        // to the middle narrows it again.
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::NONE), &tx);
        assert_eq!(app.target_paths().len(), 2);
    }

    #[test]
    fn staging_a_range_runs_one_add_with_every_path() {
        let mut app = app_with(vec![
            change("a.txt", Stage::Unstaged, 'M'),
            change("b.txt", Stage::Unstaged, 'M'),
        ]);
        app.git_changes.cwd = Some(std::path::PathBuf::from("/tmp/eix-range-stage"));
        app.focus_git_changes();
        let tx = tx();
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('v'), KeyModifiers::NONE), &tx);
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('>'), KeyModifiers::NONE), &tx);
        // `s` is lazygit's stash-all now; `Space` is the stage key.
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
        assert!(app.git_changes.op.is_some(), "one write was started");
        assert_eq!(app.status, "git add -- a.txt b.txt…");
        assert!(
            app.git_changes.range_anchor.is_none(),
            "the range is consumed"
        );
    }

    #[test]
    fn capital_a_stages_everything_and_capital_d_opens_the_reset_menu() {
        let mut app = app_with(vec![change("a.txt", Stage::Unstaged, 'M')]);
        app.git_changes.cwd = Some(std::path::PathBuf::from("/tmp/eix-stage-all"));
        app.focus_git_changes();
        let tx = tx();
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE), &tx);
        assert_eq!(app.status, "git add -A…");

        app.git_changes.op = None;
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('D'), KeyModifiers::NONE), &tx);
        // lazygit's `D` is the reset menu, not a single discard: the working
        // tree reset, the two halves on their own, and the three reset levels.
        let menu = app.git_changes.menu.as_ref().expect("D opens a menu");
        assert_eq!(menu.title, "reset");
        let keys: Vec<char> = menu.items.iter().map(|item| item.key).collect();
        assert_eq!(keys, vec!['x', 'u', 'c', 'S', 's', 'm', 'h']);

        // `u` is the plain "discard unstaged" the old `D` performed.
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::NONE), &tx);
        assert!(app.git_changes.op.is_some(), "checkout -- . started");
    }

    #[test]
    fn capital_r_prefills_the_branch_name_for_a_rename() {
        let mut app = app_with(Vec::new());
        app.git_changes.branch_rows = vec![BranchRow {
            name: "feature".into(),
            ..BranchRow::default()
        }];
        app.focus_git_changes();
        app.select_panel(Panel::Branches);
        let tx = tx();
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('R'), KeyModifiers::NONE), &tx);
        let input = app.git_changes.input.as_ref().expect("a dialog opens");
        assert_eq!(input.kind, GitChangesInputKind::RenameBranch);
        assert_eq!(input.input.text, "feature");
        assert_eq!(app.git_changes.rename_base.as_deref(), Some("feature"));

        // The rename runs as `git branch -m old new`.
        app.git_changes
            .input
            .as_mut()
            .unwrap()
            .input
            .set_text("renamed".into());
        app.git_changes.cwd = Some(std::path::PathBuf::from("/tmp/eix-rename"));
        app.commit_input_done();
        assert_eq!(app.status, "git branch -m feature renamed…");
    }

    #[test]
    fn question_mark_opens_a_searchable_key_list() {
        let mut app = app_with(Vec::new());
        app.focus_git_changes();
        let tx = tx();
        app.handle_git_changes_key(KeyEvent::new(KeyCode::Char('?'), KeyModifiers::SHIFT), &tx);
        let picker = app.picker.as_ref().expect("the help opens in a picker");
        assert_eq!(picker.kind, PickerKind::GitHelp);
        // One row per key, each carrying its own explanation as detail.
        let rows: Vec<(String, String)> = picker
            .items
            .iter()
            .map(|item| (item.label.clone(), item.detail.clone().unwrap_or_default()))
            .collect();
        assert!(
            rows.iter()
                .any(|(key, what)| key == "v" && what.contains("range select")),
            "{rows:?}"
        );
        assert!(rows.iter().any(|(key, _)| key == "Ctrl-g"), "{rows:?}");
        // Every row has a preview, so a narrow pane can still read it whole.
        assert!(picker.items.iter().all(|item| item.preview.is_some()));

        // The query narrows the list like any other picker.
        if let Some(picker) = app.picker.as_mut() {
            picker.query = "rebase".into();
        }
        let hits = app.filtered_items();
        assert!(!hits.is_empty(), "a query still matches rows");
        let matched: Vec<String> = hits
            .iter()
            .filter_map(|index| app.picker.as_ref()?.items.get(*index))
            .map(|item| item.label.clone())
            .collect();
        assert!(
            matched
                .iter()
                .any(|label| label.contains('i') || label.contains('r')),
            "rebase keys survive the filter: {matched:?}"
        );
    }
}
