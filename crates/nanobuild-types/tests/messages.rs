use nanobuild_types::conversation::messages::{encode_messages, encode_messages_with_options};
use nanobuild_types::*;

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
    let req = ConversationRequest {
        model: "grok-4".into(),
        tools: vec![ToolSpec {
            name: "read_file".into(),
            description: "Read a file".into(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": { "target_file": { "type": "string" } }
            }),
        }],
        items: base_items(r#"{"target_file":"a.rs"}"#),
    };
    let expected: serde_json::Value = serde_json::from_str(include_str!(
        "fixtures/messages/request_text_and_tools.json"
    ))
    .unwrap();
    assert_eq!(encode_messages(&req), expected);
}

#[test]
fn consecutive_tool_results_become_one_user_message() {
    let req = ConversationRequest {
        model: "grok-4".into(),
        tools: vec![],
        items: vec![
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
    };
    let encoded = encode_messages(&req);
    let msgs = encoded["messages"].as_array().unwrap();
    assert_eq!(msgs.len(), 2);
    assert_eq!(msgs[1]["role"], "user");
    assert_eq!(msgs[1]["content"].as_array().unwrap().len(), 2);
    assert_eq!(msgs[1]["content"][0]["type"], "tool_result");
    assert_eq!(msgs[1]["content"][1]["tool_use_id"], "c2");
}

#[test]
fn illegal_arguments_become_empty_object_and_no_thinking() {
    let req = ConversationRequest {
        model: "m".into(),
        tools: vec![],
        items: base_items("not-json"),
    };
    let got = encode_messages(&req);
    assert_eq!(
        got["messages"][1]["content"][0]["input"],
        serde_json::json!({})
    );
    assert!(got.get("thinking").is_none());

    for non_object in ["null", "[]", "\"text\"", "42"] {
        let req = ConversationRequest {
            model: "m".into(),
            tools: vec![],
            items: base_items(non_object),
        };
        assert_eq!(
            encode_messages(&req)["messages"][1]["content"][0]["input"],
            serde_json::json!({}),
            "tool_use.input must be an object: {non_object}",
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
    let got = encode_messages(&req);
    assert_eq!(got["messages"][0]["role"], "user");
    let content = got["messages"][0]["content"].as_str().unwrap();
    assert!(content.contains("<system-reminder>"));
    assert!(content.contains("stop looping"));
}

#[test]
fn runtime_options_bound_output() {
    let req = ConversationRequest {
        model: "m".into(),
        tools: vec![],
        items: vec![ConversationItem::user("hi")],
    };
    assert_eq!(
        encode_messages_with_options(&req, Some(4096))["max_tokens"],
        4096
    );
}
