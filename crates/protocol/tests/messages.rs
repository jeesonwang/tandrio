use protocol::conversation::messages::{encode_messages, encode_messages_with_options};
use protocol::*;

fn scope(backend: ApiBackend, provider_id: &str, model: &str) -> ProviderScope {
    ProviderScope::new(backend, provider_id, model)
}

fn raw(json: &str) -> ProviderRawItem {
    ProviderRawItem::new(json.to_owned()).unwrap()
}

fn make_req(
    model: &str,
    items: Vec<ConversationItem>,
    tools: Vec<ToolSpec>,
) -> ConversationRequest {
    ConversationRequest::new(scope(ApiBackend::Messages, "test", model), items, tools)
}

fn base_items(args: &str) -> Vec<ConversationItem> {
    vec![
        ConversationItem::system("you are nanobuild"),
        ConversationItem::user("read a.rs"),
        ConversationItem::assistant(
            "",
            vec![ToolCall {
                id: "c1".into(),
                name: "read_file".into(),
                arguments: args.into(),
            }],
        ),
        ConversationItem::tool_result("c1", "fn main() {}"),
    ]
}

#[test]
fn encode_matches_fixture() {
    let req = make_req(
        "grok-4",
        base_items(r#"{"target_file":"a.rs"}"#),
        vec![ToolSpec {
            name: "read_file".into(),
            description: "Read a file".into(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": { "target_file": { "type": "string" } }
            }),
        }],
    );
    let expected: serde_json::Value = serde_json::from_str(include_str!(
        "fixtures/messages/request_text_and_tools.json"
    ))
    .unwrap();
    assert_eq!(encode_messages(&req).unwrap(), expected);
}

#[test]
fn consecutive_tool_results_become_one_user_message() {
    let req = make_req(
        "grok-4",
        vec![
            ConversationItem::assistant(
                "",
                vec![
                    ToolCall {
                        id: "c1".into(),
                        name: "read_file".into(),
                        arguments: "{}".into(),
                    },
                    ToolCall {
                        id: "c2".into(),
                        name: "list_dir".into(),
                        arguments: "{}".into(),
                    },
                ],
            ),
            ConversationItem::tool_result("c1", "a"),
            ConversationItem::tool_result("c2", "b"),
        ],
        vec![],
    );
    let encoded = encode_messages(&req).unwrap();
    let msgs = encoded["messages"].as_array().unwrap();
    assert_eq!(msgs.len(), 2);
    assert_eq!(msgs[1]["role"], "user");
    assert_eq!(msgs[1]["content"].as_array().unwrap().len(), 2);
    assert_eq!(msgs[1]["content"][0]["type"], "tool_result");
    assert_eq!(msgs[1]["content"][1]["tool_use_id"], "c2");
}

#[test]
fn illegal_arguments_become_empty_object_and_no_thinking() {
    let req = make_req("m", base_items("not-json"), vec![]);
    let got = encode_messages(&req).unwrap();
    assert_eq!(
        got["messages"][1]["content"][0]["input"],
        serde_json::json!({})
    );
    assert!(got.get("thinking").is_none());

    for non_object in ["null", "[]", "\"text\"", "42"] {
        let req = make_req("m", base_items(non_object), vec![]);
        assert_eq!(
            encode_messages(&req).unwrap()["messages"][1]["content"][0]["input"],
            serde_json::json!({}),
            "tool_use.input must be an object: {non_object}",
        );
    }
}

#[test]
fn system_reminder_encodes_as_wrapped_user() {
    let req = make_req(
        "grok-4",
        vec![
            ConversationItem::system("sys"),
            ConversationItem::system_reminder("stop looping"),
        ],
        vec![],
    );
    let got = encode_messages(&req).unwrap();
    assert_eq!(got["messages"][0]["role"], "user");
    let content = &got["messages"][0]["content"];
    let text = content
        .as_str()
        .map(str::to_string)
        .unwrap_or_else(|| content[0]["text"].as_str().unwrap().to_string());
    assert!(text.contains("<system-reminder>"));
    assert!(text.contains("stop looping"));
}

#[test]
fn prompt_cache_key_is_never_forwarded() {
    let got = encode_messages(
        &make_req("grok-4", base_items("{}"), vec![]).with_prompt_cache_key("session-abc"),
    )
    .unwrap();
    assert!(got.get("prompt_cache_key").is_none());
}

#[test]
fn cache_control_marks_system_last_tool_and_conversation() {
    let req = make_req(
        "grok-4",
        base_items(r#"{"target_file":"a.rs"}"#),
        vec![
            ToolSpec {
                name: "read_file".into(),
                description: "Read a file".into(),
                parameters: serde_json::json!({"type": "object"}),
            },
            ToolSpec {
                name: "grep".into(),
                description: "Search".into(),
                parameters: serde_json::json!({"type": "object"}),
            },
        ],
    );
    let got = encode_messages(&req).unwrap();
    let system = got["system"]
        .as_array()
        .expect("system becomes cached blocks");
    assert_eq!(system[0]["type"], "text");
    assert_eq!(system[0]["cache_control"]["type"], "ephemeral");
    let tools = got["tools"].as_array().unwrap();
    assert!(tools[0].get("cache_control").is_none());
    assert_eq!(tools[1]["cache_control"]["type"], "ephemeral");
    let encoded = got.to_string();
    let markers = encoded.matches(r#""cache_control""#).count();
    assert!(
        markers >= 3,
        "expected system + last tool + conversation breakpoints, got {markers}: {encoded}"
    );
    assert!(
        markers <= 4,
        "Anthropic rejects more than 4 breakpoints, got {markers}: {encoded}"
    );
    assert!(got.get("prompt_cache_key").is_none());
}

#[test]
fn runtime_options_bound_output() {
    let req = make_req("m", vec![ConversationItem::user("hi")], vec![]);
    assert_eq!(
        encode_messages_with_options(&req, Some(4096)).unwrap()["max_tokens"],
        4096
    );
}

#[test]
fn reasoning_signature_replays_as_thinking_block() {
    let req = ConversationRequest {
        items: vec![
            ConversationItem::system("sys"),
            ConversationItem::user("hi"),
            ConversationItem::Reasoning(ReasoningItem {
                scope: scope(ApiBackend::Messages, "anthropic", "claude-test"),
                text: Some("thinking".into()),
                encrypted: Some("sig-1".into()),
                id: None,
                raw: None,
            }),
            ConversationItem::assistant("answer", vec![]),
        ],
        tools: vec![],
        model: "claude-test".into(),
        provider_scope: scope(ApiBackend::Messages, "anthropic", "claude-test"),
        prompt_cache_key: None,
        tool_choice: ToolChoice::Auto,
    };
    let body = encode_messages(&req).unwrap();
    let messages = body["messages"].as_array().unwrap();
    let assistant = messages.iter().find(|m| m["role"] == "assistant").unwrap();
    let content = assistant["content"].as_array().unwrap();
    assert_eq!(content[0]["type"], "thinking");
    assert_eq!(content[0]["thinking"], "thinking");
    assert_eq!(content[0]["signature"], "sig-1");
    assert_eq!(content[1]["type"], "text");
    assert_eq!(content[1]["text"], "answer");
}

#[test]
fn foreign_backend_reasoning_is_skipped_not_leaked() {
    let req = ConversationRequest {
        items: vec![
            ConversationItem::user("hi"),
            ConversationItem::Reasoning(ReasoningItem {
                scope: scope(ApiBackend::Responses, "openai", "gpt-test"),
                text: Some("t".into()),
                encrypted: Some("e".into()),
                id: None,
                raw: Some(raw(r#"{"type":"reasoning","encrypted_content":"e"}"#)),
            }),
            ConversationItem::assistant("a", vec![]),
        ],
        tools: vec![],
        model: "claude-test".into(),
        provider_scope: scope(ApiBackend::Messages, "anthropic", "claude-test"),
        prompt_cache_key: None,
        tool_choice: ToolChoice::Auto,
    };
    let body = encode_messages(&req).unwrap();
    let rendered = body["messages"].to_string();
    assert!(!rendered.contains("signature"));
    assert!(!rendered.contains(r#""thinking""#));
}

#[test]
fn foreign_backend_tool_summary_is_skipped_not_leaked() {
    let sentinel = "BACKEND-TOOL-SECRET-SUMMARY";
    let req = ConversationRequest {
        items: vec![
            ConversationItem::user("hi"),
            ConversationItem::BackendToolCall(BackendToolCallItem {
                scope: scope(ApiBackend::Responses, "openai", "gpt-test"),
                id: "ws_1".into(),
                name: "web_search_call".into(),
                raw: raw(r#"{"type":"web_search_call","status":"completed"}"#),
                summary: Some(sentinel.into()),
            }),
            ConversationItem::assistant("a", vec![]),
        ],
        tools: vec![],
        model: "claude-test".into(),
        provider_scope: scope(ApiBackend::Messages, "anthropic", "claude-test"),
        prompt_cache_key: None,
        tool_choice: ToolChoice::Auto,
    };
    let body = encode_messages(&req).unwrap();
    let rendered = body["messages"].to_string();
    assert!(!rendered.contains(sentinel));
    assert!(!rendered.contains("web_search_call"));
}

#[test]
fn text_only_reasoning_is_skipped() {
    let req = ConversationRequest {
        items: vec![
            ConversationItem::user("hi"),
            ConversationItem::Reasoning(ReasoningItem {
                scope: scope(ApiBackend::Messages, "anthropic", "claude-test"),
                text: Some("should-not-leak".into()),
                encrypted: None,
                id: None,
                raw: None,
            }),
            ConversationItem::assistant("answer", vec![]),
        ],
        tools: vec![],
        model: "claude-test".into(),
        provider_scope: scope(ApiBackend::Messages, "anthropic", "claude-test"),
        prompt_cache_key: None,
        tool_choice: ToolChoice::Auto,
    };
    let body = encode_messages(&req).unwrap();
    let rendered = body["messages"].to_string();
    assert!(!rendered.contains("should-not-leak"));
    assert!(!rendered.contains(r#""thinking""#));
    assert!(!rendered.contains("signature"));
}

#[test]
fn reasoning_merges_into_assistant_before_tool_results() {
    let req = ConversationRequest {
        items: vec![
            ConversationItem::user("hi"),
            ConversationItem::Reasoning(ReasoningItem {
                scope: scope(ApiBackend::Messages, "anthropic", "claude-test"),
                text: Some("thinking".into()),
                encrypted: Some("sig-1".into()),
                id: None,
                raw: None,
            }),
            ConversationItem::assistant(
                "",
                vec![ToolCall {
                    id: "c1".into(),
                    name: "read_file".into(),
                    arguments: "{}".into(),
                }],
            ),
            ConversationItem::tool_result("c1", "data"),
            ConversationItem::user("next"),
        ],
        tools: vec![],
        model: "claude-test".into(),
        provider_scope: scope(ApiBackend::Messages, "anthropic", "claude-test"),
        prompt_cache_key: None,
        tool_choice: ToolChoice::Auto,
    };
    let body = encode_messages(&req).unwrap();
    let messages = body["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 4);
    assert_eq!(messages[0]["role"], "user");
    let first = &messages[0]["content"];
    let first_text = first
        .as_str()
        .map(str::to_string)
        .unwrap_or_else(|| first[0]["text"].as_str().unwrap().to_string());
    assert_eq!(first_text, "hi");
    assert_eq!(messages[1]["role"], "assistant");
    let content = messages[1]["content"].as_array().unwrap();
    assert_eq!(content[0]["type"], "thinking");
    assert_eq!(content[0]["signature"], "sig-1");
    assert_eq!(content[1]["type"], "tool_use");
    assert_eq!(content[1]["id"], "c1");
    assert_eq!(messages[2]["role"], "user");
    assert_eq!(messages[2]["content"][0]["type"], "tool_result");
    assert_eq!(messages[2]["content"][0]["tool_use_id"], "c1");
    assert_eq!(messages[3]["role"], "user");
    let last = &messages[3]["content"];
    let last_text = last
        .as_str()
        .map(str::to_string)
        .unwrap_or_else(|| last[0]["text"].as_str().unwrap().to_string());
    assert_eq!(last_text, "next");
}

#[test]
fn user_images_encode_as_content_parts() {
    let req = ConversationRequest {
        items: vec![ConversationItem::User(UserItem {
            content: "look".into(),
            images: vec![ImageRef::remote("https://x/i.png").unwrap()],
            prompt_index: None,
            skill_invocation: None,
            created_at: None,
            interjection: false,
        })],
        tools: vec![],
        model: "claude-test".into(),
        provider_scope: scope(ApiBackend::Messages, "anthropic", "claude-test"),
        prompt_cache_key: None,
        tool_choice: ToolChoice::Auto,
    };
    let body = encode_messages(&req).unwrap();
    let content = body["messages"][0]["content"].as_array().unwrap();
    assert_eq!(
        content[0],
        serde_json::json!({"type": "text", "text": "look"})
    );
    assert_eq!(content[1]["type"], "image");
    assert_eq!(content[1]["source"]["url"], "https://x/i.png");
}

fn tool_spec() -> ToolSpec {
    ToolSpec {
        name: "read_file".into(),
        description: "Read a file".into(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": { "target_file": { "type": "string" } }
        }),
    }
}

#[test]
fn tool_choice_none_encodes_as_type_none_object_when_tools_present() {
    let mut req = make_req(
        "grok-4",
        vec![ConversationItem::user("hi")],
        vec![tool_spec()],
    );
    req.tool_choice = ToolChoice::None;
    let body = encode_messages(&req).unwrap();
    assert_eq!(body["tool_choice"], serde_json::json!({"type": "none"}));
}

#[test]
fn tool_choice_omitted_for_auto_or_empty_tools() {
    let auto = make_req(
        "grok-4",
        vec![ConversationItem::user("hi")],
        vec![tool_spec()],
    );
    assert_eq!(auto.tool_choice, ToolChoice::Auto);
    let body = encode_messages(&auto).unwrap();
    assert!(body.get("tool_choice").is_none());

    let mut empty_tools = make_req("grok-4", vec![ConversationItem::user("hi")], vec![]);
    empty_tools.tool_choice = ToolChoice::None;
    let body = encode_messages(&empty_tools).unwrap();
    assert!(body.get("tool_choice").is_none());
}
