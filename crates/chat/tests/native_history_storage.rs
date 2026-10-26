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
    let mut next = chat.items().await.unwrap();
    assert_eq!(next.len(), 3);
    assert_eq!(next[1], next[2]);
    next.pop();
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
        0,
        "empty replacement drops all actual live slot allocations"
    );
    chat.shutdown_history().await.unwrap();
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
    let gate = chat::arm_writer_pause_for_test(&chat.path(), chat::WriterPause::Rewrite);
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
    let gate = chat::arm_writer_pause_for_test(&chat.path(), chat::WriterPause::Rewrite);
    let worker_chat = chat.clone();
    let worker = tokio::spawn(async move {
        worker_chat
            .commit_sample(
                request.anchor,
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
                request.anchor,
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
