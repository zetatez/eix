use super::*;

#[tokio::test]
async fn a_project_gets_a_coordinator_and_an_inbox() -> anyhow::Result<()> {
    run_test(
        "a_project_gets_a_coordinator_and_an_inbox",
        a_project_gets_a_coordinator_and_an_inbox_body(),
    )
    .await
}

async fn a_project_gets_a_coordinator_and_an_inbox_body() -> anyhow::Result<()> {
    let dir = temp_dir("project-coordinator");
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
        .request("session.create", json!({"name": "worker", "cwd": dir}))
        .await?;
    let project_id = created
        .session
        .project_id
        .clone()
        .expect("a new session joins its project");
    assert_eq!(created.session.role, eix_core::ProjectRole::Worker);

    // Creating the first session is enough: no extra request creates the
    // coordinator.
    let projects: eix_core::ProjectList = client.request("project.list", Value::Null).await?;
    let project = projects
        .projects
        .iter()
        .find(|project| project.id == project_id)
        .expect("project row");
    let coordinator_id = project
        .coordinator_id
        .clone()
        .expect("coordinator created with the first session");
    assert_ne!(coordinator_id, created.session.id);

    let list: eix_core::SessionList = client.request("session.list", Value::Null).await?;
    let coordinator = list
        .sessions
        .iter()
        .find(|session| session.id == coordinator_id)
        .expect("coordinator row");
    // Read-only by mode, so it cannot edit code even if it tries.
    assert_eq!(coordinator.mode, SessionMode::Plan);
    assert_eq!(coordinator.role, eix_core::ProjectRole::Coordinator);
    assert_eq!(coordinator.project_id.as_deref(), Some(project_id.as_str()));

    // The explicit entry point is idempotent: it returns the same session.
    let again: eix_core::ProjectCoordinatorResult = client
        .request("project.coordinator", json!({"project_id": project_id}))
        .await?;
    assert_eq!(again.session.id, coordinator_id);
    assert_eq!(
        again.project.coordinator_id.as_deref(),
        Some(coordinator_id.as_str())
    );

    // Nothing is blocking yet, so the inbox projects nothing.
    let inbox: eix_core::ProjectInboxResult = client
        .request("project.inbox", json!({"project_id": project_id}))
        .await?;
    assert_eq!(inbox.project_id, project_id);
    assert!(inbox.items.is_empty(), "{:?}", inbox.items);
    assert_eq!(inbox.queued, 0);

    // An unknown project is an error, not an empty inbox.
    assert_eq!(
        client
            .request_error("project.inbox", json!({"project_id": "prj_missing"}))
            .await?,
        "not_found"
    );

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn forking_a_coordinator_names_the_result_a_worker() -> anyhow::Result<()> {
    run_test(
        "forking_a_coordinator_names_the_result_a_worker",
        forking_a_coordinator_names_the_result_a_worker_body(),
    )
    .await
}

async fn forking_a_coordinator_names_the_result_a_worker_body() -> anyhow::Result<()> {
    let dir = temp_dir("fork-coordinator-name");
    std::fs::create_dir_all(&dir)?;

    let mut config = Config::default();
    config.default_provider_mut().base_url = "http://127.0.0.1:1/v1".to_string();
    let socket = dir.join("eix.sock");
    let daemon = TempDaemon::spawn(
        eixd::run(config, socket.clone(), dir.join("data")),
        socket.clone(),
    );
    let mut client = connect(&socket).await?;

    let created: SessionResult = client
        .request("session.create", json!({"name": "worker", "cwd": dir}))
        .await?;
    let project_id = created
        .session
        .project_id
        .clone()
        .expect("a new session joins its project");
    let projects: eix_core::ProjectList = client.request("project.list", Value::Null).await?;
    let project = projects
        .projects
        .into_iter()
        .find(|project| project.id == project_id)
        .expect("project row");
    let coordinator_id = project
        .coordinator_id
        .clone()
        .expect("coordinator created with the first session");

    // A fork is never a second coordinator, so its name must not say
    // "coordinator" even though the source's does.
    let forked: SessionResult = client
        .request("session.fork", json!({"session_id": coordinator_id}))
        .await?;
    assert_eq!(forked.session.role, eix_core::ProjectRole::Worker);
    assert_eq!(forked.session.name, format!("worker · {}~2", project.name));

    // Forking that worker keeps one family without nesting suffixes.
    let again: SessionResult = client
        .request("session.fork", json!({"session_id": forked.session.id}))
        .await?;
    assert_eq!(again.session.name, format!("worker · {}~3", project.name));

    daemon.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn project_inbox_projects_a_live_card_and_clears_it_from_both_views() -> anyhow::Result<()> {
    run_test(
        "project_inbox_projects_a_live_card_and_clears_it_from_both_views",
        project_inbox_projects_a_live_card_and_clears_it_from_both_views_body(),
    )
    .await
}

async fn project_inbox_projects_a_live_card_and_clears_it_from_both_views_body(
) -> anyhow::Result<()> {
    let dir = temp_dir("project-inbox");
    std::fs::create_dir_all(dir.join("src"))?;
    std::fs::write(dir.join("src/keep.txt"), "before")?;

    let bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mock = tokio::spawn(command_provider(listener, Arc::clone(&bodies)));

    let mut config = Config::default();
    config.default_provider_mut().base_url = format!("http://{addr}/v1");
    config.default_provider_mut().model = "mock-model".to_string();
    config.default_provider_mut().api_key = None;
    config.provider_runtime.timeout_secs = 30;
    config.tools.sandbox = eix_core::SandboxMode::Off;

    let socket = dir.join("eix.sock");
    let daemon = TempDaemon::spawn(
        eixd::run(config, socket.clone(), dir.join("data")),
        socket.clone(),
    );
    let mut client = connect(&socket).await?;

    let created: SessionResult = client
        .request(
            "session.create",
            json!({"name": "worker", "cwd": dir, "mode": "build"}),
        )
        .await?;
    let session_id = created.session.id.clone();
    let project_id = created.session.project_id.clone().expect("project");

    let _: SubmitResult = client
        .request(
            "prompt.submit",
            json!({"session_id": session_id, "text": "run it"}),
        )
        .await?;

    let approval = loop {
        let notification = client.next_notification().await?;
        if notification.method == "tool.approval_required" {
            break notification.params.clone();
        }
    };
    let approval_id = approval["approval_id"].as_str().unwrap().to_string();

    // The coordinator sees the worker's card without any copying: the inbox is
    // a projection over the owning session's pending state.
    let inbox: eix_core::ProjectInboxResult = client
        .request("project.inbox", json!({"project_id": project_id}))
        .await?;
    let item = inbox
        .items
        .iter()
        .find(|item| item.kind == "tool")
        .expect("projected tool card");
    assert_eq!(item.session_id, session_id);
    assert_eq!(item.id, approval_id);
    assert_eq!(item.tool, "exec_command");
    assert!(item.summary.contains("sed -i"), "{}", item.summary);

    // Answering through the owning session id is the same path the session
    // view uses, so both views clear together.
    let answered: eix_core::ApprovalResult = client
        .request(
            "approval.respond",
            json!({
                "session_id": session_id,
                "approval_id": approval_id,
                "decision": "approve",
            }),
        )
        .await?;
    assert!(answered.accepted);

    let inbox: eix_core::ProjectInboxResult = client
        .request("project.inbox", json!({"project_id": project_id}))
        .await?;
    assert!(inbox.items.is_empty(), "{:?}", inbox.items);

    loop {
        let notification = client.next_notification().await?;
        if notification.method == "turn.completed" {
            break;
        }
    }
    assert_eq!(std::fs::read_to_string(dir.join("src/keep.txt"))?, "after");

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn spawn_task_returns_the_existing_task_instead_of_growing_the_board() -> anyhow::Result<()> {
    run_test(
        "spawn_task_returns_the_existing_task_instead_of_growing_the_board",
        spawn_task_returns_the_existing_task_instead_of_growing_the_board_body(),
    )
    .await
}

async fn spawn_task_returns_the_existing_task_instead_of_growing_the_board_body(
) -> anyhow::Result<()> {
    let dir = temp_dir("project-spawn-dedupe");
    std::fs::create_dir_all(&dir)?;

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mock = tokio::spawn(coordinator_spawn_provider(listener, true));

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
        .request("session.create", json!({"name": "worker", "cwd": dir}))
        .await?;
    let project_id = created.session.project_id.clone().expect("project");
    let coordinator_id = loop {
        let projects: eix_core::ProjectList = client.request("project.list", Value::Null).await?;
        if let Some(id) = projects
            .projects
            .iter()
            .find(|project| project.id == project_id)
            .and_then(|project| project.coordinator_id.clone())
        {
            break id;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    };

    // Twice through the same coordinator tool call: the second submission is
    // the same unfinished work, so it must return the first task's id.
    for _ in 0..2 {
        let submitted: SubmitResult = client
            .request(
                "prompt.submit",
                json!({"session_id": coordinator_id, "text": "spawn the rename"}),
            )
            .await?;
        loop {
            let notification = client.next_notification().await?;
            if notification.method == "turn.completed"
                && notification.params["turn_id"] == submitted.turn_id.as_str()
            {
                assert!(
                    notification.params["error"].is_null(),
                    "{}",
                    notification.params["error"]
                );
                break;
            }
        }
    }

    let listed: eix_core::TaskList = client
        .request("task.list", json!({"project_id": project_id}))
        .await?;
    assert_eq!(listed.tasks.len(), 1, "{:?}", listed.tasks);
    assert_eq!(listed.tasks[0].state, eix_core::TaskState::Running);
    assert_eq!(listed.tasks[0].title, "rename the coordinator session");
    // A coordinator runs in Plan by design, but that fence covers its own
    // read-only tool face, not the work it routes. A task created without an
    // explicit mode must be Full, or the worker would be blocked from writing.
    assert_eq!(listed.tasks[0].mode, eix_core::SessionMode::Full);
    assert_eq!(listed.tasks[0].mode_source, eix_core::ModeSource::Default);

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn spawn_task_without_a_worker_does_not_persist_a_task() -> anyhow::Result<()> {
    run_test(
        "spawn_task_without_a_worker_does_not_persist_a_task",
        spawn_task_without_a_worker_does_not_persist_a_task_body(),
    )
    .await
}

async fn spawn_task_without_a_worker_does_not_persist_a_task_body() -> anyhow::Result<()> {
    let dir = temp_dir("project-spawn-no-worker");
    std::fs::create_dir_all(&dir)?;

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mock = tokio::spawn(coordinator_spawn_provider(listener, false));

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
        .request("session.create", json!({"name": "worker", "cwd": dir}))
        .await?;
    let worker_id = created.session.id.clone();
    let project_id = created.session.project_id.clone().expect("project");
    let coordinator_id = loop {
        let projects: eix_core::ProjectList = client.request("project.list", Value::Null).await?;
        if let Some(id) = projects
            .projects
            .iter()
            .find(|project| project.id == project_id)
            .and_then(|project| project.coordinator_id.clone())
        {
            break id;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    };
    // Remove the only worker: the project now has a coordinator but nowhere to
    // dispatch, which must be refused before anything is written.
    client
        .request::<Value>("session.delete", json!({"session_id": worker_id}))
        .await?;

    let submitted: SubmitResult = client
        .request(
            "prompt.submit",
            json!({"session_id": coordinator_id, "text": "spawn the rename"}),
        )
        .await?;
    loop {
        let notification = client.next_notification().await?;
        if notification.method == "turn.completed"
            && notification.params["turn_id"] == submitted.turn_id.as_str()
        {
            break;
        }
    }

    let listed: eix_core::TaskList = client
        .request("task.list", json!({"project_id": project_id}))
        .await?;
    assert!(listed.tasks.is_empty(), "{:?}", listed.tasks);

    let attached: AttachResult = client
        .request(
            "session.attach",
            json!({"session_id": coordinator_id, "tail": 50}),
        )
        .await?;
    let rejected = attached.events.iter().any(|event| {
        event.kind == EventKind::ToolResult
            && event
                .payload
                .get("output")
                .and_then(Value::as_str)
                .is_some_and(|output| output.contains("\"code\":\"no_worker\""))
    });
    assert!(
        rejected,
        "missing a coded no_worker result: {:?}",
        attached.events
    );

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn the_dispatcher_drains_queued_work_without_a_coordinator_turn() -> anyhow::Result<()> {
    run_test(
        "the_dispatcher_drains_queued_work_without_a_coordinator_turn",
        the_dispatcher_drains_queued_work_without_a_coordinator_turn_body(),
    )
    .await
}

async fn the_dispatcher_drains_queued_work_without_a_coordinator_turn_body() -> anyhow::Result<()> {
    let dir = temp_dir("project-auto-dispatch");
    std::fs::create_dir_all(&dir)?;

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mock = tokio::spawn(finished_work_provider(listener));

    let mut config = Config::default();
    config.default_provider_mut().base_url = format!("http://{addr}/v1");
    config.default_provider_mut().model = "mock-model".to_string();
    config.default_provider_mut().api_key = None;
    config.provider_runtime.timeout_secs = 30;
    // The point of the test: no periodic board report may be what advances the
    // queue.

    let socket = dir.join("eix.sock");
    let daemon = TempDaemon::spawn(
        eixd::run(config, socket.clone(), dir.join("data")),
        socket.clone(),
    );
    let mut client = connect(&socket).await?;

    let created: SessionResult = client
        .request("session.create", json!({"name": "worker", "cwd": dir}))
        .await?;
    let project_id = created.session.project_id.clone().expect("project");
    let coordinator_id = loop {
        let projects: eix_core::ProjectList = client.request("project.list", Value::Null).await?;
        if let Some(id) = projects
            .projects
            .iter()
            .find(|project| project.id == project_id)
            .and_then(|project| project.coordinator_id.clone())
        {
            break id;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    };

    // Same write set: the second task must wait for the first lease, then run
    // on its own once that lease is released.
    for title in ["first write", "second write"] {
        let _: eix_core::TaskResult = client
            .request(
                "task.create",
                json!({
                    "project_id": project_id,
                    "title": title,
                    "write_set": [{"path": "src/api.rs"}],
                    "auto_dispatch": true,
                }),
            )
            .await?;
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    let tasks = loop {
        let listed: eix_core::TaskList = client
            .request("task.list", json!({"project_id": project_id}))
            .await?;
        if listed
            .tasks
            .iter()
            .all(|task| task.state == eix_core::TaskState::Done)
            && listed.tasks.len() == 2
        {
            break listed;
        }
        if tokio::time::Instant::now() > deadline {
            anyhow::bail!("queued task never drained: {:?}", listed.tasks);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    for task in &tasks.tasks {
        assert!(
            task.result_summary
                .as_deref()
                .is_some_and(|summary| summary.contains("worker finished")),
            "missing worker result: {:?}",
            task
        );
    }

    // Completion must wake the coordinator even though the report loop is off.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let attached: AttachResult = client
            .request(
                "session.attach",
                json!({"session_id": coordinator_id, "tail": 100}),
            )
            .await?;
        let notified = attached.events.iter().any(|event| {
            event.kind == EventKind::Integration
                && event.payload["text"]
                    .as_str()
                    .is_some_and(|text| text.contains("task finished:"))
        });
        if notified {
            break;
        }
        if tokio::time::Instant::now() > deadline {
            anyhow::bail!("coordinator was never told the task finished");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

/// Placement steers, it does not reserve: disjoint work runs on a second
/// worker, and overlapping work queues on the worker that already holds the
/// conflict instead of blocking the project.
#[tokio::test]
async fn disjoint_tasks_take_different_workers_and_overlapping_ones_queue_together(
) -> anyhow::Result<()> {
    run_test(
        "disjoint_tasks_take_different_workers_and_overlapping_ones_queue_together",
        disjoint_tasks_take_different_workers_and_overlapping_ones_queue_together_body(),
    )
    .await
}

async fn disjoint_tasks_take_different_workers_and_overlapping_ones_queue_together_body(
) -> anyhow::Result<()> {
    let dir = temp_dir("project-tasks");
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
        .request("session.create", json!({"name": "worker", "cwd": dir}))
        .await?;
    let worker_id = created.session.id.clone();
    let project_id = created.session.project_id.clone().expect("project");

    let first: eix_core::TaskResult = client
        .request(
            "task.create",
            json!({
                "project_id": project_id,
                "title": "edit api.rs",
                "write_set": [{"path": "src/api.rs"}],
            }),
        )
        .await?;
    assert_eq!(first.task.state, eix_core::TaskState::Queued);

    // Same path, so it must wait for the first task's lease.
    let second: eix_core::TaskResult = client
        .request(
            "task.create",
            json!({
                "project_id": project_id,
                "title": "edit api.rs again",
                "write_set": [{"path": "src/api.rs"}],
            }),
        )
        .await?;

    // A different file is free to run at the same time.
    let third: eix_core::TaskResult = client
        .request(
            "task.create",
            json!({
                "project_id": project_id,
                "title": "edit docs.rs",
                "write_set": [{"path": "src/docs.rs"}],
            }),
        )
        .await?;

    let assigned: eix_core::TaskResult = client
        .request("task.assign", json!({"task_id": first.task.id}))
        .await?;
    assert_eq!(assigned.task.state, eix_core::TaskState::Running);
    // The coordinator is never a target: this is the worker session.
    assert_eq!(
        assigned.task.session_id.as_deref(),
        Some(worker_id.as_str())
    );

    let listed: eix_core::TaskList = client
        .request("task.list", json!({"project_id": project_id}))
        .await?;
    assert_eq!(listed.tasks.len(), 3);
    // No whole-task reservation: a lock exists only while a file is written.
    assert!(
        listed.leases.is_empty(),
        "dispatch must not reserve paths for the task's lifetime: {:?}",
        listed.leases
    );

    // Overlapping work queues on the worker that runs the conflicting task, so
    // the pair executes in order on one session instead of blocking the project.
    let waiting: eix_core::TaskResult = client
        .request("task.assign", json!({"task_id": second.task.id}))
        .await?;
    assert_eq!(
        waiting.task.session_id.as_deref(),
        Some(worker_id.as_str()),
        "an overlapping task must queue on the conflicting worker: {:?}",
        waiting.task
    );

    // Disjoint work goes to a different worker and runs beside it.
    let parallel: eix_core::TaskResult = client
        .request("task.assign", json!({"task_id": third.task.id}))
        .await?;
    assert_eq!(parallel.task.state, eix_core::TaskState::Running);
    assert_ne!(
        parallel.task.session_id.as_deref(),
        Some(worker_id.as_str()),
        "a disjoint task must run on a different worker: {:?}",
        parallel.task
    );

    // Cancelling the first task clears the conflict it held for the queued one.
    let cancelled: eix_core::TaskResult = client
        .request("task.cancel", json!({"task_id": first.task.id}))
        .await?;
    assert_eq!(cancelled.task.state, eix_core::TaskState::Cancelled);

    // The overlapping task never became `running` without a turn to finish it:
    // it waits as `queued`, already pointing at the worker that must run it.
    let listed: eix_core::TaskList = client
        .request("task.list", json!({"project_id": project_id}))
        .await?;
    let waiting_row = listed
        .tasks
        .iter()
        .find(|row| row.id == second.task.id)
        .expect("the queued task is still on the board");
    assert_eq!(
        waiting_row.state,
        eix_core::TaskState::Queued,
        "an overlapping task waits as queued, never as a turn-less running row: {waiting_row:?}"
    );
    assert_eq!(
        waiting_row.session_id.as_deref(),
        Some(worker_id.as_str()),
        "the queued task still points at the worker it must follow: {waiting_row:?}"
    );

    // A finished task cannot be assigned again.
    assert_eq!(
        client
            .request_error("task.assign", json!({"task_id": cancelled.task.id}))
            .await?,
        "invalid_state"
    );

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn routing_prefers_the_session_that_edited_the_path_before() -> anyhow::Result<()> {
    run_test(
        "routing_prefers_the_session_that_edited_the_path_before",
        routing_prefers_the_session_that_edited_the_path_before_body(),
    )
    .await
}

async fn routing_prefers_the_session_that_edited_the_path_before_body() -> anyhow::Result<()> {
    let dir = temp_dir("route-affinity");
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

    let socket = dir.join("eix.sock");
    let daemon = TempDaemon::spawn(
        eixd::run(config, socket.clone(), dir.join("data")),
        socket.clone(),
    );
    let mut client = connect(&socket).await?;

    // Two idle workers in the same project; only "alpha" touches the file.
    let alpha: SessionResult = client
        .request("session.create", json!({"name": "alpha", "cwd": dir}))
        .await?;
    let beta: SessionResult = client
        .request("session.create", json!({"name": "beta", "cwd": dir}))
        .await?;
    let project_id = alpha.session.project_id.clone().expect("project");

    let submitted: SubmitResult = client
        .request(
            "prompt.submit",
            json!({"session_id": alpha.session.id, "text": "write out.txt"}),
        )
        .await?;
    loop {
        let notification = client.next_notification().await?;
        if notification.method == "turn.completed"
            && notification.params["turn_id"] == submitted.turn_id.as_str()
        {
            assert!(notification.params["error"].is_null());
            break;
        }
    }
    assert_eq!(std::fs::read_to_string(dir.join("out.txt"))?, "hello");

    let task: eix_core::TaskResult = client
        .request(
            "task.create",
            json!({
                "project_id": project_id,
                "title": "edit out.txt",
                "write_set": [{"path": "out.txt"}],
            }),
        )
        .await?;
    let assigned: eix_core::TaskResult = client
        .request("task.assign", json!({"task_id": task.task.id}))
        .await?;

    // Both workers are idle, so affinity decides: the session that already
    // edited this path does not have to rediscover the file.
    assert_eq!(
        assigned.task.session_id.as_deref(),
        Some(alpha.session.id.as_str()),
        "expected the previous owner of out.txt, got {:?}",
        assigned.task.session_id
    );
    assert_ne!(
        assigned.task.session_id.as_deref(),
        Some(beta.session.id.as_str())
    );

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn a_disjoint_task_runs_beside_a_busy_worker_in_the_same_directory() -> anyhow::Result<()> {
    run_test(
        "a_disjoint_task_runs_beside_a_busy_worker_in_the_same_directory",
        a_disjoint_task_runs_beside_a_busy_worker_in_the_same_directory_body(),
    )
    .await
}

async fn a_disjoint_task_runs_beside_a_busy_worker_in_the_same_directory_body() -> anyhow::Result<()>
{
    // No side branch, so the coordinator and the user can see the result where
    // the project lives.
    let (worktree, cwd, dir) = disjoint_task_companion().await?;
    assert!(
        worktree.is_none(),
        "a task companion must not get an implicit worktree"
    );
    assert!(
        !cwd.to_string_lossy().contains(".worktrees"),
        "the companion must run in the project directory: {}",
        cwd.display()
    );
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn assigning_a_task_runs_a_turn_and_finishes_it() -> anyhow::Result<()> {
    run_test(
        "assigning_a_task_runs_a_turn_and_finishes_it",
        assigning_a_task_runs_a_turn_and_finishes_it_body(),
    )
    .await
}

async fn assigning_a_task_runs_a_turn_and_finishes_it_body() -> anyhow::Result<()> {
    let dir = temp_dir("task-dispatch");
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
        .request("session.create", json!({"name": "worker", "cwd": dir}))
        .await?;
    let worker_id = created.session.id.clone();
    let project_id = created.session.project_id.clone().expect("project");

    let task: eix_core::TaskResult = client
        .request(
            "task.create",
            json!({
                "project_id": project_id,
                "title": "write the greeting",
                "body": "Change the greeting to hello.",
                "write_set": [{"path": "greeting.txt"}],
                "commands": ["cargo test -p eixd"],
            }),
        )
        .await?;
    let assigned: eix_core::TaskResult = client
        .request("task.assign", json!({"task_id": task.task.id}))
        .await?;
    assert_eq!(assigned.task.state, eix_core::TaskState::Running);
    assert_eq!(
        assigned.task.session_id.as_deref(),
        Some(worker_id.as_str())
    );

    // A dispatch that only changed rows would leave nothing running, so the
    // turn must actually start and the task must finish with it.
    loop {
        let notification = client.next_notification().await?;
        if notification.method == "turn.completed"
            && notification.params["session_id"] == worker_id.as_str()
        {
            assert!(notification.params["error"].is_null());
            break;
        }
    }

    let listed: eix_core::TaskList = client
        .request("task.list", json!({"project_id": project_id}))
        .await?;
    let row = listed
        .tasks
        .iter()
        .find(|row| row.id == task.task.id)
        .expect("task row");
    assert_eq!(row.state, eix_core::TaskState::Done, "{row:?}");
    assert!(row.finished_at.is_some());
    assert!(
        listed.leases.is_empty(),
        "a finished task must release its leases: {:?}",
        listed.leases
    );

    // The task body and its routed paths reached the model, so the work was
    // handed over rather than merely recorded.
    let prompt = bodies.lock().await.join("\n");
    assert!(
        prompt.contains("Change the greeting to hello."),
        "task body missing"
    );
    assert!(prompt.contains("greeting.txt"), "write set missing");
    assert!(
        prompt.contains("Verification commands:")
            && prompt.contains("cargo test -p eixd")
            && prompt.contains("exit status")
            && prompt.contains("Work end-to-end"),
        "verification contract missing: {prompt}"
    );
    assert!(
        prompt.contains("Project task: write the greeting"),
        "task prompt missing"
    );

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn a_task_waits_for_its_dependency_and_opens_when_it_is_done() -> anyhow::Result<()> {
    run_test(
        "a_task_waits_for_its_dependency_and_opens_when_it_is_done",
        a_task_waits_for_its_dependency_and_opens_when_it_is_done_body(),
    )
    .await
}

async fn a_task_waits_for_its_dependency_and_opens_when_it_is_done_body() -> anyhow::Result<()> {
    let dir = temp_dir("task-depends-on");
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
        .request("session.create", json!({"name": "worker", "cwd": dir}))
        .await?;
    let project_id = created.session.project_id.clone().expect("project");

    let first: eix_core::TaskResult = client
        .request(
            "task.create",
            json!({
                "project_id": project_id,
                "title": "add the base",
                "body": "Create a.txt.",
                "write_set": [{"path": "a.txt"}],
            }),
        )
        .await?;
    let second: eix_core::TaskResult = client
        .request(
            "task.create",
            json!({
                "project_id": project_id,
                "title": "build on the base",
                "body": "Create b.txt after a.txt exists.",
                "write_set": [{"path": "b.txt"}],
                "depends_on": [first.task.id],
            }),
        )
        .await?;

    // The dependency is a hard gate even though a worker and the paths are free.
    let blocked: eix_core::TaskResult = client
        .request("task.assign", json!({"task_id": second.task.id}))
        .await?;
    assert_eq!(blocked.task.state, eix_core::TaskState::Queued);
    assert!(
        blocked
            .task
            .blocked_reason
            .as_deref()
            .is_some_and(|reason| reason.contains("waiting on")),
        "{:?}",
        blocked.task.blocked_reason
    );

    let assigned: eix_core::TaskResult = client
        .request("task.assign", json!({"task_id": first.task.id}))
        .await?;
    assert_eq!(assigned.task.state, eix_core::TaskState::Running);
    wait_for_task_state(
        &mut client,
        &project_id,
        &first.task.id,
        eix_core::TaskState::Done,
    )
    .await?;

    // The gate now opens and the waiting task dispatches.
    let opened: eix_core::TaskResult = client
        .request("task.assign", json!({"task_id": second.task.id}))
        .await?;
    assert_eq!(
        opened.task.state,
        eix_core::TaskState::Running,
        "{opened:?}"
    );
    let done = wait_for_task_state(
        &mut client,
        &project_id,
        &second.task.id,
        eix_core::TaskState::Done,
    )
    .await?;
    assert!(
        done.blocked_reason.is_none(),
        "the stale wait note must clear when the gate opens: {done:?}"
    );

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn a_finished_batch_relays_every_task() -> anyhow::Result<()> {
    run_test(
        "a_finished_batch_relays_every_task",
        a_finished_batch_relays_every_task_body(),
    )
    .await
}

async fn a_finished_batch_relays_every_task_body() -> anyhow::Result<()> {
    let dir = temp_dir("coordinator-one-wake");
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
        .request("session.create", json!({"name": "worker", "cwd": dir}))
        .await?;
    let project_id = created.session.project_id.clone().expect("project");
    let projects: eix_core::ProjectList = client.request("project.list", Value::Null).await?;
    let coordinator_id = projects
        .projects
        .iter()
        .find(|project| project.id == project_id)
        .and_then(|project| project.coordinator_id.clone())
        .expect("coordinator");

    let mut tasks = Vec::new();
    for (title, path) in [("write a", "a.txt"), ("write b", "b.txt")] {
        let task: eix_core::TaskResult = client
            .request(
                "task.create",
                json!({
                    "project_id": project_id,
                    "title": title,
                    "body": "Write the file.",
                    "write_set": [{"path": path}],
                    "auto_dispatch": true,
                }),
            )
            .await?;
        tasks.push(task.task.id);
    }
    for id in &tasks {
        wait_for_task_state(&mut client, &project_id, id, eix_core::TaskState::Done).await?;
    }

    // Each task is relayed as it finishes, so the coordinator hears about the
    // work instead of waiting for the whole batch to settle.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(!remaining.is_zero(), "coordinator was never woken");
        let notification = tokio::time::timeout(remaining, client.next_notification()).await??;
        if notification.method == "turn.completed"
            && notification.params["session_id"] == coordinator_id.as_str()
        {
            break;
        }
    }

    let attached: AttachResult = client
        .request(
            "session.attach",
            json!({"session_id": coordinator_id, "tail": 200}),
        )
        .await?;
    let wakes: Vec<String> = attached
        .events
        .iter()
        .filter(|event| event.kind == EventKind::UserMessage)
        .filter_map(|event| {
            serde_json::from_value::<eix_core::UserMessagePayload>(event.payload.clone())
                .ok()
                .map(|payload| payload.text)
        })
        .filter(|text| text.contains("Finished work follows"))
        .collect();
    // One wake per finished task, or one wake listing each separately; either
    // way no report collapses into an undifferentiated blob.
    assert!(!wakes.is_empty(), "the finished tasks were never relayed");
    let relayed = wakes.join("\n");
    assert!(
        relayed.contains("write a") && relayed.contains("write b"),
        "the wake prompts must carry every finished task: {wakes:?}"
    );
    assert!(
        relayed.contains("mode full"),
        "each task header must state the worker's resolved mode: {wakes:?}"
    );
    for wake in &wakes {
        assert!(
            wake.contains("one summary per task"),
            "each relay must ask for one summary per task: {wake}"
        );
        assert!(
            wake.contains("do not inspect the repository")
                && wake.contains("Do not call `list_tasks`"),
            "the wake prompt must forbid re-checking: {wake}"
        );
        assert!(
            wake.contains("![short caption](relative/path.png)"),
            "the wake prompt must tell the coordinator to relay an image: {wake}"
        );
    }

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

/// The report wakes a coordinator has recorded, in delivery order.
fn finishes(attached: AttachResult) -> Vec<String> {
    attached
        .events
        .iter()
        .filter(|event| event.kind == EventKind::UserMessage)
        .filter_map(|event| {
            serde_json::from_value::<eix_core::UserMessagePayload>(event.payload.clone())
                .ok()
                .map(|payload| payload.text)
        })
        .filter(|text| text.contains("Finished work follows"))
        .collect()
}

/// Each task is relayed as it settles: the first report arrives while a second
/// task is still queued, and the second task's report arrives on its own later
/// without repeating the first.
#[tokio::test]
async fn a_finished_task_is_relayed_while_another_is_still_queued() -> anyhow::Result<()> {
    run_test(
        "a_finished_task_is_relayed_while_another_is_still_queued",
        a_finished_task_is_relayed_while_another_is_still_queued_body(),
    )
    .await
}

async fn a_finished_task_is_relayed_while_another_is_still_queued_body() -> anyhow::Result<()> {
    let dir = temp_dir("coordinator-relay-when-drained");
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
        .request("session.create", json!({"name": "worker", "cwd": dir}))
        .await?;
    let project_id = created.session.project_id.clone().expect("project");
    let projects: eix_core::ProjectList = client.request("project.list", Value::Null).await?;
    let coordinator_id = projects
        .projects
        .iter()
        .find(|project| project.id == project_id)
        .and_then(|project| project.coordinator_id.clone())
        .expect("coordinator");

    // A task parked on the board keeps it from draining while the first task
    // finishes. `auto_dispatch: false` leaves it Queued until it is assigned.
    let second: eix_core::TaskResult = client
        .request(
            "task.create",
            json!({
                "project_id": project_id,
                "title": "finishes second",
                "body": "Write the file.",
                "write_set": [{"path": "b.txt"}],
                "auto_dispatch": false,
            }),
        )
        .await?;

    let first: eix_core::TaskResult = client
        .request(
            "task.create",
            json!({
                "project_id": project_id,
                "title": "finishes first",
                "body": "Write the file.",
                "write_set": [{"path": "a.txt"}],
                "auto_dispatch": true,
            }),
        )
        .await?;
    wait_for_task_state(
        &mut client,
        &project_id,
        &first.task.id,
        eix_core::TaskState::Done,
    )
    .await?;

    // The second task is still queued, and that must not hold the first report
    // back: the coordinator summarizes "finishes first" now.
    let first_wake = wait_for_turn_completed(&mut client, &coordinator_id).await?;
    assert!(first_wake["error"].is_null(), "{first_wake}");
    let attached: AttachResult = client
        .request(
            "session.attach",
            json!({"session_id": coordinator_id, "tail": 200}),
        )
        .await?;
    let wakes: Vec<String> = finishes(attached);
    assert_eq!(
        wakes.len(),
        1,
        "one report while the other task is still queued: {wakes:?}"
    );
    assert!(
        wakes[0].contains("finishes first"),
        "the settled task must be relayed: {}",
        wakes[0]
    );
    assert!(
        !wakes[0].contains("finishes second"),
        "a queued task has no report yet: {}",
        wakes[0]
    );

    // The queued task runs and finishes later. It is reported on its own, and
    // the first report is not repeated.
    let assigned: eix_core::TaskResult = client
        .request("task.assign", json!({"task_id": second.task.id}))
        .await?;
    assert_eq!(
        assigned.task.state,
        eix_core::TaskState::Running,
        "{assigned:?}"
    );
    wait_for_task_state(
        &mut client,
        &project_id,
        &second.task.id,
        eix_core::TaskState::Done,
    )
    .await?;
    let second_wake = wait_for_turn_completed(&mut client, &coordinator_id).await?;
    assert!(second_wake["error"].is_null(), "{second_wake}");

    let attached: AttachResult = client
        .request(
            "session.attach",
            json!({"session_id": coordinator_id, "tail": 200}),
        )
        .await?;
    let wakes = finishes(attached);
    assert_eq!(wakes.len(), 2, "one wake per settled task: {wakes:?}");
    assert!(
        wakes[1].contains("finishes second"),
        "the second task must be relayed when it settles: {}",
        wakes[1]
    );
    assert!(
        !wakes[1].contains("finishes first"),
        "an already-relayed report must not repeat: {}",
        wakes[1]
    );

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn a_finished_report_turn_cannot_spawn_a_verification_task() -> anyhow::Result<()> {
    run_test(
        "a_finished_report_turn_cannot_spawn_a_verification_task",
        a_finished_report_turn_cannot_spawn_a_verification_task_body(),
    )
    .await
}

async fn a_finished_report_turn_cannot_spawn_a_verification_task_body() -> anyhow::Result<()> {
    let dir = temp_dir("coordinator-report-only");
    std::fs::create_dir_all(&dir)?;

    let bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mock = tokio::spawn(coordinator_tries_to_verify_provider(
        listener,
        Arc::clone(&bodies),
    ));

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
        .request("session.create", json!({"name": "worker", "cwd": dir}))
        .await?;
    let project_id = created.session.project_id.clone().expect("project");
    let projects: eix_core::ProjectList = client.request("project.list", Value::Null).await?;
    let coordinator_id = projects
        .projects
        .iter()
        .find(|project| project.id == project_id)
        .and_then(|project| project.coordinator_id.clone())
        .expect("coordinator");

    let task: eix_core::TaskResult = client
        .request(
            "task.create",
            json!({
                "project_id": project_id,
                "title": "write it",
                "body": "Write the file.",
                "write_set": [{"path": "a.txt"}],
                "auto_dispatch": true,
            }),
        )
        .await?;
    wait_for_task_state(
        &mut client,
        &project_id,
        &task.task.id,
        eix_core::TaskState::Done,
    )
    .await?;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(!remaining.is_zero(), "coordinator was never woken");
        let notification = tokio::time::timeout(remaining, client.next_notification()).await??;
        if notification.method == "turn.completed"
            && notification.params["session_id"] == coordinator_id.as_str()
        {
            break;
        }
    }

    let attached: AttachResult = client
        .request(
            "session.attach",
            json!({"session_id": coordinator_id, "tail": 200}),
        )
        .await?;
    let refusal = attached
        .events
        .iter()
        .find(|event| {
            event.kind == EventKind::ToolResult
                && event.payload["tool"] == "spawn_task"
                && event.payload["denied"] == true
        })
        .unwrap_or_else(|| panic!("spawn_task was not refused: {:#?}", attached.events));
    assert!(
        refusal.payload["output"]
            .as_str()
            .unwrap_or_default()
            .contains("started automatically to report work"),
        "refusal was: {}",
        refusal.payload
    );
    assert!(
        bodies
            .lock()
            .await
            .iter()
            .any(|body| body.contains("Finished work follows")),
        "the wake prompt must carry the finished report"
    );

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn a_steered_message_lifts_report_only_for_the_coordinator() -> anyhow::Result<()> {
    run_test(
        "a_steered_message_lifts_report_only_for_the_coordinator",
        a_steered_message_lifts_report_only_for_the_coordinator_body(),
    )
    .await
}

async fn a_steered_message_lifts_report_only_for_the_coordinator_body() -> anyhow::Result<()> {
    let dir = temp_dir("coordinator-steered-report");
    std::fs::create_dir_all(&dir)?;

    let bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mock = tokio::spawn(coordinator_steered_report_provider(
        listener,
        Arc::clone(&bodies),
    ));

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
        .request("session.create", json!({"name": "worker", "cwd": dir}))
        .await?;
    let project_id = created.session.project_id.clone().expect("project");
    let projects: eix_core::ProjectList = client.request("project.list", Value::Null).await?;
    let coordinator_id = projects
        .projects
        .iter()
        .find(|project| project.id == project_id)
        .and_then(|project| project.coordinator_id.clone())
        .expect("coordinator");

    let task: eix_core::TaskResult = client
        .request(
            "task.create",
            json!({
                "project_id": project_id,
                "title": "write it",
                "body": "Write the file.",
                "write_set": [{"path": "a.txt"}],
                "auto_dispatch": true,
            }),
        )
        .await?;
    wait_for_task_state(
        &mut client,
        &project_id,
        &task.task.id,
        eix_core::TaskState::Done,
    )
    .await?;

    // Wait for the coordinator's automatic report turn, then steer it while it
    // is still answering.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(!remaining.is_zero(), "coordinator was never woken");
        let notification = tokio::time::timeout(remaining, client.next_notification()).await??;
        if notification.method == "turn.started"
            && notification.params["session_id"] == coordinator_id.as_str()
        {
            break;
        }
    }
    let steered: SubmitResult = client
        .request(
            "prompt.submit",
            json!({
                "session_id": coordinator_id,
                "text": "please check the board now",
            }),
        )
        .await?;
    assert!(
        steered.queued,
        "the message should join the running report turn"
    );

    let mut saw_queued = false;
    let mut saw_steered = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(!remaining.is_zero(), "the coordinator turn never completed");
        let notification = tokio::time::timeout(remaining, client.next_notification()).await??;
        match notification.method.as_str() {
            "prompt.queued" if notification.params["session_id"] == coordinator_id.as_str() => {
                saw_queued = true;
                assert_eq!(notification.params["steering"], true);
            }
            "prompt.steered" if notification.params["session_id"] == coordinator_id.as_str() => {
                saw_steered = true;
                assert_eq!(notification.params["count"], 1);
            }
            "turn.completed" if notification.params["session_id"] == coordinator_id.as_str() => {
                break;
            }
            _ => {}
        }
    }
    assert!(saw_queued, "prompt.queued was not emitted");
    assert!(saw_steered, "prompt.steered was not emitted");

    let attached: AttachResult = client
        .request(
            "session.attach",
            json!({"session_id": coordinator_id, "tail": 200}),
        )
        .await?;
    assert!(
        user_texts(&attached)
            .iter()
            .any(|text| text == "please check the board now"),
        "the steered message must appear in the transcript: {:#?}",
        attached.events
    );
    let board_reads: Vec<_> = attached
        .events
        .iter()
        .filter(|event| {
            event.kind == EventKind::ToolResult && event.payload["tool"] == "list_tasks"
        })
        .collect();
    assert!(
        !board_reads.is_empty(),
        "the steered turn did not call list_tasks: {:#?}",
        attached.events
    );
    assert!(
        board_reads
            .iter()
            .all(|event| event.payload["denied"] == false),
        "list_tasks was still refused as report-only: {:#?}",
        attached.events
    );
    assert!(
        attached.events.iter().any(|event| {
            event.kind == EventKind::AssistantMessage
                && event.payload["text"] == "acting on the request"
        }),
        "the coordinator did not act on the steered message: {:#?}",
        attached.events
    );
    assert!(
        bodies
            .lock()
            .await
            .iter()
            .any(|body| body.contains("report-only restriction is lifted")),
        "the steered round must be told the report-only restriction is lifted"
    );

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn a_report_finishing_during_the_coordinator_turn_is_replayed_after_it() -> anyhow::Result<()>
{
    run_test(
        "a_report_finishing_during_the_coordinator_turn_is_replayed_after_it",
        a_report_finishing_during_the_coordinator_turn_is_replayed_after_it_body(),
    )
    .await
}

async fn a_report_finishing_during_the_coordinator_turn_is_replayed_after_it_body(
) -> anyhow::Result<()> {
    let dir = temp_dir("coordinator-pending-report");
    std::fs::create_dir_all(&dir)?;

    let bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mock = tokio::spawn(slow_coordinator_provider(listener, Arc::clone(&bodies)));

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
        .request("session.create", json!({"name": "worker", "cwd": dir}))
        .await?;
    let project_id = created.session.project_id.clone().expect("project");
    let projects: eix_core::ProjectList = client.request("project.list", Value::Null).await?;
    let coordinator_id = projects
        .projects
        .iter()
        .find(|project| project.id == project_id)
        .and_then(|project| project.coordinator_id.clone())
        .expect("coordinator");

    // Start a user turn, then finish a task while that turn is still running.
    let _user: SubmitResult = client
        .request(
            "prompt.submit",
            json!({"session_id": coordinator_id, "text": "how is it going?"}),
        )
        .await?;
    let task: eix_core::TaskResult = client
        .request(
            "task.create",
            json!({
                "project_id": project_id,
                "title": "write while busy",
                "body": "Write the file.",
                "write_set": [{"path": "a.txt"}],
                "auto_dispatch": true,
            }),
        )
        .await?;
    wait_for_task_state(
        &mut client,
        &project_id,
        &task.task.id,
        eix_core::TaskState::Done,
    )
    .await?;

    // The user turn ends; the parked report is then replayed, not dropped.
    wait_for_turn_completed(&mut client, &coordinator_id).await?;
    wait_for_turn_completed(&mut client, &coordinator_id).await?;

    let attached: AttachResult = client
        .request(
            "session.attach",
            json!({"session_id": coordinator_id, "tail": 200}),
        )
        .await?;
    assert!(
        attached.events.iter().any(|event| {
            event.kind == EventKind::UserMessage
                && serde_json::from_value::<eix_core::UserMessagePayload>(event.payload.clone())
                    .is_ok_and(|payload| payload.text.contains("Finished work follows"))
        }),
        "the parked report must be delivered after the user turn: {:#?}",
        attached.events
    );
    assert!(
        bodies
            .lock()
            .await
            .iter()
            .any(|body| body.contains("Finished work follows")),
        "the wake prompt must carry the finished report"
    );

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn a_worker_approval_is_answered_from_the_coordinator() -> anyhow::Result<()> {
    run_test(
        "a_worker_approval_is_answered_from_the_coordinator",
        a_worker_approval_is_answered_from_the_coordinator_body(),
    )
    .await
}

async fn a_worker_approval_is_answered_from_the_coordinator_body() -> anyhow::Result<()> {
    let dir = temp_dir("coordinator-relay-approval");
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join("a.txt"), "delete me\n")?;

    let bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mock = tokio::spawn(coordinator_relays_card_provider(
        listener,
        Arc::clone(&bodies),
        WorkerCard::Approval,
    ));

    let mut config = Config::default();
    config.default_provider_mut().base_url = format!("http://{addr}/v1");
    config.default_provider_mut().model = "mock-model".to_string();
    config.default_provider_mut().api_key = None;
    config.provider_runtime.timeout_secs = 30;
    // `rm` asks for approval in Build mode and must be allowed to run once the
    // coordinator forwards the answer.
    config.tools.sandbox = eix_core::SandboxMode::Off;
    config.context.instructions_files = Vec::new();
    config.context.workspace_summary = false;
    config.context.auto_compact = false;

    let socket = dir.join("eix.sock");
    let daemon = TempDaemon::spawn(
        eixd::run(config, socket.clone(), dir.join("data")),
        socket.clone(),
    );
    let mut client = connect(&socket).await?;

    let created: SessionResult = client
        .request("session.create", json!({"name": "worker", "cwd": dir}))
        .await?;
    let project_id = created.session.project_id.clone().expect("project");

    let task: eix_core::TaskResult = client
        .request(
            "task.create",
            json!({
                "project_id": project_id,
                "title": "remove the file",
                "body": "Remove a.txt.",
                "write_set": [{"path": "a.txt"}],
                "mode": "build",
                "auto_dispatch": true,
            }),
        )
        .await?;
    let done = wait_for_task_state(
        &mut client,
        &project_id,
        &task.task.id,
        eix_core::TaskState::Done,
    )
    .await?;

    let worker_id = done.session_id.clone().expect("worker session");
    let attached: AttachResult = client
        .request(
            "session.attach",
            json!({"session_id": worker_id, "tail": 400}),
        )
        .await?;
    let resolved = attached
        .events
        .iter()
        .filter(|event| event.kind == EventKind::ApprovalResolved)
        .filter_map(|event| {
            serde_json::from_value::<eix_core::ApprovalResolvedPayload>(event.payload.clone()).ok()
        })
        .find(|payload| payload.decision == "approve");
    assert!(
        resolved.is_some(),
        "the coordinator's answer must resolve the worker's approval: {:#?}",
        attached.events
    );

    let wakes = bodies.lock().await;
    assert!(
        wakes.iter().any(|body| {
            body.contains("Pending cards (a worker is blocked")
                && body.contains("exec_command: rm a.txt")
                && body.contains(&worker_id)
        }),
        "the coordinator wake must carry the exact card"
    );

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn a_worker_question_is_answered_from_the_coordinator() -> anyhow::Result<()> {
    run_test(
        "a_worker_question_is_answered_from_the_coordinator",
        a_worker_question_is_answered_from_the_coordinator_body(),
    )
    .await
}

async fn a_worker_question_is_answered_from_the_coordinator_body() -> anyhow::Result<()> {
    let dir = temp_dir("coordinator-relay-question");
    std::fs::create_dir_all(&dir)?;

    let bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mock = tokio::spawn(coordinator_relays_card_provider(
        listener,
        Arc::clone(&bodies),
        WorkerCard::Question,
    ));

    let mut config = Config::default();
    config.default_provider_mut().base_url = format!("http://{addr}/v1");
    config.default_provider_mut().model = "mock-model".to_string();
    config.default_provider_mut().api_key = None;
    config.provider_runtime.timeout_secs = 30;
    config.context.instructions_files = Vec::new();
    config.context.workspace_summary = false;
    config.context.auto_compact = false;

    let socket = dir.join("eix.sock");
    let daemon = TempDaemon::spawn(
        eixd::run(config, socket.clone(), dir.join("data")),
        socket.clone(),
    );
    let mut client = connect(&socket).await?;

    let created: SessionResult = client
        .request("session.create", json!({"name": "worker", "cwd": dir}))
        .await?;
    let project_id = created.session.project_id.clone().expect("project");

    let task: eix_core::TaskResult = client
        .request(
            "task.create",
            json!({
                "project_id": project_id,
                "title": "ask first",
                "body": "Ask before writing.",
                "write_set": [{"path": "a.txt"}],
                "auto_dispatch": true,
            }),
        )
        .await?;
    let done = wait_for_task_state(
        &mut client,
        &project_id,
        &task.task.id,
        eix_core::TaskState::Done,
    )
    .await?;

    let worker_id = done.session_id.clone().expect("worker session");
    let attached: AttachResult = client
        .request(
            "session.attach",
            json!({"session_id": worker_id, "tail": 400}),
        )
        .await?;
    let answered = attached
        .events
        .iter()
        .filter(|event| event.kind == EventKind::InputAnswered)
        .filter_map(|event| {
            serde_json::from_value::<eix_core::InputAnsweredPayload>(event.payload.clone()).ok()
        })
        .find(|payload| {
            payload
                .answers
                .get("confirm")
                .is_some_and(|values| values.as_slice() == ["yes"])
        });
    assert!(
        answered.is_some(),
        "the coordinator's answer must unblock the worker's question: {:#?}",
        attached.events
    );

    let wakes = bodies.lock().await;
    assert!(
        wakes.iter().any(|body| {
            body.contains("Pending cards (a worker is blocked")
                && body.contains("Should I continue?")
                && body.contains(&worker_id)
        }),
        "the coordinator wake must carry the question and its options"
    );

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn a_coordinator_cannot_answer_another_projects_card() -> anyhow::Result<()> {
    run_test(
        "a_coordinator_cannot_answer_another_projects_card",
        a_coordinator_cannot_answer_another_projects_card_body(),
    )
    .await
}

async fn a_coordinator_cannot_answer_another_projects_card_body() -> anyhow::Result<()> {
    let dir = temp_dir("coordinator-card-guard");
    let other_dir = dir.join("other");
    std::fs::create_dir_all(&other_dir)?;

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let mock = tokio::spawn(coordinator_card_guard_provider(
        listener,
        Arc::clone(&bodies),
    ));

    let mut config = Config::default();
    config.default_provider_mut().base_url = format!("http://{addr}/v1");
    config.default_provider_mut().model = "mock-model".to_string();
    config.default_provider_mut().api_key = None;
    config.provider_runtime.timeout_secs = 30;
    config.context.instructions_files = Vec::new();
    config.context.workspace_summary = false;
    config.context.auto_compact = false;

    let socket = dir.join("eix.sock");
    let daemon = TempDaemon::spawn(
        eixd::run(config, socket.clone(), dir.join("data")),
        socket.clone(),
    );
    let mut client = connect(&socket).await?;

    let created: SessionResult = client
        .request("session.create", json!({"name": "worker", "cwd": dir}))
        .await?;
    let project_id = created.session.project_id.clone().expect("project");
    let projects: eix_core::ProjectList = client.request("project.list", Value::Null).await?;
    let coordinator_id = projects
        .projects
        .iter()
        .find(|project| project.id == project_id)
        .and_then(|project| project.coordinator_id.clone())
        .expect("coordinator");

    let other: SessionResult = client
        .request("session.create", json!({"name": "other", "cwd": other_dir}))
        .await?;
    assert_ne!(
        other.session.project_id.as_deref(),
        Some(project_id.as_str()),
        "the second session must belong to another project"
    );

    let _submitted: SubmitResult = client
        .request(
            "prompt.submit",
            json!({
                "session_id": coordinator_id,
                "text": format!(
                    "check the guard with {} and {}",
                    coordinator_id, other.session.id
                ),
            }),
        )
        .await?;
    wait_for_turn_completed(&mut client, &coordinator_id).await?;

    let attached: AttachResult = client
        .request(
            "session.attach",
            json!({"session_id": coordinator_id, "tail": 400}),
        )
        .await?;
    let results: Vec<eix_core::ToolResultPayload> = attached
        .events
        .iter()
        .filter(|event| event.kind == EventKind::ToolResult)
        .filter_map(|event| {
            serde_json::from_value::<eix_core::ToolResultPayload>(event.payload.clone()).ok()
        })
        .filter(|payload| payload.tool == "answer_approval")
        .collect();
    assert_eq!(results.len(), 2, "both calls must be refused: {results:#?}");
    assert!(results.iter().all(|payload| !payload.ok), "{results:#?}");
    assert!(
        results
            .iter()
            .any(|payload| payload.output.contains("cannot answer its own card")),
        "{results:#?}"
    );
    assert!(
        results
            .iter()
            .any(|payload| payload.output.contains("does not belong to this project")),
        "{results:#?}"
    );

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn a_patch_outside_the_declared_write_set_is_refused() -> anyhow::Result<()> {
    run_test(
        "a_patch_outside_the_declared_write_set_is_refused",
        a_patch_outside_the_declared_write_set_is_refused_body(),
    )
    .await
}

async fn a_patch_outside_the_declared_write_set_is_refused_body() -> anyhow::Result<()> {
    let dir = temp_dir("task-out-of-scope");
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join("other.txt"), "before")?;
    let target = dir.join("other.txt");

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mock = tokio::spawn(external_patch_provider(
        listener,
        target.to_string_lossy().to_string(),
    ));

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
        .request("session.create", json!({"name": "worker", "cwd": dir}))
        .await?;
    let worker_id = created.session.id.clone();
    let project_id = created.session.project_id.clone().expect("project");

    let task: eix_core::TaskResult = client
        .request(
            "task.create",
            json!({
                "project_id": project_id,
                "title": "edit inside the declared set",
                "body": "Only allowed.txt is in scope.",
                "write_set": [{"path": "allowed.txt"}],
            }),
        )
        .await?;
    let assigned: eix_core::TaskResult = client
        .request("task.assign", json!({"task_id": task.task.id}))
        .await?;
    assert_eq!(assigned.task.state, eix_core::TaskState::Running);

    loop {
        let notification = client.next_notification().await?;
        if notification.method == "turn.completed"
            && notification.params["session_id"] == worker_id.as_str()
        {
            // The guard runs at apply time, so the write never reaches the
            // file and the worker's turn surfaces the refusal instead.
            let error = notification.params["error"].as_str().unwrap_or_default();
            assert!(
                error.contains("cannot write") && error.contains("allowed.txt"),
                "the refusal must name the path and the declared set: {}",
                notification.params["error"]
            );
            assert!(
                error.contains("add that exact path"),
                "turn error was: {}",
                notification.params["error"]
            );
            break;
        }
    }

    assert_eq!(
        std::fs::read_to_string(&target)?,
        "before",
        "an out-of-scope patch must not reach the file"
    );

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn a_running_task_that_outlives_the_timeout_is_cancelled() -> anyhow::Result<()> {
    run_test(
        "a_running_task_that_outlives_the_timeout_is_cancelled",
        a_running_task_that_outlives_the_timeout_is_cancelled_body(),
    )
    .await
}

async fn a_running_task_that_outlives_the_timeout_is_cancelled_body() -> anyhow::Result<()> {
    let dir = temp_dir("task-timeout");
    std::fs::create_dir_all(&dir)?;

    let bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    // Long enough that only the stall guard can end the turn.
    let mock = tokio::spawn(mock_provider_delayed(
        listener,
        Arc::clone(&bodies),
        Duration::from_secs(60),
    ));

    let mut config = Config::default();
    config.default_provider_mut().base_url = format!("http://{addr}/v1");
    config.default_provider_mut().model = "mock-model".to_string();
    config.default_provider_mut().api_key = None;
    config.provider_runtime.timeout_secs = 120;
    config.projects.task_timeout_secs = 1;

    let socket = dir.join("eix.sock");
    let daemon = TempDaemon::spawn(
        eixd::run(config, socket.clone(), dir.join("data")),
        socket.clone(),
    );
    let mut client = connect(&socket).await?;

    let created: SessionResult = client
        .request("session.create", json!({"name": "worker", "cwd": dir}))
        .await?;
    let project_id = created.session.project_id.clone().expect("project");

    let task: eix_core::TaskResult = client
        .request(
            "task.create",
            json!({
                "project_id": project_id,
                "title": "stall",
                "body": "This worker never answers.",
                "write_set": [{"path": "a.txt"}],
            }),
        )
        .await?;
    let assigned: eix_core::TaskResult = client
        .request("task.assign", json!({"task_id": task.task.id}))
        .await?;
    assert_eq!(assigned.task.state, eix_core::TaskState::Running);

    let cancelled = tokio::time::timeout(
        Duration::from_secs(15),
        wait_for_task_state(
            &mut client,
            &project_id,
            &task.task.id,
            eix_core::TaskState::Cancelled,
        ),
    )
    .await
    .expect("the timeout guard must cancel the stalled task")?;
    assert!(cancelled.finished_at.is_some(), "{cancelled:?}");

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn a_worktree_session_reads_the_project_conventions() -> anyhow::Result<()> {
    run_test(
        "a_worktree_session_reads_the_project_conventions",
        a_worktree_session_reads_the_project_conventions_body(),
    )
    .await
}

async fn a_worktree_session_reads_the_project_conventions_body() -> anyhow::Result<()> {
    let dir = temp_dir("project-conventions");
    std::fs::create_dir_all(dir.join(".eix"))?;
    std::fs::write(
        dir.join(".eix/PROJECT.md"),
        "Always use tabs, never spaces.",
    )?;
    assert!(git(&dir, &["init", "-q"]).status.success());
    assert!(git(&dir, &["add", "."]).status.success());
    assert!(git(&dir, &["commit", "-q", "-m", "init"]).status.success());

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
        .request(
            "session.create",
            json!({"name": "feature", "cwd": dir, "worktree": true}),
        )
        .await?;
    // The session runs in `.worktrees/feature`, so only injecting by project
    // root can find the file the user wrote at the repository root.
    assert!(created.session.worktree.is_some());

    let submitted: SubmitResult = client
        .request(
            "prompt.submit",
            json!({"session_id": created.session.id, "text": "say hi"}),
        )
        .await?;
    loop {
        let notification = client.next_notification().await?;
        if notification.method == "turn.completed"
            && notification.params["turn_id"] == submitted.turn_id.as_str()
        {
            break;
        }
    }

    let sent = bodies.lock().await.join("\n");
    assert!(
        sent.contains("Always use tabs, never spaces."),
        "project conventions did not reach a worktree session"
    );

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn a_disjoint_task_runs_beside_a_busy_session_in_a_plain_directory() -> anyhow::Result<()> {
    run_test(
        "a_disjoint_task_runs_beside_a_busy_session_in_a_plain_directory",
        a_disjoint_task_runs_beside_a_busy_session_in_a_plain_directory_body(),
    )
    .await
}

async fn a_disjoint_task_runs_beside_a_busy_session_in_a_plain_directory_body() -> anyhow::Result<()>
{
    // Not a git repository: there is no worktree to fork. Concurrency has to
    // come from the per-file write locks, so the router must be willing to put
    // the task in a second session on the same directory instead of queueing.
    let dir = temp_dir("route-sibling");
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join("a.txt"), "a\n")?;
    std::fs::write(dir.join("b.txt"), "b\n")?;

    let bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    // A slow provider keeps the first turn running while the task is routed.
    let mock = tokio::spawn(mock_provider_delayed(
        listener,
        Arc::clone(&bodies),
        Duration::from_secs(30),
    ));

    let mut config = Config::default();
    config.default_provider_mut().base_url = format!("http://{addr}/v1");
    config.default_provider_mut().model = "mock-model".to_string();
    config.default_provider_mut().api_key = None;
    config.provider_runtime.timeout_secs = 60;

    let socket = dir.join("eix.sock");
    let daemon = TempDaemon::spawn(
        eixd::run(config, socket.clone(), dir.join("data")),
        socket.clone(),
    );
    let mut client = connect(&socket).await?;

    let created: SessionResult = client
        .request("session.create", json!({"name": "worker", "cwd": dir}))
        .await?;
    let worker_id = created.session.id.clone();
    let project_id = created.session.project_id.clone().expect("project");

    let _: SubmitResult = client
        .request(
            "prompt.submit",
            json!({"session_id": worker_id, "text": "take your time"}),
        )
        .await?;
    for _ in 0..200 {
        let row: SessionResult = client
            .request("session.get", json!({"session_id": worker_id}))
            .await?;
        if row.session.status == eix_core::SessionStatus::Running {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    let task: eix_core::TaskResult = client
        .request(
            "task.create",
            json!({
                "project_id": project_id,
                "title": "touch another file",
                "write_set": [{"path": "b.txt"}],
            }),
        )
        .await?;
    let assigned: eix_core::TaskResult = client
        .request("task.assign", json!({"task_id": task.task.id}))
        .await?;

    let sibling_id = assigned
        .task
        .session_id
        .clone()
        .expect("a disjoint task must not stay queued");
    assert_eq!(assigned.task.state, eix_core::TaskState::Running);
    assert_ne!(
        sibling_id, worker_id,
        "the busy session was reused instead of isolating the task"
    );

    let list: eix_core::SessionList = client.request("session.list", Value::Null).await?;
    let sibling = list
        .sessions
        .iter()
        .find(|session| session.id == sibling_id)
        .expect("sibling session");
    // The isolation is the write lock, not a copied directory: the session works
    // in the same place, so the files it edits are the user's real files.
    assert!(
        sibling.worktree.is_none(),
        "a plain directory has no worktree: {:?}",
        sibling.worktree
    );
    assert_eq!(sibling.cwd, created.session.cwd);
    assert_eq!(sibling.project_id.as_deref(), Some(project_id.as_str()));
    assert_eq!(sibling.role, eix_core::ProjectRole::Worker);

    // Placement, not reservation: the disjoint task got its own session and
    // no path is promised for a task's lifetime, so nothing is leased here.
    let board: eix_core::TaskList = client
        .request("task.list", json!({"project_id": project_id}))
        .await?;
    assert!(
        board.leases.is_empty(),
        "dispatching must not hold a file for the task's lifetime: {:?}",
        board.leases
    );

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn a_coordinator_sees_the_board_at_turn_start() -> anyhow::Result<()> {
    run_test(
        "a_coordinator_sees_the_board_at_turn_start",
        a_coordinator_sees_the_board_at_turn_start_body(),
    )
    .await
}

async fn a_coordinator_sees_the_board_at_turn_start_body() -> anyhow::Result<()> {
    let dir = temp_dir("project-turn-board");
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
        .request("session.create", json!({"name": "worker", "cwd": dir}))
        .await?;
    let project_id = created.session.project_id.clone().expect("project");
    let _: eix_core::TaskResult = client
        .request(
            "task.create",
            json!({
                "project_id": project_id,
                "title": "wire the retry path",
                "body": "Keep the exclusion set in mind.",
                "write_set": [{"path": "src/retry.rs"}],
            }),
        )
        .await?;

    let projects: eix_core::ProjectList = client.request("project.list", Value::Null).await?;
    let coordinator_id = projects
        .projects
        .iter()
        .find(|project| project.id == project_id)
        .and_then(|project| project.coordinator_id.clone())
        .expect("coordinator");

    // The user speaks first. The coordinator must answer knowing the board,
    // because the timer is disabled and it has never seen a snapshot.
    let submitted: SubmitResult = client
        .request(
            "prompt.submit",
            json!({"session_id": coordinator_id, "text": "what should happen next?"}),
        )
        .await?;
    loop {
        let notification = client.next_notification().await?;
        if notification.method == "turn.completed"
            && notification.params["turn_id"] == submitted.turn_id.as_str()
        {
            assert!(notification.params["error"].is_null());
            break;
        }
    }

    // The notice is transient provider context, so it must reach the request
    // while staying out of the coordinator's own event log.
    let sent = bodies.lock().await.join("\n");
    assert!(
        sent.contains("Task board update"),
        "board missing from the turn"
    );
    assert!(sent.contains("wire the retry path"), "{sent}");
    assert!(
        sent.contains("Do not poll") && sent.contains("end the turn"),
        "the board must tell the coordinator to stop instead of polling: {sent}"
    );
    assert!(
        sent.contains("Make each task end-to-end"),
        "the coordinator must be told to dispatch complete tasks: {sent}"
    );
    let attached: AttachResult = client
        .request(
            "session.attach",
            json!({"session_id": coordinator_id, "tail": 50}),
        )
        .await?;
    assert!(
        !attached.events.iter().any(|event| {
            event.kind == EventKind::UserMessage
                && serde_json::from_value::<eix_core::UserMessagePayload>(event.payload.clone())
                    .is_ok_and(|payload| payload.text.contains("Task board update"))
        }),
        "the board notice is transient; it must not be persisted as a user message"
    );

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn a_coordinator_cannot_poll_the_board_twice_in_one_turn() -> anyhow::Result<()> {
    run_test(
        "a_coordinator_cannot_poll_the_board_twice_in_one_turn",
        a_coordinator_cannot_poll_the_board_twice_in_one_turn_body(),
    )
    .await
}

async fn a_coordinator_cannot_poll_the_board_twice_in_one_turn_body() -> anyhow::Result<()> {
    let dir = temp_dir("coordinator-no-poll");
    std::fs::create_dir_all(&dir)?;

    let bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mock = tokio::spawn(polling_list_tasks_provider(listener, Arc::clone(&bodies)));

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
        .request("session.create", json!({"name": "worker", "cwd": dir}))
        .await?;
    let project_id = created.session.project_id.clone().expect("project");
    let projects: eix_core::ProjectList = client.request("project.list", Value::Null).await?;
    let coordinator_id = projects
        .projects
        .iter()
        .find(|project| project.id == project_id)
        .and_then(|project| project.coordinator_id.clone())
        .expect("coordinator");

    let submitted: SubmitResult = client
        .request(
            "prompt.submit",
            json!({"session_id": coordinator_id, "text": "what is running?"}),
        )
        .await?;
    loop {
        let notification = client.next_notification().await?;
        if notification.method == "turn.completed"
            && notification.params["turn_id"] == submitted.turn_id.as_str()
        {
            assert!(notification.params["error"].is_null());
            break;
        }
    }

    let attached: AttachResult = client
        .request(
            "session.attach",
            json!({"session_id": coordinator_id, "tail": 100}),
        )
        .await?;
    let results: Vec<_> = attached
        .events
        .iter()
        .filter(|event| {
            event.kind == EventKind::ToolResult && event.payload["tool"] == "list_tasks"
        })
        .collect();
    assert_eq!(
        results.len(),
        2,
        "expected one allowed and one refused call"
    );
    assert_eq!(results[0].payload["ok"], true, "first read may be allowed");
    assert_eq!(
        results[1].payload["ok"], false,
        "a second read in the same turn is polling"
    );
    assert_eq!(results[1].payload["denied"], true);
    assert!(
        results[1].payload["output"]
            .as_str()
            .unwrap_or_default()
            .contains("do not poll"),
        "refusal was: {}",
        results[1].payload
    );

    daemon.abort();
    mock.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn sessions_that_predate_projects_are_attached_at_startup() -> anyhow::Result<()> {
    run_test(
        "sessions_that_predate_projects_are_attached_at_startup",
        sessions_that_predate_projects_are_attached_at_startup_body(),
    )
    .await
}

async fn sessions_that_predate_projects_are_attached_at_startup_body() -> anyhow::Result<()> {
    let dir = temp_dir("project-backfill");
    std::fs::create_dir_all(dir.join("work"))?;
    std::fs::write(dir.join("work/keep.txt"), "x\n")?;

    // The row a pre-project daemon wrote: a real session with no `project_id`.
    // Nothing back then knew about `project_id`, so the column is NULL and
    // `/project` could only answer "this session belongs to no project".
    let data_dir = dir.join("data");
    {
        let store = eixd::store::Store::open(&data_dir.join("eix.sqlite3"))?;
        let legacy = eix_core::Session::new("legacy", "legacy", dir.join("work"));
        assert_eq!(legacy.project_id, None);
        store.create_session(&legacy)?;
    }

    let socket = dir.join("eix.sock");
    let daemon = TempDaemon::spawn(
        eixd::run(Config::default(), socket.clone(), data_dir),
        socket.clone(),
    );
    let mut client = connect(&socket).await?;

    let listed: eix_core::SessionList = client.request("session.list", Value::Null).await?;
    let row = listed
        .sessions
        .iter()
        .find(|session| session.id == "legacy")
        .expect("the legacy session");
    let project_id = row
        .project_id
        .clone()
        .expect("startup must attach a pre-project session to its directory's project");

    let projects: eix_core::ProjectList = client.request("project.list", Value::Null).await?;
    let project = projects
        .projects
        .iter()
        .find(|project| project.id == project_id)
        .expect("the project the session was attached to");
    assert_eq!(project.kind, "dir");
    assert!(
        project.coordinator_id.is_some(),
        "a project that just gained sessions needs a coordinator"
    );

    // The page the user was trying to open is now reachable: this is the RPC
    // `/project` drives once it has a project id.
    let inbox: eix_core::ProjectInboxResult = client
        .request("project.inbox", json!({ "project_id": project_id }))
        .await?;
    assert!(inbox.items.is_empty());

    daemon.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn project_open_creates_the_launch_directorys_coordinator() -> anyhow::Result<()> {
    run_test(
        "project_open_creates_the_launch_directorys_coordinator",
        project_open_creates_the_launch_directorys_coordinator_body(),
    )
    .await
}

async fn project_open_creates_the_launch_directorys_coordinator_body() -> anyhow::Result<()> {
    let dir = temp_dir("project-open");
    let subdir = dir.join("sub");
    std::fs::create_dir_all(&subdir)?;
    assert!(git(&dir, &["init", "-q"]).status.success());

    let socket = dir.join("eix.sock");
    let daemon = TempDaemon::spawn(
        eixd::run(Config::default(), socket.clone(), dir.join("data")),
        socket.clone(),
    );
    let mut client = connect(&socket).await?;

    // No session exists yet: merely opening the directory must create both its
    // project (keyed by the repository root) and the coordinator.
    let opened: eix_core::ProjectCoordinatorResult = client
        .request("project.open", json!({"cwd": subdir}))
        .await?;
    let root = dir.canonicalize()?;
    assert_eq!(PathBuf::from(&opened.project.root), root);
    assert_eq!(opened.project.kind, "git");
    assert_eq!(
        opened.project.coordinator_id.as_deref(),
        Some(opened.session.id.as_str())
    );
    assert_eq!(opened.session.role, eix_core::ProjectRole::Coordinator);
    assert_eq!(PathBuf::from(&opened.session.cwd), root);

    // Opening again reuses the same coordinator instead of spawning another.
    let again: eix_core::ProjectCoordinatorResult =
        client.request("project.open", json!({"cwd": dir})).await?;
    assert_eq!(again.project.id, opened.project.id);
    assert_eq!(again.session.id, opened.session.id);

    let list: eix_core::SessionList = client.request("session.list", Value::Null).await?;
    assert_eq!(
        list.sessions
            .iter()
            .filter(|session| session.is_coordinator())
            .count(),
        1
    );

    daemon.abort();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}
