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
        header_values: Default::default(),
        command_cwd: None,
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
        prompt_cache: Default::default(),
        prompt_cache_overrides: Default::default(),
        include_stream_options: true,
        accepts_images: true,
        generation: 0,
        provider_scope: derive_provider_scope(backend, None, "test-model", &server.uri()).unwrap(),
    }
}

async fn sample(server: &MockServer, backend: ApiBackend) -> Vec<SamplingEvent> {
    sample_config(cfg(server, backend)).await
}

async fn sample_config(config: SamplerConfig) -> Vec<SamplingEvent> {
    let backend = config.api_backend;
    let handle = SamplerHandle::spawn(config);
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

#[tokio::test]
async fn provider_http_errors_redact_actual_credentials_before_events() {
    for backend in BACKENDS {
        let server = MockServer::start().await;
        let mut config = cfg(&server, backend);
        config.api_key = Some("K7".into());
        config.headers = vec![("x-private".into(), "Bearer hdr-private-728".into())];
        config.query_params = vec![("token".into(), "query-private-913".into())];
        config.base_url = format!("{}?old=base-private-614", server.uri());
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(401).set_body_json(json!({
                "error": {"message": "rejected K7 Bearer hdr-private-728 query-private-913 base-private-614"}
            })))
            .expect(1).mount(&server).await;
        let events = sample_config(config).await;
        assert_eq!(retries(&events), 0);
        assert!(matches!(
            events.last(),
            Some(SamplingEvent::Error {
                error: SamplingError::Auth { status: 401, .. },
                ..
            })
        ));
        let debug = format!("{events:?}");
        for secret in [
            "K7",
            "hdr-private-728",
            "query-private-913",
            "base-private-614",
        ] {
            assert!(
                !debug.contains(secret),
                "provider error exposed a request credential"
            );
        }
    }
}

#[tokio::test]
async fn provider_stream_errors_redact_message_code_and_retry_reason() {
    for backend in BACKENDS {
        let server = MockServer::start().await;
        let config = cfg(&server, backend);
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(stream_error(
                        backend,
                        "test-key",
                        "temporarily unavailable test-key",
                    )),
            )
            .expect(1)
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(stream_error(
                        backend,
                        "authentication_error",
                        "rejected test-key",
                    )),
            )
            .expect(1)
            .mount(&server)
            .await;
        let events = sample_config(config).await;
        assert_eq!(retries(&events), 1);
        assert!(
            !format!("{events:?}").contains("test-key"),
            "stream event exposed a request credential"
        );
        let Some(SamplingEvent::Error { error, .. }) = events.last() else {
            panic!("missing error")
        };
        assert!(!error.to_string().contains("test-key"));
    }
}

#[tokio::test]
async fn provider_error_redaction_preserves_overflow_classification() {
    let server = MockServer::start().await;
    let mut config = cfg(&server, ApiBackend::ChatCompletions);
    config.api_key = Some("context_length_exceeded".into());
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(500).set_body_json(json!({"error": {
            "code": "context_length_exceeded", "message": "rejected context_length_exceeded"
        }})))
        .expect(1)
        .mount(&server)
        .await;
    let events = sample_config(config).await;
    assert_eq!(retries(&events), 0);
    let Some(SamplingEvent::Error { error, .. }) = events.last() else {
        panic!("missing error")
    };
    assert!(error.is_context_overflow_hint());
    assert!(error.to_string().starts_with("api 500:"));
    assert!(!format!("{error:?}").contains("context_length_exceeded"));
}

#[tokio::test]
async fn provider_transport_retry_errors_hide_credentials_in_url() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    drop(listener);
    let server = MockServer::start().await;
    let mut config = cfg(&server, ApiBackend::ChatCompletions);
    config.base_url =
        format!("http://url-user:url-password@{address}/private-url-token?secret=url-query");
    let handle = SamplerHandle::spawn(config);
    let mut rx = handle.subscribe();
    handle.submit(
        "transport".into(),
        ConversationRequest::new(
            ProviderScope::new(ApiBackend::ChatCompletions, "test", "test-model"),
            vec![ConversationItem::user("hi")],
            vec![],
        ),
    );
    let event = timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap();
    let SamplingEvent::Retrying { reason, .. } = event else {
        panic!("expected retry")
    };
    assert_eq!(reason, sampler::RetryReasonKind::NetworkError);
    assert_eq!(reason.display_label(), "Network error");
    for secret in ["url-user", "url-password", "url-query", "private-url-token"] {
        assert!(
            !format!("{event:?}").contains(secret),
            "transport event exposed request URL"
        );
    }
    handle.cancel("transport");
}

#[tokio::test]
async fn provider_configuration_debug_never_expands_credentials() {
    let server = MockServer::start().await;
    let mut config = cfg(&server, ApiBackend::ChatCompletions);
    config.base_url =
        "https://url-user:url-password@example.test/private-url-token?api_key=url-query".into();
    config.headers = vec![("Authorization".into(), "Bearer header-credential".into())];
    config.query_params = vec![("secret".into(), "query-credential".into())];
    config.models_url = Some("https://example.test/models?key=models-credential".into());
    let update = sampler::EndpointUpdate {
        base_url: config.base_url.clone(),
        api_key: config.api_key.clone(),
        api_backend: config.api_backend,
        auth_scheme: config.auth_scheme,
        headers: config.headers.clone(),
        header_values: Default::default(),
        command_cwd: None,
        query_params: config.query_params.clone(),
        model: config.model.clone(),
        context_window: config.context_window,
        max_completion_tokens: config.max_completion_tokens,
        context_window_overridden: true,
        max_completion_tokens_overridden: true,
        model_discovery: false,
        models_url: config.models_url.clone(),
        models_inherit_request_config: false,
        prompt_cache: Default::default(),
        prompt_cache_overrides: Default::default(),
        include_stream_options: true,
        accepts_images: true,
        parallel_tool_calls: None,
        parallel_tool_calls_overridden: false,
    };
    for debug in [format!("{config:?}"), format!("{update:?}")] {
        for secret in [
            "test-key",
            "url-user",
            "url-password",
            "private-url-token",
            "url-query",
            "header-credential",
            "query-credential",
            "models-credential",
        ] {
            assert!(
                !debug.contains(secret),
                "configuration Debug exposed credential"
            );
        }
    }
}

#[tokio::test]
async fn provider_error_redacts_encoded_and_truncated_credentials() {
    for backend in BACKENDS {
        let server = MockServer::start().await;
        let mut config = cfg(&server, backend);
        let key = "private-quoted-\"-slash-\\-token";
        let query = "private/query +value=secret";
        config.api_key = Some(key.into());
        config.query_params = vec![("token".into(), query.into())];
        let quoted = serde_json::to_string(key).unwrap();
        let quoted = serde_json::to_string(&quoted).unwrap();
        let encoded = "private%2Fquery+%2Bvalue%3Dsecret";
        let mut message = format!("credential {key} {quoted} {encoded}; ");
        message.push_str(&"padding ".repeat(600));
        message.push_str(key);
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(401).set_body_json(json!({"error": {"message": message}})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let events = sample_config(config).await;
        let Some(SamplingEvent::Error { error, .. }) = events.last() else {
            panic!("missing error")
        };
        let debug = format!("{events:?}");
        for secret in ["private-quoted-", encoded] {
            assert!(!debug.contains(secret), "encoded secret survived redaction");
        }
        assert!(error.to_string().contains("[truncated"));
    }
}

#[test]
fn provider_stream_fault_debug_does_not_expose_raw_body() {
    let mut acc = sampler::ChatCompletionsAccumulator::new(ProviderScope::new(
        ApiBackend::ChatCompletions,
        "test",
        "test-model",
    ));
    acc.apply_chunk(&json!({"error": {"message": "raw-provider-credential"}}));
    assert!(acc.fault.is_some());
    assert!(!format!("{:?}", acc.fault).contains("raw-provider-credential"));
}

#[tokio::test]
async fn provider_error_redaction_leaves_normal_model_output_intact() {
    let server = MockServer::start().await;
    let backend = ApiBackend::ChatCompletions;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(completed_text(backend).replace("text", "test-key")),
        )
        .expect(1)
        .mount(&server)
        .await;
    let events = sample(&server, backend).await;
    assert!(
        matches!(events.last(), Some(SamplingEvent::Completed {response, ..}) if response.text() == "test-key")
    );
}

#[tokio::test]
async fn provider_error_redacts_secret_crossing_the_display_cap() {
    let server = MockServer::start().await;
    let mut config = cfg(&server, ApiBackend::ChatCompletions);
    config.api_key = Some("partial-secret-crossing-the-cap".into());
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(401).set_body_string(format!(
            "{}partial-secret-crossing-the-cap",
            "p".repeat(3990)
        )))
        .expect(1)
        .mount(&server)
        .await;
    let events = sample_config(config).await;
    assert!(
        !format!("{events:?}").contains("partial-"),
        "credential prefix survived the display cap"
    );
}

#[tokio::test]
async fn provider_error_redacts_unicode_json_and_mixed_percent_escapes() {
    for (credential, echo) in [("A/B=C", "A%2fB%3DC"), ("中密钥", r"\u4e2d\u5bc6\u94a5")] {
        let server = MockServer::start().await;
        let mut config = cfg(&server, ApiBackend::ChatCompletions);
        config.query_params = vec![("token".into(), credential.into())];
        let body = format!(r#"{{"error":{{"message":"rejected {echo}"}}}}"#);
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(401).set_body_string(body))
            .expect(1)
            .mount(&server)
            .await;
        let events = sample_config(config).await;
        let Some(SamplingEvent::Error { error, .. }) = events.last() else {
            panic!("missing error")
        };
        assert!(
            !error.to_string().contains(echo),
            "encoded request secret survived redaction"
        );
    }
}

#[tokio::test]
async fn provider_http_errors_redact_one_character_credentials() {
    let server = MockServer::start().await;
    let mut config = cfg(&server, ApiBackend::ChatCompletions);
    config.api_key = Some("$".into());
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(401).set_body_string("rejected $"))
        .expect(1)
        .mount(&server)
        .await;
    let events = sample_config(config).await;
    assert!(matches!(
        events.last(),
        Some(SamplingEvent::Error {
            error: SamplingError::Auth { status: 401, .. },
            ..
        })
    ));
    assert!(!format!("{events:?}").contains('$'));
}

#[tokio::test]
async fn provider_error_redacts_partial_ascii_unicode_and_nested_json() {
    for backend in BACKENDS {
        for fragment in [r"K\u0037", r"\u004b7", r"\u004B\u0037"] {
            for nested in [false, true] {
                let server = MockServer::start().await;
                let mut config = cfg(&server, backend);
                config.api_key = Some("K7".into());
                let raw = format!(r#"{{"error":{{"message":"rejected {fragment}"}}}}"#);
                let body = if nested {
                    json!({"error": raw}).to_string()
                } else {
                    raw
                };
                Mock::given(method("POST"))
                    .respond_with(ResponseTemplate::new(401).set_body_string(body))
                    .expect(1)
                    .mount(&server)
                    .await;
                let events = sample_config(config).await;
                let Some(SamplingEvent::Error { error, .. }) = events.last() else {
                    panic!("missing error")
                };
                assert!(matches!(error, SamplingError::Auth { status: 401, .. }));
                assert_eq!(retries(&events), 0);
                assert!(
                    !error.to_string().contains("K7"),
                    "decoded request secret survived"
                );
                assert!(
                    !error.to_string().contains(fragment),
                    "partial Unicode request secret survived"
                );
                assert!(
                    !format!("{events:?}").contains("0037"),
                    "nested encoded secret survived"
                );
            }
        }
    }
}

#[tokio::test]
async fn provider_error_redacts_actual_form_query_encoding() {
    for backend in BACKENDS {
        let server = MockServer::start().await;
        let mut config = cfg(&server, backend);
        config.query_params = vec![("credential".into(), "private~*token+value".into())];
        Mock::given(method("POST"))
            .respond_with(|request: &wiremock::Request| {
                let encoded = request
                    .url
                    .query()
                    .unwrap()
                    .strip_prefix("credential=")
                    .unwrap();
                assert_eq!(encoded, "private%7E*token%2Bvalue");
                ResponseTemplate::new(401)
                    .set_body_json(json!({"error": {"message": format!("rejected {encoded}")}}))
            })
            .expect(1)
            .mount(&server)
            .await;
        let events = sample_config(config).await;
        let Some(SamplingEvent::Error { error, .. }) = events.last() else {
            panic!("missing error")
        };
        assert!(matches!(error, SamplingError::Auth { status: 401, .. }));
        assert!(
            !error.to_string().contains("private%7E*token%2Bvalue"),
            "actual form-encoded secret survived"
        );
    }
}

#[tokio::test]
async fn provider_error_normalizes_literal_secret_escapes_and_bounds_nesting() {
    let server = MockServer::start().await;
    let mut config = cfg(&server, ApiBackend::ChatCompletions);
    config.api_key = Some(r"literal\u0037-key".into());
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(401)
                .set_body_json(json!({"error": {"message": r"rejected literal\u0037-key"}})),
        )
        .expect(1)
        .mount(&server)
        .await;
    let events = sample_config(config).await;
    let Some(SamplingEvent::Error { error, .. }) = events.last() else {
        panic!("missing error")
    };
    assert!(!error.to_string().contains("literal7-key"));
    assert!(!error.to_string().contains("literal\\u0037-key"));

    let server = MockServer::start().await;
    let mut config = cfg(&server, ApiBackend::ChatCompletions);
    config.api_key = Some("K7".into());
    let mut nested = r"K\u0037".to_string();
    for _ in 0..18 {
        nested = nested.replacen('\\', r"\u005c", 1);
    }
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(500).set_body_json(json!({"error": {
            "code": "context_length_exceeded", "message": nested
        }})))
        .expect(1)
        .mount(&server)
        .await;
    let events = sample_config(config).await;
    assert_eq!(retries(&events), 0);
    let Some(SamplingEvent::Error { error, .. }) = events.last() else {
        panic!("missing error")
    };
    assert!(error.is_context_overflow_hint());
    assert!(error.to_string().starts_with("api 500:"));
    assert!(error.to_string().contains("diagnostic omitted"));
    assert!(!error.to_string().contains("0037"));
}

#[tokio::test]
async fn provider_error_redacts_backslashes_at_json_string_boundaries() {
    for backend in BACKENDS {
        for key in [
            r"boundary-private-903\",
            r"\boundary-private-903",
            r"boundary-\n-private-903",
            r"boundary-\u0037-private-903",
            "boundary-private-903\\\"",
        ] {
            for nested in [false, true] {
                for unicode in [false, true] {
                    let server = MockServer::start().await;
                    let mut config = cfg(&server, backend);
                    config.api_key = Some(key.into());
                    let expected = format!("Bearer {key}");
                    Mock::given(method("POST"))
                        .respond_with(move |request: &wiremock::Request| {
                            assert_eq!(
                                request.headers.get("authorization").unwrap(),
                                expected.as_str()
                            );
                            let received = request
                                .headers
                                .get("authorization")
                                .unwrap()
                                .to_str()
                                .unwrap()
                                .strip_prefix("Bearer ")
                                .unwrap();
                            let mut body =
                                json!({"error": {"message": format!("rejected {received}")}})
                                    .to_string();
                            if unicode {
                                body = body.replace("boundary", r"\u0062oundary");
                            }
                            if nested {
                                body = json!({"error": body}).to_string();
                            }
                            ResponseTemplate::new(401).set_body_string(body)
                        })
                        .expect(1)
                        .mount(&server)
                        .await;
                    let events = sample_config(config).await;
                    let Some(SamplingEvent::Error { error, .. }) = events.last() else {
                        panic!("missing error")
                    };
                    assert!(matches!(error, SamplingError::Auth { status: 401, .. }));
                    assert_eq!(retries(&events), 0);
                    assert!(
                        !format!("{events:?}").contains("private-903"),
                        "credential prefix escaped its JSON string boundary"
                    );
                }
            }
        }
    }
}

#[tokio::test]
async fn provider_error_omits_json_numbers_before_they_can_reveal_credentials() {
    for backend in BACKENDS {
        for key in [
            "7312345678901234.00",
            "7312345678901234",
            "-7312345678901234",
            "7.312345678901234e15",
            "-7.312345678901234E+15",
            "0.7312345678901234",
            "-0.7312345678901234",
            "18446744073709551615",
            "18446744073709551616",
            "-9223372036854775808",
            "-9223372036854775809",
            "7.312345678901234e307",
            "7.312345678901234e400",
        ] {
            let server = MockServer::start().await;
            let mut config = cfg(&server, backend);
            config.api_key = Some(key.into());
            Mock::given(method("POST"))
                .respond_with(move |request: &wiremock::Request| {
                    let expected = format!("Bearer {key}");
                    assert_eq!(request.headers.get("authorization").unwrap(), expected.as_str());
                    let received = request.headers.get("authorization").unwrap().to_str().unwrap().strip_prefix("Bearer ").unwrap();
                    let body = format!(r#"{{"error":{{"message":"rejected","credential":{received},"diagnosticCount":19,"enabled":true,"missing":null}}}}"#);
                    ResponseTemplate::new(401).set_body_string(body)
                })
                .expect(1).mount(&server).await;
            let events = sample_config(config).await;
            assert_eq!(retries(&events), 0);
            let Some(SamplingEvent::Error {
                error:
                    SamplingError::Auth {
                        status: 401,
                        message,
                    },
                ..
            }) = events.last()
            else {
                panic!("missing typed auth error")
            };
            // Finite parsed numbers are all omitted, including non-credential
            // numeric diagnostics. Unrepresentable JSON numbers fail closed.
            if let Ok(projected) = serde_json::from_str::<serde_json::Value>(message) {
                for field in ["credential", "diagnosticCount"] {
                    assert!(
                        projected["error"][field]
                            .as_str()
                            .is_some_and(|text| text.contains("omitted")),
                        "numeric diagnostic was published after lossy parsing"
                    );
                }
                assert_eq!(projected["error"]["enabled"], true);
                assert!(projected["error"]["missing"].is_null());
            } else {
                assert!(message.contains("diagnostic omitted"));
            }
            for prefix in [
                "7312345678901234",
                "7.312345678901234",
                "1844674407370955",
                "922337203685477",
            ] {
                assert!(
                    !message.contains(prefix),
                    "numeric credential prefix survived projection"
                );
            }
        }
    }
}

#[tokio::test]
async fn echoed_request_overflow_markers_do_not_suppress_rate_limit_retries() {
    for stream in [false, true] {
        let server = MockServer::start().await;
        let error = json!({
            "error": {"code":"rate_limit_error", "message":"too many requests",
                      "request":{"input":"explain content_filter and exceed_context_size_error"}},
            "request":{"messages":[{"role":"user","content":"explain exceed_context_size_error"}]}
        });
        let response = if stream {
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(format!("data: {error}\n\ndata: [DONE]\n\n"))
        } else {
            ResponseTemplate::new(429)
                .insert_header("retry-after", "0")
                .set_body_json(error)
        };
        Mock::given(method("POST"))
            .respond_with(response)
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(completed_text(ApiBackend::ChatCompletions)),
            )
            .expect(1)
            .mount(&server)
            .await;
        let events = sample(&server, ApiBackend::ChatCompletions).await;
        assert_eq!(retries(&events), 1, "{events:?}");
        assert!(matches!(
            events.last(),
            Some(SamplingEvent::Completed { .. })
        ));
    }
}

#[tokio::test]
async fn echoed_request_is_not_reclassified_as_overflow_after_redaction() {
    for (body, overflow, diagnostic) in [
        (
            r#"{"error":{"message":"invalid argument","code":"invalid_request_error"},"request":{"input":"context window exceeded"}}"#,
            false,
            "invalid argument",
        ),
        (
            r#"{"error":{"message":"invalid argument","code":"invalid_request_error"},"request":{"input":"context window\u0020exceeded"}}"#,
            false,
            "invalid argument",
        ),
        (
            r#"{"error":{"message":"context window\u0020exceeded","code":"invalid_request_error"}}"#,
            true,
            "context window exceeded",
        ),
    ] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(400).set_body_string(body))
            .expect(1)
            .mount(&server)
            .await;
        let events = sample(&server, ApiBackend::ChatCompletions).await;
        let Some(SamplingEvent::Error { error, .. }) = events.last() else {
            panic!("expected API error")
        };
        assert_eq!(error.is_context_overflow_hint(), overflow, "{error:?}");
        assert!(error.to_string().contains(diagnostic), "{error:?}");
    }
}

#[tokio::test]
async fn nonstandard_json_keeps_diagnostics_without_classifying_request_echoes() {
    let backend = ApiBackend::ChatCompletions;
    for (payload, expected, overflow) in [
        (json!({"msg":"prompt too long"}), "prompt too long", true),
        (
            json!({"fault":{"faultstring":"service disabled"}}),
            "service disabled",
            false,
        ),
        (
            json!({"code":429, "status":"RESOURCE_EXHAUSTED"}),
            "RESOURCE_EXHAUSTED",
            false,
        ),
        (
            json!({"unusual":"opaque diagnostic"}),
            "opaque diagnostic",
            false,
        ),
        (
            json!({"request":{"input":"prompt too long"}}),
            "unrecognized JSON",
            false,
        ),
        (json!(true), "true", false),
        (json!(500), "", false),
    ] {
        for stream in [false, true] {
            let server = MockServer::start().await;
            let response = if stream {
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(format!(
                        "{}data: {}\n\ndata: [DONE]\n\n",
                        streamed_text(backend),
                        json!({"error":payload})
                    ))
            } else {
                ResponseTemplate::new(400).set_body_json(payload.clone())
            };
            Mock::given(method("POST"))
                .respond_with(response)
                .expect(1)
                .mount(&server)
                .await;
            let events = sample(&server, backend).await;
            let Some(SamplingEvent::Error { error, .. }) = events.last() else {
                panic!("{events:?}")
            };
            assert_eq!(
                error.is_context_overflow_hint(),
                overflow,
                "{payload}: {error:?}"
            );
            let message = match error {
                SamplingError::Api { message, .. } | SamplingError::Stream { message, .. } => {
                    message
                }
                _ => panic!("{error:?}"),
            };
            assert!(
                !message.trim().is_empty() && message.contains(expected),
                "{payload}: {message}"
            );
        }
    }
}
