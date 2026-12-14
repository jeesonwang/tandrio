use chat::{ChatError, ChatStateHandle};
use protocol::{ApiBackend, ContentBudget, ConversationItem, ProviderScope};

fn scope() -> ProviderScope {
    ProviderScope::new(ApiBackend::ChatCompletions, "native-request", "model")
}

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
    chat.push_item(ConversationItem::user("request body".repeat(256)))
        .await
        .unwrap();
    (dir, chat, budget)
}

#[tokio::test]
async fn native_request_escaped_payload_remains_paid_after_actor_close() {
    let (_dir, chat, budget) = fixture().await;
    let request = chat.build_request(vec![], scope()).await.unwrap();
    chat.replace_items(vec![]).await.unwrap();
    chat.shutdown_history().await.unwrap();
    drop(chat);
    assert!(
        budget.snapshot().bytes >= "request body".len() * 256,
        "escaped actual request body remains allocated and must remain paid: {:?}",
        budget.snapshot()
    );
    assert!(
        matches!(&request.request.items[1], ConversationItem::User(u) if u.content.starts_with("request body"))
    );
    drop(request);
    assert_eq!(budget.snapshot().bytes, 0);
    assert_eq!(budget.snapshot().items, 0);
}

#[tokio::test]
async fn native_request_full_quota_rejects_first_actual_request_copy() {
    for (items, bytes) in [(true, false), (false, true), (true, true)] {
        let (_dir, chat, budget) = fixture().await;
        let state = budget.snapshot();
        let pressure = budget
            .try_reserve(
                if items {
                    state.max_items - state.items
                } else {
                    0
                },
                if bytes {
                    state.max_bytes - state.bytes
                } else {
                    0
                },
            )
            .unwrap();
        let before = budget.snapshot();
        let result = chat.build_request(vec![], scope()).await;
        assert!(matches!(result, Err(ChatError::ContentBudgetExceeded)),
            "actual request copy must reject before allocation at items={items} bytes={bytes}: {result:?}");
        assert_eq!(budget.snapshot(), before);
        drop(pressure);
        chat.shutdown_history().await.unwrap();
    }
}

#[tokio::test]
async fn native_request_clone_shares_actual_body_under_full_quota() {
    let (_dir, chat, budget) = fixture().await;
    let request = chat.build_request(vec![], scope()).await.unwrap();
    let state = budget.snapshot();
    let pressure = budget
        .try_reserve(state.max_items - state.items, state.max_bytes - state.bytes)
        .unwrap();
    let cloned = request.clone();
    assert!(
        std::ptr::eq(
            request.request.items.as_ptr(),
            cloned.request.items.as_ptr()
        ),
        "cloning a frozen native request must share actual item storage"
    );
    drop(pressure);
    chat.replace_items(vec![]).await.unwrap();
    chat.shutdown_history().await.unwrap();
    drop(chat);
    drop(request);
    assert!(budget.snapshot().bytes > 0);
    assert!(
        matches!(&cloned.request.items[1], ConversationItem::User(u) if u.content.starts_with("request body"))
    );
    drop(cloned);
    assert_eq!(budget.snapshot().bytes, 0);
}

#[tokio::test]
async fn native_request_checked_edits_reject_without_changing_original() {
    let (_dir, chat, budget) = fixture().await;
    let mut user = ConversationItem::user("original user");
    if let ConversationItem::User(u) = &mut user {
        u.prompt_index = Some(42);
        u.images.push(protocol::ImageRef::Url {
            url: "https://example.com/image.png".into(),
        });
    }
    chat.push_item(user).await.unwrap();
    let payload = chat.build_request(vec![], scope()).await.unwrap().request;
    let mut builder = payload.clone().into_builder().unwrap();
    let state = budget.snapshot();
    let pressure = budget
        .try_reserve(state.max_items - state.items, state.max_bytes - state.bytes)
        .unwrap();
    assert!(builder
        .append_user_attachments(42, &["attachment".into()])
        .is_err());
    assert!(builder.filter_images(false).is_err());
    assert!(builder
        .set_reasoning(&protocol::ReasoningRequest::Effort("high".into()))
        .is_err());
    assert!(builder
        .set_route(&ProviderScope::new(
            ApiBackend::Responses,
            "other",
            "other-model"
        ))
        .is_err());
    assert_eq!(builder.items, payload.items);
    assert_eq!(builder.provider_scope, payload.provider_scope);
    assert_eq!(builder.reasoning, payload.reasoning);
    drop(pressure);
    builder
        .append_user_attachments(42, &["first".into(), "second".into()])
        .unwrap();
    assert!(builder.filter_images(false).unwrap());
    let edited = builder.freeze();
    assert!(
        matches!(&edited.items[2],ConversationItem::User(u) if u.content=="original user\n\nfirst\n\nsecond\n(image omitted: model does not support images)" && u.images.is_empty())
    );
    assert!(
        matches!(&payload.items[2],ConversationItem::User(u) if u.content=="original user" && u.images.len()==1)
    );
    drop(edited);
    drop(payload);
    chat.shutdown_history().await.unwrap();
}

#[tokio::test]
async fn native_request_late_budget_binds_aliases_and_rejects_foreign_ledger() {
    let dir = tempfile::tempdir().unwrap();
    let budget = ContentBudget::new(256, 1024 * 1024);
    let foreign = ContentBudget::new(256, 1024 * 1024);
    let chat = ChatStateHandle::spawn(dir.path().join("late.jsonl"), "system".into())
        .await
        .unwrap();
    let alias = chat.clone();
    let request = chat
        .build_request_with_extension_context_budget(
            vec![],
            scope(),
            String::new(),
            Some(budget.clone()),
        )
        .await
        .unwrap();
    assert!(request.request.belongs_to(&budget));
    let before = budget.snapshot();
    assert!(matches!(
        alias
            .build_request_with_extension_context_budget(
                vec![],
                scope(),
                String::new(),
                Some(foreign.clone())
            )
            .await,
        Err(ChatError::ContentBudgetExceeded)
    ));
    assert_eq!(budget.snapshot(), before);
    assert_eq!(foreign.snapshot().bytes, 0);
    let pressure = budget
        .try_reserve(
            before.max_items - before.items,
            before.max_bytes - before.bytes,
        )
        .unwrap();
    assert!(
        matches!(
            alias.build_request(vec![], scope()).await,
            Err(ChatError::ContentBudgetExceeded)
        ),
        "old API must use the original shared ledger after the first explicit binding"
    );
    drop(pressure);
    chat.shutdown_history().await.unwrap();
    drop((chat, alias, request));
    assert_eq!(budget.snapshot().bytes, 0);
}
