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
    chat.exclude_turn_from_model_context("refused-id")
        .await
        .unwrap();
    let full_len = chat.items().await.unwrap().len() as u64;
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
        ledger.usage_anchor_item_count, full_len,
        "usage anchor must be the full on-disk item count"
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
    let recorded = loaded.usage_snapshot().await.unwrap();
    assert_eq!(recorded.usage_anchor_item_count, full_len);
    assert_eq!(recorded.estimate_at_last_response, filtered_estimate);
    assert_eq!(recorded.estimated_since_model, 0);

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
