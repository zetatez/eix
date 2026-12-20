use super::*;

#[tokio::test]
async fn fork_copies_a_prefix_into_a_new_idle_session() -> anyhow::Result<()> {
    run_test(
        "fork_copies_a_prefix_into_a_new_idle_session",
        fork_copies_a_prefix_into_a_new_idle_session_body(),
    )
    .await
}

async fn fork_copies_a_prefix_into_a_new_idle_session_body() -> anyhow::Result<()> {
    let dir = temp_dir("fork");
    std::fs::create_dir_all(&dir)?;

    let bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mock = tokio::spawn(mock_provider(listener, Arc::clone(&bodies)));

    let mut config = Config::default();
    config.default_provider_mut().base_url = format!("http://{addr}/v1");
    config.default_provider_mut().model = "mock-model".to_string();
    config.default_provider_mut().api_key = None;
    config.provider_runtime.timeout_secs = 30;

    let socket = dir.join("eix.sock");
    let daemon = TempDaemon::spawn(
        eixd::run(config, socket.clone(), dir.join("data")),
        socket.clone(),
    );

    let mut client = connect(&socket).await?;
    let created: SessionResult = client
        .request("session.create", json!({"name": "forkme", "cwd": dir}))
        .await?;
    let source = created.session;
    client
        .request::<SubmitResult>(
            "prompt.submit",
            json!({"session_id": source.id, "text": "hello"}),
        )
        .await?;
    assert_eq!(wait_turn(&mut client).await?, "Hello from mock");

    let attached: AttachResult = client
        .request("session.attach", json!({"session_id": source.id}))
        .await?;
    let assistant_seq = attached
        .events
        .iter()
        .find(|event| event.kind == EventKind::AssistantMessage)
        .expect("assistant message")
        .seq;
    let expected: Vec<&eix_core::Event> = attached
        .events
        .iter()
        .filter(|event| event.seq < assistant_seq)
        .collect();
    assert!(!expected.is_empty());

    let forked: SessionResult = client
        .request(
            "session.fork",
            json!({"session_id": source.id, "at_seq": assistant_seq}),
        )
        .await?;
    let fork = forked.session;
    assert_eq!(fork.name, "forkme~2");
    assert_eq!(fork.parent_id.as_deref(), Some(source.id.as_str()));
    assert_eq!(fork.forked_from_seq, Some(assistant_seq));
    assert_eq!(fork.status, eix_core::SessionStatus::Idle);
    assert_eq!(fork.cwd, source.cwd);

    // The copy is exactly the source prefix, sequence numbers included.
    let fork_attached: AttachResult = client
        .request("session.attach", json!({"session_id": fork.id}))
        .await?;
    assert_eq!(fork_attached.events.len(), expected.len());
    for (copied, original) in fork_attached.events.iter().zip(expected.iter()) {
        assert_eq!(copied.seq, original.seq);
        assert_eq!(copied.kind, original.kind);
        assert_eq!(copied.payload, original.payload);
    }

    // A full fork copies the current tail and gets the next suffix.
    let forked_again: SessionResult = client
        .request("session.fork", json!({"session_id": source.id}))
        .await?;
    assert_eq!(forked_again.session.name, "forkme~3");
    assert_eq!(
        forked_again.session.forked_from_seq,
        attached.events.last().map(|event| event.seq + 1)
    );

    // Out-of-range cut points are parameter errors.
    let code = client
        .request_error(
            "session.fork",
            json!({"session_id": source.id, "at_seq": 999}),
        )
        .await?;
    assert_eq!(code, "invalid_params");

    // Forking never mutates the source log.
    let after: AttachResult = client
        .request("session.attach", json!({"session_id": source.id}))
        .await?;
    assert_eq!(after.events.len(), attached.events.len());

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn recovers_sessions_left_running() -> anyhow::Result<()> {
    run_test(
        "recovers_sessions_left_running",
        recovers_sessions_left_running_body(),
    )
    .await
}

async fn recovers_sessions_left_running_body() -> anyhow::Result<()> {
    let dir = temp_dir("recover");
    let data_dir = dir.join("data");
    std::fs::create_dir_all(&data_dir)?;

    {
        let store = eixd::store::Store::open(&data_dir.join("eix.sqlite3"))?;
        let session = eix_core::Session::new("stale", "stale session", "/tmp");
        store.create_session(&session)?;
        store.set_status("stale", eix_core::SessionStatus::Running)?;
        let waiting = eix_core::Session::new("waiting", "waiting session", "/tmp");
        store.create_session(&waiting)?;
        store.set_status("waiting", eix_core::SessionStatus::AwaitingApproval)?;
    }

    let mut config = Config::default();
    config.default_provider_mut().base_url = "http://127.0.0.1:1/v1".to_string();
    let socket = dir.join("eix.sock");
    let daemon = TempDaemon::spawn(eixd::run(config, socket.clone(), data_dir), socket.clone());

    let mut client = connect(&socket).await?;
    let attached: AttachResult = client
        .request("session.attach", json!({"session_id": "stale"}))
        .await?;
    assert_eq!(attached.session.status, eix_core::SessionStatus::Paused);
    let error = attached
        .events
        .iter()
        .find(|event| event.kind == EventKind::Error)
        .expect("interrupted session error event");
    // A turn that was actually running can be continued by the TUI, and the
    // paused status lets a fresh client discover it from the session list.
    assert_eq!(error.payload["interrupted"], true);
    assert!(attached
        .events
        .iter()
        .any(|e| { e.kind == EventKind::StatusChanged && e.payload["to"] == "paused" }));

    // A turn waiting on the user cannot be continued without bypassing that
    // decision, so it gets a plain (non-resumable) error marker.
    let waiting: AttachResult = client
        .request("session.attach", json!({"session_id": "waiting"}))
        .await?;
    assert_eq!(waiting.session.status, eix_core::SessionStatus::Error);
    let error = waiting
        .events
        .iter()
        .find(|event| event.kind == EventKind::Error)
        .expect("waiting session error event");
    assert_eq!(error.payload["interrupted"], false);

    daemon.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn rewind_restores_the_workspace_before_a_write() -> anyhow::Result<()> {
    run_test(
        "rewind_restores_the_workspace_before_a_write",
        rewind_restores_the_workspace_before_a_write_body(),
    )
    .await
}

async fn rewind_restores_the_workspace_before_a_write_body() -> anyhow::Result<()> {
    let dir = temp_dir("rewind");
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join("out.txt"), "before")?;

    let bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mock = tokio::spawn(tool_provider(listener, Arc::clone(&bodies)));

    let mut config = Config::default();
    config.default_provider_mut().base_url = format!("http://{addr}/v1");
    config.default_provider_mut().model = "mock-model".to_string();
    config.default_provider_mut().api_key = None;
    config.provider_runtime.timeout_secs = 30;
    // Build applies low/medium in-workspace edits immediately, so the snapshot
    // and the write land in one turn.

    let socket = dir.join("eix.sock");
    let daemon = TempDaemon::spawn(
        eixd::run(config, socket.clone(), dir.join("data")),
        socket.clone(),
    );

    let mut client = connect(&socket).await?;
    let created: SessionResult = client
        .request("session.create", json!({"name": "rewindme", "cwd": dir}))
        .await?;
    let source = created.session;
    client
        .request::<SubmitResult>(
            "prompt.submit",
            json!({"session_id": source.id, "text": "write out.txt"}),
        )
        .await?;
    assert_eq!(wait_turn(&mut client).await?, "done");
    assert_eq!(std::fs::read_to_string(dir.join("out.txt"))?, "hello");

    let attached: AttachResult = client
        .request("session.attach", json!({"session_id": source.id}))
        .await?;
    let tool_seq = attached
        .events
        .iter()
        .find(|event| event.kind == EventKind::ToolCall)
        .expect("tool call event")
        .seq;
    let snapshot = attached
        .events
        .iter()
        .find(|event| event.kind == EventKind::Snapshot)
        .expect("snapshot event");
    assert_eq!(snapshot.payload["ok"], true);
    assert!(snapshot.seq >= tool_seq);

    let rewound: eix_core::RewindResult = client
        .request(
            "session.rewind",
            json!({"session_id": source.id, "at_seq": tool_seq}),
        )
        .await?;
    assert!(rewound.restored, "warnings: {:?}", rewound.warnings);
    assert!(rewound.snapshots >= 1);
    assert!(rewound.files_restored >= 1, "{rewound:?}");
    assert_eq!(
        rewound.session.parent_id.as_deref(),
        Some(source.id.as_str())
    );
    assert_eq!(rewound.session.origin, eix_core::SessionOrigin::Fork);
    assert_eq!(std::fs::read_to_string(dir.join("out.txt"))?, "before");

    // The new branch stops before the tool call, and the source is untouched.
    let branch: AttachResult = client
        .request("session.attach", json!({"session_id": rewound.session.id}))
        .await?;
    assert!(branch.events.iter().all(|event| event.seq < tool_seq));
    assert_eq!(branch.session.status, eix_core::SessionStatus::Idle);
    let after: AttachResult = client
        .request("session.attach", json!({"session_id": source.id}))
        .await?;
    assert_eq!(after.events.len(), attached.events.len());

    // Rewinding past the end only forks: the workspace is already there.
    let noop: eix_core::RewindResult = client
        .request("session.rewind", json!({"session_id": source.id}))
        .await?;
    assert!(noop.restored);
    assert_eq!(noop.snapshots, 0);
    assert_eq!(std::fs::read_to_string(dir.join("out.txt"))?, "before");

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn worktree_sessions_are_created_forked_and_removed() -> anyhow::Result<()> {
    run_test(
        "worktree_sessions_are_created_forked_and_removed",
        worktree_sessions_are_created_forked_and_removed_body(),
    )
    .await
}

async fn worktree_sessions_are_created_forked_and_removed_body() -> anyhow::Result<()> {
    let dir = temp_dir("worktree");
    std::fs::create_dir_all(&dir)?;
    let init = git(&dir, &["init", "-q"]);
    assert!(
        init.status.success(),
        "git init: {}",
        String::from_utf8_lossy(&init.stderr)
    );
    let commit = git(&dir, &["commit", "-q", "--allow-empty", "-m", "init"]);
    assert!(
        commit.status.success(),
        "git commit: {}",
        String::from_utf8_lossy(&commit.stderr)
    );
    let repo = dir.canonicalize()?;

    let mut config = Config::default();
    config.default_provider_mut().base_url = "http://127.0.0.1:1/v1".to_string();
    let socket = dir.join("eix.sock");
    let daemon = TempDaemon::spawn(
        eixd::run(config, socket.clone(), dir.join("data")),
        socket.clone(),
    );

    let mut client = connect(&socket).await?;
    let created: SessionResult = client
        .request(
            "session.create",
            json!({"name": "feature", "cwd": dir, "worktree": true}),
        )
        .await?;
    let session = created.session;
    let worktree = session.worktree.clone().expect("worktree path");
    assert!(worktree.is_dir());
    assert_eq!(session.cwd, worktree);
    assert!(worktree.starts_with(repo.join(".worktrees")));

    // A fork shares the source workspace unless it explicitly asks for a
    // worktree; eix never creates one as a side effect.
    let shared: SessionResult = client
        .request(
            "session.fork",
            json!({"session_id": session.id, "name": "shared"}),
        )
        .await?;
    assert!(!shared.session.has_worktree());
    assert_eq!(shared.session.cwd, worktree);

    let forked: SessionResult = client
        .request(
            "session.fork",
            json!({"session_id": session.id, "name": "branch", "worktree": true}),
        )
        .await?;
    assert_eq!(
        forked.session.parent_id.as_deref(),
        Some(session.id.as_str())
    );
    let fork_worktree = forked.session.worktree.clone().expect("fork worktree");
    assert!(fork_worktree.is_dir());
    assert_ne!(fork_worktree, worktree);

    // A dirty worktree is kept unless the caller explicitly forces removal.
    std::fs::write(worktree.join("dirty.txt"), "x")?;
    let refused: eix_core::WorktreeRemoveResult = client
        .request("session.worktree.remove", json!({"session_id": session.id}))
        .await?;
    assert!(!refused.removed);
    assert!(refused.message.contains("--force"), "{}", refused.message);

    let removed: eix_core::WorktreeRemoveResult = client
        .request(
            "session.worktree.remove",
            json!({"session_id": session.id, "force": true}),
        )
        .await?;
    assert!(removed.removed, "{}", removed.message);
    assert!(!worktree.exists());
    let after: SessionResult = client
        .request("session.get", json!({"session_id": session.id}))
        .await?;
    assert!(after.session.worktree.is_none());
    assert_eq!(after.session.cwd, repo);

    // Removing one worktree never touches another branch's.
    assert!(fork_worktree.is_dir());
    let _ = client
        .request::<eix_core::WorktreeRemoveResult>(
            "session.worktree.remove",
            json!({"session_id": forked.session.id, "force": true}),
        )
        .await?;

    daemon.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn a_default_fork_shares_the_workspace_and_creates_no_branch() -> anyhow::Result<()> {
    run_test(
        "a_default_fork_shares_the_workspace_and_creates_no_branch",
        a_default_fork_shares_the_workspace_and_creates_no_branch_body(),
    )
    .await
}

async fn a_default_fork_shares_the_workspace_and_creates_no_branch_body() -> anyhow::Result<()> {
    let dir = temp_dir("fork-shared-default");
    std::fs::create_dir_all(&dir)?;
    assert!(git(&dir, &["init", "-q"]).status.success());
    assert!(git(&dir, &["commit", "-q", "--allow-empty", "-m", "init"])
        .status
        .success());
    let branch_before =
        String::from_utf8_lossy(&git(&dir, &["symbolic-ref", "--short", "HEAD"]).stdout)
            .trim()
            .to_string();

    let mut config = Config::default();
    config.default_provider_mut().base_url = "http://127.0.0.1:1/v1".to_string();
    let socket = dir.join("eix.sock");
    let daemon = TempDaemon::spawn(
        eixd::run(config, socket.clone(), dir.join("data")),
        socket.clone(),
    );
    let mut client = connect(&socket).await?;

    let created: SessionResult = client
        .request("session.create", json!({"name": "source", "cwd": dir}))
        .await?;
    assert!(!created.session.has_worktree());

    // With the default policy a fork shares the source workspace; it must not
    // quietly create or check out a branch.
    let forked: SessionResult = client
        .request("session.fork", json!({"session_id": created.session.id}))
        .await?;
    assert!(!forked.session.has_worktree());
    assert_eq!(forked.session.cwd, created.session.cwd);

    let head = git(&dir, &["symbolic-ref", "--short", "HEAD"]);
    assert_eq!(
        String::from_utf8_lossy(&head.stdout).trim(),
        branch_before,
        "a default fork must not switch the current branch"
    );
    let branches = git(&dir, &["branch", "--list", "eix/*"]);
    assert!(
        String::from_utf8_lossy(&branches.stdout).trim().is_empty(),
        "a default fork must not create a branch: {}",
        String::from_utf8_lossy(&branches.stdout)
    );

    daemon.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn worktree_create_moves_an_existing_session_once() -> anyhow::Result<()> {
    run_test(
        "worktree_create_moves_an_existing_session_once",
        worktree_create_moves_an_existing_session_once_body(),
    )
    .await
}

async fn worktree_create_moves_an_existing_session_once_body() -> anyhow::Result<()> {
    let dir = temp_dir("worktree-attach");
    std::fs::create_dir_all(&dir)?;
    let init = git(&dir, &["init", "-q"]);
    assert!(
        init.status.success(),
        "git init: {}",
        String::from_utf8_lossy(&init.stderr)
    );
    let commit = git(&dir, &["commit", "-q", "--allow-empty", "-m", "init"]);
    assert!(
        commit.status.success(),
        "git commit: {}",
        String::from_utf8_lossy(&commit.stderr)
    );
    let repo = dir.canonicalize()?;
    let base = git_stdout(&dir, &["symbolic-ref", "--short", "HEAD"]);

    let mut config = Config::default();
    config.default_provider_mut().base_url = "http://127.0.0.1:1/v1".to_string();
    let socket = dir.join("eix.sock");
    let daemon = TempDaemon::spawn(
        eixd::run(config, socket.clone(), dir.join("data")),
        socket.clone(),
    );

    let mut client = connect(&socket).await?;
    let created: SessionResult = client
        .request("session.create", json!({"name": "shared", "cwd": dir}))
        .await?;
    assert!(!created.session.has_worktree());

    let moved: SessionResult = client
        .request(
            "session.worktree.create",
            json!({"session_id": created.session.id, "name": "moved"}),
        )
        .await?;
    let worktree = moved.session.worktree.clone().expect("worktree path");
    assert_eq!(moved.session.id, created.session.id);
    assert_eq!(moved.session.name, "shared");
    assert_eq!(moved.session.cwd, worktree);
    assert!(worktree.starts_with(repo.join(".worktrees")));
    assert!(worktree.is_dir());

    let integrations: eix_core::IntegrationListResult = client
        .request(
            "integration.list",
            json!({"session_id": created.session.id}),
        )
        .await?;
    let state = integrations
        .integrations
        .first()
        .expect("integration state");
    assert_eq!(state.base_branch.as_deref(), Some(base.as_str()));
    assert!(!state.worktree_disabled);

    // The daemon rejects a second worktree instead of nesting one inside the
    // first; the TUI surfaces the same condition as a top-right warning.
    assert_eq!(
        client
            .request_error(
                "session.worktree.create",
                json!({"session_id": created.session.id}),
            )
            .await?,
        "invalid_params"
    );
    assert_eq!(std::fs::read_dir(repo.join(".worktrees"))?.count(), 1);

    let got: SessionResult = client
        .request("session.get", json!({"session_id": created.session.id}))
        .await?;
    assert_eq!(got.session.cwd, worktree);

    daemon.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn integration_rebases_tests_and_fast_forwards_the_base_branch() -> anyhow::Result<()> {
    run_test(
        "integration_rebases_tests_and_fast_forwards_the_base_branch",
        integration_rebases_tests_and_fast_forwards_the_base_branch_body(),
    )
    .await
}

async fn integration_rebases_tests_and_fast_forwards_the_base_branch_body() -> anyhow::Result<()> {
    let root = temp_dir("integration-queue");
    let dir = root.join("repo");
    std::fs::create_dir_all(&dir)?;
    let init = git(&dir, &["init", "-q", "-b", "main"]);
    assert!(
        init.status.success(),
        "git init: {}",
        String::from_utf8_lossy(&init.stderr)
    );
    std::fs::write(dir.join("README.md"), "base\n")?;
    assert!(git(&dir, &["add", "README.md"]).status.success());
    assert!(git(&dir, &["commit", "-q", "-m", "init"]).status.success());
    let remote = root.join("remote.git");
    assert!(
        git(&root, &["init", "--bare", "-q", remote.to_str().unwrap()])
            .status
            .success()
    );
    assert!(
        git(&dir, &["remote", "add", "origin", remote.to_str().unwrap()])
            .status
            .success()
    );
    let push = git(&dir, &["push", "-u", "origin", "main"]);
    assert!(
        push.status.success(),
        "git push: {}",
        String::from_utf8_lossy(&push.stderr)
    );
    let repo = dir.canonicalize()?;

    let mut config = Config::default();
    config.worktree.base = "main".into();
    config.integration.auto_ready = false;
    config.integration.pull_base = true;
    config.integration.test = "echo unit-tests-passed".into();
    config.integration.timeout_secs = 30;
    let socket = root.join("eix.sock");
    let daemon = TempDaemon::spawn(
        eixd::run(config, socket.clone(), root.join("data")),
        socket.clone(),
    );

    let mut client = connect(&socket).await?;
    let created: SessionResult = client
        .request(
            "session.create",
            json!({"name": "feature", "cwd": dir, "worktree": true}),
        )
        .await?;
    let session = created.session;
    let worktree = session.worktree.clone().expect("worktree");
    // Leave the change uncommitted: ready should commit it automatically with
    // the default integration.auto_commit = true.
    std::fs::write(worktree.join("feature.txt"), "from worktree\n")?;

    let ready: eix_core::IntegrationState = client
        .request("session.ready", json!({"session_id": session.id}))
        .await?;
    assert_eq!(ready.status, eix_core::IntegrationStatus::Ready);

    let mut merged = false;
    for _ in 0..40 {
        let list: eix_core::IntegrationListResult = client
            .request("integration.list", json!({"session_id": session.id}))
            .await?;
        let state = list.integrations.first().expect("integration state");
        if state.status == eix_core::IntegrationStatus::Merged {
            merged = true;
            break;
        }
        if state.status == eix_core::IntegrationStatus::Retrying {
            anyhow::bail!("integration retried: {:?}", state.error);
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert!(merged, "integration did not merge");
    assert_eq!(
        std::fs::read_to_string(repo.join("feature.txt"))?,
        "from worktree\n"
    );
    assert!(worktree.is_dir());

    let attached: AttachResult = client
        .request("session.attach", json!({"session_id": session.id}))
        .await?;
    let notes: Vec<_> = attached
        .events
        .iter()
        .filter(|event| event.kind == EventKind::Integration)
        .filter_map(|event| event.payload.get("text").and_then(|text| text.as_str()))
        .collect();
    assert!(
        notes.iter().any(|note| note.contains("queued")),
        "missing queued note: {notes:?}"
    );
    assert!(
        notes.iter().any(|note| note.contains("merged")),
        "missing merged note: {notes:?}"
    );
    assert!(
        notes
            .iter()
            .any(|note| note.contains("$ git fetch --prune origin")),
        "missing fetch command: {notes:?}"
    );
    assert!(
        notes
            .iter()
            .any(|note| note.contains("$ git pull --ff-only")),
        "missing pull command: {notes:?}"
    );
    assert!(
        notes.iter().any(|note| note.contains("$ git rebase main")),
        "missing rebase command: {notes:?}"
    );
    assert!(
        notes
            .iter()
            .any(|note| note.contains("$ echo unit-tests-passed")
                && note.contains("unit-tests-passed")),
        "missing test command/output: {notes:?}"
    );
    assert!(
        notes
            .iter()
            .any(|note| note.contains("$ git merge --ff-only")),
        "missing merge command: {notes:?}"
    );

    daemon.abort();
    let _ = tokio::fs::remove_dir_all(&root).await;
    Ok(())
}

#[tokio::test]
async fn ready_recovers_a_stale_rebase_and_records_a_backup() -> anyhow::Result<()> {
    run_test(
        "ready_recovers_a_stale_rebase_and_records_a_backup",
        ready_recovers_a_stale_rebase_and_records_a_backup_body(),
    )
    .await
}

async fn ready_recovers_a_stale_rebase_and_records_a_backup_body() -> anyhow::Result<()> {
    let root = temp_dir("integration-stale-rebase");
    let dir = root.join("repo");
    std::fs::create_dir_all(&dir)?;
    assert!(git(&dir, &["init", "-q", "-b", "main"]).status.success());
    std::fs::write(dir.join("file.txt"), "base\n")?;
    assert!(git(&dir, &["add", "file.txt"]).status.success());
    assert!(git(&dir, &["commit", "-q", "-m", "base"]).status.success());

    let mut config = Config::default();
    config.worktree.base = "main".into();
    config.integration.auto_ready = false;
    config.integration.pull_base = false;
    config.integration.conflict_repair = false;
    config.integration.pause_after = 1;
    config.integration.test = "true".into();
    config.integration.timeout_secs = 30;
    let socket = root.join("eix.sock");
    let daemon = TempDaemon::spawn(
        eixd::run(config, socket.clone(), root.join("data")),
        socket.clone(),
    );

    let mut client = connect(&socket).await?;
    let created: SessionResult = client
        .request(
            "session.create",
            json!({"name": "stale", "cwd": dir, "worktree": true}),
        )
        .await?;
    let session = created.session;
    let worktree = session.worktree.clone().expect("worktree");

    std::fs::write(worktree.join("file.txt"), "feature\n")?;
    assert!(git(&worktree, &["add", "file.txt"]).status.success());
    assert!(git(&worktree, &["commit", "-q", "-m", "feature"])
        .status
        .success());

    std::fs::write(dir.join("file.txt"), "main\n")?;
    assert!(git(&dir, &["add", "file.txt"]).status.success());
    assert!(git(&dir, &["commit", "-q", "-m", "main"]).status.success());

    let rebase = git(&worktree, &["rebase", "main"]);
    assert!(
        !rebase.status.success(),
        "rebase should conflict: {}",
        String::from_utf8_lossy(&rebase.stderr)
    );
    assert!(!git(&worktree, &["ls-files", "-u"]).stdout.is_empty());

    // A user/CLI ready must not be blocked by the stale rebase. It should
    // preserve it and queue the worktree.
    let ready: eix_core::IntegrationState = client
        .request("session.ready", json!({"session_id": session.id}))
        .await?;
    assert_eq!(ready.status, eix_core::IntegrationStatus::Ready);

    let attached: AttachResult = client
        .request("session.attach", json!({"session_id": session.id}))
        .await?;
    let notes: Vec<_> = attached
        .events
        .iter()
        .filter(|event| event.kind == EventKind::Integration)
        .filter_map(|event| event.payload.get("text").and_then(|text| text.as_str()))
        .collect();
    assert!(
        notes
            .iter()
            .any(|note| note.contains("integration recovered")),
        "missing recovery note: {notes:?}"
    );
    assert!(
        notes.iter().any(|note| note.contains("backup:")),
        "missing recovery backup: {notes:?}"
    );

    daemon.abort();
    let _ = tokio::fs::remove_dir_all(&root).await;
    Ok(())
}

#[tokio::test]
async fn integration_merges_into_the_branch_the_session_started_from() -> anyhow::Result<()> {
    run_test(
        "integration_merges_into_the_branch_the_session_started_from",
        integration_merges_into_the_branch_the_session_started_from_body(),
    )
    .await
}

async fn integration_merges_into_the_branch_the_session_started_from_body() -> anyhow::Result<()> {
    let root = temp_dir("integration-feature-base");
    let dir = root.join("repo");
    std::fs::create_dir_all(&dir)?;
    assert!(git(&dir, &["init", "-q", "-b", "main"]).status.success());
    std::fs::write(dir.join("README.md"), "base\n")?;
    assert!(git(&dir, &["add", "README.md"]).status.success());
    assert!(git(&dir, &["commit", "-q", "-m", "init"]).status.success());
    assert!(git(&dir, &["checkout", "-q", "-b", "feature"])
        .status
        .success());
    std::fs::write(dir.join("feature-base.txt"), "feature\n")?;
    assert!(git(&dir, &["add", "feature-base.txt"]).status.success());
    assert!(git(&dir, &["commit", "-q", "-m", "feature base"])
        .status
        .success());

    let main_before = git_stdout(&dir, &["rev-parse", "main"]);
    let feature_before = git_stdout(&dir, &["rev-parse", "feature"]);
    let repo = dir.canonicalize()?;

    let mut config = Config::default();
    config.worktree.base = "auto".into();
    config.integration.auto_ready = false;
    config.integration.pull_base = false;
    config.integration.test = "true".into();
    config.integration.timeout_secs = 30;
    let socket = root.join("eix.sock");
    let daemon = TempDaemon::spawn(
        eixd::run(config, socket.clone(), root.join("data")),
        socket.clone(),
    );

    let mut client = connect(&socket).await?;
    let created: SessionResult = client
        .request(
            "session.create",
            json!({"name": "feature-work", "cwd": dir, "worktree": true}),
        )
        .await?;
    let session = created.session;
    let worktree = session.worktree.clone().expect("worktree");
    assert_eq!(
        git_stdout(&worktree, &["rev-parse", "HEAD"]),
        feature_before,
        "worktree should start from the current feature branch"
    );

    let list: eix_core::IntegrationListResult = client
        .request("integration.list", json!({"session_id": session.id}))
        .await?;
    let state = list.integrations.first().expect("integration state");
    assert_eq!(state.base_branch.as_deref(), Some("feature"));

    std::fs::write(worktree.join("session.txt"), "session\n")?;
    let ready: eix_core::IntegrationState = client
        .request("session.ready", json!({"session_id": session.id}))
        .await?;
    assert_eq!(ready.status, eix_core::IntegrationStatus::Ready);

    let mut merged = false;
    for _ in 0..40 {
        let list: eix_core::IntegrationListResult = client
            .request("integration.list", json!({"session_id": session.id}))
            .await?;
        let state = list.integrations.first().expect("integration state");
        if state.status == eix_core::IntegrationStatus::Merged {
            merged = true;
            break;
        }
        if state.status == eix_core::IntegrationStatus::Retrying {
            anyhow::bail!("integration retried: {:?}", state.error);
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert!(merged, "integration did not merge");

    let session_head = git_stdout(&worktree, &["rev-parse", "HEAD"]);
    assert_eq!(git_stdout(&repo, &["rev-parse", "feature"]), session_head);
    assert_eq!(git_stdout(&repo, &["rev-parse", "main"]), main_before);
    assert_ne!(git_stdout(&repo, &["rev-parse", "feature"]), feature_before);
    assert_eq!(
        std::fs::read_to_string(repo.join("session.txt"))?,
        "session\n"
    );
    assert_eq!(
        std::fs::read_to_string(repo.join("feature-base.txt"))?,
        "feature\n"
    );

    daemon.abort();
    let _ = tokio::fs::remove_dir_all(&root).await;
    Ok(())
}

#[tokio::test]
async fn integration_merges_into_a_linked_starting_worktree() -> anyhow::Result<()> {
    run_test(
        "integration_merges_into_a_linked_starting_worktree",
        integration_merges_into_a_linked_starting_worktree_body(),
    )
    .await
}

async fn integration_merges_into_a_linked_starting_worktree_body() -> anyhow::Result<()> {
    let root = temp_dir("integration-linked-base");
    let dir = root.join("repo");
    std::fs::create_dir_all(&dir)?;
    assert!(git(&dir, &["init", "-q", "-b", "main"]).status.success());
    std::fs::write(dir.join("README.md"), "base\n")?;
    assert!(git(&dir, &["add", "README.md"]).status.success());
    assert!(git(&dir, &["commit", "-q", "-m", "init"]).status.success());

    let feature = root.join("feature-wt");
    let add = git(
        &dir,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "feature",
            feature.to_str().expect("feature path"),
        ],
    );
    assert!(
        add.status.success(),
        "git worktree add: {}",
        String::from_utf8_lossy(&add.stderr)
    );
    std::fs::write(feature.join("feature-base.txt"), "feature\n")?;
    assert!(git(&feature, &["add", "feature-base.txt"]).status.success());
    assert!(git(&feature, &["commit", "-q", "-m", "feature base"])
        .status
        .success());

    let main_before = git_stdout(&dir, &["rev-parse", "main"]);
    let repo = dir.canonicalize()?;
    let feature = feature.canonicalize()?;

    let mut config = Config::default();
    config.worktree.base = "auto".into();
    config.integration.auto_ready = false;
    config.integration.pull_base = false;
    config.integration.test = "true".into();
    config.integration.timeout_secs = 30;
    let socket = root.join("eix.sock");
    let daemon = TempDaemon::spawn(
        eixd::run(config, socket.clone(), root.join("data")),
        socket.clone(),
    );

    let mut client = connect(&socket).await?;
    let created: SessionResult = client
        .request(
            "session.create",
            json!({"name": "linked-work", "cwd": feature, "worktree": true}),
        )
        .await?;
    let session = created.session;
    let worktree = session.worktree.clone().expect("worktree");
    let list: eix_core::IntegrationListResult = client
        .request("integration.list", json!({"session_id": session.id}))
        .await?;
    let state = list.integrations.first().expect("integration state");
    assert_eq!(state.base_branch.as_deref(), Some("feature"));

    std::fs::write(worktree.join("session.txt"), "session\n")?;
    let ready: eix_core::IntegrationState = client
        .request("session.ready", json!({"session_id": session.id}))
        .await?;
    assert_eq!(ready.status, eix_core::IntegrationStatus::Ready);

    let mut merged = false;
    for _ in 0..40 {
        let list: eix_core::IntegrationListResult = client
            .request("integration.list", json!({"session_id": session.id}))
            .await?;
        let state = list.integrations.first().expect("integration state");
        if state.status == eix_core::IntegrationStatus::Merged {
            merged = true;
            break;
        }
        if state.status == eix_core::IntegrationStatus::Retrying {
            anyhow::bail!("integration retried: {:?}", state.error);
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert!(merged, "integration did not merge");

    let session_head = git_stdout(&worktree, &["rev-parse", "HEAD"]);
    assert_eq!(
        git_stdout(&feature, &["rev-parse", "feature"]),
        session_head
    );
    assert_eq!(git_stdout(&repo, &["rev-parse", "main"]), main_before);
    assert_eq!(
        std::fs::read_to_string(feature.join("session.txt"))?,
        "session\n"
    );
    assert!(!repo.join("session.txt").exists());

    daemon.abort();
    let _ = tokio::fs::remove_dir_all(&root).await;
    Ok(())
}

#[tokio::test]
async fn integration_missing_test_command_hands_off_to_the_agent() -> anyhow::Result<()> {
    run_test(
        "integration_missing_test_command_hands_off_to_the_agent",
        integration_missing_test_command_hands_off_to_the_agent_body(),
    )
    .await
}

async fn integration_missing_test_command_hands_off_to_the_agent_body() -> anyhow::Result<()> {
    let root = temp_dir("integration-no-test");
    let dir = root.join("repo");
    std::fs::create_dir_all(&dir)?;
    assert!(git(&dir, &["init", "-q", "-b", "main"]).status.success());
    std::fs::write(dir.join("README.md"), "base\n")?;
    assert!(git(&dir, &["add", "README.md"]).status.success());
    assert!(git(&dir, &["commit", "-q", "-m", "init"]).status.success());

    let bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mock = tokio::spawn(mock_provider(listener, Arc::clone(&bodies)));

    let mut config = Config::default();
    config.worktree.base = "main".into();
    config.integration.auto_ready = false;
    config.integration.pull_base = false;
    config.integration.test = "auto".into();
    config.integration.conflict_repair = true;
    config.integration.notify_after = 0;
    config.integration.timeout_secs = 30;
    config.default_provider_mut().base_url = format!("http://{addr}/v1");
    config.default_provider_mut().model = "mock-model".to_string();
    config.default_provider_mut().api_key = None;
    config.provider_runtime.timeout_secs = 30;
    let socket = root.join("eix.sock");
    let daemon = TempDaemon::spawn(
        eixd::run(config, socket.clone(), root.join("data")),
        socket.clone(),
    );

    let mut client = connect(&socket).await?;
    let created: SessionResult = client
        .request(
            "session.create",
            json!({"name": "no-test", "cwd": dir, "worktree": true}),
        )
        .await?;
    let session = created.session;
    let worktree = session.worktree.clone().expect("worktree");
    std::fs::write(worktree.join("change.txt"), "change\n")?;

    let ready: eix_core::IntegrationState = client
        .request("session.ready", json!({"session_id": session.id}))
        .await?;
    assert_eq!(ready.status, eix_core::IntegrationStatus::Ready);

    let mut repairing = None;
    for _ in 0..60 {
        let list: eix_core::IntegrationListResult = client
            .request("integration.list", json!({"session_id": session.id}))
            .await?;
        let state = list.integrations.first().expect("integration state");
        if state.status == eix_core::IntegrationStatus::Repairing {
            repairing = Some(state.clone());
            break;
        }
        if state.status == eix_core::IntegrationStatus::Retrying {
            anyhow::bail!(
                "missing test command should hand off, not retry: {:?}",
                state.error
            );
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    let repairing = repairing.expect("integration should ask the agent to repair");
    assert!(
        repairing
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("test command"),
        "unexpected error: {:?}",
        repairing.error
    );

    let attached: AttachResult = client
        .request("session.attach", json!({"session_id": session.id}))
        .await?;
    assert!(
        attached.events.iter().any(|event| {
            event.kind == EventKind::UserMessage
                && event
                    .payload
                    .get("text")
                    .and_then(|text| text.as_str())
                    .is_some_and(|text| text.contains("no test command configured"))
        }),
        "the repair prompt was not injected: {:?}",
        attached.events
    );
    assert!(
        attached.events.iter().any(|event| {
            event.kind == EventKind::Integration
                && event
                    .payload
                    .get("status")
                    .and_then(|status| status.as_str())
                    == Some("repairing")
        }),
        "missing repairing note: {:?}",
        attached.events
    );

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&root).await;
    Ok(())
}

#[tokio::test]
async fn integration_pending_repair_resumes_when_idle() -> anyhow::Result<()> {
    run_test(
        "integration_pending_repair_resumes_when_idle",
        integration_pending_repair_resumes_when_idle_body(),
    )
    .await
}

async fn integration_pending_repair_resumes_when_idle_body() -> anyhow::Result<()> {
    let root = temp_dir("integration-resume-repair");
    let dir = root.join("repo");
    std::fs::create_dir_all(&dir)?;
    assert!(git(&dir, &["init", "-q", "-b", "main"]).status.success());
    std::fs::write(dir.join(".gitignore"), ".worktrees/\n")?;
    assert!(git(&dir, &["add", ".gitignore"]).status.success());
    assert!(git(&dir, &["commit", "-q", "-m", "init"]).status.success());

    let bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mock = tokio::spawn(mock_provider(listener, Arc::clone(&bodies)));

    let mut config = Config::default();
    config.worktree.base = "main".into();
    config.integration.auto_ready = false;
    config.integration.pull_base = false;
    config.integration.test = "auto".into();
    config.integration.conflict_repair = true;
    config.integration.notify_after = 0;
    config.integration.timeout_secs = 30;
    config.default_provider_mut().base_url = format!("http://{addr}/v1");
    config.default_provider_mut().model = "mock-model".to_string();
    config.default_provider_mut().api_key = None;
    config.provider_runtime.timeout_secs = 30;
    let data = root.join("data");
    let socket = root.join("eix.sock");
    let daemon = TempDaemon::spawn(
        eixd::run(config, socket.clone(), data.clone()),
        socket.clone(),
    );

    let mut client = connect(&socket).await?;
    let created: SessionResult = client
        .request(
            "session.create",
            json!({"name": "resume-repair", "cwd": dir, "worktree": true}),
        )
        .await?;
    let session = created.session;

    // Simulate a deterministic failure that arrived while the agent's turn
    // was still running: the queue records a pending marker instead of
    // injecting a second turn. The idle scanner must resume it.
    {
        let store = eixd::store::Store::open(&data.join("eix.sqlite3"))?;
        let mut state = store
            .get_integration(&session.id)?
            .expect("integration state");
        state.status = eix_core::IntegrationStatus::Repairing;
        state.stage = Some("repair pending: test command missing".into());
        state.error = Some(format!(
            "no test command configured for {}",
            session.cwd.display()
        ));
        state.updated_at = eix_core::now_ms();
        store.save_integration(&state)?;
    }

    let mut saw_prompt = false;
    for _ in 0..60 {
        let attached: AttachResult = client
            .request("session.attach", json!({"session_id": session.id}))
            .await?;
        if attached.events.iter().any(|event| {
            event.kind == EventKind::UserMessage
                && event
                    .payload
                    .get("text")
                    .and_then(|text| text.as_str())
                    .is_some_and(|text| text.contains("no test command configured"))
        }) {
            saw_prompt = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert!(saw_prompt, "pending repair prompt was never resumed");

    let list: eix_core::IntegrationListResult = client
        .request("integration.list", json!({"session_id": session.id}))
        .await?;
    let state = list.integrations.first().expect("integration state");
    assert_eq!(state.status, eix_core::IntegrationStatus::Repairing);
    assert_eq!(state.stage.as_deref(), Some("test command missing"));

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&root).await;
    Ok(())
}

#[tokio::test]
async fn integration_failure_retries_and_continue_requeues() -> anyhow::Result<()> {
    run_test(
        "integration_failure_retries_and_continue_requeues",
        integration_failure_retries_and_continue_requeues_body(),
    )
    .await
}

async fn integration_failure_retries_and_continue_requeues_body() -> anyhow::Result<()> {
    let root = temp_dir("integration-retry");
    let dir = root.join("repo");
    std::fs::create_dir_all(&dir)?;
    let init = git(&dir, &["init", "-q", "-b", "main"]);
    assert!(init.status.success());
    std::fs::write(dir.join(".gitignore"), ".worktrees/\n")?;
    assert!(git(&dir, &["add", ".gitignore"]).status.success());
    assert!(git(&dir, &["commit", "-q", "-m", "init"]).status.success());

    let mut config = Config::default();
    config.worktree.base = "main".into();
    config.integration.auto_ready = false;
    config.integration.pull_base = false;
    config.integration.test = "false".into();
    config.integration.timeout_secs = 30;
    config.integration.conflict_repair = false;
    config.integration.pause_after = 1;
    config.integration.notify_after = 0;
    let socket = root.join("eix.sock");
    let daemon = TempDaemon::spawn(
        eixd::run(config, socket.clone(), root.join("data")),
        socket.clone(),
    );

    let mut client = connect(&socket).await?;
    let created: SessionResult = client
        .request(
            "session.create",
            json!({"name": "broken", "cwd": dir, "worktree": true}),
        )
        .await?;
    let session = created.session;
    let worktree = session.worktree.clone().expect("worktree");
    std::fs::write(worktree.join("change.txt"), "change\n")?;
    assert!(git(&worktree, &["add", "change.txt"]).status.success());
    assert!(git(&worktree, &["commit", "-q", "-m", "change"])
        .status
        .success());

    let ready: eix_core::IntegrationState = client
        .request("session.ready", json!({"session_id": session.id}))
        .await?;
    assert_eq!(ready.status, eix_core::IntegrationStatus::Ready);

    let mut failed = None;
    for _ in 0..60 {
        let list: eix_core::IntegrationListResult = client
            .request("integration.list", json!({"session_id": session.id}))
            .await?;
        let state = list.integrations.first().expect("integration state");
        if state.status == eix_core::IntegrationStatus::Retrying && state.attempts > 0 {
            failed = Some(state.clone());
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    let failed = failed.expect("integration should retry after a failing test");
    assert!(
        failed.next_retry_at.is_some(),
        "paused retry has a due time"
    );
    assert!(
        failed.error.as_deref().unwrap_or_default().contains("test"),
        "unexpected error: {:?}",
        failed.error
    );
    let attached: AttachResult = client
        .request("session.attach", json!({"session_id": session.id}))
        .await?;
    assert!(
        attached.events.iter().any(|event| {
            event.kind == EventKind::Integration
                && event
                    .payload
                    .get("status")
                    .and_then(|status| status.as_str())
                    == Some("retrying")
        }),
        "missing retrying note: {:?}",
        attached.events
    );

    let continued: eix_core::IntegrationState = client
        .request("integration.continue", json!({"session_id": session.id}))
        .await?;
    assert_eq!(continued.status, eix_core::IntegrationStatus::Ready);
    assert_eq!(continued.attempts, 0);
    assert!(continued.next_retry_at.is_none());
    assert!(continued.error.is_none());

    daemon.abort();
    let _ = tokio::fs::remove_dir_all(&root).await;
    Ok(())
}

#[tokio::test]
async fn integration_conflict_retries_when_repair_is_disabled() -> anyhow::Result<()> {
    run_test(
        "integration_conflict_retries_when_repair_is_disabled",
        integration_conflict_retries_when_repair_is_disabled_body(),
    )
    .await
}

async fn integration_conflict_retries_when_repair_is_disabled_body() -> anyhow::Result<()> {
    let root = temp_dir("integration-conflict");
    let dir = root.join("repo");
    std::fs::create_dir_all(&dir)?;
    assert!(git(&dir, &["init", "-q", "-b", "main"]).status.success());
    std::fs::write(dir.join("shared.txt"), "base\n")?;
    assert!(git(&dir, &["add", "shared.txt"]).status.success());
    assert!(git(&dir, &["commit", "-q", "-m", "init"]).status.success());

    let mut config = Config::default();
    config.worktree.base = "main".into();
    config.integration.auto_ready = false;
    config.integration.pull_base = false;
    config.integration.test = "true".into();
    config.integration.conflict_repair = false;
    let socket = root.join("eix.sock");
    let daemon = TempDaemon::spawn(
        eixd::run(config, socket.clone(), root.join("data")),
        socket.clone(),
    );

    let mut client = connect(&socket).await?;
    let created: SessionResult = client
        .request(
            "session.create",
            json!({"name": "conflict", "cwd": dir, "worktree": true}),
        )
        .await?;
    let session = created.session;
    let worktree = session.worktree.clone().expect("worktree");
    std::fs::write(worktree.join("shared.txt"), "feature\n")?;
    assert!(git(&worktree, &["add", "shared.txt"]).status.success());
    assert!(git(&worktree, &["commit", "-q", "-m", "feature"])
        .status
        .success());
    // Move main so the rebase must conflict.
    std::fs::write(dir.join("shared.txt"), "base changed\n")?;
    assert!(git(&dir, &["add", "shared.txt"]).status.success());
    assert!(git(&dir, &["commit", "-q", "-m", "base change"])
        .status
        .success());

    let ready: eix_core::IntegrationState = client
        .request("session.ready", json!({"session_id": session.id}))
        .await?;
    assert_eq!(ready.status, eix_core::IntegrationStatus::Ready);

    let mut failed = None;
    for _ in 0..60 {
        let list: eix_core::IntegrationListResult = client
            .request("integration.list", json!({"session_id": session.id}))
            .await?;
        let state = list.integrations.first().expect("integration state");
        if state.status == eix_core::IntegrationStatus::Retrying && state.attempts > 0 {
            failed = Some(state.clone());
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    let failed = failed.expect("integration should retry after a rebase conflict");
    assert!(
        failed
            .error
            .as_deref()
            .unwrap_or_default()
            .to_lowercase()
            .contains("conflict"),
        "unexpected error: {:?}",
        failed.error
    );

    daemon.abort();
    let _ = tokio::fs::remove_dir_all(&root).await;
    Ok(())
}
