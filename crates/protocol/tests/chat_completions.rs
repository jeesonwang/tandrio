use protocol::conversation::chat_completions::{
    encode_chat_completions, encode_chat_completions_with_options,
};
use protocol::*;

fn scope(backend: ApiBackend, provider_id: &str, model: &str) -> ProviderScope {
    ProviderScope::new(backend, provider_id, model)
}

fn raw(json: &str) -> ProviderRawItem {
    ProviderRawItem::new(json.to_owned()).unwrap()
}

fn sample_req(arguments: &str) -> ConversationRequest {
    ConversationRequest::new(
        scope(ApiBackend::ChatCompletions, "test", "grok-4"),
        vec![
            ConversationItem::system("you are nanobuild"),
            ConversationItem::user("read a.rs"),
            ConversationItem::assistant(
                "",
                vec![ToolCall {
                    id: "c1".into(),
                    name: "read_file".into(),
                    arguments: arguments.into(),
                }],
            ),
            ConversationItem::tool_result("c1", "fn main() {}"),
        ],
        vec![ToolSpec {
            name: "read_file".into(),
            description: "Read a file".into(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": { "target_file": { "type": "string" } }
            }),
        }],
    )
}

#[test]
fn encode_system_user_assistant_tool_roundtrip() {
    let got = encode_chat_completions(&sample_req(r#"{"target_file":"a.rs"}"#)).unwrap();
    let expected: serde_json::Value = serde_json::from_str(include_str!(
        "fixtures/chat_completions/request_text_and_tools.json"
    ))
    .unwrap();
    assert_eq!(got, expected);
}

#[test]
fn illegal_arguments_become_empty_object_on_the_wire() {
    let got = encode_chat_completions(&sample_req("not-json{{{")).unwrap();
    let args = got["messages"][2]["tool_calls"][0]["function"]["arguments"]
        .as_str()
        .unwrap();
    assert_eq!(args, "{}");

    for non_object in ["null", "[]", "\"text\"", "42"] {
        let got = encode_chat_completions(&sample_req(non_object)).unwrap();
        assert_eq!(
            got["messages"][2]["tool_calls"][0]["function"]["arguments"],
            "{}",
        );
    }
}

#[test]
fn system_reminder_encodes_as_wrapped_user() {
    let req = ConversationRequest::new(
        scope(ApiBackend::ChatCompletions, "test", "grok-4"),
        vec![
            ConversationItem::system("sys"),
            ConversationItem::system_reminder("stop looping"),
        ],
        vec![],
    );
    let got = encode_chat_completions(&req).unwrap();
    assert_eq!(got["messages"][1]["role"], "user");
    let content = got["messages"][1]["content"].as_str().unwrap();
    assert!(content.contains("<system-reminder>"));
    assert!(content.contains("stop looping"));
}

#[test]
fn environment_context_encodes_as_bare_user_not_system_reminder() {
    let env =
        format!("{ENVIRONMENT_CONTEXT_OPEN_TAG}\n<os>macos</os>\n{ENVIRONMENT_CONTEXT_CLOSE_TAG}");
    let req = ConversationRequest::new(
        scope(ApiBackend::ChatCompletions, "test", "grok-4"),
        vec![
            ConversationItem::system("sys"),
            ConversationItem::user(env.clone()),
            ConversationItem::user("fix the bug"),
        ],
        vec![],
    );
    let got = encode_chat_completions(&req).unwrap();
    assert_eq!(got["messages"][0]["role"], "system");
    assert_eq!(got["messages"][1]["role"], "user");
    assert_eq!(got["messages"][1]["content"], env);
    assert!(!got["messages"][1]["content"]
        .as_str()
        .unwrap()
        .contains("<system-reminder>"));
    assert_eq!(got["messages"][2]["content"], "fix the bug");
}

#[test]
fn runtime_options_request_usage_and_bound_output() {
    let got = encode_chat_completions_with_options(&sample_req("{}"), Some(4096), true).unwrap();
    assert_eq!(got["stream_options"]["include_usage"], true);
    assert_eq!(got["max_tokens"], 4096);
    assert!(got.get("max_completion_tokens").is_none());
}

#[test]
fn stream_options_can_be_disabled() {
    let got = encode_chat_completions_with_options(&sample_req("{}"), Some(4096), false).unwrap();
    assert!(got.get("stream_options").is_none());
    assert_eq!(got["max_tokens"], 4096);
}

#[test]
fn prompt_cache_key_is_never_forwarded() {
    let unset = encode_chat_completions(&sample_req("{}")).unwrap();
    assert!(unset.get("prompt_cache_key").is_none());

    let set =
        encode_chat_completions(&sample_req("{}").with_prompt_cache_key("session-abc")).unwrap();
    assert!(
        set.get("prompt_cache_key").is_none(),
        "Chat Completions must not send prompt_cache_key: {set}"
    );
}

#[test]
fn empty_tools_are_omitted() {
    let req = ConversationRequest::new(
        scope(ApiBackend::ChatCompletions, "test", "grok-4"),
        vec![ConversationItem::user("hi")],
        vec![],
    );
    let got = encode_chat_completions(&req).unwrap();
    assert!(got.get("tools").is_none());

    let with_tools = encode_chat_completions(&sample_req("{}")).unwrap();
    assert!(with_tools["tools"].is_array());
}

#[test]
fn session_meta_in_the_middle_is_not_encoded() {
    let req = ConversationRequest::new(
        scope(ApiBackend::ChatCompletions, "test", "grok-4"),
        vec![
            ConversationItem::system("sys"),
            ConversationItem::user("hi"),
            ConversationItem::SessionMeta(SessionMetaItem {
                title: Some("Fix picker wrap".into()),
                manual: true,
            }),
            ConversationItem::assistant("ok", vec![]),
        ],
        vec![],
    );
    let body = encode_chat_completions(&req).unwrap();
    let messages = body["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 3);
    assert_eq!(messages[0]["role"], "system");
    assert_eq!(messages[1]["role"], "user");
    assert_eq!(messages[1]["content"], "hi");
    assert_eq!(messages[2]["role"], "assistant");
    assert_eq!(messages[2]["content"], "ok");
    let rendered = body["messages"].to_string();
    assert!(!rendered.contains("Fix picker wrap"));
    assert!(!rendered.contains("session_meta"));
}

#[test]
fn opaque_items_are_skipped_entirely() {
    let req = ConversationRequest {
        items: vec![
            ConversationItem::user("hi"),
            ConversationItem::Reasoning(ReasoningItem {
                scope: scope(ApiBackend::ChatCompletions, "openai-compatible", "m"),
                text: Some("t".into()),
                encrypted: None,
                id: None,
                raw: None,
            }),
            ConversationItem::BackendToolCall(BackendToolCallItem {
                scope: scope(ApiBackend::Responses, "openai", "gpt-test"),
                id: "ws".into(),
                name: "web_search_call".into(),
                raw: raw("{}"),
                summary: Some("s".into()),
            }),
            ConversationItem::assistant("a", vec![]),
        ],
        tools: vec![],
        model: "m".into(),
        provider_scope: scope(ApiBackend::ChatCompletions, "openai-compatible", "m"),
        prompt_cache_key: None,
        tool_choice: ToolChoice::Auto,
    };
    let body = encode_chat_completions(&req).unwrap();
    let messages = body["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0]["role"], "user");
    assert_eq!(messages[1]["role"], "assistant");
}

#[test]
fn same_backend_different_provider_scope_is_not_replayed() {
    let req = ConversationRequest {
        items: vec![
            ConversationItem::user("hi"),
            ConversationItem::Reasoning(ReasoningItem {
                scope: scope(ApiBackend::ChatCompletions, "other", "m"),
                text: Some("secret-thought".into()),
                encrypted: Some("secret-enc".into()),
                id: None,
                raw: None,
            }),
            ConversationItem::assistant("kept", vec![]),
        ],
        tools: vec![],
        model: "m".into(),
        provider_scope: scope(ApiBackend::ChatCompletions, "openai-compatible", "m"),
        prompt_cache_key: None,
        tool_choice: ToolChoice::Auto,
    };
    let body = encode_chat_completions(&req).unwrap();
    let rendered = body["messages"].to_string();
    assert!(!rendered.contains("secret-thought"));
    assert!(!rendered.contains("secret-enc"));
    assert!(rendered.contains("kept"));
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
fn tool_choice_none_encodes_as_string_none_when_tools_present() {
    let mut req = ConversationRequest::new(
        scope(ApiBackend::ChatCompletions, "test", "grok-4"),
        vec![ConversationItem::user("hi")],
        vec![tool_spec()],
    );
    req.tool_choice = ToolChoice::None;
    let body = encode_chat_completions(&req).unwrap();
    assert_eq!(body["tool_choice"], "none");
}

#[test]
fn tool_choice_omitted_for_auto_or_empty_tools() {
    let auto = ConversationRequest::new(
        scope(ApiBackend::ChatCompletions, "test", "grok-4"),
        vec![ConversationItem::user("hi")],
        vec![tool_spec()],
    );
    assert_eq!(auto.tool_choice, ToolChoice::Auto);
    let body = encode_chat_completions(&auto).unwrap();
    assert!(body.get("tool_choice").is_none());

    let mut empty_tools = ConversationRequest::new(
        scope(ApiBackend::ChatCompletions, "test", "grok-4"),
        vec![ConversationItem::user("hi")],
        vec![],
    );
    empty_tools.tool_choice = ToolChoice::None;
    let body = encode_chat_completions(&empty_tools).unwrap();
    assert!(body.get("tool_choice").is_none());
}
