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

mod actions;
mod render;
mod scan;

use render::*;
use scan::*;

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

/// Quote a path as one POSIX shell word, for commands git runs through `sh`.
pub(super) fn shell_quote_path(path: &Path) -> String {
    let text = path.to_string_lossy();
    format!("'{}'", text.replace('\'', "'\\''"))
}

/// A `GIT_SEQUENCE_EDITOR` value that copies our todo over git's, quoting the
/// source so a temp directory with spaces still arrives as one path.
pub(super) fn sequence_editor_copy(path: &Path) -> String {
    format!("cp {}", shell_quote_path(path))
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

/// The share of the body each band asks for, in percent. The working tree and
/// history keep the most room; worktrees get their own band because a parallel
/// agent task almost always means one of them, so reaching it should not cost a
/// tab stop. Fixed, so the cursor never resizes a band.
const BAND_SHARES: [usize; 5] = [40, 15, 10, 30, 5];
/// A band is a box: a top border carrying its tabs, one row of content and a
/// bottom border. Two of those rows are the frame, so three is the floor.
const BAND_MIN_HEIGHT: usize = 3;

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
                "Space stage/unstage · o open · O view diff · u unstage · x discard · d menu · c commit · A amend · s stash · a toggle all · e edit · v range · -/= fold · green = staged"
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
pub(super) enum RowKey {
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
    /// Set while `Enter` on a commit has handed the panes that commit's diff,
    /// read-only: the same pane a file's line cursor uses, without staging.
    commit_view: Option<CommitView>,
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
    /// Split (`W`) rows, built once per width and theme. A big diff otherwise
    /// re-paired and re-styled every line on every frame just to draw the
    /// viewport.
    split: Option<(usize, Theme, Vec<Line<'static>>)>,
}

impl GitChangesPreview {
    /// Rows for the two-column diff view, rebuilt only when the pane width or
    /// palette changes. The preview object is replaced whenever the diff text
    /// changes, so its contents cannot go stale here.
    fn split_rows(&mut self, width: usize, theme: Theme) -> &[Line<'static>] {
        let fresh = self
            .split
            .as_ref()
            .is_some_and(|(cached_width, cached_theme, _)| {
                *cached_width == width && *cached_theme == theme
            });
        if !fresh {
            let rows = split_diff_rows(&self.view.lines, width, theme);
            self.split = Some((width, theme, rows));
        }
        &self.split.as_ref().expect("just built").2
    }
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

/// Read-only cursor over one commit's diff, shown in the right pane.
///
/// The same shape as [`StageView`] minus staging: `Enter` on a commit row puts
/// the pane here, so `j`/`k` scroll the commit instead of moving the list.
struct CommitView {
    hash: String,
    /// Index into the preview's lines.
    cursor: usize,
    /// First line drawn; follows the cursor.
    scroll: usize,
}

/// What the preview was built for. Panel-scoped so switching panels always
/// rebuilds instead of showing the other panel's diff.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum PreviewKey {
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
            commit_view: None,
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
pub(super) enum GitChangesInputKind {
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

pub(super) struct GitChangesMenuItem {
    /// The key that picks the item without moving to it.
    key: char,
    label: String,
    action: GitChangesMenuAction,
    /// Why the entry cannot run. lazygit greys the row and reports this on
    /// Enter instead of hiding the entry, so the menu still says the action
    /// exists and what would have to change first.
    disabled: Option<String>,
}

pub(super) enum GitChangesMenuAction {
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
pub(super) enum MergeResolution {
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
pub(super) enum StashKind {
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
    /// `HEAD` as it was *before* the command ran, captured inside the worker so
    /// the UI thread never blocks on `git rev-parse`. `None` when the command
    /// should not add an undo point (a restore does not record its own).
    head_before: Option<String>,
    /// Work that must run on the UI thread once the worker is done, such as a
    /// confirmation dialog that cannot be built from a scratch thread.
    follow_up: Option<GitChangesFollowUp>,
    /// The command rewrote history, so the panel drops its cached rows.
    force_clear: bool,
}

/// A follow-up the poll step runs after a worker finishes. Keeping it here
/// rather than inside the worker lets a slow `git` stay off the UI thread.
enum GitChangesFollowUp {
    /// A squash built its combined commit; ask before rewriting the branch.
    Squash {
        combined: String,
        row_hash: String,
        short: String,
        fixup: bool,
    },
}

/// What a directory row reports about everything beneath it.
#[derive(Clone, Copy)]
struct DirStats {
    files: usize,
    added: u32,
    removed: u32,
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

#[cfg(test)]
mod tests;
