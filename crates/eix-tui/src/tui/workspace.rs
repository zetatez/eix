//! Per-workspace pane state that survives a TUI detach.
//!
//! Only session ids, the focused pane and the pane layout are stored. The
//! daemon owns the sessions themselves, so a stale id is dropped when the next
//! session list arrives.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

const FILE_NAME: &str = "workspaces.json";

/// Bumped when the file format learns a new layout name. Files without the
/// marker predate the grid layout, where `"grid"` meant fibonacci.
const SCHEMA_VERSION: u64 = 1;

/// Pane arrangement persisted with the active sessions.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WorkspaceLayout {
    Horizontal,
    Tabby,
    /// dwm-style cascade of equally sized cards.
    Hacker,
    /// void's centred grid of equally sized cells.
    Grid,
    /// Fibonacci tiling where each pane takes the top-left half.
    #[serde(alias = "dwindle")]
    FibonacciDiagonal,
    /// One master pane above rows of the remaining panes.
    StackHori,
    /// One master pane above columns of the remaining panes.
    StackVert,
    /// One master pane below a row of the remaining panes.
    #[serde(alias = "main-bottom")]
    Buttom,
    /// All panes in one row of columns with geometrically shrinking widths.
    Columns,
    #[default]
    Fibonacci,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveWorkspace {
    #[serde(default)]
    pub sessions: Vec<String>,
    #[serde(default)]
    pub focused: Option<String>,
    /// The saved layout, when the file records one. `None` lets the client
    /// fall back to the first entry of `[layout] enabled` instead of pinning a
    /// layout the user disabled.
    #[serde(default)]
    pub layout: Option<WorkspaceLayout>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct WorkspaceFile {
    #[serde(default)]
    workspaces: BTreeMap<String, ActiveWorkspace>,
}

/// Load the active pane state for `cwd`, or an empty state when none exists.
pub fn load(data_dir: &Path, cwd: &Path) -> ActiveWorkspace {
    let Ok(file) = read_file(data_dir) else {
        return ActiveWorkspace::default();
    };
    let mut active = file.workspaces.get(&key(cwd)).cloned().unwrap_or_default();
    let mut seen = HashSet::new();
    active
        .sessions
        .retain(|id| !id.is_empty() && seen.insert(id.clone()));
    if active
        .focused
        .as_ref()
        .is_some_and(|focused| !active.sessions.contains(focused))
    {
        active.focused = None;
    }
    active
}

/// Save the active pane state for `cwd`. An empty pane list clears it.
pub fn save(data_dir: &Path, cwd: &Path, active: &ActiveWorkspace) -> Result<()> {
    if active.sessions.is_empty() {
        return clear(data_dir, cwd);
    }
    let mut file = read_file(data_dir)?;
    file.workspaces.insert(key(cwd), active.clone());
    write_file(data_dir, &file)
}

/// Forget the active pane state for `cwd`.
pub fn clear(data_dir: &Path, cwd: &Path) -> Result<()> {
    let Ok(mut file) = read_file(data_dir) else {
        return Ok(());
    };
    if file.workspaces.remove(&key(cwd)).is_none() {
        return Ok(());
    }
    if file.workspaces.is_empty() {
        let path = state_path(data_dir);
        return match std::fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err).with_context(|| format!("cannot remove {}", path.display())),
        };
    }
    write_file(data_dir, &file)
}

pub(crate) fn key(cwd: &Path) -> String {
    root(cwd).to_string_lossy().into_owned()
}

/// Canonical directory that identifies the workspace containing `cwd`.
///
/// Inside a Git repository every directory maps to the repository root. A
/// linked worktree maps to its main work tree, matching the daemon's project
/// boundary. Outside a repository the canonical directory itself is the
/// workspace.
pub(crate) fn root(cwd: &Path) -> PathBuf {
    let canonical = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
    match git_repo_root(&canonical) {
        Some(root) => root.canonicalize().unwrap_or(root),
        None => canonical,
    }
}

fn git_repo_root(cwd: &Path) -> Option<PathBuf> {
    for dir in cwd.ancestors() {
        let marker = dir.join(".git");
        if marker.is_dir() {
            return Some(dir.to_path_buf());
        }
        if marker.is_file() {
            return Some(
                main_worktree_for_gitfile(dir, &marker).unwrap_or_else(|| dir.to_path_buf()),
            );
        }
    }
    None
}

/// Resolve a `.git` link file (linked worktree or submodule) to the main
/// checkout. A worktree's git dir has a `commondir` pointing at the main
/// repository's `.git`, whose parent is the main work tree. A submodule git
/// dir lives inside the superproject's `.git/modules/...` without `commondir`,
/// so the submodule keeps its own root.
fn main_worktree_for_gitfile(dir: &Path, marker: &Path) -> Option<PathBuf> {
    let content = std::fs::read_to_string(marker).ok()?;
    let raw = content.trim().strip_prefix("gitdir:")?.trim();
    if raw.is_empty() {
        return None;
    }
    let gitdir = resolve_from(dir, Path::new(raw));
    let gitdir = gitdir.canonicalize().unwrap_or(gitdir);
    let common = std::fs::read_to_string(gitdir.join("commondir")).ok()?;
    let common = common.trim();
    if common.is_empty() {
        return None;
    }
    let common = resolve_from(&gitdir, Path::new(common));
    let common = common.canonicalize().unwrap_or(common);
    let main = common.parent()?;
    main.join(".git").is_dir().then(|| main.to_path_buf())
}

fn resolve_from(base: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.join(path)
    }
}

fn state_path(data_dir: &Path) -> PathBuf {
    data_dir.join(FILE_NAME)
}

fn read_file(data_dir: &Path) -> Result<WorkspaceFile> {
    let path = state_path(data_dir);
    match std::fs::read(&path) {
        Ok(bytes) => {
            let mut value: serde_json::Value = serde_json::from_slice(&bytes)
                .with_context(|| format!("cannot parse {}", path.display()))?;
            migrate_legacy_grid(&mut value);
            serde_json::from_value(value)
                .with_context(|| format!("cannot parse {}", path.display()))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(WorkspaceFile::default()),
        Err(err) => Err(err).with_context(|| format!("cannot read {}", path.display())),
    }
}

/// Workspace files gained a `schema` marker when the grid layout returned.
/// Before that, `"grid"` was the fallback spelling for the fibonacci tiling,
/// so files written without the marker keep meaning fibonacci.
fn migrate_legacy_grid(value: &mut serde_json::Value) {
    if value
        .get("schema")
        .and_then(|schema| schema.as_u64())
        .unwrap_or(0)
        >= SCHEMA_VERSION
    {
        return;
    }
    let Some(workspaces) = value
        .get_mut("workspaces")
        .and_then(|value| value.as_object_mut())
    else {
        return;
    };
    for active in workspaces.values_mut() {
        if active.get("layout").and_then(|layout| layout.as_str()) == Some("grid") {
            active["layout"] = serde_json::Value::String("fibonacci".into());
        }
    }
}

fn write_file(data_dir: &Path, file: &WorkspaceFile) -> Result<()> {
    std::fs::create_dir_all(data_dir)
        .with_context(|| format!("cannot create {}", data_dir.display()))?;
    let path = state_path(data_dir);
    let temp = data_dir.join(format!(".{FILE_NAME}.{}.tmp", std::process::id()));
    let mut value = serde_json::to_value(file).context("cannot encode workspace state")?;
    value["schema"] = serde_json::Value::from(SCHEMA_VERSION);
    let bytes = serde_json::to_vec_pretty(&value).context("cannot encode workspace state")?;
    std::fs::write(&temp, bytes).with_context(|| format!("cannot write {}", temp.display()))?;
    std::fs::rename(&temp, &path).with_context(|| format!("cannot replace {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir() -> PathBuf {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "eix-workspaces-{}-{}-{}",
            std::process::id(),
            eix_core::now_ms(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&path).expect("temp dir");
        path
    }

    #[test]
    fn saves_and_loads_active_sessions_per_workspace() {
        let data = temp_dir();
        let first = ActiveWorkspace {
            sessions: vec!["s1".into(), "s2".into()],
            focused: Some("s2".into()),
            layout: Some(WorkspaceLayout::Tabby),
        };
        let second = ActiveWorkspace {
            sessions: vec!["s3".into()],
            focused: None,
            layout: Some(WorkspaceLayout::Fibonacci),
        };
        save(&data, Path::new("/tmp/eix-workspace-a"), &first).unwrap();
        save(&data, Path::new("/tmp/eix-workspace-b"), &second).unwrap();

        assert_eq!(load(&data, Path::new("/tmp/eix-workspace-a")), first);
        assert_eq!(load(&data, Path::new("/tmp/eix-workspace-b")), second);
        assert_eq!(
            load(&data, Path::new("/tmp/eix-workspace-c")),
            ActiveWorkspace::default()
        );
    }

    #[test]
    fn git_subdirectories_share_the_repository_workspace() {
        let data = temp_dir();
        let repo = temp_dir().join("repo");
        let sub = repo.join("crates").join("app");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(&sub).unwrap();
        let outside = temp_dir().join("outside");
        std::fs::create_dir_all(&outside).unwrap();

        let root_key = key(&repo);
        assert_eq!(key(&sub), root_key);
        assert_ne!(key(&outside), root_key);
        assert_eq!(root(&sub), repo.canonicalize().unwrap());

        let active = ActiveWorkspace {
            sessions: vec!["s1".into()],
            focused: Some("s1".into()),
            layout: Some(WorkspaceLayout::Tabby),
        };
        save(&data, &sub, &active).unwrap();
        assert_eq!(load(&data, &repo), active);
        assert_eq!(load(&data, &sub), active);
        assert_eq!(load(&data, &outside), ActiveWorkspace::default());
        std::fs::remove_dir_all(&data).ok();
        std::fs::remove_dir_all(&repo).ok();
        std::fs::remove_dir_all(&outside).ok();
    }

    #[test]
    fn linked_worktrees_share_the_main_repository_workspace() {
        let main = temp_dir().join("main");
        std::fs::create_dir_all(main.join(".git").join("worktrees").join("feat")).unwrap();
        std::fs::write(main.join(".git/worktrees/feat/commondir"), "../..\n").unwrap();
        let worktree = temp_dir().join("feat");
        std::fs::create_dir_all(worktree.join("src")).unwrap();
        std::fs::write(
            worktree.join(".git"),
            format!("gitdir: {}\n", main.join(".git/worktrees/feat").display()),
        )
        .unwrap();

        assert_eq!(key(&worktree.join("src")), key(&main));
        std::fs::remove_dir_all(&main).ok();
        std::fs::remove_dir_all(&worktree).ok();
    }

    #[test]
    fn submodules_keep_their_own_workspace() {
        let main = temp_dir().join("super");
        std::fs::create_dir_all(main.join(".git").join("modules").join("sub")).unwrap();
        let sub = main.join("sub");
        std::fs::create_dir_all(sub.join("src")).unwrap();
        std::fs::write(sub.join(".git"), "gitdir: ../.git/modules/sub\n").unwrap();

        assert_eq!(key(&sub), key(&sub.join("src")));
        assert_ne!(key(&sub), key(&main));
        std::fs::remove_dir_all(&main).ok();
    }

    #[test]
    fn a_missing_layout_defers_to_the_enabled_list() {
        let active: ActiveWorkspace =
            serde_json::from_str(r#"{"sessions":["s1"],"focused":"s1"}"#).unwrap();
        // No saved layout: the client picks `[layout] enabled[0]` instead of
        // pinning a layout the user may have disabled.
        assert_eq!(active.layout, None);
    }

    #[test]
    fn legacy_grid_layout_loads_as_fibonacci() {
        let data = temp_dir();
        let path = data.join(FILE_NAME);
        std::fs::write(
            &path,
            r#"{"workspaces":{"/tmp/eix-legacy-grid-missing":{"sessions":["s1"],"layout":"grid"}}}"#,
        )
        .unwrap();
        let active = load(&data, Path::new("/tmp/eix-legacy-grid-missing"));
        assert_eq!(active.layout, Some(WorkspaceLayout::Fibonacci));
    }

    #[test]
    fn old_dwindle_layout_loads_as_fibonacci_diagonal() {
        let active: ActiveWorkspace =
            serde_json::from_str(r#"{"sessions":["s1"],"layout":"dwindle"}"#).unwrap();
        assert_eq!(active.layout, Some(WorkspaceLayout::FibonacciDiagonal));
    }

    #[test]
    fn old_main_bottom_layout_loads_as_buttom() {
        let active: ActiveWorkspace =
            serde_json::from_str(r#"{"sessions":["s1"],"layout":"main-bottom"}"#).unwrap();
        assert_eq!(active.layout, Some(WorkspaceLayout::Buttom));
    }

    #[test]
    fn saved_grid_layout_stays_grid() {
        let data = temp_dir();
        let active = ActiveWorkspace {
            sessions: vec!["s1".into()],
            focused: Some("s1".into()),
            layout: Some(WorkspaceLayout::Grid),
        };
        save(&data, Path::new("/tmp/eix-saved-grid-missing"), &active).unwrap();
        let raw = std::fs::read_to_string(data.join(FILE_NAME)).unwrap();
        assert!(raw.contains("\"schema\""), "{raw}");
        assert!(raw.contains("\"grid\""), "{raw}");
        assert_eq!(
            load(&data, Path::new("/tmp/eix-saved-grid-missing")),
            active
        );
    }

    #[test]
    fn hacker_layout_round_trips_through_json() {
        let active = ActiveWorkspace {
            sessions: vec!["s1".into()],
            focused: Some("s1".into()),
            layout: Some(WorkspaceLayout::Hacker),
        };
        let json = serde_json::to_string(&active).unwrap();
        assert!(json.contains("\"hacker\""), "{json}");
        assert_eq!(
            serde_json::from_str::<ActiveWorkspace>(&json).unwrap(),
            active
        );
    }

    #[test]
    fn new_tiling_layouts_round_trip_through_json() {
        for (layout, name) in [
            (WorkspaceLayout::FibonacciDiagonal, "fibonacci-diagonal"),
            (WorkspaceLayout::Grid, "grid"),
            (WorkspaceLayout::StackHori, "stack-hori"),
            (WorkspaceLayout::StackVert, "stack-vert"),
            (WorkspaceLayout::Buttom, "buttom"),
            (WorkspaceLayout::Columns, "columns"),
        ] {
            let active = ActiveWorkspace {
                sessions: vec!["s1".into()],
                focused: Some("s1".into()),
                layout: Some(layout),
            };
            let json = serde_json::to_string(&active).unwrap();
            assert!(json.contains(&format!("\"{name}\"")), "{json}");
            assert_eq!(
                serde_json::from_str::<ActiveWorkspace>(&json).unwrap(),
                active
            );
        }
    }

    #[test]
    fn clearing_removes_only_that_workspace() {
        let data = temp_dir();
        let first = ActiveWorkspace {
            sessions: vec!["s1".into()],
            focused: Some("s1".into()),
            layout: Some(WorkspaceLayout::Fibonacci),
        };
        let second = ActiveWorkspace {
            sessions: vec!["s2".into()],
            focused: None,
            layout: Some(WorkspaceLayout::Horizontal),
        };
        save(&data, Path::new("/tmp/eix-workspace-a"), &first).unwrap();
        save(&data, Path::new("/tmp/eix-workspace-b"), &second).unwrap();

        clear(&data, Path::new("/tmp/eix-workspace-a")).unwrap();
        assert_eq!(
            load(&data, Path::new("/tmp/eix-workspace-a")),
            ActiveWorkspace::default()
        );
        assert_eq!(load(&data, Path::new("/tmp/eix-workspace-b")), second);
    }

    #[test]
    fn empty_sessions_clear_the_workspace_and_drop_a_stale_focus() {
        let data = temp_dir();
        let active = ActiveWorkspace {
            sessions: vec!["s1".into()],
            focused: Some("s1".into()),
            layout: Some(WorkspaceLayout::Tabby),
        };
        save(&data, Path::new("/tmp/eix-workspace-a"), &active).unwrap();
        save(
            &data,
            Path::new("/tmp/eix-workspace-a"),
            &ActiveWorkspace::default(),
        )
        .unwrap();
        assert_eq!(
            load(&data, Path::new("/tmp/eix-workspace-a")),
            ActiveWorkspace::default()
        );

        let mut file = WorkspaceFile::default();
        file.workspaces.insert(
            key(Path::new("/tmp/eix-workspace-a")),
            ActiveWorkspace {
                sessions: vec!["s1".into()],
                focused: Some("missing".into()),
                layout: Some(WorkspaceLayout::Fibonacci),
            },
        );
        write_file(&data, &file).unwrap();
        assert_eq!(load(&data, Path::new("/tmp/eix-workspace-a")).focused, None);
    }
}
