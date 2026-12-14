use chat::{ChatError, ChatStateHandle};
use protocol::{ApiBackend, ContentBudget, ConversationItem, ProviderScope, TokenUsage};

async fn fixture() -> (
    tempfile::TempDir,
    ChatStateHandle,
    std::sync::Arc<ContentBudget>,
) {
    let dir = tempfile::tempdir().unwrap();
    let budget = ContentBudget::new(256, 1024 * 1024);
    let chat = ChatStateHandle::spawn_with_environment_budget(
        dir.path().join("native.jsonl"),
        "system".into(),
        None,
        Some(budget.clone()),
    )
    .await
    .unwrap();
    (dir, chat, budget)
}

struct ReleaseRewriteOnDrop<'a>(&'a chat::WriterPauseGate);
impl Drop for ReleaseRewriteOnDrop<'_> {
    fn drop(&mut self) {
        self.0.release();
    }
}

async fn append(chat: &ChatStateHandle, budget: &std::sync::Arc<ContentBudget>, body: &str) {
    let mut request = chat.prepare_native_assistant(body, budget).unwrap();
    request.resume().await.unwrap();
}

#[tokio::test]
async fn native_storage_removing_one_equal_occurrence_releases_only_that_actual_slot() {
    let (_dir, chat, budget) = fixture().await;
    let body = "equal native body".repeat(128);
    let mut item = ConversationItem::assistant(body.clone(), vec![]);
    if let ConversationItem::Assistant(a) = &mut item {
        a.created_at = Some("2026-10-26T00:00:00Z".into());
    }
    chat.push_items_batch(vec![item.clone(), item])
        .await
        .unwrap();
    let mut next = chat.items().await.unwrap().try_to_mutable().unwrap();
    assert_eq!(next.len(), 3);
    assert_eq!(next[1], next[2]);
    next.truncate(next.len() - 1);
    let before = budget.snapshot();
    chat.replace_items(next).await.unwrap();
    let after = budget.snapshot();
    assert!(
        after.bytes < before.bytes,
        "removed actual occurrence must refund its own storage: before={before:?}, after={after:?}"
    );
    assert!(
        after.bytes >= body.len(),
        "the equal remaining occurrence is still allocated"
    );
    chat.replace_items(vec![]).await.unwrap();
    assert_eq!(
        budget.snapshot().bytes,
        chat::history_writer_scratch_bytes(),
        "empty replacement drops slot allocations while the real writer still retains its actual scratch"
    );
    chat.shutdown_history().await.unwrap();
    assert_eq!(
        budget.snapshot().bytes,
        0,
        "actual close releases the last writer scratch"
    );
}

#[tokio::test]
async fn native_storage_escaped_snapshot_remains_paid_after_writer_drop() {
    let (_dir, chat, budget) = fixture().await;
    let body = "snapshot allocation".repeat(128);
    append(&chat, &budget, &body).await;
    let snapshot = chat.items_owned().await.unwrap();
    chat.replace_items(vec![]).await.unwrap();
    chat.shutdown_history().await.unwrap();
    drop(chat);
    assert!(
        budget.snapshot().bytes >= body.len(),
        "the external actual snapshot still owns its body allocation"
    );
    assert!(matches!(&snapshot[1], ConversationItem::Assistant(a) if a.content == body));
    drop(snapshot);
    assert_eq!(budget.snapshot().bytes, 0);
    assert_eq!(budget.snapshot().items, 0);
}

#[tokio::test]
async fn native_storage_full_budget_rejects_provider_history_copies_before_file_mutation() {
    let (_dir, chat, budget) = fixture().await;
    append(&chat, &budget, "history body").await;
    let request = chat
        .build_request(
            vec![],
            ProviderScope::new(ApiBackend::ChatCompletions, "test", "m"),
        )
        .await
        .unwrap();
    let bytes = std::fs::read(chat.path()).unwrap();
    let state = budget.snapshot();
    let pressure = budget
        .try_reserve(state.max_items - state.items, state.max_bytes - state.bytes)
        .unwrap();
    let result = chat
        .commit_sample(
            request.anchor,
            vec![ConversationItem::assistant("provider body", vec![])],
            TokenUsage::default(),
            "",
        )
        .await;
    assert!(
        matches!(result, Err(ChatError::ContentBudgetExceeded)),
        "paid live history must reject an unfunded rollback/next deep copy: {result:?}"
    );
    assert_eq!(std::fs::read(chat.path()).unwrap(), bytes);
    drop(pressure);
    chat.shutdown_history().await.unwrap();
}

#[tokio::test]
async fn native_storage_snapshot_clone_shares_real_allocation_at_full_quota() {
    let (_dir, chat, budget) = fixture().await;
    append(&chat, &budget, "shared snapshot body").await;
    let snapshot = chat.items_owned().await.unwrap();
    let state = budget.snapshot();
    let pressure = budget
        .try_reserve(state.max_items - state.items, state.max_bytes - state.bytes)
        .unwrap();
    let full = budget.snapshot();
    let second = snapshot.clone();
    assert!(
        std::ptr::eq(&snapshot[1], &second[1]),
        "Clone must share actual item allocations"
    );
    assert_eq!(budget.snapshot(), full);
    drop(pressure);
    chat.replace_items(vec![]).await.unwrap();
    chat.shutdown_history().await.unwrap();
    drop(chat);
    drop(snapshot);
    assert_eq!(
        budget.snapshot().items,
        2,
        "the last shared snapshot still owns its system and assistant slots"
    );
    drop(second);
    assert_eq!(budget.snapshot().bytes, 0);
    assert_eq!(budget.snapshot().items, 0);
}

#[tokio::test]
async fn native_storage_provider_previous_and_next_copies_live_at_real_rewrite_barrier() {
    let (_dir, chat, budget) = fixture().await;
    append(&chat, &budget, &"history".repeat(1024)).await;
    let request = chat
        .build_request(
            vec![],
            ProviderScope::new(ApiBackend::ChatCompletions, "test", "m"),
        )
        .await
        .unwrap();
    let anchor = request.anchor;
    drop(request.request);
    let gate = chat::arm_writer_pause_for_test(&chat.path(), chat::WriterPause::Rewrite);
    let _release_on_drop = ReleaseRewriteOnDrop(&gate);
    let worker_chat = chat.clone();
    let worker = tokio::spawn(async move {
        worker_chat
            .commit_sample(
                anchor,
                vec![ConversationItem::assistant("response", vec![])],
                TokenUsage::default(),
                "extension",
            )
            .await
    });
    gate.wait_entered().await;
    // Actual original 2 + rollback copy 2 + next copy 3 + response batch 1,
    // plus the explicitly prepaid future filtered copy's three item credits.
    assert_eq!(budget.snapshot().items, 11);
    assert!(budget.snapshot().bytes >= 3 * "history".len() * 1024);
    gate.release();
    worker.await.unwrap().unwrap();
    assert_eq!(
        budget.snapshot().items,
        3,
        "all retired rollback/batch/filter allocations release, installed next stays paid"
    );
    let snapshot = chat.items_owned().await.unwrap();
    assert!(matches!(&snapshot[2], ConversationItem::Assistant(a) if a.content == "response"));
    drop(snapshot);
    chat.shutdown_history().await.unwrap();
    assert_eq!(budget.snapshot().items, 0);
    assert_eq!(budget.snapshot().bytes, 0);
}

#[tokio::test]
async fn native_storage_provider_meta_failure_moves_paid_rollback_history_back() {
    let (_dir, chat, budget) = fixture().await;
    append(&chat, &budget, &"rollback".repeat(1024)).await;
    let before_file = std::fs::read(chat.path()).unwrap();
    let request = chat
        .build_request(
            vec![],
            ProviderScope::new(ApiBackend::ChatCompletions, "test", "m"),
        )
        .await
        .unwrap();
    let anchor = request.anchor;
    drop(request.request);
    let gate = chat::arm_writer_pause_for_test(&chat.path(), chat::WriterPause::Rewrite);
    let _release_on_drop = ReleaseRewriteOnDrop(&gate);
    let worker_chat = chat.clone();
    let worker = tokio::spawn(async move {
        worker_chat
            .commit_sample(
                anchor,
                vec![ConversationItem::assistant("not retained", vec![])],
                TokenUsage::default(),
                "extension",
            )
            .await
    });
    gate.wait_entered().await;
    assert_eq!(budget.snapshot().items, 11);
    // A real directory at the meta destination makes metadata rename fail.
    let meta = chat::usage::meta_path_for(&chat.path());
    match std::fs::remove_file(&meta) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => panic!("{e}"),
    }
    std::fs::create_dir(&meta).unwrap();
    gate.release();
    let error = worker.await.unwrap().unwrap_err();
    assert!(matches!(error, ChatError::PersistenceFailed(_)));
    assert_eq!(std::fs::read(chat.path()).unwrap(), before_file);
    assert_eq!(
        budget.snapshot().items,
        2,
        "rollback moves its paid copy into the actor and drops next/response/filter"
    );
    let snapshot = chat.items_owned().await.unwrap();
    assert_eq!(snapshot.len(), 2);
    drop(snapshot);
    chat.shutdown_history().await.unwrap();
    assert_eq!(budget.snapshot().bytes, 0);
}

#[tokio::test]
async fn native_storage_independent_item_and_byte_pressure_rejects_owned_copy_and_commit() {
    for (fill_items, fill_bytes) in [(true, false), (false, true), (true, true)] {
        let (_dir, chat, budget) = fixture().await;
        append(&chat, &budget, "paid source").await;
        let request = chat
            .build_request(
                vec![],
                ProviderScope::new(ApiBackend::ChatCompletions, "test", "m"),
            )
            .await
            .unwrap();
        let anchor = request.anchor;
        drop(request.request);
        let before = std::fs::read(chat.path()).unwrap();
        let state = budget.snapshot();
        let pressure = budget
            .try_reserve(
                if fill_items {
                    state.max_items - state.items
                } else {
                    0
                },
                if fill_bytes {
                    state.max_bytes - state.bytes
                } else {
                    0
                },
            )
            .unwrap();
        let full = budget.snapshot();
        assert!(matches!(
            chat.items_owned().await,
            Err(ChatError::ContentBudgetExceeded)
        ));
        assert_eq!(
            budget.snapshot(),
            full,
            "failed independent copy returns all temporary credits"
        );
        assert!(matches!(
            chat.commit_sample(
                anchor,
                vec![ConversationItem::assistant("unfunded", vec![])],
                TokenUsage::default(),
                ""
            )
            .await,
            Err(ChatError::ContentBudgetExceeded)
        ));
        assert_eq!(std::fs::read(chat.path()).unwrap(), before);
        assert_eq!(budget.snapshot(), full);
        drop(pressure);
        assert_eq!(chat.items_owned().await.unwrap().len(), 2);
        chat.shutdown_history().await.unwrap();
        assert_eq!(budget.snapshot().bytes, 0);
    }
}

#[tokio::test]
async fn native_snapshots_actual_legacy_readers_keep_allocation_after_close() {
    for reader in ["items", "model_context", "rewind"] {
        let (_dir, chat, budget) = fixture().await;
        let body = "actual reader allocation".repeat(256);
        append(&chat, &budget, &body).await;
        let snapshot = match reader {
            "items" => chat.items().await.unwrap(),
            "model_context" => chat.model_context_items().await.unwrap(),
            _ => chat.rewind_history().await.unwrap(),
        };
        chat.replace_items(vec![]).await.unwrap();
        chat.shutdown_history().await.unwrap();
        drop(chat);
        assert!(matches!(&snapshot[1], ConversationItem::Assistant(a) if a.content == body));
        assert!(
            budget.snapshot().bytes >= body.len(),
            "{reader} escaped without actual owner: {:?}",
            budget.snapshot()
        );
        drop(snapshot);
        assert_eq!(budget.snapshot().bytes, 0, "{reader}");
        assert_eq!(budget.snapshot().items, 0, "{reader}");
    }
}

#[tokio::test]
async fn native_snapshots_actual_legacy_readers_reject_full_quota_before_copy() {
    for reader in ["items", "model_context", "rewind"] {
        for mode in ["bytes", "items", "both"] {
            let (_dir, chat, budget) = fixture().await;
            append(&chat, &budget, "funded history").await;
            let disk = std::fs::read(chat.path()).unwrap();
            let state = budget.snapshot();
            let pressure = budget
                .try_reserve(
                    if mode != "bytes" {
                        state.max_items - state.items
                    } else {
                        0
                    },
                    if mode != "items" {
                        state.max_bytes - state.bytes
                    } else {
                        0
                    },
                )
                .unwrap();
            let result = match reader {
                "items" => chat.items().await,
                "model_context" => chat.model_context_items().await,
                _ => chat.rewind_history().await,
            };
            assert!(
                matches!(result, Err(ChatError::ContentBudgetExceeded)),
                "{reader}/{mode} copied without admission: {result:?}"
            );
            assert_eq!(std::fs::read(chat.path()).unwrap(), disk);
            drop(pressure);
            chat.shutdown_history().await.unwrap();
        }
    }
}

#[tokio::test]
async fn native_snapshots_mutable_waiting_question_moves_paid_payload_at_full_quota() {
    let (_dir, chat, budget) = fixture().await;
    let mut question = ConversationItem::tool_result("call-id", "question body");
    if let ConversationItem::ToolResult(result) = &mut question {
        result.control = Some(protocol::WaitingUserControl {
            version: 1,
            question_id: "question-id".into(),
            call_id: "call-id".into(),
            message: "question?".into(),
            consumed: false,
        });
    }
    chat.push_item(question).await.unwrap();
    let snapshot = chat.items().await.unwrap();
    let mut mutable = snapshot.try_to_mutable().unwrap();
    let paid = budget.snapshot();
    assert!(mutable.consume_waiting_questions());
    assert!(!mutable.consume_waiting_questions());
    assert_eq!(budget.snapshot(), paid, "boolean edits allocate nothing");
    drop(snapshot);
    let state = budget.snapshot();
    let pressure = budget
        .try_reserve(state.max_items - state.items, state.max_bytes - state.bytes)
        .unwrap();
    chat.replace_items(mutable).await.unwrap();
    drop(pressure);
    let stored = chat.items().await.unwrap();
    assert!(
        matches!(&stored[1], ConversationItem::ToolResult(result) if result.tool_call_id == "call-id" && result.content == "question body" && result.control.as_ref().is_some_and(|c| c.version == 1 && c.question_id == "question-id" && c.call_id == "call-id" && c.message == "question?" && c.consumed))
    );
    chat.shutdown_history().await.unwrap();
    assert_eq!(
        budget.snapshot().items,
        2,
        "external reader remains the actual owner"
    );
    drop(stored);
    assert_eq!((budget.snapshot().items, budget.snapshot().bytes), (0, 0));
}

#[tokio::test]
async fn native_snapshots_rollback_future_drop_retains_actual_mailbox_payload_until_rewrite() {
    let (_dir, chat, budget) = fixture().await;
    append(&chat, &budget, &"rollback payload".repeat(256)).await;
    let previous = chat.items().await.unwrap();
    let previous_ledger = chat.usage_snapshot().await.unwrap();
    let index = chat.reserve_prompt_index().await.unwrap();
    chat.push_indexed_user_message("unaccepted".into(), index)
        .await
        .unwrap();
    let gate = chat::arm_writer_pause_for_test(&chat.path(), chat::WriterPause::Rewrite);
    let sender = chat.clone();
    let rollback = tokio::spawn(async move {
        sender
            .discard_unaccepted_prompt(index, previous, previous_ledger)
            .await
    });
    gate.wait_entered().await;
    // Writer's 3 slots + moved mutable previous 2; prefix validation allocates nothing.
    assert_eq!(budget.snapshot().items, 5);
    rollback.abort();
    assert!(rollback.await.unwrap_err().is_cancelled());
    assert_eq!(
        budget.snapshot().items,
        5,
        "sender cancellation cannot retire actor-owned payload"
    );
    gate.release();
    chat.history_epoch().await.unwrap(); // actual mailbox barrier after replacement
    assert_eq!(budget.snapshot().items, 2);
    let restored = chat.items().await.unwrap();
    assert_eq!(restored.len(), 2);
    assert!(
        matches!(&restored[1], ConversationItem::Assistant(a) if a.content == "rollback payload".repeat(256))
    );
    drop(restored);
    chat.shutdown_history().await.unwrap();
    assert_eq!((budget.snapshot().items, budget.snapshot().bytes), (0, 0));
}

#[tokio::test]
async fn native_snapshots_rewind_archive_and_live_preserve_selected_order_and_last_reader() {
    let (_dir, chat, budget) = fixture().await;
    chat.push_item(ConversationItem::indexed_user("archived user", 1))
        .await
        .unwrap();
    chat.push_item(ConversationItem::assistant("archived answer", vec![]))
        .await
        .unwrap();
    let live = chat.items().await.unwrap();
    chat.capture_rewind_history(&live).await.unwrap();
    drop(live);
    chat.replace_items(vec![
        ConversationItem::system("current system"),
        ConversationItem::indexed_user("live user", 2),
        ConversationItem::assistant("live answer", vec![]),
    ])
    .await
    .unwrap();
    let rewind = chat.rewind_history().await.unwrap();
    assert_eq!(rewind.len(), 5);
    assert!(matches!(&rewind[0], ConversationItem::System(s) if s.content == "current system"));
    assert!(
        matches!(&rewind[1], ConversationItem::User(u) if u.content == "archived user" && u.prompt_index == Some(1))
    );
    assert!(matches!(&rewind[2], ConversationItem::Assistant(a) if a.content == "archived answer"));
    assert!(
        matches!(&rewind[3], ConversationItem::User(u) if u.content == "live user" && u.prompt_index == Some(2))
    );
    assert!(matches!(&rewind[4], ConversationItem::Assistant(a) if a.content == "live answer"));
    let clone = rewind.clone();
    assert!(std::ptr::eq(&rewind[1], &clone[1]));
    chat.replace_items(vec![]).await.unwrap();
    chat.shutdown_history().await.unwrap();
    drop(rewind);
    assert_eq!(
        budget.snapshot().items,
        5,
        "merged actual allocation survives archive and live closure"
    );
    drop(clone);
    assert_eq!((budget.snapshot().items, budget.snapshot().bytes), (0, 0));
}

#[tokio::test]
async fn native_snapshots_compact_reader_keeps_actual_allocation_after_close() {
    let (_dir, chat, budget) = fixture().await;
    let body = "compact snapshot".repeat(512);
    append(&chat, &budget, &body).await;
    let snapshot = chat.snapshot_for_compact().await.unwrap();
    chat.shutdown_history().await.unwrap();
    assert!(matches!(&snapshot.items[1], ConversationItem::Assistant(a) if a.content == body));
    assert!(
        budget.snapshot().bytes >= body.len(),
        "compact reader lost actual owner"
    );
    drop(snapshot);
    assert_eq!((budget.snapshot().items, budget.snapshot().bytes), (0, 0));
}

#[tokio::test]
async fn native_snapshots_compact_reader_rejects_full_quota_before_copy() {
    let (_dir, chat, budget) = fixture().await;
    append(&chat, &budget, "compact body").await;
    let state = budget.snapshot();
    let pressure = budget
        .try_reserve(state.max_items - state.items, state.max_bytes - state.bytes)
        .unwrap();
    let result = chat.snapshot_for_compact().await;
    assert!(
        matches!(result, Err(ChatError::ContentBudgetExceeded)),
        "compact snapshot must admit actual copy: {result:?}"
    );
    drop(pressure);
    chat.shutdown_history().await.unwrap();
}

#[tokio::test]
async fn native_snapshots_compact_commit_result_keeps_actual_allocation_after_close() {
    let (_dir, chat, budget) = fixture().await;
    append(&chat, &budget, "before compaction").await;
    let snapshot = chat.snapshot_for_compact().await.unwrap();
    let committed = chat
        .commit_compact(
            snapshot,
            vec![
                ConversationItem::system("system"),
                ConversationItem::system_reminder("retained compact body"),
            ],
            chat::CompactCommitBudget {
                context_window: u64::MAX,
                estimate: std::sync::Arc::new(|_| 1),
            },
        )
        .await
        .unwrap();
    chat.shutdown_history().await.unwrap();
    assert!(
        matches!(&committed.items[1], ConversationItem::SystemReminder(r) if r.content == "retained compact body")
    );
    assert!(
        budget.snapshot().bytes >= "retained compact body".len(),
        "compact result lost actual owner"
    );
    drop(committed);
    assert_eq!((budget.snapshot().items, budget.snapshot().bytes), (0, 0));
}

#[tokio::test]
async fn native_snapshots_prepaid_rollback_needs_no_quota_after_failed_accept() {
    let (_dir, chat, budget) = fixture().await;
    append(&chat, &budget, "prior native allocation").await;
    let previous = chat.items().await.unwrap().try_to_mutable().unwrap();
    let previous_ledger = chat.usage_snapshot().await.unwrap();
    let index = chat.reserve_prompt_index().await.unwrap();
    chat.push_indexed_user_message("unaccepted".into(), index)
        .await
        .unwrap();
    let state = budget.snapshot();
    let pressure = budget
        .try_reserve(state.max_items - state.items, state.max_bytes - state.bytes)
        .unwrap();
    let gate = chat::arm_writer_pause_for_test(&chat.path(), chat::WriterPause::Rewrite);
    let sender = chat.clone();
    let mut rollback = tokio::spawn(async move {
        sender
            .discard_unaccepted_prompt(index, previous, previous_ledger)
            .await
    });
    tokio::select! {
        _ = gate.wait_entered() => {},
        result = &mut rollback => panic!("already prepaid rollback must reach actual rewrite under full quota: {result:?}"),
    }
    rollback.abort();
    assert!(rollback.await.unwrap_err().is_cancelled());
    drop(pressure);
    assert_eq!(
        budget.snapshot().items,
        5,
        "writer 3 plus actual moved rollback 2 survive caller cancellation"
    );
    gate.release();
    chat.history_epoch().await.unwrap();
    assert_eq!(budget.snapshot().items, 2);
    chat.shutdown_history().await.unwrap();
    assert_eq!((budget.snapshot().items, budget.snapshot().bytes), (0, 0));
}

#[tokio::test]
async fn native_snapshots_compact_result_admission_precedes_rewrite_in_each_quota_mode() {
    for mode in ["bytes", "items", "both"] {
        let (_dir, chat, budget) = fixture().await;
        append(&chat, &budget, "actual next allocation").await;
        let snapshot = chat.snapshot_for_compact().await.unwrap();
        let state = budget.snapshot();
        let mutable = snapshot.items.try_to_mutable().unwrap();
        let next_bytes = budget.snapshot().bytes - state.bytes;
        let next_items = budget.snapshot().items - state.items;
        drop(mutable);
        let candidate = snapshot.items.to_vec(); // Raw compact producer remains a separate boundary.
        let disk = std::fs::read(chat.path()).unwrap();
        let epoch = chat.history_epoch().await.unwrap();
        let pressure = budget
            .try_reserve(
                if mode != "bytes" {
                    state.max_items - state.items - next_items
                } else {
                    0
                },
                if mode != "items" {
                    state.max_bytes - state.bytes - next_bytes
                } else {
                    0
                },
            )
            .unwrap();
        let result = chat
            .commit_compact(
                snapshot,
                candidate,
                chat::CompactCommitBudget {
                    context_window: u64::MAX,
                    estimate: std::sync::Arc::new(|_| 1),
                },
            )
            .await;
        assert!(
            matches!(result, Err(ChatError::ContentBudgetExceeded)),
            "{mode}: actual next fits, but result copy must reject before rewrite: {result:?}"
        );
        assert_eq!(std::fs::read(chat.path()).unwrap(), disk, "{mode}");
        assert_eq!(chat.history_epoch().await.unwrap(), epoch, "{mode}");
        drop(pressure);
        chat.shutdown_history().await.unwrap();
        assert_eq!((budget.snapshot().items, budget.snapshot().bytes), (0, 0));
    }
}
