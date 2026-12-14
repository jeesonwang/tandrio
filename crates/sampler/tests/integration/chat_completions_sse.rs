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
        model: "gpt-5".into(),
        api_backend: ApiBackend::ChatCompletions,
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
        provider_scope: derive_provider_scope(
            ApiBackend::ChatCompletions,
            None,
            "gpt-5",
            &server.uri(),
        )
        .unwrap(),
    }
}

fn req() -> ConversationRequest {
    ConversationRequest::new(
        ProviderScope::new(ApiBackend::ChatCompletions, "test", "gpt-5"),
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
    assert_eq!(body["max_completion_tokens"], 3_071);
    assert!(body.get("max_tokens").is_none());
}

#[tokio::test]
async fn sends_a_seven_token_budget_when_the_endpoint_minimum_is_one() {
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
    let mut request = req();
    request.items = vec![ConversationItem::user("x".repeat(12_260))];
    handle.submit("seven".into(), request);
    let events = collect_until_terminal(&mut rx).await;
    assert!(matches!(
        events.last(),
        Some(SamplingEvent::Completed { .. })
    ));
    let received = server.received_requests().await.unwrap();
    let body: serde_json::Value = serde_json::from_slice(&received[0].body).unwrap();
    assert_eq!(body["max_completion_tokens"], 7);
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
                .insert_header("x-model-context-window", "131072")
                .insert_header("x-model-max-completion-tokens", "4096")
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
    match events.last() {
        Some(SamplingEvent::Completed { response, .. }) => {
            assert_eq!(response.stop_reason, Some(StopReason::MaxTokens));
            assert_eq!(response.text(), "partial");
            assert!(!events.iter().any(|event| matches!(
                event,
                SamplingEvent::Error { error, .. } if error.is_context_overflow_hint()
            )));
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn output_length_with_tool_call_keeps_max_tokens() {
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
            assert_eq!(response.stop_reason, Some(StopReason::MaxTokens));
            assert_eq!(response.tool_calls().len(), 1);
            assert_eq!(response.tool_calls()[0].arguments, r#"{"target"#);
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn chat_error_before_done_is_overflow_and_does_not_retry() {
    let server = MockServer::start().await;
    let body = sse_body(&[
        r#"{"error":{"message":"prompt is too long","code":"context_length_exceeded"}}"#,
    ]);
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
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
    handle.submit("chat-error".into(), req());
    let events = collect_until_terminal(&mut rx).await;
    assert!(events
        .iter()
        .all(|event| !matches!(event, SamplingEvent::Retrying { .. })));
    match events.last() {
        Some(SamplingEvent::Error { error, .. }) => {
            assert!(error.is_context_overflow_hint(), "{error}");
            assert!(error.to_string().contains("prompt is too long"), "{error}");
            assert!(!matches!(error, SamplingError::Transport { .. }));
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn chat_request_too_large_code_is_overflow() {
    let server = MockServer::start().await;
    let body = sse_body(&[r#"{"error":{"code":"request_too_large","message":"too big"}}"#]);
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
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
    handle.submit("chat-too-large".into(), req());
    let events = collect_until_terminal(&mut rx).await;
    match events.last() {
        Some(SamplingEvent::Error { error, .. }) => {
            assert!(error.is_context_overflow_hint(), "{error}");
            assert!(error.to_string().contains("too big"), "{error}");
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn chat_content_filter_is_fatal_without_retry() {
    let server = MockServer::start().await;
    let body = sse_body(&[
        r#"{"choices":[{"delta":{"content":"nope"},"finish_reason":"content_filter"}]}"#,
    ]);
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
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
    handle.submit("chat-filter".into(), req());
    let events = collect_until_terminal(&mut rx).await;
    assert!(events
        .iter()
        .any(|event| matches!(event, SamplingEvent::TextDelta { text, .. } if text == "nope")));
    assert!(events
        .iter()
        .all(|event| !matches!(event, SamplingEvent::Retrying { .. })));
    match events.last() {
        Some(SamplingEvent::Error { error, .. }) => {
            let message = error.to_string();
            assert!(message.contains("content_filter"), "{message}");
            assert!(!matches!(error, SamplingError::MaxTokensTruncation));
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn chat_refusal_finish_reason_is_fatal_without_retry() {
    let server = MockServer::start().await;
    let body = sse_body(&[r#"{"choices":[{"delta":{"content":"no"},"finish_reason":"refusal"}]}"#]);
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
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
    handle.submit("chat-refusal".into(), req());
    let events = collect_until_terminal(&mut rx).await;
    assert!(events
        .iter()
        .all(|event| !matches!(event, SamplingEvent::Retrying { .. })));
    match events.last() {
        Some(SamplingEvent::Error { error, .. }) => {
            let message = error.to_string();
            assert!(
                message.contains("Provider finish_reason: refusal"),
                "{message}"
            );
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn chat_unknown_finish_reason_is_fatal_without_retry() {
    let server = MockServer::start().await;
    let body = sse_body(&[r#"{"choices":[{"delta":{},"finish_reason":"foo"}]}"#]);
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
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
    handle.submit("chat-foo".into(), req());
    let events = collect_until_terminal(&mut rx).await;
    assert!(events
        .iter()
        .all(|event| !matches!(event, SamplingEvent::Retrying { .. })));
    match events.last() {
        Some(SamplingEvent::Error { error, .. }) => {
            let message = error.to_string();
            assert!(message.contains("Provider finish_reason: foo"), "{message}");
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn chat_end_finish_reason_is_stop_and_null_is_ignored() {
    let mut acc = ChatCompletionsAccumulator::new(ProviderScope::new(
        ApiBackend::ChatCompletions,
        "test",
        "gpt-5",
    ));
    let end = serde_json::json!({
        "choices": [{"delta": {"content": "hi"}, "finish_reason": "end"}]
    });
    acc.apply_chunk(&end);
    assert_eq!(acc.stop_reason, Some(StopReason::Stop));
    assert!(acc.fault.is_none());

    let mut blank = ChatCompletionsAccumulator::new(ProviderScope::new(
        ApiBackend::ChatCompletions,
        "test",
        "gpt-5",
    ));
    let empty = serde_json::json!({
        "choices": [{"delta": {}, "finish_reason": ""}]
    });
    blank.apply_chunk(&empty);
    assert!(blank.stop_reason.is_none());
    let fault = blank.fault.expect("empty finish_reason");
    assert!(fault.fatal);
    assert_eq!(fault.body, "Provider finish_reason: ");

    let mut missing = ChatCompletionsAccumulator::new(ProviderScope::new(
        ApiBackend::ChatCompletions,
        "test",
        "gpt-5",
    ));
    let null_reason = serde_json::json!({
        "choices": [{"delta": {"content": "hi"}, "finish_reason": null}]
    });
    missing.apply_chunk(&null_reason);
    assert!(missing.stop_reason.is_none());
    assert!(missing.fault.is_none());
}

#[tokio::test]
async fn chat_network_error_before_output_retries() {
    let server = MockServer::start().await;
    let body = sse_body(&[r#"{"choices":[{"delta":{},"finish_reason":"network_error"}]}"#]);
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(body),
        )
        .expect(3)
        .mount(&server)
        .await;
    let handle = SamplerHandle::spawn(cfg(&server));
    let mut rx = handle.subscribe();
    handle.submit("chat-network".into(), req());
    let events = collect_until_terminal(&mut rx).await;
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, SamplingEvent::Retrying { .. }))
            .count(),
        2
    );
    match events.last() {
        Some(SamplingEvent::Error { error, .. }) => {
            assert!(error.to_string().contains("network_error"), "{error}");
            assert!(!error.is_context_overflow_hint(), "{error}");
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn chat_network_error_after_output_does_not_retry() {
    let server = MockServer::start().await;
    let body = sse_body(&[
        r#"{"choices":[{"delta":{"content":"partial"},"finish_reason":"network_error"}]}"#,
    ]);
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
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
    handle.submit("chat-network-after".into(), req());
    let events = collect_until_terminal(&mut rx).await;
    assert!(events
        .iter()
        .all(|event| !matches!(event, SamplingEvent::Retrying { .. })));
    match events.last() {
        Some(SamplingEvent::Error { error, .. }) => {
            assert!(error.to_string().contains("network_error"), "{error}");
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn chat_generic_stream_error_retries_and_keeps_provider_text() {
    let server = MockServer::start().await;
    let body = sse_body(&[r#"{"error":{"message":"upstream connect reset"}}"#]);
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(body),
        )
        .expect(3)
        .mount(&server)
        .await;
    let handle = SamplerHandle::spawn(cfg(&server));
    let mut rx = handle.subscribe();
    handle.submit("chat-generic".into(), req());
    let events = collect_until_terminal(&mut rx).await;
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, SamplingEvent::Retrying { .. }))
            .count(),
        2
    );
    match events.last() {
        Some(SamplingEvent::Error {
            error: SamplingError::Stream { message, .. },
            ..
        }) => {
            assert!(message.contains("upstream connect reset"), "{message}");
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
async fn retry_after_ms_wins_over_a_long_retry_after() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("retry-after-ms", "0")
                .insert_header("retry-after", "120"),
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
    handle.submit("retry-ms".into(), req());
    let evs = timeout(Duration::from_secs(3), collect_until_terminal(&mut rx))
        .await
        .expect("retry-after-ms 0 must not sleep for retry-after seconds");
    match evs.last() {
        Some(SamplingEvent::Completed { response, .. }) => assert_eq!(response.text(), "ok"),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn retries_408_and_honors_should_retry_true_on_400() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(408).set_body_string("timeout"))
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
    handle.submit("r408".into(), req());
    let evs = collect_until_terminal(&mut rx).await;
    assert!(evs
        .iter()
        .any(|event| matches!(event, SamplingEvent::Retrying { .. })));
    match evs.last() {
        Some(SamplingEvent::Completed { response, .. }) => assert_eq!(response.text(), "ok"),
        other => panic!("{other:?}"),
    }

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(400)
                .insert_header("x-should-retry", "true")
                .set_body_string("bad"),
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
    handle.submit("r400".into(), req());
    let evs = collect_until_terminal(&mut rx).await;
    assert!(evs
        .iter()
        .any(|event| matches!(event, SamplingEvent::Retrying { .. })));
    match evs.last() {
        Some(SamplingEvent::Completed { response, .. }) => assert_eq!(response.text(), "ok"),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn quota_429_and_long_retry_after_do_not_sleep() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("retry-after", "1")
                .insert_header("x-should-retry", "true")
                .set_body_string(
                    r#"{"error":{"code":"insufficient_quota","message":"insufficient_quota"}}"#,
                ),
        )
        .expect(1)
        .mount(&server)
        .await;
    let handle = SamplerHandle::spawn(cfg(&server));
    let mut rx = handle.subscribe();
    handle.submit("quota".into(), req());
    let evs = collect_until_terminal(&mut rx).await;
    assert!(evs
        .iter()
        .all(|event| !matches!(event, SamplingEvent::Retrying { .. })));
    match evs.last() {
        Some(SamplingEvent::Error { error, .. }) => {
            assert!(error.to_string().contains("insufficient_quota"));
            assert!(!error.is_context_overflow_hint());
        }
        other => panic!("{other:?}"),
    }

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("retry-after", "277403")
                .set_body_string("slow down"),
        )
        .expect(1)
        .mount(&server)
        .await;
    let handle = SamplerHandle::spawn(cfg(&server));
    let mut rx = handle.subscribe();
    let started = Instant::now();
    handle.submit("long-wait".into(), req());
    let evs = timeout(Duration::from_secs(3), collect_until_terminal(&mut rx))
        .await
        .expect("a multi-hour retry-after must fail the attempt");
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!(evs
        .iter()
        .all(|event| !matches!(event, SamplingEvent::Retrying { .. })));
    match evs.last() {
        Some(SamplingEvent::Error { error, .. }) => {
            let message = error.to_string();
            assert!(message.contains("Server requested 277403s retry delay (max: 60s)."));
            assert!(message.contains("slow down"));
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn non_200_body_is_truncated_before_it_is_shown() {
    let server = MockServer::start().await;
    let mut body = "<html>".to_string();
    body.push_str(&"x".repeat(5_000));
    body.push_str("PROMPT-ECHO</html>");
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(400).set_body_string(body))
        .expect(1)
        .mount(&server)
        .await;
    let handle = SamplerHandle::spawn(cfg(&server));
    let mut rx = handle.subscribe();
    handle.submit("html".into(), req());
    let evs = collect_until_terminal(&mut rx).await;
    match evs.last() {
        Some(SamplingEvent::Error { error, .. }) => {
            let message = error.to_string();
            assert!(message.contains("[truncated"));
            assert!(!message.contains("PROMPT-ECHO"));
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn truncated_overflow_body_keeps_the_provider_phrase() {
    let server = MockServer::start().await;
    let mut echo = "x".repeat(4_500);
    echo.push_str("prompt is too long");
    let body = format!(r#"{{"error":{{"echo":"{echo}","message":"prompt is too long"}}}}"#);
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(400).set_body_string(body))
        .expect(1)
        .mount(&server)
        .await;
    let handle = SamplerHandle::spawn(cfg(&server));
    let mut rx = handle.subscribe();
    handle.submit("overflow-tail".into(), req());
    let evs = collect_until_terminal(&mut rx).await;
    assert!(evs
        .iter()
        .all(|event| !matches!(event, SamplingEvent::Retrying { .. })));
    match evs.last() {
        Some(SamplingEvent::Error { error, .. }) => {
            assert!(error.is_context_overflow_hint());
            assert!(error.to_string().contains("prompt is too long"));
            assert!(!error.to_string().contains(&"x".repeat(4_500)));
        }
        other => panic!("{other:?}"),
    }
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
        sampler::endpoint_url("https://api.openai.com/v1", "/chat/completions", &[]).unwrap(),
        "https://api.openai.com/v1/chat/completions"
    );
    assert_eq!(
        sampler::endpoint_url("https://api.openai.com/v1/", "/chat/completions", &[]).unwrap(),
        "https://api.openai.com/v1/chat/completions"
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
    ProviderScope::new(ApiBackend::ChatCompletions, "openai", "gpt-5")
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
            assert!(r.duration_ms.is_some());
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(response.text(), "Hi");
    assert!(!response.text().contains("secret-thought"));
}

#[test]
fn first_nonempty_reasoning_field_is_kept_once() {
    let mut acc = ChatCompletionsAccumulator::new(chat_scope());
    acc.apply_chunk(&serde_json::json!({
        "choices": [{
            "delta": {
                "reasoning_content": "from-content",
                "reasoning": "from-content",
                "reasoning_text": "from-content"
            }
        }]
    }));
    acc.apply_chunk(&serde_json::json!({
        "choices": [{"delta": {"reasoning": "", "reasoning_text": "only-text"}}]
    }));
    let response = acc.into_response().unwrap();
    match &response.items[0] {
        ConversationItem::Reasoning(reasoning) => {
            assert_eq!(reasoning.text.as_deref(), Some("from-contentonly-text"));
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn reasoning_field_is_accepted_when_reasoning_content_is_absent() {
    let mut acc = ChatCompletionsAccumulator::new(chat_scope());
    acc.apply_chunk(&serde_json::json!({
        "choices": [{"delta": {"reasoning": "hidden"}}]
    }));
    let response = acc.into_response().unwrap();
    match &response.items[0] {
        ConversationItem::Reasoning(reasoning) => {
            assert_eq!(reasoning.text.as_deref(), Some("hidden"));
            assert!(reasoning.duration_ms.is_some());
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn pc_usage_stream_fields() {
    for written in [None, Some(0u64), Some(3)] {
        let mut acc = ChatCompletionsAccumulator::new(chat_scope());
        let mut details = serde_json::json!({"cached_tokens": 5});
        if let Some(written) = written {
            details["cache_write_tokens"] = written.into();
        }
        acc.apply_chunk(&serde_json::json!({
            "choices": [{"delta": {"content": "ok"}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 18, "completion_tokens": 2,
                "prompt_tokens_details": details}
        }));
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
fn chat_cache_aliases_do_not_change_input_tokens() {
    let mut deepseek = ChatCompletionsAccumulator::new(chat_scope());
    deepseek.apply_chunk(&serde_json::json!({
        "choices": [{"delta": {"content": "ok"}, "finish_reason": "stop"}],
        "usage": {
            "prompt_tokens": 50,
            "completion_tokens": 6,
            "prompt_cache_hit_tokens": 10
        }
    }));
    let usage = deepseek.into_response().unwrap().usage.unwrap();
    assert_eq!(usage.input_tokens, Some(50));
    assert_eq!(usage.cached_input_tokens, Some(10));

    let mut kimi = ChatCompletionsAccumulator::new(chat_scope());
    kimi.apply_chunk(&serde_json::json!({
        "choices": [{"delta": {"content": "ok"}, "finish_reason": "stop"}],
        "usage": {
            "prompt_tokens": 50,
            "completion_tokens": 6,
            "cached_tokens": 4
        }
    }));
    let usage = kimi.into_response().unwrap().usage.unwrap();
    assert_eq!(usage.input_tokens, Some(50));
    assert_eq!(usage.cached_input_tokens, Some(4));

    let mut moonshot = ChatCompletionsAccumulator::new(chat_scope());
    moonshot.apply_chunk(&serde_json::json!({
        "choices": [{
            "delta": {"content": "ok"},
            "finish_reason": "stop",
            "usage": {
                "prompt_tokens": 40,
                "completion_tokens": 2,
                "cached_tokens": 7
            }
        }]
    }));
    let usage = moonshot.into_response().unwrap().usage.unwrap();
    assert_eq!(usage.input_tokens, Some(40));
    assert_eq!(usage.output_tokens, Some(2));
    assert_eq!(usage.cached_input_tokens, Some(7));

    let mut prefer_chunk = ChatCompletionsAccumulator::new(chat_scope());
    prefer_chunk.apply_chunk(&serde_json::json!({
        "usage": {
            "prompt_tokens": 11,
            "completion_tokens": 1,
            "prompt_tokens_details": {"cached_tokens": 2},
            "prompt_cache_hit_tokens": 10,
            "cached_tokens": 8
        },
        "choices": [{
            "delta": {},
            "finish_reason": "stop",
            "usage": {"prompt_tokens": 99, "completion_tokens": 9, "cached_tokens": 50}
        }]
    }));
    let usage = prefer_chunk.into_response().unwrap().usage.unwrap();
    assert_eq!(usage.input_tokens, Some(11));
    assert_eq!(usage.output_tokens, Some(1));
    assert_eq!(usage.cached_input_tokens, Some(2));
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

#[test]
fn emits_tool_done_when_next_tool_index_starts_and_on_finish_reason() {
    let mut acc = sampler::ChatCompletionsAccumulator::new(ProviderScope::new(
        ApiBackend::ChatCompletions,
        "openai",
        "gpt-4o",
    ));
    let d0 = acc.apply_chunk(&serde_json::json!({
        "choices": [{"delta": {"tool_calls": [{"index": 0, "id": "c1", "function": {"name": "read_file", "arguments": "{\"target_file\":\"a\"}"}}]}}]
    }));
    assert!(d0
        .iter()
        .all(|d| !matches!(d, sampler::Delta::ToolDone { .. })));

    let d1 = acc.apply_chunk(&serde_json::json!({
        "choices": [{"delta": {"tool_calls": [{"index": 1, "id": "c2", "function": {"name": "read_file", "arguments": "{\"target_file\":\"b\"}"}}]}}]
    }));
    assert!(d1
        .iter()
        .any(|d| matches!(d, sampler::Delta::ToolDone { index: 0, call } if call.id == "c1")));

    let d2 = acc.apply_chunk(&serde_json::json!({
        "choices": [{"delta": {}, "finish_reason": "tool_calls"}]
    }));
    assert!(d2
        .iter()
        .any(|d| matches!(d, sampler::Delta::ToolDone { index: 1, call } if call.id == "c2")));
}

#[test]
fn emits_tool_done_on_stop_or_end_finish_reason() {
    for reason in ["stop", "end"] {
        let mut acc = sampler::ChatCompletionsAccumulator::new(ProviderScope::new(
            ApiBackend::ChatCompletions,
            "openai",
            "gpt-4o",
        ));
        let _ = acc.apply_chunk(&serde_json::json!({
            "choices": [{"delta": {"tool_calls": [{"index": 0, "id": "c1", "function": {"name": "read_file", "arguments": "{}"}}]}}]
        }));
        let finish = acc.apply_chunk(&serde_json::json!({
            "choices": [{"delta": {}, "finish_reason": reason}]
        }));
        assert!(finish
            .iter()
            .any(|d| matches!(d, sampler::Delta::ToolDone { index: 0, call } if call.id == "c1")));
    }
}

#[tokio::test]
async fn pc_request_header_collision_and_gate() {
    for (name, scheme, custom, enabled, expected) in [
        (
            "x-grok-conv-id",
            AuthScheme::None,
            false,
            true,
            Some("session-id"),
        ),
        (
            "AUTHORIZATION",
            AuthScheme::Bearer,
            false,
            true,
            Some("Bearer test-key"),
        ),
        (
            "X-Api-Key",
            AuthScheme::XApiKey,
            false,
            true,
            Some("test-key"),
        ),
        (
            "Content-Type",
            AuthScheme::None,
            false,
            true,
            Some("application/json"),
        ),
        ("X-CuStOm", AuthScheme::None, true, true, Some("explicit")),
        ("x-grok-conv-id", AuthScheme::None, false, false, None),
    ] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(400))
            .expect(1)
            .mount(&server)
            .await;
        let mut config = cfg(&server);
        config.auth_scheme = scheme;
        config.prompt_cache.enabled = enabled;
        config.prompt_cache.session_header = Some(name.into());
        if custom {
            config.headers.push(("x-custom".into(), "explicit".into()));
        }
        let handle = SamplerHandle::spawn(config);
        let mut rx = handle.subscribe();
        let mut request = req();
        request.prompt_cache_session_id = Some(" session-id ".into());
        handle.submit("header".into(), request);
        collect_until_terminal(&mut rx).await;
        let received = server.received_requests().await.unwrap();
        let values: Vec<_> = received[0]
            .headers
            .get_all(name)
            .iter()
            .map(|v| v.to_str().unwrap())
            .collect();
        assert_eq!(values, expected.into_iter().collect::<Vec<_>>(), "{name}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pc_request_native_binding_owner_and_startup_switch() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_millis(150))
                .set_body_json(serde_json::json!({"data":[{"id":"gpt-5"}]})),
        )
        .mount(&server)
        .await;
    let mut config = cfg(&server);
    config.provider_scope.provider_id = "named-parent".into();
    config.model_discovery = true;
    config.context_window_overridden = false;
    config.prompt_cache.supports_prompt_cache_key = true;
    let other = SamplerHandle::spawn(cfg(&server));
    let handle = SamplerHandle::spawn(config);
    handle.apply_prompt_cache_switch(false).await.unwrap();
    let bound = handle.bind_native_turn().await.unwrap();
    assert_eq!(bound.replay_scope().provider_id, "named-parent");
    assert!(!bound.prompt_cache_policy().enabled);
    let request = ConversationRequest::new(
        bound.replay_scope().clone(),
        vec![ConversationItem::user("hi")],
        vec![],
    );
    assert_eq!(
        other.submit_bound_turn(
            bound.clone(),
            "wrong-owner".into(),
            request.clone().into(),
            None
        ),
        Err(sampler::SamplingAccessError::ExecutorMismatch)
    );
    let mut foreign = bound.replay_scope().clone();
    foreign.provider_id = "other".into();
    assert!(matches!(
        bound.clone().for_context(&foreign),
        Err(sampler::SamplingAccessError::ScopeMismatch)
    ));
    assert!(server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .all(|r| r.method.as_str() != "POST"));
}

#[tokio::test]
async fn pc_final_identified_redirect_stops_at_origin() {
    // No HTTP service at the destination. A stopped redirect reports the
    // original HTTP status immediately, independently of the network error.
    let unused = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let destination = format!("http://{}/final", unused.local_addr().unwrap());
    drop(unused);
    for (status, key, session) in [(307, true, false), (303, false, true)] {
        let origin = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(status).insert_header("location", destination.as_str()),
            )
            .expect(1)
            .mount(&origin)
            .await;
        let mut config = cfg(&origin);
        config.prompt_cache.session_header = Some("x-test-cache-session".into());
        let mut request = req();
        if key {
            request.prompt_cache_options = Some(protocol::PromptCacheWireOptions {
                enabled: true,
                send_prompt_cache_key: true,
                apply_messages_cache_control: false,
                openai_breakpoints: None,
            });
            config.prompt_cache.pinned_key = config.api_key.clone();
            request.prompt_cache_key = config.prompt_cache.pinned_key.clone();
        }
        if session {
            request.prompt_cache_session_id = Some("fixture-session".into());
        }
        let handle = SamplerHandle::spawn(config);
        let mut events = handle.subscribe();
        handle.submit("redirect".into(), request);
        let event = timeout(Duration::from_secs(1), events.recv())
            .await
            .expect("redirect must terminate without a destination connection or retry")
            .unwrap();
        let SamplingEvent::Error { error, .. } = event else {
            panic!("expected terminal redirect status {status}");
        };
        let message = error.to_string();
        assert!(message.contains(&status.to_string()), "{message}");
        assert!(!message.contains("test-key") && !message.contains("fixture-session"));
        let requests = origin.received_requests().await.unwrap();
        assert_eq!(
            requests[0].body_json::<serde_json::Value>().unwrap()["prompt_cache_key"].as_str(),
            key.then_some("test-key")
        );
        assert_eq!(
            requests[0].headers.contains_key("x-test-cache-session"),
            session
        );
    }
}

#[tokio::test]
async fn pc_final_same_origin_and_unidentified_redirects_follow() {
    for (same_origin, configured_header) in
        [(true, None), (false, None), (false, Some("public-fixture"))]
    {
        let origin = MockServer::start().await;
        let other = MockServer::start().await;
        let destination = if same_origin { &origin } else { &other };
        Mock::given(path("/chat/completions"))
            .respond_with(
                ResponseTemplate::new(307)
                    .insert_header("location", format!("{}/final", destination.uri()).as_str()),
            )
            .expect(1)
            .mount(&origin)
            .await;
        Mock::given(path("/final"))
            .respond_with(ResponseTemplate::new(200).set_body_string(sse_body(&[
                r#"{"choices":[{"delta":{"content":"ok"},"finish_reason":"stop"}]}"#,
            ])))
            .expect(1)
            .mount(destination)
            .await;
        let mut config = cfg(&origin);
        config.prompt_cache.enabled = same_origin || configured_header.is_some();
        if let Some(value) = configured_header {
            config
                .headers
                .push(("x-test-cache-session".into(), value.into()));
        }
        config.prompt_cache.session_header = Some("x-test-cache-session".into());
        let mut request = req();
        request.prompt_cache_session_id = Some("fixture-session".into());
        if same_origin {
            request.prompt_cache_key = Some("fixture-key".into());
            request.prompt_cache_options = Some(protocol::PromptCacheWireOptions {
                enabled: true,
                send_prompt_cache_key: true,
                apply_messages_cache_control: false,
                openai_breakpoints: None,
            });
        }
        let handle = SamplerHandle::spawn(config);
        let mut events = handle.subscribe();
        handle.submit("follow".into(), request);
        assert!(matches!(
            collect_until_terminal(&mut events).await.last(),
            Some(SamplingEvent::Completed { .. })
        ));
        let requests = destination.received_requests().await.unwrap();
        let final_request = requests
            .iter()
            .find(|request| request.url.path() == "/final")
            .unwrap();
        assert_eq!(
            final_request
                .headers
                .get("x-test-cache-session")
                .map(|value| value.to_str().unwrap()),
            configured_header.or(same_origin.then_some("fixture-session"))
        );
        assert_eq!(
            final_request.body_json::<serde_json::Value>().unwrap()["prompt_cache_key"].as_str(),
            same_origin.then_some("fixture-key")
        );
    }
}

#[tokio::test]
async fn session_header_preserves_transport_defaults() {
    for name in ["Host", "Content-Length", "Accept"] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(400))
            .expect(1)
            .mount(&server)
            .await;
        let mut config = cfg(&server);
        config.prompt_cache.enabled = true;
        config.prompt_cache.session_header = Some(name.into());
        let handle = SamplerHandle::spawn(config);
        let mut events = handle.subscribe();
        let mut request = req();
        request.prompt_cache_session_id = Some("synthetic-session".into());
        handle.submit("transport-collision".into(), request);
        collect_until_terminal(&mut events).await;
        let posts = server.received_requests().await.unwrap();
        let post = &posts[0];
        assert_eq!(
            post.headers["host"].to_str().unwrap(),
            server.address().to_string()
        );
        assert_eq!(
            post.headers["content-length"].to_str().unwrap(),
            post.body.len().to_string()
        );
        assert_eq!(post.headers["accept"], "*/*");
    }
}
