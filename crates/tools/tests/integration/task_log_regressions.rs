use tools::{LogAvailability, TaskLogConfig, TaskLogStore, TerminationReason};

fn config() -> TaskLogConfig {
    TaskLogConfig {
        task_limit_bytes: 8,
        session_limit_bytes: 8,
        writer_queue_capacity: 16,
    }
}

#[tokio::test]
async fn session_quota_evicts_old_delivered_log_before_truncating_new_one() {
    let dir = tempfile::tempdir().unwrap();
    let store = TaskLogStore::new_persistent(dir.path().join("s.jsonl"), config()).unwrap();
    store.register_task("old", None);
    store.append_chunk("old", b"12345678");
    store.mark_terminal("old", TerminationReason::Exited(0));
    store.mark_delivered("old");
    store.flush().await.unwrap();
    store.register_task("new", None);
    store.append_chunk("new", b"new");
    store.flush().await.unwrap();
    assert_eq!(
        store.read_log_page("old", 0, 8).unwrap().log_availability,
        LogAvailability::Evicted
    );
    let page = store.read_log_page("new", 0, 8).unwrap();
    assert_eq!(page.content, "new");
    assert_eq!(page.log_availability, LogAvailability::Available);
    store.quiesce_for_delete().await;
}

#[tokio::test]
async fn orphan_bytes_count_toward_quota_after_restart() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.jsonl");
    let sidecar = tools::task_dir_for(&path);
    std::fs::create_dir(&sidecar).unwrap();
    std::fs::write(sidecar.join("orphan.log"), b"12345678").unwrap();
    let store = TaskLogStore::new_persistent(&path, config()).unwrap();
    store.register_task("new", None);
    store.append_chunk("new", b"new");
    assert_eq!(
        store.read_log_page("new", 0, 8).unwrap().log_availability,
        LogAvailability::Incomplete("truncated_limit".into())
    );
    assert_eq!(
        std::fs::read(sidecar.join("orphan.log")).unwrap(),
        b"12345678"
    );
    store.quiesce_for_delete().await;
}

#[tokio::test]
async fn removed_nonempty_terminal_log_is_reported_missing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.jsonl");
    let store = TaskLogStore::new_persistent(&path, config()).unwrap();
    store.register_task("task", None);
    store.append_chunk("task", b"data");
    store.mark_terminal("task", TerminationReason::Exited(0));
    store.flush().await.unwrap();
    std::fs::remove_file(tools::task_dir_for(&path).join("task.log")).unwrap();
    assert_eq!(
        store.read_log_page("task", 0, 8).unwrap().log_availability,
        LogAvailability::Incomplete("missing_log".into())
    );
    store.quiesce_for_delete().await;
}

#[tokio::test]
async fn multiple_noisy_task_results_keep_every_identity_and_terminal_status() {
    use std::sync::{Arc, Mutex};
    use tools::implementations::task_output::{TaskOutputArgs, TaskOutputTool};
    use tools::{TaskRegistry, TaskStatus, Tool, ToolContext};
    let tasks = Arc::new(TaskRegistry::new());
    let ids: Vec<_> = (0..4)
        .map(|_| {
            tasks.insert_test_task(
                "job",
                Arc::new(Mutex::new("x".repeat(20_000))),
                TaskStatus::Exited(0),
            )
        })
        .collect();
    let tool = TaskOutputTool { tasks };
    let context = ToolContext::new(
        std::env::temp_dir(),
        tokio_util::sync::CancellationToken::new(),
    );
    let result = tool
        .run(
            &context,
            TaskOutputArgs {
                task_ids: ids.clone(),
                timeout: None,
            },
        )
        .await;
    assert!(result.prompt_text.len() <= tools::MAX_DISPLAY_BYTES);
    for id in ids {
        let marker = format!("=== {id} ===");
        let section = result
            .prompt_text
            .split(&marker)
            .nth(1)
            .unwrap()
            .split("=== ")
            .next()
            .unwrap();
        assert!(
            section.contains("exit: 0"),
            "task {id} has no terminal status"
        );
    }
}

#[tokio::test]
async fn newly_registered_tasks_are_not_mistaken_for_recovered_records() {
    use std::sync::{Arc, Mutex};
    let dir = tempfile::tempdir().unwrap();
    let store =
        Arc::new(TaskLogStore::new_persistent(dir.path().join("s.jsonl"), config()).unwrap());
    let tasks = tools::TaskRegistry::new().with_log_store(store.clone());
    let id = tasks.insert_test_task(
        "live",
        Arc::new(Mutex::new(String::new())),
        tools::TaskStatus::Running,
    );
    assert!(store.record_snapshot(&id).is_some());
    assert!(store.recovered_snapshots().is_empty());
    store.quiesce_for_delete().await;
}

#[test]
fn bg_contract_submit_observation_capacity() {
    use std::sync::{Arc, Mutex};
    let tasks = tools::TaskRegistry::new();
    let active: Vec<_> = (0..32).map(|_| tasks.reserve_capacity().unwrap()).collect();
    assert!(tasks.reserve_capacity().is_err());
    drop(active);
    let mut ids = vec![];
    for i in 0..256 {
        let id = tasks.register_reserved(
            tasks.reserve_capacity().unwrap(),
            format!("exit {i}"),
            1,
            Arc::new(Mutex::new(String::new())),
            None,
        );
        tasks.commit_terminal(&id, TerminationReason::Exited(7), false, false, None);
        tasks.mark_delivered(&id);
        ids.push(id);
    }
    assert_eq!(tasks.undelivered_count(), 256);
    assert!(tasks.reserve_capacity().is_err());
    tasks.mark_observed(observation(&ids[0]));
    assert_eq!(tasks.undelivered_count(), 255);
    tasks.mark_observed(observation(&ids[0]));
    assert_eq!(tasks.undelivered_count(), 255);
    for id in &ids[1..] {
        tasks.mark_observed(observation(id));
    }
    assert_eq!(tasks.known_ids().len(), 64);
}

fn observation(id: &str) -> tools::ObservationProof {
    tools::ObservationProof {
        anchor: tools::SubmissionAnchor {
            session_id: "s".into(),
            branch_id: 0,
            turn_id: "turn".into(),
            request_id: "request".into(),
            submit_seq: 1,
        },
        delivery: tools::DeliveryProof {
            owner_session_id: Some("s".into()),
            task_id: id.into(),
            branch: 0,
            prompt_index: Some(1),
            kind: tools::DeliveryProofKind::Notice {
                delivery_id: "delivery".into(),
                notice_seq: 1,
            },
        },
    }
}

#[tokio::test]
async fn bg_contract_submit_observation_sidecar() {
    use std::sync::Arc;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.jsonl");
    let store = Arc::new(TaskLogStore::new_persistent(path.clone(), config()).unwrap());
    let tasks = tools::TaskRegistry::new().with_log_store(store.clone());
    tasks.set_owner_session_id("s");
    let id = tasks.register_reserved(
        tasks.reserve_capacity().unwrap(),
        "exit 7".into(),
        1,
        Default::default(),
        None,
    );
    tasks.append_log_chunk(&id, b"log");
    tasks.commit_terminal(&id, TerminationReason::Exited(7), false, false, None);
    tasks.mark_delivered(&id);
    tasks.set_log_store(store.clone());
    assert_eq!(tasks.undelivered_count(), 1);
    assert!(!store.evict_delivered_log(&id));
    tasks.mark_observed(observation(&id));
    assert_eq!(tasks.undelivered_count(), 0);
    store.sync_meta().await.unwrap();
    store.quiesce_for_delete().await;
    let restored = Arc::new(TaskLogStore::new_persistent(path, config()).unwrap());
    let registry = tools::TaskRegistry::new().with_log_store(restored.clone());
    assert_eq!(
        registry.record_snapshot(&id).unwrap().observed,
        Some(observation(&id))
    );
    assert_eq!(
        registry.undelivered_count(),
        1,
        "mirror alone is not authority"
    );
    registry.mark_observed(observation(&id));
    assert_eq!(registry.undelivered_count(), 0);
    restored.quiesce_for_delete().await;
}
