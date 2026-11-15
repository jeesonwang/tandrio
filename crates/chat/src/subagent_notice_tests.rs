use std::sync::Arc;

use protocol::{
    ApiBackend, BackgroundTaskNoticeDraft, BackgroundTaskNoticeEntry, BackgroundTaskNoticeStatus,
    ConversationItem, ProviderScope, SubagentNoticeDraft, SubagentNoticeItem,
    SubagentNoticeStatus, TokenUsage, ToolCall, UsageCompleteness,
};

use crate::persist_fault::fail_atomic_replace_for;
use crate::{
    assemble_compacted_history, is_compactable, last_user_index, prepare_compact_history,
    prepare_lossy_history, ChatError, ChatStateHandle, CompactCommitBudget, RequestAnchor,
};

fn scope() -> ProviderScope {
    ProviderScope::new(ApiBackend::ChatCompletions, "test", "notice-model")
}

fn draft(agent: &str, submission: &str, message: impl Into<String>) -> SubagentNoticeDraft {
    SubagentNoticeDraft {
        agent_id: agent.into(),
        status: SubagentNoticeStatus::Completed,
        submission_id: submission.into(),
        message: message.into(),
        result_truncated: false,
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

fn notices(items: &[ConversationItem]) -> Vec<&SubagentNoticeItem> {
    items
        .iter()
        .filter_map(|item| match item {
            ConversationItem::SubagentNotice(notice) => Some(notice),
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

async fn open_chat() -> ChatStateHandle {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("notice.jsonl");
    // Keep the directory alive for the handle by leaking it. Tests are short-lived.
    let _ = Box::leak(Box::new(dir));
    ChatStateHandle::spawn(path, "sys".into()).await.unwrap()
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
    let chat = open_chat().await;
    chat.push_user_message("ask".into()).await.unwrap();
    chat.push_item(ConversationItem::assistant(
        "calls",
        vec![call("call-a"), call("call-b")],
    ))
    .await
    .unwrap();
    let first = chat
        .append_subagent_notice(draft("agent", "sub-1", "notice-mid"))
        .await
        .unwrap();
    chat.push_item(ConversationItem::tool_result("call-a", "result-a"))
        .await
        .unwrap();
    chat.append_subagent_notice(draft("agent", "sub-2", "notice-between"))
        .await
        .unwrap();
    chat.push_item(ConversationItem::tool_result("call-b", "result-b"))
        .await
        .unwrap();
    let stored = chat.items().await.unwrap();
    let messages: Vec<&str> = notices(&stored)
        .iter()
        .map(|notice| notice.message.as_str())
        .collect();
    assert_eq!(messages, ["notice-mid", "notice-between"]);
    let call_at = stored
        .iter()
        .position(|item| matches!(item, ConversationItem::Assistant(_)))
        .unwrap();
    let mid_at = stored
        .iter()
        .position(
            |item| matches!(item, ConversationItem::SubagentNotice(n) if n.message == "notice-mid"),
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
    let reloaded = ChatStateHandle::load(chat.path(), "sys".into())
        .await
        .unwrap();
    let reloaded_items = reloaded.items().await.unwrap();
    assert!(
        !format!("{reloaded_items:?}").contains("interrupted"),
        "{reloaded_items:?}"
    );
    assert_eq!(notices(&reloaded_items).len(), 2);

    let duplicate = reloaded
        .append_subagent_notice(draft("agent", "sub-1", "other-body"))
        .await
        .unwrap();
    assert_eq!(duplicate.notice_seq, first.notice_seq);
    assert_eq!(notices(&reloaded.items().await.unwrap()).len(), 2);

    let broken = open_chat().await;
    broken
        .push_item(ConversationItem::assistant("calls", vec![call("only")]))
        .await
        .unwrap();
    broken
        .append_subagent_notice(draft("agent", "gap", "between"))
        .await
        .unwrap();
    broken.push_user_message("real-user".into()).await.unwrap();
    let repaired = ChatStateHandle::load(broken.path(), "sys".into())
        .await
        .unwrap();
    let items = repaired.items().await.unwrap();
    assert!(items.iter().any(|item| matches!(item, ConversationItem::ToolResult(r) if r.content == "interrupted" && r.tool_call_id == "only")));
    let user_at = items
        .iter()
        .position(|item| matches!(item, ConversationItem::User(u) if u.content == "real-user"))
        .unwrap();
    let synthetic = items
        .iter()
        .position(
            |item| matches!(item, ConversationItem::ToolResult(r) if r.content == "interrupted"),
        )
        .unwrap();
    assert!(synthetic < user_at, "{items:?}");
}

#[tokio::test]
async fn subagent_notice_preserves_inflight_usage() {
    let chat = open_chat().await;
    chat.push_user_message("ask".into()).await.unwrap();
    let built = chat.build_request(Vec::new(), scope()).await.unwrap();
    let anchor: RequestAnchor = built.anchor.clone();
    assert_eq!(anchor.notice_seq, 0);
    let receipt = chat
        .append_subagent_notice(draft("agent", "inflight", "n".repeat(40)))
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
    assert_eq!(ledger.estimated_since_model, 40u64.div_ceil(4));
    assert_eq!(
        ledger.usage_anchor_item_count,
        chat.items().await.unwrap().len() as u64
    );
    let reloaded = ChatStateHandle::load(chat.path(), "sys".into())
        .await
        .unwrap();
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

    let missing = open_chat().await;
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

    let stale = open_chat().await;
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

    let failed = open_chat().await;
    failed.push_user_message("ask".into()).await.unwrap();
    let built = failed.build_request(Vec::new(), scope()).await.unwrap();
    let kept = failed
        .append_subagent_notice(draft("agent", "kept", "kept-notice"))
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
    let chat = open_chat().await;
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
    let reloaded = ChatStateHandle::load(chat.path(), "sys".into())
        .await
        .unwrap();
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
        .insert(crate::usage::notice_key("agent", "sub"), 1);
    crate::usage::write_meta_atomic(&crate::usage::meta_path_for(&path), &meta).unwrap();
    let chat = ChatStateHandle::load(path, "sys".into()).await.unwrap();
    assert_eq!(
        chat.usage_snapshot().await.unwrap().authoritative_total,
        None
    );
    let receipt = chat
        .append_subagent_notice(draft("agent", "sub", "again"))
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
        .insert(crate::usage::notice_key("agent", "sub"), 9);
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
            .get(&crate::usage::notice_key("agent", "sub")),
        Some(&9)
    );
    assert!(stored.next_prompt_index >= 4);
    let receipt = chat
        .append_subagent_notice(draft("agent", "sub", "again"))
        .await
        .unwrap();
    assert_eq!(receipt.notice_seq, 9);
}

#[tokio::test]
async fn subagent_notice_commit_sample_is_atomic() {
    let chat = open_chat().await;
    chat.push_user_message("ask".into()).await.unwrap();
    let built = chat.build_request(Vec::new(), scope()).await.unwrap();
    let kept = chat
        .append_subagent_notice(draft("agent", "kept", "kept-notice"))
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
    let reloaded = ChatStateHandle::load(chat.path(), "sys".into())
        .await
        .unwrap();
    assert_eq!(reloaded.items().await.unwrap().len(), stored.len());
    assert_eq!(
        reloaded.usage_snapshot().await.unwrap().authoritative_total,
        Some(90)
    );
}

#[tokio::test]
async fn subagent_notice_survives_commit_rules() {
    let chat = open_chat().await;
    chat.push_user_message("early".into()).await.unwrap();
    chat.push_item(ConversationItem::assistant("old", Vec::new()))
        .await
        .unwrap();
    let early = chat
        .append_subagent_notice(draft("agent", "early", "early-notice"))
        .await
        .unwrap();
    chat.push_user_message("tail".into()).await.unwrap();
    chat.push_item(ConversationItem::SessionMeta(protocol::SessionMetaItem {
        title: Some("kept-title".into()),
        manual: true,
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
        .append_subagent_notice(draft("agent", "tail", "tail-notice"))
        .await
        .unwrap();
    let prepared = prepare_compact_history(snapshot.items.clone());
    assert!(notices(&prepared)
        .iter()
        .any(|notice| notice.message == "early-notice"));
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
            .any(|notice| notice.message == "early-notice")
            || notices(&assembled)
                .iter()
                .all(|notice| notice.notice_seq != early.notice_seq)
    );
    let committed = chat
        .commit_compact(snapshot.clone(), assembled, budget(10_000, 10))
        .await
        .unwrap();
    let tail_hits = notices(&committed)
        .iter()
        .filter(|notice| notice.notice_seq == tail.notice_seq)
        .count();
    assert_eq!(tail_hits, 1);
    assert!(committed.iter().any(|item| matches!(item, ConversationItem::SessionMeta(meta) if meta.title.as_deref() == Some("kept-title"))));
    assert!(committed.iter().any(
        |item| matches!(item, ConversationItem::Route(route) if route.provider == "kept-provider")
    ));
    let ledger = chat.usage_snapshot().await.unwrap();
    assert_eq!(ledger.authoritative_notice_seq, tail.notice_seq);
    let replay = chat
        .append_subagent_notice(draft("agent", "early", "ignored"))
        .await
        .unwrap();
    assert_eq!(replay.notice_seq, early.notice_seq);

    let race = open_chat().await;
    race.push_user_message("early".into()).await.unwrap();
    race.push_user_message("tail".into()).await.unwrap();
    let snapshot = race.snapshot_for_compact().await.unwrap();
    let kept = race
        .append_subagent_notice(draft("agent", "race", "race-notice"))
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

    let sized = open_chat().await;
    sized.push_user_message("early".into()).await.unwrap();
    sized.push_user_message("tail".into()).await.unwrap();
    let snapshot = sized.snapshot_for_compact().await.unwrap();
    let kept = sized
        .append_subagent_notice(draft("agent", "sized", "sized-notice"))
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

    let fault = open_chat().await;
    fault.push_user_message("early".into()).await.unwrap();
    fault.push_user_message("tail".into()).await.unwrap();
    let snapshot = fault.snapshot_for_compact().await.unwrap();
    let kept = fault
        .append_subagent_notice(draft("agent", "fault", "fault-notice"))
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
        ConversationItem::SubagentNotice(SubagentNoticeItem {
            notice_seq: 1,
            agent_id: "agent".into(),
            status: SubagentNoticeStatus::Cancelled,
            submission_id: "lossy".into(),
            message: "keep-me".into(),
            result_truncated: false,
        }),
    ]);
    assert_eq!(notices(&lossy).len(), 1);
}

#[test]
fn subagent_notice_tail_rules() {
    let items = vec![
        ConversationItem::system("sys"),
        ConversationItem::SubagentNotice(SubagentNoticeItem {
            notice_seq: 1,
            agent_id: "agent".into(),
            status: SubagentNoticeStatus::Failed,
            submission_id: "before".into(),
            message: "before-user".into(),
            result_truncated: false,
        }),
        ConversationItem::user("only-user"),
    ];
    assert_eq!(last_user_index(&items), Some(2));
    assert!(is_compactable(&items));
    let prepared = prepare_compact_history(items.clone());
    assert!(notices(&prepared)
        .iter()
        .any(|notice| notice.message == "before-user"));
    let tail = vec![
        ConversationItem::system("sys"),
        ConversationItem::user("only-user"),
        ConversationItem::SubagentNotice(SubagentNoticeItem {
            notice_seq: 2,
            agent_id: "agent".into(),
            status: SubagentNoticeStatus::Completed,
            submission_id: "after".into(),
            message: "after-user".into(),
            result_truncated: false,
        }),
    ];
    assert!(!is_compactable(&tail));
    let assembled = assemble_compacted_history(&tail, "summary").unwrap();
    let found = notices(&assembled);
    let kept: Vec<_> = found
        .iter()
        .filter(|notice| notice.message == "after-user")
        .collect();
    assert_eq!(kept.len(), 1);
    assert!(matches!(
        assembled
            .iter()
            .find(|item| matches!(item, ConversationItem::SubagentNotice(_))),
        Some(ConversationItem::SubagentNotice(_))
    ));
}

#[tokio::test]
async fn background_task_notice_deduplicates_on_delivery_id_and_reconciles_on_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let session_path = dir.path().join("bg_notice.jsonl");
    let chat = ChatStateHandle::spawn(session_path.clone(), "sys".into())
        .await
        .unwrap();

    let d1 = bg_draft("delivery-1", "task-1", "Task 1 completed");
    let r1 = chat.append_background_task_notice(d1.clone()).await.unwrap();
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
