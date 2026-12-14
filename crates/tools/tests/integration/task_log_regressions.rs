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
                offset: None,
                length: None,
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
