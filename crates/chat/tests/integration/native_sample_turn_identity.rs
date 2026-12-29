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

fn child_result() -> protocol::AgentMessageDraft {
    protocol::AgentMessageDraft {
        message_id: "result".into(),
        sender_session_id: "child".into(),
        sender_path: "/root/worker".into(),
        recipient_session_id: "legacy".into(),
        recipient_path: "/root".into(),
        kind: protocol::AgentMessageKind::TurnResult,
        turn_id: Some("turn".into()),
        status: Some(protocol::AgentTurnStatus::Completed),
        body: "done".into(),
        background_tasks: None,
        truncated: false,
    }
}

#[tokio::test]
async fn batch_agent_message_preserves_reviewed_tools_across_upgrade_and_reload() {
    let (_dir, chat) = legacy_chat().await;
    read_result(&chat, "first", "contents").await;
    chat.push_items_batch(vec![
        ConversationItem::assistant(
            "",
            vec![protocol::ToolCall {
                id: "lookup".into(),
                name: "tool_search".into(),
                arguments: r#"{"query":"select:wait_agent"}"#.into(),
            }],
        ),
        ConversationItem::tool_result("lookup", "reviewed"),
        ConversationItem::AgentMessage(child_result().into_item(1)),
        ConversationItem::system_reminder("after"),
    ])
    .await
    .unwrap();
    let check = async |chat: &ChatStateHandle| {
        let bundle = chat.working_replay_bundle(false).await.unwrap().0;
        assert!(bundle.is_v4);
        assert_eq!(bundle.observed_calls(), [(1, 0, 2), (3, 0, 4)]);
        let request = chat
            .build_request(
                vec![],
                ProviderScope::new(ApiBackend::ChatCompletions, "test", "model"),
            )
            .await
            .unwrap();
        assert_eq!(request.observed_tool_search_rows.as_slice(), &[4]);
    };
    check(&chat).await;
    check(&reopen(chat).await).await;
}

#[tokio::test]
async fn agent_message_preserves_reviewed_tools_across_upgrade_and_reload() {
    let (_dir, chat) = legacy_chat().await;
    chat.push_user_message("delegate".into()).await.unwrap();
    chat.push_item(ConversationItem::assistant(
        "",
        vec![protocol::ToolCall {
            id: "lookup".into(),
            name: "tool_search".into(),
            arguments: r#"{"query":"select:wait_agent"}"#.into(),
        }],
    ))
    .await
    .unwrap();
    chat.push_item(ConversationItem::tool_result("lookup", "reviewed"))
        .await
        .unwrap();
    chat.append_agent_message(child_result()).await.unwrap();
    let check = async |chat: &ChatStateHandle| {
        let bundle = chat.working_replay_bundle(false).await.unwrap().0;
        assert!(bundle.is_v4);
        assert_eq!(bundle.observed_calls(), [(2, 0, 3)]);
        let request = chat
            .build_request(
                vec![],
                ProviderScope::new(ApiBackend::ChatCompletions, "test", "model"),
            )
            .await
            .unwrap();
        assert_eq!(request.observed_tool_search_rows.as_slice(), &[3]);
    };
    check(&chat).await;
    check(&reopen(chat).await).await;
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
async fn cancel_upgrade_deduplicates_the_compacted_legacy_tail_across_views() {
    for partial in [false, true] {
        let (_dir, chat) = legacy_chat().await;
        for index in 1..=2 {
            chat.push_indexed_user_message(format!("question {index}"), index)
                .await
                .unwrap();
            read_result(&chat, "same", "unchanged").await;
        }
        let history = chat.items().await.unwrap();
        chat.capture_rewind_history(&history).await.unwrap();
        let compact = chat::assemble_compacted_history(&history, "retained summary").unwrap();
        chat.replace_items(compact).await.unwrap();
        assert!(!chat.working_replay_bundle(false).await.unwrap().0.is_v4);
        chat.push_indexed_user_message("interrupt".into(), 3)
            .await
            .unwrap();
        if partial {
            cancel_partial(&chat).await.unwrap();
        } else {
            chat.push_item(cancelled()).await.unwrap();
        }
        let check = async |chat: &ChatStateHandle| {
            let working = chat.working_replay_bundle(false).await.unwrap().0;
            assert_eq!(working.observed_calls().len(), 1);
            let current_id = &working.tool_result_bindings[0].1.display_id;
            let rewind = chat.rewind_history().await.unwrap();
            let tasks = chat.task_history().await.unwrap().0;
            let merged = chat.replay_history_bundle().await.unwrap();
            let results = |items: &[ConversationItem]| {
                items
                    .iter()
                    .filter(|row| matches!(row, ConversationItem::ToolResult(_)))
                    .count()
            };
            assert_eq!(
                (
                    results(&rewind),
                    results(&tasks),
                    merged.observed_calls().len()
                ),
                (2, 2, 2)
            );
            assert_ne!(merged.tool_result_bindings[0].1.display_id, *current_id);
            assert_eq!(&merged.tool_result_bindings[1].1.display_id, current_id);
            assert_eq!(merged.items.last(), Some(&cancelled()));
            merged.tool_result_bindings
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
}

async fn commit_bound_read(
    chat: &ChatStateHandle,
    mut rows: Vec<ConversationItem>,
) -> Result<String, ChatError> {
    rows.push(read_call("read"));
    let expected_rows = rows.len();
    let request = chat
        .build_request(
            vec![],
            ProviderScope::new(ApiBackend::ChatCompletions, "test", "model"),
        )
        .await
        .unwrap();
    let batch = chat
        .commit_sample_with_batch(
            request.anchor,
            rows,
            TokenUsage::default(),
            "",
            None,
            Some(chat::ToolBatchRequest {
                mode: chat::ToolBatchMode::Normal,
                turn_id: "p1".into(),
                executor_id: "exec".into(),
                session_id: "sess".into(),
            }),
        )
        .await?
        .tool_batch
        .unwrap();
    assert_eq!(batch.assistant_count, expected_rows);
    let ConversationItem::ToolResult(result) = ConversationItem::tool_result("read", "contents")
    else {
        unreachable!()
    };
    chat.push_tool_result_with_binding(
        result,
        Some(chat::ToolResultBinding {
            version: chat::TOOL_RESULT_BINDING_VERSION,
            batch_id: batch.batch_id,
            assistant_offset: expected_rows - 1,
            raw_index: 0,
            display_id: batch.entries[0].display_id.clone().unwrap(),
            provider_call_id: "read".into(),
            source: chat::ToolResultSource::Observed,
        }),
    )
    .await?;
    Ok(batch.entries[0].display_id.clone().unwrap())
}

#[tokio::test]
async fn cancel_upgrade_after_system_and_environment_refresh_keeps_the_last_call_once() {
    let (_dir, chat) = legacy_chat().await;
    chat.push_indexed_user_message("one".into(), 1)
        .await
        .unwrap();
    read_result(&chat, "read", "contents").await;
    chat.capture_rewind_history(&chat.items().await.unwrap())
        .await
        .unwrap();
    let path = chat.path();
    chat.shutdown_history().await.unwrap();
    let chat = ChatStateHandle::load_with_environment(
        path,
        "new system".into(),
        Some("<environment_context>refreshed</environment_context>".into()),
    )
    .await
    .unwrap();
    chat.push_indexed_user_message("two".into(), 2)
        .await
        .unwrap();
    chat.push_item(cancelled()).await.unwrap();
    let working = chat.working_replay_bundle(false).await.unwrap().0;
    assert_eq!(working.observed_calls(), [(3, 0, 4)]);
    let check = async |chat: &ChatStateHandle| {
        let replay = chat.replay_history_bundle().await.unwrap();
        assert_eq!(replay.observed_calls().len(), 1);
        assert_eq!(
            replay.tool_result_bindings[0].1,
            working.tool_result_bindings[0].1
        );
    };
    check(&chat).await;
    let chat = reopen(chat).await;
    check(&chat).await;
}

#[tokio::test]
async fn cancel_upgrade_after_capture_without_new_summary_keeps_each_call_once() {
    let (_dir, chat) = legacy_chat().await;
    for index in 1..=2 {
        chat.push_indexed_user_message(format!("question {index}"), index)
            .await
            .unwrap();
        read_result(&chat, "same", "unchanged").await;
    }
    let history = chat.items().await.unwrap();
    chat.capture_rewind_history(&history).await.unwrap();
    chat.replace_items(chat::assemble_compacted_history(&history, "first").unwrap())
        .await
        .unwrap();
    chat.push_indexed_user_message("later".into(), 3)
        .await
        .unwrap();
    read_result(&chat, "same", "unchanged").await;
    // The sidecar was saved, but publication of the next summary failed.
    chat.capture_rewind_history(&chat.items().await.unwrap())
        .await
        .unwrap();
    chat.push_indexed_user_message("interrupt".into(), 4)
        .await
        .unwrap();
    chat.push_item(cancelled()).await.unwrap();
    let chat = reopen(chat).await;
    let working = chat.working_replay_bundle(false).await.unwrap().0;
    let replay = chat.replay_history_bundle().await.unwrap();
    assert_eq!(replay.observed_calls().len(), 3);
    assert_eq!(working.observed_calls().len(), 2);
    for (old, live) in replay.tool_result_bindings[1..]
        .iter()
        .zip(&working.tool_result_bindings)
    {
        assert_eq!(old.1, live.1);
    }
    chat.capture_rewind_history(&chat.items().await.unwrap())
        .await
        .unwrap();
    let chat = reopen(chat).await;
    assert_eq!(
        chat.replay_history_bundle()
            .await
            .unwrap()
            .tool_result_bindings,
        replay.tool_result_bindings
    );
}

#[tokio::test]
async fn agent_message_preserves_legacy_bindings_before_a_later_cancel() {
    let (_dir, chat) = legacy_chat().await;
    chat.push_indexed_user_message("one".into(), 1)
        .await
        .unwrap();
    read_result(&chat, "read", "contents").await;
    chat.append_agent_message(protocol::AgentMessageDraft {
        message_id: "completion".into(),
        sender_session_id: "worker".into(),
        sender_path: "/root/worker".into(),
        recipient_session_id: "legacy".into(),
        recipient_path: "/root".into(),
        kind: protocol::AgentMessageKind::Message,
        turn_id: None,
        status: None,
        body: "done".into(),
        background_tasks: None,
        truncated: false,
    })
    .await
    .unwrap();
    let upgraded = chat.working_replay_bundle(false).await.unwrap().0;
    assert!(upgraded.is_v4);
    assert_eq!(upgraded.observed_calls(), [(2, 0, 3)]);
    chat.push_item(cancelled()).await.unwrap();
    let chat = reopen(chat).await;
    assert_eq!(
        chat.replay_history_bundle()
            .await
            .unwrap()
            .tool_result_bindings,
        upgraded.tool_result_bindings
    );
}

#[tokio::test]
async fn first_required_tool_migrates_legacy_history_before_a_later_cancel() {
    let (_dir, chat) = legacy_chat().await;
    for index in 1..=2 {
        chat.push_indexed_user_message(format!("question {index}"), index)
            .await
            .unwrap();
        read_result(&chat, "read", "contents").await;
    }
    let history = chat.items().await.unwrap();
    chat.capture_rewind_history(&history).await.unwrap();
    chat.replace_items(chat::assemble_compacted_history(&history, "summary").unwrap())
        .await
        .unwrap();
    chat.push_indexed_user_message("new tool".into(), 3)
        .await
        .unwrap();
    let original = std::fs::read(chat.path()).unwrap();
    let mut tmp = chat::usage::meta_path_for(&chat.path()).into_os_string();
    tmp.push(".tmp");
    std::fs::create_dir(&tmp).unwrap();
    assert!(commit_bound_read(&chat, vec![]).await.is_err());
    std::fs::remove_dir(&tmp).unwrap();
    assert_eq!(std::fs::read(chat.path()).unwrap(), original);
    assert!(!chat.working_replay_bundle(false).await.unwrap().0.is_v4);

    let last_id = commit_bound_read(&chat, vec![]).await.unwrap();
    chat.push_item(cancelled()).await.unwrap();
    let chat = reopen(chat).await;
    let working = chat.working_replay_bundle(false).await.unwrap().0;
    assert_eq!(working.observed_calls().len(), 2);
    let replay = chat.replay_history_bundle().await.unwrap();
    assert_eq!(replay.observed_calls().len(), 3);
    assert_eq!(replay.tool_result_bindings[2].1.display_id, last_id);
    assert_eq!(
        replay.tool_result_bindings[1].1,
        working.tool_result_bindings[0].1
    );
    assert_ne!(working.tool_result_bindings[0].1.display_id, last_id);
}

#[tokio::test]
async fn clipped_progress_preserves_cancelled_legacy_call() {
    check_clipped_progress(true).await;
}

#[tokio::test]
async fn clipped_progress_preserves_v4_call() {
    check_clipped_progress(false).await;
}

async fn check_clipped_progress(legacy: bool) {
    let (_dir, chat) = legacy_chat().await;
    chat.push_indexed_user_message("one".into(), 1)
        .await
        .unwrap();
    let progress = ConversationItem::assistant_with_phase(
        "progress ".repeat(512),
        vec![],
        Some(protocol::AssistantPhase::Commentary),
    );
    if legacy {
        chat.push_item(progress).await.unwrap();
        read_result(&chat, "read", "contents").await;
    } else {
        commit_bound_read(&chat, vec![progress]).await.unwrap();
    }
    let snapshot = chat.snapshot_for_compact().await.unwrap();
    assert_eq!(snapshot.is_v4, !legacy);
    let candidate = chat::assemble_compacted_history_with(
        &snapshot.items,
        "summary",
        chat::CompactAssembleOptions {
            tail_token_budget: 128,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(candidate[2], snapshot.items[3]);
    chat.capture_rewind_history(&snapshot.items).await.unwrap();
    assert!(
        chat.commit_compact(
            snapshot,
            candidate,
            chat::CompactCommitBudget {
                context_window: u64::MAX,
                estimate: std::sync::Arc::new(chat::estimate_items_tokens),
            }
        )
        .await
        .unwrap()
        .applied
    );
    chat.push_indexed_user_message("two".into(), 2)
        .await
        .unwrap();
    chat.push_item(cancelled()).await.unwrap();
    let check = async |chat: &ChatStateHandle| {
        let working = chat.working_replay_bundle(false).await.unwrap().0;
        assert_eq!(working.observed_calls(), [(2, 0, 3)], "legacy={legacy}");
        let merged = chat.replay_history_bundle().await.unwrap();
        assert_eq!(merged.observed_calls(), [(3, 0, 4)], "legacy={legacy}");
        assert_eq!(
            merged
                .items
                .iter()
                .filter(|r| matches!(r, ConversationItem::ToolResult(_)))
                .count(),
            1
        );
        assert_eq!(
            working.tool_result_bindings[0].1.display_id,
            merged.tool_result_bindings[0].1.display_id
        );
        merged.tool_result_bindings
    };
    let bindings = check(&chat).await;
    let chat = reopen(chat).await;
    assert_eq!(check(&chat).await, bindings);
    chat.capture_rewind_history(&chat.items().await.unwrap())
        .await
        .unwrap();
    let chat = reopen(chat).await;
    assert_eq!(check(&chat).await, bindings);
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
        fallback: None,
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
