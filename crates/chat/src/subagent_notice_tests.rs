use std::sync::Arc;

use protocol::{
    AgentMessageDraft, AgentMessageItem, AgentMessageKind, AgentTurnStatus, ApiBackend,
    BackgroundTaskNoticeDraft, BackgroundTaskNoticeEntry, BackgroundTaskNoticeStatus,
    ConversationItem, ProviderScope, SessionMetaItem, TokenUsage, ToolCall, TurnAbortedItem,
    UsageCompleteness, ENVIRONMENT_CONTEXT_CLOSE_TAG, ENVIRONMENT_CONTEXT_OPEN_TAG,
};

use crate::persist_fault::fail_atomic_replace_for;
use crate::{
    assemble_compacted_history, assemble_compacted_history_with, drop_extra_compaction_reminders,
    fit_skeleton_working_tail, is_compactable, is_fork_boundary_reminder, last_turn_anchor_index,
    last_user_index, merge_rewind_history, overlay_live_envelope, prepare_compact_history,
    prepare_lossy_history, ChatError, ChatStateHandle, CompactAssembleOptions, CompactCommitBudget,
    RequestAnchor, CONTINUATION_PREFIX,
};

fn scope() -> ProviderScope {
    ProviderScope::new(ApiBackend::ChatCompletions, "test", "notice-model")
}

fn draft(agent: &str, submission: &str, message: impl Into<String>) -> AgentMessageDraft {
    AgentMessageDraft {
        message_id: format!("{agent}-{submission}"),
        sender_session_id: format!("sess-{agent}"),
        sender_path: format!("/root/{agent}"),
        recipient_session_id: "sess-root".into(),
        recipient_path: "/root".into(),
        kind: AgentMessageKind::TurnResult,
        turn_id: Some(submission.into()),
        status: Some(AgentTurnStatus::Completed),
        body: message.into(),
        background_tasks: None,
        truncated: false,
    }
}

fn bg_draft(delivery_id: &str, task_id: &str, summary: &str) -> BackgroundTaskNoticeDraft {
    BackgroundTaskNoticeDraft {
        delivery_id: delivery_id.into(),
        entries: vec![BackgroundTaskNoticeEntry {
            task_id: task_id.into(),
            status: BackgroundTaskNoticeStatus::Completed,
            exit_code: Some(0),
            signal: None,
            duration_ms: Some(150),
            label: "test-task".into(),
            output_note: None,
            cleanup_unconfirmed: false,
        }],
        remaining_pending: 0,
        summary: summary.into(),
    }
}

fn notices(items: &[ConversationItem]) -> Vec<&AgentMessageItem> {
    items
        .iter()
        .filter_map(|item| match item {
            ConversationItem::AgentMessage(notice) => Some(notice),
            _ => None,
        })
        .collect()
}

fn call(id: &str) -> ToolCall {
    ToolCall {
        id: id.into(),
        name: "lookup".into(),
        arguments: "{}".into(),
    }
}

async fn open_chat() -> (ChatStateHandle, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("notice.jsonl");
    let chat = ChatStateHandle::spawn(path, "sys".into()).await.unwrap();
    (chat, dir)
}

fn complete(total: u64) -> TokenUsage {
    TokenUsage {
        total_tokens: Some(total),
        completeness: UsageCompleteness::Complete,
        ..TokenUsage::default()
    }
}

fn budget(window: u64, estimate: u64) -> CompactCommitBudget {
    CompactCommitBudget {
        context_window: window,
        estimate: Arc::new(move |_items| estimate),
    }
}

#[tokio::test]
async fn subagent_notice_preserves_tool_pairing() {
    let (chat, _chat_dir) = open_chat().await;
    chat.push_user_message("ask".into()).await.unwrap();
    chat.push_item(ConversationItem::assistant(
        "calls",
        vec![call("call-a"), call("call-b")],
    ))
    .await
    .unwrap();
    let first = chat
        .append_agent_message(draft("agent", "sub-1", "notice-mid"))
        .await
        .unwrap();
    chat.push_item(ConversationItem::tool_result("call-a", "result-a"))
        .await
        .unwrap();
    chat.append_agent_message(draft("agent", "sub-2", "notice-between"))
        .await
        .unwrap();
    chat.push_item(ConversationItem::tool_result("call-b", "result-b"))
        .await
        .unwrap();
    let stored = chat.items().await.unwrap();
    let messages: Vec<&str> = notices(&stored)
        .iter()
        .map(|notice| notice.body.as_str())
        .collect();
    assert_eq!(messages, ["notice-mid", "notice-between"]);
    let call_at = stored
        .iter()
        .position(|item| matches!(item, ConversationItem::Assistant(_)))
        .unwrap();
    let mid_at = stored
        .iter()
        .position(
            |item| matches!(item, ConversationItem::AgentMessage(n) if n.body == "notice-mid"),
        )
        .unwrap();
    let result_a = stored
        .iter()
        .position(|item| matches!(item, ConversationItem::ToolResult(r) if r.content == "result-a"))
        .unwrap();
    assert!(call_at < mid_at && mid_at < result_a);

    let built = chat.build_request(Vec::new(), scope()).await.unwrap();
    assert!(
        !format!("{:?}", built.request.items).contains("interrupted"),
        "{:?}",
        built.request.items
    );
    let path = chat.path();
    chat.shutdown_history().await.unwrap();
    drop(chat);
    let reloaded = ChatStateHandle::load(path, "sys".into()).await.unwrap();
    let reloaded_items = reloaded.items().await.unwrap();
    assert!(
        !format!("{reloaded_items:?}").contains("interrupted"),
        "{reloaded_items:?}"
    );
    assert_eq!(notices(&reloaded_items).len(), 2);

    let duplicate = reloaded
        .append_agent_message(draft("agent", "sub-1", "other-body"))
        .await
        .unwrap();
    assert_eq!(duplicate.notice_seq, first.notice_seq);
    assert_eq!(notices(&reloaded.items().await.unwrap()).len(), 2);

    let (broken, _broken_dir) = open_chat().await;
    broken
        .push_item(ConversationItem::assistant("calls", vec![call("only")]))
        .await
        .unwrap();
    broken
        .append_agent_message(draft("agent", "gap", "between"))
        .await
        .unwrap();
    broken.push_user_message("real-user".into()).await.unwrap();
    let path = broken.path();
    broken.shutdown_history().await.unwrap();
    drop(broken);
    let repaired = ChatStateHandle::load(path, "sys".into()).await.unwrap();
    let items = repaired.items().await.unwrap();
    assert!(items.iter().any(|item| matches!(item, ConversationItem::ToolResult(r) if r.content == protocol::INTERRUPTED_TOOL_RESULT && r.tool_call_id == "only")));
    let user_at = items
        .iter()
        .position(|item| matches!(item, ConversationItem::User(u) if u.content == "real-user"))
        .unwrap();
    let synthetic = items
        .iter()
        .position(
            |item| matches!(item, ConversationItem::ToolResult(r) if r.content == protocol::INTERRUPTED_TOOL_RESULT),
        )
        .unwrap();
    assert!(synthetic < user_at, "{items:?}");
}

#[tokio::test]
async fn subagent_notice_preserves_inflight_usage() {
    let (chat, _chat_dir) = open_chat().await;
    chat.push_user_message("ask".into()).await.unwrap();
    let built = chat.build_request(Vec::new(), scope()).await.unwrap();
    let anchor: RequestAnchor = built.anchor.clone();
    assert_eq!(anchor.notice_seq, 0);
    let receipt = chat
        .append_agent_message(draft("agent", "inflight", "n".repeat(40)))
        .await
        .unwrap();
    assert!(receipt.notice_seq > anchor.notice_seq);
    chat.commit_sample(
        anchor.clone(),
        vec![ConversationItem::assistant("reply", Vec::new())],
        complete(1000),
        "",
    )
    .await
    .unwrap();
    let ledger = chat.usage_snapshot().await.unwrap();
    assert_eq!(ledger.authoritative_total, Some(1000));
    assert_eq!(ledger.authoritative_notice_seq, anchor.notice_seq);
    let stored_items = chat.items().await.unwrap();
    let expected_tokens = notices(&stored_items)
        .into_iter()
        .map(|msg| protocol::agent_message_fragment(msg).len())
        .sum::<usize>()
        .div_ceil(4) as u64;
    assert_eq!(ledger.estimated_since_model, expected_tokens);
    assert_eq!(
        ledger.usage_anchor_item_count,
        chat.items().await.unwrap().len() as u64
    );
    let path = chat.path();
    chat.shutdown_history().await.unwrap();
    drop(chat);
    let reloaded = ChatStateHandle::load(path, "sys".into()).await.unwrap();
    let restored = reloaded.usage_snapshot().await.unwrap();
    assert_eq!(restored.authoritative_total, Some(1000));
    assert_eq!(restored.authoritative_notice_seq, anchor.notice_seq);
    assert_eq!(restored.estimated_since_model, ledger.estimated_since_model);

    let next = reloaded.build_request(Vec::new(), scope()).await.unwrap();
    assert!(next.anchor.notice_seq >= receipt.notice_seq);
    reloaded
        .commit_sample(
            next.anchor.clone(),
            vec![ConversationItem::assistant("second", Vec::new())],
            complete(2000),
            "",
        )
        .await
        .unwrap();
    let second = reloaded.usage_snapshot().await.unwrap();
    assert_eq!(second.authoritative_total, Some(2000));
    assert_eq!(second.estimated_since_model, 0);
    assert_eq!(second.authoritative_notice_seq, next.anchor.notice_seq);

    let (missing, _missing_dir) = open_chat().await;
    missing.push_user_message("ask".into()).await.unwrap();
    let built = missing.build_request(Vec::new(), scope()).await.unwrap();
    missing
        .commit_sample(
            built.anchor.clone(),
            vec![ConversationItem::assistant("plain", Vec::new())],
            TokenUsage::default(),
            "",
        )
        .await
        .unwrap();
    let ledger = missing.usage_snapshot().await.unwrap();
    assert_eq!(ledger.authoritative_total, None);
    let full = crate::estimate_items_tokens(&missing.items().await.unwrap());
    assert_eq!(ledger.effective_input_tokens(full), full);

    let (stale, _stale_dir) = open_chat().await;
    stale.push_user_message("ask".into()).await.unwrap();
    let built = stale.build_request(Vec::new(), scope()).await.unwrap();
    stale.push_user_message("edit".into()).await.unwrap();
    let err = stale
        .commit_sample(
            built.anchor,
            vec![ConversationItem::assistant("stale", Vec::new())],
            complete(50),
            "",
        )
        .await
        .expect_err("stale anchor");
    assert!(matches!(err, ChatError::ConcurrentMutation));
    assert_eq!(
        stale.usage_snapshot().await.unwrap().authoritative_total,
        None
    );

    let (failed, _failed_dir) = open_chat().await;
    failed.push_user_message("ask".into()).await.unwrap();
    let built = failed.build_request(Vec::new(), scope()).await.unwrap();
    let kept = failed
        .append_agent_message(draft("agent", "kept", "kept-notice"))
        .await
        .unwrap();
    fail_atomic_replace_for(failed.path());
    let err = failed
        .commit_sample(
            built.anchor,
            vec![ConversationItem::assistant("nope", Vec::new())],
            complete(77),
            "",
        )
        .await
        .expect_err("rewrite fault");
    assert!(matches!(err, ChatError::PersistenceFailed(_)));
    let items = failed.items().await.unwrap();
    assert!(notices(&items)
        .iter()
        .any(|notice| notice.notice_seq == kept.notice_seq));
    assert_eq!(
        failed.usage_snapshot().await.unwrap().authoritative_total,
        None
    );
}

#[tokio::test]
async fn incomplete_usage_drops_stale_authoritative_total() {
    let (chat, _chat_dir) = open_chat().await;
    chat.push_user_message("ask".into()).await.unwrap();
    let built = chat.build_request(Vec::new(), scope()).await.unwrap();
    chat.commit_sample(
        built.anchor,
        vec![ConversationItem::assistant("first", Vec::new())],
        complete(1000),
        "",
    )
    .await
    .unwrap();
    let next = chat.build_request(Vec::new(), scope()).await.unwrap();
    chat.commit_sample(
        next.anchor,
        vec![ConversationItem::assistant("b".repeat(8_000), Vec::new())],
        TokenUsage::default(),
        "",
    )
    .await
    .unwrap();
    let ledger = chat.usage_snapshot().await.unwrap();
    assert_eq!(ledger.authoritative_total, None);
    let full = crate::estimate_items_tokens(&chat.items().await.unwrap());
    assert_ne!(full, 1000);
    assert_eq!(ledger.effective_input_tokens(full), full);
    let path = chat.path();
    chat.shutdown_history().await.unwrap();
    drop(chat);
    let reloaded = ChatStateHandle::load(path, "sys".into()).await.unwrap();
    let restored = reloaded.usage_snapshot().await.unwrap();
    assert_eq!(restored.authoritative_total, None);
    let restored_full = crate::estimate_items_tokens(&reloaded.items().await.unwrap());
    assert_eq!(
        restored.effective_input_tokens(restored_full),
        restored_full
    );
}

#[tokio::test]
async fn compact_mismatch_keeps_notice_receipt() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.jsonl");
    let system = serde_json::to_string(&ConversationItem::system("sys")).unwrap();
    std::fs::write(&path, format!("{system}\n")).unwrap();
    let mut meta = crate::usage::SessionMeta::new(1, 4, crate::usage::TokenLedger::default());
    meta.usage.authoritative_total = Some(1000);
    meta.notice_seq_high_water = 1;
    meta.notice_receipts
        .insert(crate::usage::agent_turn_result_key("sess-agent", "sub"), 1);
    crate::usage::write_meta_atomic(&crate::usage::meta_path_for(&path), &meta).unwrap();
    let chat = ChatStateHandle::load(path, "sys".into()).await.unwrap();
    assert_eq!(
        chat.usage_snapshot().await.unwrap().authoritative_total,
        None
    );
    let receipt = chat
        .append_agent_message(draft("agent", "sub", "again"))
        .await
        .unwrap();
    assert_eq!(receipt.notice_seq, 1);
    assert!(notices(&chat.items().await.unwrap()).is_empty());
}

#[tokio::test]
async fn prompt_index_repair_keeps_notice_receipts() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.jsonl");
    let system = serde_json::to_string(&ConversationItem::system("sys")).unwrap();
    let user = serde_json::to_string(&ConversationItem::indexed_user("hi", 3)).unwrap();
    std::fs::write(&path, format!("{system}\n{user}\n")).unwrap();
    let mut meta = crate::usage::SessionMeta::new(1, 2, crate::usage::TokenLedger::default());
    meta.history_epoch = 4;
    meta.notice_seq_high_water = 9;
    meta.notice_receipts
        .insert(crate::usage::agent_turn_result_key("sess-agent", "sub"), 9);
    crate::usage::write_meta_atomic(&crate::usage::meta_path_for(&path), &meta).unwrap();

    let chat = ChatStateHandle::load(path.clone(), "sys".into())
        .await
        .unwrap();
    let stored = crate::usage::read_meta(&crate::usage::meta_path_for(&path))
        .unwrap()
        .unwrap();
    assert_eq!(stored.history_epoch, 4);
    assert_eq!(stored.notice_seq_high_water, 9);
    assert_eq!(
        stored
            .notice_receipts
            .get(&crate::usage::agent_turn_result_key("sess-agent", "sub")),
        Some(&9)
    );
    assert!(stored.next_prompt_index >= 4);
    let receipt = chat
        .append_agent_message(draft("agent", "sub", "again"))
        .await
        .unwrap();
    assert_eq!(receipt.notice_seq, 9);
}

#[tokio::test]
async fn subagent_notice_commit_sample_is_atomic() {
    let (chat, _chat_dir) = open_chat().await;
    chat.push_user_message("ask".into()).await.unwrap();
    let built = chat.build_request(Vec::new(), scope()).await.unwrap();
    let kept = chat
        .append_agent_message(draft("agent", "kept", "kept-notice"))
        .await
        .unwrap();
    let before_len = chat.items().await.unwrap().len();
    fail_atomic_replace_for(chat.path());
    let err = chat
        .commit_sample(
            built.anchor.clone(),
            vec![
                ConversationItem::assistant("first-half", vec![call("c1")]),
                ConversationItem::tool_result("c1", "result-half"),
            ],
            complete(90),
            "",
        )
        .await
        .expect_err("atomic rewrite");
    assert!(matches!(err, ChatError::PersistenceFailed(_)));
    let items = chat.items().await.unwrap();
    assert_eq!(items.len(), before_len);
    assert!(notices(&items)
        .iter()
        .any(|notice| notice.notice_seq == kept.notice_seq));
    assert!(items.iter().all(|item| {
        !matches!(item, ConversationItem::Assistant(row) if row.content == "first-half")
            && !matches!(item, ConversationItem::ToolResult(row) if row.content == "result-half")
    }));
    assert_eq!(
        chat.usage_snapshot().await.unwrap().authoritative_total,
        None
    );
    chat.build_request(Vec::new(), scope())
        .await
        .expect("poison cleared");
    chat.commit_sample(
        built.anchor,
        vec![
            ConversationItem::assistant("first-half", vec![call("c1")]),
            ConversationItem::tool_result("c1", "result-half"),
        ],
        complete(90),
        "",
    )
    .await
    .expect("retry");
    let stored = chat.items().await.unwrap();
    assert_eq!(stored.len(), before_len + 2);
    let assistant_at = stored
        .iter()
        .position(
            |item| matches!(item, ConversationItem::Assistant(row) if row.content == "first-half"),
        )
        .expect("assistant");
    let result_at = stored
        .iter()
        .position(|item| {
            matches!(item, ConversationItem::ToolResult(row) if row.content == "result-half" && row.tool_call_id == "c1")
        })
        .expect("tool result");
    assert!(assistant_at + 1 == result_at);
    assert!(notices(&stored)
        .iter()
        .any(|notice| notice.notice_seq == kept.notice_seq));
    assert_eq!(
        chat.usage_snapshot().await.unwrap().authoritative_total,
        Some(90)
    );
    let path = chat.path();
    chat.shutdown_history().await.unwrap();
    drop(chat);
    let reloaded = ChatStateHandle::load(path, "sys".into()).await.unwrap();
    assert_eq!(reloaded.items().await.unwrap().len(), stored.len());
    assert_eq!(
        reloaded.usage_snapshot().await.unwrap().authoritative_total,
        Some(90)
    );
}

#[tokio::test]
async fn subagent_notice_survives_commit_rules() {
    let (chat, _chat_dir) = open_chat().await;
    chat.push_user_message("early".into()).await.unwrap();
    chat.push_item(ConversationItem::assistant("old", Vec::new()))
        .await
        .unwrap();
    let early = chat
        .append_agent_message(draft("agent", "early", "early-notice"))
        .await
        .unwrap();
    chat.push_user_message("tail".into()).await.unwrap();
    chat.push_item(ConversationItem::SessionMeta(protocol::SessionMetaItem {
        title: Some("kept-title".into()),
        manual: true,
        creation_source: None,
    }))
    .await
    .unwrap();
    chat.push_item(ConversationItem::Route(protocol::RouteItem {
        provider: "kept-provider".into(),
        model: "kept-model".into(),
        thinking: None,
    }))
    .await
    .unwrap();
    let snapshot = chat.snapshot_for_compact().await.unwrap();
    assert_eq!(snapshot.history_epoch, 0);
    let again = chat.snapshot_for_compact().await.unwrap();
    assert_eq!(again.revision, snapshot.revision + 1);
    let tail = chat
        .append_agent_message(draft("agent", "tail", "tail-notice"))
        .await
        .unwrap();
    let prepared = prepare_compact_history(snapshot.items.to_vec());
    assert!(notices(&prepared)
        .iter()
        .any(|notice| notice.body == "early-notice"));
    assert_eq!(
        last_user_index(&snapshot.items),
        snapshot.items.iter().rposition(
            |item| matches!(item, ConversationItem::User(user) if user.content == "tail")
        )
    );
    assert!(is_compactable(&snapshot.items));
    let assembled = assemble_compacted_history(&snapshot.items, "summary text").unwrap();
    assert!(
        !notices(&assembled)
            .iter()
            .any(|notice| notice.body == "early-notice")
            || notices(&assembled)
                .iter()
                .all(|notice| notice.notice_seq != early.notice_seq)
    );
    let committed = chat
        .commit_compact(snapshot.clone(), assembled, budget(10_000, 10))
        .await
        .unwrap();
    let tail_hits = notices(&committed.items)
        .iter()
        .filter(|notice| notice.notice_seq == tail.notice_seq)
        .count();
    assert_eq!(tail_hits, 1);
    assert!(committed.items.iter().any(|item| matches!(item, ConversationItem::SessionMeta(meta) if meta.title.as_deref() == Some("kept-title"))));
    assert!(committed.items.iter().any(
        |item| matches!(item, ConversationItem::Route(route) if route.provider == "kept-provider")
    ));
    let ledger = chat.usage_snapshot().await.unwrap();
    assert_eq!(ledger.authoritative_notice_seq, tail.notice_seq);
    let replay = chat
        .append_agent_message(draft("agent", "early", "ignored"))
        .await
        .unwrap();
    assert_eq!(replay.notice_seq, early.notice_seq);

    let (race, _race_dir) = open_chat().await;
    race.push_user_message("early".into()).await.unwrap();
    race.push_user_message("tail".into()).await.unwrap();
    let snapshot = race.snapshot_for_compact().await.unwrap();
    let kept = race
        .append_agent_message(draft("agent", "race", "race-notice"))
        .await
        .unwrap();
    race.push_user_message("mutated".into()).await.unwrap();
    let err = race
        .commit_compact(
            snapshot,
            vec![
                ConversationItem::system("sys"),
                ConversationItem::user("tail"),
            ],
            budget(10_000, 10),
        )
        .await
        .expect_err("mutation");
    assert!(matches!(err, ChatError::ConcurrentMutation));
    assert!(notices(&race.items().await.unwrap())
        .iter()
        .any(|notice| notice.notice_seq == kept.notice_seq));

    let (sized, _sized_dir) = open_chat().await;
    sized.push_user_message("early".into()).await.unwrap();
    sized.push_user_message("tail".into()).await.unwrap();
    let snapshot = sized.snapshot_for_compact().await.unwrap();
    let kept = sized
        .append_agent_message(draft("agent", "sized", "sized-notice"))
        .await
        .unwrap();
    let err = sized
        .commit_compact(
            snapshot,
            vec![
                ConversationItem::system("sys"),
                ConversationItem::user("tail"),
            ],
            budget(10, 11),
        )
        .await
        .expect_err("size");
    assert!(matches!(err, ChatError::SizeExceeded));
    assert!(notices(&sized.items().await.unwrap())
        .iter()
        .any(|notice| notice.notice_seq == kept.notice_seq));

    let (fault, _fault_dir) = open_chat().await;
    fault.push_user_message("early".into()).await.unwrap();
    fault.push_user_message("tail".into()).await.unwrap();
    let snapshot = fault.snapshot_for_compact().await.unwrap();
    let kept = fault
        .append_agent_message(draft("agent", "fault", "fault-notice"))
        .await
        .unwrap();
    fail_atomic_replace_for(fault.path());
    let err = fault
        .commit_compact(
            snapshot,
            vec![
                ConversationItem::system("sys"),
                ConversationItem::user("tail"),
            ],
            budget(10_000, 10),
        )
        .await
        .expect_err("write");
    assert!(matches!(
        err,
        ChatError::PersistenceFailed(_) | ChatError::Io(_)
    ));
    assert!(notices(&fault.items().await.unwrap())
        .iter()
        .any(|notice| notice.notice_seq == kept.notice_seq));

    let lossy = prepare_lossy_history(vec![
        ConversationItem::system("sys"),
        ConversationItem::AgentMessage(AgentMessageItem {
            notice_seq: 1,
            message_id: "msg-lossy".into(),
            sender_session_id: "sess-agent".into(),
            sender_path: "/root/agent".into(),
            recipient_session_id: "sess-root".into(),
            recipient_path: "/root".into(),
            kind: AgentMessageKind::TurnResult,
            turn_id: Some("lossy".into()),
            status: Some(AgentTurnStatus::Interrupted),
            body: "keep-me".into(),
            background_tasks: None,
            truncated: false,
        }),
    ]);
    assert_eq!(notices(&lossy).len(), 1);
}

#[test]
fn subagent_notice_tail_rules() {
    let items = vec![
        ConversationItem::system("sys"),
        ConversationItem::AgentMessage(AgentMessageItem {
            notice_seq: 1,
            message_id: "msg-before".into(),
            sender_session_id: "sess-agent".into(),
            sender_path: "/root/agent".into(),
            recipient_session_id: "sess-root".into(),
            recipient_path: "/root".into(),
            kind: AgentMessageKind::TurnResult,
            turn_id: Some("before".into()),
            status: Some(AgentTurnStatus::Errored),
            body: "before-user".into(),
            background_tasks: None,
            truncated: false,
        }),
        ConversationItem::user("only-user"),
    ];
    assert_eq!(last_user_index(&items), Some(2));
    assert!(is_compactable(&items));
    let prepared = prepare_compact_history(items.clone());
    assert!(notices(&prepared)
        .iter()
        .any(|notice| notice.body == "before-user"));
    let tail = vec![
        ConversationItem::system("sys"),
        ConversationItem::user("only-user"),
        ConversationItem::AgentMessage(AgentMessageItem {
            notice_seq: 2,
            message_id: "msg-after".into(),
            sender_session_id: "sess-agent".into(),
            sender_path: "/root/agent".into(),
            recipient_session_id: "sess-root".into(),
            recipient_path: "/root".into(),
            kind: AgentMessageKind::TurnResult,
            turn_id: Some("after".into()),
            status: Some(AgentTurnStatus::Completed),
            body: "after-user".into(),
            background_tasks: None,
            truncated: false,
        }),
    ];
    assert!(!is_compactable(&tail));
    let assembled = assemble_compacted_history(&tail, "summary").unwrap();
    let found = notices(&assembled);
    let kept: Vec<_> = found
        .iter()
        .filter(|notice| notice.body == "after-user")
        .collect();
    assert_eq!(kept.len(), 1);
    assert!(matches!(
        assembled
            .iter()
            .find(|item| matches!(item, ConversationItem::AgentMessage(_))),
        Some(ConversationItem::AgentMessage(_))
    ));
}

#[tokio::test]
async fn owned_notice_short_write_latches_failure_before_next_append() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("owned-notice.jsonl");
    std::fs::write(
        &path,
        concat!(
            "{\"schema_version\":4}\n",
            "{\"type\":\"identity_watermark\",\"version\":1,\"namespace\":\"0123456789abcdef0123456789abcdef\",\"history_epoch\":0,\"next_sequence\":1}\n",
            "{\"type\":\"system\",\"content\":\"sys\"}\n"
        ),
    )
    .unwrap();
    let budget = protocol::ContentBudget::new(32, 128 * 1024);
    let chat = ChatStateHandle::load_with_environment_budget(
        path.clone(),
        "sys".into(),
        None,
        Some(budget.clone()),
    )
    .await
    .unwrap();
    let workspace = protocol::ContentWorkspace::reserve_with_items(&budget, 1, 16 * 1024).unwrap();
    let content = workspace.take(1, 512).unwrap();
    let payload = protocol::AgentMessagePayload {
        draft: draft("agent", "seg", "body"),
        content: Some(content),
        workspace: Some(workspace.clone()),
    };
    let original = std::fs::read(&path).unwrap();
    crate::persist_fault::fail_short_append_for(path.clone());
    let failure = chat.append_agent_message_owned(payload).await.unwrap_err();
    assert!(failure.to_string().contains("injected short write"));
    let partial = std::fs::read(&path).unwrap();
    assert!(partial.starts_with(&original) && partial.len() > original.len());
    assert_ne!(partial.last().copied(), Some(b'\n'));
    let next = chat
        .append_agent_message(draft("agent", "next", "must not append"))
        .await;
    assert!(
        matches!(next, Err(ChatError::PersistenceFailed(_))),
        "real short write must latch the actor failure: {next:?}"
    );
    assert_eq!(
        std::fs::read(&path).unwrap(),
        partial,
        "a failed native append must not grant a notice receipt or append after the damaged line"
    );
    let _ = chat.shutdown_history().await;
    drop((chat, workspace));
    assert_eq!((budget.snapshot().items, budget.snapshot().bytes), (0, 0));
}

fn notice_workspace_available(workspace: &Arc<protocol::ContentWorkspace>, limit: usize) -> usize {
    let (mut low, mut high) = (0, limit);
    while low < high {
        let mid = low + (high - low).div_ceil(2);
        match workspace.take(0, mid) {
            Ok(probe) => {
                drop(probe);
                low = mid;
            }
            Err(_) => high = mid - 1,
        }
    }
    low
}

#[tokio::test]
async fn owned_notice_failure_repeated_oversized_returns_unused_growth_to_its_workspace() {
    let dir = tempfile::tempdir().unwrap();
    let budget = protocol::ContentBudget::new(32, 512 * 1024 * 1024);
    let chat = ChatStateHandle::spawn_with_environment_budget(
        dir.path().join("oversized.jsonl"),
        "sys".into(),
        None,
        Some(budget.clone()),
    )
    .await
    .unwrap();
    let body_len = 16 * 1024 * 1024;
    let workspace = protocol::ContentWorkspace::reserve_with_items(
        &budget,
        1,
        body_len + 8 * crate::native_history_growth_bytes(),
    )
    .unwrap();
    let mut available = Vec::new();
    for _ in 0..3 {
        let content = workspace.take(1, body_len + 512).unwrap();
        let payload = protocol::AgentMessagePayload {
            draft: draft("agent", "seg", "x".repeat(body_len)),
            content: Some(content),
            workspace: Some(workspace.clone()),
        };
        let result = chat.append_agent_message_owned(payload).await;
        assert!(
            matches!(result, Err(ChatError::OversizedJsonlItem { .. })),
            "{result:?}"
        );
        assert!(notices(&chat.items().await.unwrap()).is_empty());
        available.push(notice_workspace_available(
            &workspace,
            budget.snapshot().max_bytes,
        ));
    }
    // The first failure can grow the real history Vec. Further failures keep
    // that actual capacity, but must not accumulate another row's unused escrow.
    assert_eq!(
        available[1], available[0],
        "second rejected native append consumed phantom growth: {available:?}"
    );
    assert_eq!(
        available[2], available[0],
        "third rejected native append consumed phantom growth: {available:?}"
    );
    chat.shutdown_history().await.unwrap();
    drop((chat, workspace));
    assert_eq!((budget.snapshot().items, budget.snapshot().bytes), (0, 0));
}

#[tokio::test]
async fn owned_notice_failure_encoding_requires_its_own_credit_before_writing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("encoding.jsonl");
    std::fs::write(
        &path,
        concat!(
            "{\"schema_version\":4}\n",
            "{\"type\":\"identity_watermark\",\"version\":1,\"namespace\":\"0123456789abcdef0123456789abcdef\",\"history_epoch\":0,\"next_sequence\":1}\n",
            "{\"type\":\"system\",\"content\":\"sys\"}\n"
        ),
    )
    .unwrap();
    let budget = protocol::ContentBudget::new(32, 128 * 1024);
    let chat = ChatStateHandle::load_with_environment_budget(
        path.clone(),
        "sys".into(),
        None,
        Some(budget.clone()),
    )
    .await
    .unwrap();
    let body_len = 8192;
    // Deliberately insufficient producer credit: the real escaped JSON line is
    // six times the body, independently of its already-paid String allocation.
    let workspace = protocol::ContentWorkspace::reserve_with_items(
        &budget,
        1,
        body_len + 512 + crate::native_history_growth_bytes(),
    )
    .unwrap();
    let content = workspace.take(1, body_len + 512).unwrap();
    let payload = protocol::AgentMessagePayload {
        draft: draft("agent", "seg", "\0".repeat(body_len)),
        content: Some(content),
        workspace: Some(workspace.clone()),
    };
    let original = std::fs::read(&path).unwrap();
    let result = chat.append_agent_message_owned(payload).await;
    assert!(
        matches!(result, Err(ChatError::ContentBudgetExceeded)),
        "unfunded independent escaped buffer must be rejected before allocation/write: {result:?}"
    );
    assert_eq!(std::fs::read(&path).unwrap(), original);
    assert!(notices(&chat.items().await.unwrap()).is_empty());
    chat.shutdown_history().await.unwrap();
    drop((chat, workspace));
    assert_eq!((budget.snapshot().items, budget.snapshot().bytes), (0, 0));
}

#[tokio::test]
async fn owned_notice_real_file_full_quota_and_dropped_waiter_retains_source_until_commit() {
    use crate::{arm_writer_pause_for_test, SessionWriteLease, WriterPause};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("full-quota.jsonl");
    std::fs::write(
        &path,
        concat!(
            "{\"schema_version\":4}\n",
            "{\"type\":\"identity_watermark\",\"version\":1,\"namespace\":\"0123456789abcdef0123456789abcdef\",\"history_epoch\":0,\"next_sequence\":1}\n",
            "{\"type\":\"system\",\"content\":\"sys\"}\n"
        ),
    )
    .unwrap();
    let budget = protocol::ContentBudget::new(32, 512 * 1024 * 1024);
    let chat = ChatStateHandle::load_with_environment_budget(
        path.clone(),
        "sys".into(),
        None,
        Some(budget.clone()),
    )
    .await
    .unwrap();
    let repetitions = 350_000;
    let body_bytes = 4 * repetitions;
    let workspace = protocol::ContentWorkspace::reserve_with_items(
        &budget,
        1,
        body_bytes + 10 * repetitions + 4096 + crate::native_history_growth_bytes(),
    )
    .unwrap();
    let content = workspace.take(1, body_bytes + 512).unwrap();
    let payload = protocol::AgentMessagePayload {
        draft: draft("agent", "seg", "\0é\\".repeat(repetitions)),
        content: Some(content),
        workspace: Some(workspace.clone()),
    };
    let snapshot = budget.snapshot();
    let pressure = budget
        .try_reserve(
            snapshot.max_items - snapshot.items,
            snapshot.max_bytes - snapshot.bytes,
        )
        .unwrap();
    let gate = arm_writer_pause_for_test(&path, WriterPause::HistoryWrite);
    let waiting = tokio::spawn({
        let chat = chat.clone();
        async move { chat.append_agent_message_owned(payload).await }
    });
    tokio::time::timeout(std::time::Duration::from_secs(10), gate.wait_entered())
        .await
        .unwrap();
    // This seam follows the real OS write and precedes flush/receipt. The full
    // source and its independent encoded line still belong to the actor.
    let bytes = std::fs::read(&path).unwrap();
    assert!(bytes.len() > 2 * 1024 * 1024 && bytes.ends_with(b"\n"));
    assert!(!waiting.is_finished());
    assert!(SessionWriteLease::acquire(&path).is_err());
    waiting.abort();
    let _ = waiting.await;
    drop(workspace);
    let held = budget.snapshot();
    assert_eq!((held.items, held.bytes), (held.max_items, held.max_bytes));
    // A blocked writer cannot stall the current-thread caller runtime.
    let heartbeat = tokio::spawn(async { 7 });
    assert_eq!(heartbeat.await.unwrap(), 7);
    gate.release();
    drop(pressure);
    let stored = chat.items().await.unwrap();
    assert_eq!(notices(&stored).len(), 1);
    assert_eq!(notices(&stored)[0].body.len(), body_bytes);
    assert_eq!(
        std::fs::read(&path).unwrap(),
        bytes,
        "caller cancellation must not append the original row twice"
    );
    chat.shutdown_history().await.unwrap();
    assert!(SessionWriteLease::acquire(&path).is_ok());
    drop(chat);
    assert!(
        budget.snapshot().bytes > 0,
        "the independent snapshot remains an actual owner"
    );
    drop(stored);
    assert_eq!((budget.snapshot().items, budget.snapshot().bytes), (0, 0));
}

#[tokio::test]
async fn legacy_late_bound_stream_buffer_uses_the_same_newly_attached_ledger() {
    use crate::{arm_writer_pause_for_test, WriterPause};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("late-stream.jsonl");
    let budget = protocol::ContentBudget::new(32, 512 * 1024 * 1024);
    let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
        .await
        .unwrap();
    drop(
        chat.build_request_with_extension_context_budget(
            Vec::new(),
            scope(),
            String::new(),
            Some(budget.clone()),
        )
        .await
        .unwrap(),
    );
    assert_eq!(
        budget.snapshot().bytes,
        8192,
        "binding success funds the already-live actual scratch before any new write"
    );
    let gate = arm_writer_pause_for_test(&path, WriterPause::HistoryStreamWrite);
    let writing = tokio::spawn({
        let chat = chat.clone();
        async move {
            chat.push_item(ConversationItem::system_reminder("\0é\\".repeat(300_000)))
                .await
        }
    });
    tokio::time::timeout(std::time::Duration::from_secs(10), gate.wait_entered())
        .await
        .unwrap();
    assert!(std::fs::metadata(&path).unwrap().len() > 8192);
    let held = budget.snapshot();
    gate.release();
    writing.await.unwrap().unwrap();
    let after = budget.snapshot();
    chat.shutdown_history().await.unwrap();
    drop(chat);
    assert_eq!((budget.snapshot().items, budget.snapshot().bytes), (0, 0));
    assert_eq!(
        held.bytes, after.bytes,
        "flush must retain the actual live file buffer charge on this exact newly bound ledger"
    );
}

#[tokio::test]
async fn legacy_late_binding_atomically_funds_both_real_old_and_temp_scratch_owners() {
    use crate::{arm_writer_pause_for_test, WriterPause};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("two-scratches.jsonl");
    let temp = path.with_file_name("two-scratches.jsonl.tmp");
    let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
        .await
        .unwrap();
    let gate = arm_writer_pause_for_test(&temp, WriterPause::HistoryTempFlush);
    let writing = tokio::spawn({
        let chat = chat.clone();
        async move {
            chat.push_items_batch(vec![ConversationItem::system_reminder(
                "real temp bytes".repeat(1000),
            )])
            .await
        }
    });
    tokio::time::timeout(std::time::Duration::from_secs(10), gate.wait_entered())
        .await
        .unwrap();
    assert!(
        std::fs::metadata(&path).unwrap().len() > 0
            && std::fs::metadata(&temp).unwrap().len() > 8192
    );
    let original = std::fs::read(&path).unwrap();
    let insufficient = protocol::ContentBudget::new(32, 8191);
    assert!(matches!(
        chat.prepare_native_assistant("probe", &insufficient),
        Err(ChatError::ContentBudgetExceeded)
    ));
    assert_eq!(
        insufficient.snapshot().bytes,
        0,
        "failed binding cannot half-fund or publish a ledger"
    );
    assert_eq!(std::fs::read(&path).unwrap(), original);
    let budget = protocol::ContentBudget::new(32, 512 * 1024 * 1024);
    std::thread::scope(|scope| {
        let first = scope.spawn(|| {
            drop(chat.prepare_native_assistant("first", &budget).unwrap());
        });
        let second = scope.spawn(|| {
            drop(chat.prepare_native_assistant("second", &budget).unwrap());
        });
        first.join().unwrap();
        second.join().unwrap();
    });
    assert_eq!(
        budget.snapshot().bytes,
        8192,
        "both real file owners borrow the same actual fixed-layout buffer and bind it exactly once"
    );
    assert_eq!(budget.snapshot().items, 0);
    let snapshot = budget.snapshot();
    let pressure = budget
        .try_reserve(
            snapshot.max_items - snapshot.items,
            snapshot.max_bytes - snapshot.bytes,
        )
        .unwrap();
    gate.release();
    writing.await.unwrap().unwrap();
    assert_eq!(budget.snapshot().bytes, snapshot.max_bytes, "closing the old and temp descriptors cannot refund the one actual block still owned by the reopened file");
    drop(pressure);
    chat.shutdown_history().await.unwrap();
    assert_eq!(budget.snapshot().bytes, 0);
}

#[tokio::test]
async fn owned_notice_rejects_foreign_workspace_even_when_real_scratch_is_already_funded() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("foreign-owned-notice.jsonl");
    let first = protocol::ContentBudget::new(32, 512 * 1024 * 1024);
    let second = protocol::ContentBudget::new(32, 512 * 1024 * 1024);
    let chat = ChatStateHandle::spawn_with_environment_budget(
        path.clone(),
        "sys".into(),
        None,
        Some(first.clone()),
    )
    .await
    .unwrap();
    let actual = protocol::ContentWorkspace::reserve_with_items(&first, 1, 32 * 1024).unwrap();
    let foreign = protocol::ContentWorkspace::reserve_with_items(&second, 1, 32 * 1024).unwrap();
    let content = actual.take(1, 12).unwrap();
    let original = std::fs::read(&path).unwrap();
    let result = chat
        .append_agent_message_owned(protocol::AgentMessagePayload {
            draft: draft("agent", "seg", "body"),
            content: Some(content),
            workspace: Some(foreign.clone()),
        })
        .await;
    assert!(matches!(result, Err(ChatError::ContentBudgetExceeded)));
    assert_eq!(std::fs::read(&path).unwrap(), original);
    chat.shutdown_history().await.unwrap();
    drop((chat, actual, foreign));
    assert_eq!((first.snapshot().items, first.snapshot().bytes), (0, 0));
    assert_eq!((second.snapshot().items, second.snapshot().bytes), (0, 0));
}

#[tokio::test]
async fn background_task_notice_deduplicates_on_delivery_id_and_reconciles_on_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let session_path = dir.path().join("bg_notice.jsonl");
    let chat = ChatStateHandle::spawn(session_path.clone(), "sys".into())
        .await
        .unwrap();

    let d1 = bg_draft("delivery-1", "task-1", "Task 1 completed");
    let r1 = chat
        .append_background_task_notice(d1.clone())
        .await
        .unwrap();
    assert_eq!(r1.notice_seq, 1);

    // Append twice with same delivery_id -> second returns existing notice_seq without duplicating JSONL line
    let r1_dup = chat.append_background_task_notice(d1).await.unwrap();
    assert_eq!(r1_dup.notice_seq, 1);

    let items = chat.items().await.unwrap();
    let bg_notices: Vec<_> = items
        .iter()
        .filter_map(|item| match item {
            ConversationItem::BackgroundTaskNotice(n) => Some(n),
            _ => None,
        })
        .collect();
    assert_eq!(bg_notices.len(), 1);
    assert_eq!(bg_notices[0].delivery_id, "delivery-1");

    // Reopen session and verify reconcile_notice_book advances high_water and records key cleanly
    chat.shutdown_history().await.unwrap();
    let reopened = ChatStateHandle::load(session_path.clone(), "sys".into())
        .await
        .unwrap();
    let reopened_items = reopened.items().await.unwrap();
    let meta = crate::usage::read_meta(&crate::usage::meta_path_for(&session_path))
        .unwrap()
        .unwrap();
    let (book, invalidate) = crate::usage::reconcile_notice_book(&meta, &reopened_items);
    assert!(!invalidate);
    assert_eq!(book.high_water, 1);
    let key = crate::usage::bg_task_notice_key("delivery-1");
    assert_eq!(book.receipts.get(&key), Some(&1));

    // Append new delivery_id -> gets high_water + 1 (i.e. 2)
    let d2 = bg_draft("delivery-2", "task-2", "Task 2 completed");
    let r2 = reopened.append_background_task_notice(d2).await.unwrap();
    assert_eq!(r2.notice_seq, 2);

    let reopened_items2 = reopened.items().await.unwrap();
    let bg_notices2: Vec<_> = reopened_items2
        .iter()
        .filter_map(|item| match item {
            ConversationItem::BackgroundTaskNotice(n) => Some(n),
            _ => None,
        })
        .collect();
    assert_eq!(bg_notices2.len(), 2);
    assert_eq!(bg_notices2[1].delivery_id, "delivery-2");
    assert_eq!(bg_notices2[1].notice_seq, 2);
}

fn agent_msg_draft(
    message_id: &str,
    sender_session_id: &str,
    kind: AgentMessageKind,
    turn_id: Option<&str>,
    body: &str,
) -> AgentMessageDraft {
    AgentMessageDraft {
        message_id: message_id.into(),
        sender_session_id: sender_session_id.into(),
        sender_path: "/root/worker".into(),
        recipient_session_id: "sess-parent".into(),
        recipient_path: "/root".into(),
        kind,
        turn_id: turn_id.map(str::to_string),
        status: (kind == AgentMessageKind::TurnResult).then_some(AgentTurnStatus::Completed),
        body: body.into(),
        background_tasks: None,
        truncated: false,
    }
}

#[tokio::test]
async fn append_agent_message_dedups_by_message_id_and_turn_result_and_upgrades_v2_v3_header_and_restores_ledger(
) {
    // 1. Schema v2 -> v4 atomic upgrade on append_agent_message, plus failed-upgrade rollback safety.
    let dir_v2 = tempfile::tempdir().unwrap();
    let v2_path = dir_v2.path().join("v2.jsonl");
    let sys_line = serde_json::to_string(&ConversationItem::system("sys")).unwrap();
    let user_line = serde_json::to_string(&ConversationItem::user("hello")).unwrap();
    let v2_original = format!("{{\"schema_version\":2}}\n{sys_line}\n{user_line}\n");
    std::fs::write(&v2_path, &v2_original).unwrap();

    let v2_chat = ChatStateHandle::load(v2_path.clone(), "sys".into())
        .await
        .unwrap();
    fail_atomic_replace_for(v2_path.clone());
    let err = v2_chat
        .append_agent_message(agent_msg_draft(
            "msg-fail",
            "sess-a",
            AgentMessageKind::Message,
            None,
            "should not commit",
        ))
        .await
        .expect_err("injected atomic replace failure");
    assert!(matches!(err, ChatError::PersistenceFailed(_)));
    assert_eq!(std::fs::read_to_string(&v2_path).unwrap(), v2_original);

    // Retry succeeds and upgrades header to schema_version 4.
    let r1 = v2_chat
        .append_agent_message(agent_msg_draft(
            "msg-1",
            "sess-a",
            AgentMessageKind::Message,
            None,
            "first message",
        ))
        .await
        .unwrap();
    assert_eq!(r1.notice_seq, 1);
    let v2_disk = std::fs::read_to_string(&v2_path).unwrap();
    assert_eq!(v2_disk.lines().next().unwrap(), r#"{"schema_version":4}"#);

    // Duplicate Message with same message_id returns existing notice_seq without duplicating JSONL row.
    let r1_dup = v2_chat
        .append_agent_message(agent_msg_draft(
            "msg-1",
            "sess-a",
            AgentMessageKind::Message,
            None,
            "different body",
        ))
        .await
        .unwrap();
    assert_eq!(r1_dup.notice_seq, 1);

    // TurnResult deduplicates by (sender_session_id, turn_id) even if message_id differs.
    let r2 = v2_chat
        .append_agent_message(agent_msg_draft(
            "turn-msg-1",
            "sess-a",
            AgentMessageKind::TurnResult,
            Some("turn-42"),
            "turn complete",
        ))
        .await
        .unwrap();
    assert_eq!(r2.notice_seq, 2);
    let r2_dup = v2_chat
        .append_agent_message(agent_msg_draft(
            "turn-msg-2-different-id",
            "sess-a",
            AgentMessageKind::TurnResult,
            Some("turn-42"),
            "duplicate turn result",
        ))
        .await
        .unwrap();
    assert_eq!(r2_dup.notice_seq, 2);

    // Different sender_session_id with same turn_id gets a new notice_seq.
    let r3 = v2_chat
        .append_agent_message(agent_msg_draft(
            "turn-msg-3",
            "sess-b",
            AgentMessageKind::TurnResult,
            Some("turn-42"),
            "other sender turn",
        ))
        .await
        .unwrap();
    assert_eq!(r3.notice_seq, 3);

    let stored = v2_chat.items().await.unwrap();
    let agent_msgs: Vec<_> = stored
        .iter()
        .filter(|i| matches!(i, ConversationItem::AgentMessage(_)))
        .collect();
    assert_eq!(agent_msgs.len(), 3);

    // 2. Schema v3 -> v4 atomic upgrade on append_agent_message & TurnAborted push.
    let dir_v3 = tempfile::tempdir().unwrap();
    let v3_path = dir_v3.path().join("v3.jsonl");
    let route_line = serde_json::to_string(&ConversationItem::Route(protocol::RouteItem {
        provider: "openai".into(),
        model: "gpt-5".into(),
        thinking: None,
    }))
    .unwrap();
    std::fs::write(
        &v3_path,
        format!("{{\"schema_version\":3}}\n{sys_line}\n{route_line}\n{user_line}\n"),
    )
    .unwrap();
    let v3_chat = ChatStateHandle::load(v3_path.clone(), "sys".into())
        .await
        .unwrap();
    let r_v3 = v3_chat
        .append_agent_message(agent_msg_draft(
            "v3-msg",
            "sess-c",
            AgentMessageKind::Followup,
            None,
            "v3 upgrade",
        ))
        .await
        .unwrap();
    assert_eq!(r_v3.notice_seq, 1);
    assert_eq!(
        std::fs::read_to_string(&v3_path)
            .unwrap()
            .lines()
            .next()
            .unwrap(),
        r#"{"schema_version":4}"#
    );

    let dir_v3_abort = tempfile::tempdir().unwrap();
    let v3_abort_path = dir_v3_abort.path().join("v3_abort.jsonl");
    std::fs::write(
        &v3_abort_path,
        format!("{{\"schema_version\":3}}\n{sys_line}\n{route_line}\n"),
    )
    .unwrap();
    let v3_abort_chat = ChatStateHandle::load(v3_abort_path.clone(), "sys".into())
        .await
        .unwrap();
    v3_abort_chat
        .push_item(ConversationItem::TurnAborted(TurnAbortedItem {
            reason: "interrupted".into(),
        }))
        .await
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(&v3_abort_path)
            .unwrap()
            .lines()
            .next()
            .unwrap(),
        r#"{"schema_version":4}"#
    );

    // 3. TokenLedger::restore_against_items counts AgentMessage with notice_seq > authoritative_notice_seq
    //    and never double-counts post-anchor AgentMessage items in tail.
    let (ledger_chat, _ledger_chat_dir) = open_chat().await;
    ledger_chat.push_user_message("ask".into()).await.unwrap();
    let built = ledger_chat
        .build_request(Vec::new(), scope())
        .await
        .unwrap();
    let anchor: RequestAnchor = built.anchor.clone();
    assert_eq!(anchor.notice_seq, 0);

    let inflight_draft = agent_msg_draft(
        "inflight-agent-msg",
        "sess-worker",
        AgentMessageKind::Message,
        None,
        &"x".repeat(120),
    );
    let receipt = ledger_chat
        .append_agent_message(inflight_draft.clone())
        .await
        .unwrap();
    assert_eq!(receipt.notice_seq, 1);

    ledger_chat
        .commit_sample(
            anchor.clone(),
            vec![ConversationItem::assistant("reply", Vec::new())],
            complete(1000),
            "",
        )
        .await
        .unwrap();

    let inflight_item = ConversationItem::AgentMessage(AgentMessageItem {
        notice_seq: receipt.notice_seq,
        message_id: inflight_draft.message_id,
        sender_session_id: inflight_draft.sender_session_id,
        sender_path: inflight_draft.sender_path,
        recipient_session_id: inflight_draft.recipient_session_id,
        recipient_path: inflight_draft.recipient_path,
        kind: inflight_draft.kind,
        turn_id: inflight_draft.turn_id,
        status: inflight_draft.status,
        body: inflight_draft.body,
        background_tasks: inflight_draft.background_tasks,
        truncated: inflight_draft.truncated,
    });
    let expected_agent_msg_tokens =
        crate::usage::estimate_items_tokens(std::slice::from_ref(&inflight_item));

    let live_ledger = ledger_chat.usage_snapshot().await.unwrap();
    assert_eq!(live_ledger.authoritative_total, Some(1000));
    assert_eq!(live_ledger.authoritative_notice_seq, 0);
    assert_eq!(live_ledger.estimated_since_model, expected_agent_msg_tokens);

    // Push a post-anchor AgentMessage too and check restore_against_items directly + on reload.
    let post_anchor = ledger_chat
        .append_agent_message(agent_msg_draft(
            "post-anchor-agent-msg",
            "sess-worker",
            AgentMessageKind::TurnResult,
            Some("t-2"),
            &"y".repeat(80),
        ))
        .await
        .unwrap();
    assert_eq!(post_anchor.notice_seq, 2);

    let post_anchor_item = ledger_chat.items().await.unwrap().last().unwrap().clone();
    let expected_total_uncovered = expected_agent_msg_tokens
        + crate::usage::estimate_items_tokens(std::slice::from_ref(&post_anchor_item));

    let ledger_path = ledger_chat.path();
    ledger_chat.shutdown_history().await.unwrap();
    let reloaded = ChatStateHandle::load(ledger_path, "sys".into())
        .await
        .unwrap();
    let restored = reloaded.usage_snapshot().await.unwrap();
    assert_eq!(restored.authoritative_total, Some(1000));
    assert_eq!(restored.authoritative_notice_seq, 0);
    assert_eq!(
        restored.estimated_since_model, expected_total_uncovered,
        "AgentMessage must not be double-counted between notice-seq loop and tail loop"
    );
    // Dedup survives reload too.
    let dup_after_reload = reloaded
        .append_agent_message(agent_msg_draft(
            "different-id",
            "sess-worker",
            AgentMessageKind::TurnResult,
            Some("t-2"),
            "dup",
        ))
        .await
        .unwrap();
    assert_eq!(dup_after_reload.notice_seq, 2);
}

#[test]
fn child_compaction_anchors_on_followup_agent_message_for_fork_none_and_fork_all() {
    let sys = ConversationItem::system("child sys");
    let env = ConversationItem::user(format!(
        "{ENVIRONMENT_CONTEXT_OPEN_TAG}<cwd>/repo</cwd>{ENVIRONMENT_CONTEXT_CLOSE_TAG}"
    ));
    let meta = ConversationItem::SessionMeta(SessionMetaItem {
        title: Some("child title".into()),
        manual: true,
        creation_source: None,
    });
    let fork_boundary = ConversationItem::system_reminder(
        "<fork_context source=\"/root\">parent handoff</fork_context>",
    );
    assert!(is_fork_boundary_reminder(&fork_boundary));

    let followup_1 = ConversationItem::AgentMessage(AgentMessageItem {
        notice_seq: 1,
        message_id: "f1".into(),
        sender_session_id: "sess-root".into(),
        sender_path: "/root".into(),
        recipient_session_id: "sess-child".into(),
        recipient_path: "/root/worker".into(),
        kind: AgentMessageKind::Followup,
        turn_id: None,
        status: None,
        body: "first task".into(),
        background_tasks: None,
        truncated: false,
    });
    let peer_msg = ConversationItem::AgentMessage(AgentMessageItem {
        notice_seq: 2,
        message_id: "m2".into(),
        sender_session_id: "sess-peer".into(),
        sender_path: "/root/peer".into(),
        recipient_session_id: "sess-child".into(),
        recipient_path: "/root/worker".into(),
        kind: AgentMessageKind::Message,
        turn_id: None,
        status: None,
        body: "peer note".into(),
        background_tasks: None,
        truncated: false,
    });
    let followup_2 = ConversationItem::AgentMessage(AgentMessageItem {
        notice_seq: 3,
        message_id: "f2".into(),
        sender_session_id: "sess-root".into(),
        sender_path: "/root".into(),
        recipient_session_id: "sess-child".into(),
        recipient_path: "/root/worker".into(),
        kind: AgentMessageKind::Followup,
        turn_id: None,
        status: None,
        body: "second task".into(),
        background_tasks: None,
        truncated: false,
    });
    let (old_asst, old_tool) = (
        ConversationItem::assistant(
            "",
            vec![ToolCall {
                id: "c-old".into(),
                name: "bash".into(),
                arguments: "{}".into(),
            }],
        ),
        ConversationItem::tool_result("c-old", "x".repeat(400)),
    );
    let (new_asst, new_tool) = (
        ConversationItem::assistant(
            "",
            vec![ToolCall {
                id: "c-new".into(),
                name: "bash".into(),
                arguments: "{}".into(),
            }],
        ),
        ConversationItem::tool_result("c-new", "ok"),
    );

    // A. fork_turns="none": zero User items (other than env), anchors on last Followup AgentMessage.
    let fork_none_items = vec![
        sys.clone(),
        env.clone(),
        meta.clone(),
        fork_boundary.clone(),
        followup_1.clone(),
        old_asst.clone(),
        old_tool.clone(),
        peer_msg.clone(),
        followup_2.clone(),
        new_asst.clone(),
        new_tool.clone(),
    ];
    assert_eq!(last_user_index(&fork_none_items), None);
    assert_eq!(last_turn_anchor_index(&fork_none_items), Some(8));
    assert!(is_compactable(&fork_none_items));

    let prepared = prepare_compact_history(fork_none_items.clone());
    assert!(prepared.contains(&fork_boundary));

    let assembled = assemble_compacted_history_with(
        &fork_none_items,
        "summary 1",
        CompactAssembleOptions {
            tail_token_budget: 16_000,
            extra_reminders: vec!["AGENTS: rule".into()],
        },
    )
    .unwrap();
    assert!(assembled.contains(&fork_boundary));
    assert!(assembled.contains(&followup_2));
    assert!(!assembled.contains(&followup_1));
    assert!(!assembled.contains(&peer_msg));

    let overlaid = overlay_live_envelope(assembled, &fork_none_items);
    assert_eq!(
        &overlaid[0..4],
        &[
            sys.clone(),
            env.clone(),
            meta.clone(),
            fork_boundary.clone()
        ]
    );
    assert_eq!(&overlaid[4], &followup_2);

    // Repeated compaction + drop_extra_compaction_reminders + fit_skeleton_working_tail
    // never drops or duplicates fork_boundary.
    let mut duplicated = overlaid.clone();
    duplicated.insert(4, fork_boundary.clone());
    let deduped = overlay_live_envelope(duplicated, &fork_none_items);
    assert_eq!(
        deduped
            .iter()
            .filter(|i| is_fork_boundary_reminder(i))
            .count(),
        1
    );
    assert_eq!(
        &deduped[0..4],
        &[
            sys.clone(),
            env.clone(),
            meta.clone(),
            fork_boundary.clone()
        ]
    );

    let after_drop =
        drop_extra_compaction_reminders(deduped.clone(), &["AGENTS:", "<fork_context"]);
    assert!(after_drop.contains(&fork_boundary));
    assert!(!after_drop
        .iter()
        .any(|i| matches!(i, ConversationItem::SystemReminder(r) if r.content == "AGENTS: rule")));

    // Second compaction cycle
    let assembled_2 =
        assemble_compacted_history_with(&deduped, "summary 2", CompactAssembleOptions::default())
            .unwrap();
    let overlaid_2 = overlay_live_envelope(assembled_2, &deduped);
    assert_eq!(
        overlaid_2
            .iter()
            .filter(|i| is_fork_boundary_reminder(i))
            .count(),
        1
    );
    assert_eq!(
        &overlaid_2[0..4],
        &[
            sys.clone(),
            env.clone(),
            meta.clone(),
            fork_boundary.clone()
        ]
    );

    // fit_skeleton_working_tail (called by shrink_assembled_history) preserves
    // [System, User(env), SessionMeta*, SystemReminder(<fork_context...>)]
    let shrunk_input = vec![
        sys.clone(),
        env.clone(),
        meta.clone(),
        fork_boundary.clone(),
        followup_2.clone(),
        old_asst,
        old_tool,
        new_asst.clone(),
        new_tool.clone(),
        ConversationItem::system_reminder(format!("{CONTINUATION_PREFIX}summary 2")),
    ];
    let budget: u64 = [
        &sys,
        &env,
        &meta,
        &fork_boundary,
        &followup_2,
        &new_asst,
        &new_tool,
        &ConversationItem::system_reminder(format!("{CONTINUATION_PREFIX}summary 2")),
    ]
    .iter()
    .map(|i| crate::usage::estimate_items_tokens(std::slice::from_ref(i)))
    .sum();
    let shrunk = fit_skeleton_working_tail(shrunk_input, budget);
    assert_eq!(
        &shrunk[0..5],
        &[
            sys.clone(),
            env.clone(),
            meta.clone(),
            fork_boundary.clone(),
            followup_2.clone()
        ]
    );
    assert!(!shrunk
        .iter()
        .any(|i| matches!(i, ConversationItem::ToolResult(t) if t.tool_call_id == "c-old")));
    assert!(shrunk
        .iter()
        .any(|i| matches!(i, ConversationItem::ToolResult(t) if t.tool_call_id == "c-new")));

    // Rewind merge + overlay_live_envelope preserves a single fork_boundary.
    let rewind_merged = overlay_live_envelope(
        merge_rewind_history(&fork_none_items, &overlaid_2),
        &overlaid_2,
    );
    assert_eq!(
        rewind_merged
            .iter()
            .filter(|i| is_fork_boundary_reminder(i))
            .count(),
        1
    );
    assert_eq!(
        &rewind_merged[0..4],
        &[
            sys.clone(),
            env.clone(),
            meta.clone(),
            fork_boundary.clone()
        ]
    );

    // B. fork_turns="all": skips stale inherited pre-fork User / Followup items!
    let pre_fork_user = ConversationItem::user("stale parent prompt");
    let pre_fork_followup = ConversationItem::AgentMessage(AgentMessageItem {
        notice_seq: 10,
        message_id: "pre-fork-followup".into(),
        sender_session_id: "sess-grandparent".into(),
        sender_path: "/".into(),
        recipient_session_id: "sess-root".into(),
        recipient_path: "/root".into(),
        kind: AgentMessageKind::Followup,
        turn_id: None,
        status: None,
        body: "stale parent followup".into(),
        background_tasks: None,
        truncated: false,
    });
    let fork_all_before_child_task = vec![
        sys.clone(),
        env.clone(),
        meta.clone(),
        pre_fork_user.clone(),
        pre_fork_followup.clone(),
        ConversationItem::TurnAborted(TurnAbortedItem {
            reason: "fork_boundary".into(),
        }),
        fork_boundary.clone(),
    ];
    assert_eq!(last_turn_anchor_index(&fork_all_before_child_task), None);

    let mut fork_all_with_child_task = fork_all_before_child_task;
    fork_all_with_child_task.push(followup_1.clone());
    assert_eq!(last_turn_anchor_index(&fork_all_with_child_task), Some(7));
    assert!(is_compactable(&fork_all_with_child_task));
}

#[test]
fn fork_all_turn_anchor_ignores_inherited_user_and_parent_followup_in_real_fork_ordering() {
    let sys = ConversationItem::system("child sys");
    let env = ConversationItem::user(format!(
        "{ENVIRONMENT_CONTEXT_OPEN_TAG}<cwd>/repo</cwd>{ENVIRONMENT_CONTEXT_CLOSE_TAG}"
    ));

    // (a) Exact fork.rs mid-turn fork ordering:
    // [System, Env, <fork_context session_id="child-1" ...>, inherited User(prompt_index=None),
    //  inherited Followup(recipient_session_id="parent-1"), Assistant(unclosed tool call),
    //  TurnAborted("fork_boundary")]
    let child_boundary = ConversationItem::system_reminder(
        "<fork_context agent_path=\"/root/build\" session_id=\"child-1\" role=\"worker\">\n\
         Inherited parent conversation history ends at this spawn point; everything after this block belongs to this child session.\n\
         </fork_context>",
    );
    let inherited_user = ConversationItem::user("parent user prompt with prompt_index=None");
    let inherited_parent_followup = ConversationItem::AgentMessage(AgentMessageItem {
        notice_seq: 2,
        message_id: "parent-f1".into(),
        sender_session_id: "sess-other".into(),
        sender_path: "/root/other".into(),
        recipient_session_id: "parent-1".into(),
        recipient_path: "/root".into(),
        kind: AgentMessageKind::Followup,
        turn_id: Some("p-turn-1".into()),
        status: None,
        body: "inherited parent followup".into(),
        background_tasks: None,
        truncated: false,
    });
    let unclosed_asst = ConversationItem::assistant("calling spawn", vec![call("c-spawn")]);
    let fork_abort = ConversationItem::TurnAborted(TurnAbortedItem {
        reason: "fork_boundary".into(),
    });

    let mut mid_turn_fork_items = vec![
        sys.clone(),
        env.clone(),
        inherited_user.clone(),
        inherited_parent_followup,
        unclosed_asst,
        fork_abort,
        child_boundary,
    ];
    assert_eq!(
        last_turn_anchor_index(&mid_turn_fork_items),
        None,
        "must not match inherited User(prompt_index=None) or inherited parent Followup before child Followup"
    );

    // Non-Followup note to child still does not create a turn anchor.
    mid_turn_fork_items.push(ConversationItem::AgentMessage(AgentMessageItem {
        notice_seq: 3,
        message_id: "child-note-1".into(),
        sender_session_id: "parent-1".into(),
        sender_path: "/root".into(),
        recipient_session_id: "child-1".into(),
        recipient_path: "/root/build".into(),
        kind: AgentMessageKind::Message,
        turn_id: None,
        status: None,
        body: "context note".into(),
        background_tasks: None,
        truncated: false,
    }));
    assert_eq!(last_turn_anchor_index(&mid_turn_fork_items), None);

    let child_followup = ConversationItem::AgentMessage(AgentMessageItem {
        notice_seq: 4,
        message_id: "child-f1".into(),
        sender_session_id: "parent-1".into(),
        sender_path: "/root".into(),
        recipient_session_id: "child-1".into(),
        recipient_path: "/root/build".into(),
        kind: AgentMessageKind::Followup,
        turn_id: Some("c-turn-1".into()),
        status: None,
        body: "child initial task".into(),
        background_tasks: None,
        truncated: false,
    });
    mid_turn_fork_items.push(child_followup.clone());
    assert_eq!(
        last_turn_anchor_index(&mid_turn_fork_items),
        Some(mid_turn_fork_items.len() - 1)
    );

    // (b) Idle-parent grandchild fork (parent_is_mid_turn = false -> NO TurnAborted("fork_boundary")):
    // [System, Env, <fork_context session_id="grandchild-1" ...>, inherited Followup(recipient_session_id="child-1"), Assistant("done")]
    let gc_boundary = ConversationItem::system_reminder(
        "<fork_context agent_path=\"/root/build/gc\" session_id=\"grandchild-1\" role=\"worker\">\n\
         Inherited parent conversation history ends at this spawn point; everything after this block belongs to this child session.\n\
         </fork_context>",
    );
    let mut idle_gc_items = vec![
        sys.clone(),
        env.clone(),
        inherited_user,
        child_followup,
        ConversationItem::assistant("done", Vec::new()),
        gc_boundary,
    ];
    assert_eq!(
        last_turn_anchor_index(&idle_gc_items),
        None,
        "idle-parent grandchild fork without TurnAborted must not match inherited child-1 Followup or User"
    );

    let gc_followup = ConversationItem::AgentMessage(AgentMessageItem {
        notice_seq: 5,
        message_id: "gc-f1".into(),
        sender_session_id: "child-1".into(),
        sender_path: "/root/build".into(),
        recipient_session_id: "grandchild-1".into(),
        recipient_path: "/root/build/gc".into(),
        kind: AgentMessageKind::Followup,
        turn_id: Some("gc-turn-1".into()),
        status: None,
        body: "grandchild task".into(),
        background_tasks: None,
        truncated: false,
    });
    idle_gc_items.push(gc_followup);
    assert_eq!(
        last_turn_anchor_index(&idle_gc_items),
        Some(idle_gc_items.len() - 1)
    );
}

#[test]
fn multi_compaction_child_merge_rewind_history_preserves_all_turns_without_continuation_leak() {
    let sys = ConversationItem::system("child sys");
    let env = ConversationItem::user(format!(
        "{ENVIRONMENT_CONTEXT_OPEN_TAG}<cwd>/repo</cwd>{ENVIRONMENT_CONTEXT_CLOSE_TAG}"
    ));
    let meta = ConversationItem::SessionMeta(SessionMetaItem {
        title: Some("worker session".into()),
        manual: false,
        creation_source: None,
    });
    let fork_boundary = ConversationItem::system_reminder(
        "<fork_context agent_path=\"/root/worker\" session_id=\"sess-child\" role=\"worker\">\n\
         Inherited parent conversation history ends at this spawn point; everything after this block belongs to this child session.\n\
         </fork_context>",
    );

    let f1 = ConversationItem::AgentMessage(AgentMessageItem {
        notice_seq: 10,
        message_id: "turn1-followup".into(),
        sender_session_id: "sess-root".into(),
        sender_path: "/root".into(),
        recipient_session_id: "sess-child".into(),
        recipient_path: "/root/worker".into(),
        kind: AgentMessageKind::Followup,
        turn_id: Some("t1".into()),
        status: None,
        body: "turn 1 task".into(),
        background_tasks: None,
        truncated: false,
    });
    let asst1 = ConversationItem::assistant("running turn 1 tool", vec![call("c-t1")]);
    let tool1 = ConversationItem::tool_result("c-t1", "turn 1 tool output");

    let f2 = ConversationItem::AgentMessage(AgentMessageItem {
        notice_seq: 11,
        message_id: "turn2-followup".into(),
        sender_session_id: "sess-root".into(),
        sender_path: "/root".into(),
        recipient_session_id: "sess-child".into(),
        recipient_path: "/root/worker".into(),
        kind: AgentMessageKind::Followup,
        turn_id: Some("t2".into()),
        status: None,
        body: "turn 2 task".into(),
        background_tasks: None,
        truncated: false,
    });
    let asst2 = ConversationItem::assistant("running turn 2 tool", vec![call("c-t2")]);
    let tool2 = ConversationItem::tool_result("c-t2", "turn 2 tool output");

    for with_fork_all in [false, true] {
        let mut pre_compact_1 = vec![sys.clone(), env.clone(), meta.clone()];
        if with_fork_all {
            pre_compact_1.push(fork_boundary.clone());
            pre_compact_1.push(ConversationItem::user("inherited parent prompt"));
            pre_compact_1.push(ConversationItem::TurnAborted(TurnAbortedItem {
                reason: "fork_boundary".into(),
            }));
        }
        pre_compact_1.extend([f1.clone(), asst1.clone(), tool1.clone()]);

        // Compact 1 (tail_token_budget = 0 so Turn 1's Assistant/ToolResult are dropped from live!)
        let archive_1 = merge_rewind_history(&[], &pre_compact_1);
        let assembled_1 = assemble_compacted_history_with(
            &pre_compact_1,
            "summary after turn 1",
            CompactAssembleOptions {
                tail_token_budget: 0,
                extra_reminders: Vec::new(),
            },
        )
        .unwrap();
        let compacted_1 = overlay_live_envelope(assembled_1, &pre_compact_1);

        // Child Turn 2 runs on top of compacted_1, then Compact 2 happens.
        let mut pre_compact_2 = compacted_1;
        pre_compact_2.extend([f2.clone(), asst2.clone(), tool2.clone()]);

        let archive_2 = merge_rewind_history(&archive_1, &pre_compact_2);
        let assembled_2 = assemble_compacted_history_with(
            &pre_compact_2,
            "summary after turn 2",
            CompactAssembleOptions::default(),
        )
        .unwrap();
        let compacted_2 = overlay_live_envelope(assembled_2, &pre_compact_2);
        let compacted_2_no_tail = crate::drop_working_tail(compacted_2.clone());

        let rewind_view = overlay_live_envelope(
            merge_rewind_history(&archive_2, &compacted_2_no_tail),
            &compacted_2_no_tail,
        );

        // Also check direct merge when live already compacted past archive_1's last message_id.
        let direct_post_compact_2 =
            overlay_live_envelope(merge_rewind_history(&archive_1, &compacted_2), &compacted_2);

        for (label, history) in [
            ("sequential", &rewind_view),
            ("post_second_compact", &direct_post_compact_2),
        ] {
            let pos = |target: &ConversationItem| {
                history
                    .iter()
                    .position(|item| item == target)
                    .unwrap_or_else(|| {
                        panic!(
                            "missing {target:?} in {label} (fork_all={with_fork_all}): {history:?}"
                        )
                    })
            };
            let p_f1 = pos(&f1);
            let p_a1 = pos(&asst1);
            let p_t1 = pos(&tool1);
            let p_f2 = pos(&f2);
            let p_a2 = pos(&asst2);
            let p_t2 = pos(&tool2);
            assert!(
                p_f1 < p_a1 && p_a1 < p_t1 && p_t1 < p_f2 && p_f2 < p_a2 && p_a2 < p_t2,
                "out of order in {label} (fork_all={with_fork_all}): {history:?}"
            );
            assert!(
                !history.iter().any(|item| matches!(
                    item,
                    ConversationItem::SystemReminder(r) if r.content.starts_with(CONTINUATION_PREFIX)
                )),
                "continuation summary leaked into rewind_history ({label}, fork_all={with_fork_all}): {history:?}"
            );
            if with_fork_all {
                assert_eq!(
                    history
                        .iter()
                        .filter(|i| is_fork_boundary_reminder(i))
                        .count(),
                    1,
                    "expected 1 fork_context reminder ({label})"
                );
                assert_eq!(
                    &history[0..4],
                    &[
                        sys.clone(),
                        env.clone(),
                        meta.clone(),
                        fork_boundary.clone()
                    ]
                );
            } else {
                assert_eq!(
                    history
                        .iter()
                        .filter(|i| is_fork_boundary_reminder(i))
                        .count(),
                    0
                );
                assert_eq!(&history[0..3], &[sys.clone(), env.clone(), meta.clone()]);
            }
        }
    }
}

#[test]
fn grandchild_compaction_and_overlay_preserve_own_first_fork_context() {
    let sys = ConversationItem::system("grandchild sys");
    let env = ConversationItem::user(format!(
        "{ENVIRONMENT_CONTEXT_OPEN_TAG}<cwd>/repo</cwd>{ENVIRONMENT_CONTEXT_CLOSE_TAG}"
    ));
    let meta = ConversationItem::SessionMeta(SessionMetaItem {
        title: Some("grandchild".into()),
        manual: false,
        creation_source: None,
    });
    let gc_fork_boundary = ConversationItem::system_reminder(
        "<fork_context agent_path=\"/root/build/gc\" session_id=\"grandchild-1\" role=\"worker\">\n\
         Inherited parent conversation history ends at this spawn point; everything after this block belongs to this child session.\n\
         </fork_context>",
    );
    let inherited_child_fork_boundary = ConversationItem::system_reminder(
        "<fork_context agent_path=\"/root/build\" session_id=\"child-1\" role=\"worker\">\n\
         Inherited parent conversation history ends at this spawn point; everything after this block belongs to this child session.\n\
         </fork_context>",
    );
    let inherited_child_followup = ConversationItem::AgentMessage(AgentMessageItem {
        notice_seq: 1,
        message_id: "child-f1".into(),
        sender_session_id: "root-1".into(),
        sender_path: "/root".into(),
        recipient_session_id: "child-1".into(),
        recipient_path: "/root/build".into(),
        kind: AgentMessageKind::Followup,
        turn_id: Some("c-t1".into()),
        status: None,
        body: "child task".into(),
        background_tasks: None,
        truncated: false,
    });
    let gc_followup_1 = ConversationItem::AgentMessage(AgentMessageItem {
        notice_seq: 2,
        message_id: "gc-f1".into(),
        sender_session_id: "child-1".into(),
        sender_path: "/root/build".into(),
        recipient_session_id: "grandchild-1".into(),
        recipient_path: "/root/build/gc".into(),
        kind: AgentMessageKind::Followup,
        turn_id: Some("gc-t1".into()),
        status: None,
        body: "grandchild task 1".into(),
        background_tasks: None,
        truncated: false,
    });
    let gc_asst = ConversationItem::assistant("gc work", vec![call("c-gc-1")]);
    let gc_tool = ConversationItem::tool_result("c-gc-1", "gc tool out");

    let items = vec![
        sys.clone(),
        env.clone(),
        meta.clone(),
        inherited_child_fork_boundary.clone(),
        inherited_child_followup,
        ConversationItem::assistant("child done", Vec::new()),
        gc_fork_boundary.clone(),
        gc_followup_1.clone(),
        gc_asst,
        gc_tool,
    ];

    let assembled = assemble_compacted_history(&items, "gc summary 1").unwrap();
    assert!(
        assembled.contains(&gc_fork_boundary),
        "assemble_compacted_history must keep grandchild's own first <fork_context>: {assembled:?}"
    );
    assert!(
        !assembled.contains(&inherited_child_fork_boundary),
        "assemble_compacted_history must not keep inherited parent <fork_context>: {assembled:?}"
    );

    let mut overlaid = overlay_live_envelope(assembled, &items);
    assert_eq!(
        overlaid
            .iter()
            .filter(|i| is_fork_boundary_reminder(i))
            .count(),
        1
    );
    assert_eq!(&overlaid[0..4], &[sys, env, meta, gc_fork_boundary]);
    assert!(!overlaid.contains(&inherited_child_fork_boundary));
    assert_eq!(
        last_turn_anchor_index(&overlaid),
        overlaid.iter().position(|i| i == &gc_followup_1),
        "after compaction/overlay, last_turn_anchor_index must still match grandchild-1 Followup"
    );

    let gc_followup_2 = ConversationItem::AgentMessage(AgentMessageItem {
        notice_seq: 3,
        message_id: "gc-f2".into(),
        sender_session_id: "child-1".into(),
        sender_path: "/root/build".into(),
        recipient_session_id: "grandchild-1".into(),
        recipient_path: "/root/build/gc".into(),
        kind: AgentMessageKind::Followup,
        turn_id: Some("gc-t2".into()),
        status: None,
        body: "grandchild task 2".into(),
        background_tasks: None,
        truncated: false,
    });
    overlaid.push(gc_followup_2);
    assert_eq!(last_turn_anchor_index(&overlaid), Some(overlaid.len() - 1));
}

#[test]
fn merge_rewind_history_with_folded_mid_turn_agent_message_avoids_duplication_and_preserves_tail() {
    let sys = ConversationItem::system("child sys");
    let env = ConversationItem::user(format!(
        "{ENVIRONMENT_CONTEXT_OPEN_TAG}<cwd>/repo</cwd>{ENVIRONMENT_CONTEXT_CLOSE_TAG}"
    ));
    let meta = ConversationItem::SessionMeta(SessionMetaItem {
        title: Some("child".into()),
        manual: false,
        creation_source: None,
    });
    let fork_boundary = ConversationItem::system_reminder(
        "<fork_context agent_path=\"/root/worker\" session_id=\"sess-child\" role=\"worker\">\n\
         Inherited parent conversation history ends at this spawn point; everything after this block belongs to this child session.\n\
         </fork_context>",
    );

    let f1 = ConversationItem::AgentMessage(AgentMessageItem {
        notice_seq: 1,
        message_id: "m1".into(),
        sender_session_id: "sess-root".into(),
        sender_path: "/root".into(),
        recipient_session_id: "sess-child".into(),
        recipient_path: "/root/worker".into(),
        kind: AgentMessageKind::Followup,
        turn_id: Some("t1".into()),
        status: None,
        body: "turn 1 task".into(),
        background_tasks: None,
        truncated: false,
    });
    let mid_msg = ConversationItem::AgentMessage(AgentMessageItem {
        notice_seq: 2,
        message_id: "m2".into(),
        sender_session_id: "sess-peer".into(),
        sender_path: "/root/peer".into(),
        recipient_session_id: "sess-child".into(),
        recipient_path: "/root/worker".into(),
        kind: AgentMessageKind::Message,
        turn_id: None,
        status: None,
        body: "x".repeat(400),
        background_tasks: None,
        truncated: false,
    });
    let (kept_asst, kept_tool) = (
        ConversationItem::assistant("kept call", vec![call("c-kept")]),
        ConversationItem::tool_result("c-kept", "kept out"),
    );

    let pre_compact_1 = vec![
        sys.clone(),
        env.clone(),
        meta.clone(),
        fork_boundary.clone(),
        f1.clone(),
        mid_msg.clone(),
        kept_asst.clone(),
        kept_tool.clone(),
    ];
    let archive_1 = merge_rewind_history(&[], &pre_compact_1);

    // Budget fits [kept_asst, kept_tool] ONLY, folding mid_msg ("m2") into summary while keeping f1 ("m1").
    let kept_tail_tokens =
        crate::usage::estimate_items_tokens(&[kept_asst.clone(), kept_tool.clone()]);
    let assembled_1 = assemble_compacted_history_with(
        &pre_compact_1,
        "summary folding m2",
        CompactAssembleOptions {
            tail_token_budget: kept_tail_tokens,
            extra_reminders: Vec::new(),
        },
    )
    .unwrap();
    let compacted_1 = overlay_live_envelope(assembled_1, &pre_compact_1);
    assert!(compacted_1.contains(&f1));
    assert!(
        !compacted_1.contains(&mid_msg),
        "m2 must be folded into summary"
    );
    assert!(compacted_1.contains(&kept_tool));

    // (a) Same-turn work continues after Compaction 1 (`asst1b`, `tool1b`), then rewind_history is inspected.
    let (asst1b, tool1b) = (
        ConversationItem::assistant("post-compact-1 call", vec![call("c-1b")]),
        ConversationItem::tool_result("c-1b", "post-compact-1 out"),
    );
    let mut same_turn_live = compacted_1;
    same_turn_live.extend([asst1b.clone(), tool1b.clone()]);

    let same_turn_rewind = overlay_live_envelope(
        merge_rewind_history(&archive_1, &same_turn_live),
        &same_turn_live,
    );
    assert_eq!(
        same_turn_rewind.iter().filter(|i| *i == &f1).count(),
        1,
        "m1 must not be duplicated in same-turn rewind: {same_turn_rewind:?}"
    );
    assert_eq!(
        same_turn_rewind.iter().filter(|i| *i == &mid_msg).count(),
        1,
        "folded m2 must be preserved in rewind_history: {same_turn_rewind:?}"
    );
    assert_eq!(
        same_turn_rewind.iter().filter(|i| *i == &kept_tool).count(),
        1,
        "kept_tool must not be duplicated: {same_turn_rewind:?}"
    );
    assert_eq!(
        same_turn_rewind.iter().filter(|i| *i == &tool1b).count(),
        1,
        "tool1b must be preserved: {same_turn_rewind:?}"
    );

    // (b) Turn 2 (`f2("m3")`, `asst2`, `tool2`) runs on top of same_turn_live, then Compaction 2 runs.
    let f2 = ConversationItem::AgentMessage(AgentMessageItem {
        notice_seq: 3,
        message_id: "m3".into(),
        sender_session_id: "sess-root".into(),
        sender_path: "/root".into(),
        recipient_session_id: "sess-child".into(),
        recipient_path: "/root/worker".into(),
        kind: AgentMessageKind::Followup,
        turn_id: Some("t2".into()),
        status: None,
        body: "turn 2 task".into(),
        background_tasks: None,
        truncated: false,
    });
    let (asst2, tool2) = (
        ConversationItem::assistant("turn 2 call", vec![call("c-2")]),
        ConversationItem::tool_result("c-2", "turn 2 out"),
    );
    let mut pre_compact_2 = same_turn_live;
    pre_compact_2.extend([f2.clone(), asst2.clone(), tool2.clone()]);

    let archive_2 = merge_rewind_history(&archive_1, &pre_compact_2);
    let assembled_2 = assemble_compacted_history(&pre_compact_2, "summary 2").unwrap();
    let compacted_2 = overlay_live_envelope(assembled_2, &pre_compact_2);
    let final_rewind =
        overlay_live_envelope(merge_rewind_history(&archive_2, &compacted_2), &compacted_2);

    for expected in [
        &f1, &mid_msg, &kept_asst, &kept_tool, &asst1b, &tool1b, &f2, &asst2, &tool2,
    ] {
        assert_eq!(
            final_rewind.iter().filter(|i| *i == expected).count(),
            1,
            "expected exactly 1 copy of {expected:?} in final_rewind: {final_rewind:?}"
        );
    }
    let idx = |target: &ConversationItem| final_rewind.iter().position(|i| i == target).unwrap();
    assert!(
        idx(&f1) < idx(&mid_msg)
            && idx(&mid_msg) < idx(&kept_asst)
            && idx(&kept_asst) < idx(&kept_tool)
            && idx(&kept_tool) < idx(&asst1b)
            && idx(&asst1b) < idx(&tool1b)
            && idx(&tool1b) < idx(&f2)
            && idx(&f2) < idx(&asst2)
            && idx(&asst2) < idx(&tool2),
        "strict chronological order violated: {final_rewind:?}"
    );
    assert!(!final_rewind.iter().any(|item| matches!(
        item,
        ConversationItem::SystemReminder(r) if r.content.starts_with(CONTINUATION_PREFIX)
    )));
}

#[tokio::test]
async fn forked_aborted_unpaired_tool_call_compacts_without_concurrent_mutation() {
    let (chat, _chat_dir) = open_chat().await;
    chat.push_user_message("parent task".into()).await.unwrap();
    chat.push_item(ConversationItem::assistant(
        "running tool",
        vec![ToolCall {
            id: "fork-unpaired-1".into(),
            name: "read_file".into(),
            arguments: "{}".into(),
        }],
    ))
    .await
    .unwrap();
    chat.push_item(ConversationItem::TurnAborted(TurnAbortedItem {
        reason: "fork_boundary".into(),
    }))
    .await
    .unwrap();
    chat.append_agent_message(AgentMessageDraft {
        message_id: "fork-followup-1".into(),
        sender_session_id: "sess-parent".into(),
        sender_path: "/root".into(),
        recipient_session_id: "sess-child".into(),
        recipient_path: "/root/worker".into(),
        kind: AgentMessageKind::Followup,
        turn_id: None,
        status: None,
        body: "continue work".into(),
        background_tasks: None,
        truncated: false,
    })
    .await
    .unwrap();

    // Simulate compact_chat sequence: snapshot_for_compact -> prepare_compact_history -> build_request (for estimated_context_tokens) -> commit_compact.
    let snapshot = chat.snapshot_for_compact().await.unwrap();
    let prepared = prepare_compact_history(snapshot.items.to_vec());
    let repair_check_idx = prepared
        .iter()
        .position(|i| matches!(i, ConversationItem::Assistant(a) if a.tool_calls.iter().any(|c| c.id == "fork-unpaired-1")))
        .expect("mid-conversation unpaired assistant preserved");
    assert!(
        matches!(
            prepared.get(repair_check_idx + 1),
            Some(ConversationItem::ToolResult(tr)) if tr.tool_call_id == "fork-unpaired-1"
        ),
        "prepare_compact_history must pair mid-conversation unpaired tool_call before encoding: {prepared:?}"
    );

    let _req = chat.build_request(Vec::new(), scope()).await.unwrap();
    let assembled = assemble_compacted_history(&snapshot.items, "summary").unwrap();
    chat.commit_compact(snapshot, assembled, budget(10_000, 10))
        .await
        .expect("build_request between snapshot_for_compact and commit_compact must not fail with ConcurrentMutation");
}

#[tokio::test]
async fn repair_failure_does_not_mutate_in_memory_items() {
    let dir = tempfile::tempdir().unwrap();
    let path_compact = dir.path().join("repair-compact-atomic.jsonl");
    let chat_compact = ChatStateHandle::spawn(path_compact.clone(), "sys".into())
        .await
        .unwrap();
    chat_compact.push_user_message("ask".into()).await.unwrap();
    chat_compact
        .push_item(ConversationItem::assistant(
            "running",
            vec![call("unpaired-mid-call")],
        ))
        .await
        .unwrap();
    chat_compact
        .push_item(ConversationItem::TurnAborted(TurnAbortedItem {
            reason: "fork_boundary".into(),
        }))
        .await
        .unwrap();
    let before_compact = chat_compact.items().await.unwrap();

    fail_atomic_replace_for(path_compact);
    assert!(
        chat_compact.snapshot_for_compact().await.is_err(),
        "snapshot_for_compact should fail when repair rewrite fails"
    );
    assert_eq!(
        chat_compact.items().await.unwrap(),
        before_compact,
        "failed repair in snapshot_for_compact must not mutate in-memory items"
    );

    let path_req = dir.path().join("repair-request-atomic.jsonl");
    let chat_req = ChatStateHandle::spawn(path_req.clone(), "sys".into())
        .await
        .unwrap();
    chat_req.push_user_message("ask".into()).await.unwrap();
    chat_req
        .push_item(ConversationItem::assistant(
            "running",
            vec![call("unpaired-trailing-call")],
        ))
        .await
        .unwrap();
    let before_req = chat_req.items().await.unwrap();

    fail_atomic_replace_for(path_req);
    assert!(
        chat_req.build_request(Vec::new(), scope()).await.is_err(),
        "build_request should fail when repair rewrite fails"
    );
    assert_eq!(
        chat_req.items().await.unwrap(),
        before_req,
        "failed repair in repair_and_build must not mutate in-memory items"
    );
}

#[test]
fn background_task_notice_truncation_caps_oversized_entries_and_zero_tail_budget_drops_keepables() {
    let huge = "x".repeat(2_000);
    let item = ConversationItem::BackgroundTaskNotice(protocol::BackgroundTaskNoticeItem {
        notice_seq: 1,
        delivery_id: "d-1".into(),
        entries: vec![
            BackgroundTaskNoticeEntry {
                task_id: "t-1".into(),
                status: BackgroundTaskNoticeStatus::Completed,
                exit_code: Some(0),
                signal: None,
                duration_ms: Some(10),
                label: huge.clone(),
                output_note: Some(huge.clone()),
                cleanup_unconfirmed: false,
            },
            BackgroundTaskNoticeEntry {
                task_id: "t-2".into(),
                status: BackgroundTaskNoticeStatus::Failed,
                exit_code: Some(1),
                signal: None,
                duration_ms: Some(20),
                label: huge.clone(),
                output_note: Some(huge),
                cleanup_unconfirmed: false,
            },
        ],
        remaining_pending: 0,
        summary: "two tasks completed".into(),
    });
    let fitted = crate::fit_conversation_to_budget(vec![item], 80);
    assert_eq!(fitted.len(), 1);
    let ConversationItem::BackgroundTaskNotice(notice) = &fitted[0] else {
        panic!("expected BackgroundTaskNotice");
    };
    let frag = protocol::background_task_notice_fragment(notice);
    assert!(
        frag.len() <= 80 * 4,
        "truncated fragment exceeded byte budget ({} > {}): {frag}",
        frag.len(),
        80 * 4
    );

    let big_user = ConversationItem::user("user anchor");
    let big_assistant = ConversationItem::assistant("A".repeat(2_000), Vec::new());
    let skeleton = vec![
        ConversationItem::system("sys"),
        big_user,
        big_assistant,
        ConversationItem::system_reminder(format!("{CONTINUATION_PREFIX}summary")),
    ];
    let compacted = fit_skeleton_working_tail(skeleton, 5);
    assert!(
        !compacted
            .iter()
            .any(|i| matches!(i, ConversationItem::Assistant(_))),
        "oversized keepable assistant must be omitted when max_tokens <= protected: {compacted:?}"
    );
}

#[test]
fn mixed_user_then_agent_message_multi_compaction_preserves_all_turns() {
    let sys = ConversationItem::system("root sys");
    let env = ConversationItem::user(format!(
        "{ENVIRONMENT_CONTEXT_OPEN_TAG}<cwd>/repo</cwd>{ENVIRONMENT_CONTEXT_CLOSE_TAG}"
    ));
    let meta = ConversationItem::SessionMeta(SessionMetaItem {
        title: Some("mixed session".into()),
        manual: false,
        creation_source: None,
    });
    let mut u1 = ConversationItem::user("user turn 1");
    if let ConversationItem::User(u) = &mut u1 {
        u.prompt_index = Some(1);
    }
    let a1 = ConversationItem::assistant("a1", vec![call("c1")]);
    let t1 = ConversationItem::tool_result("c1", "r1");

    let m1 = ConversationItem::AgentMessage(AgentMessageItem {
        notice_seq: 1,
        message_id: "msg-1".into(),
        sender_session_id: "child-1".into(),
        sender_path: "/root/a".into(),
        recipient_session_id: "root".into(),
        recipient_path: "/root".into(),
        kind: AgentMessageKind::Followup,
        turn_id: Some("turn-m1".into()),
        status: None,
        body: "agent wakeup 1".into(),
        background_tasks: None,
        truncated: false,
    });
    let a2 = ConversationItem::assistant("a2", vec![call("c2")]);
    let t2 = ConversationItem::tool_result("c2", "r2");

    let m2 = ConversationItem::AgentMessage(AgentMessageItem {
        notice_seq: 2,
        message_id: "msg-2".into(),
        sender_session_id: "child-1".into(),
        sender_path: "/root/a".into(),
        recipient_session_id: "root".into(),
        recipient_path: "/root".into(),
        kind: AgentMessageKind::Followup,
        turn_id: Some("turn-m2".into()),
        status: None,
        body: "agent wakeup 2".into(),
        background_tasks: None,
        truncated: false,
    });
    let a3 = ConversationItem::assistant("a3", Vec::new());

    // Compact 1 after User(1):
    let pre_1 = vec![
        sys.clone(),
        env.clone(),
        meta.clone(),
        u1.clone(),
        a1.clone(),
        t1.clone(),
    ];
    let archive_1 = merge_rewind_history(&[], &pre_1);
    let c1 = overlay_live_envelope(
        assemble_compacted_history_with(
            &pre_1,
            "s1",
            CompactAssembleOptions {
                tail_token_budget: 0,
                extra_reminders: Vec::new(),
            },
        )
        .unwrap(),
        &pre_1,
    );
    // Simulate compacted state where User(1) anchor was dropped (e.g. drop_working_tail / lossy)
    // and only AgentMessage(m1) turn follows, then Compact 2, then m2, then Compact 3.
    let mut pre_2 = crate::drop_working_tail(c1);
    pre_2.extend([m1.clone(), a2.clone(), t2.clone()]);
    let archive_2 = merge_rewind_history(&archive_1, &pre_2);
    let c2 = overlay_live_envelope(
        assemble_compacted_history_with(
            &pre_2,
            "s2",
            CompactAssembleOptions {
                tail_token_budget: 0,
                extra_reminders: Vec::new(),
            },
        )
        .unwrap(),
        &pre_2,
    );
    let mut pre_3 = c2;
    pre_3.extend([m2.clone(), a3.clone()]);
    let archive_3 = merge_rewind_history(&archive_2, &pre_3);

    for expected in [&u1, &a1, &t1, &m1, &a2, &t2, &m2, &a3] {
        assert_eq!(
            archive_3.iter().filter(|i| *i == expected).count(),
            1,
            "expected exactly one copy of {expected:?} in {archive_3:?}"
        );
    }
}

#[test]
fn merge_rewind_history_mixed_compact_then_new_user_preserves_intermediate_agent_messages() {
    let sys = ConversationItem::system("sys");
    let env = ConversationItem::user(format!(
        "{ENVIRONMENT_CONTEXT_OPEN_TAG}<cwd>/repo</cwd>{ENVIRONMENT_CONTEXT_CLOSE_TAG}"
    ));
    let meta = ConversationItem::SessionMeta(SessionMetaItem {
        title: Some("mixed".into()),
        manual: false,
        creation_source: None,
    });
    let mut u1 = ConversationItem::user("user 1");
    if let ConversationItem::User(u) = &mut u1 {
        u.prompt_index = Some(1);
    }
    let a1 = ConversationItem::assistant("a1", Vec::new());
    let m1 = ConversationItem::AgentMessage(AgentMessageItem {
        notice_seq: 1,
        message_id: "msg-1".into(),
        sender_session_id: "child-1".into(),
        sender_path: "/root/a".into(),
        recipient_session_id: "root".into(),
        recipient_path: "/root".into(),
        kind: AgentMessageKind::Followup,
        turn_id: Some("turn-m1".into()),
        status: None,
        body: "agent wakeup 1".into(),
        background_tasks: None,
        truncated: false,
    });
    let a2 = ConversationItem::assistant("a2", Vec::new());
    let m2 = ConversationItem::AgentMessage(AgentMessageItem {
        notice_seq: 2,
        message_id: "msg-2".into(),
        sender_session_id: "child-1".into(),
        sender_path: "/root/a".into(),
        recipient_session_id: "root".into(),
        recipient_path: "/root".into(),
        kind: AgentMessageKind::Followup,
        turn_id: Some("turn-m2".into()),
        status: None,
        body: "agent wakeup 2".into(),
        background_tasks: None,
        truncated: false,
    });
    let a3 = ConversationItem::assistant("a3", Vec::new());
    let mut u2 = ConversationItem::user("user 2");
    if let ConversationItem::User(u) = &mut u2 {
        u.prompt_index = Some(2);
    }
    let a4 = ConversationItem::assistant("a4", Vec::new());

    let archive = vec![
        sys.clone(),
        env.clone(),
        meta.clone(),
        u1.clone(),
        a1.clone(),
        m1.clone(),
        a2.clone(),
    ];
    let live = vec![
        sys,
        env,
        meta,
        m1.clone(),
        ConversationItem::system_reminder(format!("{CONTINUATION_PREFIX}summary")),
        m2.clone(),
        a3.clone(),
        u2.clone(),
        a4.clone(),
    ];
    let merged = merge_rewind_history(&archive, &live);
    for expected in [&u1, &a1, &m1, &a2, &m2, &a3, &u2, &a4] {
        assert_eq!(
            merged.iter().filter(|i| *i == expected).count(),
            1,
            "expected one copy of {expected:?} in {merged:?}"
        );
    }
}

#[tokio::test]
async fn push_uncommitted_repair_failure_does_not_poison_session() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("push-uncommitted-repair.jsonl");
    let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
        .await
        .unwrap();
    chat.push_item(ConversationItem::assistant(
        "running",
        vec![call("unpaired-push-call")],
    ))
    .await
    .unwrap();
    let before = chat.items().await.unwrap();

    fail_atomic_replace_for(path);
    assert!(
        chat.push_user_message("next prompt".into()).await.is_err(),
        "uncommitted atomic replace failure should fail push"
    );
    assert_eq!(
        chat.items().await.unwrap(),
        before,
        "uncommitted repair failure must not poison failed or mutate items"
    );
    chat.push_user_message("retry prompt".into())
        .await
        .expect("retry after uncommitted rewrite failure should succeed");
}

#[tokio::test]
async fn spawn_forked_derives_next_prompt_index_from_items() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("spawn-forked-prompt-idx.jsonl");
    let mut inherited = ConversationItem::user("inherited prompt");
    if let ConversationItem::User(u) = &mut inherited {
        u.prompt_index = Some(3);
    }
    let items = vec![
        ConversationItem::system("sys"),
        inherited,
        ConversationItem::assistant("ok", Vec::new()),
    ];
    let chat = ChatStateHandle::spawn_forked(path, items).await.unwrap();
    let reserved = chat.reserve_prompt_index().await.unwrap();
    assert_eq!(reserved, 4);
}

#[tokio::test]
async fn repair_and_build_and_snapshot_for_compact_reject_poisoned_session_after_committed_rewrite()
{
    use crate::persist_fault::fail_reopen_after_rewrite_for;

    let dir = tempfile::tempdir().unwrap();

    let path_req = dir.path().join("poisoned-build-req.jsonl");
    let chat_req = ChatStateHandle::spawn(path_req.clone(), "sys".into())
        .await
        .unwrap();
    chat_req.push_user_message("ask".into()).await.unwrap();
    chat_req
        .push_item(ConversationItem::assistant(
            "running",
            vec![call("unpaired-poison-req")],
        ))
        .await
        .unwrap();

    fail_reopen_after_rewrite_for(path_req.clone());
    fail_reopen_after_rewrite_for(path_req);
    let req_err = chat_req
        .build_request(Vec::new(), scope())
        .await
        .expect_err("committed rewrite that fails reopen must poison and fail repair_and_build");
    assert!(matches!(req_err, ChatError::PersistenceFailed(_)));

    let path_compact = dir.path().join("poisoned-compact.jsonl");
    let chat_compact = ChatStateHandle::spawn(path_compact.clone(), "sys".into())
        .await
        .unwrap();
    chat_compact.push_user_message("ask".into()).await.unwrap();
    chat_compact
        .push_item(ConversationItem::assistant(
            "running",
            vec![call("unpaired-poison-compact")],
        ))
        .await
        .unwrap();
    chat_compact
        .push_item(ConversationItem::TurnAborted(TurnAbortedItem {
            reason: "fork_boundary".into(),
        }))
        .await
        .unwrap();

    fail_reopen_after_rewrite_for(path_compact.clone());
    fail_reopen_after_rewrite_for(path_compact);
    let compact_err = chat_compact.snapshot_for_compact().await.expect_err(
        "committed rewrite that fails reopen must poison and fail snapshot_for_compact",
    );
    assert!(matches!(compact_err, ChatError::PersistenceFailed(_)));
}

#[tokio::test]
async fn poisoned_reopen_failure_preserves_meta_sidecar_and_returns_errors_across_all_writers() {
    use crate::persist_fault::fail_reopen_after_rewrite_for;
    use crate::usage::{meta_path_for, read_meta};

    let dir = tempfile::tempdir().unwrap();

    // 1. push_items_batch: double reopen failure keeps disk items aligned, preserves session_path for future/delete, and returns Err.
    let path_batch = dir.path().join("poison-batch.jsonl");
    let chat_batch = ChatStateHandle::spawn(path_batch.clone(), "sys".into())
        .await
        .unwrap();
    chat_batch.push_user_message("u1".into()).await.unwrap();
    fail_reopen_after_rewrite_for(path_batch.clone());
    fail_reopen_after_rewrite_for(path_batch.clone());
    let err = chat_batch
        .push_items_batch(vec![ConversationItem::interjection_user("steer")])
        .await
        .expect_err("double reopen failure in push_batch must return Err");
    assert!(matches!(err, ChatError::PersistenceFailed(_)));
    chat_batch
        .delete()
        .await
        .expect("poisoned session must retain session_path so delete succeeds");

    // 2. commit_sample: double reopen failure persists updated .meta.json usage & receipts AND returns Err.
    let path_sample = dir.path().join("poison-sample.jsonl");
    let chat_sample = ChatStateHandle::spawn(path_sample.clone(), "sys".into())
        .await
        .unwrap();
    chat_sample.push_user_message("ask".into()).await.unwrap();
    let built = chat_sample
        .build_request(Vec::new(), scope())
        .await
        .unwrap();
    fail_reopen_after_rewrite_for(path_sample.clone());
    fail_reopen_after_rewrite_for(path_sample.clone());
    let sample_err = chat_sample
        .commit_sample(
            built.anchor,
            vec![ConversationItem::assistant("reply", Vec::new())],
            TokenUsage {
                total_tokens: Some(420),
                completeness: UsageCompleteness::Complete,
                ..Default::default()
            },
            "",
        )
        .await
        .expect_err("double reopen failure in commit_sample must return Err");
    assert!(matches!(sample_err, ChatError::PersistenceFailed(_)));
    let meta_sample = read_meta(&meta_path_for(&path_sample))
        .expect("meta read")
        .expect("poisoned commit_sample must still write .meta.json");
    assert_eq!(meta_sample.usage.authoritative_total, Some(420));

    // 3. replace_items: double reopen failure persists updated .meta.json (incremented history_epoch) AND returns Err.
    let path_replace = dir.path().join("poison-replace.jsonl");
    let chat_replace = ChatStateHandle::spawn(path_replace.clone(), "sys".into())
        .await
        .unwrap();
    chat_replace.push_user_message("old".into()).await.unwrap();
    fail_reopen_after_rewrite_for(path_replace.clone());
    fail_reopen_after_rewrite_for(path_replace.clone());
    let replace_err = chat_replace
        .replace_items(vec![
            ConversationItem::system("sys"),
            ConversationItem::user("replaced"),
        ])
        .await
        .expect_err("double reopen failure in replace must return Err");
    assert!(matches!(replace_err, ChatError::PersistenceFailed(_)));
    let meta_replace = read_meta(&meta_path_for(&path_replace))
        .expect("meta read")
        .expect("poisoned replace must still write .meta.json");
    assert!(meta_replace.history_epoch >= 1);

    // 4. commit_compact: double reopen failure persists .meta.json AND returns Err.
    let path_compact = dir.path().join("poison-compact.jsonl");
    let chat_compact = ChatStateHandle::spawn(path_compact.clone(), "sys".into())
        .await
        .unwrap();
    chat_compact.push_user_message("long".into()).await.unwrap();
    let snap = chat_compact.snapshot_for_compact().await.unwrap();
    fail_reopen_after_rewrite_for(path_compact.clone());
    fail_reopen_after_rewrite_for(path_compact.clone());
    let compact_err = chat_compact
        .commit_compact(
            snap,
            vec![
                ConversationItem::system("sys"),
                ConversationItem::user("summary"),
            ],
            CompactCommitBudget {
                context_window: 10_000,
                estimate: Arc::new(|_| 10),
            },
        )
        .await
        .expect_err("double reopen failure in commit_compact must return Err");
    assert!(matches!(compact_err, ChatError::PersistenceFailed(_)));
    assert!(read_meta(&meta_path_for(&path_compact)).unwrap().is_some());

    // 5. append_agent_message v4 upgrade on v3 JSONL: double reopen failure returns Err.
    let path_v3 = dir.path().join("poison-v3-upgrade.jsonl");
    std::fs::write(
        &path_v3,
        concat!(
            "{\"schema_version\":3}\n",
            "{\"type\":\"system\",\"content\":\"sys\"}\n"
        ),
    )
    .unwrap();
    let chat_v3 = ChatStateHandle::spawn(path_v3.clone(), "sys".into())
        .await
        .unwrap();
    fail_reopen_after_rewrite_for(path_v3.clone());
    fail_reopen_after_rewrite_for(path_v3);
    let upgrade_err = chat_v3
        .append_agent_message(draft("child", "t1", "done"))
        .await
        .expect_err("double reopen failure in v4 upgrade push must return Err");
    assert!(matches!(upgrade_err, ChatError::PersistenceFailed(_)));
}

#[tokio::test]
async fn bg_contract_delivery_proof_receipt_cannot_confirm_a_different_task() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("proof.jsonl");
    let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
        .await
        .unwrap();
    let first = bg_draft("delivery", "first", "done");
    let receipt = chat
        .append_background_task_notice(first.clone())
        .await
        .unwrap();
    chat.shutdown_history().await.unwrap();
    let chat = ChatStateHandle::load(path, "sys".into()).await.unwrap();
    assert!(chat
        .append_background_task_notice(bg_draft("delivery", "other", "done"))
        .await
        .is_err());
    assert_eq!(
        chat.append_background_task_notice(first).await.unwrap(),
        receipt
    );
    assert_eq!(
        chat.items()
            .await
            .unwrap()
            .iter()
            .filter(|item| matches!(item, ConversationItem::BackgroundTaskNotice(_)))
            .count(),
        1
    );
}

fn notice_observation(request: &str, proofs: &[(&str, u64, &str)]) -> tools::ObservationBatch {
    tools::ObservationBatch {
        anchor: tools::SubmissionAnchor {
            session_id: "legacy".into(),
            branch_id: 0,
            turn_id: "turn".into(),
            request_id: request.into(),
            submit_seq: 0,
        },
        deliveries: proofs
            .iter()
            .map(|&(delivery, seq, task)| tools::DeliveryProof {
                owner_session_id: Some("legacy".into()),
                task_id: task.into(),
                branch: 0,
                prompt_index: None,
                kind: tools::DeliveryProofKind::Notice {
                    delivery_id: delivery.into(),
                    notice_seq: seq,
                },
            })
            .collect(),
    }
}

#[tokio::test]
async fn bg_contract_legacy_receipt_recovers_members_from_live_or_archived_row() {
    use crate::usage::{bg_members_key, meta_path_for, read_meta, write_meta_atomic};

    for archive_only in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy.jsonl");
        let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
            .await
            .unwrap();
        let draft = bg_draft("delivery", "a", "done");
        let receipt = chat
            .append_background_task_notice(draft.clone())
            .await
            .unwrap();
        if archive_only {
            chat.capture_rewind_history(&chat.items().await.unwrap())
                .await
                .unwrap();
        }
        chat.shutdown_history().await.unwrap();
        if archive_only {
            let system = serde_json::to_string(&ConversationItem::system("sys")).unwrap();
            std::fs::write(&path, format!("{system}\n")).unwrap();
        }
        let sidecar = meta_path_for(&path);
        let mut old = read_meta(&sidecar).unwrap().unwrap();
        old.background_task_ids.clear();
        let key = bg_members_key("delivery", &receipt.task_ids);
        assert_eq!(old.notice_receipts.remove(&key), Some(receipt.notice_seq));
        write_meta_atomic(&sidecar, &old).unwrap();

        let chat = ChatStateHandle::load(path, "sys".into()).await.unwrap();
        let before = chat.items().await.unwrap();
        assert!(chat
            .lookup_background_task_notice("delivery", &["b".into()])
            .await
            .is_err());
        assert!(chat
            .append_background_task_notice(bg_draft("delivery", "b", "done"))
            .await
            .is_err());
        assert_eq!(
            chat.append_background_task_notice(draft).await.unwrap(),
            receipt
        );
        assert_eq!(chat.items().await.unwrap(), before);
        chat.shutdown_history().await.unwrap();
    }
}

#[tokio::test]
async fn bg_contract_legacy_compacted_receipt_requires_fresh_full_delivery() {
    use crate::usage::{bg_task_notice_key, meta_path_for, write_meta_atomic, SessionMeta};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("legacy.jsonl");
    let system = serde_json::to_string(&ConversationItem::system("sys")).unwrap();
    std::fs::write(&path, format!("{system}\n")).unwrap();
    let sidecar = meta_path_for(&path);
    let mut old = SessionMeta::new(1, 1, Default::default());
    old.notice_seq_high_water = 7;
    old.notice_receipts
        .insert(bg_task_notice_key("delivery"), 7);
    write_meta_atomic(&sidecar, &old).unwrap();

    let mut draft = bg_draft("delivery", "a", "two tasks");
    draft.entries.extend(bg_draft("delivery", "b", "").entries);
    let ids = vec!["a".to_string(), "b".to_string()];
    let chat = ChatStateHandle::load(path.clone(), "sys".into())
        .await
        .unwrap();
    for candidate in [&ids[..1], &ids[..]] {
        assert_eq!(
            chat.lookup_background_task_notice("delivery", candidate)
                .await
                .unwrap(),
            None
        );
    }
    let unverified = notice_observation("request", &[("delivery", 7, "a")]);
    assert!(matches!(
        chat.record_observation(unverified).await,
        Err(ChatError::PreconditionRejected)
    ));
    let receipt = chat
        .append_background_task_notice(draft.clone())
        .await
        .unwrap();
    assert_eq!(receipt.notice_seq, 8);
    assert_eq!(receipt.task_ids, ids);
    chat.shutdown_history().await.unwrap();

    // Also recover if the process died after JSONL append but before meta replacement.
    for stale_meta in [false, true] {
        if stale_meta {
            write_meta_atomic(&sidecar, &old).unwrap();
        }
        let chat = ChatStateHandle::load(path.clone(), "sys".into())
            .await
            .unwrap();
        assert_eq!(
            chat.lookup_background_task_notice("delivery", &ids)
                .await
                .unwrap(),
            Some(receipt.notice_seq)
        );
        assert!(chat
            .lookup_background_task_notice("delivery", &["b".into(), "a".into()])
            .await
            .is_err());
        assert!(chat
            .append_background_task_notice(bg_draft("delivery", "a", "partial"))
            .await
            .is_err());
        assert_eq!(
            chat.append_background_task_notice(draft.clone())
                .await
                .unwrap(),
            receipt
        );
        let items = chat.items().await.unwrap();
        assert!(matches!(
            &items[..],
            [ConversationItem::System(_), ConversationItem::BackgroundTaskNotice(row)]
                if row.notice_seq == receipt.notice_seq && row.entries == draft.entries
        ));
        chat.shutdown_history().await.unwrap();
    }
}

#[tokio::test]
async fn bg_contract_legacy_short_tail_waits_for_full_archive_or_redelivery() {
    use crate::usage::{bg_members_key, meta_path_for, read_meta, write_meta_atomic};
    for damaged in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy.jsonl");
        let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
            .await
            .unwrap();
        let mut draft = bg_draft("delivery", "a", "two tasks");
        draft.entries.extend(bg_draft("delivery", "b", "").entries);
        let receipt = chat
            .append_background_task_notice(draft.clone())
            .await
            .unwrap();
        let mut items = chat.items().await.unwrap().to_vec();
        chat.capture_rewind_history(&items).await.unwrap();
        let ConversationItem::BackgroundTaskNotice(row) = items.last_mut().unwrap() else {
            unreachable!()
        };
        row.entries.pop();
        row.remaining_pending += 1;
        chat.replace_items(items).await.unwrap();
        chat.shutdown_history().await.unwrap();

        let archive = crate::persist::rewind_history_path(&path);
        let original = std::fs::read(&archive).unwrap();
        if damaged {
            std::fs::write(&archive, b"invalid json\n").unwrap();
        } else {
            std::fs::remove_file(&archive).unwrap();
        }
        let sidecar = meta_path_for(&path);
        let mut old = read_meta(&sidecar).unwrap().unwrap();
        old.background_task_ids.clear();
        old.notice_receipts
            .remove(&bg_members_key("delivery", &receipt.task_ids));
        write_meta_atomic(&sidecar, &old).unwrap();
        for _ in 0..2 {
            let chat = ChatStateHandle::load(path.clone(), "sys".into())
                .await
                .unwrap();
            if !damaged {
                let (history, _) = chat.task_history().await.unwrap();
                assert!(
                    !history.iter().any(|item| matches!(item,
                        ConversationItem::BackgroundTaskNotice(n) if !n.entries.is_empty()
                    )),
                    "an ambiguous prefix must not settle coordinator delivery"
                );
                // The next compaction archives the remaining live prefix.
                // Changing the row's storage location cannot promote it.
                chat.capture_rewind_history(&chat.items().await.unwrap())
                    .await
                    .unwrap();
            }
            for ids in [&receipt.task_ids[..1], &receipt.task_ids[..]] {
                assert_eq!(
                    chat.lookup_background_task_notice("delivery", ids)
                        .await
                        .unwrap(),
                    None
                );
            }
            chat.shutdown_history().await.unwrap();
        }
        if damaged {
            std::fs::write(&archive, original).unwrap();
        }
        let chat = ChatStateHandle::load(path.clone(), "sys".into())
            .await
            .unwrap();
        let confirmed = chat.append_background_task_notice(draft).await.unwrap();
        assert_eq!(
            confirmed.notice_seq,
            receipt.notice_seq + u64::from(!damaged)
        );
        chat.shutdown_history().await.unwrap();
        let chat = ChatStateHandle::load(path, "sys".into()).await.unwrap();
        assert_eq!(
            chat.lookup_background_task_notice("delivery", &receipt.task_ids)
                .await
                .unwrap(),
            Some(confirmed.notice_seq)
        );
        assert!(chat
            .lookup_background_task_notice("delivery", &receipt.task_ids[..1])
            .await
            .is_err());
    }
}

#[tokio::test]
async fn bg_contract_legacy_repair_near_meta_cap_preserves_receipts_and_observation() {
    use crate::usage::{meta_path_for, read_meta, write_meta_atomic};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("legacy.jsonl");
    let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
        .await
        .unwrap();
    for i in 0..24 {
        chat.append_background_task_notice(bg_draft(&format!("delivery-{i}"), "a", "done"))
            .await
            .unwrap();
    }
    chat.capture_rewind_history(&chat.items().await.unwrap())
        .await
        .unwrap();
    chat.shutdown_history().await.unwrap();
    let sidecar = meta_path_for(&path);
    let mut old = read_meta(&sidecar).unwrap().unwrap();
    old.background_task_ids.clear();
    old.notice_receipts
        .retain(|key, _| !key.starts_with("bg_members\0"));
    old.cache_lineage.task_prompt_cache_key = Some(String::new());
    let padding = 16 * 1024 * 1024 - 1024 - serde_json::to_vec(&old).unwrap().len();
    old.cache_lineage.task_prompt_cache_key = Some("x".repeat(padding));
    write_meta_atomic(&sidecar, &old).unwrap();
    drop(old);
    for _ in 0..2 {
        let chat = ChatStateHandle::load(path.clone(), "sys".into())
            .await
            .unwrap();
        assert_eq!(
            chat.lookup_background_task_notice("delivery-0", &["a".into()])
                .await
                .unwrap(),
            Some(1)
        );
        assert!(chat
            .lookup_background_task_notice("delivery-0", &["b".into()])
            .await
            .is_err());
        assert_eq!(
            chat.record_observation(notice_observation("valid", &[("delivery-0", 1, "a")]))
                .await
                .unwrap()
                .submit_seq,
            1
        );
        chat.shutdown_history().await.unwrap();
        assert!(std::fs::metadata(&sidecar).unwrap().len() <= 16 * 1024 * 1024);
        let saved = read_meta(&sidecar).unwrap().unwrap();
        assert_eq!(
            saved.cache_lineage.task_prompt_cache_key.unwrap().len(),
            padding
        );
        assert_eq!(saved.observations.unwrap().submissions.len(), 1);
    }
}

#[tokio::test]
async fn bg_contract_legacy_repair_rechecks_redundant_members_after_restart() {
    use crate::usage::{meta_path_for, read_meta, write_meta_atomic};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("fits.jsonl");
    let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
        .await
        .unwrap();
    for i in 0..24 {
        if i == 23 {
            // Only the live history can reconstruct the final batch.
            chat.capture_rewind_history(&chat.items().await.unwrap())
                .await
                .unwrap();
        }
        let mut draft = bg_draft(&format!("d{i}"), &format!("task-{i}"), "done");
        draft
            .entries
            .extend(bg_draft("unused", &format!("second-{i}"), "").entries);
        chat.append_background_task_notice(draft).await.unwrap();
    }
    chat.shutdown_history().await.unwrap();
    let sidecar = meta_path_for(&path);
    let mut old = read_meta(&sidecar).unwrap().unwrap();
    // The backfill fits on the first load, but leaves less room than the
    // first observation. Keep the original digests for a later comparison.
    const CAP: usize = 16 * 1024 * 1024;
    old.cache_lineage.task_prompt_cache_key = Some(String::new());
    let padding = CAP - 100 - serde_json::to_vec(&old).unwrap().len();
    old.cache_lineage.task_prompt_cache_key = Some("x".repeat(padding));
    let receipts = old.notice_receipts.clone();
    old.background_task_ids.clear();
    old.notice_receipts
        .retain(|key, _| !key.starts_with("bg_members\0"));
    write_meta_atomic(&sidecar, &old).unwrap();
    drop(old);
    let chat = ChatStateHandle::load(path.clone(), "sys".into())
        .await
        .unwrap();
    chat.shutdown_history().await.unwrap();
    assert_eq!(
        std::fs::metadata(&sidecar).unwrap().len(),
        (CAP - 100) as u64
    );
    for _ in 0..2 {
        let chat = ChatStateHandle::load(path.clone(), "sys".into())
            .await
            .unwrap();
        assert!(chat
            .lookup_background_task_notice("d0", &["task-0".into()])
            .await
            .is_err());
        assert!(chat
            .record_observation(notice_observation("wrong", &[("d0", 1, "second-1")]))
            .await
            .is_err());
        // Once the last row leaves the live history its list must remain
        // on disk. The other 23 lists can still be derived from the archive.
        chat.replace_items(vec![ConversationItem::system("sys")])
            .await
            .unwrap();
        let valid = notice_observation("valid", &[("d0", 1, "second-0")]);
        assert_eq!(chat.record_observation(valid).await.unwrap().submit_seq, 1);
        chat.shutdown_history().await.unwrap();
        let saved = read_meta(&sidecar).unwrap().unwrap();
        assert_eq!(saved.notice_receipts, receipts);
        assert_eq!(saved.background_task_ids["d23"], ["task-23", "second-23"]);
        assert_eq!(saved.observations.unwrap().submissions.len(), 1);
        assert_eq!(
            saved.cache_lineage.task_prompt_cache_key.unwrap().len(),
            padding
        );
        assert!(std::fs::metadata(&sidecar).unwrap().len() <= CAP as u64);
    }
}

#[tokio::test]
async fn bg_contract_legacy_archive_precedes_shortened_live_row_across_reopens() {
    use crate::usage::{bg_members_key, meta_path_for, read_meta, write_meta_atomic};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("legacy.jsonl");
    let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
        .await
        .unwrap();
    let mut draft = bg_draft("delivery", "a", "two tasks");
    draft.entries.extend(bg_draft("delivery", "b", "").entries);
    let receipt = chat
        .append_background_task_notice(draft.clone())
        .await
        .unwrap();
    let mut items = chat.items().await.unwrap().to_vec();
    chat.capture_rewind_history(&items).await.unwrap();
    let ConversationItem::BackgroundTaskNotice(row) = items.last_mut().unwrap() else {
        panic!("missing notice");
    };
    row.entries.pop();
    row.remaining_pending += 1;
    chat.replace_items(items).await.unwrap();
    chat.shutdown_history().await.unwrap();
    let sidecar = meta_path_for(&path);
    let mut old = read_meta(&sidecar).unwrap().unwrap();
    old.background_task_ids.clear();
    let key = bg_members_key("delivery", &receipt.task_ids);
    assert_eq!(old.notice_receipts.remove(&key), Some(receipt.notice_seq));
    write_meta_atomic(&sidecar, &old).unwrap();

    for _ in 0..2 {
        let chat = ChatStateHandle::load(path.clone(), "sys".into())
            .await
            .unwrap();
        assert!(chat
            .lookup_background_task_notice("delivery", &receipt.task_ids[..1])
            .await
            .is_err());
        assert!(chat
            .append_background_task_notice(bg_draft("delivery", "a", "partial"))
            .await
            .is_err());
        assert_eq!(
            chat.append_background_task_notice(draft.clone())
                .await
                .unwrap(),
            receipt
        );
        chat.shutdown_history().await.unwrap();
        let saved = read_meta(&sidecar).unwrap().unwrap();
        assert_eq!(saved.notice_receipts.get(&key), Some(&receipt.notice_seq));
        assert_eq!(saved.background_task_ids["delivery"], receipt.task_ids);
    }
}

#[tokio::test]
async fn bg_contract_shortened_row_cannot_add_a_second_membership() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("shortened.jsonl");
    let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
        .await
        .unwrap();
    let mut draft = bg_draft("delivery", "a", "two tasks");
    draft.entries.extend(bg_draft("delivery", "b", "").entries);
    let receipt = chat
        .append_background_task_notice(draft.clone())
        .await
        .unwrap();
    let mut items = chat.items().await.unwrap().to_vec();
    let ConversationItem::BackgroundTaskNotice(row) = items.last_mut().unwrap() else {
        panic!("missing notice");
    };
    row.entries.pop();
    row.remaining_pending += 1;
    chat.replace_items(items).await.unwrap();
    chat.shutdown_history().await.unwrap();

    let chat = ChatStateHandle::load(path, "sys".into()).await.unwrap();
    assert!(chat
        .append_background_task_notice(bg_draft("delivery", "a", "partial"))
        .await
        .is_err());
    assert_eq!(
        chat.append_background_task_notice(draft).await.unwrap(),
        receipt
    );
}

#[tokio::test]
async fn bg_contract_delivery_proof_compacted_membership() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("compacted.jsonl");
    let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
        .await
        .unwrap();
    let first = bg_draft("delivery", "a", "done");
    let receipt = chat
        .append_background_task_notice(first.clone())
        .await
        .unwrap();
    chat.shutdown_history().await.unwrap();
    // Model a compacted transcript with only the durable receipt remaining.
    let system = serde_json::to_string(&ConversationItem::system("sys")).unwrap();
    std::fs::write(&path, format!("{system}\n")).unwrap();
    let chat = ChatStateHandle::load(path, "sys".into()).await.unwrap();
    assert_eq!(
        chat.append_background_task_notice(first).await.unwrap(),
        receipt
    );
    assert!(chat
        .append_background_task_notice(bg_draft("delivery", "b", "done"))
        .await
        .is_err());
    assert!(!chat
        .items()
        .await
        .unwrap()
        .iter()
        .any(|item| matches!(item, ConversationItem::BackgroundTaskNotice(_))));
}

#[tokio::test]
async fn bg_contract_observation_requires_membership_before_and_after_compaction() {
    use crate::usage::{meta_path_for, read_meta};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("legacy.jsonl");
    let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
        .await
        .unwrap();
    chat.append_background_task_notice(bg_draft("one", "a", "done"))
        .await
        .unwrap();
    let mut pair = bg_draft("pair", "b", "two tasks");
    pair.entries.extend(bg_draft("pair", "c", "").entries);
    chat.append_background_task_notice(pair).await.unwrap();
    let wrong = notice_observation("wrong", &[("one", 1, "b")]);
    assert!(matches!(
        chat.record_observation(wrong.clone()).await,
        Err(ChatError::PreconditionRejected)
    ));
    chat.replace_items(vec![ConversationItem::system("sys")])
        .await
        .unwrap();
    chat.shutdown_history().await.unwrap();

    let chat = ChatStateHandle::load(path.clone(), "sys".into())
        .await
        .unwrap();
    let valid = notice_observation("valid", &[("one", 1, "a"), ("pair", 2, "c")]);
    assert_eq!(chat.record_observation(valid).await.unwrap().submit_seq, 1);
    for forged in [
        wrong,
        notice_observation("mixed", &[("pair", 2, "b"), ("pair", 2, "a")]),
        notice_observation("seq", &[("pair", 1, "b")]),
    ] {
        assert!(matches!(
            chat.record_observation(forged).await,
            Err(ChatError::PreconditionRejected)
        ));
    }
    let saved = read_meta(&meta_path_for(&path)).unwrap().unwrap();
    let observations = saved.observations.unwrap();
    assert_eq!(observations.high_water, 1);
    assert_eq!(observations.submissions.len(), 1);
    let reordered = notice_observation("reordered", &[("pair", 2, "c"), ("pair", 2, "b")]);
    assert_eq!(
        chat.record_observation(reordered).await.unwrap().submit_seq,
        2
    );
}

#[tokio::test]
async fn bg_contract_digest_only_observation_needs_verified_ordered_group() {
    use crate::usage::{
        bg_members_key, bg_task_notice_key, meta_path_for, read_meta, write_meta_atomic,
        SessionMeta,
    };

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("legacy.jsonl");
    let system = serde_json::to_string(&ConversationItem::system("sys")).unwrap();
    std::fs::write(&path, format!("{system}\n")).unwrap();
    let sidecar = meta_path_for(&path);
    let mut old = SessionMeta::new(1, 1, Default::default());
    old.notice_seq_high_water = 3;
    for (delivery, seq, ids) in [
        ("pair", 1, vec!["a".to_string(), "b".to_string()]),
        ("one", 2, vec!["c".to_string()]),
        ("retry", 3, vec!["d".to_string(), "e".to_string()]),
    ] {
        old.notice_receipts
            .insert(bg_task_notice_key(delivery), seq);
        old.notice_receipts
            .insert(bg_members_key(delivery, &ids), seq);
    }
    write_meta_atomic(&sidecar, &old).unwrap();
    let chat = ChatStateHandle::load(path.clone(), "sys".into())
        .await
        .unwrap();
    let subset = notice_observation("subset", &[("pair", 1, "b")]);
    for invalid in [
        subset.clone(),
        notice_observation("wrong", &[("one", 2, "b")]),
        notice_observation("reversed", &[("pair", 1, "b"), ("pair", 1, "a")]),
    ] {
        assert!(matches!(
            chat.record_observation(invalid).await,
            Err(ChatError::PreconditionRejected)
        ));
    }
    assert_eq!(
        chat.lookup_background_task_notice("retry", &["d".into(), "e".into()])
            .await
            .unwrap(),
        Some(3)
    );
    let full = notice_observation(
        "full",
        &[
            ("pair", 1, "a"),
            ("one", 2, "c"),
            ("pair", 1, "b"),
            ("retry", 3, "e"),
        ],
    );
    assert_eq!(chat.record_observation(full).await.unwrap().submit_seq, 1);
    chat.shutdown_history().await.unwrap();

    let mut saved = read_meta(&sidecar).unwrap().unwrap();
    assert_eq!(saved.background_task_ids["pair"], ["a", "b"]);
    // A mismatching list and an old unverified observation cannot prove "x".
    saved
        .background_task_ids
        .insert("pair".into(), vec!["x".into()]);
    let mut forged = notice_observation("forged", &[("pair", 1, "x")]);
    forged.anchor.submit_seq = 1;
    saved
        .observations
        .as_mut()
        .unwrap()
        .submissions
        .insert("forged".into(), forged.clone());
    write_meta_atomic(&sidecar, &saved).unwrap();
    let chat = ChatStateHandle::load(path, "sys".into()).await.unwrap();
    assert!(chat.lookup_observation(forged).await.is_err());
    // Recover the original group from the matching historical submission.
    assert_eq!(chat.record_observation(subset).await.unwrap().submit_seq, 2);
}

#[tokio::test]
async fn bg_contract_submit_cut() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.jsonl");
    let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
        .await
        .unwrap();
    chat.append_background_task_notice(bg_draft("d", "b", "ok"))
        .await
        .unwrap();
    let batch = |id: &str| tools::ObservationBatch {
        anchor: tools::SubmissionAnchor {
            session_id: "s".into(),
            branch_id: 0,
            turn_id: "synthetic".into(),
            request_id: id.into(),
            submit_seq: 0,
        },
        deliveries: vec![tools::DeliveryProof {
            owner_session_id: Some("s".into()),
            task_id: "b".into(),
            branch: 0,
            prompt_index: None,
            kind: tools::DeliveryProofKind::Notice {
                delivery_id: "d".into(),
                notice_seq: 1,
            },
        }],
    };
    let first = chat.record_observation(batch("a")).await.unwrap();
    let second = chat.record_observation(batch("b")).await.unwrap();
    assert_ne!(first.submit_seq, second.submit_seq);
    let prefix = chat.rewind_history().await.unwrap().to_vec();
    let mut steer = ConversationItem::indexed_user("steer", 1);
    if let ConversationItem::User(user) = &mut steer {
        user.interjection = true;
    }
    chat.push_items_batch(vec![steer]).await.unwrap();
    chat.record_observation(batch("c")).await.unwrap();
    let later = chat.rewind_history().await.unwrap().to_vec();
    chat.push_indexed_user_message("next".into(), 2)
        .await
        .unwrap();
    chat.record_observation(batch("d")).await.unwrap();
    chat.shutdown_history().await.unwrap();
    let chat = ChatStateHandle::load(path.clone(), "sys".into())
        .await
        .unwrap();
    for (items, n) in [(prefix, 2), (later, 3)] {
        let guard = chat.prepare_rewind(items, format!("cut{n}")).await.unwrap();
        let view = crate::usage::read_meta(guard.meta_tmp())
            .unwrap()
            .unwrap()
            .observations
            .unwrap();
        assert_eq!(view.high_water, 4);
        assert_eq!(view.submissions.len(), n);
        guard.abort().await.unwrap();
        assert!(chat.lookup_observation(batch("d")).await.is_ok());
    }
    let (history, book) = chat.task_history().await.unwrap();
    assert_eq!(book.cuts.len(), 2);
    let cut = history
        .iter()
        .position(|i| matches!(i, ConversationItem::User(_)))
        .unwrap();
    let guard = chat
        .prepare_rewind(history[..cut].to_vec(), "branch".into())
        .await
        .unwrap();
    let mut txn = crate::rewind::prepare_rewind_transaction(
        &path,
        dir.path(),
        "branch".into(),
        1,
        &[],
        &[],
        guard.conversation_tmp().into(),
        guard.meta_tmp().into(),
        guard.history_tmp().into(),
        &[],
        None,
    )
    .await
    .unwrap();
    txn.set_phase(crate::rewind::RewindPhase::Applying)
        .await
        .unwrap();
    guard.commit().await.unwrap();
    txn.note_session_artifacts_applied();
    txn.finish_committed().await.unwrap();
    assert!(chat.record_observation(batch("stale")).await.is_err());
    let mut next = batch("new");
    next.anchor.branch_id = 1;
    assert_eq!(chat.record_observation(next).await.unwrap().submit_seq, 5);
    chat.shutdown_history().await.unwrap();
}

#[test]
fn bg_contract_rewind_proofs_partial_compaction() {
    let notice = ConversationItem::BackgroundTaskNotice(protocol::BackgroundTaskNoticeItem {
        notice_seq: 1,
        delivery_id: "d".into(),
        entries: (0..16)
            .map(|i| bg_draft("d", &format!("b-{i}"), "done").entries.remove(0))
            .collect(),
        remaining_pending: 0,
        summary: String::new(),
    });
    let live = crate::fit_conversation_to_budget(vec![notice.clone()], 64);
    assert!(
        matches!(live.first(),Some(ConversationItem::BackgroundTaskNotice(n)) if n.entries.len()<16)
    );
    for mut archive in [vec![], vec![ConversationItem::indexed_user("first", 1)]] {
        archive.push(notice.clone());
        let merged = merge_rewind_history(&archive, &live);
        assert_eq!(merged, archive);
    }
}

#[tokio::test]
async fn bg_contract_report_wire_history() {
    let (chat, _chat_dir) = open_chat().await;
    let mut message = draft("agent", "t1", "{}");
    message.background_tasks = Some(
        serde_json::from_value(
            serde_json::json!({"owner_agent_path":"/root/agent","reason":"missing_report"}),
        )
        .unwrap(),
    );
    chat.append_agent_message(message.clone()).await.unwrap();
    let mut note = message.clone();
    note.kind = AgentMessageKind::Message;
    note.message_id = "ordinary".into();
    chat.append_agent_message(note).await.unwrap();
    let path = chat.path();
    chat.shutdown_history().await.unwrap();
    drop(chat);
    let restored = ChatStateHandle::load(path, "sys".into()).await.unwrap();
    let items = restored.items().await.unwrap();
    let stored = notices(&items);
    assert_eq!(stored[0].background_tasks, message.background_tasks);
    assert!(stored[1].background_tasks.is_none());
    assert_eq!(
        crate::usage::estimate_items_tokens(&items[items.len() - 2..]),
        stored
            .iter()
            .map(|m| protocol::agent_message_fragment(m).len())
            .sum::<usize>()
            .div_ceil(4) as u64
    );
}

#[tokio::test]
async fn bg_contract_parent_receipt() {
    let (chat, _chat_dir) = open_chat().await;
    let mut message = draft("agent", "t1", "{}");
    message.background_tasks = Some(
        serde_json::from_value(
            serde_json::json!({"owner_agent_path":"/root/agent","reason":"missing_report"}),
        )
        .unwrap(),
    );
    let first = chat.append_agent_message(message.clone()).await.unwrap();
    assert_eq!(
        chat.append_agent_message(message.clone())
            .await
            .unwrap()
            .notice_seq,
        first.notice_seq
    );
    message.body.push('!');
    assert!(chat.append_agent_message(message).await.is_err());
    assert_eq!(notices(&chat.items().await.unwrap()).len(), 1);
}

#[tokio::test]
async fn bg_contract_parent_receipt_restart_repair_and_conflicts() {
    use crate::usage::{meta_path_for, read_meta, write_meta_atomic};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("parent.jsonl");
    let meta_path = meta_path_for(&path);
    let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
        .await
        .unwrap();
    let prefix = chat.rewind_history().await.unwrap().to_vec();
    let mut message = draft("worker", "t", "{\"result\":true}");
    message.message_id = "turn-result:sess-worker:t".into();
    message.background_tasks = Some(
        serde_json::from_value(
            serde_json::json!({"owner_agent_path":"/root/worker","reason":"missing_report"}),
        )
        .unwrap(),
    );
    let seq = chat
        .append_agent_message(message.clone())
        .await
        .unwrap()
        .notice_seq;
    let guard = chat
        .prepare_rewind(prefix, "drop-report".into())
        .await
        .unwrap();
    let candidate = read_meta(guard.meta_tmp()).unwrap().unwrap();
    assert!(candidate.pending_results.is_empty());
    assert!(candidate.result_receipts.contains_key(&message.message_id));
    guard.abort().await.unwrap();
    assert_eq!(chat.pending_results().await.unwrap().len(), 1);
    chat.shutdown_history().await.unwrap();
    drop(chat);
    let mut meta = read_meta(&meta_path).unwrap().unwrap();
    meta.result_receipts.clear();
    meta.pending_results.clear();
    write_meta_atomic(&meta_path, &meta).unwrap();
    let chat = ChatStateHandle::load(path.clone(), "sys".into())
        .await
        .unwrap();
    let mut wrong = message.clone();
    wrong.recipient_session_id = "other".into();
    assert!(chat.append_agent_message(wrong).await.is_err());
    assert_eq!(
        chat.append_agent_message(message.clone())
            .await
            .unwrap()
            .notice_seq,
        seq
    );
    assert_eq!(notices(&chat.items().await.unwrap()).len(), 1);
    let pending = chat.pending_results().await.unwrap();
    assert_eq!(pending, [message.clone().into_item(seq)]);
    let receipt = pending[0].result_receipt().unwrap();
    chat.shutdown_history().await.unwrap();
    drop(chat);
    let system = serde_json::to_string(&ConversationItem::system("sys")).unwrap();
    std::fs::write(&path, format!("{system}\n")).unwrap();
    let chat = ChatStateHandle::load(path.clone(), "sys".into())
        .await
        .unwrap();
    assert_eq!(chat.pending_results().await.unwrap(), pending);
    let mut wrong = receipt.clone();
    wrong.version += 1;
    assert!(chat.observe_results(vec![wrong]).await.is_err());
    assert_eq!(chat.pending_results().await.unwrap(), pending);
    chat.observe_results(vec![receipt]).await.unwrap();
    assert!(chat.pending_results().await.unwrap().is_empty());
    assert_eq!(
        chat.append_agent_message(message.clone())
            .await
            .unwrap()
            .notice_seq,
        seq
    );
    chat.shutdown_history().await.unwrap();
    drop(chat);
    let mut meta = read_meta(&meta_path).unwrap().unwrap();
    meta.result_receipts.clear();
    write_meta_atomic(&meta_path, &meta).unwrap();
    let chat = ChatStateHandle::load(path, "sys".into()).await.unwrap();
    assert!(chat.append_agent_message(message).await.is_err());
    assert!(notices(&chat.items().await.unwrap()).is_empty());
}

#[tokio::test]
async fn bg_contract_parent_receipt_meta_write_failure() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("parent.jsonl");
    let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
        .await
        .unwrap();
    let meta = crate::usage::meta_path_for(&path);
    let mut msg = draft("child", "t", "正文");
    msg.background_tasks = Some(
        serde_json::from_value(
            serde_json::json!({"owner_agent_path":"/root/child","reason":"missing_report"}),
        )
        .unwrap(),
    );
    // Upgrade first so the failing replacement targets the receipt, not schema migration.
    chat.append_agent_message(draft("child", "earlier", "note"))
        .await
        .unwrap();
    let saved = dir.path().join("saved");
    std::fs::rename(&meta, &saved).unwrap();
    std::fs::create_dir(&meta).unwrap();
    assert!(chat.append_agent_message(msg.clone()).await.is_err());
    assert_eq!(notices(&chat.items().await.unwrap()).len(), 2);
    let state = chat.inspect_result(msg.clone()).await.unwrap();
    assert!(state.has_key && !state.confirmed);
    let snap = chat.snapshot_for_compact().await.unwrap();
    assert!(matches!(
        chat.commit_compact(snap.clone(), snap.items.to_vec(), budget(100_000, 1))
            .await,
        Err(ChatError::PreconditionRejected)
    ));
    std::fs::remove_dir(&meta).unwrap();
    std::fs::rename(saved, meta).unwrap();
    chat.append_agent_message(msg.clone()).await.unwrap();
    assert!(chat.inspect_result(msg).await.unwrap().confirmed);
    assert_eq!(notices(&chat.items().await.unwrap()).len(), 2);
    assert_eq!(chat.pending_results().await.unwrap().len(), 1);
}

#[tokio::test]
async fn bg_contract_fork_all_inherited_result_compacts_after_reload() {
    let dir = tempfile::tempdir().unwrap();
    let mut inherited = draft("agent", "t1", "report");
    inherited.background_tasks = Some(protocol::BackgroundTaskReport {
        reason: Some(protocol::BackgroundReportReason::MissingReport),
        owner_agent_path: "/root/agent".into(),
        ..Default::default()
    });
    let mut items = vec![
        ConversationItem::system("sys"),
        ConversationItem::user("earlier"),
        ConversationItem::AgentMessage(inherited.clone().into_item(9)),
        ConversationItem::user("last"),
    ];
    for child in ["child", "grandchild"] {
        let path = dir.path().join(format!("{child}.jsonl"));
        let chat = ChatStateHandle::spawn_forked(path.clone(), items)
            .await
            .unwrap();
        assert!(chat.pending_results().await.unwrap().is_empty());
        items = chat.items().await.unwrap().to_vec();
        assert_eq!(
            notices(&items)[0].background_tasks,
            inherited.background_tasks
        );
        chat.shutdown_history().await.unwrap();
        drop(chat);
        let chat = ChatStateHandle::load(path, "sys".into()).await.unwrap();
        assert!(
            !chat
                .inspect_result(inherited.clone())
                .await
                .unwrap()
                .confirmed
        );
        let snap = chat.snapshot_for_compact().await.unwrap();
        let candidate = assemble_compacted_history(&snap.items, "summary").unwrap();
        assert!(
            chat.commit_compact(snap, candidate, budget(100_000, 1))
                .await
                .unwrap()
                .applied
        );
        assert!(
            chat.append_agent_message(draft("fresh", "t2", "result"))
                .await
                .unwrap()
                .notice_seq
                > 9
        );
        chat.shutdown_history().await.unwrap();
    }
}

fn report_draft(sender: &str, turn: &str) -> AgentMessageDraft {
    let mut msg = draft(sender, turn, "verification incomplete");
    msg.message_id = format!("turn-result:{}:{turn}", msg.sender_session_id);
    msg.background_tasks = Some(protocol::BackgroundTaskReport {
        reason: Some(protocol::BackgroundReportReason::MissingReport),
        owner_agent_path: msg.sender_path.clone(),
        ..Default::default()
    });
    msg
}

#[tokio::test]
async fn bg_contract_inherited_result_cannot_be_claimed_by_replay() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("child.jsonl");
    let msg = report_draft("agent", "T1");
    let items = vec![
        ConversationItem::system("sys"),
        ConversationItem::user("earlier"),
        ConversationItem::AgentMessage(msg.clone().into_item(9)),
        ConversationItem::user("last"),
    ];
    let mut chat = ChatStateHandle::spawn_forked(path.clone(), items)
        .await
        .unwrap();
    for round in 0..2 {
        let inspection = chat.inspect_result(msg.clone()).await.unwrap();
        assert!(inspection.inherited && inspection.has_key && !inspection.confirmed);
        let mut alias = msg.clone();
        alias.sender_session_id = "other".into();
        for replay in [msg.clone(), alias] {
            assert!(matches!(
                chat.append_agent_message(replay).await,
                Err(ChatError::PreconditionRejected)
            ));
        }
        assert!(chat.pending_results().await.unwrap().is_empty());
        assert!(!chat.inspect_result(msg.clone()).await.unwrap().confirmed);
        if round == 0 {
            let snap = chat.snapshot_for_compact().await.unwrap();
            let candidate = assemble_compacted_history(&snap.items, "summary").unwrap();
            chat.commit_compact(snap, candidate, budget(100_000, 1))
                .await
                .unwrap();
            chat.shutdown_history().await.unwrap();
            drop(chat);
            chat = ChatStateHandle::load(path.clone(), "sys".into())
                .await
                .unwrap();
        }
    }
    let mut local = report_draft("worker", "T1");
    local.recipient_session_id = "child".into();
    chat.append_agent_message(local.clone()).await.unwrap();
    assert!(chat.inspect_result(local.clone()).await.unwrap().confirmed);
    assert_eq!(chat.pending_results().await.unwrap().len(), 1);
    chat.shutdown_history().await.unwrap();
    drop(chat);

    // Simulate a prior release accepting the same inherited message as
    // local. Repair only the matching stale claim and keep the local one.
    let sidecar = crate::usage::meta_path_for(&path);
    let mut bad = crate::usage::read_meta(&sidecar).unwrap().unwrap();
    let copied = msg.clone().into_item(9);
    bad.result_receipts
        .insert(msg.message_id.clone(), copied.result_receipt().unwrap());
    bad.pending_results.insert(msg.message_id.clone(), copied);
    crate::usage::write_meta_atomic(&sidecar, &bad).unwrap();
    let chat = ChatStateHandle::load(path, "sys".into()).await.unwrap();
    assert!(!chat.inspect_result(msg.clone()).await.unwrap().confirmed);
    assert!(chat.inspect_result(local.clone()).await.unwrap().confirmed);
    let pending = chat.pending_results().await.unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].message_id, local.message_id);
    let repaired = crate::usage::read_meta(&sidecar).unwrap().unwrap();
    assert!(!repaired.result_receipts.contains_key(&msg.message_id));
    assert!(!repaired.pending_results.contains_key(&msg.message_id));
}

#[tokio::test]
async fn bg_contract_legacy_child_only_migrates_the_verified_prefix() {
    use crate::usage::{meta_path_for, read_meta, write_meta_atomic};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("child.jsonl");
    let meta_path = meta_path_for(&path);
    let boundary = "<fork_context agent_path=\"/root/child\" session_id=\"child\" role=\"worker\">\nInherited parent conversation history ends at this spawn point; everything after this block belongs to this child session.\n</fork_context>";
    let msg = report_draft("agent", "inherited");
    let mut local = report_draft("worker", "local");
    local.recipient_session_id = "child".into();
    let mut followup = draft("parent", "first", "run");
    followup.kind = AgentMessageKind::Followup;
    followup.recipient_session_id = "child".into();
    let items = vec![
        ConversationItem::system("sys"),
        ConversationItem::user("earlier"),
        ConversationItem::AgentMessage(msg.clone().into_item(9)),
        ConversationItem::system_reminder(boundary),
        ConversationItem::AgentMessage(followup.into_item(10)),
    ];
    let chat = ChatStateHandle::spawn_forked(path.clone(), items)
        .await
        .unwrap();
    chat.append_agent_message(local.clone()).await.unwrap();
    chat.shutdown_history().await.unwrap();
    drop(chat);
    let mut legacy = read_meta(&meta_path).unwrap().unwrap();
    legacy
        .notice_receipts
        .retain(|k, _| !k.starts_with("inherited_result\0"));
    legacy.pending_results.clear();
    legacy.result_receipts.clear();
    write_meta_atomic(&meta_path, &legacy).unwrap();

    let chat = ChatStateHandle::load(path.clone(), "sys".into())
        .await
        .unwrap();
    chat.bind_fork_boundary(boundary.into(), boundary.into())
        .await
        .unwrap();
    assert!(matches!(
        chat.append_agent_message(msg.clone()).await,
        Err(ChatError::PreconditionRejected)
    ));
    let snap = chat.snapshot_for_compact().await.unwrap();
    let candidate = assemble_compacted_history(&snap.items, "summary").unwrap();
    assert!(matches!(
        chat.commit_compact(snap, candidate, budget(100_000, 1))
            .await,
        Err(ChatError::PreconditionRejected)
    ));
    chat.append_agent_message(local.clone()).await.unwrap();
    chat.shutdown_history().await.unwrap();
    drop(chat);
    let meta = read_meta(&meta_path).unwrap().unwrap();
    assert_eq!(meta.pending_results.len(), 1);
    assert_eq!(
        meta.notice_receipts
            .get(&format!("inherited_result\0{}", msg.message_id)),
        Some(&9)
    );
    let chat = ChatStateHandle::load(path, "sys".into()).await.unwrap();
    chat.bind_fork_boundary(boundary.into(), boundary.into())
        .await
        .unwrap();
    assert!(chat.inspect_result(local).await.unwrap().confirmed);
    assert!(!chat.inspect_result(msg).await.unwrap().confirmed);
    let snap = chat.snapshot_for_compact().await.unwrap();
    let candidate = assemble_compacted_history(&snap.items, "summary").unwrap();
    assert!(
        chat.commit_compact(snap, candidate, budget(100_000, 1))
            .await
            .unwrap()
            .applied
    );
}

#[tokio::test]
async fn report_size_admission_includes_the_pending_tool_wait_before_jsonl_append() {
    let dir = tempfile::tempdir().unwrap();
    let make = |path| async {
        let chat = ChatStateHandle::spawn(path, "sys".into()).await.unwrap();
        chat.push_item(ConversationItem::assistant(
            "",
            vec![ToolCall {
                id: "w".into(),
                name: "write_file".into(),
                arguments: "{}".into(),
            }],
        ))
        .await
        .unwrap();
        chat
    };
    // Measure the serialized envelope. Leave room for the token count to grow,
    // but less than a single serialized wait fingerprint.
    let baseline = make(dir.path().join("baseline.jsonl")).await;
    let mut report = report_draft("child", "t");
    report.body.clear();
    baseline.append_agent_message(report.clone()).await.unwrap();
    let overhead = std::fs::metadata(crate::usage::meta_path_for(&baseline.path()))
        .unwrap()
        .len() as usize;
    report.body = "x".repeat(16 * 1024 * 1024 - overhead - 64);
    let chat = make(dir.path().join("parent.jsonl")).await;
    let original = std::fs::read(chat.path()).unwrap();
    chat.during_tool_wait("w", false, crate::ToolWait::Approval, async {
        let error = chat.append_agent_message(report.clone()).await.unwrap_err();
        assert!(
            matches!(error, ChatError::ContentBudgetExceeded),
            "{error:?}"
        );
        assert_eq!(std::fs::read(chat.path()).unwrap(), original);
        assert!(!chat.inspect_result(report.clone()).await.unwrap().has_key);
    })
    .await
    .unwrap();
    chat.append_agent_message(report).await.unwrap();
}
