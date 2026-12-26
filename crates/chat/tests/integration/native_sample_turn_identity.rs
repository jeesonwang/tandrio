use chat::{ChatError, ChatStateHandle};
use protocol::{
    ApiBackend, ClientMessageMeta, ContentBudget, ConversationItem, ConversationResponse,
    DisplaySource, ExecutionOwner, NativeAssistantDisplay, ProviderScope, TokenUsage, UserItem,
};

fn cancelled() -> ConversationItem {
    ConversationItem::TurnAborted(protocol::TurnAbortedItem {
        reason: "cancelled".into(),
    })
}

fn read_call(id: &str) -> ConversationItem {
    ConversationItem::assistant(
        "",
        vec![protocol::ToolCall {
            id: id.into(),
            name: "read_file".into(),
            arguments: "{}".into(),
        }],
    )
}

async fn legacy_chat() -> (tempfile::TempDir, ChatStateHandle) {
    let dir = tempfile::tempdir().unwrap();
    let chat = ChatStateHandle::spawn(dir.path().join("legacy.jsonl"), "system".into())
        .await
        .unwrap();
    (dir, chat)
}

async fn read_result(chat: &ChatStateHandle, id: &str, content: &str) {
    chat.push_item(read_call(id)).await.unwrap();
    chat.push_item(ConversationItem::tool_result(id, content))
        .await
        .unwrap();
}

async fn reopen(chat: ChatStateHandle) -> ChatStateHandle {
    let path = chat.path();
    chat.shutdown_history().await.unwrap();
    ChatStateHandle::load(path, "system".into()).await.unwrap()
}

async fn cancel_partial(chat: &ChatStateHandle) -> Result<(), ChatError> {
    let request = chat
        .build_request(
            vec![],
            ProviderScope::new(ApiBackend::ChatCompletions, "test", "model"),
        )
        .await?;
    let answer = ConversationItem::assistant_with_phase(
        "partial",
        vec![],
        Some(protocol::AssistantPhase::PartialAnswer),
    );
    chat.commit_sample(
        request.anchor,
        vec![answer, cancelled()],
        TokenUsage::default(),
        "",
    )
    .await?;
    Ok(())
}

#[tokio::test]
async fn cancel_upgrade_keeps_interrupted_repairs_synthetic() {
    let (_dir, chat) = legacy_chat().await;
    chat.push_item(read_call("pending")).await.unwrap();
    let chat = reopen(chat).await;
    assert!(matches!(
        chat.items().await.unwrap().last(),
        Some(ConversationItem::ToolResult(r)) if r.content == protocol::INTERRUPTED_TOOL_RESULT
    ));
    chat.push_user_message("next".into()).await.unwrap();
    chat.push_item(read_call("real")).await.unwrap();
    let mut actual = ConversationItem::tool_result("real", protocol::INTERRUPTED_TOOL_RESULT);
    if let ConversationItem::ToolResult(r) = &mut actual {
        r.ok = Some(true);
    }
    chat.push_item(actual).await.unwrap();
    chat.push_item(cancelled()).await.unwrap();
    let chat = reopen(chat).await;
    let bundle = chat.working_replay_bundle(false).await.unwrap().0;
    assert_eq!(
        bundle.tool_result_bindings[0].1.source,
        chat::ToolResultSource::Synthetic
    );
    assert_eq!(bundle.observed_calls(), [(4, 0, 5)]);
}

#[tokio::test]
async fn cancel_upgrade_uses_current_epoch_even_without_meta() {
    for partial in [false, true] {
        let (_dir, chat) = legacy_chat().await;
        chat.replace_items(vec![
            ConversationItem::system("system"),
            ConversationItem::indexed_user("first", 1),
        ])
        .await
        .unwrap();
        let epoch = chat.history_epoch().await.unwrap();
        assert!(epoch > 0);
        read_result(&chat, "read", "contents").await;
        chat.push_indexed_user_message("next".into(), 2)
            .await
            .unwrap();
        if partial {
            cancel_partial(&chat).await.unwrap();
        } else {
            chat.push_item(cancelled()).await.unwrap();
        }
        let path = chat.path();
        chat.shutdown_history().await.unwrap();
        std::fs::remove_file(chat::usage::meta_path_for(&path)).unwrap();
        let chat = ChatStateHandle::load(path, "system".into()).await.unwrap();
        assert_eq!(chat.history_epoch().await.unwrap(), epoch);
        let bundle = chat.working_replay_bundle(false).await.unwrap().0;
        assert_eq!(bundle.tool_batches[0].1.history_epoch, epoch);
        assert!(bundle.tool_result_bindings[0]
            .1
            .display_id
            .ends_with(&format!(":{epoch}:1")));
    }
}

#[tokio::test]
async fn cancel_upgrade_preserves_oversized_bound_result_and_other_batches() {
    let (_dir, chat) = legacy_chat().await;
    let content = "x".repeat(chat::MAX_JSONL_LINE_BYTES - 150);
    let ConversationItem::Assistant(mut pair) = read_call("big") else {
        unreachable!()
    };
    pair.tool_calls.push(protocol::ToolCall {
        id: "sibling".into(),
        name: "read_file".into(),
        arguments: "{}".into(),
    });
    chat.push_item(ConversationItem::Assistant(pair))
        .await
        .unwrap();
    chat.push_item(ConversationItem::tool_result("big", &content))
        .await
        .unwrap();
    chat.push_item(ConversationItem::tool_result("sibling", "ok"))
        .await
        .unwrap();
    read_result(&chat, "small", "ok").await;
    chat.push_user_message("next".into()).await.unwrap();
    chat.push_item(cancelled()).await.unwrap();
    let chat = reopen(chat).await;
    let bundle = chat.working_replay_bundle(false).await.unwrap().0;
    assert_eq!(bundle.items.last(), Some(&cancelled()));
    assert!(matches!(&bundle.items[2], ConversationItem::ToolResult(r) if r.content==content));
    assert_eq!(bundle.observed_calls(), [(4, 0, 5)]);
}

#[tokio::test]
async fn cancel_upgrade_meta_failure_rolls_back_before_retry() {
    let (_dir, chat) = legacy_chat().await;
    read_result(&chat, "read", "contents").await;
    chat.push_user_message("next".into()).await.unwrap();
    let original = std::fs::read(chat.path()).unwrap();
    let mut tmp = chat::usage::meta_path_for(&chat.path()).into_os_string();
    tmp.push(".tmp");
    std::fs::create_dir(&tmp).unwrap();
    assert!(cancel_partial(&chat).await.is_err());
    std::fs::remove_dir(&tmp).unwrap();
    let bundle = chat.working_replay_bundle(false).await.unwrap().0;
    assert!(!bundle.is_v4);
    assert_eq!(bundle.observed_calls(), [(1, 0, 2)]);
    assert_eq!(std::fs::read(chat.path()).unwrap(), original);
    cancel_partial(&chat).await.unwrap();
    let chat = reopen(chat).await;
    let bundle = chat.working_replay_bundle(false).await.unwrap().0;
    assert_eq!(bundle.observed_calls(), [(1, 0, 2)]);
    assert_eq!(bundle.items.last(), Some(&cancelled()));
}

#[tokio::test]
async fn cancelling_preserves_legacy_tool_observations_across_reload() {
    for partial in [false, true] {
        let (_dir, chat) = legacy_chat().await;
        chat.push_indexed_user_message("one".into(), 1)
            .await
            .unwrap();
        read_result(&chat, "read", "contents").await;
        chat.push_indexed_user_message("two".into(), 2)
            .await
            .unwrap();
        chat.capture_rewind_history(&chat.items().await.unwrap())
            .await
            .unwrap();
        if partial {
            cancel_partial(&chat).await.unwrap();
        } else {
            chat.push_item(cancelled()).await.unwrap();
        }
        let check = async |chat: &ChatStateHandle| {
            let working = chat.working_replay_bundle(false).await.unwrap().0;
            assert!(working.is_v4);
            assert_eq!(working.items.last(), Some(&cancelled()));
            let archive = chat.archived_replay_bundle().await.unwrap().unwrap();
            let merged = chat.replay_history_bundle().await.unwrap();
            for view in [&working, &archive, &merged] {
                assert_eq!(view.observed_calls(), [(2, 0, 3)]);
            }
            assert_eq!(merged.tool_result_bindings, working.tool_result_bindings);
        };
        check(&chat).await;
        let chat = reopen(chat).await;
        check(&chat).await;
        chat.capture_rewind_history(&chat.items().await.unwrap())
            .await
            .unwrap();
        let chat = reopen(chat).await;
        check(&chat).await;
    }
}

#[tokio::test]
async fn cancel_upgrade_keeps_archive_only_calls_separate_from_reused_live_ids() {
    let (_dir, chat) = legacy_chat().await;
    chat.push_indexed_user_message("first".into(), 1)
        .await
        .unwrap();
    read_result(&chat, "same", "archived").await;
    chat.capture_rewind_history(&chat.items().await.unwrap())
        .await
        .unwrap();
    chat.replace_items(vec![
        ConversationItem::system("system"),
        ConversationItem::indexed_user("second", 2),
    ])
    .await
    .unwrap();
    read_result(&chat, "same", "live").await;
    chat.push_item(cancelled()).await.unwrap();
    let check = async |chat: &ChatStateHandle| {
        let merged = chat.replay_history_bundle().await.unwrap();
        assert_eq!(merged.observed_calls(), [(2, 0, 3), (5, 0, 6)]);
        let bindings = merged.tool_result_bindings;
        assert_ne!(bindings[0].1.display_id, bindings[1].1.display_id);
        bindings
    };
    let before = check(&chat).await;
    let chat = reopen(chat).await;
    assert_eq!(check(&chat).await, before);
    chat.capture_rewind_history(&chat.items().await.unwrap())
        .await
        .unwrap();
    let chat = reopen(chat).await;
    assert_eq!(check(&chat).await, before);
}

#[tokio::test]
async fn archive_bindings_survive_the_first_live_watermark() {
    let (_dir, chat) = legacy_chat().await;
    chat.capture_rewind_history(&[
        ConversationItem::system("system"),
        ConversationItem::indexed_user("first", 1),
        read_call("archived"),
        ConversationItem::tool_result("archived", "contents"),
    ])
    .await
    .unwrap();
    chat.push_indexed_user_message("second".into(), 2)
        .await
        .unwrap();
    chat.push_item(cancelled()).await.unwrap();
    let before = chat.archived_replay_bundle().await.unwrap().unwrap();
    assert_eq!(before.observed_calls(), [(2, 0, 3)]);
    chat.push_items_batch(vec![ConversationItem::system_reminder("after")])
        .await
        .unwrap();
    let chat = reopen(chat).await;
    let after = chat.archived_replay_bundle().await.unwrap().unwrap();
    assert_eq!(after.tool_result_bindings, before.tool_result_bindings);
}

#[tokio::test]
async fn cancel_does_not_infer_unbound_v4_calls() {
    let (_dir, chat) = legacy_chat().await;
    chat.push_item(cancelled()).await.unwrap();
    read_result(&chat, "unbound", "contents").await;
    chat.capture_rewind_history(&chat.items().await.unwrap())
        .await
        .unwrap();
    let chat = reopen(chat).await;
    chat.push_item(cancelled()).await.unwrap();
    let chat = reopen(chat).await;
    assert!(chat
        .working_replay_bundle(false)
        .await
        .unwrap()
        .0
        .observed_calls()
        .is_empty());
    assert!(chat
        .replay_history_bundle()
        .await
        .unwrap()
        .observed_calls()
        .is_empty());
}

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
