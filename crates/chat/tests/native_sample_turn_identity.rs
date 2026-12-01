use chat::{ChatError, ChatStateHandle};
use protocol::{
    ApiBackend, ClientMessageMeta, ContentBudget, ConversationItem, ConversationResponse,
    DisplaySource, ExecutionOwner, NativeAssistantDisplay, ProviderScope, TokenUsage, UserItem,
};

async fn fixture() -> (tempfile::TempDir, ChatStateHandle, u64) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("native.jsonl");
    let budget = ContentBudget::new(256, 1024 * 1024);
    let chat = ChatStateHandle::spawn_with_environment_budget(
        path.clone(),
        "system".into(),
        None,
        Some(budget),
    )
    .await
    .unwrap();
    let store = chat::ClientContentStore::open(&path).unwrap();
    let staged = store
        .stage(vec![
            serde_json::json!({"type": "text", "text": "client body"}),
        ])
        .await
        .unwrap();
    let prepared = store.publish_ready(staged).await.unwrap();
    let meta = ClientMessageMeta {
        message_id: "wire-message".into(),
        content_ref: prepared.content_ref().clone(),
        history_epoch: 0,
    };
    let index = chat.reserve_prompt_index().await.unwrap();
    chat.append_client_user(
        UserItem {
            content: "client body".into(),
            images: vec![],
            prompt_index: Some(index),
            skill_invocation: None,
            created_at: None,
            interjection: false,
            client_message: None,
            user_authored_text: None,
        },
        prepared,
        meta,
    )
    .await
    .unwrap();
    chat.associate_prompt_id("internal-turn", index)
        .await
        .unwrap();
    (dir, chat, index)
}

async fn commit(
    chat: &ChatStateHandle,
    turn: &str,
    session: &str,
    epoch: u64,
) -> Result<u64, ChatError> {
    let request = chat
        .build_request(
            vec![],
            ProviderScope::new(ApiBackend::ChatCompletions, "test", "model"),
        )
        .await
        .unwrap();
    let mut response = ConversationResponse::assistant("sample body", vec![]);
    let ConversationItem::Assistant(assistant) = &mut response.items[0] else {
        unreachable!()
    };
    assistant.display = Some(NativeAssistantDisplay {
        stream: None,
        id: "actual-sample-display".into(),
        source: DisplaySource {
            owner: ExecutionOwner {
                session_id: session.into(),
                executor_id: Some("executor".into()),
                turn_id: Some(turn.into()),
            },
            history_epoch: epoch,
        },
    });
    chat.commit_sample_display(
        request.anchor,
        response.items,
        TokenUsage::default(),
        "",
        None,
    )
    .await
}

#[tokio::test]
async fn sample_display_resolves_execution_turn_to_actual_user_position() {
    let (_dir, chat, _) = fixture().await;
    let result = commit(&chat, "internal-turn", "native", 0).await;
    chat.shutdown_history().await.unwrap();
    assert!(
        result.is_ok(),
        "wire message identity is independent of the actual execution binding: {result:?}"
    );
}

#[tokio::test]
async fn wire_message_identity_cannot_forge_execution_turn() {
    let (_dir, chat, _) = fixture().await;
    let before = chat.items().await.unwrap();
    let result = commit(&chat, "wire-message", "native", 0).await;
    let after = chat.items().await.unwrap();
    chat.shutdown_history().await.unwrap();
    assert!(
        matches!(result, Err(ChatError::ConcurrentMutation)),
        "wire ID alone is not an execution association: {result:?}"
    );
    assert_eq!(&*after, &*before);
}

#[tokio::test]
async fn sample_scope_and_interjection_keep_actual_execution_boundary() {
    for (turn, session, epoch, accepted) in [
        ("internal-turn", "native", 0, true),
        ("wrong-turn", "native", 0, false),
        ("internal-turn", "foreign", 0, false),
        ("internal-turn", "native", 1, false),
    ] {
        let (_dir, chat, _) = fixture().await;
        chat.push_item(ConversationItem::User(UserItem {
            content: "steered interjection".into(),
            images: vec![],
            prompt_index: None,
            skill_invocation: None,
            created_at: None,
            interjection: true,
            client_message: None,
            user_authored_text: None,
        }))
        .await
        .unwrap();
        let result = commit(&chat, turn, session, epoch).await;
        chat.shutdown_history().await.unwrap();
        if accepted {
            assert!(result.is_ok(), "{result:?}");
        } else {
            assert!(
                matches!(result, Err(ChatError::ConcurrentMutation)),
                "{result:?}"
            );
        }
    }
}

#[tokio::test]
async fn no_indexed_user_preserves_legacy_scope_checks() {
    // Existing compact/legacy compatibility is scope-only, not a turn proof.
    for (session, epoch, accepted) in [
        ("native", 0, true),
        ("foreign", 0, false),
        ("native", 1, false),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let chat = ChatStateHandle::spawn_with_environment_budget(
            dir.path().join("native.jsonl"),
            "compact summary without user".into(),
            None,
            Some(ContentBudget::new(256, 1024 * 1024)),
        )
        .await
        .unwrap();
        let result = commit(&chat, "active-compact", session, epoch).await;
        chat.shutdown_history().await.unwrap();
        if accepted {
            assert!(result.is_ok(), "{result:?}");
        } else {
            assert!(
                matches!(result, Err(ChatError::ConcurrentMutation)),
                "{result:?}"
            );
        }
    }
}

#[tokio::test]
async fn turn_association_lookup_is_bound_to_the_committed_history_epoch() {
    let (_dir, chat, index) = fixture().await;
    assert_eq!(
        chat.prompt_index_for_turn("internal-turn", 0)
            .await
            .unwrap(),
        Some(index)
    );
    assert_eq!(
        chat.prompt_index_for_turn("wire-message", 0).await.unwrap(),
        None
    );
    assert!(matches!(
        chat.prompt_index_for_turn("internal-turn", 1).await,
        Err(ChatError::ConcurrentMutation)
    ));
    let snapshot = chat.items().await.unwrap();
    let replacement = snapshot.try_to_mutable().unwrap();
    drop(snapshot);
    chat.replace_items(replacement).await.unwrap();
    let epoch = chat.history_epoch().await.unwrap();
    assert!(epoch > 0);
    assert_eq!(
        chat.prompt_index_for_turn("internal-turn", epoch)
            .await
            .unwrap(),
        Some(index)
    );
    assert!(matches!(
        chat.prompt_index_for_turn("internal-turn", 0).await,
        Err(ChatError::ConcurrentMutation)
    ));
    chat.shutdown_history().await.unwrap();
}
