//! Workspace sidebar: a lazygit-style git panel for the focused session's cwd.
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

use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::sync::mpsc::Receiver;

/// Columns taken from the body when `[sidebar] width` says nothing. Wide
/// enough for a path plus the `+added -removed` suffix.
pub(super) const SIDEBAR_WIDTH: u16 = 40;
/// Columns the panes must keep before the panel is worth showing.
const SIDEBAR_MIN_PANE_WIDTH: u16 = 36;
/// How long a scan result is trusted before the next background refresh.
const SCAN_INTERVAL: Duration = Duration::from_secs(2);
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

/// Which panel of the sidebar is on screen. Only one is visible at a time, the
/// way lazygit stacks its left column.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Panel {
    #[default]
    Files,
    Branches,
    Commits,
    Stash,
}

impl Panel {
    const ALL: [Panel; 4] = [Panel::Files, Panel::Branches, Panel::Commits, Panel::Stash];

    fn label(self) -> &'static str {
        match self {
            Self::Files => "Files",
            Self::Branches => "Branches",
            Self::Commits => "Commits",
            Self::Stash => "Stash",
        }
    }

    fn next(self, step: isize) -> Self {
        let index = Self::ALL
            .iter()
            .position(|panel| *panel == self)
            .unwrap_or(0) as isize;
        let len = Self::ALL.len() as isize;
        Self::ALL[(index + step).rem_euclid(len) as usize]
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
        ChangeRow::Dir {
            stage, path, files, ..
        } => {
            let count = if *files == 1 {
                "1 file".to_string()
            } else {
                format!("{files} files")
            };
            Some((
                format!("{path}/ · {count}"),
                directory_diff_text(cwd, path, *stage, changes),
                None,
            ))
        }
        ChangeRow::Header { .. } => None,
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
    match &row.upstream {
        Some(upstream) => parts.push(format!("── {} → {upstream} ({position})", row.name)),
        None => parts.push(format!("── {} (no upstream)", row.name)),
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

impl Stage {
    /// Display order: staged first, the way a commit reads.
    const ALL: [Stage; 3] = [Stage::Staged, Stage::Unstaged, Stage::Untracked];

    fn index(self) -> usize {
        match self {
            Self::Staged => 0,
            Self::Unstaged => 1,
            Self::Untracked => 2,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Staged => "Staged",
            Self::Unstaged => "Unstaged",
            Self::Untracked => "Untracked",
        }
    }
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

/// A visible row: a stage header, a directory, or one file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum ChangeRow {
    Header {
        stage: Stage,
        count: usize,
    },
    /// A directory with at least one changed file beneath it. `path` is the
    /// full directory path without a trailing slash and `files` counts every
    /// changed file under it, folded or not.
    Dir {
        stage: Stage,
        path: String,
        depth: usize,
        files: usize,
        added: u32,
        removed: u32,
    },
    /// Index into `Sidebar::changes`.
    File {
        index: usize,
        depth: usize,
    },
}

impl ChangeRow {
    /// Rows `j`/`k` may stop on. An expanded stage owns target rows below its
    /// header, so the header stays pure context; a folded stage owns nothing
    /// else, which makes its header the only row left. Since a header is what
    /// `Tab` unfolds, skipping it would leave that stage reachable by mouse
    /// only.
    fn is_stop(&self, collapsed: &[bool; 3]) -> bool {
        match self {
            Self::Header { stage, .. } => collapsed[stage.index()],
            Self::Dir { .. } | Self::File { .. } => true,
        }
    }
}

/// What the cursor was on, in a form that survives a rebuilt row list. Files
/// are keyed by path rather than index, because a refresh renumbers `changes`.
#[derive(Clone, Debug, PartialEq, Eq)]
enum RowKey {
    Header(Stage),
    Dir(Stage, String),
    File(Stage, String),
}

/// The identity of a row, or `None` for a row that points past the end of the
/// change list (which a stale row list can produce between a refresh and a
/// rebuild).
fn row_key(row: &ChangeRow, changes: &[FileChange]) -> Option<RowKey> {
    match row {
        ChangeRow::Header { stage, .. } => Some(RowKey::Header(*stage)),
        ChangeRow::Dir { stage, path, .. } => Some(RowKey::Dir(*stage, path.clone())),
        ChangeRow::File { index, .. } => changes
            .get(*index)
            .map(|change| RowKey::File(change.stage, change.path.clone())),
    }
}

/// What `Tab` acts on: a whole stage, a directory, or the directory holding
/// the file under the cursor.
#[derive(Clone, Debug, PartialEq, Eq)]
enum FoldTarget {
    Stage(Stage),
    Dir(Stage, String),
}

/// Changed files nested by path. Building it per stage keeps a file that is
/// both staged and unstaged in two separate trees instead of merging them.
#[derive(Default)]
struct DirTree {
    entries: BTreeMap<String, Node>,
}

enum Node {
    Dir(DirTree),
    File(usize),
}

impl DirTree {
    fn insert(&mut self, parts: &[&str], index: usize) {
        let Some((head, rest)) = parts.split_first() else {
            return;
        };
        if rest.is_empty() {
            self.entries.insert((*head).to_string(), Node::File(index));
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
    stage: Stage,
    prefix: &str,
    depth: usize,
    folded: &HashSet<(Stage, String)>,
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
            Node::File(index) => rows.push(ChangeRow::File {
                index: *index,
                depth,
            }),
            Node::Dir(sub) => {
                let (files, added, removed) = subtree_stats(sub, changes);
                let is_folded = folded.contains(&(stage, path.clone()));
                rows.push(ChangeRow::Dir {
                    stage,
                    path: path.clone(),
                    depth,
                    files,
                    added,
                    removed,
                });
                if !is_folded {
                    push_tree_rows(sub, stage, &path, depth + 1, folded, changes, rows);
                }
            }
        }
    }
}

/// Files and line counts under a directory, folded or not, so a folded
/// directory still reports what it hides.
fn subtree_stats(node: &DirTree, changes: &[FileChange]) -> (usize, u32, u32) {
    let mut files = 0;
    let mut added = 0;
    let mut removed = 0;
    for node in node.entries.values() {
        match node {
            Node::File(index) => {
                files += 1;
                if let Some(change) = changes.get(*index) {
                    if change.counted {
                        added += change.added;
                        removed += change.removed;
                    }
                }
            }
            Node::Dir(sub) => {
                let (nested_files, nested_added, nested_removed) = subtree_stats(sub, changes);
                files += nested_files;
                added += nested_added;
                removed += nested_removed;
            }
        }
    }
    (files, added, removed)
}

pub(super) struct Sidebar {
    pub enabled: bool,
    /// Body edge the panel docks to.
    pub position: SidebarPosition,
    /// Columns the panel takes from the panes.
    pub width: u16,
    /// Rows currently visible: every group header, plus the files of groups
    /// that are not folded.
    entries: Vec<ChangeRow>,
    changes: Vec<FileChange>,
    /// Panel on screen: files, branches or commits.
    pub panel: Panel,
    /// Local branches, as the last scan reported them.
    branch_rows: Vec<BranchRow>,
    branch_selected: usize,
    branch_scroll: usize,
    /// Recent history, newest first.
    commit_rows: Vec<CommitRow>,
    commit_selected: usize,
    commit_scroll: usize,
    /// `git stash list`, newest first.
    stash_rows: Vec<StashRow>,
    stash_selected: usize,
    stash_scroll: usize,
    /// Destructive action waiting for `y`/`n`.
    confirm: Option<SidebarConfirm>,
    /// Commit message or branch name being typed at the bottom of the panel.
    input: Option<SidebarInput>,
    /// Background `git` write in flight.
    op: Option<SidebarOp>,
    /// Folded stage groups, indexed by `Stage::index`.
    collapsed: [bool; 3],
    /// Folded directories, keyed by stage and directory path. A directory only
    /// ever appears under one stage, but keying on both keeps the staged and
    /// unstaged halves of the same tree independent.
    folded: HashSet<(Stage, String)>,
    /// Case-insensitive path filter from `/`.
    query: String,
    /// True while `/` is being typed into.
    filtering: bool,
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
    /// Drawn body of the sidebar; empty when the sidebar is hidden.
    area: Rect,
    /// One rect per visible row, for click hit testing.
    rows: Vec<Rect>,
    /// Change shown in the panes while the panel has focus, cached so `git`
    /// runs once per cursor move instead of once per frame.
    preview: Option<SidebarPreview>,
}

/// The pane preview: the row it was built for, the checkout it came from, and
/// the text to draw.
struct SidebarPreview {
    key: Option<PreviewKey>,
    cwd: Option<std::path::PathBuf>,
    view: TextView,
}

/// What the preview was built for. Panel-scoped so switching panels always
/// rebuilds instead of showing the other panel's diff.
#[derive(Clone, Debug, PartialEq, Eq)]
enum PreviewKey {
    Files(RowKey),
    Branch(String),
    Commit(String),
    Stash(String),
}

impl Default for Sidebar {
    fn default() -> Self {
        Self {
            enabled: false,
            position: SidebarPosition::Left,
            width: SIDEBAR_WIDTH,
            entries: Vec::new(),
            changes: Vec::new(),
            panel: Panel::Files,
            branch_rows: Vec::new(),
            branch_selected: 0,
            branch_scroll: 0,
            commit_rows: Vec::new(),
            commit_selected: 0,
            commit_scroll: 0,
            stash_rows: Vec::new(),
            stash_selected: 0,
            stash_scroll: 0,
            confirm: None,
            input: None,
            op: None,
            collapsed: [false; 3],
            folded: HashSet::new(),
            query: String::new(),
            filtering: false,
            selected: 0,
            scroll: 0,
            cwd: None,
            loading: false,
            truncated: false,
            branch: BranchInfo::default(),
            worktree: None,
            area: Rect::new(0, 0, 0, 0),
            rows: Vec::new(),
            preview: None,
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
    commits: Vec<CommitRow>,
    stashes: Vec<StashRow>,
}

/// A destructive action the panel asks about before running it.
struct SidebarConfirm {
    summary: String,
    args: Vec<String>,
}

/// What the bottom-of-panel editor is collecting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SidebarInputKind {
    Commit,
    Amend,
    NewBranch,
    Stash,
}

struct SidebarInput {
    kind: SidebarInputKind,
    input: CmdLine,
}

struct SidebarOp {
    rx: Receiver<OpResult>,
}

struct OpResult {
    ok: bool,
    summary: String,
    detail: String,
}

impl App {
    /// Persisted preference for the next launch.
    pub fn sidebar_pref(&self) -> bool {
        self.sidebar.enabled
    }

    /// Apply `[sidebar]` from config: which edge the panel docks to and how
    /// many columns it takes.
    pub(crate) fn set_sidebar_layout(&mut self, position: SidebarPosition, width: u16) {
        self.sidebar.position = position;
        self.sidebar.width = width.clamp(
            eix_core::SidebarConfig::MIN_WIDTH,
            eix_core::SidebarConfig::MAX_WIDTH,
        );
    }

    pub(crate) fn set_sidebar_enabled(&mut self, enabled: bool) {
        if self.sidebar.enabled == enabled {
            return;
        }
        self.sidebar.enabled = enabled;
        if enabled {
            self.sidebar_scanned_at = None;
        } else {
            self.clear_sidebar_geometry();
        }
    }

    pub(super) fn toggle_sidebar(&mut self) {
        let enabled = !self.sidebar.enabled;
        self.set_sidebar_enabled(enabled);
        if enabled {
            // Opening the panel is a request to work in it: the next keystroke
            // should move the cursor, not type into the draft.
            self.focus_sidebar();
            self.status = "git changes · j/k move · Enter diff · i back to the prompt".into();
        } else {
            self.status = "sidebar closed".into();
        }
    }

    /// The sidebar only takes columns it can spare: the panes keep a readable
    /// width on narrow terminals.
    pub(super) fn sidebar_visible(&self, area: Rect) -> bool {
        self.sidebar.enabled
            && area.height >= 3
            && area.width >= self.sidebar.width + SIDEBAR_MIN_PANE_WIDTH
    }

    /// True while the panel owns the keyboard: the panes then show the change
    /// under its cursor instead of the sessions. Losing focus (`Esc`, `i` or
    /// `q`) brings the sessions back, so nothing has to be unwound.
    pub(super) fn sidebar_preview_active(&self) -> bool {
        self.sidebar.enabled && self.focus == Focus::Sidebar
    }

    /// Rebuild the pane preview when the cursor moved to another row, or the
    /// panel re-rooted to another checkout. Caching matters: building a file's
    /// diff shells out to `git`, which must not happen on every frame.
    pub(super) fn refresh_sidebar_preview(&mut self) {
        let cwd = self.sidebar.cwd.clone();
        let panel = self.sidebar.panel;
        if panel != Panel::Files {
            let key = match panel {
                Panel::Branches => self
                    .sidebar
                    .branch_rows
                    .get(self.sidebar.branch_selected)
                    .map(|row| PreviewKey::Branch(row.name.clone())),
                Panel::Commits => self
                    .sidebar
                    .commit_rows
                    .get(self.sidebar.commit_selected)
                    .map(|row| PreviewKey::Commit(row.hash.clone())),
                Panel::Stash => self
                    .sidebar
                    .stash_rows
                    .get(self.sidebar.stash_selected)
                    .map(|row| PreviewKey::Stash(row.reference.clone())),
                Panel::Files => None,
            };
            if self
                .sidebar
                .preview
                .as_ref()
                .is_some_and(|preview| preview.key == key && preview.cwd == cwd)
            {
                return;
            }
            let view = match (cwd.as_deref(), panel) {
                (Some(cwd), Panel::Branches) => {
                    match self.sidebar.branch_rows.get(self.sidebar.branch_selected) {
                        Some(row) => {
                            let (title, text, hint) = branch_preview(cwd, row);
                            TextView::new(title, &text).with_diff(hint)
                        }
                        None => TextView::new("branches", "no local branches"),
                    }
                }
                (Some(cwd), Panel::Commits) => {
                    match self.sidebar.commit_rows.get(self.sidebar.commit_selected) {
                        Some(row) => {
                            let (title, text, hint) = commit_preview(cwd, row);
                            TextView::new(title, &text).with_diff(hint)
                        }
                        None => TextView::new("commits", "no commits yet"),
                    }
                }
                (Some(cwd), Panel::Stash) => {
                    match self.sidebar.stash_rows.get(self.sidebar.stash_selected) {
                        Some(row) => {
                            let (title, text, hint) = stash_preview(cwd, row);
                            TextView::new(title, &text).with_diff(hint)
                        }
                        None => TextView::new("stash", "nothing stashed"),
                    }
                }
                _ => TextView::new(panel.label(), "j/k to preview an entry"),
            };
            self.sidebar.preview = Some(SidebarPreview { key, cwd, view });
            return;
        }
        let row = self.sidebar.entries.get(self.sidebar.selected).cloned();
        let key = match &row {
            Some(row) => row_key(row, &self.sidebar.changes).map(PreviewKey::Files),
            None => None,
        };
        if self
            .sidebar
            .preview
            .as_ref()
            .is_some_and(|preview| preview.key == key && preview.cwd == cwd)
        {
            return;
        }
        let view = match change_preview(cwd.as_deref(), row.as_ref(), &self.sidebar.changes) {
            Some((title, text, path_hint)) => TextView::new(title, &text).with_diff(path_hint),
            // A stage header owns no diff of its own; say so instead of leaving
            // the panes blank.
            None => TextView::new(
                "git changes",
                "j/k to a file or a directory to preview its diff",
            ),
        };
        self.sidebar.preview = Some(SidebarPreview { key, cwd, view });
    }

    /// Draw the cursor's change into the pane area, with the same syntax
    /// highlighting the `Enter` overlay uses.
    pub(super) fn draw_sidebar_preview(&mut self, frame: &mut Frame, area: Rect) {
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
            .sidebar
            .preview
            .as_ref()
            .map(|preview| preview.view.title.clone())
            .unwrap_or_default();
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(composer_focus(theme)).bg(background))
            .style(Style::default().bg(background))
            .title(Span::styled(format!(" {title} "), muted))
            .title_bottom(Span::styled(
                " Tab folds · Enter opens · Esc back to the session ",
                muted,
            ));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if inner.width == 0 || inner.height == 0 {
            return;
        }
        let height = inner.height as usize;
        let body: Vec<Line> = {
            let Some(preview) = self.sidebar.preview.as_mut() else {
                return;
            };
            if preview.view.diff.is_some() {
                preview
                    .view
                    .highlighted(theme, background)
                    .iter()
                    .take(height)
                    .cloned()
                    .collect()
            } else {
                preview
                    .view
                    .lines
                    .iter()
                    .take(height)
                    .map(|line| Line::from(line.clone()))
                    .collect()
            }
        };
        frame.render_widget(
            Paragraph::new(body).style(Style::default().fg(composer_text(theme)).bg(background)),
            inner,
        );
    }

    /// Split the body into `(sidebar, panes)` according to `[sidebar]
    /// position`. `None` means the body stays whole: the panel is off or the
    /// panes would be squeezed below a readable width.
    pub(super) fn sidebar_body_split(&self, area: Rect) -> Option<(Rect, Rect)> {
        if !self.sidebar_visible(area) {
            return None;
        }
        let panel = Constraint::Length(self.sidebar.width);
        let panes = Constraint::Min(20);
        let chunks = match self.sidebar.position {
            SidebarPosition::Left => Layout::horizontal([panel, panes]).split(area),
            SidebarPosition::Right => Layout::horizontal([panes, panel]).split(area),
        };
        Some(match self.sidebar.position {
            SidebarPosition::Left => (chunks[0], chunks[1]),
            SidebarPosition::Right => (chunks[1], chunks[0]),
        })
    }

    pub(super) fn clear_sidebar_geometry(&mut self) {
        self.sidebar.area = Rect::new(0, 0, 0, 0);
        self.sidebar.rows.clear();
        self.sidebar.filtering = false;
        // A hidden panel cannot own the keyboard; hand focus back to the prompt
        // so keys keep going somewhere the user can see.
        if self.focus == Focus::Sidebar {
            self.focus = Focus::Input;
        }
    }

    fn sidebar_cwd(&self) -> Option<std::path::PathBuf> {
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
    pub(super) fn refresh_sidebar(&mut self) {
        // A finished write reports once, then forces an immediate rescan so the
        // panels show the repository as it is now.
        let finished = self
            .sidebar
            .op
            .as_ref()
            .and_then(|op| op.rx.try_recv().ok());
        if let Some(result) = finished {
            self.sidebar.op = None;
            self.status = if result.ok {
                result.summary
            } else {
                format!("{}: {}", result.summary, result.detail.trim())
            };
            self.sidebar_scanned_at = None;
            self.sidebar.preview = None;
        }
        let result = self
            .sidebar_scan
            .as_ref()
            .and_then(|scan| scan.rx.try_recv().ok());
        if let Some(result) = result {
            self.sidebar_scan = None;
            self.sidebar_scanned_at = Some(Instant::now());
            self.sidebar.loading = false;
            if self.sidebar.cwd.as_ref() != Some(&result.cwd) {
                self.sidebar.cwd = Some(result.cwd);
                self.sidebar.selected = 0;
                self.sidebar.scroll = 0;
            }
            self.sidebar.changes = result.changes;
            self.sidebar.truncated = result.truncated;
            self.sidebar.branch = result.branch;
            self.sidebar.worktree = result.worktree;
            self.sidebar.branch_rows = result.branches;
            self.sidebar.commit_rows = result.commits;
            self.sidebar.stash_rows = result.stashes;
            self.sidebar.branch_selected = self
                .sidebar
                .branch_selected
                .min(self.sidebar.branch_rows.len().saturating_sub(1));
            self.sidebar.commit_selected = self
                .sidebar
                .commit_selected
                .min(self.sidebar.commit_rows.len().saturating_sub(1));
            self.sidebar.stash_selected = self
                .sidebar
                .stash_selected
                .min(self.sidebar.stash_rows.len().saturating_sub(1));
            self.rebuild_sidebar_rows();
            // The tree moved under the preview: drop the cached diff so the
            // panes show the file's current contents.
            self.sidebar.preview = None;
        }
        if !self.sidebar.enabled || self.sidebar_scan.is_some() {
            return;
        }
        // Focusing a pane in another directory re-roots the panel right away
        // instead of waiting for the periodic refresh.
        if self
            .sidebar_cwd()
            .is_some_and(|cwd| self.sidebar.cwd.as_ref() != Some(&cwd))
        {
            self.sidebar_scanned_at = None;
        }
        let stale = self
            .sidebar_scanned_at
            .is_none_or(|at| at.elapsed() >= SCAN_INTERVAL);
        if stale {
            self.start_sidebar_scan();
        }
    }

    fn start_sidebar_scan(&mut self) {
        let Some(cwd) = self.sidebar_cwd() else {
            self.sidebar.changes.clear();
            self.rebuild_sidebar_rows();
            return;
        };
        let (tx, rx) = std::sync::mpsc::channel();
        let scanned = cwd.clone();
        // A failed spawn leaves the panel showing the previous result; the next
        // tick retries, so the UI never blocks on git.
        if std::thread::Builder::new()
            .name("eix-sidebar".into())
            .spawn(move || {
                let scan = scan_changes(&scanned);
                let _ = tx.send(ScanResult {
                    cwd: scanned,
                    changes: scan.changes,
                    truncated: scan.truncated,
                    branch: scan.branch,
                    worktree: scan.worktree,
                    branches: scan.branches,
                    commits: scan.commits,
                    stashes: scan.stashes,
                });
            })
            .is_err()
        {
            return;
        }
        self.sidebar_scan = Some(Scan { rx });
        self.sidebar.loading = true;
    }

    /// Rebuild the visible rows from the changes, the folded groups and
    /// directories, and the filter, keeping the cursor on the same row when it
    /// is still listed.
    fn rebuild_sidebar_rows(&mut self) {
        let focused = self
            .sidebar
            .entries
            .get(self.sidebar.selected)
            .and_then(|row| row_key(row, &self.sidebar.changes));
        let needle = self.sidebar.query.to_lowercase();
        let mut rows = Vec::new();
        for stage in Stage::ALL {
            let matching: Vec<usize> = self
                .sidebar
                .changes
                .iter()
                .enumerate()
                .filter(|(_, change)| change.stage == stage)
                .filter(|(_, change)| {
                    needle.is_empty() || change.path.to_lowercase().contains(&needle)
                })
                .map(|(index, _)| index)
                .collect();
            if matching.is_empty() {
                continue;
            }
            rows.push(ChangeRow::Header {
                stage,
                count: matching.len(),
            });
            if self.sidebar.collapsed[stage.index()] {
                continue;
            }
            let mut tree = DirTree::default();
            for index in matching {
                let parts: Vec<&str> = self.sidebar.changes[index].path.split('/').collect();
                tree.insert(&parts, index);
            }
            push_tree_rows(
                &tree,
                stage,
                "",
                0,
                &self.sidebar.folded,
                &self.sidebar.changes,
                &mut rows,
            );
        }
        self.sidebar.entries = rows;
        if let Some(key) = focused {
            if let Some(index) = self
                .sidebar
                .entries
                .iter()
                .position(|row| row_key(row, &self.sidebar.changes).as_ref() == Some(&key))
            {
                self.sidebar.selected = index;
            }
        }
        self.clamp_sidebar_selection();
        self.snap_sidebar_selection();
    }

    fn clamp_sidebar_selection(&mut self) {
        if self.sidebar.entries.is_empty() {
            self.sidebar.selected = 0;
            self.sidebar.scroll = 0;
            return;
        }
        self.sidebar.selected = self.sidebar.selected.min(self.sidebar.entries.len() - 1);
    }

    /// Keep the cursor on a row `j`/`k` could have stopped on. Expanded stage
    /// headers are context, so the cursor prefers the directory or file under
    /// them; a folded stage's header is a stop in its own right.
    fn snap_sidebar_selection(&mut self) {
        if self.sidebar.entries.is_empty() {
            return;
        }
        let collapsed = self.sidebar.collapsed;
        if self.sidebar.entries[self.sidebar.selected].is_stop(&collapsed) {
            return;
        }
        if let Some(index) = (self.sidebar.selected..self.sidebar.entries.len())
            .find(|index| self.sidebar.entries[*index].is_stop(&collapsed))
        {
            self.sidebar.selected = index;
            return;
        }
        if let Some(index) = (0..self.sidebar.selected)
            .rev()
            .find(|index| self.sidebar.entries[*index].is_stop(&collapsed))
        {
            self.sidebar.selected = index;
        }
    }

    fn focus_sidebar(&mut self) {
        self.focus = Focus::Sidebar;
        self.pending_leader = false;
        self.esc_at = None;
    }

    /// Move the cursor by `delta` stops, stepping over expanded stage headers.
    fn move_sidebar(&mut self, delta: isize) {
        if delta == 0 || self.sidebar.entries.is_empty() {
            return;
        }
        let collapsed = self.sidebar.collapsed;
        let step: isize = if delta > 0 { 1 } else { -1 };
        let mut index = self.sidebar.selected as isize;
        for _ in 0..delta.unsigned_abs() {
            let mut probe = index + step;
            let mut landed = false;
            while probe >= 0 && (probe as usize) < self.sidebar.entries.len() {
                if self.sidebar.entries[probe as usize].is_stop(&collapsed) {
                    index = probe;
                    landed = true;
                    break;
                }
                probe += step;
            }
            if !landed {
                break;
            }
        }
        self.sidebar.selected = index.max(0) as usize;
    }

    /// Fold or unfold whatever the cursor is in: a directory folds itself, a
    /// file folds the directory holding it, and a stage header folds the stage.
    /// A folded directory keeps its own row, so the cursor stays on it and
    /// `Tab` immediately unfolds it again.
    fn toggle_sidebar_fold(&mut self) {
        let target = match self.sidebar.entries.get(self.sidebar.selected) {
            Some(ChangeRow::Header { stage, .. }) => FoldTarget::Stage(*stage),
            Some(ChangeRow::Dir { stage, path, .. }) => FoldTarget::Dir(*stage, path.clone()),
            Some(ChangeRow::File { index, .. }) => match self.sidebar.changes.get(*index) {
                Some(change) => match change.path.rsplit_once('/') {
                    Some((dir, _)) => FoldTarget::Dir(change.stage, dir.to_string()),
                    // A file at the repository root has no directory of its own,
                    // so folding it falls back to the stage it belongs to.
                    None => FoldTarget::Stage(change.stage),
                },
                None => return,
            },
            None => return,
        };
        match target {
            FoldTarget::Stage(stage) => {
                self.sidebar.collapsed[stage.index()] = !self.sidebar.collapsed[stage.index()];
                self.rebuild_sidebar_rows();
            }
            FoldTarget::Dir(stage, path) => {
                let key = (stage, path.clone());
                if !self.sidebar.folded.remove(&key) {
                    self.sidebar.folded.insert(key);
                }
                self.rebuild_sidebar_rows();
                // Folding from a file removes that file's row, so move the
                // cursor onto the directory that swallowed it.
                if let Some(index) = self.sidebar.entries.iter().position(|row| {
                    matches!(row, ChangeRow::Dir { stage: row_stage, path: row_path, .. }
                        if *row_stage == stage && *row_path == path)
                }) {
                    self.sidebar.selected = index;
                }
            }
        }
        self.snap_sidebar_selection();
    }

    /// Open the cursor's entry in the scrollable overlay: a change, a branch's
    /// log, a commit's patch or a stash's contents.
    fn open_sidebar_diff(&mut self) {
        let Some(cwd) = self.sidebar.cwd.clone() else {
            return;
        };
        let (title, text, hint) = match self.sidebar.panel {
            Panel::Files => {
                let row = self.sidebar.entries.get(self.sidebar.selected).cloned();
                match change_preview(Some(&cwd), row.as_ref(), &self.sidebar.changes) {
                    Some(preview) => preview,
                    None => return,
                }
            }
            Panel::Branches => match self.sidebar.branch_rows.get(self.sidebar.branch_selected) {
                Some(row) => branch_preview(&cwd, row),
                None => return,
            },
            Panel::Commits => match self.sidebar.commit_rows.get(self.sidebar.commit_selected) {
                Some(row) => commit_preview(&cwd, row),
                None => return,
            },
            Panel::Stash => match self.sidebar.stash_rows.get(self.sidebar.stash_selected) {
                Some(row) => stash_preview(&cwd, row),
                None => return,
            },
        };
        self.open_highlighted_diff(title, &text, hint);
    }

    /// Path the cursor acts on: the file itself, or the directory row.
    fn selected_path(&self) -> Option<(String, Stage)> {
        match self.sidebar.entries.get(self.sidebar.selected) {
            Some(ChangeRow::File { index, .. }) => {
                let change = self.sidebar.changes.get(*index)?;
                Some((change.path.clone(), change.stage))
            }
            Some(ChangeRow::Dir { stage, path, .. }) => Some((path.clone(), *stage)),
            _ => None,
        }
    }

    /// Cursor movement, paging and jumps, routed to the visible panel.
    fn move_panel(&mut self, delta: isize) {
        match self.sidebar.panel {
            Panel::Files => self.move_sidebar(delta),
            Panel::Branches => {
                let len = self.sidebar.branch_rows.len();
                self.sidebar.branch_selected = step_index(self.sidebar.branch_selected, delta, len);
                self.sidebar.preview = None;
            }
            Panel::Commits => {
                let len = self.sidebar.commit_rows.len();
                self.sidebar.commit_selected = step_index(self.sidebar.commit_selected, delta, len);
                self.sidebar.preview = None;
            }
            Panel::Stash => {
                let len = self.sidebar.stash_rows.len();
                self.sidebar.stash_selected = step_index(self.sidebar.stash_selected, delta, len);
                self.sidebar.preview = None;
            }
        }
    }

    fn jump_panel(&mut self, last: bool) {
        match self.sidebar.panel {
            Panel::Files => {
                self.sidebar.selected = if last {
                    self.sidebar.entries.len().saturating_sub(1)
                } else {
                    0
                };
                self.snap_sidebar_selection();
            }
            Panel::Branches => {
                self.sidebar.branch_selected = if last {
                    self.sidebar.branch_rows.len().saturating_sub(1)
                } else {
                    0
                };
            }
            Panel::Commits => {
                self.sidebar.commit_selected = if last {
                    self.sidebar.commit_rows.len().saturating_sub(1)
                } else {
                    0
                };
            }
            Panel::Stash => {
                self.sidebar.stash_selected = if last {
                    self.sidebar.stash_rows.len().saturating_sub(1)
                } else {
                    0
                };
            }
        }
        self.sidebar.preview = None;
    }

    fn select_panel(&mut self, panel: Panel) {
        if self.sidebar.panel == panel {
            return;
        }
        self.sidebar.panel = panel;
        self.sidebar.preview = None;
        self.status = format!(
            "{} · j/k move · Enter opens{}",
            panel.label(),
            match panel {
                Panel::Files => " · s stage · u unstage · d discard",
                Panel::Branches => " · Enter checks out · n new · d delete",
                Panel::Commits => " · c commits the index",
                Panel::Stash => " · a apply · x pop · d drop",
            }
        );
    }

    fn page_panel(&mut self, direction: isize) {
        let page = (self.sidebar.area.height.saturating_sub(4) as isize).max(1);
        self.move_panel(page * direction);
    }

    /// Stage the cursor's file or directory.
    fn stage_selected(&mut self) {
        let Some(cwd) = self.sidebar.cwd.clone() else {
            return;
        };
        let Some((path, stage)) = self.selected_path() else {
            return;
        };
        if stage == Stage::Staged {
            self.status = format!("{path} is already staged (u unstages it)");
            return;
        }
        self.run_sidebar_op(cwd, vec!["add".into(), "--".into(), path]);
    }

    /// Take the cursor's file or directory back out of the index.
    fn unstage_selected(&mut self) {
        let Some(cwd) = self.sidebar.cwd.clone() else {
            return;
        };
        let Some((path, stage)) = self.selected_path() else {
            return;
        };
        if stage != Stage::Staged {
            self.status = "only staged changes can be unstaged".into();
            return;
        }
        // A repository without commits has no HEAD to reset against.
        let args = if git_capture(&cwd, &["rev-parse", "--verify", "HEAD"]).is_some() {
            vec!["reset".into(), "HEAD".into(), "--".into(), path]
        } else {
            vec!["rm".into(), "--cached".into(), "--".into(), path]
        };
        self.run_sidebar_op(cwd, args);
    }

    /// Ask before throwing away the cursor's worktree change.
    fn discard_selected(&mut self) {
        let Some((path, stage)) = self.selected_path() else {
            return;
        };
        if stage == Stage::Staged {
            self.status = "unstage that change first (u), then discard it".into();
            return;
        }
        let args = if stage == Stage::Untracked {
            vec!["clean".into(), "-fd".into(), "--".into(), path.clone()]
        } else {
            vec!["checkout".into(), "--".into(), path.clone()]
        };
        self.sidebar.confirm = Some(SidebarConfirm {
            summary: format!("discard changes in {path}? this cannot be undone"),
            args,
        });
    }

    fn start_commit_input(&mut self, amend: bool) {
        if self.sidebar.op.is_some() {
            self.status = "git is still running".into();
            return;
        }
        let staged = self
            .sidebar
            .changes
            .iter()
            .any(|change| change.stage == Stage::Staged);
        if !staged && !amend {
            self.status = "nothing staged: press s on a change first".into();
            return;
        }
        self.sidebar.input = Some(SidebarInput {
            kind: if amend {
                SidebarInputKind::Amend
            } else {
                SidebarInputKind::Commit
            },
            input: CmdLine::new('>'),
        });
        self.status = if amend {
            "amend the last commit · Enter confirms · Esc cancels".into()
        } else {
            "commit message · Enter commits · Esc cancels".into()
        };
    }

    fn start_branch_input(&mut self) {
        self.sidebar.input = Some(SidebarInput {
            kind: SidebarInputKind::NewBranch,
            input: CmdLine::new('>'),
        });
        self.status = "new branch from HEAD · Enter creates and checks it out".into();
    }

    fn start_stash_input(&mut self) {
        self.sidebar.input = Some(SidebarInput {
            kind: SidebarInputKind::Stash,
            input: CmdLine::new('>'),
        });
        self.status = "stash message (optional) · Enter stashes · Esc cancels".into();
    }

    fn commit_input_done(&mut self) {
        let Some(input) = self.sidebar.input.take() else {
            return;
        };
        let message = input.input.text.trim().to_string();
        let Some(cwd) = self.sidebar.cwd.clone() else {
            return;
        };
        let args = match input.kind {
            SidebarInputKind::Commit => {
                if message.is_empty() {
                    self.status = "empty message: commit cancelled".into();
                    return;
                }
                vec!["commit".into(), "-m".into(), message]
            }
            SidebarInputKind::Amend => {
                let mut args = vec!["commit".into(), "--amend".into()];
                if !message.is_empty() {
                    args.push("-m".into());
                    args.push(message);
                } else {
                    args.push("--no-edit".into());
                }
                args
            }
            SidebarInputKind::NewBranch => {
                if message.is_empty() {
                    self.status = "empty branch name: cancelled".into();
                    return;
                }
                vec!["switch".into(), "-c".into(), message]
            }
            SidebarInputKind::Stash => {
                let mut args = vec!["stash".into(), "push".into(), "-u".into()];
                if !message.is_empty() {
                    args.push("-m".into());
                    args.push(message);
                }
                args
            }
        };
        self.run_sidebar_op(cwd, args);
    }

    fn handle_sidebar_input(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Enter => self.commit_input_done(),
            KeyCode::Esc => {
                self.sidebar.input = None;
                self.status = "cancelled".into();
            }
            KeyCode::Backspace => {
                if let Some(input) = self.sidebar.input.as_mut() {
                    input.input.backspace();
                }
            }
            KeyCode::Delete => {
                if let Some(input) = self.sidebar.input.as_mut() {
                    input.input.delete();
                }
            }
            KeyCode::Left => {
                if let Some(input) = self.sidebar.input.as_mut() {
                    input.input.left();
                }
            }
            KeyCode::Right => {
                if let Some(input) = self.sidebar.input.as_mut() {
                    input.input.right();
                }
            }
            KeyCode::Home => {
                if let Some(input) = self.sidebar.input.as_mut() {
                    input.input.home();
                }
            }
            KeyCode::End => {
                if let Some(input) = self.sidebar.input.as_mut() {
                    input.input.end();
                }
            }
            KeyCode::Char('u') if ctrl => {
                if let Some(input) = self.sidebar.input.as_mut() {
                    input.input.kill_to_start();
                }
            }
            KeyCode::Char('k') if ctrl => {
                if let Some(input) = self.sidebar.input.as_mut() {
                    input.input.kill_to_end();
                }
            }
            KeyCode::Char('w') if ctrl => {
                if let Some(input) = self.sidebar.input.as_mut() {
                    input.input.kill_word();
                }
            }
            KeyCode::Char(ch) if !ctrl => {
                if let Some(input) = self.sidebar.input.as_mut() {
                    input.input.insert_char(ch);
                }
            }
            _ => {}
        }
    }

    fn execute_sidebar_confirm(&mut self, yes: bool) {
        let Some(confirm) = self.sidebar.confirm.take() else {
            return;
        };
        if !yes {
            self.status = "cancelled".into();
            return;
        }
        let Some(cwd) = self.sidebar.cwd.clone() else {
            return;
        };
        self.run_sidebar_op(cwd, confirm.args);
    }

    /// Run a git command on a scratch thread and report the result on the next
    /// tick, so the panel never blocks on the network or a big checkout.
    fn run_sidebar_op(&mut self, cwd: std::path::PathBuf, args: Vec<String>) {
        let (tx, rx) = std::sync::mpsc::channel();
        let shown = args.join(" ");
        let label = shown.clone();
        if std::thread::Builder::new()
            .name("eix-sidebar-op".into())
            .spawn(move || {
                let output = std::process::Command::new("git")
                    .args(&args)
                    .current_dir(&cwd)
                    .stdin(std::process::Stdio::null())
                    .output();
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
            self.status = "could not start git".into();
            return;
        }
        self.sidebar.op = Some(SidebarOp { rx });
        self.status = format!("git {label}…");
    }

    /// Network and history operations, available from every panel.
    fn sidebar_remote_op(&mut self, args: &[&str]) {
        let Some(cwd) = self.sidebar.cwd.clone() else {
            return;
        };
        self.run_sidebar_op(cwd, args.iter().map(|arg| arg.to_string()).collect());
    }

    fn checkout_selected_branch(&mut self) {
        let Some(cwd) = self.sidebar.cwd.clone() else {
            return;
        };
        let Some(row) = self
            .sidebar
            .branch_rows
            .get(self.sidebar.branch_selected)
            .cloned()
        else {
            return;
        };
        if row.current {
            self.status = format!("already on {}", row.name);
            return;
        }
        self.run_sidebar_op(cwd, vec!["switch".into(), row.name]);
    }

    fn delete_selected_branch(&mut self) {
        let Some(row) = self
            .sidebar
            .branch_rows
            .get(self.sidebar.branch_selected)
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

    fn drop_selected_stash(&mut self) {
        let Some(row) = self
            .sidebar
            .stash_rows
            .get(self.sidebar.stash_selected)
            .cloned()
        else {
            return;
        };
        self.ask_confirm(
            format!("drop {}? this cannot be undone", row.reference),
            vec!["stash".into(), "drop".into(), row.reference],
        );
    }

    fn push_current_branch(&mut self) {
        let Some(cwd) = self.sidebar.cwd.clone() else {
            return;
        };
        let Some(head) = self.sidebar.branch.head.clone() else {
            self.status = "detached HEAD: nothing to push".into();
            return;
        };
        if self.sidebar.branch.upstream.is_some() {
            self.run_sidebar_op(cwd, vec!["push".into()]);
        } else {
            self.run_sidebar_op(cwd, vec!["push".into(), "-u".into(), "origin".into(), head]);
        }
    }

    fn ask_confirm(&mut self, summary: String, args: Vec<String>) {
        self.status = format!("{summary} · y/n");
        self.sidebar.confirm = Some(SidebarConfirm { summary, args });
    }

    pub(super) fn handle_sidebar_key(&mut self, key: KeyEvent, tx: &UnboundedSender<Command>) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        // A destructive action asks first, and owns the keyboard while it does.
        if self.sidebar.confirm.is_some() {
            match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') => self.execute_sidebar_confirm(true),
                KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                    self.execute_sidebar_confirm(false)
                }
                _ => {}
            }
            return;
        }
        // The commit/branch/stash editor is modal too.
        if self.sidebar.input.is_some() {
            self.handle_sidebar_input(key);
            return;
        }
        // The filter is modal: every key edits it until Enter or Esc.
        if self.sidebar.filtering {
            match key.code {
                KeyCode::Enter => {
                    self.sidebar.filtering = false;
                }
                KeyCode::Esc => {
                    self.sidebar.filtering = false;
                    self.sidebar.query.clear();
                    self.rebuild_sidebar_rows();
                }
                KeyCode::Backspace => {
                    self.sidebar.query.pop();
                    self.rebuild_sidebar_rows();
                }
                KeyCode::Char(character) if !ctrl => {
                    self.sidebar.query.push(character);
                    self.rebuild_sidebar_rows();
                }
                _ => {}
            }
            return;
        }
        // A pending chord still resolves: `Space e` closes the panel again.
        if self.pending_leader {
            self.pending_leader = false;
            if let Some(action) = self.keybinds.leader_action(key) {
                self.run_key_action(action, tx);
            }
            return;
        }
        // `Space` stays the leader here, as everywhere else: folding is `Tab`,
        // so `Space e` can close the panel from inside it.
        if self.keybinds.is_leader(key) {
            self.begin_leader();
            return;
        }
        // Panel tabs, the way lazygit numbers its left column.
        if let KeyCode::Char(character @ '1'..='4') = key.code {
            let panel = Panel::ALL[(character as u8 - b'1') as usize];
            self.select_panel(panel);
            return;
        }
        match key.code {
            // `i` is the vim-style way back into the draft; Esc and `q` keep
            // working so a stray keystroke never traps the cursor in the panel.
            KeyCode::Char('i') | KeyCode::Esc | KeyCode::Char('q') if !ctrl => self.focus_input(),
            KeyCode::Char('j') | KeyCode::Down if !ctrl => self.move_panel(1),
            KeyCode::Char('k') | KeyCode::Up if !ctrl => self.move_panel(-1),
            KeyCode::Char('f') if ctrl => self.page_panel(1),
            KeyCode::Char('b') if ctrl => self.page_panel(-1),
            KeyCode::PageDown => self.page_panel(1),
            KeyCode::PageUp => self.page_panel(-1),
            KeyCode::Char('g') if !ctrl => self.jump_panel(false),
            KeyCode::Char('G') => self.jump_panel(true),
            KeyCode::Char(']') if !ctrl => {
                let panel = self.sidebar.panel.next(1);
                self.select_panel(panel);
            }
            KeyCode::Char('[') if !ctrl => {
                let panel = self.sidebar.panel.next(-1);
                self.select_panel(panel);
            }
            KeyCode::Char('/') if !ctrl && self.sidebar.panel == Panel::Files => {
                self.sidebar.filtering = true;
                self.sidebar.query.clear();
                self.rebuild_sidebar_rows();
            }
            // `Tab` folds instead of `Space`: the leader owns the space bar, so
            // one keypress can no longer mean both.
            KeyCode::Tab => {
                if self.sidebar.panel == Panel::Files {
                    self.toggle_sidebar_fold();
                }
            }
            // `z` stays as an alias for folding, for muscle memory from the
            // group-only panel this replaced.
            KeyCode::Char('z') if !ctrl && self.sidebar.panel == Panel::Files => {
                self.toggle_sidebar_fold()
            }
            // Enter acts on the entry: a branch is checked out, everything else
            // opens its full text. `o` always opens.
            KeyCode::Enter => match self.sidebar.panel {
                Panel::Branches => self.checkout_selected_branch(),
                _ => self.open_sidebar_diff(),
            },
            KeyCode::Char('o') if !ctrl => self.open_sidebar_diff(),
            KeyCode::Char('s') if !ctrl && self.sidebar.panel == Panel::Files => {
                self.stage_selected()
            }
            KeyCode::Char('u') if !ctrl && self.sidebar.panel == Panel::Files => {
                self.unstage_selected()
            }
            KeyCode::Char('d') if !ctrl => match self.sidebar.panel {
                Panel::Files => self.discard_selected(),
                Panel::Branches => self.delete_selected_branch(),
                Panel::Stash => self.drop_selected_stash(),
                Panel::Commits => {}
            },
            KeyCode::Char('c') if !ctrl && self.sidebar.panel != Panel::Branches => {
                self.start_commit_input(false)
            }
            KeyCode::Char('C') if self.sidebar.panel == Panel::Files => {
                self.start_commit_input(true)
            }
            KeyCode::Char('n') if !ctrl && self.sidebar.panel == Panel::Branches => {
                self.start_branch_input()
            }
            KeyCode::Char('S') => self.start_stash_input(),
            // Hand the path to the prompt, the same value the file picker
            // produces, so it can be asked about in place.
            KeyCode::Char('p') if !ctrl && self.sidebar.panel == Panel::Files => {
                if let Some((path, _)) = self.selected_path() {
                    self.insert_prompt(&format!("@{path}"));
                }
            }
            KeyCode::Char('r') if !ctrl => {
                self.sidebar_scanned_at = None;
                self.status = "refreshing…".into();
            }
            KeyCode::Char('F') => self.sidebar_remote_op(&["fetch", "--all", "--prune"]),
            KeyCode::Char('L') => self.sidebar_remote_op(&["pull", "--ff-only"]),
            KeyCode::Char('P') => self.push_current_branch(),
            KeyCode::Char('a') if !ctrl && self.sidebar.panel == Panel::Stash => {
                if let Some(row) = self.sidebar.stash_rows.get(self.sidebar.stash_selected) {
                    let reference = row.reference.clone();
                    self.sidebar_remote_op(&["stash", "apply", &reference]);
                }
            }
            KeyCode::Char('x') if !ctrl && self.sidebar.panel == Panel::Stash => {
                if let Some(row) = self.sidebar.stash_rows.get(self.sidebar.stash_selected) {
                    let reference = row.reference.clone();
                    self.sidebar_remote_op(&["stash", "pop", &reference]);
                }
            }
            _ => {}
        }
    }

    /// Return true when the mouse event landed in the sidebar and was handled.
    pub(super) fn sidebar_mouse(&mut self, mouse: MouseEvent) -> bool {
        let area = self.sidebar.area;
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
                let hit = self.sidebar.rows.iter().position(|rect| {
                    mouse.column >= rect.x
                        && mouse.column < rect.x + rect.width
                        && mouse.row == rect.y
                });
                self.focus_sidebar();
                if let Some(index) = hit {
                    // Flat panels draw one line per entry, scrolled by their own
                    // offset, so the hit is translated back to an entry index.
                    match self.sidebar.panel {
                        Panel::Files => {
                            self.sidebar.selected = index;
                            // A click on a header or a directory folds it, matching
                            // what `Tab` does on the same row.
                            let foldable = matches!(
                                self.sidebar.entries.get(index),
                                Some(ChangeRow::Header { .. }) | Some(ChangeRow::Dir { .. })
                            );
                            if foldable {
                                self.toggle_sidebar_fold();
                            }
                        }
                        Panel::Branches => {
                            let target = self.sidebar.branch_scroll + index;
                            let len = self.sidebar.branch_rows.len();
                            self.sidebar.branch_selected = target.min(len.saturating_sub(1));
                            self.sidebar.preview = None;
                        }
                        Panel::Commits => {
                            let target = self.sidebar.commit_scroll + index;
                            let len = self.sidebar.commit_rows.len();
                            self.sidebar.commit_selected = target.min(len.saturating_sub(1));
                            self.sidebar.preview = None;
                        }
                        Panel::Stash => {
                            let target = self.sidebar.stash_scroll + index;
                            let len = self.sidebar.stash_rows.len();
                            self.sidebar.stash_selected = target.min(len.saturating_sub(1));
                            self.sidebar.preview = None;
                        }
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

    pub(super) fn draw_sidebar(&mut self, frame: &mut Frame, area: Rect) {
        let theme = self.theme;
        self.sidebar.area = area;
        self.sidebar.rows.clear();
        if area.width == 0 || area.height == 0 {
            return;
        }
        let focused = self.focus == Focus::Sidebar;
        let border = if focused {
            composer_focus(theme)
        } else {
            composer_inactive_border(theme)
        };
        // The scan owns the branch header: it comes from the same `git status`
        // run as the rows, so the title can never describe a different
        // checkout than the files below it.
        let branch = self.sidebar.branch.head.as_ref().map(|head| {
            let mut label = head.clone();
            if self.sidebar.branch.ahead > 0 {
                label.push_str(&format!(" ↑{}", self.sidebar.branch.ahead));
            }
            if self.sidebar.branch.behind > 0 {
                label.push_str(&format!(" ↓{}", self.sidebar.branch.behind));
            }
            label
        });
        let worktree = self
            .sidebar
            .worktree
            .as_ref()
            .map(|worktree| format!(" · wt:{worktree}"));
        let head = match (branch, worktree) {
            (Some(branch), Some(worktree)) => format!("{branch}{worktree}"),
            (Some(branch), None) => branch,
            (None, Some(worktree)) => worktree,
            (None, None) => String::new(),
        };
        let head = if head.is_empty() {
            String::new()
        } else {
            format!(" · {head}")
        };
        let (added, removed) = self
            .sidebar
            .changes
            .iter()
            .filter(|change| change.counted)
            .fold((0u32, 0u32), |(added, removed), change| {
                (added + change.added, removed + change.removed)
            });
        let totals = if added + removed > 0 {
            format!(" +{added} -{removed}")
        } else {
            String::new()
        };
        let truncated = if self.sidebar.truncated { " ·" } else { "" };
        let mut block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(border))
            .title(Span::styled(
                format!(" git{head}{totals}{truncated} "),
                Style::default().fg(composer_muted(theme)),
            ));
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
        // Panel tabs, the way lazygit labels its left column: the active one
        // keeps the accent colour, the others sit back in muted grey.
        let mut tabs = Vec::with_capacity(Panel::ALL.len() * 2);
        for (index, panel) in Panel::ALL.iter().enumerate() {
            if index > 0 {
                tabs.push(Span::styled(
                    " ",
                    Style::default().fg(composer_muted(theme)),
                ));
            }
            tabs.push(Span::styled(
                format!("{} {}", index + 1, panel.label()),
                if *panel == self.sidebar.panel {
                    Style::default()
                        .fg(composer_accent(theme))
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(composer_muted(theme))
                },
            ));
        }
        lines.push(Line::from(tabs));
        // The confirm prompt and the commit/branch editor take the row below
        // the tabs, so the list under them never jumps around.
        if let Some(confirm) = self.sidebar.confirm.as_ref() {
            lines.push(Line::from(Span::styled(
                truncate(&format!("{} · y/n", confirm.summary), width),
                Style::default().fg(composer_warn(theme)),
            )));
        } else if let Some(input) = self.sidebar.input.as_ref() {
            lines.push(Line::from(Span::styled(
                truncate(
                    &format!("{}{}", input.input.prompt, input.input.text),
                    width,
                ),
                Style::default().fg(composer_accent(theme)),
            )));
        }
        if self.sidebar.filtering {
            lines.push(Line::from(Span::styled(
                truncate(&format!("/{}", self.sidebar.query), width),
                Style::default().fg(composer_accent(theme)),
            )));
        }
        match self.sidebar.panel {
            Panel::Files => self.draw_files_panel(&mut lines, width, theme),
            Panel::Branches => {
                let rows: Vec<Line> = self
                    .sidebar
                    .branch_rows
                    .iter()
                    .enumerate()
                    .map(|(index, row)| {
                        branch_line(row, index == self.sidebar.branch_selected, width, theme)
                    })
                    .collect();
                self.draw_flat_panel(&mut lines, rows, self.sidebar.branch_selected);
            }
            Panel::Commits => {
                let rows: Vec<Line> = self
                    .sidebar
                    .commit_rows
                    .iter()
                    .enumerate()
                    .map(|(index, row)| {
                        commit_line(row, index == self.sidebar.commit_selected, width, theme)
                    })
                    .collect();
                self.draw_flat_panel(&mut lines, rows, self.sidebar.commit_selected);
            }
            Panel::Stash => {
                let rows: Vec<Line> = self
                    .sidebar
                    .stash_rows
                    .iter()
                    .enumerate()
                    .map(|(index, row)| {
                        stash_line(row, index == self.sidebar.stash_selected, width, theme)
                    })
                    .collect();
                self.draw_flat_panel(&mut lines, rows, self.sidebar.stash_selected);
            }
        }
        frame.render_widget(Paragraph::new(lines), inner);
    }

    /// The working tree panel: stage groups, directories and files.
    fn draw_files_panel(&mut self, lines: &mut Vec<Line>, width: usize, theme: Theme) {
        let available = (self.sidebar.area.height.saturating_sub(2) as usize)
            .saturating_sub(lines.len())
            .max(1);
        if self.sidebar.entries.is_empty() {
            let text = if self.sidebar.loading {
                "reading git…"
            } else if !self.sidebar.query.is_empty() {
                "no match"
            } else {
                "no uncommitted changes"
            };
            lines.push(Line::from(Span::styled(
                text,
                Style::default().fg(composer_muted(theme)),
            )));
        } else {
            let height = available;
            // Keep the selection inside the window before drawing, so a jump to
            // the last row scrolls instead of disappearing.
            if self.sidebar.selected < self.sidebar.scroll {
                self.sidebar.scroll = self.sidebar.selected;
            }
            if self.sidebar.selected >= self.sidebar.scroll + height {
                self.sidebar.scroll = self.sidebar.selected + 1 - height;
            }
            let end = (self.sidebar.scroll + height).min(self.sidebar.entries.len());
            for index in self.sidebar.scroll..end {
                let selected = index == self.sidebar.selected;
                let mut line = match &self.sidebar.entries[index] {
                    ChangeRow::Header { stage, count } => {
                        let glyph = if self.sidebar.collapsed[stage.index()] {
                            "▸"
                        } else {
                            "▾"
                        };
                        Line::from(Span::styled(
                            truncate(&format!("{glyph} {} ({count})", stage.label()), width),
                            Style::default()
                                .fg(composer_muted(theme))
                                .add_modifier(Modifier::BOLD),
                        ))
                    }
                    ChangeRow::Dir {
                        stage,
                        path,
                        depth,
                        files,
                        added,
                        removed,
                    } => {
                        let folded = self.sidebar.folded.contains(&(*stage, path.clone()));
                        let stats = DirStats {
                            files: *files,
                            added: *added,
                            removed: *removed,
                        };
                        dir_line(path, *depth, folded, stats, width, theme)
                    }
                    ChangeRow::File { index, depth } => {
                        file_line(&self.sidebar.changes[*index], *depth, width, theme)
                    }
                };
                if selected {
                    let style = Style::default().bg(composer_selection(theme));
                    for span in &mut line.spans {
                        span.style = span.style.patch(style);
                    }
                }
                lines.push(line);
                self.sidebar.rows.push(Rect::new(
                    self.sidebar.area.x + 1,
                    self.sidebar.area.y + lines.len() as u16,
                    width as u16,
                    1,
                ));
            }
        }
    }

    /// Push one flat panel's rows into view and append the visible slice.
    fn draw_flat_panel(
        &mut self,
        lines: &mut Vec<Line<'static>>,
        rows: Vec<Line<'static>>,
        selected: usize,
    ) {
        if rows.is_empty() {
            let text = if self.sidebar.loading {
                "reading git…"
            } else {
                "nothing to show"
            };
            lines.push(Line::from(Span::styled(
                text,
                Style::default().fg(composer_muted(self.theme)),
            )));
            return;
        }
        let available = (self.sidebar.area.height.saturating_sub(2) as usize)
            .saturating_sub(lines.len())
            .max(1);
        let scroll = match self.sidebar.panel {
            Panel::Branches => &mut self.sidebar.branch_scroll,
            Panel::Commits => &mut self.sidebar.commit_scroll,
            Panel::Stash => &mut self.sidebar.stash_scroll,
            Panel::Files => return,
        };
        if selected < *scroll {
            *scroll = selected;
        }
        if selected >= *scroll + available {
            *scroll = selected + 1 - available;
        }
        let total = rows.len();
        let end = (*scroll + available).min(total);
        for line in rows.into_iter().take(end).skip(*scroll) {
            lines.push(line);
            self.sidebar.rows.push(Rect::new(
                self.sidebar.area.x + 1,
                self.sidebar.area.y + lines.len() as u16,
                self.sidebar.area.width.saturating_sub(2),
                1,
            ));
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
    let reserve = UnicodeWidthStr::width(counts.as_str());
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
            if folded { "▸ " } else { "▾ " },
            Style::default().fg(composer_muted(theme)),
        ),
        Span::styled(
            truncate(&label, room),
            Style::default().fg(composer_text(theme)),
        ),
    ];
    if !counts.is_empty() {
        let shown = spans
            .iter()
            .map(|span| UnicodeWidthStr::width(span.content.as_ref()))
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
    let reserved = UnicodeWidthStr::width(marker) + UnicodeWidthStr::width(track.as_str());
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

/// One commit: short hash, subject, then the author's relative date.
fn commit_line(row: &CommitRow, selected: bool, width: usize, theme: Theme) -> Line<'static> {
    // The date is the optional tail; drop it before the subject when narrow.
    let date = truncate(&row.date, width / 3);
    let hash_width = row.short.chars().count() + 1;
    let date_width = UnicodeWidthStr::width(date.as_str()) + usize::from(!date.is_empty());
    let room = width.saturating_sub(hash_width + date_width).max(1);
    let mut spans = vec![
        Span::styled(
            format!("{} ", row.short),
            Style::default().fg(composer_accent(theme)),
        ),
        Span::styled(
            truncate(&row.subject, room),
            Style::default().fg(composer_text(theme)),
        ),
    ];
    if !date.is_empty() && width > 24 {
        let shown = spans
            .iter()
            .map(|span| UnicodeWidthStr::width(span.content.as_ref()))
            .sum::<usize>();
        let pad = width.saturating_sub(shown + UnicodeWidthStr::width(date.as_str()));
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
        .saturating_sub(UnicodeWidthStr::width(reference.as_str()))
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
fn file_line(change: &FileChange, depth: usize, width: usize, theme: Theme) -> Line<'static> {
    let counts = if change.counted {
        format!("+{} -{}", change.added, change.removed)
    } else {
        String::new()
    };
    let reserve = UnicodeWidthStr::width(counts.as_str());
    // indent + letter + space, then the counts and the gap before them.
    let room = width
        .saturating_sub(depth * 2 + 2 + reserve + usize::from(reserve > 0))
        .max(1);
    let mut spans = vec![Span::raw("  ".repeat(depth))];
    spans.extend([
        Span::styled(
            change.code.to_string(),
            Style::default().fg(status_color(change.code, theme)),
        ),
        Span::raw(" "),
        Span::styled(
            truncate(change.path.rsplit('/').next().unwrap_or(&change.path), room),
            Style::default().fg(composer_text(theme)),
        ),
    ]);
    if change.counted {
        let shown = spans
            .iter()
            .map(|span| UnicodeWidthStr::width(span.content.as_ref()))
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

fn status_color(status: char, theme: Theme) -> Color {
    match status {
        'M' | 'T' => composer_warn(theme),
        'A' | '?' | 'C' => composer_success(theme),
        'D' | 'U' => composer_danger(theme),
        'R' => composer_accent(theme),
        _ => composer_muted(theme),
    }
}

/// What one background scan found. Runs on the sidebar thread.
struct ScanOutput {
    changes: Vec<FileChange>,
    truncated: bool,
    branch: BranchInfo,
    /// Linked worktree path, when this checkout is not the main one.
    worktree: Option<String>,
    branches: Vec<BranchRow>,
    commits: Vec<CommitRow>,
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
            commits: Vec::new(),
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
        commits: scan_commits(cwd),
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
    let Some(text) = git_capture(
        cwd,
        &[
            "log",
            "-n",
            &COMMIT_LIMIT.to_string(),
            "--format=%H%x1f%h%x1f%s%x1f%an%x1f%ar",
        ],
    ) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| {
            let mut fields = line.split('\u{1f}');
            let hash = fields.next()?.to_string();
            let short = fields.next()?.to_string();
            let subject = fields.next()?.to_string();
            let author = fields.next().unwrap_or_default().to_string();
            let date = fields.next().unwrap_or_default().to_string();
            (!hash.is_empty()).then_some(CommitRow {
                hash,
                short,
                subject,
                author,
                date,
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
            "── {} {}\n{}",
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
        app.sidebar.changes = changes;
        app.rebuild_sidebar_rows();
        app
    }

    fn tx() -> UnboundedSender<Command> {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        tx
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
            "# branch.head feat/sidebar\0",
            "# branch.upstream origin/feat/sidebar\0",
            "# branch.ab +3 -2\0",
            "1 .M N... 100644 100644 100644 a b crates/a.rs\0",
        );
        let info = parse_branch_header(text);
        assert_eq!(info.head.as_deref(), Some("feat/sidebar"));
        assert_eq!(info.upstream.as_deref(), Some("origin/feat/sidebar"));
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
        let rows = &app.sidebar.entries;
        // staged header, `src/`, src/a.rs, unstaged header, `src/`, src/b.rs
        assert_eq!(rows.len(), 6);
        assert_eq!(
            rows[0],
            ChangeRow::Header {
                stage: Stage::Staged,
                count: 1
            }
        );
        assert!(matches!(
            &rows[1],
            ChangeRow::Dir { path, depth: 0, files: 1, .. } if path == "src"
        ));
        assert!(matches!(&rows[2], ChangeRow::File { depth: 1, .. }));
        // The cursor starts on a target row, never on the first header.
        assert_eq!(app.sidebar.selected, 1);

        let mut app = app;
        app.move_sidebar(1);
        assert_eq!(app.sidebar.selected, 2);
        app.move_sidebar(1);
        assert_eq!(app.sidebar.selected, 4, "stepped over the second header");
        app.move_sidebar(-1);
        assert_eq!(app.sidebar.selected, 2);
        app.move_sidebar(1);
        app.move_sidebar(1);
        assert_eq!(app.sidebar.selected, 5, "clamped at the last file");
    }

    #[test]
    fn folding_a_stage_hides_its_whole_tree() {
        let mut app = app_with(vec![change("src/a.rs", Stage::Staged, 'A')]);
        app.sidebar.selected = 0;
        app.toggle_sidebar_fold();
        assert_eq!(app.sidebar.entries.len(), 1, "header only");
        assert!(app.sidebar.collapsed[Stage::Staged.index()]);
        app.toggle_sidebar_fold();
        assert_eq!(app.sidebar.entries.len(), 3, "header, dir, file");
    }

    #[test]
    fn a_folded_stage_header_stays_reachable_from_the_keyboard() {
        let mut app = app_with(vec![
            change("src/a.rs", Stage::Unstaged, 'M'),
            change("notes.md", Stage::Untracked, '?'),
        ]);
        // Unstaged header, `src/`, `src/a.rs`, Untracked header, `notes.md`.
        assert_eq!(app.sidebar.entries.len(), 5);
        app.sidebar.collapsed[Stage::Untracked.index()] = true;
        app.rebuild_sidebar_rows();
        // A folded stage hides every row it owns, leaving only its header. The
        // cursor has to be able to land there, or `Tab` could never unfold it
        // and the mouse would be the only way in.
        assert_eq!(app.sidebar.selected, 1, "the dir under Unstaged");

        app.move_sidebar(1);
        assert_eq!(app.sidebar.selected, 2, "the unstaged file");
        app.move_sidebar(1);
        assert_eq!(app.sidebar.selected, 3, "the folded Untracked header");
        assert!(matches!(
            app.sidebar.entries[3],
            ChangeRow::Header {
                stage: Stage::Untracked,
                ..
            }
        ));

        // Tab on that header unfolds the stage, and the file becomes a stop.
        app.toggle_sidebar_fold();
        assert_eq!(app.sidebar.entries.len(), 5);
        app.move_sidebar(1);
        let Some(ChangeRow::File { index, .. }) = app.sidebar.entries.get(app.sidebar.selected)
        else {
            panic!("the cursor should rest on the untracked file");
        };
        assert_eq!(app.sidebar.changes[*index].path, "notes.md");
    }

    #[test]
    fn j_walks_from_unstaged_into_untracked() {
        // The reported case: two stages sitting next to each other, reached with
        // the keyboard instead of the mouse.
        let mut app = app_with(vec![
            change("src/a.rs", Stage::Unstaged, 'M'),
            change("src/b.rs", Stage::Unstaged, 'M'),
            change("notes.md", Stage::Untracked, '?'),
        ]);
        app.focus_sidebar();
        let tx = tx();
        let press = |app: &mut App, code: char| {
            app.handle_sidebar_key(KeyEvent::new(KeyCode::Char(code), KeyModifiers::NONE), &tx);
        };

        // [0] Unstaged header, [1] `src/`, [2] `src/a.rs`, [3] `src/b.rs`,
        // [4] Untracked header, [5] `notes.md`; the cursor starts on [1].
        press(&mut app, 'j');
        press(&mut app, 'j');
        assert_eq!(app.sidebar.selected, 3, "last unstaged file");
        press(&mut app, 'j');
        assert_eq!(app.sidebar.selected, 5, "stepped over the Untracked header");
        let Some(ChangeRow::File { index, .. }) = app.sidebar.entries.get(app.sidebar.selected)
        else {
            panic!("j should land on the untracked file");
        };
        assert_eq!(app.sidebar.changes[*index].stage, Stage::Untracked);

        press(&mut app, 'k');
        assert_eq!(app.sidebar.selected, 3, "k walks back into Unstaged");
    }

    #[test]
    fn folding_a_directory_hides_its_files_and_keeps_the_cursor() {
        let mut app = app_with(vec![
            change("src/app/a.rs", Stage::Staged, 'A'),
            change("src/lib.rs", Stage::Staged, 'M'),
        ]);
        // header, `src/`, `app/`, `a.rs`, `lib.rs`
        assert_eq!(app.sidebar.entries.len(), 5);
        assert!(matches!(
            &app.sidebar.entries[1],
            ChangeRow::Dir { path, files: 2, .. } if path == "src"
        ));

        // Folding the nested `src/app` hides only its own file: `src/lib.rs`
        // sits beside it and stays visible.
        app.sidebar.selected = 2;
        app.toggle_sidebar_fold();
        // The folded directory keeps its own row: header, src/, app/, lib.rs.
        assert_eq!(app.sidebar.entries.len(), 4, "header, src/, app/, lib.rs");
        assert!(app
            .sidebar
            .folded
            .contains(&(Stage::Staged, "src/app".to_string())));
        assert_eq!(
            app.sidebar.selected, 2,
            "the folded directory keeps the cursor"
        );

        app.toggle_sidebar_fold();
        assert_eq!(app.sidebar.entries.len(), 5, "unfolded again");
    }

    #[test]
    fn folding_a_top_directory_hides_everything_below_it() {
        let mut app = app_with(vec![
            change("src/app/a.rs", Stage::Staged, 'A'),
            change("src/lib.rs", Stage::Staged, 'M'),
        ]);
        app.sidebar.selected = 1;
        app.toggle_sidebar_fold();
        assert_eq!(app.sidebar.entries.len(), 2, "header and the folded src/");
        assert!(matches!(
            &app.sidebar.entries[1],
            ChangeRow::Dir { path, files: 2, .. } if path == "src"
        ));
    }

    #[test]
    fn folding_from_a_file_folds_the_directory_holding_it() {
        let mut app = app_with(vec![change("src/app/a.rs", Stage::Staged, 'A')]);
        app.sidebar.selected = 3;
        app.toggle_sidebar_fold();
        // `app/` folded, so `a.rs` is gone and the cursor sits on `app/`.
        assert_eq!(app.sidebar.entries.len(), 3);
        assert!(matches!(
            &app.sidebar.entries[2],
            ChangeRow::Dir { path, .. } if path == "src/app"
        ));
        assert_eq!(app.sidebar.selected, 2);
    }

    #[test]
    fn filter_keeps_only_matching_paths() {
        let mut app = app_with(vec![
            change("src/a.rs", Stage::Staged, 'A'),
            change("docs/b.md", Stage::Unstaged, 'M'),
        ]);
        app.sidebar.query = "b.md".into();
        app.rebuild_sidebar_rows();
        let paths: Vec<&str> = app
            .sidebar
            .entries
            .iter()
            .filter_map(|row| match row {
                ChangeRow::File { index, .. } => Some(app.sidebar.changes[*index].path.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(paths, vec!["docs/b.md"]);
        // The empty staged group is gone, not drawn as an empty header.
        assert_eq!(app.sidebar.entries.len(), 3, "header, docs/, b.md");
    }

    #[test]
    fn enter_opens_the_diff_and_i_returns_to_the_prompt() {
        let dir = std::env::temp_dir().join(format!(
            "eix-sidebar-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("notes.md"), "hello\nworld\n").unwrap();

        let mut app = app_with(vec![change("notes.md", Stage::Untracked, '?')]);
        app.sidebar.cwd = Some(dir.clone());
        app.focus_sidebar();
        let tx = tx();

        app.handle_sidebar_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
        let view = app.text_view.as_ref().expect("diff overlay");
        assert_eq!(view.lines, vec!["+hello", "+world"]);

        app.handle_sidebar_key(KeyEvent::new(KeyCode::Char('i'), KeyModifiers::NONE), &tx);
        assert!(matches!(app.focus, Focus::Input));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tab_folds_inside_the_panel_and_space_stays_the_leader() {
        let mut app = app_with(vec![change("src/a.rs", Stage::Staged, 'A')]);
        app.sidebar.enabled = true;
        app.focus_sidebar();
        app.sidebar.selected = 1;
        let tx = tx();

        app.handle_sidebar_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE), &tx);
        assert!(!app.pending_leader, "Tab never starts a chord");
        assert!(app
            .sidebar
            .folded
            .contains(&(Stage::Staged, "src".to_string())));

        app.handle_sidebar_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE), &tx);
        assert!(!app
            .sidebar
            .folded
            .contains(&(Stage::Staged, "src".to_string())));

        // The space bar is the leader again, so `Space e` closes the panel from
        // inside it instead of folding under the cursor.
        app.handle_sidebar_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
        assert!(app.pending_leader, "Space arms the leader, as elsewhere");
        assert!(!app
            .sidebar
            .folded
            .contains(&(Stage::Staged, "src".to_string())));
    }

    #[test]
    fn space_e_closes_the_panel_from_inside_it() {
        let mut app = app_with(vec![change("src/a.rs", Stage::Staged, 'A')]);
        app.sidebar.enabled = true;
        app.focus_sidebar();
        let tx = tx();
        app.handle_sidebar_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &tx);
        app.handle_sidebar_key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE), &tx);
        assert!(!app.sidebar.enabled, "Space e closes the panel");
        assert!(!app.pending_leader);
    }

    #[test]
    fn a_pending_leader_still_resolves_its_chord_inside_the_panel() {
        // Chords begun elsewhere must keep working here.
        let mut app = App::new(None);
        app.sidebar.enabled = true;
        app.focus_sidebar();
        app.begin_leader();
        let tx = tx();
        app.handle_sidebar_key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE), &tx);
        assert!(!app.sidebar.enabled, "Space e closes the panel");
        assert!(!app.pending_leader);
    }

    #[test]
    fn tab_reaches_the_panel_through_the_global_key_dispatch() {
        // The panel is not exempt from global bindings: `Tab` has to survive
        // them and land on the fold, the way a real keypress does.
        let mut app = app_with(vec![change("src/a.rs", Stage::Staged, 'A')]);
        app.sidebar.enabled = true;
        app.focus_sidebar();
        app.sidebar.selected = 1;
        let tx = tx();

        app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE), &tx);
        assert!(app
            .sidebar
            .folded
            .contains(&(Stage::Staged, "src".to_string())));
        assert!(matches!(app.focus, Focus::Sidebar), "focus stays put");
    }

    #[test]
    fn the_configured_position_decides_which_side_the_panel_takes() {
        let mut app = App::new(None);
        let area = Rect::new(0, 0, 120, 30);

        app.set_sidebar_layout(SidebarPosition::Left, 40);
        app.set_sidebar_enabled(true);
        let (panel, panes) = app.sidebar_body_split(area).expect("left split");
        assert_eq!(panel.x, 0);
        assert_eq!(panel.width, 40);
        assert_eq!(panes.x, 40);

        app.set_sidebar_layout(SidebarPosition::Right, 40);
        let (panel, panes) = app.sidebar_body_split(area).expect("right split");
        assert_eq!(panes.x, 0);
        assert_eq!(panel.x, 80);
        assert_eq!(panel.width, 40);
    }

    #[test]
    fn the_panel_hides_when_its_width_would_squeeze_the_panes() {
        let mut app = App::new(None);
        app.set_sidebar_layout(SidebarPosition::Left, 40);
        app.set_sidebar_enabled(true);
        assert!(app.sidebar_body_split(Rect::new(0, 0, 76, 30)).is_some());
        assert!(app.sidebar_body_split(Rect::new(0, 0, 75, 30)).is_none());
        assert!(app.sidebar_body_split(Rect::new(0, 0, 120, 2)).is_none());
    }

    /// A scratch checkout with two untracked files, so the preview never has to
    /// shell out to `git`.
    fn preview_app() -> (App, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "eix-sidebar-preview-{}-{}",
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
        app.sidebar.cwd = Some(dir.clone());
        // A disabled panel is not laid out at all, so the panes would never
        // hand their columns over.
        app.set_sidebar_enabled(true);
        app.sidebar.preview = None;
        app.focus_sidebar();
        (app, dir)
    }

    /// Lines the panes would draw for the current cursor.
    fn preview_lines(app: &mut App) -> Vec<String> {
        app.refresh_sidebar_preview();
        app.sidebar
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
        // The tree sorts by name: Untracked header, `notes.md`, `src/`,
        // `src/a.rs`.
        assert_eq!(app.sidebar.entries.len(), 4);
        let tx = tx();

        // A stage header owns no diff, so the panes say where to go instead of
        // going blank.
        app.sidebar.selected = 0;
        app.refresh_sidebar_preview();
        assert_eq!(
            preview_lines(&mut app),
            vec!["j/k to a file or a directory to preview its diff"]
        );

        // `j` onto `notes.md` previews that file.
        app.handle_sidebar_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE), &tx);
        assert_eq!(preview_lines(&mut app), vec!["+hello"]);

        // `j` onto `src/` splices every file under it into one diff.
        app.handle_sidebar_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE), &tx);
        let lines = preview_lines(&mut app);
        assert_eq!(lines, vec!["── ? src/a.rs", "+fn a() {}"]);

        // And on into the file itself: the preview follows.
        app.handle_sidebar_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE), &tx);
        assert_eq!(preview_lines(&mut app), vec!["+fn a() {}"]);

        // Coming back up restores the directory view.
        app.handle_sidebar_key(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::NONE), &tx);
        let lines = preview_lines(&mut app);
        assert_eq!(lines, vec!["── ? src/a.rs", "+fn a() {}"]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_preview_is_only_drawn_while_the_panel_has_focus() {
        let mut app = App::new(None);
        app.set_sidebar_layout(SidebarPosition::Left, 40);
        app.set_sidebar_enabled(true);
        assert!(!app.sidebar_preview_active(), "sessions while unfocused");

        app.focus_sidebar();
        assert!(app.sidebar_preview_active(), "the panes preview git");

        let tx = tx();
        app.handle_sidebar_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);
        assert!(matches!(app.focus, Focus::Input));
        assert!(!app.sidebar_preview_active(), "Esc brings sessions back");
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
        app.sidebar.selected = 3;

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
        app.handle_sidebar_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);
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
        app.sidebar.selected = 3;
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
        app.move_sidebar(-1);
        preview_lines(&mut app);
        app.move_sidebar(1);
        assert_eq!(
            preview_lines(&mut app),
            vec!["+fn a() { changed }"],
            "the cache is keyed by row"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn set_sidebar_layout_clamps_the_width() {
        let mut app = App::new(None);
        app.set_sidebar_layout(SidebarPosition::Left, 4);
        assert_eq!(app.sidebar.width, eix_core::SidebarConfig::MIN_WIDTH);
        app.set_sidebar_layout(SidebarPosition::Left, 400);
        assert_eq!(app.sidebar.width, eix_core::SidebarConfig::MAX_WIDTH);
    }

    /// A scratch git checkout with one commit and one local branch.
    fn scratch_repo() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "eix-sidebar-panels-{}-{}",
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
        app.focus_sidebar();
        let tx = tx();
        let press = |app: &mut App, code: KeyCode| {
            app.handle_sidebar_key(KeyEvent::new(code, KeyModifiers::NONE), &tx);
        };
        press(&mut app, KeyCode::Char('2'));
        assert_eq!(app.sidebar.panel, Panel::Branches);
        press(&mut app, KeyCode::Char(']'));
        assert_eq!(app.sidebar.panel, Panel::Commits);
        press(&mut app, KeyCode::Char('['));
        assert_eq!(app.sidebar.panel, Panel::Branches);
        press(&mut app, KeyCode::Char('4'));
        assert_eq!(app.sidebar.panel, Panel::Stash);
        press(&mut app, KeyCode::Char('1'));
        assert_eq!(app.sidebar.panel, Panel::Files);
    }

    #[test]
    fn j_and_k_move_within_the_visible_panel_only() {
        let mut app = app_with(vec![
            change("a.txt", Stage::Unstaged, 'M'),
            change("b.txt", Stage::Unstaged, 'M'),
        ]);
        app.sidebar.branch_rows = (0..3)
            .map(|index| BranchRow {
                name: format!("b{index}"),
                ..BranchRow::default()
            })
            .collect();
        app.focus_sidebar();
        app.select_panel(Panel::Branches);
        let tx = tx();
        app.handle_sidebar_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE), &tx);
        app.handle_sidebar_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE), &tx);
        assert_eq!(app.sidebar.branch_selected, 2, "clamped at the last branch");
        app.handle_sidebar_key(KeyEvent::new(KeyCode::Char('G'), KeyModifiers::NONE), &tx);
        assert_eq!(app.sidebar.branch_selected, 2);
        app.handle_sidebar_key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE), &tx);
        assert_eq!(app.sidebar.branch_selected, 0);
        assert_eq!(app.sidebar.selected, 1, "files kept their own cursor");
    }

    #[test]
    fn discard_asks_before_touching_the_worktree() {
        let mut app = app_with(vec![change("a.txt", Stage::Unstaged, 'M')]);
        app.focus_sidebar();
        let tx = tx();
        app.handle_sidebar_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE), &tx);
        let confirm = app.sidebar.confirm.as_ref().expect("a prompt");
        assert_eq!(confirm.args, vec!["checkout", "--", "a.txt"]);
        app.handle_sidebar_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE), &tx);
        assert!(app.sidebar.confirm.is_none(), "n cancels");
        assert!(app.sidebar.op.is_none(), "nothing ran");
    }

    #[test]
    fn commit_input_refuses_an_empty_index() {
        let mut app = app_with(vec![change("a.txt", Stage::Unstaged, 'M')]);
        app.focus_sidebar();
        let tx = tx();
        app.handle_sidebar_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE), &tx);
        assert!(app.sidebar.input.is_none(), "nothing is staged");
        assert!(app.status.contains("nothing staged"));
    }
}
