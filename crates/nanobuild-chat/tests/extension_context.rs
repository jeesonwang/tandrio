use nanobuild_chat::{estimate_items_tokens, ChatStateHandle};
use nanobuild_types::{ApiBackend, ConversationItem, ProviderScope, TokenUsage, UsageCompleteness};

fn scope() -> ProviderScope {
    ProviderScope::new(ApiBackend::ChatCompletions, "test", "grok")
}

fn system_content(item: &ConversationItem) -> &str {
    match item {
        ConversationItem::System(system) => system.content.as_str(),
        other => panic!("expected system item, got {other:?}"),
    }
}

fn conversation_items_on_disk(path: &std::path::Path) -> Vec<ConversationItem> {
    let text = std::fs::read_to_string(path).unwrap();
    let mut lines = text.lines().filter(|line| !line.is_empty()).peekable();
    if lines
        .peek()
        .is_some_and(|line| line.starts_with(r#"{"schema_version""#))
    {
        lines.next();
    }
    lines
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[tokio::test]
async fn request_scoped_catalog_does_not_mutate_history() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.jsonl");
    let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
        .await
        .unwrap();
    chat.push_user_message("hi".into()).await.unwrap();

    let listing = "name: review\ndescription: Review the current diff.\nsource: project";
    let first = chat
        .build_request_with_extension_context(vec![], scope(), listing.into())
        .await
        .unwrap();
    let second = chat
        .build_request_with_extension_context(vec![], scope(), listing.into())
        .await
        .unwrap();

    assert!(system_content(&first.request.items[0]).contains("review"));
    assert!(system_content(&first.request.items[0]).contains("Review the current diff."));
    assert!(!system_content(&first.request.items[0]).contains("SECRET_BODY"));
    assert_eq!(first.request.items.len(), 2);
    assert_eq!(second.request.items.len(), 2);

    let items = chat.items().await.unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(system_content(&items[0]), "sys");
    assert!(items
        .iter()
        .all(|item| !matches!(item, ConversationItem::System(s) if s.content.contains("review") && s.content != "sys")));

    let on_disk = conversation_items_on_disk(&path);
    assert_eq!(on_disk.len(), 2);
    assert_eq!(system_content(&on_disk[0]), "sys");
}

#[tokio::test]
async fn old_build_request_keeps_empty_catalog_output() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.jsonl");
    let chat = ChatStateHandle::spawn(path, "sys".into()).await.unwrap();
    chat.push_user_message("hi".into()).await.unwrap();

    let via_old = chat.build_request(vec![], scope()).await.unwrap();
    let via_new = chat
        .build_request_with_extension_context(vec![], scope(), String::new())
        .await
        .unwrap();

    assert_eq!(via_old.request.items, via_new.request.items);
    assert_eq!(system_content(&via_old.request.items[0]), "sys");
    let items = chat.items().await.unwrap();
    assert_eq!(items, via_old.request.items);
}

#[tokio::test]
async fn larger_catalog_after_usage_raises_effective_input_estimate() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.jsonl");
    let chat = ChatStateHandle::spawn(path, "sys".into()).await.unwrap();
    chat.push_user_message("hi".into()).await.unwrap();

    let small = "name: tiny\ndescription: small catalog\nsource: project".to_string();
    let _ = chat
        .build_request_with_extension_context(vec![], scope(), small.clone())
        .await
        .unwrap();
    chat.record_usage(Some(TokenUsage {
        total_tokens: Some(100),
        completeness: UsageCompleteness::Complete,
        ..Default::default()
    }))
    .await
    .unwrap();

    let same = chat
        .build_request_with_extension_context(vec![], scope(), small)
        .await
        .unwrap();
    let same_estimate = estimate_items_tokens(&same.request.items);
    let same_effective = same.ledger.effective_input_tokens(same_estimate);
    assert_eq!(same.ledger.authoritative_total, Some(100));
    assert_eq!(same_effective, 100);

    let large = format!(
        "name: huge\ndescription: {}\nsource: project",
        "x".repeat(20_000)
    );
    let grown = chat
        .build_request_with_extension_context(vec![], scope(), large)
        .await
        .unwrap();
    let grown_estimate = estimate_items_tokens(&grown.request.items);
    let grown_effective = grown.ledger.effective_input_tokens(grown_estimate);
    assert!(
        grown.ledger.authoritative_total.is_none(),
        "catalog generation change must drop the old model count: {:?}",
        grown.ledger
    );
    assert!(
        grown_effective > same_effective,
        "effective={grown_effective} same={same_effective} full={grown_estimate}"
    );
}

#[tokio::test]
async fn compact_same_generation_keeps_listing_in_effective_input() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.jsonl");
    let chat = ChatStateHandle::spawn(path, "sys".into()).await.unwrap();
    chat.push_user_message("dropped-history".repeat(5_000))
        .await
        .unwrap();
    chat.push_user_message("keep".into()).await.unwrap();

    let listing = format!(
        "name: review\ndescription: {}\nsource: project",
        "L".repeat(8_000)
    );
    let before = chat
        .build_request_with_extension_context(vec![], scope(), listing.clone())
        .await
        .unwrap();
    let before_full = estimate_items_tokens(&before.request.items);
    chat.record_usage(Some(TokenUsage {
        total_tokens: Some(before_full),
        completeness: UsageCompleteness::Complete,
        ..Default::default()
    }))
    .await
    .unwrap();

    let items = chat.items().await.unwrap();
    let compacted = vec![items[0].clone(), items[2].clone()];
    chat.replace_items(compacted.clone()).await.unwrap();
    chat.reseed_after_compaction(&compacted).await.unwrap();

    let after = chat
        .build_request_with_extension_context(vec![], scope(), listing)
        .await
        .unwrap();
    let after_full = estimate_items_tokens(&after.request.items);
    let after_effective = after.ledger.effective_input_tokens(after_full);
    let disk_only = estimate_items_tokens(&chat.items().await.unwrap());
    let listing_tokens = after_full.saturating_sub(disk_only);

    assert_eq!(
        after.ledger.extension_generation,
        before.ledger.extension_generation
    );
    assert!(
        after.ledger.authoritative_total.is_some(),
        "same generation must keep the compact baseline: {:?}",
        after.ledger
    );
    assert!(
        after_full.saturating_sub(after_effective) < listing_tokens / 2,
        "effective={after_effective} full={after_full} disk={disk_only} listing={listing_tokens} ledger={:?}",
        after.ledger
    );
}
