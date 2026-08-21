use nanobuild_types::conversation::chat_completions::{
    encode_chat_completions, encode_chat_completions_with_options,
};
use nanobuild_types::*;

fn sample_req(arguments: &str) -> ConversationRequest {
    ConversationRequest {
        model: "grok-4".into(),
        tools: vec![ToolSpec {
            name: "read_file".into(),
            description: "Read a file".into(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": { "target_file": { "type": "string" } }
            }),
        }],
        items: vec![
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
    }
}

#[test]
fn encode_system_user_assistant_tool_roundtrip() {
    let got = encode_chat_completions(&sample_req(r#"{"target_file":"a.rs"}"#));
    let expected: serde_json::Value = serde_json::from_str(include_str!(
        "fixtures/chat_completions/request_text_and_tools.json"
    ))
    .unwrap();
    assert_eq!(got, expected);
}

#[test]
fn illegal_arguments_become_empty_object_on_the_wire() {
    let got = encode_chat_completions(&sample_req("not-json{{{"));
    let args = got["messages"][2]["tool_calls"][0]["function"]["arguments"]
        .as_str()
        .unwrap();
    assert_eq!(args, "{}");

    for non_object in ["null", "[]", "\"text\"", "42"] {
        let got = encode_chat_completions(&sample_req(non_object));
        assert_eq!(
            got["messages"][2]["tool_calls"][0]["function"]["arguments"],
            "{}",
        );
    }
}

#[test]
fn system_reminder_encodes_as_wrapped_user() {
    let req = ConversationRequest {
        model: "grok-4".into(),
        tools: vec![],
        items: vec![
            ConversationItem::system("sys"),
            ConversationItem::system_reminder("stop looping"),
        ],
    };
    let got = encode_chat_completions(&req);
    assert_eq!(got["messages"][1]["role"], "user");
    let content = got["messages"][1]["content"].as_str().unwrap();
    assert!(content.contains("<system-reminder>"));
    assert!(content.contains("stop looping"));
}

#[test]
fn runtime_options_request_usage_and_bound_output() {
    let got = encode_chat_completions_with_options(&sample_req("{}"), Some(4096), true);
    assert_eq!(got["stream_options"]["include_usage"], true);
    assert_eq!(got["max_tokens"], 4096);
    assert!(got.get("max_completion_tokens").is_none());
}

#[test]
fn stream_options_can_be_disabled() {
    let got = encode_chat_completions_with_options(&sample_req("{}"), Some(4096), false);
    assert!(got.get("stream_options").is_none());
    assert_eq!(got["max_tokens"], 4096);
}

#[test]
fn empty_tools_are_omitted() {
    let req = ConversationRequest {
        model: "grok-4".into(),
        tools: vec![],
        items: vec![ConversationItem::user("hi")],
    };
    let got = encode_chat_completions(&req);
    assert!(got.get("tools").is_none());

    let with_tools = encode_chat_completions(&sample_req("{}"));
    assert!(with_tools["tools"].is_array());
}
