use protocol::conversation::responses::{encode_responses, encode_responses_with_options};
use protocol::*;

fn scope(backend: ApiBackend, provider_id: &str, model: &str) -> ProviderScope {
    ProviderScope::new(backend, provider_id, model)
}

fn raw(json: &str) -> ProviderRawItem {
    ProviderRawItem::new(json.to_owned()).unwrap()
}

fn sample_req(args: &str, assistant_text: &str) -> ConversationRequest {
    ConversationRequest::new(
        scope(ApiBackend::Responses, "test", "gpt-5"),
        vec![
            ConversationItem::system("you are tandrio"),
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
        vec![ToolSpec {
            name: "read_file".into(),
            description: "Read a file".into(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": { "file_path": { "type": "string" } }
            }),
        }],
    )
}

#[test]
fn encode_matches_fixture() {
    let got = encode_responses(&sample_req(r#"{"file_path":"a.rs"}"#, "")).unwrap();
    let expected: serde_json::Value = serde_json::from_str(include_str!(
        "../fixtures/responses/request_text_and_tools.json"
    ))
    .unwrap();
    assert_eq!(got, expected);
}

#[test]
fn optional_tool_arguments_remain_omittable_on_responses() {
    let mut request = sample_req("{}", "");
    for (name, required, optional) in [
        ("read_file", "file_path", "limit"),
        ("spawn_agent", "message", "model"),
    ] {
        request.tools[0].name = name.into();
        request.tools[0].parameters = serde_json::json!({
            "type": "object",
            "properties": { (required): {"type": "string"}, (optional): {"type": "string"} },
            "required": [required],
            "additionalProperties": false
        });
        let wire = encode_responses(&request).unwrap();
        assert_eq!(wire["tools"][0]["strict"], false);
        assert_eq!(wire["tools"][0]["parameters"], request.tools[0].parameters);

        request.tools[0].parameters["required"] = serde_json::json!([required, optional]);
        let wire = encode_responses(&request).unwrap();
        assert!(wire["tools"][0].get("strict").is_none());

        request.tools[0]
            .parameters
            .as_object_mut()
            .unwrap()
            .remove("additionalProperties");
        let wire = encode_responses(&request).unwrap();
        assert_eq!(wire["tools"][0]["strict"], false);
    }

    // Open nested objects (tool_call) and optional array-item properties (todo_write)
    // must also keep strict=false even when all top-level keys are required.
    for schema in [
        serde_json::json!({
            "type": "object",
            "properties": {
                "name": {"type": "string"},
                "arguments": {"type": "object"}
            },
            "required": ["name", "arguments"],
            "additionalProperties": false
        }),
        serde_json::json!({
            "type": "object",
            "properties": {
                "todos": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "id": {"type": "string"},
                            "note": {"type": "string"}
                        },
                        "required": ["id"],
                        "additionalProperties": false
                    }
                }
            },
            "required": ["todos"],
            "additionalProperties": false
        }),
    ] {
        request.tools[0].parameters = schema;
        let wire = encode_responses(&request).unwrap();
        assert_eq!(wire["tools"][0]["strict"], false);
    }

    request.tools[0].parameters = serde_json::json!({
        "type": "object",
        "properties": {
            "todos": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "id": {"type": "string"},
                        "note": {"type": "string"}
                    },
                    "required": ["id", "note"],
                    "additionalProperties": false
                }
            }
        },
        "required": ["todos"],
        "additionalProperties": false
    });
    let wire = encode_responses(&request).unwrap();
    assert!(wire["tools"][0].get("strict").is_none());
}

#[test]
fn assistant_text_emitted_before_function_call() {
    let got = encode_responses(&sample_req(r#"{"file_path":"a.rs"}"#, "working")).unwrap();
    assert_eq!(got["input"][1]["type"], "message");
    assert_eq!(got["input"][1]["role"], "assistant");
    assert_eq!(got["input"][2]["type"], "function_call");
}

#[test]
fn illegal_arguments_become_empty_object() {
    let got = encode_responses(&sample_req("nope", "")).unwrap();
    assert_eq!(got["input"][1]["arguments"], "{}");

    for non_object in ["null", "[]", "\"text\"", "42"] {
        let got = encode_responses(&sample_req(non_object, "")).unwrap();
        assert_eq!(got["input"][1]["arguments"], "{}");
    }
}

#[test]
fn system_reminder_encodes_as_wrapped_user() {
    let req = ConversationRequest::new(
        scope(ApiBackend::Responses, "test", "gpt-5"),
        vec![
            ConversationItem::system("sys"),
            ConversationItem::system_reminder("stop looping"),
        ],
        vec![],
    );
    let got = encode_responses(&req).unwrap();
    assert_eq!(got["input"][0]["role"], "user");
    assert_eq!(got["input"][0]["content"][0]["type"], "input_text");
    let content = got["input"][0]["content"][0]["text"].as_str().unwrap();
    assert!(content.contains("<system-reminder>"));
    assert!(content.contains("stop looping"));
}

#[test]
fn runtime_options_bound_output() {
    let got = encode_responses_with_options(&sample_req("{}", ""), Some(4096)).unwrap();
    assert_eq!(got["max_output_tokens"], 4096);
}

#[test]
fn prompt_cache_key_is_omitted_when_unset_and_forwarded_when_set() {
    let unset = encode_responses(&sample_req("{}", "")).unwrap();
    assert!(unset.get("prompt_cache_key").is_none());

    let set = encode_responses(&sample_req("{}", "").with_prompt_cache_key("session-abc")).unwrap();
    assert_eq!(set["prompt_cache_key"], "session-abc");
}

#[test]
fn reasoning_and_backend_tool_items_persist_raw_and_sanitize_only_wire_copy() {
    let raw_json = r#"{ "type":"reasoning", "id":"rs_1", "encrypted_content":"enc-1", "summary":[{"type":"summary_text","text":"thought"}], "status":"completed", "unknown_future_field":"keep-me" }"#;
    let search_json = r#"{"type":"web_search_call","id":"ws_1","status":"completed","unknown_future_field":"keep-me"}"#;
    let req = ConversationRequest {
        items: vec![
            ConversationItem::user("hi"),
            ConversationItem::Reasoning(ReasoningItem {
                scope: scope(ApiBackend::Responses, "openai", "gpt-test"),
                text: Some("thought".into()),
                encrypted: Some("enc-1".into()),
                id: Some("rs_1".into()),
                raw: Some(raw(raw_json)),
                duration_ms: None,
            }),
            ConversationItem::BackendToolCall(BackendToolCallItem {
                scope: scope(ApiBackend::Responses, "openai", "gpt-test"),
                id: "ws_1".into(),
                name: "web_search_call".into(),
                raw: raw(search_json),
                summary: None,
            }),
            ConversationItem::assistant("done", vec![]),
        ],
        tools: vec![],
        model: "gpt-test".into(),
        provider_scope: scope(ApiBackend::Responses, "openai", "gpt-test"),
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
    let body = encode_responses(&req).unwrap();
    let input = body["input"].as_array().unwrap();
    let reasoning = &input[1];
    assert_eq!(reasoning["type"], "reasoning");
    assert_eq!(reasoning["encrypted_content"], "enc-1");
    assert!(reasoning.get("status").is_none());
    assert_eq!(reasoning["unknown_future_field"], "keep-me");
    assert_eq!(input[2]["type"], "web_search_call");
    assert!(input[2].get("status").is_none());
    assert_eq!(input[2]["unknown_future_field"], "keep-me");

    let persisted = &req.items[1];
    match persisted {
        ConversationItem::Reasoning(r) => {
            assert_eq!(r.raw.as_ref().unwrap().as_json_str(), raw_json)
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn same_backend_different_provider_or_model_is_not_replayed() {
    let foreign_provider = ConversationItem::Reasoning(ReasoningItem {
        scope: scope(ApiBackend::Responses, "other", "model-b"),
        text: Some("secret-provider".into()),
        encrypted: Some("enc-p".into()),
        id: Some("rs_p".into()),
        raw: Some(raw(r#"{"type":"reasoning","encrypted_content":"enc-p"}"#)),
        duration_ms: None,
    });
    let foreign_model = ConversationItem::Reasoning(ReasoningItem {
        scope: scope(ApiBackend::Responses, "openai", "model-a"),
        text: Some("secret-model".into()),
        encrypted: Some("enc-m".into()),
        id: Some("rs_m".into()),
        raw: Some(raw(r#"{"type":"reasoning","encrypted_content":"enc-m"}"#)),
        duration_ms: None,
    });
    let req = ConversationRequest {
        items: vec![
            ConversationItem::user("hi"),
            foreign_provider,
            foreign_model,
            ConversationItem::assistant("kept", vec![]),
        ],
        tools: vec![],
        model: "model-b".into(),
        provider_scope: scope(ApiBackend::Responses, "openai", "model-b"),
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
    let body = encode_responses(&req).unwrap();
    let rendered = body["input"].to_string();
    assert!(!rendered.contains("secret-provider"));
    assert!(!rendered.contains("secret-model"));
    assert!(!rendered.contains("enc-p"));
    assert!(!rendered.contains("enc-m"));
    assert!(rendered.contains("kept"));
}

#[test]
fn empty_id_only_reasoning_is_skipped() {
    let req = ConversationRequest {
        items: vec![
            ConversationItem::user("hi"),
            ConversationItem::Reasoning(ReasoningItem {
                scope: scope(ApiBackend::Responses, "openai", "gpt-test"),
                text: None,
                encrypted: None,
                id: Some("rs_empty".into()),
                raw: None,
                duration_ms: None,
            }),
            ConversationItem::assistant("kept", vec![]),
        ],
        tools: vec![],
        model: "gpt-test".into(),
        provider_scope: scope(ApiBackend::Responses, "openai", "gpt-test"),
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
    let body = encode_responses(&req).unwrap();
    let rendered = body["input"].to_string();
    assert!(!rendered.contains("rs_empty"));
    assert!(rendered.contains("kept"));
}

fn tool_spec() -> ToolSpec {
    ToolSpec {
        name: "read_file".into(),
        description: "Read a file".into(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": { "file_path": { "type": "string" } }
        }),
    }
}

fn named_tool_request() -> ConversationRequest {
    let mut request = ConversationRequest::new(
        scope(ApiBackend::Responses, "test", "approval-model"),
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
    let body = encode_responses(&request).unwrap();
    assert_eq!(
        body["tool_choice"],
        serde_json::json!({"type":"function", "name":"respond_approval"})
    );
    assert_eq!(
        body["tools"],
        serde_json::json!([{"type":"function", "name":"respond_approval", "strict": false, "description":"Return the approval verdict", "parameters":{"type":"object"}}])
    );
    assert_eq!(body["parallel_tool_calls"], false);
}

#[test]
fn named_tool_choice_requires_exactly_one_matching_declaration() {
    let mut request = named_tool_request();
    let matching = request.tools.pop().unwrap();
    let mut different = matching.clone();
    different.name = "other_tool".into();

    for tools in [vec![], vec![different], vec![matching.clone(), matching]] {
        request.tools = tools;
        let error = encode_responses(&request).unwrap_err();
        assert!(matches!(
            error,
            ProviderStateError::InvalidToolChoice {
                reason: "named tool must be declared exactly once"
            }
        ));
    }
}

#[test]
fn tool_choice_none_encodes_as_string_none_when_tools_present() {
    let mut req = ConversationRequest::new(
        scope(ApiBackend::Responses, "test", "gpt-5"),
        vec![ConversationItem::user("hi")],
        vec![tool_spec()],
    );
    req.tool_choice = ToolChoice::None;
    let body = encode_responses(&req).unwrap();
    assert_eq!(body["tool_choice"], "none");
}

#[test]
fn tool_choice_omitted_for_auto_or_empty_tools() {
    let auto = ConversationRequest::new(
        scope(ApiBackend::Responses, "test", "gpt-5"),
        vec![ConversationItem::user("hi")],
        vec![tool_spec()],
    );
    assert_eq!(auto.tool_choice, ToolChoice::Auto);
    let body = encode_responses(&auto).unwrap();
    assert!(body.get("tool_choice").is_none());

    let mut empty_tools = ConversationRequest::new(
        scope(ApiBackend::Responses, "test", "gpt-5"),
        vec![ConversationItem::user("hi")],
        vec![],
    );
    empty_tools.tool_choice = ToolChoice::None;
    let body = encode_responses(&empty_tools).unwrap();
    assert!(body.get("tool_choice").is_none());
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

fn responses_req(items: Vec<ConversationItem>) -> ConversationRequest {
    ConversationRequest::new(scope(ApiBackend::Responses, "test", "gpt-5"), items, vec![])
}

#[test]
fn responses_tool_image_is_input_image() {
    let req = responses_req(vec![
        user_item("look", vec![ImageRef::remote("https://x/i.png").unwrap()]),
        tool_item(
            "call_1",
            "note",
            vec![ImageRef::Url {
                url: "data:image/png;base64,aaaa".into(),
            }],
        ),
        tool_item("call_2", "plain", vec![]),
    ]);
    let body = encode_responses(&req).unwrap();
    let input = body["input"].as_array().unwrap();
    assert_eq!(
        input[0]["content"],
        serde_json::json!([
            {"type": "input_text", "text": "look"},
            {"type": "input_text", "text": "[attached image 1]"},
            {"type": "input_image", "image_url": "https://x/i.png", "detail": "auto"}
        ])
    );
    assert_eq!(input[1]["type"], "function_call_output");
    assert_eq!(input[1]["call_id"], "call_1");
    assert_eq!(
        input[1]["output"],
        serde_json::json!([
            {"type": "input_text", "text": "note"},
            {"type": "input_text", "text": "[tool image 1 from call ID call_1]"},
            {"type": "input_image", "image_url": "data:image/png;base64,aaaa", "detail": "auto"}
        ])
    );
    assert_eq!(input[2]["type"], "function_call_output");
    assert_eq!(input[2]["output"], "plain");

    let empty_user = responses_req(vec![user_item(
        "",
        vec![ImageRef::remote("http://x/j.png").unwrap()],
    )]);
    let empty_user = encode_responses(&empty_user).unwrap();
    assert_eq!(
        empty_user["input"][0]["content"],
        serde_json::json!([
            {"type": "input_text", "text": "[attached image 1]"},
            {"type": "input_image", "image_url": "http://x/j.png", "detail": "auto"}
        ])
    );

    let empty_tool_text = responses_req(vec![tool_item(
        "call_1",
        "",
        vec![ImageRef::Url {
            url: "data:image/jpeg;base64,bbbb".into(),
        }],
    )]);
    let empty_tool_text = encode_responses(&empty_tool_text).unwrap();
    assert_eq!(
        empty_tool_text["input"][0]["output"][0],
        serde_json::json!({"type": "input_text", "text": ""})
    );
    assert_eq!(
        empty_tool_text["input"][0]["output"][2]["image_url"],
        "data:image/jpeg;base64,bbbb"
    );

    let two = responses_req(vec![tool_item(
        "call_1",
        "note",
        vec![
            ImageRef::remote("https://x/i.png").unwrap(),
            ImageRef::remote("https://x/j.png").unwrap(),
        ],
    )]);
    let two = encode_responses(&two).unwrap();
    let output = two["input"][0]["output"].as_array().unwrap();
    assert_eq!(output[1]["text"], "[tool image 1 from call ID call_1]");
    assert_eq!(output[3]["text"], "[tool image 2 from call ID call_1]");

    let path = "/tmp/secret-response.png";
    let err = encode_responses(&responses_req(vec![user_item(
        "look",
        vec![ImageRef::path(path)],
    )]))
    .unwrap_err();
    assert_eq!(err.to_string(), "unsupported image URL");
    assert!(!err.to_string().contains(path));
    let err = encode_responses(&responses_req(vec![tool_item(
        "call_1",
        "note",
        vec![ImageRef::Url {
            url: "file:///tmp/secret-response.png".into(),
        }],
    )]))
    .unwrap_err();
    assert_eq!(err.to_string(), "unsupported image URL");
    assert!(!err.to_string().contains("secret-response"));
}

#[test]
fn reasoning_effort() {
    let body = encode_responses(
        &sample_req("{}", "").with_reasoning(ReasoningRequest::Effort("xhigh".into())),
    )
    .unwrap();
    assert_eq!(body["reasoning"]["effort"], "xhigh");

    let none = encode_responses(
        &sample_req("{}", "").with_reasoning(ReasoningRequest::Effort("none".into())),
    )
    .unwrap();
    assert_eq!(none["reasoning"]["effort"], "none");

    for reasoning in [
        ReasoningRequest::Omit,
        ReasoningRequest::MessagesAdaptive {
            effort: "xhigh".into(),
        },
        ReasoningRequest::MessagesDisabled,
    ] {
        let body = encode_responses(&sample_req("{}", "").with_reasoning(reasoning)).unwrap();
        assert!(
            body.get("reasoning").is_none(),
            "responses must omit reasoning: {body}"
        );
    }
}

#[test]
fn function_call_replays_call_id_and_fc_item_id() {
    let req = ConversationRequest::new(
        scope(ApiBackend::Responses, "openai", "gpt-test"),
        reasoning_tool_history(scope(ApiBackend::Responses, "openai", "gpt-test")),
        vec![],
    );
    let body = encode_responses(&req).unwrap();
    let input = body["input"].as_array().unwrap();
    let call = input
        .iter()
        .find(|item| item["type"] == "function_call")
        .unwrap();
    assert_eq!(call["call_id"], "c1");
    assert_eq!(call["id"], "fc_abc");
    let output = input
        .iter()
        .find(|item| item["type"] == "function_call_output")
        .unwrap();
    assert_eq!(output["call_id"], "c1");
    assert!(!body.to_string().contains("c1|fc_abc"));

    let plain = ConversationRequest::new(
        scope(ApiBackend::Responses, "openai", "gpt-test"),
        vec![ConversationItem::assistant(
            "",
            vec![ToolCall {
                id: "c1|msg_1".into(),
                name: "read_file".into(),
                arguments: "{}".into(),
            }],
        )],
        vec![],
    );
    let plain = encode_responses(&plain).unwrap();
    let call = plain["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["type"] == "function_call")
        .unwrap();
    assert_eq!(call["call_id"], "c1|msg_1");
    assert!(call.get("id").is_none());
}

fn reasoning_tool_history(source_scope: ProviderScope) -> Vec<ConversationItem> {
    vec![
        ConversationItem::user("read a.rs"),
        ConversationItem::Reasoning(ReasoningItem {
            scope: source_scope,
            text: Some("thought".into()),
            encrypted: Some("enc-1".into()),
            id: Some("rs_1".into()),
            raw: Some(raw(
                r#"{"type":"reasoning","id":"rs_1","encrypted_content":"enc-1","summary":[]}"#,
            )),
            duration_ms: None,
        }),
        ConversationItem::assistant(
            "working",
            vec![ToolCall {
                id: "c1|fc_abc".into(),
                name: "read_file".into(),
                arguments: r#"{"file_path":"a.rs"}"#.into(),
            }],
        ),
        ConversationItem::tool_result("c1|fc_abc", "ok"),
    ]
}

#[test]
fn function_call_omits_fc_item_id_after_scope_change() {
    let target = scope(ApiBackend::Responses, "openai", "model-b");
    for source in [
        scope(ApiBackend::Responses, "openai", "model-a"),
        scope(ApiBackend::Responses, "other", "model-b"),
        scope(ApiBackend::Messages, "openai", "model-b"),
    ] {
        let req = ConversationRequest::new(target.clone(), reasoning_tool_history(source), vec![]);
        let body = encode_responses(&req).unwrap();
        let input = body["input"].as_array().unwrap();
        assert!(!input.iter().any(|item| item["type"] == "reasoning"));
        let call = input
            .iter()
            .find(|item| item["type"] == "function_call")
            .unwrap();
        assert_eq!(call["call_id"], "c1");
        assert!(call.get("id").is_none(), "{call}");
        assert_eq!(call["name"], "read_file");
        assert_eq!(call["arguments"], r#"{"file_path":"a.rs"}"#);
        let output = input
            .iter()
            .find(|item| item["type"] == "function_call_output")
            .unwrap();
        assert_eq!(output["call_id"], "c1");
        assert_eq!(output["output"], "ok");
        assert!(
            matches!(&req.items[1], ConversationItem::Reasoning(r) if r.id.as_deref() == Some("rs_1"))
        );
    }
}

#[test]
fn function_call_omits_fc_item_id_without_original_reasoning() {
    let target = scope(ApiBackend::Responses, "openai", "gpt-test");
    for reasoning in [None, Some(""), Some("display-only thought")] {
        let mut items = reasoning_tool_history(target.clone());
        if let Some(text) = reasoning {
            let ConversationItem::Reasoning(r) = &mut items[1] else {
                unreachable!()
            };
            r.text = Some(text.into());
            r.encrypted = None;
            r.id = None;
            r.raw = None;
        } else {
            items.remove(1);
        }
        let body =
            encode_responses(&ConversationRequest::new(target.clone(), items, vec![])).unwrap();
        let input = body["input"].as_array().unwrap();
        let call = input
            .iter()
            .find(|item| item["type"] == "function_call")
            .unwrap();
        assert_eq!(call["call_id"], "c1");
        assert!(call.get("id").is_none(), "{call}");
        let output = input
            .iter()
            .find(|item| item["type"] == "function_call_output")
            .unwrap();
        assert_eq!(output["call_id"], "c1");
    }
}

#[test]
fn function_call_does_not_reuse_reasoning_from_a_previous_response() {
    let target = scope(ApiBackend::Responses, "openai", "gpt-test");
    for next_user_turn in [false, true] {
        let mut items = reasoning_tool_history(target.clone());
        if next_user_turn {
            items.push(ConversationItem::user("read b.rs"));
        }
        items.push(ConversationItem::assistant(
            "",
            vec![ToolCall {
                id: "c2|fc_second".into(),
                name: "read_file".into(),
                arguments: "{}".into(),
            }],
        ));
        items.push(ConversationItem::tool_result("c2|fc_second", "ok"));
        let body =
            encode_responses(&ConversationRequest::new(target.clone(), items, vec![])).unwrap();
        let calls: Vec<_> = body["input"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|item| item["type"] == "function_call")
            .collect();
        assert_eq!(calls[0]["id"], "fc_abc");
        assert_eq!(calls[1]["call_id"], "c2");
        assert!(calls[1].get("id").is_none(), "{}", calls[1]);
    }
}

#[test]
fn parallel_tool_calls_encoded_only_when_set_and_tools_active() {
    let mut req = sample_req("{}", "").with_parallel_tool_calls(true);
    let body = encode_responses(&req).unwrap();
    assert_eq!(body["parallel_tool_calls"], serde_json::json!(true));

    req.parallel_tool_calls = Some(false);
    let body = encode_responses(&req).unwrap();
    assert_eq!(body["parallel_tool_calls"], serde_json::json!(false));

    req.tool_choice = ToolChoice::None;
    let body = encode_responses(&req).unwrap();
    assert!(body.get("parallel_tool_calls").is_none());
}

#[test]
fn assistant_phase_encodes_on_responses_and_deserializes_legacy_without_phase() {
    let legacy: ConversationItem =
        serde_json::from_str(r#"{"type":"assistant","content":"legacy"}"#).unwrap();
    assert!(matches!(legacy, ConversationItem::Assistant(ref a) if a.phase.is_none()));

    let target = scope(ApiBackend::Responses, "openai", "gpt-test");
    let items = vec![
        ConversationItem::user("go"),
        ConversationItem::assistant_with_phase(
            "Scanning...",
            vec![],
            Some(AssistantPhase::Commentary),
        ),
        ConversationItem::assistant_with_phase("Done.", vec![], Some(AssistantPhase::FinalAnswer)),
    ];
    let body = encode_responses(&ConversationRequest::new(target, items, vec![])).unwrap();
    let assistant_msgs: Vec<_> = body["input"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|v| v["type"] == "message" && v["role"] == "assistant")
        .collect();
    assert_eq!(assistant_msgs.len(), 2);
    assert_eq!(assistant_msgs[0]["phase"], "commentary");
    assert_eq!(assistant_msgs[1]["phase"], "final_answer");
}

#[test]
fn assistant_phase_preserves_unknown_roundtrip_and_omits_unknown_on_wire() {
    let custom: ConversationItem =
        serde_json::from_str(r#"{"type":"assistant","content":"draft","phase":"planning_step"}"#)
            .unwrap();
    assert!(matches!(
        custom,
        ConversationItem::Assistant(ref a)
            if a.phase == Some(AssistantPhase::Other("planning_step".into()))
    ));
    let serialized = serde_json::to_value(&custom).unwrap();
    assert_eq!(serialized["phase"], "planning_step");
    assert!(serde_json::from_str::<ConversationItem>(
        r#"{"type":"assistant","content":"bad","phase":"   "}"#
    )
    .is_err());
    assert_eq!(AssistantPhase::parse(""), None);
    assert_eq!(AssistantPhase::parse(" \t "), None);

    let target = scope(ApiBackend::Responses, "openai", "gpt-test");
    let body = encode_responses(&ConversationRequest::new(
        target,
        vec![ConversationItem::user("go"), custom],
        vec![],
    ))
    .unwrap();
    let assistant_msgs: Vec<_> = body["input"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|v| v["type"] == "message" && v["role"] == "assistant")
        .collect();
    assert_eq!(assistant_msgs.len(), 1);
    assert!(assistant_msgs[0].get("phase").is_none());
}

#[test]
fn assistant_phase_replay_is_gated_by_matching_route_and_model() {
    // Same route/model replays known phase.
    let same_route = vec![
        ConversationItem::Route(RouteItem {
            provider: "codex".into(),
            model: "gpt-5".into(),
            thinking: None,
        }),
        ConversationItem::user("go"),
        ConversationItem::assistant_with_phase(
            "Scanning...",
            vec![],
            Some(AssistantPhase::Commentary),
        ),
    ];
    let body = encode_responses(&ConversationRequest::new(
        scope(ApiBackend::Responses, "https://api.openai.com/v1", "gpt-5"),
        same_route,
        vec![],
    ))
    .unwrap();
    let msg = body["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["type"] == "message" && v["role"] == "assistant")
        .unwrap();
    assert_eq!(msg["phase"], "commentary");

    // Switching to another Responses provider with the same model omits prior route's phase.
    let switched_provider = vec![
        ConversationItem::Route(RouteItem {
            provider: "codex".into(),
            model: "gpt-5".into(),
            thinking: None,
        }),
        ConversationItem::user("go"),
        ConversationItem::assistant_with_phase(
            "Scanning...",
            vec![],
            Some(AssistantPhase::Commentary),
        ),
        ConversationItem::Route(RouteItem {
            provider: "other-gateway".into(),
            model: "gpt-5".into(),
            thinking: None,
        }),
        ConversationItem::user("continue"),
    ];
    let body = encode_responses(&ConversationRequest::new(
        scope(ApiBackend::Responses, "https://other.example/v1", "gpt-5"),
        switched_provider,
        vec![],
    ))
    .unwrap();
    let msg = body["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["type"] == "message" && v["role"] == "assistant")
        .unwrap();
    assert!(msg.get("phase").is_none());

    // Pre-route compacted assistant followed by a new route omits phase.
    let pre_route_compacted = vec![
        ConversationItem::user("go"),
        ConversationItem::assistant_with_phase(
            "Before switch",
            vec![],
            Some(AssistantPhase::PartialAnswer),
        ),
        ConversationItem::Route(RouteItem {
            provider: "other-gateway".into(),
            model: "gpt-5".into(),
            thinking: None,
        }),
        ConversationItem::user("continue"),
    ];
    let body = encode_responses(&ConversationRequest::new(
        scope(ApiBackend::Responses, "https://other.example/v1", "gpt-5"),
        pre_route_compacted,
        vec![],
    ))
    .unwrap();
    let msg = body["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["type"] == "message" && v["role"] == "assistant")
        .unwrap();
    assert!(msg.get("phase").is_none());

    // Request model mismatch against last route (e.g. aux model) omits phase.
    let aux_mismatch = vec![
        ConversationItem::Route(RouteItem {
            provider: "codex".into(),
            model: "gpt-5".into(),
            thinking: None,
        }),
        ConversationItem::user("go"),
        ConversationItem::assistant_with_phase(
            "Scanning...",
            vec![],
            Some(AssistantPhase::Commentary),
        ),
    ];
    let body = encode_responses(&ConversationRequest::new(
        scope(
            ApiBackend::Responses,
            "https://api.openai.com/v1",
            "gpt-5-mini",
        ),
        aux_mismatch,
        vec![],
    ))
    .unwrap();
    let msg = body["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["type"] == "message" && v["role"] == "assistant")
        .unwrap();
    assert!(msg.get("phase").is_none());

    // Switch A -> B -> A replays only A's assistant phase.
    let roundtrip_route = vec![
        ConversationItem::Route(RouteItem {
            provider: "codex".into(),
            model: "gpt-5".into(),
            thinking: None,
        }),
        ConversationItem::assistant_with_phase("From A", vec![], Some(AssistantPhase::Commentary)),
        ConversationItem::Route(RouteItem {
            provider: "other".into(),
            model: "gpt-5".into(),
            thinking: None,
        }),
        ConversationItem::assistant_with_phase("From B", vec![], Some(AssistantPhase::Commentary)),
        ConversationItem::Route(RouteItem {
            provider: "codex".into(),
            model: "gpt-5".into(),
            thinking: None,
        }),
    ];
    let body = encode_responses(&ConversationRequest::new(
        scope(ApiBackend::Responses, "https://api.openai.com/v1", "gpt-5"),
        roundtrip_route,
        vec![],
    ))
    .unwrap();
    let assistant_msgs: Vec<_> = body["input"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|v| v["type"] == "message" && v["role"] == "assistant")
        .collect();
    assert_eq!(assistant_msgs.len(), 2);
    assert_eq!(assistant_msgs[0]["phase"], "commentary");
    assert!(assistant_msgs[1].get("phase").is_none());
}

#[test]
fn conversation_response_answer_text_excludes_only_commentary() {
    let response = ConversationResponse::with_items(vec![
        ConversationItem::assistant_with_phase(
            "Scanning...",
            vec![],
            Some(AssistantPhase::Commentary),
        ),
        ConversationItem::assistant_with_phase(
            "Part 1. ",
            vec![],
            Some(AssistantPhase::PartialAnswer),
        ),
        ConversationItem::assistant_with_phase(
            "Custom. ",
            vec![],
            Some(AssistantPhase::Other("draft".into())),
        ),
        ConversationItem::assistant("Done.", vec![]),
    ]);
    assert_eq!(response.text(), "Scanning...Part 1. Custom. Done.");
    assert_eq!(response.answer_text(), "Part 1. Custom. Done.");
}

#[test]
fn final_answer_uses_one_authoritative_channel_and_preserves_formatting() {
    use AssistantPhase::*;
    let row = |s: &str, p| ConversationItem::assistant_with_phase(s, vec![], p);
    let answer = |rows| ConversationResponse::with_items(rows).final_answer_text();
    assert_eq!(
        answer(vec![row(" one", None), row(" two\n", None)]).as_deref(),
        Some(" one two\n")
    );
    let mixed = vec![
        row("preview", None),
        row("draft", Some(PartialAnswer)),
        row("??", Some(Other("future".into()))),
        row("only", Some(FinalAnswer)),
        row("ignore", Some(Commentary)),
        row(" final", Some(FinalAnswer)),
        row("unphased", None),
    ];
    assert_eq!(answer(mixed).as_deref(), Some("only final"));
    assert!(answer(vec![
        row("old", Some(FinalAnswer)),
        row("draft", Some(PartialAnswer))
    ])
    .is_none());
    assert!(answer(vec![row("draft", None), row("", Some(FinalAnswer))]).is_none());
    assert_eq!(
        answer(vec![row("draft", Some(PartialAnswer)), row("done", None)]).as_deref(),
        Some("done")
    );
    let future =
        ConversationResponse::with_items(vec![row("visible", Some(Other("future".into())))]);
    assert!(future.final_answer_text().is_none());
    assert_eq!(
        future.assistant_answer(),
        Some(AssistantAnswer::Unclassified("visible".into()))
    );
    assert!(answer(vec![row("  <tool_call>  ", None)]).is_none());
}

#[test]
fn stop_reason_pause_turn_serializes_as_snake_case() {
    let encoded = serde_json::to_string(&StopReason::PauseTurn).unwrap();
    assert_eq!(encoded, r#""pause_turn""#);
    assert_eq!(
        serde_json::from_str::<StopReason>(&encoded).unwrap(),
        StopReason::PauseTurn
    );
}

#[test]
fn function_call_after_paused_toolless_assistant_does_not_borrow_prior_reasoning() {
    let target = scope(ApiBackend::Responses, "openai", "gpt-test");
    let items = vec![
        ConversationItem::user("scan"),
        ConversationItem::Reasoning(ReasoningItem {
            scope: target.clone(),
            text: Some("plan".into()),
            encrypted: Some("enc-1".into()),
            id: Some("rs_1".into()),
            raw: Some(raw(
                r#"{"type":"reasoning","id":"rs_1","encrypted_content":"enc-1","summary":[]}"#,
            )),
            duration_ms: None,
        }),
        ConversationItem::assistant_with_phase(
            "Scanning...",
            vec![],
            Some(AssistantPhase::Commentary),
        ),
        ConversationItem::assistant(
            "",
            vec![ToolCall {
                id: "c2|fc_next".into(),
                name: "read_file".into(),
                arguments: "{}".into(),
            }],
        ),
    ];
    let body = encode_responses(&ConversationRequest::new(target, items, vec![])).unwrap();
    let call = body["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["type"] == "function_call")
        .unwrap();
    assert_eq!(call["call_id"], "c2");
    assert!(
        call.get("id").is_none(),
        "must not borrow rs_1 across pause_turn: {call}"
    );
}

#[test]
fn legacy_function_call_requires_adjacent_reasoning_for_item_id_replay() {
    let target = scope(ApiBackend::Responses, "openai", "gpt-test");
    let mut items = reasoning_tool_history(target.clone());
    items.insert(
        2,
        ConversationItem::SessionMeta(SessionMetaItem {
            title: Some("renamed".into()),
            manual: true,
            creation_source: None,
        }),
    );
    let encode_call = |items| {
        let request = ConversationRequest::new(target.clone(), items, vec![]);
        let body = encode_responses(&request).unwrap();
        body["input"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["type"] == "function_call")
            .unwrap()
            .clone()
    };
    assert_eq!(encode_call(items.clone())["id"], "fc_abc");
    items.insert(
        2,
        ConversationItem::BackendToolCall(BackendToolCallItem {
            scope: target.clone(),
            id: "ws_1".into(),
            name: "web_search_call".into(),
            raw: raw(r#"{"type":"web_search_call","id":"ws_1","status":"completed"}"#),
            summary: None,
        }),
    );
    let call = encode_call(items);
    assert_eq!(call["call_id"], "c1");
    assert!(call.get("id").is_none());
}

#[test]
fn responses_encodes_temperature_when_set() {
    let unset = encode_responses(&sample_req("{}", "")).unwrap();
    assert!(unset.get("temperature").is_none());

    let set = encode_responses(&sample_req("{}", "").with_temperature(Temperature::ZERO)).unwrap();
    assert_eq!(set["temperature"], serde_json::json!(0.0));

    let mut off_reasoning = sample_req("{}", "").with_temperature(Temperature::ZERO);
    off_reasoning.reasoning = ReasoningRequest::Effort("none".into());
    let encoded_off = encode_responses(&off_reasoning).unwrap();
    assert_eq!(encoded_off["temperature"], serde_json::json!(0.0));

    let mut active_reasoning = sample_req("{}", "").with_temperature(Temperature::ZERO);
    active_reasoning.reasoning = ReasoningRequest::Effort("low".into());
    let encoded_active = encode_responses(&active_reasoning).unwrap();
    assert!(encoded_active.get("temperature").is_none());
    assert_eq!(encoded_active["reasoning"]["effort"], "low");
}

fn pc_wire_options(
    mode: PromptCacheMode,
    breakpoint: PromptCacheBreakpoint,
) -> PromptCacheWireOptions {
    PromptCacheWireOptions {
        enabled: true,
        send_prompt_cache_key: true,
        apply_messages_cache_control: false,
        openai_breakpoints: Some(OpenAiPromptCacheOptions {
            mode,
            ttl: PromptCacheTtl::Minutes30,
            breakpoint,
        }),
    }
}

#[test]
fn pc_wire_responses_boundaries() {
    use serde_json::json;

    for images in [
        vec![],
        vec![ImageRef::remote("https://x/tool.png").unwrap()],
    ] {
        let mut req = sample_req("{}", "checking").with_prompt_cache_key("session-abc");
        req.items[1] = user_item(
            "read a.rs",
            vec![ImageRef::remote("https://x/user.png").unwrap()],
        );
        let ConversationItem::Assistant(assistant) = &mut req.items[2] else {
            panic!("expected assistant tool calls");
        };
        assistant.tool_calls.push(ToolCall {
            id: "c2".into(),
            name: "read_file".into(),
            arguments: "{}".into(),
        });
        req.items.push(tool_item("c2", "last result", images));
        let baseline = encode_responses(&req).unwrap();
        assert_eq!(baseline["prompt_cache_key"], "session-abc");
        assert!(baseline.get("prompt_cache_options").is_none());

        req.prompt_cache_options = Some(pc_wire_options(
            PromptCacheMode::Explicit,
            PromptCacheBreakpoint::Auto,
        ));
        req.prompt_cache_session_id = Some("http-only".into());
        let body = encode_responses(&req).unwrap();
        assert_eq!(body["instructions"], baseline["instructions"]);
        assert_eq!(body["input"][4], baseline["input"][4]);
        assert_eq!(body["input"][5]["call_id"], baseline["input"][5]["call_id"]);
        let marker = json!({"mode": "explicit"});
        let user_parts = body["input"][0]["content"].as_array().unwrap();
        assert_eq!(
            user_parts.last().unwrap()["prompt_cache_breakpoint"],
            marker
        );
        let output_parts = body["input"][5]["output"].as_array().unwrap();
        assert_eq!(
            output_parts.last().unwrap()["prompt_cache_breakpoint"],
            marker
        );

        let mut expected = baseline.clone();
        expected["prompt_cache_options"] = json!({"mode": "explicit", "ttl": "30m"});
        expected["input"][0]["content"][2]["prompt_cache_breakpoint"] = marker.clone();
        if let Some(parts) = expected["input"][5]["output"].as_array_mut() {
            parts[2]["prompt_cache_breakpoint"] = marker;
        } else {
            expected["input"][5]["output"] = json!([
                {"type": "input_text", "text": "last result", "prompt_cache_breakpoint": marker}
            ]);
        }
        assert_eq!(body, expected);
        assert!(body.get("prompt_cache_session_id").is_none());
    }
}

#[test]
fn pc_wire_responses_options_and_dto() {
    use serde_json::json;

    let mut req = sample_req("{}", "").with_prompt_cache_key(" a b ");
    let baseline = encode_responses(&req).unwrap();
    assert_eq!(
        baseline["prompt_cache_key"],
        "pc_c8687a08aa5d6ed2044328fa6a697ab8"
    );
    let bare_mismatched_scope = ConversationRequest {
        provider_scope: scope(ApiBackend::ChatCompletions, "test", "gpt-5"),
        ..req.clone()
    };
    assert!(encode_responses(&bare_mismatched_scope)
        .unwrap()
        .get("prompt_cache_key")
        .is_none());

    req.prompt_cache_session_id = Some("header-only".into());

    for (mode, breakpoint, mode_wire) in [
        (
            PromptCacheMode::Implicit,
            PromptCacheBreakpoint::Auto,
            "implicit",
        ),
        (
            PromptCacheMode::Explicit,
            PromptCacheBreakpoint::None,
            "explicit",
        ),
    ] {
        let mut options = pc_wire_options(mode, breakpoint);
        options.openai_breakpoints.as_mut().unwrap().ttl = PromptCacheTtl::Hours12;
        req.prompt_cache_options = Some(options);
        let mut expected = baseline.clone();
        expected["prompt_cache_options"] = json!({"mode": mode_wire, "ttl": "12h"});
        assert_eq!(encode_responses(&req).unwrap(), expected);
    }

    let mut dto = serde_json::to_value(&req).unwrap();
    assert_eq!(dto["prompt_cache_key"], " a b ");
    assert!(dto.get("prompt_cache_options").is_none());
    assert!(dto.get("prompt_cache_session_id").is_none());
    dto["prompt_cache_options"] = json!({"enabled": true});
    dto["prompt_cache_session_id"] = json!("should not load");
    let restored: ConversationRequest = serde_json::from_value(dto).unwrap();
    assert_eq!(restored.prompt_cache_key.as_deref(), Some(" a b "));
    assert_eq!(restored.prompt_cache_session_id, None);
    assert_eq!(restored.prompt_cache_options, None);
    assert_eq!(encode_responses(&restored).unwrap(), baseline);

    req.prompt_cache_options.as_mut().unwrap().enabled = false;
    let body = encode_responses(&req).unwrap();
    assert!(body.get("prompt_cache_options").is_none());
    assert!(body.get("prompt_cache_key").is_none());
    assert_eq!(body["input"], baseline["input"]);

    req.prompt_cache_options.as_mut().unwrap().enabled = true;
    req.prompt_cache_options
        .as_mut()
        .unwrap()
        .send_prompt_cache_key = false;
    let body = encode_responses(&req).unwrap();
    assert!(body.get("prompt_cache_key").is_none());
    assert_eq!(body["prompt_cache_options"]["mode"], "explicit");

    req.prompt_cache_options
        .as_mut()
        .unwrap()
        .send_prompt_cache_key = true;
    req.prompt_cache_key = Some(" \t\n ".into());
    assert!(encode_responses(&req)
        .unwrap()
        .get("prompt_cache_key")
        .is_none());
}

fn cache_turn(label: &str, images: Vec<ImageRef>) -> [ConversationItem; 3] {
    [
        ConversationItem::user(format!("ask {label}")),
        ConversationItem::assistant(
            format!("work {label}"),
            vec![ToolCall {
                id: format!("call_{label}"),
                name: "read_file".into(),
                arguments: "{}".into(),
            }],
        ),
        tool_item(&format!("call_{label}"), &format!("result {label}"), images),
    ]
}

#[test]
fn pc_wire_stable_prefix_across_fork() {
    use protocol::conversation::chat_completions::encode_chat_completions;
    use serde_json::{json, Value};

    type Encode = fn(&ConversationRequest) -> std::result::Result<Value, ProviderStateError>;
    // Keep the image-trust instruction already present in the shared Chat prefix.
    let mut shared = vec![ConversationItem::system(
        "long shared instructions\n".repeat(100),
    )];
    shared.extend(cache_turn(
        "shared",
        vec![ImageRef::remote("https://x/shared.png").unwrap()],
    ));

    for (backend, encode, history, role_field, tool_role, output_field, call_id_field) in [
        (
            ApiBackend::Responses,
            encode_responses as Encode,
            "input",
            "type",
            "function_call_output",
            "output",
            "call_id",
        ),
        (
            ApiBackend::ChatCompletions,
            encode_chat_completions as Encode,
            "messages",
            "role",
            "tool",
            "content",
            "tool_call_id",
        ),
    ] {
        let mut first = sample_req("{}", "");
        first.provider_scope = scope(backend, "test", "gpt-5");
        first.items = shared.clone();
        first.prompt_cache_options = Some(pc_wire_options(
            PromptCacheMode::Explicit,
            PromptCacheBreakpoint::Auto,
        ));
        let first_body = encode(&first).unwrap();
        let shared_wire = first_body[history].as_array().unwrap();
        assert_eq!(
            shared_wire[0]["content"][0]["prompt_cache_breakpoint"],
            json!({"mode": "explicit"})
        );

        let mut continued = first.clone();
        for label in ["one", "two", "three", "four", "five"] {
            continued.items.extend(cache_turn(label, vec![]));
        }
        let mut fork = first;
        for label in ["fork", "branch"] {
            fork.items.extend(cache_turn(label, vec![]));
        }
        for (request, expected_ids) in [
            (
                continued,
                vec![
                    "call_one",
                    "call_two",
                    "call_three",
                    "call_four",
                    "call_five",
                ],
            ),
            (fork, vec!["call_fork", "call_branch"]),
        ] {
            let body = encode(&request).unwrap();
            let wire = body[history].as_array().unwrap();
            assert_eq!(body["instructions"], first_body["instructions"]);
            assert_eq!(body["tools"], first_body["tools"]);
            assert_eq!(&wire[..shared_wire.len()], shared_wire);
            let suffix: Vec<_> = wire[shared_wire.len()..]
                .iter()
                .filter(|item| item[role_field] == tool_role)
                .collect();
            assert_eq!(suffix.len(), expected_ids.len());
            for (item, id) in suffix.into_iter().zip(expected_ids) {
                assert_eq!(item[call_id_field], id);
                assert_eq!(
                    item[output_field][0]["prompt_cache_breakpoint"],
                    json!({"mode": "explicit"})
                );
            }
            let marked = body
                .to_string()
                .matches("\"prompt_cache_breakpoint\"")
                .count();
            assert!(marked > 4, "earlier eligible boundaries must stay marked");
        }
    }
}
