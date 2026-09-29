use std::time::{Duration, Instant};

use protocol::{
    ApiBackend, AuthScheme, ConversationItem, ConversationRequest, ProviderScope, StopReason,
    UsageCompleteness,
};
use sampler::{
    derive_provider_scope, ChatCompletionsAccumulator, SamplerConfig, SamplerHandle, SamplingError,
    SamplingEvent,
};
use tokio::time::timeout;
use wiremock::matchers::{header, method, path, query_param};
use wiremock::{Match, Mock, MockServer, Request, ResponseTemplate};

struct HeaderAbsent(&'static str);

impl Match for HeaderAbsent {
    fn matches(&self, request: &Request) -> bool {
        !request.headers.contains_key(self.0)
    }
}

struct BodyLacks(&'static str);

impl Match for BodyLacks {
    fn matches(&self, request: &Request) -> bool {
        let body = String::from_utf8_lossy(&request.body);
        !body.contains(self.0)
    }
}

fn cfg(server: &MockServer) -> SamplerConfig {
    SamplerConfig {
        base_url: server.uri(),
        api_key: Some("test-key".into()),
        model: "grok-4".into(),
        api_backend: ApiBackend::ChatCompletions,
        auth_scheme: AuthScheme::Bearer,
        headers: Vec::new(),
        query_params: Vec::new(),
        context_window: 256_000,
        context_window_overridden: true,
        max_completion_tokens: 8_192,
        max_completion_tokens_overridden: true,
        auto_compact_threshold_percent: 85,
        model_discovery: false,
        models_url: None,
        models_inherit_request_config: false,
        include_stream_options: true,
        accepts_images: true,
        generation: 0,
        provider_scope: derive_provider_scope(
            ApiBackend::ChatCompletions,
            None,
            "grok-4",
            &server.uri(),
        )
        .unwrap(),
    }
}

fn req() -> ConversationRequest {
    ConversationRequest::new(
        ProviderScope::new(ApiBackend::ChatCompletions, "test", "grok-4"),
        vec![protocol::ConversationItem::user("hi")],
        vec![],
    )
}

fn sse_body(chunks: &[&str]) -> String {
    let mut out = String::new();
    for c in chunks {
        out.push_str("data: ");
        out.push_str(c);
        out.push_str("\n\n");
    }
    out.push_str("data: [DONE]\n\n");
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
    let body = sse_body(&[
        r#"{"choices":[{"delta":{"content":"Hel"}}]}"#,
        r#"{"choices":[{"delta":{"content":"lo"}}]}"#,
    ]);
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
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
    assert_eq!(texts, vec![("r1", "Hel"), ("r1", "lo")]);
    match evs.last() {
        Some(SamplingEvent::Completed {
            request_id,
            response,
        }) => {
            assert_eq!(request_id, "r1");
            assert_eq!(response.text(), "Hello");
            assert!(response.tool_calls().is_empty());
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn caps_max_tokens_to_the_estimated_remaining_context() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(sse_body(&[r#"{"choices":[{"delta":{"content":"ok"}}]}"#])),
        )
        .expect(1)
        .mount(&server)
        .await;

    let mut config = cfg(&server);
    config.context_window = 4_096;
    config.max_completion_tokens = 8_192;
    let handle = SamplerHandle::spawn(config);
    let mut rx = handle.subscribe();
    handle.submit("small-context".into(), req());
    let events = collect_until_terminal(&mut rx).await;
    assert!(matches!(
        events.last(),
        Some(SamplingEvent::Completed { .. })
    ));

    let received = server.received_requests().await.unwrap();
    let body: serde_json::Value = serde_json::from_slice(&received[0].body).unwrap();
    assert_eq!(body["max_tokens"], 3_071);
}

#[tokio::test]
async fn preserves_usage_and_stop_reason_while_ignoring_provider_headers() {
    let server = MockServer::start().await;
    let body = sse_body(&[
        r#"{"choices":[{"delta":{"content":"ok"}}]}"#,
        r#"{"choices":[{"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":123,"completion_tokens":7}}"#,
    ]);
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .insert_header("x-grok-context-window", "131072")
                .insert_header("x-grok-max-completion-tokens", "4096")
                .set_body_string(body),
        )
        .mount(&server)
        .await;
    let handle = SamplerHandle::spawn(cfg(&server));
    let mut rx = handle.subscribe();
    handle.submit("usage".into(), req());
    let events = collect_until_terminal(&mut rx).await;
    match events.last() {
        Some(SamplingEvent::Completed { response, .. }) => {
            assert_eq!(response.usage.as_ref().unwrap().input_tokens, Some(123));
            assert_eq!(response.stop_reason, Some(StopReason::Stop));
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(handle.context_window(), 256_000);
    assert_eq!(handle.max_completion_tokens(), 8_192);
}

#[tokio::test]
async fn structured_context_error_keeps_code_without_retry() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(400)
                .insert_header("x-should-retry", "false")
                .set_body_string(
                    r#"{"error":{"code":"context_length_exceeded","message":"too large"}}"#,
                ),
        )
        .expect(1)
        .mount(&server)
        .await;
    let handle = SamplerHandle::spawn(cfg(&server));
    let mut rx = handle.subscribe();
    handle.submit("overflow".into(), req());
    let events = collect_until_terminal(&mut rx).await;
    match events.last() {
        Some(SamplingEvent::Error {
            error:
                error @ SamplingError::Api {
                    status: 400,
                    error_code,
                    should_retry,
                    ..
                },
            ..
        }) => {
            assert_eq!(error_code.as_deref(), Some("context_length_exceeded"));
            assert_eq!(*should_retry, Some(false));
            assert!(error.is_context_overflow_hint());
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn gateway_string_wrapped_overflow_error_is_still_recognized() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(500).set_body_string(
            r#"{"error":"{\"code\":\"prompt_too_long\",\"message\":\"maximum context length exceeded\"}"}"#,
        ))
        .expect(1)
        .mount(&server)
        .await;
    let handle = SamplerHandle::spawn(cfg(&server));
    let mut rx = handle.subscribe();
    handle.submit("wrapped".into(), req());
    let events = collect_until_terminal(&mut rx).await;
    assert!(events
        .iter()
        .all(|event| !matches!(event, SamplingEvent::Retrying { .. })));
    match events.last() {
        Some(SamplingEvent::Error {
            error: error @ SamplingError::Api { error_code, .. },
            ..
        }) => {
            assert_eq!(error_code.as_deref(), Some("prompt_too_long"));
            assert!(error.is_context_overflow_hint());
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn overflow_hint_outside_normalized_message_still_vetoes_retry() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(500).set_body_string(
            r#"{"error":{"code":"invalid_request_error","message":"request rejected"},"detail":"maximum context length exceeded"}"#,
        ))
        .expect(1)
        .mount(&server)
        .await;
    let handle = SamplerHandle::spawn(cfg(&server));
    let mut rx = handle.subscribe();
    handle.submit("detail-overflow".into(), req());
    let events = collect_until_terminal(&mut rx).await;

    assert!(events
        .iter()
        .all(|event| !matches!(event, SamplingEvent::Retrying { .. })));
    assert!(matches!(
        events.last(),
        Some(SamplingEvent::Error { error, .. }) if error.is_context_overflow_hint()
    ));
}

#[tokio::test]
async fn structured_context_code_vetoes_retry_even_on_five_xx() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(500).set_body_string(
            r#"{"error":{"code":"prompt_too_long","message":"request rejected"}}"#,
        ))
        .expect(1)
        .mount(&server)
        .await;
    let handle = SamplerHandle::spawn(cfg(&server));
    let mut rx = handle.subscribe();
    handle.submit("structured-500".into(), req());
    let events = collect_until_terminal(&mut rx).await;
    assert!(events
        .iter()
        .all(|event| !matches!(event, SamplingEvent::Retrying { .. })));
    assert!(matches!(
        events.last(),
        Some(SamplingEvent::Error {
            error: SamplingError::Api {
                status: 500,
                error_code: Some(code),
                ..
            },
            ..
        }) if code == "prompt_too_long"
    ));
}

#[tokio::test]
async fn output_length_is_not_reported_as_prompt_overflow() {
    let server = MockServer::start().await;
    let body = sse_body(&[
        r#"{"choices":[{"delta":{"content":"partial"}}]}"#,
        r#"{"choices":[{"delta":{},"finish_reason":"length"}]}"#,
    ]);
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(body),
        )
        .mount(&server)
        .await;
    let handle = SamplerHandle::spawn(cfg(&server));
    let mut rx = handle.subscribe();
    handle.submit("length".into(), req());
    let events = collect_until_terminal(&mut rx).await;
    assert!(matches!(
        events.last(),
        Some(SamplingEvent::Error {
            error: SamplingError::MaxTokensTruncation,
            ..
        })
    ));
}

#[tokio::test]
async fn output_length_with_tool_call_completes_as_tool_calls() {
    let server = MockServer::start().await;
    let body = sse_body(&[
        r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"read_file","arguments":"{\"target"}}]}}]}"#,
        r#"{"choices":[{"delta":{},"finish_reason":"length"}]}"#,
    ]);
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(body),
        )
        .mount(&server)
        .await;
    let handle = SamplerHandle::spawn(cfg(&server));
    let mut rx = handle.subscribe();
    handle.submit("length-with-tool".into(), req());
    let events = collect_until_terminal(&mut rx).await;

    match events.last() {
        Some(SamplingEvent::Completed { response, .. }) => {
            assert_eq!(response.stop_reason, Some(StopReason::ToolCalls));
            assert_eq!(response.tool_calls().len(), 1);
            assert_eq!(response.tool_calls()[0].arguments, r#"{"target"#);
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn reasoning_content_emits_reasoning_and_is_excluded_from_content() {
    let server = MockServer::start().await;
    let body = sse_body(&[
        r#"{"choices":[{"delta":{"reasoning_content":"secret-thought"}}]}"#,
        r#"{"choices":[{"delta":{"content":"Hi"}}]}"#,
    ]);
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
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
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn accumulates_tool_arguments_by_index() {
    let server = MockServer::start().await;
    let body = sse_body(&[
        r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"read_file","arguments":""}}]}}]}"#,
        r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"t"}}]}}]}"#,
        r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"arget\":\"a.rs\"}"}}]}}]}"#,
    ]);
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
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
            assert_eq!(response.tool_calls()[0].arguments, r#"{"target":"a.rs"}"#);
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn does_not_retry_401() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(401).set_body_string(r#"{"error":"no"}"#))
        .expect(1)
        .mount(&server)
        .await;
    let handle = SamplerHandle::spawn(cfg(&server));
    let mut rx = handle.subscribe();
    handle.submit("r3".into(), req());
    let evs = collect_until_terminal(&mut rx).await;
    assert!(evs
        .iter()
        .all(|e| !matches!(e, SamplingEvent::Retrying { .. })));
    match evs.last() {
        Some(SamplingEvent::Error {
            error: SamplingError::Auth { status: 401, .. },
            ..
        }) => {}
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn retries_429_before_output_then_succeeds() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "0"))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(sse_body(&[r#"{"choices":[{"delta":{"content":"ok"}}]}"#])),
        )
        .mount(&server)
        .await;
    let handle = SamplerHandle::spawn(cfg(&server));
    let mut rx = handle.subscribe();
    handle.submit("r4".into(), req());
    let evs = collect_until_terminal(&mut rx).await;
    assert!(evs
        .iter()
        .any(|e| matches!(e, SamplingEvent::Retrying { attempt: 1, .. })));
    match evs.last() {
        Some(SamplingEvent::Completed { response, .. }) => assert_eq!(response.text(), "ok"),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn disconnect_before_output_retries_with_fresh_accumulator() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(""),
        )
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(sse_body(&[r#"{"choices":[{"delta":{"content":"ok"}}]}"#])),
        )
        .mount(&server)
        .await;

    let handle = SamplerHandle::spawn(cfg(&server));
    let mut rx = handle.subscribe();
    handle.submit("r-disc".into(), req());
    let evs = collect_until_terminal(&mut rx).await;
    assert!(evs
        .iter()
        .any(|e| matches!(e, SamplingEvent::Retrying { attempt: 1, .. })));
    match evs.last() {
        Some(SamplingEvent::Completed { response, .. }) => assert_eq!(response.text(), "ok"),
        other => panic!("{other:?}"),
    }
    let received = server.received_requests().await.unwrap();
    assert_eq!(received.len(), 2);
}

#[tokio::test]
async fn five_xx_before_output_retries_with_fresh_accumulator() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(503).set_body_string("unavailable"))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(sse_body(&[r#"{"choices":[{"delta":{"content":"ok"}}]}"#])),
        )
        .mount(&server)
        .await;

    let handle = SamplerHandle::spawn(cfg(&server));
    let mut rx = handle.subscribe();
    handle.submit("r-503".into(), req());
    let evs = collect_until_terminal(&mut rx).await;
    assert!(evs
        .iter()
        .any(|e| matches!(e, SamplingEvent::Retrying { attempt: 1, .. })));
    match evs.last() {
        Some(SamplingEvent::Completed { response, .. }) => assert_eq!(response.text(), "ok"),
        other => panic!("{other:?}"),
    }
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
}

#[tokio::test]
async fn does_not_retry_403() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(403).set_body_string(r#"{"error":"forbidden"}"#))
        .expect(1)
        .mount(&server)
        .await;
    let handle = SamplerHandle::spawn(cfg(&server));
    let mut rx = handle.subscribe();
    handle.submit("r-403".into(), req());
    let evs = collect_until_terminal(&mut rx).await;
    assert!(evs
        .iter()
        .all(|e| !matches!(e, SamplingEvent::Retrying { .. })));
    match evs.last() {
        Some(SamplingEvent::Error {
            error: SamplingError::Auth { status: 403, .. },
            ..
        }) => {}
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn cancel_interrupts_retry_after_sleep() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "30"))
        .mount(&server)
        .await;
    let handle = SamplerHandle::spawn(cfg(&server));
    let mut rx = handle.subscribe();
    handle.submit("retry-cancel".into(), req());
    loop {
        if matches!(rx.recv().await.unwrap(), SamplingEvent::Retrying { .. }) {
            break;
        }
    }
    let started = Instant::now();
    handle.cancel("retry-cancel");
    let evs = collect_until_terminal(&mut rx).await;
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!(matches!(
        evs.last(),
        Some(SamplingEvent::Error {
            error: SamplingError::Cancelled,
            ..
        })
    ));
}

#[tokio::test]
async fn does_not_retry_disconnect_after_text_delta() {
    let server = MockServer::start().await;
    // One chunk then close without [DONE] — parser treats as mid-stream disconnect.
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string("data: {\"choices\":[{\"delta\":{\"content\":\"Hi\"}}]}\n\n"),
        )
        .expect(1)
        .mount(&server)
        .await;
    let handle = SamplerHandle::spawn(cfg(&server));
    let mut rx = handle.subscribe();
    handle.submit("r5".into(), req());
    let evs = collect_until_terminal(&mut rx).await;
    assert!(evs
        .iter()
        .any(|e| matches!(e, SamplingEvent::TextDelta { text, .. } if text == "Hi")));
    assert!(evs
        .iter()
        .all(|e| !matches!(e, SamplingEvent::Retrying { .. })));
    assert!(matches!(
        evs.last(),
        Some(SamplingEvent::Error {
            error: SamplingError::Transport { .. },
            ..
        })
    ));
}

#[tokio::test]
async fn cancel_aborts_hanging_request() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(30)))
        .mount(&server)
        .await;
    let handle = SamplerHandle::spawn(cfg(&server));
    let mut rx = handle.subscribe();
    handle.submit("r6".into(), req());
    tokio::time::sleep(Duration::from_millis(50)).await;
    handle.cancel("r6");
    let evs = collect_until_terminal(&mut rx).await;
    assert!(matches!(
        evs.last(),
        Some(SamplingEvent::Error { request_id, error: SamplingError::Cancelled })
            if request_id == "r6"
    ));
}

#[test]
fn endpoint_url_does_not_duplicate_v1() {
    assert_eq!(
        sampler::endpoint_url("https://api.x.ai/v1", "/chat/completions", &[]).unwrap(),
        "https://api.x.ai/v1/chat/completions"
    );
    assert_eq!(
        sampler::endpoint_url("https://api.x.ai/v1/", "/chat/completions", &[]).unwrap(),
        "https://api.x.ai/v1/chat/completions"
    );
}

#[tokio::test]
async fn unauthenticated_request_carries_headers_query_and_omits_optional_fields() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(query_param("api-version", "preview"))
        .and(header("x-tenant", "acme"))
        .and(HeaderAbsent("authorization"))
        .and(HeaderAbsent("x-api-key"))
        .and(BodyLacks("\"tools\""))
        .and(BodyLacks("stream_options"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(sse_body(&[r#"{"choices":[{"delta":{"content":"OK"}}]}"#])),
        )
        .expect(1)
        .mount(&server)
        .await;

    let mut config = cfg(&server);
    config.base_url = format!("{}/v1", server.uri());
    config.api_key = None;
    config.auth_scheme = AuthScheme::None;
    config.headers = vec![("x-tenant".to_string(), "acme".to_string())];
    config.query_params = vec![("api-version".to_string(), "preview".to_string())];
    config.include_stream_options = false;

    let handle = SamplerHandle::spawn(config);
    let mut rx = handle.subscribe();
    handle.submit("r-none".into(), req());
    let evs = collect_until_terminal(&mut rx).await;
    match evs.last() {
        Some(SamplingEvent::Completed { response, .. }) => assert_eq!(response.text(), "OK"),
        other => panic!("{other:?}"),
    }
}

fn chat_scope() -> ProviderScope {
    ProviderScope::new(ApiBackend::ChatCompletions, "xai", "grok-4")
}

#[test]
fn empty_chat_completions_response_has_no_items() {
    let acc = ChatCompletionsAccumulator::new(chat_scope());
    let response = acc.into_response().unwrap();
    assert!(response.items.is_empty());
    assert_eq!(response.text(), "");
    assert!(response.tool_calls().is_empty());
}

#[test]
fn reasoning_content_is_a_reasoning_item_before_assistant() {
    let mut acc = ChatCompletionsAccumulator::new(chat_scope());
    acc.apply_chunk(&serde_json::json!({
        "choices": [{"delta": {"reasoning_content": "secret-thought"}}]
    }));
    acc.apply_chunk(&serde_json::json!({
        "choices": [{"delta": {"content": "Hi"}}]
    }));
    let response = acc.into_response().unwrap();
    assert_eq!(response.items.len(), 2);
    match &response.items[0] {
        ConversationItem::Reasoning(r) => {
            assert_eq!(r.scope, chat_scope());
            assert_eq!(r.text.as_deref(), Some("secret-thought"));
            assert!(r.encrypted.is_none());
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(response.text(), "Hi");
    assert!(!response.text().contains("secret-thought"));
}

#[test]
fn chat_completions_cache_tokens_are_not_added_into_input() {
    let mut acc = ChatCompletionsAccumulator::new(chat_scope());
    acc.apply_chunk(&serde_json::json!({
        "choices": [{"delta": {"content": "ok"}, "finish_reason": "stop"}],
        "usage": {
            "prompt_tokens": 50,
            "completion_tokens": 6,
            "prompt_tokens_details": {"cached_tokens": 10}
        }
    }));
    let response = acc.into_response().unwrap();
    let usage = response.usage.as_ref().expect("usage");
    assert_eq!(usage.input_tokens, Some(50));
    assert_eq!(usage.output_tokens, Some(6));
    assert_eq!(usage.cached_input_tokens, Some(10));
    assert_eq!(usage.completeness, UsageCompleteness::Complete);
    assert_eq!(usage.authoritative_context_total(), Some(56));
}

#[test]
fn chat_completions_cache_and_output_without_prompt_tokens_is_partial() {
    let mut acc = ChatCompletionsAccumulator::new(chat_scope());
    acc.apply_chunk(&serde_json::json!({
        "choices": [{"delta": {"content": "ok"}, "finish_reason": "stop"}],
        "usage": {
            "completion_tokens": 6,
            "prompt_tokens_details": {"cached_tokens": 10}
        }
    }));
    let response = acc.into_response().unwrap();
    let usage = response.usage.as_ref().expect("usage");
    assert!(usage.input_tokens.is_none());
    assert_eq!(usage.output_tokens, Some(6));
    assert_eq!(usage.cached_input_tokens, Some(10));
    assert_eq!(usage.completeness, UsageCompleteness::Partial);
    assert_eq!(usage.authoritative_context_total(), None);
}

#[test]
fn chat_completions_all_zero_usage_is_missing() {
    let mut acc = ChatCompletionsAccumulator::new(chat_scope());
    acc.apply_chunk(&serde_json::json!({
        "choices": [{"delta": {}, "finish_reason": "stop"}],
        "usage": {
            "prompt_tokens": 0,
            "completion_tokens": 0,
            "total_tokens": 0,
            "prompt_tokens_details": {"cached_tokens": 0}
        }
    }));
    let response = acc.into_response().unwrap();
    let usage = response.usage.as_ref().expect("usage");
    assert_eq!(usage.completeness, UsageCompleteness::Missing);
    assert_eq!(usage.authoritative_context_total(), None);
}

#[tokio::test]
async fn empty_done_stream_completes_with_no_items() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string("data: [DONE]\n\n"),
        )
        .mount(&server)
        .await;
    let handle = SamplerHandle::spawn(cfg(&server));
    let mut rx = handle.subscribe();
    handle.submit("empty".into(), req());
    let evs = collect_until_terminal(&mut rx).await;
    match evs.last() {
        Some(SamplingEvent::Completed { response, .. }) => {
            assert!(response.items.is_empty());
        }
        other => panic!("{other:?}"),
    }
}
