use std::time::Duration;

use protocol::{
    ApiBackend, AuthScheme, ConversationItem, ConversationRequest, ProviderScope,
    UsageCompleteness, MAX_PROVIDER_ITEM_BYTES, MAX_PROVIDER_STATE_PER_RESPONSE_BYTES,
};
use sampler::{
    derive_provider_scope, MessagesAccumulator, SamplerConfig, SamplerHandle, SamplingError,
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
        api_backend: ApiBackend::Messages,
        auth_scheme: AuthScheme::XApiKey,
        headers: vec![("anthropic-version".to_string(), "2023-06-01".to_string())],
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
        provider_scope: derive_provider_scope(ApiBackend::Messages, None, "gpt-5", &server.uri())
            .unwrap(),
    }
}

fn req() -> ConversationRequest {
    ConversationRequest::new(
        ProviderScope::new(ApiBackend::Messages, "test", "gpt-5"),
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
            "message_start",
            r#"{"type":"message_start","message":{"usage":{"input_tokens":50}}}"#,
        ),
        (
            "content_block_start",
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
        ),
        (
            "content_block_delta",
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hi"}}"#,
        ),
        (
            "message_delta",
            r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":3}}"#,
        ),
        ("message_stop", r#"{"type":"message_stop"}"#),
    ]);
    Mock::given(method("POST"))
        .and(path("/messages"))
        .and(header("x-api-key", "test-key"))
        .and(header("anthropic-version", "2023-06-01"))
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
            assert_eq!(response.usage.as_ref().unwrap().input_tokens, Some(50));
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn model_context_window_stop_is_context_overflow() {
    let server = MockServer::start().await;
    let body = sse_events(&[
        (
            "message_delta",
            r#"{"type":"message_delta","delta":{"stop_reason":"model_context_window_exceeded"},"usage":{"output_tokens":3}}"#,
        ),
        ("message_stop", r#"{"type":"message_stop"}"#),
    ]);
    Mock::given(method("POST"))
        .and(path("/messages"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(body),
        )
        .mount(&server)
        .await;
    let handle = SamplerHandle::spawn(cfg(&server));
    let mut rx = handle.subscribe();
    handle.submit("max-context".into(), req());
    let events = collect_until_terminal(&mut rx).await;
    assert!(matches!(
        events.last(),
        Some(SamplingEvent::Error {
            error: SamplingError::ContextWindowExceeded,
            ..
        })
    ));
}

#[tokio::test]
async fn model_context_window_stop_with_tool_call_is_overflow() {
    let server = MockServer::start().await;
    let body = sse_events(&[
        (
            "content_block_start",
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"c1","name":"read_file","input":{}}}"#,
        ),
        (
            "content_block_delta",
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"target"}}"#,
        ),
        (
            "message_delta",
            r#"{"type":"message_delta","delta":{"stop_reason":"model_context_window_exceeded"},"usage":{"output_tokens":3}}"#,
        ),
        ("message_stop", r#"{"type":"message_stop"}"#),
    ]);
    Mock::given(method("POST"))
        .and(path("/messages"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(body),
        )
        .mount(&server)
        .await;
    let handle = SamplerHandle::spawn(cfg(&server));
    let mut rx = handle.subscribe();
    handle.submit("max-context-with-tool".into(), req());
    let events = collect_until_terminal(&mut rx).await;

    match events.last() {
        Some(SamplingEvent::Error { error, .. }) => {
            assert!(
                matches!(error, SamplingError::ContextWindowExceeded),
                "{error:?}"
            );
            assert!(error.is_context_overflow_hint());
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn messages_error_event_is_overflow() {
    let server = MockServer::start().await;
    let body = sse_events(&[(
        "error",
        r#"{"type":"error","error":{"type":"invalid_request_error","message":"prompt is too long"}}"#,
    )]);
    Mock::given(method("POST"))
        .and(path("/messages"))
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
    handle.submit("messages-error".into(), req());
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
async fn messages_refusal_is_fatal() {
    let server = MockServer::start().await;
    let body = sse_events(&[
        (
            "message_delta",
            r#"{"type":"message_delta","delta":{"stop_reason":"refusal","stop_details":{"type":"refusal","explanation":"policy"}},"usage":{"output_tokens":1}}"#,
        ),
        ("message_stop", r#"{"type":"message_stop"}"#),
    ]);
    Mock::given(method("POST"))
        .and(path("/messages"))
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
    handle.submit("messages-refusal".into(), req());
    let events = collect_until_terminal(&mut rx).await;
    match events.last() {
        Some(SamplingEvent::Error { error, .. }) => {
            let message = error.to_string();
            assert!(message.contains("refusal"), "{message}");
            assert!(message.contains("policy"), "{message}");
            assert!(!error.is_context_overflow_hint(), "{message}");
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn messages_sensitive_is_fatal() {
    let server = MockServer::start().await;
    let body = sse_events(&[
        (
            "message_delta",
            r#"{"type":"message_delta","delta":{"stop_reason":"sensitive"},"usage":{"output_tokens":1}}"#,
        ),
        ("message_stop", r#"{"type":"message_stop"}"#),
    ]);
    Mock::given(method("POST"))
        .and(path("/messages"))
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
    handle.submit("messages-sensitive".into(), req());
    let events = collect_until_terminal(&mut rx).await;
    match events.last() {
        Some(SamplingEvent::Error { error, .. }) => {
            let message = error.to_string();
            assert!(message.contains("sensitive"), "{message}");
            assert!(!matches!(error, SamplingError::ContextWindowExceeded));
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn messages_unknown_stop_reason_is_fatal() {
    let server = MockServer::start().await;
    let body = sse_events(&[
        (
            "message_delta",
            r#"{"type":"message_delta","delta":{"stop_reason":"gateway_done"},"usage":{"output_tokens":1}}"#,
        ),
        ("message_stop", r#"{"type":"message_stop"}"#),
    ]);
    Mock::given(method("POST"))
        .and(path("/messages"))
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
    handle.submit("messages-unknown-stop".into(), req());
    let events = collect_until_terminal(&mut rx).await;
    assert!(events
        .iter()
        .all(|event| !matches!(event, SamplingEvent::Retrying { .. })));
    match events.last() {
        Some(SamplingEvent::Error { error, .. }) => {
            let message = error.to_string();
            assert!(
                message.contains("Provider stop_reason: gateway_done"),
                "{message}"
            );
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn accumulates_tool_use_arguments() {
    let server = MockServer::start().await;
    let body = sse_events(&[
        (
            "content_block_start",
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"c1","name":"read_file","input":{}}}"#,
        ),
        (
            "content_block_delta",
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"file_path\":\"a.rs\"}"}}"#,
        ),
        ("message_stop", r#"{"type":"message_stop"}"#),
    ]);
    Mock::given(method("POST"))
        .and(path("/messages"))
        .and(header("x-api-key", "test-key"))
        .and(header("anthropic-version", "2023-06-01"))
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

#[tokio::test]
async fn thinking_delta_emits_reasoning_and_is_excluded_from_content() {
    let server = MockServer::start().await;
    let body = sse_events(&[
        (
            "content_block_start",
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}"#,
        ),
        (
            "content_block_delta",
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"secret-thought"}}"#,
        ),
        (
            "content_block_start",
            r#"{"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}"#,
        ),
        (
            "content_block_delta",
            r#"{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"Hi"}}"#,
        ),
        ("message_stop", r#"{"type":"message_stop"}"#),
    ]);
    Mock::given(method("POST"))
        .and(path("/messages"))
        .and(header("x-api-key", "test-key"))
        .and(header("anthropic-version", "2023-06-01"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(body),
        )
        .mount(&server)
        .await;

    let handle = SamplerHandle::spawn(cfg(&server));
    let mut rx = handle.subscribe();
    handle.submit("r3".into(), req());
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
    assert_eq!(thoughts, vec![("r3", "secret-thought")]);
    match evs.last() {
        Some(SamplingEvent::Completed { response, .. }) => {
            assert_eq!(response.text(), "Hi");
            assert!(!response.text().contains("secret-thought"));
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn mixed_text_and_tool_blocks_do_not_pad_placeholder_tools() {
    let server = MockServer::start().await;
    let body = sse_events(&[
        (
            "content_block_start",
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
        ),
        (
            "content_block_delta",
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hi"}}"#,
        ),
        (
            "content_block_start",
            r#"{"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"c1","name":"read_file","input":{}}}"#,
        ),
        (
            "content_block_delta",
            r#"{"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"file_path\":\"a.rs\"}"}}"#,
        ),
        ("message_stop", r#"{"type":"message_stop"}"#),
    ]);
    Mock::given(method("POST"))
        .and(path("/messages"))
        .and(header("x-api-key", "test-key"))
        .and(header("anthropic-version", "2023-06-01"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(body),
        )
        .mount(&server)
        .await;

    let handle = SamplerHandle::spawn(cfg(&server));
    let mut rx = handle.subscribe();
    handle.submit("r4".into(), req());
    let evs = collect_until_terminal(&mut rx).await;
    match evs.last() {
        Some(SamplingEvent::Completed { response, .. }) => {
            assert_eq!(response.text(), "Hi");
            assert_eq!(response.tool_calls().len(), 1);
            assert_eq!(response.tool_calls()[0].id, "c1");
            assert_eq!(response.tool_calls()[0].name, "read_file");
            assert_eq!(
                response.tool_calls()[0].arguments,
                r#"{"file_path":"a.rs"}"#
            );
            assert!(response
                .tool_calls()
                .iter()
                .all(|t| !t.id.is_empty() && !t.name.is_empty()));
        }
        other => panic!("{other:?}"),
    }
}

fn messages_scope() -> ProviderScope {
    ProviderScope::new(ApiBackend::Messages, "anthropic", "claude-test")
}

fn apply_messages(acc: &mut MessagesAccumulator, event: &str, data: &str) {
    let value: serde_json::Value = serde_json::from_str(data).unwrap();
    acc.apply(event, &value).unwrap();
}

#[test]
fn signature_item_limit_is_enforced_before_terminal_event() {
    let sentinel = "SIGNATURE-SENTINEL-DO-NOT-ECHO";
    let signature = format!("{sentinel}{}", "x".repeat(MAX_PROVIDER_ITEM_BYTES));
    let value = serde_json::json!({
        "index": 0,
        "delta": {"type": "signature_delta", "signature": signature}
    });
    let mut acc = MessagesAccumulator::new(messages_scope());
    let err = match acc.apply("content_block_delta", &value) {
        Ok(_) => panic!("signature must be rejected immediately"),
        Err(error) => error,
    };
    let rendered = format!("{err} {err:?}");
    assert!(!rendered.contains(sentinel), "{rendered}");
    assert!(acc.signatures.is_empty());
}

#[test]
fn signature_aggregate_limit_is_enforced_before_terminal_event() {
    let mut acc = MessagesAccumulator::new(messages_scope());
    let signature = "x".repeat(MAX_PROVIDER_ITEM_BYTES);
    for index in 0..8 {
        let value = serde_json::json!({
            "index": index,
            "delta": {"type": "signature_delta", "signature": signature}
        });
        acc.apply("content_block_delta", &value).unwrap();
    }
    assert_eq!(
        acc.signatures.values().map(String::len).sum::<usize>(),
        MAX_PROVIDER_STATE_PER_RESPONSE_BYTES
    );
    let value = serde_json::json!({
        "index": 8,
        "delta": {"type": "signature_delta", "signature": signature}
    });
    let err = match acc.apply("content_block_delta", &value) {
        Ok(_) => panic!("aggregate state must be rejected immediately"),
        Err(error) => error,
    };
    assert!(matches!(
        err,
        protocol::ProviderStateError::ResponseTooLarge { .. }
    ));
    assert!(!acc.signatures.contains_key(&8));
}

#[test]
fn thinking_signature_is_captured_into_reasoning_item() {
    let mut acc = MessagesAccumulator::new(messages_scope());
    apply_messages(
        &mut acc,
        "content_block_start",
        r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking"}}"#,
    );
    apply_messages(
        &mut acc,
        "content_block_delta",
        r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"deep"}}"#,
    );
    apply_messages(
        &mut acc,
        "content_block_delta",
        r#"{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig-9"}}"#,
    );
    apply_messages(
        &mut acc,
        "content_block_stop",
        r#"{"type":"content_block_stop","index":0}"#,
    );
    apply_messages(
        &mut acc,
        "content_block_start",
        r#"{"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}"#,
    );
    apply_messages(
        &mut acc,
        "content_block_delta",
        r#"{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"answer"}}"#,
    );
    apply_messages(
        &mut acc,
        "message_delta",
        r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"}}"#,
    );
    let response = acc.into_response().unwrap();
    assert_eq!(response.items.len(), 2);
    match &response.items[0] {
        ConversationItem::Reasoning(r) => {
            assert_eq!(r.scope, messages_scope());
            assert_eq!(r.text.as_deref(), Some("deep"));
            assert_eq!(r.encrypted.as_deref(), Some("sig-9"));
            assert!(r.duration_ms.is_some());
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(response.text(), "answer");
    assert!(!response.text().contains("deep"));
}

#[test]
fn signature_delta_appends_instead_of_replacing() {
    let mut acc = MessagesAccumulator::new(messages_scope());
    apply_messages(
        &mut acc,
        "content_block_start",
        r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking"}}"#,
    );
    apply_messages(
        &mut acc,
        "content_block_delta",
        r#"{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig-"}}"#,
    );
    apply_messages(
        &mut acc,
        "content_block_delta",
        r#"{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"9"}}"#,
    );
    let response = acc.into_response().unwrap();
    match &response.items[0] {
        ConversationItem::Reasoning(r) => {
            assert_eq!(r.encrypted.as_deref(), Some("sig-9"));
            assert_eq!(r.duration_ms, None);
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn text_thinking_text_keeps_provider_block_order() {
    let mut acc = MessagesAccumulator::new(messages_scope());
    apply_messages(
        &mut acc,
        "content_block_start",
        r#"{"type":"content_block_start","index":0,"content_block":{"type":"text"}}"#,
    );
    apply_messages(
        &mut acc,
        "content_block_delta",
        r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"before"}}"#,
    );
    apply_messages(
        &mut acc,
        "content_block_start",
        r#"{"type":"content_block_start","index":1,"content_block":{"type":"thinking"}}"#,
    );
    apply_messages(
        &mut acc,
        "content_block_delta",
        r#"{"type":"content_block_delta","index":1,"delta":{"type":"thinking_delta","thinking":"mid"}}"#,
    );
    apply_messages(
        &mut acc,
        "content_block_delta",
        r#"{"type":"content_block_delta","index":1,"delta":{"type":"signature_delta","signature":"sig"}}"#,
    );
    apply_messages(
        &mut acc,
        "content_block_start",
        r#"{"type":"content_block_start","index":2,"content_block":{"type":"text"}}"#,
    );
    apply_messages(
        &mut acc,
        "content_block_delta",
        r#"{"type":"content_block_delta","index":2,"delta":{"type":"text_delta","text":"after"}}"#,
    );
    let response = acc.into_response().unwrap();
    assert_eq!(response.items.len(), 3);
    match &response.items[0] {
        ConversationItem::Assistant(a) => assert_eq!(a.content, "before"),
        other => panic!("{other:?}"),
    }
    match &response.items[1] {
        ConversationItem::Reasoning(r) => {
            assert_eq!(r.text.as_deref(), Some("mid"));
            assert_eq!(r.encrypted.as_deref(), Some("sig"));
            assert!(r.duration_ms.is_some());
        }
        other => panic!("{other:?}"),
    }
    match &response.items[2] {
        ConversationItem::Assistant(a) => assert_eq!(a.content, "after"),
        other => panic!("{other:?}"),
    }
    assert_eq!(response.text(), "beforeafter");
}

#[test]
fn pc_usage_stream_fields() {
    for written in [None, Some(0u64), Some(3)] {
        let mut acc = MessagesAccumulator::new(messages_scope());
        let mut observed = serde_json::json!({"input_tokens": 10, "cache_read_input_tokens": 5});
        if let Some(written) = written {
            observed["cache_creation_input_tokens"] = written.into();
        }
        let event = serde_json::json!({"type": "message_start", "message": {"usage": observed}});
        apply_messages(&mut acc, "message_start", &event.to_string());
        apply_messages(
            &mut acc,
            "message_delta",
            r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":2}}"#,
        );
        let usage = acc.into_response().unwrap().usage.unwrap();
        let input = 15 + written.unwrap_or(0);
        assert_eq!(usage.input_tokens, Some(input));
        assert_eq!(usage.cached_input_tokens, Some(5));
        assert_eq!(usage.completeness, UsageCompleteness::Complete);
        assert_eq!(usage.authoritative_context_total(), Some(input + 2));
        let serialized = serde_json::to_value(&usage).unwrap();
        assert_eq!(
            serialized.get("cache_creation_input_tokens"),
            written.map(serde_json::Value::from).as_ref()
        );
    }
}

#[test]
fn messages_cache_tokens_are_added_into_input() {
    let mut acc = MessagesAccumulator::new(messages_scope());
    apply_messages(
        &mut acc,
        "message_start",
        r#"{"type":"message_start","message":{"usage":{"input_tokens":10,"cache_read_input_tokens":5,"cache_creation_input_tokens":3}}}"#,
    );
    apply_messages(
        &mut acc,
        "content_block_start",
        r#"{"type":"content_block_start","index":0,"content_block":{"type":"text"}}"#,
    );
    apply_messages(
        &mut acc,
        "content_block_delta",
        r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"ok"}}"#,
    );
    apply_messages(
        &mut acc,
        "message_delta",
        r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":2}}"#,
    );
    let response = acc.into_response().unwrap();
    let usage = response.usage.as_ref().expect("usage");
    assert_eq!(usage.input_tokens, Some(18));
    assert_eq!(usage.output_tokens, Some(2));
    assert_eq!(usage.cached_input_tokens, Some(5));
    assert_eq!(usage.completeness, UsageCompleteness::Complete);
    assert_eq!(usage.authoritative_context_total(), Some(20));
}

#[test]
fn messages_cache_and_output_without_input_tokens_is_partial() {
    let mut acc = MessagesAccumulator::new(messages_scope());
    apply_messages(
        &mut acc,
        "message_start",
        r#"{"type":"message_start","message":{"usage":{"cache_read_input_tokens":5,"cache_creation_input_tokens":3}}}"#,
    );
    apply_messages(
        &mut acc,
        "message_delta",
        r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":2}}"#,
    );
    let response = acc.into_response().unwrap();
    let usage = response.usage.as_ref().expect("usage");
    assert_eq!(usage.input_tokens, Some(8));
    assert!(usage.input_tokens_synthesized);
    assert_eq!(usage.output_tokens, Some(2));
    assert_eq!(usage.cached_input_tokens, Some(5));
    assert_eq!(usage.completeness, UsageCompleteness::Partial);
    assert_eq!(usage.authoritative_context_total(), None);
}

#[test]
fn messages_all_zero_usage_is_missing() {
    let mut acc = MessagesAccumulator::new(messages_scope());
    apply_messages(
        &mut acc,
        "message_start",
        r#"{"type":"message_start","message":{"usage":{"input_tokens":0,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}}"#,
    );
    apply_messages(
        &mut acc,
        "message_delta",
        r#"{"type":"message_delta","usage":{"output_tokens":0}}"#,
    );
    let response = acc.into_response().unwrap();
    let usage = response.usage.as_ref().expect("usage");
    assert_eq!(usage.input_tokens, Some(0));
    assert_eq!(usage.output_tokens, Some(0));
    assert_eq!(usage.completeness, UsageCompleteness::Missing);
    assert_eq!(usage.authoritative_context_total(), None);
}

#[test]
fn messages_only_cache_fields_is_not_complete() {
    let mut acc = MessagesAccumulator::new(messages_scope());
    apply_messages(
        &mut acc,
        "message_start",
        r#"{"type":"message_start","message":{"usage":{"cache_read_input_tokens":5,"cache_creation_input_tokens":3}}}"#,
    );
    let response = acc.into_response().unwrap();
    let usage = response.usage.as_ref().expect("usage");
    assert_eq!(usage.input_tokens, Some(8));
    assert_eq!(usage.cached_input_tokens, Some(5));
    assert!(usage.output_tokens.is_none());
    assert_ne!(usage.completeness, UsageCompleteness::Complete);
    assert_eq!(usage.completeness, UsageCompleteness::Partial);
    assert_eq!(usage.authoritative_context_total(), None);
}

#[test]
fn pause_turn_is_a_normal_stop() {
    let mut acc = MessagesAccumulator::new(messages_scope());
    apply_messages(
        &mut acc,
        "message_delta",
        r#"{"type":"message_delta","delta":{"stop_reason":"pause_turn"}}"#,
    );
    assert_eq!(acc.stop_reason, Some(protocol::StopReason::Stop));
    assert!(acc.fault.is_none());
}

#[test]
fn redacted_thinking_is_stored_for_replay() {
    let mut acc = MessagesAccumulator::new(messages_scope());
    apply_messages(
        &mut acc,
        "content_block_start",
        r#"{"type":"content_block_start","index":0,"content_block":{"type":"redacted_thinking","data":"opaque-data"}}"#,
    );
    apply_messages(
        &mut acc,
        "content_block_start",
        r#"{"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"c1","name":"read_file","input":{}}}"#,
    );
    let response = acc.into_response().unwrap();
    match &response.items[0] {
        ConversationItem::Reasoning(reasoning) => {
            assert_eq!(reasoning.text.as_deref(), Some("[Reasoning redacted]"));
            assert!(reasoning.encrypted.is_none());
            let raw = reasoning.raw.as_ref().expect("redacted raw").as_json_str();
            let value: serde_json::Value = serde_json::from_str(raw).unwrap();
            assert_eq!(value["type"], "redacted_thinking");
            assert_eq!(value["data"], "opaque-data");
        }
        other => panic!("{other:?}"),
    }
    let req = ConversationRequest::new(messages_scope(), response.items, vec![]);
    let body = protocol::conversation::messages::encode_messages(&req).unwrap();
    let messages = body["messages"].as_array().unwrap();
    let assistant = messages.iter().find(|m| m["role"] == "assistant").unwrap();
    let content = assistant["content"].as_array().unwrap();
    assert_eq!(content[0]["type"], "redacted_thinking");
    assert_eq!(content[0]["data"], "opaque-data");
    assert_eq!(content[1]["type"], "tool_use");
    assert!(content.iter().all(|block| block["type"] != "thinking"));
}

#[test]
fn redacted_thinking_item_limit_is_enforced() {
    let data = "x".repeat(MAX_PROVIDER_ITEM_BYTES);
    let value = serde_json::json!({
        "index": 0,
        "content_block": {"type": "redacted_thinking", "data": data}
    });
    let mut acc = MessagesAccumulator::new(messages_scope());
    let err = match acc.apply("content_block_start", &value) {
        Ok(_) => panic!("redacted payload must be rejected immediately"),
        Err(error) => error,
    };
    assert!(matches!(
        err,
        protocol::ProviderStateError::ItemTooLarge {
            kind: "reasoning",
            ..
        }
    ));
    assert!(acc.redacted.is_empty());
}

#[test]
fn emits_tool_done_on_content_block_stop_before_message_stop() {
    let mut acc = sampler::MessagesAccumulator::new(ProviderScope::new(
        ApiBackend::Messages,
        "anthropic",
        "claude",
    ));
    acc.apply(
        "content_block_start",
        &serde_json::json!({"index": 0, "content_block": {"type": "tool_use", "id": "tu_1", "name": "list_dir"}}),
    ).unwrap();
    acc.apply(
        "content_block_delta",
        &serde_json::json!({"index": 0, "delta": {"type": "input_json_delta", "partial_json": "{\"file_path\":\".\"}"}}),
    ).unwrap();
    let deltas = acc
        .apply("content_block_stop", &serde_json::json!({"index": 0}))
        .unwrap();
    assert_eq!(deltas.len(), 1);
    match &deltas[0] {
        sampler::Delta::ToolDone { index, call } => {
            assert_eq!(*index, 0);
            assert_eq!(call.id, "tu_1");
            assert_eq!(call.name, "list_dir");
            assert_eq!(call.arguments, r#"{"file_path":"."}"#);
        }
        other => panic!("expected ToolDone, got {other:?}"),
    }
    assert!(!acc.stopped);
}

fn fallback_ok() -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_string(sse_events(&[("message_stop", "{}")]))
}

fn fallback_rejection() -> ResponseTemplate {
    ResponseTemplate::new(400).set_body_string("UNKNOWN CACHE_CONTROL")
}

async fn fallback_server(responses: Vec<ResponseTemplate>) -> MockServer {
    let server = MockServer::start().await;
    let queue = std::sync::Mutex::new(std::collections::VecDeque::from(responses));
    Mock::given(method("POST"))
        .respond_with(move |_: &wiremock::Request| {
            queue
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(fallback_ok)
        })
        .mount(&server)
        .await;
    server
}

async fn fallback_bodies(server: &MockServer) -> Vec<bool> {
    server
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .map(|request| {
            let body: serde_json::Value = request.body_json().unwrap();
            body.pointer("/messages/0/content/0/cache_control")
                .is_some()
        })
        .collect()
}

async fn fallback_turn(handle: &SamplerHandle, id: &str) -> Vec<SamplingEvent> {
    let mut rx = handle.subscribe();
    handle.submit(id.into(), req());
    collect_until_terminal(&mut rx).await
}

#[tokio::test]
async fn pc_fallback_basic_then_off() {
    let server = fallback_server(vec![fallback_rejection(), fallback_ok()]).await;
    let handle = SamplerHandle::spawn(cfg(&server));
    let first = fallback_turn(&handle, "first").await;
    fallback_turn(&handle, "next").await;
    assert_eq!(fallback_bodies(&server).await, [true, false, false]);
    assert!(matches!(
        first.last(),
        Some(SamplingEvent::Completed { .. })
    ));
    assert_eq!(
        first
            .iter()
            .filter(|e| matches!(e, SamplingEvent::StreamStarted { .. }))
            .count(),
        1
    );
}

#[tokio::test]
async fn pc_fallback_transient_keeps_format() {
    let server = fallback_server(vec![
        fallback_rejection(),
        ResponseTemplate::new(503),
        fallback_ok(),
    ])
    .await;
    let handle = SamplerHandle::spawn(cfg(&server));
    let first = fallback_turn(&handle, "first").await;
    fallback_turn(&handle, "next").await;
    assert_eq!(fallback_bodies(&server).await, [true, false, false, false]);
    let sent = server.received_requests().await.unwrap();
    let mut first_body: serde_json::Value = sent[0].body_json().unwrap();
    first_body["messages"][0]["content"][0]
        .as_object_mut()
        .unwrap()
        .remove("cache_control");
    assert_eq!(
        sent[1].body_json::<serde_json::Value>().unwrap(),
        first_body
    );
    assert_eq!(sent[2].body, sent[1].body);
    assert_eq!(
        first
            .iter()
            .filter(|e| matches!(e, SamplingEvent::Retrying { .. }))
            .count(),
        1
    );
}

#[tokio::test]
async fn pc_fallback_stream_terminal() {
    let output = sse_events(&[(
        "content_block_delta",
        r#"{"index":0,"delta":{"type":"text_delta","text":"hello"}}"#,
    )]);
    for body in [
        output.clone(),
        output
            + &sse_events(&[(
                "error",
                r#"{"error":{"type":"bad_request_error","message":"bad stream"}}"#,
            )]),
    ] {
        let server = fallback_server(vec![
            fallback_rejection(),
            ResponseTemplate::new(200).set_body_string(body),
        ])
        .await;
        let handle = SamplerHandle::spawn(cfg(&server));
        assert!(matches!(
            fallback_turn(&handle, "first").await.last(),
            Some(SamplingEvent::Error { .. })
        ));
        fallback_turn(&handle, "next").await;
        assert_eq!(fallback_bodies(&server).await, [true, false, true]);
    }
}

#[tokio::test]
async fn pc_fallback_reject_twice_and_unrelated() {
    for (responses, expected) in [
        (
            vec![fallback_rejection(), fallback_rejection()],
            vec![true, false, true],
        ),
        (
            vec![ResponseTemplate::new(400).set_body_string("invalid model")],
            vec![true, true],
        ),
    ] {
        let server = fallback_server(responses).await;
        let handle = SamplerHandle::spawn(cfg(&server));
        assert!(matches!(
            fallback_turn(&handle, "first").await.last(),
            Some(SamplingEvent::Error { .. })
        ));
        fallback_turn(&handle, "next").await;
        assert_eq!(fallback_bodies(&server).await, expected);
    }
}

#[tokio::test]
async fn pc_fallback_without_markers() {
    let server = fallback_server(vec![fallback_rejection()]).await;
    let handle = SamplerHandle::spawn(cfg(&server));
    let mut request = req();
    request.prompt_cache_options = Some(protocol::PromptCacheWireOptions {
        enabled: false,
        send_prompt_cache_key: false,
        apply_messages_cache_control: false,
        openai_breakpoints: None,
    });
    let mut rx = handle.subscribe();
    handle.submit("no-markers".into(), request);
    let events = collect_until_terminal(&mut rx).await;
    assert!(matches!(events.last(), Some(SamplingEvent::Error { .. })));
    assert_eq!(fallback_bodies(&server).await, [false]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pc_fallback_old_binding_keeps_original_limit() {
    for use_switch in [false, true] {
        let server = fallback_server(vec![fallback_rejection(), fallback_ok()]).await;
        let handle = SamplerHandle::spawn(cfg(&server));
        let old = handle.bind_native_turn().await.unwrap();
        if use_switch {
            handle.apply_prompt_cache_switch(false).await.unwrap();
            handle.apply_prompt_cache_switch(true).await.unwrap();
        } else {
            handle.update_endpoint(handle.current_endpoint()).unwrap();
        }
        let mut rx = handle.subscribe();
        for id in ["old", "old-again"] {
            let request = ConversationRequest::new(
                old.replay_scope().clone(),
                vec![ConversationItem::user("hi")],
                vec![],
            );
            handle
                .submit_bound_turn(old.clone(), id.into(), request.into(), None)
                .unwrap();
            assert!(matches!(
                collect_until_terminal(&mut rx).await.last(),
                Some(SamplingEvent::Completed { .. })
            ));
        }
        fallback_turn(&handle, "current").await;
        assert_eq!(fallback_bodies(&server).await, [true, false, false, true]);
    }
}

// Hold the SSE connection after its headers so cancellation and epoch changes
// occur after the server accepted the downgraded body and before message_stop.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pc_fallback_race_and_cancel() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    for cancel in [false, true] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let (release, gate) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let mut gate = Some(gate);
            let mut sent = Vec::new();
            for index in 0..3 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut input = Vec::new();
                let mut buffer = [0; 1024];
                let body = loop {
                    let n = socket.read(&mut buffer).await.unwrap();
                    assert!(n > 0);
                    input.extend_from_slice(&buffer[..n]);
                    if let Some(end) = input.windows(4).position(|w| w == b"\r\n\r\n") {
                        if let Ok(body) =
                            serde_json::from_slice::<serde_json::Value>(&input[end + 4..])
                        {
                            break body;
                        }
                    }
                };
                sent.push(
                    body.pointer("/messages/0/content/0/cache_control")
                        .is_some(),
                );
                if index == 0 {
                    socket.write_all(b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\nunsupported cache_control").await.unwrap();
                } else {
                    socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n").await.unwrap();
                    if index == 1 {
                        gate.take().unwrap().await.unwrap();
                    }
                    let _ = socket.write_all(b"event: message_stop\ndata: {}\n\n").await;
                }
            }
            sent
        });
        let unused = MockServer::start().await;
        let mut config = cfg(&unused);
        config.base_url = base_url;
        let handle = SamplerHandle::spawn(config);
        let mut events = handle.subscribe();
        handle.submit("old".into(), req());
        assert!(matches!(
            timeout(Duration::from_secs(3), events.recv())
                .await
                .unwrap()
                .unwrap(),
            SamplingEvent::StreamStarted { .. }
        ));
        if cancel {
            handle.cancel("old");
            assert!(matches!(
                collect_until_terminal(&mut events).await.last(),
                Some(SamplingEvent::Error {
                    error: SamplingError::Cancelled,
                    ..
                })
            ));
            release.send(()).unwrap();
        } else {
            handle.update_endpoint(handle.current_endpoint()).unwrap();
            release.send(()).unwrap();
            assert!(matches!(
                collect_until_terminal(&mut events).await.last(),
                Some(SamplingEvent::Completed { .. })
            ));
        }
        fallback_turn(&handle, "next").await;
        assert_eq!(server.await.unwrap(), [true, false, true]);
    }
}

#[tokio::test]
async fn pc_fallback_redirected_get_cannot_reject_post_markers() {
    let server = fallback_server(vec![
        ResponseTemplate::new(303).insert_header("Location", "/messages"),
        fallback_ok(),
    ])
    .await;
    Mock::given(method("GET"))
        .and(path("/messages"))
        .respond_with(fallback_rejection())
        .mount(&server)
        .await;
    let handle = SamplerHandle::spawn(cfg(&server));
    let first = fallback_turn(&handle, "redirect").await;
    fallback_turn(&handle, "after").await;
    let requests = server.received_requests().await.unwrap();
    assert_eq!(
        requests
            .iter()
            .map(|r| r.method.as_str())
            .collect::<Vec<_>>(),
        ["POST", "GET", "POST"]
    );
    assert!(requests[1].body.is_empty());
    assert!(matches!(first.last(), Some(SamplingEvent::Error { .. })));
    assert!(requests[2]
        .body_json::<serde_json::Value>()
        .unwrap()
        .pointer("/messages/0/content/0/cache_control")
        .is_some());
}

#[tokio::test]
async fn pc_fallback_redirected_success_cannot_confirm_endpoint_format() {
    for status in [303, 307] {
        let target = MockServer::start().await;
        let expected_method = if status == 307 { "POST" } else { "GET" };
        Mock::given(method(expected_method))
            .respond_with(fallback_ok())
            .expect(1)
            .mount(&target)
            .await;
        let server = fallback_server(vec![
            fallback_rejection(),
            ResponseTemplate::new(status).insert_header("location", target.uri()),
            fallback_ok(),
        ])
        .await;
        let mut config = cfg(&server);
        config.auth_scheme = AuthScheme::Bearer;
        let handle = SamplerHandle::spawn(config);
        let first = fallback_turn(&handle, "redirect").await;
        fallback_turn(&handle, "after").await;
        assert!(matches!(
            first.last(),
            Some(SamplingEvent::Completed { .. })
        ));
        assert_eq!(fallback_bodies(&server).await, [true, false, true]);
        let direct = server.received_requests().await.unwrap();
        assert!(direct
            .iter()
            .all(|r| r.headers.contains_key("authorization")));
        assert!(!target.received_requests().await.unwrap()[0]
            .headers
            .contains_key("authorization"));
        target.verify().await;
    }
}

#[tokio::test]
async fn x_api_key_blocks_cross_origin_redirect_without_leaking_key() {
    let target = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&target)
        .await;

    let origin = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/messages"))
        .respond_with(ResponseTemplate::new(307).insert_header("location", target.uri()))
        .expect(1)
        .mount(&origin)
        .await;

    let mut config = cfg(&origin);
    config.auth_scheme = AuthScheme::XApiKey;
    config.api_key = Some("secret-x-api-key".into());
    let handle = SamplerHandle::spawn(config);
    let events = fallback_turn(&handle, "redirect-x-api-key").await;
    assert!(
        matches!(
            events.last(),
            Some(SamplingEvent::Error { error: SamplingError::Api { status: 307, message, .. }, .. })
                if message.contains("sensitive headers")
        ),
        "cross-origin redirect with XApiKey must be blocked with sensitive-headers diagnostic: {events:?}"
    );
    target.verify().await;
}
