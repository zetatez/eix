//! Pre-execution snapshots.
//!
//! Before a mutating tool runs, copy what it can change into
//! `<data>/snapshots/<session>/<snapshot>/` so a later rewind has something to
//! restore. `apply_patch` snapshots only the files it names; `exec_command`
//! snapshots the whole workspace, because a shell command can touch anything.
//!
//! A tree snapshot in a git worktree copies only the dirty and untracked files:
//! git itself can hand back a clean tree, so copying it buys nothing and one
//! command run from `$HOME` once cost 48G. Anywhere else the walk covers the
//! whole workspace.
//!
//! Snapshots are a safety net, not a guarantee. A capture stops at a byte budget
//! and is then marked incomplete, so a rewind restores what was copied instead
//! of deleting what it never saw; symlinks and everything under the excluded
//! directories are counted as `skipped` instead of silently ignored, and a
//! failed capture is recorded as a `snapshot` event with `ok = false`. The
//! daemon never blocks a mutation on a snapshot; it makes the loss visible
//! instead. The store as a whole has a byte budget: the oldest snapshots go
//! first when it is exceeded.

use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};

use anyhow::{bail, Context, Result};
use eix_core::now_ms;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use eix_core::config::{SnapshotPolicy, DEFAULT_SNAPSHOT_KEEP};

/// Keep at most this many snapshots per session; older ones are pruned.
///
/// The number itself lives in `eix-core`, so `doctor` and the capture path read
/// one value. A loaded config can override it; this stays the default.
pub const KEEP_PER_SESSION: usize = DEFAULT_SNAPSHOT_KEEP;
/// Stop after this many copied files in a tree snapshot.
pub const MAX_FILES: usize = 20_000;
/// Stop after this many copied bytes in one snapshot. A tree snapshot takes the
/// whole workspace, and a command run from `$HOME` would otherwise copy every
/// project and every archive under it; that once filled the disk with two 48G
/// snapshots of one session. 128 MiB keeps such a capture small enough that
/// `KEEP_PER_SESSION` of them stays near the store budget.
pub const MAX_BYTES: u64 = eix_core::config::DEFAULT_SNAPSHOT_MAX_MB * 1024 * 1024;
/// Stop listing after this many files; the snapshot is marked incomplete and
/// restore will not delete files it did not see.
pub const MAX_ENTRIES: usize = 50_000;
/// Budget for the whole snapshot store. Per-session limits are not enough on
/// their own: sixteen fat trees per session still fill a disk, so the store
/// drops its oldest snapshots once it grows past this.
///
/// Derived from the same defaults `doctor` warns with: `KEEP × MAX_BYTES × 2
/// sessions` is 4 GiB, so 8 GiB triggers before a few fat sessions fill the
/// disk, instead of the old 32 GiB that two saturated sessions never reached.
pub const STORE_LIMIT_BYTES: u64 = eix_core::config::DEFAULT_SNAPSHOT_STORE_MB * 1024 * 1024;

/// Derived, huge, or metadata directories that are never snapshotted. Kept in
/// the manifest so restore never deletes files inside them either.
///
/// The media directories are here because a session started in `$HOME` used to
/// copy the whole picture library into every snapshot: that was the bulk of a
/// 15 GB store. The tradeoff is real and accepted: if a command deletes a file
/// under one of these, the snapshot cannot put it back. Archives (`.zip`,
/// `.iso`) are deliberately *not* excluded by extension, because build output
/// in them may need a rollback.
const EXCLUDED: &[&str] = &[
    ".git",
    "target",
    "node_modules",
    ".venv",
    "venv",
    "__pycache__",
    ".mypy_cache",
    ".pytest_cache",
    ".ruff_cache",
    ".cache",
    "dist",
    "build",
    ".next",
    ".tox",
    ".worktrees",
    "Pictures",
    "Videos",
    "Music",
    "Downloads",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    /// One file (a target of `apply_patch`).
    File,
    /// A recursive copy of the workspace (before an `exec_command`).
    Tree,
}

impl Scope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Tree => "tree",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Snapshot {
    pub id: String,
    pub scope: Scope,
    pub files: usize,
    pub bytes: u64,
    pub skipped: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RestoreReport {
    pub restored: usize,
    pub removed: usize,
    /// Pre-existing files whose bytes were not captured (too large / over
    /// budget), so they could not be put back.
    pub missing: usize,
}

#[derive(Debug, Serialize, Deserialize)]
struct Manifest {
    version: u32,
    id: String,
    session_id: String,
    tool: String,
    call_id: String,
    scope: Scope,
    created_ms: i64,
    cwd: PathBuf,
    #[serde(default)]
    excluded: Vec<String>,
    /// False when the walk stopped early, so restore must not delete files it
    /// did not see.
    #[serde(default = "default_true")]
    complete: bool,
    /// True when only the dirty files of a git worktree were copied, which is
    /// also why `complete` is false: the clean half is git's to restore.
    #[serde(default)]
    git_scoped: bool,
    files: usize,
    bytes: u64,
    skipped: usize,
    entries: Vec<Entry>,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Entry {
    path: PathBuf,
    /// False for a write target that did not exist yet: restore deletes it.
    existed: bool,
}

/// One file recorded in a snapshot, as seen just before the captured write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotFile {
    pub path: PathBuf,
    pub existed: bool,
}

/// Snapshot storage rooted at `<data>/snapshots`.
#[derive(Debug, Clone)]
pub struct Snapshotter {
    root: PathBuf,
}

impl Snapshotter {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Directory holding one snapshot, for tests and (later) rewind.
    pub fn dir(&self, session_id: &str, snapshot_id: &str) -> PathBuf {
        self.root.join(session_id).join(snapshot_id)
    }

    /// Copy the single file an `apply_patch` call is about to overwrite.
    pub async fn capture_file(
        &self,
        session_id: &str,
        tool: &str,
        call_id: &str,
        cwd: &Path,
        path: &Path,
    ) -> Result<Snapshot> {
        let root = self.root.clone();
        let session_id = session_id.to_string();
        let tool = tool.to_string();
        let call_id = call_id.to_string();
        let cwd = cwd.to_path_buf();
        let path = path.to_path_buf();
        let policy = eix_core::config::snapshot_policy();
        tokio::task::spawn_blocking(move || {
            capture_file_blocking(&root, &session_id, &tool, &call_id, &cwd, &path, policy)
        })
        .await
        .context("snapshot task panicked")?
    }

    /// Copy the files an `apply_patch` call is about to change.
    pub async fn capture_files(
        &self,
        session_id: &str,
        tool: &str,
        call_id: &str,
        cwd: &Path,
        paths: &[PathBuf],
    ) -> Result<Snapshot> {
        let root = self.root.clone();
        let session_id = session_id.to_string();
        let tool = tool.to_string();
        let call_id = call_id.to_string();
        let cwd = cwd.to_path_buf();
        let paths = paths.to_vec();
        let policy = eix_core::config::snapshot_policy();
        tokio::task::spawn_blocking(move || {
            capture_files_blocking(&root, &session_id, &tool, &call_id, &cwd, &paths, policy)
        })
        .await
        .context("snapshot task panicked")?
    }

    /// Copy the whole workspace before an `exec_command`.
    pub async fn capture_tree(
        &self,
        session_id: &str,
        tool: &str,
        call_id: &str,
        cwd: &Path,
    ) -> Result<Snapshot> {
        let root = self.root.clone();
        let session_id = session_id.to_string();
        let tool = tool.to_string();
        let call_id = call_id.to_string();
        let cwd = cwd.to_path_buf();
        let policy = eix_core::config::snapshot_policy();
        tokio::task::spawn_blocking(move || {
            capture_tree_blocking(&root, &session_id, &tool, &call_id, &cwd, policy)
        })
        .await
        .context("snapshot task panicked")?
    }

    /// Put a snapshot back over `cwd`. For a complete tree snapshot, files that
    /// were not present when the snapshot was taken are removed.
    pub async fn restore(
        &self,
        session_id: &str,
        snapshot_id: &str,
        cwd: &Path,
    ) -> Result<RestoreReport> {
        let dir = self.dir(session_id, snapshot_id);
        let cwd = cwd.to_path_buf();
        tokio::task::spawn_blocking(move || restore_blocking(&dir, &cwd))
            .await
            .context("restore task panicked")?
    }

    /// Files recorded in a snapshot manifest, with their pre-capture
    /// existence. Used to reconstruct what one turn changed.
    pub async fn files(&self, session_id: &str, snapshot_id: &str) -> Result<Vec<SnapshotFile>> {
        let dir = self.dir(session_id, snapshot_id);
        tokio::task::spawn_blocking(move || {
            let manifest = read_manifest(&dir)?;
            Ok(manifest
                .entries
                .into_iter()
                .filter(|entry| safe_relative(&entry.path).is_some())
                .map(|entry| SnapshotFile {
                    path: entry.path,
                    existed: entry.existed,
                })
                .collect())
        })
        .await
        .context("snapshot manifest task panicked")?
    }

    /// Saved pre-image bytes for `path` (relative to the manifest root), or
    /// `None` when the file was not captured (it did not exist, or it was too
    /// large / excluded).
    pub async fn file_bytes(
        &self,
        session_id: &str,
        snapshot_id: &str,
        path: &Path,
    ) -> Result<Option<Vec<u8>>> {
        let dir = self.dir(session_id, snapshot_id);
        let path = path.to_path_buf();
        tokio::task::spawn_blocking(move || {
            let Some(rel) = safe_relative(&path) else {
                return Ok(None);
            };
            let saved = dir.join("files").join(rel);
            if !saved.is_file() {
                return Ok(None);
            }
            Ok(Some(std::fs::read(&saved)?))
        })
        .await
        .context("snapshot file task panicked")?
    }

    /// Drop all but the newest `keep` snapshots for a session.
    pub async fn prune(&self, session_id: &str, keep: usize) -> usize {
        let root = self.root.clone();
        let session_id = session_id.to_string();
        blocking("snapshot prune", move || {
            prune_dir(&root, &session_id, keep)
        })
        .await
    }

    /// Enforce `keep` for every session that has snapshots on disk.
    ///
    /// Capture already prunes the session it just wrote to, so a lowered cap
    /// would otherwise wait for each session's next mutating tool. Retention
    /// calls this to converge idle sessions too.
    pub async fn prune_all(&self, keep: usize) -> usize {
        let root = self.root.clone();
        blocking("snapshot prune-all", move || {
            let Ok(read) = std::fs::read_dir(&root) else {
                return 0;
            };
            let mut removed = 0;
            for entry in read.flatten() {
                // Skip non-directories and names that are not valid UTF-8;
                // neither can be a session id this daemon created.
                if !entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false) {
                    continue;
                }
                let Some(session_id) = entry.file_name().to_str().map(str::to_string) else {
                    continue;
                };
                removed += prune_dir(&root, &session_id, keep);
            }
            removed + enforce_store_limit(&root, eix_core::config::snapshot_policy().store_bytes)
        })
        .await
    }

    /// Bytes the store occupies on disk.
    pub async fn store_bytes(&self) -> u64 {
        let root = self.root.clone();
        blocking("snapshot size", move || dir_bytes(&root)).await
    }

    /// Drop the oldest snapshots until the store fits `limit` bytes.
    pub async fn enforce_store_limit(&self, limit: u64) -> usize {
        let root = self.root.clone();
        blocking("snapshot store limit", move || {
            enforce_store_limit(&root, limit)
        })
        .await
    }

    /// Remove every snapshot a session owns. Used when retention deletes the
    /// session row, since nothing can rewind to those bytes afterwards.
    ///
    /// Synchronous on purpose: `session.delete` calls it from two handlers in
    /// `dispatch.rs`, which is outside this change's write set, and a future
    /// dropped there would silently skip the delete. The filesystem stage still
    /// leaves the async worker, via `blocking_now`.
    pub fn remove_session(&self, session_id: &str) -> usize {
        let root = self.root.clone();
        let session_id = session_id.to_string();
        blocking_now("snapshot removal", move || {
            let dir = root.join(&session_id);
            let removed = std::fs::read_dir(&dir)
                .map(|read| read.flatten().count())
                .unwrap_or(0);
            if let Err(err) = std::fs::remove_dir_all(&dir) {
                if err.kind() != std::io::ErrorKind::NotFound {
                    crate::log_error!("eixd: cannot remove snapshots {}: {err}", dir.display());
                    return 0;
                }
            }
            removed
        })
    }
}

/// Tally helper for one filesystem stage on the blocking pool.
///
/// Every maintenance entry point that walks the tree goes through `blocking`
/// (or `blocking_now`), so no `std::fs` call runs on a runtime worker.
/// Capture and restore already used `spawn_blocking`; pruning and per-session
/// removal used to call `std::fs` inline from retention and session deletion,
/// which is how a write lock was once observed held for 30s while a tree was
/// pruned.
///
/// A join failure only happens if the closure panics, and a maintenance pass has
/// no caller-visible error to report, so it is logged and the stage yields its
/// neutral count. Capture and restore keep their own error propagation.
async fn blocking<T, F>(what: &'static str, work: F) -> T
where
    F: FnOnce() -> T + Send + 'static,
    T: Default + Send + 'static,
{
    match tokio::task::spawn_blocking(move || {
        // Test-only probe, called inside the closure: it records the thread
        // that actually walks the tree, not the async worker that scheduled
        // it. A test asserts those two ids differ.
        #[cfg(test)]
        tests::note_stage_thread();
        work()
    })
    .await
    {
        Ok(value) => value,
        Err(err) => {
            crate::log_error!("eixd: {what} task failed: {err}");
            T::default()
        }
    }
}

/// The synchronous twin of `blocking`, for a caller that cannot await.
///
/// `block_in_place` is tokio's supported bridge: on a multi-thread runtime it
/// moves the runtime's other tasks to a replacement worker instead of letting
/// this one stall the reactor. A current-thread runtime (and a plain
/// non-runtime thread) has no replacement worker and no reactor to protect, so
/// the work runs in place there.
fn blocking_now<T, F>(_what: &'static str, work: F) -> T
where
    F: FnOnce() -> T,
{
    let multithread = tokio::runtime::Handle::try_current()
        .map(|handle| handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread)
        .unwrap_or(false);
    if multithread {
        tokio::task::block_in_place(work)
    } else {
        work()
    }
}

/// Copy `src` to `dst`, preferring a copy-on-write reflink. An `exec_command`
/// snapshots the whole workspace, and a regular copy of every file is the
/// slowest part of the command. btrfs/XFS reflinks make it metadata-only; other
/// filesystems fall back to `std::fs::copy`.
fn copy_file(src: &Path, dst: &Path) -> std::io::Result<u64> {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::io::AsRawFd;
        // FICLONE = _IOW(0x94, 9, int) on Linux.
        const FICLONE: libc::c_ulong = 0x4004_9409;
        if let Ok(input) = std::fs::File::open(src) {
            if let Ok(output) = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(dst)
            {
                // SAFETY: both descriptors come from live `File`s and `FICLONE`
                // only reads the input fd and writes the (empty) output fd.
                let rc = unsafe { libc::ioctl(output.as_raw_fd(), FICLONE, input.as_raw_fd()) };
                if rc == 0 {
                    return std::fs::metadata(dst).map(|meta| meta.len());
                }
                // The reflink was rejected; drop the empty file so the
                // fallback starts from a clean destination.
                drop(output);
                if let Err(err) = std::fs::remove_file(dst) {
                    // Leaving a partial file would make the copy below fail on
                    // its own, but saying why saves a debugging round.
                    crate::log_warn!(
                        "eixd: cannot drop the partial copy {} before falling back: {err}",
                        dst.display()
                    );
                }
            }
        }
    }
    std::fs::copy(src, dst)
}

/// One tree capture in progress. The git-scoped path and the full walk share
/// it, so the budget, the entry list and the copy step exist once.
struct Capture<'a> {
    cwd: &'a Path,
    files_dir: &'a Path,
    own_store: &'a Path,
    max_bytes: u64,
    entries: Vec<Entry>,
    files: usize,
    bytes: u64,
    skipped: usize,
    complete: bool,
}

impl Capture<'_> {
    /// Record and copy one file. False ends the walk: the budget ran out.
    fn one(&mut self, path: &Path) -> bool {
        if path.starts_with(self.own_store) {
            return true;
        }
        let Ok(rel) = path.strip_prefix(self.cwd).map(Path::to_path_buf) else {
            return true;
        };
        let Ok(meta) = std::fs::metadata(path) else {
            // Deleted or unreadable: nothing to copy, and a git-scoped capture
            // never records it, so restore leaves it alone.
            return true;
        };
        if !meta.is_file() {
            self.skipped += 1;
            return true;
        }
        if self.entries.len() >= MAX_ENTRIES
            || self.bytes.saturating_add(meta.len()) > self.max_bytes
        {
            self.complete = false;
            return false;
        }
        self.entries.push(Entry {
            path: rel.clone(),
            existed: true,
        });
        if self.files >= MAX_FILES {
            self.skipped += 1;
            return true;
        }
        let target = self.files_dir.join(&rel);
        let Some(parent) = target.parent() else {
            self.skipped += 1;
            return true;
        };
        if std::fs::create_dir_all(parent).is_err() {
            self.skipped += 1;
            return true;
        }
        match copy_file(path, &target) {
            Ok(copied) => {
                self.files += 1;
                self.bytes += copied;
            }
            Err(_) => self.skipped += 1,
        }
        true
    }

    /// Record a file the worktree no longer has. `bytes` is its pre-image as of
    /// `HEAD`, which is the only copy left once `rm` ran; without it a rewind
    /// could not tell a deleted file from one that never existed.
    fn deleted(&mut self, bytes: Option<Vec<u8>>, rel: &Path) -> bool {
        let Some(bytes) = bytes else {
            // Untracked and already gone, or HEAD never had it: nothing to save.
            self.skipped += 1;
            return true;
        };
        if self.entries.len() >= MAX_ENTRIES
            || self.bytes.saturating_add(bytes.len() as u64) > self.max_bytes
        {
            self.complete = false;
            return false;
        }
        self.entries.push(Entry {
            path: rel.to_path_buf(),
            existed: true,
        });
        if self.files >= MAX_FILES {
            self.skipped += 1;
            return true;
        }
        let target = self.files_dir.join(rel);
        let Some(parent) = target.parent() else {
            self.skipped += 1;
            return true;
        };
        if std::fs::create_dir_all(parent).is_err() {
            self.skipped += 1;
            return true;
        }
        match crate::fsutil::write_atomic(&target, &bytes) {
            Ok(()) => {
                self.files += 1;
                self.bytes += bytes.len() as u64;
            }
            Err(_) => self.skipped += 1,
        }
        true
    }
}

fn capture_file_blocking(
    root: &Path,
    session_id: &str,
    tool: &str,
    call_id: &str,
    cwd: &Path,
    path: &Path,
    policy: SnapshotPolicy,
) -> Result<Snapshot> {
    let path = path.to_path_buf();
    capture_files_blocking(
        root,
        session_id,
        tool,
        call_id,
        cwd,
        std::slice::from_ref(&path),
        policy,
    )
}

fn capture_files_blocking(
    root: &Path,
    session_id: &str,
    tool: &str,
    call_id: &str,
    cwd: &Path,
    paths: &[PathBuf],
    policy: SnapshotPolicy,
) -> Result<Snapshot> {
    let cwd = cwd.to_path_buf();
    let canon = canonical(&cwd);
    let id = Uuid::new_v4().to_string();
    let dir = root.join(session_id).join(&id);
    let files_dir = dir.join("files");
    std::fs::create_dir_all(&files_dir)
        .with_context(|| format!("cannot create {}", files_dir.display()))?;

    let mut entries = Vec::new();
    let mut files = 0;
    let mut bytes = 0;
    let mut skipped = 0;
    for path in paths {
        // `resolve_path` returns a canonicalized path for existing files but a
        // lexically normalized one for new files, so match against both the
        // given cwd and its canonical form (they differ when the session lives
        // behind a symlink).
        let rel = match path.strip_prefix(&cwd) {
            Ok(rel) => rel.to_path_buf(),
            Err(_) => path
                .strip_prefix(&canon)
                .with_context(|| format!("{} is outside {}", path.display(), canon.display()))?
                .to_path_buf(),
        };
        let metadata = std::fs::metadata(path).ok();
        let existed = metadata.is_some();
        entries.push(Entry {
            path: rel.clone(),
            existed,
        });
        match metadata {
            Some(meta) if meta.is_file() => {
                let target = files_dir.join(&rel);
                if let Some(parent) = target.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                match copy_file(path, &target) {
                    Ok(_) => {
                        files += 1;
                        bytes += meta.len();
                    }
                    Err(_) => skipped += 1,
                }
            }
            Some(_) => skipped += 1,
            None => {}
        }
    }

    let manifest = Manifest {
        version: 1,
        id: id.clone(),
        session_id: session_id.to_string(),
        tool: tool.to_string(),
        call_id: call_id.to_string(),
        scope: Scope::File,
        created_ms: now_ms(),
        cwd: canonical(&cwd),
        excluded: Vec::new(),
        complete: true,
        git_scoped: false,
        files,
        bytes,
        skipped,
        entries,
    };
    write_manifest(&dir, &manifest)?;
    // The retention comes from the loaded config, so a user who lowered
    // `tools.snapshot_keep` sees old snapshots go on the next capture.
    prune_dir(root, session_id, policy.keep);
    enforce_store_limit(root, policy.store_bytes);
    Ok(Snapshot {
        id,
        scope: Scope::File,
        files,
        bytes,
        skipped,
    })
}

fn capture_tree_blocking(
    root: &Path,
    session_id: &str,
    tool: &str,
    call_id: &str,
    cwd: &Path,
    policy: SnapshotPolicy,
) -> Result<Snapshot> {
    let cwd = canonical(cwd);
    let id = Uuid::new_v4().to_string();
    let dir = root.join(session_id).join(&id);
    // A command run from a directory above the snapshot store would otherwise
    // copy the store into itself: every capture contains the previous ones.
    let own_store = canonical(root);
    let files_dir = dir.join("files");
    std::fs::create_dir_all(&files_dir)
        .with_context(|| format!("cannot create {}", files_dir.display()))?;

    // In a git worktree the clean half is reproducible from the index, so only
    // what git reports as dirty is worth copying. A command run from `$HOME`
    // once snapshotted every project under it, 48G at a time.
    let dirty = git_dirty_files(&cwd);
    let git_scoped = dirty.is_some();
    let mut capture = Capture {
        cwd: &cwd,
        files_dir: &files_dir,
        own_store: &own_store,
        max_bytes: policy.max_bytes,
        entries: Vec::new(),
        files: 0,
        bytes: 0,
        skipped: 0,
        // A git-scoped capture never listed the clean files, so restore must
        // not delete them.
        complete: !git_scoped,
    };
    match dirty {
        Some(paths) => {
            for (path, deleted) in paths {
                let done = if deleted {
                    // `rm` already ran, so `HEAD` is the only copy left.
                    capture.deleted(git_show(&cwd, &path), &path)
                } else {
                    capture.one(&cwd.join(&path))
                };
                if !done {
                    break;
                }
            }
        }
        None => {
            let mut stack = vec![cwd.clone()];
            while let Some(current) = stack.pop() {
                let read = match std::fs::read_dir(&current) {
                    Ok(read) => read,
                    Err(_) => {
                        capture.skipped += 1;
                        continue;
                    }
                };
                for entry in read {
                    let Ok(entry) = entry else {
                        capture.skipped += 1;
                        continue;
                    };
                    if is_excluded_dir(&entry.file_name()) {
                        continue;
                    }
                    let path = entry.path();
                    if path.starts_with(&own_store) {
                        continue;
                    }
                    let Ok(file_type) = entry.file_type() else {
                        capture.skipped += 1;
                        continue;
                    };
                    if file_type.is_symlink() {
                        capture.skipped += 1;
                        continue;
                    }
                    if file_type.is_dir() {
                        stack.push(path);
                        continue;
                    }
                    if !file_type.is_file() {
                        capture.skipped += 1;
                        continue;
                    }
                    if !capture.one(&path) {
                        break;
                    }
                }
                if !capture.complete {
                    break;
                }
            }
        }
    }
    let Capture {
        entries,
        files,
        bytes,
        skipped,
        complete,
        ..
    } = capture;

    let manifest = Manifest {
        version: 1,
        id: id.clone(),
        session_id: session_id.to_string(),
        tool: tool.to_string(),
        call_id: call_id.to_string(),
        scope: Scope::Tree,
        created_ms: now_ms(),
        cwd,
        excluded: EXCLUDED.iter().map(|name| (*name).to_string()).collect(),
        complete,
        git_scoped,
        files,
        bytes,
        skipped,
        entries,
    };
    write_manifest(&dir, &manifest)?;
    let policy = eix_core::config::snapshot_policy();
    prune_dir(root, session_id, policy.keep);
    enforce_store_limit(root, policy.store_bytes);
    Ok(Snapshot {
        id,
        scope: Scope::Tree,
        files,
        bytes,
        skipped,
    })
}

fn read_manifest(dir: &Path) -> Result<Manifest> {
    let manifest_path = dir.join("manifest.json");
    let bytes = std::fs::read(&manifest_path)
        .with_context(|| format!("cannot read {}", manifest_path.display()))?;
    serde_json::from_slice(&bytes).context("cannot parse snapshot manifest")
}

fn restore_blocking(dir: &Path, cwd: &Path) -> Result<RestoreReport> {
    let manifest = read_manifest(dir)?;
    if manifest.version != 1 {
        bail!("unsupported snapshot version {}", manifest.version);
    }
    let cwd = canonical(cwd);
    let files_dir = dir.join("files");
    let mut report = RestoreReport::default();

    // Remove files that appeared after a complete tree snapshot.
    if manifest.scope == Scope::Tree && manifest.complete {
        let known: HashSet<&Path> = manifest
            .entries
            .iter()
            .map(|entry| entry.path.as_path())
            .collect();
        let mut stack = vec![cwd.clone()];
        while let Some(current) = stack.pop() {
            let Ok(read) = std::fs::read_dir(&current) else {
                continue;
            };
            for entry in read.flatten() {
                if is_excluded_dir(&entry.file_name()) {
                    continue;
                }
                let path = entry.path();
                let Ok(file_type) = entry.file_type() else {
                    continue;
                };
                if file_type.is_symlink() {
                    continue;
                }
                if file_type.is_dir() {
                    stack.push(path);
                    continue;
                }
                if !file_type.is_file() {
                    continue;
                }
                let Ok(rel) = path.strip_prefix(&cwd).map(Path::to_path_buf) else {
                    continue;
                };
                if !known.contains(rel.as_path()) && std::fs::remove_file(&path).is_ok() {
                    report.removed += 1;
                }
            }
        }
    }

    for entry in &manifest.entries {
        let Some(rel) = safe_relative(&entry.path) else {
            continue;
        };
        let target = cwd.join(rel);
        let saved = files_dir.join(rel);
        if saved.is_file() {
            if let Some(parent) = target.parent() {
                if let Err(err) = std::fs::create_dir_all(parent) {
                    // The copy below counts this as missing, which is what the
                    // caller reports; the cause is only visible here.
                    #[cfg(test)]
                    tests::note_snapshot_warning();
                    crate::log_warn!(
                        "eixd: cannot recreate {} while restoring: {err}",
                        parent.display()
                    );
                }
            }
            match std::fs::copy(&saved, &target) {
                Ok(_) => report.restored += 1,
                Err(_) => report.missing += 1,
            }
        } else if entry.existed {
            report.missing += 1;
        } else if std::fs::remove_file(&target).is_ok() {
            report.removed += 1;
        }
    }
    Ok(report)
}

/// Snapshot paths are written by us, but never trust a manifest with `..` or an
/// absolute path.
fn safe_relative(path: &Path) -> Option<&Path> {
    if path.is_absolute() {
        return None;
    }
    if path
        .components()
        .any(|part| matches!(part, Component::ParentDir | Component::RootDir))
    {
        return None;
    }
    Some(path)
}

fn write_manifest(dir: &Path, manifest: &Manifest) -> Result<()> {
    let bytes = serde_json::to_vec(manifest)?;
    let path = dir.join("manifest.json");
    crate::fsutil::write_atomic(&path, &bytes)
        .with_context(|| format!("cannot write {}", path.display()))
}

fn prune_dir(root: &Path, session_id: &str, keep: usize) -> usize {
    let dir = root.join(session_id);
    let Ok(read) = std::fs::read_dir(&dir) else {
        return 0;
    };
    let mut dirs: Vec<(std::time::SystemTime, PathBuf)> = read
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            let meta = entry.metadata().ok()?;
            meta.is_dir()
                .then(|| (meta.modified().unwrap_or(std::time::UNIX_EPOCH), path))
        })
        .collect();
    dirs.sort_by_key(|entry| std::cmp::Reverse(entry.0));
    let mut removed = 0;
    for (_, path) in dirs.into_iter().skip(keep) {
        if std::fs::remove_dir_all(&path).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// Paths a git worktree reports as dirty or untracked, relative to `root`, with
/// a flag saying the file is gone from the worktree.
///
/// `None` means "not a worktree, capture everything": without git there is no
/// cheap way to tell which files the command could touch, so the walk stands.
/// The list is what makes a snapshot of a big checkout cheap: a clean tree is
/// reproducible from the index, and copying it buys nothing.
fn git_dirty_files(root: &Path) -> Option<Vec<(PathBuf, bool)>> {
    let output = std::process::Command::new("git")
        .args([
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--ignore-submodules=none",
        ])
        .current_dir(root)
        // A repository we do not own must not wedge the capture on a prompt.
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(std::process::Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    // `git status` always reports paths from the repository root, even when run
    // in a subdirectory, so the session's own prefix has to come off before the
    // paths line up with `cwd`.
    let prefix = std::process::Command::new("git")
        .args(["rev-parse", "--show-prefix"])
        .current_dir(root)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(std::process::Stdio::null())
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
        .unwrap_or_default();
    let relative = |path: &str| -> Option<PathBuf> {
        let path = path.strip_prefix(prefix.as_str())?;
        (!path.is_empty()).then(|| PathBuf::from(path))
    };
    let text = String::from_utf8_lossy(&output.stdout);
    let mut paths = Vec::new();
    let mut records = text.split('\0').filter(|record| !record.is_empty());
    while let Some(record) = records.next() {
        // `XY path`. In `-z` a rename or copy puts the new name here and the
        // old one in the next record; both ends changed, so both are captured.
        let Some((meta, path)) = record.split_at_checked(3.min(record.len())) else {
            continue;
        };
        // The record begins with the two status columns of `XY path`. `D` in
        // either means the worktree no longer has the file, and `HEAD` then
        // holds the only pre-image left. `meta` keeps the trailing space, so
        // the columns are read by position instead of by prefix.
        let mut columns = meta.chars();
        let index_status = columns.next().unwrap_or(' ');
        let worktree_status = columns.next().unwrap_or(' ');
        let deleted = index_status == 'D' || worktree_status == 'D';
        paths.extend(relative(path).map(|path| (path, deleted)));
        if meta.starts_with('R') || meta.starts_with('C') {
            if let Some(source) = records.next().filter(|source| !source.is_empty()) {
                // A rename's source is gone; its pre-image is the old content.
                paths.extend(relative(source).map(|path| (path, true)));
            }
        }
    }
    Some(paths)
}

/// The committed bytes of `path`, for a file the worktree no longer has.
///
/// `HEAD:./path` keeps the lookup relative to the session's cwd, so the caller
/// does not have to rebuild a repository-root path. `None` means `HEAD` never
/// carried the file (an untracked file that was deleted), which leaves nothing
/// to restore.
fn git_show(root: &Path, path: &Path) -> Option<Vec<u8>> {
    let spec = format!("HEAD:./{}", path.display());
    let output = std::process::Command::new("git")
        .args(["cat-file", "blob", &spec])
        .current_dir(root)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(std::process::Stdio::null())
        .output()
        .ok()?;
    output.status.success().then_some(output.stdout)
}

/// Bytes one directory tree occupies, following the same rule `du` uses: the
/// file lengths of everything under it.
fn dir_bytes(dir: &Path) -> u64 {
    let mut total = 0;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        let Ok(read) = std::fs::read_dir(&current) else {
            continue;
        };
        for entry in read.flatten() {
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_dir() {
                stack.push(entry.path());
            } else if file_type.is_file() {
                total += entry.metadata().map(|meta| meta.len()).unwrap_or(0);
            }
        }
    }
    total
}

/// Drop the oldest snapshots in the whole store until it fits `limit` bytes.
///
/// Per-session caps alone cannot bound the disk: sixteen fat trees in each of a
/// dozen sessions still fill it. Oldest first is the right order because a
/// rewind reaches for the newest snapshot of the turn it is undoing.
fn enforce_store_limit(root: &Path, limit: u64) -> usize {
    let Ok(read) = std::fs::read_dir(root) else {
        return 0;
    };
    // Every snapshot directory in every session, oldest first.
    let mut snapshots: Vec<(std::time::SystemTime, u64, PathBuf)> = Vec::new();
    let mut total = 0u64;
    for session in read.flatten() {
        if !session
            .file_type()
            .map(|kind| kind.is_dir())
            .unwrap_or(false)
        {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(session.path()) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if !file_type.is_dir() {
                continue;
            }
            let path = entry.path();
            // The manifest already counted what was copied, so the budget check
            // costs one small read per snapshot instead of walking every file
            // in the store on each capture.
            let bytes = read_manifest(&path).map_or_else(|_| dir_bytes(&path), |m| m.bytes);
            total += bytes;
            // The manifest carries the real creation time; the directory's own
            // mtime is a close enough order and needs no parse per snapshot.
            let modified = entry
                .metadata()
                .and_then(|meta| meta.modified())
                .unwrap_or(std::time::UNIX_EPOCH);
            snapshots.push((modified, bytes, path));
        }
    }
    if total <= limit {
        return 0;
    }
    snapshots.sort_by_key(|(modified, _, _)| *modified);
    let mut removed = 0;
    for (_, bytes, path) in snapshots {
        if total <= limit {
            break;
        }
        if std::fs::remove_dir_all(&path).is_ok() {
            total = total.saturating_sub(bytes);
            removed += 1;
        }
    }
    removed
}

fn canonical(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

/// True for derived or metadata directories that are never listed or copied
/// (`.git`, `target`, `node_modules`, ...). Shared with the file picker.
pub fn is_excluded_dir(name: &std::ffi::OsStr) -> bool {
    EXCLUDED
        .iter()
        .any(|excluded| name == std::ffi::OsStr::new(excluded))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    /// Counts filesystem stages and remembers the OS thread of the last one,
    /// so a test can prove the work left the async worker.
    pub(super) static STAGE_RUNS: std::sync::atomic::AtomicUsize =
        std::sync::atomic::AtomicUsize::new(0);
    static STAGE_THREAD: std::sync::Mutex<Option<std::thread::ThreadId>> =
        std::sync::Mutex::new(None);

    pub(super) fn note_stage_thread() {
        STAGE_RUNS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if let Ok(mut slot) = STAGE_THREAD.lock() {
            *slot = Some(std::thread::current().id());
        }
    }

    fn stage_thread() -> Option<std::thread::ThreadId> {
        STAGE_THREAD.lock().ok().and_then(|slot| *slot)
    }

    /// How many restore-time warnings were recorded. The failure path used to
    /// drop the error, so nothing counted it; this is the observable half of
    /// "the failure is no longer silent".
    pub(super) static SNAPSHOT_WARNINGS: std::sync::atomic::AtomicUsize =
        std::sync::atomic::AtomicUsize::new(0);

    pub(super) fn note_snapshot_warning() {
        SNAPSHOT_WARNINGS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    struct Temp {
        base: PathBuf,
        cwd: PathBuf,
        snapshots: Snapshotter,
    }

    impl Temp {
        fn new(label: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let base = std::env::temp_dir().join(format!(
                "eix-snapshot-{label}-{}-{nanos}",
                std::process::id()
            ));
            let cwd = base.join("ws");
            std::fs::create_dir_all(&cwd).unwrap();
            let snapshots = Snapshotter::new(base.join("snapshots"));
            Self {
                base,
                cwd,
                snapshots,
            }
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.base);
        }
    }

    #[tokio::test]
    async fn file_snapshot_restores_and_deletes_new_files() {
        let temp = Temp::new("file");
        let existing = temp.cwd.join("a.txt");
        std::fs::write(&existing, "one").unwrap();

        let first = temp
            .snapshots
            .capture_file("s1", "apply_patch", "call_1", &temp.cwd, &existing)
            .await
            .expect("capture existing");
        assert_eq!(first.scope, Scope::File);
        assert_eq!(first.files, 1);
        assert_eq!(first.skipped, 0);

        let created = temp.cwd.join("new.txt");
        let second = temp
            .snapshots
            .capture_file("s1", "apply_patch", "call_2", &temp.cwd, &created)
            .await
            .expect("capture missing");
        assert_eq!(second.files, 0);
        assert_eq!(second.skipped, 0);

        std::fs::write(&existing, "two").unwrap();
        std::fs::write(&created, "created").unwrap();

        let report = temp
            .snapshots
            .restore("s1", &second.id, &temp.cwd)
            .await
            .expect("restore new");
        assert_eq!(report.removed, 1, "{report:?}");
        assert!(!created.exists());

        let report = temp
            .snapshots
            .restore("s1", &first.id, &temp.cwd)
            .await
            .expect("restore old");
        assert_eq!(report.restored, 1, "{report:?}");
        assert_eq!(std::fs::read_to_string(&existing).unwrap(), "one");
    }

    #[tokio::test]
    async fn tree_snapshot_restores_files_and_removes_additions() {
        let temp = Temp::new("tree");
        std::fs::create_dir_all(temp.cwd.join("dir")).unwrap();
        std::fs::create_dir_all(temp.cwd.join("target")).unwrap();
        std::fs::create_dir_all(temp.cwd.join(".git")).unwrap();
        std::fs::write(temp.cwd.join("a.txt"), "one").unwrap();
        std::fs::write(temp.cwd.join("dir/b.txt"), "two").unwrap();
        std::fs::write(temp.cwd.join("target/junk"), "junk").unwrap();
        std::fs::write(temp.cwd.join(".git/config"), "git").unwrap();

        let snapshot = temp
            .snapshots
            .capture_tree("s1", "exec_command", "call_1", &temp.cwd)
            .await
            .expect("capture");
        assert_eq!(snapshot.scope, Scope::Tree);
        assert_eq!(snapshot.files, 2, "excluded dirs must not be copied");
        let dir = temp.snapshots.dir("s1", &snapshot.id);
        assert!(dir.join("files/a.txt").is_file());
        assert!(!dir.join("files/target").exists());
        assert!(!dir.join("files/.git").exists());

        std::fs::write(temp.cwd.join("a.txt"), "changed").unwrap();
        std::fs::remove_file(temp.cwd.join("dir/b.txt")).unwrap();
        std::fs::write(temp.cwd.join("extra.txt"), "extra").unwrap();

        let report = temp
            .snapshots
            .restore("s1", &snapshot.id, &temp.cwd)
            .await
            .expect("restore");
        assert_eq!(report.restored, 2, "{report:?}");
        assert_eq!(report.removed, 1, "{report:?}");
        assert_eq!(
            std::fs::read_to_string(temp.cwd.join("a.txt")).unwrap(),
            "one"
        );
        assert_eq!(
            std::fs::read_to_string(temp.cwd.join("dir/b.txt")).unwrap(),
            "two"
        );
        assert!(!temp.cwd.join("extra.txt").exists());
        // Excluded files were never touched.
        assert!(temp.cwd.join("target/junk").is_file());
        assert!(temp.cwd.join(".git/config").is_file());
    }

    #[tokio::test]
    async fn pruning_keeps_the_newest_snapshots() {
        let temp = Temp::new("prune");
        let file = temp.cwd.join("a.txt");
        std::fs::write(&file, "x").unwrap();
        let mut ids = Vec::new();
        for index in 0..3 {
            let snapshot = temp
                .snapshots
                .capture_file(
                    "s1",
                    "apply_patch",
                    &format!("call_{index}"),
                    &temp.cwd,
                    &file,
                )
                .await
                .expect("capture");
            ids.push(snapshot.id);
            // Distinct mtimes so the newest is unambiguous.
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let removed = temp.snapshots.prune("s1", 1).await;
        assert_eq!(removed, 2, "kept {ids:?}");
        let dir = temp.snapshots.root().join("s1");
        let left: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().collect();
        assert_eq!(left.len(), 1);
    }

    #[tokio::test]
    async fn prune_all_converges_every_session() {
        let temp = Temp::new("prune-all");
        let file = temp.cwd.join("a.txt");
        std::fs::write(&file, "x").unwrap();
        for session in ["s1", "s2"] {
            for index in 0..3 {
                temp.snapshots
                    .capture_file(
                        session,
                        "apply_patch",
                        &format!("{session}_call_{index}"),
                        &temp.cwd,
                        &file,
                    )
                    .await
                    .expect("capture");
                // Distinct mtimes so the newest is unambiguous.
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        }
        assert_eq!(temp.snapshots.prune_all(1).await, 4);
        for session in ["s1", "s2"] {
            let dir = temp.snapshots.root().join(session);
            let left = std::fs::read_dir(&dir).unwrap().flatten().count();
            assert_eq!(left, 1, "session {session} kept {left}");
        }
        // A second pass has nothing left to do.
        assert_eq!(temp.snapshots.prune_all(1).await, 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn migrated_maintenance_stages_leave_the_async_worker() {
        use std::sync::atomic::Ordering;

        let temp = Temp::new("off-thread");
        let file = temp.cwd.join("a.txt");
        std::fs::write(&file, "x").unwrap();
        temp.snapshots
            .capture_file("s1", "apply_patch", "call_1", &temp.cwd, &file)
            .await
            .expect("capture");

        let worker = std::thread::current().id();
        let before = STAGE_RUNS.load(Ordering::Relaxed);
        let bytes = temp.snapshots.store_bytes().await;
        assert!(bytes > 0, "the capture is on disk");
        assert!(
            STAGE_RUNS.load(Ordering::Relaxed) > before,
            "the filesystem stage must run through the blocking bridge"
        );
        // `spawn_blocking` always runs the closure on a blocking-pool thread,
        // so the thread that walked the tree is never the async worker that
        // awaited it. A bare `std::fs` call left on this path would record the
        // worker's own id, which is the regression this guard exists for.
        assert_ne!(
            stage_thread(),
            Some(worker),
            "no std::fs may run on the async worker"
        );
        assert_eq!(temp.snapshots.store_bytes().await, bytes);
    }

    #[test]
    fn maintenance_entry_points_are_async_so_fs_never_runs_on_a_worker() {
        let source = include_str!("snapshot.rs");
        for entry in ["prune", "prune_all", "store_bytes", "enforce_store_limit"] {
            assert!(
                source.contains(&format!("pub async fn {entry}(")),
                "{entry} must be async: a sync signature lets a caller run \
                 std::fs on a runtime worker, which is the 30s lock hold again"
            );
        }
        // The one sync entry point is the documented bridge, and it is the one
        // whose callers (`session.delete`) are outside this file.
        assert!(source.contains("pub fn remove_session("));
        assert!(source.contains("blocking_now(\"snapshot removal\""));
        // Capture already handed its filesystem work to the blocking pool; the
        // migrated stages use the same shape.
        assert!(source.contains("capture_file_blocking(&root"));
    }

    #[tokio::test]
    async fn restore_rejects_paths_that_escape_the_workspace() {
        let temp = Temp::new("escape");
        let file = temp.cwd.join("a.txt");
        std::fs::write(&file, "one").unwrap();
        let snapshot = temp
            .snapshots
            .capture_file("s1", "apply_patch", "call_1", &temp.cwd, &file)
            .await
            .expect("capture");
        // Rewrite the manifest with a traversal entry and make sure restore
        // ignores it instead of writing outside the workspace.
        let dir = temp.snapshots.dir("s1", &snapshot.id);
        let mut manifest: Manifest =
            serde_json::from_slice(&std::fs::read(dir.join("manifest.json")).unwrap()).unwrap();
        manifest.entries[0].path = PathBuf::from("../escape.txt");
        std::fs::write(
            dir.join("manifest.json"),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        let report = temp
            .snapshots
            .restore("s1", &snapshot.id, &temp.cwd)
            .await
            .expect("restore");
        assert_eq!(report.restored, 0);
        assert!(!temp.base.join("escape.txt").exists());
    }

    // `std::os::unix::fs::symlink` has no Windows twin, and creating one there
    // needs privileges, so this case only runs where symlinks are ordinary.
    #[cfg(unix)]
    #[tokio::test]
    async fn file_snapshot_handles_a_symlinked_cwd() {
        let temp = Temp::new("symlink");
        let real = temp.cwd.join("real");
        std::fs::create_dir_all(&real).unwrap();
        std::fs::write(real.join("a.txt"), "one").unwrap();
        let link = temp.base.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        // The cwd goes through the symlink, while `resolve_path` hands back the
        // canonicalized path for an existing file.
        let path = real.join("a.txt").canonicalize().unwrap();
        let snapshot = temp
            .snapshots
            .capture_file("s1", "apply_patch", "call_1", &link, &path)
            .await
            .expect("capture through a symlinked cwd");
        assert_eq!(snapshot.files, 1);
        let saved = temp.snapshots.dir("s1", &snapshot.id).join("files/a.txt");
        assert_eq!(std::fs::read_to_string(saved).unwrap(), "one");
    }

    /// Run git in `dir` with a throwaway identity, asserting it worked.
    fn git(dir: &Path, args: &[&str]) {
        let status = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .stdin(std::process::Stdio::null())
            .status()
            .expect("git runs");
        assert!(status.success(), "git {args:?} failed");
    }

    #[tokio::test]
    async fn a_git_worktree_snapshots_only_what_git_calls_dirty() {
        let temp = Temp::new("git-dirty");
        git(&temp.cwd, &["init", "-q"]);
        std::fs::write(temp.cwd.join("clean.txt"), "clean").unwrap();
        std::fs::write(temp.cwd.join("dirty.txt"), "one").unwrap();
        git(&temp.cwd, &["add", "."]);
        git(&temp.cwd, &["commit", "-q", "-m", "first"]);
        // One tracked file changes and one appears; everything else is clean
        // and reproducible from the index.
        std::fs::write(temp.cwd.join("dirty.txt"), "two").unwrap();
        std::fs::write(temp.cwd.join("fresh.txt"), "fresh").unwrap();

        let snapshot = temp
            .snapshots
            .capture_tree("s1", "exec_command", "call_1", &temp.cwd)
            .await
            .expect("capture");
        let files = temp.snapshots.dir("s1", &snapshot.id).join("files");
        assert!(files.join("dirty.txt").is_file(), "the modified file");
        assert!(files.join("fresh.txt").is_file(), "the untracked file");
        assert!(
            !files.join("clean.txt").exists(),
            "a clean file is git's to restore, not ours to copy"
        );
    }

    #[tokio::test]
    async fn a_deleted_tracked_file_is_captured_from_head() {
        let temp = Temp::new("git-deleted");
        git(&temp.cwd, &["init", "-q"]);
        std::fs::write(temp.cwd.join("gone.txt"), "before").unwrap();
        git(&temp.cwd, &["add", "."]);
        git(&temp.cwd, &["commit", "-q", "-m", "first"]);
        // The worktree copy is gone, so `HEAD` holds the only pre-image left.
        std::fs::remove_file(temp.cwd.join("gone.txt")).unwrap();

        let snapshot = temp
            .snapshots
            .capture_tree("s1", "exec_command", "call_1", &temp.cwd)
            .await
            .expect("capture");
        let saved = temp
            .snapshots
            .dir("s1", &snapshot.id)
            .join("files/gone.txt");
        assert_eq!(
            std::fs::read_to_string(&saved).unwrap(),
            "before",
            "the committed bytes stand in for the removed file"
        );

        // A rewind puts it back instead of leaving the delete permanent.
        let report = temp
            .snapshots
            .restore("s1", &snapshot.id, &temp.cwd)
            .await
            .expect("restore");
        assert_eq!(report.restored, 1, "{report:?}");
        assert_eq!(
            std::fs::read_to_string(temp.cwd.join("gone.txt")).unwrap(),
            "before"
        );
    }

    #[tokio::test]
    async fn the_store_limit_drops_the_oldest_snapshots() {
        let temp = Temp::new("store-limit");
        let file = temp.cwd.join("a.txt");
        for index in 0..4 {
            std::fs::write(&file, format!("{index}")).unwrap();
            temp.snapshots
                .capture_file(
                    "s1",
                    "apply_patch",
                    &format!("call_{index}"),
                    &temp.cwd,
                    &file,
                )
                .await
                .expect("capture");
            // Distinct mtimes so "oldest" is unambiguous.
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let before = temp.snapshots.store_bytes().await;
        assert!(before > 0);

        // A limit of zero is the strictest form: nothing may survive.
        let removed = temp.snapshots.enforce_store_limit(0).await;
        assert_eq!(removed, 4, "every snapshot went");
        assert_eq!(temp.snapshots.store_bytes().await, 0);

        // One snapshot, then a limit above its size keeps it.
        std::fs::write(&file, "x").unwrap();
        temp.snapshots
            .capture_file("s1", "apply_patch", "call_again", &temp.cwd, &file)
            .await
            .expect("capture");
        let kept = temp.snapshots.store_bytes().await;
        assert_eq!(temp.snapshots.enforce_store_limit(kept * 2).await, 0);
        assert_eq!(
            temp.snapshots.store_bytes().await,
            kept,
            "fits, so nothing goes"
        );
    }

    #[test]
    fn a_capture_stops_at_its_byte_budget_and_says_so() {
        let temp = Temp::new("budget");
        std::fs::write(temp.cwd.join("big.bin"), vec![0u8; 4096]).unwrap();

        // One byte of budget cannot hold the first file, so the walk stops
        // before recording it and the manifest says the tree is incomplete.
        let root = temp.snapshots.root().to_path_buf();
        let policy = SnapshotPolicy {
            keep: 16,
            max_bytes: 1,
            store_bytes: 8 * 1024 * 1024 * 1024,
        };
        let snapshot =
            capture_tree_blocking(&root, "s1", "exec_command", "call_1", &temp.cwd, policy)
                .expect("capture");
        assert_eq!(snapshot.files, 0);
        let manifest = read_manifest(&temp.snapshots.dir("s1", &snapshot.id)).unwrap();
        assert!(
            !manifest.complete,
            "restore must not delete what it never saw"
        );
    }

    /// `snapshot_keep` bounds one session: the oldest snapshot goes first.
    ///
    /// The old code kept 16 unconditionally, so a lowered `snapshot_keep` had
    /// no effect until the next capture; this asserts the number is honoured.
    #[test]
    fn pruning_keeps_exactly_the_configured_number() {
        let temp = Temp::new("keep-config");
        let root = temp.snapshots.root().to_path_buf();
        let session = root.join("s1");
        for index in 0..17 {
            let dir = session.join(format!("{index:02}"));
            std::fs::create_dir_all(dir.join("files")).unwrap();
            std::fs::write(dir.join("files/a"), "x").unwrap();
            // Distinct mtimes so "oldest" is unambiguous.
            std::thread::sleep(std::time::Duration::from_millis(20));
        }

        assert_eq!(
            prune_dir(&root, "s1", 16),
            1,
            "17 snapshots with keep=16 drop exactly one"
        );
        assert_eq!(
            std::fs::read_dir(&session)
                .unwrap()
                .filter_map(Result::ok)
                .count(),
            16,
            "the session keeps `snapshot_keep` directories"
        );
        assert!(
            !session.join("00").exists(),
            "the oldest snapshot is the one dropped"
        );
    }

    /// The whole-store budget comes from the policy, not a hardcoded 32 GiB.
    #[test]
    fn the_store_limit_honours_the_configured_budget() {
        let temp = Temp::new("store-budget");
        let root = temp.snapshots.root().to_path_buf();
        for (session, name) in [("s1", "a"), ("s2", "b")] {
            let dir = root.join(session).join(name);
            std::fs::create_dir_all(dir.join("files")).unwrap();
            std::fs::write(dir.join("files/blob"), vec![0u8; 4096]).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(
            dir_bytes(&root) > 2048,
            "the two snapshots must exceed the tiny budget"
        );

        // 2 KiB cannot hold either 4 KiB snapshot, so both are dropped.
        assert_eq!(enforce_store_limit(&root, 2048), 2);
        assert!(dir_bytes(&root) <= 2048, "the store fits the budget again");
    }

    /// A capture never copies a media library, but still copies source.
    #[test]
    fn media_directories_are_not_captured() {
        let temp = Temp::new("media");
        std::fs::create_dir_all(temp.cwd.join("Pictures")).unwrap();
        std::fs::write(temp.cwd.join("Pictures/photo.jpg"), vec![0u8; 2048]).unwrap();
        std::fs::create_dir_all(temp.cwd.join("src")).unwrap();
        std::fs::write(temp.cwd.join("src/main.rs"), "fn main() {}").unwrap();

        let root = temp.snapshots.root().to_path_buf();
        let snapshot = capture_tree_blocking(
            &root,
            "s1",
            "exec_command",
            "call_1",
            &temp.cwd,
            SnapshotPolicy::default(),
        )
        .expect("capture");
        assert_eq!(snapshot.files, 1, "only src/main.rs is copied");

        let dir = temp.snapshots.dir("s1", &snapshot.id);
        assert!(
            !dir.join("files/Pictures/photo.jpg").exists(),
            "Pictures must not enter the snapshot"
        );
        assert!(
            dir.join("files/src/main.rs").is_file(),
            "source files are still captured"
        );
    }

    /// A restore that cannot recreate a parent directory must record why.
    ///
    /// The copy failure is already visible as `missing`; the cause used to be
    /// dropped, leaving `undo` reporting "no snapshot" with nothing in the log.
    #[tokio::test]
    async fn a_restore_that_cannot_recreate_a_directory_is_recorded() {
        let temp = Temp::new("restore-warn");
        let dir = temp.cwd.join("sub");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.txt");
        std::fs::write(&file, "one").unwrap();
        let snapshot = temp
            .snapshots
            .capture_file("s1", "apply_patch", "call_1", &temp.cwd, &file)
            .await
            .expect("capture");

        // Replace the parent with a regular file: `create_dir_all` cannot
        // recreate it, and the copy below fails for the same reason.
        std::fs::remove_dir_all(&dir).unwrap();
        std::fs::write(&dir, "not a directory").unwrap();

        let before = SNAPSHOT_WARNINGS.load(std::sync::atomic::Ordering::Relaxed);
        let report = temp
            .snapshots
            .restore("s1", &snapshot.id, &temp.cwd)
            .await
            .expect("restore");
        assert_eq!(report.restored, 0, "nothing could be written");
        assert_eq!(report.missing, 1, "the file is reported as unrestored");
        assert_eq!(
            SNAPSHOT_WARNINGS.load(std::sync::atomic::Ordering::Relaxed),
            before + 1,
            "the failed directory recreation must be recorded, not swallowed"
        );
    }

    /// `doctor` must warn at the budget retention actually enforces.
    ///
    /// These were two independent literals (32 GiB for the store, 4 GiB for the
    /// warning), so `doctor` reported a number the daemon never pruned to.
    #[test]
    fn the_doctor_warning_and_the_store_budget_agree() {
        assert_eq!(
            STORE_LIMIT_BYTES,
            eix_core::doctor::snapshot_store_limit(),
            "doctor's snapshot warning must match the capture path's budget"
        );
        // And the budget really is the derived 8 GiB, not a leftover 32.
        assert_eq!(STORE_LIMIT_BYTES, 8 * 1024 * 1024 * 1024);
        assert_eq!(MAX_BYTES, 128 * 1024 * 1024);
        // Two saturated sessions fit under the store budget, which is what
        // makes the limit reachable instead of theoretical.
        assert!(
            (KEEP_PER_SESSION as u64) * MAX_BYTES * 2 < STORE_LIMIT_BYTES,
            "two sessions must fit, or the store limit never fires"
        );
    }
}
