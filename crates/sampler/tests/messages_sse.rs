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
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"target_file\":\"a.rs\"}"}}"#,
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
                r#"{"target_file":"a.rs"}"#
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
            r#"{"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"target_file\":\"a.rs\"}"}}"#,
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
                r#"{"target_file":"a.rs"}"#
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
        &serde_json::json!({"index": 0, "delta": {"type": "input_json_delta", "partial_json": "{\"target_directory\":\".\"}"}}),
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
            assert_eq!(call.arguments, r#"{"target_directory":"."}"#);
        }
        other => panic!("expected ToolDone, got {other:?}"),
    }
    assert!(!acc.stopped);
}
