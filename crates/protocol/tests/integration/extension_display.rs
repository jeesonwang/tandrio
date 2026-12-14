use protocol::conversation::chat_completions::encode_chat_completions;
use protocol::conversation::messages::encode_messages;
use protocol::conversation::responses::encode_responses;
use protocol::*;

fn scope(backend: ApiBackend, provider_id: &str, model: &str) -> ProviderScope {
    ProviderScope::new(backend, provider_id, model)
}

fn sample_skill_invocation() -> SkillInvocationDisplay {
    SkillInvocationDisplay {
        version: 1,
        name: "review".into(),
        source: "project".into(),
        base_directory: "/repo/.agents/skills/review".into(),
        original_input: "/review --strict".into(),
        args_preview: "--strict".into(),
        body_preview: "# Review\nCheck the diff.".into(),
        body_truncated: false,
    }
}

#[test]
fn legacy_jsonl_without_extension_fields_still_loads() {
    let user: ConversationItem = serde_json::from_str(r#"{"type":"user","content":"hi"}"#).unwrap();
    match user {
        ConversationItem::User(item) => {
            assert!(item.skill_invocation.is_none());
            assert!(item.prompt_index.is_none());
            assert!(item.images.is_empty());
        }
        other => panic!("{other:?}"),
    }

    let tool: ConversationItem =
        serde_json::from_str(r#"{"type":"tool_result","tool_call_id":"c1","content":"ok"}"#)
            .unwrap();
    match tool {
        ConversationItem::ToolResult(item) => {
            assert!(item.outcome.is_none());
            assert!(item.display.is_none());
            assert!(item.ok.is_none());
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn extension_fields_roundtrip_through_jsonl() {
    let user = ConversationItem::User(UserItem {
        client_message: None,
        content: "loaded skill body".into(),
        images: Vec::new(),
        prompt_index: Some(3),
        skill_invocation: Some(sample_skill_invocation()),
        created_at: None,
        interjection: false,
        user_authored_text: None,
    });
    let user_line = serde_json::to_string(&user).unwrap();
    assert!(user_line.contains(r#""skill_invocation""#));
    assert!(user_line.contains(r#""original_input":"/review --strict""#));
    let user_back: ConversationItem = serde_json::from_str(&user_line).unwrap();
    assert_eq!(user_back, user);

    let display = serde_json::json!({
        "type": "mcp",
        "data": {
            "version": 1,
            "server": "docs",
            "tool": "search",
            "arguments_preview": "{\"q\":\"rust\"}",
            "arguments_truncated": false,
            "result_preview": "[{\"title\":\"Ownership\"}]",
            "result_truncated": false,
            "result_unknown": false
        }
    });
    let tool = ConversationItem::ToolResult(ToolResultItem {
        tool_call_id: "c1".into(),
        content: "search ok".into(),
        images: Vec::new(),
        ok: Some(true),
        display: Some(display.clone()),
        outcome: Some(InvocationOutcome::Succeeded),
        control: None,
    });
    let tool_line = serde_json::to_string(&tool).unwrap();
    assert!(tool_line.contains(r#""outcome":"succeeded""#));
    assert!(tool_line.contains(r#""display""#));
    let tool_back: ConversationItem = serde_json::from_str(&tool_line).unwrap();
    match tool_back {
        ConversationItem::ToolResult(item) => {
            assert_eq!(item.outcome, Some(InvocationOutcome::Succeeded));
            assert_eq!(item.display, Some(display));
            assert_eq!(item.ok, Some(true));
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn omitted_extension_fields_are_skipped_on_serialize() {
    let user_line = serde_json::to_string(&ConversationItem::user("hi")).unwrap();
    assert!(!user_line.contains("skill_invocation"));

    let tool_line = serde_json::to_string(&ConversationItem::tool_result("c1", "ok")).unwrap();
    assert!(!tool_line.contains("outcome"));
    assert!(!tool_line.contains("display"));
}

#[test]
fn unknown_display_value_still_loads_as_raw_json() {
    let line = r#"{"type":"tool_result","tool_call_id":"c1","content":"ok","display":{"type":"future_tool","data":{"version":99}}}"#;
    let item: ConversationItem = serde_json::from_str(line).unwrap();
    match item {
        ConversationItem::ToolResult(result) => {
            assert_eq!(
                result.display,
                Some(serde_json::json!({"type":"future_tool","data":{"version":99}}))
            );
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn provider_encoders_do_not_leak_extension_fields() {
    let req = ConversationRequest::new(
        scope(ApiBackend::ChatCompletions, "test", "gpt-5"),
        vec![
            ConversationItem::User(UserItem {
                client_message: None,
                content: "please review".into(),
                images: Vec::new(),
                prompt_index: Some(1),
                skill_invocation: Some(sample_skill_invocation()),
                created_at: None,
                interjection: false,
                user_authored_text: None,
            }),
            ConversationItem::assistant(
                "",
                vec![ToolCall {
                    id: "c1".into(),
                    name: "docs__search".into(),
                    arguments: r#"{"q":"rust"}"#.into(),
                }],
            ),
            ConversationItem::ToolResult(ToolResultItem {
                tool_call_id: "c1".into(),
                content: "found docs".into(),
                images: Vec::new(),
                ok: Some(true),
                display: Some(serde_json::json!({
                    "type": "mcp",
                    "data": {
                        "version": 1,
                        "server": "docs",
                        "tool": "search",
                        "arguments_preview": "{\"q\":\"rust\"}",
                        "arguments_truncated": false,
                        "result_preview": "found docs",
                        "result_truncated": false,
                        "result_unknown": false
                    }
                })),
                outcome: Some(InvocationOutcome::Succeeded),
                control: None,
            }),
        ],
        vec![],
    );

    let bodies = [
        encode_chat_completions(&req).unwrap(),
        encode_responses(&ConversationRequest {
            provider_scope: scope(ApiBackend::Responses, "openai", "gpt-test"),
            model: "gpt-test".into(),
            ..req.clone()
        })
        .unwrap(),
        encode_messages(&ConversationRequest {
            provider_scope: scope(ApiBackend::Messages, "anthropic", "claude-test"),
            model: "claude-test".into(),
            ..req
        })
        .unwrap(),
    ];

    for body in bodies {
        let encoded = body.to_string();
        assert!(
            !encoded.contains("skill_invocation"),
            "encoder leaked skill_invocation: {encoded}"
        );
        assert!(
            !encoded.contains("outcome"),
            "encoder leaked outcome: {encoded}"
        );
        assert!(
            !encoded.contains("\"display\""),
            "encoder leaked display: {encoded}"
        );
        assert!(
            !encoded.contains("original_input"),
            "encoder leaked skill preview metadata: {encoded}"
        );
        assert!(
            !encoded.contains("arguments_preview"),
            "encoder leaked mcp display metadata: {encoded}"
        );
        assert!(
            encoded.contains("please review"),
            "model still needs the user content: {encoded}"
        );
        assert!(
            encoded.contains("please review") || encoded.contains("found docs"),
            "encoder should still send user/tool content: {encoded}"
        );
    }
}

#[test]
fn invocation_enums_use_snake_case_tags() {
    assert_eq!(
        serde_json::to_value(InvocationPhase::AwaitingPermission).unwrap(),
        serde_json::json!("awaiting_permission")
    );
    assert_eq!(
        serde_json::to_value(InvocationOutcome::TimedOut).unwrap(),
        serde_json::json!("timed_out")
    );
    assert_eq!(
        serde_json::from_value::<InvocationOutcome>(serde_json::json!("skipped")).unwrap(),
        InvocationOutcome::Skipped
    );
}
