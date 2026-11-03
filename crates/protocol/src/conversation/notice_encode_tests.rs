use super::{
    chat_completions::{encode_chat_completions, encode_chat_completions_with_options},
    messages::{encode_messages, encode_messages_with_options},
    responses::{encode_responses, encode_responses_with_options},
    ConversationItem, ConversationRequest, ProviderRawItem, ProviderScope, ProviderStateError,
    ReasoningItem, SubagentNoticeItem, SubagentNoticeStatus, ToolCall,
};
use crate::ApiBackend;
use serde_json::Value;

fn scope(backend: ApiBackend) -> ProviderScope {
    ProviderScope::new(backend, "test", "notice-model")
}

fn request(backend: ApiBackend, items: Vec<ConversationItem>) -> ConversationRequest {
    ConversationRequest::new(scope(backend), items, Vec::new())
}

fn call(id: &str) -> ToolCall {
    ToolCall {
        id: id.into(),
        name: "lookup".into(),
        arguments: "{}".into(),
    }
}

fn notice(seq: u64, message: &str) -> ConversationItem {
    ConversationItem::SubagentNotice(SubagentNoticeItem {
        notice_seq: seq,
        agent_id: "agent-1".into(),
        status: SubagentNoticeStatus::Completed,
        submission_id: format!("sub-{seq}"),
        message: message.into(),
        result_truncated: false,
    })
}

fn assistant_calls(content: &str, ids: &[&str]) -> ConversationItem {
    ConversationItem::assistant(content, ids.iter().map(|id| call(id)).collect())
}

fn encode_all(
    backend: ApiBackend,
    items: &[ConversationItem],
) -> Vec<Result<Value, ProviderStateError>> {
    let req = request(backend, items.to_vec());
    vec![
        encode_messages(&req),
        encode_messages_with_options(&req, Some(32)),
        encode_chat_completions(&req),
        encode_chat_completions_with_options(&req, Some(32), false),
        encode_responses(&req),
        encode_responses_with_options(&req, Some(32)),
    ]
}

fn blob(value: &Value) -> String {
    serde_json::to_string(value).expect("encode json")
}

fn assert_wrapped_notice(body: &str, message: &str) {
    let open = body.find("<subagent_notification>").expect("open tag");
    let close = body.find("</subagent_notification>").expect("close tag");
    assert!(open < close, "{body}");
    let raw = &body[open + "<subagent_notification>".len()..close];
    let json = raw.replace("\\\"", "\"").replace("\\\\", "\\");
    let parsed: Value = serde_json::from_str(json.trim()).expect(&json);
    assert_eq!(parsed["message"], message);
    assert_eq!(parsed["status"], "completed");
    assert_eq!(parsed["agent_id"], "agent-1");
    assert!(parsed.get("notice_seq").is_some());
    assert!(!body.contains("SubagentNotice"));
}

#[test]
fn subagent_notice_encodes_with_tool_results() {
    let items = vec![
        ConversationItem::user("before"),
        assistant_calls("call-text", &["call-a", "call-b"]),
        notice(1, "notice-mid"),
        ConversationItem::tool_result("call-a", "result-a"),
        notice(2, "notice-between"),
        ConversationItem::tool_result("call-b", "result-b"),
        notice(3, "notice-after"),
        ConversationItem::assistant("after-text", Vec::new()),
    ];
    let original = items.clone();
    for backend in [
        ApiBackend::Messages,
        ApiBackend::ChatCompletions,
        ApiBackend::Responses,
    ] {
        for encoded in encode_all(backend, &items) {
            let body = blob(&encoded.expect("paired encode"));
            let call_a = body.find("call-a").expect(&body);
            let call_b = body.find("call-b").expect(&body);
            let result_a = body.find("result-a").expect(&body);
            let result_b = body.find("result-b").expect(&body);
            let mid = body.find("notice-mid").expect(&body);
            let between = body.find("notice-between").expect(&body);
            let after = body.find("notice-after").expect(&body);
            assert!(call_a < call_b && call_b < result_a, "{body}");
            assert!(result_a < result_b && result_b < mid, "{body}");
            assert!(mid < between && between < after, "{body}");
            assert_wrapped_notice(&body, "notice-mid");
            let call_text = body.find("call-text").expect(&body);
            let after_text = body.find("after-text").expect(&body);
            assert!(call_text < after_text, "{body}");
        }
    }
    assert_eq!(items, original);
}

#[test]
fn subagent_notice_encodes_reversed_results() {
    let items = vec![
        assistant_calls("calls", &["call-a", "call-b"]),
        ConversationItem::tool_result("call-b", "result-b"),
        notice(4, "notice-reversed"),
        ConversationItem::tool_result("call-a", "result-a"),
    ];
    for backend in [
        ApiBackend::Messages,
        ApiBackend::ChatCompletions,
        ApiBackend::Responses,
    ] {
        let _body = blob(
            &encode_messages(&request(backend, items.clone()))
                .or_else(|_| encode_chat_completions(&request(backend, items.clone())))
                .or_else(|_| encode_responses(&request(backend, items.clone())))
                .expect("encode"),
        );
        let encoded = encode_all(backend, &items);
        let body = blob(encoded[0].as_ref().expect("messages"));
        let _ = encoded;
        let result_b = body.find("result-b").expect(&body);
        let result_a = body.find("result-a").expect(&body);
        let notice_at = body.find("notice-reversed").expect(&body);
        assert!(result_b < result_a && result_a < notice_at, "{body}");
    }
}

#[test]
fn subagent_notice_encodes_missing_result() {
    let items = vec![
        assistant_calls("calls", &["call-a", "call-b"]),
        notice(5, "notice-missing"),
        ConversationItem::tool_result("call-a", "result-a"),
        ConversationItem::user("not-a-result"),
    ];
    for backend in [
        ApiBackend::Messages,
        ApiBackend::ChatCompletions,
        ApiBackend::Responses,
    ] {
        for encoded in encode_all(backend, &items) {
            let err = encoded.expect_err("unfinished group");
            assert!(
                err.to_string().to_ascii_lowercase().contains("unfinished"),
                "{err}"
            );
            assert!(matches!(
                err,
                ProviderStateError::UnfinishedToolGroup { .. }
            ));
        }
    }
}

#[test]
fn subagent_notice_encodes_user_boundary() {
    let items = vec![
        assistant_calls("calls", &["call-a"]),
        notice(6, "notice-boundary"),
        ConversationItem::user("real-user-boundary"),
        ConversationItem::tool_result("call-a", "result-a"),
    ];
    for backend in [
        ApiBackend::Messages,
        ApiBackend::ChatCompletions,
        ApiBackend::Responses,
    ] {
        let err = encode_all(backend, &items)
            .pop()
            .expect("encoder")
            .expect_err("user boundary");
        assert!(
            err.to_string().to_ascii_lowercase().contains("unfinished"),
            "{err}"
        );
    }
}

#[test]
fn subagent_notice_encodes_reasoning_prefix() {
    let messages_scope = scope(ApiBackend::Messages);
    let messages_items = vec![
        ConversationItem::Reasoning(ReasoningItem {
            scope: messages_scope.clone(),
            text: Some("think-prefix".into()),
            encrypted: None,
            id: None,
            raw: None,
            duration_ms: None,
        }),
        notice(7, "notice-prefix"),
        assistant_calls("call-text", &["call-a"]),
        ConversationItem::tool_result("call-a", "result-a"),
    ];
    let messages = encode_messages(&ConversationRequest::new(
        messages_scope,
        messages_items,
        Vec::new(),
    ))
    .expect("messages");
    let body = blob(&messages);
    let think = body.find("think-prefix").expect(&body);
    let call = body.find("call-text").expect(&body);
    let result = body.find("result-a").expect(&body);
    let note = body.find("notice-prefix").expect(&body);
    assert!(think < call && call < result && result < note, "{body}");

    let chat_scope = scope(ApiBackend::ChatCompletions);
    let raw = ProviderRawItem::new(r#"{"type":"reasoning","marker":"raw-prefix-marker"}"#.into())
        .expect("raw");
    let chat_items = vec![
        ConversationItem::Reasoning(ReasoningItem {
            scope: chat_scope.clone(),
            text: Some("think-prefix".into()),
            encrypted: None,
            id: None,
            raw: Some(raw.clone()),
            duration_ms: None,
        }),
        ConversationItem::BackendToolCall(super::BackendToolCallItem {
            scope: chat_scope.clone(),
            id: "backend-1".into(),
            name: "web_search".into(),
            raw,
            summary: None,
        }),
        notice(8, "notice-prefix"),
        assistant_calls("call-text", &["call-a"]),
        ConversationItem::tool_result("call-a", "result-a"),
    ];
    let chat = encode_chat_completions(&ConversationRequest::new(
        chat_scope,
        chat_items,
        Vec::new(),
    ))
    .expect("chat");
    // JSON object key order is not message order: reasoning and the tool call
    // belong to the same assistant message before the tool result and notice.
    let messages = chat["messages"].as_array().expect("chat messages");
    assert_eq!(messages.len(), 3, "{chat}");
    assert_eq!(messages[0]["role"], "assistant");
    assert_eq!(messages[0]["reasoning_content"], "think-prefix");
    assert_eq!(messages[0]["tool_calls"][0]["id"], "call-a");
    assert_eq!(messages[1]["role"], "tool");
    assert_eq!(messages[1]["tool_call_id"], "call-a");
    assert_eq!(messages[1]["content"], "result-a");
    assert_eq!(messages[2]["role"], "user");
    assert!(messages[2]["content"]
        .as_str()
        .unwrap_or("")
        .contains("notice-prefix"));

    let responses_scope = scope(ApiBackend::Responses);
    let raw = ProviderRawItem::new(r#"{"type":"reasoning","marker":"raw-prefix-marker"}"#.into())
        .expect("raw");
    let response_items = vec![
        ConversationItem::Reasoning(ReasoningItem {
            scope: responses_scope.clone(),
            text: Some("think-prefix".into()),
            encrypted: None,
            id: Some("rs_prefix".into()),
            raw: Some(raw),
            duration_ms: None,
        }),
        notice(9, "notice-prefix"),
        assistant_calls("call-text", &["call-a"]),
        ConversationItem::tool_result("call-a", "result-a"),
    ];
    let responses = encode_responses(&ConversationRequest::new(
        responses_scope,
        response_items,
        Vec::new(),
    ))
    .expect("responses");
    let body = blob(&responses);
    let raw_at = body.find("raw-prefix-marker").expect(&body);
    let call = body.find("call-a").expect(&body);
    let result = body.find("result-a").expect(&body);
    let note = body.find("notice-prefix").expect(&body);
    assert!(raw_at < call && call < result && result < note, "{body}");
    assert!(body[raw_at..call].contains("call-text") || call > raw_at);
}
