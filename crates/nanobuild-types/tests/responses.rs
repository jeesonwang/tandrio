use nanobuild_types::conversation::responses::{encode_responses, encode_responses_with_options};
use nanobuild_types::*;

fn sample_req(args: &str, assistant_text: &str) -> ConversationRequest {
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
                assistant_text,
                vec![ToolCall {
                    id: "c1".into(),
                    name: "read_file".into(),
                    arguments: args.into(),
                }],
            ),
            ConversationItem::tool_result("c1", "fn main() {}"),
        ],
    }
}

#[test]
fn encode_matches_fixture() {
    let got = encode_responses(&sample_req(r#"{"target_file":"a.rs"}"#, ""));
    let expected: serde_json::Value = serde_json::from_str(include_str!(
        "fixtures/responses/request_text_and_tools.json"
    ))
    .unwrap();
    assert_eq!(got, expected);
}

#[test]
fn assistant_text_emitted_before_function_call() {
    let got = encode_responses(&sample_req(r#"{"target_file":"a.rs"}"#, "working"));
    assert_eq!(got["input"][1]["type"], "message");
    assert_eq!(got["input"][1]["role"], "assistant");
    assert_eq!(got["input"][2]["type"], "function_call");
}

#[test]
fn illegal_arguments_become_empty_object() {
    let got = encode_responses(&sample_req("nope", ""));
    assert_eq!(got["input"][1]["arguments"], "{}");

    for non_object in ["null", "[]", "\"text\"", "42"] {
        let got = encode_responses(&sample_req(non_object, ""));
        assert_eq!(got["input"][1]["arguments"], "{}");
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
    let got = encode_responses(&req);
    assert_eq!(got["input"][0]["role"], "user");
    assert_eq!(got["input"][0]["content"][0]["type"], "input_text");
    let content = got["input"][0]["content"][0]["text"].as_str().unwrap();
    assert!(content.contains("<system-reminder>"));
    assert!(content.contains("stop looping"));
}

#[test]
fn runtime_options_bound_output() {
    let got = encode_responses_with_options(&sample_req("{}", ""), Some(4096));
    assert_eq!(got["max_output_tokens"], 4096);
}
