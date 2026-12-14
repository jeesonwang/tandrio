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
        ConversationItem::system("you are tandrio"),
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
        "gpt-5",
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
        "../fixtures/messages/request_text_and_tools.json"
    ))
    .unwrap();
    assert_eq!(encode_messages(&req).unwrap(), expected);
}

#[test]
fn consecutive_tool_results_become_one_user_message() {
    let req = make_req(
        "gpt-5",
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
        "gpt-5",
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
        &make_req("gpt-5", base_items("{}"), vec![]).with_prompt_cache_key("session-abc"),
    )
    .unwrap();
    assert!(got.get("prompt_cache_key").is_none());
}

#[test]
fn cache_control_marks_system_last_tool_and_conversation() {
    let req = make_req(
        "gpt-5",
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
                duration_ms: None,
            }),
            ConversationItem::assistant("answer", vec![]),
        ],
        tools: vec![],
        model: "claude-test".into(),
        provider_scope: scope(ApiBackend::Messages, "anthropic", "claude-test"),
        prompt_cache_key: None,
        prompt_cache_session_id: None,
        prompt_cache_options: None,
        image_root: None,
        tool_choice: ToolChoice::Auto,
        reasoning: ReasoningRequest::Omit,
        parallel_tool_calls: None,
        temperature: None,
        max_output_tokens: None,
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
                duration_ms: None,
            }),
            ConversationItem::assistant("a", vec![]),
        ],
        tools: vec![],
        model: "claude-test".into(),
        provider_scope: scope(ApiBackend::Messages, "anthropic", "claude-test"),
        prompt_cache_key: None,
        prompt_cache_session_id: None,
        prompt_cache_options: None,
        image_root: None,
        tool_choice: ToolChoice::Auto,
        reasoning: ReasoningRequest::Omit,
        parallel_tool_calls: None,
        temperature: None,
        max_output_tokens: None,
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
        prompt_cache_session_id: None,
        prompt_cache_options: None,
        image_root: None,
        tool_choice: ToolChoice::Auto,
        reasoning: ReasoningRequest::Omit,
        parallel_tool_calls: None,
        temperature: None,
        max_output_tokens: None,
    };
    let body = encode_messages(&req).unwrap();
    let rendered = body["messages"].to_string();
    assert!(!rendered.contains(sentinel));
    assert!(!rendered.contains("web_search_call"));
}

#[test]
fn unsigned_thinking_replays_as_text_before_the_answer() {
    let req = ConversationRequest {
        items: vec![
            ConversationItem::user("hi"),
            ConversationItem::Reasoning(ReasoningItem {
                scope: scope(ApiBackend::Messages, "anthropic", "claude-test"),
                text: Some("draft thought".into()),
                encrypted: None,
                id: None,
                raw: None,
                duration_ms: None,
            }),
            ConversationItem::assistant(
                "answer",
                vec![ToolCall {
                    id: "c1".into(),
                    name: "read_file".into(),
                    arguments: "{}".into(),
                }],
            ),
        ],
        tools: vec![],
        model: "claude-test".into(),
        provider_scope: scope(ApiBackend::Messages, "anthropic", "claude-test"),
        prompt_cache_key: None,
        prompt_cache_session_id: None,
        prompt_cache_options: None,
        image_root: None,
        tool_choice: ToolChoice::Auto,
        reasoning: ReasoningRequest::Omit,
        parallel_tool_calls: None,
        temperature: None,
        max_output_tokens: None,
    };
    let body = encode_messages(&req).unwrap();
    let messages = body["messages"].as_array().unwrap();
    let assistant = messages.iter().find(|m| m["role"] == "assistant").unwrap();
    let content = assistant["content"].as_array().unwrap();
    assert_eq!(content[0]["type"], "text");
    assert_eq!(content[0]["text"], "draft thought");
    assert_eq!(content[1]["type"], "text");
    assert_eq!(content[1]["text"], "answer");
    assert_eq!(content[2]["type"], "tool_use");
    assert!(content.iter().all(|block| block["type"] != "thinking"));
    assert!(!assistant.to_string().contains("signature"));
}

#[test]
fn redacted_thinking_replays_before_tool_use() {
    let req = ConversationRequest {
        items: vec![
            ConversationItem::user("hi"),
            ConversationItem::Reasoning(ReasoningItem {
                scope: scope(ApiBackend::Messages, "anthropic", "claude-test"),
                text: Some("[Reasoning redacted]".into()),
                encrypted: Some("should-not-send".into()),
                id: None,
                raw: Some(raw(r#"{"type":"redacted_thinking","data":"opaque-data"}"#)),
                duration_ms: None,
            }),
            ConversationItem::assistant(
                "",
                vec![ToolCall {
                    id: "c1".into(),
                    name: "read_file".into(),
                    arguments: "{}".into(),
                }],
            ),
        ],
        tools: vec![],
        model: "claude-test".into(),
        provider_scope: scope(ApiBackend::Messages, "anthropic", "claude-test"),
        prompt_cache_key: None,
        prompt_cache_session_id: None,
        prompt_cache_options: None,
        image_root: None,
        tool_choice: ToolChoice::Auto,
        reasoning: ReasoningRequest::Omit,
        parallel_tool_calls: None,
        temperature: None,
        max_output_tokens: None,
    };
    let body = encode_messages(&req).unwrap();
    let messages = body["messages"].as_array().unwrap();
    let assistant = messages.iter().find(|m| m["role"] == "assistant").unwrap();
    let content = assistant["content"].as_array().unwrap();
    assert_eq!(content.len(), 2);
    assert_eq!(content[0]["type"], "redacted_thinking");
    assert_eq!(content[0]["data"], "opaque-data");
    assert_eq!(content[1]["type"], "tool_use");
    assert_eq!(content[1]["id"], "c1");
    assert!(content.iter().all(|block| block["type"] != "thinking"));
    let rendered = assistant.to_string();
    assert!(!rendered.contains("signature"));
    assert!(!rendered.contains("should-not-send"));
    assert!(!rendered.contains("[Reasoning redacted]"));
}

#[test]
fn foreign_redacted_thinking_is_not_leaked() {
    let req = ConversationRequest {
        items: vec![
            ConversationItem::user("hi"),
            ConversationItem::Reasoning(ReasoningItem {
                scope: scope(ApiBackend::Responses, "openai", "gpt-test"),
                text: Some("[Reasoning redacted]".into()),
                encrypted: Some("sig".into()),
                id: None,
                raw: Some(raw(
                    r#"{"type":"redacted_thinking","data":"opaque-secret"}"#,
                )),
                duration_ms: None,
            }),
            ConversationItem::assistant("a", vec![]),
        ],
        tools: vec![],
        model: "claude-test".into(),
        provider_scope: scope(ApiBackend::Messages, "anthropic", "claude-test"),
        prompt_cache_key: None,
        prompt_cache_session_id: None,
        prompt_cache_options: None,
        image_root: None,
        tool_choice: ToolChoice::Auto,
        reasoning: ReasoningRequest::Omit,
        parallel_tool_calls: None,
        temperature: None,
        max_output_tokens: None,
    };
    let body = encode_messages(&req).unwrap();
    let rendered = body["messages"].to_string();
    assert!(!rendered.contains("opaque-secret"));
    assert!(!rendered.contains("redacted_thinking"));
    assert!(!rendered.contains("signature"));
    assert!(!rendered.contains("[Reasoning redacted]"));
}

#[test]
fn packed_responses_tool_id_uses_the_call_id_on_the_messages_wire() {
    let req = ConversationRequest::new(
        scope(ApiBackend::Messages, "anthropic", "claude-test"),
        vec![
            ConversationItem::assistant(
                "",
                vec![ToolCall {
                    id: "c1|fc_abc".into(),
                    name: "read_file".into(),
                    arguments: "{}".into(),
                }],
            ),
            ConversationItem::tool_result("c1|fc_abc", "ok"),
        ],
        vec![],
    );
    let body = encode_messages(&req).unwrap();
    let rendered = body["messages"].to_string();
    assert!(!rendered.contains("fc_abc"));
    assert!(!rendered.contains("c1|fc_abc"));
    let messages = body["messages"].as_array().unwrap();
    let assistant = messages.iter().find(|m| m["role"] == "assistant").unwrap();
    assert_eq!(assistant["content"][0]["id"], "c1");
    let user = messages.iter().find(|m| m["role"] == "user").unwrap();
    assert_eq!(user["content"][0]["tool_use_id"], "c1");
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
                duration_ms: None,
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
        prompt_cache_session_id: None,
        prompt_cache_options: None,
        image_root: None,
        tool_choice: ToolChoice::Auto,
        reasoning: ReasoningRequest::Omit,
        parallel_tool_calls: None,
        temperature: None,
        max_output_tokens: None,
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
            client_message: None,
            content: "look".into(),
            images: vec![ImageRef::remote("https://x/i.png").unwrap()],
            prompt_index: None,
            skill_invocation: None,
            created_at: None,
            interjection: false,
            user_authored_text: None,
        })],
        tools: vec![],
        model: "claude-test".into(),
        provider_scope: scope(ApiBackend::Messages, "anthropic", "claude-test"),
        prompt_cache_key: None,
        prompt_cache_session_id: None,
        prompt_cache_options: None,
        image_root: None,
        tool_choice: ToolChoice::Auto,
        reasoning: ReasoningRequest::Omit,
        parallel_tool_calls: None,
        temperature: None,
        max_output_tokens: None,
    };
    let body = encode_messages(&req).unwrap();
    let content = body["messages"][0]["content"].as_array().unwrap();
    assert_eq!(
        content[0],
        serde_json::json!({"type": "text", "text": "look"})
    );
    assert_eq!(content[1]["type"], "text");
    assert_eq!(content[1]["text"], "[attached image 1]");
    assert_eq!(content[2]["type"], "image");
    assert_eq!(content[2]["source"]["type"], "url");
    assert_eq!(content[2]["source"]["url"], "https://x/i.png");
}

fn user_item(content: &str, images: Vec<ImageRef>) -> ConversationItem {
    ConversationItem::User(UserItem {
        client_message: None,
        content: content.into(),
        images,
        prompt_index: None,
        skill_invocation: None,
        created_at: None,
        interjection: false,
        user_authored_text: None,
    })
}

fn tool_item(id: &str, content: &str, images: Vec<ImageRef>) -> ConversationItem {
    ConversationItem::ToolResult(ToolResultItem {
        tool_call_id: id.into(),
        content: content.into(),
        images,
        ok: None,
        display: None,
        outcome: None,
        control: None,
    })
}

fn data_url(mime: &str, payload: &str) -> ImageRef {
    ImageRef::Url {
        url: format!("data:{mime};base64,{payload}"),
    }
}

#[test]
fn messages_tool_image_is_base64_source() {
    let req = make_req(
        "claude-test",
        vec![
            user_item("look", vec![ImageRef::remote("https://x/i.png").unwrap()]),
            tool_item("call_1", "note", vec![data_url("image/png", "aaaa")]),
            tool_item("call_2", "plain", vec![]),
        ],
        vec![],
    );
    let body = encode_messages(&req).unwrap();
    let messages = body["messages"].as_array().unwrap();
    let user = messages[0]["content"].as_array().unwrap();
    assert_eq!(user[0], serde_json::json!({"type": "text", "text": "look"}));
    assert_eq!(
        user[1],
        serde_json::json!({"type": "text", "text": "[attached image 1]"})
    );
    assert_eq!(user[2]["type"], "image");
    assert_eq!(user[2]["source"]["type"], "url");
    assert_eq!(user[2]["source"]["url"], "https://x/i.png");

    assert_eq!(messages[1]["role"], "user");
    let tools = messages[1]["content"].as_array().unwrap();
    assert_eq!(tools[0]["type"], "tool_result");
    assert_eq!(tools[0]["tool_use_id"], "call_1");
    let parts = tools[0]["content"].as_array().unwrap();
    assert_eq!(
        parts[0],
        serde_json::json!({"type": "text", "text": "note"})
    );
    assert_eq!(
        parts[1],
        serde_json::json!({"type": "text", "text": "[tool image 1 from call ID call_1]"})
    );
    assert_eq!(parts[2]["type"], "image");
    assert_eq!(parts[2]["source"]["type"], "base64");
    assert_eq!(parts[2]["source"]["media_type"], "image/png");
    assert_eq!(parts[2]["source"]["data"], "aaaa");
    assert!(parts[2]["source"].get("url").is_none());
    assert_eq!(tools[1]["tool_use_id"], "call_2");
    assert_eq!(tools[1]["content"], "plain");

    let numbered = make_req(
        "claude-test",
        vec![tool_item(
            "call_9",
            "note",
            vec![
                data_url("image/png", "aaaa"),
                data_url("image/jpeg", "bbbb"),
                data_url("image/gif", "cccc"),
                data_url("image/webp", "dddd"),
            ],
        )],
        vec![],
    );
    let numbered = encode_messages(&numbered).unwrap();
    let parts = numbered["messages"][0]["content"][0]["content"]
        .as_array()
        .unwrap();
    assert_eq!(parts[0]["text"], "note");
    assert_eq!(parts[1]["text"], "[tool image 1 from call ID call_9]");
    assert_eq!(parts[2]["source"]["media_type"], "image/png");
    assert_eq!(parts[3]["text"], "[tool image 2 from call ID call_9]");
    assert_eq!(parts[4]["source"]["media_type"], "image/jpeg");
    assert_eq!(parts[4]["source"]["data"], "bbbb");
    assert_eq!(parts[5]["text"], "[tool image 3 from call ID call_9]");
    assert_eq!(parts[6]["source"]["media_type"], "image/gif");
    assert_eq!(parts[7]["text"], "[tool image 4 from call ID call_9]");
    assert_eq!(parts[8]["source"]["media_type"], "image/webp");
    assert_eq!(parts[8]["source"]["data"], "dddd");

    let restarted = make_req(
        "claude-test",
        vec![
            tool_item("c1", "a", vec![data_url("image/png", "aaaa")]),
            tool_item("c2", "b", vec![ImageRef::remote("http://x/j.png").unwrap()]),
        ],
        vec![],
    );
    let restarted = encode_messages(&restarted).unwrap();
    let tools = restarted["messages"][0]["content"].as_array().unwrap();
    assert_eq!(
        tools[1]["content"][1]["text"],
        "[tool image 1 from call ID c2]"
    );
    assert_eq!(tools[1]["content"][2]["source"]["type"], "url");
    assert_eq!(tools[1]["content"][2]["source"]["url"], "http://x/j.png");

    let empty_user = make_req(
        "claude-test",
        vec![user_item(
            "",
            vec![ImageRef::remote("http://x/j.png").unwrap()],
        )],
        vec![],
    );
    let empty_user = encode_messages(&empty_user).unwrap();
    let parts = empty_user["messages"][0]["content"].as_array().unwrap();
    assert_eq!(parts.len(), 2);
    assert_eq!(parts[0]["text"], "[attached image 1]");
    assert!(parts.iter().all(|part| part["text"] != ""));
    assert_eq!(parts[1]["source"]["type"], "url");
    assert_eq!(parts[1]["source"]["url"], "http://x/j.png");

    let empty_tool_text = make_req(
        "claude-test",
        vec![tool_item("", "", vec![data_url("image/png", "aaaa")])],
        vec![],
    );
    let empty_tool_text = encode_messages(&empty_tool_text).unwrap();
    let parts = empty_tool_text["messages"][0]["content"][0]["content"]
        .as_array()
        .unwrap();
    assert_eq!(parts[0], serde_json::json!({"type": "text", "text": ""}));

    let path = "/tmp/secret-message.png";
    let path_req = make_req(
        "claude-test",
        vec![user_item("look", vec![ImageRef::path(path)])],
        vec![],
    );
    let err = encode_messages(&path_req).unwrap_err();
    assert_eq!(err.to_string(), "unsupported image URL");
    assert!(!err.to_string().contains(path));

    let tool_path = make_req(
        "claude-test",
        vec![tool_item("call_1", "note", vec![ImageRef::path(path)])],
        vec![],
    );
    let err = encode_messages(&tool_path).unwrap_err();
    assert_eq!(err.to_string(), "unsupported image URL");
    assert!(!err.to_string().contains(path));

    for url in [
        "file:///tmp/secret-message.png",
        "data:image/jpg;base64,aaaa",
        "data:image/bmp;base64,aaaa",
        "ftp://x/i.png",
    ] {
        let req = make_req(
            "claude-test",
            vec![user_item("look", vec![ImageRef::Url { url: url.into() }])],
            vec![],
        );
        let err = encode_messages(&req).unwrap_err();
        assert_eq!(err.to_string(), "unsupported image URL");
        assert!(!err.to_string().contains(url));
    }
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

fn named_tool_request() -> ConversationRequest {
    let mut request = ConversationRequest::new(
        scope(ApiBackend::Messages, "test", "approval-model"),
        vec![ConversationItem::user("check this action")],
        vec![ToolSpec {
            name: "respond_approval".into(),
            description: "Return the approval verdict".into(),
            parameters: serde_json::json!({"type": "object"}),
        }],
    )
    .with_parallel_tool_calls(true);
    request.tool_choice = ToolChoice::Named("respond_approval".into());
    request
}

#[test]
fn named_tool_choice_forces_one_tool_even_when_parallel_is_enabled() {
    let request = named_tool_request();
    let body = encode_messages(&request).unwrap();
    assert_eq!(
        body["tool_choice"],
        serde_json::json!({"type":"tool", "name":"respond_approval", "disable_parallel_tool_use":true})
    );
    assert_eq!(
        body["tools"],
        serde_json::json!([{
            "name": "respond_approval",
            "description": "Return the approval verdict",
            "input_schema": {"type": "object"},
            "cache_control": {"type": "ephemeral"},
        }])
    );
    assert!(body.get("parallel_tool_calls").is_none());
}

#[test]
fn named_tool_choice_requires_exactly_one_matching_declaration() {
    let mut request = named_tool_request();
    let matching = request.tools.pop().unwrap();
    let mut different = matching.clone();
    different.name = "other_tool".into();

    for tools in [vec![], vec![different], vec![matching.clone(), matching]] {
        request.tools = tools;
        let error = encode_messages(&request).unwrap_err();
        assert!(matches!(
            error,
            ProviderStateError::InvalidToolChoice {
                reason: "named tool must be declared exactly once"
            }
        ));
    }
}

#[test]
fn tool_choice_none_encodes_as_type_none_object_when_tools_present() {
    let mut req = make_req(
        "gpt-5",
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
        "gpt-5",
        vec![ConversationItem::user("hi")],
        vec![tool_spec()],
    );
    assert_eq!(auto.tool_choice, ToolChoice::Auto);
    let body = encode_messages(&auto).unwrap();
    assert!(body.get("tool_choice").is_none());

    let mut empty_tools = make_req("gpt-5", vec![ConversationItem::user("hi")], vec![]);
    empty_tools.tool_choice = ToolChoice::None;
    let body = encode_messages(&empty_tools).unwrap();
    assert!(body.get("tool_choice").is_none());
}

#[test]
fn reasoning_effort() {
    let adaptive = encode_messages(
        &make_req("claude-test", vec![ConversationItem::user("hi")], vec![]).with_reasoning(
            ReasoningRequest::MessagesAdaptive {
                effort: "high".into(),
            },
        ),
    )
    .unwrap();
    assert_eq!(
        adaptive["thinking"],
        serde_json::json!({"type": "adaptive", "display": "summarized"})
    );
    assert_eq!(
        adaptive["output_config"],
        serde_json::json!({"effort": "high"})
    );
    assert!(!adaptive.to_string().contains("budget_tokens"));
    assert!(!adaptive.to_string().contains("block_binding"));

    let disabled = encode_messages(
        &make_req("claude-test", vec![ConversationItem::user("hi")], vec![])
            .with_reasoning(ReasoningRequest::MessagesDisabled),
    )
    .unwrap();
    assert_eq!(
        disabled["thinking"],
        serde_json::json!({"type": "disabled"})
    );
    assert!(disabled.get("output_config").is_none());
    assert!(!disabled.to_string().contains("budget_tokens"));
    assert!(!disabled.to_string().contains("block_binding"));

    for reasoning in [
        ReasoningRequest::Omit,
        ReasoningRequest::Effort("low".into()),
    ] {
        let body = encode_messages(
            &make_req("claude-test", vec![ConversationItem::user("hi")], vec![])
                .with_reasoning(reasoning),
        )
        .unwrap();
        assert!(body.get("thinking").is_none(), "{body}");
        assert!(body.get("output_config").is_none(), "{body}");
    }
}

fn valid_messages_tool_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
}

fn tool_use_ids(body: &serde_json::Value) -> Vec<String> {
    body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["role"] == "assistant")
        .flat_map(|message| message["content"].as_array().unwrap().iter())
        .filter(|block| block["type"] == "tool_use")
        .map(|block| block["id"].as_str().unwrap().to_string())
        .collect()
}

fn tool_result_ids(body: &serde_json::Value) -> Vec<String> {
    body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["role"] == "user")
        .flat_map(|message| message["content"].as_array().into_iter().flatten())
        .filter(|block| block["type"] == "tool_result")
        .map(|block| block["tool_use_id"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn messages_tool_ids_are_normalized_together_and_do_not_collide() {
    let stem = "a".repeat(80);
    let left = format!("{stem}1");
    let right = format!("{stem}2");
    assert_eq!(&left[..64], &right[..64]);
    let special = "call+id/with=pad|extra";
    let slash_packed = pack_responses_tool_id("a/b", Some("fc_item"));
    let req = make_req(
        "claude-test",
        vec![
            ConversationItem::assistant(
                "",
                vec![
                    ToolCall {
                        id: left.clone(),
                        name: "read_file".into(),
                        arguments: "{}".into(),
                    },
                    ToolCall {
                        id: right.clone(),
                        name: "read_file".into(),
                        arguments: "{}".into(),
                    },
                    ToolCall {
                        id: "a_b".into(),
                        name: "read_file".into(),
                        arguments: "{}".into(),
                    },
                    ToolCall {
                        id: "a.b".into(),
                        name: "read_file".into(),
                        arguments: "{}".into(),
                    },
                    ToolCall {
                        id: special.into(),
                        name: "read_file".into(),
                        arguments: "{}".into(),
                    },
                    ToolCall {
                        id: slash_packed,
                        name: "read_file".into(),
                        arguments: "{}".into(),
                    },
                ],
            ),
            ConversationItem::tool_result(&left, "L"),
            ConversationItem::tool_result(&right, "R"),
            ConversationItem::tool_result("a_b", "plain"),
            ConversationItem::tool_result("a.b", "dotted"),
            ConversationItem::tool_result(special, "special"),
            ConversationItem::tool_result(pack_responses_tool_id("a/b", Some("fc_item")), "slash"),
        ],
        vec![],
    );
    let body = encode_messages(&req).unwrap();
    let calls = tool_use_ids(&body);
    let results = tool_result_ids(&body);
    assert_eq!(calls, results);
    assert_eq!(calls.len(), 6);
    assert!(
        calls.iter().all(|id| valid_messages_tool_id(id)),
        "{calls:?}"
    );
    assert_ne!(calls[0], calls[1], "truncated ids collided: {calls:?}");
    assert_ne!(&calls[0], &left[..64]);
    assert_eq!(calls[2], "a_b");
    assert_ne!(calls[3], "a_b");
    assert_ne!(calls[5], "a_b");
    assert_ne!(calls[3], calls[5]);
    assert_eq!(calls[4], "call_id_with_pad_extra");
    assert!(!body.to_string().contains("fc_item"));
    assert!(!body.to_string().contains("a/b"));
}

#[test]
fn messages_tool_result_is_error_follows_outcome_then_ok() {
    fn encoded(ok: Option<bool>, outcome: Option<InvocationOutcome>) -> serde_json::Value {
        let req = make_req(
            "claude-test",
            vec![
                ConversationItem::assistant(
                    "",
                    vec![ToolCall {
                        id: "c1".into(),
                        name: "read_file".into(),
                        arguments: "{}".into(),
                    }],
                ),
                ConversationItem::ToolResult(ToolResultItem {
                    tool_call_id: "c1".into(),
                    content: "nope".into(),
                    images: Vec::new(),
                    ok,
                    display: None,
                    outcome,
                    control: None,
                }),
            ],
            vec![],
        );
        encode_messages(&req).unwrap()["messages"][1]["content"][0].clone()
    }

    assert!(encoded(None, None).get("is_error").is_none());
    assert_eq!(encoded(Some(true), None)["is_error"], false);
    assert_eq!(encoded(Some(false), None)["is_error"], true);
    assert_eq!(
        encoded(None, Some(InvocationOutcome::Succeeded))["is_error"],
        false
    );
    for outcome in [
        InvocationOutcome::Denied,
        InvocationOutcome::Cancelled,
        InvocationOutcome::TimedOut,
        InvocationOutcome::Failed,
        InvocationOutcome::Skipped,
    ] {
        assert_eq!(
            encoded(Some(true), Some(outcome))["is_error"],
            true,
            "{outcome:?}"
        );
    }

    let with_image = make_req(
        "claude-test",
        vec![tool_item_status(
            "call+1",
            "note",
            vec![data_url("image/png", "aaaa")],
            Some(false),
            Some(InvocationOutcome::Failed),
        )],
        vec![],
    );
    let body = encode_messages(&with_image).unwrap();
    let block = &body["messages"][0]["content"][0];
    assert_eq!(block["is_error"], true);
    assert!(valid_messages_tool_id(
        block["tool_use_id"].as_str().unwrap()
    ));
    assert_eq!(
        block["content"][1]["text"],
        format!(
            "[tool image 1 from call ID {}]",
            block["tool_use_id"].as_str().unwrap()
        )
    );
}

fn tool_item_status(
    id: &str,
    content: &str,
    images: Vec<ImageRef>,
    ok: Option<bool>,
    outcome: Option<InvocationOutcome>,
) -> ConversationItem {
    ConversationItem::ToolResult(ToolResultItem {
        tool_call_id: id.into(),
        content: content.into(),
        images,
        ok,
        display: None,
        outcome,
        control: None,
    })
}

#[test]
fn parallel_tool_calls_false_sets_disable_parallel_tool_use_in_messages() {
    let mut req = make_req(
        "claude-sonnet-4-5",
        vec![ConversationItem::user("hi")],
        vec![ToolSpec {
            name: "read_file".into(),
            description: "Read a file".into(),
            parameters: serde_json::json!({"type": "object"}),
        }],
    )
    .with_parallel_tool_calls(false);
    let body = encode_messages(&req).unwrap();
    assert_eq!(
        body["tool_choice"],
        serde_json::json!({"type": "auto", "disable_parallel_tool_use": true})
    );

    req.parallel_tool_calls = Some(true);
    let body = encode_messages(&req).unwrap();
    assert!(body.get("tool_choice").is_none());

    req.parallel_tool_calls = Some(false);
    req.tool_choice = ToolChoice::None;
    let body = encode_messages(&req).unwrap();
    assert_eq!(body["tool_choice"], serde_json::json!({"type": "none"}));
}

#[test]
fn assistant_phase_is_ignored_in_messages_wire_encoding() {
    let req = make_req(
        "claude-sonnet-4-5",
        vec![
            ConversationItem::user("go"),
            ConversationItem::assistant_with_phase(
                "Scanning...",
                vec![],
                Some(AssistantPhase::Commentary),
            ),
        ],
        vec![],
    );
    let body = encode_messages(&req).unwrap();
    let rendered = body.to_string();
    assert!(
        !rendered.contains(r#""phase""#),
        "messages wire encoding must ignore phase: {rendered}"
    );
}

#[test]
fn messages_encodes_temperature_unless_adaptive_thinking() {
    let base = || {
        make_req(
            "claude-sonnet-4-5",
            vec![ConversationItem::user("hi")],
            vec![],
        )
    };

    let unset = encode_messages(&base()).unwrap();
    assert!(unset.get("temperature").is_none());

    let omit = encode_messages(&base().with_temperature(Temperature::ZERO)).unwrap();
    assert_eq!(omit["temperature"], serde_json::json!(0.0));

    let disabled = encode_messages(
        &base()
            .with_reasoning(ReasoningRequest::MessagesDisabled)
            .with_temperature(Temperature::ZERO),
    )
    .unwrap();
    assert_eq!(disabled["temperature"], serde_json::json!(0.0));

    let adaptive = encode_messages(
        &base()
            .with_reasoning(ReasoningRequest::MessagesAdaptive {
                effort: "low".into(),
            })
            .with_temperature(Temperature::ZERO),
    )
    .unwrap();
    assert!(adaptive.get("temperature").is_none());
}

#[test]
fn pc_wire_messages_gate() {
    let mut items = base_items("{}");
    items.push(ConversationItem::user("look again"));
    let mut req = make_req(
        "claude",
        items,
        vec![ToolSpec {
            name: "read_file".into(),
            description: "Read a file".into(),
            parameters: serde_json::json!({"type": "object"}),
        }],
    )
    .with_prompt_cache_key("no-body-key");
    req.prompt_cache_session_id = Some("header-only".into());

    let baseline = encode_messages(&req).unwrap();
    assert!(baseline.get("prompt_cache_key").is_none());
    assert!(baseline.get("prompt_cache_options").is_none());
    assert!(baseline.get("prompt_cache_session_id").is_none());
    assert_eq!(baseline.to_string().matches("\"cache_control\"").count(), 4);

    for (enabled, apply, keeps_markers) in [
        (true, true, true),
        (true, false, false),
        (false, true, false),
    ] {
        req.prompt_cache_options = Some(PromptCacheWireOptions {
            enabled,
            send_prompt_cache_key: true,
            apply_messages_cache_control: apply,
            openai_breakpoints: Some(OpenAiPromptCacheOptions {
                mode: PromptCacheMode::Explicit,
                ttl: PromptCacheTtl::Hours12,
                breakpoint: PromptCacheBreakpoint::Auto,
            }),
        });
        let body = encode_messages(&req).unwrap();
        assert!(body.get("prompt_cache_key").is_none());
        assert!(body.get("prompt_cache_options").is_none());
        assert!(body.get("prompt_cache_session_id").is_none());
        if keeps_markers {
            assert_eq!(body, baseline);
        } else {
            assert_eq!(body["system"], "you are tandrio");
            assert_eq!(body["tools"][0]["name"], "read_file");
            assert_eq!(body["messages"].as_array().unwrap().len(), 4);
            assert_eq!(body["messages"][3]["content"], "look again");
            assert!(!body.to_string().contains("\"cache_control\""));
        }
    }
}
