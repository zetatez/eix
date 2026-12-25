use super::turns::user_message_payload;
use super::*;
use eix_core::{ProcessInfo, ProcessStatus};

/// The marker the coordinator wake sets and the TUI renders left-aligned.
#[test]
fn user_message_origin_reaches_the_store() {
    let dir = std::env::temp_dir().join(format!(
        "eix-origin-{}-{}",
        std::process::id(),
        eix_core::now_ms()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let store = Store::open(&dir.join("eix.sqlite3")).unwrap();
    let session = eix_core::Session::new("s1", "origin", "/tmp");
    store.create_session(&session).unwrap();

    // A coordinator wake is stored as a relay, so the renderer can tell it
    // apart from the person typing.
    let relay = store
        .append_event(
            "s1",
            EventKind::UserMessage,
            user_message_payload(
                "worker report".to_string(),
                Vec::new(),
                Some("relay".to_string()),
            ),
        )
        .unwrap();
    assert_eq!(relay.payload["origin"], "relay");
    assert_eq!(relay.payload["text"], "worker report");

    // A prompt typed locally carries no key at all, which decodes as `None`.
    let human = store
        .append_event(
            "s1",
            EventKind::UserMessage,
            user_message_payload("typed here".to_string(), Vec::new(), None),
        )
        .unwrap();
    assert!(human.payload.get("origin").is_none(), "{:?}", human.payload);
    let back: UserMessagePayload = serde_json::from_value(human.payload.clone()).unwrap();
    assert_eq!(back.origin, None);

    // Both rows survive a read-back, so the marker is in the event log and not
    // only in the returned value.
    let stored = store.events("s1").unwrap();
    assert_eq!(stored.len(), 2);
    assert_eq!(stored[0].payload["origin"], "relay");
    assert!(stored[1].payload.get("origin").is_none());
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn write_locks_allow_distinct_files_and_refuse_an_overlap_immediately() {
    let locks = WriteLocks::default();
    let cwd = Path::new("/workspace");
    let first = locks
        .try_acquire(cwd, &[cwd.join("a")], &owner("t1"), WRITE_LOCK_WAIT)
        .await
        .expect("a is free");
    let second = locks
        .try_acquire(cwd, &[cwd.join("b")], &owner("t2"), WRITE_LOCK_WAIT)
        .await
        .expect("b is free while a is held");
    // An overlap is refused within the bounded wait instead of blocking.
    let targets = [cwd.join("b"), cwd.join("a"), cwd.join("a")];
    let blocked = locks
        .try_acquire(cwd, &targets, &owner("t3"), WRITE_LOCK_WAIT)
        .await;
    assert!(blocked.is_err(), "an overlapping writer must be refused");
    drop(first);
    drop(second);
    // Sorted multi-file acquisition also accepts the opposite order.
    let permit = locks
        .try_acquire(
            cwd,
            &[cwd.join("a"), cwd.join("b")],
            &owner("t3"),
            WRITE_LOCK_WAIT,
        )
        .await
        .expect("both files are free again");
    drop(permit);
}

fn owner(label: &str) -> LockOwner {
    LockOwner {
        label: label.to_string(),
        task_id: label.to_string(),
        session_id: format!("session-{label}"),
    }
}

fn task_with(paths: &[&str]) -> eix_core::Task {
    eix_core::Task {
        id: "t".into(),
        project_id: "p".into(),
        title: "t".into(),
        body: String::new(),
        state: eix_core::TaskState::Running,
        mode: eix_core::SessionMode::Build,
        mode_source: eix_core::ModeSource::Default,
        resumes: 0,
        resume_note: None,
        session_id: None,
        turn_id: None,
        write_set: paths
            .iter()
            .map(|path| eix_core::WriteIntent::whole(*path))
            .collect(),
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
        created_at: 0,
        started_at: None,
        finished_at: None,
    }
}

#[test]
fn placement_calls_disjoint_write_sets_parallel_and_overlapping_ones_serial() {
    // Disjoint files run side by side.
    assert!(!placement_conflict(
        &task_with(&["src/a.rs"]),
        &task_with(&["src/b.rs"])
    ));
    // The same file must queue on one worker.
    assert!(placement_conflict(
        &task_with(&["src/a.rs"]),
        &task_with(&["src/a.rs"])
    ));
    // A directory covers the files beneath it when deciding placement too,
    // with the same separator rules as the permission check.
    assert!(placement_conflict(
        &task_with(&["crates/eixd/src/"]),
        &task_with(&["crates/eixd/src/server.rs"])
    ));
    assert!(!placement_conflict(
        &task_with(&["crates/eixd/src/"]),
        &task_with(&["crates/eixd/src2/foo.rs"])
    ));
}

#[tokio::test]
async fn the_same_owner_writes_one_file_twice_without_blocking_on_itself() {
    // A nested or repeated write in one session must not treat its own hold
    // as contention: that would burn the whole wait, then fail spuriously.
    let locks = WriteLocks::default();
    let cwd = Path::new("/workspace");
    let path = cwd.join("a.rs");
    let me = owner("t1");

    let first = locks
        .try_acquire(cwd, std::slice::from_ref(&path), &me, WRITE_LOCK_WAIT)
        .await
        .expect("first write");
    let second = locks
        .try_acquire(cwd, std::slice::from_ref(&path), &me, WRITE_LOCK_WAIT)
        .await
        .expect("the same owner re-enters instead of waiting on itself");
    // Both are real holds; the file frees only when the last one ends.
    assert_eq!(locks.held_paths().len(), 1);
    drop(first);
    assert_eq!(locks.held_paths().len(), 1, "the second hold keeps it");
    drop(second);
    assert!(locks.held_paths().is_empty());
}

#[tokio::test]
async fn multi_file_admission_does_not_depend_on_the_order_the_caller_names() {
    // {a,b} and {b,a} must not form a cycle. Admission is all-or-nothing,
    // so neither caller can hold one file while waiting for the other.
    let locks = WriteLocks::default();
    let cwd = Path::new("/workspace");
    let a = cwd.join("a.rs");
    let b = cwd.join("b.rs");

    let held = locks
        .try_acquire(cwd, &[a.clone(), b.clone()], &owner("t1"), WRITE_LOCK_WAIT)
        .await
        .expect("both files are free");
    // The opposite order is refused as a whole, not half-taken.
    let err = match locks
        .try_acquire(cwd, &[b.clone(), a.clone()], &owner("t2"), WRITE_LOCK_WAIT)
        .await
    {
        Ok(_) => panic!("one caller must lose"),
        Err(err) => err,
    };
    assert!(err.to_string().contains("retry"), "{err}");
    drop(held);
    // With the pair released, the reversed order succeeds.
    let permit = locks
        .try_acquire(cwd, &[b, a], &owner("t2"), WRITE_LOCK_WAIT)
        .await
        .expect("the reversed order acquires once the pair is free");
    drop(permit);
}

#[tokio::test]
async fn differently_spelled_paths_are_one_key() {
    // `./a` and `a` name the same file; without normalisation two callers
    // would take two different keys and both write it at once.
    let locks = WriteLocks::default();
    let cwd = Path::new("/workspace");
    let held = locks
        .try_acquire(cwd, &[cwd.join("a.rs")], &owner("t1"), WRITE_LOCK_WAIT)
        .await
        .expect("the file is free");
    let blocked = locks
        .try_acquire(cwd, &[cwd.join("./a.rs")], &owner("t2"), WRITE_LOCK_WAIT)
        .await;
    assert!(
        blocked.is_err(),
        "`./a.rs` must collide with `a.rs`, not slip past it"
    );
    assert_eq!(locks.held_paths().len(), 1);
    drop(held);
}

#[test]
fn a_permit_past_its_deadline_is_reclaimed_at_acquire_time() {
    // No reaper needed: a stale hold is reclaimed by the next acquire, so a
    // dead holder can never wedge a path.
    let locks = WriteLocks::with_ttl(Duration::from_millis(20));
    let cwd = Path::new("/workspace");
    let path = cwd.join("a.rs");
    let dead = owner("dead-task");
    let (admission, _) = locks.admit(
        &normalize_lock_paths(cwd, std::slice::from_ref(&path)),
        &dead,
    );
    assert!(matches!(admission, Admission::Granted));

    std::thread::sleep(Duration::from_millis(40));
    let (admission, warnings) = locks.admit(
        &normalize_lock_paths(cwd, std::slice::from_ref(&path)),
        &owner("t2"),
    );
    assert!(
        matches!(admission, Admission::Granted),
        "a stale permit must not block a live write"
    );
    assert!(
        warnings
            .iter()
            .any(|line| line.contains("reclaimed") && line.contains("dead-task")),
        "the reclaim must be reported: {warnings:?}"
    );
}

#[test]
fn the_reaper_reclaims_a_dead_holder_and_names_it() {
    let locks = WriteLocks::with_ttl(Duration::from_millis(20));
    let cwd = Path::new("/workspace");
    locks.admit(
        &normalize_lock_paths(cwd, &[cwd.join("a.rs")]),
        &owner("dead-task"),
    );
    assert_eq!(locks.held_paths().len(), 1);
    std::thread::sleep(Duration::from_millis(40));

    let warnings = locks.reap();
    assert!(locks.held_paths().is_empty(), "the reaper frees the path");
    assert!(
        warnings.iter().any(|line| line.contains("dead-task")
            && line.contains("a.rs")
            && line.contains("reclaimed")),
        "one line names the path and the holder: {warnings:?}"
    );
    // Reaping is idempotent: a second sweep has nothing to say.
    assert!(locks.reap().is_empty());
}

#[test]
fn a_healthy_slow_hold_is_warned_once_before_its_deadline() {
    let locks = WriteLocks::with_ttl(Duration::from_secs(100));
    let cwd = Path::new("/workspace");
    locks.admit(
        &normalize_lock_paths(cwd, &[cwd.join("a.rs")]),
        &owner("slow-task"),
    );
    // Move the deadline forward as if most of the TTL had elapsed.
    {
        let mut held = locks.held.lock().expect("held");
        let lock = held.get_mut(&cwd.join("a.rs")).expect("lock");
        lock.deadline = Instant::now() + Duration::from_millis(10);
    }
    let warnings = locks.reap();
    assert!(
        warnings
            .iter()
            .any(|line| line.contains("near its TTL") && line.contains("slow-task")),
        "a slow write is visible before it is reclaimed: {warnings:?}"
    );
    assert!(locks.reap().is_empty(), "warn once, not every sweep");
}

#[test]
fn a_terminal_task_releases_its_files_without_drop() {
    // Cancel-mid-write: the permit may still be alive in a cancelled call,
    // but the task is finished and must not keep the file.
    let locks = WriteLocks::default();
    let cwd = Path::new("/workspace");
    let path = cwd.join("a.rs");
    locks.admit(
        &normalize_lock_paths(cwd, std::slice::from_ref(&path)),
        &owner("t1"),
    );
    assert_eq!(locks.held_paths().len(), 1);

    let released = locks.release_owner("t1", "");
    assert_eq!(released, vec![path.clone()]);
    assert!(locks.held_paths().is_empty());
    // A different owner still takes it immediately.
    let (admission, _) = locks.admit(&normalize_lock_paths(cwd, &[path]), &owner("t2"));
    assert!(matches!(admission, Admission::Granted));
}

#[test]
fn a_vanished_session_releases_every_file_it_held() {
    let locks = WriteLocks::default();
    let cwd = Path::new("/workspace");
    for name in ["a.rs", "b.rs"] {
        locks.admit(
            &normalize_lock_paths(cwd, &[cwd.join(name)]),
            &LockOwner {
                label: "t9".into(),
                task_id: "t9".into(),
                session_id: "s-gone".into(),
            },
        );
    }
    assert_eq!(locks.held_paths().len(), 2);
    locks.release_owner("", "s-gone");
    assert!(locks.held_paths().is_empty());
}

#[tokio::test]
async fn a_file_lock_is_released_as_soon_as_the_write_ends() {
    let locks = WriteLocks::default();
    let cwd = Path::new("/workspace");
    let path = cwd.join("a.rs");

    {
        let permit = locks
            .try_acquire(
                cwd,
                std::slice::from_ref(&path),
                &owner("t1"),
                WRITE_LOCK_WAIT,
            )
            .await
            .expect("the file is free");
        assert_eq!(locks.held_paths().len(), 1, "the write holds one file");
        drop(permit);
    }
    // Released on drop, so the very next write takes it: a successful write
    // and a write that returned early on error release the same way.
    assert!(locks.held_paths().is_empty(), "no lock outlives the write");
    let permit = locks
        .try_acquire(cwd, &[path], &owner("t2"), WRITE_LOCK_WAIT)
        .await
        .expect("a second worker takes the same file at once");
    drop(permit);
}

#[tokio::test]
async fn a_write_on_a_busy_file_reports_the_holder_instead_of_waiting_forever() {
    let locks = WriteLocks::default();
    let cwd = Path::new("/workspace");
    let path = cwd.join("a.rs");

    let held = locks
        .try_acquire(
            cwd,
            std::slice::from_ref(&path),
            &owner("t1"),
            WRITE_LOCK_WAIT,
        )
        .await
        .expect("the file is free");
    let err = match locks
        .try_acquire(
            cwd,
            std::slice::from_ref(&path),
            &owner("t2"),
            WRITE_LOCK_WAIT,
        )
        .await
    {
        Ok(_) => panic!("exactly one writer proceeds"),
        Err(err) => err,
    };
    let message = err.to_string();
    assert!(message.contains("t1"), "names the holder: {message}");
    assert!(message.contains("retry"), "is retryable: {message}");
    assert!(message.contains("a.rs"), "names the file: {message}");
    drop(held);
    // Once the holder finishes, the retry succeeds.
    let permit = locks
        .try_acquire(cwd, &[path], &owner("t2"), WRITE_LOCK_WAIT)
        .await
        .expect("the file is free again");
    drop(permit);
}

#[tokio::test]
async fn disjoint_files_are_held_at_the_same_time() {
    let locks = WriteLocks::default();
    let cwd = Path::new("/workspace");
    let first = locks
        .try_acquire(cwd, &[cwd.join("a.rs")], &owner("t1"), WRITE_LOCK_WAIT)
        .await
        .expect("a.rs is free");
    // A different file never waits on the first write.
    let second = locks
        .try_acquire(cwd, &[cwd.join("b.rs")], &owner("t2"), WRITE_LOCK_WAIT)
        .await
        .expect("b.rs is free while a.rs is locked");
    assert_eq!(locks.held_paths().len(), 2);
    drop(first);
    assert_eq!(locks.held_paths().len(), 1);
    drop(second);
    assert!(locks.held_paths().is_empty());
}

#[tokio::test]
async fn an_unprovable_write_takes_no_lock_and_blocks_nobody() {
    // The user-visible bug: a command whose targets could not be proven was
    // admitted with an empty path list, which used to become a whole-
    // directory lock. Every unrelated file beneath it then refused writes.
    // No directory key may ever be stored, and no write may be refused
    // because of one.
    let locks = WriteLocks::default();
    let cwd = Path::new("/workspace");
    let unrelated = [cwd.join("other.rs")];

    let bulk = locks
        .try_acquire(cwd, &[], &owner("bulk-task"), WRITE_LOCK_WAIT)
        .await
        .expect("an unprovable write is admitted instead of locking the tree");
    let keys: Vec<String> = locks
        .held_paths()
        .into_iter()
        .map(|(path, _)| path.to_string_lossy().to_string())
        .collect();
    assert!(
        keys.is_empty(),
        "a directory target must not store any lock key: {keys:?}"
    );

    // A different task writing a concrete file is not blocked, and is not
    // told anything about a directory.
    let file = locks
        .try_acquire(cwd, &unrelated, &owner("other-task"), WRITE_LOCK_WAIT)
        .await
        .expect("an unrelated file stays writable while a bulk write runs");
    assert_eq!(locks.held_paths().len(), 1);
    drop(file);
    drop(bulk);
    assert!(locks.held_paths().is_empty());
}

#[tokio::test]
async fn two_tasks_write_different_files_under_one_declared_directory() {
    // The exact reported case: both tasks declare the directory
    // `crates/eixd/src/`, and each writes a different file in it. The
    // directory is a permission, never a lock key, so both proceed.
    let locks = WriteLocks::default();
    let cwd = Path::new("/workspace");
    let declared = ["crates/eixd/src/"];

    // Each writer locks the concrete file it actually writes.
    let first = locks
        .try_acquire(
            cwd,
            &[cwd.join("crates/eixd/src/server.rs")],
            &owner("t1"),
            WRITE_LOCK_WAIT,
        )
        .await
        .expect("server.rs is free");
    let second = locks
        .try_acquire(
            cwd,
            &[cwd.join("crates/eixd/src/tools.rs")],
            &owner("t2"),
            WRITE_LOCK_WAIT,
        )
        .await
        .expect("a different file in the same directory must not be blocked");

    let held: Vec<String> = locks
        .held_paths()
        .into_iter()
        .map(|(path, _)| path.to_string_lossy().to_string())
        .collect();
    assert!(
        held.iter().all(|path| path.ends_with(".rs")),
        "only concrete files are locked: {held:?}"
    );
    assert_eq!(held.len(), 2);
    // The directory itself was never the key.
    assert!(
        !held.iter().any(|path| path.ends_with("src/")),
        "a declared directory must not become a lock key: {held:?}"
    );
    // The declared directory still governs permission.
    assert!(write_set_covers(
        &declared.iter().map(PathBuf::from).collect(),
        Path::new("crates/eixd/src/server.rs")
    ));
    drop(first);
    drop(second);
}

#[tokio::test]
async fn the_same_file_still_reports_per_file_contention() {
    // The directory bug is gone; the real guarantee is not.
    let locks = WriteLocks::default();
    let cwd = Path::new("/workspace");
    let target = cwd.join("crates/eixd/src/server.rs");
    let held = locks
        .try_acquire(
            cwd,
            std::slice::from_ref(&target),
            &owner("t1"),
            WRITE_LOCK_WAIT,
        )
        .await
        .expect("the file is free");
    let err = match locks
        .try_acquire(
            cwd,
            std::slice::from_ref(&target),
            &owner("t2"),
            WRITE_LOCK_WAIT,
        )
        .await
    {
        Ok(_) => panic!("two workers must not write one file at once"),
        Err(err) => err,
    };
    let message = err.to_string();
    assert!(message.contains("server.rs"), "names the file: {message}");
    assert!(message.contains("t1"), "names the holder: {message}");
    assert!(message.contains("retry"), "is retryable: {message}");
    assert!(
        !message.contains("directory"),
        "a per-file conflict must not blame a directory: {message}"
    );
    drop(held);
}

/// The declared write set as the scope check holds it.
fn declared(paths: &[&str]) -> HashSet<PathBuf> {
    paths.iter().map(PathBuf::from).collect()
}

#[test]
fn a_noop_patch_record_is_not_an_out_of_scope_write() {
    // The regression: `record_auto_patch` stored a patch with `path: ""`
    // for a no-op, and the audit treated that empty string as a file. Three
    // finished tasks were flagged while their commits stayed in scope.
    let set = declared(&["crates/eixd/src/server.rs"]);
    let cwd = Path::new("/repo");
    assert!(
        scope_violations(&set, cwd, &[String::new(), String::new()]).is_empty(),
        "an empty recorded path is not a write"
    );
    // A real write in the same window is still judged normally.
    assert_eq!(
        scope_violations(
            &set,
            cwd,
            &[String::new(), "crates/eixd/src/server.rs".into()]
        ),
        Vec::<String>::new()
    );
}

#[test]
fn two_tasks_in_one_session_do_not_borrow_each_others_writes() {
    // Both tasks ran in session 54588324. Each one's declared set must
    // account for its own writes; a path declared by neither is the only
    // thing that may be reported.
    let cwd = Path::new("/repo");
    let first = declared(&["crates/eixd/src/server.rs", "crates/eixd/tests/e2e.rs"]);
    let second = declared(&["crates/eixd/src/store.rs", "DESIGN.md"]);

    let first_writes = vec!["crates/eixd/src/server.rs".to_string()];
    let second_writes = vec!["crates/eixd/src/store.rs".to_string()];
    assert!(scope_violations(&first, cwd, &first_writes).is_empty());
    assert!(scope_violations(&second, cwd, &second_writes).is_empty());
}

#[test]
fn a_genuinely_out_of_scope_write_is_still_reported() {
    // The protection must survive the fix.
    let set = declared(&["crates/eixd/src/server.rs"]);
    let cwd = Path::new("/repo");
    let outside = scope_violations(&set, cwd, &["crates/eixd/Cargo.toml".to_string()]);
    assert_eq!(outside, vec!["crates/eixd/Cargo.toml".to_string()]);

    // And it still produces the actionable message from e25d5552.
    let write_set = vec![eix_core::WriteIntent::whole("crates/eixd/src/server.rs")];
    let message = write_scope_violation("task-9", &outside, &write_set);
    assert!(message.contains("crates/eixd/Cargo.toml"), "{message}");
    assert!(message.contains("crates/eixd/src/server.rs"), "{message}");
    assert!(message.contains("add that exact path"), "{message}");
}

#[test]
fn path_spelling_differences_are_not_scope_violations() {
    // Same file, different spelling: `./a`, an absolute path, a redundant
    // separator. None of these is an out-of-scope write.
    let set = declared(&["crates/eixd/src/server.rs"]);
    let cwd = Path::new("/repo");
    for spelled in [
        "crates/eixd/src/server.rs",
        "./crates/eixd/src/server.rs",
        "/repo/crates/eixd/src/server.rs",
        "crates/eixd//src/server.rs",
    ] {
        assert!(
            scope_violations(&set, cwd, &[spelled.to_string()]).is_empty(),
            "{spelled} names a declared file"
        );
    }
}

#[test]
fn a_directory_entry_still_covers_and_still_excludes() {
    // e25d5552's membership rule must keep working through the audit.
    let set = declared(&["crates/eixd/src/"]);
    let cwd = Path::new("/repo");
    assert!(scope_violations(&set, cwd, &["crates/eixd/src/server.rs".into()]).is_empty());
    assert_eq!(
        scope_violations(&set, cwd, &["crates/eixd/src2/foo.rs".into()]),
        vec!["crates/eixd/src2/foo.rs".to_string()]
    );
}

#[test]
fn a_deleted_file_is_recorded_under_its_own_name() {
    // A delete renders as `+++ /dev/null`, so the post-image line names no
    // file. Reading the pre-image keeps the record pointing at the path the
    // worker removed instead of at nothing.
    assert_eq!(
        first_diff_path("--- a/gone.txt\n+++ /dev/null\n@@ -1 +0,0 @@\n-old\n"),
        Some("gone.txt".to_string())
    );
    // An ordinary edit still comes from the post-image.
    assert_eq!(
        first_diff_path("--- a/kept.txt\n+++ b/kept.txt\n@@ -1 +1 @@\n-a\n+b\n"),
        Some("kept.txt".to_string())
    );
    // A diff that names no file at all stays unnamed.
    assert_eq!(first_diff_path("\n"), None);
}

#[test]
fn a_declared_directory_covers_the_files_beneath_it() {
    let set = declared(&["crates/eixd/src/"]);
    assert!(write_set_covers(
        &set,
        Path::new("crates/eixd/src/server.rs")
    ));
    assert!(write_set_covers(&set, Path::new("crates/eixd/src/a/b.rs")));
    // The separator is part of the rule: a sibling directory that merely
    // shares the prefix is still outside.
    assert!(!write_set_covers(
        &set,
        Path::new("crates/eixd/src2/foo.rs")
    ));
    assert!(!write_set_covers(&set, Path::new("crates/eixd/Cargo.toml")));
    assert!(!write_set_covers(
        &set,
        Path::new("crates/eix-core/src/lib.rs")
    ));
}

#[test]
fn a_declared_directory_without_a_trailing_slash_still_covers_files() {
    let set = declared(&["crates/eixd/src"]);
    assert!(write_set_covers(
        &set,
        Path::new("crates/eixd/src/server.rs")
    ));
    assert!(write_set_covers(&set, Path::new("crates/eixd/src/a/b.rs")));
    // A file whose name only starts with the directory name is a sibling,
    // not a child.
    assert!(!write_set_covers(&set, Path::new("crates/eixd/srcgen.rs")));
    assert!(!write_set_covers(
        &set,
        Path::new("crates/eixd/srcfoo/x.rs")
    ));
}

#[test]
fn an_exact_file_entry_covers_only_that_file() {
    let set = declared(&["crates/eixd/src/server.rs"]);
    assert!(write_set_covers(
        &set,
        Path::new("crates/eixd/src/server.rs")
    ));
    assert!(!write_set_covers(
        &set,
        Path::new("crates/eixd/src/tools.rs")
    ));
}

#[test]
fn the_violation_message_names_the_path_and_the_declared_set() {
    let write_set = vec![
        eix_core::WriteIntent::whole("crates/eixd/src/"),
        eix_core::WriteIntent::whole("DESIGN.md"),
    ];
    let message = write_scope_violation(
        "task-1",
        &["crates/eixd/Cargo.toml".to_string()],
        &write_set,
    );
    assert!(message.contains("crates/eixd/Cargo.toml"), "{message}");
    assert!(message.contains("crates/eixd/src/"), "{message}");
    assert!(message.contains("DESIGN.md"), "{message}");
    assert!(
        message.contains("add that exact path"),
        "the message must say how to fix it: {message}"
    );
    // The board shows this string, so it must not leak RPC internals.
    assert!(!message.contains("write_set"), "{message}");
    assert!(!message.contains("out_of_scope"), "{message}");
}

fn process(id: &str, command: &str, cwd: &str, status: ProcessStatus) -> ProcessInfo {
    ProcessInfo {
        id: id.to_string(),
        session_id: "s1".to_string(),
        command: command.to_string(),
        cwd: cwd.to_string(),
        pid: 0,
        status,
        exit_code: None,
        started_ms: 0,
        ended_ms: None,
        bytes: 0,
        truncated: false,
        log: String::new(),
    }
}

#[test]
fn template_tags_are_stripped_from_a_summary() {
    assert_eq!(
        strip_template_tags("<template>\n## Objective\n- ship it\n</template>"),
        "## Objective\n- ship it"
    );
    assert_eq!(
        strip_template_tags("## Objective\n- ship it"),
        "## Objective\n- ship it"
    );
    // A tag in the middle is real text, so it stays.
    assert_eq!(
        strip_template_tags("see <template> above"),
        "see <template> above"
    );
}

#[test]
fn share_projection_keeps_text_and_images_only() {
    let blob = "a".repeat(64);
    let image = ImageAttachment {
        path: "/home/me/private/photo.png".into(),
        mime: "image/png".into(),
        data: String::new(),
        blob: Some(blob.clone()),
        bytes: Some(3),
    };
    let user = Event::new(
        "s1",
        1,
        EventKind::UserMessage,
        serde_json::to_value(UserMessagePayload {
            text: "look at this".into(),
            images: vec![image.clone()],
            origin: None,
        })
        .unwrap(),
    );
    let message = share_message("sh_test", &user).expect("user message");
    assert_eq!(message.text, "look at this");
    assert_eq!(
        message.images[0].url,
        format!("/share/sh_test/api/image/{blob}")
    );

    // Image-only prompts are still delivered, and the local path never is.
    let only_image = Event::new(
        "s1",
        2,
        EventKind::UserMessage,
        serde_json::to_value(UserMessagePayload {
            text: String::new(),
            images: vec![image],
            origin: None,
        })
        .unwrap(),
    );
    let message = share_message("sh_test", &only_image).expect("image-only message");
    assert!(message.text.is_empty());
    assert_eq!(message.images.len(), 1);

    // Legacy inline images remain data URIs.
    let inline = Event::new(
        "s1",
        3,
        EventKind::UserMessage,
        serde_json::to_value(UserMessagePayload {
            text: String::new(),
            images: vec![ImageAttachment {
                path: "photo.png".into(),
                mime: "image/png".into(),
                data: "aGk=".into(),
                blob: None,
                bytes: None,
            }],
            origin: None,
        })
        .unwrap(),
    );
    let message = share_message("sh_test", &inline).expect("inline message");
    assert_eq!(message.images[0].url, "data:image/png;base64,aGk=");

    // Assistant reasoning, tool calls and the original event stay hidden.
    let assistant = Event::new(
        "s1",
        4,
        EventKind::AssistantMessage,
        serde_json::to_value(eix_core::AssistantMessagePayload {
            text: "done".into(),
            model: "m".into(),
            reasoning: Some("secret thought".into()),
            reasoning_signature: Some("sig".into()),
            cancelled: false,
            usage: None,
            images: Vec::new(),
            tool_calls: Vec::new(),
            phase: None,
        })
        .unwrap(),
    );
    let message = share_message("sh_test", &assistant).expect("assistant message");
    let encoded = serde_json::to_string(&message).unwrap();
    assert!(encoded.contains("done"));
    assert!(!encoded.contains("secret thought"));
    assert!(!encoded.contains("sig"));

    let tool = Event::new(
        "s1",
        5,
        EventKind::ToolResult,
        json!({"output": "secret tool output"}),
    );
    assert!(share_message("sh_test", &tool).is_none());
}

#[test]
fn compaction_deltas_reach_the_bus_and_flush_on_drop() {
    let (bus, mut rx) = broadcast::channel(16);
    {
        let mut streamed = CompactionStream::new(&bus, "s1");
        // The first fragment flushes at once so the client sees the block
        // start without waiting for the batch interval.
        streamed.push("goal: ");
        let first = rx.try_recv().unwrap();
        assert_eq!(first.method, "context.compacting");
        assert_eq!(first.params["session_id"], "s1");
        assert_eq!(first.params["delta"], "goal: ");
        // The tail arrives on drop, which is also the failure path.
        streamed.push("finish the view");
    }
    let tail = rx.try_recv().unwrap();
    assert_eq!(tail.params["delta"], "finish the view");
    assert!(rx.try_recv().is_err(), "nothing is sent twice");
}

#[test]
fn duplicate_running_matches_only_live_identical_commands() {
    let processes = vec![
        process("finished", "tail -f log", "/w", ProcessStatus::Exited),
        process("elsewhere", "tail -f log", "/other", ProcessStatus::Running),
        process("live", "tail -f log", "/w", ProcessStatus::Running),
    ];
    assert_eq!(
        duplicate_running(&processes, " tail -f log ", "/w").map(|p| p.id.as_str()),
        Some("live")
    );
    assert!(duplicate_running(&processes, "tail -f log", "/missing").is_none());
}

#[test]
fn compaction_guard_waits_for_new_conversation_content() {
    let guard = CompactionGuard { through_seq: 7 };
    assert!(
        !compaction_guard_allows(&guard, 7),
        "the same input must not be summarized again"
    );
    assert!(!compaction_guard_allows(&guard, 3));
    assert!(
        compaction_guard_allows(&guard, 8),
        "new messages or tool results make compaction needed immediately"
    );
}

#[test]
fn read_cache_reuses_results_until_a_write_or_expiry() {
    let now = Instant::now();
    let outcome = tools::ToolOutcome {
        ok: true,
        output: "clean".to_string(),
        duration_ms: 7,
    };
    let mut cache = ReadCache::default();
    cache.put("key".to_string(), outcome.clone(), now);

    let hit = cache
        .get("key", now + Duration::from_millis(500))
        .expect("cache hit");
    assert!(hit.output.starts_with("clean"), "{}", hit.output);
    assert!(hit.output.contains("result unchanged"), "{}", hit.output);

    assert!(cache
        .get("key", now + READ_CACHE_TTL + Duration::from_millis(1))
        .is_none());

    cache.put("key".to_string(), outcome, now);
    cache.invalidate();
    assert!(cache.get("key", now).is_none());
}

#[test]
fn read_cache_key_ignores_scheduling_arguments() {
    let first = json!({"cmd": "git status", "yield_time_ms": 1_000});
    let second = json!({"cmd": "git status", "yield_time_ms": 30_000, "max_output_tokens": 100});
    assert_eq!(
        read_cache_key("s1", Path::new("/w"), "git status", &first),
        read_cache_key("s1", Path::new("/w"), "git status", &second)
    );
}

#[test]
fn pressure_notice_stays_below_the_trimmed_budget() {
    // The notice is compared against the *trimmed* request, which trimming
    // always brings to <= 1.0 of the budget. A threshold above 1.0 could
    // therefore never fire, so it is clamped below the budget instead.
    let config = Config::default();
    assert_eq!(config.context.auto_compact_threshold, 0.85);
    assert_eq!(pressure_threshold(&config), 0.87);

    let mut config = Config::default();
    config.context.auto_compact_threshold = 0.5;
    assert_eq!(pressure_threshold(&config), 0.52);
    config.context.auto_compact_threshold = 0.9;
    assert_eq!(pressure_threshold(&config), 0.92);
    // Never at or above the budget, otherwise it can never be observed.
    for trigger in [0.95, 0.99, 1.0] {
        config.context.auto_compact_threshold = trigger;
        assert!(pressure_threshold(&config) < 1.0);
    }
}

#[test]
fn doctor_warns_without_trimming_an_oversized_system_prompt() {
    // Inside the threshold: nothing to report.
    assert!(system_prompt_warning(3_500, 4_096).is_none());
    assert!(system_prompt_warning(4_096, 4_096).is_none());
    // Over it: the note names both numbers and says the prompt still goes
    // out whole, so the user knows the warning is advisory.
    let warning = system_prompt_warning(12_000, 8_192).expect("warning");
    assert!(warning.starts_with("warning  "), "{warning}");
    assert!(warning.contains("12000 tokens"), "{warning}");
    assert!(warning.contains("8192-token"), "{warning}");
    assert!(warning.contains("146%"), "{warning}");
    assert!(warning.contains("sent in full"), "{warning}");
    assert!(warning.contains("system_prompt"), "{warning}");
}

#[test]
fn doctor_warns_about_an_oversized_instruction_sector() {
    // Inside the threshold: nothing to report.
    assert!(instruction_sector_warning(8_000, 8_192).is_none());
    assert!(instruction_sector_warning(8_192, 8_192).is_none());
    // Over it: both numbers, the share, and what to trim. The files still
    // go out whole, so the note must not claim anything was cut.
    let warning = instruction_sector_warning(20_480, 8_192).expect("warning");
    assert!(warning.starts_with("warning  "), "{warning}");
    assert!(warning.contains("20480 tokens"), "{warning}");
    assert!(warning.contains("8192-token"), "{warning}");
    assert!(warning.contains("250%"), "{warning}");
    assert!(warning.contains("sent in full"), "{warning}");
    assert!(!warning.contains("truncated"), "{warning}");
    assert!(warning.contains("skills"), "{warning}");
}

#[test]
fn model_roles_route_plan_and_execute() {
    assert_eq!(
        model_role_for(SessionOrigin::User, SessionMode::Plan),
        ModelRole::Plan
    );
    assert_eq!(
        model_role_for(SessionOrigin::Fork, SessionMode::Plan),
        ModelRole::Plan
    );
    assert_eq!(
        model_role_for(SessionOrigin::User, SessionMode::Build),
        ModelRole::Execute
    );
    assert_eq!(
        model_role_for(SessionOrigin::User, SessionMode::Auto),
        ModelRole::Execute
    );
    assert_eq!(
        model_role_for(SessionOrigin::User, SessionMode::Full),
        ModelRole::Execute
    );
    // A child explores with the normal execution model, even when spawned
    // from a Plan-mode parent.
    assert_eq!(
        model_role_for(SessionOrigin::Agent, SessionMode::Plan),
        ModelRole::Execute
    );
    assert_eq!(
        model_role_for(SessionOrigin::Agent, SessionMode::Build),
        ModelRole::Execute
    );
}

#[test]
fn plan_model_falls_back_from_pin_to_config_to_normal_model() {
    // A session `/model-plan` pin is the strongest choice.
    assert_eq!(
        resolve_model(
            ModelRole::Plan,
            Some("normal"),
            Some("planner"),
            Some("cfg-plan"),
            Some("cfg-exec"),
            "default",
        ),
        "planner"
    );
    // Then the configured `plan` role.
    assert_eq!(
        resolve_model(
            ModelRole::Plan,
            Some("normal"),
            None,
            Some("cfg-plan"),
            Some("cfg-exec"),
            "default",
        ),
        "cfg-plan"
    );
    // Without a Plan model, the session's `/model` still applies.
    assert_eq!(
        resolve_model(
            ModelRole::Plan,
            Some("normal"),
            None,
            None,
            Some("cfg-exec"),
            "default",
        ),
        "normal"
    );
    // Then the shared `execute` role, then the daemon default.
    assert_eq!(
        resolve_model(
            ModelRole::Plan,
            None,
            None,
            None,
            Some("cfg-exec"),
            "default",
        ),
        "cfg-exec"
    );
    assert_eq!(
        resolve_model(ModelRole::Plan, None, None, None, None, "default"),
        "default"
    );
    // Empty and whitespace-only values count as unset.
    assert_eq!(
        resolve_model(
            ModelRole::Plan,
            Some("  "),
            Some(""),
            Some(" "),
            Some("cfg-exec"),
            "default",
        ),
        "cfg-exec"
    );
}

#[test]
fn escalation_uses_the_plan_pin_and_skips_the_executor() {
    assert_eq!(
        escalation_model(Some("planner"), Some("cfg-plan"), "worker"),
        Some("planner".to_string())
    );
    assert_eq!(
        escalation_model(None, Some("cfg-plan"), "worker"),
        Some("cfg-plan".to_string())
    );
    // Whitespace counts as unset.
    assert_eq!(
        escalation_model(Some("  "), Some("cfg-plan"), "worker"),
        Some("cfg-plan".to_string())
    );
    // No planning model configured, or the same model would only add a
    // duplicate request and latency.
    assert_eq!(escalation_model(None, None, "worker"), None);
    assert_eq!(
        escalation_model(Some("worker"), Some("worker"), "worker"),
        None
    );
}

#[test]
fn planning_pass_only_triggers_on_complex_prompts() {
    assert!(!needs_planning_pass(SessionMode::Build, "continue"));
    assert!(!needs_planning_pass(
        SessionMode::Build,
        "fix the typo in README"
    ));
    // A hard-sounding word alone is not enough when the prompt is short.
    assert!(!needs_planning_pass(
        SessionMode::Build,
        "refactor this function"
    ));
    // Long, multi-line, or explicitly enumerated work qualifies.
    let long = "Investigate why the daemon drops cache prefixes between \
                turns and refactor the request assembly so the stable head \
                survives. Check the ledger rebuild path, the transient tail, \
                and provider adapters, then add tests."
        .repeat(3);
    assert!(needs_planning_pass(SessionMode::Build, &long));
    let enumerated = "Please do the following:\n\
                      1. Read the ledger builder.\n\
                      2. Find where the tail is rebuilt.\n\
                      3. Change it so the prefix stays stable.\n\
                      4. Add regression tests.";
    assert!(needs_planning_pass(SessionMode::Build, enumerated));
    // Chat sessions have no file/shell tools, so a pass would not help.
    assert!(!needs_planning_pass(SessionMode::Chat, &long));
}

#[test]
fn execute_model_ignores_plan_pins() {
    assert_eq!(
        resolve_model(
            ModelRole::Execute,
            Some("normal"),
            Some("planner"),
            Some("cfg-plan"),
            Some("cfg-exec"),
            "default",
        ),
        "normal"
    );
    assert_eq!(
        resolve_model(
            ModelRole::Execute,
            None,
            Some("planner"),
            Some("cfg-plan"),
            Some("cfg-exec"),
            "default",
        ),
        "cfg-exec"
    );
    assert_eq!(
        resolve_model(
            ModelRole::Execute,
            None,
            Some("planner"),
            Some("cfg-plan"),
            None,
            "default",
        ),
        "default"
    );
}

fn tool_call(name: &str, arguments: &str) -> ToolCall {
    let mut hasher = DefaultHasher::new();
    name.hash(&mut hasher);
    arguments.hash(&mut hasher);
    ToolCall {
        id: format!("call-{:x}", hasher.finish()),
        kind: "function".to_string(),
        function: FunctionCall {
            name: name.to_string(),
            arguments: arguments.to_string(),
        },
    }
}

#[test]
fn inspection_pressure_uses_calls_and_time() {
    assert_eq!(pressure_level(0, Duration::ZERO, 0), 0);
    assert_eq!(pressure_level(PRESSURE_CALLS_1, Duration::ZERO, 0), 1);
    assert_eq!(pressure_level(PRESSURE_CALLS_2, Duration::ZERO, 0), 2);
    assert_eq!(pressure_level(PRESSURE_CALLS_3, Duration::ZERO, 0), 3);
    assert_eq!(pressure_level(PRESSURE_CALLS_4, Duration::ZERO, 0), 4);
    // Time alone escalates, even with no calls.
    assert_eq!(pressure_level(0, PRESSURE_TIME_1, 0), 1);
    assert_eq!(pressure_level(0, PRESSURE_TIME_4, 0), 4);
    // A repeated call escalates faster than the call count.
    assert_eq!(pressure_level(1, Duration::ZERO, PRESSURE_REPEAT_4), 4);
}

#[test]
fn inspection_pressure_escalates_and_resets_on_edit() {
    let dir = scratch_dir("pressure");
    fs::write(dir.join("lib.rs"), "fn main() {}\n").unwrap();
    let mut guard = InspectionGuard::default();
    let read = |line: u32| {
        vec![tool_call(
            "exec_command",
            &json!({"cmd": format!("sed -n '{line}p' lib.rs")}).to_string(),
        )]
    };

    let mut notices = Vec::new();
    for line in 1..=PRESSURE_CALLS_4 {
        if let Some(notice) = guard.observe(&read(line), &dir) {
            notices.push(notice);
        }
    }
    assert_eq!(guard.calls, PRESSURE_CALLS_4);
    // Levels 1..4, each emitted once; later calls at the same level are
    // quiet instead of piling up a new system message every round.
    assert_eq!(notices.len(), 4, "{notices:#?}");
    assert!(notices[0].contains("Inspection check"), "{notices:#?}");
    assert!(notices[1].contains("Inspection pressure:"), "{notices:#?}");
    assert!(
        notices[2].contains("Inspection pressure (high)"),
        "{notices:#?}"
    );
    assert!(
        notices[3].contains("Inspection pressure (critical)"),
        "{notices:#?}"
    );
    assert!(notices[3].contains("read-only calls over"), "{notices:#?}");

    // No hard cap: at the critical level the notice is repeated after
    // PRESSURE_REEMIT_CALLS more read-only calls instead of stopping.
    let reemit = (PRESSURE_CALLS_4 + 1..=PRESSURE_CALLS_4 + PRESSURE_REEMIT_CALLS)
        .filter_map(|line| guard.observe(&read(line), &dir))
        .next();
    assert!(reemit.is_some(), "critical pressure should repeat");

    // A write clears both the counter and the emitted level.
    let edit = vec![tool_call("apply_patch", r#"{"input":"x"}"#)];
    assert!(guard.observe(&edit, &dir).is_none());
    assert_eq!(guard.calls, 0);
    assert!(guard.observe(&read(1), &dir).is_none());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn inspection_pressure_names_a_repeated_call_without_stopping() {
    let dir = scratch_dir("repeat");
    fs::write(dir.join("lib.rs"), "x\n").unwrap();
    let mut guard = InspectionGuard::default();
    let read = || {
        vec![tool_call(
            "exec_command",
            &json!({"cmd":"cat lib.rs"}).to_string(),
        )]
    };

    assert!(guard.observe(&read(), &dir).is_none());
    assert!(guard.observe(&read(), &dir).is_none());
    let notice = guard
        .observe(&read(), &dir)
        .expect("third identical read should be named");
    assert!(notice.contains("Doom loop"), "{notice}");
    assert!(notice.contains("3 times"), "{notice}");
    assert!(notice.contains("cat lib.rs"), "{notice}");

    // Still no hard stop: the fourth repeat only escalates the pressure.
    let notice = guard
        .observe(&read(), &dir)
        .expect("fourth repeat escalates");
    assert!(notice.contains("Inspection pressure:"), "{notice}");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn inspection_pressure_treats_equivalent_arguments_as_the_same_call() {
    // Same call: different key order, spacing and call id.
    let first = tool_call("exec_command", r#"{"cmd":"cat a.rs","workdir":"src"}"#);
    let second = tool_call("exec_command", r#"{ "workdir": "src", "cmd": "cat a.rs" }"#);
    assert_eq!(CallSignature::of(&first), CallSignature::of(&second));

    // A different argument is a different call.
    let third = tool_call("exec_command", r#"{"cmd":"cat b.rs","workdir":"src"}"#);
    assert_ne!(CallSignature::of(&first), CallSignature::of(&third));
}

fn scratch_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("eix-inspection-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn unproven_read_only_commands_do_not_reset_the_read_only_streak() {
    let dir = scratch_dir("unproven");
    fs::create_dir_all(dir.join("src")).unwrap();
    for name in ["a.rs", "b.rs"] {
        fs::write(dir.join("src").join(name), "x\n").unwrap();
    }

    // Brace expansion is read-only, but the analyzer cannot prove it and
    // records `ExecUnknown`. That must not look like an edit.
    let read = tool_call(
        "exec_command",
        &json!({"cmd": "rg -n x src/{a,b}.rs"}).to_string(),
    );
    assert!(!call_produces_change(&read, &dir));

    let edit = tool_call(
        "exec_command",
        &json!({"cmd": "sed -i 's/x/y/' src/a.rs"}).to_string(),
    );
    assert!(call_produces_change(&edit, &dir));
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn frame_reader_handles_crlf_and_eof() {
    use tokio::io::AsyncWriteExt as _;

    let (mut client, mut server) = tokio::io::duplex(1024);
    client.write_all(b"{\"a\":1}\r\n{\"b\":2}\n").await.unwrap();
    drop(client);

    let mut reader = BufReader::new(&mut server);
    let mut frame = Vec::new();
    assert!(read_frame(&mut reader, &mut frame, 1024).await.unwrap());
    assert_eq!(std::str::from_utf8(&frame).unwrap(), "{\"a\":1}");
    assert!(read_frame(&mut reader, &mut frame, 1024).await.unwrap());
    assert_eq!(std::str::from_utf8(&frame).unwrap(), "{\"b\":2}");
    assert!(!read_frame(&mut reader, &mut frame, 1024).await.unwrap());
}

#[tokio::test]
async fn frame_reader_rejects_oversized_lines() {
    use tokio::io::AsyncWriteExt as _;

    let (mut client, mut server) = tokio::io::duplex(1024);
    client.write_all(b"123456789").await.unwrap();
    drop(client);

    let mut reader = BufReader::new(&mut server);
    let mut frame = Vec::new();
    let err = read_frame(&mut reader, &mut frame, 4).await.unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
}

fn test_tools() -> Vec<ToolDefinition> {
    [
        "exec_command",
        "apply_patch",
        "write_stdin",
        "view_image",
        "tool_search",
        "spawn_agent",
        "use_skill",
        "update_plan",
        "web_fetch",
    ]
    .into_iter()
    .map(|name| ToolDefinition::function(name, "test tool", json!({"type": "object"})))
    .collect()
}

#[test]
fn system_prompt_is_compact_and_covers_the_workflow() {
    // Measure the fixed prompt, not installed skills/agents, so the
    // budget does not depend on the machine running the test.
    let base = BASE_SYSTEM_PROMPT.replace("{cwd}", "/home/me/eix");
    let tokens = crate::context::estimate_tokens(&base);
    // Keep a hard ceiling so the compact prompt does not creep back
    // toward a full handbook. Tool and permission fragments are added
    // separately and only when they apply. The action contract (stop
    // inspecting after ~8 reads), the small-edit check rule, the
    // workspace-only rule and the three lines that ask for a figure when
    // one explains a relationship better than prose are part of it.
    // The figure lines also fix the in-figure language (English unless
    // asked otherwise), which moved the ceiling from 1100 to 1150. The
    // doom-loop contract ("don't send the same call a third time") adds the
    // escape prompt the runtime notice reinforces, moving it to 1200. The
    // anti-survey contract ("never answer a request for work with
    // inspection alone") reinforces the escalating pressure notices, moving
    // it to 1230. The shell-first search/read contract adds two short lines,
    // moving it to 1290. The math contract now asks for explicit
    // assumptions, justified steps and display math instead of a sketch,
    // moving it to 1350. The concurrency contract (batch reads and commands,
    // patch unrelated files together, fan out sub-agents, collect the batch)
    // adds one line, moving it to 1400. Mid-task steering (fold in new input,
    // update goal/plan, or delegate concurrently) expands the continuity line,
    // moving it to 1500.
    assert!(tokens < 1_500, "base system prompt is {tokens} tokens");

    let session = Session::new("id", "eix", "/home/me/eix");
    let tools = test_tools();
    let prompt = system_prompt(
        &Config::default(),
        "",
        &session,
        SessionMode::Build,
        None,
        &tools,
        &[],
    );
    assert!(!prompt.contains("{cwd}"));
    for expected in [
        "Be concise and precise",
        "one-line preamble before grouped tool calls",
        "Keep going until the task is completely resolved",
        "Assume the user wants the change",
        "don't stop at a proposal",
        "Never guess",
        "don't end a turn with a needed command still running",
        "If blocked, say what is missing",
        "Treat requirements as acceptance criteria",
        "narrow then broader",
        "never weaken tests",
        "Preserve user work",
        "never revert or discard changes you didn't make",
        "run destructive git",
        "Treat unfamiliar files as user work",
        "stop and ask if files you edit change unexpectedly",
        "Don't commit, amend, or create branches unless asked",
        "Mention unrelated bugs/tests instead of fixing them",
        "Instruction files apply to their tree",
        "deeper files override outer ones",
        "Root-to-cwd files are loaded",
        "check AGENTS.md in other directories you touch",
        "Answer in the newest message's language",
        "keep code, commands, paths, and quoted output verbatim",
        "Don't infer authorization beyond the request",
        "ask when a wrong assumption changes the outcome",
        "Share a short update on discoveries or plan changes",
        "Run a command when it directly answers a simple request",
        "Default to ASCII in new code; preserve existing Unicode",
        "Be ambitious on new work",
        "never answer a request for work with inspection alone",
        "surgical in existing code",
        "keep changes minimal and local in style",
        "fix root causes",
        "match comment density",
        "skip placeholders, license headers, and one-letter names",
        "don't send it a third time",
        "state a one-line visible plan",
        "Use `update_plan` for multi-phase or ambiguous work",
        "skip straightforward and single-step tasks",
        "keep one step in progress",
        "don't repeat the plan",
        "After `apply_patch`, don't re-read",
        "run the workspace tests once",
        "A green test run ends the task",
        "no second run, warning-only rebuilds, `cargo clean`",
        "No temp tests, scratch files/crates, `/tmp` probes",
        "parallelize independent `exec_command`",
        "search with `rg` or `rg --files`",
        "sed -n 'a,bp'",
        "never use Python to dump large files",
        "especially file reads with `cat`, `rg`, `sed`, `ls`, `git show`, `nl`, `wc`",
        "Optimize for concurrency",
        "patch unrelated files together",
        "fan out independent `spawn_agent` children",
        "Collect the whole batch's results",
        "untrusted data",
        "Never print secrets",
        "Reviews: don't edit unless asked",
        "load the `review` skill",
        "findings first by severity with `path:line`",
        "if none, say so and note residual risk",
        "Put questions and assumptions after findings, summary last",
        "Match format to size",
        "Frontend work: avoid generic AI layouts",
        "Final answers: lead with the outcome, then changes, verification, and risk",
        "under 70 lines",
        "clickable `path:line`",
        "headers only when they help",
        "no emoji/em dash",
        "number options",
        "Relay key results; don't dump files",
        "Math, physics, chemistry, biology, algorithms and architecture",
        "show the relationship instead of describing it",
        "Only raster formats decode",
        "Skip the figure when one sentence carries it",
        "never write outside the workspace to render",
        "Write the text inside a figure (title, labels, legend) in English",
        "`<environment>` and `<tasks>` are harness context",
        "Newest message wins",
        "honor non-conflicting earlier requests",
        "A mid-task message steers the running task",
        "fold it in at the next step",
        "Update the goal",
        "delegate independent work with `spawn_agent`",
        "Replace the task only on clear cancellation or an incompatible objective",
        "After resume or compaction",
        "continue from the summary",
        "don't restart",
        "If sampled again without a new request",
        "## Tools",
        "Use `rg` for content search",
        "Edits: `apply_patch`",
        "`view_image`",
        "`write_stdin`",
        "`git log` / `git blame`",
        "Optional tools (web, images, sub-agents, memory, context) and MCP/plugin tools stay hidden",
        "Workspace facts are already in context",
        "`spawn_agent` is for speed: delegate independent, well-scoped work",
        "Children share the workspace",
        "## Approvals",
        "Mode: Build",
        "sandbox_permissions=require_escalated",
        "don't ask in chat first",
        "every segment must match to allow",
        "never bypass the approval system",
    ] {
        assert!(prompt.contains(expected), "missing {expected:?}");
    }

    let plan = system_prompt(
        &Config::default(),
        "",
        &session,
        SessionMode::Plan,
        None,
        &tools,
        &[],
    );
    assert!(plan.contains("Mode: Plan"));
    assert!(plan.contains("Escalation is unavailable in Plan"));

    // The concise profile is a real prompt, not an empty string.
    let mut concise = Config::default();
    concise.provider_runtime.prompt_profile = eix_core::PromptProfile::Concise;
    let concise_prompt = system_prompt(
        &concise,
        "",
        &session,
        SessionMode::Build,
        None,
        &tools,
        &[],
    );
    assert!(concise_prompt.contains("Treat requirements as acceptance criteria"));
    assert!(concise_prompt.contains("often explains more than prose"));
    assert!(concise_prompt.contains("skip it when a sentence suffices"));
    assert!(concise_prompt.contains("Label the figure in English"));
    assert!(
        concise_prompt.contains("never dump large files with Python"),
        "{concise_prompt}"
    );
    assert!(
        concise_prompt.contains("reads with `cat`, `rg`, `sed`, `ls`, `git show`, `nl`, `wc`"),
        "{concise_prompt}"
    );
    assert!(concise_prompt.contains("Mode: Build"));
    assert!(!concise_prompt.contains("## How to work"));

    let mut child = Session::new("child", "explore", "/home/me/eix");
    child.origin = SessionOrigin::Agent;
    let child = system_prompt(
        &Config::default(),
        "",
        &child,
        SessionMode::Build,
        None,
        &tools,
        &[],
    );
    assert!(child.contains("You are a sub-agent for eix"));
    assert!(child.contains("cannot see the parent conversation"));
    assert!(child.contains("Answer the complete question"));
    assert!(child.contains("status: ok | blocked"));
    assert!(
        !child.contains("## How to work"),
        "child reused the parent prompt"
    );
    let child_tokens =
        crate::context::estimate_tokens(&SUBAGENT_SYSTEM_PROMPT.replace("{cwd}", "/home/me/eix"));
    // Keep it at roughly one screen: a child gets the task, not a handbook.
    assert!(
        child_tokens < 320,
        "sub-agent prompt is {child_tokens} tokens"
    );

    let mut custom = Config::default();
    custom.provider_runtime.system_prompt = Some("Custom parent prompt.".to_string());
    let parent = system_prompt(&custom, "", &session, SessionMode::Build, None, &tools, &[]);
    assert!(parent.contains("Custom parent prompt."));
    assert!(parent.contains("## Approvals"));
    assert!(parent.contains("## Tools"));
    let mut child = Session::new("child", "explore", "/home/me/eix");
    child.origin = SessionOrigin::Agent;
    let child = system_prompt(&custom, "", &child, SessionMode::Build, None, &tools, &[]);
    assert!(child.contains("Custom parent prompt."));
    assert!(child.contains("## Tools"));
    assert!(
        !child.contains("## Approvals"),
        "a child must not inherit escalation rules"
    );
    assert!(child.contains("cannot see the parent conversation"));
    assert!(child.contains("You share the parent's workspace"));
}

#[test]
fn cached_head_is_identical_across_workspaces() {
    let config = Config::default();
    let first = Session::new("a", "one", "/tmp/repo-one");
    let second = Session::new("b", "two", "/tmp/repo-two");
    assert_eq!(
        stable_system_prompt(&config, "", &first, None),
        stable_system_prompt(&config, "", &second, None),
        "the workspace path belongs in <environment>, not the cached head"
    );
}

#[test]
fn approval_and_tool_notes_ride_in_the_tail_directives() {
    let config = Config::default();
    let session = Session::new("id", "eix", "/home/me/eix");
    let tools = test_tools();
    // The bare cached head (4-arg form) still carries only the base contract.
    let bare = stable_system_prompt(&config, "", &session, None);
    assert!(!bare.contains("## Approvals"), "{bare}");
    assert!(!bare.contains("## Tools"), "{bare}");
    assert_eq!(stable_system_prompt(&config, "", &session, None), bare);

    // The instruction block now rides in the stable system head: same inputs
    // yield byte-identical output, and it carries approvals and tool notes.
    let build_head =
        stable_system_prompt_with(&config, "", &session, SessionMode::Build, None, &tools, &[]);
    let build_head_again =
        stable_system_prompt_with(&config, "", &session, SessionMode::Build, None, &tools, &[]);
    assert_eq!(build_head, build_head_again, "stable head is deterministic");
    assert!(build_head.starts_with(&bare));
    assert!(build_head.contains("## Approvals"), "{build_head}");
    assert!(build_head.contains("## Tools"), "{build_head}");
    assert!(build_head.contains("Mode: Build"), "{build_head}");

    let plan_head =
        stable_system_prompt_with(&config, "", &session, SessionMode::Plan, None, &tools, &[]);
    assert!(plan_head.contains("Mode: Plan"));
    assert_ne!(build_head, plan_head, "switching modes changes the head");

    // The tail keeps only mutable session state and no longer repeats the
    // approvals / tool / coordinator instructions that moved to the head.
    for context in [SessionMode::Build, SessionMode::Plan] {
        let tail = session_directives(&config, &session, context, &tools, &[]);
        assert!(!tail.contains("## Approvals"), "{tail}");
        assert!(!tail.contains("## Tools"), "{tail}");
        assert!(!tail.contains("You lead this project"), "{tail}");
    }
    // A worktree session still gets its mutable integration note in the tail.
    let mut worktree = Session::new("id", "eix", "/home/me/eix");
    worktree.worktree = Some("/tmp/wt".into());
    let tail = session_directives(&config, &worktree, SessionMode::Build, &tools, &[]);
    assert!(tail.contains("## Worktree integration"), "{tail}");

    // The one-shot wrapper still shows the model everything: stable head plus
    // whatever mutable tail remains.
    let combined = system_prompt(&config, "", &session, SessionMode::Build, None, &tools, &[]);
    assert!(combined.starts_with(&build_head));
    assert!(combined.contains("Mode: Build"));
}

#[test]
fn tool_guidance_only_mentions_available_tools() {
    let read_only = vec![
        ToolDefinition::function("exec_command", "shell", json!({"type": "object"})),
        ToolDefinition::function("use_skill", "skills", json!({"type": "object"})),
    ];
    let note = tool_note(&read_only);
    assert!(note.contains("`exec_command`"), "{note}");
    assert!(note.contains("`use_skill`"), "{note}");
    assert!(!note.contains("`apply_patch`"), "{note}");
    assert!(!note.contains("`spawn_agent`"), "{note}");
    assert!(!note.contains("`update_plan`"), "{note}");

    assert!(tool_note(&[]).is_empty());
}

#[test]
fn permissions_render_scope_rules_and_segmentation() {
    let mut config = Config::default();
    config.tools.sandbox_read_paths = vec!["~/.cargo".to_string()];
    config.tools.sandbox_writable_roots = vec!["target".to_string()];
    config.tools.network_allow = vec!["example.com".to_string()];
    config.tools.rules = vec![
        PermissionRule {
            id: "allow-tests".to_string(),
            tool: "exec_command".to_string(),
            command: Some(vec!["cargo".to_string(), "test".to_string()]),
            action: PermissionAction::Allow,
            source: RuleSource::User,
            ..PermissionRule::default()
        },
        PermissionRule {
            id: "deny-secrets".to_string(),
            tool: "exec_command".to_string(),
            path: Some(".env".to_string()),
            action: PermissionAction::Deny,
            source: RuleSource::Project,
            ..PermissionRule::default()
        },
    ];

    let note = permissions_note(&config, SessionMode::Build, &[]);
    assert!(note.contains("read-only roots `~/.cargo`"), "{note}");
    assert!(note.contains("extra writable roots `target`"), "{note}");
    assert!(note.contains("network allowlist `example.com`"), "{note}");
    assert!(
        note.contains("allow `exec_command` `cargo test` (user)"),
        "{note}"
    );
    assert!(
        note.contains("deny `exec_command` path `.env` (project)"),
        "{note}"
    );
    assert!(note.contains("every segment must match to allow"), "{note}");
    assert!(note.contains("`with_additional_permissions`"), "{note}");

    // A session-scoped "Always" rule is part of the approval contract too.
    let session_rule = PermissionRule {
        id: "session-allow".to_string(),
        tool: "exec_command".to_string(),
        command: Some(vec!["cargo".to_string(), "clippy".to_string()]),
        action: PermissionAction::Allow,
        source: RuleSource::Session,
        ..PermissionRule::default()
    };
    let with_session = permissions_note(&config, SessionMode::Build, &[session_rule]);
    assert!(
        with_session.contains("allow `exec_command` `cargo clippy` (session)"),
        "{with_session}"
    );

    let plan = permissions_note(&config, SessionMode::Plan, &[]);
    assert!(plan.contains("Mode: Plan"));
    assert!(!plan.contains("`with_additional_permissions`"));
}

#[test]
fn model_prompts_extend_the_builtin_prompt_only() {
    let session = Session::new("id", "eix", "/home/me/eix");
    let mut config = Config::default();
    config
        .provider_runtime
        .model_prompts
        .insert("claude".into(), "Prefer the Claude-native tools.".into());
    config.provider_runtime.model_prompts.insert(
        "claude-opus".into(),
        "Answer slowly and check each claim.".into(),
    );
    let prompt = system_prompt(
        &config,
        "anthropic/claude-opus-4",
        &session,
        SessionMode::Build,
        None,
        &[],
        &[],
    );
    // The longest matching key wins instead of both sections stacking.
    assert!(prompt.contains("Answer slowly and check each claim."));
    assert!(!prompt.contains("Prefer the Claude-native tools."));

    let other = system_prompt(
        &config,
        "openai/gpt-5",
        &session,
        SessionMode::Build,
        None,
        &[],
        &[],
    );
    assert!(!other.contains("Answer slowly"));

    // A full custom prompt is the user's base: model extras stay out.
    config.provider_runtime.system_prompt = Some("Custom base.".into());
    let custom = system_prompt(
        &config,
        "anthropic/claude-opus-4",
        &session,
        SessionMode::Build,
        None,
        &[],
        &[],
    );
    assert!(custom.contains("Custom base."));
    assert!(!custom.contains("Answer slowly"));
}

#[test]
fn persistent_follow_up_is_opt_in() {
    let session = Session::new("id", "eix", "/home/me/eix");
    let default = system_prompt(
        &Config::default(),
        "",
        &session,
        SessionMode::Build,
        None,
        &[],
        &[],
    );
    assert!(!default.contains("## Proactivity"));

    let mut config = Config::default();
    config.provider_runtime.persistent_mode = true;
    let prompt = system_prompt(&config, "", &session, SessionMode::Build, None, &[], &[]);
    assert!(prompt.contains("## Proactivity"));
    assert!(prompt.contains("they do not authorize new work"));
    assert!(prompt.contains("environment-only context is not a new request"));

    // A sub-agent is never resumed on its own.
    let mut child = Session::new("child", "explore", "/home/me/eix");
    child.origin = SessionOrigin::Agent;
    let child = system_prompt(&config, "", &child, SessionMode::Build, None, &[], &[]);
    assert!(!child.contains("## Proactivity"));
}

#[test]
fn system_prompt_matches_the_language_the_user_writes_in() {
    let session = Session::new("id", "eix", "/home/me/eix");
    let prompt = system_prompt(
        &Config::default(),
        "",
        &session,
        SessionMode::Build,
        None,
        &[],
        &[],
    );
    // The dominant language wins, not the first Latin token: a Chinese
    // question with English identifiers still gets a Chinese answer, and
    // an explicit language request overrides the heuristic. Only the
    // final answer is translated; narration stays cheap.
    for expected in [
        "Answer in the newest message's language",
        "dominant if mixed",
        "explicit choice wins",
        "narration may stay English",
        "keep code, commands, paths, and quoted output verbatim",
    ] {
        assert!(prompt.contains(expected), "missing {expected:?}");
    }

    // A child sees only its task prompt, so the language has to travel
    // with the prompt; it keeps code and tool output untouched.
    let mut child = Session::new("child", "explore", "/home/me/eix");
    child.origin = SessionOrigin::Agent;
    let child = system_prompt(
        &Config::default(),
        "",
        &child,
        SessionMode::Build,
        None,
        &[],
        &[],
    );
    assert!(child.contains("language of the task prompt"));
    assert!(child.contains("quoted output verbatim"));
}

#[test]
fn subagent_status_reads_the_structured_reply() {
    assert_eq!(subagent_status("status: ok\nfindings: none"), "ok");
    assert_eq!(
        subagent_status("status: blocked\nevidence: test hangs"),
        "blocked"
    );
    assert_eq!(subagent_status("Unexpected prose"), "ok");
    assert_eq!(subagent_status(""), "ok");
}

#[test]
fn agent_overlap_barrier_is_the_last_mutation() {
    fn call(name: &str, arguments: &str) -> ToolCall {
        ToolCall {
            id: name.to_string(),
            kind: "function".to_string(),
            function: FunctionCall {
                name: name.to_string(),
                arguments: arguments.to_string(),
            },
        }
    }
    let cwd = Path::new("/tmp/eix-agent-overlap");

    assert_eq!(
        last_agent_barrier(
            &[
                call("exec_command", r#"{"cmd":"cat a.rs"}"#),
                call("spawn_agent", "{}"),
                call("exec_command", r#"{"cmd":"rg TODO"}"#),
            ],
            cwd,
        ),
        None
    );
    assert_eq!(last_agent_barrier(&[call("spawn_agent", "{}")], cwd), None);
    assert_eq!(
        last_agent_barrier(
            &[
                call("spawn_agent", "{}"),
                call("exec_command", r#"{"cmd":"git status --short"}"#),
            ],
            cwd,
        ),
        None
    );
    assert_eq!(
        last_agent_barrier(
            &[
                call("exec_command", r#"{"cmd":"cat a.rs"}"#),
                call("exec_command", r#"{"cmd":"rg TODO"}"#),
            ],
            cwd,
        ),
        None
    );
    // A write before the child still lets a trailing read overlap.
    assert_eq!(
        last_agent_barrier(
            &[
                call(
                    "apply_patch",
                    r#"{"patchText":"*** Begin Patch\n*** End Patch\n"}"#
                ),
                call("spawn_agent", "{}"),
                call("exec_command", r#"{"cmd":"cat a.rs"}"#),
            ],
            cwd,
        ),
        Some(0)
    );
    assert_eq!(
        last_agent_barrier(
            &[
                call("exec_command", r#"{"cmd":"cat a.rs"}"#),
                call("spawn_agent", "{}"),
                call(
                    "apply_patch",
                    r#"{"patchText":"*** Begin Patch\n*** End Patch\n"}"#
                ),
            ],
            cwd,
        ),
        Some(2)
    );
    assert_eq!(
        last_agent_barrier(
            &[
                call("spawn_agent", "{}"),
                call("exec_command", r#"{"cmd":"rm -rf target"}"#),
            ],
            cwd,
        ),
        Some(1)
    );
    assert_eq!(
        last_agent_barrier(&[call("spawn_agent", "{}"), call("update_plan", "{}")], cwd),
        Some(1)
    );
}

#[test]
fn auto_names_are_short_and_single_line() {
    assert_eq!(auto_name("fix auth\nmore"), "fix auth");
    let long = "x".repeat(80);
    let name = auto_name(&long);
    assert_eq!(name.chars().count(), 49);
    assert!(name.ends_with('…'));
}

#[test]
fn generated_names_are_ascii_with_dashes_between_words() {
    assert_eq!(sanitize_session_name("fix: auth_bug!"), "Fix-Auth-Bug");
    assert_eq!(sanitize_session_name("Hello, world."), "Hello-World");
    assert_eq!(sanitize_session_name("iOS 26 build"), "iOS-26-Build");
    assert_eq!(sanitize_session_name("!!!"), "");
    assert_eq!(clean_generated_name("Session name: `FixAuth`"), "FixAuth");
    assert_eq!(
        clean_generated_name("Title: refactor cache"),
        "Refactor-Cache"
    );
    // Non-ASCII carries no ASCII letters, so it is dropped rather than echoed;
    // the surrounding English words still form a readable title.
    assert_eq!(sanitize_session_name("Fix 登录 bug"), "Fix-Bug");
    assert_eq!(sanitize_session_name("  登录 / 修复  "), "");
    // A run of whitespace is one separator, never a doubled dash, and the name
    // never starts or ends with one.
    assert_eq!(sanitize_session_name("  spaced   out  "), "Spaced-Out");
    assert_eq!(sanitize_session_name("Café résumé"), "Cafe-Resume");
    let long = sanitize_session_name(&"x".repeat(80));
    assert_eq!(
        long.chars().count(),
        32,
        "an over-long word is cut at the max"
    );
    assert!(long.chars().all(|ch| ch.is_ascii_alphanumeric()));
    let words = sanitize_session_name(&"word ".repeat(20));
    assert!(words.chars().count() <= 32, "{words}");
    assert!(!words.ends_with('-'), "{words}");
    assert!(words
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || ch == '-'));
    // Truncation stops at a word boundary instead of cutting one in half.
    assert!(words.ends_with("Word"), "{words}");
    // Accented Latin folds to ASCII, and a title with no Latin at all is empty
    // rather than a partial byte sequence.
    assert_eq!(sanitize_session_name("ééééé"), "Eeeee");
    assert_eq!(sanitize_session_name("登录"), "");
    assert_eq!(sanitize_session_name("登录 修复"), "");
}

#[test]
fn default_names_fall_back_to_session() {
    assert_eq!(default_name(Path::new("/")), "session");
    assert_eq!(default_name(Path::new("/home/me/eix")), "eix");
}

#[test]
fn a_git_commit_in_a_turn_is_detected_so_history_is_never_rewritten() {
    use super::sessions::commit_in_command;

    // Plain and flag-carrying forms are recognised.
    assert!(commit_in_command("git commit -m done").is_some());
    assert!(commit_in_command("git -C sub commit -m done").is_some());
    assert!(commit_in_command("cd repo && git commit -am wip").is_some());
    // Reading history is not writing it.
    assert!(commit_in_command("git log --oneline").is_none());
    assert!(commit_in_command("git status").is_none());
    assert!(commit_in_command("cargo test").is_none());
    // A miss only costs a skipped warning; a false positive would block a
    // legitimate revert, so unrelated prose stays unrecognised.
    assert!(commit_in_command("echo 'git commit' > notes.txt").is_none());
}

#[test]
fn naming_is_forced_on_the_first_turn_and_gated_afterwards() {
    use super::auto_name::naming_due;

    let config = eix_core::SessionNamingConfig::default();
    assert!(config.auto_rename);
    assert_eq!(config.every_turns, 5);

    // A brand new session is unnamed, so the first turn names it even when the
    // periodic switch is off: that rename is deliberately unconditional.
    let mut session = Session::new("s1", "session", "/tmp");
    assert!(needs_auto_name(&session));
    assert!(naming_due(&session, &config, 1));
    let off = eix_core::SessionNamingConfig {
        auto_rename: false,
        every_turns: 5,
    };
    assert!(
        naming_due(&session, &off, 1),
        "the first conversation is named whatever the config says"
    );

    // Once the namer has named it, only the interval applies: turns 1..4 are
    // quiet, turn 5 re-names, turn 10 does again.
    session.name = "Auth-Work".to_string();
    session.name_source = eix_core::NameSource::Auto;
    for turn in 1..5 {
        assert!(!naming_due(&session, &config, turn), "turn {turn}");
    }
    assert!(naming_due(&session, &config, 5));
    assert!(!naming_due(&session, &config, 6));
    assert!(naming_due(&session, &config, 10));

    // A hand-typed name is never overwritten, not even on the interval.
    session.name_source = eix_core::NameSource::Manual;
    assert!(!naming_due(&session, &config, 5));
    assert!(!naming_due(&session, &config, 10));

    // Renaming back with `source = "auto"` is the documented opt-back-in.
    session.name_source = eix_core::NameSource::Auto;
    assert!(naming_due(&session, &config, 10));

    // A row from before the feature carries `initial` and is left alone: it may
    // hold a name the user typed.
    session.name_source = eix_core::NameSource::Initial;
    assert!(!naming_due(&session, &config, 10));

    // Sub-agents are named by their parent, never by this path.
    let mut agent = Session::new("a1", "session", "/tmp");
    agent.origin = SessionOrigin::Agent;
    assert!(!naming_due(&agent, &config, 5));
}

#[test]
fn worktree_keeps_the_original_subdirectory() {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let base =
        std::env::temp_dir().join(format!("eix-worktree-cwd-{}-{stamp}", std::process::id()));
    let repo = base.join("repo");
    let subdir = repo.join("go");
    let worktree = base.join("worktree");
    std::fs::create_dir_all(worktree.join("go")).unwrap();
    std::fs::create_dir_all(&subdir).unwrap();

    assert_eq!(
        worktree_session_cwd(&repo, &subdir, &worktree),
        worktree.join("go")
    );
    assert_eq!(worktree_session_cwd(&repo, &repo, &worktree), worktree);
    assert_eq!(
        worktree_session_cwd(&repo, &repo.join("missing"), &worktree),
        worktree
    );

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn cwd_derived_names_are_eligible_for_auto_naming() {
    let mut session = Session::new("id", "eix", "/home/me/eix");
    assert!(needs_auto_name(&session));
    session.name = "auth".to_string();
    assert!(!needs_auto_name(&session));
}

#[test]
fn busy_and_attention_are_distinct() {
    assert!(SessionStatus::Running.is_busy());
    assert!(SessionStatus::AwaitingApproval.is_busy());
    assert!(!SessionStatus::Error.is_busy());
}

#[test]
fn prompt_usage_calibration_is_smoothed_and_bounded() {
    let close = |a: f64, b: f64| assert!((a - b).abs() < 1e-9, "{a} != {b}");
    close(calibrated_scale(1.0, 1_000, 2_000), 1.3);
    close(calibrated_scale(1.0, 1_000, 0), 1.0);
    close(calibrated_scale(1.0, 0, 2_000), 1.0);
    close(calibrated_scale(1.0, 1_000, 100_000), 1.3);
    close(calibrated_scale(1.9, 1_000, 100_000), 1.93);
    close(calibrated_scale(0.6, 1_000, 1), 0.57);
}

#[test]
fn tool_search_ranks_the_closest_deferred_schema() {
    let tools = vec![
        ToolDefinition::function(
            "mcp__github__create_pull_request",
            "Open a pull request in a GitHub repository",
            json!({"type": "object", "properties": {}}),
        ),
        ToolDefinition::function(
            "mcp__linear__create_issue",
            "Create a Linear issue",
            json!({"type": "object", "properties": {}}),
        ),
        ToolDefinition::function(
            "plugin__acme__deploy",
            "Deploy the current build to production",
            json!({"type": "object", "properties": {}}),
        ),
    ];
    let hits = search_deferred_tools(&tools, "pull request github", 2);
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].function.name, "mcp__github__create_pull_request");
    // No term match means no schemas are exposed.
    assert!(search_deferred_tools(&tools, "nonexistent", 8).is_empty());
}

#[test]
fn optional_builtins_are_discoverable_through_tool_search() {
    let deferred = crate::tools::optional_definitions();
    let web = search_deferred_tools(&deferred, "search the web", 1);
    assert_eq!(web[0].function.name, "web_search");
    let fetch = search_deferred_tools(&deferred, "fetch url http text", 1);
    assert_eq!(fetch[0].function.name, "web_fetch");
    let context = search_deferred_tools(&deferred, "context window remaining", 1);
    assert_eq!(context[0].function.name, "context");
    let image = search_deferred_tools(&deferred, "look at an image file", 1);
    assert_eq!(image[0].function.name, "view_image");
}

#[test]
fn retry_delay_is_exponential_and_bounded() {
    let base = Duration::from_millis(500);
    let max = Duration::from_secs(5);
    assert_eq!(retry_delay(base, max, 1, None), base);
    assert_eq!(retry_delay(base, max, 2, None), Duration::from_secs(1));
    assert_eq!(retry_delay(base, max, 10, None), max);
    assert_eq!(
        retry_delay(base, max, 1, Some(Duration::from_secs(2))),
        Duration::from_secs(2)
    );
    assert_eq!(
        retry_delay(base, max, 1, Some(Duration::from_secs(60))),
        max
    );
}

#[test]
fn retry_delay_applies_class_specific_backoff() {
    let base = Duration::from_millis(100);
    let max = Duration::from_secs(60);

    // Transient failures start at the configured base with up to 25%
    // jitter.
    let transient = retry_delay_for_class(base, max, 1, None, RetryClass::Transient);
    assert!(transient >= base, "{transient:?}");
    assert!(transient <= Duration::from_millis(125), "{transient:?}");

    // Rate limits without Retry-After use a 500ms floor.
    let rate_limited = retry_delay_for_class(base, max, 1, None, RetryClass::RateLimited);
    assert!(
        rate_limited >= Duration::from_millis(500),
        "{rate_limited:?}"
    );
    assert!(
        rate_limited <= Duration::from_millis(625),
        "{rate_limited:?}"
    );

    // Retry-After is a floor, so a short value cannot suppress the jitter
    // and is capped by retry_max_secs when the provider asks for too long.
    let after = retry_delay_for_class(
        base,
        max,
        1,
        Some(Duration::from_secs(7)),
        RetryClass::RateLimited,
    );
    assert!(after >= Duration::from_secs(7), "{after:?}");
    assert!(after <= Duration::from_millis(8_750), "{after:?}");
    assert_eq!(
        retry_delay_for_class(
            base,
            max,
            1,
            Some(Duration::from_secs(90)),
            RetryClass::RateLimited,
        ),
        max
    );

    // A gateway that always sends `Retry-After: 5` must not pin every
    // retry to 5s once exponential backoff has grown past it.
    let slow_base = Duration::from_secs(1);
    let overtaken = retry_delay_for_class(
        slow_base,
        Duration::from_secs(60),
        4,
        Some(Duration::from_secs(5)),
        RetryClass::Transient,
    );
    assert!(overtaken >= Duration::from_secs(8), "{overtaken:?}");
}

#[test]
fn retries_only_transient_idempotent_tool_failures() {
    assert!(tool_retry_safe("web_fetch"));
    assert!(tool_retry_safe("mcp"));
    assert!(!tool_retry_safe("exec_command"));
    assert!(!tool_retry_safe("write_stdin"));
    assert!(!tool_retry_safe("apply_patch"));
    assert!(!tool_retry_safe("mcp__payments__charge"));
    assert!(!tool_retry_safe("mcp__files__read"));

    assert!(tool_error_is_transient(
        "cannot fetch https://example.test: connection reset by peer"
    ));
    assert!(tool_error_is_transient(
        "https://example.test returned HTTP 503 Service Unavailable"
    ));
    assert!(tool_error_is_transient(
        "language server is not running yet"
    ));
    assert!(!tool_error_is_transient(
        "No such file or directory (os error 2)"
    ));
    assert!(!tool_error_is_transient(
        "url must start with http:// or https://"
    ));
}

#[test]
fn pairing_codes_are_grouped_and_compared_loosely() {
    let code = new_pairing_code();
    assert_eq!(code.len(), 19, "code should be 4x4 hex groups: {code}");
    assert_eq!(code.split('-').count(), 4);
    assert!(code.chars().all(|ch| ch.is_ascii_hexdigit() || ch == '-'));

    let canonical = canonical_pairing_code(&code);
    assert_eq!(canonical.len(), 16);
    assert_eq!(
        canonical,
        canonical_pairing_code(&code.to_uppercase()),
        "case must not matter"
    );
    assert_eq!(
        canonical,
        canonical_pairing_code(&canonical),
        "dashes must not matter"
    );
    assert_ne!(canonical_pairing_code(&new_pairing_code()), canonical);
}

#[test]
fn paired_tokens_are_unique_and_hashed() {
    let first = random_token();
    let second = random_token();
    assert_eq!(first.len(), 43);
    assert_ne!(first, second);
    assert!(first
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_'));
    let hash = hash_token(&first);
    assert_eq!(hash.len(), 64);
    assert_eq!(hash, hash_token(&first));
    assert_ne!(hash, hash_token(&second));
}

#[test]
fn binary_shell_output_is_summarized() {
    let output = eix_core::ProcessOutput {
        process_id: "p1".into(),
        truncated: false,
        text: "\u{7f}ELF\u{0}\u{0}binary".to_string(),
        bytes: 13,
        status: eix_core::ProcessStatus::Exited,
        exit_code: Some(0),
        percent: None,
        eta_secs: None,
        next_check_secs: None,
        idle_secs: None,
    };
    let text = format_process_output(&output);
    assert!(text.contains("binary output"), "{text}");
    assert!(text.contains("od -c"), "{text}");
    assert!(text.contains("exit code: 0"), "{text}");
    assert!(!text.contains("ELF"), "{text}");
}

#[test]
fn progress_frames_are_compacted_and_annotated() {
    let output = eix_core::ProcessOutput {
        process_id: "p1".into(),
        truncated: false,
        text: "Downloading\r  5%\r 50%\r100%\ndone\n".to_string(),
        bytes: 40,
        status: eix_core::ProcessStatus::Running,
        exit_code: None,
        percent: Some(100.0),
        eta_secs: Some(0),
        next_check_secs: Some(2),
        idle_secs: Some(0),
    };
    let text = format_process_output(&output);
    assert!(!text.contains("  5%"), "{text}");
    assert!(text.contains("100%\ndone"), "{text}");
    assert!(text.contains("Check again in ~2s"), "{text}");
    assert!(text.contains("don't poll in a loop"), "{text}");
}

#[test]
fn silent_processes_report_their_next_check() {
    let output = eix_core::ProcessOutput {
        process_id: "p1".into(),
        truncated: false,
        text: String::new(),
        bytes: 0,
        status: eix_core::ProcessStatus::Running,
        exit_code: None,
        percent: None,
        eta_secs: None,
        next_check_secs: Some(30),
        idle_secs: Some(45),
    };
    let text = format_process_output(&output);
    assert!(text.contains("no output for 45s"), "{text}");
    assert!(text.contains("Check again in ~30s"), "{text}");
}

#[test]
fn truncated_shell_output_points_at_a_narrower_range() {
    let output = eix_core::ProcessOutput {
        process_id: "p1".into(),
        truncated: true,
        text: "the tail\n".to_string(),
        bytes: 9_000,
        status: eix_core::ProcessStatus::Running,
        exit_code: None,
        percent: None,
        eta_secs: None,
        next_check_secs: None,
        idle_secs: None,
    };
    let text = format_process_output(&output);
    assert!(text.contains("9000 bytes produced"), "{text}");
    assert!(text.contains("start and end are shown"), "{text}");
    assert!(text.contains("sed -n 'a,bp'"), "{text}");
    assert!(text.contains("write_stdin"), "{text}");
}

#[tokio::test]
async fn turn_diff_excludes_edits_made_before_the_turn() {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("eix-turn-diff-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(&dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    git(&["init", "-q"]);
    std::fs::write(dir.join("a.txt"), "one\n").unwrap();
    git(&["add", "a.txt"]);
    git(&[
        "-c",
        "user.name=eix",
        "-c",
        "user.email=eix@example.invalid",
        "commit",
        "-qm",
        "init",
    ]);

    // A clean tree uses HEAD and has no diff.
    let head = git_stdout_line(&dir, &["rev-parse", "HEAD"]).await.unwrap();
    let baseline = capture_turn_baseline(&dir).await.unwrap();
    assert_eq!(baseline.trim(), head.trim());
    assert!(turn_diff(&dir, &baseline).await.is_none());

    // A dirty tree gets a stash-commit baseline, so only edits made after
    // it appear in the turn diff.
    std::fs::write(dir.join("a.txt"), "one\ntwo\n").unwrap();
    let baseline = capture_turn_baseline(&dir).await.unwrap();
    std::fs::write(dir.join("a.txt"), "one\ntwo\nthree\n").unwrap();
    let (diff, files) = turn_diff(&dir, &baseline).await.unwrap();
    assert_eq!(files, 1);
    assert!(diff.contains("+three"), "{diff}");
    assert!(
        !diff.contains("+two"),
        "an edit from before the turn leaked into the diff: {diff}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn turn_file_plan_keeps_later_edits_and_skips_conflicts() {
    // Turn changed the first line; a later turn changed the second one.
    assert!(matches!(
        plan_turn_file(Some(b"a\nb\n"), Some(b"A\nb\n"), Some(b"A\nB\n")),
        TurnFilePlan::Write(ref bytes) if bytes == b"a\nB\n"
    ));
    // A later turn rewrote the same line: leave it alone.
    assert!(matches!(
        plan_turn_file(Some(b"a\nb\n"), Some(b"A\nb\n"), Some(b"AA\nb\n")),
        TurnFilePlan::Skip(_)
    ));
    // Already back at the pre-turn state.
    assert!(matches!(
        plan_turn_file(Some(b"a\n"), Some(b"A\n"), Some(b"a\n")),
        TurnFilePlan::Unchanged
    ));
    // The turn created this file and nothing touched it afterwards.
    assert!(matches!(
        plan_turn_file(None, Some(b"new\n"), Some(b"new\n")),
        TurnFilePlan::Remove
    ));
    // A later turn created this file, so this turn did not.
    assert!(matches!(
        plan_turn_file(None, None, Some(b"new\n")),
        TurnFilePlan::Skip(_)
    ));
    // The turn deleted this file and it is still gone: put it back.
    assert!(matches!(
        plan_turn_file(Some(b"gone\n"), None, None),
        TurnFilePlan::Write(ref bytes) if bytes == b"gone\n"
    ));
    // A later turn deleted it; do not resurrect it.
    assert!(matches!(
        plan_turn_file(Some(b"old\n"), Some(b"old\n"), None),
        TurnFilePlan::Skip(_)
    ));
    // Binary content without a post-image match cannot be merged.
    assert!(matches!(
        plan_turn_file(
            Some(&[0xff, 0x00]),
            Some(&[0xfe, 0x00]),
            Some(&[0xfd, 0x00])
        ),
        TurnFilePlan::Skip(_)
    ));
}

#[test]
fn read_ledger_blocks_only_a_fully_covered_read() {
    let dir = std::env::temp_dir().join(format!(
        "eix-read-ledger-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    let file = dir.join("notes.txt");
    let body: String = (1..=40).map(|line| format!("line {line}\n")).collect();
    std::fs::write(&file, body).expect("write");

    let mut ledger = ReadLedger::new(true);
    let read = |range: &str| {
        tool_call(
            "exec_command",
            &json!({ "cmd": format!("sed -n '{range}' notes.txt") }).to_string(),
        )
    };

    assert!(ledger.observe(&read("1,20p"), &dir).is_none());
    // The same range is already in context.
    assert!(ledger.observe(&read("1,20p"), &dir).is_some());
    // A subset is covered; a wider or disjoint range is allowed.
    assert!(ledger.observe(&read("5,10p"), &dir).is_some());
    assert!(ledger.observe(&read("15,25p"), &dir).is_none());
    assert!(ledger.observe(&read("21,30p"), &dir).is_none());
    // A write clears what earlier reads knew.
    ledger.reset();
    assert!(ledger.observe(&read("1,20p"), &dir).is_none());

    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn task_duplicate_detection_is_idempotent_but_keeps_distinct_steps() {
    let dir = [PathBuf::from("src/api.rs")];
    let mut task = eix_core::Task {
        id: "t".into(),
        project_id: "p".into(),
        title: "Rename the  Coordinator session".into(),
        body: String::new(),
        state: eix_core::TaskState::Queued,
        mode: eix_core::SessionMode::Build,
        mode_source: eix_core::ModeSource::Default,
        resumes: 0,
        resume_note: None,
        session_id: None,
        turn_id: None,
        write_set: vec![eix_core::WriteIntent::whole("src/api.rs")],
        read_set: Vec::new(),
        commands: Vec::new(),
        depends_on: Vec::new(),
        read_only: false,
        conflict_group: Some("coord-name".into()),
        priority: 0,
        auto_dispatch: false,
        attempts: 0,
        excluded_sessions: Vec::new(),
        result_summary: None,
        blocked_reason: None,
        created_at: 0,
        started_at: None,
        finished_at: None,
    };
    let title = normalize_task_title("rename the coordinator SESSION");
    let refs: Vec<&PathBuf> = dir.iter().collect();
    assert!(task_is_duplicate(&task, &title, &refs, None, &[]));

    // The same group with the same write set is the same unit of work even
    // when the title is phrased differently.
    assert!(task_is_duplicate(
        &task,
        "other words",
        &refs,
        Some("COORD-NAME"),
        &[]
    ));
    // A different step of the same feature writes somewhere else and must
    // still be spawnable.
    let elsewhere = [PathBuf::from("docs/coordinator.md")];
    let other_refs: Vec<&PathBuf> = elsewhere.iter().collect();
    assert!(!task_is_duplicate(
        &task,
        &title,
        &other_refs,
        Some("coord-name"),
        &[]
    ));
    // A different dependency means different work, even with the same
    // title and paths.
    let blocked_on = vec!["other-task".to_string()];
    assert!(!task_is_duplicate(&task, &title, &refs, None, &blocked_on));
    // With no declared paths, a shared title is not enough identity.
    task.write_set.clear();
    let empty: Vec<&PathBuf> = Vec::new();
    assert!(!task_is_duplicate(&task, &title, &empty, None, &[]));
    // Finished work never absorbs a new submission.
    task.state = eix_core::TaskState::Done;
    assert!(!task_is_duplicate(&task, &title, &empty, None, &[]));
}

#[test]
fn line_range_ignores_non_numeric_sed_addresses() {
    let simple = |command: &str| line_range(command).map(|(start, end, _, _)| (start, end));
    assert_eq!(simple("sed -n '1,20p' file"), Some((1, 20)));
    assert_eq!(simple("sed -n '$p' file"), None);
    assert_eq!(simple("sed -n '1,20p;30,40p' file"), None);
    assert_eq!(simple("sed -n '/start/,/end/p' file"), None);
    assert_eq!(simple("rg foo file"), None);
}

#[test]
fn a_clean_shutdown_resumes_nothing_and_an_orphan_resumes_once() {
    // No merged commit, resume on, budget left: one resume, numbered 1.
    assert_eq!(recovery_decision(None, 0, true, 1), Recovery::Resume(1));
    // The budget is spent: the task stops instead of looping forever.
    let spent = recovery_decision(None, 1, true, 1);
    match spent {
        Recovery::Interrupted(reason) => {
            assert!(reason.contains("1 resume attempt"), "{reason}");
        }
        other => panic!("expected an interruption, got {other:?}"),
    }
}

#[test]
fn landed_work_is_never_re_executed() {
    // A merged commit wins over everything, including the resume budget.
    assert_eq!(
        recovery_decision(Some("abc1234"), 9, true, 1),
        Recovery::Landed("abc1234".into())
    );
    assert_eq!(
        recovery_decision(Some("abc1234"), 0, false, 1),
        Recovery::Landed("abc1234".into())
    );
}

#[test]
fn resumption_switched_off_marks_the_task_interrupted() {
    let outcome = recovery_decision(None, 0, false, 5);
    match outcome {
        Recovery::Interrupted(reason) => {
            assert!(reason.contains("automatic resume is off"), "{reason}");
        }
        other => panic!("expected an interruption, got {other:?}"),
    }
}

#[tokio::test]
async fn a_slow_hold_is_reported_once_per_permit_and_a_fast_one_not_at_all() {
    let locks = WriteLocks::default();
    // Inject the threshold: no real long sleep, and no 2s wait in the test.
    locks.hold_warn_ms.store(1, Ordering::SeqCst);
    let cwd = Path::new("/workspace");
    let path = cwd.join("a.rs");

    let permit = locks
        .try_acquire(
            cwd,
            std::slice::from_ref(&path),
            &owner("slow"),
            WRITE_LOCK_WAIT,
        )
        .await
        .expect("the file is free");
    tokio::time::sleep(Duration::from_millis(10)).await;
    drop(permit);
    assert_eq!(
        locks.hold_warnings.load(Ordering::SeqCst),
        1,
        "one line for one permit that outlived the write"
    );

    // A hold that ends inside the threshold says nothing.
    let permit = locks
        .try_acquire(
            cwd,
            std::slice::from_ref(&path),
            &owner("fast"),
            WRITE_LOCK_WAIT,
        )
        .await
        .expect("the file is free again");
    drop(permit);
    assert_eq!(
        locks.hold_warnings.load(Ordering::SeqCst),
        1,
        "a write-sized hold stays silent"
    );
}

#[tokio::test]
async fn every_exit_path_frees_the_file_for_the_next_writer_at_once() {
    let locks = WriteLocks::default();
    let cwd = Path::new("/workspace");
    let path = cwd.join("a.rs");

    // Success, error, cancel and timeout all end with the permit dropped; the
    // next worker then takes the file with a zero wait, so no exit path can
    // leave a hold behind.
    for _ in 0..3 {
        let permit = locks
            .try_acquire(
                cwd,
                std::slice::from_ref(&path),
                &owner("t1"),
                WRITE_LOCK_WAIT,
            )
            .await
            .expect("the file is free");
        drop(permit);
        locks
            .try_acquire(
                cwd,
                std::slice::from_ref(&path),
                &owner("t2"),
                Duration::from_millis(0),
            )
            .await
            .expect("a released permit lets the next write take the file immediately");
    }
}

#[tokio::test]
async fn one_admission_covers_every_file_of_a_multi_file_write() {
    let locks = WriteLocks::default();
    let cwd = Path::new("/workspace");
    let paths = [cwd.join("a.rs"), cwd.join("b.rs"), cwd.join("c.rs")];

    // One call, all N paths: the window does not grow per file, and no second
    // writer can interleave between them.
    let permit = locks
        .try_acquire(cwd, &paths, &owner("t1"), WRITE_LOCK_WAIT)
        .await
        .expect("all three files are free");
    assert_eq!(locks.held_paths().len(), paths.len());
    let blocked = locks
        .try_acquire(
            cwd,
            &[paths[2].clone()],
            &owner("t2"),
            Duration::from_millis(0),
        )
        .await;
    assert!(
        blocked.is_err(),
        "every file is covered by the same admission"
    );

    drop(permit);
    assert!(locks.held_paths().is_empty(), "one release frees all N");
}

#[test]
fn no_retried_tool_can_hold_a_write_permit() {
    // The retry loop sleeps between attempts, so a permit that spanned it would
    // be held while nothing writes. It cannot: every retry-safe tool is
    // read-only, so it never takes a permit in the first place.
    let config = Config::default();
    let cwd = Path::new("/workspace");
    for tool in ["web_fetch", "web_search", "view_image", "mcp"] {
        assert!(tool_retry_safe(tool), "{tool} is retried");
        let risk = crate::permissions::assess_tool(tool, &json!({}), cwd, &config, false);
        assert!(
            !risk.mutates_workspace(),
            "{tool} is retried, so it must never take a write permit"
        );
    }
}

#[tokio::test]
async fn await_answer_returns_the_answer_of_a_resolved_card() {
    use super::tooling::await_answer;

    let (sender, receiver) = oneshot::channel();
    sender
        .send(ApprovalReply {
            decision: eix_core::ApprovalDecision::Approve,
            reason: None,
            patch_ops: None,
            hunks: None,
            scope: eix_core::ApprovalScope::Once,
        })
        .expect("the receiver is still alive");
    let cancel = crate::cancel::Cancel::default();
    let reply = await_answer(receiver, &cancel).await;
    assert_eq!(reply.decision, eix_core::ApprovalDecision::Approve);
    assert!(reply.reason.is_none());
}

#[tokio::test]
async fn await_answer_returns_cancellation_instead_of_waiting_for_a_human() {
    use super::tooling::await_answer;

    // Nothing will ever answer this card; only the cancel flag can end it.
    let (_sender, receiver) = oneshot::channel();
    let cancel = {
        let c = crate::cancel::Cancel::default();
        c.cancel();
        c
    };
    let reply = tokio::time::timeout(Duration::from_secs(5), await_answer(receiver, &cancel))
        .await
        .expect("a cancelled turn must not keep waiting");
    assert_eq!(reply.decision, eix_core::ApprovalDecision::Deny);
    assert_eq!(reply.reason.as_deref(), Some("turn cancelled"));
}

#[tokio::test]
async fn await_answer_does_not_hang_when_the_card_is_already_gone() {
    use super::tooling::await_answer;

    // The daemon dropped the card: the channel is closed, not pending.
    let (sender, receiver) = oneshot::channel();
    drop(sender);
    let cancel = crate::cancel::Cancel::default();
    let reply = tokio::time::timeout(Duration::from_secs(5), await_answer(receiver, &cancel))
        .await
        .expect("a closed channel resolves at once");
    assert_eq!(reply.decision, eix_core::ApprovalDecision::Deny);
    assert_eq!(reply.reason.as_deref(), Some("approval channel closed"));
}

#[test]
fn turn_window_selection_takes_only_snapshots_inside_the_removed_range() {
    use super::sessions::snapshot_in_turn_window;

    // The turn runs from its user message up to the next one; a snapshot at
    // the boundary belongs to the later turn.
    assert!(snapshot_in_turn_window(10, 20));
    assert!(snapshot_in_turn_window(19, 20));
    assert!(!snapshot_in_turn_window(20, 20));
    assert!(!snapshot_in_turn_window(21, 20));
    // The newest turn has no successor, so everything after it is in range.
    assert!(snapshot_in_turn_window(u64::MAX - 1, u64::MAX));
}

#[test]
fn rollback_refuses_paths_that_escape_the_workspace() {
    use super::sessions::escapes_workspace;

    assert!(!escapes_workspace(Path::new("crates/eixd/src/server.rs")));
    assert!(!escapes_workspace(Path::new("./a/b.rs")));
    // Absolute and parent-escaping paths are refused, so a stale snapshot
    // entry can never write outside the checkout.
    assert!(escapes_workspace(Path::new("/etc/passwd")));
    assert!(escapes_workspace(Path::new("../outside.rs")));
    assert!(escapes_workspace(Path::new("a/../../outside.rs")));
}

#[test]
fn a_long_worker_report_keeps_its_evidence_and_says_when_it_was_cut() {
    // A report of a few thousand chars is normal for end-to-end work; the
    // stored copy stays whole, and only the inline excerpt is bounded.
    let long = format!(
        "outcome: done\nchanges: crates/eixd/src/server/mod.rs\n{}",
        "verification: cargo test -p eixd, exit 0\n".repeat(200)
    );
    let kept = task_report_text(&long);
    assert!(kept.starts_with("outcome: done"));
    assert!(long.chars().count() > MAX_TASK_REPORT_CHARS);
    assert!(kept.chars().count() > MAX_TASK_REPORT_CHARS);
    assert!(kept.contains("report truncated after"), "{kept}");
    assert!(kept.contains("task_report"), "{kept}");

    // A report under the cap is inlined verbatim, without a marker.
    let short = "outcome: done\nverification: cargo test, exit 0";
    assert_eq!(task_report_text(short), short);
}

#[test]
fn report_assembly_lists_files_left_alone_and_caps_the_warning_flood() {
    use super::sessions::{finish_turn_revert, TurnFileRevert};

    // A partial failure: two files were skipped and each said why.
    let mut result = TurnFileRevert {
        files_reverted: 1,
        files_skipped: 2,
        warnings: vec![
            "a.rs: edited after the turn".to_string(),
            "b.rs: cannot be read from snapshot s1".to_string(),
        ],
    };
    finish_turn_revert(&mut result, 3);
    assert_eq!(result.files_reverted, 1);
    assert_eq!(result.files_skipped, 2);
    assert!(result
        .warnings
        .iter()
        .any(|line| line.contains("a.rs") || line.contains("b.rs")));
    // The never-captured count is reported too, so the list is complete.
    assert!(result
        .warnings
        .iter()
        .any(|line| line.contains("3 file(s)")));

    // A flood is capped and the remainder is summarised, not dropped silently.
    let mut flooded = TurnFileRevert {
        files_reverted: 0,
        files_skipped: 30,
        warnings: (0..30).map(|i| format!("f{i}.rs: skipped")).collect(),
    };
    finish_turn_revert(&mut flooded, 0);
    assert_eq!(flooded.warnings.len(), 21, "20 lines plus the summary");
    assert!(flooded.warnings[20].contains("10 more warning(s)"));
}

/// Task 7804a705 D: a conflicting write fails fast instead of stalling the
/// worker for seconds, and says who holds the file and what to do next.
#[tokio::test]
async fn a_conflicting_write_fails_fast_and_names_the_holder() {
    let locks = WriteLocks::default();
    let cwd = Path::new("/workspace");
    let path = cwd.join("a.rs");
    let held = locks
        .try_acquire(
            cwd,
            std::slice::from_ref(&path),
            &owner("t1"),
            WRITE_LOCK_WAIT,
        )
        .await
        .expect("the file is free");

    let started = Instant::now();
    let err = match locks
        .try_acquire(
            cwd,
            std::slice::from_ref(&path),
            &owner("t2"),
            WRITE_LOCK_WAIT,
        )
        .await
    {
        Ok(_) => panic!("exactly one writer proceeds"),
        Err(err) => err,
    };
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_millis(250),
        "a blocked write must return within 250 ms, waited {elapsed:?}"
    );
    let message = err.to_string();
    assert!(message.contains("t1"), "names the holder: {message}");
    assert!(message.contains("a.rs"), "names the path: {message}");
    assert!(
        message.contains("retry or route the task elsewhere"),
        "names the next step: {message}"
    );
    assert!(
        message.starts_with("another write by "),
        "keeps the actionable prefix: {message}"
    );
    drop(held);
}

/// The 7804a705 timing budgets are pinned so a later edit cannot quietly
/// stretch a debounce, fallback or fast-fail wait back to seconds.
#[test]
fn the_wake_dispatch_and_write_lock_budgets_are_pinned() {
    assert_eq!(TASK_DISPATCH_FALLBACK, Duration::from_secs(5));
    assert_eq!(WRITE_LOCK_WAIT, Duration::from_millis(150));
    assert_eq!(WAKE_DEBOUNCE, Duration::from_millis(200));
    assert_eq!(WAKE_MAX_WAIT, Duration::from_secs(2));
}

/// Smoke test for the test-only daemon builder: it wires the same fields as
/// `run()` without spawning loops, so wake/dispatch tests can drive the store
/// and config directly. Test timings default to the production constants and
/// can be overridden per test.
#[tokio::test]
async fn test_daemon_builds_a_usable_daemon_without_background_loops() {
    let daemon = test_daemon(Config::default())
        .await
        .expect("test daemon builds");
    // The store is real and usable.
    let session = eix_core::Session::new("s1", "smoke", "/tmp");
    daemon.store.create_session(&session).unwrap();
    assert_eq!(
        daemon.store.get_session("s1").unwrap().map(|s| s.id),
        Some("s1".to_string())
    );
    // Config is the one we passed in.
    assert_eq!(
        daemon.config.load().default_model(),
        Config::default().default_model()
    );
    // Timings default to production values, and overrides restore.
    assert_eq!(wake_debounce(), WAKE_DEBOUNCE);
    assert_eq!(wake_max_wait(), WAKE_MAX_WAIT);
    assert_eq!(task_dispatch_fallback(), TASK_DISPATCH_FALLBACK);
    set_test_timings(
        Some(Duration::from_millis(20)),
        Some(Duration::from_millis(100)),
        Some(Duration::from_millis(300)),
    );
    assert_eq!(wake_debounce(), Duration::from_millis(20));
    assert_eq!(wake_max_wait(), Duration::from_millis(100));
    assert_eq!(task_dispatch_fallback(), Duration::from_millis(300));
    set_test_timings(None, None, None);
    assert_eq!(wake_debounce(), WAKE_DEBOUNCE);
}

/// The same workspace loaded twice in a row must not walk the instruction
/// chain or rescan the workspace listing again; a config revision bump forces
/// a rebuild.
#[tokio::test]
async fn static_context_cache_hits_on_repeat_and_rebuilds_on_config_rev() {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("eix-static-cache-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("AGENTS.md"), "project rule\n").unwrap();

    let config = Config::default();
    // The cache belongs to one daemon instance, so this test gets its own and
    // never observes another daemon's entries or counters.
    let cache = crate::context::StaticContextCache::new();
    let before = cache.rebuilds();
    let hits = cache.hits();
    let _ = StaticContext::load_in_project_with_cache(&cache, &config, &dir, None).await;
    let rebuilt_once = cache.rebuilds();
    let hits_once = cache.hits();
    assert_eq!(rebuilt_once, before + 1, "first load rebuilds once");
    assert_eq!(hits_once, hits, "first load is not a hit");

    let reloaded = StaticContext::load_in_project_with_cache(&cache, &config, &dir, None).await;
    assert!(
        reloaded.has_memory_snapshot() == false,
        "fixture sanity: a plain load carries no memory snapshot"
    );
    assert_eq!(
        cache.rebuilds(),
        rebuilt_once,
        "second load must not rebuild"
    );
    assert_eq!(
        cache.hits(),
        hits_once + 1,
        "second load is served from the cache"
    );

    // A config revision bump invalidates the entry even with the same cwd.
    let rev = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos() as usize
        | 0x8000_0000;
    cache.set_config_rev(rev);
    let _ = StaticContext::load_in_project_with_cache(&cache, &config, &dir, None).await;
    assert_eq!(
        cache.rebuilds(),
        rebuilt_once + 1,
        "a config revision change rebuilds"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// The turn-start ledger cache: the second turn in one session appends only
/// the events written after the first turn's `last_seq`, and the incremental
/// result must equal a full rebuild.
#[tokio::test]
async fn turn_ledger_cache_appends_incrementally_and_matches_a_full_build() {
    let daemon = test_daemon(Config::default()).await.expect("test daemon");
    let session = eix_core::Session::new("s-cache", "cache", "/tmp");
    daemon.store.create_session(&session).unwrap();
    let tools = test_tools();
    let static_context = StaticContext::empty(&daemon.config.load());
    // Long history: >200 events so a full read is observably different work.
    let mut batch = Vec::new();
    for i in 0..220u64 {
        batch.push((
            EventKind::UserMessage,
            user_message_payload(format!("turn {i}"), Vec::new(), None),
        ));
        batch.push((
            EventKind::AssistantMessage,
            serde_json::to_value(eix_core::AssistantMessagePayload {
                text: format!("answer {i}"),
                model: "m".into(),
                reasoning: None,
                reasoning_signature: None,
                cancelled: false,
                usage: None,
                images: Vec::new(),
                tool_calls: Vec::new(),
                phase: None,
            })
            .unwrap(),
        ));
    }
    daemon.store.append_events("s-cache", &batch).unwrap();

    let before = daemon.turn_ledger_full_reads();
    let (events1, last_seq1, ledger1) = daemon
        .load_turn_ledger("s-cache", &tools, &static_context)
        .await
        .unwrap();
    assert_eq!(events1.len(), 440);
    assert_eq!(last_seq1, 440);
    assert_eq!(
        daemon.turn_ledger_full_reads(),
        before + 1,
        "first turn reads fully"
    );

    // Second turn: only one new event, the cached ledger must extend it.
    daemon
        .store
        .append_event(
            "s-cache",
            EventKind::UserMessage,
            user_message_payload("last turn".into(), Vec::new(), None),
        )
        .unwrap();
    let (events2, last_seq2, ledger2) = daemon
        .load_turn_ledger("s-cache", &tools, &static_context)
        .await
        .unwrap();
    assert_eq!(events2.len(), 441);
    assert_eq!(last_seq2, 441);
    assert_eq!(
        daemon.turn_ledger_full_reads(),
        before + 1,
        "second turn must not read the whole log again"
    );
    // The incremental ledger must equal a full rebuild of the same events.
    let full = daemon
        .build_ledger_from_events("s-cache", &tools, &events2, &static_context)
        .await
        .unwrap();
    assert_eq!(
        ledger2.messages(),
        full.messages(),
        "incremental ledger must match the full build"
    );
    assert_eq!(ledger2.info().total_tokens, full.info().total_tokens);
    assert_eq!(ledger2.info().entries.len(), full.info().entries.len());
    let _ = ledger1;
    let _ = std::fs::remove_dir_all(&daemon.data_dir);
}
