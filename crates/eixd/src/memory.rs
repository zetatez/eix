//! Small, workspace-scoped notes that survive sessions.
//!
//! Memory is deliberately a plain Markdown file under the eix data directory
//! (never inside the user's repository). It is injected into the context as a
//! fixed `memory` sector entry, so compaction cannot silently discard it. The
//! model writes it through the `memory` tool; a user can inspect it at
//! `<data>/memory/<workspace-key>.md`.
//!
//! Writes replace the file atomically (temporary file + rename) and every
//! mutation of one workspace file is serialized, because the `memory` tool is
//! available to sub-agents and two turns can append at the same time.
//!
//! The key is the repository root, not the raw working directory: facts about a
//! repository belong to the whole repository, so `repo/sub` and a linked
//! worktree share one file with `repo`. A sub-agent does not write that file at
//! all; it stages candidate notes that the parent turn drains.

use std::collections::HashMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use sha2::{Digest, Sha256};
use tokio::fs;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio::sync::{Mutex, OwnedMutexGuard};

/// A git invocation must not stall a context rebuild if the binary hangs.
const SCOPE_TIMEOUT: Duration = Duration::from_secs(2);

/// Keep memory small enough to leave room for the actual conversation. The
/// model can rewrite or clear it, so this is a hard safety cap rather than a
/// policy limit. `[memory] max_chars` overrides it per configuration.
pub const MAX_MEMORY_CHARS: usize = eix_core::config::DEFAULT_MAX_MEMORY_CHARS;

#[derive(Debug, Clone)]
pub struct MemoryStore {
    dir: PathBuf,
    max_chars: Arc<AtomicUsize>,
    /// One lock per scope covers shared and staged mutations, so `clear`
    /// cannot race an append or a child staging a candidate.
    locks: Arc<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>>,
    /// Working directory to scope root. Resolving it shells out to git, and the
    /// context rebuild reads memory on every turn, so the answer is cached. A
    /// session's scope is fixed for its lifetime anyway.
    scopes: Arc<Mutex<HashMap<PathBuf, PathBuf>>>,
}

impl MemoryStore {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self::with_max_chars(dir, MAX_MEMORY_CHARS)
    }

    pub fn with_max_chars(dir: impl Into<PathBuf>, max_chars: usize) -> Self {
        Self {
            dir: dir.into(),
            max_chars: Arc::new(AtomicUsize::new(max_chars.max(1))),
            locks: Arc::new(Mutex::new(HashMap::new())),
            scopes: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn set_max_chars(&self, max_chars: usize) {
        self.max_chars.store(max_chars.max(1), Ordering::Relaxed);
    }

    fn max_chars(&self) -> usize {
        self.max_chars.load(Ordering::Relaxed).max(1)
    }

    /// Stable per-repository file. Canonicalisation keeps `repo` and
    /// `repo/.`/symlinked spellings on the same memory.
    pub async fn path_for(&self, cwd: &Path) -> PathBuf {
        self.file_for(&self.scope_root(cwd).await)
    }

    /// Root that owns memory for `cwd`, resolved once per working directory.
    async fn scope_root(&self, cwd: &Path) -> PathBuf {
        let cwd = canonical(cwd);
        if let Some(cached) = self.scopes.lock().await.get(&cwd) {
            return cached.clone();
        }
        let root = repository_root(&cwd).await.unwrap_or_else(|| cwd.clone());
        self.scopes.lock().await.insert(cwd, root.clone());
        root
    }

    fn file_for(&self, scope: &Path) -> PathBuf {
        self.dir.join(format!("{}.md", key(scope)))
    }

    /// The scoped path, after moving a file written before memory was keyed to
    /// the repository. Done lazily on first use, so there is no migration pass
    /// and no version marker to keep in sync.
    async fn scoped_path(&self, cwd: &Path) -> PathBuf {
        let path = self.path_for(cwd).await;
        self.migrate_legacy(cwd, &path).await;
        path
    }

    async fn migrate_legacy(&self, cwd: &Path, path: &Path) {
        let legacy = self.file_for(&canonical(cwd));
        if legacy == path || exists(path).await || !exists(&legacy).await {
            return;
        }
        if self.ensure_dir().await.is_err() {
            return;
        }
        let _guard = self.path_lock(path).await;
        if exists(path).await || !exists(&legacy).await {
            return;
        }
        if let Err(err) = fs::rename(&legacy, path).await {
            crate::log_error!(
                "eixd: cannot migrate memory {} to {}: {err}",
                legacy.display(),
                path.display()
            );
        }
    }

    /// Memory for this workspace. A missing file is `None`. An unreadable file
    /// is reported as `None` too, because one broken workspace must not fail
    /// every request, but the error is logged instead of being swallowed.
    pub async fn read(&self, cwd: &Path) -> Option<String> {
        let path = self.scoped_path(cwd).await;
        match read_raw(&path).await {
            Ok(Some(text)) => {
                let text = text.trim();
                if text.is_empty() {
                    None
                } else {
                    Some(cap_chars(text, self.max_chars()))
                }
            }
            Ok(None) => None,
            Err(err) => {
                crate::log_info!("eixd: {err:#}");
                None
            }
        }
    }

    pub async fn write(&self, cwd: &Path, text: &str) -> Result<String> {
        let text = text.trim();
        if text.is_empty() {
            anyhow::bail!("memory text is empty");
        }
        let max_chars = self.max_chars();
        if text.chars().count() > max_chars {
            anyhow::bail!(
                "memory is too large ({} chars; max {}); shorten it with action=replace or clear it first",
                text.chars().count(),
                max_chars
            );
        }
        self.ensure_dir().await?;
        let path = self.scoped_path(cwd).await;
        let _guard = self.path_lock(&path).await;
        self.write_atomic(&path, text).await?;
        Ok(text.to_string())
    }

    /// Replace one unique fragment in place. Rewriting a long note to change one
    /// line costs a full retype and risks dropping text the model did not mean
    /// to drop, so an addressed edit is the common case. Ambiguity is an error
    /// rather than a guess: a wrong guess silently corrupts another note.
    pub async fn replace(&self, cwd: &Path, old: &str, new: &str) -> Result<String> {
        let old = old.trim();
        if old.is_empty() {
            anyhow::bail!("memory replace needs a non-empty `old` fragment");
        }
        let new = new.trim();
        self.ensure_dir().await?;
        let path = self.scoped_path(cwd).await;
        let _guard = self.path_lock(&path).await;
        let current = read_raw(&path).await?;
        let Some(current) = current.filter(|text| !text.trim().is_empty()) else {
            anyhow::bail!("memory is empty; use action=add to write the first note");
        };
        let hits = current.matches(old).count();
        if hits == 0 {
            anyhow::bail!(
                "`old` was not found in memory; pass a verbatim fragment, or omit `old` to rewrite the whole note"
            );
        }
        if hits > 1 {
            anyhow::bail!(
                "`old` matches {hits} places in memory; include surrounding text so it is unique, or omit `old` to rewrite the whole note"
            );
        }
        let updated = current.replacen(old, new, 1);
        let updated = updated.trim();
        if updated.is_empty() {
            anyhow::bail!("that edit empties memory; use action=clear instead");
        }
        let max_chars = self.max_chars();
        if updated.chars().count() > max_chars {
            anyhow::bail!(
                "memory is too large ({} chars; max {}); shorten the replacement",
                updated.chars().count(),
                max_chars
            );
        }
        self.write_atomic(&path, updated).await?;
        Ok(updated.to_string())
    }

    pub async fn append(&self, cwd: &Path, note: &str) -> Result<String> {
        let note = note.trim();
        if note.is_empty() {
            anyhow::bail!("memory text is empty");
        }
        self.ensure_dir().await?;
        let path = self.scoped_path(cwd).await;
        // The lock spans the read: unlocking between read and write is exactly
        // the lost-update window two appending turns would fall into.
        let _guard = self.path_lock(&path).await;
        // A real read error must fail the append. Treating it as "no memory"
        // would replace the note that could not be read.
        let current = read_raw(&path).await?;
        let current = current.as_deref().unwrap_or_default().trim();
        let combined = if current.is_empty() {
            note.to_string()
        } else {
            format!("{current}\n\n{note}")
        };
        let max_chars = self.max_chars();
        if combined.chars().count() > max_chars {
            anyhow::bail!(
                "memory is full ({} chars; max {}); use action=replace to rewrite it",
                combined.chars().count(),
                max_chars
            );
        }
        self.write_atomic(&path, &combined).await?;
        Ok(combined)
    }

    /// Stage a sub-agent's note instead of writing the shared file. A child sees
    /// only its own task, so its observations are candidates rather than facts:
    /// the parent turn drains them and decides what survives.
    pub async fn stage(
        &self,
        cwd: &Path,
        child_id: &str,
        note: &str,
        source: &str,
    ) -> Result<String> {
        let note = note.trim();
        if note.is_empty() {
            anyhow::bail!("memory text is empty");
        }
        self.ensure_dir().await?;
        let path = self.scoped_path(cwd).await;
        let _guard = self.path_lock(&path).await;
        let dir = path.with_extension("staging");
        fs::create_dir_all(&dir)
            .await
            .with_context(|| format!("cannot create staging dir {}", dir.display()))?;
        let staging = staging_path(&dir, child_id);
        let current = read_raw(&staging).await?;
        let current = current.as_deref().unwrap_or_default().trim();
        let note = format!("<!-- staged by {source} -->\n{note}");
        let combined = if current.is_empty() {
            note
        } else {
            format!("{current}\n\n{note}")
        };
        let max_chars = self.max_chars();
        if combined.chars().count() > max_chars {
            anyhow::bail!(
                "staged memory is full ({} chars; max {}); report the note in your reply instead",
                combined.chars().count(),
                max_chars
            );
        }
        self.write_atomic(&staging, &combined).await?;
        Ok(combined)
    }

    /// Drain only this child's staged notes. The file is removed as it is handed over:
    /// the text is about to appear in the parent's tool result, and keeping it
    /// would repeat the same candidates on every later turn.
    pub async fn take_staging(&self, cwd: &Path, child_id: &str) -> Option<String> {
        let path = self.scoped_path(cwd).await;
        let _guard = self.path_lock(&path).await;
        let staging = staging_path(&path.with_extension("staging"), child_id);
        let text = match read_raw(&staging).await {
            Ok(Some(text)) => text,
            Ok(None) => return None,
            Err(err) => {
                crate::log_info!("eixd: {err:#}");
                return None;
            }
        };
        if let Err(err) = fs::remove_file(&staging).await {
            crate::log_error!(
                "eixd: cannot clear staged memory {}: {err}",
                staging.display()
            );
        }
        let text = text.trim();
        (!text.is_empty()).then(|| cap_chars(text, self.max_chars()))
    }

    /// Drop a child's staged candidates without handing them to the parent.
    ///
    /// A cancelled child stopped the work the notes were about, so offering
    /// them as decisions would push the parent to keep observations the user
    /// already abandoned.
    pub async fn discard_staging(&self, cwd: &Path, child_id: &str) {
        let path = self.scoped_path(cwd).await;
        let _guard = self.path_lock(&path).await;
        let staging = staging_path(&path.with_extension("staging"), child_id);
        if let Err(err) = fs::remove_file(&staging).await {
            if err.kind() != ErrorKind::NotFound {
                crate::log_error!(
                    "eixd: cannot discard staged memory {}: {err}",
                    staging.display()
                );
            }
        }
    }

    pub async fn clear(&self, cwd: &Path) -> Result<()> {
        let path = self.scoped_path(cwd).await;
        let _guard = self.path_lock(&path).await;
        remove_if_exists(&path)
            .await
            .with_context(|| format!("cannot clear memory {}", path.display()))?;
        // Older daemons mixed all children in one file. No child can claim it.
        let legacy = path.with_extension("staging.md");
        remove_if_exists(&legacy)
            .await
            .with_context(|| format!("cannot clear staged memory {}", legacy.display()))?;
        let dir = path.with_extension("staging");
        match fs::remove_dir_all(&dir).await {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
            Err(err) => {
                Err(err).with_context(|| format!("cannot clear staged memory {}", dir.display()))
            }
        }
    }

    async fn ensure_dir(&self) -> Result<()> {
        fs::create_dir_all(&self.dir)
            .await
            .with_context(|| format!("cannot create memory dir {}", self.dir.display()))?;
        set_dir_permissions(&self.dir);
        Ok(())
    }

    async fn path_lock(&self, path: &Path) -> OwnedMutexGuard<()> {
        let lock = {
            let mut locks = self.locks.lock().await;
            Arc::clone(
                locks
                    .entry(path.to_path_buf())
                    .or_insert_with(|| Arc::new(Mutex::new(()))),
            )
        };
        lock.lock_owned().await
    }

    /// Replace the file in one step so a crash, a full disk or a kill cannot
    /// leave a truncated memory. The temporary file is created with 0600, so
    /// the note is never briefly readable by other users.
    async fn write_atomic(&self, path: &Path, text: &str) -> Result<()> {
        let tmp = temp_path(path);
        let mut options = fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            // `tokio::fs::OpenOptions` exposes `mode` itself on Unix, so the
            // new file is private from the moment it exists.
            options.mode(0o600);
        }
        let written = async {
            {
                let mut file = options.open(&tmp).await?;
                file.write_all(text.as_bytes()).await?;
                // The rename is atomic for readers, not across a power loss.
                file.sync_all().await?;
            }
            rename_over(&tmp, path).await
        }
        .await;
        match written {
            Ok(()) => {
                // The rename keeps the temporary file's mode; this only repairs
                // a file written by an older daemon.
                set_private_permissions(path);
                Ok(())
            }
            Err(err) => {
                let _ = fs::remove_file(&tmp).await;
                Err(err).with_context(|| format!("cannot write memory {}", path.display()))
            }
        }
    }
}

async fn read_raw(path: &Path) -> Result<Option<String>> {
    match fs::read_to_string(path).await {
        Ok(text) => Ok(Some(text)),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).with_context(|| format!("cannot read memory {}", path.display())),
    }
}

async fn remove_if_exists(path: &Path) -> std::io::Result<()> {
    match fs::remove_file(path).await {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

async fn exists(path: &Path) -> bool {
    fs::try_exists(path).await.unwrap_or(false)
}

fn canonical(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// 96 bits of the scope path. The scheme is deliberately unchanged from the
/// working-directory scheme that preceded repo scoping, so a file written by an
/// older daemon hashes to a name the lazy migration can find.
fn key(scope: &Path) -> String {
    let mut hasher = Sha256::new();
    hasher.update(scope.to_string_lossy().as_bytes());
    let digest = hasher.finalize();
    digest[..12]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Root that owns memory for `cwd`. A linked worktree maps to its main
/// repository, because a worktree is another checkout of the same code and notes
/// about build quirks or conventions must not fork per checkout. A submodule
/// keeps its own root: its `--git-common-dir` points inside the superproject's
/// metadata, whose parent is not a work tree.
async fn repository_root(cwd: &Path) -> Option<PathBuf> {
    let top = git_path(cwd, &["rev-parse", "--show-toplevel"]).await?;
    if top.join(".git").is_file() {
        if let Some(common) = git_path(cwd, &["rev-parse", "--git-common-dir"]).await {
            if let Some(main) = common.parent() {
                if main.join(".git").is_dir() {
                    return Some(canonical(main));
                }
            }
        }
    }
    Some(canonical(&top))
}

async fn git_path(cwd: &Path, args: &[&str]) -> Option<PathBuf> {
    let mut command = Command::new("git");
    command
        .args(args)
        .current_dir(cwd)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .kill_on_drop(true);
    let output = tokio::time::timeout(SCOPE_TIMEOUT, command.output())
        .await
        .ok()?
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let raw = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if raw.is_empty() {
        return None;
    }
    let path = PathBuf::from(raw);
    // `--git-common-dir` may answer `.git`, which is relative to `cwd`, not to
    // the daemon process.
    Some(if path.is_absolute() {
        path
    } else {
        cwd.join(path)
    })
}

fn temp_path(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "memory".to_string());
    path.with_file_name(format!(".{name}.tmp"))
}

fn staging_path(dir: &Path, child_id: &str) -> PathBuf {
    // Session identifiers are opaque, not filesystem components.
    dir.join(format!("{}.md", key(Path::new(child_id))))
}

async fn rename_over(tmp: &Path, path: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        // Windows cannot replace an existing file with a rename. Removing first
        // reopens a crash window there, which is still better than a torn file.
        match fs::rename(tmp, path).await {
            Ok(()) => Ok(()),
            Err(_) => {
                match fs::remove_file(path).await {
                    Ok(()) => {}
                    Err(err) if err.kind() == ErrorKind::NotFound => {}
                    Err(err) => return Err(err),
                }
                fs::rename(tmp, path).await
            }
        }
    }
    #[cfg(not(windows))]
    {
        fs::rename(tmp, path).await
    }
}

/// Cut an over-long file down to the cap and say so. Memory is normally
/// written through the tool, which rejects oversized text, so this only fires
/// for a file edited by hand; the model must not mistake the head of it for the
/// whole note.
fn cap_chars(text: &str, max: usize) -> String {
    let total = text.chars().count();
    if total <= max {
        return text.to_string();
    }
    let notice = |keep: usize| {
        format!(
            "\n\n[memory truncated: showing {keep} of {total} chars. \
             The file is unchanged; rewrite it with the memory tool (action=replace) to shorten it.]"
        )
    };
    // The notice length depends on the number it prints, so shrink the body
    // against the notice until both fit the cap together.
    let mut keep = max;
    for _ in 0..4 {
        let next = max.saturating_sub(notice(keep).chars().count());
        if next == keep {
            break;
        }
        keep = next;
    }
    let marker = notice(keep);
    // A cap too small to spell out the notice keeps the hard limit instead:
    // exceeding it would put the memory over its own configured size.
    if marker.chars().count() >= max {
        return text.chars().take(max).collect();
    }
    let mut out: String = text.chars().take(keep).collect();
    out.push_str(&marker);
    out
}

#[cfg(unix)]
fn set_private_permissions(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
}

#[cfg(not(unix))]
fn set_private_permissions(_path: &Path) {}

#[cfg(unix)]
fn set_dir_permissions(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
}

#[cfg(not(unix))]
fn set_dir_permissions(_path: &Path) {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("eix-memory-{label}-{nanos}"))
    }

    fn git(dir: &Path, args: &[&str]) {
        let output = std::process::Command::new("git")
            .args(["-c", "user.email=eix@example.com", "-c", "user.name=eix"])
            .args(args)
            .current_dir(dir)
            .output()
            .expect("run git");
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[tokio::test]
    async fn a_subdirectory_shares_the_repository_memory() {
        let root = temp_dir("repo-scope");
        let repo = root.join("repo");
        let sub = repo.join("crates").join("inner");
        std::fs::create_dir_all(&sub).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        let store = MemoryStore::new(root.join("state"));

        store.append(&sub, "repo convention").await.unwrap();
        assert_eq!(
            store.read(&repo).await.as_deref(),
            Some("repo convention"),
            "the repository root must see a note written from a subdirectory"
        );
        assert_eq!(store.path_for(&repo).await, store.path_for(&sub).await);

        // A directory outside any repository keeps its own file.
        let loose = root.join("loose");
        std::fs::create_dir_all(&loose).unwrap();
        assert!(store.read(&loose).await.is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn a_linked_worktree_shares_the_main_repository_memory() {
        let root = temp_dir("worktree-scope");
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("file.txt"), "x\n").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-qm", "init"]);
        let worktree = root.join("wt");
        git(
            &repo,
            &["worktree", "add", "-q", worktree.to_str().unwrap()],
        );
        let store = MemoryStore::new(root.join("state"));

        store.append(&repo, "shared fact").await.unwrap();
        assert_eq!(
            store.read(&worktree).await.as_deref(),
            Some("shared fact"),
            "a worktree is another checkout of the same repository"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn a_legacy_working_directory_file_is_migrated_once() {
        let root = temp_dir("legacy");
        let repo = root.join("repo");
        let sub = repo.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        let store = MemoryStore::new(root.join("state"));

        // What an older daemon wrote: keyed by the working directory itself.
        let legacy = store.file_for(&canonical(&sub));
        std::fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        std::fs::write(&legacy, "written before scoping").unwrap();

        assert_eq!(
            store.read(&sub).await.as_deref(),
            Some("written before scoping")
        );
        assert!(!legacy.exists(), "the old file should have moved");
        assert_eq!(
            store.path_for(&sub).await,
            store.path_for(&repo).await,
            "the note now belongs to the repository"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn replace_edits_one_unique_fragment_and_refuses_ambiguity() {
        let root = temp_dir("replace");
        std::fs::create_dir_all(&root).unwrap();
        let store = MemoryStore::new(root.join("state"));
        store
            .write(&root, "- build: make test\n- lint: cargo clippy")
            .await
            .unwrap();

        let text = store
            .replace(
                &root,
                "- lint: cargo clippy",
                "- lint: cargo clippy -- -D warnings",
            )
            .await
            .unwrap();
        assert_eq!(
            text,
            "- build: make test\n- lint: cargo clippy -- -D warnings"
        );

        let missing = store.replace(&root, "cargo fmt", "cargo fmt --all").await;
        assert!(missing.is_err(), "a missing fragment must fail");
        assert_eq!(store.read(&root).await.as_deref(), Some(text.as_str()));

        store
            .write(&root, "- note: same\n- note: same")
            .await
            .unwrap();
        let ambiguous = store.replace(&root, "- note: same", "- note: once").await;
        assert!(
            ambiguous.is_err(),
            "a fragment matching twice must not be guessed"
        );
        assert_eq!(
            store.read(&root).await.as_deref(),
            Some("- note: same\n- note: same")
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn staging_is_isolated_by_child_id_and_drained_once() {
        let root = temp_dir("staging");
        std::fs::create_dir_all(&root).unwrap();
        let store = MemoryStore::new(root.join("state"));

        store.stage(&root, "a", "first", "worker").await.unwrap();
        store.stage(&root, "b", "second", "worker").await.unwrap();
        store.stage(&root, "a", "third", "worker").await.unwrap();
        assert!(
            store.read(&root).await.is_none(),
            "a staged note must not leak into the shared memory"
        );

        assert_eq!(
            store.take_staging(&root, "b").await.as_deref(),
            Some("<!-- staged by worker -->\nsecond")
        );
        assert!(store.take_staging(&root, "b").await.is_none());
        assert_eq!(
            store.take_staging(&root, "a").await.as_deref(),
            Some("<!-- staged by worker -->\nfirst\n\n<!-- staged by worker -->\nthird")
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn discarding_a_cancelled_child_drops_only_its_notes() {
        let root = temp_dir("discard-staging");
        std::fs::create_dir_all(&root).unwrap();
        let store = MemoryStore::new(root.join("state"));
        store.stage(&root, "a", "stopped", "worker").await.unwrap();
        store.stage(&root, "b", "kept", "worker").await.unwrap();

        store.discard_staging(&root, "a").await;

        assert!(store.take_staging(&root, "a").await.is_none());
        assert_eq!(
            store.take_staging(&root, "b").await.as_deref(),
            Some("<!-- staged by worker -->\nkept")
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn clear_removes_all_scoped_candidates_including_legacy_staging() {
        let root = temp_dir("clear-staging");
        let other = root.join("other");
        std::fs::create_dir_all(&other).unwrap();
        let store = MemoryStore::new(root.join("state"));
        store.append(&root, "shared").await.unwrap();
        let legacy = store.path_for(&root).await.with_extension("staging.md");
        std::fs::write(&legacy, "unattributed").unwrap();
        assert!(store.take_staging(&root, "a").await.is_none());
        store.stage(&root, "a", "pending", "worker").await.unwrap();
        store.stage(&root, "b", "pending", "worker").await.unwrap();
        store.stage(&other, "a", "kept", "worker").await.unwrap();
        store.clear(&root).await.unwrap();
        assert!(store.read(&root).await.is_none());
        assert!(!legacy.exists());
        assert!(store.take_staging(&root, "a").await.is_none());
        assert!(store.take_staging(&root, "b").await.is_none());
        assert_eq!(
            store.take_staging(&other, "a").await.as_deref(),
            Some("<!-- staged by worker -->\nkept")
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn memory_is_scoped_by_workspace_and_survives_reload() {
        let root = temp_dir("scope");
        let a = root.join("a");
        let b = root.join("b");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        let store = MemoryStore::new(root.join("state"));

        store.append(&a, "prefers small commits").await.unwrap();
        assert_eq!(
            store.read(&a).await.as_deref(),
            Some("prefers small commits")
        );
        assert!(store.read(&b).await.is_none());

        let again = MemoryStore::new(root.join("state"));
        assert_eq!(
            again.read(&a).await.as_deref(),
            Some("prefers small commits")
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn oversized_memory_is_rejected_instead_of_silently_truncated() {
        let root = temp_dir("limit");
        std::fs::create_dir_all(&root).unwrap();
        let store = MemoryStore::new(root.join("state"));
        let too_long = "x".repeat(MAX_MEMORY_CHARS + 1);
        assert!(store.write(&root, &too_long).await.is_err());
        assert!(store.append(&root, &too_long).await.is_err());
        assert!(store.read(&root).await.is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn append_and_clear_are_mutating_operations() {
        let root = temp_dir("mutate");
        std::fs::create_dir_all(&root).unwrap();
        let store = MemoryStore::new(root.join("state"));

        store.append(&root, "first").await.unwrap();
        let text = store.append(&root, "second").await.unwrap();
        assert_eq!(text, "first\n\nsecond");
        store.clear(&root).await.unwrap();
        assert!(store.read(&root).await.is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn writes_replace_the_file_without_leaving_a_temporary() {
        let root = temp_dir("atomic");
        std::fs::create_dir_all(&root).unwrap();
        let store = MemoryStore::new(root.join("state"));
        store.write(&root, "first version").await.unwrap();
        store.write(&root, "second version").await.unwrap();

        let path = store.path_for(&root).await;
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "second version");
        let leftovers: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".tmp"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "temporary files remain: {leftovers:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_memory_file_is_private_from_creation() {
        use std::os::unix::fs::PermissionsExt;
        let root = temp_dir("perms");
        std::fs::create_dir_all(&root).unwrap();
        let store = MemoryStore::new(root.join("state"));
        let path = store.path_for(&root).await;
        // A pre-existing world-readable file must not survive a write either.
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "old").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();

        store.write(&root, "new").await.unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "memory file mode is {mode:o}");
        let dir_mode = std::fs::metadata(path.parent().unwrap())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(dir_mode & 0o777, 0o700, "memory dir mode is {dir_mode:o}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn concurrent_appends_do_not_lose_notes() {
        let root = temp_dir("concurrent");
        std::fs::create_dir_all(&root).unwrap();
        let store = std::sync::Arc::new(MemoryStore::new(root.join("state")));
        let mut tasks = Vec::new();
        for index in 0..8 {
            let store = std::sync::Arc::clone(&store);
            let cwd = root.clone();
            tasks.push(tokio::spawn(async move {
                store.append(&cwd, &format!("note {index}")).await
            }));
        }
        for task in tasks {
            task.await.unwrap().unwrap();
        }
        let text = store.read(&root).await.unwrap();
        for index in 0..8 {
            assert!(
                text.contains(&format!("note {index}")),
                "lost note {index}: {text}"
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn a_hand_edited_file_is_injected_with_a_truncation_marker() {
        let root = temp_dir("truncated");
        std::fs::create_dir_all(&root).unwrap();
        let store = MemoryStore::with_max_chars(root.join("state"), 500);
        let path = store.path_for(&root).await;
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        // Bypass the tool, which would have refused this write.
        std::fs::write(&path, "x".repeat(2_000)).unwrap();

        let text = store.read(&root).await.unwrap();
        assert!(text.contains("memory truncated"), "{text}");
        assert!(text.contains("of 2000 chars"), "{text}");
        assert!(text.chars().count() <= 500, "{}", text.chars().count());
        // The file is left alone so the next tool call can rewrite it.
        assert_eq!(std::fs::read_to_string(&path).unwrap().len(), 2_000);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn the_cap_follows_the_configuration() {
        let root = temp_dir("cap");
        std::fs::create_dir_all(&root).unwrap();
        let store = MemoryStore::with_max_chars(root.join("state"), 32);
        assert!(store.write(&root, &"y".repeat(33)).await.is_err());
        store.set_max_chars(64);
        assert!(store.write(&root, &"y".repeat(33)).await.is_ok());
        let _ = std::fs::remove_dir_all(&root);
    }
}
