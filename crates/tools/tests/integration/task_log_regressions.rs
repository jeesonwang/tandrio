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
fn bg_contract_delivery_capacity() {
    use std::sync::{Arc, Mutex};
    let tasks = tools::TaskRegistry::new();
    tasks.set_owner_session_id("s");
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
        ids.push(id);
    }
    assert_eq!(tasks.undelivered_count(), 256);
    assert!(tasks.reserve_capacity().is_err());
    let mut wrong = tools::TerminalDelivery::for_test(&ids[0]);
    wrong.owner_session_id = Some("other".into());
    tasks.confirm_delivery(wrong);
    assert_eq!(tasks.undelivered_count(), 256);
    assert!(tasks.record_snapshot(&ids[0]).unwrap().delivery.is_none());
    let first = tools::TerminalDelivery::for_test(&ids[0]);
    tasks.confirm_delivery(first.clone());
    assert_eq!(tasks.undelivered_count(), 255);
    let mut duplicate = first.clone();
    duplicate.kind = tools::DeliverySource::Notice {
        delivery_id: "later".into(),
        notice_seq: 2,
    };
    tasks.confirm_delivery(duplicate);
    assert_eq!(
        tasks.record_snapshot(&ids[0]).unwrap().delivery,
        Some(first)
    );
    assert_eq!(tasks.undelivered_count(), 255);
    for id in &ids[1..] {
        tasks.confirm_delivery(tools::TerminalDelivery::for_test(id));
    }
    assert_eq!(tasks.known_ids().len(), 64);
}

#[tokio::test]
async fn bg_contract_delivery_sidecar() {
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
    tasks.set_log_store(store.clone());
    assert_eq!(tasks.undelivered_count(), 1);
    assert!(!store.evict_delivered_log(&id));
    tasks.confirm_delivery(tools::TerminalDelivery::for_test(&id));
    assert_eq!(tasks.undelivered_count(), 0);
    store.sync_meta().await.unwrap();
    store.quiesce_for_delete().await;
    let restored = Arc::new(TaskLogStore::new_persistent(path, config()).unwrap());
    let registry = tools::TaskRegistry::new().with_log_store(restored.clone());
    registry.set_owner_session_id("s");
    assert_eq!(
        registry.record_snapshot(&id).unwrap().delivery,
        Some(tools::TerminalDelivery::for_test(&id))
    );
    assert_eq!(
        registry.undelivered_count(),
        1,
        "mirror alone is not authority"
    );
    registry.confirm_delivery(tools::TerminalDelivery::for_test(&id));
    assert_eq!(registry.undelivered_count(), 0);
    restored.quiesce_for_delete().await;
}

#[tokio::test]
async fn bg_contract_recovery_pruning() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.jsonl");
    let tasks = tools::TaskRegistry::new();
    tasks.set_owner_session_id("s");
    let id = tasks.register_reserved(
        tasks.reserve_capacity().unwrap(),
        "exit 7".into(),
        1,
        Default::default(),
        None,
    );
    tasks.commit_terminal(&id, TerminationReason::Exited(7), false, false, None);
    let mut snap = tasks.record_snapshot(&id).unwrap();
    snap.needs_model_delivery = false;
    let mut records = vec![snap.clone()];
    for i in 0..256 {
        snap.id = format!("seen-{i}");
        snap.delivery = Some(tools::TerminalDelivery::for_test(&snap.id));
        records.push(snap.clone());
    }
    for i in 0..257 {
        snap.id = format!("old-{i}");
        snap.origin_branch_active = false;
        snap.delivery = None;
        records.push(snap.clone());
    }
    std::fs::create_dir(tools::task_dir_for(&path)).unwrap();
    let meta = tools::task_dir_for(&path).join("tasks.meta.json");
    let bytes = serde_json::to_vec(&records).unwrap();
    std::fs::write(&meta, &bytes).unwrap();
    let all = TaskLogStore::recover_persisted_tasks(&path).unwrap();
    assert_eq!(std::fs::read(&meta).unwrap(), bytes);
    assert_eq!(all.len(), records.len());
    let store = TaskLogStore::new_persistent(&path, config()).unwrap();
    assert_eq!(store.recovered_snapshots().len(), records.len());
    assert!(store.record_snapshot(&id).is_some());
    store.quiesce_for_delete().await;

    // Interrupted reconciliation must leave the full input for a second owner.
    let store = std::sync::Arc::new(TaskLogStore::new_persistent(&path, config()).unwrap());
    let registry = tools::TaskRegistry::new().with_log_store(store.clone());
    registry.set_owner_session_id("s");
    assert_eq!(store.recovered_snapshots().len(), 514);
    assert_eq!(registry.undelivered_count(), 257);
    assert!(registry.reserve_capacity().is_err());
    let mut eligible = std::collections::HashSet::new();
    for r in records.iter().skip(1) {
        if let Some(proof) = r.delivery.clone() {
            registry.confirm_delivery(proof);
        } else {
            registry.release_undelivered_slot(&r.id);
        }
        eligible.insert(r.id.clone());
    }
    assert_eq!(store.recovered_snapshots().len(), 514);
    store.finish_recovery(&eligible);
    assert_eq!(registry.undelivered_count(), 1);
    assert_eq!(store.recovered_snapshots().len(), 257);
    assert!(registry.record_snapshot(&id).is_some());
    assert!(registry.reserve_capacity().is_ok());
    store.sync_meta().await.unwrap();
    store.quiesce_for_delete().await;
    let recovered = TaskLogStore::recover_persisted_tasks(&path).unwrap();
    assert_eq!(recovered.len(), 257);
    assert!(recovered.iter().any(|t| t.id == id));
}

#[tokio::test]
async fn bg_contract_recovery_pruning_waiter_and_missing_log() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.jsonl");
    let tasks = tools::TaskRegistry::new();
    tasks.set_owner_session_id("s");
    let id = tasks.register_reserved(
        tasks.reserve_capacity().unwrap(),
        "job".into(),
        1,
        Default::default(),
        None,
    );
    let ids = vec![id.clone()];
    let mut waiter = Box::pin(tasks.wait_all(&ids, 300000));
    tokio::select! {biased; _=&mut waiter=>panic!("still running"),_=tokio::task::yield_now()=>{}}
    assert!(tasks.has_active_waiters(&id));
    tasks.commit_terminal(&id, TerminationReason::Exited(7), false, false, None);
    let mut snap = tasks.record_snapshot(&id).unwrap();
    snap.output_bytes = 9;
    snap.log_availability = LogAvailability::Available;
    snap.needs_model_delivery = false;
    let mut records = vec![snap.clone()];
    for i in 0..256 {
        snap.id = format!("b-{i}");
        records.push(snap.clone());
    }
    std::fs::create_dir(tools::task_dir_for(&path)).unwrap();
    std::fs::write(
        tools::tasks_meta_path_for(&path),
        serde_json::to_vec(&records).unwrap(),
    )
    .unwrap();
    let store = std::sync::Arc::new(TaskLogStore::new_persistent(&path, config()).unwrap());
    tasks.set_log_store(store.clone());
    let mut eligible = std::collections::HashSet::new();
    for r in records {
        tasks.confirm_delivery(tools::TerminalDelivery::for_test(&r.id));
        eligible.insert(r.id);
    }
    assert!(tasks.reserve_capacity().is_err());
    store.finish_recovery(&eligible);
    assert_eq!(store.recovered_snapshots().len(), 257);
    assert_eq!(
        store.record_snapshot(&id).unwrap().log_availability,
        LogAvailability::Incomplete("missing_log".into())
    );
    assert!(waiter.await[0].1.is_some());
    store.sync_meta().await.unwrap();
    assert_eq!(store.recovered_snapshots().len(), 256);
    assert!(store.record_snapshot(&id).is_none());
    store.quiesce_for_delete().await;
}
