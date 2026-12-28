use std::time::Duration;

use protocol::conversation::responses::encode_responses;
use protocol::{
    normalize_notices, ApiBackend, AssistantPhase, AuthScheme, BackgroundTaskNoticeEntry,
    BackgroundTaskNoticeItem, BackgroundTaskNoticeStatus, ConversationItem, ConversationRequest,
    ProviderScope, StopReason, UsageCompleteness, MAX_PROVIDER_ITEM_BYTES,
    MAX_PROVIDER_STATE_PER_RESPONSE_BYTES,
};
use sampler::{
    derive_provider_scope, ResponsesAccumulator, SamplerConfig, SamplerHandle, SamplingError,
    SamplingEvent,
};
use tokio::time::timeout;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn cfg(server: &MockServer) -> SamplerConfig {
    SamplerConfig {
        base_url: server.uri(),
        api_key: Some("test-key".into()),
        model: "gpt-5".into(),
        api_backend: ApiBackend::Responses,
        auth_scheme: AuthScheme::Bearer,
        headers: Vec::new(),
        header_values: Default::default(),
        command_cwd: None,
        query_params: Vec::new(),
        context_window: 256_000,
        context_window_overridden: true,
        max_completion_tokens: 8_192,
        max_completion_tokens_overridden: true,
        parallel_tool_calls: None,
        parallel_tool_calls_overridden: false,
        auto_compact_threshold_percent: 85,
        model_discovery: false,
        models_url: None,
        models_inherit_request_config: false,
        prompt_cache: Default::default(),
        prompt_cache_overrides: Default::default(),
        include_stream_options: true,
        accepts_images: true,
        generation: 0,
        provider_scope: derive_provider_scope(ApiBackend::Responses, None, "gpt-5", &server.uri())
            .unwrap(),
    }
}

fn req() -> ConversationRequest {
    ConversationRequest::new(
        ProviderScope::new(ApiBackend::Responses, "test", "gpt-5"),
        vec![protocol::ConversationItem::user("hi")],
        vec![],
    )
}

fn sse_events(events: &[(&str, &str)]) -> String {
    let mut out = String::new();
    for (event, data) in events {
        out.push_str("event: ");
        out.push_str(event);
        out.push('\n');
        out.push_str("data: ");
        out.push_str(data);
        out.push_str("\n\n");
    }
    out
}

async fn collect_until_terminal(
    rx: &mut tokio::sync::broadcast::Receiver<SamplingEvent>,
) -> Vec<SamplingEvent> {
    let mut out = Vec::new();
    loop {
        let ev = timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap();
        let done = matches!(
            ev,
            SamplingEvent::Completed { .. } | SamplingEvent::Error { .. }
        );
        out.push(ev);
        if done {
            break;
        }
    }
    out
}

#[tokio::test]
async fn streams_text_deltas_then_completed() {
    let server = MockServer::start().await;
    let body = sse_events(&[
        (
            "response.output_text.delta",
            r#"{"type":"response.output_text.delta","delta":"Hi"}"#,
        ),
        (
            "response.completed",
            r#"{"type":"response.completed","response":{"usage":{"input_tokens":60,"output_tokens":4}}}"#,
        ),
    ]);
    Mock::given(method("POST"))
        .and(path("/responses"))
        .and(header("authorization", "Bearer test-key"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(body),
        )
        .mount(&server)
        .await;

    let handle = SamplerHandle::spawn(cfg(&server));
    let mut rx = handle.subscribe();
    handle.submit("r1".into(), req());
    let evs = collect_until_terminal(&mut rx).await;
    let texts: Vec<_> = evs
        .iter()
        .filter_map(|e| match e {
            SamplingEvent::TextDelta { request_id, text } => {
                Some((request_id.as_str(), text.as_str()))
            }
            _ => None,
        })
        .collect();
    assert_eq!(texts, vec![("r1", "Hi")]);
    match evs.last() {
        Some(SamplingEvent::Completed {
            request_id,
            response,
        }) => {
            assert_eq!(request_id, "r1");
            assert_eq!(response.text(), "Hi");
            assert!(response.tool_calls().is_empty());
            assert_eq!(response.usage.as_ref().unwrap().input_tokens, Some(60));
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn refuses_output_budget_below_the_responses_minimum() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&server)
        .await;

    let mut config = cfg(&server);
    config.context_window = 4_096;
    config.max_completion_tokens = 8_192;
    let handle = SamplerHandle::spawn(config);
    let mut rx = handle.subscribe();
    let mut request = req();
    // 12260 ASCII bytes estimate to 3065 tokens: (12260 + 3) / 4 = 3065.
    // 4096 - 3065 - 1024 = 7, which Responses rejects.
    request.items = vec![ConversationItem::user("x".repeat(12_260))];
    handle.submit("short-budget".into(), request);
    let events = collect_until_terminal(&mut rx).await;
    match events.last() {
        Some(SamplingEvent::Error { request_id, error }) => {
            assert_eq!(request_id, "short-budget");
            assert!(error.is_context_overflow_hint(), "{error}");
            assert_eq!(
                error,
                &SamplingError::OutputBudget {
                    available: 7,
                    minimum: 16,
                    backend: ApiBackend::Responses,
                }
            );
        }
        other => panic!("{other:?}"),
    }
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn incomplete_max_output_tokens_completes() {
    let server = MockServer::start().await;
    let body = sse_events(&[(
        "response.incomplete",
        r#"{"type":"response.incomplete","response":{"incomplete_details":{"reason":"max_output_tokens"}}}"#,
    )]);
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(body),
        )
        .mount(&server)
        .await;
    let handle = SamplerHandle::spawn(cfg(&server));
    let mut rx = handle.subscribe();
    handle.submit("max-output".into(), req());
    let events = collect_until_terminal(&mut rx).await;
    match events.last() {
        Some(SamplingEvent::Completed { response, .. }) => {
            assert_eq!(response.stop_reason, Some(StopReason::MaxTokens));
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn incomplete_content_filter_is_provider_error() {
    let server = MockServer::start().await;
    let body = sse_events(&[(
        "response.incomplete",
        r#"{"type":"response.incomplete","response":{"incomplete_details":{"reason":"content_filter"}}}"#,
    )]);
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(body),
        )
        .mount(&server)
        .await;
    let handle = SamplerHandle::spawn(cfg(&server));
    let mut rx = handle.subscribe();
    handle.submit("unknown-incomplete".into(), req());
    let events = collect_until_terminal(&mut rx).await;
    match events.last() {
        Some(SamplingEvent::Error { error, .. }) => {
            let message = error.to_string();
            assert!(message.contains("content_filter"), "{message}");
            assert!(!matches!(error, SamplingError::MaxTokensTruncation));
            assert!(!error.is_context_overflow_hint(), "{message}");
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn responses_error_event_is_overflow() {
    let server = MockServer::start().await;
    let body = sse_events(&[(
        "error",
        r#"{"type":"error","error":{"type":"invalid_request_error","message":"prompt is too long"}}"#,
    )]);
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(body),
        )
        .expect(1)
        .mount(&server)
        .await;
    let handle = SamplerHandle::spawn(cfg(&server));
    let mut rx = handle.subscribe();
    handle.submit("responses-error".into(), req());
    let events = collect_until_terminal(&mut rx).await;
    assert!(events
        .iter()
        .all(|event| !matches!(event, SamplingEvent::Retrying { .. })));
    match events.last() {
        Some(SamplingEvent::Error { error, .. }) => {
            assert!(error.is_context_overflow_hint(), "{error}");
            assert!(error.to_string().contains("prompt is too long"), "{error}");
            assert!(!error.to_string().contains("stream ended"), "{error}");
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn responses_failed_event_is_overflow() {
    let server = MockServer::start().await;
    let body = sse_events(&[(
        "response.failed",
        r#"{"type":"response.failed","response":{"error":{"code":"server_error","message":"prompt is too long"}}}"#,
    )]);
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(body),
        )
        .expect(1)
        .mount(&server)
        .await;
    let handle = SamplerHandle::spawn(cfg(&server));
    let mut rx = handle.subscribe();
    handle.submit("responses-failed".into(), req());
    let events = collect_until_terminal(&mut rx).await;
    match events.last() {
        Some(SamplingEvent::Error { error, .. }) => {
            assert!(error.is_context_overflow_hint(), "{error}");
            assert!(error.to_string().contains("prompt is too long"), "{error}");
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn incomplete_with_tool_call_keeps_max_tokens() {
    let server = MockServer::start().await;
    let body = sse_events(&[
        (
            "response.output_item.added",
            r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","call_id":"c1","name":"read_file","arguments":""}}"#,
        ),
        (
            "response.function_call_arguments.delta",
            r#"{"type":"response.function_call_arguments.delta","output_index":0,"delta":"{\"target"}"#,
        ),
        (
            "response.incomplete",
            r#"{"type":"response.incomplete","response":{"incomplete_details":{"reason":"max_output_tokens"},"usage":{"input_tokens":61,"output_tokens":5}}}"#,
        ),
    ]);
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(body),
        )
        .mount(&server)
        .await;
    let handle = SamplerHandle::spawn(cfg(&server));
    let mut rx = handle.subscribe();
    handle.submit("incomplete-with-tool".into(), req());
    let events = collect_until_terminal(&mut rx).await;

    match events.last() {
        Some(SamplingEvent::Completed { response, .. }) => {
            assert_eq!(response.stop_reason, Some(StopReason::MaxTokens));
            assert_eq!(response.tool_calls().len(), 1);
            assert_eq!(response.tool_calls()[0].arguments, r#"{"target"#);
            let usage = response.usage.as_ref().expect("usage should be preserved");
            assert_eq!(usage.input_tokens, Some(61));
            assert_eq!(usage.output_tokens, Some(5));
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn reasoning_text_delta_emits_reasoning_and_is_excluded_from_content() {
    let server = MockServer::start().await;
    let body = sse_events(&[
        (
            "response.reasoning_text.delta",
            r#"{"type":"response.reasoning_text.delta","delta":"secret-thought"}"#,
        ),
        (
            "response.output_text.delta",
            r#"{"type":"response.output_text.delta","delta":"Hi"}"#,
        ),
        ("response.completed", r#"{"type":"response.completed"}"#),
    ]);
    Mock::given(method("POST"))
        .and(path("/responses"))
        .and(header("authorization", "Bearer test-key"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(body),
        )
        .mount(&server)
        .await;

    let handle = SamplerHandle::spawn(cfg(&server));
    let mut rx = handle.subscribe();
    handle.submit("r-think".into(), req());
    let evs = collect_until_terminal(&mut rx).await;
    let thoughts: Vec<_> = evs
        .iter()
        .filter_map(|e| match e {
            SamplingEvent::ReasoningDelta { request_id, text } => {
                Some((request_id.as_str(), text.as_str()))
            }
            _ => None,
        })
        .collect();
    assert_eq!(thoughts, vec![("r-think", "secret-thought")]);
    match evs.last() {
        Some(SamplingEvent::Completed { response, .. }) => {
            assert_eq!(response.text(), "Hi");
            assert!(!response.text().contains("secret-thought"));
            assert_eq!(response.items.len(), 2);
            match &response.items[0] {
                ConversationItem::Reasoning(reasoning) => {
                    assert_eq!(reasoning.text.as_deref(), Some("secret-thought"));
                }
                other => panic!("{other:?}"),
            }
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn summary_text_delta_is_kept_when_the_terminal_packet_has_no_reasoning_item() {
    let mut acc = ResponsesAccumulator::new(responses_scope());
    apply_responses(
        &mut acc,
        "response.reasoning_summary_text.delta",
        r#"{"type":"response.reasoning_summary_text.delta","delta":"sum"}"#,
    );
    apply_responses(
        &mut acc,
        "response.reasoning_text.delta",
        r#"{"type":"response.reasoning_text.delta","delta":"full"}"#,
    );
    apply_responses(
        &mut acc,
        "response.output_text.delta",
        r#"{"type":"response.output_text.delta","delta":"Hi"}"#,
    );
    apply_responses(
        &mut acc,
        "response.completed",
        r#"{"type":"response.completed"}"#,
    );
    let response = acc.into_response().unwrap();
    assert_eq!(response.text(), "Hi");
    match &response.items[0] {
        ConversationItem::Reasoning(reasoning) => {
            assert_eq!(reasoning.text.as_deref(), Some("sumfull"));
            assert!(reasoning.raw.is_none());
            assert!(reasoning.duration_ms.is_some());
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn accumulates_tool_arguments_by_output_index() {
    let server = MockServer::start().await;
    let body = sse_events(&[
        (
            "response.output_item.added",
            r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","call_id":"c1","name":"read_file","arguments":""}}"#,
        ),
        (
            "response.function_call_arguments.delta",
            r#"{"type":"response.function_call_arguments.delta","output_index":0,"delta":"{\"file_path\":\"a.rs\"}"}"#,
        ),
        ("response.completed", r#"{"type":"response.completed"}"#),
    ]);
    Mock::given(method("POST"))
        .and(path("/responses"))
        .and(header("authorization", "Bearer test-key"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(body),
        )
        .mount(&server)
        .await;

    let handle = SamplerHandle::spawn(cfg(&server));
    let mut rx = handle.subscribe();
    handle.submit("r2".into(), req());
    let evs = collect_until_terminal(&mut rx).await;
    match evs.last() {
        Some(SamplingEvent::Completed { response, .. }) => {
            assert_eq!(response.tool_calls().len(), 1);
            assert_eq!(response.tool_calls()[0].id, "c1");
            assert_eq!(response.tool_calls()[0].name, "read_file");
            assert_eq!(
                response.tool_calls()[0].arguments,
                r#"{"file_path":"a.rs"}"#
            );
        }
        other => panic!("{other:?}"),
    }
}

fn responses_scope() -> ProviderScope {
    ProviderScope::new(ApiBackend::Responses, "openai", "gpt-test")
}

fn apply_responses(acc: &mut ResponsesAccumulator, event: &str, data: &str) {
    let value: serde_json::Value = serde_json::from_str(data).unwrap();
    acc.apply(event, &value, data).unwrap();
}

const LEXICAL_REASONING: &str = r#"{ "type": "reasoning", "id": "rs_1", "status": "completed", "unknown_future_field": "keep-me", "n": 1e+02, "encrypted_content": "enc-9", "summary": [{"type": "summary_text", "text": "thought"}] }"#;
const LEXICAL_SEARCH: &str = r#"{ "type": "web_search_call", "id": "ws_1", "status": "completed", "unknown_future_field": "keep-me", "n": 1e+02 }"#;
const RAW_ONLY_REASONING: &str = r#"{ "type": "reasoning", "id": "rs_raw", "status": "in_progress", "unknown_future_field": "future" }"#;

#[test]
fn completed_output_captures_reasoning_before_assistant_and_keeps_raw_lexically() {
    let mut acc = ResponsesAccumulator::new(responses_scope());
    apply_responses(
        &mut acc,
        "response.output_text.delta",
        r#"{"type":"response.output_text.delta","delta":"Hi"}"#,
    );
    let completed = format!(
        r#"{{"type":"response.completed","response":{{"usage":{{"input_tokens":100,"output_tokens":4,"input_tokens_details":{{"cached_tokens":20}}}},"output":[{LEXICAL_REASONING},{{"type":"function_call","call_id":"c1","name":"read_file","arguments":"{{\"target\":\"a.rs\"}}"}},{{"type":"message","role":"assistant","content":[{{"type":"output_text","text":"Hi"}}]}}]}}}}"#
    );
    apply_responses(&mut acc, "response.completed", &completed);
    let response = acc.into_response().unwrap();
    assert_eq!(response.items.len(), 2);
    match &response.items[0] {
        ConversationItem::Reasoning(r) => {
            assert_eq!(r.scope, responses_scope());
            assert_eq!(r.text.as_deref(), Some("thought"));
            assert_eq!(r.encrypted.as_deref(), Some("enc-9"));
            assert_eq!(r.id.as_deref(), Some("rs_1"));
            let raw = r.raw.as_ref().expect("raw");
            assert_eq!(raw.as_json_str().as_bytes(), LEXICAL_REASONING.as_bytes());
            assert!(raw.as_json_str().contains("status"));
            assert!(raw.as_json_str().contains("unknown_future_field"));
            assert!(raw.as_json_str().contains("1e+02"));
            assert_eq!(r.duration_ms, None);
        }
        other => panic!("{other:?}"),
    }
    match &response.items[1] {
        ConversationItem::Assistant(a) => {
            assert_eq!(a.content, "Hi");
            assert_eq!(a.tool_calls.len(), 1);
            assert_eq!(a.tool_calls[0].id, "c1");
            assert_eq!(a.tool_calls[0].name, "read_file");
        }
        other => panic!("{other:?}"),
    }
    let usage = response.usage.as_ref().expect("usage");
    assert_eq!(usage.input_tokens, Some(100));
    assert_eq!(usage.output_tokens, Some(4));
    assert_eq!(usage.cached_input_tokens, Some(20));
    assert_eq!(usage.completeness, UsageCompleteness::Complete);
    assert_eq!(usage.authoritative_context_total(), Some(104));

    let mut with_delta = ResponsesAccumulator::new(responses_scope());
    apply_responses(
        &mut with_delta,
        "response.reasoning_text.delta",
        r#"{"type":"response.reasoning_text.delta","delta":"secret-thought"}"#,
    );
    apply_responses(&mut with_delta, "response.completed", &completed);
    let with_delta = with_delta.into_response().unwrap();
    assert_eq!(with_delta.items.len(), 2);
    match &with_delta.items[0] {
        ConversationItem::Reasoning(reasoning) => {
            assert_eq!(reasoning.text.as_deref(), Some("thought"));
            assert!(reasoning.raw.is_some());
            assert!(reasoning.duration_ms.is_some());
        }
        other => panic!("{other:?}"),
    }

    let line = serde_json::to_string(&response.items[0]).unwrap();
    let loaded: ConversationItem = serde_json::from_str(&line).unwrap();
    match &loaded {
        ConversationItem::Reasoning(r) => {
            assert_eq!(
                r.raw.as_ref().unwrap().as_json_str().as_bytes(),
                LEXICAL_REASONING.as_bytes()
            );
        }
        other => panic!("{other:?}"),
    }
    let req = ConversationRequest::new(responses_scope(), vec![loaded.clone()], vec![]);
    let wire = encode_responses(&req).unwrap();
    assert_eq!(wire["input"][0]["type"], "reasoning");
    assert!(wire["input"][0].get("status").is_none());
    assert_eq!(wire["input"][0]["unknown_future_field"], "keep-me");
    match loaded {
        ConversationItem::Reasoning(r) => {
            assert!(r.raw.unwrap().as_json_str().contains("\"status\""));
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn pc_usage_stream_fields() {
    for written in [None, Some(0u64), Some(3)] {
        let mut acc = ResponsesAccumulator::new(responses_scope());
        let mut details = serde_json::json!({"cached_tokens": 5});
        if let Some(written) = written {
            details["cache_write_tokens"] = written.into();
        }
        let event = serde_json::json!({
            "type": "response.completed",
            "response": {"usage": {"input_tokens": 18, "output_tokens": 2,
                "input_tokens_details": details}, "output": []}
        });
        apply_responses(&mut acc, "response.completed", &event.to_string());
        let usage = acc.into_response().unwrap().usage.unwrap();
        assert_eq!(usage.input_tokens, Some(18));
        assert_eq!(usage.cached_input_tokens, Some(5));
        assert_eq!(usage.completeness, UsageCompleteness::Complete);
        assert_eq!(usage.authoritative_context_total(), Some(20));
        let serialized = serde_json::to_value(&usage).unwrap();
        assert_eq!(
            serialized.get("cache_creation_input_tokens"),
            written.map(serde_json::Value::from).as_ref()
        );
    }
}

#[test]
fn responses_cache_and_output_without_input_tokens_is_partial() {
    let mut acc = ResponsesAccumulator::new(responses_scope());
    apply_responses(
        &mut acc,
        "response.completed",
        r#"{"type":"response.completed","response":{"usage":{"output_tokens":4,"input_tokens_details":{"cached_tokens":20}},"output":[{"type":"message","content":[{"type":"output_text","text":"Hi"}]}]}}"#,
    );
    let response = acc.into_response().unwrap();
    let usage = response.usage.as_ref().expect("usage");
    assert!(usage.input_tokens.is_none());
    assert_eq!(usage.output_tokens, Some(4));
    assert_eq!(usage.cached_input_tokens, Some(20));
    assert_eq!(usage.completeness, UsageCompleteness::Partial);
    assert_eq!(usage.authoritative_context_total(), None);
}

#[test]
fn responses_all_zero_usage_is_missing() {
    let mut acc = ResponsesAccumulator::new(responses_scope());
    apply_responses(
        &mut acc,
        "response.completed",
        r#"{"type":"response.completed","response":{"usage":{"input_tokens":0,"output_tokens":0,"total_tokens":0,"input_tokens_details":{"cached_tokens":0}},"output":[]}}"#,
    );
    let response = acc.into_response().unwrap();
    let usage = response.usage.as_ref().expect("usage");
    assert_eq!(usage.completeness, UsageCompleteness::Missing);
    assert_eq!(usage.authoritative_context_total(), None);
}

#[test]
fn web_search_call_becomes_backend_tool_call_with_stable_raw() {
    let mut acc = ResponsesAccumulator::new(responses_scope());
    let completed = format!(
        r#"{{"type":"response.completed","response":{{"output":[{LEXICAL_SEARCH},{{"type":"message","content":[{{"type":"output_text","text":"done"}}]}}]}}}}"#
    );
    apply_responses(&mut acc, "response.completed", &completed);
    let response = acc.into_response().unwrap();
    match &response.items[0] {
        ConversationItem::BackendToolCall(b) => {
            assert_eq!(b.scope, responses_scope());
            assert_eq!(b.id, "ws_1");
            assert_eq!(b.name, "web_search_call");
            assert_eq!(b.raw.as_json_str().as_bytes(), LEXICAL_SEARCH.as_bytes());
            assert!(b.raw.as_json_str().contains("status"));
            assert!(b.raw.as_json_str().contains("unknown_future_field"));
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(response.text(), "done");
    let line = serde_json::to_string(&response.items[0]).unwrap();
    let loaded: ConversationItem = serde_json::from_str(&line).unwrap();
    match loaded {
        ConversationItem::BackendToolCall(b) => {
            assert_eq!(b.raw.as_json_str().as_bytes(), LEXICAL_SEARCH.as_bytes());
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn raw_only_reasoning_is_kept_and_replays() {
    let mut acc = ResponsesAccumulator::new(responses_scope());
    let completed = format!(
        r#"{{"type":"response.completed","response":{{"output":[{RAW_ONLY_REASONING}]}}}}"#
    );
    apply_responses(&mut acc, "response.completed", &completed);
    let response = acc.into_response().unwrap();
    match &response.items[0] {
        ConversationItem::Reasoning(r) => {
            assert!(r.raw.is_some());
            assert!(r.text.is_none());
            assert!(r.encrypted.is_none());
            assert!(!r.is_empty());
            assert_eq!(
                r.raw.as_ref().unwrap().as_json_str().as_bytes(),
                RAW_ONLY_REASONING.as_bytes()
            );
        }
        other => panic!("{other:?}"),
    }
    let line = serde_json::to_string(&response.items[0]).unwrap();
    let loaded: ConversationItem = serde_json::from_str(&line).unwrap();
    match &loaded {
        ConversationItem::Reasoning(r) => assert!(!r.is_empty()),
        other => panic!("{other:?}"),
    }
    let req = ConversationRequest::new(responses_scope(), vec![loaded], vec![]);
    let wire = encode_responses(&req).unwrap();
    assert_eq!(wire["input"][0]["type"], "reasoning");
    assert_eq!(wire["input"][0]["unknown_future_field"], "future");
    assert!(wire["input"][0].get("status").is_none());
}

#[test]
fn missing_terminal_output_recovers_done_item_raw() {
    let mut acc = ResponsesAccumulator::new(responses_scope());
    let done = format!(
        r#"{{"type":"response.output_item.done","output_index":0,"item":{LEXICAL_REASONING}}}"#
    );
    let search_done = format!(
        r#"{{"type":"response.output_item.done","output_index":1,"item":{LEXICAL_SEARCH}}}"#
    );
    apply_responses(&mut acc, "response.output_item.done", &done);
    apply_responses(&mut acc, "response.output_item.done", &search_done);
    apply_responses(
        &mut acc,
        "response.completed",
        r#"{"type":"response.completed","response":{"usage":{"input_tokens":3,"output_tokens":1}}}"#,
    );
    let response = acc.into_response().unwrap();
    assert_eq!(response.items.len(), 2);
    match &response.items[0] {
        ConversationItem::Reasoning(r) => {
            assert_eq!(
                r.raw.as_ref().unwrap().as_json_str().as_bytes(),
                LEXICAL_REASONING.as_bytes()
            );
        }
        other => panic!("{other:?}"),
    }
    match &response.items[1] {
        ConversationItem::BackendToolCall(b) => {
            assert_eq!(b.raw.as_json_str().as_bytes(), LEXICAL_SEARCH.as_bytes());
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn provider_item_size_limit_maps_to_error_without_echoing_raw() {
    let sentinel = "RAW-SENTINEL-DO-NOT-ECHO";
    let prefix = format!(r#"{{"type":"reasoning","pad":"{sentinel}"#);
    let suffix = r#""}"#;
    let over_pad = MAX_PROVIDER_ITEM_BYTES.saturating_sub(prefix.len() + suffix.len()) + 1;
    let raw_json = format!("{prefix}{}{suffix}", "x".repeat(over_pad));
    let completed =
        format!(r#"{{"type":"response.completed","response":{{"output":[{raw_json}]}}}}"#);
    let mut acc = ResponsesAccumulator::new(responses_scope());
    let value: serde_json::Value = serde_json::from_str(&completed).unwrap();
    let err = match acc.apply("response.completed", &value, &completed) {
        Ok(_) => panic!("item too large"),
        Err(error) => error,
    };
    let rendered = format!("{err} {err:?}");
    assert!(!rendered.contains(sentinel), "{rendered}");
}

#[test]
fn provider_state_aggregate_limit_rejects_without_echoing_raw() {
    let sentinel = "AGG-SENTINEL-DO-NOT-ECHO";
    let prefix = format!(r#"{{"type":"web_search_call","id":"ws","pad":"{sentinel}"#);
    let suffix = r#""}"#;
    let item_pad = MAX_PROVIDER_ITEM_BYTES.saturating_sub(prefix.len() + suffix.len());
    let one = format!("{prefix}{}{suffix}", "y".repeat(item_pad));
    assert!(one.len() <= MAX_PROVIDER_ITEM_BYTES);
    let needed = MAX_PROVIDER_STATE_PER_RESPONSE_BYTES / one.len() + 1;
    let output = (0..needed)
        .map(|i| one.replace("\"ws\"", &format!("\"ws_{i}\"")))
        .collect::<Vec<_>>()
        .join(",");
    let completed =
        format!(r#"{{"type":"response.completed","response":{{"output":[{output}]}}}}"#);
    let mut acc = ResponsesAccumulator::new(responses_scope());
    let value: serde_json::Value = serde_json::from_str(&completed).unwrap();
    let err = match acc.apply("response.completed", &value, &completed) {
        Ok(_) => panic!("aggregate too large"),
        Err(error) => error,
    };
    let rendered = format!("{err} {err:?}");
    assert!(!rendered.contains(sentinel), "{rendered}");
}

#[test]
fn done_item_aggregate_limit_is_enforced_before_terminal_event() {
    let prefix = r#"{"type":"web_search_call","id":"ws","pad":""#;
    let suffix = r#""}"#;
    let pad = "x".repeat(MAX_PROVIDER_ITEM_BYTES - prefix.len() - suffix.len());
    let mut acc = ResponsesAccumulator::new(responses_scope());
    for index in 0..8 {
        let item = format!("{prefix}{pad}{suffix}");
        let done = format!(
            r#"{{"type":"response.output_item.done","output_index":{index},"item":{item}}}"#
        );
        let value: serde_json::Value = serde_json::from_str(&done).unwrap();
        acc.apply("response.output_item.done", &value, &done)
            .unwrap();
    }
    let item = format!("{prefix}{pad}{suffix}");
    let done = format!(r#"{{"type":"response.output_item.done","output_index":8,"item":{item}}}"#);
    let value: serde_json::Value = serde_json::from_str(&done).unwrap();
    let err = match acc.apply("response.output_item.done", &value, &done) {
        Ok(_) => panic!("aggregate state must be rejected before completion"),
        Err(error) => error,
    };
    assert!(matches!(
        err,
        protocol::ProviderStateError::ResponseTooLarge { .. }
    ));
}

#[tokio::test]
async fn oversized_provider_item_fails_the_sample_without_echoing_raw() {
    let sentinel = "SSE-RAW-SENTINEL-DO-NOT-ECHO";
    let prefix = format!(r#"{{"type":"reasoning","pad":"{sentinel}"#);
    let suffix = r#""}"#;
    let over_pad = MAX_PROVIDER_ITEM_BYTES.saturating_sub(prefix.len() + suffix.len()) + 1;
    let raw_json = format!("{prefix}{}{suffix}", "z".repeat(over_pad));
    let completed =
        format!(r#"{{"type":"response.completed","response":{{"output":[{raw_json}]}}}}"#);
    let server = MockServer::start().await;
    let body = sse_events(&[("response.completed", completed.as_str())]);
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(body),
        )
        .expect(1)
        .mount(&server)
        .await;
    let handle = SamplerHandle::spawn(cfg(&server));
    let mut rx = handle.subscribe();
    handle.submit("oversize".into(), req());
    let events = collect_until_terminal(&mut rx).await;
    match events.last() {
        Some(SamplingEvent::Error { error, .. }) => {
            let rendered = format!("{error} {error:?}");
            assert!(!rendered.contains(sentinel), "{rendered}");
            assert!(matches!(
                error,
                SamplingError::Protocol { .. } | SamplingError::ProviderState(_)
            ));
        }
        other => panic!("{other:?}"),
    }
    assert!(events
        .iter()
        .all(|event| !matches!(event, SamplingEvent::Completed { .. })));
}

#[tokio::test]
async fn completed_output_roundtrip_through_sse_keeps_raw_bytes() {
    let completed =
        format!(r#"{{"type":"response.completed","response":{{"output":[{LEXICAL_REASONING}]}}}}"#);
    let server = MockServer::start().await;
    let config = cfg(&server);
    let scope = config.provider_scope.clone();
    let body = sse_events(&[("response.completed", completed.as_str())]);
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(body),
        )
        .mount(&server)
        .await;
    let handle = SamplerHandle::spawn(config);
    let mut rx = handle.subscribe();
    handle.submit(
        "raw-sse".into(),
        ConversationRequest::new(scope.clone(), vec![ConversationItem::user("hi")], vec![]),
    );
    let events = collect_until_terminal(&mut rx).await;
    match events.last() {
        Some(SamplingEvent::Completed { response, .. }) => match &response.items[0] {
            ConversationItem::Reasoning(r) => {
                assert_eq!(r.scope, scope);
                assert_eq!(
                    r.raw.as_ref().unwrap().as_json_str().as_bytes(),
                    LEXICAL_REASONING.as_bytes()
                );
            }
            other => panic!("{other:?}"),
        },
        other => panic!("{other:?}"),
    }
}

#[test]
fn paused_opaque_output_cannot_authorize_a_later_samples_function_call_id() {
    use serde_json::{json, Value};

    let reasoning = json!({"type":"reasoning","id":"rs_1","summary":[]});
    let search = json!({"type":"web_search_call","id":"ws_1","status":"completed"});
    let call = json!({"type":"function_call","id":"fc_2","call_id":"c2","name":"read_file","arguments":"{}"});
    for (first, second, expected_id) in [
        (
            vec![reasoning.clone(), search.clone()],
            vec![call.clone()],
            None,
        ),
        (vec![reasoning.clone()], vec![call.clone()], None),
        (
            vec![search.clone()],
            vec![reasoning.clone(), search.clone(), call.clone()],
            Some("fc_2"),
        ),
    ] {
        let mut items = vec![ConversationItem::user("go")];
        for (output, end_turn) in [(first, false), (second, true)] {
            let mut acc = ResponsesAccumulator::new(responses_scope());
            let event =
                json!({"response":{"status":"completed","end_turn":end_turn,"output":output}});
            apply_responses(&mut acc, "response.completed", &event.to_string());
            let response = acc.into_response().unwrap();
            if !end_turn {
                assert_eq!(response.stop_reason, Some(StopReason::PauseTurn));
            }
            items.extend(response.items);
        }
        items.push(ConversationItem::tool_result("c2|fc_2", "done"));
        // Reopening a session must preserve the same replay boundary.
        let stored = serde_json::to_string(&items).unwrap();
        let restored = serde_json::from_str(&stored).unwrap();
        let body = encode_responses(&ConversationRequest::new(
            responses_scope(),
            restored,
            vec![],
        ))
        .unwrap();
        let input = body["input"].as_array().unwrap();
        let function = input
            .iter()
            .find(|item| item["type"] == "function_call")
            .unwrap();
        assert_eq!(function["call_id"], "c2");
        assert_eq!(function.get("id").and_then(Value::as_str), expected_id);
    }
}

#[test]
fn function_call_keeps_an_fc_item_id_with_the_call_id() {
    let mut acc = ResponsesAccumulator::new(responses_scope());
    apply_responses(
        &mut acc,
        "response.completed",
        r#"{"type":"response.completed","response":{"output":[{"type":"function_call","id":"fc_abc","call_id":"c1","name":"read_file","arguments":"{}"}]}}"#,
    );
    let response = acc.into_response().unwrap();
    assert_eq!(response.tool_calls()[0].id, "c1|fc_abc");

    let mut streamed = ResponsesAccumulator::new(responses_scope());
    apply_responses(
        &mut streamed,
        "response.output_item.added",
        r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","id":"fc_stream","call_id":"c1","name":"read_file","arguments":""}}"#,
    );
    apply_responses(
        &mut streamed,
        "response.function_call_arguments.delta",
        r#"{"type":"response.function_call_arguments.delta","output_index":0,"delta":"{}"}"#,
    );
    apply_responses(
        &mut streamed,
        "response.completed",
        r#"{"type":"response.completed"}"#,
    );
    let streamed = streamed.into_response().unwrap();
    assert_eq!(streamed.tool_calls()[0].id, "c1|fc_stream");
    assert_eq!(streamed.tool_calls()[0].arguments, "{}");

    let mut other = ResponsesAccumulator::new(responses_scope());
    apply_responses(
        &mut other,
        "response.completed",
        r#"{"type":"response.completed","response":{"output":[{"type":"function_call","id":"msg_1","call_id":"c1","name":"read_file","arguments":"{}"}]}}"#,
    );
    let other = other.into_response().unwrap();
    assert_eq!(other.tool_calls()[0].id, "c1");
}

#[test]
fn pipe_call_ids_round_trip_from_terminal_and_incremental_outputs() {
    for (call_id, messages_wire_id) in [("a|fc_one", "a_fc_one"), ("a|fc_two", "a_fc_two")] {
        for item_id in [Some("fc_actual"), None, Some("msg_1")] {
            for terminal_output in [true, false] {
                let mut acc = ResponsesAccumulator::new(responses_scope());
                let item = serde_json::json!({
                    "type": "function_call",
                    "id": item_id,
                    "call_id": call_id,
                    "name": "read_file",
                    "arguments": "{}",
                });
                if terminal_output {
                    let completed = serde_json::json!({
                        "type": "response.completed",
                        "response": { "output": [item] },
                    });
                    apply_responses(&mut acc, "response.completed", &completed.to_string());
                } else {
                    let added = serde_json::json!({
                        "type": "response.output_item.added",
                        "output_index": 0,
                        "item": item,
                    });
                    apply_responses(&mut acc, "response.output_item.added", &added.to_string());
                    apply_responses(
                        &mut acc,
                        "response.function_call_arguments.delta",
                        r#"{"output_index":0,"delta":"{}"}"#,
                    );
                    apply_responses(
                        &mut acc,
                        "response.completed",
                        r#"{"type":"response.completed"}"#,
                    );
                }
                let response = acc.into_response().unwrap();
                let tool = &response.tool_calls()[0];
                let ids = protocol::unpack_responses_tool_id(&tool.id);
                assert_eq!(ids.call_id, call_id);
                assert_eq!(ids.item_id, item_id.filter(|id| id.starts_with("fc_")));

                for backend in [
                    ApiBackend::Responses,
                    ApiBackend::ChatCompletions,
                    ApiBackend::Messages,
                ] {
                    let mut items = response.items.clone();
                    items.push(ConversationItem::tool_result(&tool.id, "ok"));
                    let request = ConversationRequest::new(
                        ProviderScope::new(backend, "test", "model"),
                        items,
                        vec![],
                    );
                    let body = match backend {
                        ApiBackend::Responses => encode_responses(&request).unwrap(),
                        ApiBackend::ChatCompletions => {
                            protocol::conversation::encode_chat_completions(&request).unwrap()
                        }
                        ApiBackend::Messages => {
                            protocol::conversation::messages::encode_messages(&request).unwrap()
                        }
                    };
                    match backend {
                        ApiBackend::Responses => {
                            assert_eq!(body["input"][0]["call_id"], call_id);
                            assert_eq!(body["input"][1]["call_id"], call_id);
                        }
                        ApiBackend::ChatCompletions => {
                            assert_eq!(body["messages"][0]["tool_calls"][0]["id"], call_id);
                            assert_eq!(body["messages"][1]["tool_call_id"], call_id);
                        }
                        ApiBackend::Messages => {
                            // Messages uses a request-local, normalized id for
                            // both sides; the stored Responses id stays intact.
                            assert_eq!(body["messages"][0]["content"][0]["id"], messages_wire_id);
                            assert_eq!(
                                body["messages"][1]["content"][0]["tool_use_id"],
                                messages_wire_id
                            );
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn emits_tool_call_ready_on_output_item_done_before_response_completed() {
    let mut acc = sampler::ResponsesAccumulator::new(ProviderScope::new(
        ApiBackend::Responses,
        "openai",
        "gpt-5",
    ));
    let done_raw = r#"{"type":"response.output_item.done","output_index":0,"item":{"id":"fc_1","type":"function_call","call_id":"call_1","name":"read_file","arguments":"{\"file_path\":\"a.rs\"}"}}"#;
    let done_val: serde_json::Value = serde_json::from_str(done_raw).unwrap();
    let deltas = acc
        .apply("response.output_item.done", &done_val, done_raw)
        .unwrap();
    assert_eq!(deltas.len(), 1);
    match &deltas[0] {
        sampler::Delta::ToolDone { index, call } => {
            assert_eq!(*index, 0);
            assert_eq!(call.name, "read_file");
            assert_eq!(call.arguments, r#"{"file_path":"a.rs"}"#);
        }
        other => panic!("expected ToolDone, got {other:?}"),
    }
    assert!(
        !acc.completed,
        "stream must still be open when ToolDone fires"
    );
}

#[test]
fn completed_end_turn_false_maps_to_pause_turn_and_preserves_phase() {
    let mut acc = ResponsesAccumulator::new(responses_scope());
    apply_responses(
        &mut acc,
        "response.output_item.done",
        r#"{"type":"response.output_item.done","output_index":0,"item":{"type":"message","id":"msg_1","role":"assistant","status":"completed","phase":"commentary","content":[{"type":"output_text","text":"Scanning the repo first."}]}}"#,
    );
    apply_responses(
        &mut acc,
        "response.completed",
        r#"{"type":"response.completed","response":{"id":"resp_paused","status":"completed","end_turn":false}}"#,
    );
    let response = acc.into_response().unwrap();
    assert_eq!(response.stop_reason, Some(StopReason::PauseTurn));
    assert!(matches!(
        &response.items[..],
        [ConversationItem::Assistant(a)]
            if a.content == "Scanning the repo first." && a.phase == Some(AssistantPhase::Commentary)
    ));
}

#[tokio::test]
async fn completed_end_turn_false_with_function_call_prefers_tool_calls() {
    let message_done = r#"{"type":"response.output_item.done","output_index":0,"item":{"type":"message","id":"msg_1","role":"assistant","status":"completed","phase":"commentary","content":[{"type":"output_text","text":"Inspecting file."}]}}"#;
    let call_done = r#"{"type":"response.output_item.done","output_index":1,"item":{"type":"function_call","id":"fc_1","call_id":"c1","name":"read_file","arguments":"{}"}}"#;
    let completed = r#"{"type":"response.completed","response":{"id":"resp_tools","status":"completed","end_turn":false}}"#;

    let mut acc = ResponsesAccumulator::new(responses_scope());
    apply_responses(&mut acc, "response.output_item.done", message_done);
    apply_responses(&mut acc, "response.output_item.done", call_done);
    apply_responses(&mut acc, "response.completed", completed);
    let direct = acc.into_response().unwrap();
    assert_ne!(direct.stop_reason, Some(StopReason::PauseTurn));
    assert_eq!(direct.tool_calls().len(), 1);
    assert!(matches!(
        &direct.items[..],
        [ConversationItem::Assistant(a)]
            if a.phase == Some(AssistantPhase::Commentary) && a.content == "Inspecting file." && a.tool_calls.len() == 1
    ));

    let server = MockServer::start().await;
    let body = sse_events(&[
        ("response.output_item.done", message_done),
        ("response.output_item.done", call_done),
        ("response.completed", completed),
    ]);
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(body),
        )
        .mount(&server)
        .await;

    let handle = SamplerHandle::spawn(cfg(&server));
    let mut rx = handle.subscribe();
    handle.submit("end-turn-false-with-tool".into(), req());
    let events = collect_until_terminal(&mut rx).await;
    match events.last() {
        Some(SamplingEvent::Completed { response, .. }) => {
            assert_eq!(response.stop_reason, Some(StopReason::ToolCalls));
            assert_eq!(response.tool_calls().len(), 1);
            assert!(matches!(
                &response.items[..],
                [ConversationItem::Assistant(a)]
                    if a.phase == Some(AssistantPhase::Commentary) && a.content == "Inspecting file."
            ));
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn completed_web_search_without_visible_output_maps_to_pause_turn() {
    // 1) web_search_call status="completed" with no message/function_call -> PauseTurn
    let mut acc = ResponsesAccumulator::new(responses_scope());
    apply_responses(
        &mut acc,
        "response.completed",
        r#"{"type":"response.completed","response":{"status":"completed","output":[{"type":"web_search_call","id":"ws_1","status":"completed"}]}}"#,
    );
    assert_eq!(
        acc.into_response().unwrap().stop_reason,
        Some(StopReason::PauseTurn)
    );

    // 2) web_search_call omitted status with no message/function_call -> PauseTurn
    let mut acc = ResponsesAccumulator::new(responses_scope());
    apply_responses(
        &mut acc,
        "response.completed",
        r#"{"type":"response.completed","response":{"status":"completed","output":[{"type":"web_search_call","id":"ws_2"}]}}"#,
    );
    assert_eq!(
        acc.into_response().unwrap().stop_reason,
        Some(StopReason::PauseTurn)
    );

    // 3) web_search_call status="completed" + whitespace-only message -> PauseTurn
    let mut acc = ResponsesAccumulator::new(responses_scope());
    apply_responses(
        &mut acc,
        "response.completed",
        r#"{"type":"response.completed","response":{"status":"completed","output":[{"type":"web_search_call","id":"ws_3","status":"completed"},{"type":"message","role":"assistant","content":[{"type":"output_text","text":" \n\t"}]}]}}"#,
    );
    assert_eq!(
        acc.into_response().unwrap().stop_reason,
        Some(StopReason::PauseTurn)
    );

    // 4) web_search_call status="completed" + visible message("done") -> Stop
    let mut acc = ResponsesAccumulator::new(responses_scope());
    apply_responses(
        &mut acc,
        "response.completed",
        r#"{"type":"response.completed","response":{"status":"completed","output":[{"type":"web_search_call","id":"ws_4","status":"completed"},{"type":"message","role":"assistant","content":[{"type":"output_text","text":"done"}]}]}}"#,
    );
    assert_eq!(
        acc.into_response().unwrap().stop_reason,
        Some(StopReason::Stop)
    );

    // 5) web_search_call status="in_progress" with no message -> Stop
    let mut acc = ResponsesAccumulator::new(responses_scope());
    apply_responses(
        &mut acc,
        "response.completed",
        r#"{"type":"response.completed","response":{"status":"completed","output":[{"type":"web_search_call","id":"ws_5","status":"in_progress"}]}}"#,
    );
    assert_eq!(
        acc.into_response().unwrap().stop_reason,
        Some(StopReason::Stop)
    );
}

#[test]
fn data_only_sse_and_response_done_dispatch_end_turn_and_status() {
    // 1) Omitted `event:` line (data-only SSE -> SseParser emits event="message") with response.done + end_turn: false -> PauseTurn
    let mut parser = sampler::SseParser::default();
    let raw_sse = concat!(
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Working\"}\n\n",
        "data: {\"type\":\"response.done\",\"response\":{\"id\":\"resp_done_pause\",\"status\":\"completed\",\"end_turn\":false}}\n\n",
    );
    let mut acc = ResponsesAccumulator::new(responses_scope());
    let mut events = parser.push(raw_sse.as_bytes()).unwrap();
    if let Some(tail) = parser.finish().unwrap() {
        events.push(tail);
    }
    assert_eq!(events.len(), 2);
    for ev in &events {
        assert_eq!(ev.event, "message");
        let val: serde_json::Value = serde_json::from_str(&ev.raw_data).unwrap();
        acc.apply(&ev.event, &val, &ev.raw_data).unwrap();
    }
    assert!(acc.completed);
    let resp = acc.into_response().unwrap();
    assert_eq!(resp.stop_reason, Some(StopReason::PauseTurn));
    assert_eq!(resp.text(), "Working");

    // 2) response.completed + end_turn: true -> Stop
    let mut acc = ResponsesAccumulator::new(responses_scope());
    apply_responses(
        &mut acc,
        "response.completed",
        r#"{"type":"response.completed","response":{"id":"resp_done_true","status":"completed","end_turn":true}}"#,
    );
    assert_eq!(
        acc.into_response().unwrap().stop_reason,
        Some(StopReason::Stop)
    );

    // 3) response.done + status: "incomplete" -> MaxTokens (must not promote to PauseTurn even if end_turn=false)
    let mut acc = ResponsesAccumulator::new(responses_scope());
    apply_responses(
        &mut acc,
        "response.done",
        r#"{"type":"response.done","response":{"id":"resp_incomplete","status":"incomplete","end_turn":false}}"#,
    );
    assert_eq!(
        acc.into_response().unwrap().stop_reason,
        Some(StopReason::MaxTokens)
    );
}

#[test]
fn empty_final_channel_cannot_promote_an_unphased_draft() {
    let draft = serde_json::json!({"type":"message","role":"assistant",
        "content":[{"type":"output_text","text":"draft"}]});
    let empty = serde_json::json!({"type":"message","role":"assistant","phase":"final_answer","content":[]});
    for (a, b) in [(&draft, &empty), (&empty, &draft)] {
        let mut acc = ResponsesAccumulator::new(responses_scope());
        let data = serde_json::json!({"response":{"status":"completed","output":[a,b]}});
        apply_responses(&mut acc, "response.completed", &data.to_string());
        let r = acc.into_response().unwrap();
        assert_eq!(r.text(), "draft");
        assert_eq!(r.items.len(), 1);
        assert_eq!(r.assistant_answer(), None);
    }
    let mut acc = ResponsesAccumulator::new(responses_scope());
    apply_responses(
        &mut acc,
        "response.output_item.added",
        r#"{"output_index":0,"item":{"type":"message","id":"first"}}"#,
    );
    apply_responses(
        &mut acc,
        "response.output_text.delta",
        r#"{"output_index":0,"item_id":"first","delta":"draft"}"#,
    );
    apply_responses(
        &mut acc,
        "response.output_item.added",
        r#"{"output_index":1,"item":{"type":"message","id":"final","phase":"final_answer"}}"#,
    );
    apply_responses(
        &mut acc,
        "response.completed",
        r#"{"response":{"status":"completed"}}"#,
    );
    let r = acc.into_response().unwrap();
    assert_eq!(r.text(), "draft");
    assert_eq!(r.assistant_answer(), None);
}

#[test]
fn unfinished_final_keeps_its_boundary_even_when_the_body_is_omitted() {
    let draft = serde_json::json!({"type":"message","id":"preview",
        "content":[{"type":"output_text","text":"unphased preview"}]});
    let final_message = serde_json::json!({"type":"message","id":"final","phase":"final_answer",
        "content":[{"type":"output_text","text":"confirmed"}]});
    for status in ["incomplete", "in_progress", "failed", "cancelled"] {
        for text in ["", " \n", "unfinished"] {
            let unfinished = serde_json::json!({"type":"message","id":"unfinished",
                "status":status,"phase":"final_answer","content":[{"type":"output_text","text":text}]});
            for output in [
                vec![&draft, &unfinished],
                vec![&unfinished, &draft],
                vec![&draft, &unfinished, &final_message],
            ] {
                let mut acc = ResponsesAccumulator::new(responses_scope());
                let data = serde_json::json!({"response":{"status":"completed","output":output}});
                apply_responses(&mut acc, "response.completed", &data.to_string());
                let response = acc.into_response().unwrap();
                let expected = (output.len() == 3).then_some("confirmed");
                assert_eq!(
                    response.final_answer_text().as_deref(),
                    expected,
                    "{output:?}"
                );
                assert_eq!(response.assistant_answer().is_some(), expected.is_some());
                assert_eq!(
                    response.items.len(),
                    output.len() - usize::from(text.is_empty())
                );
                assert!(response.text().contains("unphased preview"));
            }
        }
    }
}

#[test]
fn empty_partial_only_invalidates_unphased_text_before_it() {
    let preview =
        serde_json::json!({"type":"message","content":[{"type":"output_text","text":"preview"}]});
    let answer =
        serde_json::json!({"type":"message","content":[{"type":"output_text","text":"answer"}]});
    for partial in [
        serde_json::json!({"type":"message","phase":"partial_answer","content":[]}),
        serde_json::json!({"type":"message","status":"incomplete"}),
        serde_json::json!({"type":"message","status":"failed","content":[{"type":"output_text","text":" "}]}),
    ] {
        for output in [vec![&preview, &partial], vec![&preview, &partial, &answer]] {
            let mut acc = ResponsesAccumulator::new(responses_scope());
            for (index, item) in output.iter().enumerate() {
                let event = serde_json::json!({"output_index":index,"item":item});
                apply_responses(&mut acc, "response.output_item.done", &event.to_string());
            }
            apply_responses(
                &mut acc,
                "response.completed",
                r#"{"response":{"status":"completed"}}"#,
            );
            let response = acc.into_response().unwrap();
            assert_eq!(
                response.final_answer_text().as_deref(),
                (output.len() == 3).then_some("answer"),
                "{output:?}"
            );
        }
    }
}

#[test]
fn terminal_messages_keep_phase_only_from_the_same_streamed_item() {
    let result = |added: &str, done: &str, terminal: &str| {
        let mut acc = ResponsesAccumulator::new(responses_scope());
        for (kind, item) in [
            ("response.output_item.added", added),
            ("response.output_item.done", done),
        ] {
            if !item.is_empty() {
                apply_responses(
                    &mut acc,
                    kind,
                    &format!(r#"{{"output_index":0,"item":{item}}}"#),
                );
            }
        }
        let response = if terminal.is_empty() {
            r#"{"response":{"status":"completed"}}"#.to_owned()
        } else {
            format!(r#"{{"response":{{"status":"completed","output":[{terminal}]}}}}"#)
        };
        apply_responses(&mut acc, "response.completed", &response);
        acc.into_response().unwrap().final_answer_text()
    };
    let draft = r#"{"type":"message","id":"a","phase":"partial_answer"}"#;
    let working = r#"{"type":"message","id":"a","status":"in_progress"}"#;
    let answer = r#"{"type":"message","id":"a","content":[{"type":"output_text","text":"text"}]}"#;
    let explicit = r#"{"type":"message","id":"a","phase":"final_answer","content":[{"type":"output_text","text":"final"}]}"#;
    let other = answer.replace(r#""id":"a""#, r#""id":"b""#);
    assert_eq!(result(draft, "", answer), None);
    assert_eq!(result("", draft, answer), None);
    assert_eq!(result(draft, answer, ""), None);
    assert_eq!(result(draft, answer, answer), None);
    assert_eq!(result("", working, answer), None);
    assert_eq!(result(working, "", answer).as_deref(), Some("text"));
    assert_eq!(result(draft, draft, &other).as_deref(), Some("text"));
    assert_eq!(result(draft, draft, explicit).as_deref(), Some("final"));
    assert_eq!(result(draft, explicit, answer).as_deref(), Some("text"));
}

#[test]
fn unfinished_terminal_message_is_not_a_clean_final_answer() {
    for status in ["incomplete", "in_progress", "failed", "cancelled"] {
        let mut acc = ResponsesAccumulator::new(responses_scope());
        let data = serde_json::json!({"output_index":0,"item":{"type":"message","status":status,
            "phase":"final_answer","content":[{"type":"output_text","text":"unfinished"}]}});
        apply_responses(&mut acc, "response.output_item.done", &data.to_string());
        apply_responses(
            &mut acc,
            "response.completed",
            r#"{"response":{"status":"completed"}}"#,
        );
        let r = acc.into_response().unwrap();
        assert_eq!(r.text(), "unfinished");
        assert_eq!(r.final_answer_text(), None, "{status}");
    }
    // An actual length stop has a separate, validated recovery path.
    let mut acc = ResponsesAccumulator::new(responses_scope());
    apply_responses(
        &mut acc,
        "response.incomplete",
        r#"{"response":{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},"output":[{"type":"message","status":"incomplete","phase":"final_answer","content":[{"type":"output_text","text":"truncated"}]}]}}"#,
    );
    let r = acc.into_response().unwrap();
    assert_eq!(r.stop_reason, Some(StopReason::MaxTokens));
    assert_eq!(r.final_answer_text().as_deref(), Some("truncated"));
}

#[test]
fn multi_phase_toolless_messages_split_while_tool_group_stays_single_assistant() {
    // 1) Toolless multi-phase messages split into separate AssistantItems.
    let mut acc = ResponsesAccumulator::new(responses_scope());
    apply_responses(
        &mut acc,
        "response.completed",
        r#"{"type":"response.completed","response":{"status":"completed","output":[{"type":"message","role":"assistant","phase":"commentary","content":[{"type":"output_text","text":"Checking."}]},{"type":"message","role":"assistant","phase":"final_answer","content":[{"type":"output_text","text":"Ready."}]}]}}"#,
    );
    let response = acc.into_response().unwrap();
    assert_eq!(response.items.len(), 2);
    assert!(matches!(
        &response.items[0],
        ConversationItem::Assistant(a)
            if a.phase == Some(AssistantPhase::Commentary) && a.content == "Checking." && a.tool_calls.is_empty()
    ));
    assert!(matches!(
        &response.items[1],
        ConversationItem::Assistant(a)
            if a.phase == Some(AssistantPhase::FinalAnswer) && a.content == "Ready." && a.tool_calls.is_empty()
    ));

    // 2) [function_call(c1), message(commentary, "Running.")] stays a single AssistantItem
    //    and remains valid under normalize_notices with ToolResult(c1) and BackgroundTaskNotice.
    let mut acc = ResponsesAccumulator::new(responses_scope());
    apply_responses(
        &mut acc,
        "response.completed",
        r#"{"type":"response.completed","response":{"status":"completed","output":[{"type":"function_call","call_id":"c1","name":"read_file","arguments":"{}"},{"type":"message","role":"assistant","phase":"commentary","content":[{"type":"output_text","text":"Running."}]}]}}"#,
    );
    let response = acc.into_response().unwrap();
    assert_eq!(response.items.len(), 1);
    assert!(matches!(
        &response.items[0],
        ConversationItem::Assistant(a)
            if a.phase == Some(AssistantPhase::Commentary)
                && a.content == "Running."
                && a.tool_calls.len() == 1
                && a.tool_calls[0].id == "c1"
    ));

    let notice = ConversationItem::BackgroundTaskNotice(BackgroundTaskNoticeItem {
        notice_seq: 1,
        delivery_id: "deliv-1".into(),
        entries: vec![BackgroundTaskNoticeEntry {
            task_id: "task-1".into(),
            status: BackgroundTaskNoticeStatus::Completed,
            exit_code: Some(0),
            signal: None,
            duration_ms: Some(10),
            label: "check".into(),
            output_note: None,
            cleanup_unconfirmed: false,
        }],
        remaining_pending: 0,
        summary: "done".into(),
    });
    let items = vec![
        ConversationItem::user("go"),
        response.items[0].clone(),
        notice,
        ConversationItem::tool_result("c1", "ok"),
    ];
    let normalized = normalize_notices(&items).expect("tool group must remain valid");
    assert!(matches!(&normalized[1], ConversationItem::Assistant(_)));
    assert!(matches!(&normalized[2], ConversationItem::ToolResult(_)));
    assert!(matches!(
        &normalized[3],
        ConversationItem::BackgroundTaskNotice(_)
    ));
}

#[test]
fn delta_only_stream_preserves_phase_from_output_item_added_and_pause_turn() {
    let mut acc = ResponsesAccumulator::new(responses_scope());
    apply_responses(
        &mut acc,
        "response.output_item.added",
        r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"message","id":"msg_1","role":"assistant","phase":"partial_answer","content":[]}}"#,
    );
    apply_responses(
        &mut acc,
        "response.output_text.delta",
        r#"{"type":"response.output_text.delta","output_index":0,"delta":"Part 1."}"#,
    );
    apply_responses(
        &mut acc,
        "response.completed",
        r#"{"type":"response.completed","response":{"id":"resp_delta","status":"completed","end_turn":false}}"#,
    );
    let response = acc.into_response().unwrap();
    assert_eq!(response.stop_reason, Some(StopReason::PauseTurn));
    assert!(matches!(
        &response.items[..],
        [ConversationItem::Assistant(a)]
            if a.content == "Part 1." && a.phase == Some(AssistantPhase::PartialAnswer)
    ));
}

#[test]
fn response_done_preserves_provider_failures() {
    for response in [
        r#"{"status":"failed","error":{"code":"server_error","message":"prompt is too long"}}"#,
        r#"{"error":{"code":"server_error","message":"prompt is too long"}}"#,
    ] {
        let mut acc = ResponsesAccumulator::new(responses_scope());
        apply_responses(
            &mut acc,
            "message",
            &format!(r#"{{"type":"response.done","response":{response}}}"#),
        );
        assert!(acc.completed);
        let fault = acc
            .fault
            .expect("failed response.done must report a stream error");
        assert!(!fault.fatal);
        let error: serde_json::Value = serde_json::from_str(&fault.body).unwrap();
        assert_eq!(error["code"], "server_error");
        assert_eq!(error["message"], "prompt is too long");
    }
}

#[test]
fn response_done_preserves_explicit_incomplete_reasons() {
    for (reason, refusal) in [
        ("content_filter", true),
        ("refusal", true),
        ("overloaded", false),
    ] {
        let mut acc = ResponsesAccumulator::new(responses_scope());
        apply_responses(
            &mut acc,
            "response.done",
            &format!(
                r#"{{"response":{{"status":"incomplete","end_turn":false,"incomplete_details":{{"reason":"{reason}"}}}}}}"#
            ),
        );
        assert_eq!(
            acc.stop_reason,
            refusal.then_some(StopReason::ProviderRefusal)
        );
        let fault = acc
            .fault
            .expect("incomplete response must report the provider reason");
        assert!(fault.fatal);
        assert!(fault.body.contains(reason));
    }
}

#[test]
fn completed_web_search_with_refusal_keeps_the_providers_answer() {
    for end_turn in [true, false] {
        let event = serde_json::json!({"response":{
            "status":"completed", "end_turn":end_turn,
            "output":[
                {"type":"web_search_call","id":"ws_1","status":"completed"},
                {"type":"message","role":"assistant","content":[{"type":"refusal","refusal":"I cannot help with that."}]}
            ]
        }});
        let mut acc = ResponsesAccumulator::new(responses_scope());
        apply_responses(&mut acc, "response.completed", &event.to_string());
        let response = acc.into_response().unwrap();
        assert_eq!(response.stop_reason, Some(StopReason::ProviderRefusal));
        assert_eq!(response.text(), "I cannot help with that.");
    }
}

#[test]
fn compact_output_preserves_interleaved_message_phases_and_tool_group() {
    let mut acc = ResponsesAccumulator::new(responses_scope());
    for (event, data) in [
        (
            "response.output_item.added",
            r#"{"output_index":0,"item":{"type":"message","id":"msg_0","phase":"commentary"}}"#,
        ),
        (
            "response.output_item.added",
            r#"{"output_index":1,"item":{"type":"message","id":"msg_1","phase":"future_phase"}}"#,
        ),
        (
            "response.output_text.delta",
            r#"{"item_id":"msg_1","delta":"Looking."}"#,
        ),
        (
            "response.output_text.delta",
            r#"{"output_index":0,"delta":"Checking."}"#,
        ),
        (
            "response.output_item.added",
            r#"{"output_index":2,"item":{"type":"message","id":"msg_2","phase":"final_answer"}}"#,
        ),
        ("response.output_text.delta", r#"{"delta":"Ready."}"#),
        (
            "response.output_item.added",
            r#"{"output_index":3,"item":{"type":"function_call","call_id":"c1","name":"read_file"}}"#,
        ),
        (
            "response.function_call_arguments.delta",
            r#"{"output_index":3,"delta":"{}"}"#,
        ),
        (
            "response.completed",
            r#"{"response":{"status":"completed","end_turn":false}}"#,
        ),
    ] {
        apply_responses(&mut acc, event, data);
    }
    let response = acc.into_response().unwrap();
    let assistants: Vec<_> = response
        .items
        .iter()
        .map(|item| match item {
            ConversationItem::Assistant(a) => {
                (a.content.as_str(), a.phase.clone(), a.tool_calls.len())
            }
            other => panic!("unexpected item {other:?}"),
        })
        .collect();
    assert_eq!(
        assistants,
        [
            ("Checking.", Some(AssistantPhase::Commentary), 0),
            (
                "Looking.",
                Some(AssistantPhase::Other("future_phase".into())),
                0
            ),
            ("Ready.", Some(AssistantPhase::FinalAnswer), 1),
        ]
    );
    assert_eq!(response.tool_calls()[0].arguments, "{}");
    assert_ne!(response.stop_reason, Some(StopReason::PauseTurn));
}

#[test]
fn minimal_stream_web_search_call_completed_event_maps_to_pause_turn() {
    // Minimal stream with response.web_search_call.completed and no output_item.done/output array.
    let mut acc = ResponsesAccumulator::new(responses_scope());
    apply_responses(
        &mut acc,
        "response.web_search_call.completed",
        r#"{"type":"response.web_search_call.completed","output_index":0,"item_id":"ws_1"}"#,
    );
    assert!(acc.saw_output);
    apply_responses(
        &mut acc,
        "response.completed",
        r#"{"type":"response.completed","response":{"status":"completed"}}"#,
    );
    assert_eq!(
        acc.into_response().unwrap().stop_reason,
        Some(StopReason::PauseTurn)
    );

    // Minimal stream with output_item.added carrying status="completed" web_search_call.
    let mut acc = ResponsesAccumulator::new(responses_scope());
    apply_responses(
        &mut acc,
        "response.output_item.added",
        r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"web_search_call","id":"ws_2","status":"completed"}}"#,
    );
    apply_responses(
        &mut acc,
        "response.completed",
        r#"{"type":"response.completed","response":{"status":"completed"}}"#,
    );
    assert_eq!(
        acc.into_response().unwrap().stop_reason,
        Some(StopReason::PauseTurn)
    );

    // When visible text also arrives, response.web_search_call.completed stays Stop.
    let mut acc = ResponsesAccumulator::new(responses_scope());
    apply_responses(
        &mut acc,
        "response.web_search_call.completed",
        r#"{"type":"response.web_search_call.completed","output_index":0,"item_id":"ws_3"}"#,
    );
    apply_responses(
        &mut acc,
        "response.output_text.delta",
        r#"{"type":"response.output_text.delta","delta":"Search result summary."}"#,
    );
    apply_responses(
        &mut acc,
        "response.completed",
        r#"{"type":"response.completed","response":{"status":"completed"}}"#,
    );
    assert_eq!(
        acc.into_response().unwrap().stop_reason,
        Some(StopReason::Stop)
    );
}

#[test]
fn unknown_assistant_phase_is_preserved_in_output_and_minimal_stream() {
    // Terminal output_item.done preserves unknown phase verbatim.
    let mut acc = ResponsesAccumulator::new(responses_scope());
    apply_responses(
        &mut acc,
        "response.output_item.done",
        r#"{"type":"response.output_item.done","output_index":0,"item":{"type":"message","id":"msg_u1","role":"assistant","phase":"planning_step","content":[{"type":"output_text","text":"Plan."}]}}"#,
    );
    apply_responses(
        &mut acc,
        "response.completed",
        r#"{"type":"response.completed","response":{"status":"completed"}}"#,
    );
    let response = acc.into_response().unwrap();
    assert!(matches!(
        &response.items[..],
        [ConversationItem::Assistant(a)]
            if a.content == "Plan." && a.phase == Some(AssistantPhase::Other("planning_step".into()))
    ));

    // Minimal stream (output_item.added + delta, no output_item.done/output) also preserves unknown phase.
    let mut acc = ResponsesAccumulator::new(responses_scope());
    apply_responses(
        &mut acc,
        "response.output_item.added",
        r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"message","id":"msg_u2","phase":"draft_phase"}}"#,
    );
    apply_responses(
        &mut acc,
        "response.output_text.delta",
        r#"{"type":"response.output_text.delta","output_index":0,"item_id":"msg_u2","delta":"Draft."}"#,
    );
    apply_responses(
        &mut acc,
        "response.completed",
        r#"{"type":"response.completed","response":{"status":"completed"}}"#,
    );
    let response = acc.into_response().unwrap();
    assert!(matches!(
        &response.items[..],
        [ConversationItem::Assistant(a)]
            if a.content == "Draft." && a.phase == Some(AssistantPhase::Other("draft_phase".into()))
    ));
}

#[test]
fn legacy_text_deltas_without_added_items_keep_arrival_order() {
    let mut acc = ResponsesAccumulator::new(responses_scope());
    for data in [
        r#"{"output_index":3,"delta":"first "}"#,
        r#"{"output_index":1,"delta":"second"}"#,
    ] {
        apply_responses(&mut acc, "response.output_text.delta", data);
    }
    apply_responses(&mut acc, "response.completed", r#"{"response":{}}"#);
    let response = acc.into_response().unwrap();
    assert!(
        matches!(&response.items[..], [ConversationItem::Assistant(a)] if a.content == "first second" && a.phase.is_none())
    );
}

#[test]
fn compact_output_keeps_each_unindexed_function_call() {
    let mut acc = ResponsesAccumulator::new(responses_scope());
    for (event, data) in [
        (
            "response.output_item.added",
            r#"{"item":{"type":"message","id":"msg","phase":"commentary"}}"#,
        ),
        ("response.output_text.delta", r#"{"delta":"Inspecting."}"#),
        (
            "response.output_item.added",
            r#"{"item":{"type":"function_call","call_id":"a","name":"read_file"}}"#,
        ),
        (
            "response.function_call_arguments.delta",
            r#"{"delta":"{\"file\":1}"}"#,
        ),
        (
            "response.output_item.added",
            r#"{"item":{"type":"function_call","call_id":"b","name":"list_dir"}}"#,
        ),
        (
            "response.function_call_arguments.delta",
            r#"{"delta":"{}"}"#,
        ),
        ("response.done", r#"{"response":{"status":"completed"}}"#),
    ] {
        apply_responses(&mut acc, event, data);
    }
    let response = acc.into_response().unwrap();
    assert!(
        matches!(&response.items[..], [ConversationItem::Assistant(a)] if a.content == "Inspecting." && a.phase == Some(AssistantPhase::Commentary))
    );
    let calls = response.tool_calls();
    let arguments: Vec<_> = calls
        .iter()
        .map(|c| (c.id.as_str(), c.arguments.as_str()))
        .collect();
    assert_eq!(arguments, [("a", r#"{"file":1}"#), ("b", "{}")]);
}

#[test]
fn response_done_cancelled_status_reports_stream_fault() {
    for (event, data) in [
        (
            "response.done",
            r#"{"type":"response.done","response":{"status":"cancelled","end_turn":false}}"#,
        ),
        (
            "response.completed",
            r#"{"type":"response.completed","response":{"status":"cancelled"}}"#,
        ),
    ] {
        let mut acc = ResponsesAccumulator::new(responses_scope());
        apply_responses(&mut acc, event, data);
        assert!(acc.completed);
        assert!(acc.stop_reason.is_none());
        let fault = acc.fault.expect("cancelled status must emit stream fault");
        assert!(!fault.fatal);
    }
}

#[test]
fn delta_only_refusal_stream_preserves_text_and_provider_refusal() {
    let mut acc = ResponsesAccumulator::new(responses_scope());
    for (event, data) in [
        (
            "response.output_item.added",
            r#"{"output_index":0,"item":{"type":"message","id":"msg_refusal"}}"#,
        ),
        (
            "response.refusal.delta",
            r#"{"output_index":0,"item_id":"msg_refusal","delta":"Cannot comply."}"#,
        ),
        ("response.refusal.done", r#"{"output_index":0}"#),
        (
            "response.completed",
            r#"{"response":{"status":"completed","end_turn":false}}"#,
        ),
    ] {
        apply_responses(&mut acc, event, data);
    }
    let response = acc.into_response().unwrap();
    assert_eq!(response.stop_reason, Some(StopReason::ProviderRefusal));
    assert_eq!(response.text(), "Cannot comply.");
}

#[tokio::test]
async fn named_native_binding_replays_and_returns_reasoning_in_the_endpoint_scope() {
    let server = MockServer::start().await;
    let mut config = cfg(&server);
    let scope = config.provider_scope.clone();
    config.provider_scope.provider_id = "named-provider".into();
    let completed =
        format!(r#"{{"type":"response.completed","response":{{"output":[{LEXICAL_REASONING}]}}}}"#);
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(sse_events(&[("response.completed", &completed)])),
        )
        .expect(1)
        .mount(&server)
        .await;
    let handle = SamplerHandle::spawn(config);
    let binding = handle
        .bind_native_turn()
        .await
        .unwrap()
        .for_context(&scope)
        .unwrap();
    let parent_item = ConversationItem::Reasoning(protocol::ReasoningItem {
        scope: scope.clone(),
        encrypted: Some("parent-state".into()),
        id: Some("rs_parent".into()),
        text: None,
        raw: None,
        duration_ms: None,
    });
    let request = ConversationRequest::new(
        scope.clone(),
        vec![parent_item, ConversationItem::user("continue")],
        vec![],
    );
    let mut events = handle.subscribe();
    handle
        .submit_bound_turn(binding, "fork".into(), request.into(), None)
        .unwrap();
    let events = collect_until_terminal(&mut events).await;
    let Some(SamplingEvent::Completed { response, .. }) = events.last() else {
        panic!("expected completed response: {events:?}");
    };
    assert!(matches!(&response.items[0], ConversationItem::Reasoning(item) if item.scope == scope));
    let posts = server.received_requests().await.unwrap();
    assert_eq!(
        posts[0].body_json::<serde_json::Value>().unwrap()["input"][0]["encrypted_content"],
        "parent-state"
    );
}
