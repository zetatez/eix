//! Project identity shared by the daemon and every frontend.
//!
//! A project is a *belonging* key, not an execution unit: a session still runs
//! in one workspace and one worktree. `sessions.project_id` is nullable, so a
//! session without a project behaves exactly as it did before projects existed.

use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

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

/// One unit of routed work inside a project.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Task {
    pub id: String,
    pub project_id: String,
    pub title: String,
    #[serde(default)]
    pub body: String,
    pub state: TaskState,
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
    /// Tasks sharing this name are the same functional change and never run
    /// concurrently, even when they write different files.
    #[serde(default)]
    pub conflict_group: Option<String>,
    #[serde(default)]
    pub priority: i64,
    #[serde(default)]
    pub attempts: i64,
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
        if self.write_set.is_empty() || other.write_set.is_empty() {
            return false;
        }
        self.write_set.iter().any(|mine| {
            other
                .write_set
                .iter()
                .any(|theirs| mine.path == theirs.path && mine.overlaps(theirs))
        })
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
            session_id: None,
            turn_id: None,
            write_set,
            read_set: Vec::new(),
            conflict_group: group.map(str::to_string),
            priority: 0,
            attempts: 0,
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
        let read = task(Vec::new(), None);
        let write = task(vec![WriteIntent::whole("src/lib.rs")], None);
        assert!(!read.conflicts_with(&write));
        assert!(!write.conflicts_with(&read));

        let grouped_read = task(Vec::new(), Some("feat-login"));
        let grouped_write = task(vec![WriteIntent::whole("src/lib.rs")], Some("feat-login"));
        assert!(grouped_read.conflicts_with(&grouped_write));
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
}
