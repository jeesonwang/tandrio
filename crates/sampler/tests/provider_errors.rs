use std::time::Duration;

use protocol::{ApiBackend, AuthScheme, ConversationItem, ConversationRequest, ProviderScope};
use sampler::{derive_provider_scope, SamplerConfig, SamplerHandle, SamplingError, SamplingEvent};
use serde_json::json;
use tokio::time::timeout;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const BACKENDS: [ApiBackend; 3] = [
    ApiBackend::ChatCompletions,
    ApiBackend::Responses,
    ApiBackend::Messages,
];

fn cfg(server: &MockServer, backend: ApiBackend) -> SamplerConfig {
    SamplerConfig {
        base_url: server.uri(),
        api_key: Some("test-key".into()),
        model: "test-model".into(),
        api_backend: backend,
        auth_scheme: AuthScheme::Bearer,
        headers: vec![],
        query_params: vec![],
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
        include_stream_options: true,
        accepts_images: true,
        generation: 0,
        provider_scope: derive_provider_scope(backend, None, "test-model", &server.uri()).unwrap(),
    }
}

async fn sample(server: &MockServer, backend: ApiBackend) -> Vec<SamplingEvent> {
    let handle = SamplerHandle::spawn(cfg(server, backend));
    let mut rx = handle.subscribe();
    handle.submit(
        "provider-error".into(),
        ConversationRequest::new(
            ProviderScope::new(backend, "test", "test-model"),
            vec![ConversationItem::user("hi")],
            vec![],
        ),
    );
    let mut events = Vec::new();
    loop {
        let event = timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap();
        let done = matches!(
            event,
            SamplingEvent::Completed { .. } | SamplingEvent::Error { .. }
        );
        events.push(event);
        if done {
            return events;
        }
    }
}

fn stream_error(backend: ApiBackend, code: &str, message: &str) -> String {
    match backend {
        ApiBackend::ChatCompletions => format!(
            "data: {}\n\ndata: [DONE]\n\n",
            json!({"error": {"code": code, "message": message}})
        ),
        ApiBackend::Responses => format!(
            "event: response.failed\ndata: {}\n\n",
            json!({"type": "response.failed", "response": {"error": {"code": code, "message": message}}})
        ),
        ApiBackend::Messages => format!(
            "event: error\ndata: {}\n\n",
            json!({"type": "error", "error": {"type": code, "message": message}})
        ),
    }
}

fn streamed_text(backend: ApiBackend) -> String {
    match backend {
        ApiBackend::ChatCompletions => {
            "data: {\"choices\":[{\"delta\":{\"content\":\"text\"}}]}\n\n".into()
        }
        ApiBackend::Responses => {
            "event: response.output_text.delta\ndata: {\"delta\":\"text\"}\n\n".into()
        }
        ApiBackend::Messages => concat!(
            "event: content_block_start\ndata: {\"index\":0,\"content_block\":{\"type\":\"text\"}}\n\n",
            "event: content_block_delta\ndata: {\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"text\"}}\n\n"
        ).into(),
    }
}

fn completed_text(backend: ApiBackend) -> String {
    let terminal = match backend {
        ApiBackend::ChatCompletions => "data: [DONE]\n\n",
        ApiBackend::Responses => {
            "event: response.completed\ndata: {\"type\":\"response.completed\"}\n\n"
        }
        ApiBackend::Messages => "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
    };
    format!("{}{terminal}", streamed_text(backend))
}

fn retries(events: &[SamplingEvent]) -> usize {
    events
        .iter()
        .filter(|event| matches!(event, SamplingEvent::Retrying { .. }))
        .count()
}

#[tokio::test]
async fn long_http_errors_keep_overflow_classification_after_display_truncation() {
    let message = format!("{} prompt is too long", "echo ".repeat(1_000));
    for body in [
        message.clone(),
        json!({"error": {"type": "invalid_request_error", "message": message}}).to_string(),
    ] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(400).set_body_string(body))
            .expect(1)
            .mount(&server)
            .await;
        let events = sample(&server, ApiBackend::ChatCompletions).await;
        assert_eq!(retries(&events), 0);
        match events.last() {
            Some(SamplingEvent::Error { error, .. }) => {
                assert!(error.is_context_overflow_hint(), "overflow hint was lost");
                let display = error.to_string();
                assert!(display.starts_with("api 400:"));
                assert!(display.contains("[truncated"));
                assert!(display.chars().count() < 4_100);
                assert!(!display.contains("prompt is too long"));
            }
            other => panic!("{other:?}"),
        }
    }
}

#[tokio::test]
async fn temporary_quota_rate_limits_retry_even_when_quota_is_exceeded() {
    for (code, message) in [
        (Some("rate_limit_exceeded"), "Quota exceeded"),
        (Some("Throttling.RateQuota"), "Quota exceeded"),
        (
            None,
            "Quota exceeded: too many tokens per minute. Please retry in 1s.",
        ),
    ] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(
                ResponseTemplate::new(429)
                    .insert_header("retry-after", "0")
                    .insert_header("x-should-retry", "true")
                    .set_body_json(json!({"error": {"code": code, "message": message}})),
            )
            .expect(1)
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(completed_text(ApiBackend::ChatCompletions)),
            )
            .expect(1)
            .mount(&server)
            .await;
        let events = sample(&server, ApiBackend::ChatCompletions).await;
        assert_eq!(retries(&events), 1, "{code:?}: {message}");
        assert!(
            matches!(events.last(), Some(SamplingEvent::Completed { response, .. }) if response.text() == "text")
        );
    }
}

#[tokio::test]
async fn deterministic_stream_errors_are_fatal_across_backends() {
    for backend in BACKENDS {
        for code in [
            "insufficient_quota",
            "authentication_error",
            "invalid_request_error",
        ] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .insert_header("content-type", "text/event-stream")
                        .set_body_string(stream_error(backend, code, "provider rejection")),
                )
                .expect(1)
                .mount(&server)
                .await;
            let events = sample(&server, backend).await;
            assert_eq!(retries(&events), 0, "{backend:?}: {code}");
            match events.last() {
                Some(SamplingEvent::Error {
                    error:
                        SamplingError::Stream {
                            message,
                            error_code,
                            should_retry,
                        },
                    ..
                }) => {
                    assert!(message.contains("provider rejection"));
                    assert_eq!(error_code.as_deref(), Some(code));
                    assert_eq!(*should_retry, Some(false));
                }
                other => panic!("{backend:?}: {code}: {other:?}"),
            }
        }
    }
}

#[tokio::test]
async fn transient_stream_errors_retry_before_output_across_backends() {
    for backend in BACKENDS {
        for code in ["server_error", "rate_limit_error"] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .insert_header("content-type", "text/event-stream")
                        .set_body_string(stream_error(backend, code, "temporarily unavailable")),
                )
                .expect(1)
                .up_to_n_times(1)
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .insert_header("content-type", "text/event-stream")
                        .set_body_string(completed_text(backend)),
                )
                .expect(1)
                .mount(&server)
                .await;
            let events = sample(&server, backend).await;
            assert_eq!(retries(&events), 1, "{backend:?}: {code}");
            assert!(
                matches!(events.last(), Some(SamplingEvent::Completed { response, .. }) if response.text() == "text")
            );
        }
    }
}

#[tokio::test]
async fn transient_stream_errors_never_replay_after_output_across_backends() {
    for backend in BACKENDS {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(format!(
                        "{}{}",
                        streamed_text(backend),
                        stream_error(backend, "server_error", "upstream failed")
                    )),
            )
            .expect(1)
            .mount(&server)
            .await;
        let events = sample(&server, backend).await;
        assert_eq!(retries(&events), 0, "{backend:?}");
        assert!(events
            .iter()
            .any(|event| matches!(event, SamplingEvent::TextDelta { text, .. } if text == "text")));
        assert!(
            matches!(events.last(), Some(SamplingEvent::Error { error, .. }) if error.to_string().contains("upstream failed"))
        );
    }
}
