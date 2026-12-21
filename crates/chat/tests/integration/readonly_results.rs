use chat::{ChatStateHandle, CompactCommitBudget};
use protocol::{
    ApiBackend, ConversationItem, InvocationOutcome, ProviderScope, ToolCall, ToolResultItem,
};
use serde_json::json;

const LIST: &str = r#"{"file_path":"."}"#;
const GREP: &str = r#"{"pattern":"needle","path":".","head_limit":100}"#;

fn pair(id: &str, name: &str, args: &str, text: &str) -> [ConversationItem; 2] {
    let call = ToolCall {
        id: id.into(),
        name: name.into(),
        arguments: args.into(),
    };
    let result = ToolResultItem {
        tool_call_id: id.into(),
        content: text.into(),
        images: vec![],
        ok: Some(true),
        display: Some(json!({
            "type": if name == "grep" { "search" } else { "list" },
            "data": {"truncated": false},
            "executed_tool": {"version":1, "name":name, "origin":"builtin", "bridged":false}
        })),
        outcome: Some(InvocationOutcome::Succeeded),
        control: None,
    };
    [
        ConversationItem::assistant("", vec![call]),
        ConversationItem::ToolResult(result),
    ]
}

fn result<'a>(items: &'a [ConversationItem], id: &str) -> &'a str {
    items
        .iter()
        .find_map(|item| match item {
            ConversationItem::ToolResult(t) if t.tool_call_id == id => Some(t.content.as_str()),
            _ => None,
        })
        .unwrap()
}

async fn request(chat: &ChatStateHandle) -> chat::ChatRequest {
    chat.build_request(
        vec![],
        ProviderScope::new(ApiBackend::Responses, "test", "model"),
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn repeated_queries_shorten_only_the_request_and_keep_each_call_paired() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("history.jsonl");
    let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
        .await
        .unwrap();
    let text = "needle in a long listing\n".repeat(40);
    let reordered = r#"{ "head_limit":100, "path":".", "pattern":"needle" }"#;
    for (id, name, args) in [
        ("l1", "list_dir", LIST),
        ("g1", "grep", GREP),
        ("l2", "list_dir", LIST),
        ("g2", "grep", reordered),
        ("l3", "list_dir", LIST),
    ] {
        chat.push_items_batch(pair(id, name, args, &text).into())
            .await
            .unwrap();
    }
    let req = request(&chat).await;
    let wire = protocol::conversation::responses::encode_responses(&req.request).unwrap();
    let messages = protocol::conversation::messages::encode_messages(&req.request).unwrap();
    let completions = protocol::encode_chat_completions(&req.request).unwrap();
    let chat_outputs: Vec<_> = completions["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "tool")
        .collect();
    let message_outputs: Vec<_> = messages["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["content"].as_array())
        .flatten()
        .filter(|block| block["type"] == "tool_result")
        .collect();
    let outputs: Vec<_> = wire["input"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["type"] == "function_call_output")
        .collect();
    assert_eq!(outputs.len(), 5);
    assert_eq!(chat_outputs.len(), 5);
    assert_eq!(message_outputs.len(), 5);
    let history = chat.items().await.unwrap();
    for (i, id) in ["l1", "g1", "l2", "g2", "l3"].into_iter().enumerate() {
        let output = outputs[i];
        assert_eq!(output["call_id"], id);
        let sent = output["output"].as_str().unwrap();
        assert_eq!(chat_outputs[i]["tool_call_id"], id);
        assert_eq!(chat_outputs[i]["content"], sent);
        assert_eq!(message_outputs[i]["tool_use_id"], id);
        assert_eq!(message_outputs[i]["content"], sent);
        if id.ends_with('1') {
            assert_eq!(sent, text);
        } else {
            assert!(
                sent.contains("unchanged") && sent.len() < text.len(),
                "{id}"
            );
        }
        assert_eq!(result(&history, id), text);
    }
    chat.shutdown_history().await.unwrap();
    drop(chat);
    let loaded = ChatStateHandle::load(path, "sys".into()).await.unwrap();
    assert_eq!(result(&loaded.items().await.unwrap(), "l2"), text);
    assert_eq!(request(&loaded).await.request.items, req.request.items);
}

#[tokio::test]
async fn exclusion_and_compaction_promote_the_first_surviving_copy_to_full_text() {
    let dir = tempfile::tempdir().unwrap();
    let chat = ChatStateHandle::spawn(dir.path().join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    let text = "visible listing\n".repeat(50);
    for (index, id) in [(1, "one"), (2, "two"), (3, "three")] {
        chat.push_indexed_user_message("list".into(), index)
            .await
            .unwrap();
        chat.push_items_batch(pair(id, "list_dir", LIST, &text).into())
            .await
            .unwrap();
    }
    assert!(result(&request(&chat).await.request.items, "two").contains("unchanged"));
    chat.associate_prompt_id("first", 1).await.unwrap();
    chat.exclude_turn_from_model_context("first").await.unwrap();
    let req = request(&chat).await;
    assert_eq!(result(&req.request.items, "two"), text);
    assert!(result(&req.request.items, "three").contains("unchanged"));
    let (visible, _) = chat.model_context_usage_snapshot().await.unwrap();
    assert_eq!(&visible[..], &req.request.items[..]);
    assert_eq!(
        result(&chat.model_context_items().await.unwrap(), "three"),
        text
    );
    let snapshot = chat.snapshot_for_compact().await.unwrap();
    let excluded = chat.excluded_prompt_indexes().await.unwrap();
    assert_eq!(
        snapshot.candidate_model_context(&snapshot.items, &excluded),
        req.request.items
    );

    let mut candidate = vec![
        ConversationItem::system("sys"),
        ConversationItem::system_reminder("summary"),
        ConversationItem::indexed_user("list", 3),
    ];
    candidate.extend(pair("three", "list_dir", LIST, &text));
    let committed = chat
        .commit_compact(
            chat.snapshot_for_compact().await.unwrap(),
            candidate,
            CompactCommitBudget {
                context_window: u64::MAX,
                estimate: std::sync::Arc::new(chat::estimate_items_tokens),
            },
        )
        .await
        .unwrap();
    assert!(committed.applied);
    assert_eq!(result(&request(&chat).await.request.items, "three"), text);
}

#[tokio::test]
async fn compact_budget_and_reseed_follow_surviving_v4_observations() {
    let dir = tempfile::tempdir().unwrap();
    let chat = ChatStateHandle::spawn(dir.path().join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    chat.push_user_message("list".into()).await.unwrap();
    let text = "workspace entry\n".repeat(200);
    for id in ["first", "second", "third"] {
        let [assistant, output] = pair(id, "list_dir", LIST, &text);
        let committed = chat
            .commit_sample_with_batch(
                request(&chat).await.anchor,
                vec![assistant],
                protocol::TokenUsage::default(),
                "",
                None,
                Some(chat::ToolBatchRequest {
                    mode: chat::ToolBatchMode::Normal,
                    turn_id: "p1".into(),
                    executor_id: "exec".into(),
                    session_id: "sess".into(),
                }),
            )
            .await
            .unwrap();
        let batch = committed.tool_batch.unwrap();
        let ConversationItem::ToolResult(result) = output else {
            unreachable!()
        };
        chat.push_tool_result_with_binding(
            result,
            Some(chat::ToolResultBinding {
                version: chat::TOOL_RESULT_BINDING_VERSION,
                batch_id: batch.batch_id,
                assistant_offset: 0,
                raw_index: 0,
                display_id: batch.entries[0].display_id.clone().unwrap(),
                provider_call_id: id.into(),
                source: chat::ToolResultSource::Observed,
            }),
        )
        .await
        .unwrap();
    }
    let before = request(&chat).await;
    let total = chat::estimate_items_tokens(&before.request.items);
    chat.record_usage(Some(protocol::TokenUsage {
        total_tokens: Some(total),
        completeness: protocol::UsageCompleteness::Complete,
        ..Default::default()
    }))
    .await
    .unwrap();
    let snapshot = chat.snapshot_for_compact().await.unwrap();
    assert!(snapshot.is_v4);
    let mut candidate = snapshot.items.to_vec();
    candidate.drain(2..4);
    let visible = snapshot.candidate_model_context(&candidate, &Default::default());
    assert_eq!(result(&visible, "second"), text);
    assert!(result(&visible, "third").contains("unchanged"));
    let size = chat::estimate_items_tokens(&visible);
    assert!(size < chat::estimate_items_tokens(&candidate));
    let budget_snapshot = snapshot.clone();
    let committed = chat
        .commit_compact(
            snapshot,
            candidate,
            CompactCommitBudget {
                context_window: size,
                estimate: std::sync::Arc::new(move |merged| {
                    chat::estimate_items_tokens(
                        &budget_snapshot.candidate_model_context(merged, &Default::default()),
                    )
                }),
            },
        )
        .await
        .unwrap();
    assert!(committed.applied);
    assert_eq!(result(&committed.items, "third"), text);
    let after = request(&chat).await;
    assert_eq!(after.request.items, visible);
    assert_eq!(after.ledger.estimate_at_last_response, size);
    assert_eq!(after.ledger.authoritative_total, Some(size));
}

#[tokio::test]
async fn changed_results_scopes_and_ineligible_observations_stay_verbatim() {
    let dir = tempfile::tempdir().unwrap();
    let chat = ChatStateHandle::spawn(dir.path().join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    let a = "original\n".repeat(60);
    let b = "changed\n".repeat(60);
    let short = "a".to_string();
    for (id, name, args, text) in [
        ("a", "grep", GREP, &a),
        ("b", "grep", GREP, &b),
        ("back", "grep", GREP, &a),
        (
            "limit",
            "grep",
            r#"{"pattern":"needle","path":".","head_limit":101}"#,
            &a,
        ),
        (
            "path",
            "grep",
            r#"{"pattern":"needle","path":"src","head_limit":100}"#,
            &a,
        ),
        ("list", "list_dir", LIST, &a),
        ("limited", "list_dir", r#"{"file_path":".","limit":1}"#, &a),
        ("bash1", "bash", "{}", &a),
        ("bash2", "bash", "{}", &a),
        ("error", "grep", GREP, &a),
        ("cut", "grep", GREP, &a),
        ("mcp", "grep", GREP, &a),
        ("tiny1", "list_dir", LIST, &short),
        ("tiny2", "list_dir", LIST, &short),
    ] {
        let mut items = pair(id, name, args, text);
        let ConversationItem::ToolResult(t) = &mut items[1] else {
            unreachable!()
        };
        match id {
            "error" => {
                t.ok = Some(false);
                t.outcome = Some(InvocationOutcome::Failed);
            }
            "cut" => t.display.as_mut().unwrap()["data"]["truncated"] = json!(true),
            "mcp" => t.display.as_mut().unwrap()["executed_tool"]["origin"] = json!("mcp"),
            _ => {}
        }
        chat.push_items_batch(items.into()).await.unwrap();
    }
    let req = request(&chat).await;
    assert_eq!(
        req.request.items.as_slice(),
        &chat.items().await.unwrap()[..]
    );
}

#[tokio::test]
async fn request_estimate_discounts_only_repeated_rows_since_last_sample() {
    let dir = tempfile::tempdir().unwrap();
    let chat = ChatStateHandle::spawn(dir.path().join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    let text = "result\n".repeat(500);
    chat.push_items_batch(pair("first", "list_dir", LIST, &text).into())
        .await
        .unwrap();
    for id in ["second", "third"] {
        let [assistant, output] = pair(id, "list_dir", LIST, &text);
        chat.push_item(assistant).await.unwrap();
        chat.record_usage(Some(protocol::TokenUsage {
            total_tokens: Some(2000),
            completeness: protocol::UsageCompleteness::Complete,
            ..Default::default()
        }))
        .await
        .unwrap();
        chat.push_item(output).await.unwrap();
        let req = request(&chat).await;
        let shown = result(&req.request.items, id);
        assert!(shown.len() < 100);
        let expected = 2000 + shown.len().div_ceil(4) as u64;
        assert_eq!(req.ledger.effective_input_tokens(0), expected);
        let (context, ledger) = chat.model_context_usage_snapshot().await.unwrap();
        assert_eq!(&context[..], &req.request.items[..]);
        assert_eq!(ledger.effective_input_tokens(0), expected);
        assert_eq!(
            request(&chat).await.ledger.effective_input_tokens(0),
            expected
        );
    }
}

#[tokio::test]
async fn compaction_scales_the_provider_total_against_the_visible_request() {
    let dir = tempfile::tempdir().unwrap();
    let chat = ChatStateHandle::spawn(dir.path().join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    let text = "dir_path/longname\n".repeat(500);
    for index in 1..=4 {
        chat.push_indexed_user_message("list".into(), index)
            .await
            .unwrap();
        chat.push_items_batch(pair(&index.to_string(), "list_dir", LIST, &text).into())
            .await
            .unwrap();
    }
    let before = request(&chat).await;
    let input = chat::estimate_items_tokens(&before.request.items);
    let usage = |total| protocol::TokenUsage {
        total_tokens: Some(total),
        completeness: protocol::UsageCompleteness::Complete,
        ..Default::default()
    };
    chat.record_usage(Some(usage(input))).await.unwrap();
    assert_eq!(
        chat.usage_snapshot()
            .await
            .unwrap()
            .estimate_at_last_response,
        input
    );
    let response = ConversationItem::assistant("done", vec![]);
    chat.commit_sample(before.anchor, vec![response], usage(input + 1), "")
        .await
        .unwrap();
    let recorded = chat.usage_snapshot().await.unwrap();
    assert_eq!(recorded.estimate_at_last_response, input + 1);
    assert_eq!(recorded.authoritative_total, Some(input + 1));

    let mut candidate = vec![
        ConversationItem::system("sys"),
        ConversationItem::system_reminder("summary"),
        ConversationItem::indexed_user("list", 4),
    ];
    candidate.extend(pair("4", "list_dir", LIST, &text));
    let committed = chat
        .commit_compact(
            chat.snapshot_for_compact().await.unwrap(),
            candidate,
            CompactCommitBudget {
                context_window: u64::MAX,
                estimate: std::sync::Arc::new(chat::estimate_items_tokens),
            },
        )
        .await
        .unwrap();
    assert!(committed.applied);
    let after = request(&chat).await;
    assert_eq!(result(&after.request.items, "4"), text);
    let estimated = chat::estimate_items_tokens(&after.request.items);
    assert_eq!(after.ledger.estimate_at_last_response, estimated);
    assert_eq!(after.ledger.authoritative_total, Some(estimated));
    let (context, ledger) = chat.model_context_usage_snapshot().await.unwrap();
    assert_eq!(
        ledger.effective_input_tokens(chat::estimate_items_tokens(&context)),
        estimated
    );
}
