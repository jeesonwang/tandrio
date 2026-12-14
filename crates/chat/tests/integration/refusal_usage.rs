use chat::ChatStateHandle;
use protocol::{ConversationItem, TokenUsage, UsageCompleteness};

#[tokio::test]
async fn reload_keeps_refused_user_text_out_of_the_usage_estimate() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("session.jsonl");
    let refused = "r".repeat(400);
    let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
        .await
        .unwrap();
    chat.push_indexed_user_message("kept".into(), 1)
        .await
        .unwrap();
    chat.push_item(ConversationItem::assistant("ok", vec![]))
        .await
        .unwrap();
    chat.record_usage(Some(TokenUsage {
        total_tokens: Some(40),
        completeness: UsageCompleteness::Complete,
        ..TokenUsage::default()
    }))
    .await
    .unwrap();
    chat.push_indexed_user_message(refused.clone(), 2)
        .await
        .unwrap();
    chat.associate_prompt_id("refused-id", 2).await.unwrap();
    let anchor_before = chat.usage_snapshot().await.unwrap().usage_anchor_item_count;
    chat.exclude_turn_from_model_context("refused-id")
        .await
        .unwrap();
    let full_len = chat.items().await.unwrap().len() as u64;
    chat.shutdown_history().await.unwrap();
    drop(chat);

    let loaded = ChatStateHandle::load(path, "sys".into()).await.unwrap();
    let ledger = loaded.usage_snapshot().await.unwrap();
    let refused_tokens = (refused.len() as u64).div_ceil(4);
    assert!(
        ledger.estimated_since_model < refused_tokens,
        "reload added the refused user text back into estimated_since_model: {} (anchor {})",
        ledger.estimated_since_model,
        ledger.usage_anchor_item_count
    );
    assert_eq!(
        ledger.authoritative_total,
        Some(40),
        "a total from before the refused text must survive reload"
    );
    assert_eq!(
        ledger.usage_anchor_item_count, anchor_before,
        "the pre-exclusion anchor must survive so the refused tail is not re-estimated"
    );
    let replay = loaded.items().await.unwrap();
    assert!(replay.iter().any(|item| matches!(
        item,
        ConversationItem::User(user) if user.content == refused
    )));
    let context = loaded.model_context_items().await.unwrap();
    assert!(context.iter().all(|item| !matches!(
        item,
        ConversationItem::User(user) if user.content == refused
    )));

    let filtered_estimate = chat::estimate_items_tokens(&context);
    loaded
        .record_usage(Some(TokenUsage {
            total_tokens: Some(80),
            completeness: UsageCompleteness::Complete,
            ..TokenUsage::default()
        }))
        .await
        .unwrap();
    let (current_context, recorded) = loaded.model_context_usage_snapshot().await.unwrap();
    assert_eq!(current_context, context);
    assert_eq!(recorded.usage_anchor_item_count, full_len);
    assert_eq!(recorded.estimate_at_last_response, filtered_estimate);
    assert_eq!(recorded.estimated_since_model, 0);

    loaded.shutdown_history().await.unwrap();

    drop(loaded);
}

#[tokio::test]
async fn record_usage_after_refusal_uses_filtered_context_and_full_anchor() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("session.jsonl");
    let refused = "r".repeat(400);
    let chat = ChatStateHandle::spawn(path, "sys".into()).await.unwrap();
    chat.push_indexed_user_message("kept".into(), 1)
        .await
        .unwrap();
    chat.push_item(ConversationItem::assistant("ok", vec![]))
        .await
        .unwrap();
    chat.record_usage(Some(TokenUsage {
        total_tokens: Some(40),
        completeness: UsageCompleteness::Complete,
        ..TokenUsage::default()
    }))
    .await
    .unwrap();
    chat.push_indexed_user_message(refused, 2).await.unwrap();
    chat.associate_prompt_id("refused-id", 2).await.unwrap();
    chat.exclude_turn_from_model_context("refused-id")
        .await
        .unwrap();
    let full_len = chat.items().await.unwrap().len() as u64;
    let filtered = chat::estimate_items_tokens(&chat.model_context_items().await.unwrap());
    chat.record_usage(Some(TokenUsage {
        total_tokens: Some(80),
        completeness: UsageCompleteness::Complete,
        ..TokenUsage::default()
    }))
    .await
    .unwrap();
    let ledger = chat.usage_snapshot().await.unwrap();
    assert_eq!(ledger.usage_anchor_item_count, full_len);
    assert_eq!(
        ledger.estimate_at_last_response, filtered,
        "record_usage counted the refused user text"
    );
    assert_eq!(ledger.estimated_since_model, 0);
}

#[tokio::test]
async fn commit_sample_and_reload_keep_pre_exclusion_total() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("session.jsonl");
    let refused = "r".repeat(400);
    let tail = "tail-keep";
    let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
        .await
        .unwrap();
    chat.push_indexed_user_message("kept".into(), 1)
        .await
        .unwrap();
    chat.push_item(ConversationItem::assistant("ok", vec![]))
        .await
        .unwrap();
    chat.record_usage(Some(TokenUsage {
        total_tokens: Some(40),
        completeness: UsageCompleteness::Complete,
        ..TokenUsage::default()
    }))
    .await
    .unwrap();
    let anchor_before = chat.usage_snapshot().await.unwrap().usage_anchor_item_count;
    chat.push_indexed_user_message(refused.clone(), 2)
        .await
        .unwrap();
    chat.push_indexed_user_message(tail.into(), 3)
        .await
        .unwrap();
    chat.associate_prompt_id("refused-id", 2).await.unwrap();
    chat.exclude_turn_from_model_context("refused-id")
        .await
        .unwrap();

    let excluded = chat.usage_snapshot().await.unwrap();
    let tail_tokens = (tail.len() as u64).div_ceil(4);
    let refused_tokens = (refused.len() as u64).div_ceil(4);
    assert_eq!(
        excluded.authoritative_total,
        Some(40),
        "a total recorded before the refused text must not be cleared"
    );
    assert_eq!(
        excluded.usage_anchor_item_count, anchor_before,
        "the pre-exclusion anchor is what the outside tail is measured from"
    );
    assert_eq!(
        excluded.estimated_since_model, tail_tokens,
        "estimated_since_model must count only the tail outside the exclusion set, not the refused user text ({refused_tokens})"
    );

    chat.shutdown_history().await.unwrap();

    drop(chat);
    let loaded = ChatStateHandle::load(path, "sys".into()).await.unwrap();
    let restored = loaded.usage_snapshot().await.unwrap();
    assert_eq!(restored.authoritative_total, Some(40));
    assert_eq!(
        restored.estimated_since_model, tail_tokens,
        "reload added the refused user text back into estimated_since_model: {}",
        restored.estimated_since_model
    );
    let full = chat::estimate_items_tokens(&loaded.items().await.unwrap());
    assert_eq!(
        restored.effective_input_tokens(full),
        40 + tail_tokens,
        "reload must not add the refused user text back into the effective total"
    );
    assert!(loaded
        .model_context_items()
        .await
        .unwrap()
        .iter()
        .all(|item| !matches!(item, ConversationItem::User(user) if user.content == refused)));

    let epoch = loaded.history_epoch().await.unwrap();
    let count = loaded.items().await.unwrap().len() as u64;
    loaded
        .commit_sample(
            chat::RequestAnchor {
                history_epoch: epoch,
                item_count: count,
                notice_seq: 0,
            },
            vec![ConversationItem::assistant("zz", vec![])],
            TokenUsage {
                total_tokens: Some(80),
                completeness: UsageCompleteness::Complete,
                ..TokenUsage::default()
            },
            "",
        )
        .await
        .unwrap();
    let context = loaded.model_context_items().await.unwrap();
    let filtered = chat::estimate_items_tokens(&context);
    let recorded = loaded.usage_snapshot().await.unwrap();
    assert_eq!(
        recorded.estimate_at_last_response, filtered,
        "commit_sample counted the refused user text"
    );
    assert!(context
        .iter()
        .all(|item| !matches!(item, ConversationItem::User(user) if user.content == refused)));
    assert_eq!(recorded.usage_anchor_item_count, count + 1);
}
