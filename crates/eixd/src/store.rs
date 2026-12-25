//! SQLite-backed session registry and append-only event log.
//!
//! For Phase 0 the log is the database: messages are projected from
//! `user_message` / `assistant_message` events, so fork can copy a prefix
//! without re-parsing events.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use eix_core::{
    now_ms, Event, EventKind, Goal, GoalStatus, IntegrationState, IntegrationStatus,
    InterruptPolicy, ModeSource, NameSource, Project, ProjectRole, Schedule, Session, SessionMode,
    SessionStatus, Task, TaskState, WriteIntent,
};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension, Row};
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use uuid::Uuid;

/// Per-plugin storage is bounded so a buggy or untrusted plugin cannot fill
/// the daemon's database. Row and byte limits are enforced by `plugin_kv_set`.
pub const MAX_PLUGIN_STORAGE_ROWS: i64 = 10_000;
pub const MAX_PLUGIN_STORAGE_BYTES: i64 = 16 * 1024 * 1024;

/// Longest goal objective the store accepts, in characters. Sized for a full
/// task statement while keeping one row bounded; `memory` notes are capped at
/// 6 000 by `DEFAULT_MAX_MEMORY_CHARS`.
pub const MAX_GOAL_OBJECTIVE_CHARS: usize = 4_000;

/// WAL frames SQLite may append before an automatic checkpoint. Raised from the
/// 1000-page default so a turn's single commit fills it later; the idle timer
/// checkpoints with `PASSIVE` in the meantime.
const WAL_AUTOCHECKPOINT_PAGES: i32 = 2_000;
/// Cached prepared statements per connection. Every hot-path SQL string is a
/// fixed literal, so this only has to cover the handful the daemon reuses.
const PREPARED_CACHE: usize = 32;
/// Read-only connections opened per file-backed store. WAL readers do not
/// block the writer, and separate connections let concurrent SELECTs run in
/// parallel instead of serializing behind one mutex.
const READ_POOL_SIZE: usize = 4;

pub struct Store {
    conn: Mutex<Connection>,
    /// Pool of read-only connections. WAL lets each one observe committed
    /// writes without waiting for the writer lock, and separate connections
    /// let two SELECTs run in parallel instead of serializing behind one
    /// mutex. Empty for in-memory test databases, which are private to one
    /// connection.
    readers: Vec<Mutex<Connection>>,
    /// Write transactions started on the writer connection. Tests assert that
    /// one call chain commits once instead of once per event.
    write_begins: AtomicUsize,
    /// Test-only fault injection: the next N commits fail and roll back.
    #[cfg(test)]
    fail_commits: AtomicUsize,
    /// `prepare_cached` requests issued by the batch writer. A batch of any
    /// size must issue the same few, so a prepare that drifts back inside the
    /// per-event loop shows up as growth.
    prepare_requests: AtomicUsize,
    /// Rotating index into `readers`, so consecutive reads spread over the
    /// pool instead of all contending for slot 0.
    reader_next: AtomicUsize,
    /// Serializes queued-prompt mutations in call order. `spawn_blocking`
    /// tasks can start out of order, so the async wrappers take this fair
    /// FIFO lock before hopping to the blocking pool: position allocation and
    /// inserts then commit in the order the daemon received them.
    queue_lock: Arc<tokio::sync::Mutex<()>>,
    /// Identity of this process's store, used to pause goals armed by an
    /// earlier daemon after a restart.
    boot_id: String,
}

fn row_to_task(row: &Row<'_>) -> rusqlite::Result<Task> {
    let state_text: String = row.get(4)?;
    let state = state_text.parse::<TaskState>().map_err(|_| {
        rusqlite::Error::FromSqlConversionFailure(
            4,
            rusqlite::types::Type::Text,
            format!("unknown task state {state_text:?}").into(),
        )
    })?;
    let write_set: String = row.get(6)?;
    let read_set: String = row.get(7)?;
    let excluded: String = row.get(16)?;
    let commands: String = row.get(20)?;
    let depends_on: String = row.get(21)?;
    // A missing or unknown value falls back to the daemon default rather than
    // widening or hiding the task.
    let mode_text: Option<String> = row.get(22).ok();
    Ok(Task {
        id: row.get(0)?,
        project_id: row.get(1)?,
        title: row.get(2)?,
        body: row.get(3)?,
        state,
        session_id: row.get(5)?,
        // A hand-edited row must not make the daemon fail to list tasks.
        write_set: serde_json::from_str::<Vec<WriteIntent>>(&write_set).unwrap_or_default(),
        read_set: serde_json::from_str::<Vec<PathBuf>>(&read_set).unwrap_or_default(),
        commands: serde_json::from_str::<Vec<String>>(&commands).unwrap_or_default(),
        depends_on: serde_json::from_str::<Vec<String>>(&depends_on).unwrap_or_default(),
        conflict_group: row.get(8)?,
        priority: row.get(9)?,
        attempts: row.get(10)?,
        created_at: row.get(11)?,
        started_at: row.get(12)?,
        finished_at: row.get(13)?,
        turn_id: row.get(14)?,
        read_only: row.get::<_, i64>(15)? != 0,
        // A damaged value degrades to "no exclusions" rather than hiding the
        // task from the board entirely.
        excluded_sessions: serde_json::from_str::<Vec<String>>(&excluded).unwrap_or_default(),
        result_summary: row.get(17)?,
        blocked_reason: row.get(18)?,
        auto_dispatch: row.get::<_, i64>(19)? != 0,
        mode: mode_text
            .as_deref()
            .and_then(|text| text.parse::<SessionMode>().ok())
            .unwrap_or_default(),
        mode_source: row
            .get::<_, Option<String>>(23)
            .ok()
            .flatten()
            .and_then(|text| text.parse::<ModeSource>().ok())
            .unwrap_or_default(),
        resumes: row.get::<_, i64>(24).unwrap_or(0).max(0) as u32,
        resume_note: row.get(25).ok().flatten(),
    })
}

fn row_to_project(row: &Row<'_>) -> rusqlite::Result<Project> {
    Ok(Project {
        id: row.get(0)?,
        root: row.get(1)?,
        kind: row.get(2)?,
        name: row.get(3)?,
        coordinator_id: row.get(4)?,
        created_at: row.get(5)?,
        updated_at: row.get(6)?,
    })
}

/// Stable short id derived from the canonical root. Deriving it from the root
/// keeps ids identical across databases and daemon restarts, which makes them
/// safe to put in logs and URLs; the `UNIQUE` root constraint still decides
/// identity.
fn project_id_for(root: &str) -> String {
    let digest = Sha256::digest(root.as_bytes());
    let hex: String = digest
        .iter()
        .take(6)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("prj_{hex}")
}

#[derive(Debug, Clone, Default)]
pub struct StoreStats {
    pub sessions: usize,
    pub archived_sessions: usize,
    pub running_sessions: usize,
    pub events: usize,
    pub db_bytes: u64,
}

/// Capability level carried by a paired credential. Levels nest: `Approve`
/// implies `Submit`, which implies `Read`. `Full` is the trusted owner level.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum TokenScope {
    Read,
    Submit,
    Approve,
    Full,
}

impl TokenScope {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "read" | "read-only" | "read_only" => Some(Self::Read),
            "submit" | "write" => Some(Self::Submit),
            "approve" | "approval" => Some(Self::Approve),
            "full" | "admin" => Some(Self::Full),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Submit => "submit",
            Self::Approve => "approve",
            Self::Full => "full",
        }
    }

    /// Whether a credential holding `self` may perform an operation that needs
    /// `needed`.
    pub fn allows(self, needed: Self) -> bool {
        self >= needed
    }

    /// Rows written by this version always hold a known value; anything else
    /// (a hand-edited database) keeps the historical, unrestricted behavior.
    fn from_db(value: &str) -> Self {
        Self::parse(value).unwrap_or(Self::Full)
    }
}

/// A long-lived credential minted by pairing. Only the hash is stored; the
/// plaintext token is shown once and then lives with the client.
#[derive(Debug, Clone, Serialize)]
pub struct ClientToken {
    pub id: String,
    pub name: String,
    pub scope: TokenScope,
    pub created_at: i64,
    pub last_used_at: Option<i64>,
    pub revoked: bool,
}

/// A browser share for one session. The password hash is salted so two shares
/// with the same password do not share a lookup value; the plaintext is never
/// stored.
#[derive(Debug, Clone, Serialize)]
pub struct ShareRecord {
    pub id: String,
    pub session_id: String,
    pub password_hash: String,
    pub password_salt: String,
    pub created_at: i64,
    pub last_used_at: Option<i64>,
    pub revoked: bool,
}

impl Store {
    /// Recover the connection after a panic instead of poisoning every later
    /// query. A transaction is rolled back when its guard drops, so the
    /// recovered connection is still usable.
    fn conn(&self) -> MutexGuard<'_, Connection> {
        self.conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Read-only queries. Rotates across the reader pool with an atomic index
    /// so concurrent SELECTs use different connections. Falls back to the
    /// writer for in-memory databases.
    fn read_conn(&self) -> MutexGuard<'_, Connection> {
        if self.readers.is_empty() {
            return self.conn();
        }
        let index = self.reader_next.fetch_add(1, Ordering::Relaxed) % self.readers.len();
        self.readers[index]
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("cannot create data dir {}", parent.display()))?;
        }
        let conn = Connection::open(path)
            .with_context(|| format!("cannot open database {}", path.display()))?;
        let mut store = Self::init(conn)?;
        // Opened after `init` so the schema/WAL settings already exist. Read
        // only: a SELECT that accidentally writes fails loudly instead of
        // silently racing the writer. One connection per reader slot so a long
        // SELECT does not block another session's SELECT.
        let mut readers = Vec::with_capacity(READ_POOL_SIZE);
        for _ in 0..READ_POOL_SIZE {
            let reader = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
                .with_context(|| format!("cannot open database for reading {}", path.display()))?;
            reader.busy_timeout(Duration::from_secs(5))?;
            readers.push(Mutex::new(reader));
        }
        store.readers = readers;
        Ok(store)
    }

    #[cfg(test)]
    pub fn in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        // WAL + NORMAL avoids an fsync per appended event. A power loss can
        // drop the newest transaction, but the database stays consistent and
        // the daemon can rebuild any unflushed runtime state from the log.
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        // Checkpoint explicitly (PASSIVE, from the idle timer) instead of on
        // the write path. 1000 pages is SQLite's default; a daemon that appends
        // a turn's events in one transaction can afford a larger window.
        conn.pragma_update(None, "wal_autocheckpoint", WAL_AUTOCHECKPOINT_PAGES)?;
        // Turn writes are a handful of statements on four SQL strings; a cache
        // this small still holds every one of them.
        conn.set_prepared_statement_cache_capacity(PREPARED_CACHE);
        conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS sessions (
                id         TEXT PRIMARY KEY,
                name       TEXT NOT NULL,
                cwd        TEXT NOT NULL,
                status     TEXT NOT NULL,
                model      TEXT,
                plan_model TEXT,
                parent_id  TEXT,
                forked_from_seq INTEGER,
                worktree   TEXT,
                origin     TEXT NOT NULL DEFAULT 'user',
                mode       TEXT NOT NULL DEFAULT 'build',
                agent      TEXT,
                archived   INTEGER NOT NULL DEFAULT 0,
                created_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL,
                -- Last time a client opened this session. Retention reads this
                -- instead of `updated_at`, which a background scheduler can
                -- bump long after the user stopped caring about the session.
                last_access_at INTEGER NOT NULL DEFAULT 0
            );

            CREATE TABLE IF NOT EXISTS events (
                session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
                seq        INTEGER NOT NULL,
                ts         INTEGER NOT NULL,
                kind       TEXT NOT NULL,
                payload    TEXT NOT NULL,
                undone     INTEGER NOT NULL DEFAULT 0,
                PRIMARY KEY (session_id, seq)
            );

            CREATE INDEX IF NOT EXISTS events_session_seq ON events(session_id, seq);
            -- Timeline only needs user messages; keep that scan at the tail.
            CREATE INDEX IF NOT EXISTS events_session_kind_seq
                ON events(session_id, kind, seq);

            -- Unsent prompt text, so a reconnecting frontend can restore it.
            CREATE TABLE IF NOT EXISTS drafts (
                session_id TEXT PRIMARY KEY REFERENCES sessions(id) ON DELETE CASCADE,
                text       TEXT NOT NULL,
                updated_at INTEGER NOT NULL
            );

            -- One persistent goal per session, reviewed after each turn.
            CREATE TABLE IF NOT EXISTS session_goals (
                session_id TEXT PRIMARY KEY REFERENCES sessions(id) ON DELETE CASCADE,
                text       TEXT NOT NULL,
                done       INTEGER NOT NULL DEFAULT 0,
                status     TEXT NOT NULL DEFAULT 'active',
                reason     TEXT,
                rounds     INTEGER NOT NULL DEFAULT 0,
                boot       TEXT NOT NULL DEFAULT '',
                created_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL
            );

            -- Prompt schedulers owned by the daemon. `loop` repeats every
            -- interval; `once` is removed after it fires.
            CREATE TABLE IF NOT EXISTS session_schedules (
                id            TEXT PRIMARY KEY,
                session_id    TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
                kind          TEXT NOT NULL,
                prompt        TEXT NOT NULL,
                interval_secs INTEGER NOT NULL DEFAULT 0,
                next_at       INTEGER NOT NULL,
                created_at    INTEGER NOT NULL
            );

            CREATE INDEX IF NOT EXISTS session_schedules_due
                ON session_schedules(next_at);

            -- Prompts accepted while a session's turn was still running. The
            -- daemon drains them in `position` order, and keeping them here
            -- means a restart no longer drops the user's pending turns.
            -- `position` is rewritten on each add: `min - 1` pushes an item
            -- back at the head, `max + 1` appends.
            CREATE TABLE IF NOT EXISTS queued_prompts (
                session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
                position   INTEGER NOT NULL,
                text       TEXT NOT NULL,
                images     TEXT NOT NULL DEFAULT '[]',
                origin     TEXT,
                created_at INTEGER NOT NULL,
                PRIMARY KEY (session_id, position)
            );

            -- Snapshot taken immediately before an undo rolls the workspace
            -- back, so redo can put those bytes back.
            CREATE TABLE IF NOT EXISTS undo_snapshots (
                session_id  TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
                round       INTEGER NOT NULL,
                snapshot_id TEXT NOT NULL,
                PRIMARY KEY (session_id, round)
            );

            -- One row per session worktree. The queue is deliberately separate
            -- from turns so a failed merge cannot make a session look busy.
            CREATE TABLE IF NOT EXISTS session_integrations (
                session_id       TEXT PRIMARY KEY REFERENCES sessions(id) ON DELETE CASCADE,
                status           TEXT NOT NULL DEFAULT 'pending',
                stage            TEXT,
                base_branch      TEXT,
                error            TEXT,
                log_path         TEXT,
                ready_at         INTEGER,
                next_retry_at    INTEGER,
                attempts         INTEGER NOT NULL DEFAULT 0,
                merged_commit    TEXT,
                worktree_disabled INTEGER NOT NULL DEFAULT 0,
                updated_at       INTEGER NOT NULL
            );

            CREATE INDEX IF NOT EXISTS session_integrations_due
                ON session_integrations(status, next_retry_at, ready_at);

            -- One-off schema migrations. `sessions.mode` must not be
            -- re-derived from the old permission column on every startup.
            CREATE TABLE IF NOT EXISTS schema_meta (
                key   TEXT PRIMARY KEY,
                value TEXT NOT NULL
            );

            -- Plugin-scoped key/value storage. `scope` is `global` or
            -- `workspace:<absolute path>`; plugins never see another plugin's
            -- rows because every query includes the plugin name.
            CREATE TABLE IF NOT EXISTS plugin_kv (
                plugin     TEXT NOT NULL,
                scope      TEXT NOT NULL,
                key        TEXT NOT NULL,
                value      TEXT NOT NULL,
                updated_at INTEGER NOT NULL,
                PRIMARY KEY (plugin, scope, key)
            );

            -- Paired remote clients. The token itself is never stored, only
            -- its SHA-256 hash; `revoked_at` keeps an audit trail.
            CREATE TABLE IF NOT EXISTS client_tokens (
                id           TEXT PRIMARY KEY,
                name         TEXT NOT NULL,
                token_hash   TEXT NOT NULL UNIQUE,
                scope        TEXT NOT NULL DEFAULT 'full',
                created_at   INTEGER NOT NULL,
                last_used_at INTEGER,
                revoked_at   INTEGER
            );

            -- Browser shares. A session has at most one active row in
            -- practice; the password is stored as a salted SHA-256 hash and
            -- `revoked_at` keeps an audit trail. Deleting the session removes
            -- its shares.
            CREATE TABLE IF NOT EXISTS session_shares (
                id            TEXT PRIMARY KEY,
                session_id    TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
                password_hash TEXT NOT NULL,
                password_salt TEXT NOT NULL,
                created_at    INTEGER NOT NULL,
                last_used_at  INTEGER,
                revoked_at    INTEGER
            );

            CREATE INDEX IF NOT EXISTS session_shares_active
                ON session_shares(session_id, revoked_at);

            -- A project is a belonging key, never an execution unit. `root` is
            -- the main work tree of a repository (so linked worktrees and
            -- subdirectories share one row) or the canonical directory itself
            -- when it is not in a repository. Nothing is ever resolved above
            -- the directory the session was created in.
            CREATE TABLE IF NOT EXISTS projects (
                id             TEXT PRIMARY KEY,
                root           TEXT NOT NULL UNIQUE,
                kind           TEXT NOT NULL,
                name           TEXT NOT NULL,
                coordinator_id TEXT,
                created_at     INTEGER NOT NULL,
                updated_at     INTEGER NOT NULL
            );

            -- Routed work inside a project. `write_set` and `read_set` are
            -- JSON arrays; `conflict_group` names the functional change so two
            -- tasks for the same need are serialized even across files.
            CREATE TABLE IF NOT EXISTS tasks (
                id             TEXT PRIMARY KEY,
                project_id     TEXT NOT NULL,
                title          TEXT NOT NULL,
                body           TEXT NOT NULL DEFAULT '',
                state          TEXT NOT NULL DEFAULT 'queued',
                session_id     TEXT,
                write_set      TEXT NOT NULL DEFAULT '[]',
                read_set       TEXT NOT NULL DEFAULT '[]',
                conflict_group TEXT,
                priority       INTEGER NOT NULL DEFAULT 0,
                attempts       INTEGER NOT NULL DEFAULT 0,
                created_at     INTEGER NOT NULL,
                started_at     INTEGER,
                finished_at    INTEGER,
                -- The turn actually running this task. `NULL` while the
                -- dispatched prompt still waits behind the session's current
                -- turn, so that turn cannot finish this task by mistake.
                turn_id        TEXT,
                -- Proven by the command classifier, not declared by the model.
                read_only      INTEGER NOT NULL DEFAULT 0,
                -- JSON array of sessions this task already failed in, so a
                -- requeued task is not handed back to the same wall.
                excluded_sessions TEXT NOT NULL DEFAULT '[]',
                -- The worker's final report for the last attempt.
                result_summary TEXT,
                -- Why routing cannot dispatch this task right now.
                blocked_reason TEXT,
                -- Daemon may dispatch this queued task when a worker frees up.
                auto_dispatch  INTEGER NOT NULL DEFAULT 0,
                -- JSON array of commands the worker must run to prove the work.
                commands       TEXT NOT NULL DEFAULT '[]',
                -- JSON array of task ids that must reach `done` first.
                depends_on     TEXT NOT NULL DEFAULT '[]'
            );

            CREATE INDEX IF NOT EXISTS tasks_project_state
                ON tasks(project_id, state, priority);

            -- Write leases: the final backstop behind routing. A lease is taken
            -- before dispatch with `ON CONFLICT DO NOTHING`, so two racing
            -- dispatches can never hand the same path to two sessions. Rows
            -- disappear when the task reaches a terminal state.
            CREATE TABLE IF NOT EXISTS task_leases (
                project_id TEXT NOT NULL,
                path       TEXT NOT NULL,
                task_id    TEXT NOT NULL,
                session_id TEXT NOT NULL,
                rented_at  INTEGER NOT NULL,
                PRIMARY KEY (project_id, path)
            );

            CREATE INDEX IF NOT EXISTS task_leases_task ON task_leases(task_id);

            -- The coordinator's latest status note for the project. Kept apart
            -- from the event log so it survives compaction and can be rendered
            -- on the task board.
            CREATE TABLE IF NOT EXISTS project_status (
                project_id TEXT PRIMARY KEY,
                text       TEXT NOT NULL,
                updated_at INTEGER NOT NULL
            );

            -- Observation source for routing affinity: which session last
            -- applied a patch to which path. Never an input to the
            -- conflict rule, only a tie-breaker.
            CREATE TABLE IF NOT EXISTS path_owners (
                project_id TEXT NOT NULL,
                path       TEXT NOT NULL,
                session_id TEXT NOT NULL,
                hits       INTEGER NOT NULL DEFAULT 0,
                last_at    INTEGER NOT NULL,
                PRIMARY KEY (project_id, path, session_id)
            );
            "#,
        )?;
        // Databases created before fork/rewind lack the lineage columns.
        add_column(&conn, "sessions", "parent_id", "TEXT")?;
        add_column(&conn, "sessions", "forked_from_seq", "INTEGER")?;
        add_column(&conn, "sessions", "worktree", "TEXT")?;
        add_column(&conn, "sessions", "origin", "TEXT NOT NULL DEFAULT 'user'")?;
        // New sessions default to full; an explicit per-session mode or a
        // config override still wins. Existing rows keep their stored value.
        add_column(&conn, "sessions", "mode", "TEXT NOT NULL DEFAULT 'full'")?;
        add_column(&conn, "sessions", "agent", "TEXT")?;
        add_column(&conn, "sessions", "archived", "INTEGER NOT NULL DEFAULT 0")?;
        add_column(&conn, "sessions", "plan_model", "TEXT")?;
        add_column(
            &conn,
            "sessions",
            "interrupt",
            "TEXT NOT NULL DEFAULT 'focused'",
        )?;
        add_column(&conn, "sessions", "ask", "TEXT NOT NULL DEFAULT 'always'")?;
        add_column(
            &conn,
            "sessions",
            "last_access_at",
            "INTEGER NOT NULL DEFAULT 0",
        )?;
        // `NULL` keeps every pre-project session exactly as it behaved before:
        // it simply belongs to no project.
        add_column(&conn, "sessions", "project_id", "TEXT")?;
        add_column(&conn, "sessions", "role", "TEXT NOT NULL DEFAULT 'worker'")?;
        // Where the current name came from and how many turns count towards the
        // next periodic rename. `manual` suppresses auto-rename; the counter is
        // persisted so the interval survives a daemon restart.
        add_column(
            &conn,
            "sessions",
            "name_source",
            "TEXT NOT NULL DEFAULT 'initial'",
        )?;
        add_column(
            &conn,
            "sessions",
            "auto_name_turns",
            "INTEGER NOT NULL DEFAULT 0",
        )?;
        add_column(&conn, "tasks", "turn_id", "TEXT")?;
        add_column(&conn, "tasks", "read_only", "INTEGER NOT NULL DEFAULT 0")?;
        add_column(
            &conn,
            "tasks",
            "excluded_sessions",
            "TEXT NOT NULL DEFAULT '[]'",
        )?;
        add_column(&conn, "tasks", "result_summary", "TEXT")?;
        add_column(&conn, "tasks", "blocked_reason", "TEXT")?;
        // The mode a task runs under, resolved once when it is created, and
        // where that value came from (`default` | `explicit` | `inherited`).
        // Persisted so a later coordinator change cannot alter a running task.
        add_column(&conn, "tasks", "mode", "TEXT NOT NULL DEFAULT 'full'")?;
        add_column(
            &conn,
            "tasks",
            "mode_source",
            "TEXT NOT NULL DEFAULT 'default'",
        )?;
        // Restart recovery: how many times a restart re-queued this task, and
        // why. Separate from `attempts`, which counts worker turns, so a task
        // that keeps killing the daemon cannot hide behind the turn counter.
        add_column(&conn, "tasks", "resumes", "INTEGER NOT NULL DEFAULT 0")?;
        add_column(&conn, "tasks", "resume_note", "TEXT")?;
        add_column(
            &conn,
            "tasks",
            "auto_dispatch",
            "INTEGER NOT NULL DEFAULT 0",
        )?;
        add_column(&conn, "tasks", "commands", "TEXT NOT NULL DEFAULT '[]'")?;
        add_column(&conn, "tasks", "depends_on", "TEXT NOT NULL DEFAULT '[]'")?;
        // Indexes on columns added above, so they must come after `add_column`
        // rather than in the original schema batch. `IF NOT EXISTS` also
        // backfills databases created before the index existed.
        //
        // `sessions_project` serves `sessions_for_project`, the inbox and
        // project workload. `sessions_archived_updated` serves the default
        // session list, which filters archived rows and orders by activity.
        conn.execute_batch(
            r#"
            CREATE INDEX IF NOT EXISTS sessions_project ON sessions(project_id);
            CREATE INDEX IF NOT EXISTS sessions_archived_updated
                ON sessions(archived, updated_at DESC);
            "#,
        )?;
        // Sessions created before the column existed inherit their last write
        // time so retention does not instantly delete an established history.
        conn.execute(
            "UPDATE sessions SET last_access_at = updated_at WHERE last_access_at = 0",
            [],
        )?;
        add_column(&conn, "events", "undone", "INTEGER NOT NULL DEFAULT 0")?;
        // Goals grew the opencode-style reviewer state. Existing rows keep
        // their objective and completion; any value outside the new three
        // states settles as paused.
        add_column(
            &conn,
            "session_goals",
            "status",
            "TEXT NOT NULL DEFAULT 'active'",
        )?;
        add_column(&conn, "session_goals", "reason", "TEXT")?;
        add_column(
            &conn,
            "session_goals",
            "rounds",
            "INTEGER NOT NULL DEFAULT 0",
        )?;
        add_column(&conn, "session_goals", "boot", "TEXT NOT NULL DEFAULT ''")?;
        conn.execute_batch(
            "UPDATE session_goals SET status = 'complete'
                 WHERE (done = 1 OR status = 'complete') AND status != 'complete';
             UPDATE session_goals SET status = 'paused'
                 WHERE status NOT IN ('active', 'paused', 'complete');
             UPDATE session_goals SET done = 1
                 WHERE status = 'complete' AND done = 0;
             UPDATE session_goals SET done = 0
                 WHERE status != 'complete' AND done != 0;",
        )?;
        add_column(&conn, "queued_prompts", "origin", "TEXT")?;
        // Pairing tokens predate capability scopes and were unrestricted, so
        // existing rows keep the `full` level.
        add_column(
            &conn,
            "client_tokens",
            "scope",
            "TEXT NOT NULL DEFAULT 'full'",
        )?;
        migrate_session_modes(&conn)?;
        migrate_session_mode_names(&conn)?;
        drop_legacy_search_index(&conn)?;
        Ok(Self {
            conn: Mutex::new(conn),
            readers: Vec::new(),
            reader_next: AtomicUsize::new(0),
            queue_lock: Arc::new(tokio::sync::Mutex::new(())),
            write_begins: AtomicUsize::new(0),
            #[cfg(test)]
            fail_commits: AtomicUsize::new(0),
            prepare_requests: AtomicUsize::new(0),
            boot_id: Uuid::new_v4().to_string(),
        })
    }

    /// `prepare_cached` with a counter, so tests can tell a statement prepared
    /// once per batch from one prepared once per event.
    fn prepare<'c>(
        &self,
        conn: &'c Connection,
        sql: &str,
    ) -> Result<rusqlite::CachedStatement<'c>> {
        self.prepare_requests.fetch_add(1, Ordering::Relaxed);
        Ok(conn.prepare_cached(sql)?)
    }

    pub fn create_session(&self, session: &Session) -> Result<()> {
        Self::insert_session(&self.conn(), session)
    }

    /// Create a sub-agent session and assign `<parent>/<label>-N` atomically.
    ///
    /// The daemon starts a batch of children concurrently, and `name` has no
    /// unique constraint, so a read-then-insert in the caller would let two
    /// siblings pick the same suffix. The write connection serializes this
    /// transaction, so the scan and the insert cannot interleave.
    pub fn create_agent_session(
        &self,
        mut session: Session,
        parent_name: &str,
        label: &str,
    ) -> Result<Session> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let prefix = format!("{parent_name}/{label}-");
        let taken: HashSet<String> = {
            // `substr` compares the literal prefix; `LIKE` would treat a `_` or
            // `%` in a model-supplied label as a wildcard.
            let mut stmt =
                tx.prepare("SELECT name FROM sessions WHERE substr(name, 1, length(?1)) = ?1")?;
            let rows = stmt.query_map(params![prefix], |row| row.get::<_, String>(0))?;
            rows.collect::<std::result::Result<_, _>>()?
        };
        let mut n = 1usize;
        session.name = loop {
            let candidate = format!("{prefix}{n}");
            if !taken.contains(&candidate) {
                break candidate;
            }
            n += 1;
        };
        Self::insert_session(&tx, &session)?;
        tx.commit()?;
        Ok(session)
    }

    fn insert_session(conn: &Connection, session: &Session) -> Result<()> {
        conn.execute(
            "INSERT INTO sessions
                (id, name, cwd, status, model, plan_model, parent_id, forked_from_seq, worktree, origin,
                 mode, agent, interrupt, ask, archived, created_at, updated_at, last_access_at,
                 project_id, role, name_source, auto_name_turns)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22)",
            params![
                session.id,
                session.name,
                session.cwd.to_string_lossy(),
                session.status.as_str(),
                session.model,
                session.plan_model,
                session.parent_id,
                session.forked_from_seq.map(|seq| seq as i64),
                session.worktree.as_ref().map(|path| path.to_string_lossy()),
                session.origin.as_str(),
                session.mode.as_str(),
                session.agent,
                session.interrupt.as_str(),
                session.interrupt.as_str(),
                session.archived as i64,
                session.created_at,
                session.updated_at,
                // A fork is created by the user, so it starts out accessed.
                session.updated_at,
                session.project_id,
                session.role.as_str(),
                session.name_source.as_str(),
                session.auto_name_turns,
            ],
        )?;
        Ok(())
    }

    /// Resolve (or create) the project row for `root` and return it. `root`
    /// must already be canonical: the caller owns root resolution so a session
    /// in a linked worktree and one in the main work tree land on the same row.
    pub fn upsert_project(&self, root: &str, kind: &str, name: &str) -> Result<Project> {
        let conn = self.conn();
        let now = now_ms();
        conn.execute(
            "INSERT INTO projects (id, root, kind, name, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?5)
             ON CONFLICT(root) DO UPDATE
                SET kind = excluded.kind, name = excluded.name, updated_at = excluded.updated_at",
            params![project_id_for(root), root, kind, name, now],
        )?;
        conn.query_row(
            "SELECT id, root, kind, name, coordinator_id, created_at, updated_at
             FROM projects WHERE root = ?1",
            params![root],
            row_to_project,
        )
        .map_err(Into::into)
    }

    pub fn list_projects(&self) -> Result<Vec<Project>> {
        let conn = self.read_conn();
        let mut stmt = conn.prepare(
            "SELECT id, root, kind, name, coordinator_id, created_at, updated_at
             FROM projects ORDER BY updated_at DESC, root",
        )?;
        let rows = stmt.query_map([], row_to_project)?;
        let mut projects = Vec::new();
        for row in rows {
            projects.push(row?);
        }
        Ok(projects)
    }

    pub fn get_project(&self, id: &str) -> Result<Option<Project>> {
        let conn = self.read_conn();
        Ok(conn
            .query_row(
                "SELECT id, root, kind, name, coordinator_id, created_at, updated_at
                 FROM projects WHERE id = ?1",
                params![id],
                row_to_project,
            )
            .optional()?)
    }

    /// Delete only the project row and its routing metadata. Sessions, their
    /// event logs and every file in the workspace stay untouched: the threads
    /// simply fall back to being grouped by their working directory.
    pub fn delete_project(&self, id: &str) -> Result<bool> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        tx.execute(
            "UPDATE sessions SET project_id = NULL WHERE project_id = ?1",
            params![id],
        )?;
        tx.execute("DELETE FROM tasks WHERE project_id = ?1", params![id])?;
        tx.execute("DELETE FROM task_leases WHERE project_id = ?1", params![id])?;
        tx.execute(
            "DELETE FROM project_status WHERE project_id = ?1",
            params![id],
        )?;
        tx.execute("DELETE FROM path_owners WHERE project_id = ?1", params![id])?;
        let changed = tx.execute("DELETE FROM projects WHERE id = ?1", params![id])?;
        tx.commit()?;
        Ok(changed > 0)
    }

    /// Bind the oldest unbound running task of `session_id` to `turn_id`.
    ///
    /// A dispatched prompt can wait behind the session's current turn, so the
    /// task must not be attributed to whichever turn happens to finish next.
    /// The session queue is FIFO, which makes "oldest unbound" the prompt the
    /// daemon is about to start.
    pub fn bind_next_task_turn(&self, session_id: &str, turn_id: &str) -> Result<Option<Task>> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let changed = tx.execute(
            "UPDATE tasks SET turn_id = ?2
             WHERE id = (
                 SELECT id FROM tasks
                 WHERE session_id = ?1 AND state = 'running' AND turn_id IS NULL
                 ORDER BY created_at, id LIMIT 1
             )",
            params![session_id, turn_id],
        )?;
        if changed == 0 {
            return Ok(None);
        }
        let task = tx
            .query_row(
                "SELECT id, project_id, title, body, state, session_id, write_set, read_set,
                        conflict_group, priority, attempts, created_at, started_at, finished_at, turn_id, read_only, excluded_sessions, result_summary, blocked_reason, auto_dispatch, commands, depends_on, mode, mode_source, resumes, resume_note
                 FROM tasks WHERE session_id = ?1 AND turn_id = ?2",
                params![session_id, turn_id],
                row_to_task,
            )
            .optional()?;
        tx.commit()?;
        Ok(task)
    }

    /// Running tasks bound to one specific turn.
    pub fn running_tasks_for_turn(&self, session_id: &str, turn_id: &str) -> Result<Vec<Task>> {
        let conn = self.read_conn();
        let mut stmt = conn.prepare(
            "SELECT id, project_id, title, body, state, session_id, write_set, read_set,
                    conflict_group, priority, attempts, created_at, started_at, finished_at, turn_id, read_only, excluded_sessions, result_summary, blocked_reason, auto_dispatch, commands, depends_on, mode, mode_source, resumes, resume_note
             FROM tasks WHERE session_id = ?1 AND turn_id = ?2 AND state = 'running'
             ORDER BY created_at, id",
        )?;
        let rows = stmt.query_map(params![session_id, turn_id], row_to_task)?;
        let mut tasks = Vec::new();
        for row in rows {
            tasks.push(row?);
        }
        Ok(tasks)
    }

    /// Every running task, across sessions. Startup reconciliation uses this to
    /// find rows whose turn died with the previous daemon: nothing will ever
    /// finish them, so they would keep their leases forever.
    pub fn running_tasks(&self) -> Result<Vec<Task>> {
        let conn = self.read_conn();
        let mut stmt = conn.prepare(
            "SELECT id, project_id, title, body, state, session_id, write_set, read_set,
                    conflict_group, priority, attempts, created_at, started_at, finished_at, turn_id, read_only, excluded_sessions, result_summary, blocked_reason, auto_dispatch, commands, depends_on, mode, mode_source, resumes, resume_note
             FROM tasks WHERE state = 'running'
             ORDER BY created_at, id",
        )?;
        let rows = stmt.query_map([], row_to_task)?;
        let mut tasks = Vec::new();
        for row in rows {
            tasks.push(row?);
        }
        Ok(tasks)
    }

    /// Tasks dispatched to `session_id` that have not reached a terminal state.
    /// Deleting the session cancels them instead of leaving rows behind that
    /// hold a path no future task can rent.
    pub fn active_tasks_for_session(&self, session_id: &str) -> Result<Vec<Task>> {
        let conn = self.read_conn();
        let mut stmt = conn.prepare(
            "SELECT id, project_id, title, body, state, session_id, write_set, read_set,
                    conflict_group, priority, attempts, created_at, started_at, finished_at, turn_id, read_only, excluded_sessions, result_summary, blocked_reason, auto_dispatch, commands, depends_on, mode, mode_source, resumes, resume_note
             FROM tasks
             WHERE session_id = ?1 AND state IN ('queued', 'running')
             ORDER BY created_at, id",
        )?;
        let rows = stmt.query_map(params![session_id], row_to_task)?;
        let mut tasks = Vec::new();
        for row in rows {
            tasks.push(row?);
        }
        Ok(tasks)
    }

    /// Account one failed attempt.
    ///
    /// A task that stops without finishing goes back to the queue so routing can
    /// hand it to a different worker, and its leases are released in the same
    /// transaction: a path rented by a task that is not running would block
    /// every later task for good. After `max_attempts` the task fails and keeps
    /// its `session_id` so the reason is visible.
    ///
    /// The session it just failed in joins `excluded_sessions` (unless the task
    /// is giving up): re-dispatching there would retry the same wall with the
    /// same context and spend every remaining attempt the same way.
    pub fn retry_task(&self, id: &str, max_attempts: i64) -> Result<Option<Task>> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let row: Option<(i64, Option<String>, String)> = tx
            .query_row(
                "SELECT attempts, session_id, excluded_sessions FROM tasks WHERE id = ?1",
                params![id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let Some((attempts, session_id, excluded)) = row else {
            return Ok(None);
        };
        let attempts = attempts + 1;
        let exhausted = max_attempts > 0 && attempts >= max_attempts;
        let state = if exhausted {
            TaskState::Failed
        } else {
            TaskState::Queued
        };
        let mut excluded: Vec<String> = serde_json::from_str(&excluded).unwrap_or_default();
        if !exhausted {
            if let Some(session_id) = session_id {
                if !excluded.contains(&session_id) {
                    excluded.push(session_id);
                }
            }
        }
        tx.execute(
            "UPDATE tasks SET
                attempts = ?1,
                state = ?2,
                session_id = CASE WHEN ?3 = 1 THEN session_id ELSE NULL END,
                turn_id = NULL,
                started_at = CASE WHEN ?3 = 1 THEN started_at ELSE NULL END,
                finished_at = CASE WHEN ?3 = 1 THEN ?4 ELSE NULL END,
                excluded_sessions = ?5,
                blocked_reason = NULL
             WHERE id = ?6",
            params![
                attempts,
                state.as_str(),
                exhausted as i64,
                now_ms(),
                serde_json::to_string(&excluded)?,
                id
            ],
        )?;
        // A task that is not running must not rent anything.
        tx.execute("DELETE FROM task_leases WHERE task_id = ?1", params![id])?;
        let task = tx
            .query_row(
                "SELECT id, project_id, title, body, state, session_id, write_set, read_set,
                        conflict_group, priority, attempts, created_at, started_at, finished_at, turn_id, read_only, excluded_sessions, result_summary, blocked_reason, auto_dispatch, commands, depends_on, mode, mode_source, resumes, resume_note
                 FROM tasks WHERE id = ?1",
                params![id],
                row_to_task,
            )
            .optional()?;
        tx.commit()?;
        Ok(task)
    }

    /// Attach a session to a project and set its coordination role.
    pub fn set_session_project(
        &self,
        id: &str,
        project_id: Option<&str>,
        role: ProjectRole,
    ) -> Result<Option<Session>> {
        let conn = self.conn();
        let changed = conn.execute(
            "UPDATE sessions SET project_id = ?1, role = ?2 WHERE id = ?3",
            params![project_id, role.as_str(), id],
        )?;
        if changed == 0 {
            return Ok(None);
        }
        Ok(conn
            .query_row(
                "SELECT id, name, cwd, status, model, created_at, updated_at,
                        parent_id, forked_from_seq, worktree, origin, mode, agent, archived, plan_model,
                        interrupt, ask, project_id, role, name_source, auto_name_turns
                 FROM sessions WHERE id = ?1",
                params![id],
                row_to_session,
            )
            .optional()?)
    }

    /// Point a project at its coordinator session. The coordinator is an
    /// ordinary session; this is only a pointer, so deleting the session clears
    /// it instead of leaving a dangling row.
    pub fn set_project_coordinator(
        &self,
        project_id: &str,
        session_id: Option<&str>,
    ) -> Result<Option<Project>> {
        let conn = self.conn();
        let changed = conn.execute(
            "UPDATE projects SET coordinator_id = ?1, updated_at = ?2 WHERE id = ?3",
            params![session_id, now_ms(), project_id],
        )?;
        if changed == 0 {
            return Ok(None);
        }
        Ok(conn
            .query_row(
                "SELECT id, root, kind, name, coordinator_id, created_at, updated_at
                 FROM projects WHERE id = ?1",
                params![project_id],
                row_to_project,
            )
            .optional()?)
    }

    /// Count sessions per project, including archived ones so a project never
    /// looks empty while its history still exists.
    pub fn project_session_counts(&self) -> Result<Vec<(String, i64)>> {
        let conn = self.read_conn();
        let mut stmt = conn.prepare(
            "SELECT project_id, COUNT(*) FROM sessions
             WHERE project_id IS NOT NULL GROUP BY project_id",
        )?;
        let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        let mut counts = Vec::new();
        for row in rows {
            counts.push(row?);
        }
        Ok(counts)
    }

    /// One row per project: sessions, running tasks, queued tasks and sessions
    /// waiting on the user.
    ///
    /// `/projects` shows all four so a row answers "what is happening here"
    /// without opening the project. Archived sessions are counted because the
    /// row describes the project's history, not only live work.
    pub fn project_workload(&self) -> Result<Vec<eix_core::ProjectCounts>> {
        let conn = self.read_conn();
        // Pre-aggregate each side once, then join. The previous form ran four
        // correlated subqueries per project, so `/projects` cost grew with the
        // project count times the row count. These subqueries use
        // `sessions_project` and `tasks_project_state`.
        let mut stmt = conn.prepare(
            "SELECT p.id,
                    COALESCE(s.sessions, 0),
                    COALESCE(r.running, 0),
                    COALESCE(q.queued, 0),
                    COALESCE(a.attention, 0)
             FROM projects p
             LEFT JOIN (
                 SELECT project_id, COUNT(*) AS sessions
                 FROM sessions WHERE project_id IS NOT NULL
                 GROUP BY project_id
             ) s ON s.project_id = p.id
             LEFT JOIN (
                 SELECT project_id, COUNT(*) AS running
                 FROM tasks WHERE state = 'running'
                 GROUP BY project_id
             ) r ON r.project_id = p.id
             LEFT JOIN (
                 SELECT project_id, COUNT(*) AS queued
                 FROM tasks WHERE state = 'queued'
                 GROUP BY project_id
             ) q ON q.project_id = p.id
             LEFT JOIN (
                 SELECT project_id, COUNT(*) AS attention
                 FROM sessions
                 WHERE project_id IS NOT NULL
                   AND status IN ('awaiting_approval', 'awaiting_input')
                 GROUP BY project_id
             ) a ON a.project_id = p.id
             ORDER BY p.updated_at DESC, p.root",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(eix_core::ProjectCounts {
                project_id: row.get(0)?,
                sessions: row.get(1)?,
                running: row.get(2)?,
                queued: row.get(3)?,
                attention: row.get(4)?,
            })
        })?;
        let mut counts = Vec::new();
        for row in rows {
            counts.push(row?);
        }
        Ok(counts)
    }

    /// Every session belonging to `project_id`, newest first. Used by the
    /// project inbox, which projects pending cards for all of them.
    pub fn sessions_for_project(&self, project_id: &str) -> Result<Vec<Session>> {
        let conn = self.read_conn();
        let mut stmt = conn.prepare(
            "SELECT id, name, cwd, status, model, created_at, updated_at,
                    parent_id, forked_from_seq, worktree, origin, mode, agent, archived, plan_model,
                    interrupt, ask, project_id, role, name_source, auto_name_turns
             FROM sessions WHERE project_id = ?1
             ORDER BY updated_at DESC, created_at DESC",
        )?;
        let rows = stmt.query_map(params![project_id], row_to_session)?;
        let mut sessions = Vec::new();
        for row in rows {
            sessions.push(row?);
        }
        Ok(sessions)
    }

    /// Sub-agent sessions spawned by `parent_id`, in spawn order.
    ///
    /// `list_agents` uses this to recover the ids a parent lost track of after
    /// a parallel `spawn_agent` batch. Archived rows are included: a child the
    /// user hid is still a real session the model may follow up on.
    pub fn child_sessions(&self, parent_id: &str) -> Result<Vec<Session>> {
        let conn = self.read_conn();
        let mut stmt = conn.prepare(
            "SELECT id, name, cwd, status, model, created_at, updated_at,
                    parent_id, forked_from_seq, worktree, origin, mode, agent, archived, plan_model,
                    interrupt, ask, project_id, role, name_source, auto_name_turns
             FROM sessions WHERE parent_id = ?1 AND origin = 'agent'
             ORDER BY created_at ASC",
        )?;
        let rows = stmt.query_map(params![parent_id], row_to_session)?;
        let mut sessions = Vec::new();
        for row in rows {
            sessions.push(row?);
        }
        Ok(sessions)
    }

    /// Sessions that hold a worktree and may enter the integration queue.
    ///
    /// The integration loop used to load every session and filter in Rust on
    /// each tick. This query only returns rows the queue can act on; archived
    /// sessions and sub-agents never integrate on their own.
    pub fn integration_sessions(&self) -> Result<Vec<Session>> {
        let conn = self.read_conn();
        let mut stmt = conn.prepare(
            "SELECT id, name, cwd, status, model, created_at, updated_at,
                    parent_id, forked_from_seq, worktree, origin, mode, agent, archived, plan_model,
                    interrupt, ask, project_id, role, name_source, auto_name_turns
             FROM sessions
             WHERE worktree IS NOT NULL AND archived = 0 AND origin != 'agent'
             ORDER BY updated_at DESC, created_at DESC",
        )?;
        let rows = stmt.query_map([], row_to_session)?;
        let mut sessions = Vec::new();
        for row in rows {
            sessions.push(row?);
        }
        Ok(sessions)
    }

    /// Drop a project's coordinator pointer when that session is deleted. The
    /// project survives; the next session creation or `/projects` action
    /// replaces the coordinator.
    pub fn clear_coordinator(&self, session_id: &str) -> Result<()> {
        let conn = self.conn();
        conn.execute(
            "UPDATE projects SET coordinator_id = NULL, updated_at = ?1
             WHERE coordinator_id = ?2",
            params![now_ms(), session_id],
        )?;
        Ok(())
    }

    pub fn create_task(&self, task: &Task) -> Result<()> {
        let conn = self.conn();
        conn.execute(
            "INSERT INTO tasks
                (id, project_id, title, body, state, session_id, write_set, read_set,
                 conflict_group, priority, attempts, created_at, started_at, finished_at, turn_id,
                 read_only, excluded_sessions, result_summary, blocked_reason, auto_dispatch, commands, depends_on, mode, mode_source, resumes, resume_note)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26)",
            params![
                task.id,
                task.project_id,
                task.title,
                task.body,
                task.state.as_str(),
                task.session_id,
                serde_json::to_string(&task.write_set)?,
                serde_json::to_string(&task.read_set)?,
                task.conflict_group,
                task.priority,
                task.attempts,
                task.created_at,
                task.started_at,
                task.finished_at,
                task.turn_id,
                task.read_only as i64,
                serde_json::to_string(&task.excluded_sessions)?,
                task.result_summary,
                task.blocked_reason,
                task.auto_dispatch as i64,
                serde_json::to_string(&task.commands)?,
                serde_json::to_string(&task.depends_on)?,
                task.mode.as_str(),
                task.mode_source.as_str(),
                task.resumes as i64,
                task.resume_note,
            ],
        )?;
        Ok(())
    }

    /// Tasks for one project, in dispatch order: highest priority first, then
    /// oldest, with the id as a stable tie-break so a test can predict the
    /// order exactly.
    pub fn list_tasks(&self, project_id: &str) -> Result<Vec<Task>> {
        let conn = self.read_conn();
        let mut stmt = conn.prepare(
            "SELECT id, project_id, title, body, state, session_id, write_set, read_set,
                    conflict_group, priority, attempts, created_at, started_at, finished_at, turn_id, read_only, excluded_sessions, result_summary, blocked_reason, auto_dispatch, commands, depends_on, mode, mode_source, resumes, resume_note
             FROM tasks WHERE project_id = ?1
             ORDER BY priority DESC, created_at, id",
        )?;
        let rows = stmt.query_map(params![project_id], row_to_task)?;
        let mut tasks = Vec::new();
        for row in rows {
            tasks.push(row?);
        }
        Ok(tasks)
    }

    /// Tasks the dispatcher may pick up right now, across every project.
    ///
    /// The dispatch loop used to load every task of every project once a
    /// second and filter in Rust. This query lets `tasks_project_state` do the
    /// work and returns only the rows that can actually run.
    pub fn queued_dispatchable_tasks(&self) -> Result<Vec<Task>> {
        let conn = self.read_conn();
        let mut stmt = conn.prepare(
            "SELECT id, project_id, title, body, state, session_id, write_set, read_set,
                    conflict_group, priority, attempts, created_at, started_at, finished_at, turn_id, read_only, excluded_sessions, result_summary, blocked_reason, auto_dispatch, commands, depends_on, mode, mode_source, resumes, resume_note
             FROM tasks WHERE state = 'queued' AND auto_dispatch = 1
             ORDER BY priority DESC, created_at, id",
        )?;
        let rows = stmt.query_map([], row_to_task)?;
        let mut tasks = Vec::new();
        for row in rows {
            tasks.push(row?);
        }
        Ok(tasks)
    }

    /// Async wrappers for the queries that run on the daemon's hot paths.
    ///
    /// Every query is synchronous because it holds a `Mutex<Connection>`.
    /// Calling one directly from a runtime thread would block the executor
    /// while SQLite runs, so the dispatch loop and the large list endpoints
    /// hop to the blocking pool instead.
    pub async fn queued_dispatchable_tasks_async(self: &Arc<Self>) -> Result<Vec<Task>> {
        let store = Arc::clone(self);
        tokio::task::spawn_blocking(move || store.queued_dispatchable_tasks())
            .await
            .context("task query failed")?
    }

    pub async fn running_tasks_async(self: &Arc<Self>) -> Result<Vec<Task>> {
        let store = Arc::clone(self);
        tokio::task::spawn_blocking(move || store.running_tasks())
            .await
            .context("task query failed")?
    }

    pub async fn list_sessions_async(self: &Arc<Self>) -> Result<Vec<Session>> {
        let store = Arc::clone(self);
        tokio::task::spawn_blocking(move || store.list_sessions())
            .await
            .context("session query failed")?
    }

    pub async fn list_sessions_including_async(
        self: &Arc<Self>,
        include_archived: bool,
    ) -> Result<Vec<Session>> {
        let store = Arc::clone(self);
        tokio::task::spawn_blocking(move || store.list_sessions_including(include_archived))
            .await
            .context("session query failed")?
    }

    pub async fn project_workload_async(self: &Arc<Self>) -> Result<Vec<eix_core::ProjectCounts>> {
        let store = Arc::clone(self);
        tokio::task::spawn_blocking(move || store.project_workload())
            .await
            .context("project workload query failed")?
    }

    pub async fn sessions_for_project_async(
        self: &Arc<Self>,
        project_id: &str,
    ) -> Result<Vec<Session>> {
        let store = Arc::clone(self);
        let project_id = project_id.to_string();
        tokio::task::spawn_blocking(move || store.sessions_for_project(&project_id))
            .await
            .context("session query failed")?
    }

    pub async fn integration_sessions_async(self: &Arc<Self>) -> Result<Vec<Session>> {
        let store = Arc::clone(self);
        tokio::task::spawn_blocking(move || store.integration_sessions())
            .await
            .context("session query failed")?
    }

    pub fn get_task(&self, id: &str) -> Result<Option<Task>> {
        let conn = self.read_conn();
        Ok(conn
            .query_row(
                "SELECT id, project_id, title, body, state, session_id, write_set, read_set,
                        conflict_group, priority, attempts, created_at, started_at, finished_at, turn_id, read_only, excluded_sessions, result_summary, blocked_reason, auto_dispatch, commands, depends_on, mode, mode_source, resumes, resume_note
                 FROM tasks WHERE id = ?1",
                params![id],
                row_to_task,
            )
            .optional()?)
    }

    /// Move a task to a new state, recording the timestamps the state implies.
    /// Leases are released when the task reaches a terminal state, in the same
    /// transaction, so a path never stays rented by a finished task.
    pub fn set_task_state(
        &self,
        id: &str,
        state: TaskState,
        session_id: Option<&str>,
    ) -> Result<Option<Task>> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let now = now_ms();
        let changed = tx.execute(
            "UPDATE tasks SET
                state = ?1,
                session_id = COALESCE(?2, session_id),
                started_at = CASE WHEN ?1 = 'running' AND started_at IS NULL THEN ?3 ELSE started_at END,
                finished_at = CASE WHEN ?4 = 1 THEN ?3 ELSE finished_at END,
                blocked_reason = CASE WHEN ?1 = 'running' THEN NULL ELSE blocked_reason END
             WHERE id = ?5",
            params![state.as_str(), session_id, now, state.is_terminal() as i64, id],
        )?;
        if changed == 0 {
            return Ok(None);
        }
        if state.is_terminal() {
            tx.execute("DELETE FROM task_leases WHERE task_id = ?1", params![id])?;
        }
        let task = tx
            .query_row(
                "SELECT id, project_id, title, body, state, session_id, write_set, read_set,
                        conflict_group, priority, attempts, created_at, started_at, finished_at, turn_id, read_only, excluded_sessions, result_summary, blocked_reason, auto_dispatch, commands, depends_on, mode, mode_source, resumes, resume_note
                 FROM tasks WHERE id = ?1",
                params![id],
                row_to_task,
            )
            .optional()?;
        tx.commit()?;
        Ok(task)
    }

    /// Replace the editable fields of a queued task.
    ///
    /// Only queued rows may change: editing a running task would desynchronize
    /// its leases and the prompt its worker already received.
    pub fn update_queued_task(&self, task: &Task) -> Result<bool> {
        let conn = self.conn();
        let changed = conn.execute(
            "UPDATE tasks SET
                title = ?1,
                body = ?2,
                write_set = ?3,
                read_set = ?4,
                read_only = ?5,
                conflict_group = ?6,
                priority = ?7,
                commands = ?8,
                depends_on = ?9
             WHERE id = ?10 AND state = 'queued'",
            params![
                task.title,
                task.body,
                serde_json::to_string(&task.write_set)?,
                serde_json::to_string(&task.read_set)?,
                task.read_only as i64,
                task.conflict_group,
                task.priority,
                serde_json::to_string(&task.commands)?,
                serde_json::to_string(&task.depends_on)?,
                task.id,
            ],
        )?;
        Ok(changed > 0)
    }

    /// Record the worker's final report for the last attempt.
    pub fn set_task_result(&self, id: &str, summary: &str) -> Result<()> {
        let conn = self.conn();
        conn.execute(
            "UPDATE tasks SET result_summary = ?1 WHERE id = ?2",
            params![summary, id],
        )?;
        Ok(())
    }

    /// Record why routing cannot dispatch this task right now.
    pub fn set_task_blocked(&self, id: &str, reason: Option<&str>) -> Result<()> {
        let conn = self.conn();
        conn.execute(
            "UPDATE tasks SET blocked_reason = ?1 WHERE id = ?2",
            params![reason, id],
        )?;
        Ok(())
    }

    /// Re-queue a task whose worker turn died with the previous daemon.
    ///
    /// The body, write set, conflict group and priority are untouched: the work
    /// is the same work. Only the run bookkeeping moves — a fresh attempt, the
    /// old session dropped, and a note explaining the second run, so the board
    /// never claims the task ran once.
    pub fn resume_task(&self, id: &str, note: &str) -> Result<Option<Task>> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let changed = tx.execute(
            "UPDATE tasks SET
                state = 'queued',
                session_id = NULL,
                turn_id = NULL,
                started_at = NULL,
                finished_at = NULL,
                blocked_reason = NULL,
                attempts = attempts + 1,
                resumes = resumes + 1,
                resume_note = ?1
             WHERE id = ?2 AND state = 'running'",
            params![note, id],
        )?;
        if changed == 0 {
            return Ok(None);
        }
        // Whatever the dead process held is not held any more.
        tx.execute("DELETE FROM task_leases WHERE task_id = ?1", params![id])?;
        let task = tx
            .query_row(
                "SELECT id, project_id, title, body, state, session_id, write_set, read_set,
                        conflict_group, priority, attempts, created_at, started_at, finished_at, turn_id, read_only, excluded_sessions, result_summary, blocked_reason, auto_dispatch, commands, depends_on, mode, mode_source, resumes, resume_note
                 FROM tasks WHERE id = ?1",
                params![id],
                row_to_task,
            )
            .optional()?;
        tx.commit()?;
        Ok(task)
    }

    /// Every lease row, cleared at startup so a restart inherits no lock.
    ///
    /// The lease table only steers placement; a row left by a dead process
    /// would keep a path reserved for good.
    pub fn clear_task_leases(&self) -> Result<usize> {
        let conn = self.conn();
        Ok(conn.execute("DELETE FROM task_leases", [])?)
    }

    /// The commit the integration queue already merged for a session, when one
    /// landed. A restart uses this to avoid re-running work that is in `main`.
    pub fn merged_commit_for_session(&self, session_id: &str) -> Result<Option<String>> {
        let conn = self.read_conn();
        let commit: Option<Option<String>> = conn
            .query_row(
                "SELECT merged_commit FROM session_integrations WHERE session_id = ?1",
                params![session_id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(commit.flatten().filter(|sha| !sha.trim().is_empty()))
    }

    /// The newest final assistant message of a session.
    ///
    /// Task completion has no dedicated result event; the worker's last answer
    /// is the report the coordinator needs. Best effort: a missing row is an
    /// empty report, never a reason to fail the turn.
    pub fn last_assistant_text(&self, session_id: &str) -> Result<Option<String>> {
        let conn = self.read_conn();
        let payload: Option<String> = conn
            .query_row(
                "SELECT payload FROM events
                 WHERE session_id = ?1 AND kind = 'assistant_message'
                 ORDER BY seq DESC LIMIT 1",
                params![session_id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(payload.and_then(|text| {
            serde_json::from_str::<Value>(&text)
                .ok()?
                .get("text")?
                .as_str()
                .map(str::to_string)
        }))
    }

    /// Paths a session applied a patch to in `since_ms..=until_ms`.
    ///
    /// Used after a task finishes to compare what the worker actually wrote
    /// with the write set the coordinator declared. Best effort: a malformed
    /// payload is skipped rather than failing the turn.
    ///
    /// `until_ms` is the finishing task's own finish time. Several tasks run
    /// back to back in one worker session, so a scan that only has a lower
    /// bound also sees the next task's writes and charges them to this task.
    /// Callers that really want the whole tail pass `i64::MAX`.
    pub fn written_paths_since(
        &self,
        session_id: &str,
        since_ms: i64,
        until_ms: i64,
    ) -> Result<Vec<String>> {
        let conn = self.read_conn();
        let mut stmt = conn.prepare(
            "SELECT payload FROM events
             WHERE session_id = ?1 AND kind = 'patch_applied' AND ts >= ?2 AND ts <= ?3
             ORDER BY seq",
        )?;
        let rows = stmt.query_map(params![session_id, since_ms, until_ms], |row| {
            row.get::<_, String>(0)
        })?;
        let mut paths: Vec<String> = Vec::new();
        for row in rows {
            let payload = row?;
            let Ok(value) = serde_json::from_str::<Value>(&payload) else {
                continue;
            };
            if let Some(path) = value.get("path").and_then(Value::as_str) {
                // An empty path is not a write. `record_auto_patch` records a
                // no-op patch with no path, and counting that as a write made
                // the task audit flag a file the worker never touched.
                if path.trim().is_empty() {
                    continue;
                }
                if !paths.iter().any(|seen| seen == path) {
                    paths.push(path.to_string());
                }
            }
        }
        Ok(paths)
    }

    /// Persist the coordinator's latest status note for one project.
    pub fn set_project_status(&self, project_id: &str, text: &str) -> Result<()> {
        let conn = self.conn();
        conn.execute(
            "INSERT INTO project_status (project_id, text, updated_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(project_id) DO UPDATE SET text = excluded.text, updated_at = excluded.updated_at",
            params![project_id, text, now_ms()],
        )?;
        Ok(())
    }

    /// The coordinator's latest status note, if it has written one.
    pub fn project_status(&self, project_id: &str) -> Result<Option<String>> {
        let conn = self.read_conn();
        Ok(conn
            .query_row(
                "SELECT text FROM project_status WHERE project_id = ?1",
                params![project_id],
                |row| row.get(0),
            )
            .optional()?)
    }

    /// Take leases for every path in `write_set`.
    ///
    /// Returns the number of paths that could not be rented. Zero means the
    /// caller may dispatch. The insert is `DO NOTHING`, so a racing dispatch
    /// either gets the whole set or learns exactly which paths are taken; it
    /// never blocks and never double-books a path.
    pub fn lease_write_set(
        &self,
        project_id: &str,
        task_id: &str,
        session_id: &str,
        paths: &[String],
    ) -> Result<usize> {
        // A stale row must not outlive its task: clear dead holders first, so
        // the insert below sees only real competition.
        self.expire_task_leases()?;
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let now = now_ms();
        let mut taken = 0;
        for path in paths {
            let inserted = tx.execute(
                "INSERT INTO task_leases (project_id, path, task_id, session_id, rented_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(project_id, path) DO NOTHING",
                params![project_id, path, task_id, session_id, now],
            )?;
            if inserted == 0 {
                taken += 1;
            }
        }
        if taken > 0 {
            // All or nothing: a partial set would leave the task holding paths
            // it will never use, blocking other tasks for nothing.
            tx.execute(
                "DELETE FROM task_leases WHERE task_id = ?1",
                params![task_id],
            )?;
        }
        tx.commit()?;
        Ok(taken)
    }

    /// Drop leases whose holder is gone: a task row that no longer exists, or
    /// a task that reached a terminal state.
    ///
    /// Placement only reads this table, so a stale row would steer every later
    /// dispatch away from a path nobody is using. Returns how many rows went.
    ///
    /// Session liveness is deliberately not judged here: only the daemon knows
    /// which sessions exist, and it releases them on deletion. A task id is
    /// always meaningful, because a lease without its task can never be used.
    pub fn expire_task_leases(&self) -> Result<usize> {
        let conn = self.conn();
        let changed = conn.execute(
            "DELETE FROM task_leases
             WHERE task_id NOT IN (SELECT id FROM tasks)
                OR task_id IN (SELECT id FROM tasks
                               WHERE state NOT IN ('queued', 'running'))",
            [],
        )?;
        Ok(changed)
    }

    /// Paths currently rented in a project, with the task holding each one.
    pub fn project_leases(&self, project_id: &str) -> Result<Vec<(String, String, String)>> {
        let conn = self.read_conn();
        let mut stmt = conn.prepare(
            "SELECT path, task_id, session_id FROM task_leases
             WHERE project_id = ?1 ORDER BY path",
        )?;
        let rows = stmt.query_map(params![project_id], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })?;
        let mut leases = Vec::new();
        for row in rows {
            leases.push(row?);
        }
        Ok(leases)
    }

    /// Record that `session_id` changed `path`, for routing affinity.
    pub fn record_path_owner(&self, project_id: &str, path: &str, session_id: &str) -> Result<()> {
        let conn = self.conn();
        conn.execute(
            "INSERT INTO path_owners (project_id, path, session_id, hits, last_at)
             VALUES (?1, ?2, ?3, 1, ?4)
             ON CONFLICT(project_id, path, session_id) DO UPDATE
                SET hits = hits + 1, last_at = excluded.last_at",
            params![project_id, path, session_id, now_ms()],
        )?;
        Ok(())
    }

    /// Sessions that have edited `path` before, most hits first. Used only as a
    /// tie-breaker; the conflict rule never consults it.
    pub fn path_owners(&self, project_id: &str, path: &str) -> Result<Vec<String>> {
        let conn = self.read_conn();
        let mut stmt = conn.prepare(
            "SELECT session_id FROM path_owners
             WHERE project_id = ?1 AND path = ?2
             ORDER BY hits DESC, last_at DESC, session_id",
        )?;
        let rows = stmt.query_map(params![project_id, path], |row| row.get(0))?;
        let mut owners = Vec::new();
        for row in rows {
            owners.push(row?);
        }
        Ok(owners)
    }

    pub fn list_sessions(&self) -> Result<Vec<Session>> {
        self.list_sessions_including(false)
    }

    /// `include_archived = true` is used by name generation and explicit
    /// archived-session pickers; the default session list hides them.
    pub fn list_sessions_including(&self, include_archived: bool) -> Result<Vec<Session>> {
        let conn = self.read_conn();
        let sql = if include_archived {
            "SELECT id, name, cwd, status, model, created_at, updated_at,
                    parent_id, forked_from_seq, worktree, origin, mode, agent, archived, plan_model, interrupt, ask, project_id, role, name_source, auto_name_turns
             FROM sessions ORDER BY updated_at DESC, created_at DESC"
        } else {
            "SELECT id, name, cwd, status, model, created_at, updated_at,
                    parent_id, forked_from_seq, worktree, origin, mode, agent, archived, plan_model, interrupt, ask, project_id, role, name_source, auto_name_turns
             FROM sessions WHERE archived = 0 ORDER BY updated_at DESC, created_at DESC"
        };
        let mut stmt = conn.prepare(sql)?;
        let rows = stmt.query_map([], row_to_session)?;
        let mut sessions = Vec::new();
        for row in rows {
            sessions.push(row?);
        }
        Ok(sessions)
    }

    pub fn get_session(&self, id: &str) -> Result<Option<Session>> {
        let conn = self.read_conn();
        Ok(conn
            .query_row(
                "SELECT id, name, cwd, status, model, created_at, updated_at,
                        parent_id, forked_from_seq, worktree, origin, mode, agent, archived, plan_model, interrupt, ask, project_id, role, name_source, auto_name_turns
                 FROM sessions WHERE id = ?1",
                params![id],
                row_to_session,
            )
            .optional()?)
    }

    /// Change a session's interrupt policy. The legacy `ask` column mirrors it
    /// so tools that still read the old column see the same autonomy level.
    /// Returns the updated row, or `None` when the session does not exist.
    pub fn set_session_interrupt(
        &self,
        id: &str,
        policy: InterruptPolicy,
    ) -> Result<Option<Session>> {
        let conn = self.conn();
        let changed = conn.execute(
            "UPDATE sessions SET interrupt = ?1, ask = ?1, updated_at = ?2 WHERE id = ?3",
            params![policy.as_str(), now_ms(), id],
        )?;
        if changed == 0 {
            return Ok(None);
        }
        Ok(conn
            .query_row(
                "SELECT id, name, cwd, status, model, created_at, updated_at,
                        parent_id, forked_from_seq, worktree, origin, mode, agent, archived, plan_model,
                        interrupt, ask, project_id, role, name_source, auto_name_turns
                 FROM sessions WHERE id = ?1",
                params![id],
                row_to_session,
            )
            .optional()?)
    }

    /// Change a session's persisted execution mode. Returns the updated row,
    /// or `None` when the session does not exist.
    pub fn set_session_mode(&self, id: &str, mode: SessionMode) -> Result<Option<Session>> {
        let conn = self.conn();
        let changed = conn.execute(
            "UPDATE sessions SET mode = ?1, updated_at = ?2 WHERE id = ?3",
            params![mode.as_str(), now_ms(), id],
        )?;
        if changed == 0 {
            return Ok(None);
        }
        Ok(conn
            .query_row(
                "SELECT id, name, cwd, status, model, created_at, updated_at,
                        parent_id, forked_from_seq, worktree, origin, mode, agent, archived, plan_model, interrupt, ask, project_id, role, name_source, auto_name_turns
                 FROM sessions WHERE id = ?1",
                params![id],
                row_to_session,
            )
            .optional()?)
    }

    /// Change a session's pinned normal model. `None` falls back to the
    /// configured `execute` role, then the daemon default.
    pub fn set_session_model(&self, id: &str, model: Option<&str>) -> Result<Option<Session>> {
        let conn = self.conn();
        let changed = conn.execute(
            "UPDATE sessions SET model = ?1, updated_at = ?2 WHERE id = ?3",
            params![model, now_ms(), id],
        )?;
        if changed == 0 {
            return Ok(None);
        }
        Ok(conn
            .query_row(
                "SELECT id, name, cwd, status, model, created_at, updated_at,
                        parent_id, forked_from_seq, worktree, origin, mode, agent, archived, plan_model, interrupt, ask, project_id, role, name_source, auto_name_turns
                 FROM sessions WHERE id = ?1",
                params![id],
                row_to_session,
            )
            .optional()?)
    }

    /// Change a session's Plan-mode model. `None` falls back to the configured
    /// `plan` role, then the session's normal model.
    pub fn set_session_plan_model(&self, id: &str, model: Option<&str>) -> Result<Option<Session>> {
        let conn = self.conn();
        let changed = conn.execute(
            "UPDATE sessions SET plan_model = ?1, updated_at = ?2 WHERE id = ?3",
            params![model, now_ms(), id],
        )?;
        if changed == 0 {
            return Ok(None);
        }
        Ok(conn
            .query_row(
                "SELECT id, name, cwd, status, model, created_at, updated_at,
                        parent_id, forked_from_seq, worktree, origin, mode, agent, archived, plan_model, interrupt, ask, project_id, role, name_source, auto_name_turns
                 FROM sessions WHERE id = ?1",
                params![id],
                row_to_session,
            )
            .optional()?)
    }

    /// Change a session's primary agent. `None` restores the built-in default.
    pub fn set_session_agent(&self, id: &str, agent: Option<&str>) -> Result<Option<Session>> {
        let conn = self.conn();
        let changed = conn.execute(
            "UPDATE sessions SET agent = ?1, updated_at = ?2 WHERE id = ?3",
            params![agent, now_ms(), id],
        )?;
        if changed == 0 {
            return Ok(None);
        }
        Ok(conn
            .query_row(
                "SELECT id, name, cwd, status, model, created_at, updated_at,
                        parent_id, forked_from_seq, worktree, origin, mode, agent, archived, plan_model, interrupt, ask, project_id, role, name_source, auto_name_turns
                 FROM sessions WHERE id = ?1",
                params![id],
                row_to_session,
            )
            .optional()?)
    }

    /// Hide or restore a session without deleting its event log.
    pub fn set_session_archived(&self, id: &str, archived: bool) -> Result<Option<Session>> {
        let conn = self.conn();
        let changed = conn.execute(
            "UPDATE sessions SET archived = ?1, updated_at = ?2 WHERE id = ?3",
            params![archived as i64, now_ms(), id],
        )?;
        if changed == 0 {
            return Ok(None);
        }
        Ok(conn
            .query_row(
                "SELECT id, name, cwd, status, model, created_at, updated_at,
                        parent_id, forked_from_seq, worktree, origin, mode, agent, archived, plan_model, interrupt, ask, project_id, role, name_source, auto_name_turns
                 FROM sessions WHERE id = ?1",
                params![id],
                row_to_session,
            )
            .optional()?)
    }

    /// Delete a session only when it has no events, no non-empty draft, and no
    /// worktree. The checks and delete run in one statement so a concurrent
    /// prompt or draft save cannot be lost. Undone events still count as input.
    pub fn delete_session_if_unused(&self, id: &str) -> Result<bool> {
        let conn = self.conn();
        let changed = conn.execute(
            "DELETE FROM sessions
             WHERE id = ?1
               AND worktree IS NULL
               AND NOT EXISTS (
                   SELECT 1 FROM events WHERE events.session_id = ?1
               )
               AND NOT EXISTS (
                   SELECT 1 FROM drafts
                   WHERE drafts.session_id = ?1 AND trim(drafts.text) <> ''
               )",
            params![id],
        )?;
        if changed > 0 {
            let _ = conn.execute(
                "DELETE FROM session_integrations WHERE session_id = ?1",
                params![id],
            );
        }
        Ok(changed > 0)
    }

    /// Delete a session and (via `ON DELETE CASCADE`) its events and draft.
    /// Returns false when the session did not exist.
    pub fn delete_session(&self, id: &str) -> Result<bool> {
        let conn = self.conn();
        let _ = conn.execute(
            "DELETE FROM session_integrations WHERE session_id = ?1",
            params![id],
        );
        let changed = conn.execute("DELETE FROM sessions WHERE id = ?1", params![id])?;
        Ok(changed > 0)
    }

    /// Record that a client just opened this session. Retention keys off this
    /// value, so a prompt scheduled to fire in the background cannot keep an
    /// abandoned session alive the way `updated_at` would.
    pub fn touch_session_access(&self, id: &str) -> Result<()> {
        let conn = self.conn();
        conn.execute(
            "UPDATE sessions SET last_access_at = ?1 WHERE id = ?2",
            params![now_ms(), id],
        )?;
        Ok(())
    }

    /// Sessions nobody has opened since `cutoff_ms`, oldest first. Running
    /// turns are excluded: a live turn may not have persisted a recent access
    /// bump yet and deleting it mid-flight would strand the caller.
    pub fn sessions_idle_since(&self, cutoff_ms: i64) -> Result<Vec<Session>> {
        let conn = self.read_conn();
        let mut stmt = conn.prepare(
            "SELECT id, name, cwd, status, model, created_at, updated_at,
                    parent_id, forked_from_seq, worktree, origin, mode, agent, archived, plan_model, interrupt, ask, project_id, role, name_source, auto_name_turns
             FROM sessions
             WHERE last_access_at > 0 AND last_access_at < ?1 AND status <> 'running'
             ORDER BY last_access_at",
        )?;
        let rows = stmt.query_map(params![cutoff_ms], row_to_session)?;
        let mut sessions = Vec::new();
        for row in rows {
            sessions.push(row?);
        }
        Ok(sessions)
    }

    /// Reset a session to an empty conversation. The row itself (id, name,
    /// cwd, model, worktree) survives so the user keeps the same pane; events,
    /// drafts, goals, schedules and undo snapshots are deleted so a reconnect
    /// sees a brand-new session.
    pub fn reset_session(&self, id: &str) -> Result<Option<Session>> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let exists: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM sessions WHERE id = ?1)",
            params![id],
            |row| row.get(0),
        )?;
        if !exists {
            return Ok(None);
        }
        for (table, column) in [
            ("events", "session_id"),
            ("drafts", "session_id"),
            ("session_goals", "session_id"),
            ("session_schedules", "session_id"),
            ("queued_prompts", "session_id"),
            ("undo_snapshots", "session_id"),
        ] {
            tx.execute(
                &format!("DELETE FROM {table} WHERE {column} = ?1"),
                params![id],
            )?;
        }
        tx.execute(
            "UPDATE sessions SET updated_at = ?1 WHERE id = ?2",
            params![now_ms(), id],
        )?;
        tx.commit()?;
        drop(conn);
        self.get_session(id)
    }

    /// Insert a previously exported event without re-numbering it. Export and
    /// import preserve sequence numbers so compaction ranges keep working.
    pub fn insert_event(&self, event: &Event) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let payload_text = serde_json::to_string(&event.payload)?;
        tx.execute(
            "INSERT INTO events (session_id, seq, ts, kind, payload)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                event.session_id,
                event.seq as i64,
                event.ts,
                event.kind.as_str(),
                payload_text
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Hide the newest user turn (the last `user_message` and everything after
    /// it) from `events()` and the transcript. Each undo gets its own marker so
    /// repeated undo/redo behaves like a stack.
    pub fn undo_last_turn(&self, id: &str) -> Result<Option<usize>> {
        let Some(cutoff) = self.last_visible_user_turn(id)? else {
            return Ok(None);
        };
        let round = self.next_rewind_round(id)?;
        Ok(Some(self.rewind_to(id, cutoff, round)?))
    }

    /// Allocate the next rewind round for a session. Rounds are shared by the
    /// `events.undone` marker and `undo_snapshots`, so a files-only rewind
    /// (which hides no events) still gets a distinct redo slot.
    pub fn next_rewind_round(&self, id: &str) -> Result<i64> {
        let conn = self.read_conn();
        let round: i64 = conn.query_row(
            "SELECT MAX(round) FROM (
                 SELECT COALESCE(MAX(undone), 0) AS round
                 FROM events WHERE session_id = ?1
                 UNION ALL
                 SELECT COALESCE(MAX(round), 0) AS round
                 FROM undo_snapshots WHERE session_id = ?1
             )",
            params![id],
            |row| row.get(0),
        )?;
        Ok(round + 1)
    }

    /// Hide every visible event at or after `cutoff` under `round`.
    pub fn rewind_to(&self, id: &str, cutoff: u64, round: i64) -> Result<usize> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let count = tx.execute(
            "UPDATE events SET undone = ?1
             WHERE session_id = ?2 AND seq >= ?3 AND undone = 0",
            params![round, id, cutoff],
        )?;
        tx.execute(
            "UPDATE sessions SET updated_at = ?1 WHERE id = ?2",
            params![now_ms(), id],
        )?;
        tx.commit()?;
        Ok(count)
    }

    /// Hide every visible event in `start..end` under `round`. `None` hides
    /// through the end of the log. Used to remove one turn without touching the
    /// turns that follow it.
    pub fn hide_range(&self, id: &str, start: u64, end: Option<u64>, round: i64) -> Result<usize> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let count = match end {
            Some(end) => tx.execute(
                "UPDATE events SET undone = ?1
                 WHERE session_id = ?2 AND seq >= ?3 AND seq < ?4 AND undone = 0",
                params![round, id, start, end],
            )?,
            None => tx.execute(
                "UPDATE events SET undone = ?1
                 WHERE session_id = ?2 AND seq >= ?3 AND undone = 0",
                params![round, id, start],
            )?,
        };
        tx.execute(
            "UPDATE sessions SET updated_at = ?1 WHERE id = ?2",
            params![now_ms(), id],
        )?;
        tx.commit()?;
        Ok(count)
    }

    /// Restore the most recent rewind batch.
    pub fn redo_last_undo(&self, id: &str) -> Result<Option<usize>> {
        let Some(round) = self.last_rewind_round(id)? else {
            return Ok(None);
        };
        Ok(Some(self.redo_round(id, round)?))
    }

    /// Unhide the events hidden under `round`. Files-only rounds have no such
    /// events, so this returns 0 and only the snapshot is restored.
    pub fn redo_round(&self, id: &str, round: i64) -> Result<usize> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let count = tx.execute(
            "UPDATE events SET undone = 0 WHERE session_id = ?1 AND undone = ?2",
            params![id, round],
        )?;
        tx.execute(
            "UPDATE sessions SET updated_at = ?1 WHERE id = ?2",
            params![now_ms(), id],
        )?;
        tx.commit()?;
        Ok(count)
    }

    /// Sequence of the newest visible user message, i.e. the first event an
    /// undo would hide. `None` when there is nothing left to undo.
    pub fn last_visible_user_turn(&self, id: &str) -> Result<Option<u64>> {
        let conn = self.read_conn();
        let seq: Option<i64> = conn
            .query_row(
                "SELECT seq FROM events
                 WHERE session_id = ?1 AND undone = 0 AND kind = 'user_message'
                 ORDER BY seq DESC LIMIT 1",
                params![id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(seq.map(|seq| seq as u64))
    }

    /// Whether `seq` is a visible user message, i.e. a valid rewind target.
    pub fn is_visible_user_turn(&self, id: &str, seq: u64) -> Result<bool> {
        let conn = self.read_conn();
        let found: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM events
                 WHERE session_id = ?1 AND seq = ?2 AND undone = 0
                   AND kind = 'user_message'",
                params![id, seq],
                |row| row.get(0),
            )
            .optional()?;
        Ok(found.is_some())
    }

    /// Sequence of the next visible user message after `before`, if any. It
    /// bounds the turn that starts at `before`.
    pub fn next_visible_user_turn(&self, id: &str, before: u64) -> Result<Option<u64>> {
        let conn = self.read_conn();
        let seq: Option<i64> = conn
            .query_row(
                "SELECT seq FROM events
                 WHERE session_id = ?1 AND undone = 0 AND kind = 'user_message' AND seq > ?2
                 ORDER BY seq ASC LIMIT 1",
                params![id, before],
                |row| row.get(0),
            )
            .optional()?;
        Ok(seq.map(|seq| seq as u64))
    }

    /// Newest rewind round, or `None` when nothing has been rewound. Includes
    /// files-only rounds, which have a snapshot row but no hidden events.
    pub fn last_rewind_round(&self, id: &str) -> Result<Option<i64>> {
        let conn = self.read_conn();
        let round: i64 = conn.query_row(
            "SELECT MAX(round) FROM (
                 SELECT COALESCE(MAX(undone), 0) AS round
                 FROM events WHERE session_id = ?1
                 UNION ALL
                 SELECT COALESCE(MAX(round), 0) AS round
                 FROM undo_snapshots WHERE session_id = ?1
             )",
            params![id],
            |row| row.get(0),
        )?;
        Ok((round > 0).then_some(round))
    }

    /// Remember the pre-undo workspace snapshot for a round so redo can put
    /// the files back.
    pub fn record_undo_snapshot(&self, id: &str, round: i64, snapshot_id: &str) -> Result<()> {
        let conn = self.conn();
        conn.execute(
            "INSERT OR REPLACE INTO undo_snapshots (session_id, round, snapshot_id)
             VALUES (?1, ?2, ?3)",
            params![id, round, snapshot_id],
        )?;
        Ok(())
    }

    /// Take (and forget) the snapshot recorded for an undo round.
    pub fn take_undo_snapshot(&self, id: &str, round: i64) -> Result<Option<String>> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let snapshot: Option<String> = tx
            .query_row(
                "SELECT snapshot_id FROM undo_snapshots
                 WHERE session_id = ?1 AND round = ?2",
                params![id, round],
                |row| row.get(0),
            )
            .optional()?;
        if snapshot.is_some() {
            tx.execute(
                "DELETE FROM undo_snapshots WHERE session_id = ?1 AND round = ?2",
                params![id, round],
            )?;
        }
        tx.commit()?;
        Ok(snapshot)
    }

    /// Identity of this store process. A goal armed by another boot comes
    /// back paused instead of silently resuming after a daemon restart.
    pub fn boot_id(&self) -> &str {
        &self.boot_id
    }

    /// Number of read-only connections in the pool. File-backed stores open
    /// [`READ_POOL_SIZE`] of them; in-memory stores share the writer and
    /// report 0.
    pub fn reader_pool_size(&self) -> usize {
        self.readers.len()
    }

    fn row_to_goal(row: &Row<'_>) -> rusqlite::Result<Goal> {
        let stored_status: String = row.get(2)?;
        let status = GoalStatus::from_str(&stored_status).unwrap_or_default();
        Ok(Goal {
            text: row.get(0)?,
            done: status.is_complete(),
            status,
            reason: row.get(3)?,
            rounds: row.get(4)?,
            boot: row.get(5)?,
            created_at: row.get(6)?,
            updated_at: row.get(7)?,
        })
    }

    pub fn goal(&self, id: &str) -> Result<Option<Goal>> {
        let conn = self.read_conn();
        conn.query_row(
            "SELECT text, done, status, reason, rounds, boot,
                    created_at, updated_at
             FROM session_goals WHERE session_id = ?1",
            params![id],
            Self::row_to_goal,
        )
        .optional()
        .map_err(Into::into)
    }

    /// Create or replace the session goal. Replacing starts a fresh active run
    /// with no prior reason or rounds.
    pub fn set_goal(&self, id: &str, text: &str) -> Result<Option<Goal>> {
        let now = now_ms();
        let conn = self.conn();
        let changed = conn.execute(
            "INSERT INTO session_goals
                (session_id, text, done, status, reason, rounds, boot, created_at,
                 updated_at)
             VALUES (?1, ?2, 0, 'active', NULL, 0, ?3, ?4, ?4)
             ON CONFLICT(session_id) DO UPDATE SET
                 text = excluded.text,
                 done = 0,
                 status = 'active',
                 reason = NULL,
                 rounds = 0,
                 boot = excluded.boot,
                 updated_at = excluded.updated_at",
            params![id, text, self.boot_id, now],
        )?;
        drop(conn);
        if changed == 0 {
            return Ok(None);
        }
        self.goal(id)
    }

    pub fn set_goal_done(&self, id: &str, done: bool) -> Result<Option<Goal>> {
        self.set_goal_status(
            id,
            if done {
                GoalStatus::Complete
            } else {
                GoalStatus::Active
            },
        )
    }

    /// Move a goal between lifecycle states. `done` mirrors completion for
    /// clients that predate the status field.
    pub fn set_goal_status(&self, id: &str, status: GoalStatus) -> Result<Option<Goal>> {
        let conn = self.conn();
        let changed = conn.execute(
            "UPDATE session_goals
             SET status = ?1, done = ?2, updated_at = MAX(?3, updated_at + 1)
             WHERE session_id = ?4",
            params![status.as_str(), status.is_complete() as i64, now_ms(), id],
        )?;
        drop(conn);
        if changed == 0 {
            return Ok(None);
        }
        self.goal(id)
    }

    /// Pause an active goal with the reason shown to the user and reviewer.
    pub fn pause_goal(&self, id: &str, reason: &str) -> Result<Option<Goal>> {
        let conn = self.conn();
        let changed = conn.execute(
            "UPDATE session_goals
             SET status = 'paused', done = 0, reason = ?1,
                 updated_at = MAX(?2, updated_at + 1)
             WHERE session_id = ?3 AND status = 'active'",
            params![reason, now_ms(), id],
        )?;
        drop(conn);
        if changed == 0 {
            return Ok(None);
        }
        self.goal(id)
    }

    /// Mark an active goal complete with the reviewer's evidence.
    pub fn complete_goal(&self, id: &str, reason: &str) -> Result<Option<Goal>> {
        let conn = self.conn();
        let changed = conn.execute(
            "UPDATE session_goals
             SET status = 'complete', done = 1, reason = ?1,
                 updated_at = MAX(?2, updated_at + 1)
             WHERE session_id = ?3 AND status != 'complete'",
            params![reason, now_ms(), id],
        )?;
        drop(conn);
        if changed == 0 {
            return Ok(None);
        }
        self.goal(id)
    }

    /// Record one accepted continuation round.
    pub fn record_goal_round(&self, id: &str, rounds: i64, reason: &str) -> Result<Option<Goal>> {
        let conn = self.conn();
        let changed = conn.execute(
            "UPDATE session_goals
             SET rounds = ?1, reason = ?2,
                 updated_at = MAX(?3, updated_at + 1)
             WHERE session_id = ?4",
            params![rounds, reason, now_ms(), id],
        )?;
        drop(conn);
        if changed == 0 {
            return Ok(None);
        }
        self.goal(id)
    }

    /// Resume a paused goal with a fresh continuation count. The boot id is
    /// refreshed so a restart after resuming pauses it again.
    pub fn resume_goal(&self, id: &str) -> Result<Option<Goal>> {
        let conn = self.conn();
        let changed = conn.execute(
            "UPDATE session_goals
             SET status = 'active', done = 0, reason = NULL, rounds = 1,
                 boot = ?1, updated_at = MAX(?2, updated_at + 1)
             WHERE session_id = ?3 AND status = 'paused'",
            params![self.boot_id, now_ms(), id],
        )?;
        drop(conn);
        if changed == 0 {
            return Ok(None);
        }
        self.goal(id)
    }

    /// Create a goal through a tool; fails if the session already has one.
    pub fn create_goal(&self, id: &str, objective: &str) -> Result<Goal> {
        let objective = objective.trim();
        if objective.is_empty() {
            bail!("goal objective must not be empty");
        }
        if objective.chars().count() > MAX_GOAL_OBJECTIVE_CHARS {
            bail!(
                "goal objective is too long ({} chars; max {MAX_GOAL_OBJECTIVE_CHARS})",
                objective.chars().count()
            );
        }
        let now = now_ms();
        let conn = self.conn();
        let session_exists: bool = conn
            .query_row("SELECT 1 FROM sessions WHERE id = ?1", params![id], |_| {
                Ok(())
            })
            .optional()?
            .is_some();
        if !session_exists {
            bail!("unknown session {id}");
        }
        let goal_exists: bool = conn
            .query_row(
                "SELECT 1 FROM session_goals WHERE session_id = ?1",
                params![id],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        if goal_exists {
            bail!("session {id} already has a goal; use goals_update_goal to change it");
        }
        conn.execute(
            "INSERT INTO session_goals
                (session_id, text, done, status, reason, rounds, boot, created_at,
                 updated_at)
             VALUES (?1, ?2, 0, 'active', NULL, 0, ?3, ?4, ?4)",
            params![id, objective, self.boot_id, now],
        )?;
        drop(conn);
        self.goal(id)?
            .ok_or_else(|| anyhow::anyhow!("goal row vanished after insert"))
    }

    /// Update only the given fields of an existing goal. `Ok(None)` means the
    /// session has no goal; omitted fields keep their stored values.
    pub fn update_goal(
        &self,
        id: &str,
        objective: Option<&str>,
        status: Option<GoalStatus>,
    ) -> Result<Option<Goal>> {
        if let Some(text) = objective {
            let text = text.trim();
            if text.is_empty() {
                bail!("goal objective must not be empty");
            }
            if text.chars().count() > MAX_GOAL_OBJECTIVE_CHARS {
                bail!(
                    "goal objective is too long ({} chars; max {MAX_GOAL_OBJECTIVE_CHARS})",
                    text.chars().count()
                );
            }
        }
        let now = now_ms();
        let conn = self.conn();
        let current = conn
            .query_row(
                "SELECT text, status FROM session_goals WHERE session_id = ?1",
                params![id],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()?;
        let Some((current_text, current_status)) = current else {
            return Ok(None);
        };
        let next_text = objective
            .map(|text| text.trim().to_string())
            .unwrap_or(current_text);
        let next_status =
            status.unwrap_or_else(|| GoalStatus::from_str(&current_status).unwrap_or_default());
        // An explicit active transition re-arms the goal for this process; a
        // goal armed on another boot is paused at startup.
        let boot = if next_status == GoalStatus::Active {
            self.boot_id.as_str()
        } else {
            ""
        };
        let changed = conn.execute(
            "UPDATE session_goals
             SET text = ?1, status = ?2, done = ?3, boot = ?4,
                 updated_at = MAX(?5, updated_at + 1)
             WHERE session_id = ?6",
            params![
                next_text,
                next_status.as_str(),
                next_status.is_complete() as i64,
                boot,
                now,
                id
            ],
        )?;
        drop(conn);
        if changed == 0 {
            return Ok(None);
        }
        self.goal(id)
    }

    /// Pause active goals left by an earlier daemon process, drop their queued
    /// goal prompts, and return the paused rows so the daemon can broadcast.
    pub fn pause_stale_goals(&self) -> Result<Vec<(String, Goal)>> {
        let conn = self.conn();
        let mut statement = conn.prepare(
            "SELECT session_id FROM session_goals
             WHERE status = 'active' AND boot != ?1",
        )?;
        let ids: Vec<String> = statement
            .query_map(params![self.boot_id], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        drop(statement);
        let now = now_ms();
        for id in &ids {
            conn.execute(
                "UPDATE session_goals
                 SET status = 'paused', done = 0,
                     reason = 'The server restarted while the goal was active',
                     updated_at = MAX(?1, updated_at + 1)
                 WHERE session_id = ?2",
                params![now, id],
            )?;
            conn.execute(
                "DELETE FROM queued_prompts WHERE session_id = ?1 AND origin = 'goal'",
                params![id],
            )?;
        }
        drop(conn);
        let mut goals = Vec::new();
        for id in ids {
            if let Some(goal) = self.goal(&id)? {
                goals.push((id, goal));
            }
        }
        Ok(goals)
    }

    pub fn clear_goal(&self, id: &str) -> Result<bool> {
        let conn = self.conn();
        let changed = conn.execute(
            "DELETE FROM session_goals WHERE session_id = ?1",
            params![id],
        )?;
        Ok(changed > 0)
    }

    pub fn add_schedule(
        &self,
        id: &str,
        session_id: &str,
        kind: &str,
        prompt: &str,
        interval_secs: u64,
        next_at: i64,
    ) -> Result<Option<Schedule>> {
        let created_at = now_ms();
        let conn = self.conn();
        let changed = conn.execute(
            "INSERT INTO session_schedules
                (id, session_id, kind, prompt, interval_secs, next_at, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                id,
                session_id,
                kind,
                prompt,
                interval_secs as i64,
                next_at,
                created_at
            ],
        )?;
        drop(conn);
        if changed == 0 {
            return Ok(None);
        }
        Ok(Some(Schedule {
            id: id.to_string(),
            session_id: session_id.to_string(),
            kind: kind.to_string(),
            prompt: prompt.to_string(),
            interval_secs,
            next_at,
            created_at,
        }))
    }

    pub fn list_schedules(&self, session_id: Option<&str>) -> Result<Vec<Schedule>> {
        let conn = self.read_conn();
        let mut statement = conn.prepare(
            "SELECT id, session_id, kind, prompt, interval_secs, next_at, created_at
             FROM session_schedules
             WHERE (?1 IS NULL OR session_id = ?1)
             ORDER BY next_at, created_at",
        )?;
        let rows = statement.query_map(params![session_id], row_to_schedule)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    /// Schedules whose fire time has passed, skipping archived sessions.
    pub fn due_schedules(&self, now: i64) -> Result<Vec<Schedule>> {
        let conn = self.read_conn();
        let mut statement = conn.prepare(
            "SELECT s.id, s.session_id, s.kind, s.prompt, s.interval_secs, s.next_at,
                    s.created_at
             FROM session_schedules s
             JOIN sessions ON sessions.id = s.session_id
             WHERE s.next_at <= ?1 AND sessions.archived = 0
             ORDER BY s.next_at",
        )?;
        let rows = statement.query_map(params![now], row_to_schedule)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    pub fn advance_schedule(&self, id: &str, next_at: i64) -> Result<bool> {
        let conn = self.conn();
        let changed = conn.execute(
            "UPDATE session_schedules SET next_at = ?1 WHERE id = ?2",
            params![next_at, id],
        )?;
        Ok(changed > 0)
    }

    pub fn remove_schedule(&self, id: &str) -> Result<bool> {
        let conn = self.conn();
        let changed = conn.execute("DELETE FROM session_schedules WHERE id = ?1", params![id])?;
        Ok(changed > 0)
    }

    pub fn remove_schedules(&self, session_id: &str, kind: Option<&str>) -> Result<usize> {
        let conn = self.conn();
        let changed = conn.execute(
            "DELETE FROM session_schedules
             WHERE session_id = ?1 AND (?2 IS NULL OR kind = ?2)",
            params![session_id, kind],
        )?;
        Ok(changed)
    }

    /// Append (`front == false`) or retry (`front == true`) a prompt on a
    /// session's queue. Returns how many prompts are now waiting.
    ///
    /// Positions are relative, not indices: appending uses `max + 1` and
    /// pushing back to the head uses `min - 1`, so neither has to rewrite the
    /// rows already stored.
    pub fn push_queued(
        &self,
        session_id: &str,
        text: &str,
        images: &[String],
        front: bool,
    ) -> Result<usize> {
        self.push_queued_with_origin(session_id, text, images, front, None)
    }

    /// Queue a prompt with provenance (`Some("goal")` for synthetic goal
    /// prompts), preserving it through `take_queued`.
    pub fn push_queued_with_origin(
        &self,
        session_id: &str,
        text: &str,
        images: &[String],
        front: bool,
        origin: Option<&str>,
    ) -> Result<usize> {
        let images = serde_json::to_string(images)?;
        let conn = self.conn();
        let (position, waiting): (i64, i64) = conn.query_row(
            "SELECT CASE WHEN ?2 THEN COALESCE(MIN(position), 1) - 1
                         ELSE COALESCE(MAX(position), 0) + 1 END,
                    COUNT(*)
             FROM queued_prompts WHERE session_id = ?1",
            params![session_id, front],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        conn.execute(
            "INSERT INTO queued_prompts
                (session_id, position, text, images, origin, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![session_id, position, text, images, origin, now_ms()],
        )?;
        Ok(waiting.max(0) as usize + 1)
    }

    /// Remove and return the oldest queued prompt for a session.
    pub fn take_queued(&self, session_id: &str) -> Result<Option<QueuedPromptRow>> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let head = tx
            .query_row(
                "SELECT position, text, images, origin FROM queued_prompts
                 WHERE session_id = ?1 ORDER BY position LIMIT 1",
                params![session_id],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, Option<String>>(3)?,
                    ))
                },
            )
            .optional()?;
        let Some((position, text, images, origin)) = head else {
            return Ok(None);
        };
        tx.execute(
            "DELETE FROM queued_prompts WHERE session_id = ?1 AND position = ?2",
            params![session_id, position],
        )?;
        tx.commit()?;
        drop(conn);
        Ok(Some(QueuedPromptRow {
            text,
            images: decode_images(&images),
            origin,
        }))
    }

    /// Prompts still waiting in `session_id`, oldest first.
    pub fn list_queued(&self, session_id: &str) -> Result<Vec<QueuedPromptRow>> {
        let conn = self.read_conn();
        let mut statement = conn.prepare(
            "SELECT text, images, origin FROM queued_prompts
             WHERE session_id = ?1 ORDER BY position",
        )?;
        let rows = statement.query_map(params![session_id], queued_row)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    /// Every waiting prompt, grouped by session, oldest first. A daemon
    /// restart uses this to resume the queues it inherited.
    pub fn list_all_queued(&self) -> Result<Vec<(String, QueuedPromptRow)>> {
        let conn = self.read_conn();
        let mut statement = conn.prepare(
            "SELECT session_id, text, images, origin FROM queued_prompts
             ORDER BY session_id, position",
        )?;
        let rows =
            statement.query_map([], |row| Ok((row.get::<_, String>(0)?, queued_row(row)?)))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    /// Drop every queued prompt for a session, returning how many were removed.
    pub fn clear_queued(&self, session_id: &str) -> Result<usize> {
        let conn = self.conn();
        let changed = conn.execute(
            "DELETE FROM queued_prompts WHERE session_id = ?1",
            params![session_id],
        )?;
        Ok(changed)
    }

    /// Drop queued prompts with one provenance (for example `"goal"` when a
    /// goal pauses or is replaced), leaving user prompts queued.
    pub fn clear_queued_origin(&self, session_id: &str, origin: &str) -> Result<usize> {
        let conn = self.conn();
        let changed = conn.execute(
            "DELETE FROM queued_prompts WHERE session_id = ?1 AND origin = ?2",
            params![session_id, origin],
        )?;
        Ok(changed)
    }

    /// Highest event sequence in a session, or `None` when the session has no
    /// events (or does not exist).
    pub fn max_seq(&self, id: &str) -> Result<u64> {
        let conn = self.read_conn();
        let max: i64 = conn.query_row(
            "SELECT COALESCE(MAX(seq), 0) FROM events WHERE session_id = ?1",
            params![id],
            |row| row.get(0),
        )?;
        Ok(max as u64)
    }

    /// Point a session at a different cwd (used when a worktree is removed) and
    /// optionally clear its worktree marker.
    pub fn set_session_cwd(
        &self,
        id: &str,
        cwd: &Path,
        worktree: Option<&Path>,
    ) -> Result<Option<Session>> {
        let conn = self.conn();
        let changed = conn.execute(
            "UPDATE sessions SET cwd = ?1, worktree = ?2, updated_at = ?3 WHERE id = ?4",
            params![
                cwd.to_string_lossy(),
                worktree.map(|path| path.to_string_lossy()),
                now_ms(),
                id,
            ],
        )?;
        drop(conn);
        if changed == 0 {
            return Ok(None);
        }
        self.get_session(id)
    }

    pub fn session_count(&self) -> Result<usize> {
        let conn = self.read_conn();
        let count: i64 = conn.query_row("SELECT COUNT(*) FROM sessions", [], |row| row.get(0))?;
        Ok(count as usize)
    }

    /// Whether the session has at least one user turn. Used by the idle
    /// auto-ready scanner to avoid queuing a pristine session.
    pub fn has_user_message(&self, session_id: &str) -> Result<bool> {
        let conn = self.read_conn();
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM events WHERE session_id = ?1 AND kind = 'user_message'",
            params![session_id],
            |row| row.get(0),
        )?;
        Ok(count > 0)
    }

    /// Unsent prompt for a session; `(text, updated_at)` with empty defaults.
    pub fn get_draft(&self, session_id: &str) -> Result<(String, i64)> {
        let conn = self.read_conn();
        Ok(conn
            .query_row(
                "SELECT text, updated_at FROM drafts WHERE session_id = ?1",
                params![session_id],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
            )
            .optional()?
            .unwrap_or_default())
    }

    /// Store a draft, or delete it when `text` is empty. Returns the new
    /// `updated_at` (0 for a deletion).
    pub fn set_draft(&self, session_id: &str, text: &str) -> Result<i64> {
        let now = now_ms();
        let conn = self.conn();
        if text.is_empty() {
            conn.execute(
                "DELETE FROM drafts WHERE session_id = ?1",
                params![session_id],
            )?;
            return Ok(0);
        }
        conn.execute(
            "INSERT INTO drafts (session_id, text, updated_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(session_id) DO UPDATE SET text = excluded.text, updated_at = excluded.updated_at",
            params![session_id, text, now],
        )?;
        Ok(now)
    }

    /// Copy the prefix `seq < at_seq` of `source_id` (all of it when `at_seq`
    /// is `None`) into a new, idle session. Files are not copied: `cwd` defaults
    /// to the source's workspace, and `worktree` records an optional git
    /// worktree the caller created for the fork.
    ///
    /// Returns `None` when the source session does not exist. `at_seq` must be
    /// in `1..=max_seq + 1`.
    pub fn fork_session(
        &self,
        source_id: &str,
        at_seq: Option<u64>,
        name: &str,
        cwd: Option<&Path>,
        worktree: Option<&Path>,
    ) -> Result<Option<Session>> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        struct ForkSource {
            cwd: String,
            model: Option<String>,
            plan_model: Option<String>,
            mode: String,
            agent: Option<String>,
            interrupt: Option<String>,
            project_id: Option<String>,
        }
        let source: Option<ForkSource> = tx
            .query_row(
                "SELECT cwd, model, plan_model, mode, agent, interrupt, project_id
                 FROM sessions WHERE id = ?1",
                params![source_id],
                |row| {
                    Ok(ForkSource {
                        cwd: row.get(0)?,
                        model: row.get(1)?,
                        plan_model: row.get(2)?,
                        mode: row.get(3)?,
                        agent: row.get(4)?,
                        interrupt: row.get(5)?,
                        project_id: row.get(6)?,
                    })
                },
            )
            .optional()?;
        let Some(ForkSource {
            cwd: source_cwd,
            model,
            plan_model,
            mode,
            agent,
            interrupt,
            project_id,
        }) = source
        else {
            return Ok(None);
        };
        let max_seq: i64 = tx.query_row(
            "SELECT COALESCE(MAX(seq), 0) FROM events WHERE session_id = ?1",
            params![source_id],
            |row| row.get(0),
        )?;
        // Compare in u64: casting a huge `at_seq` to i64 can wrap negative.
        let max_seq = max_seq as u64;
        let upto = match at_seq {
            Some(at) if at >= 1 && at <= max_seq + 1 => at,
            Some(_) => bail!("at_seq must be between 1 and {}", max_seq + 1),
            // The cut is exclusive, so "everything" is one past the last seq.
            None => max_seq + 1,
        };
        let upto = upto as i64;

        let cwd = cwd
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from(source_cwd));
        let mut session = Session::new(uuid::Uuid::new_v4().to_string(), name, cwd);
        session.model = model;
        session.plan_model = plan_model;
        session.agent = agent;
        session.parent_id = Some(source_id.to_string());
        session.forked_from_seq = Some(upto as u64);
        session.worktree = worktree.map(Path::to_path_buf);
        session.origin = eix_core::SessionOrigin::Fork;
        session.archived = false;
        session.mode = mode.parse().unwrap_or_default();
        session.interrupt = interrupt
            .and_then(|value| value.parse().ok())
            .unwrap_or_default();
        // A fork belongs to the source's project, but it is never a second
        // coordinator: one project has at most one.
        session.project_id = project_id;
        session.role = ProjectRole::Worker;
        tx.execute(
            "INSERT INTO sessions
                (id, name, cwd, status, model, plan_model, parent_id, forked_from_seq, worktree, origin,
                 mode, agent, interrupt, ask, archived, created_at, updated_at, last_access_at,
                 project_id, role)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20)",
            params![
                session.id,
                session.name,
                session.cwd.to_string_lossy(),
                session.status.as_str(),
                session.model,
                session.plan_model,
                session.parent_id,
                session.forked_from_seq.map(|seq| seq as i64),
                session.worktree.as_ref().map(|path| path.to_string_lossy()),
                session.origin.as_str(),
                session.mode.as_str(),
                session.agent,
                session.interrupt.as_str(),
                session.interrupt.as_str(),
                session.archived as i64,
                session.created_at,
                session.updated_at,
                // Creating a session is itself the first access, so a brand new
                // row is never eligible for retention.
                session.updated_at,
                session.project_id,
                session.role.as_str(),
            ],
        )?;
        // Sequence numbers are preserved: the fork keeps the source's prefix
        // exactly, so a ledger rebuilt from the copy matches.
        tx.execute(
            "INSERT INTO events (session_id, seq, ts, kind, payload)
             SELECT ?1, seq, ts, kind, payload FROM events
             WHERE session_id = ?2 AND seq < ?3",
            params![session.id, source_id, upto],
        )?;
        tx.commit()?;
        Ok(Some(session))
    }

    pub fn rename_session(&self, id: &str, name: &str) -> Result<Option<Session>> {
        self.rename_session_from(id, name, NameSource::Auto)
    }

    /// Rename and record where the name came from.
    ///
    /// `auto_name_turns` is left alone on purpose: it counts the session's
    /// completed turns, not the turns since the last rename, so a failed or
    /// no-op attempt cannot shift the schedule off its fixed turn numbers.
    pub fn rename_session_from(
        &self,
        id: &str,
        name: &str,
        source: NameSource,
    ) -> Result<Option<Session>> {
        let conn = self.conn();
        let changed = conn.execute(
            "UPDATE sessions SET name = ?1, name_source = ?2, updated_at = ?3 WHERE id = ?4",
            params![name, source.as_str(), now_ms(), id],
        )?;
        drop(conn);
        if changed == 0 {
            return Ok(None);
        }
        self.get_session(id)
    }

    /// Count one completed turn towards the next periodic rename.
    pub fn bump_auto_name_turns(&self, id: &str) -> Result<i64> {
        let conn = self.conn();
        conn.execute(
            "UPDATE sessions SET auto_name_turns = auto_name_turns + 1 WHERE id = ?1",
            params![id],
        )?;
        Ok(conn.query_row(
            "SELECT auto_name_turns FROM sessions WHERE id = ?1",
            params![id],
            |row| row.get::<_, i64>(0),
        )?)
    }

    pub fn set_status(&self, id: &str, status: SessionStatus) -> Result<Option<Session>> {
        let conn = self.conn();
        let changed = conn.execute(
            "UPDATE sessions SET status = ?1, updated_at = ?2 WHERE id = ?3",
            params![status.as_str(), now_ms(), id],
        )?;
        drop(conn);
        if changed == 0 {
            return Ok(None);
        }
        self.get_session(id)
    }

    /// Append one event, assigning the next per-session sequence number. Also
    /// bumps `sessions.updated_at` so list ordering reflects activity.
    pub fn append_event(&self, id: &str, kind: EventKind, payload: Value) -> Result<Event> {
        let mut events = self.write_batch(id, None, &[(kind, payload)])?;
        events
            .pop()
            .ok_or_else(|| anyhow::anyhow!("append produced no event"))
    }

    /// Append several events in one transaction.
    ///
    /// One call chain (a status flip plus its event, or a batch of tool events)
    /// pays one commit and one `sessions.updated_at` write instead of one per
    /// event. The commit is the durability point: a reader never sees a
    /// partially written batch, because rows stay invisible until commit.
    pub fn append_events(&self, id: &str, events: &[(EventKind, Value)]) -> Result<Vec<Event>> {
        self.write_batch(id, None, events)
    }

    /// Write a session status change and events in one transaction.
    pub fn set_status_with_events(
        &self,
        id: &str,
        status: SessionStatus,
        events: &[(EventKind, Value)],
    ) -> Result<Vec<Event>> {
        self.write_batch(id, Some(status), events)
    }

    /// One transaction, retried once, then degraded to per-event appends.
    ///
    /// The retry covers a transient `SQLITE_BUSY`. If it fails again the batch
    /// is written event by event so a user message is not lost because one
    /// multi-row transaction cannot commit.
    fn write_batch(
        &self,
        id: &str,
        status: Option<SessionStatus>,
        events: &[(EventKind, Value)],
    ) -> Result<Vec<Event>> {
        match self.write_batch_once(id, status, events) {
            Ok(written) => Ok(written),
            Err(first) => {
                crate::log_warn!(
                    "eixd: session {id} event batch failed, retrying once: {}",
                    eix_core::redact::redact(&format!("{first:#}"))
                );
                match self.write_batch_once(id, status, events) {
                    Ok(written) => Ok(written),
                    Err(second) => {
                        crate::log_error!(
                            "eixd: session {id} event batch failed twice, falling back to \
                             single appends: {}",
                            eix_core::redact::redact(&format!("{second:#}"))
                        );
                        self.write_batch_degraded(id, status, events)
                    }
                }
            }
        }
    }

    fn write_batch_degraded(
        &self,
        id: &str,
        status: Option<SessionStatus>,
        events: &[(EventKind, Value)],
    ) -> Result<Vec<Event>> {
        if let Some(status) = status {
            if self.set_status(id, status)?.is_none() {
                return Err(anyhow::anyhow!("unknown session {id}"));
            }
        }
        let mut written = Vec::with_capacity(events.len());
        for (kind, payload) in events {
            written.push(self.append_event_single(id, *kind, payload.clone())?);
        }
        Ok(written)
    }

    /// Append exactly one event in its own transaction, with no batch retry.
    /// This is the degraded path, so it must not call back into `write_batch`.
    fn append_event_single(&self, id: &str, kind: EventKind, payload: Value) -> Result<Event> {
        let mut events = self.write_batch_once(id, None, &[(kind, payload)])?;
        events
            .pop()
            .ok_or_else(|| anyhow::anyhow!("append produced no event"))
    }

    fn write_batch_once(
        &self,
        id: &str,
        status: Option<SessionStatus>,
        events: &[(EventKind, Value)],
    ) -> Result<Vec<Event>> {
        if status.is_none() && events.is_empty() {
            return Ok(Vec::new());
        }
        let mut conn = self.conn();
        self.write_begins.fetch_add(1, Ordering::Relaxed);
        let tx = conn.transaction()?;
        let ts = now_ms();
        // Statements are hoisted out of the per-event loop: one prepare for the
        // whole batch, reused by every row. A status-only write skips the seq
        // lookup entirely.
        let mut next: i64 = if events.is_empty() {
            0
        } else {
            let mut stmt = self.prepare(
                &tx,
                "SELECT COALESCE(MAX(seq), 0) + 1 FROM events WHERE session_id = ?1",
            )?;
            stmt.query_row(params![id], |row| row.get(0))?
        };
        if let Some(status) = status {
            let mut stmt = self.prepare(
                &tx,
                "UPDATE sessions SET status = ?1, updated_at = ?2 WHERE id = ?3",
            )?;
            if stmt.execute(params![status.as_str(), ts, id])? == 0 {
                anyhow::bail!("unknown session {id}");
            }
        }
        let mut written = Vec::with_capacity(events.len());
        let mut user_access = false;
        {
            let mut insert = self.prepare(
                &tx,
                "INSERT INTO events (session_id, seq, ts, kind, payload)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )?;
            for (kind, payload) in events {
                let payload_text = serde_json::to_string(payload)?;
                insert.execute(params![id, next, ts, kind.as_str(), payload_text])?;
                written.push(Event {
                    session_id: id.to_string(),
                    seq: next as u64,
                    ts,
                    kind: *kind,
                    payload: payload.clone(),
                });
                next += 1;
                // Only real user input counts as access. Background schedulers
                // and status flips also append events, and a session kept alive
                // solely by a forgotten `/loop` should still be eligible for
                // retention.
                if *kind == EventKind::UserMessage {
                    user_access = true;
                }
            }
        }
        // A status write already touched the row and set `updated_at`; events
        // alone need one bump for the whole batch.
        if status.is_none() && !events.is_empty() {
            let mut stmt =
                self.prepare(&tx, "UPDATE sessions SET updated_at = ?1 WHERE id = ?2")?;
            stmt.execute(params![ts, id])?;
        }
        if user_access {
            let mut stmt =
                self.prepare(&tx, "UPDATE sessions SET last_access_at = ?1 WHERE id = ?2")?;
            stmt.execute(params![ts, id])?;
        }
        #[cfg(test)]
        if self.fail_commits.load(Ordering::SeqCst) > 0 {
            self.fail_commits.fetch_sub(1, Ordering::SeqCst);
            anyhow::bail!("injected commit failure");
        }
        tx.commit()?;
        Ok(written)
    }

    /// Transactions started on the writer connection. A call chain that merges
    /// its writes must show one, not one per event.
    #[cfg(test)]
    pub fn write_begins(&self) -> usize {
        self.write_begins.load(Ordering::Relaxed)
    }

    /// `prepare_cached` requests issued so far. A batch of any size must issue
    /// the same few, so growth here means a prepare drifted into the loop.
    #[cfg(test)]
    pub fn prepare_requests(&self) -> usize {
        self.prepare_requests.load(Ordering::Relaxed)
    }

    /// Make the next `n` commits roll back, for the retry and fallback tests.
    #[cfg(test)]
    pub fn fail_next_commits(&self, n: usize) {
        self.fail_commits.store(n, Ordering::SeqCst);
    }

    /// Checkpoint the WAL from the idle timer instead of the write path.
    ///
    /// `PASSIVE` never waits for readers and never truncates, so it is safe to
    /// run alongside live queries; `retention` still truncates hourly.
    pub fn checkpoint_passive(&self) -> Result<()> {
        let conn = self.conn();
        conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE);")?;
        Ok(())
    }

    /// Async wrapper for [`append_event`](Self::append_event). The write
    /// transaction runs on the blocking pool so a slow commit (or a busy
    /// session's seq scan) does not stall the caller's async task. Turn-loop
    /// writers should prefer this over the synchronous form.
    pub async fn append_event_async(
        self: &Arc<Self>,
        id: &str,
        kind: EventKind,
        payload: Value,
    ) -> Result<Event> {
        let store = Arc::clone(self);
        let id = id.to_string();
        tokio::task::spawn_blocking(move || store.append_event(&id, kind, payload))
            .await
            .context("append event task failed")?
    }

    pub fn events(&self, id: &str) -> Result<Vec<Event>> {
        self.events_after(id, 0)
    }

    /// Async wrapper for full-log reads. `events()` can scan a large session;
    /// keeping it off the runtime thread avoids stalling unrelated sessions.
    pub async fn events_async(self: &Arc<Self>, id: &str) -> Result<Vec<Event>> {
        let store = Arc::clone(self);
        let id = id.to_string();
        tokio::task::spawn_blocking(move || store.events(&id))
            .await
            .context("event query task failed")?
    }

    /// Async wrapper for incremental event reads used by the turn loop.
    pub async fn events_after_async(
        self: &Arc<Self>,
        id: &str,
        after_seq: u64,
    ) -> Result<Vec<Event>> {
        let store = Arc::clone(self);
        let id = id.to_string();
        tokio::task::spawn_blocking(move || store.events_after(&id, after_seq))
            .await
            .context("event query task failed")?
    }

    /// Async wrapper for backwards history pages. The TUI asks for these while
    /// scrolling, and a large page would otherwise run on a runtime thread.
    pub async fn events_before_async(
        self: &Arc<Self>,
        id: &str,
        before_seq: u64,
        limit: usize,
    ) -> Result<(Vec<Event>, bool)> {
        let store = Arc::clone(self);
        let id = id.to_string();
        tokio::task::spawn_blocking(move || store.events_before(&id, before_seq, limit))
            .await
            .context("event query task failed")?
    }

    /// Async wrapper for forward history pages.
    pub async fn events_after_page_async(
        self: &Arc<Self>,
        id: &str,
        after_seq: u64,
        limit: usize,
    ) -> Result<(Vec<Event>, bool)> {
        let store = Arc::clone(self);
        let id = id.to_string();
        tokio::task::spawn_blocking(move || store.events_after_page(&id, after_seq, limit))
            .await
            .context("event query task failed")?
    }

    /// Async wrapper for kind-filtered reads (rewind scans snapshot events).
    pub async fn events_after_kind_async(
        self: &Arc<Self>,
        id: &str,
        after_seq: u64,
        kind: EventKind,
    ) -> Result<Vec<Event>> {
        let store = Arc::clone(self);
        let id = id.to_string();
        tokio::task::spawn_blocking(move || store.events_after_kind(&id, after_seq, kind))
            .await
            .context("event query task failed")?
    }

    pub async fn recent_user_messages_async(
        self: &Arc<Self>,
        id: &str,
        limit: usize,
    ) -> Result<Vec<Event>> {
        let store = Arc::clone(self);
        let id = id.to_string();
        tokio::task::spawn_blocking(move || store.recent_user_messages(&id, limit))
            .await
            .context("event query task failed")?
    }

    /// Async wrapper for daemon counters: the event `COUNT(*)` grows with the
    /// log, and `/stats` must not block a runtime thread.
    pub async fn stats_async(self: &Arc<Self>) -> Result<StoreStats> {
        let store = Arc::clone(self);
        tokio::task::spawn_blocking(move || store.stats())
            .await
            .context("stats query task failed")?
    }

    /// Async wrapper for the blob-reference scan used by GC.
    pub async fn referenced_blob_ids_async(self: &Arc<Self>) -> Result<HashSet<String>> {
        let store = Arc::clone(self);
        tokio::task::spawn_blocking(move || store.referenced_blob_ids())
            .await
            .context("blob reference query task failed")?
    }

    /// Async wrappers for the remaining hot-path store calls: every sync method
    /// holds a `Mutex<Connection>`, so the turn loop and context maintenance
    /// hop to the blocking pool instead of running SQLite on a runtime thread.
    pub async fn clear_queued_async(self: &Arc<Self>, session_id: &str) -> Result<usize> {
        let store = Arc::clone(self);
        let session_id = session_id.to_string();
        let guard = Arc::clone(&self.queue_lock).lock_owned().await;
        tokio::task::spawn_blocking(move || {
            let _guard = guard;
            store.clear_queued(&session_id)
        })
        .await
        .context("queue task failed")?
    }

    pub async fn clear_queued_origin_async(
        self: &Arc<Self>,
        session_id: &str,
        origin: &str,
    ) -> Result<usize> {
        let store = Arc::clone(self);
        let session_id = session_id.to_string();
        let origin = origin.to_string();
        let guard = Arc::clone(&self.queue_lock).lock_owned().await;
        tokio::task::spawn_blocking(move || {
            let _guard = guard;
            store.clear_queued_origin(&session_id, &origin)
        })
        .await
        .context("queue task failed")?
    }

    pub async fn take_queued_async(
        self: &Arc<Self>,
        session_id: &str,
    ) -> Result<Option<QueuedPromptRow>> {
        let store = Arc::clone(self);
        let session_id = session_id.to_string();
        let guard = Arc::clone(&self.queue_lock).lock_owned().await;
        tokio::task::spawn_blocking(move || {
            let _guard = guard;
            store.take_queued(&session_id)
        })
        .await
        .context("queue task failed")?
    }

    pub async fn list_queued_async(
        self: &Arc<Self>,
        session_id: &str,
    ) -> Result<Vec<QueuedPromptRow>> {
        let store = Arc::clone(self);
        let session_id = session_id.to_string();
        tokio::task::spawn_blocking(move || store.list_queued(&session_id))
            .await
            .context("queue task failed")?
    }

    pub async fn push_queued_with_origin_async(
        self: &Arc<Self>,
        session_id: &str,
        text: &str,
        images: &[String],
        front: bool,
        origin: Option<&str>,
    ) -> Result<usize> {
        let store = Arc::clone(self);
        let session_id = session_id.to_string();
        let text = text.to_string();
        let images = images.to_vec();
        let origin = origin.map(str::to_string);
        let guard = Arc::clone(&self.queue_lock).lock_owned().await;
        tokio::task::spawn_blocking(move || {
            let _guard = guard;
            store.push_queued_with_origin(&session_id, &text, &images, front, origin.as_deref())
        })
        .await
        .context("queue task failed")?
    }

    pub async fn get_integration_async(
        self: &Arc<Self>,
        session_id: &str,
    ) -> Result<Option<IntegrationState>> {
        let store = Arc::clone(self);
        let session_id = session_id.to_string();
        tokio::task::spawn_blocking(move || store.get_integration(&session_id))
            .await
            .context("integration task failed")?
    }

    pub async fn bind_next_task_turn_async(
        self: &Arc<Self>,
        session_id: &str,
        turn_id: &str,
    ) -> Result<Option<Task>> {
        let store = Arc::clone(self);
        let session_id = session_id.to_string();
        let turn_id = turn_id.to_string();
        tokio::task::spawn_blocking(move || store.bind_next_task_turn(&session_id, &turn_id))
            .await
            .context("task task failed")?
    }

    pub async fn max_seq_async(self: &Arc<Self>, id: &str) -> Result<u64> {
        let store = Arc::clone(self);
        let id = id.to_string();
        tokio::task::spawn_blocking(move || store.max_seq(&id))
            .await
            .context("event task failed")?
    }

    pub async fn goal_async(self: &Arc<Self>, id: &str) -> Result<Option<Goal>> {
        let store = Arc::clone(self);
        let id = id.to_string();
        tokio::task::spawn_blocking(move || store.goal(&id))
            .await
            .context("goal task failed")?
    }

    pub async fn pause_goal_async(
        self: &Arc<Self>,
        id: &str,
        reason: &str,
    ) -> Result<Option<Goal>> {
        let store = Arc::clone(self);
        let id = id.to_string();
        let reason = reason.to_string();
        tokio::task::spawn_blocking(move || store.pause_goal(&id, &reason))
            .await
            .context("goal task failed")?
    }

    pub async fn complete_goal_async(
        self: &Arc<Self>,
        id: &str,
        reason: &str,
    ) -> Result<Option<Goal>> {
        let store = Arc::clone(self);
        let id = id.to_string();
        let reason = reason.to_string();
        tokio::task::spawn_blocking(move || store.complete_goal(&id, &reason))
            .await
            .context("goal task failed")?
    }

    pub async fn pause_stale_goals_async(self: &Arc<Self>) -> Result<Vec<(String, Goal)>> {
        let store = Arc::clone(self);
        tokio::task::spawn_blocking(move || store.pause_stale_goals())
            .await
            .context("goal task failed")?
    }

    pub async fn reset_session_async(self: &Arc<Self>, id: &str) -> Result<Option<Session>> {
        let store = Arc::clone(self);
        let id = id.to_string();
        tokio::task::spawn_blocking(move || store.reset_session(&id))
            .await
            .context("session task failed")?
    }

    pub async fn child_sessions_async(self: &Arc<Self>, parent_id: &str) -> Result<Vec<Session>> {
        let store = Arc::clone(self);
        let parent_id = parent_id.to_string();
        tokio::task::spawn_blocking(move || store.child_sessions(&parent_id))
            .await
            .context("session task failed")?
    }

    pub async fn sessions_idle_since_async(
        self: &Arc<Self>,
        cutoff_ms: i64,
    ) -> Result<Vec<Session>> {
        let store = Arc::clone(self);
        tokio::task::spawn_blocking(move || store.sessions_idle_since(cutoff_ms))
            .await
            .context("session task failed")?
    }

    pub async fn delete_session_async(self: &Arc<Self>, id: &str) -> Result<bool> {
        let store = Arc::clone(self);
        let id = id.to_string();
        tokio::task::spawn_blocking(move || store.delete_session(&id))
            .await
            .context("session task failed")?
    }

    pub async fn delete_expired_credentials_async(
        self: &Arc<Self>,
        cutoff_ms: i64,
    ) -> Result<usize> {
        let store = Arc::clone(self);
        tokio::task::spawn_blocking(move || store.delete_expired_credentials(cutoff_ms))
            .await
            .context("credential task failed")?
    }

    pub async fn reclaim_space_async(self: &Arc<Self>) -> Result<()> {
        let store = Arc::clone(self);
        tokio::task::spawn_blocking(move || store.reclaim_space())
            .await
            .context("reclaim task failed")?
    }

    pub async fn set_status_with_events_async(
        self: &Arc<Self>,
        id: &str,
        status: SessionStatus,
        events: &[(EventKind, Value)],
    ) -> Result<Vec<Event>> {
        let store = Arc::clone(self);
        let id = id.to_string();
        let events = events.to_vec();
        tokio::task::spawn_blocking(move || store.set_status_with_events(&id, status, &events))
            .await
            .context("status task failed")?
    }

    pub async fn record_goal_round_async(
        self: &Arc<Self>,
        id: &str,
        rounds: i64,
        reason: &str,
    ) -> Result<Option<Goal>> {
        let store = Arc::clone(self);
        let id = id.to_string();
        let reason = reason.to_string();
        tokio::task::spawn_blocking(move || store.record_goal_round(&id, rounds, &reason))
            .await
            .context("goal task failed")?
    }

    pub async fn get_session_async(self: &Arc<Self>, id: &str) -> Result<Option<Session>> {
        let store = Arc::clone(self);
        let id = id.to_string();
        tokio::task::spawn_blocking(move || store.get_session(&id))
            .await
            .context("session task failed")?
    }

    pub async fn create_agent_session_async(
        self: &Arc<Self>,
        session: Session,
        parent_name: &str,
        label: &str,
    ) -> Result<Session> {
        let store = Arc::clone(self);
        let parent_name = parent_name.to_string();
        let label = label.to_string();
        tokio::task::spawn_blocking(move || {
            store.create_agent_session(session, &parent_name, &label)
        })
        .await
        .context("session task failed")?
    }

    pub fn events_after(&self, id: &str, after_seq: u64) -> Result<Vec<Event>> {
        let conn = self.read_conn();
        let mut stmt = conn.prepare(
            "SELECT seq, ts, kind, payload FROM events
             WHERE session_id = ?1 AND seq > ?2 AND undone = 0 ORDER BY seq ASC",
        )?;
        let rows = stmt.query_map(params![id, after_seq], |row| {
            let kind: String = row.get(2)?;
            let payload: String = row.get(3)?;
            Ok(Event {
                session_id: id.to_string(),
                seq: row.get::<_, i64>(0)? as u64,
                ts: row.get(1)?,
                kind: kind.parse::<EventKind>().map_err(|_| {
                    rusqlite::Error::FromSqlConversionFailure(
                        2,
                        rusqlite::types::Type::Text,
                        format!("unknown event kind {kind:?}").into(),
                    )
                })?,
                payload: serde_json::from_str(&payload).unwrap_or(Value::Null),
            })
        })?;
        let mut events = Vec::new();
        for row in rows {
            events.push(row?);
        }
        Ok(events)
    }

    /// One visible event by sequence, for callers that only need its payload.
    pub fn event_at(&self, id: &str, seq: u64) -> Result<Option<Event>> {
        let conn = self.read_conn();
        Ok(conn
            .query_row(
                "SELECT seq, ts, kind, payload FROM events
             WHERE session_id = ?1 AND seq = ?2 AND undone = 0",
                params![id, seq],
                |row| {
                    let kind: String = row.get(2)?;
                    let payload: String = row.get(3)?;
                    Ok(Event {
                        session_id: id.to_string(),
                        seq: row.get::<_, i64>(0)? as u64,
                        ts: row.get(1)?,
                        kind: kind.parse::<EventKind>().map_err(|_| {
                            rusqlite::Error::FromSqlConversionFailure(
                                2,
                                rusqlite::types::Type::Text,
                                format!("unknown event kind {kind:?}").into(),
                            )
                        })?,
                        payload: serde_json::from_str(&payload).unwrap_or(Value::Null),
                    })
                },
            )
            .optional()?)
    }

    /// Fetch up to `limit` events newer than `after_seq`, in ascending order.
    /// The boolean is true when newer events were omitted.
    pub fn events_after_page(
        &self,
        id: &str,
        after_seq: u64,
        limit: usize,
    ) -> Result<(Vec<Event>, bool)> {
        let limit = limit.max(1);
        let fetch = limit.saturating_add(1).min(i64::MAX as usize) as i64;
        let after_seq = after_seq.min(i64::MAX as u64) as i64;
        let conn = self.read_conn();
        let mut stmt = conn.prepare(
            "SELECT seq, ts, kind, payload FROM events
             WHERE session_id = ?1 AND seq > ?2 AND undone = 0
             ORDER BY seq ASC LIMIT ?3",
        )?;
        let rows = stmt.query_map(params![id, after_seq, fetch], |row| {
            let kind: String = row.get(2)?;
            let payload: String = row.get(3)?;
            Ok(Event {
                session_id: id.to_string(),
                seq: row.get::<_, i64>(0)? as u64,
                ts: row.get(1)?,
                kind: kind.parse::<EventKind>().map_err(|_| {
                    rusqlite::Error::FromSqlConversionFailure(
                        2,
                        rusqlite::types::Type::Text,
                        format!("unknown event kind {kind:?}").into(),
                    )
                })?,
                payload: serde_json::from_str(&payload).unwrap_or(Value::Null),
            })
        })?;
        let mut events = Vec::new();
        for row in rows {
            events.push(row?);
        }
        let has_more = events.len() > limit;
        events.truncate(limit);
        Ok((events, has_more))
    }

    /// All events of one kind newer than `after_seq`. Used by rewind to find
    /// snapshots without scanning unrelated messages and tool output.
    pub fn events_after_kind(
        &self,
        id: &str,
        after_seq: u64,
        kind: EventKind,
    ) -> Result<Vec<Event>> {
        let after_seq = after_seq.min(i64::MAX as u64) as i64;
        let conn = self.read_conn();
        let mut stmt = conn.prepare(
            "SELECT seq, ts, kind, payload FROM events
             WHERE session_id = ?1 AND seq > ?2 AND kind = ?3 AND undone = 0
             ORDER BY seq ASC",
        )?;
        let rows = stmt.query_map(params![id, after_seq, kind.as_str()], |row| {
            let kind: String = row.get(2)?;
            let payload: String = row.get(3)?;
            Ok(Event {
                session_id: id.to_string(),
                seq: row.get::<_, i64>(0)? as u64,
                ts: row.get(1)?,
                kind: kind.parse::<EventKind>().map_err(|_| {
                    rusqlite::Error::FromSqlConversionFailure(
                        2,
                        rusqlite::types::Type::Text,
                        format!("unknown event kind {kind:?}").into(),
                    )
                })?,
                payload: serde_json::from_str(&payload).unwrap_or(Value::Null),
            })
        })?;
        let mut events = Vec::new();
        for row in rows {
            events.push(row?);
        }
        Ok(events)
    }

    /// Fetch up to `limit` events older than `before_seq`, in ascending order.
    /// The boolean is true when still older events exist.
    pub fn events_before(
        &self,
        id: &str,
        before_seq: u64,
        limit: usize,
    ) -> Result<(Vec<Event>, bool)> {
        let limit = limit.max(1);
        let fetch = limit.saturating_add(1).min(i64::MAX as usize) as i64;
        let before_seq = before_seq.min(i64::MAX as u64) as i64;
        let conn = self.read_conn();
        let mut stmt = conn.prepare(
            "SELECT seq, ts, kind, payload FROM events
             WHERE session_id = ?1 AND seq < ?2 AND undone = 0
             ORDER BY seq DESC LIMIT ?3",
        )?;
        let rows = stmt.query_map(params![id, before_seq, fetch], |row| {
            let kind: String = row.get(2)?;
            let payload: String = row.get(3)?;
            Ok(Event {
                session_id: id.to_string(),
                seq: row.get::<_, i64>(0)? as u64,
                ts: row.get(1)?,
                kind: kind.parse::<EventKind>().map_err(|_| {
                    rusqlite::Error::FromSqlConversionFailure(
                        2,
                        rusqlite::types::Type::Text,
                        format!("unknown event kind {kind:?}").into(),
                    )
                })?,
                payload: serde_json::from_str(&payload).unwrap_or(Value::Null),
            })
        })?;
        let mut events = Vec::new();
        for row in rows {
            events.push(row?);
        }
        let has_more = events.len() > limit;
        events.truncate(limit);
        events.reverse();
        Ok((events, has_more))
    }

    /// Newest user messages first, capped in SQL. The timeline UI only needs
    /// this event kind; loading the whole session just to filter it is waste.
    pub fn recent_user_messages(&self, id: &str, limit: usize) -> Result<Vec<Event>> {
        self.user_messages_window(id, i64::MIN, u64::MAX, limit)
    }

    pub async fn user_messages_window_async(
        self: &Arc<Self>,
        id: &str,
        since: i64,
        before_seq: u64,
        limit: usize,
    ) -> Result<Vec<Event>> {
        let store = Arc::clone(self);
        let id = id.to_string();
        tokio::task::spawn_blocking(move || {
            store.user_messages_window(&id, since, before_seq, limit)
        })
        .await
        .context("input history query task failed")?
    }

    pub fn user_messages_window(
        &self,
        id: &str,
        since: i64,
        before_seq: u64,
        limit: usize,
    ) -> Result<Vec<Event>> {
        let limit = limit.max(1).min(i64::MAX as usize) as i64;
        let conn = self.read_conn();
        let mut stmt = conn.prepare(
            "SELECT seq, ts, kind, payload FROM events
             WHERE session_id = ?1 AND kind = 'user_message' AND undone = 0
             AND ts >= ?3 AND seq < ?4
             ORDER BY seq DESC LIMIT ?2",
        )?;
        let rows = stmt.query_map(
            params![id, limit, since, before_seq.min(i64::MAX as u64) as i64],
            |row| {
                let kind: String = row.get(2)?;
                let payload: String = row.get(3)?;
                Ok(Event {
                    session_id: id.to_string(),
                    seq: row.get::<_, i64>(0)? as u64,
                    ts: row.get(1)?,
                    kind: kind.parse::<EventKind>().map_err(|_| {
                        rusqlite::Error::FromSqlConversionFailure(
                            2,
                            rusqlite::types::Type::Text,
                            format!("unknown event kind {kind:?}").into(),
                        )
                    })?,
                    payload: serde_json::from_str(&payload).unwrap_or(Value::Null),
                })
            },
        )?;
        let mut events = Vec::new();
        for row in rows {
            events.push(row?);
        }
        Ok(events)
    }

    /// Sessions that were mid-turn when the daemon died. They cannot be resumed
    /// honestly, so the caller marks them as errored.
    pub fn running_sessions(&self) -> Result<Vec<Session>> {
        let conn = self.read_conn();
        let mut stmt = conn.prepare(
            "SELECT id, name, cwd, status, model, created_at, updated_at,
                    parent_id, forked_from_seq, worktree, origin, mode, agent, archived, plan_model, interrupt, ask, project_id, role, name_source, auto_name_turns
             FROM sessions WHERE status IN ('running', 'awaiting_approval', 'awaiting_input')",
        )?;
        let rows = stmt.query_map([], row_to_session)?;
        let mut sessions = Vec::new();
        for row in rows {
            sessions.push(row?);
        }
        Ok(sessions)
    }

    pub fn stats(&self) -> Result<StoreStats> {
        let conn = self.read_conn();
        let sessions: i64 =
            conn.query_row("SELECT COUNT(*) FROM sessions", [], |row| row.get(0))?;
        let archived: i64 = conn.query_row(
            "SELECT COUNT(*) FROM sessions WHERE archived != 0",
            [],
            |row| row.get(0),
        )?;
        let running: i64 = conn.query_row(
            "SELECT COUNT(*) FROM sessions WHERE status IN ('running', 'awaiting_approval', 'awaiting_input')",
            [],
            |row| row.get(0),
        )?;
        let events: i64 = conn.query_row("SELECT COUNT(*) FROM events", [], |row| row.get(0))?;
        let pages: i64 = conn.query_row("PRAGMA page_count", [], |row| row.get(0))?;
        let page_size: i64 = conn.query_row("PRAGMA page_size", [], |row| row.get(0))?;
        Ok(StoreStats {
            sessions: sessions.max(0) as usize,
            archived_sessions: archived.max(0) as usize,
            running_sessions: running.max(0) as usize,
            events: events.max(0) as usize,
            db_bytes: (pages.max(0) as u64).saturating_mul(page_size.max(0) as u64),
        })
    }

    /// Blob ids referenced by any stored user message, including undone
    /// events (redo can bring them back).
    pub fn referenced_blob_ids(&self) -> Result<HashSet<String>> {
        let conn = self.read_conn();
        let mut stmt = conn.prepare(
            "SELECT payload FROM events
             WHERE kind = 'user_message' AND payload LIKE '%\"blob\"%'",
        )?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut ids = HashSet::new();
        for row in rows {
            let payload: Value = serde_json::from_str(&row?).unwrap_or(Value::Null);
            let Some(images) = payload.get("images").and_then(Value::as_array) else {
                continue;
            };
            for image in images {
                if let Some(blob) = image.get("blob").and_then(Value::as_str) {
                    ids.insert(blob.to_string());
                }
            }
        }
        Ok(ids)
    }

    /// The MIME recorded for `blob` in one session's own events, if that
    /// session actually references it.
    ///
    /// `None` covers both "the session never mentioned this blob" and "another
    /// session did": the owner route maps both to 404 so it cannot be used to
    /// probe which blobs exist elsewhere on the machine.
    pub fn session_blob_mime(&self, session_id: &str, blob: &str) -> Result<Option<String>> {
        let conn = self.read_conn();
        let mut stmt = conn.prepare(
            "SELECT payload FROM events
             WHERE session_id = ?1 AND kind = 'user_message' AND payload LIKE '%\"blob\"%'",
        )?;
        let rows = stmt.query_map([session_id], |row| row.get::<_, String>(0))?;
        for row in rows {
            let payload: Value = serde_json::from_str(&row?).unwrap_or(Value::Null);
            let Some(images) = payload.get("images").and_then(Value::as_array) else {
                continue;
            };
            for image in images {
                if image.get("blob").and_then(Value::as_str) == Some(blob) {
                    return Ok(Some(
                        image
                            .get("mime")
                            .and_then(Value::as_str)
                            .unwrap_or("application/octet-stream")
                            .to_string(),
                    ));
                }
            }
        }
        Ok(None)
    }

    /// Async wrapper: the scan above is a table read and must not run on the
    /// runtime thread.
    pub async fn session_blob_mime_async(
        self: &Arc<Self>,
        session_id: &str,
        blob: &str,
    ) -> Result<Option<String>> {
        let store = Arc::clone(self);
        let session_id = session_id.to_string();
        let blob = blob.to_string();
        tokio::task::spawn_blocking(move || store.session_blob_mime(&session_id, &blob))
            .await
            .context("blob reference query task failed")?
    }

    /// Read one plugin storage value. Missing keys are `None`, not an error.
    pub fn plugin_kv_get(&self, plugin: &str, scope: &str, key: &str) -> Result<Option<String>> {
        let conn = self.read_conn();
        Ok(conn
            .query_row(
                "SELECT value FROM plugin_kv
                 WHERE plugin = ?1 AND scope = ?2 AND key = ?3",
                params![plugin, scope, key],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub fn plugin_kv_set(&self, plugin: &str, scope: &str, key: &str, value: &str) -> Result<()> {
        let conn = self.conn();
        let existing_bytes: Option<i64> = conn
            .query_row(
                "SELECT LENGTH(CAST(value AS BLOB)) FROM plugin_kv
                 WHERE plugin = ?1 AND scope = ?2 AND key = ?3",
                params![plugin, scope, key],
                |row| row.get(0),
            )
            .optional()?;
        let (rows, bytes): (i64, i64) = conn.query_row(
            "SELECT COUNT(*), COALESCE(SUM(LENGTH(CAST(value AS BLOB))), 0)
             FROM plugin_kv WHERE plugin = ?1",
            params![plugin],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let next_rows = rows + i64::from(existing_bytes.is_none());
        let next_bytes = bytes - existing_bytes.unwrap_or(0) + value.len() as i64;
        if next_rows > MAX_PLUGIN_STORAGE_ROWS {
            bail!(
                "plugin {plugin} storage exceeds {MAX_PLUGIN_STORAGE_ROWS} rows; \
                 delete keys to free space"
            );
        }
        if next_bytes > MAX_PLUGIN_STORAGE_BYTES {
            bail!(
                "plugin {plugin} storage exceeds {MAX_PLUGIN_STORAGE_BYTES} bytes; \
                 delete keys to free space"
            );
        }
        conn.execute(
            "INSERT INTO plugin_kv (plugin, scope, key, value, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(plugin, scope, key)
             DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
            params![plugin, scope, key, value, now_ms()],
        )?;
        Ok(())
    }

    pub fn plugin_kv_delete(&self, plugin: &str, scope: &str, key: &str) -> Result<bool> {
        let conn = self.conn();
        let changed = conn.execute(
            "DELETE FROM plugin_kv WHERE plugin = ?1 AND scope = ?2 AND key = ?3",
            params![plugin, scope, key],
        )?;
        Ok(changed > 0)
    }

    /// List keys (and values) for one plugin/scope. Values are included so a
    /// plugin can restore a small cursor cache without N round trips.
    pub fn plugin_kv_list(&self, plugin: &str, scope: &str) -> Result<Vec<(String, String)>> {
        let conn = self.read_conn();
        let mut stmt = conn.prepare(
            "SELECT key, value FROM plugin_kv
             WHERE plugin = ?1 AND scope = ?2 ORDER BY key",
        )?;
        let rows = stmt.query_map(params![plugin, scope], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn set_permissions(path: &Path) -> Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if path.exists() {
                let mode = if path.is_dir() { 0o700 } else { 0o600 };
                fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
            }
        }
        // Windows has no `0o600`. The store lives under `%LOCALAPPDATA%`, whose
        // inherited ACL already admits only the owning user and administrators,
        // so this is a deliberate no-op rather than a skipped check: a daemon
        // running as another principal is out of scope, and the socket/pipe
        // access control is what guards the protocol.
        #[cfg(not(unix))]
        let _ = path;
        Ok(())
    }
}

impl Store {
    /// Ensure a queue row exists for a session. Existing state is kept.
    pub fn ensure_integration(
        &self,
        session_id: &str,
        base_branch: Option<&str>,
        worktree_disabled: bool,
    ) -> Result<IntegrationState> {
        let conn = self.conn();
        let now = now_ms();
        conn.execute(
            "INSERT INTO session_integrations
                (session_id, status, stage, base_branch, worktree_disabled, updated_at)
             VALUES (?1, 'pending', NULL, ?2, ?3, ?4)
             ON CONFLICT(session_id) DO UPDATE SET
                base_branch = COALESCE(excluded.base_branch, session_integrations.base_branch),
                worktree_disabled = excluded.worktree_disabled,
                updated_at = excluded.updated_at",
            params![session_id, base_branch, worktree_disabled as i64, now],
        )?;
        integration_row(&conn, session_id)?
            .ok_or_else(|| anyhow::anyhow!("integration row missing"))
    }

    pub fn get_integration(&self, session_id: &str) -> Result<Option<IntegrationState>> {
        let conn = self.read_conn();
        integration_row(&conn, session_id)
    }

    pub fn list_integrations(&self) -> Result<Vec<IntegrationState>> {
        let conn = self.read_conn();
        let mut stmt = conn.prepare(
            "SELECT session_id, status, stage, base_branch, error, log_path, ready_at,
                    next_retry_at, attempts, merged_commit, worktree_disabled, updated_at
             FROM session_integrations
             ORDER BY updated_at DESC",
        )?;
        let rows = stmt.query_map([], row_to_integration)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn save_integration(&self, state: &IntegrationState) -> Result<()> {
        let conn = self.conn();
        conn.execute(
            "INSERT INTO session_integrations
                (session_id, status, stage, base_branch, error, log_path, ready_at,
                 next_retry_at, attempts, merged_commit, worktree_disabled, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
             ON CONFLICT(session_id) DO UPDATE SET
                status = excluded.status,
                stage = excluded.stage,
                base_branch = excluded.base_branch,
                error = excluded.error,
                log_path = excluded.log_path,
                ready_at = excluded.ready_at,
                next_retry_at = excluded.next_retry_at,
                attempts = excluded.attempts,
                merged_commit = excluded.merged_commit,
                worktree_disabled = excluded.worktree_disabled,
                updated_at = excluded.updated_at",
            params![
                state.session_id,
                state.status.as_str(),
                state.stage,
                state.base_branch,
                state.error,
                state.log_path.as_ref().map(|path| path.to_string_lossy()),
                state.ready_at,
                state.next_retry_at,
                state.attempts as i64,
                state.merged_commit,
                state.worktree_disabled as i64,
                state.updated_at,
            ],
        )?;
        Ok(())
    }

    /// Next queue item whose retry time has arrived. Ready items have no
    /// `next_retry_at` and are always eligible.
    pub fn next_integration(&self, now: i64) -> Result<Option<IntegrationState>> {
        let conn = self.read_conn();
        Ok(conn
            .query_row(
                "SELECT session_id, status, stage, base_branch, error, log_path, ready_at,
                        next_retry_at, attempts, merged_commit, worktree_disabled, updated_at
                 FROM session_integrations
                 WHERE status IN ('ready', 'retrying')
                   AND (next_retry_at IS NULL OR next_retry_at <= ?1)
                 ORDER BY COALESCE(ready_at, updated_at), updated_at
                 LIMIT 1",
                params![now],
                row_to_integration,
            )
            .optional()?)
    }

    pub fn delete_integration(&self, session_id: &str) -> Result<()> {
        let conn = self.conn();
        conn.execute(
            "DELETE FROM session_integrations WHERE session_id = ?1",
            params![session_id],
        )?;
        Ok(())
    }

    /// Register a paired client. `token_hash` is the SHA-256 of the plaintext
    /// token, which the caller shows to the client exactly once.
    pub fn create_client_token(&self, name: &str, token_hash: &str) -> Result<ClientToken> {
        self.create_client_token_scoped(name, token_hash, TokenScope::Full)
    }

    /// Register a paired client at an explicit capability level.
    pub fn create_client_token_scoped(
        &self,
        name: &str,
        token_hash: &str,
        scope: TokenScope,
    ) -> Result<ClientToken> {
        let id = format!("ct_{}", &Uuid::new_v4().simple().to_string()[..12]);
        let now = now_ms();
        self.conn().execute(
            "INSERT INTO client_tokens (id, name, token_hash, scope, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![id, name, token_hash, scope.as_str(), now],
        )?;
        Ok(ClientToken {
            id,
            name: name.to_string(),
            scope,
            created_at: now,
            last_used_at: None,
            revoked: false,
        })
    }

    /// Resolve an active token by hash and record its use. `None` means the
    /// token is unknown or revoked.
    pub fn use_client_token(&self, token_hash: &str) -> Result<Option<ClientToken>> {
        let conn = self.conn();
        let row = conn
            .query_row(
                "SELECT id, name, scope, created_at, last_used_at, revoked_at
                 FROM client_tokens WHERE token_hash = ?1",
                params![token_hash],
                row_to_client_token,
            )
            .optional()?;
        let Some(token) = row else {
            return Ok(None);
        };
        if token.revoked {
            return Ok(None);
        }
        let now = now_ms();
        // HTTP authenticates on every request; do not turn that into a write
        // per request. A minute of granularity is enough for `pair list`.
        let recent = token
            .last_used_at
            .is_some_and(|last| now.saturating_sub(last) < 60_000);
        if !recent {
            conn.execute(
                "UPDATE client_tokens SET last_used_at = ?1 WHERE id = ?2",
                params![now, token.id],
            )?;
        }
        Ok(Some(ClientToken {
            last_used_at: Some(if recent {
                token.last_used_at.unwrap_or(now)
            } else {
                now
            }),
            ..token
        }))
    }

    pub fn list_client_tokens(&self) -> Result<Vec<ClientToken>> {
        let conn = self.conn();
        let mut statement = conn.prepare(
            "SELECT id, name, scope, created_at, last_used_at, revoked_at
             FROM client_tokens ORDER BY created_at DESC",
        )?;
        let rows = statement.query_map([], row_to_client_token)?;
        let mut tokens = Vec::new();
        for row in rows {
            tokens.push(row?);
        }
        Ok(tokens)
    }

    pub fn revoke_client_token(&self, id: &str) -> Result<bool> {
        let changed = self.conn().execute(
            "UPDATE client_tokens SET revoked_at = ?1
             WHERE id = ?2 AND revoked_at IS NULL",
            params![now_ms(), id],
        )?;
        Ok(changed > 0)
    }

    /// Drop revoked credentials past the retention window. Active rows are kept
    /// even when they are ancient: losing one would silently unpair a client.
    pub fn delete_expired_credentials(&self, cutoff_ms: i64) -> Result<usize> {
        let conn = self.conn();
        let mut removed = conn.execute(
            "DELETE FROM client_tokens
             WHERE revoked_at IS NOT NULL AND revoked_at < ?1",
            params![cutoff_ms],
        )?;
        removed += conn.execute(
            "DELETE FROM session_shares
             WHERE revoked_at IS NOT NULL AND revoked_at < ?1",
            params![cutoff_ms],
        )?;
        Ok(removed)
    }

    /// Give deleted rows back to the filesystem.
    ///
    /// The WAL is truncated unconditionally: retention runs hourly and the side
    /// file is pure overhead once its frames are checkpointed. The main file is
    /// only rewritten when at least a quarter of its pages are free, because
    /// `VACUUM` copies the whole database and doing that on every pass would
    /// cost more than the space it returns.
    pub fn reclaim_space(&self) -> Result<()> {
        let conn = self.conn();
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
        let pages: i64 = conn.query_row("PRAGMA page_count", [], |row| row.get(0))?;
        let free: i64 = conn.query_row("PRAGMA freelist_count", [], |row| row.get(0))?;
        if pages > 0 && free.saturating_mul(4) > pages {
            conn.execute_batch("VACUUM;")?;
        }
        Ok(())
    }

    /// Create a browser share. The caller has already hashed the generated
    /// password; only the hash and salt reach the database.
    pub fn create_share(
        &self,
        session_id: &str,
        password_hash: &str,
        password_salt: &str,
    ) -> Result<ShareRecord> {
        let id = format!("sh_{}", &Uuid::new_v4().simple().to_string()[..16]);
        let now = now_ms();
        self.conn().execute(
            "INSERT INTO session_shares
                (id, session_id, password_hash, password_salt, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![id, session_id, password_hash, password_salt, now],
        )?;
        Ok(ShareRecord {
            id,
            session_id: session_id.to_string(),
            password_hash: password_hash.to_string(),
            password_salt: password_salt.to_string(),
            created_at: now,
            last_used_at: None,
            revoked: false,
        })
    }

    pub fn share(&self, id: &str) -> Result<Option<ShareRecord>> {
        Ok(self
            .read_conn()
            .query_row(
                "SELECT id, session_id, password_hash, password_salt, created_at,
                        last_used_at, revoked_at
                 FROM session_shares WHERE id = ?1",
                params![id],
                row_to_share,
            )
            .optional()?)
    }

    /// Newest active share for a session. Revoked rows are ignored.
    pub fn active_share(&self, session_id: &str) -> Result<Option<ShareRecord>> {
        Ok(self
            .read_conn()
            .query_row(
                "SELECT id, session_id, password_hash, password_salt, created_at,
                        last_used_at, revoked_at
                 FROM session_shares
                 WHERE session_id = ?1 AND revoked_at IS NULL
                 ORDER BY created_at DESC, rowid DESC LIMIT 1",
                params![session_id],
                row_to_share,
            )
            .optional()?)
    }

    /// All shares, optionally narrowed to one session, newest first.
    pub fn list_shares(&self, session_id: Option<&str>) -> Result<Vec<ShareRecord>> {
        let conn = self.read_conn();
        let (sql, filter) = match session_id {
            Some(id) => (
                "SELECT id, session_id, password_hash, password_salt, created_at,
                        last_used_at, revoked_at
                 FROM session_shares WHERE session_id = ?1
                 ORDER BY created_at DESC, rowid DESC",
                Some(id),
            ),
            None => (
                "SELECT id, session_id, password_hash, password_salt, created_at,
                        last_used_at, revoked_at
                 FROM session_shares ORDER BY created_at DESC, rowid DESC",
                None,
            ),
        };
        let mut statement = conn.prepare(sql)?;
        let rows = match filter {
            Some(id) => statement.query_map(params![id], row_to_share)?,
            None => statement.query_map([], row_to_share)?,
        };
        let mut shares = Vec::new();
        for row in rows {
            shares.push(row?);
        }
        Ok(shares)
    }

    pub fn revoke_share(&self, id: &str) -> Result<bool> {
        let changed = self.conn().execute(
            "UPDATE session_shares SET revoked_at = ?1
             WHERE id = ?2 AND revoked_at IS NULL",
            params![now_ms(), id],
        )?;
        Ok(changed > 0)
    }

    pub fn revoke_shares_for_session(&self, session_id: &str) -> Result<usize> {
        let changed = self.conn().execute(
            "UPDATE session_shares SET revoked_at = ?1
             WHERE session_id = ?2 AND revoked_at IS NULL",
            params![now_ms(), session_id],
        )?;
        Ok(changed)
    }

    /// Record guest activity. HTTP polls would otherwise write a row per
    /// request; a minute of granularity is enough for `share list`.
    pub fn touch_share(&self, id: &str) -> Result<()> {
        let now = now_ms();
        self.conn().execute(
            "UPDATE session_shares SET last_used_at = ?1
             WHERE id = ?2 AND (last_used_at IS NULL OR last_used_at < ?3)",
            params![now, id, now - 60_000],
        )?;
        Ok(())
    }
}

fn row_to_client_token(row: &Row<'_>) -> rusqlite::Result<ClientToken> {
    let scope: String = row.get(2)?;
    Ok(ClientToken {
        id: row.get(0)?,
        name: row.get(1)?,
        scope: TokenScope::from_db(&scope),
        created_at: row.get(3)?,
        last_used_at: row.get(4)?,
        revoked: row.get::<_, Option<i64>>(5)?.is_some(),
    })
}

fn row_to_share(row: &Row<'_>) -> rusqlite::Result<ShareRecord> {
    Ok(ShareRecord {
        id: row.get(0)?,
        session_id: row.get(1)?,
        password_hash: row.get(2)?,
        password_salt: row.get(3)?,
        created_at: row.get(4)?,
        last_used_at: row.get(5)?,
        revoked: row.get::<_, Option<i64>>(6)?.is_some(),
    })
}

fn integration_row(conn: &Connection, session_id: &str) -> Result<Option<IntegrationState>> {
    Ok(conn
        .query_row(
            "SELECT session_id, status, stage, base_branch, error, log_path, ready_at,
                    next_retry_at, attempts, merged_commit, worktree_disabled, updated_at
             FROM session_integrations WHERE session_id = ?1",
            params![session_id],
            row_to_integration,
        )
        .optional()?)
}

fn row_to_integration(row: &Row<'_>) -> rusqlite::Result<IntegrationState> {
    let status_text: String = row.get(1)?;
    let status = status_text.parse::<IntegrationStatus>().map_err(|_| {
        rusqlite::Error::FromSqlConversionFailure(
            1,
            rusqlite::types::Type::Text,
            format!("unknown integration status {status_text:?}").into(),
        )
    })?;
    Ok(IntegrationState {
        session_id: row.get(0)?,
        status,
        stage: row.get(2)?,
        base_branch: row.get(3)?,
        error: row.get(4)?,
        log_path: row.get::<_, Option<String>>(5)?.map(PathBuf::from),
        ready_at: row.get(6)?,
        next_retry_at: row.get(7)?,
        attempts: row.get::<_, i64>(8)? as u32,
        merged_commit: row.get(9)?,
        worktree_disabled: row.get::<_, i64>(10)? != 0,
        updated_at: row.get(11)?,
    })
}

/// One waiting prompt, decoded from `queued_prompts`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueuedPromptRow {
    pub text: String,
    pub images: Vec<String>,
    /// `"goal"` for synthetic kickoff/continuation prompts; `None` for a
    /// prompt a person typed. Preserved through the queue so the next turn
    /// records the same provenance.
    pub origin: Option<String>,
}

fn queued_row(row: &Row<'_>) -> rusqlite::Result<QueuedPromptRow> {
    Ok(QueuedPromptRow {
        text: row.get(0)?,
        images: decode_images(&row.get::<_, String>(1)?),
        origin: row.get(2)?,
    })
}

/// Image lists are stored as a JSON array. A damaged value degrades to "no
/// images" instead of making the whole queue unreadable.
fn decode_images(text: &str) -> Vec<String> {
    serde_json::from_str(text).unwrap_or_default()
}

fn row_to_schedule(row: &Row<'_>) -> rusqlite::Result<Schedule> {
    Ok(Schedule {
        id: row.get(0)?,
        session_id: row.get(1)?,
        kind: row.get(2)?,
        prompt: row.get(3)?,
        interval_secs: row.get::<_, i64>(4)?.max(0) as u64,
        next_at: row.get(5)?,
        created_at: row.get(6)?,
    })
}

fn row_to_session(row: &Row<'_>) -> rusqlite::Result<Session> {
    let status_text: String = row.get(3)?;
    let status = status_text.parse::<SessionStatus>().map_err(|_| {
        rusqlite::Error::FromSqlConversionFailure(
            3,
            rusqlite::types::Type::Text,
            format!("unknown session status {status_text:?}").into(),
        )
    })?;
    Ok(Session {
        id: row.get(0)?,
        name: row.get(1)?,
        cwd: row.get::<_, String>(2)?.into(),
        status,
        model: row.get(4)?,
        created_at: row.get(5)?,
        updated_at: row.get(6)?,
        parent_id: row.get(7)?,
        forked_from_seq: row.get::<_, Option<i64>>(8)?.map(|seq| seq as u64),
        worktree: row.get::<_, Option<String>>(9)?.map(PathBuf::from),
        origin: row
            .get::<_, Option<String>>(10)?
            .and_then(|value| value.parse().ok())
            .unwrap_or_default(),
        mode: row
            .get::<_, Option<String>>(11)?
            .and_then(|value| value.parse().ok())
            .unwrap_or_default(),
        agent: row.get(12)?,
        archived: row.get::<_, i64>(13)? != 0,
        plan_model: row.get(14)?,
        interrupt: row
            .get::<_, Option<String>>(15)?
            .and_then(|value| value.parse().ok())
            .unwrap_or_default(),
        project_id: row.get(17)?,
        role: row
            .get::<_, Option<String>>(18)?
            .and_then(|value| value.parse().ok())
            .unwrap_or_default(),
        // A row written before the column existed reads as `initial`, which
        // keeps the first-turn rename working for it.
        name_source: row
            .get::<_, Option<String>>(19)
            .ok()
            .flatten()
            .and_then(|value| value.parse().ok())
            .unwrap_or_default(),
        auto_name_turns: row.get::<_, Option<i64>>(20).ok().flatten().unwrap_or(0),
    })
}

/// Remove the search index from databases created before the feature was
/// deleted. `schema_meta` records the cleanup so the drops only run once.
fn drop_legacy_search_index(conn: &Connection) -> Result<()> {
    let removed: Option<String> = conn
        .query_row(
            "SELECT value FROM schema_meta WHERE key = 'search.index.v1'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    if removed.is_some() {
        return Ok(());
    }
    // Triggers first: they reference the FTS table, which must go before the
    // content table. `IF EXISTS` keeps this safe for databases that never had
    // the index (including brand-new ones).
    conn.execute_batch(
        "DROP TRIGGER IF EXISTS search_docs_ai;
         DROP TRIGGER IF EXISTS search_docs_ad;
         DROP TRIGGER IF EXISTS search_docs_au;
         DROP TABLE IF EXISTS search_fts;
         DROP TABLE IF EXISTS search_docs;",
    )?;
    conn.execute(
        "INSERT OR REPLACE INTO schema_meta (key, value) VALUES ('search.index.v1', '1')",
        [],
    )?;
    Ok(())
}

/// Add a column to an existing table (SQLite has no `ADD COLUMN IF NOT
/// EXISTS`). Used for migrations that must not break existing databases.
fn add_column(conn: &Connection, table: &str, column: &str, decl: &str) -> Result<()> {
    if !table_has_column(conn, table, column)? {
        conn.execute(
            &format!("ALTER TABLE {table} ADD COLUMN {column} {decl}"),
            [],
        )?;
    }
    Ok(())
}

fn table_has_column(conn: &Connection, table: &str, column: &str) -> Result<bool> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let columns: Vec<String> = stmt
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(columns.iter().any(|name| name == column))
}

/// Move old `(permission, agent)` databases onto the single session mode. The
/// built-in plan/build agents no longer exist, so rows carrying those names are
/// reduced to their mode. Custom agent names are preserved. A marker keeps the
/// mapping from running twice if an old database still has the permission
/// column (we intentionally leave unused columns in place).
fn migrate_session_modes(conn: &Connection) -> Result<()> {
    let migrated: Option<String> = conn
        .query_row(
            "SELECT value FROM schema_meta WHERE key = 'sessions.mode.v1'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    if migrated.is_some() {
        return Ok(());
    }
    if table_has_column(conn, "sessions", "permission")? {
        conn.execute(
            "UPDATE sessions SET mode = CASE
                 WHEN agent = 'plan'
                   OR permission IN ('read-only', 'readonly', 'read_only') THEN 'plan'
                 WHEN permission IN ('full', 'bypass') THEN 'full'
                 ELSE 'build'
             END",
            [],
        )?;
    } else {
        // A very old database may predate the permission column. The agent name
        // still carries the read-only/planning intent.
        conn.execute("UPDATE sessions SET mode = 'plan' WHERE agent = 'plan'", [])?;
        conn.execute(
            "UPDATE sessions SET mode = 'build' WHERE agent = 'build'",
            [],
        )?;
    }
    // Plan/build moved from agent names to modes. A custom agent with one of
    // those names is no longer selectable either, so drop the stale reference
    // instead of silently re-binding it to a future custom file.
    conn.execute(
        "UPDATE sessions SET agent = NULL WHERE agent IN ('plan', 'build')",
        [],
    )?;
    conn.execute(
        "INSERT OR REPLACE INTO schema_meta (key, value) VALUES ('sessions.mode.v1', '1')",
        [],
    )?;
    Ok(())
}

/// `bypass` was renamed to `full` with no parsing alias, so rewrite stored
/// values once. Without this an old session would silently drop to `build`
/// because the mode column falls back to the default when it cannot parse.
fn migrate_session_mode_names(conn: &Connection) -> Result<()> {
    let migrated: Option<String> = conn
        .query_row(
            "SELECT value FROM schema_meta WHERE key = 'sessions.mode.v2'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    if migrated.is_some() {
        return Ok(());
    }
    conn.execute(
        "UPDATE sessions SET mode = 'full' WHERE mode = 'bypass'",
        [],
    )?;
    conn.execute(
        "INSERT OR REPLACE INTO schema_meta (key, value) VALUES ('sessions.mode.v2', '1')",
        [],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use eix_core::SessionOrigin;

    fn session(id: &str) -> Session {
        Session::new(id, "test", "/tmp")
    }

    #[test]
    fn concurrent_agent_sessions_get_distinct_names() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "eix-store-agent-names-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Arc::new(Store::open(&dir.join("eix.sqlite3")).unwrap());
        let barrier = Arc::new(std::sync::Barrier::new(8));
        let handles: Vec<_> = (0..8)
            .map(|index| {
                let store = Arc::clone(&store);
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    let child = Session::new(format!("s{index}"), String::new(), "/tmp");
                    store
                        .create_agent_session(child, "parent", "explore")
                        .unwrap()
                        .name
                })
            })
            .collect();
        let mut names: Vec<String> = handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect();
        names.sort();
        let expected: Vec<String> = (1..=8).map(|n| format!("parent/explore-{n}")).collect();
        assert_eq!(names, expected);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn child_sessions_only_returns_the_parents_agents_in_spawn_order() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("eix-store-children-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open(&dir.join("eix.sqlite3")).unwrap();
        let mut parent = session("parent");
        parent.origin = SessionOrigin::User;
        store.create_session(&parent).unwrap();
        for (id, parent_id) in [("a", "parent"), ("b", "parent"), ("c", "other")] {
            let mut child = Session::new(id, String::new(), "/tmp");
            child.origin = SessionOrigin::Agent;
            child.parent_id = Some(parent_id.to_string());
            store
                .create_agent_session(child, "test", "explore")
                .unwrap();
        }
        let children: Vec<String> = store
            .child_sessions("parent")
            .unwrap()
            .into_iter()
            .map(|child| child.id)
            .collect();
        assert_eq!(children, ["a", "b"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn file_store_reads_committed_writes_through_reader() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("eix-store-reader-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open(&dir.join("eix.sqlite3")).unwrap();
        assert_eq!(
            store.readers.len(),
            READ_POOL_SIZE,
            "file stores should open a pool of read-only connections"
        );

        store.create_session(&session("s1")).unwrap();
        store
            .append_event(
                "s1",
                EventKind::UserMessage,
                serde_json::json!({ "text": "hi" }),
            )
            .unwrap();

        // Both go through the read-only pool.
        assert!(store.get_session("s1").unwrap().is_some());
        assert_eq!(store.events("s1").unwrap().len(), 1);

        // A write on the reader must fail rather than race the writer.
        {
            for reader in &store.readers {
                let guard = reader.lock().unwrap();
                assert!(guard.execute("DELETE FROM sessions", []).is_err());
            }
        }

        // The writer remains usable after the reader observed the committed row.
        store
            .append_event(
                "s1",
                EventKind::UserMessage,
                serde_json::json!({ "text": "again" }),
            )
            .unwrap();
        assert_eq!(store.events("s1").unwrap().len(), 2);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn written_paths_respect_the_task_window() {
        // Two tasks run back to back in one worker session. The audit for the
        // first one must not see the second one's writes, and a no-op patch
        // recorded with an empty path is not a write at all.
        let store = Store::in_memory().unwrap();
        store.create_session(&session("s1")).unwrap();
        for (seq, ts, path) in [
            (1u64, 1_000i64, "a.rs"),
            (2, 2_000, "b.rs"),
            (3, 3_000, ""),
            (4, 4_000, "c.rs"),
        ] {
            let mut event = Event::new(
                "s1",
                seq,
                EventKind::PatchApplied,
                serde_json::json!({ "path": path }),
            );
            event.ts = ts;
            store.insert_event(&event).unwrap();
        }

        // The first task's window stops at its own finish, so `c.rs` — written
        // by the task that ran after it — is not charged to it.
        assert_eq!(
            store.written_paths_since("s1", 0, 2_000).unwrap(),
            ["a.rs", "b.rs"]
        );
        // The second task sees only its own write.
        assert_eq!(
            store.written_paths_since("s1", 2_001, i64::MAX).unwrap(),
            ["c.rs"]
        );
        // An empty recorded path never counts as a write.
        assert_eq!(
            store.written_paths_since("s1", 2_500, 3_500).unwrap(),
            Vec::<String>::new()
        );
    }

    #[test]
    fn mode_round_trips_and_fork_inherits_it() {
        let store = Store::in_memory().unwrap();
        let mut parent = session("s1");
        parent.mode = SessionMode::Full;
        store.create_session(&parent).unwrap();
        assert_eq!(
            store.get_session("s1").unwrap().unwrap().mode,
            SessionMode::Full
        );

        let updated = store
            .set_session_mode("s1", SessionMode::Plan)
            .unwrap()
            .expect("updated row");
        assert_eq!(updated.mode, SessionMode::Plan);

        let forked = store
            .fork_session("s1", None, "fork", None, None)
            .unwrap()
            .expect("fork");
        assert_eq!(forked.mode, SessionMode::Plan);

        assert!(store
            .set_session_mode("missing", SessionMode::Auto)
            .unwrap()
            .is_none());
    }

    #[test]
    fn interrupt_round_trips_and_fork_inherits_it() {
        let store = Store::in_memory().unwrap();
        let mut parent = session("s1");
        parent.interrupt = InterruptPolicy::Focused;
        store.create_session(&parent).unwrap();
        assert_eq!(
            store.get_session("s1").unwrap().unwrap().interrupt,
            InterruptPolicy::Focused
        );

        let updated = store
            .set_session_interrupt("s1", InterruptPolicy::Never)
            .unwrap()
            .expect("updated row");
        assert_eq!(updated.interrupt, InterruptPolicy::Never);
        // The change is persisted, not only echoed back in the returned row.
        assert_eq!(
            store.get_session("s1").unwrap().unwrap().interrupt,
            InterruptPolicy::Never
        );

        let forked = store
            .fork_session("s1", None, "fork", None, None)
            .unwrap()
            .expect("fork");
        assert_eq!(forked.interrupt, InterruptPolicy::Never);

        assert!(store
            .set_session_interrupt("missing", InterruptPolicy::Always)
            .unwrap()
            .is_none());
    }

    #[test]
    fn plan_model_round_trips_and_fork_inherits_it() {
        let store = Store::in_memory().unwrap();
        let mut parent = session("s1");
        parent.plan_model = Some("local/planner".into());
        store.create_session(&parent).unwrap();
        assert_eq!(
            store
                .get_session("s1")
                .unwrap()
                .unwrap()
                .plan_model
                .as_deref(),
            Some("local/planner")
        );

        let updated = store
            .set_session_plan_model("s1", Some("local/planner#high"))
            .unwrap()
            .expect("updated row");
        assert_eq!(updated.plan_model.as_deref(), Some("local/planner#high"));

        let forked = store
            .fork_session("s1", None, "fork", None, None)
            .unwrap()
            .expect("fork");
        assert_eq!(forked.plan_model.as_deref(), Some("local/planner#high"));

        let cleared = store
            .set_session_plan_model("s1", None)
            .unwrap()
            .expect("cleared row");
        assert_eq!(cleared.plan_model, None);

        assert!(store
            .set_session_plan_model("missing", Some("local/planner"))
            .unwrap()
            .is_none());
    }

    #[test]
    fn old_permission_and_agent_columns_migrate_to_mode() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            r#"
            CREATE TABLE sessions (
                id         TEXT PRIMARY KEY,
                name       TEXT NOT NULL,
                cwd        TEXT NOT NULL,
                status     TEXT NOT NULL,
                model      TEXT,
                parent_id  TEXT,
                forked_from_seq INTEGER,
                worktree   TEXT,
                origin     TEXT NOT NULL DEFAULT 'user',
                permission TEXT NOT NULL DEFAULT 'workspace-write',
                agent      TEXT,
                archived   INTEGER NOT NULL DEFAULT 0,
                created_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL
            );
            INSERT INTO sessions
                (id, name, cwd, status, permission, agent, created_at, updated_at)
            VALUES
                ('ro',      'ro',      '/tmp', 'idle', 'read-only',      NULL,       1, 1),
                ('plan',    'plan',    '/tmp', 'idle', 'workspace-write', 'plan',    1, 1),
                ('custom',  'custom',  '/tmp', 'idle', 'workspace-write', 'reviewer', 1, 1),
                ('full',    'full',    '/tmp', 'idle', 'full',            NULL,       1, 1),
                ('build',   'build',   '/tmp', 'idle', 'workspace-write', 'build',   1, 1);
            "#,
        )
        .unwrap();
        let store = Store::init(conn).unwrap();
        let mut rows: Vec<_> = store.list_sessions().unwrap();
        rows.sort_by(|left, right| left.id.cmp(&right.id));
        let by_id = |id: &str| rows.iter().find(|row| row.id == id).unwrap();

        assert_eq!(by_id("ro").mode, SessionMode::Plan);
        assert_eq!(by_id("plan").mode, SessionMode::Plan);
        assert_eq!(by_id("plan").agent, None);
        assert_eq!(by_id("build").mode, SessionMode::Build);
        assert_eq!(by_id("build").agent, None);
        assert_eq!(by_id("custom").mode, SessionMode::Build);
        assert_eq!(by_id("custom").agent.as_deref(), Some("reviewer"));
        assert_eq!(by_id("full").mode, SessionMode::Full);

        // The migration marker stops a later startup from overwriting an
        // explicit user mode change with the old permission column.
        {
            let conn = store.conn.lock().unwrap();
            conn.execute("UPDATE sessions SET mode = 'build' WHERE id = 'ro'", [])
                .unwrap();
            migrate_session_modes(&conn).unwrap();
            let mode: String = conn
                .query_row("SELECT mode FROM sessions WHERE id = 'ro'", [], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(mode, "build");
        }
    }

    #[test]
    fn stored_bypass_modes_become_full_once() {
        let store = Store::init(Connection::open_in_memory().unwrap()).unwrap();
        let mut legacy = session("s1");
        legacy.mode = SessionMode::Full;
        store.create_session(&legacy).unwrap();
        {
            let conn = store.conn.lock().unwrap();
            conn.execute("UPDATE sessions SET mode = 'bypass' WHERE id = 's1'", [])
                .unwrap();
            // Pretend the database predates the rename.
            conn.execute("DELETE FROM schema_meta WHERE key = 'sessions.mode.v2'", [])
                .unwrap();
            migrate_session_mode_names(&conn).unwrap();
            let mode: String = conn
                .query_row("SELECT mode FROM sessions WHERE id = 's1'", [], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(mode, "full");
            // The marker keeps a later startup from touching a newer value.
            conn.execute("UPDATE sessions SET mode = 'plan' WHERE id = 's1'", [])
                .unwrap();
            migrate_session_mode_names(&conn).unwrap();
            let mode: String = conn
                .query_row("SELECT mode FROM sessions WHERE id = 's1'", [], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(mode, "plan");
        }
    }

    #[test]
    fn legacy_search_index_is_dropped_once() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            r#"
            CREATE TABLE search_docs (
                doc_id     INTEGER PRIMARY KEY,
                session_id TEXT NOT NULL,
                seq        INTEGER NOT NULL,
                role       TEXT NOT NULL,
                ts         INTEGER NOT NULL,
                text       TEXT NOT NULL,
                UNIQUE (session_id, seq)
            );
            CREATE VIRTUAL TABLE search_fts USING fts5(
                text,
                content='search_docs',
                content_rowid='doc_id',
                tokenize='trigram'
            );
            CREATE TRIGGER search_docs_ai AFTER INSERT ON search_docs BEGIN
                INSERT INTO search_fts(rowid, text) VALUES (new.doc_id, new.text);
            END;
            CREATE TRIGGER search_docs_ad AFTER DELETE ON search_docs BEGIN
                INSERT INTO search_fts(search_fts, rowid, text)
                VALUES ('delete', old.doc_id, old.text);
            END;
            CREATE TRIGGER search_docs_au AFTER UPDATE ON search_docs BEGIN
                INSERT INTO search_fts(search_fts, rowid, text)
                VALUES ('delete', old.doc_id, old.text);
                INSERT INTO search_fts(rowid, text) VALUES (new.doc_id, new.text);
            END;
            INSERT INTO search_docs (session_id, seq, role, ts, text)
            VALUES ('s1', 1, 'user', 1, 'legacy');
            "#,
        )
        .unwrap();

        let store = Store::init(conn).unwrap();
        let conn = store.conn.lock().unwrap();
        let remaining: i64 = conn
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE name LIKE 'search%'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(remaining, 0);
        let marker: String = conn
            .query_row(
                "SELECT value FROM schema_meta WHERE key = 'search.index.v1'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(marker, "1");

        // Idempotent on later startups.
        drop_legacy_search_index(&conn).unwrap();
    }

    #[test]
    fn sessions_and_events_round_trip() {
        let store = Store::in_memory().unwrap();
        store.create_session(&session("s1")).unwrap();
        assert_eq!(store.session_count().unwrap(), 1);

        store
            .append_event(
                "s1",
                EventKind::UserMessage,
                serde_json::json!({"text": "hi"}),
            )
            .unwrap();
        let event = store
            .append_event(
                "s1",
                EventKind::AssistantMessage,
                serde_json::json!({"text": "hello", "model": "m", "cancelled": false}),
            )
            .unwrap();
        assert_eq!(event.seq, 2);

        let events = store.events("s1").unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].payload["text"], "hi");
        assert_eq!(events[1].payload["text"], "hello");
    }

    #[test]
    fn unused_sessions_are_only_deleted_without_events_drafts_or_worktrees() {
        let store = Store::in_memory().unwrap();
        store.create_session(&session("empty")).unwrap();
        assert!(store.delete_session_if_unused("empty").unwrap());
        assert!(store.get_session("empty").unwrap().is_none());
        assert!(!store.delete_session_if_unused("missing").unwrap());

        store.create_session(&session("drafted")).unwrap();
        store.set_draft("drafted", "draft").unwrap();
        assert!(!store.delete_session_if_unused("drafted").unwrap());
        store.set_draft("drafted", "   ").unwrap();
        assert!(store.delete_session_if_unused("drafted").unwrap());

        store.create_session(&session("used")).unwrap();
        store
            .append_event(
                "used",
                EventKind::UserMessage,
                serde_json::json!({"text": "hi"}),
            )
            .unwrap();
        assert!(!store.delete_session_if_unused("used").unwrap());

        let mut worktree = session("worktree");
        worktree.worktree = Some(PathBuf::from("/tmp/worktree"));
        store.create_session(&worktree).unwrap();
        assert!(!store.delete_session_if_unused("worktree").unwrap());
    }

    #[test]
    fn reset_session_keeps_the_row_and_drops_conversation_state() {
        let store = Store::in_memory().unwrap();
        store.create_session(&session("reset")).unwrap();
        store.set_draft("reset", "unsent").unwrap();
        store.set_goal("reset", "ship it").unwrap();
        store
            .add_schedule("sch1", "reset", "loop", "again", 60, 1)
            .unwrap();
        store.record_undo_snapshot("reset", 1, "snap").unwrap();
        store.push_queued("reset", "waiting", &[], false).unwrap();
        store
            .append_event(
                "reset",
                EventKind::UserMessage,
                serde_json::json!({"text": "old"}),
            )
            .unwrap();

        let updated = store.reset_session("reset").unwrap().unwrap();
        assert_eq!(updated.id, "reset");
        assert!(store.reset_session("missing").unwrap().is_none());

        assert!(store.events("reset").unwrap().is_empty());
        assert!(store.goal("reset").unwrap().is_none());
        assert!(store.list_schedules(Some("reset")).unwrap().is_empty());
        assert!(store.list_queued("reset").unwrap().is_empty());
        assert!(store.take_undo_snapshot("reset", 1).unwrap().is_none());
        assert_eq!(store.get_draft("reset").unwrap().0, "");
        // The next event starts a fresh sequence.
        let event = store
            .append_event(
                "reset",
                EventKind::UserMessage,
                serde_json::json!({"text": "new"}),
            )
            .unwrap();
        assert_eq!(event.seq, 1);
    }

    #[test]
    fn queued_prompts_keep_order_and_survive_a_reopen() {
        let dir = std::env::temp_dir().join(format!(
            "eix-store-queue-{}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("eix.sqlite3");

        {
            let store = Store::open(&path).unwrap();
            store.create_session(&session("s1")).unwrap();
            store.create_session(&session("s2")).unwrap();
            store.push_queued("s1", "first", &[], false).unwrap();
            store
                .push_queued("s1", "second", &["a.png".into()], false)
                .unwrap();
            store.push_queued("s2", "other", &[], false).unwrap();
            // A lost race puts a prompt back in front, not at the end.
            store.push_queued("s1", "retry", &[], true).unwrap();
            let texts: Vec<String> = store
                .list_queued("s1")
                .unwrap()
                .into_iter()
                .map(|prompt| prompt.text)
                .collect();
            assert_eq!(texts, ["retry", "first", "second"]);
        }

        // A restart reopens the same file; the queue is still there in order.
        let store = Store::open(&path).unwrap();
        let all = store.list_all_queued().unwrap();
        assert_eq!(all.len(), 4);
        assert_eq!(store.list_queued("s1").unwrap()[2].images, ["a.png"]);

        let head = store.take_queued("s1").unwrap().unwrap();
        assert_eq!(head.text, "retry");
        assert_eq!(store.list_queued("s1").unwrap().len(), 2);

        assert_eq!(store.clear_queued("s1").unwrap(), 2);
        assert!(store.list_queued("s1").unwrap().is_empty());
        // Deleting a session cascades to whatever is left of its queue.
        assert!(store.delete_session("s2").unwrap());
        assert!(store.list_all_queued().unwrap().is_empty());

        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn status_and_rename() {
        let store = Store::in_memory().unwrap();
        store.create_session(&session("s1")).unwrap();
        let updated = store
            .set_status("s1", SessionStatus::Running)
            .unwrap()
            .unwrap();
        assert_eq!(updated.status, SessionStatus::Running);

        let renamed = store.rename_session("s1", "auth").unwrap().unwrap();
        assert_eq!(renamed.name, "auth");
        assert!(store.get_session("nope").unwrap().is_none());
    }

    #[test]
    fn events_after_seq() {
        let store = Store::in_memory().unwrap();
        store.create_session(&session("s1")).unwrap();
        for i in 0..3 {
            store
                .append_event(
                    "s1",
                    EventKind::UserMessage,
                    serde_json::json!({"text": format!("m{i}")}),
                )
                .unwrap();
        }
        assert_eq!(store.events_after("s1", 1).unwrap().len(), 2);
        assert_eq!(store.events_after("s1", 3).unwrap().len(), 0);
    }

    #[test]
    fn events_before_seq_pages_backwards() {
        let store = Store::in_memory().unwrap();
        store.create_session(&session("s1")).unwrap();
        for i in 0..5 {
            store
                .append_event(
                    "s1",
                    EventKind::UserMessage,
                    serde_json::json!({"text": format!("m{i}")}),
                )
                .unwrap();
        }
        let (page, has_more) = store.events_before("s1", 5, 2).unwrap();
        assert_eq!(
            page.iter().map(|event| event.seq).collect::<Vec<_>>(),
            vec![3, 4]
        );
        assert!(has_more);

        let (page, has_more) = store.events_before("s1", 3, 2).unwrap();
        assert_eq!(
            page.iter().map(|event| event.seq).collect::<Vec<_>>(),
            vec![1, 2]
        );
        assert!(!has_more);
    }

    #[test]
    fn events_after_page_and_kind_filter_limit_in_sql() {
        let store = Store::in_memory().unwrap();
        store.create_session(&session("s1")).unwrap();
        for kind in [
            EventKind::UserMessage,
            EventKind::Snapshot,
            EventKind::UserMessage,
            EventKind::Snapshot,
            EventKind::UserMessage,
        ] {
            store
                .append_event("s1", kind, serde_json::json!({}))
                .unwrap();
        }

        let (page, has_more) = store.events_after_page("s1", 0, 2).unwrap();
        assert_eq!(
            page.iter().map(|event| event.seq).collect::<Vec<_>>(),
            vec![1, 2]
        );
        assert!(has_more);

        let (page, has_more) = store.events_after_page("s1", 4, 2).unwrap();
        assert_eq!(
            page.iter().map(|event| event.seq).collect::<Vec<_>>(),
            vec![5]
        );
        assert!(!has_more);

        let snapshots = store
            .events_after_kind("s1", 0, EventKind::Snapshot)
            .unwrap();
        assert_eq!(
            snapshots.iter().map(|event| event.seq).collect::<Vec<_>>(),
            vec![2, 4]
        );
        let snapshots = store
            .events_after_kind("s1", 2, EventKind::Snapshot)
            .unwrap();
        assert_eq!(
            snapshots.iter().map(|event| event.seq).collect::<Vec<_>>(),
            vec![4]
        );
    }

    #[test]
    fn recent_user_messages_filters_and_limits_in_sql() {
        let store = Store::in_memory().unwrap();
        store.create_session(&session("s1")).unwrap();
        for kind in [
            EventKind::UserMessage,
            EventKind::AssistantMessage,
            EventKind::UserMessage,
            EventKind::UserMessage,
        ] {
            store
                .append_event("s1", kind, serde_json::json!({"text": "m"}))
                .unwrap();
        }

        let newest = store.recent_user_messages("s1", 1).unwrap();
        assert_eq!(newest.len(), 1);
        assert_eq!(newest[0].seq, 4);

        store.undo_last_turn("s1").unwrap();
        let visible = store.recent_user_messages("s1", 10).unwrap();
        assert_eq!(
            visible.iter().map(|event| event.seq).collect::<Vec<_>>(),
            vec![3, 1]
        );

        store.redo_last_undo("s1").unwrap();
        let restored = store.recent_user_messages("s1", 2).unwrap();
        assert_eq!(
            restored.iter().map(|event| event.seq).collect::<Vec<_>>(),
            vec![4, 3]
        );
    }

    #[test]
    fn rewind_to_any_turn_and_redo_restores_the_range() {
        let store = Store::in_memory().unwrap();
        store.create_session(&session("s1")).unwrap();
        let mut turns = Vec::new();
        for i in 0..3 {
            let user = store
                .append_event(
                    "s1",
                    EventKind::UserMessage,
                    serde_json::json!({"text": format!("m{i}")}),
                )
                .unwrap();
            turns.push(user.seq);
            store
                .append_event(
                    "s1",
                    EventKind::AssistantMessage,
                    serde_json::json!({"text": "a"}),
                )
                .unwrap();
        }
        assert!(store.is_visible_user_turn("s1", turns[1]).unwrap());
        assert!(!store.is_visible_user_turn("s1", turns[1] + 1).unwrap());

        let round = store.next_rewind_round("s1").unwrap();
        assert_eq!(round, 1);
        // The second user turn and everything after it.
        assert_eq!(store.rewind_to("s1", turns[1], round).unwrap(), 4);
        assert_eq!(store.last_rewind_round("s1").unwrap(), Some(1));
        assert!(store.recent_user_messages("s1", 10).unwrap().len() == 1);

        assert_eq!(store.redo_round("s1", round).unwrap(), 4);
        assert_eq!(store.recent_user_messages("s1", 10).unwrap().len(), 3);
        assert_eq!(store.last_rewind_round("s1").unwrap(), None);
        assert_eq!(store.next_rewind_round("s1").unwrap(), 1);
    }

    #[test]
    fn files_only_rewind_rounds_reserve_a_slot_and_can_be_redone() {
        let store = Store::in_memory().unwrap();
        store.create_session(&session("s1")).unwrap();
        let round = store.next_rewind_round("s1").unwrap();
        store.record_undo_snapshot("s1", round, "snap-a").unwrap();
        assert_eq!(store.last_rewind_round("s1").unwrap(), Some(round));
        // A files-only round hides no events, but still advances the counter.
        assert_eq!(store.next_rewind_round("s1").unwrap(), round + 1);
        assert_eq!(store.redo_round("s1", round).unwrap(), 0);
        assert_eq!(
            store.take_undo_snapshot("s1", round).unwrap().as_deref(),
            Some("snap-a")
        );
        assert_eq!(store.last_rewind_round("s1").unwrap(), None);
    }

    #[test]
    fn fork_copies_only_the_prefix_and_records_lineage() {
        let store = Store::in_memory().unwrap();
        let mut source = session("s1");
        source.model = Some("m".into());
        source.status = SessionStatus::Running;
        store.create_session(&source).unwrap();
        for i in 0..3 {
            store
                .append_event(
                    "s1",
                    EventKind::UserMessage,
                    serde_json::json!({"text": format!("m{i}")}),
                )
                .unwrap();
        }

        let fork = store
            .fork_session("s1", Some(2), "test~2", None, None)
            .unwrap()
            .unwrap();
        assert_eq!(fork.name, "test~2");
        assert_eq!(fork.parent_id.as_deref(), Some("s1"));
        assert_eq!(fork.forked_from_seq, Some(2));
        assert_eq!(fork.model.as_deref(), Some("m"));
        assert_eq!(fork.status, SessionStatus::Idle);
        assert_eq!(fork.cwd, source.cwd);
        assert_ne!(fork.id, source.id);

        // seq < 2, with the original sequence number preserved.
        let events = store.events(&fork.id).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].seq, 1);
        assert_eq!(events[0].payload["text"], "m0");
        // The source is untouched, and a full copy keeps everything.
        assert_eq!(store.events("s1").unwrap().len(), 3);
        let all = store
            .fork_session("s1", None, "test~3", None, None)
            .unwrap()
            .unwrap();
        assert_eq!(all.forked_from_seq, Some(4));
        assert_eq!(store.events(&all.id).unwrap().len(), 3);

        // `max + 1` is the "copy everything" form used by rewind-at-end.
        let edge = store
            .fork_session("s1", Some(4), "test~4", None, None)
            .unwrap()
            .unwrap();
        assert_eq!(store.events(&edge.id).unwrap().len(), 3);
        assert!(store
            .fork_session("nope", None, "x", None, None)
            .unwrap()
            .is_none());
        assert!(store.fork_session("s1", Some(9), "x", None, None).is_err());
        assert!(store
            .fork_session("s1", Some(u64::MAX), "x", None, None)
            .is_err());
        assert!(store.fork_session("s1", Some(0), "x", None, None).is_err());
    }

    #[test]
    fn integration_rows_round_trip_and_respect_retry_times() {
        let store = Store::in_memory().unwrap();
        store.create_session(&session("s1")).unwrap();
        assert!(!store.has_user_message("s1").unwrap());
        store
            .append_event(
                "s1",
                EventKind::UserMessage,
                serde_json::json!({"text": "work"}),
            )
            .unwrap();
        assert!(store.has_user_message("s1").unwrap());

        let state = store
            .ensure_integration("s1", Some("master"), false)
            .unwrap();
        assert_eq!(state.session_id, "s1");
        assert_eq!(state.status, IntegrationStatus::Pending);
        assert_eq!(state.base_branch.as_deref(), Some("master"));
        assert!(!state.worktree_disabled);
        assert!(store.next_integration(now_ms()).unwrap().is_none());

        let mut ready = state.clone();
        ready.status = IntegrationStatus::Ready;
        ready.ready_at = Some(now_ms());
        store.save_integration(&ready).unwrap();
        let due = store.next_integration(now_ms()).unwrap().unwrap();
        assert_eq!(due.status, IntegrationStatus::Ready);

        let mut retry = ready;
        retry.status = IntegrationStatus::Retrying;
        retry.next_retry_at = Some(now_ms() + 60_000);
        store.save_integration(&retry).unwrap();
        assert!(store.next_integration(now_ms()).unwrap().is_none());
        assert_eq!(
            store
                .next_integration(now_ms() + 60_001)
                .unwrap()
                .unwrap()
                .status,
            IntegrationStatus::Retrying
        );

        let listed = store.list_integrations().unwrap();
        assert_eq!(listed.len(), 1);
        store.delete_integration("s1").unwrap();
        assert!(store.get_integration("s1").unwrap().is_none());
    }

    #[test]
    fn plugin_storage_is_scoped_and_quota_limited() {
        let store = Store::in_memory().unwrap();
        store.plugin_kv_set("alpha", "global", "k", "v").unwrap();
        assert_eq!(
            store
                .plugin_kv_get("alpha", "global", "k")
                .unwrap()
                .as_deref(),
            Some("v")
        );
        assert_eq!(
            store
                .plugin_kv_get("alpha", "workspace:/tmp/x", "k")
                .unwrap(),
            None
        );
        assert_eq!(store.plugin_kv_get("beta", "global", "k").unwrap(), None);

        // Fill the row quota directly so the test does not depend on thousands
        // of individual round trips.
        {
            let mut conn = store.conn();
            let tx = conn.transaction().unwrap();
            for index in 0..MAX_PLUGIN_STORAGE_ROWS {
                tx.execute(
                    "INSERT INTO plugin_kv (plugin, scope, key, value, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    rusqlite::params!["rows", "global", format!("k{index}"), "x", now_ms()],
                )
                .unwrap();
            }
            tx.commit().unwrap();
        }
        let error = store
            .plugin_kv_set("rows", "global", "overflow", "x")
            .unwrap_err();
        assert!(error.to_string().contains("rows"), "{error}");
        store.plugin_kv_delete("rows", "global", "k0").unwrap();
        store
            .plugin_kv_set("rows", "global", "overflow", "x")
            .expect("deleting a row frees the quota");

        // The value limit is 1 MB, so 16 chunks fit just under 16 MiB.
        let chunk = "x".repeat(1_000_000);
        for index in 0..16 {
            store
                .plugin_kv_set("bytes", "global", &format!("k{index}"), &chunk)
                .unwrap();
        }
        let error = store
            .plugin_kv_set("bytes", "global", "k16", &chunk)
            .unwrap_err();
        assert!(error.to_string().contains("bytes"), "{error}");
        // Replacing an existing key does not consume another row and keeps the
        // same byte count, so it remains allowed at the limit.
        store
            .plugin_kv_set("bytes", "global", "k0", &chunk)
            .expect("same-size update stays within quota");
    }

    #[test]
    fn client_tokens_are_hashed_and_revocable() {
        let store = Store::in_memory().unwrap();
        let hash_a = "a".repeat(64);
        let hash_b = "b".repeat(64);

        let first = store.create_client_token("laptop", &hash_a).unwrap();
        let second = store.create_client_token("phone", &hash_b).unwrap();
        assert!(first.id.starts_with("ct_"));
        assert_ne!(first.id, second.id);
        assert_eq!(first.name, "laptop");
        assert!(!first.revoked);
        assert!(first.last_used_at.is_none());

        // The plaintext never touches the DB: unknown hashes do not resolve.
        assert!(store.use_client_token("not-a-hash").unwrap().is_none());
        let used = store.use_client_token(&hash_a).unwrap().unwrap();
        assert_eq!(used.id, first.id);
        assert!(used.last_used_at.is_some());

        let listed = store.list_client_tokens().unwrap();
        assert_eq!(listed.len(), 2);
        assert_eq!(
            listed.iter().filter(|token| !token.revoked).count(),
            2,
            "new tokens start active"
        );

        assert!(store.revoke_client_token(&first.id).unwrap());
        assert!(
            !store.revoke_client_token(&first.id).unwrap(),
            "revoking twice is a no-op"
        );
        assert!(store.use_client_token(&hash_a).unwrap().is_none());
        assert!(store.use_client_token(&hash_b).unwrap().is_some());
        let listed = store.list_client_tokens().unwrap();
        assert!(
            listed
                .iter()
                .find(|token| token.id == first.id)
                .unwrap()
                .revoked
        );
        // A revoked row keeps its audit trail rather than disappearing.
        assert_eq!(listed.len(), 2);

        // Hash uniqueness is enforced by the schema.
        assert!(store.create_client_token("dupe", &hash_b).is_err());
    }

    #[test]
    fn shares_are_scoped_and_revocable() {
        let store = Store::in_memory().unwrap();
        store.create_session(&session("s1")).unwrap();
        store.create_session(&session("s2")).unwrap();

        let first = store.create_share("s1", "hash-a", "salt-a").unwrap();
        assert!(first.id.starts_with("sh_"));
        assert_eq!(first.session_id, "s1");
        assert!(!first.revoked);
        assert!(first.last_used_at.is_none());
        assert_eq!(store.active_share("s1").unwrap().unwrap().id, first.id);

        let second = store.create_share("s1", "hash-b", "salt-b").unwrap();
        let other = store.create_share("s2", "hash-c", "salt-c").unwrap();
        assert_ne!(first.id, second.id);
        assert_eq!(
            store.active_share("s1").unwrap().unwrap().id,
            second.id,
            "the newest active share wins"
        );

        store.touch_share(&second.id).unwrap();
        assert!(store
            .share(&second.id)
            .unwrap()
            .unwrap()
            .last_used_at
            .is_some());

        assert_eq!(store.list_shares(Some("s1")).unwrap().len(), 2);
        assert_eq!(store.list_shares(None).unwrap().len(), 3);

        assert!(store.revoke_share(&second.id).unwrap());
        assert!(
            !store.revoke_share(&second.id).unwrap(),
            "revoking twice is a no-op"
        );
        assert_eq!(
            store.active_share("s1").unwrap().unwrap().id,
            first.id,
            "revoking the newest share falls back to the older active one"
        );
        assert!(store.share(&second.id).unwrap().unwrap().revoked);
        assert_eq!(store.active_share("s2").unwrap().unwrap().id, other.id);

        assert!(store.revoke_share(&first.id).unwrap());
        assert!(store.active_share("s1").unwrap().is_none());

        // Revoking every share for one session leaves the other session alone.
        store.create_share("s1", "hash-d", "salt-d").unwrap();
        assert_eq!(store.revoke_shares_for_session("s1").unwrap(), 1);
        assert_eq!(store.revoke_shares_for_session("s1").unwrap(), 0);
        assert!(store.active_share("s2").unwrap().is_some());

        // Deleting the session cascades to its share rows.
        store.delete_session("s2").unwrap();
        assert!(store.share(&other.id).unwrap().is_none());
    }

    #[test]
    fn goals_are_replaced_completed_and_cleared() {
        let store = Store::in_memory().unwrap();
        store.create_session(&session("s1")).unwrap();
        assert!(store.goal("s1").unwrap().is_none());

        let goal = store.set_goal("s1", "ship the release").unwrap().unwrap();
        assert_eq!(goal.text, "ship the release");
        assert!(!goal.done);

        let goal = store.set_goal_done("s1", true).unwrap().unwrap();
        assert!(goal.done);

        // Replacing the text reopens the goal.
        let goal = store.set_goal("s1", "ship it twice").unwrap().unwrap();
        assert!(!goal.done);
        assert_eq!(goal.text, "ship it twice");

        assert!(store.clear_goal("s1").unwrap());
        assert!(store.goal("s1").unwrap().is_none());
        assert!(!store.clear_goal("s1").unwrap());
    }

    #[test]
    fn goal_status_and_rounds_follow_the_reviewer_lifecycle() {
        let store = Store::in_memory().unwrap();
        store.create_session(&session("s1")).unwrap();
        let goal = store.set_goal("s1", "ship the release").unwrap().unwrap();
        assert_eq!(goal.status, GoalStatus::Active);
        assert_eq!(goal.rounds, 0);
        assert_eq!(goal.boot, store.boot_id());
        assert!(goal.may_continue());

        let goal = store
            .pause_goal("s1", "Stopped by the user")
            .unwrap()
            .unwrap();
        assert_eq!(goal.status, GoalStatus::Paused);
        assert_eq!(goal.reason.as_deref(), Some("Stopped by the user"));
        assert!(!goal.done);
        assert!(goal.is_open());
        assert!(!goal.may_continue());

        // A paused goal resumes with a fresh continuation count.
        let goal = store.resume_goal("s1").unwrap().unwrap();
        assert_eq!(goal.status, GoalStatus::Active);
        assert_eq!(goal.rounds, 1);
        assert_eq!(goal.reason, None);
        assert!(goal.may_continue());

        let goal = store
            .record_goal_round("s1", 2, "tests still fail")
            .unwrap()
            .unwrap();
        assert_eq!(goal.rounds, 2);
        assert_eq!(goal.reason.as_deref(), Some("tests still fail"));

        let goal = store.complete_goal("s1", "tests pass").unwrap().unwrap();
        assert_eq!(goal.status, GoalStatus::Complete);
        assert!(goal.done);
        assert!(goal.status.is_complete());
        assert!(!goal.may_continue());

        // Replacing the objective clears the old rounds and reason.
        let goal = store.set_goal("s1", "a new objective").unwrap().unwrap();
        assert_eq!(goal.status, GoalStatus::Active);
        assert_eq!(goal.rounds, 0);
        assert_eq!(goal.reason, None);
    }

    #[test]
    fn goals_from_another_boot_are_paused_at_startup() {
        let dir =
            std::env::temp_dir().join(format!("eix-goal-boot-{}-{}", std::process::id(), now_ms()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("eix.sqlite3");
        {
            let store = Store::open(&path).unwrap();
            store.create_session(&session("s1")).unwrap();
            store.set_goal("s1", "ship it").unwrap();
            store
                .push_queued("s1", "old goal continuation", &[], false)
                .unwrap();
            store
                .push_queued_with_origin("s1", "goal continuation", &[], false, Some("goal"))
                .unwrap();
        }
        let store = Store::open(&path).unwrap();
        let stale = store.pause_stale_goals().unwrap();
        assert_eq!(stale.len(), 1);
        assert_eq!(stale[0].0, "s1");
        assert_eq!(stale[0].1.status, GoalStatus::Paused);
        assert!(stale[0]
            .1
            .reason
            .as_deref()
            .unwrap()
            .contains("server restarted"));
        // The queued goal prompt is dropped; a person's prompt remains.
        let queued: Vec<String> = store
            .list_queued("s1")
            .unwrap()
            .into_iter()
            .map(|row| row.text)
            .collect();
        assert_eq!(queued, ["old goal continuation"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn schedules_round_trip_and_only_due_rows_fire() {
        let store = Store::in_memory().unwrap();
        store.create_session(&session("s1")).unwrap();

        let repeating = store
            .add_schedule("a", "s1", "loop", "check the build", 10, 100)
            .unwrap()
            .unwrap();
        assert_eq!(repeating.interval_secs, 10);
        assert_eq!(store.list_schedules(Some("s1")).unwrap().len(), 1);
        assert!(store.due_schedules(99).unwrap().is_empty());
        assert_eq!(store.due_schedules(100).unwrap().len(), 1);

        store.advance_schedule("a", 200).unwrap();
        store
            .add_schedule("b", "s1", "once", "say hi", 0, 50)
            .unwrap();
        let due = store.due_schedules(150).unwrap();
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].id, "b");

        assert!(store.remove_schedule("b").unwrap());
        assert_eq!(store.remove_schedules("s1", Some("loop")).unwrap(), 1);
        assert!(store.list_schedules(Some("s1")).unwrap().is_empty());
        assert!(!store.remove_schedule("missing").unwrap());
    }

    #[test]
    fn undo_snapshots_are_taken_once_per_round() {
        let store = Store::in_memory().unwrap();
        store.create_session(&session("s1")).unwrap();
        assert!(store.take_undo_snapshot("s1", 1).unwrap().is_none());

        store.record_undo_snapshot("s1", 1, "snap-a").unwrap();
        assert_eq!(
            store.take_undo_snapshot("s1", 1).unwrap().as_deref(),
            Some("snap-a")
        );
        // Taking it forgets the mapping so a second redo cannot replay it.
        assert!(store.take_undo_snapshot("s1", 1).unwrap().is_none());
    }

    fn last_access(store: &Store, id: &str) -> i64 {
        store
            .conn()
            .query_row(
                "SELECT last_access_at FROM sessions WHERE id = ?1",
                [id],
                |row| row.get(0),
            )
            .unwrap()
    }

    #[test]
    fn only_user_messages_count_as_session_access() {
        let store = Store::in_memory().unwrap();
        store.create_session(&session("s1")).unwrap();
        let after_create = last_access(&store, "s1");
        assert!(
            after_create > 0,
            "a new session starts out accessed so retention cannot race it"
        );

        std::thread::sleep(std::time::Duration::from_millis(5));
        // A status flip and a scheduled background event both bump
        // `updated_at`, but neither means a user opened the session.
        store
            .set_status("s1", SessionStatus::Paused)
            .unwrap()
            .expect("session exists");
        store
            .append_event(
                "s1",
                EventKind::StatusChanged,
                serde_json::json!({ "status": "paused" }),
            )
            .unwrap();
        assert_eq!(last_access(&store, "s1"), after_create);

        std::thread::sleep(std::time::Duration::from_millis(5));
        store
            .append_event(
                "s1",
                EventKind::UserMessage,
                serde_json::json!({ "text": "hi" }),
            )
            .unwrap();
        assert!(last_access(&store, "s1") > after_create);
    }

    #[test]
    fn retention_lists_only_idle_sessions_past_the_cutoff() {
        let store = Store::in_memory().unwrap();
        for id in ["old", "fresh", "busy"] {
            store.create_session(&session(id)).unwrap();
        }
        store
            .conn()
            .execute(
                "UPDATE sessions SET last_access_at = 1000 WHERE id = 'old'",
                [],
            )
            .unwrap();
        store
            .conn()
            .execute(
                "UPDATE sessions SET last_access_at = 1000 WHERE id = 'busy'",
                [],
            )
            .unwrap();
        store.set_status("busy", SessionStatus::Running).unwrap();

        let idle = store.sessions_idle_since(2000).unwrap();
        let ids = idle.iter().map(|s| s.id.as_str()).collect::<Vec<_>>();
        assert_eq!(ids, vec!["old"], "a running turn is never reaped");
    }

    #[test]
    fn expired_credentials_are_deleted_but_active_ones_survive() {
        let store = Store::in_memory().unwrap();
        let revoked = store
            .create_client_token("laptop", &"a".repeat(64))
            .unwrap();
        let active = store.create_client_token("phone", &"b".repeat(64)).unwrap();
        store.revoke_client_token(&revoked.id).unwrap();

        assert_eq!(store.delete_expired_credentials(i64::MAX).unwrap(), 1);
        let left = store.list_client_tokens().unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].id, active.id);
        assert!(!left[0].revoked, "a live pairing must never be dropped");
    }

    #[test]
    fn reclaim_space_is_safe_on_a_small_database() {
        let store = Store::in_memory().unwrap();
        store.create_session(&session("s1")).unwrap();
        store.reclaim_space().unwrap();
        assert!(store.get_session("s1").unwrap().is_some());
    }

    fn task(id: &str, project_id: &str, write_set: Vec<WriteIntent>) -> Task {
        Task {
            id: id.into(),
            project_id: project_id.into(),
            title: id.into(),
            body: String::new(),
            state: TaskState::Queued,
            mode: SessionMode::Build,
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
            conflict_group: None,
            priority: 0,
            auto_dispatch: false,
            attempts: 0,
            excluded_sessions: Vec::new(),
            result_summary: None,
            blocked_reason: None,
            created_at: now_ms(),
            started_at: None,
            finished_at: None,
        }
    }

    #[test]
    fn a_task_mode_and_its_source_survive_a_reopen() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "eix-store-task-mode-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("eix.sqlite3");

        {
            let store = Store::open(&path).unwrap();
            store
                .upsert_project("/tmp/eix-task-mode", "dir", "eix-task-mode")
                .unwrap();
            let mut inherited = task("inherited", "prj", Vec::new());
            inherited.mode = SessionMode::Plan;
            inherited.mode_source = ModeSource::Inherited;
            store.create_task(&inherited).unwrap();
            let mut explicit = task("explicit", "prj", Vec::new());
            explicit.mode = SessionMode::Full;
            explicit.mode_source = ModeSource::Explicit;
            store.create_task(&explicit).unwrap();
        }

        // Reopening the same file must not fall back to the default mode or
        // source: the value a task was created with is what it keeps running.
        let store = Store::open(&path).unwrap();
        let inherited = store.get_task("inherited").unwrap().expect("task");
        assert_eq!(inherited.mode, SessionMode::Plan);
        assert_eq!(inherited.mode_source, ModeSource::Inherited);
        let explicit = store.get_task("explicit").unwrap().expect("task");
        assert_eq!(explicit.mode, SessionMode::Full);
        assert_eq!(explicit.mode_source, ModeSource::Explicit);

        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_rename_counter_and_name_source_survive_a_reopen() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "eix-store-auto-name-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("eix.sqlite3");

        {
            let store = Store::open(&path).unwrap();
            store.create_session(&session("s1")).unwrap();
            // A fresh row is `initial` with a zero counter.
            let fresh = store.get_session("s1").unwrap().unwrap();
            assert_eq!(fresh.name_source, NameSource::Initial);
            assert_eq!(fresh.auto_name_turns, 0);
            assert_eq!(store.bump_auto_name_turns("s1").unwrap(), 1);
            assert_eq!(store.bump_auto_name_turns("s1").unwrap(), 2);
            // A rename records its source and leaves the turn counter alone, so
            // the schedule stays on its fixed turn numbers.
            let renamed = store
                .rename_session_from("s1", "Auth-Work", NameSource::Auto)
                .unwrap()
                .expect("session");
            assert_eq!(renamed.name_source, NameSource::Auto);
            assert_eq!(renamed.auto_name_turns, 2);
        }

        // A restart must not reset either value.
        let store = Store::open(&path).unwrap();
        let reopened = store.get_session("s1").unwrap().unwrap();
        assert_eq!(reopened.name, "Auth-Work");
        assert_eq!(reopened.name_source, NameSource::Auto);
        assert_eq!(reopened.auto_name_turns, 2);

        // A hand-typed name is recorded as manual, which is what stops the
        // automatic renamer.
        let manual = store
            .rename_session_from("s1", "my own name", NameSource::Manual)
            .unwrap()
            .expect("session");
        assert_eq!(manual.name_source, NameSource::Manual);
        let reread = store.get_session("s1").unwrap().unwrap();
        assert_eq!(reread.name_source, NameSource::Manual);

        // Renaming back with `auto` is the documented opt-back-in.
        let back = store
            .rename_session_from("s1", "Auto-Again", NameSource::Auto)
            .unwrap()
            .expect("session");
        assert_eq!(back.name_source, NameSource::Auto);

        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn task_lifecycle_releases_leases_and_orders_by_priority() {
        let store = Store::in_memory().unwrap();
        store
            .upsert_project("/tmp/eix-tasks", "dir", "eix-tasks")
            .unwrap();

        let mut low = task("low", "prj", Vec::new());
        low.priority = 0;
        low.created_at = 1;
        let mut high = task("high", "prj", Vec::new());
        high.priority = 5;
        high.created_at = 2;
        store.create_task(&low).unwrap();
        store.create_task(&high).unwrap();

        // Dispatch order is priority desc then created_at, so `high` is first.
        let ids: Vec<String> = store
            .list_tasks("prj")
            .unwrap()
            .into_iter()
            .map(|task| task.id)
            .collect();
        assert_eq!(ids, vec!["high", "low"]);

        let paths = vec!["src/a.rs".to_string(), "src/b.rs".to_string()];
        assert_eq!(
            store.lease_write_set("prj", "high", "s1", &paths).unwrap(),
            0
        );
        // A second task cannot rent the same path, and the failed attempt
        // leaves no partial lease behind.
        let taken = vec!["src/b.rs".to_string(), "src/c.rs".to_string()];
        assert_eq!(
            store.lease_write_set("prj", "low", "s2", &taken).unwrap(),
            1
        );
        let leases = store.project_leases("prj").unwrap();
        assert_eq!(leases.len(), 2, "{leases:?}");
        assert!(leases.iter().all(|(_, task_id, _)| task_id == "high"));

        let running = store
            .set_task_state("high", TaskState::Running, Some("s1"))
            .unwrap()
            .expect("task row");
        assert_eq!(running.state, TaskState::Running);
        assert_eq!(running.session_id.as_deref(), Some("s1"));
        assert!(running.started_at.is_some());

        let done = store
            .set_task_state("high", TaskState::Done, None)
            .unwrap()
            .expect("task row");
        assert!(done.finished_at.is_some());
        assert!(
            store.project_leases("prj").unwrap().is_empty(),
            "a finished task must not keep renting paths"
        );
        // The lease is free again, so the waiting task can now take it.
        assert_eq!(
            store.lease_write_set("prj", "low", "s2", &taken).unwrap(),
            0
        );
    }

    #[test]
    fn a_lease_row_whose_task_is_gone_stops_blocking_placement() {
        // Terminal states already clear their rows (`set_task_state`). The row
        // that can still strand a path is one whose task no longer exists at
        // all, so that is the case expiry must catch: it must not steer
        // placement away from a path nobody holds.
        let store = Store::in_memory().unwrap();
        store
            .upsert_project("/tmp/eix-stale-lease", "dir", "eix-stale")
            .unwrap();
        let live = task("live", "prj", vec![WriteIntent::whole("src/a.rs")]);
        store.create_task(&live).unwrap();

        // An orphan row: leased to a task id that has no row.
        store
            .conn()
            .execute(
                "INSERT INTO task_leases (project_id, path, task_id, session_id, rented_at)
                 VALUES ('prj', 'src/a.rs', 'ghost', 's-gone', 0)",
                [],
            )
            .unwrap();
        assert_eq!(store.project_leases("prj").unwrap().len(), 1, "orphan row");

        // Placement self-heals: the insert expires the orphan first, so the
        // live task is not blocked by a task that does not exist.
        let path = vec!["src/a.rs".to_string()];
        assert_eq!(
            store.lease_write_set("prj", "live", "s1", &path).unwrap(),
            0,
            "an orphan row must not block a live dispatch"
        );
        let leases = store.project_leases("prj").unwrap();
        assert_eq!(leases.len(), 1, "{leases:?}");
        assert_eq!(leases[0].1, "live", "the live task owns the only row");

        // And a sweep reports what it cleared, idempotently.
        store
            .conn()
            .execute(
                "INSERT INTO task_leases (project_id, path, task_id, session_id, rented_at)
                 VALUES ('prj', 'src/b.rs', 'ghost', 's-gone', 0)",
                [],
            )
            .unwrap();
        assert_eq!(store.expire_task_leases().unwrap(), 1);
        assert_eq!(store.expire_task_leases().unwrap(), 0);
        // The live holder is untouched.
        assert_eq!(store.project_leases("prj").unwrap().len(), 1);
    }

    #[test]
    fn a_queued_task_can_be_edited_but_a_running_one_cannot() {
        let store = Store::in_memory().unwrap();
        store
            .upsert_project("/tmp/eix-update-task", "dir", "eix-update")
            .unwrap();
        let mut queued = task("t1", "prj", vec![WriteIntent::whole("src/a.rs")]);
        store.create_task(&queued).unwrap();

        queued.title = "renamed".into();
        queued.write_set = vec![WriteIntent::whole("src/b.rs")];
        queued.priority = 9;
        queued.conflict_group = Some("feat".into());
        assert!(store.update_queued_task(&queued).unwrap());
        let stored = store.get_task("t1").unwrap().unwrap();
        assert_eq!(stored.title, "renamed");
        assert_eq!(stored.priority, 9);
        assert_eq!(stored.conflict_group.as_deref(), Some("feat"));
        assert_eq!(stored.write_set[0].path, PathBuf::from("src/b.rs"));

        store
            .set_task_state("t1", TaskState::Running, Some("s1"))
            .unwrap();
        queued.title = "too late".into();
        assert!(
            !store.update_queued_task(&queued).unwrap(),
            "a running task already handed its prompt to a worker"
        );

        store.set_task_blocked("t1", Some("no worker")).unwrap();
        assert_eq!(
            store
                .get_task("t1")
                .unwrap()
                .unwrap()
                .blocked_reason
                .as_deref(),
            Some("no worker")
        );
    }

    #[test]
    fn project_status_round_trips_and_survives_a_new_write() {
        let store = Store::in_memory().unwrap();
        store
            .upsert_project("/tmp/eix-project-status", "dir", "eix-status")
            .unwrap();
        assert_eq!(store.project_status("prj").unwrap(), None);
        store.set_project_status("prj", "first").unwrap();
        store.set_project_status("prj", "second").unwrap();
        assert_eq!(
            store.project_status("prj").unwrap().as_deref(),
            Some("second")
        );
    }

    #[test]
    fn a_requeued_task_remembers_the_session_that_failed_it() {
        let store = Store::in_memory().unwrap();
        store
            .upsert_project("/tmp/eix-retry", "dir", "eix-retry")
            .unwrap();
        store.create_task(&task("t1", "prj", Vec::new())).unwrap();
        store
            .set_task_state("t1", TaskState::Running, Some("s1"))
            .unwrap();

        // A failed turn requeues the task and remembers where it failed.
        let retried = store.retry_task("t1", 3).unwrap().expect("task row");
        assert_eq!(retried.state, TaskState::Queued);
        assert_eq!(retried.attempts, 1);
        assert_eq!(retried.session_id, None, "a queued task has no owner");
        assert_eq!(retried.excluded_sessions, vec!["s1".to_string()]);

        // A second failure elsewhere accumulates instead of replacing.
        store
            .set_task_state("t1", TaskState::Running, Some("s2"))
            .unwrap();
        let retried = store.retry_task("t1", 3).unwrap().unwrap();
        assert_eq!(retried.attempts, 2);
        assert_eq!(
            retried.excluded_sessions,
            vec!["s1".to_string(), "s2".to_string()]
        );

        // Giving up keeps the last session for the report, and adds nothing.
        store
            .set_task_state("t1", TaskState::Running, Some("s3"))
            .unwrap();
        let failed = store.retry_task("t1", 3).unwrap().unwrap();
        assert_eq!(failed.state, TaskState::Failed);
        assert_eq!(failed.session_id.as_deref(), Some("s3"));
        assert_eq!(
            failed.excluded_sessions,
            vec!["s1".to_string(), "s2".to_string()],
            "a task that gave up is not routed again, so s3 is not excluded"
        );
    }

    #[test]
    fn path_owners_rank_by_hits_for_route_affinity() {
        let store = Store::in_memory().unwrap();
        store.record_path_owner("prj", "src/a.rs", "s1").unwrap();
        store.record_path_owner("prj", "src/a.rs", "s2").unwrap();
        store.record_path_owner("prj", "src/a.rs", "s2").unwrap();
        assert_eq!(
            store.path_owners("prj", "src/a.rs").unwrap(),
            vec!["s2".to_string(), "s1".to_string()]
        );
        // Another project sees nothing: affinity never crosses project lines.
        assert!(store.path_owners("other", "src/a.rs").unwrap().is_empty());
    }

    #[test]
    fn projects_are_unique_by_root_and_ids_are_stable() {
        let store = Store::in_memory().unwrap();
        let first = store
            .upsert_project("/tmp/eix-one", "dir", "eix-one")
            .unwrap();
        let again = store
            .upsert_project("/tmp/eix-one", "dir", "renamed")
            .unwrap();
        assert_eq!(first.id, again.id, "the root decides identity");
        assert_eq!(again.name, "renamed", "the newest name wins");
        assert_eq!(store.list_projects().unwrap().len(), 1);

        // Reopening the same database yields the same id: it is derived from
        // the root, not from a counter.
        assert_eq!(super::project_id_for("/tmp/eix-one"), first.id);

        let other = store
            .upsert_project("/tmp/eix-two", "git", "eix-two")
            .unwrap();
        assert_ne!(other.id, first.id);
        assert_eq!(store.list_projects().unwrap().len(), 2);
    }

    #[test]
    fn deleting_a_project_keeps_sessions_and_drops_routing_rows() {
        let store = Store::in_memory().unwrap();
        let project = store
            .upsert_project("/tmp/eix-del", "dir", "eix-del")
            .unwrap();
        store.create_session(&session("worker")).unwrap();
        store
            .set_session_project("worker", Some(&project.id), ProjectRole::Worker)
            .unwrap();
        store
            .record_path_owner(&project.id, "src/a.rs", "worker")
            .unwrap();
        store.set_project_status(&project.id, "note").unwrap();

        assert!(store.delete_project(&project.id).unwrap());
        assert!(store.get_project(&project.id).unwrap().is_none());
        assert!(store.list_projects().unwrap().is_empty());
        assert_eq!(
            store.get_session("worker").unwrap().unwrap().project_id,
            None,
            "the thread survives and falls back to cwd grouping"
        );
        assert!(store
            .path_owners(&project.id, "src/a.rs")
            .unwrap()
            .is_empty());
        assert!(store.project_status(&project.id).unwrap().is_none());
        assert!(
            !store.delete_project(&project.id).unwrap(),
            "deleting twice reports a miss instead of failing"
        );
    }

    #[test]
    fn sessions_belong_to_a_project_and_role_survives_a_listing() {
        let store = Store::in_memory().unwrap();
        let project = store.upsert_project("/tmp/eix-p", "dir", "eix-p").unwrap();
        store.create_session(&session("worker")).unwrap();
        store.create_session(&session("lead")).unwrap();
        assert_eq!(
            store.get_session("worker").unwrap().unwrap().project_id,
            None,
            "a session without a project keeps the pre-project behavior"
        );

        store
            .set_session_project("worker", Some(&project.id), ProjectRole::Worker)
            .unwrap();
        store
            .set_session_project("lead", Some(&project.id), ProjectRole::Coordinator)
            .unwrap();

        let listed = store.list_sessions().unwrap();
        let lead = listed.iter().find(|row| row.id == "lead").unwrap();
        assert_eq!(lead.project_id.as_deref(), Some(project.id.as_str()));
        assert_eq!(lead.role, ProjectRole::Coordinator);

        assert_eq!(
            store.project_session_counts().unwrap(),
            vec![(project.id.clone(), 2)]
        );

        let pointed = store
            .set_project_coordinator(&project.id, Some("lead"))
            .unwrap()
            .expect("project row");
        assert_eq!(pointed.coordinator_id.as_deref(), Some("lead"));
    }

    #[test]
    fn an_orphan_is_resumed_with_its_work_intact_and_its_leases_cleared() {
        let store = Store::in_memory().unwrap();
        store
            .upsert_project("/tmp/eix-resume", "dir", "eix-resume")
            .unwrap();
        store.create_session(&session("s1")).unwrap();

        // A task that was running when the process died, holding a lease.
        let mut orphan = task(
            "orphan",
            "prj",
            vec![WriteIntent::whole("crates/eixd/src/server.rs")],
        );
        orphan.body = "Fix the thing end to end.".into();
        orphan.conflict_group = Some("one-change".into());
        orphan.priority = 7;
        orphan.state = TaskState::Running;
        orphan.session_id = Some("s1".into());
        orphan.attempts = 1;
        store.create_task(&orphan).unwrap();
        assert_eq!(
            store
                .lease_write_set("prj", "orphan", "s1", &["src/a.rs".to_string()])
                .unwrap(),
            0
        );

        let resumed = store
            .resume_task("orphan", "resumed after restart (resume 1 of 1)")
            .unwrap()
            .expect("task row");
        // The work itself is untouched; only the run bookkeeping moved.
        assert_eq!(resumed.state, TaskState::Queued);
        assert_eq!(resumed.body, "Fix the thing end to end.");
        assert_eq!(
            resumed.write_set[0].path,
            PathBuf::from("crates/eixd/src/server.rs")
        );
        assert_eq!(resumed.conflict_group.as_deref(), Some("one-change"));
        assert_eq!(resumed.priority, 7);
        // Honest state: one more attempt, one recorded resume, and no session.
        assert_eq!(resumed.attempts, 2);
        assert_eq!(resumed.resumes, 1);
        assert_eq!(
            resumed.resume_note.as_deref(),
            Some("resumed after restart (resume 1 of 1)")
        );
        assert!(resumed.session_id.is_none());
        // Its lease is gone, so the next worker can take the path at once.
        assert!(store.project_leases("prj").unwrap().is_empty());

        // Resuming again is a no-op: the row is no longer running, so a second
        // restart cannot double-resume it.
        assert!(store.resume_task("orphan", "again").unwrap().is_none());
        assert_eq!(store.get_task("orphan").unwrap().unwrap().resumes, 1);
    }

    #[test]
    fn a_restart_clears_every_stale_lease() {
        let store = Store::in_memory().unwrap();
        store
            .upsert_project("/tmp/eix-clear-leases", "dir", "eix-clear")
            .unwrap();
        store.create_task(&task("live", "prj", Vec::new())).unwrap();
        store
            .lease_write_set("prj", "live", "s1", &["src/a.rs".to_string()])
            .unwrap();
        assert_eq!(store.project_leases("prj").unwrap().len(), 1);
        assert_eq!(store.clear_task_leases().unwrap(), 1);
        assert!(store.project_leases("prj").unwrap().is_empty());
    }

    /// One call chain commits once, whatever its event count. Before the batch
    /// API each event opened its own transaction, so `N` events meant `N`
    /// commits and `N` `sessions.updated_at` writes.
    #[test]
    fn a_batch_of_events_commits_once() {
        let store = Store::in_memory().unwrap();
        store.create_session(&session("s1")).unwrap();
        let batch = [
            (EventKind::UserMessage, serde_json::json!({ "text": "hi" })),
            (EventKind::StatusChanged, serde_json::json!({})),
            (
                EventKind::AssistantMessage,
                serde_json::json!({ "text": "hello" }),
            ),
        ];

        let before = store.write_begins();
        let written = store.append_events("s1", &batch).unwrap();

        assert_eq!(written.len(), 3);
        assert_eq!(
            written.iter().map(|event| event.seq).collect::<Vec<_>>(),
            vec![1, 2, 3],
            "one batch takes one contiguous seq range"
        );
        assert_eq!(
            store.write_begins() - before,
            1,
            "a turn's batch must commit once, not once per event"
        );
        assert_eq!(store.events("s1").unwrap().len(), 3);
    }

    /// A single failed attempt is retried and then visible; nothing is lost.
    #[test]
    fn a_failed_batch_is_retried_once_and_lands() {
        let store = Store::in_memory().unwrap();
        store.create_session(&session("s1")).unwrap();
        store.fail_next_commits(1);

        let written = store
            .append_events(
                "s1",
                &[(EventKind::UserMessage, serde_json::json!({ "text": "hi" }))],
            )
            .unwrap();

        assert_eq!(written.len(), 1);
        assert_eq!(store.events("s1").unwrap().len(), 1);
    }

    /// Two failed attempts degrade to per-event appends, so a user prompt still
    /// reaches the log even when the multi-row transaction cannot commit.
    #[test]
    fn a_batch_that_fails_twice_falls_back_to_single_appends() {
        let store = Store::in_memory().unwrap();
        store.create_session(&session("s1")).unwrap();
        let batch: Vec<(EventKind, Value)> = (0..3)
            .map(|index| {
                (
                    EventKind::UserMessage,
                    serde_json::json!({ "text": index.to_string() }),
                )
            })
            .collect();
        // Both batch attempts fail; the degraded appends then succeed.
        store.fail_next_commits(2);

        let written = store.append_events("s1", &batch).unwrap();

        assert_eq!(written.len(), 3, "every event is written on the way down");
        let stored = store.events("s1").unwrap();
        assert_eq!(stored.len(), 3);
        assert_eq!(
            stored.iter().map(|event| event.seq).collect::<Vec<_>>(),
            vec![1, 2, 3],
            "the fallback keeps sequence continuity"
        );
    }

    /// A batch that never commits leaves no row visible: readers only ever see
    /// committed turns, never a half-written one.
    #[test]
    fn a_rolled_back_batch_leaves_no_rows_visible() {
        let store = Store::in_memory().unwrap();
        store.create_session(&session("s1")).unwrap();
        let batch: Vec<(EventKind, Value)> = (0..3)
            .map(|index| {
                (
                    EventKind::UserMessage,
                    serde_json::json!({ "text": index.to_string() }),
                )
            })
            .collect();
        // Two batch attempts and every degraded append fail.
        store.fail_next_commits(2 + 3);

        assert!(store.append_events("s1", &batch).is_err());
        assert!(
            store.events("s1").unwrap().is_empty(),
            "an uncommitted turn must be invisible"
        );
    }

    /// Statements are prepared once per batch, not once per event: the count is
    /// the same for 3 events and for 50.
    #[test]
    fn prepare_count_does_not_grow_with_the_batch() {
        let store = Store::in_memory().unwrap();
        store.create_session(&session("s1")).unwrap();
        let batch = |count: usize| -> Vec<(EventKind, Value)> {
            (0..count)
                .map(|index| {
                    (
                        EventKind::AssistantMessage,
                        serde_json::json!({ "text": index.to_string() }),
                    )
                })
                .collect()
        };

        let before = store.prepare_requests();
        store.append_events("s1", &batch(3)).unwrap();
        let small = store.prepare_requests() - before;

        let before = store.prepare_requests();
        store.append_events("s1", &batch(50)).unwrap();
        let large = store.prepare_requests() - before;

        assert_eq!(
            small, large,
            "a 16x larger batch must not prepare more statements"
        );
        assert!(
            large <= 3,
            "an events-only batch prepares MAX(seq), INSERT and updated_at, got {large}"
        );
    }

    /// The WAL window is set explicitly instead of relying on SQLite's 1000.
    #[test]
    fn wal_autocheckpoint_is_set_explicitly() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("eix-store-wal-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open(&dir.join("eix.sqlite3")).unwrap();

        let pages: i64 = store
            .conn()
            .query_row("PRAGMA wal_autocheckpoint", [], |row| row.get(0))
            .unwrap();

        assert_eq!(pages, 2000);
        store.checkpoint_passive().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `MAX(seq)` must stay on the `(session_id, seq)` index; a table scan would
    /// grow with the whole event log.
    #[test]
    fn max_seq_lookup_uses_the_session_seq_index() {
        let store = Store::in_memory().unwrap();
        let conn = store.conn();
        let mut stmt = conn
            .prepare(
                "EXPLAIN QUERY PLAN
                 SELECT COALESCE(MAX(seq), 0) + 1 FROM events WHERE session_id = ?1",
            )
            .unwrap();
        let plan: Vec<String> = stmt
            .query_map(["s1"], |row| row.get::<_, String>(3))
            .unwrap()
            .map(std::result::Result::unwrap)
            .collect();

        let plan = plan.join(" | ");
        assert!(plan.contains("events_session_seq"), "{plan}");
    }

    /// The path `transition()` actually calls: a status change and its event
    /// commit together, so a reader can never see a status whose event is
    /// missing and `updated_at` is written once per change, not per row.
    #[test]
    fn a_status_transition_commits_once_with_its_event() {
        let store = Store::in_memory().unwrap();
        store.create_session(&session("s1")).unwrap();

        let before = store.write_begins();
        let written = store
            .set_status_with_events(
                "s1",
                SessionStatus::Running,
                &[(EventKind::StatusChanged, serde_json::json!({}))],
            )
            .unwrap();

        assert_eq!(written.len(), 1);
        assert_eq!(written[0].seq, 1, "the event is the session's first");
        assert_eq!(
            store.write_begins() - before,
            1,
            "status and its event must share one transaction"
        );
        assert_eq!(
            store.get_session("s1").unwrap().unwrap().status,
            SessionStatus::Running
        );
        assert_eq!(store.events("s1").unwrap().len(), 1);
    }

    #[test]
    fn create_goal_round_trips_and_persists_across_reopen() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("eix-goal-store-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("eix.sqlite3");
        let created = {
            let store = Store::open(&db).unwrap();
            store.create_session(&session("s1")).unwrap();
            store.create_goal("s1", "  ship the goal tool  ").unwrap()
        };
        assert_eq!(created.text, "ship the goal tool", "objective is trimmed");
        assert_eq!(created.status, GoalStatus::Active);
        assert_eq!(created.rounds, 0);
        assert!(!created.done);
        assert!(created.created_at > 0);
        assert_eq!(created.created_at, created.updated_at);

        let reopened = Store::open(&db).unwrap();
        let stored = reopened.goal("s1").unwrap().expect("goal survives reopen");
        assert_eq!(stored.text, "ship the goal tool");
        assert_eq!(stored.status, GoalStatus::Active);
        assert_eq!(stored.created_at, created.created_at);
        assert_eq!(stored.updated_at, created.updated_at);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn update_goal_changes_only_named_fields() {
        let store = Store::in_memory().unwrap();
        store.create_session(&session("s1")).unwrap();
        store.create_goal("s1", "first").unwrap();

        let changed = store
            .update_goal("s1", None, Some(GoalStatus::Complete))
            .unwrap()
            .unwrap();
        assert_eq!(changed.text, "first", "objective stays");
        assert_eq!(changed.status, GoalStatus::Complete);
        assert!(changed.done);

        let changed = store
            .update_goal("s1", Some("second"), None)
            .unwrap()
            .unwrap();
        assert_eq!(changed.text, "second");
        assert_eq!(changed.status, GoalStatus::Complete);

        let changed = store
            .update_goal("s1", None, Some(GoalStatus::Paused))
            .unwrap()
            .unwrap();
        assert_eq!(changed.text, "second");
        assert_eq!(changed.status, GoalStatus::Paused);
        assert!(!changed.done);

        // No goal on another session: update reports None, not an error.
        store.create_session(&session("s2")).unwrap();
        assert!(store.update_goal("s2", Some("x"), None).unwrap().is_none());
        assert!(store.goal("s2").unwrap().is_none());
        // Two sessions stay isolated.
        assert_eq!(store.goal("s1").unwrap().unwrap().text, "second");
        assert!(store.goal("s2").unwrap().is_none());
    }

    #[test]
    fn goal_input_is_validated_with_specific_errors() {
        let store = Store::in_memory().unwrap();
        store.create_session(&session("s1")).unwrap();

        let err = store.create_goal("s1", "   ").unwrap_err().to_string();
        assert!(err.contains("must not be empty"), "{err}");
        let long = "x".repeat(MAX_GOAL_OBJECTIVE_CHARS + 1);
        let err = store.create_goal("s1", &long).unwrap_err().to_string();
        assert!(err.contains("too long"), "{err}");
        assert!(err.contains(&MAX_GOAL_OBJECTIVE_CHARS.to_string()), "{err}");
        assert!(store.goal("s1").unwrap().is_none());

        // The max length itself is accepted.
        let max = "x".repeat(MAX_GOAL_OBJECTIVE_CHARS);
        store.create_goal("s1", &max).unwrap();
        let err = store.create_goal("s1", "again").unwrap_err().to_string();
        assert!(err.contains("already has a goal"), "{err}");

        let err = store
            .update_goal("s1", Some(""), None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("must not be empty"), "{err}");
    }
}
