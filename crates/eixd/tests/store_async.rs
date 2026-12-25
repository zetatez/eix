//! Async store wrappers and the read-connection pool.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use eix_core::{EventKind, Session};
use eixd::store::Store;
use serde_json::json;

fn temp_store(label: &str) -> (Arc<Store>, std::path::PathBuf) {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "eix-store-async-{label}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let store = Arc::new(Store::open(&dir.join("eix.sqlite3")).unwrap());
    (store, dir)
}

fn session(id: &str, cwd: &str) -> Session {
    Session::new(id, "test", cwd)
}

#[test]
fn file_store_opens_a_reader_pool() {
    let (store, dir) = temp_store("pool");
    assert_eq!(
        store.reader_pool_size(),
        4,
        "a file-backed store opens four read-only connections"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn goal_and_session_async_match_sync() {
    let (store, dir) = temp_store("goals");
    store.create_session(&session("s1", "/tmp")).unwrap();
    store.create_session(&session("s2", "/tmp")).unwrap();

    let created = store.set_goal("s1", "ship it").unwrap().unwrap();
    assert_eq!(created.text, "ship it");
    let async_goal = store.goal_async("s1").await.unwrap().unwrap();
    let sync_goal = store.goal("s1").unwrap().unwrap();
    assert_eq!(async_goal.text, sync_goal.text);
    assert_eq!(async_goal.status, sync_goal.status);
    assert_eq!(async_goal.rounds, sync_goal.rounds);
    assert_eq!(async_goal.boot, sync_goal.boot);

    let paused = store
        .pause_goal_async("s1", "stopped")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(paused.status, eix_core::GoalStatus::Paused);
    assert_eq!(paused.reason.as_deref(), Some("stopped"));
    let sync_paused = store.goal("s1").unwrap().unwrap();
    assert_eq!(paused.status, sync_paused.status);
    assert_eq!(paused.reason, sync_paused.reason);

    let sessions = store.list_sessions_async().await.unwrap();
    let mut async_ids: Vec<&str> = sessions.iter().map(|s| s.id.as_str()).collect();
    async_ids.sort_unstable();
    assert_eq!(async_ids, ["s1", "s2"]);
    assert_eq!(sessions.len(), store.list_sessions().unwrap().len());

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn queue_and_event_async_match_sync() {
    let (store, dir) = temp_store("queue");
    store.create_session(&session("s1", "/tmp")).unwrap();
    assert_eq!(store.max_seq_async("s1").await.unwrap(), 0);

    store
        .append_event_async("s1", EventKind::UserMessage, json!({"text": "one"}))
        .await
        .unwrap();
    store
        .append_event_async("s1", EventKind::UserMessage, json!({"text": "two"}))
        .await
        .unwrap();
    assert_eq!(store.max_seq_async("s1").await.unwrap(), 2);
    assert_eq!(store.max_seq("s1").unwrap(), 2);
    assert_eq!(store.events_async("s1").await.unwrap().len(), 2);
    assert_eq!(store.events("s1").unwrap().len(), 2);

    let pos = store
        .push_queued_with_origin_async("s1", "queued", &[], false, None)
        .await
        .unwrap();
    assert_eq!(pos, 1);
    let listed = store.list_queued_async("s1").await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].text, "queued");
    assert_eq!(listed, store.list_queued("s1").unwrap());

    let taken = store.take_queued_async("s1").await.unwrap().unwrap();
    assert_eq!(taken.text, "queued");
    assert!(store.take_queued("s1").unwrap().is_none());

    store
        .push_queued_with_origin_async("s1", "goal prompt", &[], false, Some("goal"))
        .await
        .unwrap();
    assert_eq!(
        store.clear_queued_origin_async("s1", "goal").await.unwrap(),
        1
    );
    store
        .push_queued_with_origin_async("s1", "x", &[], false, None)
        .await
        .unwrap();
    assert_eq!(store.clear_queued_async("s1").await.unwrap(), 1);
    assert!(store.list_queued("s1").unwrap().is_empty());

    assert_eq!(store.child_sessions_async("s1").await.unwrap().len(), 0);
    assert!(store.get_integration_async("s1").await.unwrap().is_none());
    assert!(store.reset_session_async("s1").await.unwrap().is_some());
    assert!(store.events("s1").unwrap().is_empty());

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn concurrent_reads_and_a_write_batch_do_not_deadlock() {
    let (store, dir) = temp_store("concurrent");
    store.create_session(&session("s1", "/tmp")).unwrap();

    // One long write batch on the writer connection.
    let batch: Vec<(EventKind, serde_json::Value)> = (0..400)
        .map(|i| {
            (
                EventKind::UserMessage,
                json!({"text": format!("event {i}")}),
            )
        })
        .collect();
    let writer_store = Arc::clone(&store);
    let writer = tokio::spawn(async move {
        writer_store.append_events("s1", &batch).unwrap();
        writer_store.max_seq("s1").unwrap()
    });

    // Several reads hop to the blocking pool and must finish quickly while the
    // writer is busy; separate pooled reader connections do not wait on it.
    let read_store = Arc::clone(&store);
    let reads = tokio::spawn(async move {
        let (a, b) = tokio::join!(
            read_store.list_sessions_async(),
            read_store.events_async("s1"),
        );
        (a.unwrap().len(), b.unwrap().len())
    });
    let reads = tokio::time::timeout(Duration::from_secs(5), reads)
        .await
        .expect("reads must not wait for the write batch")
        .unwrap();
    assert_eq!(reads.0, 1);

    let seq = writer.await.unwrap();
    assert_eq!(seq, 400);
    assert_eq!(store.events("s1").unwrap().len(), 400);

    let _ = std::fs::remove_dir_all(&dir);
}
