use chat::{arm_writer_pause_for_test, ChatStateHandle, SessionWriteLease, WriterPause};
use std::time::Duration;

#[tokio::test]
async fn last_handle_drop_keeps_blocked_writer_owned_without_blocking_caller_runtime() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("history.jsonl");
    let chat = ChatStateHandle::spawn(path.clone(), "system".into())
        .await
        .unwrap();
    chat.push_user_message("persisted".into()).await.unwrap();
    let gate = arm_writer_pause_for_test(&path, WriterPause::HistoryClose);
    let closing = tokio::spawn({
        let chat = chat.clone();
        async move { chat.shutdown_history().await }
    });
    tokio::time::timeout(Duration::from_secs(10), gate.wait_entered())
        .await
        .unwrap();
    closing.abort();
    let _ = closing.await;
    let (progress, receive_progress) = std::sync::mpsc::channel();
    let witness = std::thread::spawn({
        let path = path.clone();
        move || {
            // Always release the actual writer even when the pre-fix caller blocks.
            let runtime_progressed = receive_progress
                .recv_timeout(Duration::from_secs(1))
                .is_ok();
            let still_owned = SessionWriteLease::acquire(&path).is_err();
            gate.release();
            (runtime_progressed, still_owned)
        }
    });
    drop(chat);
    let _ = progress.send(());
    let (runtime_progressed, still_owned) = witness.join().unwrap();
    assert!(
        still_owned,
        "Drop must not refund a lease while the real writer is blocked"
    );
    // Actual reaper completion, rather than a timeout or Drop, permits re-entry.
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if SessionWriteLease::acquire(&path).is_ok() {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(
        runtime_progressed,
        "last-handle Drop blocked the current-thread runtime on writer join"
    );
}

#[tokio::test]
async fn independent_completed_writer_is_reaped_while_another_writer_is_blocked() {
    let directory = tempfile::tempdir().unwrap();
    let first_path = directory.path().join("first.jsonl");
    let second_path = directory.path().join("second.jsonl");
    let first = ChatStateHandle::spawn(first_path.clone(), "first".into())
        .await
        .unwrap();
    let gate = arm_writer_pause_for_test(&first_path, WriterPause::HistoryClose);
    let closing = tokio::spawn({
        let first = first.clone();
        async move { first.shutdown_history().await }
    });
    tokio::time::timeout(Duration::from_secs(10), gate.wait_entered())
        .await
        .unwrap();
    closing.abort();
    let _ = closing.await;
    drop(first);
    let second = ChatStateHandle::spawn(second_path.clone(), "second".into())
        .await
        .unwrap();
    second
        .push_user_message("second committed".into())
        .await
        .unwrap();
    drop(second);
    let second_stopped = tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            if let Ok(lease) = SessionWriteLease::acquire(&second_path) {
                break lease;
            }
            tokio::task::yield_now().await;
        }
    })
    .await;
    let first_owned = SessionWriteLease::acquire(&first_path).is_err();
    gate.release();
    assert!(first_owned, "the blocked writer must keep its own lease");
    assert!(
        second_stopped.is_ok(),
        "an unrelated completed writer cannot wait behind blocked IO"
    );
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if SessionWriteLease::acquire(&first_path).is_ok() {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn cancelled_bootstrap_keeps_real_fd_and_lease_until_handoff_cleanup() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("bootstrap.jsonl");
    let gate = arm_writer_pause_for_test(&path, WriterPause::HistoryBootstrap);
    let starting = tokio::spawn({
        let path = path.clone();
        async move { ChatStateHandle::spawn(path, "system".repeat(1024 * 1024)).await }
    });
    tokio::time::timeout(Duration::from_secs(10), gate.wait_entered())
        .await
        .unwrap();
    let bytes = std::fs::read(&path).unwrap();
    assert!(bytes.len() > 2 * 1024 * 1024 && bytes.ends_with(b"\n"));
    starting.abort();
    let _ = starting.await;
    assert!(SessionWriteLease::acquire(&path).is_err());
    assert_eq!(tokio::spawn(async { 19 }).await.unwrap(), 19);
    gate.release();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if SessionWriteLease::acquire(&path).is_ok() {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
}

#[tokio::test]
async fn bootstrap_sync_failure_is_reported_before_success_and_releases_the_lease() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("sync-failure.jsonl");
    chat::persist_fault::fail_history_sync_for(path.clone());
    let error = ChatStateHandle::spawn(path.clone(), "system".into())
        .await
        .err()
        .expect("sync fault must reach the bootstrap caller");
    assert!(error.to_string().contains("bootstrap sync"));
    assert!(std::fs::read(&path).unwrap().ends_with(b"\n"));
    assert!(SessionWriteLease::acquire(&path).is_ok());
}

#[cfg(unix)]
#[tokio::test]
async fn bootstrap_path_replacement_or_symlink_is_refused_before_writer_handoff() {
    use std::os::unix::fs::symlink;
    for replace_with_symlink in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("handoff.jsonl");
        let parked = directory.path().join("old-inode.jsonl");
        let target = directory.path().join("target.jsonl");
        std::fs::write(&target, b"do not edit").unwrap();
        let gate = arm_writer_pause_for_test(&path, WriterPause::HistoryBootstrap);
        let starting = tokio::spawn({
            let path = path.clone();
            async move { ChatStateHandle::spawn(path, "original".into()).await }
        });
        tokio::time::timeout(Duration::from_secs(10), gate.wait_entered())
            .await
            .unwrap();
        std::fs::rename(&path, &parked).unwrap();
        if replace_with_symlink {
            symlink(&target, &path).unwrap();
        } else {
            std::fs::write(&path, b"replacement").unwrap();
        }
        let original = std::fs::read(&parked).unwrap();
        gate.release();
        assert!(starting.await.unwrap().is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"do not edit");
        assert_eq!(std::fs::read(&parked).unwrap(), original);
        if !replace_with_symlink {
            assert_eq!(std::fs::read(&path).unwrap(), b"replacement");
        }
        assert!(SessionWriteLease::acquire(&path).is_ok());
    }
}

#[tokio::test]
async fn real_original_and_reopened_descriptors_preserve_external_same_inode_append() {
    use std::io::Write;
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("append.jsonl");
    let chat = ChatStateHandle::spawn(path.clone(), "system".into())
        .await
        .unwrap();
    for rewrite_first in [false, true] {
        if rewrite_first {
            chat.push_items_batch(vec![protocol::ConversationItem::user("rewrite")])
                .await
                .unwrap();
        }
        let mut external = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        external.write_all(b"{\"external_row\":true}\n").unwrap();
        external.sync_all().unwrap();
        let prefix = std::fs::read(&path).unwrap();
        chat.push_user_message("normal after external append".into())
            .await
            .unwrap();
        let bytes = std::fs::read(&path).unwrap();
        assert!(
            bytes.starts_with(&prefix),
            "writer offset must not overwrite external bytes"
        );
        assert!(bytes.len() > prefix.len());
    }
    chat.shutdown_history().await.unwrap();
    let chat = ChatStateHandle::load(path.clone(), "system".into())
        .await
        .unwrap();
    let mut external = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap();
    external
        .write_all(b"{\"external_reloaded_row\":true}\n")
        .unwrap();
    let prefix = std::fs::read(&path).unwrap();
    chat.push_user_message("after reload".into()).await.unwrap();
    assert!(std::fs::read(&path).unwrap().starts_with(&prefix));
    chat.shutdown_history().await.unwrap();
}

#[tokio::test]
async fn real_stream_buffer_keeps_its_exact_ledger_charge_through_waiter_drop() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("stream-owner.jsonl");
    let budget = protocol::ContentBudget::new(32, 512 * 1024 * 1024);
    let chat = ChatStateHandle::spawn_with_environment_budget(
        path.clone(),
        "system".into(),
        None,
        Some(budget.clone()),
    )
    .await
    .unwrap();
    let gate = arm_writer_pause_for_test(&path, WriterPause::HistoryStreamWrite);
    let writing = tokio::spawn({
        let chat = chat.clone();
        async move {
            chat.push_item(protocol::ConversationItem::system_reminder(
                "\0é\\".repeat(500_000),
            ))
            .await
        }
    });
    tokio::time::timeout(Duration::from_secs(10), gate.wait_entered())
        .await
        .unwrap();
    assert!(std::fs::metadata(&path).unwrap().len() > 8192);
    let held = budget.snapshot();
    let pressure = budget
        .try_reserve(held.max_items - held.items, held.max_bytes - held.bytes)
        .unwrap();
    writing.abort();
    let _ = writing.await;
    assert_eq!(
        (budget.snapshot().items, budget.snapshot().bytes),
        (held.max_items, held.max_bytes)
    );
    assert!(SessionWriteLease::acquire(&path).is_err());
    assert_eq!(tokio::spawn(async { "alive" }).await.unwrap(), "alive");
    gate.release();
    chat.history_epoch().await.unwrap();
    assert_eq!(
        budget.snapshot().bytes,
        held.max_bytes,
        "flush retains the real fixed-layout scratch and its independent claim on the File owner"
    );
    drop(pressure);
    let snapshot = chat.items().await.unwrap();
    assert_eq!(snapshot.len(), 2);
    chat.shutdown_history().await.unwrap();
    drop(chat);
    assert!(budget.snapshot().bytes > 0);
    drop(snapshot);
    assert_eq!((budget.snapshot().items, budget.snapshot().bytes), (0, 0));
}

#[tokio::test]
async fn insufficient_writer_buffer_credit_cannot_truncate_an_existing_file() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("unfunded-bootstrap.jsonl");
    std::fs::write(&path, b"existing original bytes").unwrap();
    let budget = protocol::ContentBudget::new(32, 8191);
    let result = ChatStateHandle::spawn_with_environment_budget(
        path.clone(),
        "system".into(),
        None,
        Some(budget.clone()),
    )
    .await;
    assert!(matches!(
        result,
        Err(chat::ChatError::ContentBudgetExceeded)
    ));
    assert_eq!(
        std::fs::read(&path).unwrap(),
        b"existing original bytes",
        "writer buffer admission must precede the real truncate/open side effect"
    );
    assert!(SessionWriteLease::acquire(&path).is_ok());
    assert_eq!((budget.snapshot().items, budget.snapshot().bytes), (0, 0));
}

#[tokio::test]
async fn real_stream_partial_write_and_flush_errors_preserve_io_class_and_do_not_retry_on_drop() {
    for partial in [true, false] {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("stream-failure.jsonl");
        let budget = protocol::ContentBudget::new(32, 512 * 1024 * 1024);
        let chat = ChatStateHandle::spawn_with_environment_budget(
            path.clone(),
            "system".into(),
            None,
            Some(budget.clone()),
        )
        .await
        .unwrap();
        let original = std::fs::read(&path).unwrap();
        if partial {
            chat::persist_fault::fail_stream_partial_write_for(path.clone());
        } else {
            chat::persist_fault::fail_stream_flush_for(path.clone());
        }
        let body = if partial {
            "\0".repeat(30_000)
        } else {
            "completed bytes before flush error".into()
        };
        let error = chat
            .push_item(protocol::ConversationItem::system_reminder(body))
            .await
            .unwrap_err();
        assert!(
            matches!(error, chat::ChatError::Io(ref error) if error.kind() == std::io::ErrorKind::Other),
            "original IO category must survive serde streaming: {error:?}"
        );
        let damaged = std::fs::read(&path).unwrap();
        assert!(damaged.starts_with(&original));
        if partial {
            assert_eq!(
                damaged.len() - original.len(),
                4096,
                "failed buffer Drop must not write its retained suffix"
            );
            assert_ne!(damaged.last(), Some(&b'\n'));
        } else {
            assert!(damaged.ends_with(b"\n"));
        }
        assert!(matches!(
            chat.push_user_message("no retry".into()).await,
            Err(chat::ChatError::PersistenceFailed(_))
        ));
        assert_eq!(std::fs::read(&path).unwrap(), damaged);
        assert!(
            budget.snapshot().bytes >= 8192,
            "failed file still owns its actual scratch"
        );
        chat.shutdown_history().await.unwrap();
        assert_eq!((budget.snapshot().items, budget.snapshot().bytes), (0, 0));
    }
}

#[tokio::test]
async fn real_stream_actor_panic_closes_file_before_final_join_and_lease_release() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("stream-panic.jsonl");
    let budget = protocol::ContentBudget::new(32, 512 * 1024 * 1024);
    let chat = ChatStateHandle::spawn_with_environment_budget(
        path.clone(),
        "system".into(),
        None,
        Some(budget.clone()),
    )
    .await
    .unwrap();
    let gate = arm_writer_pause_for_test(&path, WriterPause::HistoryStreamWrite);
    chat::persist_fault::panic_stream_write_for(path.clone());
    let writing = tokio::spawn({
        let chat = chat.clone();
        async move {
            chat.push_item(protocol::ConversationItem::system_reminder(
                "\0".repeat(40_000),
            ))
            .await
        }
    });
    tokio::time::timeout(Duration::from_secs(10), gate.wait_entered())
        .await
        .unwrap();
    assert!(std::fs::metadata(&path).unwrap().len() > 4096);
    let held = budget.snapshot();
    writing.abort();
    let _ = writing.await;
    assert_eq!(
        budget.snapshot(),
        held,
        "caller Drop cannot refund the still-active real file or item"
    );
    assert!(SessionWriteLease::acquire(&path).is_err());
    gate.release();
    // Sending after the actor's actual unwind may race only with mailbox close.
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if matches!(
                chat.history_epoch().await,
                Err(chat::ChatError::ActorClosed)
            ) {
                break;
            }
        }
    })
    .await
    .unwrap();
    let join_gate = arm_writer_pause_for_test(&path, WriterPause::HistoryJoin);
    let first_close = tokio::spawn({
        let chat = chat.clone();
        async move { chat.shutdown_history().await }
    });
    tokio::time::timeout(Duration::from_secs(10), join_gate.wait_entered())
        .await
        .unwrap();
    first_close.abort();
    let _ = first_close.await;
    assert!(
        SessionWriteLease::acquire(&path).is_err(),
        "a dropped waiter cannot release an unconfirmed real join"
    );
    let second_close = tokio::spawn({
        let chat = chat.clone();
        async move { chat.shutdown_history().await }
    });
    assert_eq!(tokio::spawn(async { 23 }).await.unwrap(), 23);
    assert!(!second_close.is_finished());
    join_gate.release();
    let error = second_close.await.unwrap().unwrap_err();
    assert!(
        error.to_string().contains("panicked"),
        "actual thread join must report its panic: {error}"
    );
    assert!(SessionWriteLease::acquire(&path).is_ok());
    assert_eq!((budget.snapshot().items, budget.snapshot().bytes), (0, 0));
}

#[tokio::test]
async fn prepaid_bootstrap_moves_exact_workspace_to_real_io_owner_at_full_quota_after_caller_drop()
{
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("prepaid-bootstrap.jsonl");
    let budget = protocol::ContentBudget::new(32, 512 * 1024 * 1024);
    let body_bytes = 3 * 1024 * 1024 + 41;
    let workspace =
        protocol::ContentWorkspace::reserve_with_items(&budget, 4, body_bytes + 32 * 1024).unwrap();
    let state = budget.snapshot();
    let pressure = budget
        .try_reserve(state.max_items - state.items, state.max_bytes - state.bytes)
        .unwrap();
    let gate = arm_writer_pause_for_test(&path, WriterPause::HistoryBootstrap);
    let starting = tokio::spawn({
        let path = path.clone();
        let budget = budget.clone();
        let workspace = workspace.clone();
        async move {
            protocol::with_content_workspace(
                Some(workspace),
                ChatStateHandle::spawn_with_environment_budget(
                    path,
                    "p".repeat(body_bytes),
                    None,
                    Some(budget),
                ),
            )
            .await
        }
    });
    tokio::time::timeout(Duration::from_secs(10), gate.wait_entered())
        .await
        .unwrap();
    assert!(std::fs::metadata(&path).unwrap().len() > body_bytes as u64);
    starting.abort();
    let _ = starting.await;
    drop(workspace);
    assert_eq!(
        (budget.snapshot().items, budget.snapshot().bytes),
        (state.max_items, state.max_bytes)
    );
    assert!(SessionWriteLease::acquire(&path).is_err());
    assert_eq!(
        tokio::spawn(async { "caller runtime alive" })
            .await
            .unwrap(),
        "caller runtime alive"
    );
    gate.release();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if SessionWriteLease::acquire(&path).is_ok() {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        budget.snapshot().bytes,
        pressure.bytes(),
        "the moved source is refunded only after its actual file and writer owner finish"
    );
    drop(pressure);
    assert_eq!((budget.snapshot().items, budget.snapshot().bytes), (0, 0));
}

#[tokio::test]
async fn bootstrap_does_not_borrow_a_foreign_workspace_or_pollute_its_caller_thread() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("foreign-bootstrap.jsonl");
    let first = protocol::ContentBudget::new(32, 512 * 1024 * 1024);
    let workspace = protocol::ContentWorkspace::reserve_with_items(&first, 4, 128 * 1024).unwrap();
    let original = first.snapshot();
    let second = protocol::ContentBudget::new(32, 8191);
    let result = protocol::with_content_workspace(
        Some(workspace.clone()),
        ChatStateHandle::spawn_with_environment_budget(
            path.clone(),
            "system".into(),
            None,
            Some(second.clone()),
        ),
    )
    .await;
    assert!(matches!(
        result,
        Err(chat::ChatError::ContentBudgetExceeded)
    ));
    assert!(!path.exists());
    assert_eq!(first.snapshot(), original);
    assert_eq!((second.snapshot().items, second.snapshot().bytes), (0, 0));
    assert!(protocol::capture_content_workspace(&first).is_none());
    drop(workspace);
    assert_eq!((first.snapshot().items, first.snapshot().bytes), (0, 0));
}
