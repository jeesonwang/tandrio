use super::{
    agent_message_fragment,
    chat_completions::{encode_chat_completions, encode_chat_completions_with_options},
    messages::{self, encode_messages, encode_messages_with_options},
    responses::{self, encode_responses, encode_responses_with_options},
    turn_aborted_fragment, AgentMessageItem, AgentMessageKind, AgentTurnStatus,
    BackgroundTaskNoticeEntry, BackgroundTaskNoticeItem, BackgroundTaskNoticeStatus,
    ConversationItem, ConversationRequest, ProviderRawItem, ProviderScope, ProviderStateError,
    ReasoningItem, ToolCall, TurnAbortedItem,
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
    ConversationItem::AgentMessage(AgentMessageItem {
        notice_seq: seq,
        message_id: format!("msg-{seq}"),
        sender_session_id: "sess-agent-1".into(),
        sender_path: "/root/agent-1".into(),
        recipient_session_id: "sess-root".into(),
        recipient_path: "/root".into(),
        kind: AgentMessageKind::TurnResult,
        turn_id: Some(format!("turn-{seq}")),
        status: Some(AgentTurnStatus::Completed),
        body: message.into(),
        background_tasks: None,
        truncated: false,
    })
}

fn bg_notice(seq: u64, summary: &str) -> ConversationItem {
    ConversationItem::BackgroundTaskNotice(BackgroundTaskNoticeItem {
        notice_seq: seq,
        delivery_id: format!("deliv-{seq}"),
        entries: vec![BackgroundTaskNoticeEntry {
            task_id: format!("task-{seq}"),
            status: BackgroundTaskNoticeStatus::Completed,
            exit_code: Some(0),
            signal: None,
            duration_ms: Some(100),
            label: "echo prefix".into(),
            output_note: None,
            cleanup_unconfirmed: false,
        }],
        remaining_pending: 0,
        summary: summary.into(),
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
    assert!(body.contains("<agent_message "), "{body}");
    assert!(body.contains("</agent_message>"), "{body}");
    assert!(body.contains(message), "{body}");
    assert!(!body.contains("AgentMessage("), "{body}");
}

#[test]
fn bg_contract_wait_error_encodes_sanitized_status() {
    let mut item = bg_notice(1, "task ended");
    let ConversationItem::BackgroundTaskNotice(n) = &mut item else {
        unreachable!()
    };
    n.entries[0].status = serde_json::from_str(r#""wait_error""#).unwrap();
    n.entries[0].exit_code = None;
    for encoded in encode_all(
        ApiBackend::Responses,
        &[ConversationItem::user("check"), item],
    ) {
        assert!(blob(&encoded.unwrap()).contains("status: wait_error"));
    }
}

#[test]
fn agent_message_encodes_with_tool_results() {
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
fn agent_message_encodes_reversed_results() {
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
fn agent_message_encodes_missing_result() {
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
fn agent_message_encodes_user_boundary() {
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
fn background_task_notice_encodes_reasoning_prefix() {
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
        bg_notice(7, "notice-prefix"),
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
        bg_notice(8, "notice-prefix"),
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
        bg_notice(9, "notice-prefix"),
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

#[test]
fn background_task_notice_is_not_encoded_as_bare_user_and_preserves_batch_fields() {
    let item = ConversationItem::BackgroundTaskNotice(BackgroundTaskNoticeItem {
        notice_seq: 42,
        delivery_id: "deliv-1".into(),
        entries: vec![
            BackgroundTaskNoticeEntry {
                task_id: "task-alpha".into(),
                status: BackgroundTaskNoticeStatus::TimedOut,
                exit_code: None,
                signal: Some(9),
                duration_ms: Some(15_000),
                label: "sleep 30".into(),
                output_note: Some("use get_task_output to inspect logs".into()),
                cleanup_unconfirmed: false,
            },
            BackgroundTaskNoticeEntry {
                task_id: "task-beta".into(),
                status: BackgroundTaskNoticeStatus::StoppedByUser,
                exit_code: Some(130),
                signal: None,
                duration_ms: Some(1_200),
                label: "cargo build".into(),
                output_note: None,
                cleanup_unconfirmed: true,
            },
            BackgroundTaskNoticeEntry {
                task_id: "task-gamma".into(),
                status: BackgroundTaskNoticeStatus::StoppedByModel,
                exit_code: None,
                signal: Some(15),
                duration_ms: Some(450),
                label: "tail -f log".into(),
                output_note: None,
                cleanup_unconfirmed: false,
            },
        ],
        remaining_pending: 3,
        summary: "background task results".into(),
    });

    // Verify serde tag uses "background_task_notice", NOT "user"
    let serialized = serde_json::to_string(&item).expect("serialize");
    let json_val: Value = serde_json::from_str(&serialized).expect("parse json");
    assert_eq!(json_val["type"], "background_task_notice");
    assert_ne!(json_val["type"], "user");

    // Verify Messages, Responses, and Chat Completions encoders
    for backend in [
        ApiBackend::Messages,
        ApiBackend::ChatCompletions,
        ApiBackend::Responses,
    ] {
        for encoded in encode_all(backend, std::slice::from_ref(&item)) {
            let body = blob(&encoded.expect("encode"));

            // Must NOT leak internal Rust struct names
            assert!(!body.contains("BackgroundTaskNoticeItem"), "{body}");
            assert!(!body.contains("BackgroundTaskNoticeEntry"), "{body}");

            // All task IDs must be present
            assert!(body.contains("task-alpha"), "{body}");
            assert!(body.contains("task-beta"), "{body}");
            assert!(body.contains("task-gamma"), "{body}");

            // Distinct termination statuses
            assert!(
                body.contains("timed out") || body.contains("timed_out"),
                "{body}"
            );
            assert!(body.contains("stopped by user; do not restart"), "{body}");
            assert!(body.contains("stopped by model"), "{body}");

            // Output-note guidance referencing get_task_output
            assert!(body.contains("get_task_output"), "{body}");

            // Cleanup diagnostic for cleanup_unconfirmed: true
            assert!(body.contains("cleanup unconfirmed"), "{body}");

            // Overflow hint for remaining_pending: 3
            assert!(
                body.contains("remaining_pending: 3")
                    || body.contains("remaining pending: 3")
                    || body.contains("3 additional"),
                "{body}"
            );
        }
    }
}

#[test]
fn normalize_notices_delays_background_task_notice_across_tool_group() {
    let bg_notice = ConversationItem::BackgroundTaskNotice(BackgroundTaskNoticeItem {
        notice_seq: 10,
        delivery_id: "deliv-bg".into(),
        entries: vec![BackgroundTaskNoticeEntry {
            task_id: "task-delayed".into(),
            status: BackgroundTaskNoticeStatus::Completed,
            exit_code: Some(0),
            signal: None,
            duration_ms: Some(250),
            label: "ls -la".into(),
            output_note: None,
            cleanup_unconfirmed: false,
        }],
        remaining_pending: 0,
        summary: "task finished".into(),
    });

    let items = vec![
        ConversationItem::user("before"),
        assistant_calls("call-text", &["call-1", "call-2"]),
        bg_notice,
        ConversationItem::tool_result("call-1", "result-1"),
        ConversationItem::tool_result("call-2", "result-2"),
        ConversationItem::assistant("after-text", Vec::new()),
    ];

    for backend in [
        ApiBackend::Messages,
        ApiBackend::ChatCompletions,
        ApiBackend::Responses,
    ] {
        for encoded in encode_all(backend, &items) {
            let body = blob(&encoded.expect("paired encode"));
            let call_1 = body.find("call-1").expect(&body);
            let call_2 = body.find("call-2").expect(&body);
            let result_1 = body.find("result-1").expect(&body);
            let result_2 = body.find("result-2").expect(&body);
            let task = body.find("task-delayed").expect(&body);

            assert!(call_1 < call_2 && call_2 < result_1, "{body}");
            assert!(result_1 < result_2 && result_2 < task, "{body}");
        }
    }
}

#[test]
fn encode_all_three_adapters_handle_agent_message_turn_aborted_and_fork_boundary() {
    let msg = ConversationItem::AgentMessage(AgentMessageItem {
        notice_seq: 7,
        message_id: "msg-1".into(),
        sender_session_id: "sess-build".into(),
        sender_path: "/root/build".into(),
        recipient_session_id: "sess-root".into(),
        recipient_path: "/root".into(),
        kind: AgentMessageKind::TurnResult,
        turn_id: Some("turn-9".into()),
        status: Some(AgentTurnStatus::Completed),
        body: "line1\nline2".into(),
        background_tasks: None,
        truncated: false,
    });
    let items = vec![
        ConversationItem::system("child sys"),
        ConversationItem::user("<environment_context>cwd=/repo</environment_context>"),
        ConversationItem::system_reminder("FORK_BOUNDARY_MARKER"),
        ConversationItem::assistant(
            "",
            vec![ToolCall {
                id: "c1".into(),
                name: "read_file".into(),
                arguments: "{}".into(),
            }],
        ),
        msg.clone(),
        ConversationItem::tool_result("c1", "interrupted"),
        ConversationItem::TurnAborted(TurnAbortedItem {
            reason: "fork_boundary".into(),
        }),
    ];
    let msg_json = serde_json::to_value(&msg).unwrap();
    assert_eq!(msg_json["type"], "agent_message");
    let cc = encode_chat_completions(&ConversationRequest::new(
        ProviderScope::new(ApiBackend::ChatCompletions, "p", "m"),
        items.clone(),
        vec![],
    ))
    .unwrap();
    let msgs_cc = cc["messages"].as_array().unwrap();
    // Only message[0] is role=system; boundary stays in place after environment_context.
    assert_eq!(msgs_cc.iter().filter(|m| m["role"] == "system").count(), 1);
    let env_pos = msgs_cc
        .iter()
        .position(|m| {
            m["content"]
                .as_str()
                .is_some_and(|s| s.contains("<environment_context>"))
        })
        .unwrap();
    let bound_pos = msgs_cc
        .iter()
        .position(|m| {
            m["content"]
                .as_str()
                .is_some_and(|s| s.contains("FORK_BOUNDARY_MARKER"))
        })
        .unwrap();
    let tool_pos = msgs_cc.iter().position(|m| m["role"] == "tool").unwrap();
    let agent_pos = msgs_cc
        .iter()
        .position(|m| {
            m["content"]
                .as_str()
                .is_some_and(|s| s.contains("<agent_message"))
        })
        .unwrap();
    let aborted_pos = msgs_cc
        .iter()
        .position(|m| {
            m["content"]
                .as_str()
                .is_some_and(|s| s.contains("<turn_aborted"))
        })
        .unwrap();
    assert!(
        env_pos < bound_pos
            && bound_pos < tool_pos
            && tool_pos < agent_pos
            && agent_pos < aborted_pos
    );
    assert!(msgs_cc[agent_pos]["content"]
        .as_str()
        .unwrap()
        .contains("from=\"/root/build\""));
    let fragment = msgs_cc[agent_pos]["content"].as_str().unwrap();
    let (_, payload) = fragment.split_once(">\n").unwrap();
    let encoded = payload.strip_suffix("\n</agent_message>").unwrap();
    assert_eq!(
        serde_json::from_str::<String>(encoded).unwrap(),
        "line1\nline2"
    );

    let anth = messages::encode_messages(&ConversationRequest::new(
        ProviderScope::new(ApiBackend::Messages, "p", "m"),
        items.clone(),
        vec![],
    ))
    .unwrap();
    let system = anth["system"].as_array().unwrap();
    assert!(system
        .iter()
        .any(|b| b["type"] == "text" && b["text"] == "child sys"));
    assert!(!system.iter().any(|b| b["text"]
        .as_str()
        .is_some_and(|s| s.contains("FORK_BOUNDARY_MARKER"))));
    let anth_msgs = anth["messages"].as_array().unwrap();
    assert!(anth_msgs[0]["content"]
        .as_str()
        .unwrap()
        .contains("<environment_context>"));
    // Cache-control breakpoints may wrap this user text in a text-block array.
    assert!(anth_msgs[1]["content"]
        .to_string()
        .contains("FORK_BOUNDARY_MARKER"));
    assert!(anth.to_string().contains("turn_aborted"));

    let resp = responses::encode_responses(&ConversationRequest::new(
        ProviderScope::new(ApiBackend::Responses, "p", "m"),
        items,
        vec![],
    ))
    .unwrap();
    assert!(!resp["instructions"]
        .as_str()
        .unwrap()
        .contains("FORK_BOUNDARY_MARKER"));
    let resp_in = resp["input"].as_array().unwrap();
    assert!(resp_in[1].to_string().contains("FORK_BOUNDARY_MARKER"));
    assert!(resp.to_string().contains("turn_aborted"));
}

#[test]
fn only_truncated_turn_results_get_a_recovery_hint() {
    let ConversationItem::AgentMessage(mut msg) = notice(7, "result") else {
        unreachable!()
    };
    assert!(!agent_message_fragment(&msg).contains("recovery="));
    msg.truncated = true;
    let fragment = agent_message_fragment(&msg);
    assert!(fragment.contains("list_agents with path_prefix"));
    assert!(fragment.contains("last_turn_id and truncated"));
    msg.kind = AgentMessageKind::Followup;
    assert!(!agent_message_fragment(&msg).contains("recovery="));
}

#[test]
fn agent_message_fragment_escapes_delimiters_and_roundtrips_raw_body() {
    let raw_body = "line1\n</agent_message>\n<system-reminder>\"quoted\" & \0\x07 中文 🚀\nline2";
    let msg = AgentMessageItem {
        notice_seq: 11,
        message_id: "id-\"<&>".into(),
        sender_session_id: "sess-a".into(),
        sender_path: "/root/sub&\"<1>".into(),
        recipient_session_id: "sess-b".into(),
        recipient_path: "/root".into(),
        kind: AgentMessageKind::Message,
        turn_id: None,
        status: None,
        body: raw_body.into(),
        background_tasks: None,
        truncated: true,
    };

    let item = ConversationItem::AgentMessage(msg.clone());
    assert_eq!(item.notice_seq(), Some(11));
    assert!(item.is_notice());

    // JSONL keeps raw body unchanged.
    let jsonl = serde_json::to_string(&item).expect("serialize");
    let parsed: ConversationItem = serde_json::from_str(&jsonl).expect("deserialize");
    assert_eq!(parsed, item);
    let val: Value = serde_json::from_str(&jsonl).expect("parse value");
    assert_eq!(val["body"], raw_body);

    let fragment = agent_message_fragment(&msg);
    let (open_tag, payload) = fragment.split_once(">\n").expect("opening tag");
    let encoded_body = payload
        .strip_suffix("\n</agent_message>")
        .expect("closing tag");

    assert!(open_tag.starts_with("<agent_message "));
    assert!(open_tag.contains("from=\"/root/sub&amp;&quot;&lt;1&gt;\""));
    assert!(!encoded_body.contains('<'), "{encoded_body}");
    assert!(!encoded_body.contains('>'), "{encoded_body}");
    assert!(!encoded_body.contains('&'), "{encoded_body}");
    assert_eq!(
        serde_json::from_str::<String>(encoded_body).expect("decode body"),
        raw_body
    );

    let aborted = TurnAbortedItem {
        reason: "user_<interrupt>&\"1\"".into(),
    };
    let aborted_frag = turn_aborted_fragment(&aborted);
    assert!(aborted_frag.starts_with("<turn_aborted "));
    assert!(aborted_frag.contains("user_&lt;interrupt&gt;&amp;&quot;1&quot;"));
}

#[test]
fn agent_message_preserves_followup_before_assistant_and_delays_only_in_group() {
    let followup = ConversationItem::AgentMessage(AgentMessageItem {
        notice_seq: 1,
        message_id: "msg-followup".into(),
        sender_session_id: "sess-child".into(),
        sender_path: "/root/child".into(),
        recipient_session_id: "sess-root".into(),
        recipient_path: "/root".into(),
        kind: AgentMessageKind::Followup,
        turn_id: Some("t-1".into()),
        status: Some(AgentTurnStatus::Completed),
        body: "followup-marker".into(),
        background_tasks: None,
        truncated: false,
    });
    let mid_group = ConversationItem::AgentMessage(AgentMessageItem {
        notice_seq: 2,
        message_id: "msg-mid".into(),
        sender_session_id: "sess-child".into(),
        sender_path: "/root/child".into(),
        recipient_session_id: "sess-root".into(),
        recipient_path: "/root".into(),
        kind: AgentMessageKind::Message,
        turn_id: None,
        status: None,
        body: "mid-group-marker".into(),
        background_tasks: None,
        truncated: false,
    });

    let items = vec![
        followup,
        assistant_calls("call-1-text", &["call-1"]),
        mid_group,
        ConversationItem::tool_result("call-1", "result-1-marker"),
        assistant_calls("call-2-text", &["call-2"]),
        ConversationItem::tool_result("call-2", "result-2-marker"),
        ConversationItem::TurnAborted(TurnAbortedItem {
            reason: "repaired_boundary".into(),
        }),
    ];

    for backend in [
        ApiBackend::Messages,
        ApiBackend::ChatCompletions,
        ApiBackend::Responses,
    ] {
        for encoded in encode_all(backend, &items) {
            let body = blob(&encoded.expect("encode"));
            let p_followup = body.find("followup-marker").expect(&body);
            let p_call1 = body.find("call-1").expect(&body);
            let p_res1 = body.find("result-1-marker").expect(&body);
            let p_mid = body.find("mid-group-marker").expect(&body);
            let p_call2 = body.find("call-2").expect(&body);
            let p_res2 = body.find("result-2-marker").expect(&body);
            let p_abort = body.find("repaired_boundary").expect(&body);

            assert!(
                p_followup < p_call1
                    && p_call1 < p_res1
                    && p_res1 < p_mid
                    && p_mid < p_call2
                    && p_call2 < p_res2
                    && p_res2 < p_abort,
                "unexpected order for {backend:?}: {body}"
            );
        }
    }
}

#[test]
fn agent_message_preserves_reasoning_and_background_notice_pairing_and_aborted_boundary() {
    let mid_agent = ConversationItem::AgentMessage(AgentMessageItem {
        notice_seq: 10,
        message_id: "msg-in-group".into(),
        sender_session_id: "sess-child".into(),
        sender_path: "/root/child".into(),
        recipient_session_id: "sess-root".into(),
        recipient_path: "/root".into(),
        kind: AgentMessageKind::TurnResult,
        turn_id: Some("t-10".into()),
        status: Some(AgentTurnStatus::Completed),
        body: "in-group-agent-marker".into(),
        background_tasks: None,
        truncated: false,
    });
    let scope_msg = scope(ApiBackend::Messages);
    let items = vec![
        ConversationItem::Reasoning(ReasoningItem {
            scope: scope_msg.clone(),
            text: Some("think-marker".into()),
            encrypted: None,
            id: None,
            raw: None,
            duration_ms: None,
        }),
        bg_notice(9, "legacy-prefix-marker"),
        assistant_calls("call-text", &["call-a"]),
        mid_agent.clone(),
        ConversationItem::tool_result("call-a", "result-a-marker"),
    ];
    let encoded =
        encode_messages(&ConversationRequest::new(scope_msg, items, Vec::new())).expect("messages");
    let body = blob(&encoded);
    let p_think = body.find("think-marker").expect(&body);
    let p_call = body.find("call-text").expect(&body);
    let p_res = body.find("result-a-marker").expect(&body);
    let p_legacy = body.find("legacy-prefix-marker").expect(&body);
    let p_agent = body.find("in-group-agent-marker").expect(&body);
    assert!(
        p_think < p_call && p_call < p_res && p_res < p_legacy && p_legacy < p_agent,
        "{body}"
    );

    // TurnAborted before missing tool result still triggers UnfinishedToolGroup.
    let unfinished = vec![
        assistant_calls("calls", &["call-a"]),
        mid_agent,
        ConversationItem::TurnAborted(TurnAbortedItem {
            reason: "aborted".into(),
        }),
    ];
    for backend in [
        ApiBackend::Messages,
        ApiBackend::ChatCompletions,
        ApiBackend::Responses,
    ] {
        for encoded in encode_all(backend, &unfinished) {
            let err = encoded.expect_err("unfinished tool group at turn_aborted");
            assert!(matches!(
                err,
                ProviderStateError::UnfinishedToolGroup { .. }
            ));
        }
    }

    // Wake-style BackgroundTaskNotice before Assistant(tool_calls) must remain before the tool group.
    let wake_items = vec![
        ConversationItem::assistant("started", Vec::new()),
        bg_notice(10, "bg-wake-done"),
        assistant_calls("call-after-wake", &["call-wake"]),
        ConversationItem::tool_result("call-wake", "bg-wake-result"),
    ];
    for backend in [
        ApiBackend::Messages,
        ApiBackend::ChatCompletions,
        ApiBackend::Responses,
    ] {
        let bodies = encode_all(backend, &wake_items)
            .into_iter()
            .map(|res| blob(&res.expect("wake encode")))
            .collect::<Vec<_>>();
        for body in bodies {
            let p_started = body.find("started").expect(&body);
            let p_wake = body.find("bg-wake-done").expect(&body);
            let p_call = body.find("call-after-wake").expect(&body);
            let p_res = body.find("bg-wake-result").expect(&body);
            assert!(
                p_started < p_wake && p_wake < p_call && p_call < p_res,
                "{body}"
            );
        }
    }

    // [Reasoning, AgentMessage, Assistant(tool_calls), ToolResult] delays AgentMessage without splitting reasoning from tool_calls.
    for backend in [
        ApiBackend::Messages,
        ApiBackend::ChatCompletions,
        ApiBackend::Responses,
    ] {
        let reasoning_agent_items = vec![
            ConversationItem::Reasoning(ReasoningItem {
                scope: scope(backend),
                text: Some("think-with-agent-prefix".into()),
                encrypted: None,
                id: Some("rs_prefix_1".into()),
                raw: None,
                duration_ms: None,
            }),
            ConversationItem::AgentMessage(AgentMessageItem {
                notice_seq: 11,
                message_id: "msg-prefix-11".into(),
                sender_session_id: "sess-child".into(),
                sender_path: "/root/child".into(),
                recipient_session_id: "sess-root".into(),
                recipient_path: "/root".into(),
                kind: AgentMessageKind::Message,
                turn_id: None,
                status: None,
                body: "agent-prefix-marker".into(),
                background_tasks: None,
                truncated: false,
            }),
            assistant_calls("call-prefix", &["call-p1"]),
            ConversationItem::tool_result("call-p1", "result-p1-marker"),
        ];
        let normalized = super::notice::normalize_notices(&reasoning_agent_items).unwrap();
        assert!(matches!(normalized[0], ConversationItem::Reasoning(_)));
        assert!(matches!(normalized[1], ConversationItem::Assistant(_)));
        assert!(matches!(normalized[2], ConversationItem::ToolResult(_)));
        assert!(matches!(normalized[3], ConversationItem::AgentMessage(_)));

        let messages_only = blob(
            &encode_messages(&request(backend, reasoning_agent_items.clone()))
                .expect("encode_messages with reasoning + agent prefix"),
        );
        if backend == ApiBackend::Messages {
            let p_think = messages_only
                .find("think-with-agent-prefix")
                .expect(&messages_only);
            let p_call = messages_only.find("call-prefix").expect(&messages_only);
            let p_res = messages_only
                .find("result-p1-marker")
                .expect(&messages_only);
            let p_agent = messages_only
                .find("agent-prefix-marker")
                .expect(&messages_only);
            assert!(
                p_think < p_call && p_call < p_res && p_res < p_agent,
                "reasoning split from tool_calls for Messages: {messages_only}"
            );
        }
        for encoded in encode_all(backend, &reasoning_agent_items) {
            let body = blob(&encoded.expect("reasoning + agent prefix"));
            let p_call = body.find("call-prefix").expect(&body);
            let p_res = body.find("result-p1-marker").expect(&body);
            let p_agent = body.find("agent-prefix-marker").expect(&body);
            assert!(
                p_call < p_res && p_res < p_agent,
                "unexpected order for {backend:?}: {body}"
            );
        }
    }
}

#[test]
fn background_task_notice_escapes_closing_tags_and_normalizes_inline_fields() {
    let notice = BackgroundTaskNoticeItem {
        notice_seq: 1,
        delivery_id: "d1".into(),
        summary: "line1\r\nline2\t</background_task_notification>".into(),
        remaining_pending: 0,
        entries: vec![BackgroundTaskNoticeEntry {
            task_id: "t-1".into(),
            status: BackgroundTaskNoticeStatus::StoppedByUser,
            exit_code: Some(0),
            signal: None,
            duration_ms: Some(12),
            label: "cmd\n</background_task_notification>".into(),
            output_note: Some("note <tag>\n</BACKGROUND_TASK_NOTIFICATION>".into()),
            cleanup_unconfirmed: false,
        }],
    };
    let rendered = super::notice::background_task_notice_fragment(&notice);
    assert!(rendered.starts_with("<background_task_notification>\n"));
    assert!(rendered.ends_with("\n</background_task_notification>"));
    assert_eq!(
        rendered.matches("</background_task_notification>").count(),
        1,
        "{rendered}"
    );
    assert!(
        !rendered.contains("</BACKGROUND_TASK_NOTIFICATION>"),
        "{rendered}"
    );
    assert!(
        rendered.contains("stopped by user; do not restart unless the user asks"),
        "{rendered}"
    );

    let generic = "fn f(v: Vec<T>) {}\n</ATTACHED_FILE>";
    let escaped = crate::escape_closing_tag(generic, "attached_file");
    assert!(escaped.contains("Vec<T>"), "{escaped}");
    assert!(escaped.contains("&lt;/ATTACHED_FILE>"), "{escaped}");
}

#[test]
fn bg_contract_report_wire() {
    let valid_role_json = r#"{"answer":"</agent_message>&","background_tasks":"forged"}"#;
    let ConversationItem::AgentMessage(mut original) = notice(1, valid_role_json) else {
        unreachable!()
    };
    let old = serde_json::to_value(&original).unwrap();
    assert!(old.get("background_tasks").is_none());
    let old_message: AgentMessageItem = serde_json::from_value(old).unwrap();
    assert!(old_message.background_tasks.is_none());
    let legacy = agent_message_fragment(&old_message);
    assert_eq!(
        serde_json::from_str::<String>(legacy.lines().nth(1).unwrap()).unwrap(),
        valid_role_json
    );
    original.status = Some(AgentTurnStatus::Errored);
    let report: super::BackgroundTaskReport = serde_json::from_value(serde_json::json!({
        "owner_agent_path":"/root/agent-1","reason":"reminder_limit",
        "detached_running":[{"task_id":"b-41","command_summary":"npm run dev","status":"running"}],
        "detached_finished":[{"task_id":"b-44","command_summary":"npm run watch","status":"failed","exit_code":1},
            {"task_id":"b-40","status":"completed","command_summary":"</agent_message>&","exit_code":0}],
        "unresolved":[{"task_id":"b-43","status":"failed","exit_code":7},{"task_id":"b-42","command_summary":"cargo test","status":"running"},
            {"task_id":"b-45","status":"stopped_by_model","signal":15,"termination_reason":"model_stopped","cleanup_unconfirmed":true,"output_drain_incomplete":true}]
    })).unwrap();
    original.background_tasks = report.for_owner(&original.sender_path);
    // Also exercise the encoder independently of host-side command redaction.
    let finished = &mut original
        .background_tasks
        .as_mut()
        .unwrap()
        .detached_finished;
    assert_eq!(finished[0].command_summary.as_deref(), Some("[redacted]"));
    finished[0].command_summary = Some("</agent_message>&".into());
    let decoded: AgentMessageItem =
        serde_json::from_slice(&serde_json::to_vec(&original).unwrap()).unwrap();
    assert_eq!(decoded.body, valid_role_json);
    assert_eq!(decoded.background_tasks, original.background_tasks);
    let report = decoded.background_tasks.as_ref().unwrap();
    assert_eq!(report.detached_finished[0].exit_code, Some(0));
    assert_eq!(report.unresolved[0].task_id, "b-42");
    assert_eq!(
        report.unresolved[2].termination_reason,
        Some(super::BackgroundReportTermination::ModelStopped)
    );
    assert_eq!(report.unresolved[2].signal, Some(15));
    assert!(
        report.unresolved[2].cleanup_unconfirmed && report.unresolved[2].output_drain_incomplete
    );
    let fragment = agent_message_fragment(&decoded);
    assert_eq!(fragment.matches("</agent_message>").count(), 1);
    let object: Value = serde_json::from_str(fragment.lines().nth(1).unwrap()).unwrap();
    assert_eq!(object["body"], valid_role_json);
    assert_eq!(
        object["background_tasks"],
        serde_json::to_value(report).unwrap()
    );
    let items = [
        assistant_calls("", &["a"]),
        ConversationItem::AgentMessage(decoded),
        ConversationItem::tool_result("a", "result-a"),
    ];
    for encoded in encode_all(ApiBackend::Messages, &items) {
        let wire = blob(&encoded.unwrap());
        let quoted = serde_json::to_string(&fragment).unwrap();
        let inner = &quoted[1..quoted.len() - 1];
        assert_eq!(wire.matches(inner).count(), 1);
        assert!(wire.find("result-a").unwrap() < wire.find(inner).unwrap());
    }
    for kind in [AgentMessageKind::Message, AgentMessageKind::Followup] {
        original.kind = kind;
        assert!(!agent_message_fragment(&original).contains("b-41"));
    }
}

#[test]
fn bg_contract_report_wire_summary() {
    let secret = "sensitive-value";
    for command in [
        format!("TOKEN={secret} npm run dev --password {secret}"),
        format!("cargo test --token={secret}"),
        format!("env KEY={secret} bash -c 'echo {secret}'"),
        format!("{}\n{secret}", "密".repeat(100)),
        format!("https://{secret}@host"),
    ] {
        let summary = super::background_command_summary(&command);
        assert!(summary.len() <= 128 && !summary.contains(secret));
        assert!(!summary.is_empty() && !summary.chars().any(char::is_control));
    }
    assert_eq!(
        super::background_command_summary("npm run watch"),
        "npm run watch"
    );
    assert_eq!(
        super::background_command_summary("cargo test --password secret"),
        "cargo test"
    );
}

#[test]
fn bg_contract_report_wire_empty_and_reasons() {
    assert!(super::BackgroundTaskReport::default()
        .for_owner("/root")
        .is_none());
    for reason in [
        "reminder_limit",
        "max_turns",
        "stationarity",
        "context_limit",
        "delivery_error",
        "missing_report",
    ] {
        let wire = serde_json::json!({"owner_agent_path":"/root", "reason":reason});
        let report: super::BackgroundTaskReport = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(
            serde_json::to_value(report.for_owner("/root")).unwrap(),
            wire
        );
    }
}

#[test]
fn turn_aborted_cancelled_renders_guidance_and_keeps_fork_boundary_self_closing() {
    let fork = super::notice::turn_aborted_fragment(&TurnAbortedItem {
        reason: "fork_boundary".into(),
    });
    assert_eq!(fork, "<turn_aborted reason=\"fork_boundary\" />");

    let cancelled = TurnAbortedItem {
        reason: "cancelled".into(),
    };
    let frag = super::notice::turn_aborted_fragment(&cancelled);
    assert!(frag.starts_with("<turn_aborted reason=\"cancelled\">\n"));
    assert!(frag.ends_with("\n</turn_aborted>"));
    assert!(!frag.contains("The user interrupted"));
    assert!(frag.contains("previous turn was interrupted"));
    assert!(frag.contains("cut off mid-stream"));

    let items = vec![
        ConversationItem::system("sys"),
        ConversationItem::user("write a long plan"),
        ConversationItem::Assistant(super::AssistantItem {
            content: "Step 1: half-written".into(),
            tool_calls: vec![],
            created_at: None,
            display: None,
            phase: Some(super::AssistantPhase::PartialAnswer),
            responses_tool_ids_paired: None,
        }),
        ConversationItem::TurnAborted(cancelled),
        ConversationItem::user("switch approach"),
    ];

    let cc = encode_chat_completions(&ConversationRequest::new(
        ProviderScope::new(ApiBackend::ChatCompletions, "p", "m"),
        items.clone(),
        vec![],
    ))
    .unwrap();
    let cc_msgs = cc["messages"].as_array().unwrap();
    let partial_pos = cc_msgs
        .iter()
        .position(|m| m["role"] == "assistant" && m["content"] == "Step 1: half-written")
        .unwrap();
    let aborted_pos = cc_msgs
        .iter()
        .position(|m| {
            m["role"] == "user"
                && m["content"]
                    .as_str()
                    .is_some_and(|s| s.contains("<turn_aborted reason=\"cancelled\">"))
        })
        .unwrap();
    let next_pos = cc_msgs
        .iter()
        .position(|m| m["role"] == "user" && m["content"] == "switch approach")
        .unwrap();
    assert!(partial_pos < aborted_pos && aborted_pos < next_pos);

    let anth = messages::encode_messages(&ConversationRequest::new(
        ProviderScope::new(ApiBackend::Messages, "p", "m"),
        items.clone(),
        vec![],
    ))
    .unwrap();
    let anth_msgs = anth["messages"].as_array().unwrap();
    let anth_partial = anth_msgs
        .iter()
        .position(|m| m["role"] == "assistant" && m.to_string().contains("Step 1: half-written"))
        .unwrap();
    let anth_aborted = anth_msgs
        .iter()
        .position(|m| {
            m["role"] == "user"
                && m["content"]
                    .to_string()
                    .contains("<turn_aborted reason=\\\"cancelled\\\">")
        })
        .unwrap();
    let anth_next = anth_msgs
        .iter()
        .position(|m| m["role"] == "user" && m["content"].to_string().contains("switch approach"))
        .unwrap();
    assert!(anth_partial < anth_aborted && anth_aborted < anth_next);

    let resp = responses::encode_responses(&ConversationRequest::new(
        ProviderScope::new(ApiBackend::Responses, "p", "m"),
        items,
        vec![],
    ))
    .unwrap();
    let resp_in = resp["input"].as_array().unwrap();
    let resp_partial = resp_in
        .iter()
        .position(|m| m["role"] == "assistant" && m.to_string().contains("Step 1: half-written"))
        .unwrap();
    let resp_aborted = resp_in
        .iter()
        .position(|m| {
            m["role"] == "user"
                && m.to_string()
                    .contains("<turn_aborted reason=\\\"cancelled\\\">")
        })
        .unwrap();
    let resp_next = resp_in
        .iter()
        .position(|m| m["role"] == "user" && m.to_string().contains("switch approach"))
        .unwrap();
    assert!(resp_partial < resp_aborted && resp_aborted < resp_next);
    assert!(resp_in[resp_partial].get("phase").is_none());
}
