//! Project identity shared by the daemon and every frontend.
//!
//! A project is a *belonging* key, not an execution unit: a session still runs
//! in one workspace and one worktree. `sessions.project_id` is nullable, so a
//! session without a project behaves exactly as it did before projects existed.

use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

/// Machine-readable conventions a repository states once for every session.
///
/// `.eix/PROJECT.md` carries prose the model reads; this file carries the few
/// facts the daemon itself acts on. Both live under the project root, so a
/// session in a linked worktree gets the same answer as one in the main tree.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ProjectConventions {
    /// Point every session of the project at one `CARGO_TARGET_DIR`, so parallel
    /// worktrees share build artifacts instead of each rebuilding from scratch.
    pub shared_target: bool,
    /// Test command to run for integration in this project. Empty falls back to
    /// the configured detection.
    pub test_command: Option<String>,
    /// Path glob to area label. Used as the default `conflict_group` when a
    /// task's whole write set falls under one area, so two edits in the same
    /// functional area serialize without the coordinator naming a group.
    pub write_owners: std::collections::BTreeMap<String, String>,
}

impl ProjectConventions {
    /// Read `<root>/.eix/project.toml`. A missing or malformed file yields the
    /// defaults: conventions are a convenience, never a reason to fail a turn.
    pub fn load(root: &std::path::Path) -> Self {
        let path = root.join(".eix").join("project.toml");
        let Ok(text) = std::fs::read_to_string(&path) else {
            return Self::default();
        };
        toml::from_str(&text).unwrap_or_else(|err| {
            eprintln!("eix: cannot parse {}: {err}", path.display());
            Self::default()
        })
    }

    /// The area label covering `path`, when every pattern that matches agrees.
    ///
    /// Two owners claiming one path is ambiguous, so it returns `None` rather
    /// than picking one: a wrong group would serialize unrelated work.
    pub fn owner_of(&self, path: &std::path::Path) -> Option<&str> {
        let path = path.to_string_lossy();
        let mut found: Option<&str> = None;
        for (pattern, owner) in &self.write_owners {
            if glob_matches(pattern, &path) {
                match found {
                    Some(existing) if existing != owner => return None,
                    _ => found = Some(owner.as_str()),
                }
            }
        }
        found
    }

    /// The single area label a task's write set falls under, if any.
    pub fn shared_area(&self, write_set: &[WriteIntent]) -> Option<String> {
        let mut area: Option<&str> = None;
        for intent in write_set {
            let owner = self.owner_of(&intent.path)?;
            match area {
                Some(existing) if existing != owner => return None,
                _ => area = Some(owner),
            }
        }
        area.map(str::to_string)
    }
}

/// Minimal glob support for `write_owners`: `*` matches within one path segment,
/// `**` matches across segments, everything else is literal.
///
/// A dedicated crate would be the right call if patterns grew more complex, but
/// these are hand-written directory prefixes and the whole matcher fits in a few
/// lines, with no dependency for the daemon to audit.
fn glob_matches(pattern: &str, path: &str) -> bool {
    fn walk(pattern: &[u8], path: &[u8]) -> bool {
        match pattern.split_first() {
            None => path.is_empty(),
            Some((b'*', rest)) if rest.first() == Some(&b'*') => {
                // `**` spans separators.
                let rest = &rest[1..];
                let rest = rest.strip_prefix(b"/").unwrap_or(rest);
                walk(rest, path)
                    || (!rest.is_empty() || !path.is_empty())
                        && path
                            .iter()
                            .enumerate()
                            .any(|(index, _)| walk(rest, &path[index + 1..]))
            }
            Some((b'*', rest)) => {
                // `*` stops at a separator.
                walk(rest, path)
                    || path
                        .iter()
                        .take_while(|byte| **byte != b'/')
                        .enumerate()
                        .any(|(index, _)| walk(rest, &path[index + 1..]))
            }
            Some((byte, rest)) => match path.split_first() {
                Some((next, path_rest)) if next == byte => walk(rest, path_rest),
                _ => false,
            },
        }
    }
    walk(pattern.as_bytes(), path.as_bytes())
}

/// One row of `projects`.
///
/// `root` is the main work tree of a repository, so every linked worktree and
/// every subdirectory of that repository belongs to the same project. For a
/// directory that is not in a repository the root is the directory itself, and
/// nothing is searched above it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Project {
    pub id: String,
    pub root: String,
    /// `git` or `dir`. Cosmetic; `root` is authoritative.
    pub kind: String,
    pub name: String,
    /// Session in charge of coordination, once one exists.
    #[serde(default)]
    pub coordinator_id: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

/// What a task expects to touch in the workspace.
///
/// `ranges` is what makes "same file, different function" parallelizable: when
/// both sides know their line ranges and those ranges do not overlap, the two
/// edits cannot observe each other's intermediate state. `None` means the whole
/// file is in play, which conflicts with every other range in that file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WriteIntent {
    pub path: PathBuf,
    /// Inclusive line ranges, 1-based. `None` = whole file, unknown = conflict.
    #[serde(default)]
    pub ranges: Option<Vec<(u32, u32)>>,
}

impl WriteIntent {
    pub fn whole(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            ranges: None,
        }
    }

    /// Whether two intents for the same path overlap. Unknown ranges conflict:
    /// guessing would let two writers into the same bytes.
    fn overlaps(&self, other: &Self) -> bool {
        match (&self.ranges, &other.ranges) {
            (Some(mine), Some(theirs)) => mine
                .iter()
                .any(|a| theirs.iter().any(|b| a.0 <= b.1 && b.0 <= a.1)),
            // Either side is the whole file, or did not declare ranges.
            _ => true,
        }
    }
}

/// One session considered for a task, with the facts routing ranks on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouteCandidate {
    pub session_id: String,
    /// Already running another task. Dispatching here would queue behind it.
    pub busy: bool,
    /// Paths this session edited before, best-first position encoded as a
    /// higher-is-better score.
    pub affinity: i64,
    /// How much of the task's read set this session already touched, i.e. how
    /// warm its context is.
    pub locality: i64,
    /// Running tasks on this session.
    pub load: i64,
}

/// Total order for dispatch: idle before busy, then affinity, locality, load,
/// and finally the session id so the result never depends on hash order.
///
/// "Idle first" is the important one: handing work to a busy session when an
/// idle one exists only delays the task behind an unrelated turn, even when the
/// write sets are disjoint.
pub fn rank_candidates(mut candidates: Vec<RouteCandidate>) -> Vec<RouteCandidate> {
    candidates.sort_by(|a, b| {
        a.busy
            .cmp(&b.busy)
            .then(b.affinity.cmp(&a.affinity))
            .then(b.locality.cmp(&a.locality))
            .then(a.load.cmp(&b.load))
            .then(a.session_id.cmp(&b.session_id))
    });
    candidates
}

/// Lifecycle of one dispatched task.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TaskState {
    #[default]
    Queued,
    Running,
    Done,
    Failed,
    Cancelled,
}

impl TaskState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Done => "done",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    /// Whether the task no longer holds its leases.
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Done | Self::Failed | Self::Cancelled)
    }
}

impl FromStr for TaskState {
    type Err = ();

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim().to_ascii_lowercase().as_str() {
            "queued" => Ok(Self::Queued),
            "running" => Ok(Self::Running),
            "done" => Ok(Self::Done),
            "failed" => Ok(Self::Failed),
            "cancelled" => Ok(Self::Cancelled),
            _ => Err(()),
        }
    }
}

impl fmt::Display for TaskState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Where a task's permission mode came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModeSource {
    /// Nothing named a mode, so the daemon default applies.
    #[default]
    Default,
    /// The task or its creator named a mode explicitly.
    Explicit,
    /// Copied from the coordinator session that dispatched the task.
    Inherited,
}

impl ModeSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Explicit => "explicit",
            Self::Inherited => "inherited",
        }
    }
}

impl FromStr for ModeSource {
    type Err = ();

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Ok(match value {
            "explicit" => Self::Explicit,
            "inherited" => Self::Inherited,
            "default" => Self::Default,
            _ => return Err(()),
        })
    }
}

/// Resolve the mode a new task runs under.
///
/// `coordinator` is the dispatching session's effective mode, `None` when the
/// project has no coordinator (a task created by hand). An explicit request
/// may narrow that ceiling but never widen it, which is what keeps a nested
/// dispatch from escalating past its parent.
pub fn resolve_task_mode(
    coordinator: Option<crate::SessionMode>,
    requested: Option<crate::SessionMode>,
) -> Result<(crate::SessionMode, ModeSource), String> {
    let ceiling = coordinator.unwrap_or_default();
    match requested {
        Some(requested) => {
            if !ceiling.covers(requested) {
                return Err(format!(
                    "task requests {} but the coordinator session runs in {}; \
                     a dispatched task may narrow the mode, never widen it",
                    requested.as_str(),
                    ceiling.as_str()
                ));
            }
            Ok((requested, ModeSource::Explicit))
        }
        None => match coordinator {
            Some(mode) => Ok((mode, ModeSource::Inherited)),
            None => Ok((ceiling, ModeSource::Default)),
        },
    }
}

/// One unit of routed work inside a project.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Task {
    pub id: String,
    pub project_id: String,
    pub title: String,
    #[serde(default)]
    pub body: String,
    pub state: TaskState,
    /// The permission mode this task runs under, resolved once at creation.
    ///
    /// Persisted rather than recomputed so a later change to the coordinator's
    /// mode cannot alter a task that is already queued or running.
    #[serde(default)]
    pub mode: crate::SessionMode,
    /// Where `mode` came from, so the board can explain it.
    #[serde(default)]
    pub mode_source: ModeSource,
    /// How many times a daemon restart has re-queued this task. Kept apart from
    /// `attempts`, which counts worker turns, so a restart that keeps dying
    /// cannot hide behind the turn counter.
    #[serde(default)]
    pub resumes: u32,
    /// Why the last restart touched this task, shown on the board so a reader
    /// can see the work ran more than once.
    #[serde(default)]
    pub resume_note: Option<String>,
    /// Session the task was dispatched to; `None` while queued.
    #[serde(default)]
    pub session_id: Option<String>,
    /// Turn the dispatched prompt actually started. `None` while the dispatch
    /// waits behind the session's current turn, so the turn that is finishing
    /// does not mark a task that has not run yet.
    #[serde(default)]
    pub turn_id: Option<String>,
    #[serde(default)]
    pub write_set: Vec<WriteIntent>,
    #[serde(default)]
    pub read_set: Vec<PathBuf>,
    /// Commands that prove the work: tests, linters, builds. The worker is told
    /// to run them and report their exit status; routing uses them to decide
    /// whether the task is a pure read.
    #[serde(default)]
    pub commands: Vec<String>,
    /// Tasks that must finish before this one may start. A dependency that
    /// never reaches `Done` keeps the task queued rather than guessing.
    #[serde(default)]
    pub depends_on: Vec<String>,
    /// Reads and never writes.
    ///
    /// Derived from the declared commands rather than taken on trust: a task
    /// that declares no write set but hands over a mutating command is a writer
    /// whose target is unknown, and an unknown writer conflicts with everything.
    #[serde(default)]
    pub read_only: bool,
    /// Tasks sharing this name are the same functional change and never run
    /// concurrently, even when they write different files.
    #[serde(default)]
    pub conflict_group: Option<String>,
    #[serde(default)]
    pub priority: i64,
    /// Queued work the daemon may dispatch on its own when a worker becomes
    /// free. `spawn_task` sets it; `task.create` leaves it false so a client
    /// that wants a manual queue keeps it.
    #[serde(default)]
    pub auto_dispatch: bool,
    #[serde(default)]
    pub attempts: i64,
    /// Sessions this task already failed in.
    ///
    /// A requeued task must not return to the session that just failed it:
    /// otherwise routing retries the same wall with the same context and burns
    /// every attempt the same way. Cleared when the task is dispatched with an
    /// explicit session, which is the user overriding that judgement.
    #[serde(default)]
    pub excluded_sessions: Vec<String>,
    /// The worker's final report for the last attempt: what changed and what it
    /// verified. `None` until a turn has finished the task.
    #[serde(default)]
    pub result_summary: Option<String>,
    /// Why routing cannot dispatch this task right now (no worker, every
    /// worker already failed it). Cleared on the next successful dispatch.
    #[serde(default)]
    pub blocked_reason: Option<String>,
    pub created_at: i64,
    #[serde(default)]
    pub started_at: Option<i64>,
    #[serde(default)]
    pub finished_at: Option<i64>,
}

impl Task {
    /// Whether the two tasks must be serialized.
    ///
    /// The order is deliberate: an explicit same-functional-need group wins
    /// over everything, including read-only tasks, because those must observe
    /// the finished change rather than a half-applied one. Otherwise only write
    /// sets are compared, so a read-only task conflicts with nothing.
    pub fn conflicts_with(&self, other: &Self) -> bool {
        if let (Some(mine), Some(theirs)) = (&self.conflict_group, &other.conflict_group) {
            if mine == theirs {
                return true;
            }
        }
        // A pure read observes nothing and changes nothing, so it can run
        // beside any writer. This is what the command classifier buys: a task
        // that only greps does not queue behind an edit.
        if self.read_only || other.read_only {
            return false;
        }
        // A writer with no declared paths could touch anything, so it conflicts
        // with every other writer instead of quietly running in parallel.
        if self.write_set.is_empty() || other.write_set.is_empty() {
            return true;
        }
        self.write_set.iter().any(|mine| {
            other
                .write_set
                .iter()
                .any(|theirs| mine.path == theirs.path && mine.overlaps(theirs))
        })
    }

    /// Whether a task reads and never writes.
    ///
    /// A declared write set always makes it a writer. Otherwise every command it
    /// will run must be proven read-only by the risk classifier; a command list
    /// that cannot be proven, or an empty one, is treated as a writer because
    /// the caller did not say enough to rule writes out.
    pub fn is_read_only_task(
        write_set: &[WriteIntent],
        commands: &[String],
        cwd: &std::path::Path,
    ) -> bool {
        if !write_set.is_empty() || commands.is_empty() {
            return false;
        }
        commands
            .iter()
            .all(|command| crate::risk::assess_command(command, cwd).is_read_only())
    }
}

/// How a session relates to its project. A coordinator routes work to other
/// sessions and reports back; it is never a target for routing itself.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProjectRole {
    #[default]
    Worker,
    Coordinator,
}

impl ProjectRole {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Worker => "worker",
            Self::Coordinator => "coordinator",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Worker => "worker",
            Self::Coordinator => "coordinator",
        }
    }
}

impl FromStr for ProjectRole {
    type Err = ();

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim().to_ascii_lowercase().as_str() {
            "worker" | "" => Ok(Self::Worker),
            "coordinator" => Ok(Self::Coordinator),
            _ => Err(()),
        }
    }
}

impl fmt::Display for ProjectRole {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roles_round_trip_and_unknown_values_fall_back_to_worker() {
        for role in [ProjectRole::Worker, ProjectRole::Coordinator] {
            assert_eq!(role.as_str().parse::<ProjectRole>().unwrap(), role);
        }
        assert_eq!("".parse::<ProjectRole>().unwrap(), ProjectRole::Worker);
        assert!("Coordinator".parse::<ProjectRole>().unwrap() == ProjectRole::Coordinator);
        assert!("owner".parse::<ProjectRole>().is_err());
        assert_eq!(ProjectRole::default(), ProjectRole::Worker);
    }

    fn task(write_set: Vec<WriteIntent>, group: Option<&str>) -> Task {
        Task {
            id: "t".into(),
            project_id: "p".into(),
            title: "t".into(),
            body: String::new(),
            state: TaskState::Queued,
            mode: crate::SessionMode::Build,
            mode_source: ModeSource::Default,
            resumes: 0,
            resume_note: None,
            session_id: None,
            turn_id: None,
            write_set,
            read_set: Vec::new(),
            commands: Vec::new(),
            depends_on: Vec::new(),
            read_only: false,
            conflict_group: group.map(str::to_string),
            priority: 0,
            auto_dispatch: false,
            attempts: 0,
            excluded_sessions: Vec::new(),
            result_summary: None,
            blocked_reason: None,
            created_at: 0,
            started_at: None,
            finished_at: None,
        }
    }

    fn ranged(path: &str, range: (u32, u32)) -> WriteIntent {
        WriteIntent {
            path: PathBuf::from(path),
            ranges: Some(vec![range]),
        }
    }

    #[test]
    fn different_files_never_conflict() {
        let a = task(vec![WriteIntent::whole("src/a.rs")], None);
        let b = task(vec![WriteIntent::whole("src/b.rs")], None);
        assert!(!a.conflicts_with(&b));
        assert!(!b.conflicts_with(&a));
    }

    #[test]
    fn same_file_different_ranges_may_run_in_parallel() {
        let a = task(vec![ranged("src/lib.rs", (10, 20))], None);
        let b = task(vec![ranged("src/lib.rs", (40, 60))], None);
        assert!(
            !a.conflicts_with(&b),
            "different functions must not serialize"
        );
        // Touching one line inside the other range is still a conflict.
        let touching = task(vec![ranged("src/lib.rs", (20, 30))], None);
        assert!(a.conflicts_with(&touching));
    }

    #[test]
    fn unknown_ranges_and_whole_files_conflict() {
        let whole = task(vec![WriteIntent::whole("src/lib.rs")], None);
        let ranged_task = task(vec![ranged("src/lib.rs", (10, 20))], None);
        assert!(whole.conflicts_with(&ranged_task));
        let unknown = task(
            vec![WriteIntent {
                path: PathBuf::from("src/lib.rs"),
                ranges: None,
            }],
            None,
        );
        assert!(unknown.conflicts_with(&ranged_task));
    }

    #[test]
    fn one_functional_change_serializes_even_across_files() {
        let a = task(vec![WriteIntent::whole("src/api.rs")], Some("feat-login"));
        let b = task(
            vec![WriteIntent::whole("docs/login.md")],
            Some("feat-login"),
        );
        assert!(
            a.conflicts_with(&b),
            "same need must observe a finished change"
        );

        // A different group, or no group, falls back to the write set.
        let other = task(
            vec![WriteIntent::whole("docs/login.md")],
            Some("feat-logout"),
        );
        assert!(!a.conflicts_with(&other));
    }

    #[test]
    fn a_read_only_task_conflicts_with_nothing_but_a_shared_group() {
        let mut read = task(Vec::new(), None);
        read.read_only = true;
        let write = task(vec![WriteIntent::whole("src/lib.rs")], None);
        assert!(!read.conflicts_with(&write));
        assert!(!write.conflicts_with(&read));

        let mut grouped_read = task(Vec::new(), Some("feat-login"));
        grouped_read.read_only = true;
        let grouped_write = task(vec![WriteIntent::whole("src/lib.rs")], Some("feat-login"));
        assert!(grouped_read.conflicts_with(&grouped_write));
    }

    #[test]
    fn an_unproven_writer_conflicts_with_every_writer() {
        // No write set and no proof from the commands: the task might touch
        // anything, so it must not run beside another writer.
        let unknown = task(Vec::new(), None);
        let write = task(vec![WriteIntent::whole("src/lib.rs")], None);
        assert!(unknown.conflicts_with(&write));
        assert!(write.conflicts_with(&unknown));
        // Two pure reads never conflict, even with no write set on either.
        let mut first = task(Vec::new(), None);
        first.read_only = true;
        let mut second = task(Vec::new(), None);
        second.read_only = true;
        assert!(!first.conflicts_with(&second));
    }

    #[test]
    fn read_only_is_proven_from_the_commands() {
        let cwd = std::path::Path::new("/tmp/eix-task-read-only");
        let reads = vec!["grep -rn TODO src".to_string(), "rg -n fn core".to_string()];
        assert!(Task::is_read_only_task(&[], &reads, cwd));

        // A declared write set always wins.
        let writes = vec![WriteIntent::whole("src/lib.rs")];
        assert!(!Task::is_read_only_task(&writes, &reads, cwd));

        // One mutating command makes the whole task a writer.
        let mixed = vec![
            "rg -n TODO src".to_string(),
            "sed -i 's/a/b/' src/lib.rs".to_string(),
        ];
        assert!(!Task::is_read_only_task(&[], &mixed, cwd));

        // Nothing declared is nothing proven.
        assert!(!Task::is_read_only_task(&[], &[], cwd));
    }

    #[test]
    fn project_conventions_parse_and_match_areas() {
        let root = std::env::temp_dir().join(format!(
            "eix-conventions-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(root.join(".eix")).unwrap();
        std::fs::write(
            root.join(".eix/project.toml"),
            r#"
shared_target = true
test_command = "cargo test --workspace"

[write_owners]
"src/api/**" = "api"
"docs/*.md" = "docs"
"#,
        )
        .unwrap();

        let conventions = ProjectConventions::load(&root);
        assert!(conventions.shared_target);
        assert_eq!(
            conventions.test_command.as_deref(),
            Some("cargo test --workspace")
        );

        // `**` spans separators, `*` stops at one.
        assert_eq!(
            conventions.owner_of(std::path::Path::new("src/api/handlers/user.rs")),
            Some("api")
        );
        assert_eq!(
            conventions.owner_of(std::path::Path::new("docs/usage.md")),
            Some("docs")
        );
        assert_eq!(
            conventions.owner_of(std::path::Path::new("docs/nested/usage.md")),
            None,
            "`*` must not cross a separator"
        );
        assert_eq!(
            conventions.owner_of(std::path::Path::new("src/main.rs")),
            None
        );

        // One area across the whole write set becomes the default group; a set
        // spanning two areas stays ungrouped rather than serializing them.
        let api_only = vec![
            WriteIntent::whole("src/api/a.rs"),
            WriteIntent::whole("src/api/b.rs"),
        ];
        assert_eq!(conventions.shared_area(&api_only).as_deref(), Some("api"));
        let mixed = vec![
            WriteIntent::whole("src/api/a.rs"),
            WriteIntent::whole("docs/usage.md"),
        ];
        assert_eq!(conventions.shared_area(&mixed), None);
        // A path outside every pattern makes the whole set ungrouped.
        let partial = vec![
            WriteIntent::whole("src/api/a.rs"),
            WriteIntent::whole("src/main.rs"),
        ];
        assert_eq!(conventions.shared_area(&partial), None);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_missing_or_broken_conventions_file_falls_back_to_defaults() {
        // Conventions are a convenience; a typo must never fail a turn.
        let missing = std::env::temp_dir().join("eix-conventions-missing");
        let conventions = ProjectConventions::load(&missing);
        assert!(!conventions.shared_target);
        assert!(conventions.test_command.is_none());
        assert!(conventions.write_owners.is_empty());
        assert_eq!(
            conventions.shared_area(&[WriteIntent::whole("src/a.rs")]),
            None
        );
    }

    fn candidate(id: &str, busy: bool, affinity: i64, locality: i64, load: i64) -> RouteCandidate {
        RouteCandidate {
            session_id: id.into(),
            busy,
            affinity,
            locality,
            load,
        }
    }

    fn ids(ranked: &[RouteCandidate]) -> Vec<&str> {
        ranked.iter().map(|row| row.session_id.as_str()).collect()
    }

    #[test]
    fn an_idle_session_always_wins_over_a_busy_one() {
        // The busy session knows the files better, but dispatching there would
        // queue the task behind an unrelated turn.
        let ranked = rank_candidates(vec![
            candidate("busy-expert", true, 10, 10, 1),
            candidate("idle-newcomer", false, 0, 0, 0),
        ]);
        assert_eq!(ids(&ranked), vec!["idle-newcomer", "busy-expert"]);
    }

    #[test]
    fn ties_break_on_affinity_then_locality_then_load_then_id() {
        let ranked = rank_candidates(vec![
            candidate("d", false, 0, 0, 5),
            candidate("c", false, 0, 0, 2),
            candidate("b", false, 0, 3, 9),
            candidate("a", false, 4, 0, 9),
            candidate("b2", false, 0, 3, 9),
        ]);
        // Affinity first (`a`), then locality (`b`/`b2`), then load (`c` before
        // `d`), and identical rows fall back to the id so the order is stable.
        assert_eq!(ids(&ranked), vec!["a", "b", "b2", "c", "d"]);
    }

    #[test]
    fn routing_is_deterministic_regardless_of_input_order() {
        let rows = vec![
            candidate("s3", false, 1, 0, 3),
            candidate("s1", false, 1, 2, 1),
            candidate("s2", true, 0, 0, 0),
        ];
        let mut reversed = rows.clone();
        reversed.reverse();
        assert_eq!(rank_candidates(rows), rank_candidates(reversed));
    }

    #[test]
    fn a_task_with_no_coordinator_and_no_mode_takes_the_default() {
        let (mode, source) = resolve_task_mode(None, None).unwrap();
        assert_eq!(mode, crate::SessionMode::Full);
        assert_eq!(source, ModeSource::Default);
    }

    #[test]
    fn an_explicit_mode_is_kept_and_marked_explicit() {
        let (mode, source) = resolve_task_mode(
            Some(crate::SessionMode::Full),
            Some(crate::SessionMode::Plan),
        )
        .unwrap();
        assert_eq!(mode, crate::SessionMode::Plan);
        assert_eq!(source, ModeSource::Explicit);
    }

    #[test]
    fn a_task_inherits_the_coordinator_mode_when_none_is_named() {
        let (mode, source) = resolve_task_mode(Some(crate::SessionMode::Full), None).unwrap();
        assert_eq!(mode, crate::SessionMode::Full);
        assert_eq!(source, ModeSource::Inherited);

        // The narrowest real mode is inherited too, rather than widening to the
        // daemon default.
        let (mode, source) = resolve_task_mode(Some(crate::SessionMode::Chat), None).unwrap();
        assert_eq!(mode, crate::SessionMode::Chat);
        assert_eq!(source, ModeSource::Inherited);
    }

    #[test]
    fn a_nested_task_may_narrow_but_never_widen() {
        // Narrower than the parent: allowed.
        let (mode, source) = resolve_task_mode(
            Some(crate::SessionMode::Build),
            Some(crate::SessionMode::Plan),
        )
        .unwrap();
        assert_eq!(mode, crate::SessionMode::Plan);
        assert_eq!(source, ModeSource::Explicit);

        // Equal to the parent: allowed.
        let (mode, _) = resolve_task_mode(
            Some(crate::SessionMode::Build),
            Some(crate::SessionMode::Build),
        )
        .unwrap();
        assert_eq!(mode, crate::SessionMode::Build);

        // Wider than the parent: refused with a message naming both modes.
        let err = resolve_task_mode(
            Some(crate::SessionMode::Plan),
            Some(crate::SessionMode::Full),
        )
        .expect_err("widening must be refused");
        assert!(err.contains("full"), "{err}");
        assert!(err.contains("plan"), "{err}");
        assert!(err.contains("never widen"), "{err}");
    }

    #[test]
    fn mode_source_round_trips_through_its_storage_name() {
        for source in [
            ModeSource::Default,
            ModeSource::Explicit,
            ModeSource::Inherited,
        ] {
            assert_eq!(source.as_str().parse::<ModeSource>(), Ok(source));
        }
        assert!("other".parse::<ModeSource>().is_err());
    }
}
